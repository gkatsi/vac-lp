# Unexplored Performance Ideas

This document lists **only performance work that has not yet been tried** — one
crisp entry per candidate future change. Keep it lean: anything that is done,
measured, rejected, or purely historical belongs in `NOTEBOOK.md`, not here.
When an item lands or dies, delete it from this file and record the outcome and
numbers in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by the
present estimate of value and tractability, but profiles and solver changes can
invalidate that ordering.

## 1. Avoid constructing variable names when debug output is disabled

`Solver::solve_impl` unconditionally calls `internal_var_names`, allocating one
`String` per variable that the propagation, conflict-analysis, and discarded-
direction paths use only for debug messages. When debug output is disabled, pass
an empty name slice into the solve-time `Problem` and keep the numeric-name
fallback in the debug-only formatting. Check the proof and certificate paths
separately: they build names outside this path and must keep their output. Cost
was below 1% on `problem.lp`, likely more visible on variable-heavy inputs.

## 2. Accumulate the breakpoint sweep slope in native `ActiveScalar`

The projection breakpoint sweep still accumulates its running **slope** in
`Ratio<i64>` (ordering and per-breakpoint division were already moved off
`Ratio`; see `NOTEBOOK.md`). Moving the slope to native dyadic is worth ~1.3% on
`problem`, but it is **not** bit-identical: native dyadic addition narrows the
i64-base overflow headroom versus the current `Ratio` add's i128 fallback (added
because the slope reaches overflow by accumulation), so it can discard a direction
the current code keeps. Correctness-critical path — wants a deliberate,
separately-validated pass. Most attractive for the rational-oracle upper-bound
runs, where the earlier division reduction does not apply.

## 3. Algorithmic experiments

These may cut the number or cost of full propagation passes, but all change the
solver trajectory:

- score a direction by bound gain relative to its support or affected-row cost;
- collect several independent conflicts from one closure and apply directions
  with disjoint support;
- replace guided replay's fixed 256-call unproductive drought limit with a yield
  rule such as `replay_unproductive / replay_productive < alpha *
  ordinary_unproductive / ordinary_productive`, with an empirically tuned
  `alpha < 1`;
- tune the dyadic exponent cap adaptively (bound quality is not monotone in step
  granularity).

Measure support distributions and candidate counts before the direction
experiments. For adaptive replay, first decide how to estimate the ordinary ratio
without adding work to the hot FIFO loop. Compare certified bound progress per
wall-clock time, not gain per projection.

## 4. Narrow what the reduced-cost fixing scan reads

The per-column *decision* cost is gone: an `f64` pre-filter took it from 7.4 ns
to 3.34 ns per column and the upper-bound run from 5.53 s to 4.48 s, 1.23×
(`NOTEBOOK.md`, "Reduced-cost fixing: an `f64` pre-filter"). What remains is
11.4% of the upper-bound solve and is now a **streaming** cost: 3.34 ns per
column against a 16-byte `rc[j]`, at roughly 4.8 GB/s.

The lever left is therefore bandwidth, not arithmetic. A parallel array of the
`f64` magnitudes is 8 bytes per column, an `f32` one 4 — and an `f32` rounded
outward is still a sound filter. Either would need maintaining wherever `rc[j]`
is written, which is the property the current change deliberately avoided
having, so it needs its own justification. Note that a stale entry is *safe* as
long as it is refreshed upward for the step's dirty columns: the array bounds
`|rc[j]|` from above and every other writer (`bank_forced_value`) only shrinks
the magnitude. Check that claim against every writer before relying on it.

**Do not build a blocked or bucketed skip structure yet**: it would work (only
0.49% of 512-column blocks hold a fixable column at ub=150000), but only one
corpus instance runs long enough under an upper bound to justify the design. Add
upper-bound-exercising instances to the regression corpus first — the corpus
still does not exercise this path at all, so nothing here is protected by a
bound regression.

## 5. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may beat solver changes on end-to-end time. Treat as a
separate workload goal so parser wins are not mistaken for propagation wins.

## 6a. Add the missing cost shapes, then re-price the constraint visit

Measured 2026-07-25; see `NOTEBOOK.md`, "Cross-instance tick error: missing cost
shapes, not a mispriced one". Visiting one constraint costs **~30 ns**, measured
independently in two disjoint regions (31.6 ns in `bc_closure_rebuild`, 29.2 ns
in `foic_pass`). It is charged `PROP_BETA = 8`. Streaming a row entry costs
**0.76 ns** and is charged `PROP_ALPHA = 3`. Measured fixed:variable is ~40:1
against 2.7:1 charged.

Three terms are needed, not two — a slack check and a row pull-in are separately
skippable, and their ratio is instance-dependent:

| term | today | measured |
|---|---:|---:|
| slack check per constraint visit | `PROP_BETA` = 8 | 31.6 ns |
| row pull-in per forcing scan | **unpriced** | 58.5 ns |
| per row entry | `PROP_ALPHA` = 3 | 0.76 ns |

