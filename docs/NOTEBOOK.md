# VAC-LP Engineering Notebook

The record of completed investigations, measurements, rejected experiments, and
the reasoning behind implementation choices. It is not the current algorithm
specification: see `ALGORITHM.md` for implemented behavior. Measurements are
local and directional. `PERF_FINDINGS.md` holds only ideas not yet explored;
`OPEN_THREADS.md` holds work started and left open.

The entries are in `notebook/YYYY-MM.md`, one file per month, oldest first. This
file keeps the general lessons and an index with one line per entry: date,
title (as other documents quote it, `NOTEBOOK.md, "Title"`) and outcome.
Search the index before starting an experiment; `grep -n '^## ' docs/notebook/*`
finds an entry by title.

**Adding an entry.** Append it to the current month's file under a
`## Title (YYYY-MM-DD) — outcome` heading, and add its index line below.

The default backend is dyadic; the exact `Ratio<i64>` backend remains the
oracle and is selected with `--no-default-features`.

## General lessons

### Observed performance regimes

There is no single representative workload. Long regression instances have
shown several different limiting regimes:

| workload shape | dominant cost | consequence |
|---|---|---|
| many variables, repeated elementary projections | rebuilding and re-propagating the closure | reduce repeated work across projection steps |
| many constraints, unit coefficients | gathering live row entries and knapsack propagation | shrink the working matrix; ordering changes are not useful |
| large compressed input | parsing, allocation, hashing, and decompression | solver-only changes have a limited wall-clock ceiling |
| upper-bound solving | reduced-cost fixing and projection arithmetic, followed by propagation volume | keep predicates native and reduce dense scans |

On the dyadic backend, wide integer division and gcd normalization ceased to be
the general bottleneck they had been on the rational backend. Before the
permanent working-matrix fold, propagation machinery accounted for roughly 70%
of the projection-heavy profile. The clause-heavy profile was dominated by row
gathering and knapsack work, while parsing accounted for about one quarter of
the parse-heavy workload. These proportions explain the optimizations below;
they are not current line-level percentages.

### Durable performance lessons

#### Measure work, not proxies

`sum(row_len)` substantially overestimates gathering cost when most entries are
fixed: those entries cost little more than a predictable branch. Counts such as
constraints, nonzeros, or calls are useful only when paired with the number and
kind of live terms processed.

Before building a cache or incremental index, measure:

- calls per `(round, constraint)`;
- full row length and unfixed row length at each call;
- variables whose virtual status actually changes per projection;
- direction support and the rows reached through its variables;
- maintenance work performed by the proposed cache.

#### Optimize volume before arithmetic

The dominant costs were generally repeated closure construction, propagation,
and row walks. Removing a rational operation matters only after confirming that
it sits on the active backend's current hot path. Structural shrinking has
repeatedly beaten local arithmetic shortcuts.

#### Incremental state has a price

Incremental slack is valuable when it prevents enough scans, but every
`on_fix`, rollback, snapshot copy, cache invalidation, or dirty-list update must
be charged against the saved work. Dense fixing patterns can reverse the
result.

#### Preserve work order deliberately

Propagation order can change conflicts, directions, iteration counts, bounds,
and ticks. Bit identity across a refactor is useful evidence when the intended
change is operational only. When an algorithmic experiment changes order,
validate dual feasibility and lower-bound correctness, compare convergence and
wall-clock time, and consciously re-pin regression results if the change is
accepted.

#### Profile the right CPU

On hybrid CPUs, combining performance- and efficiency-core event sections once
produced a wrong ranking. Pin benchmarks to a quiet core, inspect the samples
from the core class on which the workload ran, interleave before/after runs, and
report variance rather than relying on one timing.

#### Keep ticks correlated with work

When an optimization removes or reorders charged work, tick counts should
change to describe the new execution. Do not preserve old totals by charging
work the solver no longer performs. Conversely, new unticked collection or
maintenance can make ticks undercount CPU time and should receive a calibrated
charge if retained.

## Index

### [July 2026 and before](notebook/2026-07.md)

- "Performance investigations (March–July 2026)": the retained and rejected changes before dated entries (incremental slack, the working-matrix fold, exact-arithmetic work, queue and memory changes).
- "Conflict analysis: chronological reasons": retained: chronological reason cutoffs replace the cyclic analysis; motivation, rejected design and limits.
- "Guided propagation replay (2026-07-14)": retained: guided propagation replay from the previous iteration's trail (later replaced by retraction).
- "Reduced-cost fixing: an `f64` pre-filter, and the upper-bound path priced (2026-07-25)": retained: an `f64` pre-filter for reduced-cost fixing, and the upper-bound path charged.
- "Tick coverage measurement (2026-07-25)": retained: regions (`trace_scope!`) so `vac-calibrate` measures uncharged time; coverage measured.
- "Cross-instance tick error: missing cost shapes, not a mispriced one (2026-07-25)": measured: the cross-instance tick error came from unpriced row reaching, a missing shape, not a mispriced constant.
- "Tick re-fit against measured coverage (2026-07-25)": retained: three conflict-analysis charge points, one constant split, all constants re-fitted.
- "How often the pre-resolution candidate wins (2026-07-26)": measured: the pre-resolution candidate earns its keep on two instances; kept. The runner-up retry was dead and was removed.

### [September 2026](notebook/2026-09.md)

