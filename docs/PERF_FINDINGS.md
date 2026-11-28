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
- out-of-order undo for the table family, so that WCSP passes can keep the
  trail too. Retraction is the default since 2026-11-15 (`NOTEBOOK.md`,
  "Retracting instead of replaying"), but every eligible pass on `evalgm`
  falls back for want of it (55 042 of 55 042 on 168 instances). Measure
  first how much of a WCSP pass a kept trail would leave standing, as the
  survival probe did for clauses;
- θ divisor 8 instead of 2 (`--theta-divisor 8`): on MSE18 ×0.93 wall time,
  bounds neutral (a different fixpoint, NOTEBOOK.md 2026-10-14). Measure on
  PB25, the RoundingSat dumps and evalgm before changing the default.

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

## 6. Tick cost model — parked, with a trigger

**Nothing to do here now.** The cost model's shapes are correct as of
2026-09-08 and its *values* are deliberately not re-fitted. What a budget
promises is that a tick buys comparable work everywhere, and it does: ns/tick
spans **3.0×** (0.979 to 2.915) across MaxSAT clauses, set covering, set
partitioning and a random graph. Individual constants being 2–7× off costs
nothing while that holds, and re-fitting installs new scale errors as readily as
it removes them — two runs of the identical binary put `ca_score_scan` at 13.8
and 17.4 ns/entry, and `nw04` puts the same constant at 0.99.

**Revisit when run time and ticks stop correlating.** `vac-calibrate` prints
per-instance ns/tick and the spread on every run and warns past
`--rate-threshold`, so the trigger is a printed number rather than something that
has to be noticed. An instance landing well outside the band is the signal.

When that happens, read `NOTEBOOK.md`, "Wide knapsacks do not identify the
split; the budget is fine anyway" — its closing section lists everything left
unpriced, what has already been refuted, and why any re-pricing has to be a
single deliberate rescale that also re-derives `probe_tick_budget`. The first
suspect is named there: the knapsack's missing flat per-call term.

The other work these items tracked is done — coverage (old items 6 and 6b), the
rate check (old item 7), and the charge-point splits — and is recorded in
`NOTEBOOK.md` under its 2026-09-08 entries.

## 7. Decide step probes from magnitudes gathered once