**Do not implement those three constants as measured — they are refuted.** Held
out against three unlike MIPLIB instances they underpredict by 2.0× (`square47`),
3.0× (`scpn2`), and 32.6× (`a2864-99blp`). The fit was exactly determined
(3 unknowns, 3 instances) and therefore unfalsifiable.

The reason is that **different instances are dominated by different uncharged
terms**, so pricing the constraint visit alone cannot close the gap. Add the
missing shapes *first*, then re-fit everything together:

| shape | where | dominates | status |
|---|---|---|---|
| **O(num_variables)** | `Trail::clear` → `position.fill(NOT_ON_TRAIL)` | `scpn2` (1 M vars) | **removed** — now `truncate(0)` |
| **per-forcing column fan-out, O(degree(j))** | `slack.on_fix` + re-enqueue, per *forced* variable | `a2864-99blp` | **charged** — `FIX_COLUMN_ALPHA`, 25.0 → 0.900 ns/tick |
| O(num_constraints) | `slack.reset_to_empty` + enqueue-all | — | open |

Both landed the same day (see `NOTEBOOK.md`). `charge_span!` also gained an
`items =` clause so `vac-calibrate` can fit constants by regression on reported
work instead of inverting `tick_amount` by the constant under test — use that
for any further re-fit rather than hand-solving region equations.

Remaining in this item: the O(nc) shape above, the regions in item 6 below, and
splitting the charge points that mix two shapes under one name
(`ca_score_candidate` reports only `scanned`, not the breakpoint sort;
`knapsack_sort` reports `n`, not `n log n`), whose `ns/item` is a blend until
split.

Further caveats:

- `q = 0.76` does not fit in an integer tick beside a 40:1 ratio, so the whole
  constant set needs rescaling ~4× (`q`=3, slack≈126, pull-in≈234). Budgets would
  then buy ~4× less work again, ~11× cumulative with the previous re-fit. If this
  lands, rescale **once, deliberately**, and re-derive `probe_tick_budget` in
  `instances/miplib-2017-interesting.csv` — it is already stale by 2.7×.
- `KNAPSACK_SORT_*` measured 1.041 ns/tick. It is correctly scaled; leave it.
- Do **not** add a cache-line or "modulo 256" surcharge for long rows. It is
  collinear with the per-entry term (lines spanned ∝ nnz), so it is
  unidentifiable, and at 0.76 ns/entry the data says long rows already amortize —
  any curvature there is concave, not convex.
- Hold out against `miplib-2017/` (symlinked local checkout, 1065 instances).
  The four regression instances cannot falsify a three-parameter model; pick
  holdouts that vary *shape* — many variables, high column degree, long rows —
  not just size.
- **Make `vac-calibrate` report cross-trace dispersion.** Given several
  instances it pools them into one average per region, so a region costing
  1 ns/tick on one instance and 25 on another reports a comfortable middle and
  nothing looks wrong — the disagreement only became visible by running each
  instance separately by hand. Report per-region min/max (and which trace) across
  the supplied traces, and flag any region whose rate varies by more than some
  factor. That is worth more than adding repeated runs: repeats would quantify
  run-to-run noise, but pooled *cross-instance* disagreement is the error that
  actually misleads, and it is already in the data the tool has.

## 6b. Remaining upper-bound coverage

Done: the 33.2% upper-bound gap was one region, `rc_fix_after_step`, and it is
now charged (`NOTEBOOK.md`). The gap is **9.1%**, against 12.0% without an upper
bound, so the two paths are finally measured on the same footing. What is left
on the ub path is the same set of regions as item 6 below, at similar shares —
`prepare_pass` 3.6%, `virtual_base_rebuild` 2.2%, `virtual_base_update` 1.5%,
`enqueue_scan` 0.4%, `theta_schedule` 0.5%. Nothing ub-specific remains.

Note the `probe_tick_budget` column in `instances/miplib-2017-interesting.csv`
was produced on the ub path *before* this was charged, so those numbers are both
measured through the old 33% gap and priced with the old constants. Re-derive
them if they are used for anything.

## 6. Charge the regions that still charge nothing

