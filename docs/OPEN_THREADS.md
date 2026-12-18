# Open threads

Lines of work that were started, measured or decided on, and left open. Each
entry says where it stands, where the evidence is, and what would move it.
When one closes, delete it here and record the outcome in `NOTEBOOK.md` (an entry
in `notebook/YYYY-MM.md` and its index line). An entry holds where the thread
stands, where the evidence is and what would move it, in about ten lines; the
dated history of the measurements belongs in the notebook.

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
- **Status:** the default since 2026-11-14 (`--no-watched-clauses` turns it
  off). Bounds move both ways; the moves are other fixpoints (the closure check
  passes at every quiet fixpoint where watched ends lower). On the committed
  code, summed time over converged pairs 0.26× on MaxSAT 2024 and 0.57× on
  PB25. The watched clauses are 40–60% of cycles on the long runs,
  `WatchedClauses::replay` alone 7–23%. `NOTEBOOK.md`, "Watched clauses" and
  the entries after it; the thread's dated record in "Open-thread records moved
  out (2026-11-22)".
- **Next:** `--knapsack` with watched clauses drops the knapsack level on owned
  clauses without saying so.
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
  (NOTEBOOK.md, "The long F∅IC runs with slack literals are gone", 2026-12-01).
- **Evidence:** `NOTEBOOK.md`, "Near and watched clauses as the default";
  `experiments/2026-11-14-mse18-watched/interior-gain.py`.
- **Next:** split the rule (`--step-rule interior-directions` /
  `interior-rows`) on spot5, auc, kbtree and af under cuts. On IS17 the
  row part loses the bound and the direction part only costs ticks; if the
  direction part carries the cut-mode gains, interior directions with cuts
  is a candidate default for cut mode. Otherwise find what the midpoint
  gives the learned rows (fewer reduced costs at exactly zero, hence other
  conflicts?) and whether a cheaper perturbation gives the same.
- **Then: the analytic centre** (not started). Instead of the midpoint of a
  flat optimum, maximise `Σ_i log y_i(k) + Σ_{j ∈ support} log |rc_j(k)|` over
  the step interval: it keeps as many multipliers and reduced costs as
  possible away from zero, which is what the interior rule is for. No reduced
  cost changes sign inside the interval, so the maximiser is unique; a few
  Newton or bisection iterations over the support; any dyadic strictly inside
  gives the same bound. Worth doing only for the half of the split that
  carries the gains, as `--step-rule analytic-centre`, on the same corpora
  plus MSE18 cluster expansion (watch F∅IC pass counts: interior made it
  creep there). Unweighted first; the block version (the centre of a block's
  whole optimal face) is an interior-point method and out of scope.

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
- **Done 2026-11-25:** the search is cheaper: one column searched per row,
  ranked by its rows longer than the queried row, with one probe against the
  best so far; 0.83 / 0.85 of base's final runtime on PB25 / MSE24
  (`NOTEBOOK.md`, "Nested-row detection: memory, and a cheaper search").
- **Next:** on protein_ins (2.6 M binary rows, columns of ~1000) the search
  is still the cost, and the index is about as much again. Left to try: find
  identical supports by hashing instead of column searches, and an
  incremental detection (rows read through new fixings only).

