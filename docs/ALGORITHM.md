# VAC-LP: Implemented Algorithm

This document describes the algorithm that is actually implemented in the
current solver. It focuses on the mathematical objects the solver maintains,
the solving loop, and the choices that materially affect behavior.

## 1. Scope

The solver computes a lower bound for a 0/1 linear program by combining:

- F∅IC-style single-constraint dual improvements
- VAC-style virtual fixing
- root and in-loop bound propagation
- single-row LP propagation
- CDCL-style conflict analysis
- EPT updates along derived directions

It is a bounder, not a general LP optimizer. Pure EPT updates maintain an LP
dual bound. Bound-consistency forcing additionally uses the Boolean domain and
can bank an integer-valid improvement above the LP relaxation optimum. The
general guarantee is therefore `delta_zero <= IP_opt`, not necessarily
`delta_zero <= LP_opt`.

Objective coefficients of either sign are accepted; a negative coefficient is
handled by a constant shift into an all-non-negative objective (Section 5.3).

## 2. Normalized Boolean Problem

The library parser accepts LP-style input only when every variable has explicit
lower and upper bounds within the solver’s intended domain. The command-line
interface can normalize missing or wider bounds when `--clamp` is passed:

- user variables are treated as Boolean
- the `Bounds` section is interpreted as a restriction of the Boolean domain
- repeated bounds are intersected
- incompatible bounds are rejected
- every accepted user variable ends up with a Boolean domain

So the solver works on a Boolean model, not on an unrestricted LP.

The `[0, 1]` domain is never materialized as matrix rows. Every routine that
reads a column — propagation slacks, the knapsack, step sizing — has the
Boolean domain built into its arithmetic, so a row asserting it would be
redundant. Rows implied by the unit box (`x >= 0`, `-x >= -1`, or looser),
when written by the caller, are recognized and ignored: they keep their public
ID and report a zero dual multiplier. The LP and WCSP readers do not produce
them: a bound within `[0, 1]` adds no row (`ModelBuilder::build_without_domain_rows`).
Tighter single-variable rows remain ordinary constraints.

This is why the working matrix can be much smaller than the model as written:
on a MaxSAT-derived instance the two domain rows per column would otherwise be
the majority of all rows.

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

The slack's reduced cost is the row's multiplier `rc_slack[i]`. Inside a theta
level the slack is therefore thresholded like any other variable (§7.1): each
unit by which the row is over-satisfied costs `rc_slack[i]`, so a row priced
at or above `theta / (u+1)` may be exceeded by at most `u` units.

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

This is a statement about *constraint-row and direction* coefficients. A
negative *objective* coefficient is handled separately, by a constant shift in
cost space rather than a complement variable in the matrix; see Section 5.3.

## 5. Dual State

The solver maintains:

- a lower bound `delta_zero`
- signed reduced costs for Boolean variables
- one multiplier per constraint
- one derived unit row and multiplier per fixed variable

The derived row is `-x_j >= 0` for a variable fixed to 0 and `x_j >= 1` for a
variable fixed to 1. These rows are kept out of the propagation matrix but are
first-class rows in the maintained and exported dual certificate. Consequently,
`delta_zero` is exactly the value of the complete certificate after every
accepted projection, including when bound consistency banks an integer gain.

Signed reduced costs use the standard compressed form:

- `rc0(j) = max(rc_signed(j), 0)`
- `rc1(j) = max(-rc_signed(j), 0)`

So the cost of assigning a Boolean variable is read directly from `rc0/rc1`.
There is no second layer of complement-aware assignment pricing.

The solver also contains explicit dual verification, so latent dual
inconsistencies fail immediately instead of silently propagating.

## 5.1 Arithmetic Model

The scalar backend is selected at compile time:

- the default backend is an exact dyadic value `base * 2^exp`
- `--no-default-features` selects the exact `Ratio<i64>` reference backend

Neither backend uses floating-point arithmetic or silently rounds scalar
operations. A dyadic operation fails when its exact result is not dyadic; a
rational operation fails when the bounded numerator or denominator cannot
represent the result. The one use of floating point is to *order* breakpoints
(§10.1), and only where the order it gives is provably the exact one. Step
breakpoints are kept as exact quotients of backend values and divided only for
the step the sweep chooses, which becomes an exact `Ratio<i64>`. Before applying
a step, the dyadic backend may round the positive step downward to a
representable dyadic value, preserving feasibility (§10.2).

The implemented policy is:

- candidate deductions and candidate resolution steps use checked arithmetic
- if a candidate derivation cannot be represented safely, it is abandoned
- if a positive EPT step has been chosen but applying it would make some
  variable reduced costs unrepresentable, the EPT is abandoned and the
  introducing constraints are blocked for the current `theta` level; the
  offending variables are also recorded as `rounding_zero`
- if the accepted step fails in a non-variable update, or if a slack hard cap
  forces `k = 0`, that is treated as an internal algorithm bug
- division has no infix form: it is the one operation whose exact result
  routinely escapes a backend, so every quotient is taken through checked
  arithmetic and every caller has a defined answer for a quotient the backend
  cannot represent
- a breakpoint carries a slope delta and so cannot be left out of the sweep.
  The dyadic backend keeps each breakpoint as an undivided pair, which always
  exists; the `Ratio<i64>` backend divides, and a quotient of two representable
  operands need not be representable, so there a breakpoint that cannot be
  formed discards the direction. On either backend a chosen step whose exact
  value escapes `Ratio<i64>` discards the direction
- the gain function is concave — every breakpoint delta is negative — so the
  sweep reads the optimum off the last breakpoint at which the slope was still
  positive. That is the optimum only if the slope started positive: a direction
  whose slope is already non-positive at `k = 0` has its optimum there, and is
  discarded rather than stepped along. Conflict analysis will not offer such a
  direction (§9.3), but the sweep checks its own precondition rather than
  relying on that
- the sweep's running slope accumulates one sum per direction term, so it is the
  one quantity that reaches the representable limit by accumulation rather than
  from a single extreme operand. It is summed in the backend while the sums fit,
  and from the first sum that does not, in `Ratio<i64>` over i128 intermediates
  so that a sum which reduces back into range is kept; a sum that genuinely
  escapes `Ratio<i64>` discards the direction

There is no floating-point-style underflow notion. The relevant failure modes
are integer overflow and backend representability.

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

## 5.3 Objective Sign and the Shifted Objective

Objective coefficients of either sign are accepted, but the dual state is
maintained over a *shifted* objective in which every coefficient is
non-negative. A negative coefficient `obj[j] = -a` (with `a > 0`) is read as a
non-negative cost `a` on the `x_j = 0` side, using the identity

`obj[j] x_j = min(obj[j], 0) + |min(obj[j], 0)| xbar_j`.

The constant `min(obj[j], 0)` is collected across all columns, and the
non-negative remainder is what the signed reduced costs price. So `delta_zero`
accumulates in the shifted space — raised by `sum_j |min(obj[j], 0)|` — and
every reported bound is shifted back down by the constant

`sum_j min(obj[j], 0)` (a non-positive number).

This is a cost-space reinterpretation only. It introduces no complement variable
and no complement row into the working model, and it changes no constraint row:
directions still carry signed coefficients on the original variables (Section 4).

Reduced-cost fixing (Section 12) compares the shifted `delta_zero` against a
correspondingly shifted ceiling

`ub' = ub - sum_j min(obj[j], 0)`,

not the raw incumbent upper bound; comparing a shifted `delta_zero` against the
raw `ub` would over-fix. For a non-negative objective the shift is zero and
`ub' = ub`, so this is a no-op there. Because existing fixings were validated
against the current ceiling, the incremental API refuses a new negative-objective
column once reduced-cost fixing has begun.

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

The closure does not need domain rows in the working model: propagation bounds
each column by its Boolean domain directly.

### 6.2 F∅IC Preprocessing

Before the VAC loop, each propagator family that owns rows makes one pass of
its own dual improvements (§7.4; for tables, directional arc consistency,
§7.5). The solver then applies single-constraint dual improvements in the style
of F∅IC:

- each constraint's continuous knapsack relaxation is solved, except on a row
  whose free columns all have zero reduced cost and whose multiplier cannot be
  lowered (an equality, or a zero slack reduced cost): there the row's dual is
  `t·R − max(t, 0)·W` with `0 ≤ R ≤ W` for a feasible row, and no step gains
- when an improving EPT exists, the dual is updated and the lower bound rises
- each row is an instance on the propagation queue, at a level above every
  propagating family; every row is scheduled once, in `ConstraintId` order
- a step that raises the bound by more than the tolerance (§6.4) schedules the
  rows sharing a column with its row; the phase ends when the queue is empty

A row's step depends only on the reduced costs of its columns, its own
multiplier and the root closure, so no other row can enable it. Reduced-cost
fixing does not either: it changes no reduced cost. The step is maximal — the
row's knapsack admits no further step afterwards — so a row does not schedule
itself. A round is the rows scheduled when the previous one ended; the first is
the sweep over all rows. After each round that raised the bound, the
reduced-cost fixing test runs over every column, since a higher bound can make a
column fixable without its own reduced cost changing.

With an upper bound, the columns F∅IC fixes by reduced cost extend the root
bound-consistency closure (§7.1), and the literals it forces are priced as the
initial closure's are. Each new closure literal is a constant of every row
containing it, so F∅IC resumes on those rows. The alternation repeats until
F∅IC fixes no new column.

This is the zero-context strengthening phase before multi-constraint VAC
starts.

### 6.3 VAC Theta Loop

For a fixed `theta`, the solver:

1. starts from the current root closure
2. virtually fixes variables whose active reduced cost is at least `theta`,
   and bounds each priced inequality's slack the same way (§7.1)
3. propagates consequences; see Section 7
4. if a conflict is found, extracts a direction; see Sections 8 and 9
5. computes the best EPT step along that direction; see Section 10
6. applies the step, updates the lower bound, and repeats; see Section 11

If a `theta` level produces no improvement, `theta` is decreased and
`rounding_zero` is reset. Concretely, the next `theta` is the smaller of:

- `theta / 2`
- the largest reduced cost still strictly below the current `theta`

The halving is only the accelerator, and a backend need not be able to
represent it: a value at the bottom of the dyadic exponent range has no
representable half, whatever its magnitude. The second rule alone already
decreases `theta` strictly, so it is used on its own when the halving is not
representable.

**Lowering θ.** The virtual seeds of step 2 are kept as a base: rebuilt from
every column when the root closure changes, and patched for the columns a step
changed. Lowering θ only adds seeds, since a column at or above the old
threshold is at or above the new one, so the base follows θ down by a patch as
well. Columns are bucketed by `⌊log2 |rc|⌋` (`src/vac/buckets.rs`), the bucket
of a column moved when a step changes its reduced cost. The largest reduced
cost below θ is read from the buckets downward from θ's, and the new seeds are
the columns of the buckets between the two thresholds whose magnitude lies in
`[θ_new, θ_old)`, plus the ones `rounding_zero` kept out. The family bases
(§7.4) are patched for those seeds and their lists put in the order a rebuild
gives them, so the levels and steps are those of a rebuild. Raising θ (a
restart or a perturbation of the dual solution) still rebuilds.
`ScheduleOptions::theta_buckets` (`--no-theta-buckets`) rebuilds at every
level, for measurement.

### 6.4 Convergence Tolerance

The loop stops when `theta` falls to the configured tolerance, and also when a
step or a whole `theta` level gains no more bound than it. The default is
`2^-20` (`vac::DEFAULT_TOLERANCE`), settable through `Solver::set_tolerance`.

A step that gains *nothing* does not stop the loop. That is a different
situation with its own answer: `theta` is still too coarse to fix anything, and
the schedule lowers it and tries again. Only a step that moved the bound a
little says the bound is converging.

The rule matters more than the constant. `delta_zero` approaches the optimum
from below, and when that optimum is a rational the backend cannot represent,
the approach is an infinite series — each step exactly representable, each
partial sum exactly representable, each one consuming one more bit of a bounded
significand. Left alone, an exact backend walks that series until it runs out of
significand and the next operation on `delta_zero` has nowhere to go. The
tolerance ends the walk while there is still room, and gives up only bound that
was never going to arrive: the result is consumed as `ceil(delta_zero)`, which
a final `2^-20` cannot change unless it crosses an integer, and a step gaining
that little is not about to cross one.

Stopping early only forgoes improvement. The bound remains a valid lower bound
at any tolerance, and the dual that certifies it remains feasible — it is simply
a less optimal dual.

### 6.5 A Bound Past the Objective's Range