- "Wide knapsacks do not identify the split; the budget is fine anyway (2026-09-08)": measured: wider knapsacks cannot identify a collinear charge split, and the tick budget does not need them to.
- "Splitting the blended charge points, and what the joint fit then saw (2026-09-08)": retained: blended charge points split; `vac-calibrate` fits a region's points jointly and withholds collinear ones.
- "Pinning the upper-bound path (2026-09-08)": retained: upper-bound rows in the regression manifests (rc-fixing, BC-forcing, Farkas paths); fifth manifest column for arguments.
- "Retiring a generation instead of walking the queue (2026-09-08)": retained: the propagation queue retires a generation stamp instead of walking pending entries on clear.
- "The rate check's first findings, and what each one turned out to be (2026-09-08)": measured: the first four `MISPRICED` findings of the rate check; only one was what its verdict said.
- "The backend mix-up was structural, and it fired on every commit (2026-09-08)": fixed: the pre-commit bench step left a Rational `target/release/vac-lp` on every commit; origin of the target-dir rule.
- "`vac-calibrate` judges the rate it was only printing (2026-09-08)": retained: `vac-calibrate` flags off-band ns/tick rates instead of only printing them.
- "Item 7: the three re-fits, and a phase that charged a discarded counter (2026-09-08)": retained: three constant re-fits; warm-start revalidation charged a counter nobody read.
- "Reading a low R²: a degenerate regressor is not a missing term (2026-09-08)": lesson: an R² near 0 can come from a regressor with no variance, not a missing term (`rc_fix_columns`).
- "Item 6: the VAC-loop maintenance regions priced (2026-09-08)": retained: charge points for six VAC-loop maintenance regions; uncharged time 12% → 0.5%.
- "Profile refresh: the queue re-checked against the current binary (2026-09-08)": measured: profile refresh before choosing a PERF_FINDINGS item; quote region shares, not milliseconds.
- "The knapsack's gate priced a step, not a bound (2026-09-10)": retained: the knapsack gate compares price × residual (the bound) with θ, not the price alone.
- "Filtering the knapsack queue at enqueue, and why the queue was not the cost (2026-09-10)": retained: knapsack queue filtered at enqueue; on clause-heavy input the queue was not the cost.
- "WCSP input through the local polytope: a baseline before group propagators (2026-09-16)": measured: WCSP read as the local polytope, baseline before table propagators.
- "Table propagation for WCSP cost functions (2026-09-16)": retained: table propagators for WCSP cost functions, with the long record of their explanations, liveness and cuts. Its sections, which other documents quote by title:
  - "First cut: explanations that ignored the direction"
  - "Root closure skipped rows it had already visited"
  - "Wall-clock timings (dyadic, knapsack on)"
  - "Why `scen07` is slower with tables: shorter steps"
  - "Tick calibration"
  - "`begin_pass` no longer scans every member row"
  - "Against toulbar2"
  - "Caveats, corrected"
  - "Tuple indicators on the trail, no support counts (2026-09-17)"
  - "A propagator interface (2026-09-17)"
  - "Table F∅IC (2026-09-17)"
  - "Wall-clock timings of the last three commits, with HiGHS and toulbar2 (2026-09-17)"
  - "Where tuple indicators on the trail cost time on `graph11`"
  - "Pedigree: the ternary tables (2026-09-17)"
  - "The `evalgm` corpus, by arity (2026-09-21)"
  - "One table algorithm at the root and above it (2026-09-22)"
  - "Bound consistency split into its two sides (2026-09-22)"
  - "Row F∅IC on the propagation queue (2026-09-22)"
  - "Does DAC gain from a second round after F∅IC? (2026-09-22)"
  - "Bound consistency and F∅IC to a joint fixpoint (2026-09-22)"
  - "A binary propagator for arity-2 tables (2026-09-22)"
  - "Two quadratic costs in the proof log (2026-09-22)"
  - "Ternary tables: the refactored layer against the old table (2026-09-22)"
  - "Covering explanations, derived liveness at every arity, reason payloads (2026-09-22)"
  - "The propagator layer: what the design settled, and what it left out (2026-09-23)"
  - "Where the time goes on CFN tables: vac-lp against toulbar2 (2026-09-23)"
  - "toulbar2 after the step-size changes; protein design; scen08's fixpoint (2026-09-23)"
  - "The breakpoint sweep by selection, and one structural step per candidate (2026-09-24)"
  - "One gathered list per candidate, and the effective RHS computed once (2026-09-24)"
  - "Stopping at the first breakpoint; replay on and off (2026-09-24)"
  - "The knapsack's sort on the slow corpus instances (2026-09-24)"
  - "The knapsack split by selection (2026-09-24)"
  - "The knapsack's dual as an exact fraction (2026-09-29)"
  - "The knapsack split by weighted selection (2026-09-29)"
  - "Where PB solve time goes, and RoundingSat's LPs (2026-09-29)"
  - "The Farkas oracle LP at the fixpoint, and the knapsack's dual as a step (2026-09-30)"
  - "The `≤` side of a priced inequality (2026-09-30)"
  - "A direction's margin, not its right-hand side (2026-09-30, 5bc99fae)"
  - "The Farkas oracle after the `≤` side (2026-09-30)"
  - "Restarting the θ schedule after a run (2026-10-01; implemented 2026-10-02)"
  - "Rows derived from nested supports (2026-10-02)"
  - "`vac-calibrate` streams its traces; the calibration at 3G ticks (2026-10-03)"
  - "Why the Farkas oracle is still infeasible (2026-10-03)"
  - "Integer conflict analysis on the corpora (2026-10-06, 36d02fc7)"
  - "toulbar2 VAC on the PB and MaxSAT LPs (2026-10-07)"
  - "Clique rows from probing; a learning loop; proof logging moved the bound (2026-10-09)"
  - "Slack variables in cutting-planes analysis (2026-10-09, stage C)"

### [October 2026](notebook/2026-10.md)

- "The θ divisor and restarts on MaxSAT Evaluation 2018 (2026-10-14)": measured: θ divisor and restarts on MaxSAT 2018; divisor 2 kept, `--theta-divisor` added.
- "Against Dlask & Werner (JAIR 2024) on MaxSAT Evaluation 2018 (2026-10-14)": baseline: against Dlask & Werner (JAIR 2024) on MaxSAT 2018.
- "Against Schwing et al.'s ε-descent (dcBP) on evalgm WCSP (2026-10-15)": baseline: against Schwing et al.'s ε-descent (dcBP) on evalgm WCSP; ε must scale with the costs.
- "Queue order: seeds, random picks, and a switch on stall (2026-10-21)": retained: queue order varied on stall (seed 1) is the default; random picks and adaptive order not.
- "Flat step optima and perturbation on stall (2026-10-21)": measured: how often a step's optimum is flat; perturbation on stall retained as an option.
- "Step rules: interior of a flat optimum, first breakpoint (2026-10-21)": measured: `--step-rule interior` and `first`; interior strong locally, neutral on the corpora.
- "Perturbation at every theta level (2026-10-21)": rejected: perturbation at every θ level loses bounds that on-stall perturbation keeps.
- "Random step rule; step rules and perturbation on WCSP (2026-10-23)": measured: random step rule; step rules and perturbation on WCSP.
- "Averaging two dual solutions on stall (2026-10-23)": measured: averaging two dual solutions on stall (`--perturb-average`).
- "Interior as the default; θ from free columns; targeted perturbation (2026-10-23)": retained then reverted: interior as the default (back to near on 2026-11-14); initial θ skips fixed columns.
- "vac-lp as a preprocessor for HiGHS and SCIP (2026-10-29) — rejected": rejected: vac-lp's learned rows as a preprocessor for HiGHS and SCIP give no gain.

