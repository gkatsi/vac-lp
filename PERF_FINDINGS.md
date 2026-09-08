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

The discard arm of the EPT step in `vac.rs` is a second, sharper instance of the
same shape: it builds `bottleneck_vars` and `slack_info` — a `Vec<String>` with a
`format!` per dirty variable and per dirty slack — before the `debug_eprintln!`
that is a no-op unless debug output is on, and before an `assert!` whose message
is formatted lazily anyway. Both instances measured here record zero discards, so
this costs nothing on them and was invisible to the rate check; it is a hazard on
whatever input does discard rather than a present cost.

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

The path is now *protected* but still not *represented*. Seven upper-bound rows
were added to the regression corpus on 2026-09-08 (`NOTEBOOK.md`, "Pinning the
upper-bound path"), so a change that alters rc-fixing, BC-forcing, or the
infeasibility proof fails a bound regression rather than passing silently. What
that did not change is the workload:

**Do not build a blocked or bucketed skip structure yet**: it would work (only
0.49% of 512-column blocks hold a fixable column at ub=150000), but `problem.lp`
is still the only corpus instance that spends real time in the scan — af adds
nothing under a bound, `very-long-running` finishes in 10 ms, and `judgment`
moves at one upper bound only. Designing a skip structure against a single
workload is what the earlier heap experiment did, and it measured a wash. Source
instances that are large *and* long-running under an upper bound before
designing to them.

Two holes the new rows cannot fill, both needing instances rather than
configurations: every corpus instance has a non-negative objective, so the
complement-encoded rc-fixing predicate (`objective_ceiling = ub − Σmin(obj)`) is
still uncovered — that is where a real over-fixing bug lived, and VeriPB caught
it, not the corpus; and the rows pin the final bound, so an over-fixing that
happens not to move it would pass. A derived instance (complement some columns of
an existing one) closes the first cheaply.

## 5. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may beat solver changes on end-to-end time. Treat as a
separate workload goal so parser wins are not mistaken for propagation wins.

## 6a. Add the missing cost shapes, then re-price the constraint visit

> **Parked 2026-09-08 — the budget is good enough.** Across five instances of
> four unrelated shapes (MaxSAT clauses, set covering, set partitioning, random
> graph) ns/tick spans **3.0×**, 0.979 to 2.915. A tick therefore buys roughly
> comparable work everywhere, which is the whole of what a budget promises;
> individual constants being 2–7× off costs nothing while that holds. The shapes
> below are split and correct, and the *values* are deliberately not re-fitted.
>
> **Revisit when run time and ticks stop correlating.** `vac-calibrate` now
> prints per-instance ns/tick and the spread on every run, and warns past
> `--rate-threshold`. An instance landing well outside the band is the trigger;
> the knapsack's missing flat term (below) is the first suspect. Re-fitting
> before then would install new scale errors, not remove them — two runs of the
> identical binary put `ca_score_scan` at 13.8 and 17.4 ns/entry, and `nw04` puts
> it at 0.99.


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
| O(num_constraints) | dense slack snapshot copy (`restore_from`) | — | **charged** — `SLACK_RESTORE_ALPHA`, with item 6 |

Both landed the same day (see `NOTEBOOK.md`). `charge_span!` also gained an
`items =` clause so `vac-calibrate` can fit constants by regression on reported
work instead of inverting `tick_amount` by the constant under test — use that
for any further re-fit rather than hand-solving region equations.

The charge points that mixed two shapes under one name are now **split**, and
`vac-calibrate` fits a region's points jointly rather than pooling them (see
`NOTEBOOK.md`, "Splitting the blended charge points"). `ca_score_candidate`
became `ca_score_scan` + `ca_score_sort`; `knapsack_sort` became four points; and
the EPT breakpoint sort, which had been borrowing the knapsack's constants *and
its charge-point name*, became `ept_breakpoint_sort` + `ept_breakpoint_scan`.
Values were apportioned, not re-fitted — no constant was re-scaled, so the
re-pricing below is unaffected and still to do.

**Start the re-pricing with the knapsack's missing flat term.** The split showed
`knapsack_sort` — the largest single charge point in the model, 42% of
`propagation`'s ticks over 5.4 M calls — is an `n·log₂n` term applied to a mean
`n` of **~3**, taking 82% of the knapsack's 115.6 ticks per call. It is pricing
the fixed cost of entering the knapsack, for which there is no constant. At
`n ≈ 3` the flat, linear and `n log n` shapes are near-collinear. This is the
same "missing shape, not a mispriced one" failure this item is named for, in the
term the item's own caveats told us to leave alone (see below).

~~Identifying it needs a workload with wide knapsacks.~~ **Tried and refuted.**
Adding `nw04`, `scpn2` and `graph40-80-1rand` changed nothing: `propagation` and
`foic_pass` stay withheld. The collinearity is not between instances but *within
every occurrence* — one entry into `propagation` drains some number of
constraints off the queue, and that single quantity drives every charge point in
the region together, on every workload. Only splitting the region separates
them, which means `trace_scope!` calls on a 5.4 M-call path (~1.2% of run time)
to price constants that currently cost nothing. Not worth it until the trigger
above fires.