Every candidate step the representable-step search tries (the coarsening, the
same-denominator bisection, `refine_step_toward`) is a full precheck: one pass
over the direction's variables and dirty slacks, checking each `s_j + k·c_j`
and each slack update for overflow and representability. It is 12.4 ns per
entry after the gathered list (`NOTEBOOK.md`, "One gathered list per
candidate"), and on CFN the largest single cost of the step computation.

Most probes are far from any limit, so a conservative bound would decide them
without the pass: gather once, alongside the reduced costs, the largest `|s_j|`
and `|c_j|` (and, for the dyadic backend, the widest significand and the
exponent range), and accept a probe `k` outright when
`max|s| + k·max|c|` and the matching slack and `δ_∅` sums sit below the limits
with room for the exponent `k` brings. Only a probe the bound cannot clear runs
the exact pass. The accepted step still needs its updates computed, so one
full pass remains per step; the saving is the probes before it.

Measure first how many prechecks each applied step makes (`buffers.prechecked`
counts entries) on CFN and PB instances: if the search mostly accepts its first
candidate, there is nothing to save. The bound must be conservative in the
dyadic sense too — a sum that fits in magnitude can still fail to be
representable — so derive it from the backend's actual failure conditions, not
from `f64` magnitudes alone.

## 8. Bound propagation: lessons from pseudo-Boolean solvers

Bound propagation is a counting scheme: every fixing updates `residual`,
`lhs_max` and `lhs_min` of each row containing the variable (`on_fix`,
`src/constraint_slack.rs`), and the forcing scan of a row is skipped when
`lhs_max − max_abs ≥ residual`, with `max_abs` the row's **static** largest
coefficient. Recent PB-solver work bears on both halves:

- **A tighter gate: significant literals** (Müßig & Johannsen, *Improving
  Watched Pseudo-Boolean Propagation with Significant Literals*, Pragmatics of
  SAT 2025). Devriendt's watched scheme bounds by the fixed largest
  coefficient, as our gate does; they bound by the largest coefficient among
  the unassigned significant literals, falling back to the fixed bound for
  constraints without any. Gains were small on PB24 overall but substantial on
  large-coefficient instances (knapsack), and best on input constraints only,
  not learned ones. Here the analogue is the largest `|a_j|` over *unfixed*
  literals: a row sorted by `|a_j|` descending with a pointer to the first
  unfixed entry, advanced lazily when the gate is read and reset with the
  trail. It applies to the `<=`-side gate too. Only rows with spread
  coefficients can gain (PB, knapsack rows, learned rows after division);
  clausal MaxSAT and WCSP rows have `max_abs = 1` and cannot.
- **Watched versus counting.** Nieuwenhuis, Oliveras, Rodríguez-Carbonell &
  Zhao, *Speeding up Pseudo-Boolean Propagation*, SAT 2024 (the journal
  version, *Using Execution Logs for Improving Pseudo-Boolean Propagation*,
  Artificial Intelligence, December 2025, was not found on 11 November 2026
  and its claims are unchecked): in RoundingSat's own code watch-based
  propagation beats counting; once both keep what the common case needs
  outside the constraint (counting then loads the constraint on 6% of visits)
  the two are comparable, and a per-constraint hybrid beats the better of the
  two chosen per instance. Müßig & Johannsen, arXiv
  2511.21417 (November 2025), replace RoundingSat's hybrid rule (count when
  the watch set would hold at least 30% of the literals) by coefficient rules
  (count if `a_1 > c`, or if `a_1 > c + a_2`), which do much better on the PB25
  instances with a coefficient of at least 100, the additive rule with
  `c = 500` best (in run time; the solved counts are 96–97 against 96). Their
  Pragmatics of SAT 2025 paper also reports that the earlier hybrid mode lost
  instances on the PB24 decision track, so the hybrid result is not uniformly
  robust.

What does not carry over directly: watches pay most under backtracking
search, where they need no undo. Here the trail is rolled back each pass, and
the counters are read by more than the forcing test: the knapsack queue's
filter takes a row's remaining required coverage from them (ALGORITHM.md
§7.2), and the `<=` side reads `lhs_min`. A watched clause would have to answer
"satisfied yet?" for that filter. So the plausible hybrid is watches for
clausal rows (unit coefficients, right-hand side 1), which dominate MaxSAT
and WCSP inputs, and counting for the rest.

