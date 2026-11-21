# Open threads

Lines of work that were started, measured or decided on, and left open. Each
entry says where it stands, where the evidence is, and what would move it.
When one closes, delete it here and record the outcome in `NOTEBOOK.md`.

Other queues, not repeated here:
- `PERF_FINDINGS.md`: untried performance ideas.
- `BOUND_QUALITY.md` §7: open design questions for the bound-quality directions.
- `CODE_HEALTH.md`: refactoring not yet done.

## Bound quality

### The θ schedule stops on variable reduced costs alone
- **Status:** observed 2026-11-11 (`NOTEBOOK.md`, "Watched clauses").
- **What:** when no variable has a positive reduced cost below θ, the run ends
  (`no-reduced-cost`, `vac/mod.rs`, `largest_rc_below`), although rows may
  still have positive multipliers whose `≤` sides a lower θ would open. On
  PB11-mul_8_11 with `--watched-clauses` the run ends after 10 iterations at
  29; the default reaches 37.06.
- **Next:** let the schedule lower θ from the row multipliers of inequalities
  with a `≤` side as well, and count how many runs on the corpora end this way
  with a positive multiplier left.

### Watched clauses
- **Status:** the default since 2026-11-14 (`--no-watched-clauses` turns
  it off): on MaxSAT 2018 at the committed code, 0.68× time per iteration at
  equal bounds, bounds 255 up / 181 down (`NOTEBOOK.md`, "Near and watched
  clauses as the default"). Built on branch `watched-propagation`;
  `NOTEBOOK.md`, "Watched clauses". 0.26× time
  on MaxSAT 2024, 0.58× on PB25; bounds move both ways. Under
  `--cut-mode always`, with clauses released to the rows when a learned slack
  form reads them: 0.63× / 0.72×, bounds still move both ways. `CLAUSE_*`
  calibrated.
  On all 245 instances where watched ends lower, both sides of every watched
  clause are closed at every quiet fixpoint (`release-debug` closure check):
  the moves are other fixpoints, not lost propagation.
- **Review, 2026-11-13** (`NOTEBOOK.md`, "Review of the watched-propagation
  branch"): no bug found, and a soak with `--watched-clauses` after the
  incremental learned rows is clean. The time ratios above mix speed with
  trajectory: at equal bounds 0.87× on PB25 and 0.39× (sum; 0.64× per
  iteration) on MaxSAT, 0.83× / 0.85× under cuts. The sweeps predate the
  calibration and the cut fixes. On ebay a third of the watched run was the
  `≤` index rebuilt and rechecked at every pass.
- **`≤` index kept across passes, 2026-11-15** (`NOTEBOOK.md`, "The `≤`
  index of the watched clauses kept across passes"): same trajectory, ebay
  −9% cycles. The variant that checks only the clauses pending under the base
  was rejected: on MaxSAT 2024 and PB25 by default 67 bounds up, 158 down
  (integer 23 / 103), even under cuts.
- **Counted rows re-profiled, 2026-11-15** (`NOTEBOOK.md`, "Counted rows
  re-profiled; the restart's undo chosen by columns"): under 8% of cycles on
  10 of the 11 longest PB25/MaxSAT 2024 runs, so the enqueue test is parked
  (`PERF_FINDINGS.md` §8, with a trigger). The restart now copies the slack
  snapshot when the columns to undo outweigh the rows: autocorr −17%
  cycles per iteration, insurance −5%. The watched clauses are 40–60% of
  cycles on most of those runs; `WatchedClauses::replay` alone 7–23%.
- **Replay sized, 2026-11-15:** each pass re-derives 94–99.9% of the
  previous trail, but keeps its order only briefly where the trail is long;
  retracting the dependents of what a step changed is recorded as a
  direction (`PERF_FINDINGS.md` §3).
- **Rerun on the committed code, 2026-11-15** (`NOTEBOOK.md`, "Watched
  clauses against counted rows, rerun on the committed code"): summed time
  over converged pairs 0.26× on MaxSAT 2024 and 0.57× on PB25 by default,
  0.32× / 0.83× under cuts; ticks per iteration 0.59× / 0.84× and 0.61× /
  1.02×. Bounds by default 135 up / 76 down on MaxSAT, 52 / 77 on PB25;
  under cuts 71 / 76 and 60 / 70.
- **One column walk per fixing, 2026-11-15** (`NOTEBOOK.md`, "One column
  walk per fixing"): rejected. A gate on each side's margin passes on 160.4 M
  of the 166.1 M (fixing, row) visits that can open a side on autocorr
  (333.8 M visits in all), where the queue's duplicate check
  collapses them to 31.6 M enqueues; +16% cycles there. Branch
  `single-walk` (stashed). Watched PB propagation is the untested
  alternative (`PERF_FINDINGS.md` §8).
- **Review of the above, 2026-11-15** (`NOTEBOOK.md`, "The single column
  walk reviewed; the trail that survives a step sized"): the rejection
  stands, but an exact gate passes on 96% of those visits too, and only 338
  of 19.5 k enqueued rows per pass are dequeued before the conflict. A PB
  solver's row propagation can move a few percent outside autocorr. The
  larger cost is re-deriving the trail: 51–100% of a pass's literals are
  still forced after the step on ten of eleven long runs (`≥` sides only).
  Keeping the trail is the direction (now built: "Retraction" below). Probes in
  worktrees `single-walk-eval` and `main-eval`, uncommitted there; diffs in
  `experiments/2026-11-15-single-walk-eval/`.
- **Next:** `--knapsack` with watched clauses drops the knapsack level on
  owned clauses without saying so.

### Retraction (keeping the trail across a step)
- **Status:** the default since 2026-11-15 (`--no-retract` turns it off;
  `NOTEBOOK.md`, "Retracting instead of replaying"). On PB25 + MaxSAT 2024,
  0.74× wall time per iteration, and bounds about even (135 up, 154 down).
  Where a bound moves, the move depends on the order in which conflicts are
  found: shuffled instances flip its sign. VeriPB verified 326 runs.
- **Open:**
  - Tables cannot undo out of order, so every WCSP pass falls back
    (`PERF_FINDINGS.md` §3).
  - Explained propagations (nested rows, table support rules) always come
    off. Their dependencies could be computed lazily, through `explain()` at
    sweep time, instead of being recorded.
  - An abandoned guard sweep has no backoff and is not counted separately.
  - On WCSP, where every pass falls back, ticks still differ by about 10^4
    in 3·10^10 on three instances. Unexplained.
  - `clause_begin_kept_pass` is an 11 ms uncharged gap (the queue drain).
  - Instances over 5 MB were never shuffled.

### The interior step rule under cuts
- **Status:** measured, open (2026-11-14). Near is the default again; under
  `--cut-mode always` on MaxSAT 2018, `--step-rule interior` ends higher on
  157 instances (median +2.8%, integer bound up on 133) and lower on 88,
  at 1.27× ticks (geometric mean). The gains come from a few families at
  4–12× the ticks: spot5 21 / 1, af 21 / 2, auc 15 / 0, css 11 / 0,
  kbtree 8 / 0. Near converges there, so these are other fixpoints.
  Without cuts the two rules are even. On cluster expansion interior lets
  F∅IC creep (35 passes, a lower bound, 10–60× the ticks).
  A counterpoint (2026-11-18, `integer-variables`, `--slack-literals`): in
  the sweep `slack_literals_across_solves`, near loops on 1 in about 10^5
  small models, in F∅IC at the start of a later solve; interior has no
  failure in 4·10^5 (seeds 1, 103, 104, 105). On an infeasible LP it climbs
  the same ascent with larger steps and reaches the objective's range sooner
  ("F∅IC does not end after a change, with literals", below).
- **Evidence:** `NOTEBOOK.md`, "Near and watched clauses as the default";
  `experiments/2026-11-14-mse18-watched/interior-gain.py`.
- **Next:** split the rule (`--step-rule interior-directions` /
  `interior-rows`) on spot5, auc, kbtree and af under cuts. On IS17 the
  row part loses the bound and the direction part only costs ticks; if the
  direction part carries the cut-mode gains, interior directions with cuts
  is a candidate default for cut mode. Otherwise find what the midpoint
  gives the learned rows (fewer reduced costs at exactly zero, hence other
  conflicts?) and whether a cheaper perturbation gives the same.

### A check for missed propagation
- **Status:** built (2026-11-14), in debug builds and in the soak
  (`NOTEBOOK.md`, "A check for missed propagation").
- **Next:** the check does not cover the knapsack step's reduced-cost
  fixings, which are not bound consistency.

### Fixpoint nesting: a cheaper detection
- **Status:** idea. A smaller share of the ticks does not help
  (`NOTEBOOK.md`, "A smaller detection budget"): at 5% with one free
  detection, nesting modulo equivalences still costs ×1.16 wall time for 131
  better integer bounds of 1 259 (26 worse). The cost is in the first
  detections themselves.
- **Next:** profile a detection on an instance where it finds nothing, and
  see what an incremental detection (rows read through new fixings only)
  would save.

### Clause minimization in conflict analysis
- **Status:** built (`--cut-minimize step|final`, experimental, uncommitted
  2026-11-07); replaces `--cut-implications`. Corpus sweep: `step` 187 up /
  167 down against `always` (150 / 101 rounded up), ×1.18 ticks
  (`NOTEBOOK.md`, "Implications in cutting-planes analysis").
- **What:** the `--cut-implications` gain on PB09 was learned-clause
  minimization by self-subsumption, not coefficients merging. `--cut-minimize`
  does it directly: greedy-minimal clausal reasons, MiniSat-style recursion
  over literals at the resolvent's degree, and a pass through any row implying
  a literal from literals at the degree.
- **Losses:** not weaker rows. On the PB06 and PB24 losses neither
  configuration's learned rows move the LP optimum, and VAC stops far below it
  (by 45 on PB06 30:70, by 64 600 on PB24 mitre); judgment-aggregation losses
  are under 0.05 %, on budget-limited runs (`NOTEBOOK.md`, "Where the losses
  come from").
- **Open:** ALGORITHM.md §9.5 text; whether implications belong in
  propagation at all, now that the gain is not merging; why VAC stops so far
  below the LP optimum on PB06 and PB24 (`--oracle-directions` closes most
  of it on mitre once restarts are uncapped; see the oracle thread below).

### The Farkas oracle and the tick budgets
- **Status:** the loss without a step fixed 2026-11-07; two budget questions
  open.
- **Fixed:** restarts were budgeted on all ticks, the oracle's included, so a
  restarted run that called the oracle was abandoned or capped before VAC had
  used its share. They are now budgeted on the solver's ticks less the
  oracle's (`runs.rs`, `solver_ticks`). domset-mw19-18/19 and PB06 factor
  131·277 now stop at the bounds they reach without the oracle; n3div36 rises
  to 553.47 (VeriPB-verified). `NOTEBOOK.md`, "The oracle and the restart
  budget".
- **Open:**
  - HiGHS time per priced unit still varies with the dual state: under the
    near/watched default (2026-11-14) the oracle smoke row ba-rdc4-fibo takes
    449 s for 3·10^9 ticks (95 % the oracle's, `HEkkDualRow::choosePossible`
    and `chooseFinal` lead the profile) against 73 s with
    `--no-watched-clauses`, at about the same iteration count: each
    iteration costs 6× more, consistent with dual degeneracy (not checked).
    The row now runs at 1.5·10^9 ticks (55 s, 3 oracle steps).
  - The restart cap (5 × the first run) stops oracle runs that still gain:
    mitre reaches −67 636 capped and 4 912 uncapped (LP optimum 7 652), in
    2.4·10^10 ticks of which 97 % are the oracle's.
  - `--oracle-budget 100` lets the oracle take 99 % of the budget before the
    first run ends: PB06-30:70 stops at −74.75 against −60.65 for the first
    run without the oracle and −36.43 with restarts.
  - Tuning sweep (2026-11-08): budget 10 keeps most of budget 100's gains on
    PB25 and the RS dumps with a p90 run length 6–7× shorter; on MaxSAT 2024
    the oracle loses as often as it gains. The oracle's ticks are priced
    about 5× too high against wall time (1.2 against 6.2 ns/tick), so the
    tick budget starves oracle runs. Recalibrated 2026-11-08 (60 per entry,
    ½ per iteration × size; error 11× → 3.4×, `NOTEBOOK.md`, "Recalibrating
    the oracle's ticks"). At about 10 minutes (1.2·10^11 ticks) the oracle
    gains more and loses less than at 3·10^10, budget 10 about as well as
    100, but 104–149 oracle runs exceed 1 500 s: on some instances HiGHS's
    time per iteration is ~40× the price (PB07-matrix_5x3_6). Refitted from
    per-call timings: iterations × matrix entries (15 per entry, ½ per
    iteration × entry), 2.8× per instance and at worst 7× under, against 83×
    before (`NOTEBOOK.md`, "A cost model for HiGHS from its calls"). Rerun at 10
    minutes: oracle ns/tick over the solver's is now 0.7 geometric, at worst
    6.6× (was 28×); killed runs 104 → 64 (q10), 149 → 113 (q100), most because
    1.2·10^11 ticks exceeds 1 500 s at those instances' own rate. The budget
    now bounds HiGHS about as well as it bounds the solver. Against HiGHS on
    the same node (`NOTEBOOK.md`, "HiGHS against vac-lp, with and without the
    oracle and cuts, on one node"): without cuts the oracle brings 46 of the
    400 instances below the LP optimum to it and leaves 344 below, and on those
    HiGHS reaches the optimum sooner at p90; with cuts it lifts 62 of 201, and
    its p90 time is 1.8× HiGHS's (vac-lp without it: 0.2×). Against the LP
    optimum with its own learned rows and fixings, a run with cuts is at it
    on about 60 % of instances; the oracle halves the mean gap (0.14 → 0.06)
    and learns stronger rows on 130 instances, weaker on 45 (`NOTEBOOK.md`,
    "The bound against the LP optimum with the run's own learned rows"). Open: whether the
    oracle earns a place (q10: +93/−28 MaxSAT, +126/−10 PB25, +100/−7 RS dumps,
    at 5× the wall time). `NOTEBOOK.md`, "The oracle at about 10 minutes, with
    HiGHS priced per entry", "The oracle at about 10 minutes". `NOTEBOOK.md`,
    "Tuning the oracle: budget and minimum θ".

### Learned rows get priority for one pass only
- **Status:** a loss in restart mode, seen and not fixed.
- **Problem:** the newest learned row propagates ahead of the model's rows
  for one pass only (`ALGORITHM.md` §9.5). Dyadic `--cut-mode restart` stops
  at 7/9 instead of 1 on
  `tests/solver_tests.rs::learned_cut_non_dyadic_lp_optimum`.
- **Tried:** keeping the row first until it propagates fixes the example, but
  on a corpus run under `--cut-mode always` it only moves to another fixpoint
  (as many bounds down as up). Not adopted.
- **Open:** restart mode only, which no measured path uses.
- **Evidence:** `NOTEBOOK.md`, "Dyadic rounding: λ in conflict analysis,
  F∅IC's step" and "Keeping the newest learned row first until it
  propagates".

### Partly fixed rows are put on the queue every pass
- **Status:** open question.
- **What:** the enqueue scan always schedules rows with `is_partial_crisp`.
- **Evidence against it:** on rna10 this costs bound in every row order
  tried; on 40 MSE18 instances it is a wash.
- **Claimed reason:** the field's comment says reduced-cost drift in the
  knapsack needs it. Never tested.
- **Next:** drop the forced enqueue behind a flag; run PB25 + MaxSAT 2024 for
  bounds and VeriPB.
- **Evidence:** `NOTEBOOK.md`, "The θ divisor and restarts on MaxSAT
  Evaluation 2018", "Default against `--pure-lp`".

### Vacuous directions stop the level
- **Status:** postponed on purpose.
- **What:** conflict analysis rejects candidates whose Farkas value
  `R = yᵀb ≤ 0`; if all candidates are rejected, the θ level counts as
  blocked.
- **The gap:** a reason with a large coefficient can overshoot a real
  wipeout into `R ≤ 0`. A second, independent conflict at the same θ with a
  positive direction is then never reached: every pass rederives the same
  negative conflict.
- **Remedy if it bites:** temporarily block the reason that carries the
  slack, or block it at the reason/pivot level.
- **Revisit when:** a PB instance stops at a blocked level with a
  large-coefficient reason in the conflict. Small-coefficient corpora
  (MaxSAT, WCSP) cannot hit it.

### A Lagrangian step as a direction
- **Status:** idea, unmeasured (2026-11-08).
- **What:** the reduced costs and row multipliers define a reformulation of
  the instance. One iteration of a Lagrangian method on it (relax the rows,
  minimize over the box at the current multipliers, take the subgradient,
  i.e. the rows' violations at that minimizer) gives a direction in the
  multipliers. If it improves the bound, follow it; if not, it is no worse
  than the random perturbations used now to leave a fixpoint.
- **Note:** at a fixpoint many reduced costs are 0, so the minimizer and the
  subgradient depend on how ties are broken; that choice is the design
  question.

### Lowering a multiplier ("two-sided F∅IC")
- **Status:** idea, unmeasured.
- **What:** after the knapsack-dual fix, almost every row the Farkas oracle
  still finds violated is an over-satisfied tight row. These gain by
  lowering a multiplier, which VAC never does except through the `≤` side.
- **Evidence:** `NOTEBOOK.md`, "The Farkas oracle after the `≤` side";
  `BOUND_QUALITY.md` §1.

### Farkas-oracle refutations VAC still misses
- **Status:** cause breakdown known (95 of 179 oracle LPs refuted).
  - 45 tolerance stops: the step size collapses mid-level.
  - 48 fixpoints: 14 of them need 3–4-row aggregations of cardinality rows
    (PB06-30, mps-v2).
  - 2 no-step.
- **Next:** either a tick or iteration budget for the long tail, or the
  aggregations (nested-support rows below cover part of them).
- **Evidence:** `NOTEBOOK.md`, "The Farkas oracle after the `≤` side";
  `BOUND_QUALITY.md` §1.4.

### One small step ends the solve (tolerance stop)
- **Status:** to rethink together with the restart rule ("Restarts that gain
  almost nothing", below), 2026-11-13. Constraint from the user: the answer
  must not buy a 0.1% better bound with 10× the run time. A stop rule that
  is only less eager (a finer tolerance, more runs) is not it.
- **Problem:** a single step gaining bound but no more than the tolerance
  ends the run; with no restart left, the solve. `--fixpoint-nesting-equivalent`
  triggers it early: PB06-30:30:4.5:0.95:98 stops at 1.19 at 2^-20 and
  reaches 3.86 at 2^-24 (`NOTEBOOK.md`, "Nesting modulo equivalences at
  fixpoints"). Of the oracle refutations VAC misses, 45 of 95 were already
  tolerance stops.
- **Mechanism, found on Linkage (2026-11-13):** a step of non-dyadic length
  (16/3, 53/3) is rounded down and leaves residues of about 2^-31 in some
  reduced costs. A later direction bottlenecked by such a residue gains
  2^-31, then 2^-33, 2^-35: each counts as convergence and ends a run. The
  next real step recovers the residues (pedigree19: k = 12 + 2^-31 + 2^-33).
  So the stop says "a residue was hit", not "the bound converged". Whether a
  solve ends early depends on when such steps fall, which any change to the
  direction order moves: table observed tuples (a10340aa) moved pedigree19
  3582 → 3285 (three tiny steps exhaust the runs after 32 steps instead of
  140), pedigree39 11174 → 11007, pedigree40 5759 → 6008. Tolerance 2^-30
  changes nothing on pedigree19; 2^-40 runs both builds ~4× longer, to
  3624 and 3671 (`NOTEBOOK.md`, "Cut fixes, rounds 1–4").
- **Ideas:** do not count a step whose length is set by a sub-tolerance
  residue (detect at the step: bottleneck value ≤ tolerance); stop only
  after several steps in a row gain no more than the tolerance; decide the
  stop on a whole θ level's gain. Pair with a restart rule that weighs gain
  against cost, and measure bound *and* ticks on evalgm and the LP corpora.
- **Evidence to come:** the `nesteq` sweep runs both tolerances
  (`experiments/2026-11-nesting-equivalent`).

### Long runs of steps of about θ at one θ
- **Status:** found 2026-11-20 on a sweep model (#47734, pricing ablation);
  37 instances traced. The user's lead: θ should react to a run of small
  gains.
- **Problem:** θ is lowered only when a pass gains nothing, and a step
  gaining more than the tolerance keeps the level. When something caps each
  step's gain near θ, the level runs until the bound has crossed the
  distance θ at a time:
  - #47734 (`--slack-literals --cut-mode always`): each round puts a literal
    on the slack of the row learned the round before, false at cost θ, and
    the step gains θ: 3.002·θ per three rounds over 770 literals at θ =
    5.0·10^-4, bound 3.889 when the budget ends, integer optimum 4.
  - PB25-dobutsu-shogi-master-noopt (`--cut-mode always`, with or without
    literals): 2519 steps at one θ (no θ level), gain/θ from 0.75 (p10) to
    1.00 (p90), longest run within 3 % of θ 735 steps, budget spent. Without
    cutting planes: median 4θ, converges.
  - The three ParametricRBACMaintenance instances that spend the budget:
    median 1.06–1.14θ, runs of 59–95.
  - Not only with learning: F∅IC's 35 passes of tiny steps on IS17 and the
    1710 passes of #4432 ("F∅IC does not end after a change, with literals") are
    long runs of small gains at one θ.
- **Exactly θ is not the signature.** On the 37 instances
  (`experiments/2026-11-19-pricing-ablation/`, `ramp_analyze.py`) the median
  gain is 0.25–1.2θ, p10–p90 roughly 0.1–2θ. A run of steps within 3 % of θ
  ends mostly on a step of another size at the same θ, rarely on a θ change.
  A test has to read a rate (the level's gain per step against θ, or per
  tick), not equality with θ.
- **Ideas:** a gain capped by θ says θ is the limit, not the model, so the
  answer may be to raise θ (a schedule that moves both ways) rather than to
  lower it or end the level; measure both. Trigger on a window of steps whose
  mean gain stays within a band around θ. Determinism holds as long as the
  trigger reads bounds and step counts, not time. Measure bound and ticks on
  the 923 instances and evalgm; the budget-spent instances above are the
  first targets.

### Nested-support rows: dynamic detection
- **Status:** the structural version is on by default (bc37d7dd).
- **Open:** PB06-30's pairs nest only after θ-level fixings, so they need
  detection during the run. Also open: near pairs gated by cost, and garbage
  collection of rows at θ-level ends.
- **Evidence:** `NOTEBOOK.md`, "Rows derived from nested supports";
  `BOUND_QUALITY.md` §7.

### Clique rows
- **Status:** the prototype works; nothing is in the solver yet.
- **Prototype:** `experiments/2026-10-directions/cliques/`; NOTEBOOK
  section near "345 instances; prototype".
- **Agreed design:**
  - Write rows as `Σ ¬ℓ ≥ |C| − 1`.
  - Separate at a fixpoint by reduced costs: the gain is `Σc − max c`,
    positive iff at least two literals have `c > 0`.
  - Take edges after root bound consistency.
  - Store cliques HiGHS/SCIP-style (star cliques; merge into set-packing
    rows).
  - Budgets in ticks; validity from VeriPB.

### Integer reasoning: what is left
- **Status:** cut modes are committed (36d02fc7).
- **Open:**
  - Learned-row garbage collection by activity.
  - Discarding learned rows the LP already implies. On the vertex-cover
    regression instance, 539/539 learned rows are LP-implied; on PB09 about
    40%.
  - A delete callback to a host solver when garbage collection removes a row.
- **Evidence:** `NOTEBOOK.md`, "Integer conflict analysis on the corpora";
  `BOUND_QUALITY.md` §2.

### Tuple literals for learned rows and for analysis
- **Status:** part 1 (a10340aa) and part 2 (e1061ab0, with 1dc1a763 and
  485412a6) committed 2026-11-13 and measured (NOTEBOOK.md, "Implicit tuple
  literals in analysis; learned rows added incrementally"). Full-row
  resolution: 4.8× faster than part 1, bounds even against part 1 and B2
  (`--no-binary-tables --no-derived-tables`), behind B1 (`--no-tables`) by
  21 / 54.
- **Open: GeomSurf-7 loses to `--no-tables`** (0 / 30 with cuts, 0 / 31
  without). The table propagators, not the analysis; look at which deduction
  B1's rows make there that the tables do not, and at the step sizes.
- **Dead after part 2:** the round-3 fallback that adds an explanation
  unchanged, and its conflict check, fire in no current configuration of
  the 168-instance grid; remove them. The 4.8× of part 2 is not separated
  from 1dc1a763 (`cB2` against `cB2b`, without implicit zeros, is 0.41×),
  and part 2 raises observed-tuple fixings 109 M → 366 M
  (`NOTEBOOK.md`, "Review of the watched-propagation branch").
- **Removed: the clause variant** (`--cut-implicit-clause`), worse on bounds
  (17 / 66 against the full row) and slower on GeomSurf-7, though it won on
  CELAR (5 / 1); NOTEBOOK.md has the numbers.
- **Watch the cost of the walks:** a value at 0 walks every observed tuple
  of its row, already fixed ones included, and the list only grows. Traced as
  `table_remove_observed` and `table_observe`; on CELAR scen06 after part 2,
  `remove_observed` is 3 % of samples. If it grows, skip the walk when the
  row's observed tuples are all at 0 already, or index the terms by table.
- **Per learned row** what is left is PERF_FINDINGS.md item 10 (slack-form
  relayout, the known-row hash).
- **For future propagators:** the same mechanism serves any propagator that
  must choose whether to push many internal literals to the trail: leave them
  implicit, give each a position and a reason computed on demand
  (`PropagatorKind::implicit_zeros`), and push to the trail only those a
  learned row contains.
- **Still to measure:** the MaxSAT/PB grid (no tables, so it checks only
  1dc1a763's effect there).

### Slack variables: what is left
- **Status:** the plan (`SLACK_VARIABLES_PLAN.md`, 16–21 November 2026, deleted) is
  closed at the merge of `integer-variables`; its stages and derivations are in
  `NOTEBOOK.md`, "The slack-variables plan, closed", and the solver as built in
  ALGORITHM.md §9.5–9.6. Slacks are integer variables of propagation and
  analysis, not columns of the matrix; a virtual bound that division would lose
  is stated by a 0/1 literal `[s ≥ u+1]` (`--slack-literals`, *Experimental*),
  and a bound with a reason is cancelled with it (the reduction, F2).
- **Not done: slack columns (stage G, decided 2026-11-21).** One form per
  learned row, with a reduced cost per slack, would replace the two copies
  (`S` in the LP, `R` in the slack-form family). The LP is the same either way
  (`R` substituted is `d·S`), so the gain is time: the propagation of `S` is
  0.58 % of the ticks on the 923-instance corpus with `--slack-literals
  --cut-mode always` (median 0.05 % per instance, 4 instances at 10 % or
  more), against a change to the dual state, the step, reduced-cost fixing,
  the certificate and the proof. The slack-form family costs more (7.8 %, up to
  half of a run), but that is a propagation matter apart from slack columns
  (`experiments/2026-11-21-g-estimate`; PERF_FINDINGS.md item 11). Reopen it
  with general integer variables, which need the same dual side, or if `S`
  grows to a real share of a corpus's ticks.
- **Bound events (the rest of stage F1).** Row `i` does not push its slack's
  implied bounds eagerly, and rows wake on the literals of a slack's row, not on
  bound events; the watches per literal (about 400 watched variables per
  learned row with slack terms on PB25) are not saved. This is step 2 of "One
  event path for propagation".
- **General integer variables in the model (stage E).** Waits for the dual
  side of slack columns.
- **Open questions.**
  - Knapsack fixing and F∅IC read a row with integer terms at its bounds; their
    own rule for such a term is not worked out.
  - Whether a negative reduced cost on a slack column is ever worth taking: its
    upper bound `U_i` is implied by its row, so it adds nothing at the LP
    optimum. Matters only with slack columns.
  - The caps of the reduction (the depth of literal chains, the 4096-literal
    length) are where the remaining unresolved entries are (`NOTEBOOK.md`, "Why
    reason entries stay unresolved"); they were set, not tuned.
  - cMIR instead of division (Mexi et al., *Cut-based conflict analysis in
    mixed integer programming*, INFORMS J. Computing 2025, §4.2), which
    dominates division. Their §7 shows that with general integers a valid
    violated inequality may not exist from the reason and conflict alone; they
    aggregate anyway (72 % success), rescue about 3 % more with cMIR, and fall
    back to graph-based analysis. Relevant to stage E.
  - A literal's column stays when the literal is retired (an unused 0/1 column
    with objective 0); collecting those columns is not done. Keeping literals
    implicit, as views of the slack's bounds as CP solvers do, is the
    alternative if a corpus needs far more literals than the at most 249 per
    instance measured.

### Slack terms in cutting-planes analysis: fewer special cases
- **Status:** review of 2026-11-19, of the branch at c615c1d0, checked
  against the code at 48f77e57. Steps 1 and 2 done (2026-11-20): pricing is
  removed (fab1aa2a), with three rules on chains of literals
  (`NOTEBOOK.md`, "Pricing the slack literals: ablation"). Next: step 3
  (F1, then one cancellation), compared against fab1aa2a on the 923
  instances, the proof sweep and the debug soak. The θ-ramp experiment
  ("Long runs of steps of about θ at one θ") goes on `main`, apart from
  this branch, so as not to move the baselines of step 3.
  The question: can the cases added for slack terms in reasons
  (stages V1 and V2, the linearization, the expansion, F2) be fewer?
- **What cannot be simpler.** A slack term that the division by the pivot's
  coefficient would weaken needs one of two things. Under a virtual bound,
  which has no reason, it needs the literal `[s ≥ u+1]` as a seed. Under a
  bound with a reason, it needs cancelling with that reason (Mexi et al. 2025,
  §6). That is two cases.
- **1. Pricing may be redundant since the linearization (2026-11-18).**
  Pricing (V2) was added because in V1 a learned row over an open `ℓ` did not
  conflict. Now:
  - the form of (A), `s − t·ℓ ≥ 0`, reads the virtual bound as an explicit
    bound (`SlackRows::run`) and forces `ℓ = 0`, at the first queue level;
  - cutting-planes analysis takes `ℓ` as a seed from the allowance, not from
    its reduced cost (`CutContext::virtually_false`);
  - LP analysis can explain `ℓ = 0` through (A) and row `i`'s `≤` side at its
    virtual bound. That direction moves multiplier from row `i` to (A) within
    the step, which is the move pricing makes ahead of it. For a coefficient
    `c` of `ℓ` in the conflicting row its cap is `t·p_i/c`, against `t·λ/c`,
    `λ ≤ p_i`, when the literal is priced.

  What pricing costs: the slack's cost is held by two multipliers, and every
  reader of its virtual bound has to add them. That is `conflict::Splits` and
  `assert_shares_lose_no_gain`; repricing on a θ change, after a step and for
  a literal fixed to 1; the literal's term in `RootCache::allowance_of`; the
  give-back when a literal is retired and at each solve; and the exceptions
  for `rc0(ℓ) > 0` and for a blocked (A). Defects found in this layer: the
  soak's three `k = 0` panics, the `--verify-dual` failure, the column the
  root cache queued twice, and two of the four of the linearization sweep.
  Possibly also the cause of the defect of "Endless learning in `--cut-mode
  always` on table models" (the two sweep models), not traced: shares put
  values of up to 30 significant bits on (A), a rounding failure blocks the
  row that introduced the column (`block_rounding_introducers`), and a
  blocked form does not run. The defect itself is fixed (2026-11-19) whatever
  blocks (A).

  Caveat: literal forms are added only for rows `groups.releasable` accepts,
  and only when `linearization` fits its numbers; a literal without them
  has no form to force it.

  Test: no repricing at all, not only `price` returning `None`. `reprice`
  gives back the multiplier of every literal's (A) before it prices, and
  under the ablation that multiplier is what LP-analysis directions put on
  (A): the move of the third point above, which repricing would undo on
  each θ change, after a step and at each solve. With `reprice` doing
  nothing, `priced_reachable` is false, the allowance is the row's own and
  `Splits` holds nothing, so the rest of the layer is off with it. The
  ablation is an option, so that one binary runs both.

  **Result (2026-11-19, `--no-slack-literal-pricing`; `NOTEBOOK.md`,
  "Pricing the slack literals: ablation").** Bounds do not move (77 up, 65
  down, z = 1.01) and ticks fall 3 %, but virtual unresolved entries rise
  from 4 to 69 and the columns added double. The proof sweep finds 9 failures
  that pricing does not have, all dyadic: 7 budgets spent and 2 `k = 0`
  panics, each on a row with literals on its own slack. Not explained: the
  guess is a literal propagated false by its form, whose reason reads the
  row's virtual bound, staying on the trail after a step took that row's
  multiplier to 0 (with pricing the literal is fixed by its reduced cost
  instead). Before the layer can go, the panics need a cause; the replays
  are in `experiments/2026-11-19-pricing-ablation/`. *Since:* the panics
  were not pricing but a rounded resolution's leftover (2ff37de1); the budget
  failures were chains of literals on literals' rows, handled by the rules
  below; and the layer is gone (fab1aa2a: grid 5 up, 0 down against the
  ablation, 72 up, 70 down against priced, ticks ×0.963; sweep and soak
  clean except #47734, next point).

  **The cascade (2026-11-19).** Without pricing, analysis puts literals on
  the slacks of other literals' rows (A): on `s120-5153`, 684 of 1066
  literals, against 40 of 77 priced. Such a literal is not a threshold on a
  model row's slack. With `ℓ1 = [s_e ≥ t]` and `s_A1 = s_e − t·ℓ1`:
  - for `k ≥ t`, `[s_A1 ≥ k] ⇔ [s_e ≥ t+k]`, a literal on `s_e` shifted by
    `t` (405 of the 684);
  - for `k < t`, `[s_A1 ≥ k]` is `k ≤ s_e ≤ t−1 or s_e ≥ t+k`, two
    intervals (279 of the 684): `[s_e ≥ k] − ℓ1 + [s_e ≥ t+k]`.

  Agreed (the user's): no literal on the slack of a row (A) or (B). For
  `k ≥ t`, map the term to `ℓ' = [s_e ≥ t+k]`, linked to `s_A1` by
  `s_A1 ≤ (k−1) + (U−t−k+1)·ℓ'` and `s_A1 ≥ k·ℓ'`. These are valid at every
  0/1 point but are not a nonnegative combination of the defining rows (`ℓ1`
  is open where 85 % of these terms are read). They are derived by `pbc`:
  assume the negation, add `ℓ'`'s row (B), divide by `t` to get `ℓ1 = 0`,
  contradict through the ordering row and `ℓ1`'s row (B). VeriPB deletes a
  subproof's lines when it ends. Each link row is derived once, when the
  mapping is made, kept as a learned row (a certificate cites rows), and
  removed with `ℓ1`'s and `ℓ'`'s definitions when `e` is edited or
  decomposed. For `k < t`, keep the term for now, and count the unresolved
  entries that leaves.

  **Done instead (2026-11-20):** no literal on the slack of a row (A) or (B)
  (312207f0), then the user's depth cap 1 with blocks on a chain that wants
  depth 2 (16775982), the rise test reading a quarter of the level's average
  gain (7e3a9fd9). Unresolved entries on the 923 instances: 9858 at
  fab1aa2a (89 priced before the rules). `--persistent-chain-blocks`
  (*Experimental*) cuts them to 2143 with bounds 25 up, 37 down; it also
  ends the one remaining sweep failure, #47734, but by trajectory: #47734 is
  a θ ramp ("Long runs of steps of about θ at one θ"), not a cycle of
  blocks. The link rows of the shifted literal are not built.

  **Wanted: a plain cutting-planes derivation of the link rows.** A brute
  search (one combination of the defining rows and bound axioms, multipliers
  ≤ 3, one division) finds one for `(U, t, k) = (5, 2, 3)`, `(B1 + B')/2`,
  and none for `(5, 2, 2)`, `(7, 3, 3)`, `(9, 3, 4)`. A general derivation
  with a fixed number of `pol` steps would replace the `pbc` and its
  subproof.
- **2. Expansion and reduction are one operation.** `expand_slack_terms` is
  `reduce_slack_terms` with `Q` the slack's definition, which has
  coefficient 1 on `s` and implies exactly the bound its row's literals imply
  (the plan's "Row `i` as the reason"). A term at a bound a literal states
  (`asserting_literal`) is the reduction with `Q` the literal's form. The
  three are separate code only because a bound implied by its row's literals
  is not a trail entry: stage F1 is not done. Do F1 before F2 is accepted,
  and a term has two sources: a virtual bound (the literal) and a trail entry
  (its reason). This also removes:
  - the reading of bounds in the past (`slack_range_before`, `substitute_at`,
    `mark_slack_rows`);
  - the check in `resolve_entry` for a bound tighter than its entry.

  **Done (2026-11-21, uncommitted at writing):** F1 lazily (a form records
  the implied bound it read on the trail, reason its own row) and one
  cancellation through the bound's source. The reading in the past, the
  literal's bound and the expansion are gone (`cuts.rs` −375 +133); the
  tighter-bound check in `resolve_entry` stays. Against fab1aa2a: bounds 77
  up, 69 down (z = 0.66), ticks ×1.013, unresolved 9858 → 11244, sweep clean
  but for #47734 and a new budget spent (seed 108 #11166, converges with
  10^9), soak clean (NOTEBOOK.md, "One source per slack bound"). Not done:
  row `i` pushing eagerly and forms waking on bound events, the watch saving
  of F1.
- **3. One preparation after the first.** `prepare_reason` prepares a reason
  up to four times (`SlackTerms::Kept`, `Literals`, `Expanded`, `Reduced`),
  with an undo between. With one source per term, it becomes the reason as
  read, then one pass that removes each term the division would weaken
  through that term's source. The order of the four was not measured. It was
  there to keep `--slack-literals` off unchanged, which the test on
  `ctx.literals` already does. Not bit-identical with literals: `Kept`
  wins today whenever the divided reason still implies the pivot, weakened
  or not, and one pass over every term the division weakens changes those
  learned rows too.
- **The criterion behind the cases.** Each case was accepted because
  unresolved entries fell (5340, 1265, 1918, 69 on the 923 instances). Bounds
  did not move in any of those comparisons (sign test z from −1.25 to 1.19),
  and literals cost 16–19 % more ticks than learning without them with no
  gain in bound (`NOTEBOOK.md`, "Integer learning against main"). An
  unresolved entry is not unsound: the learned row stays valid and violated,
  with one propagated literal kept. **Decided (the user's, 2026-11-21): zero
  unresolved entries is not required.** Blocking the rows of a chain
  handles what an unresolved entry leaves behind, so step 3 is judged on
  code removed with bounds unchanged; the count is reported, not a target.
  Since 16f37e53 the count is split by cause (`cut_unresolved_causes`), and
  on the corpus every entry left is past the depth cap on literal chains or
  the 4096-literal cap of the reduction; F2 is accepted (NOTEBOOK.md, "Why
  reason entries stay unresolved"). Next in the plan: stage G.
- **Not affected:** the learning stalls. On the corpus they come with no
  unresolved entry, and `main` has them too. The two sweep models were the
  exception, and are fixed.
- **Suggested order:**
  1. ~~The pricing ablation above.~~ Done.
  2. ~~Delete pricing.~~ Done, fab1aa2a.
  3. ~~F1, then one cancellation through the bound's source for the
     expansion, the literal's bound and the reduction.~~ Done (lazy F1).
  4. ~~`prepare_reason` as the reason as read, then one pass.~~ Done
     (2026-11-21) as the reason as read and, only if it loses the pivot, one
     pass for virtual and trail-bounded terms together. One pass over every
     weakened term without the attempt as read (variant A) was measured and
     not kept: it trades slack terms of learned rows for literals, gaining
     where many literals are new (59 up, 29 down, ticks ×1.88) and losing
     where none are (10 up, 29 down), since the rows' forms stop pushing
     slack bounds (NOTEBOOK.md, "The reason as read, then one pass").

  The steps are done. They removed less than hoped: the three operations
  are one, but the attempt with the terms as read stays.

  Compare each step against the commit before it on the 923 instances, the
  proof sweep and the debug soak, counting unresolved entries and rows
  learned.

### Early stop on the distance to the next integer
- **Status:** idea.
- **What:** with an integer objective, stop when `⌈δ_∅⌉ − δ_∅ ≫ θ`.
- **Gate:** only safe if steps much larger than θ are rare. Measure the step
  size per pass relative to θ on the corpora before building it. First data
  (37 instances, "Long runs of steps of about θ at one θ"): gain/θ p90
  roughly 2; the tail beyond it (the largest step per level) is not yet
  measured.

### WCSP `top` as an upper bound
- **Status:** deferred.
- **What:** `--wcsp-ub` exists, but no sweep uses it.
- **Revisit:** once the learning questions are settled.

## Defaults and experiments

### Restarts that gain almost nothing
- **Status:** seen, not fixed (2026-11-11). To rethink together with the
  tolerance stop ("One small step ends the solve", above), under the same
  constraint: no 10× run time for a 0.1% bound. On CP/VRP `P-n51-k10` the default
  makes 8 restarts over 280 θ levels and takes 114 s for a bound of 387.8143;
  with one abandoned restart (`--no-theta-buckets`) it takes 71 s for
  387.8142. `A-n33-k6` is the same at a smaller scale, and WPMS/MIPLib
  `cracpb1` runs 14 to 24 restarts.
- **What:** a restarted run is abandoned only when it spends its tick
  allowance without raising the bound at all (`RunControl::abandon_after`,
  `src/vac/runs.rs`). Any gain, however small, renews it, and lowering θ by a
  patch made each run cheap enough to finish inside the allowance.
- **Evidence:** `NOTEBOOK.md`, "Bitsets and θ buckets on the corpora".
- **Next:** make the rule compare what a restart gained with what it cost,
  e.g. stop when the last run raised the bound by less than some share of
  what the first one did per tick, or by less than the tolerance scaled by
  the bound. Measure on evalgm and the LP corpora: restarts are where the
  bound improvements on PB and MaxSAT come from.
- **The opposite effect** (2026-11-12): a second `solve()` from the endpoint,
  with the same inference, gains where the solve's own restarts had stopped.
  On 245 PB25/MaxSAT 2024 instances (`NOTEBOOK.md`, "Watched clauses",
  continuation), the default gains ≥ 1% on 4 without cuts and 26 under
  `--cut-mode always` (≥ 10%: 3 and 12): Charlotte-mini-24-2 11047 → 15157,
  dobutsu-shogi 512 → 634, autocorr_bern60-45 −4.03 M → −3.73 M, PB06-10:10
  −1.65 → −0.88 (cuts). The first solves ended by the restart rule: θ floor
  with the last restart gaining no more than the tolerance (autocorr,
  Charlotte), an abandoned restart (dobutsu, the 30% allowance), or the 5×
  cap. A fresh solve differs from an in-solve restart in its budgets (new
  allowance and cap) and in the state it rebuilds (F∅IC, reduced-cost fixing,
  the bound-consistency closure, the root cache, the queue order); which of
  these gives the gain is not known. Find it before retuning the rule: if it
  is the rebuilt state, a restart should rebuild it too.

### θ divisor 8 instead of 2
- **Status:** undecided.
- **MSE18 result:** d8 runs ×0.93 wall time, and bounds move both ways
  (192 up / 152 down, a different fixpoint).
- MaxSAT alone cannot decide; restarts stay on, given the PB/WCSP evidence.
- **Next:** the same comparison on PB25 and evalgm.
- **Evidence:** `NOTEBOOK.md`, "The θ divisor and restarts on MaxSAT
  Evaluation 2018"; `PERF_FINDINGS.md` §3.

### Feature ablation study (before the paper)
- **Status:** not started; waits for the solver to settle.
- **Plan:** each feature off in turn, on PB25, MaxSAT 2024 / MSE18, evalgm
  and the RoundingSat dumps. The flags are the options labelled *Ablation*
  in `src/vac/options.rs`, plus `--pure-lp`, the cut modes and the θ divisor.
- Bounds may run in parallel; times run one per node type with a warm-up
  (`vac-grid.sh` does that now).

### Baseline comparisons (rerun when the solver settles)
- **Status:** first comparisons done 2026-10-14/15.
  - Dlask & Werner on MSE18.
  - Schwing et al. dcBP on an evalgm sample. Local only, Gurobi, on a quiet
    machine.
- **Evidence:** `NOTEBOOK.md`, "Against Dlask & Werner" and "Against Schwing
  et al.'s ε-descent"; `experiments/2026-10-baselines/`.

## Engineering

### The API fuzzer's tables are narrow

`tools/api-fuzz` generates tables of arity 1 or 2 over binary domains, often
over fresh value indicators, in programs a planted witness keeps feasible. A
five-minute `release-debug` run with `VACLP_CHECK_EVERY_RUN=1` (2026-11-17,
10599 runs) never reached the false alarms of the table closure check that
`random_debug.py --tables` found in 5% of instances (NOTEBOOK.md, "False
alarms of the table closure check"). Why is not established.
Widening the generator (domains of 3, arity 3, tables sharing value
indicators, inequalities over them) would let the fuzzer replay and minimize
such failures, and check their proofs.

### Endless learning in `--cut-mode always` on table models
On three of about 3900 `random_debug.py --tables` instances (seeds 3 and 4),
`--cut-mode always` learns rows without end while the bound stays where it
is: 730 learned rows at 10^7 ticks, 2730 at 10^8, the same bound; one ran
10^9 ticks through 9 theta levels. Without cuts they finish in 1.4·10^4–1.2·10^5
ticks. It is the shape the restart mode had (NOTEBOOK.md, "Restart mode
learned rows without end", where the rows learned were the previous one plus
a fixed row), but inside one run, where `RESTART_STALL_ROUNDS` does not
reach. The instances and failing flags are in
`experiments/2026-11-17-endless-learning/`.

Looked at 2026-11-17 (`--debug`). All three follow the same progression as the
restart mode: each round learns the previous row plus a fixed row; on
`always-4-519` the k-th row is `−k x6 − x8 + x20 + x23 ≥ 0`. In each round
the conflict is a row's `≤` side under its allowance (an `Overshoot`, a
virtual bound), the newest learned row is a reason, and a reason "divided
does not propagate" twice and is left unresolved. 98–99% of the rows are
`ROUNDED | HYPOTHESIS` (`learned_kinds[3]`): their derivation keeps a slack
under a virtual bound, and once it is substituted out the trail does not
violate them.

The `--slack-literals` stage of the `integer-variables` worktree (uncommitted,
built from it on 2026-11-17) ends the loop on two of them, with higher
bounds: `always-4-755` 19.98 → 24.35 in 1.5·10^6 ticks, `always-3-933`
22.21 → 22.91 in 3.4·10^6. On `always-4-519` (only with
`--perturb-each-level 400 --step-rule interior`) it changes nothing, and
cannot: the slack bound there has a reason, so it is the reduction
of stage F2 (`NOTEBOOK.md`, "The slack-variables plan, closed"), not V1. C18 is `2x1_0 − 3x2_1 + x2_2 − x3_0 − 2x3_1 ≥ 1`, slack range U = 2, and
a learned row has pushed its slack to `s ≥ 1` (`ŝ = U − s ≤ 1`), under which
C18 forces both `x1_0 = 1` and `x3_1 = 0`. Preparing either pivot
(coefficient 2) leaves `2x1_0 + 2~x2_1 + 2~x3_1 + ŝ ≥ 6`, which still forces
it; dividing loses that either way: weakening `ŝ` gives
`x1_0 + ~x2_1 + ~x3_1 ≥ 2`, rounding it up gives
`x1_0 + ~x2_1 + ~x3_1 + ŝ ≥ 3`, and with the other pivot open neither forces
anything. Both entries are left unresolved by design, and the conflict on C18
learns the next row of the progression. F2 would cancel `ŝ` with the divided
reason of `s ≥ 1` (here a learned row, so the recursion is needed) and leave
only literals, which divide without loss.

Guarded 2026-11-18 (`integer-variables`): a run that learns
`LEARN_STALL_ROWS` = 200 rows by integer analysis without raising the bound
learns none until it rises (`learning_stalls` in the statistics). The
sweep `slack_literals_across_solves` had found the same progression on 7 of
10^5 small models with `--slack-literals` (one solve, 10 columns:
#46482 of seed 1, which stayed at 2.4359 for 10^8 ticks). In 2·10^5 of these
models, with and without the flag, one run gained after 95 rows learned
without a gain and none after more. With the guard all three table instances
and the 7 models end, and their proofs check (`always-4-519` at 1.9375 after
206 rows, `always-4-755` at 26.45, `always-3-933` at 22.77; #46482 at
2.7646); on the 10^5 models of seed 1 it engages on exactly those 7 and
changes no other bound. Since 2026-11-21 debug builds assert that no run
with `--slack-literals` reaches the guard; the release guard stays, because
without literals `always-4-755` still reaches it and `main` has the same loop
(`NOTEBOOK.md`, "The learning-stall guard as an assertion").

With the reduction of F2 the solves of the sweep stopped by the guard fall from
89 to 7 of 4·10^6 models, but F2 is not the general cause. Diagnosis of
2026-11-18, at c615c1d0 (instrumentation, replays and scripts:
`experiments/2026-11-18-learning-stalls/`).

`main` has the loop too and has no guard. At 90b519bd the three table instances
keep their bound from 10^7 to 10^9 ticks while learning 742 → 8479, 730 → 9098 and
1536 → 16730 rows. On the branch with `--slack-literals` all three now finish
without reaching the guard, with no entry unresolved (5·10^5 to 2·10^6 ticks);
without literals they still reach it.

What a run does in its 200 rows without a gain:

| where | conflict rows | learned rows | unresolved per row |
|---|---|---|---|
| 2 sweep models (found in 9·10^5, seed 102 #51490, seed 103 #95160) | 1 | previous row + one fixed row | 2–3, all virtual |
| 3 table instances, no literals | 1 | the same (`always-4-755`: 2 distinct steps) | 2; virtual on two, not on `always-4-519` |
| `ParametricRBACMaintenance`, 3 windows | 1 | the same, one fixed step | 0 |
| `PB24-KE_610_007`, 3 windows | 1 | 4 distinct steps in two, 199 in the third | 0 |
| `PB11-opm2-z9-s14`, 2 windows | 1 | 17–18 distinct steps | 0 |
| `PB24-opm2-z7-s2`, 6 windows | 1 | 52 distinct steps in one, 199 in five | 0 |
| `judgment-aggregation-...-00049-00000405`, 1 window | 64 | all different, 72 new literals: not a loop | 0 |

So on the corpus the stalls come with no unresolved entry at all. In 14 of its 15
windows one conflict row is analysed again and again, each time giving a row that
is new (`is_known` does not catch it) and does not raise the bound. Why the
analysis produces these rows, and why the direction from them gains nothing, is
**not explained**.

**A defect, in the two sweep models.** The literal `ℓ = [s ≥ 2]` is true on the
trail while a row goes on reading `s ≤ 1`, its virtual bound. Form (A),
`s − 2ℓ ≥ 0`, would report that as a conflict, but its row is blocked, and
`SlackRows::run` returns at once for a blocked row. `substitute_literals` then
finds the literal true where it needs it false (`slack_literal` gives `None`), so
the entry stays unresolved. The block is, by elimination, from
`block_rounding_introducers`, after an EPT step abandoned for rounding: the
other two sites that block a row in these models did not fire, and this one was
not traced directly. Blocks clear when θ falls, and θ does not fall while each
conflict yields a learned row, so the state persists until the guard stops
learning.

**Fixed 2026-11-19** (option 1 below; `NOTEBOOK.md`, "A blocked row (A) takes
its slack's virtual bound away"). A row whose `≤`-side allowance is below the
threshold of a literal on its slack whose (A) is blocked has no virtual `≤`
side, and reads only its slack's explicit upper bound. Both models finish
without the guard; on the corpus the guard engages on 3 instances instead of
5 (the three PB instances, unchanged), and in the proof sweep on 1 solve
instead of 7.

**Without the guard** (`--slack-literals --cut-mode always`, 3·10^10 ticks):

| instance | bound, guard | bound, no guard | rows without a gain at the end, no guard |
|---|---:|---:|---:|
| `PB11-opm2-z9-s14` | −66242.8 | −68700.5 | 515 (budget) |
| `PB24-KE_610_007` | −26891.6 | −26929.9 | 459 (budget) |
| `PB24-opm2-z7-s2` | −21362.2 | −21585.6 | 557 (budget); windows of 441, 262, 201 ended in a gain |
| `ParametricRBACMaintenance` | 22986.5 | 22974.8 | 835 (budget) |
| `judgment-aggregation` | 497.768 | 497.750 | finishes; a window of 497 ended in a gain |

The guard gives the better bound on all five, without queue seeds. Long windows
can end in a gain, so these runs are not shown to be endless, only unfinished at
the budget, and an assertion on the present count would fire on legitimate runs.

**Cause found 2026-11-21** for the PB instances (`NOTEBOOK.md`, "Allowances
through literals after a satisfied learned row"): the learned rows are
violated only through slacks held at their allowance, a virtual bound without
a reason, so the trail satisfies each one and the same conflict comes back.
Stating those allowances through literals while no step has been taken since
the last satisfied learned row brings the corpus from 19 stalls on 6
instances to 3 on 2 (`PB24-KE_410_001`, 1; `judgment-aggregation-...-00049`,
2), and the proof sweep's from 6 to 3. Those two were a trail bound on a
slack (pushed by a slack form) where the change stated only allowances, and
a blocked literal row that still read its allowance; stating trail bounds
through literals too ends both, and the corpus has no stall left. The five
models of the proof sweep that still reached the guard (dyadic seeds 103
#99341, 118 #10325, 119 #16601; rational seeds 107 #90404, 110 #31593) had
kemeny's shape: a blocked literal row at depth 2 reading its allowance `s ≤ 0`
while the trail had `s ≥ 1`. With a blocked row given no allowance, the
sweep has none (301429 proofs, none rejected), and nothing on the corpus or in
the sweep reaches the guard.

**With literals, an assertion (2026-11-21).** Debug builds assert that no run
with `--slack-literals` reaches the guard. The soak found one that did, under
`--perturb-on-stall`, and it was the count: a perturbation lowers the bound,
and the rows learned while climbing back counted against the best bound
before it. A perturbation that moves the dual solution now starts the count
again (`NOTEBOOK.md`, "The learning-stall guard as an assertion"). **Without
literals the guard stays** in all builds: `always-4-755` still reaches it, and
`main` has the loop with no guard. What is left of this thread is that case,
and the options below apply to it only.

**Decision open (the user's): is a permanent rule acceptable in place of removing
the guard or making it an assertion?** The options:

1. *Fix the defect above.* Done 2026-11-19, as a variant of (a): with (A)
   blocked, the row loses its virtual `≤` read, not its whole `≤` side. A
   read raised to the threshold `t` would have no reason unless `t` is the
   slack's domain maximum or `[s ≥ t+1]` is false; the explicit bound always
   has one. Blocking row `i` whole, the first proposal, works too but loses its
   `≥` side and its place in directions.
2. *Replace the global count by a rule on the pattern* (recommended, untested):
   stop learning from a conflict row that recurs at the same θ without a gain, so
   the level can end and θ fall. It is per conflict row, reset on a gain and on a
   change of θ. It is not an assertion, because these repeats are behaviour of the
   analysis that `main` shares. The limit needs measuring, since windows up to 497
   rows ended in a gain; `judgment-aggregation` should not trigger it. The table
   instances without literals would stop through this rule too.
3. *Explain the rows, aiming at an assertion.* Take `ParametricRBACMaintenance`
   (one fixed step, nothing unresolved) and find which entries give the step, why
   the row does not reduce to the step alone, and why its direction gains nothing.
   Only this route can show that the state is unreachable. It may also end in a
   fix to the analysis that makes options 2 and 4 unnecessary.
4. *Keep the count as it is*, documented as a permanent limit. Cheapest; it already
   beats no guard on these five, but it stops all learning for the run until the
   bound rises, including on the non-loop `judgment-aggregation`.

Suggested order: 3 for a bounded time, then 2 if the rows are not explained.
`ParametricRBACMaintenance` no longer reaches the guard since the fix (its bound
went 22986.5 → 22953.9), so take `PB24-KE_610_007` (4 distinct steps in two
windows). Evaluate a change on the 923-instance comparison
(`experiments/2026-11-18-slack-reduction/`, against the commit before it), the
proof sweep (`experiments/2026-11-18-literals-across-solves/`), the three table
instances with and without literals, and these five instances.

Also open from the same work: the entries F2 left unresolved on the corpus (69
at c615c1d0, 10 under a virtual bound; 89 after the fix, 4 virtual, 46 of them
on one `correlation-clustering` instance) have since been classified, all past a
limit, and F2 accepted (`NOTEBOOK.md`, "Why reason entries stay unresolved").
The two sweep runs that
spent their budget in a later solve (dyadic seed 110 #75285, rational seed 119
#41767) do not fail in the sweep after the fix; not checked why. On `always-4-755`
literals end at 21.69 against 26.61 without them, before and after the fix
(`always-3-933`: 22.9996 against 22.999999), not explained.

### Memory on very large MaxSAT instances
- **Status:** open.
- **What:** 9 MSE18 instances with ≥ 17 M clauses run out of memory at
  24 GB. D&W solves them in about 70 s.
- **Cause:** the solver's own matrix copies (working, folded, CSC). The
  parser part is fixed.

### F∅IC does not end after a change, with literals
- **Status:** seen 2026-11-18 on `integer-variables`, put off; not caused by
  the literal registry kept across solves (the commit before it loops too).
- **What:** in `slack_literals_across_solves` (`--cut-mode always
  --slack-literals`), 1 in about 10^5 models loops in the first F∅IC of a
  solve after a row is added or changed, so the root closure never runs.
  Seed 104 #4432: the model with its learned rows has an infeasible LP, and
  F∅IC climbs at a near-constant rate (9.88 to 22.24 in 72305 passes,
  10^9 ticks), the ascent of "Pure-LP mode does not terminate on an
  infeasible LP" below. Seed 103 #29150: the LP is feasible (optimum 15.54)
  and the integer problem is not; each pass gains just above the tolerance,
  and the solve ends infeasible after 15204 passes, 4·10^8 ticks. Without
  literals both are refuted in 3·10^4 ticks, and a fresh solve of the same
  rows and columns in under 6·10^5: the loop needs the warm-started dual.
  Under `--step-rule interior` (which F∅IC's row knapsack follows) #29150
  takes another path and ends at once, but #4432 still climbs: 1710
  passes from 9.94 to 36.002, stopped by the objective's range (36) at
  9.4·10^7 ticks. The sweep under that rule (`VACLP_FUZZ_STEP_RULE=interior`,
  seeds 1, 103, 104, 105, 4·10^5 models) has no failure, and the learning
  guard engages in 18 solves. The ascent itself is VAC's on an infeasible LP
  and cannot be avoided; what can change is how soon the solve is refuted
  (the root closure, the objective's range).
- **What would move it:** compare the warm and the fresh F∅IC passes on
  #4432. Candidate fixes: the root closure once before the first F∅IC of a
  solve, or ending F∅IC on a run of small gains; either needs the default
  bounds and ticks checked.
- **Evidence:** the models are in `experiments/2026-11-18-literals-across-solves/`
  (README). A third (2026-11-21, seed 108 #11166,
  `experiments/2026-11-21-slack-sources/`): feasible, F∅IC takes 9.25·10^8
  ticks over 336 rows with decaying gains, 13.96 → 14.10, then the VAC loop
  converges in under 10^7.

### Pure-LP mode does not terminate on an infeasible LP
- **Status:** known, unfixed.
- **Evidence:** `NOTEBOOK.md`, section of the same name.

### Table directions take smaller steps (scen07)
- **Status:** root cause not isolated.
- **What:** on CELAR scen07, the step is about `1.25θ / max|c_j|` in both
  modes. Table directions have a max coefficient on free tuple indicators
  about 3× larger.
- **Evidence:** `NOTEBOOK.md`, "Table propagation for WCSP cost functions".



### A learned row can restate a model row
- **Status:** seen, not looked into (2026-11-18).
- **What:** integer analysis can learn a row with the same terms and
  right-hand side as a model row (`slack_literals_across_solves`, seed 1
  #42682, one solve). Nothing checks for it, so the solve carries a second
  copy with its own slack, and `--slack-literals` can put literals on both.
  Not a soundness question: it costs a row, and the analysis learned nothing
  stronger than its input there.
- **What would move it:** count how often it happens on a corpus run with
  cuts, before deciding whether a check for duplicates when learning is worth it.

### One event path for propagation
- **Status:** step 1 is done (31b1b8d7, 2026-11-18, bit-identical); steps 2 to 4
  are open. `NOTEBOOK.md`, "One path for domain changes".
- **Why:** the queue itself is conventional (priority levels, deduplication,
  idempotent runs). What feeds it is not. A CP or SAT engine has one rule: every
  change is a trail entry, and an empty queue with the cursor at the end of the
  trail is a fixpoint. Here, what must run is worked out in several places, and
  the scheduling bugs found so far are missed or misordered wake-ups in those
  places, not faults in `queue.rs` (e15079f9, 463911cc, ea15f984, 485412a6,
  72315244). Some of it cannot go: between passes, seeds come and go, and reduced
  costs and `≤` allowances move both ways.
- **Step 2, typed events (with the rest of stage F1; "Slack variables: what is
  left"):** add
  literal false, literal true, lower bound moved and upper bound moved to
  `DomainUpdate` (`src/assign.rs`), and let rows and families subscribe to them.
  Slack bounds then reach other families, which today see only literals
  (`notify_others`, `src/propagator.rs`). Keep rows statically dispatched, with
  no virtual call in the column walk. A bound watch that keeps the value the bound must pass
  before the row can propagate (computed from the row's other terms at its last
  run, so a move that stops short skips the row in O(1)) is safe only
  while a change to any other term also runs the row, so extend the debug closure
  check to bound events first.
- **Step 3, one change set per pass (after `integer-variables` is merged):**
  compute once what changed in the base (seeds, `≤` allowances, rows touched by
  reduced costs, rows added or released, retracted literals) and pass it to one
  hook, replacing most of `begin_pass`, `begin_kept_pass`, `begin_le_pass`,
  `patch_base`, `relist_base`, `retracted`, `wake_retracted`, `recheck_row` and
  `root_closure_changed`. Keep today's order: families, `≤` sides, the scan,
  retracted rows, the conflict row. This touches every family, `root_cache.rs`
  and the main loop. Any slip in the order moves fixpoints, so it needs corpus
  runs, re-pinned manifests and VeriPB. Do it only if the hooks keep growing or
  the integer work needs it.
- **Step 4, retraction with slack bounds:** retraction is refused while a slack
  bound is on the trail (`has_slack_bounds`, `src/vac/root_cache.rs`), so cut
  runs that push bounds fall back to the replay. Retraction gave 0.74× time per
  iteration on PB25 and MaxSAT 2024 in the default configuration; its value here
  is unmeasured. Decide after step 3.
- **Later, optional:** make the replay a queue policy instead of running
  propagators ahead of the queue, and move the learned-row policy out of
  `PropQueue`. Knapsack offers can stay a side queue while knapsack is off by
  default.
- **Not worth doing:** rewriting `queue.rs`; SAT-style propagation driven from
  the trail. The single column walk cost 16% more cycles on autocorr, and
  deferring only the enqueue walk could save at most 2.5% (`NOTEBOOK.md`).
- **Expect:** a correctness and maintenance gain, neutral speed. Only step 4 might
  gain speed.
- **Checks:** compare the JSON output against the previous binary across cut
  modes, tables and clauses; `random_debug.py` with and without `--tables` runs
  the closure check (it does not cover the knapsack step's reduced-cost fixings).