No 0/1 point has an objective above `U = Σ_j max(c_j, 0)`, so a lower bound
above `U` proves that none is feasible. Internally this is `δ_∅ > Σ_j |c_j|`
(§5.3). F∅IC tests it after each row step that raises the bound, and the VAC
loop at the start of every pass, which follows each step; either stops with
`InfeasibilitySource::ObjectiveBox`.

The test matters when the LP relaxation is infeasible and nothing else ends
the solve. Neither propagation nor the upper bound can stop it in `--pure-lp`,
and the dual is then unbounded: F∅IC's coordinate ascent raises the bound
without limit, typically cycling through the same rows with a fixed gain per
cycle, so it would otherwise run to the tick budget. A dual that approaches a
finite value below `U` instead still does (NOTEBOOK.md, "Stopping at the
objective's range").

### 6.6 Directions from the Restricted LP

Off by default (`--oracle-directions`; `OracleOptions`, `src/vac/oracle.rs`).
At a `theta` level's fixpoint, propagation finds no conflict in the problem
restricted by `theta`:

- each column whose reduced cost is at least `theta` is fixed at its cheap
  value, and the crisp closure is fixed;
- each inequality may exceed its right-hand side by its `≤`-side allowance
  (§7.1), and an inequality without a `≤` side by any amount.

Propagation is incomplete, so this restricted LP can still be infeasible. A
Farkas certificate of its infeasibility is a non-negative combination of rows
(a negative weight only on a row with a `≤` side, or an equality) that no
point of the restricted box satisfies: exactly what conflict analysis (§9)
builds. The oracle finds one with a floating-point solver and hands it to the
usual step computation (§10) as a direction.

**The restricted LP.** Fixed columns are substituted out; the free columns
keep the box `[0, 1]`. A row becomes `lower ≤ a·x ≤ upper` over the free
columns: `lower` is its right-hand side less the fixed columns' share, and
`upper` is `lower` plus the allowance (`+∞` without a `≤` side, `lower` on an
equality). A row the box satisfies whatever the free columns do is left out.
Learned rows (§9.5) are in the matrix the oracle reads, so with learning on,
the restricted LP includes them.

**Two backends** (`--oracle-backend`) give a certificate as one weight per
row:

- **`highs`** (cargo feature `highs`): HiGHS's dual simplex on the restricted
  LP, single thread; on infeasibility its Farkas ray. The ray's sign convention
  is HiGHS's, so both signs are tried. Optionally the certificate of least L1
  norm (a second LP) or of an irreducible infeasible subset
  (`--oracle-certificate`).
- **`least-squares`** (no LP solver; `src/vac/lsq.rs`): with a slack
  `s_r ∈ [0, upper_r − lower_r]` per row, minimise `‖W (lower + s − A x)‖²`
  over `x ∈ [0, 1]^F` and the slacks, `W` the diagonal of row weights
  `1/‖a_r‖` (`--oracle-lsq-unscaled`: 1). A zero minimum means the restricted
  LP is feasible. Otherwise the residual `R` at the minimiser separates `W·lower`
  from the image of the box (projection theorem), so `W R` is a certificate,
  the one of least norm in the metric `W`: the steepest-ascent direction of
  the Lagrangian dual over the columns within `theta` of a tie. A row without a
  `≤` side has an unbounded slack, which absorbs any negative residual, so the
  signs come out as the step computation needs them.

  The minimisation is approximate: projected coordinate descent, one exact
  minimisation per free column along its coordinate (clamped to `[0, 1]`),
  then one per slack, per pass, with the residual updated incrementally. A
  call runs `--oracle-lsq-passes` passes (default 100); a residual that is
  not yet a certificate gets more passes from where it stopped, twice as many
  each time, up to `--oracle-lsq-max-passes` in all (default 100). Each call
  starts from the previous call's values of the same columns and rows
  (`--oracle-lsq-cold`: from `x = ½`, `s = 0`).

**From certificate to direction.** Either backend's weights are scaled so the
largest is `2^20`, rounded to integers, and a negative weight on an inequality
without a `≤` side is dropped. The direction is then built exactly from the
rows, and a floating-point margin test keeps it only if the best the free
columns and the allowances can do falls short of its right-hand side. The step
computation decides exactly; an inaccurate certificate costs ticks, never
soundness. The direction is an ordinary row combination taken through the
usual step, so proof logging needs nothing new (VeriPB verified the runs
checked, including steps that lower a multiplier).

**Where it runs.**

- **At each level's fixpoint** (on with the oracle; `--oracle-no-fixpoints`
  turns it off). A direction that gives no step ends the level, as no
  direction does.
- **At a stall** (`--oracle-at-stall n`, off by default): where the restarts
  would end the solve, before any perturbation of the dual solution. The
  restricted LP is tried at a ladder of thresholds, from the largest reduced
  cost down, halving, to the minimum below, each with the `≤`-side allowances
  computed at that threshold. A higher threshold than the run ended at frees
  more columns. The first direction that gives a step is taken and the
  schedule runs again from there, as after a perturbation. At most `n`
  stalls.

