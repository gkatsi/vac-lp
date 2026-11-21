# Slack variables as integer variables: design

Status, 16 November 2026: stages A to D are built and described in
ALGORITHM.md §9.5 and §9.6. This document plans the rest, up to the final
state. ALGORITHM.md describes the solver as it is; each part below moves there
as it lands.

## Where the code stands

The slack `s_i` of an inequality `a_i·x ≥ b_i` is an integer variable of
propagation and conflict analysis:

`a_i·x − s_i = b_i`,  `0 ≤ s_i ≤ U_i`,  `U_i = Σ_j max(a_ij, 0) − b_i`.

It is not a column of the matrix. What follows from that today:

- **Two copies of a learned row.** The LP holds `S`, with every slack
  substituted out. Propagation holds the slack form `R` in a propagator
  family of its own (`src/slack_rows.rs`), and `R` is recomputed from the
  final `S`.
- **Implied bounds are read, not recorded.** The bound row `i` implies on
  `s_i` through its literals is never on the trail. A row that mentions `s_i`
  wakes on every literal of row `i`. Cutting-planes analysis reads slack
  bounds as they stood at the position its walk has reached, and substitutes
  a slack by its row where a literal tightened its implied bound.
- **Division can lose propagation.** Three places in `src/cuts.rs` leave a
  trail entry unresolved because of a slack term:
  1. `prepare_reason`: the reason, divided, no longer forces its pivot, or
     implies a weaker slack bound than the one propagated;
  2. `resolve_entry`: the resolvent reads a tighter bound on the slack than
     the entry pushed;
  3. `resolve_against_resolvent`: a propagator's explanation with slack terms
     does not keep the conflict once prepared as a reason.
- **A bound with no reason.** Inside a θ level, `s_i ≤ u_i` with
  `u_i = ⌈θ/p_i⌉ − 1` holds because more slack would cost θ. This document
  calls it the **virtual bound** of `s_i` (the `≤`-side allowance of
  ALGORITHM.md §7.1): it is to an integer variable what a virtual fixing is to
  a 0/1 variable whose reduced cost is at least θ, and it is `u = 0` in that
  case. A learned row whose derivation read one is usually satisfied once the
  slack is substituted, and acts only through `R`.

## Final state

1. **A slack is a column.** Row `i` is the equality `a_i·x − s_i = b_i` with
   `s_i` a bounded integer column, and a learned row is one row over literals
   and slacks. `S`, the recomputation of `R`, the end-of-analysis substitution
   and the separate family go.
2. **Every bound change is a trail entry with a reason**, or a virtual bound.
   Row `i` pushes the bounds its literals imply on `s_i`, for each slack that
   occurs in another row. The trail holds no ladder of bound literals: after
   `s ≥ 1000` it never gets `s ≥ 999`, `s ≥ 998`, ….
3. **Rows wake on bound events.** An integer variable has two watch lists
   (lower bound moved, upper bound moved), not one per literal of its row.
4. **Division never costs propagation.** A virtual bound becomes a 0/1
   literal `[s ≥ u+1]`, a column of the model. A bound with a reason is
   resolved through that reason before the division.
5. **The proof log still writes 0/1 variables only.** Each slack is written in
   binary and each row is stated with its slacks expanded, by the emitter
   alone.

## The LP with slack columns

A learned row `k` is `Σ_j c_kj x_j + Σ_i g_ki s_i ≥ r_k`. With multipliers
`p`, the reduced cost of the column `s_i` is

`rc(s_i) = p_i − Σ_k g_ki·p_k`.

This is the multiplier row `i` has today in the substituted LP, so the two LPs
have the same optimum and the change is one of representation. What has to
read a bounded integer column:

- `ReducedCosts`: a signed reduced cost per slack column, apart from the row
  multiplier. A positive part prices the lower bound 0, a negative part the
  upper bound `U_i`, as `rc0` and `rc1` do for a 0/1 column.
- The bound: `−max(−rc(s_i), 0)·U_i` per slack column.
- EPT, the step caps (a cap is `rc(s_i) / g`), the dual certificate and
  `verify_dual`.
- Reduced-cost fixing, which on an integer column tightens a bound instead
  of fixing a value.
- The virtual bound: `s_i ≤ ⌈θ/rc(s_i)⌉ − 1` when `rc(s_i) > 0`, a seed like
  the virtual fixings.

A slack becomes a column when a second row first mentions it. Until then its
row is stored as today, so a run that learns no rows is unchanged.

The dual feasibility invariant extends over the slack columns with objective
coefficient 0. This is also the dual-side support that general integer
variables in the model need (stage E).

## Propagation

Bound consistency on a row reads an integer term `g·s` at `g·ub` or `g·lb`,
and tightens `s` when the rest of the row cannot reach the right-hand side:
`s ≥ ⌈(r − (max − g·ub)) / g⌉` for `g > 0`, symmetrically for `g < 0`.

Row `i` and its own slack:

- it reads bounds other rows pushed on `s_i` (its two sides with shifted
  right-hand sides, as today);
