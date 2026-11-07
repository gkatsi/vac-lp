# Open threads

Lines of work that were started, measured or decided on, and left open. Each
entry says where it stands, where the evidence is, and what would move it.
When one closes, delete it here and record the outcome in `NOTEBOOK.md`.

Other queues, not repeated here:
- `PERF_FINDINGS.md`: untried performance ideas.
- `BOUND_QUALITY.md` §7: open design questions for the bound-quality directions.
- `SLACK_VARIABLES_PLAN.md`: the slack-variable stages.
- `CODE_HEALTH.md`: refactoring not yet done.

## Bound quality

### Fixpoint nesting on a smaller detection budget
- **Status:** cluster sweep running (2026-11-07).
- **Why:** nesting modulo equivalences was not made the default
  (`NOTEBOOK.md`, "Fixpoint nesting by default?"). Against off it raises 225
  bounds and lowers 63 of 1 259, but the gains are small (154 / 38 once
  rounded up to an integer) and it costs ×1.34 wall time. Nearly all of the
  extra cost is detection (a median 20% of the ticks); the rest of the solve
  costs ×1.04.
- **Sweep:** off against `--fixpoint-nesting-equivalent` with
  `--fixpoint-nesting` 100, 25, 10 and 5, and 5 with `--fixpoint-free 1`;
  default cuts, same corpora and setup (`experiments/2026-11-nesting-budget`).
- **Decides:** whether a cheap setting keeps most of the gain and can be the
  default.

### Implications in conflict analysis
- **Status:** built (`--cut-implications`, experimental); corpus sweep
  running (2026-11-07, `experiments/2026-11-cut-implications`).
- **What:** equivalences found at fixpoints raise bounds under default cuts
  but not under `--cut-mode always`: they act only in propagation, and the
  cut sees the rows they came from. Cutting-planes analysis now resolves a
  false literal `ℓ` of the resolvent against a row stating `ℓ → m` (its other
  literals fixed first), with `m` false in the resolvent, so the two merge
  before saturation. One-way implications, not equivalences: the analysis
  needs only one direction.
- **First numbers** (RoundingSat dumps, `always` against `always` +
  implications): all 9 PB09 LPs up by 10–34 (e.g. 750-3000 −201.8 → −168.0),
  PB06 1 up, 3 down; five verified with VeriPB.
- **Open:** implications in the conflict row itself (only reasons added after
  it are searched); implications in propagation (pays only with cuts on,
  since otherwise its integer conflicts have no LP direction).

### The Farkas oracle lowers bounds without taking a step
- **Status:** seen 2026-11-07, not investigated.
- **What:** with `--oracle-directions` at 3·10^9 ticks, domset-mw19-18 falls
  from 117.53 to 100.80 and domset-mw19-19 from 118.16 to 111.27, though the
  oracle takes no step on either (3 and 27 calls, all feasible) and uses a
  small share of the ticks. So calling the oracle changes the trajectory by
  itself. ba-rdc4-fibo and pb06-30-30-4.5 also drop, but there the oracle
  uses most of the budget. All four bounds are VeriPB-verified.
- **Next:** find what a feasible oracle call changes (state reset, θ, the
  stop) on domset-mw19-18, which solves in 0.1 s.
- **Evidence:** the pinned bounds in `instances/regression/expected-oracle.tsv`.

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
- **Status:** idea (2026-11-06), unmeasured.
- **Problem:** a single step gaining bound but no more than the tolerance
  ends the run. `--fixpoint-nesting-equivalent` triggers it early:
  PB06-30:30:4.5:0.95:98 stops at 1.19 at 2^-20 and reaches 3.86 at 2^-24
  (`NOTEBOOK.md`, "Nesting modulo equivalences at fixpoints"). Of the oracle
  refutations VAC misses, 45 of 95 were already tolerance stops.
- **Idea:** stop only after 5–10 steps *in a row* gain no more than the
  tolerance, as a `RunControl` policy.
