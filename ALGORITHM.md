# VAC-LP: Implemented Algorithm

This document describes the algorithm that is actually implemented in the
current solver. It is intentionally higher-level than `PLAN.md`: it focuses on
the mathematical objects the solver maintains, the solving loop, and the
algorithmic choices that materially affect behavior.

## 1. Scope

The solver computes a dual lower bound for a 0/1 linear program by combining:

- F∅IC-style single-constraint dual improvements
- VAC-style virtual fixing
- root and in-loop bound propagation
- single-row LP propagation
- CDCL-style conflict analysis
- EPT updates along derived directions

It is a bounder, not a general LP optimizer. The maintained dual is intended
to remain feasible, but the resulting lower bound need not be optimal.

## 2. Normalized Boolean Problem

The parser accepts LP-style input but normalizes it to the solver’s intended
domain:

- user variables are treated as Boolean
- the `Bounds` section is interpreted as a restriction of the Boolean domain
- repeated bounds are intersected
- incompatible bounds are rejected
- every user variable ends up with explicit Boolean bound rows

So the solver works on a Boolean model with explicit bound constraints, not on
an unrestricted LP.

For models built programmatically, the same invariant is enforced at solve
time:

- if canonical Boolean bound rows are missing, the solver inserts them before
  solving
- these inserted rows become ordinary constraints in the working model
- therefore solving can make later public constraint IDs non-consecutive with
  only the user-authored rows

The low-level `vac()` entry point is therefore an expert interface: direct
callers are expected to provide an already normalized Boolean model with those
bound rows present.

## 3. Internal Rows and Slack Variables

Every inequality

`sum_j a_ij x_j >= b_i`

is treated internally as

`sum_j a_ij x_j - s_i = b_i`

with an explicit nonnegative slack variable `s_i`.

These slacks are part of the internal problem seen by propagation, conflict
analysis, and EPT computation. They are not Boolean variables:

- `s_i` is continuous and constrained only by `s_i >= 0`
- `s_i` can appear in a derived direction through its slack coefficient
- a positive slack coefficient in a direction creates a hard cap on the EPT
  step size

Optional slack decomposition introduces additional Boolean variables, but those
are just ordinary Boolean variables in the same signed-coefficient framework as
the original ones.

## 4. Variable Representation

Each Boolean variable is represented by exactly one solver variable.

There are no explicit complement variables and no complement equalities in the
implemented algorithm. A direction may therefore contain either sign:

- `+c x_j` means the active side is `x_j = 1`
- `-c x_j` means the active side is `x_j = 0`

Negative coefficients are normal and algorithmically meaningful. The solver
does not rewrite

`-c x_j`

into

`+c xbar_j`

or do any other `x <-> xbar` transformation.

## 5. Dual State

The solver maintains:

- a lower bound `delta_zero`
- signed reduced costs for Boolean variables
- one multiplier per constraint

Signed reduced costs use the standard compressed form:

- `rc0(j) = max(rc_signed(j), 0)`
- `rc1(j) = max(-rc_signed(j), 0)`

So the cost of assigning a Boolean variable is read directly from `rc0/rc1`.
There is no second layer of complement-aware assignment pricing.

The solver also contains explicit dual verification, so latent dual
inconsistencies fail immediately instead of silently propagating.

## 5.1 Arithmetic Model

The solver uses exact rational arithmetic throughout the algorithm.

This has two algorithmic consequences:

- step sizes and lower-bound increments are exact rational quantities
- breakpoint comparisons are exact, not floating-point approximations

The implementation still uses bounded integer storage for rational numerators
and denominators, so arithmetic is exact only within that representable range.

The implemented policy is:

- candidate deductions and candidate resolution steps use checked arithmetic
- if a candidate derivation cannot be represented safely, it is abandoned
- if a positive EPT step has been chosen but applying it would make some
  variable reduced costs unrepresentable, the EPT is abandoned and those
  variables are marked `rounding_zero`
- if the accepted step fails in a non-variable update, or if a slack hard cap
  forces `k = 0`, that is treated as an internal algorithm bug

There is no floating-point-style underflow notion. The relevant failure mode is
exact-rational overflow or unrepresentability.