- it pushes `lhs_min − b ≤ s_i ≤ lhs_max − b` when a run of the row moves
  either bound and `s_i` is a column: one entry per run and bound, not one per
  fixing, with row `i` as the reason.

A row that mentions `s` is in the watch list of the bound it reads. Each watch
keeps the value the bound must pass before the row can propagate, and a move
that stops short of it skips the row in O(1). The value is absolute, so
several small moves add up correctly, and it is computed from the row's other
terms as they stood at the row's last run: it is rewritten at every run of the
row, and is a safe test only while a change to any other term also runs the
row. This spends time on skipped wake-ups and saves the memory of a watch per
literal of row `i`.

Knapsack fixing and F∅IC price a row with reduced costs. Their rule for an
integer term is an open question; at first they read it at its bounds.

## Conflict analysis

### LP analysis

A slack bound on the trail is resolved like a literal. A direction with
coefficient `γ` on `s_i` is damaged by the upper bound when `γ > 0` and by the
lower bound when `γ < 0`, and the bound's reason row enters the direction. A
virtual bound is terminal: it is the step cap. With every bound on the trail,
there is no choice between an implied and a propagated bound to make at the
reason's cutoff.

### Cutting-planes analysis

The resolvent is a row over literals and slacks. Each bound it reads is a
trail entry below the walk's position or a virtual bound, so the analysis no
longer reads bounds in the past or substitutes a row where a literal
tightened one, and the second of the three unresolved cases above cannot
arise.

### Division without losing propagation

Over 0/1 literals, division never costs propagation: each literal is either
falsified (rounding it up is free) or not (weakening it is free). An integer
slack bounded strictly inside its range breaks this, because one coefficient
covers both its open units `1..max` and its falsified units `max+1..U`.
Weakening the whole term also throws the falsified units away. Rounding the
whole term up also rounds the open ones.

Example: `2x + y + ŝ ≥ 4` with `ŝ ∈ [0, 3]`, the trail bound `ŝ ≤ 2` and y
open. The row forces x. Weakened, it becomes `2x ≥ 0`; rounded, it becomes
`x + ŝ ≥ 2`. Neither forces x. In the unary encoding `ŝ = s₁ + s₂ + s₃`, with
s₃ falsified, weakening y, s₁ and s₂ and then dividing gives `x + s₃ ≥ 1`,
which does force x. That conclusion has a linear reading in ŝ, but not one
with the coefficients of the divided row: `x + ŝ ≥ 3` is not implied (x = 1,
y = 1, ŝ = 1). What is implied is `3x + ŝ ≥ 3`, from `s₃ ≤ ŝ/3`, and in
general a clause `C ∨ [ŝ ≥ t]` is `t·C + ŝ ≥ t`. That form is not a way
around the literal: when the literal `[ŝ ≥ t]` has a coefficient `c > 1`, the
row read at `ŝ ≤ t−1` is short of the row with the literal at 0 by
`c − ⌈c/t⌉`, and in every case the row again has a slack term bounded
strictly inside its range, so the next division on it meets the same loss.

**What the literature does.** Mexi et al., *Cut-based conflict analysis in
mixed integer programming* (INFORMS J. Computing, 2025):

- §6, Algorithm 3. In a mixed binary program, a continuous variable whose
  bound in the reason is not its global one is first eliminated from the
  reason with the reason for that bound. Continuous propagation is always
  tight, so the combination still propagates the pivot (their
  Proposition 4).
- §7, general integers. They show that from the reason and conflict
  constraints alone, a globally valid inequality violated under the trail
  bounds may not exist (their Figure 3). In practice they aggregate anyway,
  which succeeds 72% of the time. A heuristic cMIR rescues about 3% of the
  rest, and otherwise they fall back to graph-based analysis. Their bounds
  with no reason are branching decisions; ours are the virtual bounds.
- §4.2 is separate from this plan but relevant: complementing relaxable
  variables and applying MIR (cMIR) dominates RoundingSat's division.

**The reduction, for a bound with a reason.** Let `E` be the reason of the
pivot, with a term `r·ŝ` whose bound `ŝ ≤ m` is a trail entry pushed by a row
`Q` (row `i` itself, or a learned row). §6 extends to integer slacks once `Q`
is divided first:

1. Write `Q` as `rest − c·ŝ ≥ d`. Weaken its unfalsified non-divisible
   literals and divide by `c`. This is RoundingSat's reduction with `ŝ` as
   the pivot.
2. The result `Q′` has `ŝ` with coefficient 1 and implies exactly `ŝ ≤ m`,
   with zero slack at `ŝ = m`. Before division `m = ⌊σ/c⌋`, where
   `σ = rest_max − d` is the most `c·ŝ` can be under the trail. After it, the
   falsified and divisible terms give `rest′_max − d′ = ⌊σ/c⌋`. The floor is
   what made integer propagation non-tight, and the division removes it.
3. `E + r·Q′` eliminates `ŝ` and keeps `E`'s propagation of its pivot
   exactly. What remains is literals, so dividing by the pivot's coefficient
   loses nothing.

Details the implementation must cover:

- **Recursion.** If `Q` has an integer term bounded strictly inside its
  range, that term is eliminated from `Q` first, in the same way. Its bound
  is earlier on the trail, so the recursion ends. The same preparation
  applies when the pivot is itself a slack bound, which removes the first of
  the three unresolved cases.
- **Row `i` as the reason.** When row `i` pushed the bound, `Q` is the
  slack's definition, which has coefficient 1 on `ŝ`, and the step is the
  substitution of the slack.
- **The pivot in `Q′`.** If the pivot occurs in `Q′` with the opposite sign,
  part of its coefficient cancels. The combination then still forces the
  pivot, or, when the pivot cancels entirely, is violated by the trail before
  the pivot and takes the resolvent's place.
- **Limits.** The recursion has a cap on depth and on the length of the
  combined reason. Past the cap or on overflow the entry is left unresolved as
  today. A virtual bound the recursion reaches takes its literal.
- **Proof.** `Q′` is a divided row added to another row before a second
  division. A derivation step today divides once and adds its extra rows
  undivided, so the prepared reason is a short derivation of its own.

On the example, take `Q: 3w + v − 2ŝ ≥ −5` with w and v false, which pushes
`ŝ ≤ 2`. Dividing `Q` by 2 gives `2w + v − ŝ ≥ −2`. Then
`E + Q′ = 2x + y + 2w + v ≥ 2`, which forces x, and dividing by 2 gives
`x + w + v ≥ 1`, which still forces x.

This puts nothing new on the trail or in the matrix, and introduces no
literals.

**A virtual bound.** When `m` is the virtual bound `u`, there is no reason to
resolve with, and the literal `ℓ = [ŝ ≥ u+1]` cannot be avoided. Replacing
`ŝ` by its upper estimate `u + (U−u)·ℓ` turns the term into a constant and a
falsified literal, which the division rounds up for free. The learned row
then contains `ℓ`.

This is the main case, not the rare one: on PB25 and MaxSAT 2024 the bound
is virtual in 99 % and 85 % of the entries left unresolved (NOTEBOOK.md,
"Slack terms that division cannot handle, by corpus").

`ℓ` is a 0/1 column of the model, created when an analysis first divides on
that slack at that bound, with two rows that define it:

`ŝ ≤ u + (U−u)·ℓ`  and  `ŝ ≥ (u+1)·ℓ`,

and an ordering row to each neighbouring literal of the same slack.

- With `ŝ` written as `a·x − b`, both are rows over `x` and `ℓ`. They need no
  slack column and no special propagator, so this part does not wait for the
  slack columns.
- Inside the θ level `ℓ` is virtually fixed to 0 by the ordinary rule, on its
  reduced cost ("Pricing the literal" below), and analysis treats it as a
  seed.
- Thresholds come only from virtual bounds, and only where an analysis
  divides on the slack. `u` depends on θ and on the slack's reduced cost,
  which a step can change, so nothing bounds the literals of a slack by the
  number of θ levels; the count is a measurement. Distinct (slack, bound)
  pairs on today's trajectory: at most 249 on an instance, median 15 where
  any is needed, and 2 on the instance with the most unresolved entries.
- In the proof, `ℓ` is an extension variable and the two rows are introduced
  by `red` at first use. An ordering row `ℓ_t′ ≤ ℓ_t` (`t′ > t`) is not found
  by unit propagation from the two rows it follows from, which are opposite
  inequalities over the same `a·x`: it is derived as the sum of
  `ŝ ≥ t′·ℓ_t′` and `ŝ ≤ (t−1) + (U−t+1)·ℓ_t`, in which `ŝ` cancels, divided
  by `t′` and saturated.
- A learned row containing `ℓ` need not be violated in the LP under the
  virtual bound. It acts through propagation in the pass that follows, as a
  learned row that read a virtual bound does today.