- **Evidence to come:** the `nesteq` sweep runs both tolerances
  (`experiments/2026-11-nesting-equivalent`).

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

### Slack variables, stage F
- **Status:** planned, paused (2026-10-10).
- **Goal:** division without losing propagation.
- **Where:** the plan edits are uncommitted in the `integer-variables`
  worktree.
- **Also open:** the Grid loss from slack forms on learned rows.
- **Evidence:** `SLACK_VARIABLES_PLAN.md`.

### Early stop on the distance to the next integer
- **Status:** idea.
- **What:** with an integer objective, stop when `⌈δ_∅⌉ − δ_∅ ≫ θ`.
- **Gate:** only safe if steps much larger than θ are rare. Measure the step
  size per pass relative to θ on the corpora before building it.

### WCSP `top` as an upper bound
- **Status:** deferred.
- **What:** `--wcsp-ub` exists, but no sweep uses it.
- **Revisit:** once the learning questions are settled.

## Defaults and experiments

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

### Memory on very large MaxSAT instances
- **Status:** open.
- **What:** 9 MSE18 instances with ≥ 17 M clauses run out of memory at
  24 GB. D&W solves them in about 70 s.
- **Cause:** the solver's own matrix copies (working, folded, CSC). The
  parser part is fixed.

### Pure-LP mode does not terminate on an infeasible LP
- **Status:** known, unfixed.
- **Evidence:** `NOTEBOOK.md`, section of the same name.

### Table directions take smaller steps (scen07)
- **Status:** root cause not isolated.
- **What:** on CELAR scen07, the step is about `1.25θ / max|c_j|` in both
  modes. Table directions have a max coefficient on free tuple indicators
  about 3× larger.
- **Evidence:** `NOTEBOOK.md`, "Table propagation for WCSP cost functions".

### Code-health items not done
- **Status:** optional.
- **What:**
  - A policy object for dual verification.
  - One struct for the main loop's state.
  - One options struct parsed with clap.
- **Order:** the loop-state struct comes before the ablation study, with a
  cluster timing run, so the ablation measures the restructured loop. It comes
  after the learned-row promotion change (first entry), which may move the
  learned-row scheduling state.
- **Evidence:** `CODE_HEALTH.md`.

### A guide to experiment and measurement traps
- **Status:** to write (asked 2026-11-06), after the learned-promotion work.
- **What:** a `docs/` page of general rules for experiments and performance
  measurement, collected from `CLAUDE.md`, `TICKS.md` and the NOTEBOOK. Site
  details stay out of the repository. Decide also whether a skill for cluster
  performance runs is worth having.
- **Caveats to include, from the `vac-grid.sh` warm-up (on by default):**
  - The warm-up adds one run per instance. Deploy scripts sized as
    configurations × `CONFIG_LIMIT` before the change (e.g.
    `2026-11-code-health`, 12 × 120 s = 1440 s) leave no room for it. If runs
    reach their limit, the job's time limit can kill the last configuration.
  - Sweeps that only measure bounds gain nothing from it: pass `WARMUP=0`.
  - Possibly better: default off, and on in timing grids only.
- **Also include:** reading `squeue`. Requeued array tasks are listed one per
  line, pending with reason `BeginTime`, and tasks on a dead node stay in `CG`
  at `0:00`. That means `NODE_FAIL`, not a submission problem: check
  `sacct -j JOB -s NF`. Compare fetch's count with sacct before `--clean`, and
  resubmit the instances that are missing.

### Branches with unmerged work
- `decision-levels-and-search` (3 commits, 2026-09-13): decision levels and a
  search on top.
- `perturb-variants` (1 commit, 2026-10-23): targeted perturbation, and
  perturbation from the dual reached.
- `backup-before-fix` (2026-11-05): a backup taken before a rebase; all 43
  of its commits are in `main` as rebased copies, so it can be deleted.