## 5.2 `rounding_zero`

One explicit suppression mechanism is part of the current algorithm:

- `rounding_zero` for Boolean variables

Its meaning is:

- an attempted EPT found a positive step `k`
- applying that step would make some variable reduced costs unrepresentable
- the EPT is abandoned
- those offending variables are marked `rounding_zero`

While `rounding_zero(j)` is set, variable `j` is ignored by the virtual phase
and by conflict analysis for the remainder of the current `theta` pass. The
flags are reset when `theta` decreases, and all such flags are also cleared
when the current `solve()` call finishes.

This is the implemented progress mechanism for arithmetic representability
failures.

## 6. High-Level Solve Loop

The implemented loop is:

1. build the current set of reduced-cost fixings from the active upper bound
2. run a root bound-propagation closure
3. run F∅IC preprocessing
4. repeat VAC passes over a decreasing `theta`

### 6.1 Root Bound Closure

The solver performs pure bound propagation:

- once before F∅IC
- then again before a virtual phase whenever the reduced-cost-fixed set has
  grown since the last root closure

This propagation is trail-based and reason-preserving. It is not itself a dual
update. Its role is to expose root implications and root conflicts early,
before the VAC virtual phase explores avoidable states.

This root closure relies on the canonical Boolean domain rows being present in
the working model, whether they came from parsing or were inserted by the
solver before the `solve()` call.

### 6.2 F∅IC Preprocessing

Before the VAC loop, the solver applies single-constraint dual improvements in
the style of F∅IC:

- each constraint is examined independently
- the corresponding continuous knapsack relaxation is solved
- when an improving EPT exists, the dual is updated and the lower bound rises

This is the zero-context strengthening phase before multi-constraint VAC
starts.

### 6.3 VAC Theta Loop

For a fixed `theta`, the solver:

1. starts from the current root closure
2. virtually fixes variables whose active reduced cost is at least `theta`
3. propagates consequences
4. if a conflict is found, extracts a direction
5. computes the best EPT step along that direction
6. applies the step, updates the lower bound, and repeats

If a `theta` level produces no improvement, `theta` is decreased and
`rounding_zero` is reset. Concretely, the next `theta` is the smaller of:

- `theta / 2`
- the largest reduced cost still strictly below the current `theta`

## 7. Propagation

Propagation on a constraint has two logically distinct parts.

### 7.1 Bound Propagation

The solver first substitutes trail-fixed variables into the row and computes:

- whether the row is already impossible
- whether a Boolean variable is forced by simple residual reasoning

For inequalities this detects undershoot. For equalities it also detects
overshoot.

### 7.2 LP-Based Propagation

If simple bound propagation does not finish the row, the solver solves the
single-row knapsack relaxation induced by the current trail:

- inequality rows use the row slack price
- equality rows behave like an infinite slack price

This can produce:

- more forced literals
- an LP-dual conflict, meaning the row multiplier should increase beyond the
  current slack price

## 8. Reasons Are Clausal

Propagation reasons are not treated as full residual rows blindly.

For a propagated literal, the solver marks only the fixed literals that were
actually necessary to cause the propagation or the conflict. This clausal
reason discipline matters because:

- conflict analysis resolves only through literals that genuinely caused the
  propagation
- fixed literals that were irrelevant to the propagation are not supposed to
  pollute the derived direction

This is one of the main differences between the implemented algorithm and a
naive linear-resolution scheme.

## 9. Conflict Analysis

Conflict analysis starts from a conflicting row and derives an improving
direction by walking backward on the trail.

Important implemented choices:

- virtual decisions are terminal: they are not resolved further, but they also
  remain in the direction as signed literals rather than being substituted as
  constants
- propagated variables are resolved through their reason row
- equalities contribute signed resolution weights
- inequalities contribute slack-direction coefficients

The result is a sparse direction containing:

- signed variable coefficients
- inequality-slack coefficients
- equality weights
- a positive RHS

Negative variable coefficients are allowed and preserved. The solver does not
try to rewrite the direction so that every variable coefficient becomes
positive.