**Pricing the literal.** *Removed (2026-11-20).* Since the linearization
the literal's form (A) forces `ℓ = 0` from the virtual bound, and the
ablation found that pricing moved no bound (`NOTEBOOK.md`, "Pricing the slack
literals: ablation"). The literal's multiplier is now only what steps put on
its row (A), and the allowance is the row's own. The paragraph is kept for
the derivations it records. Write `ℓ_t = [ŝ ≥ t]`, with its rows
(A) `ŝ ≥ t·ℓ_t` and (B) `ŝ ≤ (t−1) + (U−t+1)·ℓ_t`. The coefficient `t` in (A)
stands for the `t` units below the threshold, so no unary decomposition of
the slack is needed: a slack of any range costs two rows per literal it
actually gets.

A multiplier `λ` on (A) lowers `rc(ŝ)` by `λ` and gives `ℓ_t` the reduced cost
`t·λ`. Its right-hand side is 0, so the bound does not change. With slack
columns this is setting the multiplier of (A); today, where the reduced cost
of the slack is its row's multiplier and (A) is written over `x`, the same
step takes `λ` off row `i`.

Once literals hold cost, the virtual bound counts it. `ŝ ≥ t` forces
`ℓ_t = 1` through (B), so the value `v` costs
`v·rc(ŝ) + Σ_{t ≤ v} rc0(ℓ_t)`, where `rc0(ℓ_t)` is the cost of `ℓ_t = 1`,
and the virtual bound is the largest `v` whose cost is below θ. With no
literal priced this is `⌈θ/rc(ŝ)⌉ − 1`.

Which literal is priced is decided from the slack's whole cost
`c = rc(ŝ) + Σ_t min(λ_t, rc0(ℓ_t)/t)`, its reduced cost with every
multiplier that can be moved back counted in, and `u = ⌈θ/c⌉ − 1`. One
literal carries the cost:

- The lowest existing literal with `t ≥ u+1` gets `λ = θ/t`, the least that
  fixes it, and the rest stays on the slack. When `t = u+1` that is nearly all
  of `rc(ŝ)`, and `ŝ ≤ u` then follows from (B) by propagation, with `ℓ_t = 0`
  as its reason.
- A higher literal is 0 through the ordering row `ℓ_t′ ≤ ℓ_t` between
  neighbouring thresholds of the slack, as a propagation. The ordering rows
  carry no multiplier.
- A lower literal keeps reduced cost 0 and stays unfixed: reaching it costs
  less than θ. A learned row that needs it at 0 is not in conflict at this
  level, which is right, since it was derived under a tighter bound.
- When no literal sits at `u+1`, pricing the lowest above it loosens the
  slack's bound to `min(t−1, ⌈θ/(c − θ/t)⌉ − 1)`. The loss is a unit when `t`
  is `u+2` or far above, and more in between: with θ = 1 and `c = 0.3`,
  `u = 3`, and `t = 6` leaves the bound at 5. With slack columns no multiplier
  is needed there: (A) reads `ŝ ≤ u` and propagates `ℓ_t = 0`. Before them,
  the alternative is to leave the cost on the slack and treat such an `ℓ_t`
  as virtually false because `t·c ≥ θ` (open question below).
- Where the slack has no literal at or above its bound, nothing changes: the
  virtual bound is a seed, as today.

The multipliers are set when the level's virtual bounds are, and reset when
the bound moves; both leave the bound unchanged. This is an argument on
paper, to be checked on instances in stage V. What it needs in detail:

- **At creation.** A literal created during an analysis has reduced cost 0,
  so the multiplier is moved when it is created, not at the next level:
  otherwise the learned row that contains it neither conflicts nor
  propagates for the rest of the level.
- **Representable steps.** `θ/t` is not dyadic unless `t` is a power of two,
  and rounding it down leaves `rc(ℓ_t) < θ`. The move is
  `λ = min(p_i, θ/t rounded up)`; `λ = p_i` still fixes `ℓ_t`, since
  `t ≥ u+1 = ⌈θ/p_i⌉` gives `t·p_i ≥ θ`.
- **The slack's bound before slack columns.** Moving `λ` off row `i` loosens
  the allowance computed from its multiplier. Row `i`'s `≤` side needs no
  correction: with `ℓ_t` at 0, (B) written over `x` is `a_i·x ≤ b_i + t − 1`,
  an ordinary row that propagates the same literals. The slack forms of other
  rows do need one, since until stage G nothing propagates a slack bound from
  (B): they read the virtual bound as defined above, which counts
  `rc0(ℓ_t)`, and `t−1` for the lowest `ℓ_t` that propagation made false. The
  value is kept per slack and updated when a literal of the slack is fixed or
  repriced, not recomputed at each read.
- **Analysis of that bound.** A bound `t−1` read from a false `ℓ_t` has the
  reason (B) with `ℓ_t`, in both analyses, and cutting-planes analysis
  replaces the reason's slack term through (B) as for a virtual bound. Where
  `ℓ_t` is virtually false, LP analysis must not take the step through (B)
  alone: its cap is `rc0(ℓ_t)/(U−t+1)`, against `p_i` for the step on row `i`
  it stands in for, shorter whenever `t < (U+1)/2`. The step lowers the
  multiplier of (A) as well, which changes the reduced costs of `x` as
  lowering row `i`'s does and lowers `rc(ℓ_t)` by `t` per unit, with
  capacity `E = min(λ_A, rc0(ℓ_t)/t)`. A step moves along one direction, so
  the two cannot be taken in turn: a candidate direction's weight `w` on row
  `i` is shared, `w·E/(E+p_i)` on (A) and the rest on row `i`, which keeps
  the cap `(E+p_i)/w` of the step before the move. The share is applied to
  each candidate as it is scored, after resolution, which cancels weights
  against the rows that carry them and would be redirected by a share
  applied as weights are added. A defining row blocked after a step through
  it failed to round takes no share. Without the step through (B), the
  slack's bound counts only `t·E` of `rc0(ℓ_t)`, the part (A) gives back:
  where other rows over `ℓ_t` have lowered its reduced cost, or (A)'s
  multiplier has gone, a bound read from the rest would have no step.
- **The reset.** The priced literal is the lowest with `t ≥ u+1`, for `u`
  computed from the whole cost `c` above, so the test does not read the
  multiplier the move itself reduced. Two events change it. A step that
  lowers `c` raises `u`: a literal with `t ≤ u` has its multiplier moved
  back. Lowering θ lowers `u`: a lower literal may become the one to price,
  and the one priced before holds more than `θ/t` and gives the excess back.
  (If θ is raised, as at the start of a later solve, `u` rises as after a
  step.) Steps on learned rows that contain `ℓ_t` change `rc(ℓ_t)`, and a
  step with (A) as a reason changes its multiplier, so a reset moves back
  `min(λ_A, rc0(ℓ_t)/t)`, not all of `λ`, and may leave the multiplier of (A)
  positive. That is sound and costs the slack that much of its bound.
- **Ordinary rows.** (A), (B) and the ordering rows are rows of the model like
  any other: knapsack fixing, F∅IC and reduced-cost fixing see them as they
  see a learned row, and so does LP analysis apart from the step above.

**The literal in the model.** It is added during the run that needs it,
without interrupting it: the solver's per-column state (reduced costs, trail,
column index, the caches of the VAC loop, the propagators, the names in the
proof log) grows during a run as its per-row state does when a row is
learned. It grows in two steps. The analysis that creates `ℓ` adds the
column to the model state at once (matrix, reduced costs, direction and
analysis buffers, propagators), with the rows over it. The loop's own
per-column state (the trail, the closure, the reduced-cost-fixing scan, the
root cache) takes it in where that pass ends, which is right after: a learned
row over `ℓ` acts through propagation in the next pass (above), so the
analysis that adds a column always ends its pass. Until then nothing but the
creating analysis reads `ℓ`, and it reads `ℓ`'s value (0 inside the level,
as a seed) from its own record of the literals it created, not from the
trail. Growing the trail in the middle of a pass is not needed for that and
would have to break the pass's borrow of it. The cost: a learned row
violated in the pass that learned it is analysed at once today, and takes one
more propagation pass when its analysis added a column. A row over `ℓ` is
rarely violated then, since `ℓ` is unassigned on that pass's trail and the
row must fail at both its values. To the user a literal and its rows are no
different from a learned row: the literal takes the next `VarId`, so a later
`add_variable` gets the one after, and its rows are learned rows. A proof
tracer is told of the column (`ProofTracer::variable_added`, and its
counterpart over the C++ bridge) before the first row that mentions it, and
the defining rows reach it as learned rows whose derivation is a `red` step
introducing that variable. They stay across solves. When a
model row changes and the learned rows are dropped, a literal's defining and
ordering rows are kept, with their multipliers moved back to row `i`: they
define the literal and follow from no other row. The exceptions are a change
to row `i` itself (`modify_constraint`, `decompose_slack`), where the rows over
the old `a_i·x − b_i` no longer describe the slack, and a row `i` that goes
with the learned rows, a learned row or a defining row of a literal retired in
turn, whose (A) `a_i·x − t·ℓ ≥ b_i` would still impose the dropped
`a_i·x ≥ b_i` at either value of `ℓ`. The literal is then retired. Its
rows are dropped with the learned rows, all of which go, its column stays as
an unused 0/1 column with objective 0, and its `VarId` is not reused. Removing
literals no row needs is a possible later garbage collection.