### Clause minimization in conflict analysis
- **Status:** built (`--cut-minimize step|final`, experimental, on main;
  since 2026-11-07); replaces `--cut-implications`. Corpus sweep: `step` 187 up /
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
- **Since (2026-11-28):** priced per entry (`cut_minimize_reasons`,
  `cut_minimize_rows`) and run against `none` on both corpora, plain and
  `--learn-lsq` (`NOTEBOOK.md`, "Minimization against none at the
  recalibrated ticks"): on completed runs bounds rise about three times as
  often as they fall; ≥ 2 s runs take 0.91–0.94× the time except plain PB
  (1.05); short runs cost 10–27 %; per iteration 1.18–1.26× under both
  learning schemes.
- **Re-measured (2026-11-28):** prices stand (both passes within 0.5–1.8×
  of each trace's average on PB/MaxSAT; the row pass fits per trace). The
  short-run cost (7–28 % under 0.2 s) is per iteration, not fixed. Of 10
  budget-limited losses, 2 are fewer iterations and 8 a lower trajectory at
  equal iterations (`--iteration-budget`). `NOTEBOOK.md`, "Minimization:
  prices, short runs and budget-limited losses, re-measured".
- **Cost (2026-11-28):** each call now reads only what the resolution step
  changed; the 2026-11-27 tail is gone where it was minimization (cycles at
  300 iterations: PB11 9.3×, BA_RDC4 7.7×, PB24-opm2 4.2×, fir09 1.8×
  faster), with identical removals. `NOTEBOOK.md`, "Minimization: each call
  reads only what the resolution step changed".
- **Open, cost:** CSGNaive's 11× ticks per iteration under `step` with
  `--learn-lsq` was the least-squares stall ladder after the restarts end
  (18 rungs, 1.4·10⁹ ticks each, no direction), not minimization; at equal
  iterations `step` costs 2.0×. The ladder has no effective bound (oracle
  budget 100× the solver). The step-vs-none corpus comparisons predate the
  incremental passes and are due again before the default decision.
- **Open, cost (least-squares ladder, 2026-11-28):** failed stall ladders
  are 37 % of all ticks on PB25 + MSE24 and 14 % on evalgm under
  `--learn-lsq`, and they end the run without raising the bound. Rules to
  evaluate on all corpora (bounds and time): skip rungs identical to the
  previous or changing under 10⁻⁴ of the problem; a cap on ladder length
  (evalgm never succeeds below rung 22 of 42). A skip conditioned on the
  least-squares objective stagnating is rejected: the rungs that
  eventually succeed are the slow descents. `NOTEBOOK.md`, "The
  least-squares stall ladder, rung by rung" and "the objective does not
  show which rungs will fail". Tried on all corpora (2026-11-29): skipping
  identical rungs rejected (it caps passes per LP and ends runs early),
  resume at 2θ₁ and budget 30 save 3–4 % of time; a skip after a call that
  met the stopping test is the untried variant ("Stall-ladder rules on all
  corpora").
- **Decision pending:** whether `step` becomes the default, with or without
  `--learn-lsq`. It costs the same per iteration under both.

### The Farkas oracle and the tick budgets
- **Status:** restarts are budgeted on the solver's ticks less the oracle's
  (fixed 2026-11-07), and HiGHS is priced per matrix entry (2.8× per
  instance, at worst 7× under). Whether the oracle earns a place is open: at
  about 10 minutes with budget 10, +93/−28 on MaxSAT 2024, +126/−10 on PB25,
  +100/−7 on the RoundingSat dumps, at 5× the wall time. `NOTEBOOK.md`, "The
  oracle at about 10 minutes, with HiGHS priced per entry", "Tuning the
  oracle: budget and minimum θ"; the thread's dated record in "Open-thread
  records moved out (2026-11-22)".
- **Open:**
  - HiGHS time per priced unit still varies with the dual state (ba-rdc4-fibo:
    6× per iteration under watched clauses, likely dual degeneracy, not checked).
  - The restart cap (5 × the first run) stops oracle runs that still gain
    (mitre −67 636 capped, 4 912 uncapped, LP optimum 7 652).
  - `--oracle-budget 100` lets the oracle take 99% of the budget before the
    first run ends (PB06-30:70).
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

### The least-squares direction: what is left
- **Status:** built and merged (2026-11-23) as `--oracle-backend
  least-squares` (ALGORITHM.md §6.6): the Farkas oracle's certificate as the
  residual of a box-constrained least-squares problem, solved by projected
  coordinate descent. Off by default; `--learn-lsq` (learning, with the
  oracle at stalls) is the recommended learning configuration. `NOTEBOOK.md`,
  "The Farkas oracle by least squares", "The least-squares direction at a
  stall (A3)", "The least-squares oracle with learning", "The bound against
  time, with learning and the least-squares oracle".
- **Open:**
  - *An exact QP for near-feasible systems* (parked). Coordinate descent gets
    the slope's sign wrong near feasibility: 42 of 371 stalls gain nothing in
    the baseline. Wolfe's min-norm-point algorithm would fix it (its linear
    oracle over the box is the margin test's pass), but of the 128 stalls with
    a gap of at least 0.1 it would help at most 3 (ns1769397, two correlation
    clustering); the rest are limited by speed.
    `experiments/2026-11-22-lsq-qp-variants/gaps.txt`.
  - *Warm start and ε.* Calls warm-start from the previous call's values
    (`--oracle-lsq-cold` is the ablation), at the level's θ; neither a
    per-site warm start (as dcBP keeps beliefs) nor a larger ε was measured.
  - *Sharing the restriction.* Each call builds the restricted system in
    O(nonzeros), as the HiGHS backend does; the two builders could be one.
  - *Tables as a native block.* The direction reaches tables through their
    indicator rows. Whether an exact simplex projection per table (as in dcBP)
    beats coordinate descent on the indicator columns, and how it fits the
    table propagator (§7.5, tuple indicators have no working-matrix column),
    is open.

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
    1710 passes of #4432 (NOTEBOOK.md, 2026-11-18 and 2026-12-01) were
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
  first targets. The trigger is one client of "Switching on the rate of
  gain" below.

### Switching on the rate of gain (a controller)
- **Status:** idea, 2026-11-23. Needed by the three threads around it.
- **What:** each loop (an F∅IC pass, a VAC iteration, a θ level, an oracle
  call) reports its gain and ticks to one policy object (beside `RunControl`),
  which ends the loop or hands over to another when its rate declines. Cases:
  F∅IC long after it stops paying (bound-log slow starts; "F∅IC does not end
  after a change"); runs of steps of about θ ("Long runs" above), where the
  oracle or a θ change may pay more; `--oracle-at-stall 20`, a hand-tuned
  special case.
- **Hard part:** what to compare a rate with. Rates have no scale across
  instances and the gap is unknown; an idle loop's rate goes stale; θ
  changes, learning and fixing pay later, not in the step that makes them.
- **Next:** first a rule needing no alternative's rate: end a loop when its
  recent gain per tick falls below a fraction of its own early rate. Clients
  in order: ending F∅IC, the oracle trigger, the θ runs. Decisions read ticks
  and bounds only, so runs stay deterministic. Judge by gap closed at equal
  wall time on PB25 + MSE24 and evalgm.

### F∅IC: a cheap start, not a solver
- **Status:** measured 2026-11-25 (NOTEBOOK.md, "F∅IC rounds and rows that
  cannot gain"). F∅IC gains in 0–1 rounds on the median instance, so capping
  its rounds (`--foic-rounds`) saves 1–5 % of the time to a share of the gap;
  skipping rows whose columns all have zero reduced cost
  (F∅IC's result unchanged; the default since 2026-11-25) saves 9–13 %. SRMP's
  order and choice among a row's optimal multipliers (option (b) of
  2026-11-23) are not worth building for the slow start: F∅IC is not where
  its time goes.
- **Next:** nothing on F∅IC itself. The long F∅IC runs that started this thread (35 passes on IS17, 9·10^8 ticks on
  #11166) are outliers; `--foic-rounds` or the rate-of-gain controller covers
  them. The sweep's runs with slack literals (#4432, #29150, #11166) ended
  with changes to the literals, and a fresh sweep has none (NOTEBOOK.md, "The
  long F∅IC runs with slack literals are gone", 2026-12-01).

### Nested-support rows: dynamic detection
- **Status:** the structural version is on by default (bc37d7dd).
- **Open:** PB06-30's pairs nest only after θ-level fixings, so they need
  detection during the run. Also open: near pairs gated by cost, and garbage
  collection of rows at θ-level ends.
- **Evidence:** `NOTEBOOK.md`, "Rows derived from nested supports";
  `BOUND_QUALITY.md` §7.

### Nested-row detection: when (a default for the paper's ablations)
- **Status:** root detection costs a median 22–27 % of the ticks on PB25 and
  MSE24. `--nested-defer` (experimental, off) holds it until the first run
  ends and reaches any share of the gap 2.5–3× sooner in every mode, with the
  final runtime at or below plain's; but where the rows force only in the
  first run it ends where no nested rows end (spot5 1405/1407.log under
  `--learn-lsq`, −10 %; pb06-30-30-4.5 under the HiGHS oracle, 3.17 → 1.50).
  `NOTEBOOK.md`, "Nested-row detection at the root: its cost, and deferring
  it". The cheaper search (2026-11-25) cuts detection's ticks to about 0.6
  of what they were; the share above was measured before it. Deferral may
  matter again under branch and bound, so the option stays.
- **Decide:** in the final ablation runs. Version 3 (an earned run only where
  the solve would end) has not had a cluster run; run it with them.
- **Also open:** `--learn-lsq` mostly stops on its 20-stall cap, the oracle's
  tick budget or the 100-pass limit of a least-squares call, not the tick
  budget; the last two stop the stall ladder before its low rungs, where a
  bound below the LP optimum (PB15eval-sep5.5) must have a direction.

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
- **Status:** the four steps are done (2026-11-19 to 21): pricing removed
  (fab1aa2a), F1 lazily with one cancellation through a bound's source, and
  `prepare_reason` as the reason as read and then one pass. Zero unresolved
  entries is not required (decided 2026-11-21); every entry left on the
  corpus is past a cap of the reduction. `NOTEBOOK.md`, "Pricing the slack
  literals: ablation" through "Why reason entries stay unresolved"; the
  thread's full record in "Open-thread records moved out (2026-11-22)".
- **Open:**
  - No literal on the slack of a row (A) or (B). For `k ≥ t`, mapping the term
    to the shifted literal `[s_e ≥ t+k]` needs two link rows, derived by `pbc`;
    not built. Wanted: a plain cutting-planes derivation of them (a brute
    search finds one for `(U, t, k) = (5, 2, 3)` only).
  - `--persistent-chain-blocks` (*Experimental*) cuts unresolved entries 9858
    → 2143 with bounds 25 up, 37 down; not adopted.
  - Eager F1 (row `i` pushing its implied bounds, forms woken on bound events)
    is step 2 of "One event path for propagation".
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
- **Status:** a run that learns `LEARN_STALL_ROWS` = 200 rows by integer
  analysis without raising the bound learns none until it rises. With
  `--slack-literals` nothing on the corpus or in the proof sweep reaches it,
  and debug builds assert so (2026-11-21). **Without literals the guard
  stays:** `always-4-755` (`random_debug.py --tables`) still reaches it, and
  `main` has the loop. The stalls on the corpus came with no unresolved entry:
  one conflict row analysed again and again, each time giving a new row that
  does not raise the bound; why is not explained. `NOTEBOOK.md`, "Allowances
  through literals after a satisfied learned row", "The learning-stall guard as
  an assertion"; the thread's full record, with the diagnosis tables, in
  "Open-thread records moved out (2026-11-22)". Instances:
  `experiments/2026-11-17-endless-learning/`, `2026-11-18-learning-stalls/`.
- **Decision open (the user's):** is a permanent rule acceptable in place of
  the guard? Options: (2) stop learning from a conflict row that recurs at the
  same θ without a gain (recommended, untested; windows of up to 497 rows have
  ended in a gain, so the limit needs measuring); (3) explain the rows on an
  instance without literals, aiming at an assertion; (4) keep the count as a
  documented limit. Suggested: 3 for a bounded time, then 2.
- **On evalgm (2026-11-23):** with `--cut-mode always`, 10 of 21
  ProteinFolding, 9 of 37 ObjectDetection and 1 CELAR run hit 300 s before
  3·10^10 ticks (about 110 s: the ticks underprice this learning by more
  than 2.5×) or 15 GB; with `--learn-lsq` 10, 4 and 1. `NOTEBOOK.md`, "The
  least-squares oracle on evalgm, and merging it".
- **Also** CI 616857-3125 (rational, `--perturb-on-stall 3 --perturb-mode
  both --cut-mode always --cut-minimize step`, 2026-12-01): 1.45·10⁸ ticks at
  968af4b7, 4.0·10⁷ on HEAD, 8.1·10⁶ with `--slack-literals` (NOTEBOOK.md,
  "Rows unblocked when θ decreases are propagated over the root closure").
- **Unexplained leftovers:** two sweep runs that spent their budget in a later
  solve (dyadic seed 110 #75285, rational seed 119 #41767) no longer fail;
  on `always-4-755` literals end at 21.69 against 26.61 without them.

### `random_debug.py --tables --seed 18` times out on one instance
- **Status:** seen 2026-11-26. 2–3 timeouts, all on instance 18-103 under
  `--cut-mode always`. With `VACLP_CHECK_EVERY_RUN` the debug build takes
  30.2 s against the script's 30 s limit; f04bad47 takes 30.3 s, so it
  predates the memory changes and passes or fails on timing. No check trips
  and no bound is wrong. `notebook/2026-11.md`, "Side finding" after the WCSP
  memory fixes.
- **Also** seed 22, 22-193 (`--cut-mode always --slack-literals`, 2026-11-28):
  0.5 s in the debug build, 71 s with the check after every run.
- **Next:** either give that configuration a longer timeout, or find where
  the 30 s go (the check after every run, or learning as in the entry above)
  and decide that a run this long is sometimes acceptable.
### Memory on very large MaxSAT instances
- **Status:** resolved 2026-11-26: all 11 instances outside
  `mse18-fits.txt` now solve under the 23552 MB cap of the MSE18 runs
  (mse18-24gb-20261126-154124; peak RSS 6.3–17.2 GiB, all VAC-consistent).
  What is below stays as the record of where memory goes.
- **What:** 9 MSE18 instances with ≥ 17 M clauses run out of memory at
  24 GB. D&W solves them in about 70 s.
- **Cause:** the solver's own structures. Measured 2026-11-25 on 11 of them
  at 128 GB with `--features mem-profile` (`NOTEBOOK.md`, "Where the memory
  goes on the largest MaxSAT instances"): the row copy, the detection index
  and the parser's copies are gone; peaks are now 13–33 GiB.
- **Since:** the slack trackers and the detection index shrank (2026-11-26):
  peak heap 9.3–24.7 GiB; EA04 23.5 GiB (RSS 21.5); pa-2 24.7 and pa-3
  23.5 GiB are the two left above 24 GB, their peak outside detection.
- **Since (2026-11-26):** no domain rows from the readers, smaller ID maps,
  no per-solve copy of the names, detection's supports moved
  (`NOTEBOOK.md`, "Where the peak is, and four structures off it"): all 11
  below 21 GiB RSS (pa-2 20.1, EA04 20.0); with the names end to end, below
  18.1 (pa-2 17.2, EA04 18.0). Whether the 9 that ran out at 24 GB now
  finish is not yet run.
- **Result:** at 23552 MB, 900 s, default configuration, all 11 end
  VAC-consistent. The converter, which peaked at 16–27 GB and ran under the
  same cap in the earlier runs, now streams (`wcnf2lp.py`, 27 MB on pa-2).
  Reading the LP is now most of the wall time on the largest: pa-2 283 s
  wall for 96 s of solve, EA04 116 for 32.
- **If more is needed:** by the peak: on pa-2 / pa-3 the `vac`
  body (9.4 GiB above its entry), with the watch lists' per-literal `Vec`
  headers (1.48 GiB on pa-2; unit clauses and list slack are done); on EA04
  the
  detection index. Then the original matrix and its column index (3.9 GiB
  on EA04; the proposals to let propagators own their rows and to fold in
  place, see "Model edits that keep deductions valid").

### Memory per learned row on long directions
- **What:** ProteinDesign 1UBI.13p.19aa under `--cut-mode always` learns rows
  of about 265k literals and peaks at 18.0 GB for 618 rows in 3·10¹⁰ ticks
  (9.3 GB for 256 before saturation got cheaper): about 14 MB per learned
  row, a 12 GB cap kills it (`NOTEBOOK.md`, "Saturation without a pass for
  the degree").
- **Since:** the known-row set keeps fingerprints, not copies: 15.8 GB
  peak, about 3.6 MB per row less (`NOTEBOOK.md`, "The set of rows learned
  keeps fingerprints").
- **Where (2026-11-28, `--features mem-profile`, 617 rows, peak heap
  19.4 GiB):** retained per pass by `prepare_pass` 7.3 GiB (the root cache's
  folded matrix and its column index, `fold_new_rows`), by
  `integer_analysis` 5.2 GiB (the row returned and its copy in the chain,
  which becomes the pending row), the rest of the pass about 6 GiB (the
  solve's matrix row and its column index, `VariableIndex::append_row`
  leaving room per moved column). A row is held about five times, 12–16 B per
  term, plus vector growth headroom.
- **Done (2026-11-28):** the pending copy is gone; the solver adopts the
  solve's matrix (`NOTEBOOK.md`, "The solver takes the solve's matrix"):
  13.7 GB peak at 617 rows.
- **Agreed direction (2026-11-28):** keep only the folded matrix, after
  "Model edits that keep deductions valid". It removes the root cache's
  folded copy (the largest share) and the solve's copy of the model; the
  solve then appends in place, which needs a view of the model as the
  propagator families were built for it (nested-row detection and the
  equivalence classes iterate every row they are handed).
- **Measured (2026-11-28):** stored derivations are about 1.1 MB per row
  on 1UBI, against 3.3 MB for the row; streaming them is not worth it for
  memory. `--prooflog` doubles the peak (5.3 → 11.4 GB at 165 rows) in
  `emit_prooflog`, which copies every row into `BigInt` terms twice
  (`NOTEBOOK.md`, "What proof logging costs on long learned rows").
- **Done (2026-11-28):** the emitter keeps no copy of the rows and writes
  no number wider than 64 bits; `--prooflog` no longer raises the peak
  (`NOTEBOOK.md`, "The proof emitter without wide integers").

### Model edits that keep deductions valid
- **Status:** agreed direction, 2026-11-25. Since 2026-12-18 a decomposition
  keeps the row multipliers, the fixings, their unit rows and certificates
  (`NOTEBOOK.md`, "A decomposition keeps the fixings"). Open: learned rows, and
  `modify_constraint`.
- **What:** `decompose_slack` turns `Σ a x ≥ b` into `Σ a x − Σ o_k = b`
  with `o_k ≥ 0`. It still drops the learned rows, because their derivations
  cite the row as it was, and with any live learned row it also drops the
  fixings, which may rest on them. The old row is the new equality plus the
  bounds on the `o_k`, so citations can be rewritten instead.
  `modify_constraint` can relax a row, so the root closure can shrink between
  solves; restrict it to rows that imply the old one, or remove it.
- **Why:** with both, the root closure only grows across solves, and the
  model can be folded in place (one matrix instead of the original and the
  folded copy; see "Memory on very large MaxSAT instances").

### A cutoff that clamps the objective can lower the bound
- **Status:** found 2026-12-18 by the fuzzer's bound check across edits; not
  started.
- **What:** `set_upper_bound` clamps every objective coefficient to the cutoff
  (`effective_objective`). When it clamps one further, the same multipliers
  can over-price that column, and the excess comes off the bound. Sound, but
  the next solve can start, and within a budget end, below the last one.
- **Evidence:** API fuzzer, seeds 127, 914, 1473 and 1772 under 500 ticks per
  solve: bound 15 to 12, 8/19 to 0, 2 to 1, 4 to 0. `carry_bound` in
  `tools/api-fuzz` exempts these cutoffs; drop the exemption with the fix.
- **Next:** a column that costs the cutoff or more is 0 in any better
  solution. Fix it before the rebuild, with the objective alone as its
  certificate: the rebuild then moves the excess to its unit row, which
  costs nothing. A negative cost fixes its column to 1 likewise.

### Weights of 2^61 and more stall without a word
- **Status:** diagnosed 2026-12-17, not started. The bound is sound but weak.
- **What:** a step that would push a reduced cost past
  `RC_SAFE_MAX = i64::MAX / 4` (`vac/foic.rs`; the same limit in `ept.rs`) is
  refused like an overflow. An objective coefficient of about 2^61 is past it
  from the start, so the bound stays 0, and nothing tells the caller:
  `bound_is_exact()` is true, since nothing was rounded.
- **Evidence:** a triangle `x + y ≥ 1` of equal weights of about 2^61 gives 0;
  three disjoint triangles of weight 2^60 + 1 stop at 2^61 − 1.
- **Next:** tell the caller, by a `MisuseError` for a coefficient the solver
  cannot move or by a flag beside `bound_is_exact`. Scaling the objective down
  by a power of two is the caller's choice; OLLLP plans it in its adapter (its
  `docs/OPEN_THREADS.md`).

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