The uncharged regions (old item 6) and the O(nc) shape are done — see
`NOTEBOOK.md`, "Item 6: the VAC-loop maintenance regions priced". Coverage is now
0.5% / 0.8% / 2.2% uncharged on `problem.lp` / the ub path / `af-synthesis`, and
`af-synthesis`'s average came in from 3.26–3.68 to 2.541 ns/tick, so the
cross-instance spread this item is about is narrower but not closed.

Further caveats:

- `q = 0.76` does not fit in an integer tick beside a 40:1 ratio, so the whole
  constant set needs rescaling ~4× (`q`=3, slack≈126, pull-in≈234). Budgets would
  then buy ~4× less work again, ~11× cumulative with the previous re-fit. If this
  lands, rescale **once, deliberately**, and re-derive `probe_tick_budget` in
  `instances/miplib-2017-interesting.csv` — it is already stale by 2.7×.
- ~~`KNAPSACK_SORT_*` measured 1.041 ns/tick. It is correctly scaled; leave it.~~
  **Withdrawn.** That rate was measured on a charge point that covered five
  per-variable passes across two files, including work in `ept.rs` that is not
  the knapsack at all. A correct region rate over an incoherent charge point says
  nothing about the constant; see the paragraph above.
- Do **not** add a cache-line or "modulo 256" surcharge for long rows. It is
  collinear with the per-entry term (lines spanned ∝ nnz), so it is
  unidentifiable, and at 0.76 ns/entry the data says long rows already amortize —
  any curvature there is concave, not convex.
- Hold out against `miplib-2017/` (symlinked local checkout, 1065 instances).
  The four regression instances cannot falsify a three-parameter model; pick
  holdouts that vary *shape* — many variables, high column degree, long rows —
  not just size.
- ~~**Make `vac-calibrate` report cross-trace dispersion.**~~ **Done** — the tool
  tests dispersion before the level, prints the per-trace breakdown on every
  finding, and says when fewer traces timed a region than the run has. Kept here
  for the reasoning: given several
  instances it pools them into one average per region, so a region costing
  1 ns/tick on one instance and 25 on another reports a comfortable middle and
  nothing looks wrong — the disagreement only became visible by running each
  instance separately by hand. Report per-region min/max (and which trace) across
  the supplied traces, and flag any region whose rate varies by more than some
  factor. That is worth more than adding repeated runs: repeats would quantify
  run-to-run noise, but pooled *cross-instance* disagreement is the error that
  actually misleads, and it is already in the data the tool has. The repeats it
  argues against are, however, now needed for the re-pricing itself: two runs put
  `ca_score_scan` at 13.8 and 17.4 ns/entry. Cross-instance disagreement was the
  right thing to chase first; it is not the only error left.

## 6b. Remaining upper-bound coverage

Done: the 33.2% upper-bound gap was one region, `rc_fix_after_step`, and it is
now charged (`NOTEBOOK.md`). The gap is **9.1%**, against 12.0% without an upper
bound, so the two paths are finally measured on the same footing. Those regions are now
charged too (`NOTEBOOK.md`, "Item 6"), taking the ub gap to **0.8%**. Nothing
ub-specific remains, and nothing in this item remains.

Note the `probe_tick_budget` column in `instances/miplib-2017-interesting.csv`
was produced on the ub path *before* this was charged, so those numbers are both
measured through the old 33% gap and priced with the old constants. Re-derive
them if they are used for anything.

## 7. Two regions the model cannot price with a constant

Item 7 is otherwise closed — see `NOTEBOOK.md`, "The rate check's first findings,
and what each one turned out to be". Two of the four survive, and neither is a
constant waiting to be re-fitted: both are correctly priced on `problem.lp`, the
instance the model is calibrated to, and wrong on `af-synthesis` by a factor no
per-item cost reproduces.

- **`enqueue_scan` disagrees 7.0× across instances** (0.88 on `problem.lp`, 0.13
  on `af-synthesis`, each against its own trace's average). Solving the two
  measurements for a per-scan and a per-probe cost gives a *negative* per-probe
  cost, so no pair of constants fits both: `af-synthesis` probes 432 k short rows
  against a 25 k-variable `is_fixed` array that stays resident, where
  `problem.lp` probes into a 158 k-variable one that does not. The shape is
  identical and the cost is not.
- **`bc_closure_rebuild` disagrees 3.2×** (0.86 against 2.73) for the same reason
  one level down: it is a cold first-touch pass over state the rest of the solve
  then keeps warm.

What would actually close these is a cost model with a term for working-set
residency, which the current one has no way to express — every constant is
compile-time. Until then the honest reading is that ticks over-charge
instances with small variable counts and under-charge cold passes, and the
per-trace column says by how much. Do not re-scale either constant to make the
merged number look better: that would break the instance the constants were
fitted on to flatter one that was never in the fit.

## Recommended next experiment

Item 4 — the largest single upper-bound cost, but it now buys bandwidth
rather than removing work and costs an invariant to maintain, so it is no longer
the obvious first pick it was. It is no longer *blocked*: `rc_fix_columns` fits
at 1.18–1.19 ns/tick and reads `const` rather than a false R² ≈ 0, so a rewrite
of that scan can now be told apart from a change to it.

Note that `probe_tick_budget` in `instances/miplib-2017-interesting.csv` is now
stale by ~3.2× cumulative (2.7× from the re-fit, a further 1.18× from item 6,
and 1.012× from item 7's first re-fits; item 7's second round adds the conflict
row passes, the closure-rebuild reset, and the propagation-queue clear).
Re-derive it before any budgeted comparison.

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
