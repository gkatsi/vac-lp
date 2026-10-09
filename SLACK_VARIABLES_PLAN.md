# Slack variables as integer variables: design

Status, 9 October 2026: stages A and B built, stage C built in a first form
(ALGORITHM.md §9.6 describes it). ALGORITHM.md describes the solver as it is;
each part below moves there as it lands.

What the first form of stage C leaves out:

- every slack term of a resolvent has `g > 0`, so only lower bounds on slacks
  are pushed, and only upper bounds are read by `R`; the trail supports both;
- cutting-planes analysis does not resolve slack bounds (a reason that read
  `lb_i` is taken without it, and the resolvent may then not be violated);
- LP analysis resolves a slack bound whenever the direction reads it, without
  the "tighter at the cutoff" choice below;
- the slack form lives for one VAC run: a row learned in an earlier solve is
  propagated as `S` only;
- an explanation in cutting-planes analysis needs integral weights, so `R`
  explains a literal there only when its coefficient divides the pivot's.

## Goal

The slack `s_i` of an inequality `a_i·x ≥ b_i` becomes an integer variable of
propagation and conflict analysis, with bounds of its own:

`a_i·x − s_i = b_i`,  `0 ≤ s_i ≤ U_i`,  `U_i = Σ_j max(a_ij, 0) − b_i`.

Today `s_i` exists only in the LP (its reduced cost is the row multiplier
`p_i`) and, inside a θ level, as the `≤`-side allowance `s_i ≤ u_i` (§7.1).
Cutting-planes analysis carries it as a variable but substitutes it back at
the end, which drops the allowance; the learned row is then satisfied and the
same conflict returns (NOTEBOOK.md, 2026-10-09; the workaround is 317c7bb1).

With `s` an integer variable:

- learned rows keep their `s` terms, so a row derived from an allowance is
  violated by the trail as soon as it is learned;
- a learned row can tighten `s` (`s_i ≥ k`), and row `i` passes that on to its
  literals, deductions the substituted row does not make;
- the `≤` side stops being a separate mechanism: it is row `i` propagating with
  `s_i ≤ u_i`;
- it is the support for general integer variables in the model, later.

## What does not change: the LP

The LP never sees `s` as a column of any row but its own. A row that mentions
`s_i` is kept in the LP matrix with `s_i` substituted (`s_i = a_i·x − b_i`):
`S = R + Σ g_i·(a_i·x − s_i − b_i)` for a row `R` over `(x, s)`. Row `i`
already implies `0 ≤ s_i ≤ U_i`, so the two LPs are the same polytope.

So `s_i`'s reduced cost stays `p_i`, multipliers keep their signs, and EPT,
reduced-cost fixing, the dual certificate and `verify_dual` are untouched. In a
direction, `R` is the combination `S − Σ g_i·row_i`: a positive slack
coefficient `g_i` on row `i`, which already caps the step at `p_i / g_i`
(§10.4). This is what an overshoot conflict on a `≤` side produces today.

### The two copies, and what they cost (decision to revisit)

`S` and `R` are one constraint. `S` is `R` with each `g_i·s_i` expanded; it is
kept so that the LP sees no slack outside its own row. That is a choice, made
to leave the dual side untouched for now, and its costs are:

- **Memory.** Every learned row with slack terms is stored twice: `R`'s literal
  part in the propagation matrix and `S` in the LP matrix. `S` carries the
  expansion of each `s_i` over row `i`'s literals, so it can be much longer
  than `R` when row `i` is long.
- **Two representations to keep consistent.** `R` must be derived from the
  final `S` (after saturation and division), every reader must know which one
  it holds, and a bug that lets them drift apart is a soundness bug.
- **The LP reasons over the expansion.** Gathering and EPT updates on a learned
  row touch `S`'s longer support rather than `R`'s.
- **Special treatment of slack variables.** Slacks are integer variables in
  propagation and conflict analysis but not in the LP. With general integer
  variables in the model (stage E), those will be LP columns with reduced
  costs of their own, and slacks will be the one kind of integer variable
  treated differently. At that point the single form is the natural design:
  `R` everywhere, each slack with a reduced cost of its own
  (`p_i − Σ_k g_ik·p_k`) separate from the row multiplier, read by
  `ReducedCosts`, EPT, the step caps, the certificate and `verify_dual`, and
  the expansion done only by the proof emitter when it writes rows for VeriPB.
  Revisit this decision then, or earlier if the memory cost shows on a corpus.

