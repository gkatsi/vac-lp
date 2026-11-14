# Watched propagation of rows: plan

Status, 11 November 2026: stage A measured; the clause family is built with
both sides (stages B and C merged, see "Stages"), behind `--watched-clauses`,
default off. Branch `watched-propagation`. This document records what the
literature proposes, what carries over, how it meets the slack-variable design
(`SLACK_VARIABLES_PLAN.md`), and the stages. `PERF_FINDINGS.md` §8 and
`NOTEBOOK.md`, "Row loads and forcing scans by row kind", hold the
measurements that motivate it; `NOTEBOOK.md`, "Watched clauses", holds the
results.

## Goal

Bound propagation of rows keeps three running sums per row (`residual`,
`lhs_max`, `lhs_min`, `src/constraint_slack.rs`), updated for every row of a
variable on every fixing and again on every undo. On MaxSAT and clausal
pseudo-Boolean input this is about 60% of solve time, and most of it is work a
watched clause does not do: half of the row loads are the undo at the end of a
pass, 18–29% are a literal made true, and 57–94% of row visits find that
nothing can be forced.

The goal is watched propagation for clauses (unit coefficients, degree 1 after
the root fixings are removed), and the cheaper layout and the tighter forcing
test of the literature for the rows that keep running sums.

## What the literature proposes

Notation: a row `Σ a_i l_i ≥ b` over literals, coefficients positive and sorted
in descending order; `slack = Σ_{l_i not false} a_i − b`. The row is violated
when `slack < 0` and forces `l_i` when `slack < a_i`.

### Devriendt, CP 2020 (not read; as the papers below describe it)

*Watched Propagation of 0-1 Integer Linear Constraints.* Keep a set `W` of
literals that are not false with `Σ_W a_i ≥ b + a_1`. While that holds, the row
neither is violated nor forces anything. Only a watched literal made false
triggers work: extend `W` from the unwatched non-false literals; if that
restores the inequality, drop the falsified literal from `W`; else the row is
violated if the watch slack is negative, and otherwise it is scanned for forced
literals. Nothing is done when a literal is made true, and nothing on
backtracking beyond restoring the watch slack.

The bound `a_1` is the fixed largest coefficient, not the largest among
unassigned literals. It needs no maintenance, at the price of scans that force
nothing and of larger watch sets. Two optimizations: the scans restart where
they stopped unless a backjump occurred, and the search for new watches is
skipped once it has failed, until a backjump.

Clauses and cardinality rows are handled apart from this in every paper here,
by the scheme of SAT solvers with `b + 1` watches.

### Nieuwenhuis, Oliveras, Rodríguez-Carbonell, Zhao, SAT 2024

*Speeding up Pseudo-Boolean Propagation*, LIPIcs.SAT.2024.22. (The journal
version in Artificial Intelligence, December 2025, was not found and not read.)

- **Method.** One run logs its decisions, learned rows, clean-ups and restarts;
  the variants replay the log, so each traverses the same search and a
  difference of a few percent in propagation becomes measurable.
- **Running sums.** Everything the common case needs is moved out of the row.
  The occurrence entry holds the row's kind, the literal's index and its
  coefficient. One contiguous array holds `slack − a_1` per row, so the sign of
  one number decides whether the row is loaded at all. The row is loaded on
  6.3% of visits on average (median 1.3%), and backtracking touches only the
  array.
- **Watches.** The same layout gains less, because the watched flags are in the
  row; the watch slack out of the row still spares the loads on backtracking.
  Circular search for a replacement watch (Gent 2013) helps. Compacting an
  occurrence list in place while reading it helps running sums (lists of about
  2400 entries) and hurts watches (about 200).
- **Hybrid.** RoundingSat sorts a row, takes the shortest prefix whose watch
  slack reaches `a_1`, and keeps running sums when the share of literals outside
  it is below a threshold. In RoundingSat's own code watches beat running sums;
  after the improvements above the two are comparable, and the hybrid beats the
  better of the two pure schemes chosen per instance. The best threshold is 0.9
  on the improved code (median 56% of rows watched), 0.8 on the original.
- **Future work they name:** a bound on the largest unassigned coefficient, and
  a choice of scheme by how often a row's literals are assigned.

### Müßig and Johannsen, Pragmatics of SAT 2025

*Improving Watched Pseudo-Boolean Propagation with Significant Literals*,
CEUR-WS vol. 4008, 177–189.

- **Idea.** A static subset of a row's literals is *significant*. The bound
  `a_1` is replaced by the largest coefficient among literals that are
  unassigned or not significant: a pointer into the sorted row, advanced when an
  assigned literal holds the current bound, reset on a backjump. All literals
  significant is the textbook scheme (bound = largest unassigned coefficient,
  slower than running sums); none is Devriendt's.