**Measured on 10 November 2026** (`NOTEBOOK.md`, "Row loads and forcing scans
by row kind"; 16 instances, so a first reading and not a corpus result):

- **Watches for clausal rows are worth building for MaxSAT and PB input.** Row
  propagation with its undo is about 60% of solve time on three MaxSAT 2024
  instances, and 82–100% of the row loads there are on clausal rows. Half of
  all loads are the undo at the end of each pass and another 19–29% are a
  literal becoming true in a row; a watched clause does neither. 57–86% of the
  row visits find the gate closed.
- **The clauses are short** (2.4–3.5 literals on average after the root
  fixings are removed), so a watched clause is still visited on most
  falsifications. The saving is the undo, the satisfied-literal loads and the
  closed-gate visits, not skipped falsifications.
- **Nothing on weighted CSP input:** with tables on, the linear rows are the
  exactly-one rows of the variables and their propagation is under 2% of time.
- **The significant-literal gate has no support yet.** On the rows with spread
  coefficients in this sample, a scan the gate lets through forces something
  47% (PB06 bogr_16, where the gate opens on 0.7% of visits) and 100% (PB25
  dobutsu) of the time. Only three instances here have such rows; a PB25 sweep
  restricted to large coefficients is needed before dropping it.
- **Rebuilding the row counters at each θ level** is 72% of the row loads on
  PB25 dobutsu and 31% on PB06 bogr_16, and negligible elsewhere.

Next: watched clauses for rows with unit coefficients and degree 1, counting
for the rest. What the watched rows still have to answer is listed above (the
knapsack filter, the `<=` side, the per-pass enqueue scan).
`NOTEBOOK.md`, "The watched-propagation plan, closed", has the papers'
proposals in more detail and what bounds on slack variables need from a
watched clause.

**Built, 11 November 2026; the default since 14 November** (0.68× time per
iteration at equal bounds on MaxSAT 2018, `NOTEBOOK.md`, "Near and watched
clauses as the default"; `--no-watched-clauses` turns it off; `NOTEBOOK.md`,
"Watched clauses"): both sides of every clause watched or counted by a
family. On PB25 and MaxSAT 2024 at 3·10^10 ticks the converged runs take
0.26× (MaxSAT) and 0.58× (PB25) of the default's time in total; bounds move
both ways (MaxSAT 125 up / 78 down, PB25 53 up / 84 down), every raised bound
VeriPB-checked. Under `--cut-mode always` (clauses released to the rows when
a learned slack form reads them) 0.63× and 0.72×; `CLAUSE_*` calibrated.
The lower bounds are other fixpoints: the closure check passes at every
quiet fixpoint on all 245 instances where watched ends lower.

**Counting, done carefully (from the review of 13 November 2026,**
`NOTEBOOK.md`, "Review of the watched-propagation branch"). Watches were
measured against counting as it stands, and gain 13% on PB25 at equal bounds,
where rows are not clauses. Three changes apply to every row kind and leave
the closure, hence the bounds, unchanged:

- ~~**Test at enqueue**~~: tried and rejected 2026-11-15 (`NOTEBOOK.md`,
  "One column walk per fixing"). Rows sorted by decreasing `|a|`, a scan
  that stops early, and a gate in the column walk that tests the one side a
  fixing can open. The cheapest form of the test keeps each side's margin
  and compares it with the row's largest coefficient. On autocorr, the one
  long run where counted rows dominate, that test passes on 160.4 M of the
  166.1 M (fixing, row) visits that can open a side (333.8 M visits in
  all), so it filters almost nothing (+16% cycles per iteration).
  A test against the largest *unfixed* coefficient passes on 96% of them
  too: the visits are real forcings (`NOTEBOOK.md`, "The single column walk
  reviewed"). The run is cheap because the conflict is found after 338 of
  the 19.5 k rows enqueued in a pass are dequeued; forcing during the walk
  would carry out the forcings the queue never reaches. Sorting the rows
  costs 14% on PB07 matrix. Code on branch
  `single-walk` (stashed) and in `experiments/2026-11-15-single-walk/`.
- **Watched or one-sided counted propagation for PB rows — parked, with a
  trigger.** Reviewed 2026-11-15 (same entry): counted rows are under 9% of
  cycles on nine of eleven long runs by default (autocorr 56%, insurance
  14%; hexgrid 23% under cuts), so a PB solver's row propagation can move a
  few percent. On autocorr the rows are `−k·z + Σ x_i ≥ 0`, which a watched
  scheme must watch in full. What would save there is a `≥` slack with a
  column list per literal polarity: half of the visits are a literal made
  true in a row with no `≤` side. Each such row would still have to carry
  its `≤` allowance and slack bounds when it has them. **Trigger:** a
  corpus where counted rows dominate, or search with backtracking.
- **Running sums in the layout of SAT 2024 — parked, same trigger.** One
  contiguous array of `lhs_max − max_abs − residual` per row in place of the
  three sums, read before anything of the row, with the coefficient in the
  column entry; Nieuwenhuis et al. load the row on 6% of visits that way.
  Whether it pays here depends on how often the `≤` side and the slack readers
  need the three sums separately. Counted rows are under 9% of cycles on most
  long runs (above), so not before the trigger.
- ~~**Undo by copy more often**~~: done 2026-11-15 (same entry). The restart
  copies the snapshot when the column entries to undo outweigh the rows;
  autocorr −17% cycles per iteration, insurance −5%.
- ~~**The `≤` index of the clause family** kept across passes~~: done
  2026-11-15 (`NOTEBOOK.md`, "The `≤` index of the watched clauses kept
  across passes"), ebay −9% cycles.

## 9. Knapsack step — off by default, with a trigger

**Nothing to do here now.** The knapsack step of propagation (`--knapsack`) has
been off by default since 66f9ebec: on the 2026-10-20 cluster sweep it bought 17
PB25 bounds and cost 4, left MaxSAT 2024 identical, and cost 9–11 % of wall
time (`NOTEBOOK.md`, "The knapsack step on the cluster corpora"). Its earlier
MaxSAT gains had come from the misread knapsack dual that ed3de2ec fixed, and
e5a44635 then moved both settings at once. A change elsewhere has flipped the
verdict twice, so the step can become worth having again without any change to
its own code.

**Revisit after a change to propagation, the dual or conflict analysis**, or
whenever the knapsack rows of `instances/regression/expected*.tsv` need
re-pinning. Those rows pin seven PB instances on which the settings disagree,
in both directions, with the step off and on; a change that moves the gap
between the two shows up there first. That is the cheap signal; the verdict
needs the sweep again: `experiments/2026-10-knapsack-off/recheck/deploy.sh`
(commit first), then `fetch.sh … --clean` and `recheck/analyze.py`, and compare
with `../summary.txt`, weighing bounds gained against wall time as the
default-flip decision did.

## 10. Per learned row: the known-row test

Item 10 of the previous list (rebuilding the column index per learned row) is
done (NOTEBOOK.md, "Implicit tuple literals in analysis; learned rows added
incrementally"), and so is the slack-form relayout (NOTEBOOK.md, "Slack forms
need no relayout"). What a learned row still costs, on CELAR scen06 under
`--cut-mode always` (1dc1a763 plus part 2, 2026-11-13, `perf`, one core):
`append_row` 2.3 %, and SipHash 1.6 % from `LearnedRows::is_known`. Option:
hash learned rows with FxHash. The rest of that profile is analysis proper
(`saturate` 23 %, the implicit-zero lookups `implicit_cause` 10 % and
`TupleLinks::cause` 6 %). Re-profile before taking it up: the relayout's
5.4 % on that profile is gone.

On ProteinDesign 1UBI.13p.19aa (rows of about 265k literals, 2026-11-28,
after saturation stopped rereading the resolvent) SipHash is 3.4 %: 1.5 % on
`contains`, 1.6 % rehashing as the set grows, each hash reading every term.
The set also holds a full copy of each row (about 4 MB each there; see
OPEN_THREADS.md, "Memory per learned row"). Option: keep a 64-bit fast hash
per row with the row's location (pending entry or matrix row), and compare
terms only on a hash match. The rest of that profile: the table propagator
(`remove_observed` 13 %, `set_tuple_bits` 6 %), `TupleLinks::cause` 7 %,
`finish` 4 %, `implicit_cause` 3 %.

## 11. The work before the first bound change

On PB25 + MSE24 (bound-against-time logs, `--bound-log` on the
lagrangian-direction branch, 2026-11-23), plain's first logged bound change comes
at 66% of its solve time on the median instance (55% of its ticks), and on a
quarter of instances it has added nothing by then. Traces of four slow starts
(correlation-clustering, metro, synplicate, PB12 ped3; 0.3–4 s each, chosen for
slow starts, so the shares are not corpus averages) show where it goes:

- **Nested-row detection, 37% of traced time** (`nested_index` 0.53 s,
  `nested_search` 1.03 s), and it found no pair on three of the four. Over the
  whole run (plain, 923 instances) it forces anything on 45: 537 find no pair,
  341 find pairs that never force, 81 exhaust the budget (NOTEBOOK.md, "SRMP,
  read for F∅IC; how often nested-row detection pays"). Across PB25 and MSE24
  it is a median 26–27 % of the ticks. Detection at the end of the first run
  (`--nested-defer`, experimental) reaches a share of the gap in 0.32–0.42 of
  the time with the final bounds kept (NOTEBOOK.md, "Nested-row detection at
  the root: its cost, and deferring it"), in every mode; but where the rows
  force only in the first run it equals no nested rows. Off by default; the
  final ablation runs decide. Untried: a slack pre-test on heads before
  indexing (a derived row forces only if `S` is nearly tight over what `T`
  leaves out; count how many of the 341 it skips); a budget sized from the
  first pass's ticks.
- **The first F∅IC pass, 22%**, adding little or nothing on these clause-heavy
  instances, where one row alone seldom raises the bound (3.5 M row visits, each
  with a knapsack call). Skipping rows whose columns all have zero reduced
  cost is the default since 2026-11-25 (9–13 % sooner to a share of the gap
  on PB25, MSE24 and GeomSurf-7; NOTEBOOK.md, "F∅IC rounds and rows that
  cannot gain"). Ending the pass early when a prefix gains nothing is
  untried.
- **An uncharged `vac` self region, 10% (0.45 s on one trace)**: `vac-calibrate`
  flags it UNBILLED, so the tick budget does not see it. Find the work and give
  it a charge point.

Remaining setup (CSC build, watched clauses, pass preparation) is about 9%; VAC
proper (theta levels) 19%, which makes almost all of the gain. Smaller, for
reporting rather than speed: the bound is not reported during an F∅IC pass, so
progress plots show it as one step at the pass's end.
Measure each against the whole corpus, not these four: on instances where F∅IC
or nested rows do raise the bound, cutting them moves bounds.

## Recommended next experiment

Item 4 — the largest single upper-bound cost, but it now buys bandwidth rather
than removing work and costs an invariant to maintain, so it is no longer the
obvious first pick it once was. It is no longer *blocked*: `rc_fix_columns` fits
at 1.18–1.19 ns/tick and reads `const` rather than a false R² ≈ 0, so a rewrite
of that scan can now be told apart from a change to it.

Note that `probe_tick_budget` in `instances/miplib-2017-interesting.csv` is stale
by ~3.2× cumulative, and by more since the 2026-09-08 charge-point splits moved
tick totals again. Re-derive it before any budgeted comparison; `NOTEBOOK.md`
carries the history of what moved it.

Item 3's replay bullet has been sized and drops accordingly: 16.7% of replay
calls are unproductive without an upper bound and 18.5% with one (the fixed
256-call drought limit is binding on both), so a perfect yield rule caps out near
5–6% of solve time on the largest region, and realistically well under. That is
no longer clearly ahead of item 5 for end-to-end MIPLIB time.

Otherwise choose by workload goal. For end-to-end time on the slow MIPLIB subset,
profile parser and model construction (item 5): most corpus time is in instances
with no projection-driven virtual-set updates, dominated by parsing, allocation,
sorting, and sparse-matrix construction. For projection-heavy MaxSAT workloads,
item 3's trajectory-changing experiments. The box-bound-row elimination that used
to sit here is done: the rows are gone, so peak memory on the large instances is
no longer dominated by them.

For propagation-heavy runs, item 8's counts come first: they are cheap
instrumentation and decide whether either change is worth building.

Not the knapsack queue: the item that used to lead this file has landed, and
`NOTEBOOK.md`, "Filtering the knapsack queue at enqueue", records why the queue
traffic was never the cost. Read it before proposing anything else there.