The proof log keeps substituting too (VeriPB has 0/1 variables only): a row is
stated as `S`, and a step that cites `R` cites `S`. Nothing about the proof
changes except where a derivation pivots on `s` (below).

## The bounds of `s_i`

`s_i` has three sources of bounds:

1. **Implied by row `i`** from the literals: `lhs_min − residual ≤ s_i ≤
   lhs_max − residual` in `ConstraintSlack` terms. These are never written to
   the trail; they are read in O(1) when needed. Writing them would put an
   entry on the trail for nearly every fixing.
2. **The θ allowance** `s_i ≤ u_i`, a seed, as today: the `le_allowance` array,
   rebuilt with the seeds and patched when a step changes `p_i`. It precedes
   every propagation, so it needs no trail position, and conflict analysis
   treats it as terminal, as it does any seed.
3. **Propagated** by a row that mentions `s_i` (a learned row): a trail entry
   with a reason, as a literal has.

The effective bounds are the intersection: `lb_i = max(0, implied_lb,
propagated_lb)`, `ub_i = min(implied_ub, u_i, propagated_ub)`. Only the
propagated part is new state.

## Trail

The Boolean trail stays as it is on the hot path. Bound entries go in the same
chronological sequence, so that a reason's cutoff (`antecedent_end`) and the
reverse walk of conflict analysis order literals and bounds alike.

- `literals: Vec<i32>` gains a tagged encoding for a bound entry: an index into
  a side vector `bounds: Vec<BoundEntry>`. Boolean entries keep `±(var+1)`.
  The tag must be cheap to test; candidate: bit 30 set on a positive value
  (VarId stays below 2^30, which is asserted).
- `BoundEntry { row: ConstraintId, lower: bool, value: i64, previous: i64,
  reason: Reason }`. `s_i` can be tightened several times, so unlike a literal
  it can appear more than once; `previous` restores on truncation.
- Per row: `prop_lb[i]`, `prop_ub[i]` (initially `0` and `NO_BOUND`).
- Iterators that return `VarId` (`iter_rev_above`, `entries_from`, `var_at`)
  become iterators over `Entry::{Lit(VarId, bool), Bound(index)}`. There are
  about ten call sites (conflict analysis twice, cutting-planes analysis twice,
  root closure and replay in `vac.rs`, one propagator).
- `truncate` undoes bound entries along with literals.

## Propagation

### Row `i` (any inequality)

Bound consistency on row `i` reads `s_i`'s propagated bounds:

- the `≥` side tests `a_i·x ≥ b_i + lb_i` (residual raised by `prop_lb[i]`);
- the `≤` side tests `a_i·x ≤ b_i + min(u_i, prop_ub[i])`. The `≤` side then
  exists whenever either bound is finite, not only inside a θ level.

These are today's two sides with shifted right-hand sides. Row `i` does not
write bounds on `s_i` (they are implied, source 1).

### Rows over `(x, s)`: learned rows

A learned row is kept in the matrix as `S`, with all four of a row's
instances: bound consistency on both sides, knapsack fixing and F∅IC. The last
two price the row with the LP's reduced costs, which belong to `S`, so they
cannot run on `R`.

`R` (its literal terms and the slack terms `(i, g_i)`) is held by a propagator
family of its own, one instance per learned row with slack terms. `R` is
computed from the final `S` (after its saturation and division), as
`S − Σ g_i·(a_i·x − s_i − b_i)`, so the two describe the same set of solutions;
the gcd that divides `S` is taken over the `g_i` as well, so that `R` stays
integral. The instance runs bound consistency on `R`, reading `ub_i` for
`g_i > 0` and `lb_i` for `g_i < 0`:

- it detects a conflict when `max(R) < rhs`;
- it forces literals as bound consistency does;
- **it tightens `s_i`**: for `g_i > 0`, `s_i ≥ ⌈(rhs − (max(R) − g_i·ub_i)) /
  g_i⌉`, pushed as a bound entry if it beats `lb_i`, and symmetrically for
  `g_i < 0`. It then enqueues row `i`.

It watches `R`'s literals and the literals of each row `i` (they move the
implied bounds), and a pushed bound on any `s_i` wakes it. Learned rows are
few, so the instance scans `R` when it runs rather than keeping running sums;
that is a charge point of its own. It does not run in the root closure: there
is no allowance at the root, and `R` with implied bounds deduces nothing that
`S` does not.

The family's explanation of a propagation is the combination
`S − Σ g_i·row_i`, a negative weight on each inequality row `i`, which in a
direction is a positive slack coefficient (above).

## Conflict analysis