Constraint programming solvers usually keep such a literal implicit, as a
view of the variable's bounds, to keep the number of variables down. The
count above says that is not needed here; it stays the alternative if a
corpus shows otherwise.

## Proof

Each slack is written in binary over fresh bits, `s = Σ w_k y_k`, with the two
sides of its definition introduced by `red` (VERIPB.md, "Slacks in binary").
Divisions and saturations of slack terms are followed by literal axioms on the
bits that raise each to the analysis's coefficient, so the proof derives
exactly what the analysis holds. With slack columns, the emitter expands the
slacks of a row when it states it; nothing else in the proof changes.

## Measurements (stage M, 16 November 2026)

NOTEBOOK.md, "Slack terms that division cannot handle, by corpus": PB25,
MaxSAT 2024 and the WCSP instances of the 345-instance sample, in a cut mode.
What they settle:

- **One unresolved case matters**: the reason that, divided, no longer forces
  its pivot. The other two fired once and never in 1070 runs.
- **The bound is mostly virtual**: 65,434 of 76,532 entries on MaxSAT, 42,003
  of 42,285 on PB25. Bounds with a reason dominate only on Grid and DBN. So
  the virtual-bound literal comes before the reduction.
- **The literals are few** (above), so they are columns.
- **Keeping slack terms on learned rows pays everywhere**: against the
  substituted row alone, the bound is higher on 131 and lower on 12 MaxSAT
  instances, 89 and 36 on PB25, 72 and 19 on Auction.
- **Watches per literal are the memory cost**: about 400 watched variables per
  learned row with slack terms on PB25.

Not measured: the trail entries that pushed bounds would add (only a lower
estimate, one move per 8 to 14 runs of a learned row with slack terms), and
the caps the reduction needs.

## Ticks

Each new region is marked with `trace_scope!` from its first commit and
charged with `items =`: a bound entry pushed by row `i` and its undo, a
skipped wake-up, the reduction (per term of the reasons combined), a
virtual-bound literal created (per term of its rows), a multiplier moved to
or from a defining row (per term of the row, since each column's reduced cost
is touched), the update of a slack's virtual bound over its literals, and the
growth of the per-column state when a column is added during a run. Calibrate
once built (TICKS.md).