**Recommended with learning** (`--learn-lsq`): `--cut-mode always
--oracle-directions --oracle-backend least-squares --oracle-no-fixpoints
--oracle-at-stall 20 --oracle-lsq-stop 30,-10 --oracle-lsq-stop-first -100`,
the least-squares oracle at stalls only, with learned rows (§9.5) in the
restricted LP. The two stops end a least-squares call at pass 30 when its
distance bound shows it heading for a feasible point (ratio below −10, or −100
until a stall ladder of the solve has found a direction); on PB/MaxSAT and
evalgm they save 10–16 % of the time, bounds up more often than down
(docs/NOTEBOOK.md, "The least-squares stop at −100 before the first success,
−10 after"; `--no-oracle-lsq-stop` turns both off). On the PB and MaxSAT corpora it reaches the
bound of learning alone in about the same time, and a higher one given more
(docs/NOTEBOOK.md, "The bound against time, with learning and the
least-squares oracle"). The oracle stays off by default: without learning it
trades time for bound on the same corpora. Each flag set by `--learn-lsq`
can be overridden by a later one.

**Limits.** The oracle runs only at thresholds of at least `2^-10`
(`--oracle-min-theta`): below that, a direction gains little more than
`theta`. At most 1000 calls per solve (`--oracle-max-calls`). Its ticks may
reach at most 100 times those the rest of the solve has spent
(`--oracle-budget`); each HiGHS call gets the iteration limit, and each
least-squares call the pass count, that keeps it inside, and a call the
budget cannot pay for is skipped. The certificate's rounding, rebuild and
margin test come after the solve and are not reserved, so a call may overrun
the cap by their cost. The allowances computed for a stall's thresholds count
as the oracle's.

**Ticks.** The restriction is charged per matrix entry and column read
(`ORACLE_BUILD_ALPHA`), and each certificate's rounding per LP row
(`ORACLE_ROUND_ALPHA`), its exact rebuild per entry of the weighted rows
(`ORACLE_REBUILD_ALPHA`) and its margin test per column of the direction
(`ORACLE_MARGIN_ALPHA`). HiGHS's work cannot be metered; it is priced from the
iteration count it reports, at rates fitted to its wall time
(`docs/TICKS.md`). The least-squares backend is our own code and is charged
like the rest of the solver: setup per matrix entry, row and free column
(`LSQ_SETUP_ALPHA`), each pass the same (`LSQ_PASS_ALPHA`),
and the end of the call per free column and row (`LSQ_FINISH_ALPHA`).

Measurements: NOTEBOOK.md, from "The Farkas oracle by least squares, on the
368 stalls" to "The least-squares direction at a stall (A3)".

## 7. Propagation

Propagation on a constraint has two logically distinct parts.

### 7.1 Bound Propagation

The solver first substitutes trail-fixed variables into the row and computes:

- whether the row is already impossible
- whether a Boolean variable is forced by simple residual reasoning

For inequalities this detects undershoot. For equalities it also detects
overshoot.

Inside a theta level an inequality `a x >= b` with multiplier `p > 0` also has
a `<=` side, `a x <= b + u`, where `u` is the largest integer with `u * p <
theta` (so `u = ceil(theta / p) - 1`; `u = 0` once `p >= theta`). Exceeding the
right-hand side by `u + 1` units costs at least `theta`, and is ruled out as a
value whose reduced cost reaches `theta` is. The side is omitted when it could
not bind (`u` at least `sum_j max(a_j, 0) - b`), for rows a group propagator
owns, and at the root. The allowances are recomputed with the virtual seeds and
patched for the rows whose multiplier a step changed. The `<=` side runs like
an equality's: it detects overshoot and forces, and the two sides enqueue each
other. It is what lets the solver *lower* a multiplier: an overshoot conflict
orients the row with `sigma = -1`, so its slack coefficient is positive and caps
the step at `p / |lambda|`, which is how the step prices the multiplier down.
The step itself is the ordinary LP step (§10), computed from `b`, not `b + u`.

Because the slack is read as an integer, the `<=` side can produce a conflict
the LP does not have: at `u = 0` the row `2x + 2y >= 1` becomes `2x + 2y = 1`,
which no 0/1 point satisfies. Such a conflict yields no improving direction; see
§9.4 for how the loop recovers.

Each side of a row is its own propagator. One side of a row over 0/1
variables reaches its fixpoint in one scan: a forcing on the `>=` side puts the
variable at the value that achieves the maximum left-hand side, which leaves
every other forcing test unchanged, and symmetrically for `<=`. What remains
between the sides of an equality is alternation — a `>=` forcing raises the
minimum left-hand side that the `<=` side tests — and the queue carries it: the
`>=` side of an equality enqueues its `<=` side after it runs, and a `<=` side
that forced something enqueues the `>=` side. Each call records its own trail
position as the cutoff of its reasons, so a variable one side forces from a
fixing made by the other side has a reason that conflict analysis can resolve
against (fixture `ca-alternating-reason-loop.lp`). The combined step of §7.2
scans both sides from the row's entry state.

**Clauses** (input inequalities with unit coefficients and degree 1) are not
propagated by running sums but by two watched literals (`src/clauses.rs`;
`--no-watched-clauses` turns this off). A clause watches two literals that are
not false; only a watched literal made false wakes it, and the watch moves to
another literal that is not false or, when none is left, the other one is
forced. Literals made true and rollbacks cost nothing. The `<=` side, at most
`1 + u` literals true, reacts to literals made true, so it is counted: the
clauses with a finite allowance are indexed by literal and checked at the start
of a pass, and each literal made true rechecks those that contain it. The index
is kept across passes, rebuilt when θ moves or the base is rebuilt, and
otherwise extended by the clauses a step gives an allowance. The start check
reads only the clauses that can deduce something, in the order a check of all
of them would: those that may hold `1 + u` true literals under the base, and
those holding a literal made true since. Its
forcings are of kind `Bound`, as for the `<=` side of any row. A learned row's
slack form reads the running sums of its rows, so a clause it reads is released
to the linear rows for the rest of the solve.

The clauses are stored as one array of literals, clause after clause. The
family lives for one solve, during which the root closure only grows, so the
array is compacted over it: literals false at the root are deleted, and a
clause satisfied at the root gets no watches. If its multiplier is 0 as well,
it loses all its literals: its `>=` side never propagates, so it never enters
a conflict or a direction (the Farkas oracle leaves such a row out of its LP),
and its multiplier, hence its `<=` side, stays 0. A dual put back by
perturbation is the one exception, counted as `inert_revived`; such a clause
then goes unpropagated. The compaction is one sweep over the array, run with a
base rebuild once the occurrences of the variables the root closure fixed since
the last one reach an eighth of the array, a bound on what it would remove.
The knapsack level (`--knapsack`)
does not see clauses the family owns. The watches gain no bound on their own;
they change the order of propagation, hence the fixpoint, and make an
iteration cheaper (NOTEBOOK.md, "Watched clauses").

### 7.2 LP-Based Propagation

If simple bound propagation does not finish the row, the solver solves the
single-row knapsack relaxation induced by the current trail. Its item costs are
the reduced costs, which are net of every multiplier including the row's own,
so its LP dual is a *change* `t` to the row's multiplier `p`: free for an
equality, `t >= -p` for an inequality (the slack's reduced cost is `p`). The
optimal changes form an interval `[lo, hi]` — `lo` the ratio of the split item,
`hi` the next ratio when the fill is exact and the split ratio otherwise — and
the solver returns the point of it nearest zero.

This can produce:

- more forced literals: `x = 1` in every optimum iff `c - hi*w < 0`, and `x = 0`
  iff `c - lo*w > 0` (strict complementarity), so the forcings are exactly the
  literals every optimum of the row's LP fixes, whatever the order of ties
- an LP-dual conflict, meaning the row multiplier should increase: a positive
  step

Inside a theta level the two outcomes are gated separately, because they carry
different obligations. A forcing is integer reasoning that lands on the trail
as a conflict-analysis reason, and is admitted only when the knapsack's step
exceeds theta. A conflict only raises a multiplier, which is dual ascent and
cannot take the bound past the LP optimum, so it is admitted whenever the row
banks a threshold's worth of bound: the dual is a price *per unit of coverage*,
and the bound an elementary projection on the row banks is that price times the
row's reduced right-hand side. Gating the conflict on the price alone hides
every row whose price is below theta and whose reduced right-hand side is
large — a row
reduced to `x_1 + ... + x_10 >= 9` whose literals each cost `theta/2` banks
`4.5*theta` at a price of `theta/2`. Rows whose reduced right-hand side is not
positive are excluded from the product test; conflict analysis derives a non-positive
margin from them.

The step is off by default and switched on with
`Solver::set_knapsack_propagation` or `--knapsack`. Off, bound consistency is
the only propagator. No
deduction is lost outright — a row the knapsack would have priced above the
threshold fails bound consistency once theta has fallen far enough to fix its
cheap literals away — but the deferral changes where the loop converges, in
both directions.
Its gain no longer pays for its cost: on PB25, MaxSAT 2024, MSE18 and the
WCSP corpus it raises few bounds and costs about a tenth of the wall time
(NOTEBOOK.md, "The knapsack step on the cluster corpora").

The greedy fill reads the row in order of ratio but stops at the split, and
what it decides — which literals lie below the split, the dual read off the
interval between the chosen and unchosen ratios — does not depend on the order
of those it passed. A row of more than 64 literals whose reduced right-hand side
is below 8 (with integer weights, the fill ends within that many literals)
therefore has only its 8 smallest ratios selected and sorted, and the rest is
sorted only if the scan reads past them. A set-covering row stops after one or
two literals, so it costs a selection instead of a sort.

A longer row with a larger right-hand side is ordered by weighted selection, the
linear-time continuous knapsack algorithm the breakpoint sweep uses (§10.1): it
splits the literals at the median of `f64` approximations of their ratios, sums
the lower half's weights, and keeps the half in which the fill reaches the
right-hand side, until 32 or fewer remain. The weights are integers, so the sums
are exact and only the order is approximate; the window is widened, as in the
sweep, by every literal within 16 ulps of one inside it, and then sorted
exactly. The literals below the window are all taken whole, and those above it
lie past the split, so neither needs a sort unless the scan reads on. Two cases
the sweep's steps rarely present are common in rows: a row whose ratios are all
equal is already in order and is detected by one exact pass before any
partitioning; and a split inside a long run of equal ratios widens the window
over the whole run, so a window of more than 64 is finished by a three-way
partition on exact ratios instead, which stops once the fill lands among the
literals equal to the pivot.

Ties at the split may fall in a different order than a whole sort would put
them. Neither the interval `[lo, hi]` nor the forcings read from it depend on
that order: a linear pass after the split sums the weight up to it, ties
included, and finds the next ratio (NOTEBOOK.md, "The Farkas oracle LP at the
fixpoint, and the knapsack's dual as a step").

The dual is kept as an exact fraction `c/w` of the split literal's cost and
weight, and prices are compared by cross-multiplication wherever the quotient
is not representable, so a split ratio that is not dyadic (`−2/3`) is still the
exact dual: the forcings take their signs from `c_k·w − c·w_k`, not from a
rounded value. Only the step returned is materialized, rounded toward zero to
a dyadic when it is not one. Every reader takes it from below — a conflict needs
it positive, a forcing needs it above theta, and F∅IC steps the multiplier by it
when it is positive — so the rounding can lose a deduction but never claims one
that is not there.

A sort-free pre-pass skips the whole step for a row that cannot deduce
anything. The greedy fill takes items in ratio order, so when the free literals
that cost nothing already cover the reduced right-hand side it never reaches a
positively
priced item: the split ratio, and so the step, is at most zero, and neither the
conflict test nor the forcing gate can fire, whatever the row's multiplier and
on equality rows as well. Outside a theta level the forcing gate is open, so the
pre-pass does not apply there.

The same condition is also tested *before* a row joins the knapsack queue, in
O(1) and without reading the row. Bound consistency maintains the row's reduced
right-hand side and the most negative contribution its unfixed literals can
make, so their difference gives the coverage the row still requires; a row that
requires none, or all of whose literals are fixed, cannot deduce and is not
offered. Where coverage is
still required the test consults a witness recorded by the pre-pass — the
position of one free zero-cost literal whose weight alone covered the
requirement — and re-checks in O(1) that it is still free, still zero-cost and
still wide enough. So a row is filtered from its second offer onward, and no row
is ever scanned twice for this.

The filter is conservative in the only direction that matters: it may offer a
row that the pre-pass then rejects, but it never withholds one that could
deduce. Within a propagation pass the reduced costs and theta are fixed, so only
the trail moves, and every fixing enqueues the other rows containing that
variable — a row that becomes able to deduce is always re-offered.

Across passes the reduced costs do move, so a pass starts by scheduling, in
row order, every row that holds a virtual seed and every row not known to be
quiet. A row is quiet when it last ran with nothing but root-closure literals
fixed in it and deduced nothing, and nothing it reads has changed since: an
elementary projection makes the rows of the variables and multipliers it
changed not quiet, and growing the root closure makes every row not quiet.
A refold keeps them: folding out a fixed variable changes neither side of a
row's activity range. The test "nothing but root-closure literals fixed" compares that range,
`lhs_max − lhs_min`, with the root closure's. Fixing a variable only shrinks the
range, so it is equal exactly when both sides are, and the test reads one
array of the root state rather than two. A row is quiet for its knapsack only when the
knapsack is inert at every theta (a step of zero, a fully fixed row, or a
witness that still holds), so a change of theta keeps it. Root-closure literals are not seeds, so a row
is scheduled the same way whether the closure is folded out of it or
substituted out of the instance.

Bound consistency reads only bounds, so its quietness is kept apart: it
survives projections, changes of theta and refolds, and is lost only when the
root closure grows. Rows added to the instance (learned rows, say) start out
not quiet. A row without a seed whose bound consistency is quiet is offered to
its knapsack alone, and only once the pass drains its queue without a conflict:
most passes end in a conflict at bound consistency, which leaves such an offer
unused. It is not made at all when the row's cached witness (above) still
proves the knapsack inert; that row is then quiet.

All of the knapsack's half applies only with the step on (`--knapsack`). In
the default configuration every row's knapsack is quiet, a projection wakes
nothing, and the scan schedules a row for its seeds, its `≤` side or its bound
consistency alone.

The quiet sets can be ignored (`Solver::set_quiet_rows`, `--no-quiet-rows`):
they are still kept, but every row is scheduled every pass. That is not
neutral, since a row the scan queues runs earlier than a fixing in it would
have queued it, and the trajectory can change. It is a check: debug builds
assert that a row the sets call quiet, run without a seed, with nothing but
closure literals fixed in it and no bound on its slack, deduces nothing.

The scan does not visit every row. It walks, a 64-row word at a time, the
union of three bit sets: rows that may not be quiet (a row enters when it is
made not quiet or added, and leaves when the scan finds it quiet), rows with a
`≤` side inside the current theta level, and the rows holding a seed. Its cost
follows the rows that need work, not the instance.

Pure-LP mode has no root closure, so the rows that hold a literal some row
forces on the empty trail never run with nothing fixed and would never become
quiet. There bound consistency is scheduled instead by the exact test on the
empty trail: a row whose `≥` side is not redundant there, or that holds a seed.
Such a row stays in the set the scan visits.

The rows holding a seed are kept with the seed base: a count of seeds per folded
row, adjusted along a seed's column when it enters or leaves the base, and the
set of rows where the count is nonzero. Seeds change only at a rebuild of the
base and at the projection's patch, so the scan reads the set instead of walking
the seeds' columns every pass. That walk cost about as much as the folded
matrix whenever most columns are fixed at the current theta, as in pure-LP mode
on instances with few rows.

### 7.3 Guided Replay

After a successful elementary projection, the propagated suffix is saved as a
trace of productive propagator calls. The next projection iteration executes
those propagators in the same order before returning to the ordinary FIFO
queues. Saved literals are predictions only: every assignment and conflict is
derived again by the current bound or knapsack propagator.

Replay does not stop merely because a call produces different deductions than
before. Any call that adds a literal is useful scheduling progress. It stops
after 256 consecutive calls add no literal, or after the saved trace is
exhausted; ordinary propagation then runs to its normal fixpoint. A conflict
terminates replay immediately. Batches whose saved literals are already present
require no propagator call and do not affect the unproductive-call count.

`--no-replay` (`Solver::set_replay`) turns replay off, for measurement: each
iteration then propagates from the queues alone. The fixpoint of each
propagation is the same, but the order it is reached in, and so the conflict
found and the trajectory, can differ.

**Retraction.** By default a step does not roll the trail back to the seeds.
The previous pass's trail is kept, and only the propagations the step may have
invalidated are taken off it. A propagation is invalidated when its variable's
seed changed, or when its reason row holds a changed seed or a retracted
variable, or had its `≤` allowance changed. Otherwise every entry of the row
fixed before it is still fixed to the same value under the same allowance, and
the row still forces it. The rest of the suffix stays on the trail, and the
pass starts from it: each family is told which literals were retracted and
rechecks what watched them (`begin_kept_pass`). A propagation that its family
explains itself (`explained(rule)` true) has no single reason row, and it is
always retracted.

Retraction falls back to the rollback and guided replay in four cases:
- a family that cannot undo out of order is present (tables, and the knapsack
  level);
- the base is rebuilt (a θ change);
- every allowance moved at once;
- a slack bound is on the trail.

It also falls back when retracting would cost more than replaying. The suffix
is classified before anything changes, by a read-only sweep that estimates the
ticks retracting and rechecking would take. The sweep stops as soon as the
estimate passes a moving average of what recent passes from the base cost, and
the step then rolls back. An abandoned sweep therefore costs less than the
replay it gave way to.

A pass without a conflict reaches the same fixpoint either way. A kept trail
finds conflicts in a different order, though, and so often a different one.
Bounds move in both directions as a result
(docs/NOTEBOOK.md, "Retracting instead of replaying"). `--no-retract`
(`Solver::set_retract`) turns retraction off, as an ablation.

### 7.4 Propagators and the Queue

A propagator *instance* (`PropId`) is one filtering algorithm on one
constraint. A *family* (`propagator::PropagatorKind`) owns the state of all its
instances in its own arrays and runs them. A constraint can have several
instances:

| constraint | instances |
|---|---|
| linear row | bound consistency on its `>=` side and on its `<=` side (§7.1), knapsack fixing (§7.2), F∅IC step (§6.2) |
| cost function (§7.5) | support propagation, at the root and above it |
| row heading derived rows (§7.6) | bound consistency on its derived rows, above the root |

The engine holds one box per family, so dispatch costs one virtual call per
invocation, not per fixing. The linear rows are the exception: they make most
of the calls, so the propagation loops dispatch them directly by PropId range
and never through a box. PropIds are laid out afresh at every solve, one
contiguous block per family, the rows first (`ROW_PROPS = 4` per row: `4c` and
`4c+1` the two sides, `4c+2` knapsack fixing, `4c+3` F∅IC). The trail, replay
and explanations name `(ConstraintId, rule)`, never a PropId, so adding or
modifying constraints between solves needs nothing from this layer. `rule` is
namespaced per family, and dispatch goes by the family that owns the
constraint.

**The queue** (`queue::PropQueue`) has one FIFO per priority level, up to 64
levels, and a bitmask of non-empty levels. `dequeue` takes from the lowest
non-empty level. An instance is always enqueued at the level its family chooses
for it: bound consistency at 0, cost functions at 1, knapsack fixing at 2, F∅IC
at 3. A cheaper level therefore reaches its fixpoint before anything dearer
runs, and an instance enqueued at a cheaper level preempts the rest of the
current one. Membership is a generation-stamped set, so clearing the queue is
O(1), and `cancel` (used by guided replay) is O(1) through a stale count per
instance.

**Seeded order.** In the default order a pass starts with its rows in
ascending `ConstraintId` order, the order of the enqueue scan. In the varied
order, from a seed (`--queue-seed`, default 1, `Solver::set_queue_seed`), the
occurrences the pass starts with are shuffled within each level after the
scan, and so are the rows offered to the knapsack; the levels keep their
order. A seed gives the same trajectory every time; different seeds reach
different fixpoints (BOUND_QUALITY.md §8.5). By default the solve runs in the
default order until the restarts would end it (a run that gains no more than
the minimum, or an abandoned restart), then restarts once more and runs every
later pass in the varied order (`--queue-vary-on-stall`, on;
`--no-queue-vary-on-stall` varies every pass, `--no-queue-seed` none). With
`--queue-random-pick` the
queue is not shuffled; instead every pop takes a uniformly random pending
instance of the lowest non-empty level, so instances enqueued during the pass
mix with those it started with. `--queue-adaptive` chooses between the two
orders pass by pass instead, greedily by the bound each has gained per tick
over the passes that found a conflict (one pass in eight takes the other
order).

**Events.** A family registers watches when the PropIds are laid out: a
`(PropId, payload)` pair on a variable, stored in a per-solve CSC over
variables (`WatchIndex`) and sorted by family, so one fixing becomes one
`notify` call per family run. A variable that belongs to a group (the tuple
indicators of a cost function) also reaches the instances watching the group.
Every fixing is delivered, whichever propagator made it. A family delivers its
own fixings to itself as it makes them, and the engine delivers them to the
others. The family decides what to store (a delta, or nothing) and what to
enqueue. A family that keeps its own index, because what it watches changes
within a solve, asks to be notified of every fixing instead (§7.6). Linear
rows do not use the index. Above the root they are woken
through the folded working matrix, which already carries the coefficient.

**Idempotence.** A propagator is *idempotent* when running it again right
after it ran deduces nothing new. For an idempotent instance the queue marks
it running, so its own enqueues and its own events are dropped. One side of a
row is idempotent: a forcing puts its variable at the value that achieves the
extreme the side tests, so no other forcing test on that side moves. A cost
function's run is idempotent (§7.5). Knapsack fixing is not declared
idempotent.

**Owned rows.** A family other than the linear rows owns a set of rows and
propagates them in place of the row-by-row propagators. The owned rows leave
the working matrix, so the linear rows' instances never see them. Conflict
analysis and EPT still read the original matrix, so every explanation is a
combination of original rows. The contract, in the order the VAC loop uses it:

- **Root closure.** A family runs its instances on the root trail as part of
  the closure. There every fixing has kind `Bound` with an owned row as the
  reason, since the root closure is recorded, priced and logged for the proof
  as bound consistency on rows.
- **Base.** A family may keep state in step with the virtual seeds. It is
  rebuilt when the root closure changes or θ rises, and patched for the
  variables whose seed an EPT step or a lower θ changed. After the patch for
  a lower θ the family is asked to leave its base as a rebuild would
  (`relist_base`): the table family filters and sorts the lists a pass starts
  from, whose order is the order its first fixings take (§6.3).
- **Propagation above the root.** At the start of a pass the family enqueues
  what needs running, and then its instances run as they are dequeued. A
  propagation has kind `Family { rule, data }`. `rule` is the family's own tag.
  `data` is an annotation the family may record, for example an index into
  state it keeps for the pass. It is handed back when the propagation is
  explained.
- **Guided replay** hands a recorded propagation back to its family, with the
  rule it recorded.
- **Explanation.** The family says, per rule, whether the row named on the
  trail implies the fixing alone (`explained(rule)` false). If it does,
  conflict analysis resolves it like a bound propagation. Otherwise the family
  supplies the combination of rows itself, since it knows it and conflict
  analysis would otherwise rediscover it one resolution at a time. Conflict
  analysis hands it the direction as it stands, the pivot and its coefficient,
  the reason cutoff and `data`. The family adds multiples of rows (optionally
  marking their fixed variables as part of the reason) until the pivot
  cancels, using only literals fixed before the cutoff. For a `Family`
  conflict, conflict analysis first adds the conflicting row with `σ = +1`,
  and the family adds the rest.
- **Dual steps before F∅IC.** A family may make one pass of dual improvements
  over its rows, as a sequence of single-row multiplier steps. Each step is
  checked like a row's F∅IC step: it is refused, leaving the dual unchanged,
  when an update is not representable or would lower the bound. Reduced-cost
  fixing follows each step.

**Blocked constraints.** A row whose use in a direction would make a
multiplier, a reduced cost or the bound unrepresentable is blocked until θ
decreases (§5.1). Blocking is per row, for every family: a blocked row
propagates nothing and is not resolved through, and a family checks the flag
wherever it uses a row, including inside `propagate` for an instance already
queued when its row became blocked. The root closure may have been extended
while a row was blocked, so the rows blocked when the flags are cleared are
queued at the next extension of the closure (outside pure-LP mode).

### 7.5 Table Propagation

A caller can declare that a set of rows is the local polytope encoding of one
cost function (`Solver::declare_table_group`): for each scope position `k` and
value `a`, a marginalization row `Σ_{t : t_k = a} y_t − x_{k,a} = 0` over tuple
indicators `y_t` and a value indicator `x_{k,a}`, with every tuple indicator
occurring in exactly one row per position and nowhere else. The declaration
changes propagation only; the model, the duals and the proof still refer to the
rows. It is checked again at every solve against the rows as they are then, and
a group that no longer fits is propagated row by row. The declared tables form
one propagator family (§7.4), with one instance per cost function.

The table propagates each cost function as one instance, with the same
algorithm on the root trail and above it. Tuple indicators are ordinary trail
variables and take virtual seeds like any other variable; they have no column
in the working matrix. A tuple is *removed* when its indicator is fixed to 0.
Each row keeps a residual support, a tuple that is not removed. A run of a cost
function takes the tuples fixed to 1 and the value indicators fixed to 0 since
it last ran (at the start of a pass, its seeded lists; in a full root closure,
the whole trail), and

1. fixes the value indicators of a tuple at 1 to 1 (rule `TUPLE`, reason: the
   row), and reports a conflict if one is already 0;
2. fixes the free tuple indicators of a row to 0 when its value indicator is 0
   (rule `REMOVE`, reason: the row), and reports a conflict if one is already
   1;
3. sweeps every row whose value is not 0, looking for a new support circularly
   from the old one when that tuple is removed, and fixes `x_{k,a}` to 0 when
   its row has none left (rule `SUPPORT`, explained), or reports an explained
   conflict if it is already 1; in a row whose value is 1 and whose support
   `t` is free, it looks for a second support, and when there is none fixes
   `y_t` to 1 (rule `TUPLE_FIXED`, reason: that row, whose other tuples are all
   0) and applies step 1 to it.

A value is removed in step 3 only when all its tuples are already removed, so a
run removes no tuple another row relies on, and a tuple fixed to 1 there sets
to 1 only values whose rows it then satisfies, so one run is the cost
function's fixpoint: the run ignores its own fixings. A value fixed to 1 wakes
the cost function, and so does one seeded to 1 at the start of a pass. In the root closure every fixing is
recorded as bound consistency on its reason row, and a value with no support at
1 is an undershoot of its row. A cost function whose positions lack the
normalization rows `Σ_a x_{v,a} = 1` is propagated row by row: with them, the
table deduces everything bound consistency on the marginalization rows deduces,
and a debug build checks this after every root closure.

Two conditions limit this. First, the table relies on the normalization rows to
make some deductions: two tuples at 1 in one row set two values of a variable
to 1, a conflict their normalization row finds. So a debug build checks the
member rows only when no row outside the families is queued, cut short or in
conflict. Second, the table sends each deduction through one row: a tuple's
removal through the row of its removed value, the last value of a position
through its normalization row. A blocked row (§5.1) propagates nothing, so
that deduction is lost, although bound consistency on another, unblocked,
member row still implies it. The table accepts this loss, since a row is
blocked rarely and only until θ decreases: the debug checks skip every row of
a cost function with a blocked member row, or a blocked normalization row over
one of its values.

The seeds change only for the variables an EPT step touches. The table keeps,
in step with them, each row's support over the root closure and the seeds, the
rows with no support, the tuples seeded to 1 and the rows whose value indicator
is seeded to 0 or to 1. A pass starts from these lists. No count of supports is kept.

A support fixing is explained by the member row with weight `c_j` for the value
indicator (whose coefficient is −1), followed by rows that cancel its tuples
against the direction as it stands. After the member row, a tuple `t` of the
row has some coefficient `d_t`. Tuples fixed to 0 by a seed or below the wall
are facts the analysis keeps. Every other tuple with `d_t > 0` is dead because
some other position `j` of it has its value removed: `x_{j,t_j} = 0` before the
cutoff, above the wall, through an unblocked row. Call these values the tuple's
*killers*. Subtracting `w` times the row of a killer `(j,b)` moves `w` of
charge from every tuple with `t_j = b` onto `x_{j,b}`, which is marked and
resolved in turn. The explanation is therefore a weighted cover: rows among the
killers, with weights, such that each tuple still positive is cancelled. Two
rules choose it (`Solver::set_table_explanation`):

- **Removal** (default). Each tuple has one candidate, its earliest-removed
  killer, which is the row that would have removed it on the trail. Tuples are
  cancelled one at a time in row order. A tuple that an earlier row already
  cancelled needs nothing, exactly as in row-by-row resolution.
- **Cover** (`--table-cover`). Rows that are some tuple's only candidate come
  first, at the largest charge they must cancel. Then, in row order, a tuple
  still positive adds its remaining charge to a candidate already chosen, or
  else to the candidate that kills the most tuples still positive (ties broken
  by trail position).

Surplus is what both rules try to avoid. A tuple cancelled with more than its
charge ends with a negative coefficient, and surplus weight on tuples cuts the
step: subtracting one row per tuple regardless of the direction subtracts a
shared row once for every value it explains, and took the step to almost
nothing (NOTEBOOK.md, "Table propagation for WCSP cost functions"). At arity 2
a tuple has one killer, so both rules give the same combination, and it is the
one VAC's second phase computes on a binary WCSP (Cooper et al., "Soft arc
consistency revisited", 2010): a removed value records the variable that
killed it, and the charge requested from each killer is what `R_{j,b}`'s
weight carries here. Removal is the extension of that bookkeeping to larger
arity, with a tuple's killer taken to be the first of its values removed. A support
conflict is explained the same way, without the pivot row. Cover uses a few
percent fewer rows per explanation, but its bounds and times are mixed
(NOTEBOOK.md, "Covering explanations, derived liveness at every arity, reason
payloads"), so it is not the default.

**Derived liveness.** Above the root, the table fixes no tuple indicator to 0.
A tuple removed because a value of its scope was removed is a function of the
value indicators, so the sweep of step 3 reads them instead of a trail literal.
A tuple is *live* for the row of `(k,a)` when its indicator is not 0 on the
trail and, at every other position `j`, `x_{j,t_j}` is not 0 or the row of
`(j,t_j)` is blocked. On the trail, a tuple at 0 then comes only from a seed or
the root closure. Step 2 and step 4 are skipped, and a value indicator fixed to
0 only wakes the cost function. A value with no live tuple left is fixed to 0
by rule `DERIVED_SUPPORT`. A value is removed only when all its tuples are
dead, so one run is still the fixpoint. Step 4's deduction is not lost when no
row is blocked: once the normalization rows leave one value at each position
but the last, every other value of the last position has no live tuple, and its
normalization row fixes the remaining value to 1. The path relies on no other
constraint reading the tuple indicators. The declaration guarantees it for the
model's rows, but a row learned by integer conflict analysis (§9.5) can
contain one. Such a tuple is *observed*: when the row is learned, each of its
tuples not yet observed is listed under the member rows of its values, and a
value fixed to 0 above the root, by the sweep, by another constraint or by a
seed, fixes its free observed tuples to 0 by rule `REMOVE`, through the row of
that value, so the learned rows propagate on them. Likewise a value fixed to
1 above the root, or seeded to 1, fixes to 1 an observed tuple of its row whose
values are all 1 when no other tuple of the row is live (rule `TUPLE_FIXED`).
Learned rows are never removed, so the lists only grow, and the tuples no
learned row contains stay off the trail. A tuple at 1 has its values fixed to 1
when its cost function runs; until then, a tuple at 1 whose value another
constraint removed would read as dead, so guided replay runs none of the cost
function's rules while it holds such tuples. At arity 2 the liveness test is one lookup, of the value at the
other position.
`Solver::set_derived_tables(false)` (`--no-derived-tables`) puts removed tuples
on the trail again for arity 3 and above, and
`Solver::set_binary_tables(false)` (`--no-binary-tables`) does the same for
arity 2, for measurement.

**Bitset supports.** At arity 2 a cost function that derives liveness tests a
support word-parallel. Each member row keeps a bitset with a bit per value of
the other position, set when the tuple exists and no seed or root fixing
removes it; it is base state, maintained with the residual supports at each θ
level and after each step. The value indicators that share a position form a
*domain* (the values of one variable), and each domain has a mask with a bit
per value whose indicator is not 0, shared by every cost function over it. A
row has a live tuple when its bitset meets the other position's mask, or the
overlay of that position's blocked rows, whose values count as live. The masks
and overlays are pass state: a mask is built from the trail the first time a
pass reads it, and every fixing of a value indicator to 0 clears its bit; the
overlays are read once per pass from the blocked constraints, whose flags
change only between passes. A stamp per mask, advanced at every pass, makes
undoing a pass free. The same values are removed in the same order as by the
tuple-by-tuple test, so the trajectory is unchanged.
`Solver::set_table_bitsets(false)` (`--no-table-bitsets`) restores that test,
for measurement. Explanations read trail positions against the cutoff, not
masks, and guided replay is forward propagation at the start of a pass, so
neither needs a mask for an earlier trail position.

*Inside a branch-and-bound search* (not implemented; recorded for whoever
builds one), the propagated assignment of a node plays the part of the root,
and there are two levels of undo.

- Within a node, each pass is undone to the node's root and the masks and
  overlays are rebuilt on first use in the next pass; nothing changes. A node
  change is followed by a pass, so masks and overlays need nothing between
  nodes either.
- The base (row bitsets, supports, the lists of rows without support, of
  tuples seeded to 1 and of values seeded to 0) is a function of the node's
  root closure and its seeds. Going down only adds root fixings, which
  `patch_base` handles. Going up removes them, which nothing handles today:
  `rebuild_base` assumes the root closure only grows, and a rebuild per node
  costs O(tuples). Depth-first search wants an undo log for the base, tagged
  with the depth and restored on backtrack (a cleared bit is restored by
  setting it, a list by truncating it); supports need none, since a support at
  a child is still one at its parent. Best-first search undoes to the common
  ancestor with the log and re-applies the target's decisions downward.
- The seeds are a function of the reduced costs. If a node restores its duals
  through the same undo log, the base follows; if from a snapshot or a warm
  start, the seeds change wholesale and the base has to be patched from the
  difference in seeds, or rebuilt. The blocked-constraint list is reset with
  the flags.
- Backtracking above a node's root before the end of a pass (none in the
  present solver) would need an undo hook that sets the mask bit of each value
  indicator unfixed from 0 when the mask's stamp is current, or invalidation
  of the domains whose value indicators were undone.

**Directional arc consistency (DAC).** Before the row-by-row F∅IC, the table
makes one DAC pass over its cost functions. Each cost function has a *target*: the scope position whose value
indicators have the largest variable index. Cost functions are processed in
increasing order of their target, so cost moves toward later variables. For a
cost function with target `τ`, write `c(x) = rc1(x)` for a value indicator (0 if
the root closure fixed it) and `c(y_t) = −rc_signed(y_t)` for a tuple indicator.
Tuples whose indicator the root closure fixed to 0 are ignored.

1. For each value `a` of the target,
   `p(a) = max(0, min_{t : t_τ = a} [c(y_t) + Σ_{k ≠ τ} c(x_{k,t_k})])`.
2. For each other position `k` in order, and each value `b`, extend
   `E = min(c(x_{k,b}), max(0, max_{t : t_k = b} [p(t_τ) − c(y_t) − R_k(t)]))`
   from `x_{k,b}` into its tuples: multiplier `−E` on `R_{k,b}`. `R_k(t)` is the
   sum of `c(x)` over the positions after `k`, excluding `τ`. This keeps
   `c(y_t) + R(t) ≥ p(t_τ)` for every tuple, and extends no more than needed.
3. Project `p(a)` onto `x_{τ,a}`: multiplier `+p(a)` on `R_{τ,a}`.

The unary projection into the bound, through the normalization rows, is left to
the row-by-row F∅IC that follows. Before step 1, an `rc0` on the value
indicators of a non-target position is moved onto the `rc1` of the other values:
multiplier `−q` on the normalization row, with `q` the largest `rc0` on it. This
loses no bound, since at most one value is 1. A refused step ends the pass on
that cost function; the steps already taken leave the bound where it was. The
pass is not repeated: on every CFN instance tested, a second DAC pass after the
row-by-row F∅IC applied no step (NOTEBOOK.md, "Does DAC gain from a second
round after F∅IC?"). Iterating directional moves on non-binary cost functions,
as in EDAC, need not converge.

### 7.6 Rows Derived from Nested Supports

Write each row over the literals of the variables the root closure leaves free,
`x_j` for a positive coefficient and `1 − x_j` for a negative one, so that it
reads `Σ_ℓ a_ℓ ℓ ≥ B` with every `a_ℓ > 0`. Row `T` *nests* in row `S` when
its literals are a subset of `S`'s. Then `S − k·T`, with `k` the largest
rational for which every coefficient stays non-negative, cancels at least one
literal of `T` out of `S`, and bound consistency on it can force what neither
row forces alone. With `S` a tight `Σ_{j=1}^{12} x_j = 3` and `T` the row
`Σ_{j=1}^{5} x_j ≥ 3`, `S − T` is `Σ_{j=6}^{12} x_j ≤ 0`. Each such combination
is a *derived row*. They form one propagator family (§7.4) that owns no rows.

**Detection** (`nested::detect`) runs once the root closure is known, and again
whenever it grows. With `--nested-defer` (experimental) the first detection
waits for the end of the first run of the θ schedule, if another run may
follow (restarts: §7.4): the rows serve the runs that follow anyway, and earn
one more run only when the solve would end there, after the stall oracle and
the perturbations. The bound then moves before detection is paid for, but
rows that would force only in the first run never do. Each row's literal
support gets a 128-bit signature, one hashed bit per literal. Each literal has
a column of `(size, signature, row)` entries sorted by support size, then
signature. Every superset of a row `T` is in each of `T`'s columns, so one
column is scanned: the one with the fewest rows longer than `T`, ties going to
the smallest literal, whose column consecutive rows tend to share. The
longer rows end a column, so a single probe rejects a column with at least as
many as the best so far. Only the longer rows, and those of `T`'s size and
signature, are scanned. A row whose signature lacks a bit of `T`'s is skipped,
and the rest are checked exactly, stopping once every literal of `T` is
matched or too few entries remain. The search stops at a work limit proportional to the
number of matrix entries. Rows owned by another family are left out.

**Chains.** For a head `S` with nested rows `T_1, …`, the remainder
`R = Q·S − Σ_i P_i·T_i` starts at `S`. Each step subtracts the unused member
with the largest `k·B_T`, where `k = p/d` is the largest multiple the remainder
allows. It scales `R` and every weight by `d`, subtracts `p·T`, and divides by
the gcd. Every prefix of the chain is a derived row. A partition
`S = T_1 ⊔ T_2 ⊔ T_3` therefore yields `S − T_1`, `S − T_1 − T_2` and
`S − T_1 − T_2 − T_3`. Weights and coefficients stay below `2^40`. A prefix whose
two sides can never propagate is not kept.

**Bounds.** Over the free variables a derived row reads
`L ≤ Σ_j e_j x_j ≤ U`, with `K = Q·b'_S − Σ_i P_i·b'_{T_i}` (`b'` the
right-hand side less the closure's contribution):

- `U = K + Q·u_S`: `S` on its `≤` side, the `T_i` on their `≥` sides;
- `L = K − Σ_i P_i·u_{T_i}`: `S` on its `≥` side, the `T_i` on their `≤` sides.

`u_c` is row `c`'s `≤`-side allowance: 0 for an equality, the inequality
allowance at the current θ (§7.1) for a priced inequality, and absent
otherwise, in which case the side does not exist. A side also does not exist
when one of its rows is blocked. So derived rows propagate only above the root,
where the `≤` sides exist. At the root they are not run.

**Propagation.** One instance per head runs bound consistency on each of the
head's derived rows. The family keeps its own index from variables to heads,
rebuilt with the rows, so it asks to be notified of every fixing. At the start
of a pass it enqueues every head, since a derived row can propagate with
nothing fixed. It is not idempotent: a forcing on one derived row moves the
others. A forcing has kind `Family { rule, data }`, where the rule is the side
and `data` is the index of the derived row, and its reason is the head. Replay
checks that the index still names a derived row of that head.

**Explanation.** Read as a `≥` row, the upper side weights `S` by `−Q` and each
`T_i` by `+P_i`, and the lower side the reverse. A propagation of `x_j` scales
the combination by `λ = −c_j/g_j`, where `g_j` is the combination's
coefficient of `x_j`, so that the pivot cancels. Each row's fixed variables are
marked as part of the reason on the side it is read. An upper-side conflict is
reported on `T_1` and a lower-side conflict on `S`, so that conflict analysis
seeds that row with `σ = +1`, and the family adds the rest. An explanation that
reads an inequality's `≤` side notes it, so a level whose conflicts yield no
direction is retried with the `≤` sides off (§9.4).

**Near pairs** (`DetectLimits::near_missing`, `--near-nesting <m>`, off by
default). `T` is *m literals short* of nesting in `S` when all but `m` of its
literals are in `S`, and the pair is kept when `T` has more than `2m`
literals. Its `k` is set by the literals `T` shares with `S`. The `m` others
stay in the remainder with coefficient `−k·a_ℓ`, so `S − k·T` is still a
non-negative combination and a valid row. It propagates like a nested pair
once those literals are fixed false, typically by the virtual fixings of a
θ level. A pair whose extra literal is the complement of one of `S`'s is not
chained. Each head keeps its chain over exact pairs, and a second chain over
exact and near pairs is emitted only from the step that takes a near member,
so near pairs add derived rows without displacing any. They are searched in
a second pass, and chained, on work budgets of their own, so that they never
cost an exact pair.

**Detection at fixpoints** (`DetectLimits::fixpoint_percent`,
`--fixpoint-nesting <p>`, off by default). Above the root, a propagator of
the family at the lowest priority runs exact detection once propagation
reaches a fixpoint. It works on the rows read through the fixings on the
trail, so a row can nest once some of its literals are fixed. Each derived
row is stored as the full combination of model rows, which is valid without
the fixings, so it can be kept after the pass. A combination already known is
not added again. The rows found in a pass propagate like the root's from the
next pass on, and are merged at its start into a store of kept rows.

The store is reduced the way a SAT solver reduces its learnt clauses. Each
applied direction credits every kept row that explained part of it with the
multiplier mass the step moved through it: per model row, the smaller of its
weight in the explanation and its coefficient in the direction. When a merge
takes the store past its cap (`fixpoint_cap`, default 100), it keeps the new
rows and the most active older ones, down to half the cap. It then halves
every activity and raises the cap by `fixpoint_cap_growth` (default 15). A
removed row can be found and added again.

A detection has no work limit, so three rules decide whether it runs, where
`D₁` is the cost of the first detection:

- It always runs while all detections so far have cost at most
  `fixpoint_free · D₁` (default 4), unless one of them found no new row.
  A detection that finds nothing gives no reason to expect the next one to
  find more, so the rest of this allowance is forfeit.
- Past that, it runs while all detections have cost at most `p`% of the
  solve's ticks plus `fixpoint_free · D₁`.
- In addition it must pass a progress test (`fixpoint_progress`,
  `--fixpoint-progress <e>`, default 5). Let `δ_L` and `T_L` be the bound and
  ticks at the last detection, and `δ` and `T` the current ones. Detection runs
  only if `(δ − δ_L)/max(|δ|, 1) ≥ e/1000 · (T − T_L)/T`: the bound's relative
  gain since the last detection, against the relative growth of the ticks.

The share alone does not bound the cost. It counts all ticks so far, including
the VAC work that the found rows set off, so once that work is large enough it
pays for further detections. The progress test stops detection once the rows
found stop moving the bound.

**Nesting modulo equivalences at fixpoints** (`DetectLimits::fixpoint_equivalent`,
`--fixpoint-nesting-equivalent`, off by default, needs detection at fixpoints).
Before a detection, every row is read through the fixings (a long row can be
left with two free variables): one left with two free variables of equal magnitude and an exact `≤`
side states `x_u = x_v` or `x_u = 1 − x_v`, as in §7.7. The classes these
equivalences form get a spanning forest. Detection then reads each variable as
its class's representative (`a·x_j` over `x_j = 1 − x_r` as `a − a·x_r`) and
leaves out a row with two variables of one class. For each chain found, the
combination over the free variables is moved onto the representatives by
adding multiples of the forest's two-literal rows, deepest first, and those rows
join the members. The derived row is then an exact combination of model rows,
which conflict analysis and the proof log read like any other.

`Solver::set_nested_rows(None)` (`--no-nested-rows`) turns the family off.
`--count-near-nesting` also counts the pairs one or two literals short of
nesting.

## 8. Propagation Reasons and Chronology

Each propagated assignment stores a lazy reason:

```rust
Reason::Propagated {
    constraint: ConstraintId,
    antecedent_end: u32,
}
```

`antecedent_end` is the trail length at the entry state used to calculate that
batch of deductions. Assignments produced by the same propagation batch share
the cutoff. Bound propagation and the later knapsack propagation stage capture
separate cutoffs because the latter can observe assignments produced by the
former.

The reason does not store a materialized explanation. Conflict analysis
reconstructs one from the model row only if it resolves that assignment. When
identifying the clausal part of a reason, it marks only fixed assignments that:

- occur before `antecedent_end`, and
- damage the relevant oriented row, so they could contribute to the forcing.

For ordinary bound propagation, this cutoff has the usual implication meaning:
the earlier assignments were the state in which the row forced the propagated
value. A knapsack reduced-cost fixing is different. Its full justification also
depends on the local reduced costs and knapsack price, which are not retained in
`Reason`. In that case the stored constraint is used as a valid algebraic
elimination row, not claimed to be a complete CDCL implication certificate.

The missing price does not change the source-row multiplier needed for that
elimination. If a knapsack certificate scales row `E` by a price `y`, eliminating
pivot `x_j` uses multiplier `-c_j / (y a_Ej)` on the scaled row, for a net
contribution of `-c_j / a_Ej` times `E`. Retaining the price would be necessary
to validate the fixing itself or to reconstruct a different derived reason, but
not for the current algebraic pivot.

## 9. Single-Pass Chronological Conflict Analysis

Conflict analysis starts with the conflicting row, oriented by `sigma = +1`
for undershoot and LP-dual conflicts and `sigma = -1` for overshoot of an
equality or of an inequality's `<=` side (§7.1). A reason row is read the same
way: a bound-consistency forcing that set a variable to the value lowering the
row's left-hand side came from its `<=` side.
It records signed variable coefficients, inequality-slack coefficients,
equality weights, and the row RHS.

The root closure is a trail prefix below a conflict-analysis wall. Its
assignments are treated as fixed facts and folded into the effective RHS;
conflict analysis traverses only the trail suffix above the wall. The virtual
seeds come next, as one segment laid down before propagation; they are terminal
(step 5), so the walk stops at the end of that segment rather than at the wall.
Seeds are most of the trail when many tuple indicators reach theta.

The implemented traversal is:

1. Mark the fixed assignments that can contribute to the conflicting row.
2. Score the unmodified conflict row as an EPT candidate.
3. Walk the trail suffix exactly once in reverse order.
4. Skip a variable if it is absent from the direction, its assignment does not
   damage the current coefficient sign, it is not marked as part of the clausal
   reason, or its reason constraint is blocked.
5. Leave virtual assignments terminal. For a propagated assignment `x_j`,
   reconstruct its reason row at the stored cutoff.
6. Add the unique multiple `lambda = -c_j / a_Ej` that eliminates `x_j`.
7. Score the final resolved direction and return the better of the initial and
   final candidates according to their exact prospective EPT gain.

The `theta` threshold does not decide which marked propagated assignments are
resolved. Resolution is driven by the current direction sign and the clausal
reason. Variables flagged `rounding_zero` are skipped for the current theta
level.

### 9.1 Later Assignments in a Reason Row

A reason row can contain a variable fixed at or after `antecedent_end` — a
sibling propagated in the same batch, whose assignment cannot serve as an
antecedent of the propagation. Such a sibling is never *resolved*: the marking
step (step 4) only marks literals fixed strictly before the entry state, so a
same-batch sibling is skipped when the reverse traversal reaches it. It is
still *added* to the direction by the resolution that reaches it through some
other row, where it stays as an ordinary leftover coefficient.

Because the reverse traversal processes each trail position once and never
resolves a sibling it has already passed, a single pass suffices: no row is
ever revisited. The direction may therefore carry coefficients on later-fixed
siblings; EPT handles them as ordinary variable breakpoints. Nothing is
weakened away — the resolvent is the raw conic combination of the reason rows,
which is also the least-relaxed (and so strongest) LP object.

### 9.2 Why the Previous Analysis Was Cyclic

The previous reason representation stored only a constraint ID. Conflict
analysis reconstructed the complete row from the current trail, not the state
in which the propagation had occurred. A row that propagated several siblings
could therefore introduce a sibling assigned later, including one already
passed by the reverse iterator. Equality rows could also reintroduce one
another's pivots.

That implementation terminated by making repeated reverse-trail passes,
allowing a source row at most once per pass, remembering siblings previously
resolved through each row, and weakening those siblings on later reuse. The
result was algebraically valid, but its explanation interpretation was hard to
justify: a propagation could effectively be resolved using an assignment that
did not exist when the propagation was made. Its stronger bounds on some
instances depended on whichever direction this cyclic process happened to
construct, rather than on a chronological implication argument.

The cutoff design removes that ambiguity at the source: a reason references
only the state in which its propagation occurred, so the reverse traversal is
acyclic on its own, with no repair. Earlier revisions still weakened
later-fixed siblings out of the resolvent (against the domain rows, with an
exact-cancellation fast path). That weakening is now dropped entirely.
Weakening only ever *relaxes* the direction — it replaces `a_k x_k` by a box
bound — so the raw resolvent is the strongest LP object; corpus measurements
confirmed it is never worse on the bound and slightly cheaper per iteration,
and it refutes some infeasible box combinations weakening used to relax away.
Later-fixed siblings simply stay in the direction as leftover coefficients
(§9.1). The change is not trajectory preserving: VAC has no unique fixpoint, so
individual bounds can move either way, but they remain valid and dual-certified.

### 9.3 Candidate Directions

Resolution is not monotone with respect to EPT gain. The fully resolved
direction can acquire earlier breakpoints or tighter slack caps than the raw
conflict row. The solver therefore evaluates both:

- the initial conflict direction
- the direction after the single reverse traversal

A candidate must first *be* a direction: its margin (§9.4) must be above zero,
which says some point of the box, with the crisp closure folded in, violates
the aggregation. Resolution does
not preserve that. Cancelling a variable against the reason that propagated it
spends whatever slack the reason was carrying, and the resolvent can come out
satisfied by every point of the box — `sum_j c_j x_j >= R` with margin `<= 0`
is implied but vacuous. This is ordinary pseudo-Boolean conflict
analysis behaviour, not an arithmetic fault, and such a resolvent is rejected
rather than scored: no step along it can gain bound, and every positive step
loses some. Rejecting it early also keeps a vacuous resolvent from outscoring a
sound seed and aborting the analysis.

For each surviving candidate the solver computes the actual step-size result
using the same breakpoint and hard-cap logic as EPT. A finite candidate is
scored by `effective_rhs * step`; an unbounded improving direction is preferred. The
selected sparse direction may contain signed variable coefficients,
inequality-slack coefficients, equality weights, and reduced-cost-fixed
literals. Fixed literals are interpreted later through the effective RHS.

### 9.4 Rejecting a Vacuous Direction Is a Stopping Condition, Not Always Optimality

A candidate `sum_j c_j x_j >= R` (with the crisp closure folded into `R`) is a
direction only if some point of the box violates it, that is, if its *margin*
`R + sum_{j free, c_j < 0} |c_j|` is positive. The margin is also the slope of
the EPT gain just past `k = 0`, before the breakpoints at zero (§10). The test
is on the margin and not on `R`: a conflict oriented with `sigma = -1` (an
equality's overshoot, or an inequality's `<=` side) puts negative coefficients
on the variables virtually fixed at 1, and `R` can then be negative for a
perfectly good direction. `x + y + z >= 2` with all three fixed at 1 by their
costs and no excess allowed gives `-x - y - z >= -2`: `R = -2`, margin 1. Until
2026-09-30 the test was `R > 0`, and it threw such directions away.

When *every* candidate from a conflict has margin `<= 0`, the analysis yields no
direction and the theta level is treated as blocked (as if the conflict had not
arisen). For a single conflict this is sound and, in the common case, correct:
the margin is the Farkas value of the reconstructed non-negative combination
against the box, so a margin `<= 0` means the wipeout does not certify
infeasibility of the LP relaxation being priced against — the crisp system is
LP-feasible at those bounds, and there is genuinely no improving direction. This
is the ordinary VAC trade of optimality for simplicity.

There is one case where it can leave a real bound on the table. `R` is driven
negative only when resolution spends more slack than the running violation
carries, and that slack is bounded by the *coefficient* the pivot variable is
cancelled against — not by whether the reason is hard or soft (a hard pruning is
just an infinite-cost tuple). So a reason with a large coefficient can overshoot a
legitimate wipeout into a non-positive margin. If, at the same theta level, a *second,
independent* conflict admits a positive direction, the solver can stop on the
negative one before reaching it, because conflict analysis re-derives the same
negative conflict from all non-blocked rows on every pass.

The clean remedies (temporarily blocking the slack-carrying reason and re-enabling
it once a positive direction is found, or suppressing that reason only for the
offending pivot) are **intentionally postponed**. Two reasons: VAC deliberately
trades optimality for simplicity and runtime, and the immediate target is MaxSAT,
whose clauses and cardinality constraints have unit or small coefficients — the
rounding gap is ~0, the margin stays positive, and the case does not arise. The trigger
for revisiting this is a **large-coefficient** constraint (a PB row with big
weights, or an encoding that introduces one) co-occurring with an independent
second conflict at the same theta. `instances/incremental-fixtures/ept-negative-slope-step-lowers-bound.ndjson`
is a single-conflict instance of the underlying non-positive reconstruction.

The inequality `<=` sides of §7.1 are the exception to treating a non-positive
margin as a
blocked level. They read the slack as an integer, so a conflict through one can
be an integrality conflict with no LP counterpart, and blocking the level would
repeat it at every lower `theta` (the allowance only shrinks) until the schedule
runs out. So when an analysis that read a `<=` side yields no direction, or a
zero step, the level is retried with every `<=` side off — the one-sided system
— until `theta` next changes. Switching off only the sides that conflict read
was tried: on PB instances with many tight rows it took one full propagation
pass per row, and on the instances compared it did no better.

An analysis reads a `<=` side also when the conflicting row forced a literal
through its own `<=` side and then fails on its `>=` side. Such a literal is not
resolved (its reason is the conflicting row), but the conflict is the same
integrality conflict: `2x + 2y >= 1` with `2x + 2y <= 1` has no 0/1 point. A
learned row priced by a step gets a `<=` side at the levels that follow, and
before this was counted it ended every later level (2026-10-07).

### 9.5 Integer Conflict Analysis and Learned Rows

Off by default (`Solver::set_cut_mode`, `--cut-mode`; `--learn-cuts` is the
restart mode). When the analysis of §9.3 yields no direction from a conflict — every candidate has margin `<= 0`
(§9.4), or the selected one has a zero step — the conflict may be an integer
one. `3r + q >= 1` with `q = 0` seeded forces `r = 1` on its `>=` side and fails
on its `<=` side (`u = 0`), though `r = 1/3` satisfies both. The conflict is
then analysed again, as cutting-planes conflict analysis does in
pseudo-Boolean solvers (`src/cuts.rs`):

- It starts from the violated side of the conflicting row, and walks the trail
  above the seeds once in reverse, as in §9.
- A literal is resolved only when a bound propagation on a model row forced it.
  The reason, in literal form `Σ w_l l >= B`, is weakened on the literals whose
  coefficient the pivot's coefficient `p` does not divide and that were not
  false when it propagated, divided by `p` and rounded up, then added `|c|`
  times, so that the pivot cancels. Rounding up a division keeps a constraint
  valid for every integer solution, and weakening uses only the Boolean
  domain.
- Seeds, the root closure, and literals forced by knapsack fixing stay in as
  literals, and so do those a family forced, in the restart mode. The result
  follows from the model's rows alone, with no reduced-cost argument.
- In the other modes, a family's conflicts and the literals it forced are
  resolved through the rows it explains them with (§7.5), as LP analysis adds
  them to a direction. The explanation is chosen against the resolvent as it
  stands, after the previous step's division, and each row enters with its
  weight rounded toward zero; a fractional weight abandons the analysis. A
  negative weight on an inequality adds its slack's `<=` side `s − a·x >= −b`,
  so its slack enters with a positive coefficient (below). A table's value indicator has
  coefficient −1 in its row, so the pivot's weights are 1 and nothing is
  divided. The explanation sees no wall: below it, LP analysis treats a tuple
  removed by its values as a constant, but here it must be cancelled onto the
  value literals, or the resolvent charges the tuple as free and stops being
  violated. A tuple a row other than the table fixed at the root stays in as a
  false literal and is resolved through that row in turn.
- A table that derives liveness (§7) leaves its dead tuples off the trail.
  Cutting-planes analysis reads such a tuple as an *implicit zero*: 0 from the
  first trail position at which one of its values is 0 (its cause), forced
  there by that value's member row `x − Σ y = 0` with slack 0. When the walk
  reaches that position and the resolvent still holds the tuple, it is
  resolved through that row. A tuple on the trail whose cause comes before its
  own position is read the same way. A value removed for lack of support
  (`DERIVED_SUPPORT`) is then implied by its member row alone and is resolved
  like a bound propagation; the cover explanation serves LP analysis only.
  The table shares its tuple index with the analysis
  (`PropagatorKind::implicit_zeros`) rather than copying it.
- A row's slack `s = a·x − b` is an integer variable in `[0, U]`,
  `U = Σ max(a, 0) − b` (§9.6). A `<=` side reads an upper bound on it: the
  allowance `u` inside the theta level (the row exceeds its right-hand side by
  at most `u` only because more would cost theta) or a bound on the trail. So
  the reason is `s − a·x >= −b`, the slack a variable whose bound the
  propagation read. A `>=` side that read a raised lower bound is
  `a·x − s >= b` likewise. Equalities have no slack. A reason that is a learned
  row's slack form (§9.6) enters with its slack terms, and a slack bound a
  family pushed is resolved through that form, as a literal is.
- The resolvent carries its slacks under every rule, each slack with its range
  `[0, U]`. Weakening a slack term removes it against `U − s >= 0` (or
  `s >= 0`); a term the pivot's coefficient does not divide is weakened when
  that costs less propagation strength than rounding it up,
  `r·(U − max) <= (p − r)·max` for a remainder `r` and the most `max` the
  slack could be, and rounded up by the division otherwise. Unlike a literal's,
  neither choice is free when the trail bounds the slack strictly inside its
  range, and either can leave the divided reason no longer forcing its pivot.
  With slack literals (on by default; `--no-slack-literals` turns them off)
  such a reason is prepared once more, each term the
  division would weaken going through its bound's source: a term under a
  virtual bound is replaced by a literal, a term under a bound on the trail
  is cancelled with that bound's source, prepared with the slack as
  pivot so that the slack has coefficient 1: the slack's definition when the
  slack's own row recorded the bound (§9.6), the learned row's slack form
  when a family pushed it. An entry that still fails is left unresolved, the
  resolvent unchanged, and the walk goes on. Analysis reads a slack's range
  on the trail only, never the bound its row's literals imply at a past
  position.
  Saturation reads a
  negative slack coefficient `g` as `|g|·(U − s)`, so it caps it at the degree
  as it caps a negated literal.

The result, divided by the gcd of its coefficients (slacks included), is kept
if the assignment violates it with each slack at its bound on the trail and
the box does not satisfy it outright. Its slack form is kept for propagation
(§9.6); the row is that form with each slack substituted out, saturated and
divided by the gcd again. It is a row every integer solution satisfies, so the bound can
pass the LP optimum, as bound-consistency forcing already does.

A result can be violated only through an upper bound on a slack: its
allowance (`s ≤ u`, a θ-dependent virtual bound with no reason), or a bound
pushed onto the slack on the trail, which bounds unassigned variables jointly.
The learned row, its slacks substituted out, is then satisfied by the
assignment, and propagation finds the same conflict again. With
slack literals, once a learned row has left the trail satisfying it, and
until the next EPT step, each later analysis states those bounds through
literals before it is kept: a term `c·s` (`c > 0`) whose bound the
violation needs is replaced, at the least threshold `t` with which the
resolvent is still violated, by `c(t−1) + c(U−t+1)·[s ≥ t]`, derived from the
slack's definition and the literal's row `s ≤ (t−1) + (U−t+1)·[s ≥ t]`. The
literal is false on the trail, so the row is violated on literals alone. Terms
are kept when `t` exceeds the slack's range or the literal would be true.
Outside this state slack terms stay, since a learned row's slack form
propagates bounds onto other rows' slacks.

A result whose derivation rounds nothing (no division leaves a remainder on the
degree, no saturation lowers a coefficient, and no learned row is resolved) is
a non-negative combination of the model's rows and bounds, so the LP implies
it. It is still learned by default: a later conflict on it can round, as when
its `<=` side fails and saturation lowers one of its coefficients. Turning
linear cuts off (`--no-linear-cuts`) sends such a conflict to LP analysis
instead. A table conflict's first resolvent rounds nothing (its rows enter
with integer weights, its value indicators with coefficient −1), so without
linear cuts tables learn little or nothing.

With certificate collection on, each learned row keeps its derivation, and the
proof log derives it from the model's rows (VERIPB.md). VeriPB has 0/1
variables only, so the proof writes a slack in binary,
`s = Σ_k w_k y_k` with weights `1, 2, …, 2^(m−2)` and a top weight that makes
all bits set exactly `U`; the two sides of `s = a·x − b` are introduced over
fresh bits by redundance (`red`), as learned constraints of their own. A
resolved reason is the row (or a slack's side, or a form with the slack sides
that make it) plus literal axioms cancelling its weakened terms, divided by
`p`. VeriPB rounds each bit's coefficient on its own, to at most the slack's
rounded coefficient times the bit's weight, and literal axioms on the bits
raise each to exactly that, so the proof derives what the analysis holds; a
saturation is treated the same way. A connected proof tracer receives
each learned row, under a public id, with that derivation (VERIPB.md, "Proof
tracing"). Modifying or decomposing a model row removes every learned row,
whose derivations cite the rows as they were.

A learned row joins the instance without rebuilding it. Each column of the
column index keeps spare room; a full column moves to the end with room for
twice its length, and the arrays are compacted once more than half of them is
unused. The row is folded into the working matrix alone, with its slack under
the root closure, under the root closure and the seeds, and under the working
trail, so the seed base stays valid. The family instances are laid out with
room for an eighth more rows, and are laid out again only when the rows
outgrow it or a family gains instances (a slack form).

Two designs share this analysis, chosen by the cut mode:

- **`restart`** resolves as above, with full weakening and no saturation, and
  learns only the final resolvent. A learned row ends the VAC run. The solver
  adds it to the model as an internal `>=` row with multiplier 0, which leaves
  the dual state feasible, and solves again from that state within the
  remaining budget. It stops after 50 runs in a row that learn rows without
  raising the bound (`RESTART_STALL_ROUNDS`): the analysis can learn, run
  after run, the previous row plus one fixed row, new each time but never
  stronger.
- **`retry`**, **`level`** and **`always`** resolve as RoundingSat does. At
  each step the reason is saturated, weakened only by the remainder on
  non-falsified literals the pivot's coefficient does not divide, divided and
  rounded up, and saturated again; the resolvent is saturated after the
  addition. Each intermediate resolvent is a learned constraint, from which the
  next step resolves. Only the last joins the model, as a row added during the
  run with multiplier 0; the others are kept for the proof only, and are
  recorded only when the proof is. When the trail violates the learned row,
  LP analysis starts from it as the conflicting row at once. Otherwise, which
  happens only when its derivation read a slack's upper bound (the `<=` side
  inside the theta level), the slack is substituted back and the row is
  usually satisfied; the row keeps its slacks in a second form, propagated by
  a family of its own (§9.6), and the pass propagates again at the same
  theta, as a CDCL solver backjumps and propagates the clause it learned. The
  modes differ in when the analysis runs: `retry` runs it on a conflict whose
  LP analysis aborts or gives a zero step; `level` does the same and, once it
  has, runs it first on every conflict until theta changes; `always` runs it
  first on every conflict. When it runs first and learns nothing new, the LP
  analysis follows.

A row learned before is not learned again. Learned rows run their `>=` side at a queue level ahead of
bound consistency on the model's rows, so that what a learned row forces has
it as its reason: in the example, the next pass forces `r = 1` through
`r + q >= 1`, the conflict on `3r + q <= 1` resolves against it, and the
direction has a positive margin. Forced through `3r + q >= 1` instead, the
conflict would be the same integer one as before. Only the row just learned
runs there, in the pass that follows it; the other learned rows run after the
model's rows and the propagator groups. With learned rows first
(`--learned-rows-first`), analysis resolves through older learned rows and
learns rows several generations deep: the bound goes higher above the LP on
some graphical models (MRF/Grid, CFN/Auction), at several times the work, and
more instances end below the LP optimum.

**Minimization** (`--cut-minimize`, `step` by default; `off` the ablation) removes false
literals from the resolvent, as SAT solvers minimize a learned clause, in two
ways. The clausal reason of a propagated literal is a greedy smallest set of
its reason row's false literals that alone make the row propagate it, taken by
decreasing coefficient. Along recorded reasons, a false literal is removed
when every literal of its clausal reason is a false literal at the resolvent's
degree or is removable itself (a depth-first search with memoization). Through
rows, a false literal is removed when any row, not necessarily its reason,
implies it false from false literals of the resolvent at its degree. Each
removal adds the clause made of the literal and its clausal reason, derived
from the row by weakening the other literals, dividing and saturating: the
resolvent loses the literal and nothing else, and the proof log needs nothing
new.

`final` minimizes the last resolvent only and finds almost nothing: by then
the walk has resolved every literal that has a reason, and the literals left
have none. `step` minimizes after every resolution step, both ways;
`step-reasons` does so along recorded reasons only. A literal removed during
the walk is resolved through its clausal reason instead of its full reason row,
so the walk continues from a different resolvent. Most removals are along
reasons, but the few through rows can carry the bound gain, and they cost more:
each pass reads every row through a literal at the degree. A pass after the
first need only read the rows through the literals whose status (false, sign,
at the degree) changed since the previous pass, since what a row can remove
depends on nothing else; it reads whichever of the two sets of rows has fewer
entries.

### 9.6 Learned Rows over Slacks

The slack `s_i = a_i·x − b_i` of an inequality row is a non-negative integer
variable of propagation and conflict analysis (`src/slack_rows.rs`). Its upper
bound is the tightest of the bound its row implies through its literals
(`lhs_max − residual`), its `<=`-side allowance `u_i` inside the theta level
(§9.4), and a bound on the trail; its lower bound is the larger of 0, the
implied one and a bound on the trail. The implied bound is not maintained: a
slack form that reads it tighter than the trail's, before it reports a
conflict or a deduction, records it on the trail with row `i` as its reason.
That entry wakes nothing (every reader already takes the tighter of the two)
and can never make row `i` itself propagate, but it gives cutting-planes
analysis a source to cancel the term through: row `i`'s definition. With slack literals a row has
no allowance while a literal `ℓ = [s_i ≥ t]`, `t > u_i`, has its defining row
`s_i − t·ℓ ≥ 0` blocked: analysis explains `s_i ≤ u_i` by `ℓ` false, and with
that row blocked nothing reports `ℓ` true against it. A blocked row has no
allowance either: it propagates nothing, so nothing reports a trail bound
`s_i ≥ u_i + 1` against `s_i ≤ u_i`, and analysis would read a bound the trail
contradicts. Slack bounds share the trail's
chronology with literals: a slack may be bounded several times, and truncation
restores the bound each entry replaced. Bound consistency on row `i` reads
them: the `>=` side tests `a·x >= b + lb_i`, the `<=` side
`a·x <= b + min(u_i, ub_i)`. Knapsack fixing reads the row without them.

A learned row keeps its slack terms. Before they are substituted, the
resolvent is `Σ c_j x_j + Σ g_i s_i >= r`, each `g_i` of either sign. The LP
holds the learned row `S`, substituted, saturated and divided by `d`; its slack
form is `R = d·S − Σ g_i·(a_i·x − s_i − b_i)`, implied by `S` and the slacks'
definitions. `S` keeps all of a row's propagators (both sides,
knapsack fixing, F∅IC), which price it with the LP's reduced costs. `R` is
propagated by a family with one instance per learned row with at most 32 slack
terms, a slack of a row owned by another family excluded. An instance runs
bound consistency on `R`, each slack at its upper bound when `g_i > 0` and
its lower bound otherwise: it detects a conflict, forces literals, and raises
a slack's lower bound `s_t >= ⌈(r − (max R − g_t·ub_t)) / g_t⌉` (`g_t > 0`)
or lowers its upper bound (`g_t < 0`) when that beats its current one. It
wakes on the literals of `R` and of each slack's row, and on a bound raised on
one of its slacks; it does not run in the root closure, where `R` deduces
nothing `S` does not. As for a row, the literals' part of `max R` is kept
incrementally: summed at the base (the root closure and the seeds), patched
for each seed that changes, and moved by each fixing during a pass. A run then
reads only the slack terms, and reads the literals only when `max R − r` is
below the largest `|c_j|`, the only case where one can be forced.

Its explanation is the combination `d·S − Σ g_i·row_i` over the slacks read at
an explicit bound (the allowance, a trail bound, or the lower bound 0 when the
literals imply less, since `s_i ≥ 0` is row `i`'s own `≥` side), recorded as a
mask in the propagation; a slack read at its implied bound is the
substitution, already in `S`. A slack whose row is blocked is read at its
implied bound only, so a blocked row does not enter an explanation through `R`. A subtracted row is a negative weight on an inequality, which in a
direction is a positive slack coefficient: the allowance's step cap. LP
analysis meets a slack bound on the trail as it meets a literal: when the
direction's coefficient `σ` on that slack has the sign the bound damages
(negative for a lower bound, positive for an upper one), it adds the
combination scaled by `−σ / g_t` and `σ` times row `t`, which cancels it. Cutting-planes analysis resolves a slack bound through `R`
(§9.5). The dual state is unchanged: `R` is not in the LP.

Two copies of a learned row cost memory, and `S` can be much longer than `R`
when a slack's row is long; they keep the LP free of slack columns. With
general integer variables in the model, one form with a reduced cost per slack
would be the natural design.

## 10. EPT Step Size

Given a direction, the solver computes the maximal improving step by combining:

- hard caps from inequality slack multipliers
- variable breakpoints from exhausted reduced costs
- the current variable bounds induced by reduced-cost fixing

This is the one-dimensional LP along the derived conflict-analysis direction:
choose the largest improving `k >= 0` such that the updated reduced costs and
inequality multipliers remain feasible. The computation is therefore a
breakpoint sweep. Each direction literal contributes linearly until its active
reduced cost is exhausted, and after that breakpoint its marginal contribution
disappears.

Before breakpoints are considered, the solver computes an effective RHS

`R_eff = R - sum_fixed c_j v_j`

where the sum ranges over variables whose current bound has already fixed them
to `v_j`. So reduced-cost-fixed literals remain in the symbolic direction, but
their contribution is treated as constant in the restricted problem.

The pass that computes `R_eff` also gathers the direction's variables with
non-zero coefficients, with their fixed values, into one contiguous list; the
breakpoint build reads each one's reduced cost into it. Everything after that —
the breakpoints, every precheck of a candidate step, the bound increment — reads
the list and the stored `R_eff` rather than the dense coefficient, reduced-cost
and fixing arrays. Conflict analysis gathers each candidate when it tests
`R_eff > 0`, and hands the selected one's list to the step computation with its
structural step, so `R_eff` is computed once per candidate.

Breakpoints use the signed interpretation directly:

- if `c_j > 0`, the breakpoint is `rc1(j) / c_j`
- if `c_j < 0`, the breakpoint is `rc0(j) / |c_j|`

So a direction term like `-5 x_j` is handled directly as pressure on the
`x_j = 0` side.

For variables already fixed by current bounds, there is no breakpoint: their
effect is already absorbed into `R_eff`.

The step-size logic can return:

- a positive step
- discard, if the best step is effectively zero
- infeasible, if the direction remains improving without any finite cap

### 10.1 Ordering the Breakpoints

The breakpoint build finds the first positive breakpoint and the sum of the
deltas of every breakpoint at the same step, exactly, and folds the deltas of
breakpoints at zero into the slope. The slope is positive up to the first
breakpoint, so the step is at least there, unless the hard cap comes first. If
the slope is no longer positive past it, the step is the first breakpoint and no
sweep runs. On the weighted CSP instances measured this was every step; on
pseudo-Boolean ones such as PB06 domset about half the steps go past the first
breakpoint (NOTEBOOK.md, "Stopping at the first breakpoint"). Otherwise only the breakpoints above the first
are swept, starting from the slope past it.

The sweep needs the breakpoints in order of step, but only up to the one where
it stops. On the dyadic backend a step `rc/|c_j|` is rarely dyadic, so it is
kept as the pair `(rc, |c_j|)`. Two pairs are compared exactly by
cross-multiplication: each product of two `i64` significands is exact in
`i128`, and two products are ordered by the positions of their leading bits,
or, when those agree, by aligning exponents, a shift that then fits `u128`.
The comparison never overflows.

Ordering `n` breakpoints on that comparison is too costly, so each breakpoint
also has an `f64` approximation of its step. Rounding the significand and then
the division puts the approximation within about `3 * 2^-53` of the step,
relatively, which is at most three units in the last place (ulps). Keys (the
approximations read as integers, so that consecutive `f64` values differ by
one) more than 16 ulps apart are in exact order. The sweep:

1. finds the stop by weighted selection, as the linear-time continuous
   knapsack algorithm does: it splits the breakpoints at the median key, sums
   the lower half's slope deltas, and keeps the half the stop lies in (the
   lower one if the slope runs out there or the hard cap lies below the upper
   one), until 32 or fewer remain. These decisions use `f32` approximations of
   the deltas;
2. widens that window by every breakpoint whose key lies within 16 ulps of one
   inside it, or of the hard cap's, repeating until nothing is added. Outside
   the window the key order is the exact order;
3. sums the slope before the window exactly. If it is no longer positive, or
   the window ends with the slope positive and breakpoints left above it, an
   approximate decision was wrong, and the sweep sorts every breakpoint instead;
4. sorts the window by key and splits it into *runs*, maximal sequences whose
   neighbouring keys lie within 16 ulps. It takes a run whole when the slope
   after it is still positive and the hard cap is not below any of its steps,
   since the slope after a run does not depend on the order of its deltas. Only
   the run in which the sweep stops is sorted exactly and swept one breakpoint
   at a time.

The result is the step an exact sort would give, in expected linear time. A run
of two or more is usually a set of equal steps. On the `Ratio<i64>` backend the
breakpoints are divided when formed, as before, and the same procedure applies.

When the slope past the stop is exactly zero, the optimum along the direction
is not a point but an interval, a *flat* optimum. By default the step keeps
the near end, the least step that attains the optimum. With
`--step-rule interior` it goes to the midpoint of a bounded flat optimum, the
relative-interior rule of block-coordinate descent, and F∅IC applies the same
rule to a row's multiplier; finding the far end of the interval takes one more
pass over the breakpoints. Interior guards against cycling, since a step to the
near end leaves some reduced cost at exactly zero, but no cycle has been seen.
It was the default for a while and was dropped: on MaxSAT 2018 it makes F∅IC
creep on cluster-expansion instances (35 passes of tiny row steps and a lower
bound, 10–60× the ticks), gains nothing in aggregate without cuts, and under
`--cut-mode always` gains bound on a few families at 4–12× the ticks
(NOTEBOOK.md, "Near and watched clauses as the default").

### 10.2 The Finest Representable Step

On the dyadic backend the exact optimum `k*` is usually not dyadic. The applied
step is the finest `floor(k* * 2^p) / 2^p` whose update the precheck accepts,
with `p` capped at an absolute exponent `E` (default 30,
`--refine-max-exp`). The cap bounds every dual value's significand at
`value * 2^E`, because dyadic denominators combine by `max` and not by product;
without it, fine steps exhaust the significand and the loop stops at a weak
bound. Acceptance is monotone in `p`, so the precheck tries `p = E` first, which
almost always fits, and binary-searches below `E` only when it does not. That
first candidate is prechecked before the coarsest step, which then needs no
precheck of its own. A precheck that passes leaves its updates buffered, and the
step is applied by writing them, without a second pass over the direction.

The cap bounds the step, not what the step adds to δ_∅: that sum carries the
reduced costs' own exponents and those of fractional row coefficients, so δ_∅
can still reach the bottom of its significand (on domset-mw19-18, 63 bits at
`2^-55`). An update of δ_∅ whose exact sum does not fit is then rounded down:
δ_∅ and the increment are each floored to the grid `2^-p` that a bound of this
magnitude leaves room for (`p = 61 − bitlen(|δ_∅|) − 4`), and added. This only
lowers δ_∅, by under `2^(1−p)` per rounding; the dual proves the exact value.
Flooring δ_∅ can take off more than a small increment adds; a non-negative
increment then leaves δ_∅ unchanged, since the dual after the update proves at
least the value before it.
Without it every later step whose gain has a finer exponent fails its precheck
at any step size, and each such step runs the full representable-step search
(up to some 200 prechecks) before it is discarded. The text output's
`bound roundings` counts them.

### 10.3 Candidate Scoring

Conflict analysis compares candidates with the actual step-size computation,
including both signs of variable coefficients, current fixed-variable bounds,
and inequality-slack hard caps. For a finite positive step `k`, the score is

`score(dir) = R_eff * k`.

A direction reported as improving without a finite cap is treated as the best
candidate. A discarded or nonpositive step is not a candidate. This score is
used only to choose a direction. `k` is the exact structural step of §10–10.1,
and the selected direction's is handed to the main VAC loop rather than computed
again; the loop makes it representable (§10.2) and prechecks it.

### 10.4 Zero-Step Slack Hard Caps

If an inequality slack imposes a hard cap `k <= rc_slack / d` with:

- `d > 0`, and
- `rc_slack = 0`,

then the cap is `k = 0`.

In the current algorithm this is treated as a bug, not as a suppressible
zero-progress case. The intended invariant is that such a direction should not
be produced by the maintained dual/conflict-analysis pipeline.

If a direction still has only a zero step at the current `theta`, the solver
abandons that `theta` level and decreases `theta` rather than rediscovering the
same blocked direction forever.

## 11. Applying an EPT

Conflict analysis produces a direction as a per-unit dual update. Applying an
EPT step of size `k` scales that differential update by `k` and adds it to the
current dual state.

Applying a step updates:

- Boolean-variable reduced costs
- inequality slack multipliers
- equality multipliers
- the global lower bound

The lower-bound increment uses the same effective RHS as step sizing, so
currently fixed literals contribute through their fixed value rather than
through reduced-cost updates.

Concretely:

- if a direction carries variable coefficient `c_j`, the signed reduced cost of
  `x_j` changes by `k c_j`
- if a direction carries inequality-slack coefficient `d_i`, the multiplier of
  inequality row `i` changes by `-k d_i`
- if a direction carries equality weight `w_i`, the multiplier of equality row
  `i` changes by `k w_i`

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

The test is run for every still-unfixed column after every EPT step, so its
cost per column governs the whole upper-bound path. Three things keep it cheap,
none of which changes which fixings are made:

- the condition `δ_∅ + rc(j) ≥ ub` is rewritten as `rc(j) ≥ ub − δ_∅` so the
  threshold is built once per step rather than a sum per column;
- an over-estimate of the largest remaining reduced cost is carried between
  steps, and the scan is skipped outright while that over-estimate proves no
  column can fix;
- each column is first tested in floating point, against a rounded-up bound of
  its reduced cost and a rounded-down bound of the threshold. Both roundings
  point away from firing, so the filter can only fail to reject; every column
  it does not reject is decided by the exact comparison as before.

## 13. What Most Distinguishes the Implemented Solver

Relative to a simple “VAC for linear rows” description, the implemented solver
is characterized by four algorithmic choices:

1. Boolean variables are kept in the original signed-variable formulation:
   negative coefficients are allowed, and there is no explicit complement
   variable machinery.
2. Root bound propagation is part of the solving loop and is rerun when the
   reduced-cost-fixed set grows.
3. Propagated reasons record a chronological cutoff, so conflict analysis is a
   single reverse traversal with no weakening: a later-fixed sibling is never
   resolved and simply remains in the direction as a leftover coefficient.
4. Arithmetic representability failures on variable updates are handled by
   abandoning the EPT and suppressing the offending variables via
   `rounding_zero`.

Those are the main algorithmic facts that matter when reading the current
codebase.