- **Criteria.** `a_i > c`; `a_1 > c` (all of the row's literals or none);
  `a_1` large against the next coefficients; each on all rows or on input rows
  only.
- **Results.** Small on the 2024 competition (decision track 280 → 282 solved,
  optimization track 213 → 214), larger on knapsack instances (314 → 319) and
  on virtual-machine consolidation. Best on input rows only: learned rows have
  evenly spread coefficients, so the bound hardly moves and its upkeep is lost.
- **Caveats.** The "search failed, skip until a backjump" optimization is
  unsound with a moving bound and is kept only for rows without significant
  literals. The hybrid mode above and the LP integration each lost instances on
  the decision track.

### Müßig and Johannsen, arXiv 2511.21417

*New Hybrid Heuristics for Pseudo-Boolean Propagation.* RoundingSat's hybrid
rule in its current form keeps running sums when the minimal watch set would
hold at least 30% of the row. They replace it by `a_1 > c` or `a_1 > c + a_2`.
On the 206 instances of the 2025 competition with a coefficient of at least
100, `c = 500` and `c = 1000` are clearly faster in the cactus plot; the
solved counts are 96–97 against 96, 91 for pure watches and 92 for pure running
sums. On the 783 knapsack instances the additive rule solves 736, the default
hybrid 735, pure watches 737. With all coefficients under 100 the rules never
fire.

## What carries over

The setting differs from a search solver in three ways.

- **Passes, not backtracking.** The trail is rolled back at the end of every
  pass. A watched row has no undo, which is where half of today's row loads go.
- **Short clauses.** After the root fixings are removed the clauses hold
  2.4–3.5 literals, so a watch is hit on most falsifications. The saving is the
  undo, the literals made true and the visits that force nothing, not skipped
  falsifications.
- **More readers of the running sums than the forcing test.** See the next
  section.

So:

1. **Clauses: two watches.** A family that owns the clausal rows
   (`PropagatorKind::owned_rows`, as tables do), woken through the watch index.
   Binary clauses carry the other literal in the watch.
2. **Other rows: running sums, in the layout of SAT 2024.** One array of
   `lhs_max − max_abs − residual` in place of three, read before anything of
   the row. Whether this pays depends on how often the `≤` side and the slack
   readers need the three separately; measure before building.
3. **The largest unfixed coefficient as the bound**, for rows with spread
   coefficients, by a pointer into the row sorted by `|a_j|`. Input rows only.
   `PERF_FINDINGS.md` §8 has no support for it yet on this corpus.
4. **General watched rows** (Devriendt's scheme) are not planned. The papers'
   own results put them level with running sums once both are implemented
   carefully, and every reader below would need an answer from them.

## Interaction with slack variables

`SLACK_VARIABLES_PLAN.md` makes the slack `s_i = a_i·x − b_i` of an inequality
an integer variable of propagation with bounds from three sources: implied by
row `i`'s literals, the allowance of the `≤` side inside a θ level, and bounds
pushed on the trail by a learned row. Stages A–D are in the solver. Stage F
(division that keeps the reason forcing) is planned; its text is an uncommitted
edit in the `integer-variables` worktree, which is otherwise an ancestor of
main.

**Stage F does not depend on the propagation scheme.** The reduction works on
reason rows in conflict analysis, scanned at the reason's cutoff; it reads no
running sum. Watches change which row reports a conflict first, so the
trajectory moves and `expected*.tsv` is re-pinned, as for any change of
propagation order.

**Slack bounds on a clause are the conflict.** A clause is an inequality, and
the slack design reads the following from it, none of which two watches give:

| reader | what it needs | where |
|---|---|---|
| `≤` side | the number of true literals against `1 + u_i` | `propagation.rs`, `SCAN_LE` |
| `≥` side with a raised `lb_i` | "at least `1 + lb_i`": `lb_i + 2` watches | `side_bounds` |
| implied bounds of `s_i` | `lhs_max − residual`, `lhs_min − residual` in O(1) | `slack_rows.rs`, `cuts.rs` |
| knapsack witness | `residual − lhs_min` | `knapsack_witness_holds` |

The `≤` side reacts to literals made true, which is exactly the event a watched
clause ignores. A lower bound on `s_i` arrives during a pass as a trail entry
and is undone on truncation, so the degree of the clause moves within a pass.

Three ways to serve them:

1. **Partition by θ level.** Watch the clauses with no finite allowance and no
   slack term in a learned row; keep running sums for the rest. The partition
   changes when a step changes a multiplier, so rows move between the schemes.
2. **Watch every clause for the `≥` side; count true literals only where an
   allowance is finite.** Implied bounds of a watched clause are computed by a
   scan of the row when asked (short rows). A lower bound pushed on `s_i` makes
   the family scan the row at that moment and at each later wake of it in the
   pass.
3. **A watched cardinality row with a movable degree**, where slack-bound
   events are threshold crossings of the same literal set. Uniform, and the
   most work.

Start with 2. It needs one number first: the share of clause visits on rows
with a finite allowance. If that is most of them, the literals-made-true loads
stay and only the undo is saved.

**Stage A answered it** (default configuration, 10^10 ticks): the share of
`≥`-side clause visits on a row with a finite allowance is 0.2–0.3% on af and
metro, 2.8% on dalc, 1.5% on PB09 and 11.9% on ebay; a slack bound on the trail
or a finite slack upper bound is met on ≈0% of visits; only `--cut-mode always`
pushes slack bounds (23 pushes on PB09, 11 of them on clauses). Option 2 was
built.

**Ownership is static per solve**, so option 1 and stage B as first written
(rows with a finite allowance stay with running sums) cannot work: an owned
row is emptied in the working matrix, and the allowance moves with every step.
The family therefore propagates both sides of every clause it owns.

**Slack forms over clauses release them.** A slack form reads its slacks'
running sums, which an owned row does not have. A form over a row whose family
cannot give it back is dropped (`cuts.rs`). The clause family can: when a
learned row's form is adopted, each input clause it reads is released to the
linear rows at the start of the next pass, and ownership stays released for
the rest of the solve (`NOTEBOOK.md`, "Watched clauses", release: PB09 190
clauses, ebay 2279). Clausal reasons and clause minimization in cuts still
skip owned rows.

**Rows with slack terms keep what they have.** A slack term bounded strictly
inside its range is neither false nor free; its contribution to the row's slack
changes with every bound, so any scheme for it is a running sum. The family of
learned rows over literals and slacks already scans its row when it runs. The
same holds for general integer variables (stage E). The view literal
`[s_i ≥ u+1]` of stage F's allowance case reads `s_i`'s bounds and so falls
under the table above.

**The tighter bound carries over unchanged.** The forcing test with slack
bounds is `lhs_max − max_abs ≥ residual + lb`; replacing `max_abs` by the
largest unfixed `|a_j|` is independent of the shift.

## Ticks

A watched clause changes the work performed, so tick counts change; exact-tick
fixtures are re-pinned. New charge points, each with `items =`: a watch visit
(per literal examined in the search for a replacement), a scan for implied
bounds (per literal). Regions get `trace_scope!` from the first commit
(`TICKS.md`). The new code's cost is measured in cycles before its constants
are fitted.

## Stages

A. **Measure.** On the instances of the NOTEBOOK table and a MaxSAT 2024
   sample: the share of clause visits on rows with a finite allowance, with a
   slack bound on the trail, and read for implied bounds by a learned row.
   Decides between options 1–3.
B. **The clause family**, `≥` side only, behind an *Experimental* option,
   default off. Built (`src/clauses.rs`, `Solver::set_watched_clauses`,
   `--watched-clauses`). With the `≤` side of clauses off on both sides of the
   comparison the bounds agree (dalc 828.7 M either way), but without it the
   bound falls well below the default (dalc 933.5 M), so stage B alone is not
   usable and C was built with it.
C. **The `≤` side on watched clauses**, by counting (option 2): at the start of
   a pass the clauses with a finite allowance are indexed by literal and
   checked once; each literal made true re-checks the clauses containing it.
   A `≤`-side forcing has kind `Bound`, which conflict analysis reads on the
   forced side, and is replayed through the owning family. Slack bounds pushed
   by learned rows are not read (slack forms over owned rows are dropped).
   Sweep of PB25 and MaxSAT 2024 in `NOTEBOOK.md`.
D. **Layout of the running sums** (item 2 of "What carries over"), if a
   profile taken after stage B still shows row loads on general rows.
E. **The largest unfixed coefficient**, after a sweep of the 2025 competition
   instances with large coefficients says whether any scan is wasted.

Not bit-identical from stage B on: re-pin `expected*.tsv` and certify the moved
bounds.

## Open questions

- Whether the knapsack step's requirement (`residual − lhs_min`) is ever read
  for a clause, or only for rows that keep running sums anyway.
- The enqueue scan at the start of each pass reads the folded working matrix;
  what it needs from a watched clause after the root fixings.
- Exactly-one rows on weighted CSP input are equalities with long supports and
  under 2% of time; left with running sums.
