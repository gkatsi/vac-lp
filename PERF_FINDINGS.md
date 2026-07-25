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

## 4. Make the per-column reduced-cost fixing decision cheaper

The per-EPT-step rc-fixing scan is still ~28% of the upper-bound run on
`problem.lp` after the two passes were fused (`NOTEBOOK.md`). What is left is not
loop overhead — it is the cost of one decision, about **37 cycles per column**.
Each decision is a `FixTest::fixable`, and `Dyadic`'s comparison widens both
sides to `u128` and does a variable-distance shift guarded by `leading_zeros`.

The standard remedy is an exact prefilter: a parallel `Vec<f64>` holding a
rounded-**up** upper bound of `|rc[j]|`, refreshed only for the step's dirty
columns in the O(dirty) loop that already runs. `approx[j] < threshold` proves
the column cannot fix; anything else falls through to the exact comparison. No
false negatives, so fixings stay bit-identical, and the common case becomes one
vectorizable `f64` compare. Clamp to `+inf` when the exponent leaves `f64` range.

This is instance-independent — every scan on every instance pays the per-column
cost — which is what makes it preferable to a skip structure. **Do not build a
blocked or bucketed skip structure yet**: it would work (only 0.49% of
512-column blocks hold a fixable column at ub=150000), but only one corpus
instance runs long enough under an upper bound to justify the design. Add
upper-bound-exercising instances to the regression corpus first.

Related and cheap: the scan is not tick-charged at all, so ticks undercount the
upper-bound path badly (287M ticks/s without an upper bound against 126M with
one). Adding a charge point would restore ticks as a CPU-time proxy, at the cost
of re-pinning exact-tick fixtures.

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

## 6b. Charge `rc_fix_after_step` (the upper-bound coverage gap)

Every constant in `ticks.rs` was fitted on runs with **no upper bound**, because
that is what the regression corpus and the calibration runs do. With
`--upper-bound 200000` on `problem.lp` the gap is **33.2%, against 11.8%
without** — but it is one region, not a systemic failure:

| region | share of ub solve | note |
|---|---:|---|
| `rc_fix_after_step` | **25.4%** | 1.53 s over 1712 calls, charges nothing — three quarters of the ub gap, and the largest uncharged region anywhere |
| `vac_pass/prepare_pass` | 3.0% | |
| `virtual_seeds/virtual_base_rebuild` | 1.8% | 125 rebuilds against 47 without a ub |
| `virtual_base_update` | 1.3% | |
| `virtual_seeds` (self) | 0.6% | |
| `theta_schedule` | 0.5% | |
| `enqueue_scan` | 0.4% | |
| `rc_fix_scan` | 0.04% | at root and after F∅IC |

Everything that *is* charged holds up on the ub path — charged regions average
1.30 ns/tick against 1.16 without, and the per-region rates barely move:

| region | no ub | with ub |
|---|---:|---:|
| `ept_step_size` | 0.995, R² 0.83 | 1.078, R² 0.84 |
| `ept_apply_step` | 0.978, R² 0.97 | 1.054, R² 0.97 |
| `propagation` | 1.09 | 1.35 |
| `replay` | 1.10 | 1.55 |

So this is a pure coverage gap with a single dominant cause. `rc_fix_after_step`
runs once per successful step and rescans columns against the new reduced costs;
item 4 already proposes making that scan cheaper, so **do item 4 and charge this
region together** — the charge should price whatever the scan is after that work,
not before.

**Correction (2026-07-25).** An earlier revision of this item reported the ub
path as 4.5× slower with `ept_step_size` at 5.27 ns/tick (R² 0.03) and
`ept_apply_step` at 15.91 — a claimed 16× per-dirty-variable anomaly. That
measurement was taken with a **rational-backend binary**: `scripts/regression.sh
--rational` rebuilds `target/release/vac-lp` with `--no-default-features`, and
the calibration ran straight after it. There is no EPT anomaly on the dyadic
backend. Two lessons, both already known and both re-learned the hard way:
assert the backend before trusting any timing (`--quiet` on `problem.lp` prints
`591675/4` for dyadic, `294175/2` for rational), and treat a *call-count* change
between two runs as proof the binary changed, not as noise.

The `dirty_vars` zero-entry hypothesis was tested and is also dead: scanned
entries exceed non-zero ones by 1.049× on both paths identically, so `EPT_ALPHA
* n_dirty` is the right shape.

Note the `probe_tick_budget` column in `instances/miplib-2017-interesting.csv`
was produced on the ub path, so it is measured through this 33% gap.

## 6. Charge the regions that still charge nothing

The conflict-analysis half of this item is done (see `NOTEBOOK.md`, "Tick re-fit
against measured coverage"): the trail walk, candidate scoring, and analysis
setup are priced, `REPLAY_COLLECT_ALPHA` was split off `REPLAY_ALPHA`, and every
constant was re-fitted to ~1 ns/tick on `problem.lp`. What remains is the rest of
the uncharged wall time — **14.0% of the solve**, unchanged by the re-fit since
none of it charges anything:

| region | share of solve | shape |
|---|---:|---|
| `vac_pass/prepare_pass` | 5.3% | closure maintenance; already has `bc_closure_*` children that *do* charge, so the uncharged part is the surrounding bookkeeping |
| `virtual_seeds/virtual_base_rebuild` | 2.5% | dense snapshot rebuild, `O(root + dirty)` |
| `vac_pass/enqueue_scan` | 2.3% | one pass over `is_partial_crisp`, `O(nc)` plus touched rows |
| `vac_pass/virtual_base_update` | 1.6% | sparse patch over the step's dirty vars |
| `theta_level/theta_schedule` | 1.0% | `O(nv)` scan for the next theta |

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
14.1% → 18.7% when conflict analysis was split, then back to 14.0% once the
newly-exposed regions were charged.

## Recommended next experiment

For upper-bound (branch-and-bound) workloads, item 4: the rc-fixing scan is the
single largest remaining cost there and the fix does not change the trajectory.
Otherwise choose by workload goal. For end-to-end time on the slow MIPLIB subset,
profile parser and model construction (item 5): most corpus time is in instances with no
projection-driven virtual-set updates, dominated by parsing, allocation, sorting,
and sparse-matrix construction. For projection-heavy MaxSAT workloads, item 3's
trajectory-changing experiments. The box-bound-row elimination that used to sit
here is done: the rows are gone, so peak memory on the large instances is no
longer dominated by them.
