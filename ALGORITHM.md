# VAC-LP: Implemented Algorithm

This document describes the algorithm that is actually implemented in the
current solver. It is intentionally higher-level than `PLAN.md`: it focuses on
the maintained mathematical objects, the solving loop, and the main
algorithmic choices that materially affect behavior.

## 1. Scope

The solver computes a feasible dual bound for a 0/1 linear program by combining:

- F∅IC-style single-constraint dual improvements
- VAC-style virtual fixing
- bound propagation
- LP-based propagation on individual constraints
- CDCL-style conflict analysis
- EPT updates along derived directions

It is a bounder, not a general LP optimizer. The maintained dual is always
intended to stay feasible, but the resulting lower bound need not be optimal.

## 2. Normalized Problem

The parser accepts LP-style input but normalizes it to the solver’s intended
domain:

- user variables are treated as Boolean variables
- the `Bounds` section is interpreted as a restriction of the Boolean domain
- repeated bounds are intersected
- obviously incompatible bounds are rejected
- all user variables end up with explicit `0 <= x <= 1`-style constraints in
  the normalized model

This is important because the solver relies on Boolean structure, especially
when it reasons through complements.

## 3. Internal Variables and Slacks

Every inequality

`sum_j a_ij x_j >= b_i`

is handled internally as

`sum_j a_ij x_j - s_i = b_i`

with an explicit nonnegative slack variable `s_i`.

These slacks are part of the internal problem seen by propagation, conflict
analysis, and EPT computation. They are not Boolean variables:

- `s_i` is continuous and constrained only by `s_i >= 0`
- `s_i` has no complement literal
- `s_i` can appear in a derived direction through its slack coefficient
- a positive slack coefficient in a direction produces a hard cap on the EPT
  step size

So the internal problem consists of:

- Boolean variables coming from the original model
- one nonnegative slack for each inequality
- any additional Boolean variables created by slack decomposition

Only the Boolean variables participate in the `x/xbar` complement invariant.

Every real Boolean variable is represented internally by two 0/1 variables:

- `x`
- `xbar`

linked by an explicit equality:

`x + xbar = 1`

This is a solver invariant, not a parser-only convention.

Consequences:

- complement reasoning is represented explicitly in the constraint system
- conflict analysis can resolve through complement equalities, instead of doing
  ad hoc algebraic substitution
- reduced-cost queries for a public variable must be interpreted as the cost of
  a full Boolean assignment, not the cost of one internal bit in isolation

Slack variables are different:

- ordinary inequality slacks are explicit internal nonnegative variables, but
  not Boolean variables
- they do not get complements
- optional unary slack decompositions introduce new Boolean variables, and
  those Boolean variables do get complements like any other Boolean variable

## 4. Dual State

The solver maintains:

- a lower bound `delta_zero`
- signed reduced costs for internal 0/1 variables
- one multiplier per constraint (original or implied, e.g. complement
  rows, slack decomposition rows)

For a Boolean variable represented as `(x, xbar)`, the meaningful assignment
costs are the aggregated ones:

- `real_rc0(x) = rc0(x) + rc1(xbar)`
- `real_rc1(x) = rc1(x) + rc0(xbar)`

and symmetrically for `xbar`.

These aggregated assignment costs matter in two places:

- public reduced-cost reporting
- internal breakpoint logic in conflict analysis and step-size computation

The solver also performs explicit dual verification in checked configurations,
so latent dual inconsistencies fail immediately instead of silently propagating.

## 4.1 Arithmetic Model

The solver uses exact rational arithmetic throughout the algorithm.

This has two algorithmic consequences:

- step sizes and lower-bound increments are exact rational quantities
- tie-breaking and breakpoint comparisons are not subject to floating-point
  drift

However, the implementation still uses bounded integer storage for rational
numerators and denominators, so arithmetic is exact only within that range.

The implemented policy is:

- computations that construct candidate deductions or candidate resolution
  steps use checked arithmetic
- if a candidate derivation cannot be represented safely, that derivation is
  abandoned
- if a step size has already been accepted and applying it would make some
  Boolean-variable reduced costs unrepresentable, the EPT is abandoned and the
  offending variables are marked `rounding_zero`
- if a step size has already been accepted and the failure comes from a
  non-variable part of the update, or from a zero hard cap induced by an
  inequality slack, that is treated as an internal algorithm bug

So the solver is conservative when exploring possible inferences, and
selectively conservative even after a step is chosen: variable-side
representability failures are converted into suppression, while slack-side or
global update failures are treated as bugs.

There is no separate underflow notion in the floating-point sense. The relevant
failure mode is arithmetic overflow in exact rational operations, or a
candidate step becoming effectively zero because all relevant breakpoints are
already exhausted.

One explicit suppression mechanism is part of the current algorithm:

- `rounding_zero` for Boolean variables

Its meaning is:

- an attempted EPT found a positive step `k`
- but applying that step would make the reduced cost of some Boolean variable
  unrepresentable in the solver’s exact-rational-with-`i64` model
- the EPT is therefore abandoned
- those offending variables are marked `rounding_zero`

While `rounding_zero(j)` is set, variable `j` is ignored by the virtual phase
and by conflict analysis for the remainder of the current `theta` pass. The
flag is cleared when `theta` decreases, and all such flags are also cleared
when the current `solve()` call finishes.

