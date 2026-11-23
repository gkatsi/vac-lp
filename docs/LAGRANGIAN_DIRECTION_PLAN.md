# Plan: a least-squares direction at fixpoints, and the analytic-centre step

Branch `lagrangian-direction`. **This document lives only as long as the branch.**
Before the merge into `main`, everything in it moves out and the file is deleted:

- the implementation as it ends up → `docs/ALGORITHM.md`;
- every measurement, retained or rejected → a `docs/NOTEBOOK.md` entry (current
  month's file plus index line);
- whatever is still open → `docs/OPEN_THREADS.md` (replacing the entry "A
  Lagrangian step as a direction").

Keep the *Status* section below current as stages land, so that the move at
merge time is a copy, not a reconstruction.

## Status

- 2026-11-22: plan written. The direction has been measured only in a baseline:
  Schwing et al.'s ε-descent on dcBP with the QP solved approximately
  (`NOTEBOOK.md`, "Schwing's ε-descent with an inexact QP"). Nothing has been
  built in vac-lp. Next: the floating-point baseline (A−1).
- 2026-11-22: A−1 done (`ca-for-vac/lsq-ascent`; NOTEBOOK, "Steepest ε-ascent
  from vac-lp's fixpoint, on PB25 and MSE24"). It started from vac-lp's dual on
  the 371 instances where vac-lp stops VAC-consistent below the LP optimum.
  There it closes a median 0.90 of the gap, and gets within 1e-3 on 178,
  against vac-lp's 43. It is slow: gm 32 s, and 149 runs reach the 300 s limit.
  A1/A2 are worth building. Cost per fixpoint call is the open question. Next:
  A0 baselines, then A1.
- 2026-11-22: QP variants on the 371 (NOTEBOOK, "lsq-ascent: row scaling and
  early direction tries"). Row scaling (1/‖a_i‖) is the reference: median gap
  closed 0.96, against 0.91 unscaled. Trying the direction every 10 passes is
  worse, so A2b's pass count needs a sweep. 42 instances still gain nothing:
  coordinate descent is too inaccurate on near-feasible restricted systems.
- 2026-11-22: A2 built as `--oracle-backend least-squares` (172fc014). At 100
  passes it closes a mean 0.47 of the gap on the 368 stalls at 4.8× plain's
  wall time, as much as HiGHS in a third of the time (NOTEBOOK, "The Farkas
  oracle by least squares", "Least-squares passes at fixpoints and within
  levels"). A2b as `--oracle-every`: it adds little and lowers 41–77 other
  fixpoints.
- 2026-11-22: A3 built as `--oracle-at-stall n` (27aa8718). 20 stalls alone
  close 0.50 at 5.8× and lower no other fixpoint; with A2, 0.61 at 8×.
  Perturbation after the ladder adds nothing (NOTEBOOK, "The least-squares
  direction at a stall (A3)").
- 2026-11-23: ALGORITHM.md §6.6 describes the oracle and both backends. The
  least-squares ticks split into three regions and calibrated
  (`LSQ_SETUP_ALPHA` 3 → 7; NOTEBOOK, "Calibrating the least-squares
  oracle's ticks"). Running on the cluster: the oracle with `--cut-mode
  always`, each bound against the LP of the model plus that run's own learned
  rows (`experiments/2026-11-23-lsq-learning`). Next: that analysis, then A4.
  Before A4: the evalgm part of A0, and A1's randomised comparison with HiGHS.

## Part A — a least-squares direction

### Why

At a fixpoint, propagation finds no conflict in the θ-restricted problem:
- columns whose reduced cost is at or above θ are fixed at their cheap value;
- the crisp closure is fixed;
- each inequality may exceed its right-hand side by its `≤`-side allowance.

Propagation is incomplete, so the restricted LP can still be infeasible. A
Farkas certificate of that infeasibility is a row combination that raises the
bound, which is exactly what a direction is. `--oracle-directions` finds one
with HiGHS (`src/vac/oracle.rs`). It is behind a feature flag, links a static
HiGHS, and costs a simplex solve per call.

The same certificate comes out of a least-squares problem. Let `y_i` be row i's
multiplier and `u_i` its `≤`-side allowance, with `u_i = ∞` when the row has no
`≤` side. The problem is

  minimise ‖A x − s − b‖² over x_free ∈ [0,1]^Z, x_fixed, s_i ∈ [0, u_i].

- **Residual zero:** the restricted system is LP-feasible, so no direction exists
  at this θ.
- **Residual nonzero:** the residual `r = b + s − A x` at the optimum separates
  b from the image of the box (projection theorem), so r is a Farkas
  certificate.
- **Signs come out right.** With `u_i = ∞`, s_i absorbs any over-satisfaction,
  so `r_i ≥ 0`. A negative weight, which lowers a multiplier, appears only on rows with a
  `≤` side. That is the same rule `Oracle::build` applies to the HiGHS ray.

This is the steepest-ascent direction of the Lagrangian dual over the near-tie
set, the minimum-norm ε-superdifferential point with ε = θ. On evalgm, inside
dcBP, an approximate solution of it, found by coordinate descent with an exact
acceptance test, did as well as Gurobi's exact one. It reached the LP optimum as
often as vac-lp (1786 against 1784 of 1814). Where it went higher, it was mostly
not a stall: on ChineseChars all 20 instances where it beat `--pure-lp` are ones
where vac-lp hit the 300 s limit. Only Matching (4 instances) is a real stall:
vac-lp ends VAC-consistent in under a second, 4e-2 below the LP optimum, where
dcBP gets to 2.7e-3. The main targets are MaxSAT and PB, not evalgm. A0 must
first find the instances there where vac-lp stops VAC-consistent below the LP
optimum.

**What counts as success.** The project trades bound for speed. The direction
is meant to close the *large* gaps where vac-lp stalls far below the LP
optimum, at a small multiple of vac-lp's ticks. Reaching the LP optimum is
welcome but is not the goal, the same as for `--perturb-on-stall` and the
Farkas oracle. Measure bound gained per tick, and the large gaps (above 10%
relative) closed within a small tick multiple of the plain run. Compare with
both of those moves at equal ticks.

### Design

1. **Solver** (`src/vac/lsq.rs`, new; floating point; buffers kept in a struct
   and reused, nothing allocated in the steady state):
   - Start from `x_j = ½` on the free columns and `s_i = 0`. The start is the
     relative interior and the analytic centre of the box.
   - Run projected coordinate descent, Gauss–Seidel, over the free columns and
     the bounded slacks.
     - A column's step is one Newton step on its piecewise-quadratic
       restriction, clamped to [0,1]: gradient `−2 Σ_i a_ij r_i`, curvature
       `2 Σ_i a_ij²`.
     - A slack's step is exact: `s_i = clamp(a_i x − b_i, 0, u_i)`.
     - Residuals are updated per column, so a pass costs O(nonzeros of the
       free columns' rows).
   - **Stop test after each pass.** The best the box can do against r̂ gives a
     floating-point margin, the same quantity `Oracle::build` checks.
     - Margin positive: stop and hand r̂ on.
     - ‖r̂‖ below a tolerance: report "feasible".
     - Otherwise run another pass, up to a cap.
   - Passes: start at P, and double on a direction that fails (see 3), up to a
     maximum. dcBP: P = 100 and a maximum of 1000 were needed. Fewer passes
     stopped early. Measure here before fixing defaults.
2. **Direction.** Round r̂ to integer weights and build the direction exactly,
   with the existing `Oracle::build`: `RAY_BITS`, dropping negative weights on
   rows without a `≤` side, and the floating-point margin check. Then the
   existing step computation (§10) decides. A poor approximation costs ticks,
   never soundness. No new exactness argument is needed.
   - §10.4 treats a zero-step slack cap as a bug. That is a positive
     slack coefficient on a row with multiplier 0. The `u_i = ∞` rule never
     produces one, but the builder must keep dropping such weights.
3. **Where it runs.**
   - **Stage A2, at θ-level fixpoints.** It is a second oracle backend: the
     call site in `vac/mod.rs` that runs `--oracle-directions`, its
     `OracleSite`, and its budget, call cap and `min_theta`. Add a field to
     `OracleOptions` choosing the backend (`highs` | `least-squares`).
     Least-squares needs no cargo feature. The comparison with HiGHS is then
     like for like: same sites, same budget, same step computation.
   - **Stage A2b, a few passes per θ level** (proposed 2026-11-22). Keep one
     least-squares state for the whole run, warm-started across levels. At
     each θ level, run a small fixed number of passes on the θ-restricted
     system and try the direction with the exact step. The aim is not a
     certificate at every fixpoint. It is to keep nudging the dual towards a
     better fixpoint at a cost that is a small fraction of the level's
     propagation. Budget: passes per level, or a tick share of the level.
     Compare with A2 at the same total ticks.
   - **Stage A3, at a stall,** where `--perturb-on-stall` now moves the dual.
     First try the least-squares direction, at a ladder of ε from the level's
     starting θ downward, halving, the first that gives an improving step. Fall
     back to the configured perturbation only if no ε does. This is a
     `PerturbMode` variant or a field of `PerturbOptions`, decided when A2's
     numbers are in. It reuses the keep-best / restore machinery.
4. **Ticks** (`docs/TICKS.md` before writing any of it). One constant per kind
   of work: a pass per nonzero, the margin test per nonzero, and the build is
   already priced. `trace_scope!` on each region, `items =` on every charge.
   Calibrate with `vac-calibrate` on instances where it runs often.
5. **Proof logging** (`docs/VERIPB.md` first). The result is an ordinary
   direction, a row combination taken through the usual step. It should need
   no new proof steps, but this must be checked: run `--prooflog` + VeriPB on
   every instance whose bound moves, including steps that lower a multiplier.

### Stages and their tests

- **A−1 — a floating-point baseline first,** in its own repository beside
  `dw-maxsat` and `schwing-dcbp`: Schwing et al.'s ε-ascent on the rows of a 0/1
  LP, with the box least-squares solved by coordinate descent and an exact
  line search. It reads vac-lp's LP files through the vac-lp crate. Two starts:
  - its own F∅IC (coordinate ascent row by row), which measures F∅IC + inexact
    QP as a solver;
  - vac-lp's final dual (`--write-dual`), which measures directly how much
    steepest ascent gains from where vac-lp stops, and at what cost.

  Corpora: PB25 and MSE24, with HiGHS's LP optimum as the reference. If the
  second start gains little where vac-lp stops below the LP optimum, A2 and A3
  are not worth building.
- **A0 — baselines on the current commit:**
  - configurations: default, `--perturb-on-stall 5 --perturb-mode both`, and
    `--oracle-directions` (the `highs` build in `target/highs`);
  - corpora: PB25, MSE24, and an evalgm sample of Matching, ChineseChars,
    ObjectDetection, ProteinFolding, CELAR and GeomSurf-7;
  - a tick budget of 3·10^10 on one node type. Bounds and ticks, not time.
- **A1 — the solver alone.** Unit tests:
  - a feasible restricted system gives a residual that tends to 0;
  - an infeasible one gives a certificate whose exact margin is positive.

  Randomised comparison against HiGHS's feasibility verdict on the restricted
  systems of `random_debug.py` LPs: where HiGHS says infeasible, how often does
  least-squares find a certificate within its pass cap?
- **A2 — at fixpoints**, against `--oracle-directions` with the same budget.
  Count calls, directions, steps, ticks, and the bound against A0. Verify with
  VeriPB where the bound moves.
- **A3 — at stalls**, against `--perturb-on-stall`, with the same budget of
  stalls.
- **A4 — defaults.** If A2 or A3 wins in aggregate at acceptable ticks, propose
  it as a default for the configuration where it wins. Re-pin
  `expected*.tsv` and the exact-tick fixtures consciously (CLAUDE.md,
  determinism). The regression suite and CI must pass.

### Open design questions (decide by measurement)

- **Row scaling.** Weighting row i by `1/‖a_i‖` changes the metric of the
  minimum norm. The direction stays an ascent direction. In lsq-ascent it is
  the better variant (median gap closed 0.96 against 0.91) but loses on the
  PB06 wnq family. Start with it, and keep the unscaled metric as an option.
- **An exact QP for near-feasible systems.** 42 of the 371 stalls gain nothing:
  coordinate descent cannot get the slope's sign right near feasibility.
  - Wolfe's min-norm-point algorithm would fix that. Its linear oracle over
    the box is the slope test's own pass, and it can stop as soon as the
    oracle's vertex has a positive margin.
  - Its dense corral solve may be expensive.
  - Gap sizes (`experiments/2026-11-22-lsq-qp-variants/gaps.txt`): of the 42,
    22 are below 1e-2 relative, 14 between 1e-2 and 0.1, and 6 at or above 0.1.
    The 6 are three correlation clustering (0.22–0.40), two CSG (0.11, 0.15)
    and ns1769397 (0.33).
  - Over all 128 stalls with a gap of at least 0.1, row-scaled lsq-ascent
    closes less than half on 25. Most of those hit the 300 s limit (correlation
    clustering, CSG, causal discovery, af-synthesis), so speed limits them, not
    only QP accuracy. Only ns1769397 and two correlation-clustering instances
    stop "converged" with no gain, which is the case an exact QP would fix.
  - Parked: an exact QP would help at most 3 of the 128 large gaps. Revisit if
    A2 stalls on the same instances.
- **Warm start.** Keep x across calls at the same site, the way dcBP keeps its
  beliefs, or restart from ½ each time?
- **ε at fixpoints.** Use the level's θ, as the oracle does, or a larger ε?
- **Cost cap.** Is a budget multiple, like the oracle's, the right control, or a
  pass count per call?
- **Unbilled certificate work.** The `oracle` region's self time runs at
  2.4–4× the trace's average: the rounding, exact rebuild and margin test of
  each certificate charge nothing. Price them per direction entry.
- **Restricted-problem reuse.** Building the restricted system each call costs
  O(nonzeros). The oracle pays the same; share the builder.

## Part B — the analytic centre as the relative-interior point

### Why

`--step-rule interior` takes the midpoint of a bounded flat optimum. That is
the step along a direction, and in F∅IC a row's multiplier. In one dimension
the midpoint *is* the analytic centre of the interval when only its two
endpoints count. With the dual slacks in the barrier, it is not:

  maximise Σ_i log y_i(k) + Σ_{j ∈ support} log |rc_j(k)| over (k_lo, k_hi).

- The maximiser keeps as many reduced costs and multipliers away from zero as
  possible. That is the property the relative-interior rule is meant to buy.
  It moves away from the end where many reach zero, and it is the point the
  central path of an interior-point method converges to.
- No reduced cost changes sign inside a flat segment, so every term is concave
  and the maximiser is unique.
- It costs a few Newton or bisection iterations over the support. The midpoint
  costs one extra pass.
- Any representable point strictly inside the interval gives the same bound.
  Round to dyadic, staying strictly inside, and exactness is not affected.

### Stages

- **B0 — the split already queued in OPEN_THREADS** ("Interior as the default"
  → "Next"): `interior-directions` and `interior-rows` separately, on spot5,
  auc, kbtree and af under cuts. B1 is worth doing only for the part that
  carries the gains.
- **B1 — `--step-rule analytic-centre`** (or the same split), an *Experimental*
  option read by the step-rule policy, against midpoint and near.
  - Same corpora as B0, plus MSE18 cluster expansion. There the interior rule
    made F∅IC creep: 35 passes, 10–60× the ticks. Expect the analytic centre to
    creep at least as much, so watch the F∅IC pass counts.

### Open

- Whether the barrier should weight terms, e.g. by objective coefficient or
  column degree. Start unweighted.
- The full block version (the analytic centre of a block's whole optimal face,
  not along one direction) is out of scope: it is an interior-point method.

## Tables

dcBP's QP works on the local polytope: one simplex of beliefs per factor, with
marginalisation constraints. That is the indicator-row linearisation of the
tables, so the least-squares direction over rows covers tables through their
indicator rows with no special case. Two open questions:
- whether a native block (an exact simplex projection per table, as in dcBP)
  beats generic coordinate descent on the indicator columns;
- how it fits with the table propagator (§7.5). The model and the duals keep
  the marginalisation rows, but tuple indicators have no column in the working
  matrix, and the solver needs one per free column.

Decide these after the rows are settled.

## Merge checklist

- [ ] ALGORITHM.md describes whichever of A2 / A3 / B1 is kept: placement,
      solver, stop test, budget, defaults.
- [ ] NOTEBOOK entries for A0–A4 and B0–B1, retained or rejected, each with
      index line; rejected parts removed from the code or kept as labelled
      options.
- [ ] OPEN_THREADS: "A Lagrangian step as a direction" and the interior entry
      rewritten to what remains open (tables, weights, the block version).
- [ ] Every new option labelled *Ablation* / *Experimental* / *Tooling* in
      `options.rs`; default configuration's bounds and ticks unchanged unless
      a default changed on purpose (then re-pinned, and said so).
- [x] `docs/TICKS.md` updated for the new charge points (2026-11-23; redo if
      the certificate work gets a charge).
- [ ] This file deleted.