Reduced-cost-fixed literals are also allowed to remain in the direction. They
are handled later through the current variable bounds rather than being folded
out during conflict analysis.

## 10. EPT Step Size

Given a direction, the solver computes the maximal improving step by combining:

- hard caps from inequality slack multipliers
- variable breakpoints from exhausted reduced costs
- the current variable bounds induced by reduced-cost fixing

Before breakpoints are considered, the solver computes an effective RHS

`R_eff = R - sum_fixed c_j v_j`

where the sum ranges over variables whose current bound has already fixed them
to `v_j`. So reduced-cost-fixed literals remain in the symbolic direction, but
their contribution is treated as constant in the restricted problem.

Breakpoints use the signed interpretation directly:

- if `c_j > 0`, the breakpoint is `rc1(j) / c_j`
- if `c_j < 0`, the breakpoint is `rc0(j) / |c_j|`

So a direction term like `-5 x_j` is handled directly as pressure on the
`x_j = 0` side. No complement rewrite is involved.

For variables already fixed by current bounds, there is no breakpoint: their
effect is already absorbed into `R_eff`.

The step-size logic can return:

- a positive step
- discard, if the best step is effectively zero
- infeasible, if the direction remains improving without any finite cap

### 10.1 Zero-Step Slack Hard Caps

If an inequality slack imposes a hard cap `k <= rc_slack / d` with:

- `d > 0`, and
- `rc_slack = 0`,

then the cap is `k = 0`.

In the current algorithm this is treated as a bug, not as a suppressible
zero-progress case. The intended invariant is that such a direction should not
be produced by the maintained dual/conflict-analysis pipeline.

### 10.2 Root-Unit Weakening

After conflict analysis, the solver may weaken the derived direction using
root-valid unit consequences:

- only literals fixed in the root-closure prefix are considered
- only propagated root literals are used, not virtual decisions
- only zero-active-cost literals are targeted
- the weakening uses the propagation reason row together with the explicit
  Boolean bound rows

Algorithmically, this is an LP-valid cleanup step that removes zero-cost root
literal baggage from the direction when the corresponding unit consequence is
already available at the root.

The rewrite is atomic:

- if it can be represented exactly, the weakened direction replaces the
  original one
- if the weakening arithmetic is unrepresentable, the original direction is
  kept unchanged

If weakening fails and the original direction still has only a zero step at
the current `theta`, the solver abandons that `theta` level and decreases
`theta` rather than rediscovering the same blocked direction forever.

## 11. Applying an EPT

Applying a step updates:

- Boolean-variable reduced costs
- inequality slack multipliers
- equality multipliers
- the global lower bound

The lower-bound increment uses the same effective RHS as step sizing, so
currently fixed literals contribute through their fixed value rather than
through reduced-cost updates.

All arithmetic is checked before state is mutated. If the only problem is that
some variable reduced-cost updates would become unrepresentable, the whole EPT
is abandoned and those variables are marked `rounding_zero`. Other accepted
update failures are treated as bugs.

## 12. Reduced-Cost Fixing

When an upper bound is available, the solver performs reduced-cost fixing:

- if the current lower bound plus the cost of assigning a variable a given
  value already reaches the upper bound, that value is forbidden
- the opposite value is recorded as fixed

Those fixings become part of the root closure before subsequent VAC passes.

Algorithmically, they also tighten the current bounds used by EPT step sizing
and application. They do not remove literals from the symbolic direction; they
change how those literals are interpreted when computing the effective RHS of
the restricted problem.

## 13. What Most Distinguishes the Implemented Solver

Relative to a simple “VAC for linear rows” description, the implemented solver
is characterized by four algorithmic choices:

1. Boolean variables are kept in the original signed-variable formulation:
   negative coefficients are allowed, and there is no explicit complement
   variable machinery.
2. Root bound propagation is part of the solving loop and is rerun when the
   reduced-cost-fixed set grows.
3. Conflict analysis uses clausal reasons rather than full residual rows.
4. Arithmetic representability failures on variable updates are handled by
   abandoning the EPT and suppressing the offending variables via
   `rounding_zero`.

Those are the main algorithmic facts that matter when reading the current
codebase.
