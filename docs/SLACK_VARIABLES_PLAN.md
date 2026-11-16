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
keeps the margin below which a move cannot make the row propagate, and a
smaller move skips the row in O(1). This spends time on skipped wake-ups and
saves the memory of a watch per literal of row `i`.

Knapsack fixing and F∅IC price a row with reduced costs. Their rule for an
integer term is an open question; at first they read it at its bounds.

## Conflict analysis

### LP analysis

A slack bound on the trail is resolved like a literal. A direction with
coefficient `σ` on `s_i` is damaged by the upper bound when `σ > 0` and by the
lower bound when `σ < 0`, and the bound's reason row enters the direction. A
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
which does force x. That conclusion is not linear in ŝ: the closest linear
reading, `x + ŝ ≥ 3`, is not implied (x = 1, y = 1, ŝ = 1).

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

**The reduction, for a bound with a reason.** Let `R` be the reason of the
pivot, with a term `r·ŝ` whose bound `ŝ ≤ m` is a trail entry pushed by a row
`Q` (row `i` itself, or a learned row). §6 extends to integer slacks once `Q`
is divided first:

1. Write `Q` as `rest − c·ŝ ≥ d`. Weaken its unfalsified non-divisible
   literals and divide by `c`. This is RoundingSat's reduction with `ŝ` as
   the pivot.
2. The result `Q′` has `ŝ` with coefficient 1 and implies exactly `ŝ ≤ m`,
   with zero slack at `ŝ = m`. Before division `m = ⌊σ/c⌋`, where σ is `Q`'s
   slack. After it, the falsified and divisible terms give
   `rest′_max − d′ = ⌊σ/c⌋`. The floor is what made integer propagation
   non-tight, and the division removes it.
3. `R + r·Q′` eliminates `ŝ` and keeps `R`'s propagation of its pivot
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
`R + Q′ = 2x + y + 2w + v ≥ 2`, which forces x, and dividing by 2 gives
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
- Thresholds come only from virtual bounds, and `u` depends only on θ. So a
  slack gets at most one literal per θ level, and only where an analysis
  divides on it. Measured: at most 249 literals on an instance, median 15
  where any is needed, and 2 on the instance with the most unresolved
  entries.
- In the proof, `ℓ` is an extension variable and the two rows are introduced
  by `red` at first use.
- A learned row containing `ℓ` need not be violated in the LP under the
  virtual bound. It acts through propagation in the pass that follows, as a
  learned row that read a virtual bound does today.

**Pricing the literal.** Write `ℓ_t = [ŝ ≥ t]`, with its rows
(A) `ŝ ≥ t·ℓ_t` and (B) `ŝ ≤ (t−1) + (U−t+1)·ℓ_t`. The coefficient `t` in (A)
stands for the `t` units below the threshold, so no unary decomposition of
the slack is needed: a slack of any range costs two rows per literal it
actually gets.

A multiplier `λ` on (A) lowers `rc(ŝ)` by `λ` and gives `ℓ_t` the reduced cost
`t·λ`. Its right-hand side is 0, so the bound does not change. With slack
columns this is setting the multiplier of (A); today, where the reduced cost
of the slack is its row's multiplier and (A) is written over `x`, the same
step takes `λ` off row `i`.

A slack has one virtual bound `ŝ ≤ u` at a time, so one literal carries the
cost:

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
- When no literal sits at `u+1` and the lowest above it is much higher, the
  slack keeps almost all of its reduced cost and its own virtual bound, which
  `λ = θ/t` can loosen by a unit. With slack columns no multiplier is needed
  there: (A) reads `ŝ ≤ u` and propagates `ℓ_t = 0`.
- Where the slack has no literal at or above its bound, nothing changes: the
  virtual bound is a seed, as today.

The multipliers are set when the level's virtual bounds are, and reset when
the bound moves; both leave the bound unchanged. This is an argument on
paper, to be checked on instances in stage V.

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
virtual-bound literal created. Calibrate once built (TICKS.md).

## Stages

A to D. Done: trail entries for slack bounds, rows reading them, learned rows
   keeping their slacks in a second form, the repeated-row guard removed
   (NOTEBOOK.md, "Slack variables in cutting-planes analysis").

M. Done: the measurement above.

V. **Virtual-bound literals** as columns with their two defining rows,
   written over `x`. The reason's term on a virtually bounded slack is
   replaced by the literal before the division, and the literal at a level's
   virtual bound is priced through its defining row. Accepted when the entries
   left unresolved are those whose bounds all have a reason, lost conflicts
   stay 0, the debug soak is clean and VeriPB accepts the moved instances.
   Bounds move both ways and are not the criterion. With cuts off nothing
   changes.

F1. **Row `i` pushes its slack's bounds**, for slacks that occur in a learned
   row; rows wake on bound events. Cutting-planes analysis drops the reading
   of bounds in the past and the substitution at a literal. This simplifies
   the code and saves the watches; the cases it removes almost never fire, so
   no bound is expected from it.

F2. **The reduction** for bounds with a reason. Accepted when no entry is left
   unresolved except past a limit, with the checks of stage V. It matters on
   Grid and DBN.

G. **Slack columns**: the single form of "The LP with slack columns". The two
   copies and the family go. `le_allowance` and "allowance" are renamed to the
   virtual bound here. Re-pin the manifests of the cut modes; the default
   configuration's bounds and ticks are unchanged.

E. (Later.) General integer variables in the model, on G's dual side.

## Open questions

- Knapsack fixing and F∅IC on a row with integer terms.
- Whether a negative reduced cost on a slack column is ever worth taking:
  its upper bound `U_i` is implied by its row, so it adds nothing at the LP
  optimum.
- The caps of the reduction (depth, length).
- cMIR instead of division for literals (Mexi et al. 2025, §4.2), which
  dominates it.