The conflict-analysis half of this item is done (see `NOTEBOOK.md`, "Tick re-fit
against measured coverage"): the trail walk, candidate scoring, and analysis
setup are priced, `REPLAY_COLLECT_ALPHA` was split off `REPLAY_ALPHA`, and every
constant was re-fitted to ~1 ns/tick on `problem.lp`. What remains is the rest of
the uncharged wall time — **12.0% of the solve** without an upper bound and
9.2–9.7% with one, unchanged by the re-fit since none of it charges anything.
Re-measured 2026-09-08 over three rounds, shares stable to ±0.1 pp
(`NOTEBOOK.md`, "Profile refresh"):

| region | no ub | ub | shape |
|---|---:|---:|---|
| `vac_pass/prepare_pass` | 4.7% | 3.4% | closure maintenance; already has `bc_closure_*` children that *do* charge, so the uncharged part is the surrounding bookkeeping |
| `virtual_seeds/virtual_base_rebuild` | 2.1% | 2.2% | dense snapshot rebuild, `O(root + dirty)` |
| `vac_pass/enqueue_scan` | 2.0% | 0.5% | one pass over `is_partial_crisp`, `O(nc)` plus touched rows |
| `vac_pass/virtual_base_update` | 1.3% | 1.5% | sparse patch over the step's dirty vars |
| `theta_level/theta_schedule` | 0.8% | 0.6% | `O(nv)` scan for the next theta |
| `vac_pass/virtual_seeds` (own code) | 0.7% | 0.6% | the seeding pass itself, distinct from the rebuild child above |

Each is a bounded scan whose size is known at the charge site, so each takes an
ordinary `n · ALPHA + BETA` charge fitted the same way. Two cautions from the
conflict-analysis pass: add a region's terms and fit them *together* (a formula
with the right terms in the wrong proportion fit worse than one missing a term),
and check the mixed-charge-point breakdown before reading any region's rate as a
single constant's.

`conflict_analysis`'s own code is now 1.4 ms at 12.9 ns/tick — the residual is
`prepare_for_conflict` and the debug-closure setup, 0.07% of the solve. Not worth
a charge point on its own; revisit if it grows.

Note the gap figure is a lower bound that rises as regions get finer: it went
14.1% → 18.7% when conflict analysis was split, then back to 12.0% once the
newly-exposed regions were charged.

## 7. Charge defects the 2026-09-08 profile exposed

Measured over three rounds; see `NOTEBOOK.md`, "Profile refresh". All three are
model-honesty defects, not speedups.

- **`rc_fix_columns` fits its duration at R² 0.00–0.13** over 1712 occurrences,
  on 11.8% of the upper-bound solve, while its sibling `rc_fix_gate` — the same
  shaped scan — fits at 0.83–0.91. **Do not assume a missing term.** The scan
  covers nearly every column on every call, so the regressor may carry almost no
  variance, which produces R² ≈ 0 by construction. Report the spread of the
  charged `n` across occurrences to tell the two apart. Do this **before item 4**,
  which rewrites what that scan reads: without it there is no way to tell whether
  the rewrite improved the model or merely changed it.
- **`warm_start_revalidate` charges 30,919 ticks for 11.4–12.1 ms — 369–393
  ns/tick**, the worst-priced site in the tree by two orders of magnitude. Only
  0.2% of the ub solve, and it is one call per solve, so it needs a flat per-call
  charge rather than a fitted `ALPHA`.
- **`CA_RHS_ALPHA` under-prices its walk, and its two sites disagree 1.8×.**
  `ca_final_rhs_check` reads 1.70/2.52 ns/tick (no ub / ub), `ca_score_rhs_check`
  3.16/4.45. Same function, same constant; the gate's calls carry about half the
  entries, so the gap points at a missing per-call term, not a mis-scaled `ALPHA`.
  Fit the two sites together — they are one kind of work priced at two call sites,
  which is precisely the configuration that identifies a `BETA`.

**Make `vac-calibrate` flag on rate, not only on R².** None of the above produced
a warning; the run's only verdict was `Coverage OK`. A charge point's sole status
is `ok: r2 >= threshold`, the span report tests only the aggregate gap fraction,
and `ns/tick` is printed everywhere and compared to nothing — the one number the
model is fitted to is never asserted. Worse, the check that does run is the
noise-dominated per-charge-point regression, so 16 of 19 rows WARN at R² ≈ 0
including well-formed charges, and nobody reads the table. Flag on the *region*
fit's ns/tick against a factor of the 1 ns/tick target, above a minimum self-time.
This is the same class of defect as the cross-trace dispersion item in 6a: the
tool reports the number and never judges it. Do both in one pass.

## Recommended next experiment

Item 6: the uncharged regions are the same six on both the plain and the
upper-bound path now, they are each a bounded scan, and pricing them is the last
thing standing between the tick model and honest coverage on either path.
Then item 7's `rc_fix_columns` question, which is cheap and gates whether item 4
can be evaluated at all. Then item 4 — the largest single upper-bound cost, but
it now buys bandwidth rather than removing work and costs an invariant to
maintain, so it is no longer the obvious first pick it was.

Item 3's replay bullet has been sized and drops accordingly: 16.7% of replay
calls are unproductive without an upper bound and 18.5% with one (the fixed
256-call drought limit is binding on both), so a perfect yield rule caps out near
5–6% of solve time on the largest region, and realistically well under. That is
no longer clearly ahead of item 5 for end-to-end MIPLIB time.

Otherwise choose by workload goal. For end-to-end time on the slow MIPLIB subset,
profile parser and model construction (item 5): most corpus time is in instances with no
projection-driven virtual-set updates, dominated by parsing, allocation, sorting,
and sparse-matrix construction. For projection-heavy MaxSAT workloads, item 3's
trajectory-changing experiments. The box-bound-row elimination that used to sit
here is done: the rows are gone, so peak memory on the large instances is no
longer dominated by them.