### LP analysis (§9)

A slack bound on the trail is resolved like a literal, but in the slack
coefficient of the direction:

- a direction with slack coefficient `σ` on `s_i` is damaged by `ub_i` when
  `σ > 0` and by `lb_i` when `σ < 0`;
- the allowance `u_i` (source 2) is terminal: it is the step cap, as today;
- an implied bound (source 1) is resolved by adding row `i` (its `≥` side for
  `ub`, as the substitution `s_i = a_i·x − b_i`); this is the only source when
  nothing was propagated, and it is today's behaviour;
- a propagated bound (source 3) is resolved through its reason row `R`, which
  enters the direction as `S − Σ g·row` (weights on the LP rows).

Which source bound a propagation is decided at the reason's cutoff. When a
propagated and an implied bound both exist before it, the tighter at the
cutoff is taken; the implied one at the cutoff costs one scan of row `i` over
literals fixed before it, and only in that case.

### Cutting-planes analysis (§9.5)

Built (stage C). The resolvent carries slacks as integer variables in
`[0, U_i]` under the full rule set:

- reasons in slack form: a `≤` side is `s − a·x ≥ −b` (its bound read: the
  allowance or a trail ub before the reason's cutoff), a `≥` side that read a
  raised lb is `a·x − s ≥ b`, a learned row's reason is its `R`;
- the walk meets bound entries and pivots on `s_i` through the form that
  pushed the bound;
- weakening uses `[0, U_i]` (`U − s ≥ 0` or `s ≥ 0`); a non-divisible slack
  term is weakened iff `r·(U − max) ≤ (p − r)·max`, else rounded up by the
  division (full weakening in restart mode); when a slack term the trail
  bounds strictly inside `[0, U]` leaves the divided reason no longer forcing
  its pivot (either choice can), the entry is left unresolved and the walk
  goes on;
- saturation includes slack terms, a negative coefficient read as `|g|·(U − s)`;
- at the end: divide by the gcd (slacks included), keep `R` as the slack form,
  substitute, saturate, divide again; `R` is recomputed from the final `S` as
  `d·S − Σ g_i·(a_i·x − s_i − b_i)` with `d` the second divisor (the form's
  `scale`).

### Proof

Each slack is written in binary over fresh bits, `s = Σ w_k y_k`, with the two
sides of its definition introduced by `red` (VERIPB.md, "Slacks in binary").
Divisions and saturations of slack terms are followed by literal axioms on the
bits that raise each to the analysis's coefficient, so the proof derives
exactly what the analysis holds.

## Ticks

New charge points, each with `items =`: the slack-term part of a learned-row
test (per slack term), a bound entry push and its undo, the cutoff scan of
row `i` in analysis (per literal). Mark the regions with `trace_scope!` from
the first commit; calibrate once built (TICKS.md).

## Stages

A. **Trail entries for slack bounds**, with nothing yet producing them: the
   encoding, `BoundEntry`, iterators, truncation, replay. Bit-identical on the
   regression corpus and on the 345-instance sample; ticks may move only by
   the new charges, which are zero while no entry is pushed.
B. **Rows read propagated bounds**: row `i`'s two sides with shifted
   right-hand sides; the `≤` side exists whenever a bound is finite. Still
   bit-identical (no producers).
C. **Learned rows keep `s`**: `R` in the propagation matrix with its slack
   terms, `S` in the LP; bound consistency on `R` including tightening `s`;
   LP analysis and cutting-planes analysis read bound entries; the end-of-
   analysis substitution goes. Not bit-identical: re-pin `expected*.tsv`,
   VeriPB the moved instances, run the 345-instance sample against the
   current binary (bound, ticks, rows learned, `VIOLATED` share).
D. Remove the `learned_in_vain` guard; measure again. Done: neutral, no
   loops (NOTEBOOK.md, "Slack variables in cutting-planes analysis").
E. (Later.) General integer variables in the model. (Division, weakening and
   saturation on slack terms came with stage C, with the binary encoding in
   the proof.)

## Open questions

- Knapsack fixing on row `i` could read `lb_i` as well (a raised right-hand
  side). Left out at first: bound consistency only.
- The tag bit in the trail encoding versus a separate `Vec<u8>` of entry kinds;
  measure the conflict-analysis walk on the regression corpus.
- Guided replay of a bound entry: replay records `(constraint, rule)`; a bound
  entry needs the same, and replay re-derives the value.
- Whether model rows other than learned rows should ever be stored over
  `(x, s)` (for example nested-support rows, §7.6); not in this plan.