### [November 2026](notebook/2026-11.md)

- "vac-lp as a preprocessor for toulbar2; dyadic aborts on knapsack resolution (2026-11-03)": measured: vac-lp as a preprocessor for toulbar2 on KPCG; exposed dyadic aborts on knapsack resolution.
- "Dyadic rounding: λ in conflict analysis, F∅IC's step (2026-11-05)": retained: λ rounded to a dyadic in conflict analysis, and F∅IC's step rounded, instead of aborting.
- "Keeping the newest learned row first until it propagates (2026-11-06) — not adopted": rejected: keeping the newest learned row first until it propagates.
- "Fixpoint nesting by default? (2026-11-07) — no, not at this cost": rejected as default: fixpoint nesting gains little for its cost.
- "Implications in cutting-planes analysis (2026-11-07) — replaced by clause minimization": replaced: implications in cutting-planes analysis, superseded by clause minimization.
- "Row loads and forcing scans by row kind (2026-11-10)": measured: row loads and forcing scans by row kind; motivated watched clauses.
- "The gap to toulbar2 on weighted CSP input (2026-11-10)": measured: the gap to toulbar2 on WCSP input; proposals A–D.
- "Bitset supports for binary tables (2026-11-10)": retained: bitset supports for binary tables (proposal B).
- "Factored member rows in conflict analysis (2026-11-11) — rejected": rejected: factored member rows in conflict analysis (proposal A).
- "Lowering θ by a patch (2026-11-11)": retained: θ lowered by a patch through reduced-cost buckets (proposal C).
- "Factored tuple coefficients: sized, not pursued (2026-11-11)": not pursued: factored tuple coefficients, sized (proposals A part 2 and D).
- "Bitsets and θ buckets on the corpora (2026-11-11)": measured: bitsets and θ buckets on the full corpora.
- "Watched clauses (2026-11-11)": retained: watched clauses (stages A–C of the watched-propagation plan), sweeps and calibration.
- "Cut fixes, rounds 1–4 (2026-11-12/13)": retained: four rounds of fixes to cutting-planes analysis (lost conflicts, weak rows).
- "Implicit tuple literals in analysis; learned rows added incrementally (2026-11-13)": retained: implicit tuple literals in analysis; learned rows added incrementally.
- "Review of the watched-propagation branch (2026-11-13)": review: the watched-propagation branch; no bug, time ratios separated from trajectory.
- "Near and watched clauses as the default (2026-11-14)": retained: near step rule and watched clauses as the defaults; MaxSAT 2018 long tail traced to interior.
- "A check for missed propagation (2026-11-14)": retained: a debug-build closure check for missed propagation; found four bugs.
- "The `≤` index of the watched clauses kept across passes (2026-11-15)": retained: the `≤` index of the watched clauses kept across passes.
- "Counted rows re-profiled; the restart's undo chosen by columns (2026-11-15)": retained: counted rows re-profiled; the restart's undo chosen by columns.
- "Watched clauses against counted rows, rerun on the committed code (2026-11-15)": measured: watched clauses against counted rows, rerun on the committed code; watched stays default.
- "One column walk per fixing (2026-11-15, rejected)": rejected: one column walk per fixing.
- "The single column walk reviewed; the trail that survives a step sized (2026-11-15)": review: the single column walk; sizing the trail that survives a step.
- "Retracting instead of replaying (2026-11-15) — retained, the default": retained (default): retracting the invalidated propagations instead of replaying the trail.
- "Slack terms that division cannot handle, by corpus (2026-11-16)": measured: slack terms that division cannot handle, by corpus (slack plan stage M).
- "Columns added during a run (2026-11-16) — stage V0, retained": retained: columns added during a run (slack plan stage V0).
- "False alarms of the table closure check (2026-11-17) — check corrected": fixed: false alarms of the table closure check.
- "Restart mode learned rows without end (2026-11-17) — stall limit added": fixed: restart mode learned rows without end; stall limit added.
- "One path for domain changes (2026-11-18) — retained; deferring the enqueue walk not worth building": retained: one path for domain changes; deferring the enqueue walk not worth building.
- "Linearizing slack literals (2026-11-18) — retained": retained: slack literals linearized.
- "Expanding slack terms in reasons (2026-11-18) — retained": retained: slack terms expanded in reasons.
- "Literal forms ahead of the model's rows (2026-11-18) — retained": retained: literal forms run ahead of the model's rows.
- "Cancelling slack terms with the reasons of their bounds (2026-11-18) — retained": retained: slack terms cancelled with the reasons of their bounds.
- "Integer learning against main (2026-11-18)": measured: integer learning on the branch against main.
- "A blocked row (A) takes its slack's virtual bound away (2026-11-19) — retained": retained: a blocked row (A) takes its slack's virtual bound away.
- "Pricing the slack literals: ablation (2026-11-19) — pricing removed (fab1aa2a)": removed: pricing the slack literals moved no bound.
- "One source per slack bound in cutting-planes analysis (2026-11-21) — retained": retained: one source per slack bound in cutting-planes analysis.
- "The reason as read, then one pass (2026-11-21) — retained (variant B)": retained: the reason as read, then one preparation pass (variant B).
- "Allowances through literals after a satisfied learned row (2026-11-21) — retained (gated)": retained (gated): allowances through literals after a satisfied learned row.
- "Trail bounds on slacks through literals too (2026-11-21) — retained": retained: trail bounds on slacks through literals too.
- "A blocked row has no allowance (2026-11-21) — retained": retained: a blocked row has no allowance.
- "The learning-stall guard as an assertion (2026-11-21) — retained": retained: the learning-stall guard is a debug assertion with slack literals.
- "Why reason entries stay unresolved, and the bound's reason weakened (2026-11-21) — retained": retained: why reason entries stay unresolved recorded; the bound's reason weakened.
- "Slack forms keep their literal sum (2026-11-21) — retained": retained: slack forms keep their literal sum; two wake gates rejected.
- "Slack forms need no relayout (2026-11-21) — retained": retained: slack forms need no relayout.
- "Review of the integer-variables branch before the merge (2026-11-22) — fixes retained": review: the integer-variables branch before the merge; all findings fixed.
- "The slack-variables plan, closed (2026-11-22)": closed: the slack-variables plan; stage record and derivations.
- "The watched-propagation plan, closed (2026-11-22)": closed: the watched-propagation plan; stage record, literature, design argument.
- "Open-thread records moved out (2026-11-22)": the dated history of four OPEN_THREADS entries (watched clauses, the Farkas oracle budgets, slack terms in cutting-planes analysis, endless learning), cut there to status and open items.
- "Schwing's ε-descent with an inexact QP, against vac-lp, toulbar2 and HiGHS on evalgm (2026-11-22)": measured: the minimum-norm direction by coordinate descent matches the exact QP and reaches the LP optimum as often as vac-lp (1786 / 1784 of 1814), 25× slower; ahead on Matching and ChineseChars.
- "Steepest ε-ascent from vac-lp's fixpoint, on PB25 and MSE24 (2026-11-22)": measured (floating-point baseline lsq-ascent): from vac-lp's dual where it stops below the LP, median 0.90 of the gap closed, within 1e-3 on 178 of 371 (vac-lp 43); gm 32 s against 0.12 s.
- "lsq-ascent: row scaling and early direction tries, on the 371 stalls (2026-11-22)": measured: the no-gain cases were an unconverged QP; row scaling fixes PB15eval and GolombRuler (median gap closed 0.91 → 0.96) but loses on PB06 wnq; trying directions every 10 passes is worse; 42 stay at no gain (near-feasible QP, coordinate descent too inaccurate).
- "The Farkas oracle by least squares, on the 368 stalls (2026-11-22)": `--oracle-backend least-squares`, no LP solver; at 100 passes it closes as much as HiGHS (mean 0.45 of the gap, 0.43 against 0.39 on gaps ≥ 10%) in 40% of the time; 400 passes best (0.51); 1600 spends the budget early; its tick constants calibrate about right locally, but run at a third of the solver's ns/tick on the cluster's CPU.
- "Least-squares passes at fixpoints and within levels, on PB25 and MSE24 (2026-11-22)": in wall time, 100 passes at fixpoints closes as much as HiGHS in a third of the time; calls within a level (`--oracle-every`) add little over the same passes at fixpoints and lower 41–77 other fixpoints; the call limit is not the cause. `--oracle-every` removed 2026-11-23.
- "A step that does not fit Ratio<i64> (2026-11-22) — retained": a step whose exact quotient overflows Ratio<i64> is taken as a dyadic just below it, instead of discarding the direction; 7 of 923 default bounds move (opm2 +11% and +19%, five losses ≤ 1.3%), no wall-time change; 6 manifest rows re-pinned.
- "The least-squares direction at a stall (A3), on PB25 and MSE24 (2026-11-22)": `--oracle-at-stall`, a threshold ladder where the restarts end; alone it matches A2 (0.50 of the gap with 20 stalls, 5.8× plain), is faster to half the gap, and never lowers another fixpoint; with A2 it reaches 0.61; perturbation after it adds nothing.
- "Calibrating the least-squares oracle's ticks (2026-11-23)": the call split into setup, passes and finish regions; `LSQ_SETUP_ALPHA` 3 → 7 (was 2.3× the average), passes and finish left at 2; the certificate's rounding, exact rebuild and margin test, uncharged until then, get their own regions and constants (rebuild 10.5–11.3 ns per entry); uncharged work is 0.3–0.4% of traced time with the oracle, 4.7% without (`build_csc`, the solve's body).
- "The least-squares oracle with learning, on PB25 and MSE24 (2026-11-23)": with `--cut-mode always` the oracle takes 364–396 of 855 instances above the LP (`always`: 323) and 117–149 below (198); its learned rows lift the LP more, and against one reference (LP + `always`'s rows) it ends within 1e-3 or above on 648–697 (543), lower than `always` on at most 17; median time 6–14× `always`.
- "The bound against time, with learning and the least-squares oracle (2026-11-23)": `--bound-log` and HiGHS's unperturbed dual bounds; at 1× plain's time `always`/`always-s20` close 0.74–0.75 of the gap (plain 0.79), oracle-every-100 runs 0.56; at 100× `always-s20` 0.963, `always-lsq100-s20` 0.972, `always` 0.932, HiGHS 0.805 and behind at every time.
- "The least-squares oracle on evalgm, and merging it (2026-11-23) — retained as `--learn-lsq`": plain already closes 0.997 of the gap on evalgm; the oracle alone helps ObjectDetection (37/37) and Matching and costs ChineseChars budget; learning's shortfall (0.955–0.966) is runs failing at 300 s or 15 GB on ProteinFolding/ObjectDetection, fewer with the oracle (12 against 19); oracle off by default, `--learn-lsq` the recommended learning configuration, learning and oracle *Supported*, A1 dropped, `--oracle-every` removed.
- "Why division rarely fires on the local polytope (2026-11-23)": rounding needs a `≤` side with a fractional allowance (MSE24: 39% of learned rows round through one); the local polytope's rows are equalities, so 92–100% of evalgm's learned rows are the LP's own conflicts; ProteinFolding's allowances come from learned rows read back as reasons; frustrated cycles give no conflict to analyse (BOUND_QUALITY §8.4).
- "Review of the least-squares oracle after the merge (2026-11-23) — fixed": the smoke test accepted unverified proofs; the stall ladder ignored the tick budget and skipped step bookkeeping (rc-fixing, logs); zero-pass loop; free columns uncharged; checked EPT negation; `--bound-log` flushed per line; runner offset regex (no result affected); 4 budget rows of `expected-lsq.tsv` re-pinned.
- "Profiling the least-squares oracle's steps: δ∅ runs out of significand (2026-11-23) — retained": on domset 19.6% of ticks went to futile representable-step searches (up to 213 prechecks) because δ∅ sat at a 63-bit significand at 2^-55; δ∅ updates that do not fit are now rounded down to a grid (loss tracked exactly under `--verify-dual`); domset `--learn-lsq` +6 at equal ticks; default moves only on domset.
- "SRMP, read for F∅IC; how often nested-row detection pays (2026-11-23)": SRMP's update, weights (leave mass at the node) and order (fixed, not addressed); its fixpoints are arc consistency of the argmin relations, VAC's kind; nested detection forces anything on 45 of 923 instances.
- "F∅IC rounds and rows that cannot gain (2026-11-25) — retained": capping F∅IC's rounds saves 1–5 % of the time to a share of the gap on PB25/MSE24 (it gains in 0–1 rounds); skipping rows with all-zero reduced costs saves 9–13 % (PB25, MSE24, GeomSurf-7) with F∅IC's result unchanged; no F∅IC is worse; skipping is the default; SRMP's options not worth building for the slow start.
- "Nested-row detection at the root: its cost, and deferring it (2026-11-25)": root detection is a median 27 % / 26 % of the ticks on PB25 / MSE24 (≤ 0.7 % on evalgm); dropping it reaches a share of the gap in 0.30–0.39 of the time but loses up to 8.5 % of the bound on 28 + 19 instances; `--nested-defer` (detect at the first run's end) gets 0.31–0.46 in every mode, but where the rows force only in the first run it equals no nested rows (spot5 under `--learn-lsq`, pb06 under the HiGHS oracle); experimental, off, default left to the final ablations; `--learn-lsq` stops on its stall cap, oracle budget or pass limit, not the tick budget.
- "Nested-row detection: memory, and a cheaper search (2026-11-25) — retained": detection adds 2.5–7.3 GB on the MSE18 instances that do not fit, which peak at 14–38 GB without it; one column searched per row, ranked by rows longer than `T` with one probe against the best so far, ties to the smallest literal: 0.83 / 0.85 of base's final runtime (recalibrated prices; 0.82 / 0.85 before) on PB25 / MSE24, pairs kept where the budget binds; detection constants recalibrated; 10 manifest rows re-pinned (restart cap and tick budgets), all VeriPB-verified.
- "Where the memory goes on the largest MaxSAT instances (2026-11-25) — retained": a counting allocator (`--features mem-profile`) on 11 MSE18 instances: the solver's per-row copy of the rows (up to 9.9 GiB), the nested-detection index kept for the whole solve (up to 7.4) and the parser's line copies outweighed the original matrix (1.8–5.5); removing them takes the peak from 20–51 to 13–33 GiB, bounds and ticks identical; the root-cache setup's per-row arrays (up to 11.8 GiB) are next.
- "Where the peak is, and four structures off it (2026-11-26) — retained": memprof records the regions open at the global peak; the readers stop writing `[0, 1]` domain rows, the ID maps shrink to 4 bytes per public ID, the solve stops cloning the variable names and nested detection moves its supports instead of copying them: pa-2 / pa-3 / EA04 peak 24.7 / 23.5 / 23.5 → 20.1 / 19.2 / 21.9 GiB heap, all 11 MSE18 instances below 21 GiB RSS, bounds and ticks identical. Then names end to end (`VarNames`, bounds keyed by index): names 1.50 → 0.38 GiB and peak RSS 20.1 → 17.2 GiB on pa-2. Then the `≤` index as a slot per literal (`LeIndex`): 1.48 → 0.25 GiB on pa-2; clauses by length per instance (pa-2/pa-3 have no binary clauses, 35–47 % unit clauses). Then root-true unit clauses unwatched and watch lists sized exactly at the first build: pa-2 watch lists 2.54 → 2.15 GiB, 1.48 of it headers. Wall time at equal ticks over the 11: user time 0.90 of the base (geomean), pa-2 / pa-3 0.82–0.83. All 11 now solve at 24 GB (peak RSS ≤ 17.2 GiB); the WCNF converter streams.
- "Five dense structures made sparse or lazy (2026-11-26) — retained": the conflict snapshot as its non-zero entries, queue stale counts in a map, nested-row indexes on first use, unit multipliers and equality weights only where non-zero / present: pa-2 / pa-3 / EA04 peak heap 17.9 / 16.9 / 21.0 → 15.1 / 14.1 / 19.0 GiB; bounds and ticks identical on all 1401 corpus runs; A-B-A-B, drift-corrected: MSE24 0.96, PB25 0.98, ChineseChars 1.025, ObjectDetection 1.04 (fixed in the next entry).
- "WCSP slowdown of the five memory changes: four causes (2026-11-26) — retained": quadratic table-declaration check (ChineseChars build 3.55 → 0.88 s), stale counts of one as a bit, unit multipliers dense from the first non-zero (WCSP fixes give most variables one), `notify` unswitched by hand after a codegen change; giraffe +2.6 → +0.8 % cycles, ChineseChars +2.8 → +0.5 %; A-B-B-A corpus: all 0.971, MSE24 0.957, PB25 0.956, ChineseChars 1.007, ObjectDetection 1.003, bounds and ticks identical on 1401.
- "Clauses satisfied at the root left out of the watches (2026-11-26) — retained (merged 2026-11-27)": up to 96 % of clauses root-satisfied (tcp, relational-inference); ticks −1 to −10 %, rc-3 −4.4 % cycles, but the ticks saved shift retraction's cost test and the restarts: causal-discovery Bands_6_277 ×2.6 time, three of four causal-discovery instances lower; branch `root-fold-clauses`.
- "Root-false literals deleted, and the trajectory change explained (2026-11-27) — retained, merged 27e1afe5": the parked branch deletes root-false literals and compacts the clause array (safe: the family lives one solve, the root closure only grows); bounds and ticks as the move version. With retraction's cost fallback off, main and the branch follow the identical trajectory on Bands_6_277 (3.8 % fewer ticks): the move came only from the tick-based cost test; cycles equal on the identical `--no-retract` trajectory. Then clauses satisfied at the root with multiplier 0 lose all their literals (inert: no propagation, no conflict, no multiplier); nearly all root-satisfied clauses qualify; trajectories unchanged. A-B-B-A on MaxSAT 2024: time/iteration 1.005 (1.001 at ≥ 1 s), 1.000 pooled on the 344 same-trajectory instances (relational-inference rc-2 0.71), bounds 19 up / 27 down (causal-discovery Mildew −1.6 %). Then compaction only once an eighth of the literals may go (bda00072): ticks identical to main on 206/510, time/iteration 0.994 (0.983 at ≥ 1 s), bounds 15 up / 13 down, all within 0.03 % but Bands_6_277 −0.22 %.
- "What conflict analysis reads from the root closure (2026-11-27) — measured, folding not pursued yet": conflict analysis is 0.3–9 % of the time on 8 MaxSAT/PB instances; root-closure entries are 0–2 % of what it reads except relational-inference rc-2 (33 %), so folding it saves ≤ 2 %. `--cut-minimize step` reruns its row pass after each of ~140 walk steps: ×2 750 analysis ticks, 82 % of the run on pseudoBoolean mps-v2-20-10 mod010.
- "Minimization: an incremental row pass, `step` against `final`, and `step-reasons` (2026-11-27)": the row pass rereads only rows through literals whose status changed (or the old set, whichever is shorter): pseudoBoolean mod010 1.39 → 0.47 s, removals identical on 8 instances; `final` removes 0–1 literals (the walk resolves everything with a reason), bounds both ways; worked example on domset-mw19-18; the row pass is 59–99 % of minimization ticks but its few removals can carry the gain; `--cut-minimize step-reasons` added. Corpus (MaxSAT 510, PB 413): step-reasons moves bounds as often down as up (27/27, 21/27) for +6/+18 % time/iter; `step` 74 up / 32 down and 52/35 for +13/+30 %, with a ×3–10 tail on PB; the row pass carries the gain. The tail: each walk step gets slower, not the walk longer (it gets shorter); both passes reread the whole resolvent at every step: on BA_RDC4 (25 000 literals) the pass along reasons is 11 of 15 s.
- "Minimization: reason rows read once per analysis (2026-11-27)" — retained: the clausal reason's row read, filter and sort done once per analysis, the greedy pick per check; identical removals (checked by assert); BA_RDC4 step-reasons −24 %, step −12 %, P=283 −20–30 %; what is left on BA_RDC4 is 16 000 rechecks per step.
- "Minimization: failures kept through the analysis (2026-11-27)" — retained: almost all redundancy checks re-prove a failure of the previous step, mostly stopped by one literal; each failure is kept for the analysis with that literal and re-checked only once it is at the degree or redundant; removals unchanged but one (bnn), bounds unchanged on four instances; BA_RDC4 step-reasons −48 %, step −40 %, fir09 −7–13 %, P=283 −35 %. Corpus rerun against b863b7cd: bounds ±trajectory only, removals unchanged (MaxSAT −0.4 %), time/iteration 0.93–0.98; opm2-z7-s2 charges ~4× fewer ticks for the same work (calibration due).
- "Minimization: the row pass reads a row only when it can remove (2026-11-27)" — retained: held weight per row side kept as statuses change, a row read in full only when held weight plus largest coefficient exceeds its spare; exact (temporary check, 11 instances); bnn −55 %, fir09 −30 % per run with 52 % more iterations, opm2-z7-s2 9× the iterations in the same time. Fix 1166da6c restores the shorter list of columns (KE_410_001, mul_8_13 had slowed 1.4–1.7×). Corpus vs ce70b5ec: PB ≥ 2 s 0.86, MaxSAT ≥ 2 s 1.02 after node noise, MaxSAT < 0.2 s +12 % (fixed cost, open); bounds MaxSAT 29 up / 0 down, PB 22 / 4.
- "Ticks of integer conflict analysis: minimization priced apart, saturation priced (2026-11-28)" — retained: minimization charged at `CUT_ALPHA` with the analysis read near the average as a blend; apart, the analysis outside it was up to 1475× its run's average ns/tick, nearly all `saturate` (two passes over the resolvent per step, uncharged); now `CUT_SATURATE_ALPHA` 1 per entry, `CUT_ALPHA` 4 → 5, reasons 4, rows 4 → 3; analysis 1.0–1.5× average without minimization, ns/tick spread 3.1× → 2.6–2.75×; css-refactoring still unbilled (60×), row pass R² 0.34.
- "The root cache's owned-row set kept up as rows are learned (2026-11-28)" — retained: `add_rows` rebuilt the set of family-owned `≤` rows over every row per learned batch, uncharged (46 % of css-refactoring github under callgrind); now only new rows are tested, exact by temporary assert on 123 runs; ticks and bounds identical; css github 3.9 → 2.0 s, amazon −25 %, dblp −22 %.
- "Ticks of integer conflict analysis: the trail walk and saturation priced (2026-11-28)" — retained: the walk passes every trail entry above its start and charged only rows resolved; saturation read the resolvent twice per step uncharged; `CUT_TRAIL_ALPHA` 9 per entry, `CUT_SATURATE_ALPHA` 1, `CUT_ALPHA` 4 → 6 (17.4 / 1.8 / 11.9 ns per entry); the region 0.95× the average, css-refactoring 3.5–4.4 → 1.78 ns/tick; four `--learn-lsq` budget rows re-pinned, VeriPB-verified.
- "Minimization against none at the recalibrated ticks, with and without least-squares learning (2026-11-28)": completed runs, total time `step`/`none` by `none` time < 0.2 / 0.2–2 / ≥ 2 s: plain MaxSAT 1.27 / 1.09 / 0.91, plain PB 1.19 / 1.14 / 1.05, lsq MaxSAT 1.22 / 1.08 / 0.93, lsq PB 1.12 / 1.04 / 0.94; bounds ±10⁻³ up/down 57/16, 39/13, 65/25, 58/34; budget-limited runs lose bound more often; the earlier "0.77 = mispricing" was `step` completing some of them; time per iteration 1.18 / 1.24 plain and, with the least-squares oracle's share taken off, 1.18 / 1.26 under `--learn-lsq` (not half: the oracle adds no iteration).
- "Saturation without a pass for the degree, and the cap pass only when needed (2026-11-28)" — retained: the degree and a bound on the largest coefficient kept as the resolvent changes, the literals read only to cap; on 1UBI.13p.19aa no saturation ever capped and saturation was 93 % of the analysis ticks; same trajectory 103 → 48 s, cycles 0.63–1.01× on the calibration set; with the cheaper charge 1UBI learns 618 rows in place of 256 (18 GB peak); two `--learn-lsq` rows re-pinned, VeriPB-verified.
- "A tick budget tested inside integer analysis (2026-11-28)" — retained: an analysis charged its work only when it ended and never tested the budget; BA_RDC4 under `step` ran 4 analyses of 8·10⁸ ticks to 3.47·10⁹ against 10⁹ (not 5 524 analyses, as an earlier note had); now tested after each resolution step with the pending ticks counted: 1.004·10⁹, 7.3 → 2.8 s; pinned rows unchanged; ≤ 4 % overrun at 3·10¹⁰ before.
- "The set of rows learned keeps fingerprints, not copies (2026-11-28)" — retained: `LearnedRows::seen` copied every row and hashed it with SipHash; now a 128-bit fingerprint per row; exact by temporary assert; 1UBI same trajectory 0.95× time, peak 17.98 → 15.77 GB.
- "The clause propagator's occurrence counts grown with new columns (2026-11-28)" — fixed: a slack literal fixed by the root closure indexed past the clause propagator's occurrence counts (panic in release too, predates the week); grown in `columns_added`; fixture and test.
- "Implicit-zero lookups read once per analysis (2026-11-28)" — retained: the row pass's "per-call intercept" was the per-entry cost of locating tuple indicators through their causes (about 30 % of 2TRX under `step`); memoized per analysis on table models, and `minimize` reads the kept degree; same trajectories; `step` 2TRX 0.78×, 1UBI 118 → 58 s, `off` unchanged.
- "The fixed-position memo moves to the analysis context (2026-11-28)" — retained: minimization's own lookups bypassed the memo; it now lives in the pass's cut site, begun per context; same trajectories; protein design under `step` 0.84–0.91× cycles, the rest within noise.
- "The solver takes the solve's matrix instead of re-adding its rows (2026-11-28)" — retained: a learned row is no longer kept in full until the solve ends; same bounds and ticks; 1UBI.13p.19aa peak 15.8 → 13.7 GB at 617 rows.
- "What proof logging costs on long learned rows (2026-11-28)" — measurement: on 1UBI derivations are 1.1 MB per row (0.18 GiB for 165), not worth streaming; `--prooflog` doubles peak RSS (5.3 → 11.4 GB) because the emitter copies every row, learned ones included, into BigInt terms twice before reading a few.
- "The proof emitter without wide integers (2026-11-28)" — retained: multipliers and divisions are written as chains of 64-bit factors over a coprime basis of the denominators; the emitter keeps no copy of the rows and tracks no derived constraint (free columns floored by the reduced cost, weakened in a Farkas refutation); VeriPB on every suite, bounds unchanged; 1UBI with `--prooflog` 11.4 → 5.3 GB RSS, no more than without it.
- "Two fuzzer findings from rounding the bound down (2026-11-28)" — fixed: bisected to e856b5f3; a non-negative increment no longer lowers δ_∅ when the sum is rounded (a repeated solve had lost 21·2⁻⁵⁸), and the harness accepts a pure-LP dual above a rounded bound (`Solver::bound_is_exact`); no pinned bound moved.
- "Minimization: prices, short runs and budget-limited losses, re-measured (2026-11-28)" — measurement: no price changes (both passes within 0.5–1.8× of each trace's average on PB/MaxSAT; the row pass fits per trace, the poor pooled R² is pooling); the short-run cost is per iteration, not fixed, and unchanged; of 10 budget-limited losses 2 are fewer iterations, 8 a lower trajectory at equal iterations (new `--iteration-budget`); the 2026-11-27 tail remains: `step` costs up to 11× per iteration where analyses are long (PB11: 925 minimizations per analysis, each from the whole resolvent).
- "Minimization: each call reads only what the resolution step changed (2026-11-28)" — retained: the resolvent logs coefficient changes and kept literals per pass; the reasons pass rereads those, literals the degree moved, and literals whose kept failure passes through a literal now at the degree or found redundant (blocker index); the row pass rereads logged literals at an unchanged degree; exact (temporary asserts; identical bounds, rows and removals at equal iterations on 14 instances, also with `--slack-literals`; VeriPB); cycles PB11 9.3×, BA_RDC4 7.7×, PB24-opm2 4.2×, fir09 1.8×, others 1.0–1.3×; CSGNaive's tail is not minimization; prices stand.
- "CSGNaive's tail under `step` is the least-squares stall ladder (2026-11-28)" — measurement, logging added: at equal iterations `step` costs 2.0× `none` under `--learn-lsq`; the 11× was 2.5·10¹⁰ ticks of stall-ladder rungs (100-pass least squares over 1.65 M rows, 1.4·10⁹ ticks each, no direction in 18) after `step` reached the end of its restarts; the oracle budget (100× the solver) does not bound it; new `Oracle:` summary line and `--verb` `orcl` lines.
- "The least-squares stall ladder, rung by rung (2026-11-28)" — measurement: ladders run from the largest reduced cost to 2⁻¹⁰ (PB/MSE 8 rungs median, evalgm 42), no rung skipped; PB/MSE 2 635 of 3 303 ladders find a direction, evalgm 36 of 372 (never below rung 22); failed ladders end the run (VAC-consistent) and are 37 % / 14 % of all ticks, 80–97 % on the worst runs; rungs identical to the previous are 25 % / 22 %, skipping them saves 38 % / 1.6 % of later-rung ticks but loses 48 PB/MSE successes (residual converging over repeated identical rungs).
- "The least-squares ladder: the objective does not show which rungs will fail (2026-11-29)" — rejected: before a successful identical rung the previous call lowered the objective by 5 % (median), before an unsuccessful one by 23 %; skipping stagnant rungs saves 0.6 % of later-rung ticks for 10 lost successes (τ = 10⁻²), 12 % for 33 (τ = 0.1), cross-call comparison worse; evalgm ≤ 2.9 %; option kept only as a patch.
- "The least-squares ladder succeeds where the previous one did (2026-11-29)" — measurement: after a success at θ₁, 89 % of the next ladders' successes lie in 2θ₁…θ₁/4 (1 216 of 2 390 at θ₁); starting there saves 87 % of those ladders' ticks, 32 % of all ladder ticks on PB/MSE; but first ladders are 63 % / 85 % of ladder ticks and most failures (561 of 668), which memory cannot help.
- "The least-squares ladder's lowest threshold first: rejected (2026-11-29)" — the restricted LP shrinks as θ falls, so a feasible lowest rung means the ladder fails; but the lowest rung is cheap only warm-started from the ~40 above it: with 100–400 cold passes the probe skipped no ladder (objective threshold up to 10⁻⁶), at 4 500 passes it costs more than the ladder, and on successful ladders its warm start lengthened them (spot5-414 125 → 191 rungs).
- "Stall-ladder rules on all corpora: the identical skip rejected, resume and budget 30 inconclusive (2026-11-29)" — PB/MSE, time gm vs base: identical skip 0.55 but 46 bounds down (15 by > 20 %, four to 0: an identical rung is 100 more warm-started passes, so the skip acts like a lower oracle budget); resume at 2θ₁ 0.97 with 121 up / 77 down (other fixpoints, raised bounds VeriPB-verified); budget 30 0.96 for 2 down; budget 10 0.66 for 31 down; evalgm 0.93–0.97 for every rule, bounds barely move.
- "The least-squares calls' distance bounds: a per-call stop, not a ladder test (2026-11-29)" — measurement: q = margin/(‖y‖‖R‖) sampled every 10 passes; stopping a call at pass 30 when q < −10 would save 28 % (PB/MSE) / 39 % (evalgm) of passes with no direction lost in those calls (untested: the next rung starts less converged); stopping at the first positive margin saves 5 % / 0.4 %; across a ladder q does not separate (failing ladders sit closer to a certificate); calls on the way (q > −0.25, rising) are followed by a success one rung lower 55 % of the time on PB/MSE, a failed ladder 84 % on evalgm.
- "Least-squares calls steered by their distance bounds: the stop helps evalgm, PB/MSE keeps a tail (2026-11-29)" — `--oracle-lsq-stop 30,-10`: evalgm time 0.85, 19 bounds up, none down; PB/MSE time 0.83, 97 up / 80 down, two to 0 (first ladders starved of warm start); `--oracle-lsq-extend -0.25,3`: PB/MSE time 1.08, 130 up / 68 down, nothing on evalgm; raised bounds VeriPB-verified. Kept experimental.
- "The least-squares stop after the first success: the collapse goes, and the saving with it (2026-11-29)" — rejected: exempting the first ladder from `--oracle-lsq-stop 30,-10` keeps PB15eval-jul6.5 (0 → +2 %) but time goes from 0.82 to 0.98 (PB/MSE) and 0.84 to 0.96 (evalgm): first ladders hold most of the ladder ticks.
- "The least-squares stop at −100 before the first success, −10 after (2026-12-01)" — evalgm time 0.84 (15 up / 2 down, as −10 alone: 19 / 0), PB/MSE 0.90 (92 / 75) against −10's 0.82 (97 / 80); keeps PB15eval-jul6.5 (+2 % instead of 0), other large moves unchanged.

### [December 2026](notebook/2026-12.md)

- "Rows unblocked when θ decreases are propagated over the root closure (2026-12-01)" — fixed: a row blocked by a non-representable step missed root forcings from a reduced-cost fixing, and clearing the flags never requeued it (`random_debug.py --tables`, CI 616857-2518, present since 8d552a5f); the cache keeps the unblocked rows for the next extension, the seed base reads a closure-change counter; one rational row up 1.6e-6, VeriPB-verified. The CI tick-out 616857-3125 is the endless-learning thread (1.45·10⁸ ticks at 968af4b7, 4·10⁷ on HEAD; 8.1·10⁶ with `--slack-literals`).
- "The long F∅IC runs with slack literals are gone (2026-12-01)" — measurement, thread closed: #4432 ended with 4dc3f4b6 (literals linearized), #11166 and #47734 with cec7808a; a fresh sweep of 6.3·10^5 solves (both backends, 10^9 ticks) has no failure, at most 507 F∅IC passes in a solve (infeasible models, under 3·10^5 ticks); the longest solves (to 2.7·10^7) are learning; nothing changes in F∅IC.
- "Slack literals on random WCSPs: the extra ticks are a long tail toward the integer optimum (2026-12-01)" — measurement: ticks ×1.34 in total, ×1.004 geometric mean; half the extra in 15 pairs; on instance 402, 94 % of the gain in the first 6 % of the ticks, then learning at small θ.
- "The least-squares stop becomes part of `--learn-lsq` (2026-12-01)" — retained: `--learn-lsq` sets `--oracle-lsq-stop 30,-10 --oracle-lsq-stop-first -100`, `--no-oracle-lsq-stop` the ablation; five `expected-lsq.tsv` rows re-pinned, VeriPB-verified.
- "A proof run charged minimization's proof records (2026-12-01)" — fixed: `clause_step` charged the reason row under `--cut-minimize step` only when recording, so a proof run took another trajectory (heart_train 12.88 → 20.82); uncharged now, runs without a proof unchanged; test `recording_derivations_charges_no_ticks`.
- "The defaults: slack literals, minimization and restarts on PB25, MSE24 and evalgm (2026-12-01)" — measurement: restarts carry bound (off under `--learn-lsq`: 171 PB/MSE bounds down >1 %, time 0.58); `step` minimization reaches 99.9 % of the best bound on 728 / 683 PB/MSE instances against 661 / 621 for time 1.00–1.14, loses 41–42 evalgm bounds; literals neutral on bound, 1.10 time on PB/MSE.
- "Minimization `step` and slack literals by default (2026-12-01)" — retained: `--cut-minimize off` and `--no-slack-literals` the ablations; default configuration unchanged; five `--learn-lsq` rows re-pinned (four lower), VeriPB-verified; the pair measured on the corpora.
- "The new defaults as a pair (2026-12-01)" — measurement, defaults kept: minimization and literals together raise 133 / 183 PB/MSE bounds against 83 / 130 down (learning / `--learn-lsq`), time 1.24 / 1.13 (spent under 1 s; 0.47–0.76 over 30 s); no harmful interaction; evalgm a wash.
- "Proof streaming; the first closure built in two phases (2026-12-15)" — retained: `--prooflog` streams (655 → 293 MB on BA_RDC4 fibo); the scratch C(0) closure that moved clause watches and changed ticks under proof logging is replaced first by a two-phase first build, then (2026-12-16) by the single seeded build alone: the fixings are logged before it, so nothing needs the rows' own closure first; trajectory as before.
- "Two panics from `random_debug.py --tables` (2026-12-15)" — fixed: an unblocked learned row propagated before it was folded in; minimization read a removed literal's sign from the trail instead of where the resolvent reads it (implicit zeros); a self-check timeout now goes to the unchecked retry.
- "`decompose_slack` keeps the row multipliers (2026-12-18)" — fixed: a decomposition zeroed the row's multiplier, and the warm-start rebuild rejected any dual with a row that would rather lower its multiplier, so the next solve started from 0; the unit rows' multipliers are still lost (open thread).
- "A decomposition keeps the fixings; edits no longer rebuild the dual (2026-12-18)" — fixed: the unit rows and certificates stay valid on the new equality as they are (unless a learned row is live); `add_variable`, `decompose_slack` and a cutoff that clamps nothing no longer rebuild the dual, which could overflow and start over; the fuzzer now checks the bound across edits.
- "A cutoff that clamps a cost fixes the column (2026-12-18)" — fixed: a cutoff at or below a column's cost fixes the column by the objective alone before the rebuild, so the bound no longer drops; pure-LP mode and fractional cutoffs still can.