This is the implemented progress device for arithmetic representability
failures.

## 5. High-Level Solve Loop

The implemented loop is:

1. Build the current set of reduced-cost fixings from the active upper bound.
2. Run a root bound-propagation closure.
3. Run F∅IC preprocessing.
4. Repeat VAC passes over a decreasing `theta`.

### 5.1 Root Bound Closure

The solver performs pure bound propagation:

- once before F∅IC
- then again before a virtual phase whenever the reduced-cost-fixed set has
  grown since the last root closure

This propagation is trail-based and reason-preserving. It is not itself a dual
update. Its role is to expose root implications and root conflicts early,
before the VAC virtual phase explores avoidable states.

### 5.2 F∅IC Preprocessing

Before the VAC loop, the solver applies single-constraint dual improvements in
the style of F∅IC:

- each constraint is examined independently
- the corresponding continuous knapsack relaxation is solved
- when an improving EPT exists, the dual is updated and the lower bound rises

This is the zero-context strengthening phase before multi-constraint VAC starts.

### 5.3 VAC Theta Loop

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

This preserves geometric decay while skipping over empty regions where no new
virtual fixing could happen.

## 6. Propagation

Propagation on a constraint has two logically distinct parts.

### 6.1 Bound Propagation

The solver first substitutes trail-fixed variables into the row and computes:

- whether the row is already impossible
- whether a Boolean variable is forced by simple residual reasoning

For inequalities this detects undershoot. For equalities it also detects
overshoot.

### 6.2 LP-Based Propagation

If simple bound propagation does not finish the row, the solver solves the
single-row knapsack relaxation induced by the current trail:

- inequality rows use the row slack price
- equality rows behave like an infinite slack price

This can produce:

- more forced literals
- an LP-dual conflict, meaning the row multiplier should increase beyond the
  current slack price

## 7. Reasons Are Clausal

Propagation reasons are not treated as the full residual row blindly.

For a propagated literal, the solver marks only the fixed literals that were
actually necessary to cause the propagation or the conflict. This “clausal
reason” idea is important:

- conflict analysis resolves only through literals that genuinely caused the
  propagation
- fixed literals that were irrelevant to the propagation are not allowed to
  pollute the derived direction

This is one of the main differences between the implemented algorithm and a
naive linear-resolution scheme.

## 8. Conflict Analysis

Conflict analysis starts from a conflicting row and derives an improving
direction by walking backward on the trail.

Important implemented choices:

- reduced-cost-fixed variables are treated as constants
- propagated variables are resolved through their reason row
- virtual decisions are resolved through the explicit complement equality
  `x + xbar = 1`
- equalities contribute signed resolution weights
- inequalities contribute slack-direction coefficients

The result is a sparse direction containing:

- variable coefficients
- inequality-slack coefficients
- equality weights
- a positive RHS

That direction is the object used by the EPT step-size computation.

## 9. EPT Step Size

Given a direction, the solver computes the maximal improving step by combining:

- hard caps from inequality slack multipliers
- variable breakpoints from exhausted reduced costs

The key point after the introduction of explicit complements is that variable
breakpoints are computed from semantic assignment costs, not raw internal
`rc0/rc1` values. A complement literal therefore shares the correct breakpoint
with its associated Boolean assignment.

The step-size logic can return:

- a positive step
- discard, if the best step is effectively zero
- infeasible, if the direction remains improving without any finite cap

### 9.1 Zero-Step Slack Hard Caps

If an inequality slack imposes a hard cap `k <= rc_slack / d` with:

- `d > 0`, and
- `rc_slack = 0`,

then the cap is `k = 0`.

In the current algorithm this is treated as a bug, not as a suppressible
zero-progress case. The intended invariant is that such a direction should not
be produced by the maintained dual/conflict-analysis pipeline.

So there is no slack analogue of `rounding_zero` in the current solver. A
zero-step slack bottleneck is asserted rather than memoized.

## 10. Applying an EPT

Applying a step updates:

- internal variable reduced costs
- inequality slack multipliers
- equality multipliers
- the global lower bound

All arithmetic is checked before state is mutated. Overflow is treated as an
algorithm bug only for non-variable failures.

If the only problem is that some variable reduced-cost updates would become
unrepresentable, the whole EPT is abandoned and those variables are marked
`rounding_zero`. So EPT application is not “panic on any overflow”; it is
“abandon and suppress” for variable-side representability failures, and
“panic” for the rest.

## 11. Reduced-Cost Fixing

When an upper bound is available, the solver performs reduced-cost fixing:

- if the current lower bound plus the cost of assigning a variable a given value
  already reaches the upper bound, that value is forbidden
- the opposite value is recorded as fixed

Those fixings become part of the root closure before subsequent VAC passes.

## 12. What Most Distinguishes the Implemented Solver

Relative to a simple “VAC for linear rows” description, the implemented solver
is characterized by four algorithmic choices:

1. Boolean variables are modeled with explicit complements and explicit
   complement equalities.
2. Root bound propagation is part of the solving loop and is rerun when the
   RC-fixed set grows.
3. Conflict analysis uses clausal reasons rather than full residual rows.
4. Complement-aware reduced costs are used for semantic assignment pricing and
   breakpoint computation.

Those four choices are the main reason the current solver behaves differently
from the early plan in `PLAN.md`.