## Stages

A to D. Done: trail entries for slack bounds, rows reading them, learned rows
   keeping their slacks in a second form, the repeated-row guard removed
   (NOTEBOOK.md, "Slack variables in cutting-planes analysis").

M. Done: the measurement above.

V0. **Columns added during a run**, the infrastructure of stage V: a run can
   add a 0/1 column with objective 0 and rows over it, and continue. Tested
   by an internal hook that adds a column and a row mid-run, once with
   `--prooflog` and VeriPB on the result, since the proof's variable names
   grow too, and once through a proof tracer, which must be told of the
   column before any row that mentions it; with nothing added, bounds and
   ticks are unchanged.
   Done (2026-11-16): `--test-columns <n>` (`PropagationOptions::test_columns`,
   *Tooling*, the policy object `TestColumns`) adds, after a learned row,
   the column `ℓ = [s_e ≥ ⌈U/2⌉]` for the conflicting model row `e` and its
   two defining rows. The analysis that adds a column ends its pass, where
   the loop's per-column state takes it in ("The literal in the model").
   VeriPB checks the written proofs (two regression instances with up to 200
   columns; 78885 proofs of random LPs, 6599 with columns, under eight cut
   configurations, three with an upper bound and perturbation); the tracer
   test checks the order and the proof it is told; an edit of another row
   keeps the definitions and an edit of `e` retires the column; a logged
   solution is extended over the columns. The debug soak
   (`random_debug.py`, both backends, `--test-columns 6` with and without
   `--cut-mode always` on every configuration) is clean. Default bounds and
   ticks match `main`.

V. **Virtual-bound literals** as columns with their two defining rows,
   written over `x`. The reason's term on a virtually bounded slack is
   replaced by the literal before the division, and the literal at a level's
   virtual bound is priced through its defining row. Accepted when the entries
   left unresolved are those whose bounds all have a reason, lost conflicts
   stay 0, the debug soak is clean and VeriPB accepts the moved instances.
   Bounds move both ways and are not the criterion, so pricing is checked
   apart from them: a direction that reads the bound of a priced slack gains
   at least what it gains on row `i` with the multiplier moved back (a debug
   assertion during the soak). The gain is compared, not the step's length:
   where `ℓ`'s reduced cost runs out, the shared step ends earlier and can
   gain more. With cuts off nothing changes.
   Status (2026-11-21): the entries left under a virtual bound are only
   those the depth cap on literal chains refuses (F2's counts).
   A reason that still loses its pivot is prepared a third time, with each
   term the division would weaken and whose bound its own row's literals
   imply replaced by the slack's definition (`expand_slack_terms`;
   NOTEBOOK.md, "Expanding slack terms in reasons"). Terms under a
   pushed bound are handled by the reduction of stage F2.
   In two steps:

   V1. **The literal, unpriced.** `--slack-literals`
      (`PropagationOptions::slack_literals`, *Experimental*). When a reason
      divided no longer forces its pivot and a term on a slack under a
      virtual bound is what it lost, the reason is prepared again with each
      such term replaced by its literal, which the run's registry
      (`slack_literals.rs`) supplies or the analysis creates; the run adds
      the column and its rows before the learned row and ends the pass. The
      analysis reads a literal as 0 below the wall when the slack's virtual
      bound is below its threshold. The registry lasts one run.
      Done (2026-11-17), without pricing, so a literal's reduced cost is 0:
      a learned row over it does not conflict while the literal is open, and
      may force it to 1 (below). VeriPB checks the written proofs (108756
      proofs of random LPs, 715 with literals substituted, under the cut
      configurations of V0; `experiments/2026-11-17-slack-literals`); the
      tracer test checks the order. The debug soak (`random_debug.py`, both
      backends, `--slack-literals --cut-mode always`) is clean. Default
      bounds and ticks match `main`. On PB24-opm2-z7-s2 (3·10^9 ticks), 33
      literals replace 118 terms, and the 90 entries left unresolved all
      read a virtual bound: a learned row had forced the run's literal to 1.
      A table explanation sums equalities, so a reason read against the
      resolvent never substitutes (a debug assertion).

   V2. **Pricing** (removed 2026-11-20; see "Pricing the literal"), as in "Pricing the literal": the multiplier on (A) at
      creation and at each level, the virtual bound counting the literals'
      costs, the resets, the rule in LP analysis, the ordering rows, and the
      registry kept across solves.
      In progress (2026-11-17), first part: the first literal created on a
      slack is priced at creation (`slack_literals::price`); the slack's
      allowance counts its cost through (A) (`RootCache::allowance_of`); and
      LP analysis shares each candidate's weight on the row with (A)
      (`conflict::Splits`, "Analysis of that bound"). Further literals on a
      slack stay unpriced (`literals_unpriced`). On PB24-opm2-z7-s2
      (3·10^9 ticks) 18 literals replace 42 terms (14 priced) and 10 entries
      stay unresolved, against 33, 118 and 90 in V1; all 10 read a virtual
      bound. VeriPB checks the written proofs (proof fuzz, 225612 runs, 1490
      with literals). Default bounds and ticks are unchanged. The debug soak
      (both backends, seed 6, 1200 s) is clean but for one closure-check
      failure that `main` had too, without the flag, fixed there by
      463911cc and merged.
      Before that, the soak found
      three ways for the bound to be read with no step to take it down, each
      a `k = 0` panic: a share applied as weights were added, which slack
      resolution then redirected; the allowance counting cost of `ℓ` that
      (A) cannot give back; and a share lost to a blocked (A) or to a
      division the rational backend cannot form.
      Second part (2026-11-17): a slack may have several literals, with
      an ordering row between neighbouring thresholds, added after the
      row learned with the new literal and derived as in "A virtual
      bound" above (`slack_literals::ordering_row`). The price is reassigned
      (`SlackLiterals::reprice`) when a literal is created and after
      every θ change (lowering, restart, and the move of a perturbed
      run): each literal of the slack gives back what `min(μ_A,
      rc1(ℓ)/t)` allows, from all of them, since a restored dual
      solution may hold multipliers where the registry no longer prices,
      and the lowest literal with `t·p_i ≥ θ` takes `θ/t`. A new literal
      at the virtual bound plus one is that literal, and takes the price
      from a higher one, which its ordering row keeps false. A literal
      that rows over it have given a cost at 0 (`rc0(ℓ) > 0`) is not
      priced: the move would lower a cost counted in the bound (the
      debug soak's `--verify-dual` found this). VeriPB checks the written
      proofs (proof fuzz, 85210 runs, 540 with literals; six PB25
      instances at 3·10^8 ticks with 116 ordering rows between them). The
      debug soak (both backends, seed 9, 600 s) is clean.
      The reset on a step: after each step, a slack whose row, whose
      literals' rows (A) or (B), or whose literals the step changed
      (`SlackLiterals::touched`) is repriced when the slack can now reach
      its priced literal, `t·c < θ` (`SlackLiterals::priced_reachable`),
      and the root cache is patched for the rows and columns that moved,
      in the same patch as the step's. Repricing every slack the step
      touched would also top a priced literal back up to `θ/t` after a
      share of the step went through its (A), keeping it false within the
      level. On the 27 of the 200 smallest PB25 instances that create
      literals (3·10^8 ticks), against no reset on a step, that rule
      raises the bound on 15 and lowers it on 10; the rule kept raises
      it on 14 and lowers it on 9; between the two, 13 against 11. The
      wider rule reprices five times as often (median 466 a run against
      71), so the plan's rule is kept. Both gain most on
      PB24-mult_diagcomm_opt_less_teq_nbits_08 (−18297.9 to −8202.2
      and −7642.5). VeriPB checks the written proofs (proof fuzz, 84629
      runs, 540 with literals, and the six PB25 instances above), and the
      debug soak (both backends, seed 11, 600 s) is clean. Its first
      version patched the root cache in a second call after the step's,
      which queued a column changed by both twice: the soak found it as
      "virtual assignment is on trail".
      The registry across solves (2026-11-18): the literals are kept
      with the learned rows (`LearnedRows::literals`), so a later solve
      reuses a literal at a threshold instead of defining a second one, and
      a literal is retired with its defining rows when they are dropped
      (`SlackLiterals::retire`); its column stays. Each solve starts by
      repricing every slack, which moves back multipliers a change left on
      (A) up to what `min(μ_A, rc1(ℓ)/t)` allows.
      `slack_literals_are_kept_across_solves` (prooflog_tests.rs) fails
      with a registry rebuilt at each solve. The sweep
      `slack_literals_across_solves` (prooflog_fuzz.rs: 3 to 5 rows, then 1
      to 3 rows added or changed, a solve after each) checks that no
      threshold has two literals, that each bound is at most the
      enumerated optimum, and each proof with VeriPB. On the cluster, 20
      seeds of 10^5 instances per backend checked about 301000 proofs
      (`experiments/2026-11-18-literals-across-solves/`); of its 169
      failures 129 kept their reason, all budgets spent, and the first of
      each task lost it to the runner. The rerun with the guard below and
      the runner fixed checked 300190 proofs, none rejected and none left
      unchecked, with no threshold holding two literals and no bound above
      the optimum; its two failures are the F∅IC loops below. Of the
      budgets spent in the first run, most are instances on which `--cut-mode always`
      learns rows without end, the progression of OPEN_THREADS.md,
      "Endless learning in `--cut-mode always` on table models", here
      caused by the literals (the reason that does not propagate when
      divided is a literal's (A)); the binary before this change does the
      same. Others loop in F∅IC at the start of a later solve
      (OPEN_THREADS.md, "F∅IC does not end after a change, with literals").
      `LEARN_STALL_ROWS` (cuts.rs) stops the learning. With literals no run
      reaches it since 2026-11-21, and debug builds assert that none does;
      without them it stays (OPEN_THREADS.md, the learning-stall thread).
      The acceptance assertion (2026-11-18,
      `Splits::assert_shares_lose_no_gain`): each scored candidate with
      shares gains at least what it gains unshared with the multipliers
      moved back, up to the rounding of the share. It found that a share
      had 12 to 22 significant bits instead of 30, because
      `Dyadic::checked_div_toward_zero` limited its shift for a long
      divisor; that cost up to 7.5·10^-5 of a step's gain and is fixed. The
      debug soak (both backends, seed 21, 300 s, 88394 runs) and seven PB25
      instances at 3·10^8 ticks hold it; halving the shares makes it fail.
      Those instances still leave entries unresolved under a virtual bound
      (36 of 46 on PB06-s3-3-3-1pb), which stage V does not accept.
      Most of those entries had `ℓ = [s ≥ u+1]` true on the trail with `s`
      under the virtual bound `u`: a contradiction nothing detected. Each
      literal now has the slack forms of (A) and (B), `s − t·ℓ ≥ 0` and
      `(U−t+1)·ℓ − s ≥ −(t−1)`, the linearization of `ℓ ⇔ s ≥ t`, propagated
      by the family of learned rows on explicit bounds only: a literal's
      value moves the slack's bounds, a bound (the virtual one included)
      fixes the literal, and a slack with no value left is a conflict. In
      analysis, a literal false by the virtual bound is a seed, and a slack
      term at a bound an assigned literal states is replaced by that literal,
      on either side.
      A slack form's explanation in LP analysis rounds its multiplier as row
      resolution does: the threshold is rarely a power of 2, and an exact
      quotient would abort the analysis on the dyadic backend.
      The step through (B), the shares of the Farkas oracle's directions
      and the pricing constants went with the pricing of literals
      (fab1aa2a, NOTEBOOK.md, "Pricing the slack literals: ablation"); in
      stage G (B) is a row of the LP and a step through it is an ordinary
      step. Tick rates with literals were checked on 2026-11-21: inside
      the band, nothing re-priced (NOTEBOOK.md, "Why reason entries stay
      unresolved").

F1. **Row `i` pushes its slack's bounds**, for slacks that occur in a learned
   row; rows wake on bound events. Cutting-planes analysis drops the reading
   of bounds in the past and the substitution at a literal. This simplifies
   the code and saves the watches; the cases it removes almost never fire, so
   no bound is expected from it.
   Done lazily (2026-11-21): a form that reads the implied bound records it
   on the trail with its row as reason; analysis reads the trail only and
   cancels a term through its bound's source (NOTEBOOK.md, "One source per
   slack bound"). Rows do not push eagerly and nothing wakes on bound events,
   so the watches are not saved; that remainder is left to stage G, where a
   slack bound is a column bound and rows wake on it as on any other.

F2. **The reduction** for bounds with a reason. Accepted when no entry is left
   unresolved except past a limit, with the checks of stage V. It matters on
   Grid and DBN.
   Implemented (`reduce_slack_terms`; NOTEBOOK.md, "Cancelling slack terms with
   the reasons of their bounds"). **Accepted (2026-11-21, 16f37e53):** each
   unresolved entry records its cause; on the 923-instance corpus every one
   is past a limit: the depth cap on literal chains (13615 entries, 104
   instances, 6 of them inside a bound's reason) or the 4096-literal cap
   (57, 5). A bound's reason is weakened of its non-false literals before it
   is added, and literals are substituted again after a reduction
   (NOTEBOOK.md, "Why reason entries stay unresolved").

G. **Slack columns**: the single form of "The LP with slack columns". The two
   copies and the family go. `le_allowance` and "allowance" are renamed to the
   virtual bound here. Re-pin the manifests of the cut modes; the default
   configuration's bounds and ticks are unchanged.
   **Not done (decided 2026-11-21).** The LP is the same either way (`R`
   substituted is `d·S`), so G's gain is time, and what slack columns in the
   LP remove, the propagation of `S`, is 0.58 % of the ticks on the
   923-instance corpus with `--slack-literals --cut-mode always` (median
   0.05 % per instance, 4 instances at 10 % or more), against a change to the
   dual state, the step, reduced-cost fixing, the certificate and the proof.
   The slack-form family costs more, 7.8 % (up to half of a run); its cost is
   a propagation matter, independent of slack columns: 73 % of it is runs
   woken by the form's own literals, 1.1 % of them productive, and the
   wake-ups on the literals of a slack's row, which bound events would
   replace, are 0.5 % of the ticks (`experiments/2026-11-21-g-estimate`;
   PERF_FINDINGS.md item 11). The dual side waits for E.

E. (Later.) General integer variables in the model, on G's dual side.

## Open questions

- Knapsack fixing and F∅IC on a row with integer terms.
- Whether a negative reduced cost on a slack column is ever worth taking:
  its upper bound `U_i` is implied by its row, so it adds nothing at the LP
  optimum.
- The caps of the reduction (depth, length).
- Before slack columns, whether a literal above the virtual bound
  (`t > u+1`) is priced, which loosens the slack's bound, or is left
  unpriced and treated as virtually false through (A), which keeps the bound
  and needs a rule of its own in LP analysis. Stage V2 prices it. The slack
  form of (A) now also sets such a literal to 0 from the virtual bound, so
  whether pricing it is still needed can be measured.
- cMIR instead of division for literals (Mexi et al. 2025, §4.2), which
  dominates it.
