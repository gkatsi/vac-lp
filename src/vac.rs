//! VAC algorithm: F∅IC preprocessing and full VAC loop (§2.2, §2.3a).
//!
//! This module exposes the low-level [`vac`] entry point used by the higher
//! level [`crate::solver::Solver`]. Direct callers are responsible for
//! supplying a normalized Boolean LP model, including the canonical domain
//! rows `x >= 0` and `-x >= -1` for every Boolean variable.

use std::io::{self, Write};

use num_traits::{Signed, Zero};

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::{
    ConflictAnalysisResult, ConflictBuffers, ConflictContext, Direction,
    analyze_conflict_with_buffers,
};
use crate::constraint_slack::ConstraintSlack;
use crate::cuts::{
    CutBuffers, CutContext, CutMode, CutRow, LearnedKind, LearnedRows, LoggedRow, analyze_integer,
    learn_cut, veripb_row,
};
use crate::dyadic::Dyadic;
use crate::ept::EptStepResult;
use crate::ept::{
    EptBuffers, apply_ept_with_buffers, apply_prepared_headroom_capped_effects,
    compute_step_size_with_buffers, prepare_headroom_capped_effects, rounding_offenders,
    step_size_from_structural,
};
use crate::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack_with_buffers};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{
    ConflictKind, NO_LE_SIDE, PropResult, PropagationBuffers, PropagationContext, RowPart, Side,
    bc_prop, cancel_bc, enqueue_bc, enqueue_bc_le, enqueue_foic, enqueue_knapsack,
    knapsack_offer_is_pointless, knapsack_prop, propagate_bounds_side,
    propagate_bounds_split_with_buffers, propagate_constraint_with_buffers,
    propagate_knapsack_split_with_buffers, row_prop, row_queue,
};
use crate::propagator::{Io, Propagators, SEED_ONE, SEED_ZERO};
use crate::queue::PropQueue;
use crate::rational::Rational;
use crate::rational::{checked_add_wide, checked_mul_wide, checked_sub_wide};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::{ConstraintMatrix, VariableIndex, build_csc, build_csc_into};
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{
        BC_REBUILD_ENQUEUE_ALPHA, BC_REBUILD_RESET_ALPHA, CUT_ADD_ROW_ALPHA, DUAL_STEP_ALPHA,
        ENQUEUE_SCAN_ALPHA, ENQUEUE_WITNESS_ALPHA, ENQUEUE_WORD_ALPHA, F0IC_CONSTRAINT_BETA,
        F0IC_WAKE_ALPHA, FIX_COLUMN_ALPHA, FOLD_ALPHA, FOLD_BETA, LE_ALLOWANCE_EVAL_ALPHA,
        LE_ALLOWANCE_PATCH_ALPHA, LE_ALLOWANCE_PATCH_BETA, LE_ALLOWANCE_SCAN_ALPHA,
        PERTURB_AVERAGE_ALPHA, PERTURB_KEEP_ALPHA, PERTURB_ROW_ALPHA, PERTURB_SCAN_ALPHA,
        QUEUE_SHUFFLE_ALPHA, QUIET_WAKE_ALPHA, RC_FIX_COLUMN_ALPHA, RC_FIX_FULL_ALPHA,
        RC_FIX_GATE_ALPHA, RC_FIX_GATE_BETA, REPLAY_ALPHA, REPLAY_BETA, REPLAY_COLLECT_ALPHA,
        ROOT_RANGE_ALPHA, ROOT_RANGE_PATCH_ALPHA, SEED_ROW_COUNT_ALPHA, SEEDED_ROW_SCAN_ALPHA,
        SLACK_RESTORE_ALPHA, THETA_SCAN_ALPHA, TRAIL_POP_ALPHA, VSEED_APPLY_ALPHA,
        VSEED_EVAL_ALPHA, VSEED_PATCH_ALPHA,
    },
};
use crate::trail::{Entry, PropagationKind, Reason, Trail};
use fixedbitset::FixedBitSet;

/// Progress event emitted by [`vac`] and [`foic`].
pub enum VacEvent {
    /// An F∅IC pass completed and improved the bound.
    Foic {
        bound: Rational,
        ticks: u64,
        num_fixed: usize,
    },
    /// An EPT step was applied inside the VAC inner loop.
    Step {
        bound: Rational,
        theta: Rational,
        ticks: u64,
        num_fixed: usize,
    },
    /// A VAC outer theta-level pass completed.
    Theta {
        bound: Rational,
        theta: Rational,
        ticks: u64,
        num_fixed: usize,
    },
}

/// How the solver established infeasibility. This distinguishes a proof we
/// actually derived from one we merely suspect exists — it decides whether
/// `write_prooflog` can emit a faithful refutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfeasibilitySource {
    /// A bound-consistency (closure) conflict: a chain of unit propagations from
    /// the fixings to a contradiction. This is a genuine unit-propagation proof,
    /// faithfully replayable by VeriPB's reverse unit propagation (RUP ⊇ our BC).
    BoundConsistency,
    /// An elementary-projection (LP) conflict: the step-size computation returned
    /// infeasible. The refutation is a Farkas dual-ray living in the transient
    /// conflict direction, which RUP cannot replay — not emittable as `rup`.
    ElementaryProjection,
    /// The bound exceeds the largest objective value over the box, `Σ_j
    /// max(c_j, 0)`: the current multipliers prove that no 0/1 point is
    /// feasible. The proof derives the lower bound and refutes it by `rup`.
    ObjectiveBox,
}

/// Why `vac` stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The problem is VAC-consistent (no further improvement found at ε level).
    VACConsistent,
    /// The problem is infeasible; the source records which reasoning found it (a
    /// closure propagation conflict, or an elementary-projection LP conflict).
    Infeasible(InfeasibilitySource),
    /// Tick budget was exhausted.
    BudgetExhausted,
    /// Conflict analysis learned a row (§9.5); the caller adds it to the model
    /// and solves again.
    Learned,
}

/// Why a run of the theta schedule ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// No run ended: the solve stopped inside one (tick budget, infeasibility)
    /// or never entered the schedule.
    #[default]
    None,
    /// Theta fell below the convergence tolerance.
    ThetaFloor,
    /// A step or a theta level gained no more than the tolerance.
    Tolerance,
    /// No reduced cost was left below theta to lower it to.
    NoReducedCost,
    /// A restarted run used its tick budget without raising the bound.
    Abandoned,
    /// The restarts reached [`RestartOptions::max_ratio`].
    Capped,
}

impl RunEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            RunEnd::None => "none",
            RunEnd::ThetaFloor => "theta-floor",
            RunEnd::Tolerance => "tolerance",
            RunEnd::NoReducedCost => "no-reduced-cost",
            RunEnd::Abandoned => "abandoned",
            RunEnd::Capped => "capped",
        }
    }
}

/// Aggregate counters from a single VAC solve.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VacStats {
    /// Number of improving F∅IC passes.
    pub foic_passes: u64,
    /// Times the root closure was extended with the reduced-cost fixings F∅IC
    /// made, and F∅IC resumed on the rows over the new closure literals.
    pub root_closure_rounds: u64,
    /// Number of completed VAC theta-level iterations.
    pub theta_levels: u64,
    /// Number of theta levels that ended the loop by gaining no more than the
    /// convergence tolerance. At most one per run of the theta schedule.
    pub tolerance_stops: u64,
    /// Passes run in the varied queue order, and in the default order, under
    /// `--queue-adaptive`.
    pub queue_varied_passes: u64,
    pub queue_default_passes: u64,
    /// Restarts made by `--queue-vary-on-stall` switching to the varied order.
    pub queue_stall_switches: u64,
    /// Perturbations made ([`PerturbOptions`]), rows they moved, runs after
    /// one that ended above the best bound before it, and whether the solve
    /// reports a dual solution kept from before the last perturbation.
    pub perturbations: u64,
    pub perturb_rows: u64,
    pub perturb_new_best: u64,
    pub perturb_restored: bool,
    /// Stalls that moved to the midpoint of two dual solutions.
    pub perturb_averages: u64,
    /// Theta levels that ended with a perturbation
    /// ([`PerturbOptions::level_loss_pct`]).
    pub level_perturbations: u64,
    /// Times the theta schedule was rerun from its initial level.
    pub restarts: u64,
    /// Restarted runs abandoned for using their tick budget without raising
    /// the bound. At most one per solve.
    pub abandoned_restarts: u64,
    /// Whether the restarts ended at [`RestartOptions::max_ratio`].
    pub restart_capped: bool,
    /// Why the last run of the theta schedule ended. Whether a restart then
    /// followed is in `restarts`.
    pub last_run_end: RunEnd,
    /// Number of conflict analyses attempted inside VAC.
    pub conflict_analyses: u64,
    /// Rows learned by integer conflict analysis (§9.5).
    pub learned_rows: u64,
    /// Learned rows by kind, indexed by the bits of `cuts::LearnedKind`.
    pub learned_kinds: [u64; 8],
    /// Conflicts on the row learned last, and on an older learned row.
    pub conflicts_on_new_row: u64,
    pub conflicts_on_old_row: u64,
    /// Learned rows used as reasons in LP and in integer conflict analysis.
    pub learned_reasons_lp: u64,
    pub learned_reasons_cuts: u64,
    /// Number of successful EPT steps applied.
    pub ept_steps: u64,
    /// Number of EPT attempts abandoned because of rounding offenders.
    pub blocked_epts: u64,
    /// Number of directions discarded before applying any EPT.
    pub discarded_directions: u64,
    /// Of the `ept_steps` applied, how many used a step size `k` that is **not**
    /// dyadic-representable — i.e. how many steps a dyadic `{base,exp}` backend
    /// would have had to coarsen (round down) rather than take exactly. Pure
    /// instrumentation for the scalar-backend study; does not affect the solve.
    pub nondyadic_steps: u64,
    /// Propagated literals eliminated during conflict analysis.
    pub conflict_resolutions: u64,
    /// Of those, the ones whose multiplier was rounded (dyadic backend).
    pub conflict_rounded_resolutions: u64,
    /// Conflict analyses that returned a valid direction.
    pub conflict_selected_directions: u64,
    /// Total nonzero variable coefficients in selected conflict directions.
    pub conflict_direction_vars: u64,
    /// Total nonzero constraint-row coefficients in selected conflict directions.
    pub conflict_direction_rows: u64,
    /// How conflict analysis chose between its pre-resolution and resolved
    /// candidate directions.
    pub candidates: crate::conflict::CandidateStats,
    /// Projection iterations that attempted guided propagation replay.
    pub replay_attempts: u64,
    /// Propagator batches invoked during guided replay.
    pub replay_calls: u64,
    /// Replayed propagator calls that produced at least one new literal.
    pub replay_productive_calls: u64,
    /// Replayed propagator calls that produced no literal and no conflict.
    pub replay_unproductive_calls: u64,
    /// Longest consecutive run of unproductive replay calls.
    pub replay_longest_unproductive_streak: u64,
    /// Old batches reproduced completely under the new state.
    pub replay_reproduced_batches: u64,
    /// Old literals covered by completely reproduced batches.
    pub replay_reproduced_literals: u64,
    /// Additional literals produced beyond the saved batch.
    pub replay_extra_literals: u64,
    /// Old batches that were not reproduced by their saved propagator call.
    pub replay_failures: u64,
    /// Conflicts found directly by a replayed propagator.
    pub replay_conflicts: u64,
    /// Propagator calls made by ordinary FIFO queue draining.
    pub ordinary_propagator_calls: u64,
    /// Rows derived from nested supports (ALGORITHM.md §7.6).
    pub nested: crate::nested::NestedStats,
    /// Learned rows propagated in slack form.
    pub slack_rows: crate::slack_rows::SlackRowStats,
}

/// Check a single variable for a reduced-cost fixing opportunity.
/// If `delta_zero + rc[j][v] >= ub`, appends the fixing to `list` and `set`. O(1).
/// Lift a stored `ActiveScalar` dual value into exact `Rational` for the VAC
/// loop's decision arithmetic (identity for the `Rational` backend; exact
/// dyadic→rational widening for `Dyadic`). See the analogous helper in `ept`.
#[inline]
fn to_r(x: ActiveScalar) -> Rational {
    x.to_rational()
        .expect("active scalar value fits in Ratio<i64>")
}

/// `Σ_j |c_j|`, the largest value `δ_∅` can take while some 0/1 point is
/// feasible: the objective is at most `Σ_j max(c_j, 0)` over the box, and the
/// reported bound is `δ_∅ + Σ_j min(c_j, 0)`. `None` when the sum overflows.
pub(crate) fn objective_box(obj: &[i64]) -> Option<ActiveScalar> {
    obj.iter()
        .try_fold(0i64, |acc, &c| acc.checked_add(c.checked_abs()?))
        .map(<ActiveScalar as Scalar>::from_int)
}

/// Whether `δ_∅` has passed [`objective_box`], proving the problem infeasible.
/// Without an upper bound this is the only way an LP-infeasible problem whose
/// dual F∅IC or the VAC loop drives without limit can stop.
#[inline]
fn exceeds_box(rc: &ReducedCosts, objective_box: Option<ActiveScalar>) -> bool {
    objective_box.is_some_and(|b| rc.delta_zero() > b)
}

/// `Rational` zero, disambiguated from `Scalar::zero` (both traits are in scope).
#[inline]
fn rzero() -> Rational {
    <Rational as Zero>::zero()
}

/// `ActiveScalar` zero, disambiguated from `num_traits::Zero` (both traits are
/// in scope because `Scalar` is also implemented for `Rational`).
#[inline]
fn azero() -> ActiveScalar {
    <ActiveScalar as Scalar>::zero()
}

#[inline]
fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

#[inline]
fn sum_ge_rational(a: Rational, b: Rational, ub: Rational) -> bool {
    match checked_add_wide(a, b) {
        Some(sum) => sum >= ub,
        None => {
            let an = i128::from(*a.numer());
            let ad = i128::from(*a.denom());
            let bn = i128::from(*b.numer());
            let bd = i128::from(*b.denom());

            let g = gcd_u128(ad.unsigned_abs(), bd.unsigned_abs()) as i128;
            let den = (ad / g) * bd;
            let num = an * (bd / g) + bn * (ad / g);
            let g2 = gcd_u128(num.unsigned_abs(), den.unsigned_abs()) as i128;
            let (num, den) = if g2 > 1 {
                (num / g2, den / g2)
            } else {
                (num, den)
            };

            let sum = num_rational::Ratio::<i128>::new_raw(num, den);
            let ub128 = num_rational::Ratio::<i128>::new_raw(
                i128::from(*ub.numer()),
                i128::from(*ub.denom()),
            );
            sum >= ub128
        }
    }
}

/// Reduced-cost-fixing threshold `ub − delta_zero`, used to test the fixing
/// condition `delta_zero + rc(j) ≥ ub` as the algebraically-equivalent
/// `rc(j) ≥ ub − delta_zero` (§ ub-path 4-variant profile, 2026-06-22).
///
/// Computing the threshold *once* and comparing each `rc(j)` against it replaces
/// the per-variable wide **addition** `delta_zero + rc(j)` — whose `Ratio`
/// reduction (`gcd`) is the dominant ub-path cost (~36% `__umodti3`) — with a
/// per-variable **comparison**, which num_rational evaluates overflow-safely on
/// `Ratio<i64>` without any reduction. `None` means `ub − delta_zero` does not
/// fit `Ratio<i64>` (only at extreme denominators); callers then fall back to the
/// exact wide sum, so the fixing decision is identical either way.
#[inline]
fn fix_threshold(delta_zero: Rational, ub: Rational) -> Option<Rational> {
    checked_sub_wide(ub, delta_zero)
}

/// True iff `delta_zero + rc_val ≥ ub`. Uses the precomputed `threshold`
/// (`ub − delta_zero`) when representable — a single gcd-free `Ratio` compare —
/// and falls back to the exact wide sum otherwise. Exactly equivalent to
/// `sum_ge_rational(delta_zero, rc_val, ub)`.
#[inline]
fn fixable_ge(
    rc_val: Rational,
    threshold: &Option<Rational>,
    delta_zero: Rational,
    ub: Rational,
) -> bool {
    match threshold {
        Some(t) => rc_val >= *t,
        None => sum_ge_rational(delta_zero, rc_val, ub),
    }
}

/// Precomputed reduced-cost-fixing test for one dual state (`δ_∅`, `ub`).
///
/// The condition `δ_∅ + rc(j) ≥ ub` is tested for every unfixed variable each
/// scan. Rewriting it as `rc(j) ≥ ub − δ_∅` lets the threshold `ub − δ_∅` be
/// computed **once** in the active backend, turning the per-variable test into a
/// single native `ActiveScalar` compare — no `Dyadic → Ratio<i64>` widening,
/// which the 2026-07-05 dyadic profile put at ~18% of the ub path (`Ratio::cmp`
/// plus `to_r` under `rc_fix_scan`/`max_unfixed_rc`). Whenever `ub` and `δ_∅`
/// are both backend-representable (always, for the common integer `ub`) this is
/// the `Native` arm and no variable's reduced cost is ever lifted to
/// `Rational`; `Exact` carries the fallback for a non-dyadic `ub` or a backend
/// overflow. The decision is identical either way, so fixings stay
/// bit-identical.
enum FixTest {
    /// The threshold in the active backend, plus an `f64` at or below it for
    /// [`FixTest::rejects`].
    Native {
        threshold: ActiveScalar,
        approx: f64,
    },
    /// Exact context for a threshold the backend cannot hold: `δ_∅`, `ub`, and
    /// the rational threshold (`None` at extreme denominators, where the
    /// gcd-free compare is unavailable and the wide sum decides instead).
    Exact {
        dz: Rational,
        ub: Rational,
        threshold: Option<Rational>,
    },
}

impl FixTest {
    #[inline]
    fn new(dz_scalar: ActiveScalar, ub: Rational) -> Self {
        // The native threshold exists when `ub − δ_∅` is exact in the backend:
        // for `Dyadic` that holds for any integer `ub` (integer − dyadic is
        // closed), barring base overflow; `checked_sub` reports the rest as
        // `None`. Only then is the exact context skipped — building it costs a
        // `Ratio<i64>` subtraction (an i128 gcd) that the common case never
        // reads, and this runs once per EPT step.
        match ActiveScalar::from_rational(ub).and_then(|u| u.checked_sub(dz_scalar)) {
            Some(threshold) => Self::Native {
                threshold,
                approx: threshold.lower_f64(),
            },
            None => {
                let dz = to_r(dz_scalar);
                Self::Exact {
                    dz,
                    ub,
                    threshold: fix_threshold(dz, ub),
                }
            }
        }
    }

    /// True iff `δ_∅ + rc_val ≥ ub`. A single native compare on the fast path;
    /// the exact rational test (identical result) when the threshold is not
    /// backend-representable.
    #[inline]
    fn fixable(&self, rc_val: ActiveScalar) -> bool {
        match self {
            Self::Native { threshold, .. } => rc_val >= *threshold,
            Self::Exact { dz, ub, threshold } => fixable_ge(to_r(rc_val), threshold, *dz, *ub),
        }
    }

    /// Conservative pre-filter: `true` proves no reduced cost of magnitude at
    /// most `magnitude_ub` is fixable, so [`FixTest::fixable`] need not run.
    ///
    /// `magnitude_ub` must be an upper bound of the exact magnitude
    /// ([`Scalar::abs_upper_f64`]) and `approx` a lower bound of the exact
    /// threshold, so the two roundings both point away from firing: the filter
    /// can only ever *miss* a rejection, never claim one wrongly. Fixings —
    /// which ones, and in which order — are therefore exactly those of the
    /// unfiltered scan.
    ///
    /// This is what makes the per-column scan cheap. The exact test is a
    /// `Dyadic` comparison, which aligns both significands in `u128` behind a
    /// `leading_zeros` guard; the overwhelmingly common answer is "not
    /// fixable", and that answer is available from one `f64` compare. The
    /// fallback arm never rejects, so it simply keeps the exact behaviour.
    #[inline]
    fn rejects(&self, magnitude_ub: f64) -> bool {
        match self {
            Self::Native { approx, .. } => magnitude_ub < *approx,
            Self::Exact { .. } => false,
        }
    }
}

/// The rc-fixing candidate for a not-yet-rc-fixed variable `j`, honoring the
/// crisp closure: a literal already BC-forced to `v` is never re-fixed to `v`
/// (the closure already accounts for it; re-fixing would give it a second
/// provenance — an rc-fixing group *and* the BC log — which downstream
/// consumers like the proof-fold classification then can't untangle). The
/// *disagreeing* fixing is still produced: `δ_∅ + rc_v(j) ≥ ub` on a
/// BC-forced `x_j = v` means no solution below `ub` exists, and recording
/// `(j, ¬v)` lets the next closure extension surface that as a conflict.
///
/// `crisp` is the rc-fixed ∪ BC-forced closure assignment; callers exclude
/// rc-fixed variables first (via `set`), so only BC-forced literals reach the
/// crisp branch here.
#[inline]
fn rc_fix_candidate(
    j: VarId,
    rc: &ReducedCosts,
    test: &FixTest,
    crisp: &[Option<bool>],
) -> Option<bool> {
    if let Some(v_bc) = crisp[j.0 as usize] {
        let rc_bc = if v_bc { rc.rc1(j) } else { rc.rc0(j) };
        return test.fixable(rc_bc).then_some(!v_bc);
    }
    if test.fixable(rc.rc0(j)) {
        Some(true) // setting x_j=0 costs >= ub → fix x_j=1
    } else if test.fixable(rc.rc1(j)) {
        Some(false) // setting x_j=1 costs >= ub → fix x_j=0
    } else {
        None
    }
}

/// Where reduced-cost fixings are recorded. `set` answers "is `j` already
/// fixed" — every scan consults it to skip settled columns — and `list` keeps
/// them in discovery order, which is what the certificate groups replay. The
/// two are only ever written together, so they travel together.
struct RcFixSink<'a> {
    set: &'a mut [Option<bool>],
    list: &'a mut Vec<(VarId, bool)>,
}

impl RcFixSink<'_> {
    #[inline]
    fn is_fixed(&self, j_idx: usize) -> bool {
        self.set[j_idx].is_some()
    }

    #[inline]
    fn record(&mut self, j: VarId, v: bool) {
        self.set[j.0 as usize] = Some(v);
        self.list.push((j, v));
    }
}

#[inline]
fn rc_fix_check_one(
    j: VarId,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    sink: &mut RcFixSink<'_>,
) {
    if sink.is_fixed(j.0 as usize) {
        return;
    }
    let test = FixTest::new(rc.delta_zero(), ub);
    if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
        sink.record(j, v);
    }
}

/// Scan all variables for reduced-cost fixing opportunities.
/// If `delta_zero + rc[j][v] >= ub`, variable `j` is fixed to `1-v`
/// (BC-forced literals per [`rc_fix_candidate`]). New fixings are appended to
/// `list` and recorded in `set`. O(nv).
fn rc_fix_scan(
    nv: usize,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    sink: &mut RcFixSink<'_>,
    ticks: &mut TickCounter,
) {
    crate::trace_scope!("rc_fix_scan");
    charge_span!(
        ticks,
        nv as u64 * RC_FIX_FULL_ALPHA,
        "rc_fix_scan",
        items = nv as u64
    );
    let test = FixTest::new(rc.delta_zero(), ub);
    for j_idx in 0..nv {
        if sink.is_fixed(j_idx) {
            continue;
        }
        let j = VarId(j_idx as u32);
        if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
            sink.record(j, v);
        }
    }
}

/// The reduced cost that decides both whether `j` can be rc-fixed and how much
/// `j` contributes to the §3.4 gate bound. A free `j` is rc-fixable iff
/// `delta_zero + max(rc0(j), rc1(j)) >= ub`; a BC-forced `x_j = v` only via its
/// disagreeing side `rc_v(j)` (see [`rc_fix_candidate`]).
#[inline]
fn rc_fix_magnitude(j: VarId, rc: &ReducedCosts, crisp: &[Option<bool>]) -> ActiveScalar {
    match crisp[j.0 as usize] {
        Some(true) => rc.rc1(j),
        Some(false) => rc.rc0(j),
        None => rc.rc_magnitude(j),
    }
}

/// An `f64` upper bound of [`rc_fix_magnitude`], for [`FixTest::rejects`].
///
/// It bounds `|rc(j)|`, which dominates all three branches above — `rc0` and
/// `rc1` are `max(±rc, 0)` — so it needs neither the crisp assignment nor a
/// branch, and stays valid as the closure forces further literals.
#[inline]
fn magnitude_ub(j: VarId, rc: &ReducedCosts) -> f64 {
    rc.rc_signed(j).abs_upper_f64()
}

/// Per-solve state for the post-EPT-step reduced-cost fixing scan (§3.4).
///
/// Holds the two things the scan needs across steps: which columns are still
/// candidates, and an over-estimate of the largest reduced cost among them.
struct RcFixScan {
    /// Column indices not yet rc-fixed, ascending. The scan walks this rather
    /// than `0..nv`, so a column fixed once is never revisited — on a MaxSAT
    /// instance a large fraction is already fixed before the VAC loop starts,
    /// and under a plain index scan every pass pays for them. Retaining in
    /// place keeps the order ascending, so fixings are produced in exactly the
    /// order a full index scan would produce them.
    unfixed: Vec<u32>,
    /// Over-estimate of `max(rc_fix_magnitude(j))` over `unfixed`, as an `f64`
    /// upper bound: re-derived by each scan, then bumped up by every EPT step's
    /// dirty variables (whose reduced costs just changed), so it stays `>=` the
    /// true max in between.
    ///
    /// While `delta_zero + bound_ub < ub`, no unfixed variable can be rc-fixed
    /// (`rc0, rc1 <= max(rc0, rc1) <= bound_ub`), so the scan is provably a
    /// no-op and is skipped. Holding it as a rounded-up `f64` rather than an
    /// exact scalar makes the gate very slightly weaker — it can let through a
    /// scan that an exact bound would have skipped — but that scan then fixes
    /// nothing, and in exchange the per-column maximum costs an `f64` compare
    /// rather than a `Dyadic` one.
    bound_ub: f64,
}

impl RcFixScan {
    /// Seed from the current `set`. Must be built *after* F∅IC, which has
    /// already fixed columns of its own.
    #[allow(clippy::needless_range_loop)] // index is the payload, not just a lookup
    fn new(nv: usize, rc: &ReducedCosts, set: &[Option<bool>]) -> Self {
        let mut unfixed = Vec::with_capacity(nv);
        let mut bound_ub = 0.0;
        for j_idx in 0..nv {
            if set[j_idx].is_some() {
                continue;
            }
            let j = VarId(j_idx as u32);
            let m = magnitude_ub(j, rc);
            if m > bound_ub {
                bound_ub = m;
            }
            unfixed.push(j_idx as u32);
        }
        Self { unfixed, bound_ub }
    }

    /// Fix what the step made fixable, and re-tighten `bound_ub`.
    ///
    /// The scan and the re-tightening are one pass: a column that survives the
    /// fixing test is exactly a column the gate bound must cover, and both read
    /// the same magnitude. Fixings are identical, and in identical order, to
    /// scanning every column every step.
    fn after_step(
        &mut self,
        rc: &ReducedCosts,
        ub: Rational,
        dirty: &[VarId],
        crisp: &[Option<bool>],
        sink: &mut RcFixSink<'_>,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("rc_fix_after_step");
        let test = {
            crate::trace_scope!("rc_fix_gate");
            charge_span!(
                ticks,
                dirty.len() as u64 * RC_FIX_GATE_ALPHA + RC_FIX_GATE_BETA,
                "rc_fix_gate",
                items = dirty.len() as u64
            );
            // The step raised rc only for `dirty`; keep `bound_ub` a valid over-estimate.
            for &j in dirty {
                let m = magnitude_ub(j, rc);
                if m > self.bound_ub {
                    self.bound_ub = m;
                }
            }
            FixTest::new(rc.delta_zero(), ub)
        };
        if test.rejects(self.bound_ub) {
            return;
        }

        crate::trace_scope!("rc_fix_columns");
        charge_span!(
            ticks,
            self.unfixed.len() as u64 * RC_FIX_COLUMN_ALPHA,
            "rc_fix_columns",
            items = self.unfixed.len() as u64
        );
        let mut bound_ub = 0.0;
        self.unfixed.retain(|&j_idx| {
            let j = VarId(j_idx);
            debug_assert!(
                !sink.is_fixed(j_idx as usize),
                "unfixed list holds a fixed column"
            );
            let m_ub = magnitude_ub(j, rc);
            // `m_ub` bounds every reduced cost of `j` from above, so a filter
            // rejection settles the column outright. Only the survivors pay for
            // the exact scalar comparison — and `rc_fix_magnitude` is itself one
            // of `rc0`/`rc1` (or their max), so `!fixable(m)` then proves neither
            // side fixes in one comparison instead of `rc_fix_candidate`'s two.
            if !test.rejects(m_ub) {
                let m = rc_fix_magnitude(j, rc, crisp);
                if test.fixable(m)
                    && let Some(v) = rc_fix_candidate(j, rc, &test, crisp)
                {
                    sink.record(j, v);
                    return false;
                }
            }
            if m_ub > bound_ub {
                bound_ub = m_ub;
            }
            true
        });
        self.bound_ub = bound_ub;
    }
}

/// Reduced-cost-fixing certificate group: the consistent dual that justified one
/// batch of rc-fixings.
///
/// The dual multipliers `slack` are the certificate's primary data — `δ_∅` and
/// every reduced cost are projections of *this one* dual (over the folded LP),
/// so a stored `rc`/`δ_∅` pair would be vacuous (it cannot prove either value is
/// correct), whereas the multipliers re-derive both consistently and are exactly
/// what a downstream proof (`veripb` `pol` line) consumes. Each `(j, v)` in
/// `fixed` is certified by `δ_∅(slack) + rc_{¬v}(j; slack) ≥ ub`.
pub struct RcFixGroup {
    /// `rc_slack[i]` for every constraint, snapshotted live at fixing time, while
    /// `rc` was the consistent dual that produced these fixings.
    slack: Vec<ActiveScalar>,
    /// Multipliers of unit rows derived before this group. Entries for variables
    /// that were not fixed yet are `None`.
    unit: Vec<Option<(bool, ActiveScalar)>>,
    /// `rc_fixed.len()` *before* this group's fixings: the rc-fixed prefix whose
    /// BC closure is the folded LP the group's bound is proven against.
    prefix_len: usize,
    /// The rc-fixings this group's dual justifies.
    fixed: Vec<(VarId, bool)>,
}

impl RcFixGroup {
    /// Length of the multiplier vector (one entry per constraint).
    pub fn num_multipliers(&self) -> usize {
        self.slack.len()
    }

    /// The dual multiplier `rc_slack[constraint]` of the dual that justified this
    /// group's fixings, as an exact rational. This is the linear-combination
    /// coefficient a downstream `veripb` `pol` line multiplies constraint
    /// `constraint` by.
    ///
    /// A group retained from an earlier solve has one entry per row of the model
    /// as it then stood, so a row added since is priced at zero: the group's
    /// derivation did not use it, and a dual feasible for a model stays feasible
    /// when a row enters at multiplier zero.
    pub fn multiplier(&self, constraint: usize) -> Rational {
        self.slack.get(constraint).copied().map_or_else(rzero, to_r)
    }

    pub fn unit_multiplier(&self, var: VarId) -> Option<Rational> {
        self.unit
            .get(var.0 as usize)
            .copied()
            .flatten()
            .map(|(_, multiplier)| to_r(multiplier))
    }

    pub fn unit_multiplier_for(&self, var: VarId, value: bool) -> Option<Rational> {
        self.unit
            .get(var.0 as usize)
            .copied()
            .flatten()
            .filter(|&(fixed, _)| fixed == value)
            .map(|(_, multiplier)| to_r(multiplier))
    }

    /// The rc-fixings this group certifies, `(VarId, forced value)`.
    pub fn fixings(&self) -> &[(VarId, bool)] {
        &self.fixed
    }

    /// `rc_fixed.len()` before this group's fixings: the rc-fixed prefix whose BC
    /// closure is the folded LP this group's bound is stated over.
    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }
}

/// Accumulates [`RcFixGroup`]s during a solve, one per fixing event.
///
/// Disabled by default: when `enabled` is false `record` is a no-op with no
/// allocation, so the perf-measured solve path is untouched. Enabled only when
/// certificate collection / dual verification is requested.
/// The parts a [`CertLog`] yields when consumed: the reduced-cost-fixing groups,
/// the interleaved BC-forced closure literals, and the Farkas dual-ray of an
/// elementary-projection infeasibility (if the solve stopped on one).
pub type CertParts = (
    Vec<RcFixGroup>,
    Vec<(VarId, bool, usize)>,
    Option<Vec<Rational>>,
);

pub struct CertLog {
    enabled: bool,
    groups: Vec<RcFixGroup>,
    /// Highwater mark of `rc_fixed.len()` already attributed to a group.
    recorded_len: usize,
    initial_prefix: usize,
    /// BC-forced closure literals in discovery order, each tagged with the
    /// rc-fixed prefix length at which it became forced (0 = forced by the rows
    /// alone). Transferred from [`RootClosureCache`] at the end of the solve.
    /// The prooflog emitter and [`verify_rc_fix_certificate`] consume this to
    /// interleave `rup` BC units between the rc-fixing groups without re-running
    /// bound-consistency propagation.
    bc_forced: Vec<(VarId, bool, usize)>,
    /// A Farkas dual-ray captured when a solve stops on an elementary-projection
    /// (LP) conflict: the signed per-row multiplier for every constraint, in the
    /// convention the emitter prices with (a positive multiplier selects the
    /// `>=` row, a negative one the `<=` row). `None` for a bound-consistency
    /// conflict (which terminates with a `rup` refutation) or a feasible solve.
    /// Populated only when `enabled`.
    farkas_ray: Option<Vec<Rational>>,
}

impl CertLog {
    pub fn new(enabled: bool) -> Self {
        Self::with_recorded_prefix(enabled, 0)
    }

    pub fn with_recorded_prefix(enabled: bool, recorded_len: usize) -> Self {
        Self {
            enabled,
            groups: Vec::new(),
            recorded_len,
            initial_prefix: recorded_len,
            bc_forced: Vec::new(),
            farkas_ray: None,
        }
    }

    /// The collected certificate groups, in solve order.
    pub fn groups(&self) -> &[RcFixGroup] {
        &self.groups
    }

    /// The BC-forced closure literals interleaved with the groups (see the field
    /// doc). Each `(var, value, prefix)` is emitted as a `rup` unit before the
    /// first group whose `prefix_len() >= prefix`.
    pub fn bc_forced(&self) -> &[(VarId, bool, usize)] {
        &self.bc_forced
    }

    /// Consume the log, yielding its certificate groups, interleaved BC-forced
    /// literals, and the Farkas dual-ray (present only for an elementary-projection
    /// infeasibility).
    pub fn into_parts(self) -> CertParts {
        (self.groups, self.bc_forced, self.farkas_ray)
    }

    /// Record the Farkas dual-ray of an elementary-projection (LP) conflict from
    /// the transient conflict direction that `compute_step_size` reported
    /// infeasible. The emitter prices each constraint's `>=`/`<=` row by the
    /// signed multiplier `eq_weight(i) − slack_coeff(i)`: at infeasibility no
    /// hard cap bounds the step, so every inequality's `slack_coeff` is `≤ 0`,
    /// making `−slack_coeff(i) ≥ 0` a valid Farkas multiplier on the `>=` row;
    /// an equality's signed `eq_weight` selects the row matching its sign. No-op
    /// when disabled.
    fn record_farkas_ray(&mut self, dir: &Direction, nc: usize) {
        if !self.enabled {
            return;
        }
        let ray = (0..nc)
            .map(|i| {
                let c = ConstraintId(i as u32);
                to_r(dir.eq_weight(c)) - to_r(dir.slack_coeff(c))
            })
            .collect();
        self.farkas_ray = Some(ray);
    }

    /// Snapshot the live dual `rc` as the certificate for the fixings appended to
    /// `rc_fixed` since the last call. No-op when disabled or when no new fixings
    /// were made.
    ///
    /// **Must be called while `rc` is a consistent dual** — `δ_∅`, the slacks, and
    /// the just-fixed variables' reduced costs all in sync — i.e. immediately at
    /// the fixing site, before any further EPT mutates the dual.
    fn record(&mut self, rc: &mut ReducedCosts, nc: usize, rc_fixed: &[(VarId, bool)]) {
        if rc_fixed.len() <= self.recorded_len {
            return;
        }
        for &(j, value) in &rc_fixed[self.recorded_len..] {
            rc.materialize_fixing(j, value);
        }
        if !self.enabled {
            self.recorded_len = rc_fixed.len();
            return;
        }
        let slack = (0..nc)
            .map(|i| rc.rc_slack(ConstraintId(i as u32)))
            .collect();
        let unit = (0..rc.num_vars())
            .map(|j| {
                let var = VarId(j as u32);
                rc.fixed_value(var).zip(rc.unit_multiplier(var))
            })
            .collect();
        self.groups.push(RcFixGroup {
            slack,
            unit,
            prefix_len: self.recorded_len,
            fixed: rc_fixed[self.recorded_len..].to_vec(),
        });
        self.recorded_len = rc_fixed.len();
    }
}

/// Recompute the bound-consistency (BC) closure of the `rc_fixed` set from an
/// empty state: seed every fixed variable, enqueue all constraints, and
/// propagate bound consistency to a fixpoint. Returns the conflict (→ prune) if
/// the fixed set is bound-inconsistent. See [`extend_BC_closure`] for the
/// incremental counterpart used when `rc_fixed` only grows.
#[allow(non_snake_case)] // BC = bound consistency
#[allow(clippy::too_many_arguments)]
fn rebuild_BC_closure(
    problem: &Problem<'_>,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed: &[(VarId, bool)],
    trail: &mut Trail,
    slack: &mut ConstraintSlack,
    queue: &mut PropQueue,
    propagation_buffers: &mut PropagationBuffers,
    pure_lp: bool,
    groups: &mut Propagators,
) -> Option<(ConstraintId, ConflictKind)> {
    crate::trace_scope!("bc_closure_rebuild");
    // Charged before the pure-LP return below, which happens after the reset:
    // the copies are performed either way.
    let nc = problem.matrix.num_constraints() as u64;
    {
        crate::trace_scope!("bc_rebuild_reset");
        charge_span!(
            ticks,
            BC_REBUILD_RESET_ALPHA * nc,
            "bc_rebuild_reset",
            items = nc
        );
        trail.clear();
        slack.reset_to_empty();
        queue.clear();
        groups.begin_root(false, queue);
    }

    // Pure-LP mode: build no closure at all. Skipping bound-consistency propagation
    // leaves the trail empty (so `crisp_set` stays empty and `root_len` = 0, which
    // makes the CA wall 0 and folds nothing), and nothing is banked. δ_∅ then moves
    // only by EPT/FOIC dual ascent and stays a pure LP-dual bound (≤ LP_opt). BC
    // infeasibility detection is forgone — a pure LP solve reports LP feasibility.
    if pure_lp {
        return None;
    }

    for &(j, v) in rc_fixed {
        trail.push_virtual(j, v);
        // One pass over the column: every row is enqueued unconditionally below,
        // so unlike the propagation path there is no second walk to re-enqueue.
        let degree = problem.var_index.degree(j);
        charge_span!(
            ticks,
            FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = degree
        );
        slack.on_fix(problem.var_index, j, v);
    }
    {
        crate::trace_scope!("bc_rebuild_enqueue");
        charge_span!(
            ticks,
            BC_REBUILD_ENQUEUE_ALPHA * nc,
            "bc_rebuild_enqueue",
            items = nc
        );
        for c_idx in 0..problem.matrix.num_constraints() {
            let c_id = ConstraintId(c_idx as u32);
            // A row a group propagator owns is empty in the working matrix; its
            // propagator handles it below.
            if !groups.is_owned(c_id) {
                enqueue_bc(queue, c_id);
            }
        }
    }
    groups.begin_root(true, queue);

    propagate_BC_to_fixpoint(
        problem,
        rc,
        ticks,
        trail,
        slack,
        queue,
        propagation_buffers,
        groups,
    )
}

/// Incrementally extend an existing BC closure (computed by
/// [`rebuild_BC_closure`]) with `new_fixings`, the variables appended to
/// `rc_fixed` since the closure was last (re)built. Because `rc_fixed` only ever
/// grows and BC propagation is monotone, the existing closure remains valid: we
/// seed only the new fixings, enqueue only the constraints that contain them,
/// and propagate the resulting cascade. The slack fixpoint is order-independent,
/// so the slack state is identical to a full rebuild; the new fixings land at
/// the top of the trail, above the previously-propagated literals.
///
/// A new fixing may already be on the trail if BC propagation forced it as part
/// of the existing closure: if it agrees, we skip it (slack already reflects it);
/// if it disagrees, the fixed set is infeasible (no solution with cost < ub) and
/// we report a conflict to prune.
#[allow(non_snake_case)] // BC = bound consistency
#[allow(clippy::too_many_arguments)]
fn extend_BC_closure(
    problem: &Problem<'_>,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    new_fixings: &[(VarId, bool)],
    trail: &mut Trail,
    slack: &mut ConstraintSlack,
    queue: &mut PropQueue,
    propagation_buffers: &mut PropagationBuffers,
    groups: &mut Propagators,
) -> Option<(ConstraintId, ConflictKind)> {
    crate::trace_scope!("bc_closure_extend");
    queue.clear();
    groups.begin_root(false, queue);

    for &(j, v) in new_fixings {
        match trail.value(j) {
            None => {
                trail.push_virtual(j, v);
                // Two passes over the column: slack patch, then enqueue.
                let degree = problem.var_index.degree(j);
                charge_span!(
                    ticks,
                    2 * FIX_COLUMN_ALPHA * degree,
                    "fix_column_update",
                    items = 2 * degree
                );
                slack.on_fix(problem.var_index, j, v);
                for c_id in problem.var_index.constraints_of(j) {
                    enqueue_bc(queue, c_id);
                }
                groups.notify_fix(j, v, queue);
            }
            Some(existing) if existing == v => {
                // Already forced to the same value by the existing closure; the
                // slack already accounts for it. Nothing to do.
            }
            Some(_) => {
                // The closure forced the opposite value: the fixed set is
                // bound-inconsistent → prune. Report the reason constraint
                // (the row that forced the opposite assignment).
                let c = match trail.reason(j) {
                    Reason::Propagated { constraint, .. } => constraint,
                    // A new fixing cannot already be Virtual: only rc-fixed vars
                    // are Virtual in the closure, and `rc_fixed_set` prevents a
                    // variable from being rc-fixed twice.
                    Reason::Virtual => {
                        debug_assert!(false, "new fixing already Virtual on trail");
                        ConstraintId(0)
                    }
                };
                return Some((c, ConflictKind::Undershoot));
            }
        }
    }

    propagate_BC_to_fixpoint(
        problem,
        rc,
        ticks,
        trail,
        slack,
        queue,
        propagation_buffers,
        groups,
    )
}

/// Drain `queue`, propagating bound consistency over `trail`/`slack` to a
/// fixpoint. Returns the first conflict encountered, if any.
/// The rows the other families own are propagated by them, at their levels of
/// the queue.
#[allow(non_snake_case)] // BC = bound consistency
#[allow(clippy::too_many_arguments)]
fn propagate_BC_to_fixpoint(
    problem: &Problem<'_>,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    trail: &mut Trail,
    slack: &mut ConstraintSlack,
    queue: &mut PropQueue,
    propagation_buffers: &mut PropagationBuffers,
    groups: &mut Propagators,
) -> Option<(ConstraintId, ConflictKind)> {
    while let Some(p) = queue.dequeue() {
        if !groups.is_row_prop(p) {
            let (families, watches) = groups.split();
            let mut io = Io {
                trail,
                slack,
                var_index: problem.var_index,
                queue,
                rc,
                ticks,
                watches,
                le_allowance: &[],
                family: 0,
            };
            if let Some(conflict) = families.propagate(p, &mut io) {
                return Some(conflict);
            }
            continue;
        }
        let (c_id, part) = row_prop(p);
        let RowPart::Bound(side) = part else {
            unreachable!("the root closure runs bound consistency only");
        };
        let mut ctx = PropagationContext {
            problem,
            trail,
            slack,
            rc,
            theta: None,
            knapsack: true,
            ticks,
            groups: Some(groups),
            le_allowance: &[],
        };
        match propagate_bounds_side(c_id, side, &mut ctx, propagation_buffers, queue) {
            PropResult::Ok => {}
            PropResult::Conflict { constraint, kind } => return Some((constraint, kind)),
        }
    }
    groups.check_root_closure(trail, rc);
    None
}

/// Bank the reduced cost of the BC-forced literals in `trail[from..]` into
/// `delta_zero` (see [`ReducedCosts::bank_forced_value`]).
///
/// A literal the closure *propagated* (reason `Propagated`, as opposed to an
/// rc-fixed `Virtual` seed) holds in every remaining solution, so the cost of
/// its forced value is paid unconditionally — the same integer-lift bank the
/// priced path applies when a forcing is discovered through a virtual-phase
/// conflict. Without this, a variable the closure captures directly (now that
/// bound consistency reaches each row's fixpoint) would never have its
/// cost banked, and the bound would stall at the LP relaxation. rc-fixed seeds
/// are skipped: they are fixed by `obj < ub`, not a constraint, and keep their
/// bound contribution in their own rc.
fn bank_closure_forcings(trail: &Trail, from: usize, rc: &mut ReducedCosts) {
    crate::trace_scope!("bank_closure_forcings");
    for (j, v) in trail.entries_from(from) {
        if !matches!(trail.reason(j), Reason::Propagated { .. }) {
            continue;
        }
        let banked = rc.bank_forced_value(j, v);
        if banked > azero() {
            crate::debug_eprintln!(
                "[BC-BANK] x{}={} banks {} (delta_zero -> {})",
                j.0,
                v as u8,
                banked,
                rc.delta_zero()
            );
        }
    }
}

#[derive(Clone, Copy)]
struct ReplayEntry {
    var: VarId,
    value: bool,
    constraint: ConstraintId,
    kind: PropagationKind,
    antecedent_end: u32,
}

const REPLAY_UNPRODUCTIVE_LIMIT: u64 = 256;

/// Re-run the productive propagator calls from the previous projection
/// iteration. The saved trail is only a scheduling hint: every retained or new
/// assignment is produced again by a sound propagator under the current state.
/// A changed batch does not invalidate later calls in the trace. Replay stops
/// only after 256 consecutive calls produce no assignment, or after exhausting
/// the saved trace; ordinary FIFO propagation then continues from the queues.
#[allow(clippy::too_many_arguments)]
fn replay_productive_propagators(
    replay: &[ReplayEntry],
    problem: &Problem<'_>,
    trail: &mut Trail,
    slack: &mut ConstraintSlack,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    le_allowance: &[i64],
    knapsack_propagation: bool,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
    stats: &mut VacStats,
    groups: &mut Propagators,
) -> Option<(ConstraintId, ConflictKind)> {
    crate::trace_scope!("replay");
    stats.replay_attempts += 1;
    let mut cursor = 0;
    let mut unproductive_streak = 0u64;
    while cursor < replay.len() {
        let first = replay[cursor];
        let mut batch_end = cursor + 1;
        while batch_end < replay.len() {
            let entry = replay[batch_end];
            if entry.constraint != first.constraint
                || entry.kind != first.kind
                || entry.antecedent_end != first.antecedent_end
            {
                break;
            }
            batch_end += 1;
        }
        charge_span!(
            ticks,
            (batch_end - cursor) as u64 * REPLAY_ALPHA + REPLAY_BETA,
            "replay_batch",
            items = (batch_end - cursor) as u64
        );

        let mut complete = true;
        let mut matched_before = 0usize;
        for entry in &replay[cursor..batch_end] {
            match trail.value(entry.var) {
                Some(value) if value == entry.value => matched_before += 1,
                Some(_) => complete = false,
                None => complete = false,
            }
        }
        if complete {
            stats.replay_reproduced_batches += 1;
            stats.replay_reproduced_literals += (batch_end - cursor) as u64;
            cursor = batch_end;
            continue;
        }

        let c_id = first.constraint;
        let trail_len_before = trail.len();
        stats.replay_calls += 1;
        let result = match first.kind {
            PropagationKind::Bound => {
                // The batch came from one side; which one is not recorded, so
                // both run, each as its own call.
                cancel_bc(queue, c_id);
                let mut ctx = PropagationContext {
                    problem,
                    trail,
                    slack,
                    rc,
                    theta: Some(theta),
                    knapsack: knapsack_propagation,
                    ticks,
                    groups: Some(groups),
                    le_allowance,
                };
                let result =
                    propagate_bounds_split_with_buffers(c_id, Side::Ge, &mut ctx, buffers, queue);
                if result == PropResult::Ok
                    && crate::propagation::le_allowance(problem.matrix, le_allowance, c_id)
                        .is_some()
                {
                    queue.cancel(bc_prop(c_id, Side::Le));
                    propagate_bounds_split_with_buffers(c_id, Side::Le, &mut ctx, buffers, queue)
                } else {
                    result
                }
            }
            PropagationKind::Knapsack => {
                // The optimized split knapsack propagator assumes the complete
                // bound queue is empty. Guided replay deliberately runs useful
                // calls early, so use the combined propagator, which establishes
                // this row's bound consistency before solving its knapsack LP.
                cancel_bc(queue, c_id);
                queue.cancel(knapsack_prop(c_id));
                let mut ctx = PropagationContext {
                    problem,
                    trail,
                    slack,
                    rc,
                    theta: Some(theta),
                    knapsack: knapsack_propagation,
                    ticks,
                    groups: Some(groups),
                    le_allowance,
                };
                propagate_constraint_with_buffers(c_id, &mut ctx, buffers, queue)
            }
            PropagationKind::Family { family, rule, data } => {
                let (families, watches) = groups.split();
                let mut io = Io {
                    trail,
                    slack,
                    var_index: problem.var_index,
                    queue,
                    rc,
                    ticks,
                    watches,
                    le_allowance,
                    family,
                };
                match families.replay(c_id, family, rule, data, &mut io) {
                    None => PropResult::Ok,
                    Some((constraint, kind)) => PropResult::Conflict { constraint, kind },
                }
            }
        };
        if let PropResult::Conflict { constraint, kind } = result {
            stats.replay_conflicts += 1;
            return Some((constraint, kind));
        }

        let added = trail.len().saturating_sub(trail_len_before);
        let reproduced = !replay[cursor..batch_end]
            .iter()
            .any(|entry| trail.value(entry.var) != Some(entry.value));
        if reproduced {
            stats.replay_reproduced_batches += 1;
            stats.replay_reproduced_literals += (batch_end - cursor) as u64;
        } else {
            stats.replay_failures += 1;
        }
        let matched_after = replay[cursor..batch_end]
            .iter()
            .filter(|entry| trail.value(entry.var) == Some(entry.value))
            .count();
        stats.replay_extra_literals +=
            added.saturating_sub(matched_after.saturating_sub(matched_before)) as u64;

        if added > 0 {
            stats.replay_productive_calls += 1;
            unproductive_streak = 0;
        } else {
            stats.replay_unproductive_calls += 1;
            unproductive_streak += 1;
            stats.replay_longest_unproductive_streak = stats
                .replay_longest_unproductive_streak
                .max(unproductive_streak);
        }
        if unproductive_streak >= REPLAY_UNPRODUCTIVE_LIMIT {
            return None;
        }
        cursor = batch_end;
    }
    None
}

/// The root closure's slack, with each row's range taken from it when the
/// closure last moved. Fixing a variable only narrows a row's range, so
/// comparing ranges reads one cold array where comparing both sides reads two.
#[derive(Clone, Copy)]
struct RootSlack<'a> {
    slack: &'a ConstraintSlack,
    range: &'a [i64],
}

impl RootSlack<'_> {
    /// Whether only root-closure literals are fixed in `c` under `slack`.
    #[inline]
    fn matches(&self, slack: &ConstraintSlack, c: ConstraintId) -> bool {
        let matches = slack.lhs_range(c) == self.range[c.0 as usize];
        debug_assert_eq!(
            matches,
            slack.lhs_max(c) == self.slack.lhs_max(c) && slack.lhs_min(c) == self.slack.lhs_min(c)
        );
        matches
    }
}

/// Offer the rows the enqueue scan left for their knapsack alone, once the
/// pass has drained its queue without a conflict, and empty the list. A free
/// literal that alone covers a row proves its knapsack inert in O(1), without a
/// queue trip. The proof holds at any theta, but only for the state it was
/// read in: a row is marked quiet only while its slack is the root slack, as
/// propagation in this pass may have fixed some of its variables.
#[allow(clippy::too_many_arguments)]
fn offer_knapsacks(
    offers: &mut Vec<ConstraintId>,
    fmatrix: &ConstraintMatrix,
    slack: &ConstraintSlack,
    root: RootSlack<'_>,
    rc: &ReducedCosts,
    trail: &Trail,
    buffers: &PropagationBuffers,
    quiet: &mut QuietRows,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) {
    if offers.is_empty() {
        return;
    }
    crate::trace_scope!("knapsack_offers");
    let witnessed = offers.len() as u64;
    for c_id in offers.drain(..) {
        if knapsack_offer_is_pointless(c_id, fmatrix, slack, rc, trail, buffers) {
            if root.matches(slack, c_id) {
                quiet.mark_knapsack(c_id);
            }
        } else {
            enqueue_knapsack(queue, c_id);
        }
    }
    charge_span!(
        ticks,
        witnessed * ENQUEUE_WITNESS_ALPHA,
        "knapsack_offers",
        items = witnessed
    );
}

const BLOCK_BITS: usize = fixedbitset::Block::BITS as usize;

/// Call `f` on every set bit of `word`, whose bit 0 is index `base`, in
/// ascending order.
#[inline]
fn for_each_bit(mut word: fixedbitset::Block, base: usize, mut f: impl FnMut(usize)) {
    while word != 0 {
        f(base + word.trailing_zeros() as usize);
        word &= word - 1;
    }
}

/// Rows known to propagate nothing with only root-closure literals fixed in
/// them (indexed by `ConstraintId`). `knapsack` empties when the closure grows
/// or the seed base is invalidated, and loses a row when a projection changes
/// a reduced cost or the multiplier in it; `bc` empties only when the closure
/// grows, as bound consistency reads no reduced cost and no theta. Neither
/// is cleared by a theta change: a row enters `knapsack` only when its
/// knapsack is inert at every theta.
struct QuietRows {
    /// Rows whose knapsack, with no virtual seed in the row, forces nothing
    /// and raises no conflict at any theta.
    knapsack: StampSet<u32>,
    /// Rows whose bound consistency forces nothing. Bound consistency reads
    /// only bounds, so a projection does not wake these: a row in this set but
    /// not knapsack-quiet is scheduled for its knapsack alone.
    bc: StampSet<u32>,
    /// Rows the enqueue scan must visit, apart from the seeded rows and
    /// `le_rows`: a superset of the rows not quiet in both senses. A row
    /// enters when it may have stopped being quiet (a wake, an emptied set, a
    /// new row) and leaves when the scan
    /// visits it and finds it quiet, so the scan's cost follows the rows that
    /// need work rather than the instance.
    pending: FixedBitSet,
    /// Rows with a `≤` side inside the current theta level, scheduled every
    /// pass.
    le_rows: FixedBitSet,
    /// Whether the enqueue scan skips the rows these sets call quiet
    /// ([`PropagationOptions::quiet_rows`]). The sets are kept either way, so
    /// with it off debug builds check that a row they call quiet deduces
    /// nothing when it runs.
    enabled: bool,
    /// Whether the knapsack step runs ([`PropagationOptions::knapsack`]).
    /// With it off every row's knapsack is quiet, and a projection, which
    /// wakes only knapsacks, has nothing to wake.
    knapsack_runs: bool,
}

impl QuietRows {
    fn new(nc: usize) -> Self {
        Self {
            knapsack: StampSet::new(nc),
            bc: StampSet::new(nc),
            pending: {
                let mut all = FixedBitSet::with_capacity(nc);
                all.insert_range(..);
                all
            },
            le_rows: FixedBitSet::with_capacity(nc),
            enabled: true,
            knapsack_runs: true,
        }
    }

    fn resize(&mut self, nc: usize) {
        self.knapsack.resize(nc);
        self.bc.resize(nc);
        let old = self.pending.len();
        self.pending.grow(nc);
        self.pending.insert_range(old..);
        self.le_rows.grow(nc);
    }

    fn mark_knapsack(&mut self, c: ConstraintId) {
        self.knapsack.insert(c.0 as usize);
    }

    fn wake_knapsack(&mut self, c: ConstraintId) {
        self.knapsack.remove(c.0 as usize);
        self.pending.insert(c.0 as usize);
    }

    fn clear_knapsack(&mut self) {
        self.knapsack.clear();
        self.pending.insert_range(..);
    }

    fn clear_bc(&mut self) {
        self.bc.clear();
        self.pending.insert_range(..);
    }

    /// Whether row `c`'s knapsack is known to do nothing.
    #[inline]
    fn knapsack_quiet(&self, c: usize) -> bool {
        self.knapsack.contains(c)
    }
}

struct RootClosureCache {
    root_trail: Trail,
    trail: Trail,
    /// Incremental slack snapshot for `root_trail` (rebuilt with the closure).
    root_slack: ConstraintSlack,
    /// Working slack, kept in sync with `trail`. Propagated suffixes are rolled
    /// back incrementally on ordinary iterations; root/theta rebuilds restore a
    /// dense snapshot.
    slack: ConstraintSlack,
    queue: PropQueue,
    propagation_buffers: PropagationBuffers,
    valid: bool,
    rc_fixed_len: usize,
    root_len: usize,
    /// End of the persistent `[root | virtual assignments]` trail prefix.
    virtual_end: usize,
    /// Whether working slack was restored from the already-patched virtual
    /// snapshot on the current restart.
    slack_matches_vbase: bool,

    // ── Incremental virtual-phase base (§2.1) ─────────────────────────────────
    // The virtual seed set (root closure + variables fixed by the virtual phase)
    // is stable across inner-loop iterations except for the variables an EPT step
    // dirties. Rather than rescan all `nv` variables and re-`on_fix` every seed on
    // each iteration, we maintain the seeded slack snapshot and the per-variable
    // seed decisions, rebuilding once per theta level and patching only dirty
    // variables after each step.
    /// Per-variable virtual seed decision: 0 = none, 1 = fixed to 1, 2 = fixed to 0.
    seed_value: Vec<i8>,
    /// Virtual decisions changed by the previous projection and awaiting a
    /// sparse update of the persistent working-trail segment.
    virtual_changes: Vec<VarId>,
    /// The decisions the last patch changed, with their previous value, for the
    /// group propagators' base.
    group_changes: Vec<(VarId, i8)>,
    /// `root_slack` with every current virtual seed applied. Used for rebuilds
    /// and the large-suffix dense fallback instead of replaying every seed.
    vbase_slack: ConstraintSlack,
    /// The folded rows holding a virtual seed. Kept with the seed base, so
    /// the enqueue scan reads the seeded rows instead of walking the seeds'
    /// columns every pass. Every seed narrows its rows' activity range, so a
    /// row is seeded exactly when its range in `vbase_slack` is narrower than
    /// in `root_slack`; that comparison, not a count, keeps the set.
    seeded_rows: FixedBitSet,
    /// `root_slack.lhs_range` per folded row, taken when the root closure
    /// moves. After a call that forces nothing, the propagation loop compares
    /// the row's range with this one cold read, where both sides of the root
    /// slack would cost two.
    root_range: Vec<i64>,
    /// Whether `seed_value` / `vbase_slack` are valid for the current theta/root.
    vbase_valid: bool,
    /// Theta the seed base was built for; a change forces a full rebuild.
    vbase_theta: Option<ActiveScalar>,
    /// Root epoch (`rc_fixed_len`) the seed base was built for.
    vbase_rc_fixed_len: usize,
    /// The slack counterpart of `seed_value`: how far each inequality row may
    /// exceed its right-hand side at the current theta, or [`NO_LE_SIDE`]
    /// (see [`PropagationContext::le_allowance`]). Rebuilt with the seed base
    /// and patched for the rows whose multiplier a step changed.
    le_allowance: Vec<i64>,
    /// Static per row: the most an inequality row's left-hand side can exceed
    /// its right-hand side, `sum_j max(a_j, 0) - b`. An allowance this large
    /// leaves the `≤` side nothing to rule out. `i64::MIN` for rows that never
    /// get a `≤` side: equalities, and rows a group propagator owns.
    le_span: Vec<i64>,
    /// Every `≤` side is switched off until theta next changes, because a
    /// conflict through one yielded no improving direction (see the abort
    /// handling in [`vac_with_stats`]).
    le_suppressed: bool,
    /// Pure-LP mode: build no BC closure (see `rebuild_BC_closure`), so the solve
    /// runs on the raw LP relaxation with an empty crisp set and wall 0.
    pure_lp: bool,
    /// Rows joined the matrix during the run (§9.5): the next pass refolds the
    /// working matrix and rebuilds every slack.
    rows_added: bool,

    // ── Permanent constraint fold behind the wall (§2.2) ──────────────────────
    // The below-wall crisp closure (rc-fixed ∪ BC-forced) is permanent, so we
    // fold its variables out of a *working* copy of the matrix once per geometric
    // epoch. The propagation gather (`fill_knapsack_vars`, the bound-consistency
    // forcing scans, the incremental slack) reads this folded matrix/CSC instead
    // of the original; conflict analysis / EPT / F∅IC / verify_dual keep reading
    // the original (they reconstruct directions/duals against the original rows).
    /// Working matrix with all below-wall-fixed vars folded out. ConstraintId
    /// indexing is **stable**: fully-fixed rows become empty, never renumbered
    /// (trail reasons store the original `ConstraintId`).
    folded_matrix: ConstraintMatrix,
    /// CSC of `folded_matrix`. Folded-out (crisp) vars have empty columns; the
    /// still-unfixed vars keep the identical column they have in the original.
    folded_csc: VariableIndex,
    /// Number of crisp members baked into `folded_matrix` (the fold epoch).
    /// Equal to `root_len` at the last refold; the geometric trigger refolds
    /// once `root_len` reaches `2×` this.
    folded_len: usize,
    /// Rows known to propagate nothing at the root closure; see [`QuietRows`].
    quiet: QuietRows,
    /// Geometric-fold floor: refold once the closure reaches `2×` the last-folded
    /// size, but never below this many members (avoids churning tiny early
    /// folds). `usize::MAX` disables folding entirely (the working matrix stays an
    /// identity copy of the original) — used by the fold-on/fold-off differential
    /// test and available as a tuning knob.
    fold_min: usize,

    // ── Proof-log BC-forced literal log (proof/verify only) ───────────────────
    /// When set, every BC-forced (`Propagated`) closure literal is logged in
    /// discovery order, tagged with the rc-fixed *prefix length* at which it
    /// became forced (0 = forced by the rows alone). The prooflog emitter and the
    /// certificate verifier consume this to interleave `rup` BC units between
    /// rc-fixing groups **without re-running propagation** — the closure is a
    /// consumed solver fact, per VERIPB.md. Off (empty, zero cost) on normal
    /// solves.
    collect_bc: bool,
    bc_log: Vec<(VarId, bool, usize)>,
    /// Dedup marker (indexed by `VarId`): whether a variable is already in
    /// `bc_log`, so the same forced literal is logged once at its earliest prefix.
    bc_logged: Vec<bool>,
}

/// Default geometric-fold floor (see [`RootClosureCache::fold_min`]).
pub const DEFAULT_FOLD_MIN: usize = 64;

/// Default convergence tolerance, `2^-20`.
///
/// Two things are measured against it: the variable-fixing threshold theta,
/// which stops the loop once it falls this low, and the bound gained by a theta
/// level, which stops the loop once a level gains no more than this.
///
/// A power of two rather than a round decimal, so the value is exact in both
/// scalar backends. It is also far below the granularity that can matter: the
/// bound is consumed as `ceil(delta_zero)`, so refining it by `2^-20` cannot
/// change what a caller sees unless it crosses an integer, and a level gaining
/// that little is not about to cross one.
pub const DEFAULT_TOLERANCE: Rational = Rational::new_raw(1, 1 << 20);

/// Rerunning the theta schedule from its initial level once a run of it ends.
///
/// Lowering theta leaves the coarse levels behind, but the dual moves made at
/// the fine levels can open new progress at the coarse ones. A restart runs the
/// schedule again from the top, and repeats while each run raises the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartOptions {
    /// Restart only after a run that raised the bound by more than this.
    /// `None` uses the convergence tolerance.
    pub min_gain: Option<Rational>,
    /// A restarted run that has used this percentage of the ticks spent
    /// before it without raising the bound is abandoned, and the solve ends.
    pub budget_percent: u32,
    /// The solve ends once it has used this multiple of the ticks the first
    /// run took, however much the restarts are still gaining. `None` lets
    /// restarts continue while each run gains more than `min_gain`.
    pub max_ratio: Option<u32>,
}

/// Default for [`RestartOptions::budget_percent`].
pub const DEFAULT_RESTART_BUDGET_PERCENT: u32 = 30;

/// Default for [`RestartOptions::max_ratio`].
pub const DEFAULT_RESTART_MAX_RATIO: u32 = 5;

/// Default restart policy: on, with the gain measured against the
/// convergence tolerance, a 30% tick budget for each restarted run, and the
/// whole solve capped at 5 times the ticks of the first run.
pub const DEFAULT_RESTART: Option<RestartOptions> = Some(RestartOptions {
    min_gain: None,
    budget_percent: DEFAULT_RESTART_BUDGET_PERCENT,
    max_ratio: Some(DEFAULT_RESTART_MAX_RATIO),
});

/// Default for [`ScheduleOptions::theta_divisor`]: theta halves.
pub const DEFAULT_THETA_DIVISOR: i64 = 2;

/// How the theta schedule descends and when it ends: the factor theta falls
/// by, the convergence tolerance, and whether and how it is rerun from the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleOptions {
    /// A theta level that fixes nothing new is followed by one at
    /// `min(theta / theta_divisor, largest rc below theta)`. A larger divisor
    /// visits fewer levels. Values below 2 are read as 2. With the dyadic
    /// backend a divisor that is not a power of two leaves theta to the rc
    /// jump whenever the quotient is not representable.
    pub theta_divisor: i64,
    /// See [`DEFAULT_TOLERANCE`].
    pub tolerance: Rational,
    /// `None` runs the schedule once.
    pub restart: Option<RestartOptions>,
    /// `None` ends the solve where the restarts end it.
    pub perturb: Option<PerturbOptions>,
}

impl Default for ScheduleOptions {
    fn default() -> Self {
        Self {
            theta_divisor: DEFAULT_THETA_DIVISOR,
            tolerance: DEFAULT_TOLERANCE,
            restart: DEFAULT_RESTART,
            perturb: None,
        }
    }
}

/// How a perturbation moves the dual solution off the fixpoint the restarts
/// ended at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerturbMode {
    /// Halve the multipliers of rows taken in random order, until the bound
    /// has fallen by [`PerturbOptions::loss_ppm`].
    Random,
    /// Round every row multiplier down to a multiple of
    /// `2^-`[`PerturbOptions::grid_bits`], which puts the reduced costs on
    /// the same grid and so shortens their significands.
    Round,
    /// `Round`, then `Random`.
    Both,
}

/// Perturbation on stall: where the restarts would end the solve, keep the
/// dual solution if it is the best so far, move off it by a step that may
/// lower the bound, and run the schedule again from there. The solve reports
/// the best dual solution it reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerturbOptions {
    /// Perturbations per solve.
    pub tries: u32,
    pub mode: PerturbMode,
    /// The random move stops once the bound has fallen by this many parts
    /// per million of `max(|bound|, 1)`.
    pub loss_ppm: u32,
    /// The grid of the rounding move.
    pub grid_bits: u32,
    /// Seed of the random move's row order.
    pub seed: u64,
    /// Perturbation at every theta level: where a level ends, the random move,
    /// each row's multiplier moved by at most theta and the move stopped
    /// once the bound has fallen by this percentage of theta. `None` leaves
    /// the levels alone. Independent of `tries`.
    pub level_loss_pct: Option<u32>,
    /// From the second stall on, move to the midpoint of the dual solution
    /// reached and the best other one instead of perturbing (the move falls
    /// back to perturbation where the two coincide).
    pub average: bool,
}

/// The best dual solution a perturbed solve has reached.
struct BestDual {
    rc: ReducedCosts,
}

/// Keep `rc` as the best dual solution if it is better than `best`.
fn keep_best(best: &mut Option<BestDual>, rc: &ReducedCosts) -> bool {
    if best
        .as_ref()
        .is_some_and(|b| b.rc.delta_zero() >= rc.delta_zero())
    {
        return false;
    }
    *best = Some(BestDual { rc: rc.clone() });
    true
}

/// Put the best dual solution back into `rc` if it is better. Variables
/// fixed since it was kept are fixed in it too, each by the unit row that
/// projects the cost of its other value into the bound: a fixing holds
/// whichever dual solution derived it, so the kept one stays valid and only
/// gains. Rows learned since keep multiplier 0.
fn restore_best(
    best: &Option<BestDual>,
    rc: &mut ReducedCosts,
    rc_fixed: &[(VarId, bool)],
    crisp_set: &[Option<bool>],
) -> bool {
    let Some(b) = best else { return false };
    let mut kept = b.rc.clone();
    let fixed = rc_fixed.iter().copied().chain(
        crisp_set
            .iter()
            .enumerate()
            .filter_map(|(j, v)| v.map(|v| (VarId(j as u32), v))),
    );
    for (j, v) in fixed {
        if kept.fixed_value(j).is_none() {
            kept.bank_forced_value(j, v);
        }
    }
    if kept.delta_zero() <= rc.delta_zero() {
        return false;
    }
    while kept.num_constraints() < rc.num_constraints() {
        kept.push_constraint();
    }
    *rc = kept;
    true
}

/// Replace `rc` by the midpoint of `other` and `rc`. Both are first given
/// every fixing the solve now holds (as in [`restore_best`]), so they are
/// dual solutions of the same problem, and so is their midpoint: the row and
/// unit-row multipliers and the reduced costs are linear in the dual, and an
/// inequality's multiplier stays non-negative. Its bound is at least the mean
/// of the two, and more where a free column's reduced cost has opposite signs
/// in the two: the dual objective counts `-max(s_j, 0)` for a reduced cost
/// `s_j`, which is convex, so the midpoint gains `min(|s_a|, |s_b|) / 2`
/// there. Returns how many columns and rows moved, `None` (and `rc`
/// unchanged) when a value does not fit or the fixings disagree.
fn average_duals(
    other: &ReducedCosts,
    rc: &mut ReducedCosts,
    rc_fixed: &[(VarId, bool)],
    crisp_set: &[Option<bool>],
    ticks: &mut TickCounter,
) -> Option<u64> {
    let fixed = || {
        rc_fixed.iter().copied().chain(
            crisp_set
                .iter()
                .enumerate()
                .filter_map(|(j, v)| v.map(|v| (VarId(j as u32), v))),
        )
    };
    let mut a = other.clone();
    let mut b = rc.clone();
    for (j, v) in fixed() {
        for d in [&mut a, &mut b] {
            if d.fixed_value(j).is_none() {
                d.bank_forced_value(j, v);
            }
        }
    }
    while a.num_constraints() < b.num_constraints() {
        a.push_constraint();
    }
    let (nv, nc) = (b.num_vars(), b.num_constraints());
    let n = (nv + nc) as u64;
    charge_span!(
        ticks,
        PERTURB_AVERAGE_ALPHA * n,
        "perturb_average",
        items = n
    );
    let zero = azero();
    let mid =
        |x: ActiveScalar, y: ActiveScalar| x.checked_div_int(2)?.checked_add(y.checked_div_int(2)?);
    let mut out = b.clone();
    let mut moved = 0u64;
    let mut gap = zero;
    for j in (0..nv).map(|j| VarId(j as u32)) {
        let (fa, fb) = (a.fixed_value(j), b.fixed_value(j));
        if fa.is_some() && fb.is_some() && fa != fb {
            return None;
        }
        let (sa, sb) = (a.rc_signed(j), b.rc_signed(j));
        if sa != sb {
            moved += 1;
        }
        out.set_signed(j, mid(sa, sb)?);
        match fa.or(fb) {
            Some(v) => {
                out.materialize_fixing(j, v);
                let ua = a.unit_multiplier(j).unwrap_or(zero);
                let ub = b.unit_multiplier(j).unwrap_or(zero);
                out.set_unit_multiplier(j, mid(ua, ub)?);
            }
            None if (sa > zero && sb < zero) || (sa < zero && sb > zero) => {
                let (ma, mb) = (a.rc_magnitude(j), b.rc_magnitude(j));
                gap = gap.checked_add(ma.min(mb).checked_div_int(2)?)?;
            }
            None => {}
        }
    }
    for i in (0..nc).map(|i| ConstraintId(i as u32)) {
        let (ya, yb) = (a.rc_slack(i), b.rc_slack(i));
        if ya != yb {
            moved += 1;
        }
        out.set_rc_slack(i, mid(ya, yb)?);
    }
    out.set_delta_zero(mid(a.delta_zero(), b.delta_zero())?.checked_add(gap)?);
    if moved > 0 {
        *rc = out;
    }
    Some(moved)
}

/// `floor(y · 2^bits) / 2^bits`, or `None` if it does not fit.
fn floor_to_grid(y: Rational, bits: u32) -> Option<Rational> {
    let scale = 1i128.checked_shl(bits)?;
    let n = i128::from(*y.numer()).checked_mul(scale)?;
    let q = n.div_euclid(i128::from(*y.denom()));
    Some(Rational::new(
        i64::try_from(q).ok()?,
        i64::try_from(scale).ok()?,
    ))
}

/// Move the dual solution off its fixpoint (see [`PerturbOptions`]). Every
/// row step is an exact projection that may lower the bound, so the result
/// is a dual solution like any other. Returns the rows moved.
#[allow(clippy::too_many_arguments)]
fn perturb_dual(
    opts: &PerturbOptions,
    rng: &mut crate::queue::QueueRng,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    rows: &mut Vec<ConstraintId>,
    ticks: &mut TickCounter,
) -> u64 {
    crate::trace_scope!("perturb");
    let mut moved = 0u64;
    let nc = matrix.num_constraints() as u64;
    charge_span!(ticks, PERTURB_SCAN_ALPHA * nc, "perturb_scan", items = nc);
    rows.clear();
    rows.extend(
        (0..matrix.num_constraints() as u32)
            .map(ConstraintId)
            .filter(|&c| !rc.rc_slack(c).is_zero()),
    );
    if matches!(opts.mode, PerturbMode::Round | PerturbMode::Both) {
        for &c in rows.iter() {
            let y = to_r(rc.rc_slack(c));
            let Some(target) = floor_to_grid(y, opts.grid_bits) else {
                continue;
            };
            let Some(k) = checked_add_wide(target, -y) else {
                continue;
            };
            if k.is_zero() {
                continue;
            }
            let n = matrix.row_len(c) as u64;
            charge_span!(ticks, PERTURB_ROW_ALPHA * n, "perturb_row", items = n);
            if apply_constraint_ept(
                c,
                matrix,
                k,
                rc,
                upper_bound,
                crisp_set,
                rc_fixed_set,
                rc_fixed,
                true,
            ) {
                moved += 1;
            }
        }
    }
    if matches!(opts.mode, PerturbMode::Random | PerturbMode::Both) {
        let start = to_r(rc.delta_zero());
        let scale = if start.abs() > Rational::from(1) {
            start.abs()
        } else {
            Rational::from(1)
        };
        let budget = checked_mul_wide(scale, Rational::new(i64::from(opts.loss_ppm), 1_000_000))
            .unwrap_or(scale);
        moved += perturb_random(
            rng,
            matrix,
            rc,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            rows,
            ticks,
            budget,
            None,
        );
    }
    moved
}

/// The random move of a perturbation: take the rows of `rows` in random
/// order and halve each multiplier, moving it by at most `max_step` when
/// given, until the bound has fallen by `budget`. Returns the rows moved.
#[allow(clippy::too_many_arguments)]
fn perturb_random(
    rng: &mut crate::queue::QueueRng,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    rows: &mut [ConstraintId],
    ticks: &mut TickCounter,
    budget: Rational,
    max_step: Option<Rational>,
) -> u64 {
    let start = to_r(rc.delta_zero());
    let mut moved = 0u64;
    rng.shuffle(rows);
    for &c in rows.iter() {
        let y = to_r(rc.rc_slack(c));
        if y.is_zero() {
            continue;
        }
        // Half a multiplier need not fit `Ratio<i64>` (an odd numerator over
        // a denominator near the limit); such a row is left where it is.
        let Some(half) = checked_mul_wide(-y, Rational::new(1, 2)) else {
            continue;
        };
        let mut k = ActiveScalar::coarsen_step_toward_zero(half);
        if let Some(m) = max_step
            && k.abs() > m
        {
            k = if k < rzero() { -m } else { m };
        }
        if k.is_zero() {
            continue;
        }
        let n = matrix.row_len(c) as u64;
        charge_span!(ticks, PERTURB_ROW_ALPHA * n, "perturb_row", items = n);
        if apply_constraint_ept(
            c,
            matrix,
            k,
            rc,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            true,
        ) {
            moved += 1;
        }
        if checked_add_wide(start, -to_r(rc.delta_zero())).is_none_or(|loss| loss >= budget) {
            break;
        }
    }
    moved
}

/// Largest propagated suffix rolled back through variable incidences.
///
/// Beyond this point, scattered CSC updates lose to copying the three dense
/// slack arrays. `2^16` leaves a wide margin above the small-suffix `problem`
/// workload (about 14k literals per restart) while selecting dense restoration
/// for `judgment-aggregation` (about 740k) in the 2026-07-17 screening.
/// Recalibrate this workload cutoff when propagation behavior changes
/// materially.
const MAX_INCREMENTAL_SLACK_ROLLBACK_LITERALS: usize = 1 << 16;

/// Log the BC-forced (`Propagated`) literals in `root_trail[from..]` into
/// `bc_log` at `prefix` (their forcing rc-fixed prefix length), skipping rc-fixed
/// (`Virtual`) entries and any variable already marked in `bc_logged`. A free
/// function (not a method) so it borrows only these three fields, leaving the
/// caller's `folded_matrix`/`folded_csc` borrow (`folded_problem`) intact.
/// Proof/verify only — call sites gate on `collect_bc`.
fn log_bc_forced(
    root_trail: &Trail,
    bc_log: &mut Vec<(VarId, bool, usize)>,
    bc_logged: &mut [bool],
    from: usize,
    prefix: usize,
) {
    for (j, v) in root_trail.entries_from(from) {
        if matches!(root_trail.reason(j), Reason::Propagated { .. }) && !bc_logged[j.0 as usize] {
            bc_logged[j.0 as usize] = true;
            bc_log.push((j, v, prefix));
        }
    }
}

/// The most row `c`'s left-hand side can exceed its right-hand side, or
/// `i64::MIN` for a row that never gets a `≤` side (see
/// [`RootClosureCache::le_span`]).
fn le_span(matrix: &ConstraintMatrix, c: ConstraintId, groups: &Propagators) -> i64 {
    if matrix.is_equality(c) || groups.is_owned(c) {
        return i64::MIN;
    }
    matrix
        .row(c)
        .try_fold(0i64, |sum, (_, a)| sum.checked_add(a.max(0)))
        .and_then(|max| max.checked_sub(matrix.rhs(c)))
        .unwrap_or(i64::MIN)
}

impl RootClosureCache {
    /// Take in the rows appended to `matrix` since the cache last saw it (rows
    /// learned during the run, §9.5): size the per-row state for them, and
    /// have the next pass refold the working matrix and rebuild every slack.
    /// The root closure stays as it is; the rows join it when it next grows.
    fn add_rows(&mut self, matrix: &ConstraintMatrix, groups: &Propagators) {
        let nc = matrix.num_constraints();
        let old = self.le_allowance.len();
        if nc == old {
            return;
        }
        self.le_span
            .extend((old..nc).map(|i| le_span(matrix, ConstraintId(i as u32), groups)));
        self.le_allowance.resize(nc, NO_LE_SIDE);
        self.quiet.resize(nc);
        self.queue = groups.new_queue();
        self.rows_added = true;
    }

    fn new(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        pure_lp: bool,
        fold_min: usize,
        collect_bc: bool,
        groups: &Propagators,
    ) -> Self {
        // Start with an identity fold (no crisp members): the folded matrix is a
        // structural copy of the original, so every slack built from it equals a
        // slack built from the original. The first refold happens once the
        // closure lands (see `prepare_pass`). Rows a group propagator owns are
        // emptied in every fold: their propagator handles them.
        let mut folded_matrix = ConstraintMatrix::empty();
        folded_matrix.fold_below_wall_masked_into(matrix, &[], groups.owned_rows());
        let folded_csc = build_csc(&folded_matrix, num_vars);
        Self {
            root_trail: Trail::new(num_vars),
            trail: Trail::new(num_vars),
            root_slack: ConstraintSlack::new(&folded_matrix),
            slack: ConstraintSlack::new(&folded_matrix),
            queue: groups.new_queue(),
            propagation_buffers: PropagationBuffers::default(),
            valid: false,
            rc_fixed_len: 0,
            root_len: 0,
            virtual_end: 0,
            slack_matches_vbase: false,
            seed_value: vec![0i8; num_vars],
            virtual_changes: Vec::new(),
            group_changes: Vec::new(),
            vbase_slack: ConstraintSlack::new(&folded_matrix),
            seeded_rows: FixedBitSet::new(),
            root_range: Vec::new(),
            vbase_valid: false,
            vbase_theta: None,
            vbase_rc_fixed_len: usize::MAX,
            le_allowance: vec![NO_LE_SIDE; matrix.num_constraints()],
            le_span: (0..matrix.num_constraints())
                .map(|i| le_span(matrix, ConstraintId(i as u32), groups))
                .collect(),
            le_suppressed: false,
            pure_lp,
            rows_added: false,
            folded_matrix,
            folded_csc,
            folded_len: 0,
            quiet: QuietRows::new(matrix.num_constraints()),
            fold_min,
            collect_bc,
            bc_log: Vec::new(),
            bc_logged: vec![false; num_vars],
        }
    }

    /// Rebuild the root closure if stale, then reset the working trail/slack to
    /// the root. Returns `root_len`. Virtual seeds are applied separately by
    /// [`apply_virtual_seeds`](Self::apply_virtual_seeds).
    ///
    /// `crisp_set` (indexed by `VarId`) is maintained in lock-step with the
    /// closure: every literal in the closure — rc-fixed (`Virtual`) *and*
    /// BC-forced (`Propagated`) — is recorded with its value. It is the full set
    /// of crisp facts conflict analysis treats as a fixed context (folded into
    /// the effective RHS rather than resolved), so the CA `wall` sits at
    /// `root_len` (the top of the closure). Since the closure only grows
    /// monotonically, `crisp_set` is only ever extended: a full rebuild
    /// repopulates it from scratch, an incremental extend appends just the new
    /// literals.
    fn prepare_pass(
        &mut self,
        problem: &Problem<'_>,
        rc: &mut ReducedCosts,
        ticks: &mut TickCounter,
        rc_fixed: &[(VarId, bool)],
        crisp_set: &mut [Option<bool>],
        groups: &mut Propagators,
    ) -> Result<usize, StopReason> {
        crate::trace_scope!("prepare_pass");
        // BC-closure propagation runs on the *folded* working matrix (of the
        // current epoch): the crisp members discovered here are not yet folded
        // (they still have live rows/columns), and the folded rows carry the
        // identical closure residual/lhs bounds and survivor order, so the
        // closure produced is bit-identical to one built on the original matrix.
        // CA/EPT/F∅IC/verify_dual keep `problem` (the original matrix).
        let folded_problem = Problem {
            matrix: &self.folded_matrix,
            var_index: &self.folded_csc,
            obj: problem.obj,
            var_names: problem.var_names,
        };
        if !self.valid {
            // The closure is built afresh: every row's range is taken again.
            self.root_range.clear();
            // Proof-log: capture the root closure C(0) — literals forced by the
            // rows alone, independent of any rc-fixing — so the emitter can fold
            // them into the *first* rc-fixing group's `pol`s. The seeded build
            // below would attribute them to the seed's prefix, one group too late.
            // A throwaway tick counter keeps the deterministic solve trajectory
            // untouched; a conflict here (rows infeasible) is ignored — the seeded
            // build reports it as `Infeasible` and the Bound proof path never runs.
            if self.collect_bc && !rc_fixed.is_empty() {
                let mut scratch_ticks = TickCounter::unlimited();
                let _ = rebuild_BC_closure(
                    &folded_problem,
                    rc,
                    &mut scratch_ticks,
                    &[],
                    &mut self.root_trail,
                    &mut self.root_slack,
                    &mut self.queue,
                    &mut self.propagation_buffers,
                    self.pure_lp,
                    groups,
                );
                log_bc_forced(
                    &self.root_trail,
                    &mut self.bc_log,
                    &mut self.bc_logged,
                    0,
                    0,
                );
            }
            // First build: seed every fixing and propagate all constraints.
            let conflict = rebuild_BC_closure(
                &folded_problem,
                rc,
                ticks,
                rc_fixed,
                &mut self.root_trail,
                &mut self.root_slack,
                &mut self.queue,
                &mut self.propagation_buffers,
                self.pure_lp,
                groups,
            )
            .is_some();
            // Log BC facts forced by the seed prefix (dedup skips C(0), logged
            // above at prefix 0); attributed to the current rc-fixed prefix. Logged
            // even on conflict: the pre-conflict forced literals are valid units the
            // Infeasible proof's group `pol`s still fold.
            if self.collect_bc {
                log_bc_forced(
                    &self.root_trail,
                    &mut self.bc_log,
                    &mut self.bc_logged,
                    0,
                    rc_fixed.len(),
                );
            }
            // Record the closure before the conflict check, as the incremental
            // branch below does: the literals propagated ahead of the conflict
            // are the stopping state, and `bc_log` already carries them. Exiting
            // first would export an all-`None` closure that reports nothing was
            // forced. Nothing between here and the old position touches
            // `crisp_set` or `root_trail`, so the converging path is unchanged.
            crisp_set.fill(None);
            for (j, v) in self.root_trail.entries_from(0) {
                crisp_set[j.0 as usize] = Some(v);
            }
            if conflict {
                return Err(StopReason::Infeasible(
                    InfeasibilitySource::BoundConsistency,
                ));
            }
            self.valid = true;
            self.rc_fixed_len = rc_fixed.len();
            self.trail.reset_from(&self.root_trail);
            self.root_len = self.trail.len();
            self.virtual_end = self.root_len;
            // The initial closure is deliberately NOT banked here: this branch
            // runs pre-F∅IC, and banking mutates `rc`, which would break the
            // unfolded dual identity F∅IC's accounting (and verification)
            // relies on. `vac_with_stats` banks it right after F∅IC instead.
        } else if rc_fixed.len() != self.rc_fixed_len {
            // `rc_fixed` grew (it only ever grows). Extend the existing closure
            // incrementally instead of rebuilding from scratch: seed only the
            // new fixings, propagate only their cascade. The new literals land at
            // the top of the trail (above `root_len`); record them in `crisp_set`
            // and advance `root_len` so the CA wall covers them too.
            let prev_root_len = self.root_len;
            let conflict = extend_BC_closure(
                &folded_problem,
                rc,
                ticks,
                &rc_fixed[self.rc_fixed_len..],
                &mut self.root_trail,
                &mut self.root_slack,
                &mut self.queue,
                &mut self.propagation_buffers,
                groups,
            )
            .is_some();
            self.rc_fixed_len = rc_fixed.len();
            let mut patched: u64 = 0;
            for (j, v) in self.root_trail.entries_from(prev_root_len) {
                crisp_set[j.0 as usize] = Some(v);
                // Only the rows of a newly fixed column change range.
                for c in self.folded_csc.constraints_of(j) {
                    if let Some(r) = self.root_range.get_mut(c.0 as usize) {
                        *r = self.root_slack.lhs_range(c);
                        patched += 1;
                    }
                }
            }
            charge_span!(
                ticks,
                patched * ROOT_RANGE_PATCH_ALPHA,
                "root_range_patch",
                items = patched
            );
            // Log BC facts newly forced by this batch of rc-fixings, attributed to
            // the grown rc-fixed prefix so the emitter emits them after the group.
            // Logged even on conflict: the pre-conflict forced literals are valid
            // units the Infeasible proof's group `pol`s still fold.
            if self.collect_bc {
                log_bc_forced(
                    &self.root_trail,
                    &mut self.bc_log,
                    &mut self.bc_logged,
                    prev_root_len,
                    self.rc_fixed_len,
                );
            }
            if conflict {
                return Err(StopReason::Infeasible(
                    InfeasibilitySource::BoundConsistency,
                ));
            }
            bank_closure_forcings(&self.root_trail, prev_root_len, rc);
            self.trail.reset_from(&self.root_trail);
            self.root_len = self.trail.len();
            self.virtual_end = self.root_len;
        } else {
            crate::trace_scope!("restart");
            let propagated_len = self.trail.len() - self.virtual_end;
            if propagated_len <= MAX_INCREMENTAL_SLACK_ROLLBACK_LITERALS {
                // Small restart: pop and undo the suffix in one pass. Working
                // slack then describes the old persistent virtual prefix.
                let mut popped_columns: u64 = 0;
                while self.trail.len() > self.virtual_end {
                    let entry = self.trail.pop().expect("propagated suffix is non-empty");
                    if let Entry::Lit(j, value) = entry {
                        popped_columns += self.folded_csc.degree(j);
                        self.slack.on_unfix(&self.folded_csc, j, value);
                    }
                }
                self.slack_matches_vbase = false;
                // The two restart branches are separate charge points: one is
                // column fan-out over the popped suffix, the other a dense copy
                // over constraints, and which runs depends on the suffix length.
                charge_span!(
                    ticks,
                    propagated_len as u64 * TRAIL_POP_ALPHA + popped_columns * FIX_COLUMN_ALPHA,
                    "restart_pop",
                    items = propagated_len as u64
                );
            } else {
                // Large restart: the seeded snapshot already contains virtual
                // changes recorded after the preceding EPT.
                self.slack.restore_from(&self.vbase_slack);
                self.trail.truncate(self.virtual_end);
                self.slack_matches_vbase = true;
                let nc = self.slack.num_constraints() as u64;
                charge_span!(
                    ticks,
                    nc * SLACK_RESTORE_ALPHA,
                    "restart_restore",
                    items = nc
                );
            }
        }
        // The working trail now contains the root closure and, when the root did
        // not change, the persistent virtual segment. Working slack now matches
        // either the old virtual prefix (incremental path) or the already-patched
        // virtual snapshot (dense path). Root/theta rebuilds restore the seeded
        // snapshot in `apply_virtual_seeds`. The standalone pre-loop call does
        // not use the working slack.

        // Permanent constraint fold (§2.2). `root_len` counts the crisp closure
        // literals exactly (one trail entry per member). Refold geometrically:
        // once the closure has grown to ≥2× the last-folded size (with a small
        // floor to avoid churning tiny early folds), rewrite the working matrix
        // against the full current `crisp_set`, fold its variables out of every
        // row (RHS absorbing the fixed-to-1 contribution), rebuild the CSC, and
        // re-derive the folded static slack base. In pure-LP mode `root_len`
        // stays 0, so the fold never fires.
        let folding = self.fold_min != usize::MAX;
        if (folding
            && ((self.folded_len == 0 && self.root_len > 0)
                || self.root_len >= 2 * self.folded_len.max(self.fold_min)))
            || self.rows_added
        {
            let nv = crisp_set.len();
            let nnz = problem.matrix.nnz() as u64;
            charge_span!(
                ticks,
                nnz * FOLD_ALPHA + FOLD_BETA,
                "matrix_fold",
                items = nnz
            );
            self.folded_matrix.fold_below_wall_masked_into(
                problem.matrix,
                if folding { crisp_set } else { &[] },
                groups.owned_rows(),
            );
            build_csc_into(&mut self.folded_csc, &self.folded_matrix, nv);
            // `restore_from` does not carry `max_abs`, so refresh the static base
            // (incl. `max_abs`) on every slack whose forcing-scan gate reads the
            // folded rows. The residual/lhs are reset to the folded base = full
            // closure state; the working slack is re-seeded next iteration.
            self.root_slack.recompute_static_from(&self.folded_matrix);
            self.slack.recompute_static_from(&self.folded_matrix);
            self.vbase_slack.recompute_static_from(&self.folded_matrix);
            if self.rows_added {
                // A fold to rebuild the slack for new rows covers the closure
                // only when folding is on; replaying it is right either way.
                self.root_slack
                    .rebuild_from_trail(&self.folded_csc, &self.root_trail);
                self.rows_added = false;
            }
            if folding {
                self.folded_len = self.root_len;
            }
            self.invalidate_virtual_base();
        }

        if ticks.budget_exceeded() {
            return Err(StopReason::BudgetExhausted);
        }

        self.queue.clear();
        Ok(self.root_len)
    }

    /// Apply the virtual phase to the working trail/slack (§2.1). Equivalent to
    /// the former inline scan that, for every unfixed variable with `rc ≥ θ`,
    /// pushed a virtual literal and `on_fix`'d the slack — but the seeded slack is
    /// maintained incrementally (`vbase_slack`) and the working trail retains its
    /// virtual segment. Ordinary projection iterations therefore restore the
    /// seeded slack snapshot and patch only changed virtual assignments.
    ///
    /// Must be called after [`prepare_pass`](Self::prepare_pass), which removes
    /// the propagated suffix but retains a valid virtual segment when the root
    /// and theta epoch are unchanged. Ordinary iterations either arrive with a
    /// dense restore already installed or patch slack alongside the trail.
    fn apply_virtual_seeds(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_seeds");
        // Bound consistency with only closure literals fixed reads no reduced
        // cost and no theta, and a knapsack mark holds at every theta for a
        // row whose range is still the root's. So only a grown closure clears
        // the quiet sets: a theta change, a refold (which leaves every range
        // alone), an added row (which starts outside the sets) or an
        // invalidated base keeps them.
        let closure_moved = self.vbase_rc_fixed_len != self.rc_fixed_len;
        let rebuild =
            closure_moved || !self.vbase_valid || self.vbase_theta.as_ref() != Some(&theta);
        if rebuild {
            self.rebuild_virtual_base(rc, theta, ticks, groups);
            if closure_moved {
                self.quiet.clear_knapsack();
                self.quiet.clear_bc();
            }
        }

        // Take the range of rows the closure has not seen: all of them after a
        // fresh build, the added ones otherwise. A closure extension patches
        // the rows it touches, and folding out a fixed variable leaves a
        // range alone.
        let nc = self.root_slack.num_constraints();
        if self.root_range.len() > nc {
            self.root_range.clear();
        }
        let old = self.root_range.len();
        if old < nc {
            self.root_range
                .extend((old..nc).map(|i| self.root_slack.lhs_range(ConstraintId(i as u32))));
            charge_span!(
                ticks,
                (nc - old) as u64 * ROOT_RANGE_ALPHA,
                "root_range",
                items = (nc - old) as u64
            );
        }

        #[cfg(debug_assertions)]
        self.assert_seeds_match_scan(rc, &theta);
        debug_assert!(
            self.root_range.len() == self.root_slack.num_constraints()
                && self
                    .root_range
                    .iter()
                    .enumerate()
                    .all(|(i, &r)| { r == self.root_slack.lhs_range(ConstraintId(i as u32)) }),
            "root range drift"
        );

        if rebuild {
            // Root/theta/fold changes invalidate the relationship between the
            // working state and the old seed base, so install the rebuilt dense
            // snapshot.
            self.slack.restore_from(&self.vbase_slack);
            self.slack_matches_vbase = true;
            // Theta/root changes rebuild the complete segment. Sparse projection
            // updates below retain it across ordinary inner iterations.
            self.trail.truncate(self.root_len);
            for (j_idx, &seed) in self.seed_value.iter().enumerate() {
                match seed {
                    1 => self.trail.push_virtual(VarId(j_idx as u32), true),
                    2 => self.trail.push_virtual(VarId(j_idx as u32), false),
                    _ => {}
                }
            }
            self.virtual_end = self.trail.len();
            // The dense snapshot copy plus one pass over the seed array; the
            // entries pushed are counted by the array scan that finds them.
            let scanned = self.seed_value.len() as u64;
            charge_span!(
                ticks,
                self.slack.num_constraints() as u64 * SLACK_RESTORE_ALPHA
                    + scanned * VSEED_APPLY_ALPHA,
                "virtual_seeds_rebuild",
                items = scanned
            );
        } else {
            // Each change patches the trail and, when working slack has drifted
            // from the base, one or two column fan-outs.
            let applied = self.virtual_changes.len() as u64;
            let mut patched_columns: u64 = 0;
            for &j in &self.virtual_changes {
                let seed = self.seed_value[j.0 as usize];
                if seed == 0 {
                    if !self.slack_matches_vbase {
                        let old_value = self
                            .trail
                            .value(j)
                            .expect("removed virtual assignment is on trail");
                        patched_columns += self.folded_csc.degree(j);
                        self.slack.on_unfix(&self.folded_csc, j, old_value);
                    }
                    self.trail
                        .swap_remove_virtual(j, self.root_len, self.virtual_end);
                    self.virtual_end -= 1;
                } else if self.trail.is_fixed(j) {
                    let new_value = seed == 1;
                    let old_value = self
                        .trail
                        .value(j)
                        .expect("updated virtual assignment is on trail");
                    if new_value != old_value {
                        if !self.slack_matches_vbase {
                            patched_columns += 2 * self.folded_csc.degree(j);
                            self.slack.on_unfix(&self.folded_csc, j, old_value);
                            self.slack.on_fix(&self.folded_csc, j, new_value);
                        }
                        self.trail.update_virtual(j, new_value);
                    }
                } else {
                    let new_value = seed == 1;
                    if !self.slack_matches_vbase {
                        patched_columns += self.folded_csc.degree(j);
                        self.slack.on_fix(&self.folded_csc, j, new_value);
                    }
                    self.trail.push_virtual(j, new_value);
                    self.virtual_end += 1;
                }
            }
            self.virtual_changes.clear();
            charge_span!(
                ticks,
                applied * VSEED_APPLY_ALPHA + patched_columns * FIX_COLUMN_ALPHA,
                "virtual_seeds_apply",
                items = applied
            );
        }

        #[cfg(debug_assertions)]
        self.assert_virtual_trail_matches_seeds();
        #[cfg(debug_assertions)]
        self.assert_seeded_rows();

        // The working slack (root + seeds) must match the working trail exactly.
        // Checked against the *folded* matrix: the crisp members remain on the
        // working trail but are absent from the folded rows / folded RHS, so a
        // fresh recompute from the folded matrix matches the folded slack.
        #[cfg(debug_assertions)]
        self.slack
            .assert_consistent(&self.folded_matrix, &self.trail);
    }

    /// Full rebuild of the seed base from a fresh `nv` scan.
    fn rebuild_virtual_base(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_base_rebuild");
        self.virtual_changes.clear();
        self.vbase_slack.restore_from(&self.root_slack);
        self.seed_value.iter_mut().for_each(|s| *s = 0);
        let nv = self.seed_value.len();
        // Four shapes here, priced separately because their ratio moves with
        // the instance: a dense snapshot copy over constraints, a scan over
        // every variable, the column fan-out of the seeds that land, and a
        // dense range comparison over constraints for the seeded rows.
        let nc = self.vbase_slack.num_constraints() as u64;
        self.seeded_rows.clear();
        self.seeded_rows.grow(nc as usize);
        let mut seeded_columns: u64 = 0;
        for j_idx in 0..nv {
            let j = VarId(j_idx as u32);
            if let Some(v) = virtual_seed_value(&self.root_trail, rc, theta, j) {
                self.seed_value[j_idx] = if v { SEED_ONE } else { SEED_ZERO };
                seeded_columns += self.folded_csc.degree(j);
                self.vbase_slack.on_fix(&self.folded_csc, j, v);
            }
        }
        // A sequential pass over the ranges instead of a second walk of every
        // seeded column, whose per-row writes land at random.
        let compared = if seeded_columns > 0 { nc } else { 0 };
        if compared > 0 {
            let (vbase, root) = (&self.vbase_slack, &self.root_slack);
            for (w, word) in self.seeded_rows.as_mut_slice().iter_mut().enumerate() {
                let lo = w * BLOCK_BITS;
                let hi = (lo + BLOCK_BITS).min(nc as usize);
                let mut bits: fixedbitset::Block = 0;
                for i in lo..hi {
                    let c = ConstraintId(i as u32);
                    bits |= fixedbitset::Block::from(vbase.lhs_range(c) != root.lhs_range(c))
                        << (i - lo);
                }
                *word = bits;
            }
        }
        charge_span!(
            ticks,
            nc * SLACK_RESTORE_ALPHA
                + nv as u64 * VSEED_EVAL_ALPHA
                + seeded_columns * FIX_COLUMN_ALPHA
                + compared * SEEDED_ROW_SCAN_ALPHA,
            "virtual_base_rebuild",
            items = nv as u64
        );
        if !groups.is_empty() {
            groups.rebuild_base(&self.root_trail, &self.seed_value, ticks);
        }
        {
            crate::trace_scope!("le_allowance_rebuild");
            let rows = self.le_span.len() as u64;
            let mut priced = 0u64;
            for i in 0..self.le_allowance.len() {
                let c = ConstraintId(i as u32);
                if !self.le_suppressed && self.le_span[i] > 0 && rc.rc_slack(c) > azero() {
                    priced += 1;
                }
                self.le_allowance[i] = self.allowance_of(rc, theta, c);
                self.quiet
                    .le_rows
                    .set(i, self.le_allowance[i] != NO_LE_SIDE);
            }
            charge_span!(
                ticks,
                rows * LE_ALLOWANCE_SCAN_ALPHA,
                "le_allowance_scan",
                items = rows
            );
            charge_span!(
                ticks,
                priced * LE_ALLOWANCE_EVAL_ALPHA,
                "le_allowance_eval",
                items = priced
            );
        }
        self.vbase_valid = true;
        self.vbase_theta = Some(theta);
        self.vbase_rc_fixed_len = self.rc_fixed_len;
    }

    /// Patch the seed base for the variables an EPT step dirtied. An EPT changes
    /// `rc` only for `dir.dirty_vars()`, so only those can change virtual status
    /// (validated by `assert_seeds_match_scan` in debug builds).
    fn update_virtual_base_dirty(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        dirty: &[VarId],
        dirty_rows: &[ConstraintId],
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_base_update");
        // Only a grown closure empties `quiet.knapsack`; a stale base or a
        // theta change keeps it. So the rows this projection touched leave it
        // whatever happens to the base.
        self.wake_projected_rows(dirty, dirty_rows, ticks);
        // If the base is stale for any other reason, skip — the next
        // `apply_virtual_seeds` will rebuild it from scratch. Charged after the
        // gate: an early return here evaluates no seed at all.
        if !self.vbase_valid || self.vbase_rc_fixed_len != self.rc_fixed_len {
            return;
        }
        if self.vbase_theta.as_ref() != Some(&theta) {
            return;
        }
        let mut patched_columns: u64 = 0;
        let mut counted_columns: u64 = 0;
        self.group_changes.clear();
        for &j in dirty {
            let new = match virtual_seed_value(&self.root_trail, rc, theta, j) {
                Some(true) => SEED_ONE,
                Some(false) => SEED_ZERO,
                None => 0,
            };
            let old = self.seed_value[j.0 as usize];
            if new == old {
                continue;
            }
            if old != 0 {
                patched_columns += self.folded_csc.degree(j);
                self.vbase_slack.on_unfix(&self.folded_csc, j, old == 1);
            }
            if new != 0 {
                patched_columns += self.folded_csc.degree(j);
                self.vbase_slack.on_fix(&self.folded_csc, j, new == 1);
            }
            // A seed that only changes value stays in its rows.
            if (old == 0) != (new == 0) {
                counted_columns += self.folded_csc.degree(j);
                for c in self.folded_csc.constraints_of(j) {
                    let seeded =
                        new != 0 || self.vbase_slack.lhs_range(c) != self.root_slack.lhs_range(c);
                    self.seeded_rows.set(c.0 as usize, seeded);
                }
            }
            self.seed_value[j.0 as usize] = new;
            self.virtual_changes.push(j);
            self.group_changes.push((j, old));
        }
        let evaluated = dirty.len() as u64;
        charge_span!(
            ticks,
            evaluated * VSEED_PATCH_ALPHA
                + patched_columns * FIX_COLUMN_ALPHA
                + counted_columns * SEED_ROW_COUNT_ALPHA,
            "virtual_base_update",
            items = evaluated
        );
        groups.patch_base(
            &self.group_changes,
            &self.root_trail,
            &self.seed_value,
            ticks,
        );
        {
            crate::trace_scope!("le_allowance_patch");
            for &c in dirty_rows {
                // A row learned in this pass joins the per-row state at the
                // next one, which rebuilds the base.
                if c.0 as usize >= self.le_span.len() {
                    continue;
                }
                self.le_allowance[c.0 as usize] = self.allowance_of(rc, theta, c);
                self.quiet
                    .le_rows
                    .set(c.0 as usize, self.le_allowance[c.0 as usize] != NO_LE_SIDE);
            }
            let rows = dirty_rows.len() as u64;
            charge_span!(
                ticks,
                rows * LE_ALLOWANCE_PATCH_ALPHA + LE_ALLOWANCE_PATCH_BETA,
                "le_allowance_patch",
                items = rows
            );
        }
    }

    /// The `≤`-side allowance of row `c` at `theta`, or [`NO_LE_SIDE`] while
    /// the `≤` sides are suppressed.
    fn allowance_of(&self, rc: &ReducedCosts, theta: ActiveScalar, c: ConstraintId) -> i64 {
        if self.le_suppressed {
            return NO_LE_SIDE;
        }
        le_allowance_at(rc.rc_slack(c), theta, self.le_span[c.0 as usize])
    }

    /// Switch off every `≤` side until [`Self::clear_le_suppression`]. Returns
    /// whether any side was still on.
    fn suppress_le_sides(&mut self) -> bool {
        self.le_suppressed = true;
        let mut any = false;
        for allowance in &mut self.le_allowance {
            any |= *allowance != NO_LE_SIDE;
            *allowance = NO_LE_SIDE;
        }
        any
    }

    /// Switch the `≤` sides back on. The allowances are recomputed by the
    /// seed-base rebuild that the next theta triggers.
    fn clear_le_suppression(&mut self) {
        self.le_suppressed = false;
    }

    /// Take the rows a projection touched out of `quiet.knapsack`. The
    /// projection moved the reduced costs of `dirty` and the multipliers of
    /// `dirty_rows`, so every row they touch may now force through its
    /// knapsack. Every applied projection must pass through here, including
    /// one that ends the run: the quiet set outlives a restart.
    fn wake_projected_rows(
        &mut self,
        dirty: &[VarId],
        dirty_rows: &[ConstraintId],
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("quiet_wake");
        if !self.quiet.knapsack_runs {
            return;
        }
        let mut entries: u64 = 0;
        for &j in dirty {
            for c in self.folded_csc.constraints_of(j) {
                self.quiet.wake_knapsack(c);
            }
            entries += self.folded_csc.degree(j);
        }
        for &c in dirty_rows {
            if (c.0 as usize) < self.quiet.knapsack.len() {
                self.quiet.wake_knapsack(c);
            }
        }
        charge_span!(
            ticks,
            entries * QUIET_WAKE_ALPHA,
            "quiet_wake",
            items = entries
        );
    }

    /// Wake every row: a perturbation moved reduced costs throughout.
    fn wake_all_rows(&mut self) {
        self.quiet.clear_knapsack();
    }

    /// Force a full seed-base rebuild on the next pass (used after an EPT abandon,
    /// which can change `rc`/rounding-zero state outside the step's dirty set).
    fn invalidate_virtual_base(&mut self) {
        self.vbase_valid = false;
    }

    /// Borrow the working trail/slack and the folded matrix/CSC for propagation.
    /// The propagation gather reads the folded matrix; conflict analysis / EPT
    /// keep the original (`problem.matrix`) — see the VAC loop body.
    fn working(
        &mut self,
    ) -> (
        &mut Trail,
        &mut ConstraintSlack,
        &ConstraintMatrix,
        &VariableIndex,
        &mut QuietRows,
        &[i64],
        RootSlack<'_>,
        &FixedBitSet,
    ) {
        (
            &mut self.trail,
            &mut self.slack,
            &self.folded_matrix,
            &self.folded_csc,
            &mut self.quiet,
            &self.le_allowance,
            RootSlack {
                slack: &self.root_slack,
                range: &self.root_range,
            },
            &self.seeded_rows,
        )
    }

    /// Debug-only: assert the incrementally-maintained seed set equals a fresh
    /// scan, catching any drift in `update_virtual_base_dirty`.
    #[cfg(debug_assertions)]
    fn assert_seeds_match_scan(&self, rc: &ReducedCosts, theta: &ActiveScalar) {
        let nv = self.seed_value.len();
        for j_idx in 0..nv {
            let j = VarId(j_idx as u32);
            let expect = match virtual_seed_value(&self.root_trail, rc, *theta, j) {
                Some(true) => SEED_ONE,
                Some(false) => SEED_ZERO,
                None => 0,
            };
            debug_assert_eq!(
                self.seed_value[j_idx], expect,
                "virtual seed drift at {j:?} (theta={theta})"
            );
        }
        for (i, &allowance) in self.le_allowance.iter().enumerate() {
            let c = ConstraintId(i as u32);
            debug_assert_eq!(
                allowance,
                self.allowance_of(rc, *theta, c),
                "le allowance drift at {c:?} (theta={theta})"
            );
        }
    }

    /// Debug-only: assert the seeded rows are those a fresh count finds.
    #[cfg(debug_assertions)]
    fn assert_seeded_rows(&self) {
        let mut count = vec![0u32; self.vbase_slack.num_constraints()];
        for (j_idx, &seed) in self.seed_value.iter().enumerate() {
            if seed != 0 {
                for c in self.folded_csc.constraints_of(VarId(j_idx as u32)) {
                    count[c.0 as usize] += 1;
                }
            }
        }
        for (i, &n) in count.iter().enumerate() {
            assert_eq!(
                self.seeded_rows.contains(i),
                n > 0,
                "seeded-row set drift at {i}"
            );
        }
    }

    /// Validate the sparse trail patch against the dense seed representation.
    #[cfg(debug_assertions)]
    fn assert_virtual_trail_matches_seeds(&self) {
        assert_eq!(self.trail.len(), self.virtual_end);
        for (j_idx, &seed) in self.seed_value.iter().enumerate() {
            let j = VarId(j_idx as u32);
            if self.root_trail.is_fixed(j) {
                continue;
            }
            match seed {
                0 => assert!(!self.trail.is_fixed(j), "stale virtual assignment at {j:?}"),
                1 | 2 => {
                    let pos = self
                        .trail
                        .position(j)
                        .unwrap_or_else(|| panic!("missing virtual assignment at {j:?}"));
                    assert!((self.root_len..self.virtual_end).contains(&pos));
                    assert_eq!(self.trail.value(j), Some(seed == 1));
                    assert!(matches!(self.trail.reason(j), Reason::Virtual));
                }
                _ => unreachable!("invalid virtual seed encoding"),
            }
        }
    }
}

/// The virtual-phase decision for variable `j`: `Some(true)`/`Some(false)` to fix
/// it to 1/0, or `None` to leave it unfixed. Mirrors the former inline scan:
/// variables already fixed by the root closure are skipped, rounding-zero
/// variables are skipped, otherwise `rc0 ≥ θ → 1`, else `rc1 ≥ θ → 0`.
#[inline]
fn virtual_seed_value(
    root_trail: &Trail,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    j: VarId,
) -> Option<bool> {
    if root_trail.is_fixed(j) || rc.rounding_zero(j) {
        return None;
    }
    if rc.rc0(j) >= theta {
        Some(true)
    } else if rc.rc1(j) >= theta {
        Some(false)
    } else {
        None
    }
}

/// Verify the dual invariants of the current reduced-cost state; panics on any
/// violation. The identity is checked after every EPT step and F∅IC pass (and
/// once more at convergence), not just at termination.
///
/// Derived fixing rows are included explicitly, so the identity holds with
/// reduced-cost fixing and bound-consistency forcing enabled as well as in the
/// raw LP mode.
///
/// Checks:
/// 1. **Dual feasibility**: `Σ_i rc_slack[i] * a_{ij} = rc_signed[j] + obj[j]`
///    for every variable j.
/// 2. **Bound correctness**: `delta_zero = Σ_i rc_slack[i] * b_i − Σ_j rc0(j)
///    − Σ_j min(obj[j], 0)`.
/// 3. **Dual sign**: `rc_slack[i] ≥ 0` for every inequality constraint.
///
/// Uses `BigRational` for accumulation to avoid i64 overflow in the sums.
/// Whether the bound moved since `entry`, but by no more than `tolerance`.
///
/// This is the convergence test. A step that gains nothing is not convergence —
/// the schedule has other reasons to take a zero-gain step, and lowering theta
/// is its answer to them. A step that gains a little is the tail of a bound
/// approaching a value it will never quite reach, which is both the point at
/// which further work stops being worth its cost and the point at which an
/// exact backend starts running out of significand to express the next
/// increment in.
///
/// A difference the comparison arithmetic cannot express counts as real
/// progress: this is a stopping rule for a converging bound, not another way
/// for arithmetic to end a solve.
/// The `≤`-side allowance of an inequality row with multiplier `p` at threshold
/// `theta`: the largest `u` with `u * p < theta`. Each unit by which the row's
/// left-hand side exceeds its right-hand side costs `p`, so `u + 1` units cost
/// at least theta and are ruled out, as a value whose reduced cost reaches
/// theta is. [`NO_LE_SIDE`] when nothing is ruled out: a zero multiplier, or an
/// allowance of at least `span`, the most the row can be exceeded by. Also when
/// the quotient cannot be formed, which only forgoes deductions.
fn le_allowance_at(p: ActiveScalar, theta: ActiveScalar, span: i64) -> i64 {
    use std::cmp::Ordering::Less;
    if span <= 0 || p <= azero() {
        return NO_LE_SIDE;
    }
    // `n = ceil(theta / p)`, the fewest units that cost at least theta.
    let mut n: i64 = if p.cmp_scaled(1, theta, 1) != Less {
        1
    } else {
        let Some(q) = theta.quotient(p) else {
            return NO_LE_SIDE;
        };
        let approx = ActiveScalar::quotient_approx(q);
        if approx.partial_cmp(&(span as f64 + 2.0)) != Some(Less) {
            return NO_LE_SIDE;
        }
        // Within a few ulps; the exact comparisons below settle the rest.
        (approx.ceil() as i64).max(1)
    };
    while n > 1 && p.cmp_scaled(n - 1, theta, 1) != Less {
        n -= 1;
    }
    while p.cmp_scaled(n, theta, 1) == Less {
        n += 1;
    }
    let u = n - 1;
    if u >= span { NO_LE_SIDE } else { u }
}

fn step_gain_is_negligible(rc: &ReducedCosts, entry: Rational, tolerance: Rational) -> bool {
    checked_add_wide(to_r(rc.delta_zero()), -entry)
        .is_some_and(|gain| gain > rzero() && gain <= tolerance)
}

fn verify_dual(matrix: &ConstraintMatrix, obj: &[i64], rc: &ReducedCosts, label: &str) {
    crate::trace_scope!("verify_dual");
    use num_bigint::BigInt;
    use num_rational::Ratio as BigRatio;
    type BigRational = BigRatio<BigInt>;

    fn to_big(r: ActiveScalar) -> BigRational {
        let r = to_r(r);
        BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
    }

    let big_zero = BigRational::new(BigInt::from(0i64), BigInt::from(1i64));
    let zero = rzero();
    let nv = obj.len();
    let nc = matrix.num_constraints();

    // 1. Dual feasibility: accumulate Σ_i rc_slack[i] * a_{ij} per variable.
    let mut lhs = vec![big_zero.clone(); nv];
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        let y_i = to_big(rc.rc_slack(i));
        for (j, a_j) in matrix.row(i) {
            lhs[j.0 as usize] += &y_i * BigInt::from(a_j);
        }
    }
    for (j_raw, lhs_j) in lhs.iter_mut().enumerate() {
        let j = VarId(j_raw as u32);
        if let (Some(value), Some(multiplier)) = (rc.fixed_value(j), rc.unit_multiplier(j)) {
            let coeff = if value { 1 } else { -1 };
            *lhs_j += to_big(multiplier) * BigInt::from(coeff);
        }
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        let expected = to_big(rc.rc_signed(j)) + BigRational::from(BigInt::from(obj[j_raw]));
        if lhs[j_raw] != expected {
            crate::debug_eprintln!("[{label}] dual feasibility violated for var {j_raw}:");
            crate::debug_eprintln!(
                "  Σ rc_slack*a = {}, rc_signed + obj = {}",
                lhs[j_raw],
                expected
            );
            crate::debug_eprintln!("  rc_signed = {}, obj = {}", rc.rc_signed(j), obj[j_raw]);
            crate::debug_eprintln!("  diff = {}", &lhs[j_raw] - &expected);
            for ci in 0..nc {
                let ci_id = ConstraintId(ci as u32);
                let y = rc.rc_slack(ci_id);
                if to_r(y) == zero {
                    continue;
                }
                for (vj, a) in matrix.row(ci_id) {
                    if vj.0 as usize == j_raw {
                        let contrib = to_big(y) * BigInt::from(a);
                        crate::debug_eprintln!("  C{}: rc_slack={} * a={} = {}", ci, y, a, contrib);
                    }
                }
            }
            panic!("[{label}] dual feasibility violated for var {j_raw}");
        }
    }

    // 2. Bound correctness:
    //      delta_zero = Σ_i rc_slack[i] * b_i − Σ_j rc0(j) − Σ_j min(obj[j], 0).
    //
    //    The solver minimises a *shifted* objective: a negative coefficient
    //    obj[j] = −a is encoded as a non-negative unary cost a on the complement
    //    (−a·x_j = −a + a·x̄_j). rc0(j) carries that |a| shift but delta_zero does
    //    not (the constant Σ min(obj,0) is added back only when the bound is
    //    reported, see Solver::lower_bound). Subtract it here so the identity holds
    //    for instances with negative objective coefficients; it is 0 otherwise.
    let neg_obj_offset: BigRational = obj
        .iter()
        .filter(|&&o| o < 0)
        .map(|&o| BigRational::from(BigInt::from(o)))
        .sum();
    let mut bound = big_zero.clone();
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        bound += to_big(rc.rc_slack(i)) * BigRational::from(BigInt::from(matrix.rhs(i)));
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        if rc.fixed_value(j) == Some(true) {
            bound += to_big(
                rc.unit_multiplier(j)
                    .expect("materialized fixing has a unit multiplier"),
            );
        }
    }
    for j_raw in 0..nv {
        bound -= to_big(rc.rc0(VarId(j_raw as u32)));
    }
    bound -= neg_obj_offset;

    let dz = to_big(rc.delta_zero());
    assert!(
        dz == bound,
        "[{label}] bound mismatch: delta_zero={}, but dual bound={} (diff={})",
        dz,
        bound,
        &dz - &bound,
    );

    // 3. Dual sign: rc_slack[i] >= 0 for inequality constraints.
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        if !matrix.is_equality(i) {
            assert!(
                to_r(rc.rc_slack(i)) >= zero,
                "[{label}] rc_slack[{}] = {} < 0 for inequality constraint",
                i_raw,
                rc.rc_slack(i),
            );
        }
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        if let Some(multiplier) = rc.unit_multiplier(j) {
            assert!(
                to_r(multiplier) >= zero,
                "[{label}] unit multiplier for x{} is {} < 0",
                j_raw,
                multiplier,
            );
        }
    }
}

/// Verify the reduced-cost-fixing certificate at termination (panics on any
/// violation).
///
/// Each [`RcFixGroup`] stores the consistent dual multipliers `slack` that
/// justified one batch of rc-fixings. Consuming the prefix's BC closure from
/// `cert.bc_forced` (a solver fact — no re-propagation, matching the emitter),
/// for each group we, **using only the stored multipliers** (never a stored
/// `rc`/`δ_∅`, which would be vacuous):
///   1. re-derive every signed reduced cost `s[j] = Σ_i slack[i]·a_{ij} − obj[j]`
///      and the folded-LP bound `δ_∅ = Σ_i slack[i]·b'_i − Σ rc0(j) − Σ min(obj,0)`
///      (`b'_i` folds the prefix's BC-forced facts into the RHS, exactly as the
///      live [`verify_dual`] does);
///   2. check dual sign (`slack[i] ≥ 0` for inequalities);
///   3. certify each fixing `(j, v)` by `δ_∅ + rc_{¬v}(j) ≥ ub`, where the
///      forbidden-value cost is `rc0(j) = max(s[j], 0)` if `v=1` else
///      `rc1(j) = max(−s[j], 0)`.
///
/// Like the emitter, this reconstructs only the LP-certifiable part of `δ_∅` from
/// the stored slack; a fixing justified by an integer-banked `δ_∅ > LP_opt` (the
/// Gap-2 residual) is not reconstructible here and still trips the step-3 assert.
fn verify_rc_fix_certificate(problem: &Problem<'_>, obj: &[i64], ub: Rational, cert: &CertLog) {
    use num_bigint::BigInt;
    use num_rational::Ratio as BigRatio;
    type BigRational = BigRatio<BigInt>;

    let to_big = |r: ActiveScalar| -> BigRational {
        let r = to_r(r);
        BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
    };
    let int = |n: i64| BigRational::from(BigInt::from(n));

    let matrix = problem.matrix;
    let nv = obj.len();
    let zero = rzero();
    let big_zero = int(0);
    let ub_big = BigRational::new(BigInt::from(*ub.numer()), BigInt::from(*ub.denom()));

    let mut rc_fixed_count = cert.initial_prefix;

    for (g_idx, group) in cert.groups.iter().enumerate() {
        let label = format!("rc-fix cert group {g_idx}");
        let slack = &group.slack;

        // The groups partition `rc_fixed` in order, so each group's stored prefix
        // marker must equal the rc-fixed count folded by earlier groups.
        assert_eq!(
            group.prefix_len, rc_fixed_count,
            "[{label}] prefix_len {} != folded rc-fixed count {rc_fixed_count}",
            group.prefix_len,
        );

        // 2. Dual sign.
        for (i_raw, &y) in slack.iter().enumerate() {
            let i = ConstraintId(i_raw as u32);
            if !matrix.is_equality(i) {
                assert!(
                    to_r(y) >= zero,
                    "[{label}] slack[{i_raw}] = {y} < 0 for inequality constraint",
                );
            }
        }

        // 1a. Derived signed reduced costs s[j] = Σ_i slack[i]·a_{ij} − obj[j].
        let mut s = vec![big_zero.clone(); nv];
        for (i_raw, &y_s) in slack.iter().enumerate() {
            let y = to_big(y_s);
            for (j, a_j) in matrix.row(ConstraintId(i_raw as u32)) {
                s[j.0 as usize] += &y * BigInt::from(a_j);
            }
        }
        for (j_raw, unit) in group.unit.iter().enumerate() {
            let Some((value, multiplier)) = *unit else {
                continue;
            };
            assert!(
                to_r(multiplier) >= zero,
                "[{label}] unit multiplier for x{j_raw} is negative",
            );
            let coeff = if value { 1 } else { -1 };
            s[j_raw] += to_big(multiplier) * BigInt::from(coeff);
        }
        for (sj, &o) in s.iter_mut().zip(obj.iter()) {
            *sj -= int(o);
        }

        // 1b. Complete certificate value over original and derived unit rows.
        let mut dz = big_zero.clone();
        for (i_raw, &y_s) in slack.iter().enumerate() {
            let i = ConstraintId(i_raw as u32);
            dz += to_big(y_s) * int(matrix.rhs(i));
        }
        for unit in &group.unit {
            if let Some((true, multiplier)) = *unit {
                dz += to_big(multiplier);
            }
        }
        for (j, &o) in obj.iter().enumerate() {
            if s[j] > big_zero {
                dz -= &s[j]; // rc0(j) = max(s[j], 0)
            }
            if o < 0 {
                dz -= int(o);
            }
        }

        // 3. Certify each fixing: δ_∅ + cost-of-forbidden-value ≥ ub.
        for &(j, v) in &group.fixed {
            let sj = &s[j.0 as usize];
            // v=1 ⇒ forbidden value 0 costs rc0 = max(s,0);
            // v=0 ⇒ forbidden value 1 costs rc1 = max(−s,0).
            let cost = if v {
                if *sj > big_zero {
                    sj.clone()
                } else {
                    big_zero.clone()
                }
            } else if *sj < big_zero {
                -sj.clone()
            } else {
                big_zero.clone()
            };
            assert!(
                &dz + &cost >= ub_big,
                "[{label}] fixing x{}={} uncertified: δ_∅={} + rc={} = {} < ub={}",
                j.0,
                v as i32,
                dz,
                cost,
                &dz + &cost,
                ub_big,
            );
        }

        rc_fixed_count += group.fixed.len();
    }
}

/// Summary of an emitted proof log.
#[derive(Debug)]
pub struct ProofSummary {
    /// Whether an unchecked upper-bound axiom (`obj <= ub-1`) was written; when
    /// true, the `.pbp` certifies only the lower bound and VeriPB reports an
    /// unchecked assumption.
    pub used_unchecked_axiom: bool,
    /// Whether the same cutoff was instead derived from a solution logged in the
    /// proof (`soli`), which VeriPB checks. Exclusive with
    /// `used_unchecked_axiom`; both are false when no cutoff was set.
    pub logged_solution: bool,
    /// The lower bound asserted in the conclusion, `ceil(δ_∅)` plus the
    /// objective offset. For an
    /// infeasibility refutation this is the ub the closure conflict rests on (the
    /// conclusion is `BOUNDS ub INF`), or `0` when the conclusion is `INF INF`
    /// (unconditional infeasibility, no ub axiom).
    pub lower_bound: num_bigint::BigInt,
    /// True when the proof is an infeasibility refutation (a `rup` contradiction)
    /// rather than a lower-bound certificate. A ub-dependent conflict concludes a
    /// lower bound `obj >= ub`; a ub-independent one concludes `INF INF`.
    pub infeasible: bool,
}

/// What [`emit_prooflog`] should certify.
pub enum ProofGoal<'a> {
    /// Certify `obj >= ceil(final_bound)` from the converged dual. The emitter
    /// picks the floored reconstruction, or folds `bc_closure` for an integer
    /// bound δ_∅ > LP_opt.
    Bound {
        /// The accumulated lower bound `δ_∅` to certify.
        final_bound: Rational,
        /// The full converged BC-forced closure (the emitter decides whether to
        /// fold it or floor every variable).
        bc_closure: &'a [Option<bool>],
        /// The bound exceeds the objective's range over the box
        /// ([`InfeasibilitySource::ObjectiveBox`]): follow the derived bound
        /// with a `rup` contradiction and conclude infeasibility.
        refute: bool,
    },
    /// Certify infeasibility. With `farkas_ray` `None` (a bound-consistency
    /// conflict), terminate with a `rup` contradiction — VeriPB replays the same
    /// integer unit propagation over the derived fixings and rows. With a ray
    /// present (an elementary-projection / LP conflict), emit a single `pol` that
    /// prices the reduced rows by the ray and floors every residual variable to
    /// its box bound, deriving a `0 >= positive` contradiction.
    Infeasible {
        /// The signed per-row Farkas multipliers, or `None` for a
        /// bound-consistency conflict. See [`CertLog::record_farkas_ray`].
        farkas_ray: Option<&'a [Rational]>,
    },
}

/// Floor variable `k`'s reduced-cost term out of a `pol` accumulator, leaving
/// its objective coefficient: add the literal axiom that cancels `d_s_k = D·s_k`
/// (`~x_k >= 0` when positive, `x_k >= 0` when negative).
fn prooflog_floor_var(b: &mut crate::prooflog::PolBuilder, k: usize, d_s_k: &num_bigint::BigInt) {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    if d_s_k.is_zero() {
        return;
    }
    if d_s_k.is_positive() {
        let co = [(k, BigInt::from(-1))];
        let t = Term {
            token: format!("~x{}", k + 1),
            coeffs: &co,
            rhs: BigInt::from(-1),
        };
        b.add(&t, d_s_k);
    } else {
        let co = [(k, BigInt::from(1))];
        let t = Term {
            token: format!("x{}", k + 1),
            coeffs: &co,
            rhs: BigInt::zero(),
        };
        b.add(&t, &(-d_s_k));
    }
}

/// Fold a BC-forced variable `k` (`forced_to_one`: `true` = forced to 1,
/// `false` = forced to 0; derived unit constraint id `uid`) out of a `pol`
/// accumulator, substituting `x_k` by its forced value exactly. Like
/// [`prooflog_floor_var`] but uses the derived unit (rather than the trivial
/// axiom) when that yields the tighter `b'`-folded bound.
///
/// This drives a coefficient to whatever the caller's accumulator needs (e.g.
/// the per-group propagation certificate zeroes it); for the *final objective
/// bound*, where `coeff(k)` must land on `d·obj_k`, a variable forced to 1 also
/// needs the `b'_i = b_i − a_{ik}` substitution — use [`prooflog_fold_to_one`].
fn prooflog_fold_var(
    b: &mut crate::prooflog::PolBuilder,
    k: usize,
    forced_to_one: bool,
    uid: usize,
    d_s_k: &num_bigint::BigInt,
) {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    use num_traits::One;
    if d_s_k.is_zero() {
        return;
    }
    let (token, coeff, rhs, mult) = match (forced_to_one, d_s_k.is_negative()) {
        // x_k = 1, d_s_k >= 0: `~x_k >= 0` × d_s_k.
        (true, false) => (
            format!("~x{}", k + 1),
            BigInt::from(-1),
            BigInt::from(-1),
            d_s_k.clone(),
        ),
        // x_k = 1, d_s_k < 0: derived unit `x_k >= 1` × (-d_s_k).
        (true, true) => (format!("{uid}"), BigInt::from(1), BigInt::one(), -d_s_k),
        // x_k = 0, d_s_k >= 0: derived unit `~x_k >= 1` × d_s_k.
        (false, false) => (
            format!("{uid}"),
            BigInt::from(-1),
            BigInt::zero(),
            d_s_k.clone(),
        ),
        // x_k = 0, d_s_k < 0: `x_k >= 0` × (-d_s_k).
        (false, true) => (
            format!("x{}", k + 1),
            BigInt::from(1),
            BigInt::zero(),
            -d_s_k,
        ),
    };
    let co = [(k, coeff)];
    let t = Term {
        token,
        coeffs: &co,
        rhs,
    };
    b.add(&t, &mult);
}

/// A row after reduction by a crisp assignment: `(pbp constraint id, nonzero
/// `(var, coeff)` pairs, rhs)`.
type ReducedRow = (usize, Vec<(usize, num_bigint::BigInt)>, num_bigint::BigInt);

/// Emit the VeriPB `pol` that reduces one `>=`-normalized row (`token`,
/// `coeffs`, `rhs`) by the crisp `assign`ment — each `Some((value, unit_id))`
/// entry substitutes that variable's fixed value into the row via
/// [`prooflog_fold_var`], leaving a constraint over only the still-free
/// variables. Returns the reduced row's id, coefficients, and rhs. When no
/// assigned variable appears in the row nothing is emitted and `orig_id` (with
/// the row unchanged) is returned.
///
/// This is the mechanism behind "use the reduced constraint in the `pol`": the
/// stored group dual is a dual of the LP reduced by the fixed variables, so its
/// multipliers must be applied to these reduced rows, not to the original ones.
/// The proof only *logs* each reduction; VeriPB checks it.
fn reduce_row(
    w: &mut crate::prooflog::PbpWriter<'_>,
    pb: &mut crate::prooflog::PolBuilder,
    orig_id: usize,
    token: &str,
    coeffs: &[(usize, num_bigint::BigInt)],
    rhs: &num_bigint::BigInt,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<ReducedRow> {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    use num_traits::{One, Zero};
    // Work on the row's own columns only: the fold touches no other column,
    // and a pass over every column per row is quadratic on a large model.
    if !coeffs
        .iter()
        .any(|(k, c)| !c.is_zero() && assign[*k].is_some())
    {
        return Ok((orig_id, coeffs.to_vec(), rhs.clone()));
    }
    pb.add(
        &Term {
            token: token.to_string(),
            coeffs,
            rhs: rhs.clone(),
        },
        &BigInt::one(),
    );
    // In increasing column order, with each column once, as a pass over all
    // columns would visit them.
    let mut columns: Vec<usize> = coeffs.iter().map(|&(k, _)| k).collect();
    columns.sort_unstable();
    columns.dedup();
    for &k in &columns {
        if let Some((v, uid)) = assign[k] {
            let a = pb.coeff(k).clone();
            if !a.is_zero() {
                prooflog_fold_var(pb, k, v, uid, &a);
            }
        }
    }
    let prog = pb.finish(None);
    let id = w.pol(&prog)?;
    let rc: Vec<(usize, BigInt)> = columns
        .iter()
        .filter_map(|&k| {
            let c = pb.coeff(k);
            if c.is_zero() {
                None
            } else {
                Some((k, c.clone()))
            }
        })
        .collect();
    let reduced_rhs = pb.rhs().clone();
    pb.reset(columns);
    Ok((id, rc, reduced_rhs))
}

/// Reduce a cached row *further* by any newly-fixed literal, in place. The row
/// `rr` is the latest reduced form `(id, coeffs, rhs)` (initially the original
/// row); [`reduce_row`] folds only the crisp variables still present (earlier
/// substitutions already zeroed their coefficients), so this substitutes exactly
/// the literals fixed since the last call and updates `rr` to the new id/row.
/// When nothing new is present the row (and its id) are unchanged and nothing is
/// emitted. This is the reduced-constraint map: each row carries the proof id of
/// its most-reduced form, so a `pol` — a group's or the final bound's — references
/// the row already reduced by the crisp closure, with no reconstruction.
fn reduce_cached(
    w: &mut crate::prooflog::PbpWriter<'_>,
    pb: &mut crate::prooflog::PolBuilder,
    rr: &mut ReducedRow,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<()> {
    let token = format!("{}", rr.0);
    *rr = reduce_row(w, pb, rr.0, &token, &rr.1, &rr.2, assign)?;
    Ok(())
}

/// Why [`emit_prooflog`] could not finish writing a proof.
///
/// `FractionalUpperBound` is input-dependent: a caller can set a non-integer
/// upper bound via [`crate::solver::Solver::set_upper_bound`], and the `.pbp`
/// upper-bound axiom `obj <= ub - 1` only makes sense for an integer `ub`.
///
/// `SelfCheckFailed` covers the emitter's provenance invariants — facts a
/// complete certificate log must supply but is missing: an rc-fixing group
/// without the upper-bound axiom its dual prices, or a converged crisp variable
/// with no derived unit to fold into the final bound. Per `VERIPB.md`'s "emit
/// faithful claims and let VeriPB check them": these are should-never-fire
/// invariants — if one does, the log is incomplete, an emitter/solver bug to
/// fix (never floored over), never a user-input error.
#[derive(Debug)]
pub enum ProofEmitError {
    /// Writing the `.opb` or `.pbp` failed.
    Io(io::Error),
    /// The upper bound is set but not an integer.
    FractionalUpperBound(Rational),
    /// A provenance invariant failed while assembling a `pol` or `rup` step;
    /// `detail` is the missing fact.
    SelfCheckFailed { detail: String },
}

impl ProofEmitError {
    fn self_check(detail: impl Into<String>) -> Self {
        ProofEmitError::SelfCheckFailed {
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for ProofEmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofEmitError::Io(e) => write!(f, "proof log I/O error: {e}"),
            ProofEmitError::FractionalUpperBound(ubv) => write!(
                f,
                "proof log unsupported: the upper bound axiom requires an \
                 integer upper bound, got {ubv}"
            ),
            ProofEmitError::SelfCheckFailed { detail } => write!(
                f,
                "proof log emitter is missing a required fact ({detail}); the \
                 certificate log is incomplete — an emitter/solver bug, not a \
                 user-input error — please report it"
            ),
        }
    }
}

impl std::error::Error for ProofEmitError {}

impl From<io::Error> for ProofEmitError {
    fn from(e: io::Error) -> Self {
        ProofEmitError::Io(e)
    }
}

/// Close an infeasibility refutation whose contradiction has been derived.
///
/// A ub-dependent refutation (rc-fixings rest on the unchecked `obj <= ub-1`
/// axiom) refutes `obj <= ub-1`, i.e. certifies the lower bound `obj >= ub`. A
/// ub-independent one (no axiom) is unconditional infeasibility, optimum +∞.
/// `used_axiom ⇔ ub.is_some()`.
fn conclude_infeasible(
    w: &mut crate::prooflog::PbpWriter<'_>,
    ub: Option<Rational>,
    objective_offset: i64,
    used_axiom: bool,
    logged_solution: bool,
) -> Result<ProofSummary, ProofEmitError> {
    use num_bigint::BigInt;
    use num_traits::Zero;
    w.raw("output NONE;")?;
    let lb = match ub {
        Some(u) => {
            let lb = BigInt::from(*u.numer()) + objective_offset;
            w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
            lb
        }
        None => {
            w.raw("conclusion BOUNDS INF INF;")?;
            BigInt::zero()
        }
    };
    w.raw("end pseudo-Boolean proof;")?;
    Ok(ProofSummary {
        used_unchecked_axiom: used_axiom,
        logged_solution,
        lower_bound: lb,
        infeasible: true,
    })
}

/// Emit an OPB 0/1 ILP and a VeriPB (`.pbp`) cutting-planes proof of the lower
/// bound that certifies every reduced-cost fixing. See [`crate::prooflog`] for
/// the proof shape and scope (non-negative objective; inequalities and
/// equalities, the latter split into `>=`/`<=` rows); callers must validate the
/// scope first, and must ensure the converged dual reconstructs the bound (no
/// rounding-zero loss).
///
/// `obj` is the original objective (for the OPB and the conclusion), and
/// `objective_offset` a constant added to it: it is written as the OPB
/// objective's constant term and added to every bound the conclusion states,
/// and nothing else sees it. `eff_obj`
/// is the solver's internal objective the dual is consistent with — they differ
/// when the upper-bound ceiling clamps a coefficient (`eff_obj_k <= obj_k`). The
/// gap is bridged with `(obj_k - eff_obj_k)·(x_k >= 0)` axioms so the bound,
/// derived in `eff_obj` space, lifts to the real objective.
///
/// On error, `opb` and `pbp` may already hold a partially written stream (the
/// `.opb` is written in full up front, but the `.pbp` can fail midway through
/// a group's `pol` or the final bound); callers must discard both outputs
/// rather than treat them as a usable partial proof.
#[allow(clippy::too_many_arguments)]
pub fn emit_prooflog(
    problem: &Problem<'_>,
    obj: &[i64],
    objective_offset: i64,
    eff_obj: &[i64],
    ub: Option<Rational>,
    incumbent: Option<&[bool]>,
    rc: &ReducedCosts,
    groups: &[RcFixGroup],
    bc_forced: &[(VarId, bool, usize)],
    learned: &[LoggedRow<'_>],
    goal: ProofGoal<'_>,
    opb: &mut dyn Write,
    pbp: &mut dyn Write,
) -> Result<ProofSummary, ProofEmitError> {
    use crate::prooflog::{
        BigRational, PbpWriter, PolBuilder, Term, denom_lcm, opb_rows, rat_to_big, write_opb,
    };
    use num_bigint::BigInt;
    use num_traits::{One, Signed, Zero};

    let matrix = problem.matrix;
    let nv = obj.len();
    let nc = matrix.num_constraints();
    debug_assert!(
        obj.iter().zip(eff_obj).all(|(&o, &e)| o >= e),
        "bridge requires eff_obj <= obj componentwise"
    );

    // ---- OPB: the LP as a 0/1 ILP ----
    // A learned row is not part of the model: the proof derives it.
    let mut derived = vec![false; nc];
    for c in learned.iter().filter_map(|entry| entry.row) {
        derived[c.0 as usize] = true;
    }
    write_opb(opb, obj, objective_offset, matrix, &derived)?;

    // Row layout: each inequality is one `>=` row; each equality is a `>=` row
    // plus a `<=` row (`Σ −a x >= −b`). A `pol` selects the row whose
    // non-negative multiplier matches the sign of the (signed) dual.
    let mut rows = opb_rows(matrix, &derived);

    // One constraint's pol forms: the `>=` row (`coeffs`/`rhs`) and, for an
    // equality, the `<=` row (`neg_coeffs`/`neg_rhs` = the `>=` form negated).
    // Row proof ids live in `rows` (`ge_id`/`le_id`); the reduced-constraint map
    // below seeds its entries from these.
    struct CConstr {
        coeffs: Vec<(usize, BigInt)>,
        neg_coeffs: Vec<(usize, BigInt)>,
        rhs: BigInt,
        neg_rhs: BigInt,
    }
    let cterms: Vec<CConstr> = (0..nc)
        .map(|i| {
            let cid = ConstraintId(i as u32);
            let coeffs: Vec<(usize, BigInt)> = matrix
                .row(cid)
                .map(|(j, a)| (j.0 as usize, BigInt::from(a)))
                .collect();
            let rhs = BigInt::from(matrix.rhs(cid));
            let (neg_coeffs, neg_rhs) = match rows.le_id[i] {
                Some(_) => {
                    let neg: Vec<(usize, BigInt)> = coeffs.iter().map(|(j, a)| (*j, -a)).collect();
                    (neg, -&rhs)
                }
                None => (Vec::new(), BigInt::zero()),
            };
            CConstr {
                coeffs,
                neg_coeffs,
                rhs,
                neg_rhs,
            }
        })
        .collect();
    // Reduced-constraint map: the latest reduced form of each row's `>=`
    // orientation and (for an equality) its `<=` orientation, seeded to the
    // original rows. Every reduction (a group's or the final bound's) folds the
    // crisp literals fixed since the row was last reduced and rewrites the entry
    // to the new proof id, so a later `pol` references the row already reduced by
    // the crisp closure — no reconstruction, no fold accounting.
    let mut red_ge: Vec<ReducedRow> = (0..nc)
        .map(|i| {
            (
                rows.ge_id[i],
                cterms[i].coeffs.clone(),
                cterms[i].rhs.clone(),
            )
        })
        .collect();
    let mut red_le: Vec<Option<ReducedRow>> = (0..nc)
        .map(|i| {
            rows.le_id[i].map(|le| (le, cterms[i].neg_coeffs.clone(), cterms[i].neg_rhs.clone()))
        })
        .collect();
    // Bridge effective-objective coefficients up to the real objective with
    // `(obj_k - eff_obj_k)·(x_k >= 0)` (valid: obj_k >= eff_obj_k, x_k >= 0).
    let add_bridge = |b: &mut PolBuilder, d: &BigInt| {
        for k in 0..nv {
            let gap = obj[k] - eff_obj[k];
            if gap != 0 {
                let co = [(k, BigInt::from(1))];
                let t = Term {
                    token: format!("x{}", k + 1),
                    coeffs: &co,
                    rhs: BigInt::zero(),
                };
                b.add(&t, &(d * BigInt::from(gap)));
            }
        }
    };

    // ---- PBP header ----
    let mut w = PbpWriter::new(pbp);
    w.header(rows.total)?;

    // ---- learned rows (§9.5), in the order they were learned ----
    // Each is derived by the `pol` of its derivation, which cites model rows
    // and earlier learned constraints; a row in the matrix is then stated by
    // `ia` as the solver holds it. A removed one is `0 ≥ 0`. A learned row in
    // the matrix then stands for its `≥` row.
    //
    // A step of a later row's derivation (an intermediate resolvent of
    // conflict analysis) that the rest of the chain cites once is not written:
    // its expression goes inside the `pol` that cites it, so an analysis
    // leaves the checker one constraint, not one per resolution step. One
    // cited more often is written and cited by id; one never cited is not
    // needed.
    let mut cites = vec![0u32; learned.len()];
    for entry in learned {
        if let Some(derivation) = entry.derivation {
            derivation.for_each_cited(|r| {
                if let CutRow::Learned(k) = r {
                    cites[k] += 1;
                }
            });
        }
    }
    // Not written: an intermediate whose expression is inlined, or unused.
    const NOT_WRITTEN: usize = usize::MAX;
    let mut inlined: Vec<Option<String>> = vec![None; learned.len()];
    let mut learned_ids: Vec<usize> = Vec::with_capacity(learned.len());
    for (index, entry) in learned.iter().enumerate() {
        let id = match entry.derivation {
            None => w.rup(">= 0")?,
            Some(derivation) => {
                let lines = derivation
                    .veripb_lines(|e, le| match e {
                        CutRow::Row(e) => {
                            let i = e.0 as usize;
                            if le {
                                rows.le_id[i]
                            } else {
                                Some(rows.ge_id[i])
                            }
                            .map(|id| id.to_string())
                        }
                        CutRow::Learned(k) => inlined[k].take().or_else(|| {
                            learned_ids
                                .get(k)
                                .filter(|&&id| id != NOT_WRITTEN)
                                .map(|id| id.to_string())
                        }),
                    })
                    .ok_or_else(|| ProofEmitError::SelfCheckFailed {
                        detail: format!("learned constraint {index} cites a row with no proof id"),
                    })?;
                if entry.row.is_none() && derivation.definition.is_none() && cites[index] <= 1 {
                    if cites[index] == 1
                        && let [line] = lines.as_slice()
                    {
                        let expr = line.strip_prefix("pol ").and_then(|l| l.strip_suffix(';'));
                        inlined[index] = expr.map(str::to_owned);
                    }
                    if cites[index] == 0 || inlined[index].is_some() {
                        learned_ids.push(NOT_WRITTEN);
                        continue;
                    }
                }
                let mut from = None;
                for line in &lines {
                    from = Some(w.line(line)?);
                }
                match (from, entry.row) {
                    // A step of a later row's derivation, or a slack's
                    // definition, is what its lines derive; the analysis never
                    // holds it as a row.
                    (Some(from), None) => from,
                    (Some(from), Some(_)) => {
                        w.implied(&veripb_row(entry.terms, entry.rhs), from)?
                    }
                    (None, _) => w.rup(&veripb_row(entry.terms, entry.rhs))?,
                }
            }
        };
        learned_ids.push(id);
        if let Some(c) = entry.row {
            rows.ge_id[c.0 as usize] = id;
            red_ge[c.0 as usize].0 = id;
        }
    }

    // ---- the cutoff: obj <= ub-1  <=>  Σ -obj_j x_j >= 1-ub ----
    // Derived from a logged solution worth `ub` when the caller supplied one
    // (VeriPB rule `soli`), and asserted as an unchecked axiom (rule `a`)
    // otherwise. Either way the constraint that enters the database is the
    // same, so everything downstream reduces and prices it identically.
    let mut used_axiom = false;
    let mut logged_solution = false;
    // The cutoff constraint's reduced form (map entry): its pbp id, coeffs, rhs,
    // reduced by the crisp prefix as the group `pol`s consume it.
    let mut red_ub: Option<ReducedRow> = None;
    // Scratch for `reduce_cached`, emptied after each row it reduces.
    let mut reduce_scratch = crate::prooflog::PolBuilder::new(nv);
    if let Some(ubv) = ub {
        if *ubv.denom() != 1 {
            return Err(ProofEmitError::FractionalUpperBound(ubv));
        }
        let rhs = BigInt::one() - BigInt::from(*ubv.numer());
        let coeffs: Vec<(usize, BigInt)> = obj
            .iter()
            .enumerate()
            .filter(|&(_, &o)| o != 0)
            .map(|(j, &o)| (j, BigInt::from(-o)))
            .collect();
        let id = match incumbent {
            Some(assignment) => {
                logged_solution = true;
                w.solution_improving(assignment, &BigInt::from(*ubv.numer()))?
            }
            None => {
                let mut body = String::new();
                for (j, c) in &coeffs {
                    body.push_str(&format!(" {} x{}", c, j + 1));
                }
                body.push_str(&format!(" >= {rhs}"));
                used_axiom = true;
                w.axiom(&body)?
            }
        };
        red_ub = Some((id, coeffs, rhs));
    }

    // ---- per-group rc-fixing certificates ----
    // BC-forced facts are `rup` units, rc-fixings are reduced-cost `pol`
    // derivations. The BC-forced closure is a *consumed solver fact*
    // (`bc_forced`: each literal tagged with the rc-fixed prefix length at which
    // it became forced) — no propagation is re-run here. Each BC literal is
    // emitted just before the first group whose `prefix_len() ≥` its tag, so it
    // sits in VeriPB's database (and folds into that group's `pol`s) exactly when
    // it is RUP-derivable from the rows plus the earlier groups' fixings. VeriPB
    // re-derives the propagation itself; the tag only fixes the interleave.
    // Current crisp assignment for row reduction: `Some((value, derived-unit id))`
    // for every variable fixed by an earlier group or forced by bound consistency.
    // `reduce_row` substitutes these into the rows the group dual prices.
    let mut crisp: Vec<Option<(bool, usize)>> = vec![None; nv];
    let mut bc_unit_id: Vec<Option<usize>> = vec![None; nv];
    // Constraint id of each rc-fixing's derived `rup` unit. Kept separate from
    // `bc_unit_id`: group `pol`s floor rc-fixed co-variables (matching the
    // group-dual identity `verify_rc_fix_certificate` checks), while the *final*
    // bound `pol` folds the whole crisp closure — rc-fixed units included.
    let mut rc_unit_id: Vec<Option<usize>> = vec![None; nv];
    // Cursor into `bc_forced`; `emit_bc_up_to(prefix)` emits every not-yet-emitted
    // literal with `tag <= prefix` as a `rup` unit and seeds `crisp` /
    // `bc_unit_id` so the group's reduced rows and the final `pol` fold it.
    let mut bc_cursor = 0usize;
    macro_rules! emit_bc_up_to {
        ($prefix:expr) => {{
            let prefix: usize = $prefix;
            while bc_cursor < bc_forced.len() && bc_forced[bc_cursor].2 <= prefix {
                let (j, vv, _) = bc_forced[bc_cursor];
                bc_cursor += 1;
                let ji = j.0 as usize;
                // Emit every BC-forced literal (dedup only). A variable that is
                // *also* rc-fixed is still derived here via its BC `rup` unit; the
                // group loop then skips its redundant reduced-cost `pol`.
                if bc_unit_id[ji].is_some() {
                    continue;
                }
                let lit = if vv {
                    format!("+1 x{}", ji + 1)
                } else {
                    format!("+1 ~x{}", ji + 1)
                };
                let id = w.rup(&format!("{lit} >= 1"))?;
                bc_unit_id[ji] = Some(id);
                crisp[ji] = Some((vv, id));
            }
        }};
    }

    for group in groups.iter() {
        // rc-fixing groups rest on the upper-bound axiom (the group dual prices
        // the ub row). Without it the group `pol`s would reference a row that was
        // never emitted.
        if red_ub.is_none() {
            return Err(ProofEmitError::self_check(
                "rc-fixing groups require an upper-bound axiom",
            ));
        }
        // Emit every BC fact forced before this group as a `rup` unit; they enter
        // `crisp` so the reduced rows below substitute them.
        emit_bc_up_to!(group.prefix_len());
        // Group dual: clear denominators and form D·slack.
        let slacks: Vec<Rational> = (0..nc).map(|i| group.multiplier(i)).collect();
        let d = denom_lcm(slacks.iter().copied());
        let m: Vec<BigInt> = slacks
            .iter()
            .map(|&s| (rat_to_big(s) * BigRational::from(d.clone())).to_integer())
            .collect();
        // Reduce each participating row and the ub axiom by the literals fixed
        // since they were last reduced, updating the reduced-constraint map
        // (reduce-from-previous: earlier groups' substitutions already zeroed
        // their columns, so only this prefix's new fixings are folded now). The
        // stored group dual is a dual of that reduced LP, so its multipliers price
        // these reduced rows; the group's own fixings stay free.
        for i in 0..nc {
            if m[i].is_zero() {
                continue;
            }
            if m[i].is_positive() {
                reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
            } else {
                let le = red_le[i]
                    .as_mut()
                    .expect("negative multiplier needs a `<=` row");
                reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
            }
        }
        reduce_cached(
            &mut w,
            &mut reduce_scratch,
            red_ub.as_mut().unwrap(),
            &crisp,
        )?;

        // Already derived as a BC `rup` unit with the same value (the variable
        // is both BC-forced and rc-fixed): the literal is in the database and
        // needs nothing more. A BC unit with the *opposite* value is a conflict
        // between the two (a later solve's row forcing the literal an earlier
        // rc-fixing ruled out), and the fixing's derivation is what the
        // refutation needs, so it is still derived.
        let pending = |crisp: &[Option<(bool, usize)>], ji: usize, v: bool| {
            !(bc_unit_id[ji].is_some() && crisp[ji].map(|(value, _)| value) == Some(v))
        };
        if !group
            .fixings()
            .iter()
            .any(|&(j, v)| pending(&crisp, j.0 as usize, v))
        {
            continue;
        }
        // One `pol` per group: `Σ m_i · reduced_row_i + D · reduced_ub`, the
        // group dual's bound against the cutoff. Every variable the group fixes
        // has a reduced cost above the gap it leaves, so this one constraint
        // propagates each fixing, and each is then a `rup` unit. VeriPB checks
        // that it does; the emitter does not.
        let mut b = PolBuilder::new(nv);
        for i in 0..nc {
            if m[i].is_zero() {
                continue;
            }
            let (id, coeffs, rhs) = if m[i].is_positive() {
                &red_ge[i]
            } else {
                red_le[i]
                    .as_ref()
                    .expect("negative multiplier needs a `<=` row")
            };
            let t = Term {
                token: format!("{id}"),
                coeffs,
                rhs: rhs.clone(),
            };
            b.add(&t, &m[i].abs());
        }
        let (uid, ucoeffs, urhs) = red_ub.as_ref().unwrap();
        let t = Term {
            token: format!("{uid}"),
            coeffs: ucoeffs,
            rhs: urhs.clone(),
        };
        b.add(&t, &d);
        let prog = b.finish(None);
        w.pol(&prog)?;
        for &(j, v) in group.fixings() {
            let ji = j.0 as usize;
            if !pending(&crisp, ji, v) {
                continue;
            }
            let lit = if v {
                format!("+1 x{}", ji + 1)
            } else {
                format!("+1 ~x{}", ji + 1)
            };
            let id = w.rup(&format!("{lit} >= 1"))?;
            rc_unit_id[ji] = Some(id); // the `rup` unit, for the final fold
            crisp[ji] = Some((v, id));
        }
    }
    // Flush any BC facts forced only by the last group's fixings (tag beyond every
    // group's prefix), so the final bound `pol` can fold the full closure.
    emit_bc_up_to!(usize::MAX);

    // The shared prefix above derived every rc-fixing literal into VeriPB's
    // constraint database. The Bound goal now reconstructs `obj >= ceil(δ_∅)`
    // from the converged dual; the Infeasible goal instead closes with a `rup`
    // contradiction — VeriPB replays the same integer unit propagation (RUP ⊇ our
    // BC) over those fixings and the rows to reach the empty clause.
    let (final_bound, bc_closure, refute): (Rational, &[Option<bool>], bool) = match goal {
        ProofGoal::Bound {
            final_bound,
            bc_closure,
            refute,
        } => (final_bound, bc_closure, refute),
        ProofGoal::Infeasible { farkas_ray } => {
            match farkas_ray {
                // Elementary-projection (LP) conflict: the ray is a non-negative
                // combination of the (reduced) rows that derives `0 >= positive`.
                // Price each row reduced by the full crisp closure, then floor
                // every residual variable to its box bound — the reduction has
                // already substituted the crisp columns, so a crisp variable
                // contributes no residual and a free one is cancelled against
                // `x_k >= 0` / `~x_k >= 0`. One `pol`, checked by VeriPB.
                Some(ray) => {
                    let dscale = denom_lcm(ray.iter().copied());
                    let m: Vec<BigInt> = ray
                        .iter()
                        .map(|&r| (rat_to_big(r) * BigRational::from(dscale.clone())).to_integer())
                        .collect();
                    for i in 0..nc {
                        if m[i].is_zero() {
                            continue;
                        }
                        if m[i].is_positive() {
                            reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
                        } else {
                            let le = red_le[i]
                                .as_mut()
                                .expect("negative Farkas multiplier needs a `<=` row");
                            reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
                        }
                    }
                    let mut b = PolBuilder::new(nv);
                    for i in 0..nc {
                        if m[i].is_zero() {
                            continue;
                        }
                        let (id, coeffs, rhs) = if m[i].is_positive() {
                            &red_ge[i]
                        } else {
                            red_le[i]
                                .as_ref()
                                .expect("negative Farkas multiplier needs a `<=` row")
                        };
                        b.add(
                            &Term {
                                token: format!("{id}"),
                                coeffs,
                                rhs: rhs.clone(),
                            },
                            &m[i].abs(),
                        );
                    }
                    // Drive every residual variable coefficient to zero against its
                    // box bound, leaving a term-free `0 >= B` with `B > 0`.
                    for k in 0..nv {
                        let residual = b.coeff(k).clone();
                        prooflog_floor_var(&mut b, k, &residual);
                    }
                    if b.tokens_is_empty() {
                        // A ray with no surviving rows cannot witness a
                        // contradiction; fall back to the `rup` refutation.
                        w.rup(">= 1")?;
                    } else {
                        let prog = b.finish(None);
                        w.pol(&prog)?;
                    }
                }
                // Bound-consistency conflict: a `rup` contradiction VeriPB replays
                // by integer unit propagation over the derived fixings and rows.
                None => {
                    w.rup(">= 1")?;
                }
            }
            return conclude_infeasible(&mut w, ub, objective_offset, used_axiom, logged_solution);
        }
    };

    // ---- final dual: obj >= ceil(δ_∅) ----
    // Price the converged dual over the rows reduced by the full crisp closure
    // (the reduced-constraint map, filled by the groups and completed here).
    // Because the reduced rows already substitute every fixed variable, the bound
    // is the plain dual sum, plus each forced-to-1 variable's objective banked on
    // its derived unit `x_k >= 1`, plus a trivial `x_k >= 0` lift for forced-to-0
    // and each free variable floored by its reduced cost — the `verify_dual`
    // identity over the reduced LP. No reconstruction and no fold accounting: with
    // the fixed columns gone, a forced-to-1 variable banks the *full* `d·obj_k`
    // directly, so `δ_∅` lands exactly. The emitter only logs; VeriPB verifies.
    let slacks: Vec<Rational> = (0..nc)
        .map(|i| to_r(rc.rc_slack(ConstraintId(i as u32))))
        .collect();
    let reported = rat_to_big(final_bound).ceil().to_integer();
    let d = denom_lcm(slacks.iter().copied());
    let m: Vec<BigInt> = slacks
        .iter()
        .map(|&s| (rat_to_big(s) * BigRational::from(d.clone())).to_integer())
        .collect();
    // Complete the map: reduce every priced row by whatever crisp literal it has
    // not yet folded (a row no group touched is reduced here for the first time).
    for i in 0..nc {
        if m[i].is_zero() {
            continue;
        }
        if m[i].is_positive() {
            reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
        } else {
            let le = red_le[i]
                .as_mut()
                .expect("negative multiplier needs a `<=` row");
            reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
        }
    }
    let mut b = PolBuilder::new(nv);
    for i in 0..nc {
        if m[i].is_zero() {
            continue;
        }
        let (id, coeffs, rhs) = if m[i].is_positive() {
            &red_ge[i]
        } else {
            red_le[i]
                .as_ref()
                .expect("negative multiplier needs a `<=` row")
        };
        b.add(
            &Term {
                token: format!("{id}"),
                coeffs,
                rhs: rhs.clone(),
            },
            &m[i].abs(),
        );
    }
    add_bridge(&mut b, &d);
    // Lift each variable's coefficient to `d·obj_k`. A forced-to-1 variable banks
    // `d·obj_k` on its derived unit `x_k >= 1`; a forced-to-0 one lifts off the
    // trivial `x_k >= 0` (banking nothing, since its column is already reduced
    // out); a free one is floored by its reduced cost. A variable the solver
    // reports as forced but for which no derived unit was logged is missing
    // provenance — a hard error, never floored over.
    //
    // A negative objective column (`d·obj_k < 0`) needs the complement axiom: a
    // `pol` multiplier is non-negative, so the derived unit / box axiom whose
    // coefficient shares the sign of `d·obj_k` is priced by `|d·obj_k|`. The
    // banked bound is identical — for a negative column the objective term is
    // minimized at `x_k = 1`, so a forced-to-1 variable's box upper bound banks
    // the same `d·obj_k` the (positive-only) derived unit would.
    for (k, &ok) in obj.iter().enumerate() {
        let d_obj_k = &d * BigInt::from(ok);
        match bc_closure.get(k).copied().flatten() {
            Some(true) => {
                // `uid` is required as the forcing's provenance even when the
                // negative-column branch banks off the box instead.
                let uid = crisp[k].map(|(_, id)| id).ok_or_else(|| {
                    ProofEmitError::self_check(format!(
                        "converged crisp var x{} lacks a derived unit",
                        k + 1
                    ))
                })?;
                if d_obj_k.is_positive() {
                    let co = [(k, BigInt::from(1))];
                    b.add(
                        &Term {
                            token: format!("{uid}"),
                            coeffs: &co,
                            rhs: BigInt::one(),
                        },
                        &d_obj_k,
                    );
                } else if d_obj_k.is_negative() {
                    // Box upper bound `x_k <= 1` as `~x_k >= 0` (`-x_k >= -1`),
                    // priced by `|d·obj_k|`: banks `d·obj_k` on both coeff and rhs.
                    let co = [(k, BigInt::from(-1))];
                    b.add(
                        &Term {
                            token: format!("~x{}", k + 1),
                            coeffs: &co,
                            rhs: BigInt::from(-1),
                        },
                        &(-&d_obj_k),
                    );
                }
            }
            Some(false) => {
                let uid = crisp[k].map(|(_, id)| id).ok_or_else(|| {
                    ProofEmitError::self_check(format!(
                        "converged crisp var x{} lacks a derived unit",
                        k + 1
                    ))
                })?;
                if d_obj_k.is_positive() {
                    let co = [(k, BigInt::from(1))];
                    b.add(
                        &Term {
                            token: format!("x{}", k + 1),
                            coeffs: &co,
                            rhs: BigInt::zero(),
                        },
                        &d_obj_k,
                    );
                } else if d_obj_k.is_negative() {
                    // Derived unit `~x_k >= 1` (`-x_k >= 0`), priced by
                    // `|d·obj_k|`: banks nothing (rhs 0), matching x_k = 0.
                    let co = [(k, BigInt::from(-1))];
                    b.add(
                        &Term {
                            token: format!("{uid}"),
                            coeffs: &co,
                            rhs: BigInt::zero(),
                        },
                        &(-&d_obj_k),
                    );
                }
            }
            None => {
                let residual = b.coeff(k) - &d_obj_k;
                prooflog_floor_var(&mut b, k, &residual);
            }
        }
    }
    // A logged solution makes `obj <= ub - 1` a checked constraint rather than an
    // assumption, so the bound derived under it is a claim about the problem
    // itself. A `δ_∅` past the cutoff says that restricted system is
    // contradictory — nothing beats the logged solution — and the strongest
    // thing then true of the problem is `obj >= ub`. Claiming the derived value
    // instead would be claiming the logged solution does not exist, and VeriPB
    // rejects it on exactly those grounds.
    let lb = match ub.filter(|_| logged_solution) {
        Some(u) if reported > BigInt::from(*u.numer()) => BigInt::from(*u.numer()),
        _ => reported,
    } + objective_offset;
    // `δ_∅` may collapse to 0 (all multipliers zero), leaving nothing to combine.
    // The claim `obj >= 0` is still vacuously true, but the conclusion is checked
    // against the constraint database, which for a model with no rows is empty, so
    // derive the trivially-true empty constraint to carry it. Otherwise emit the
    // reconstructed `pol` and let VeriPB check it.
    if b.tokens_is_empty() {
        w.rup(">= 0")?;
    } else {
        let prog = b.finish(Some(&d));
        w.pol(&prog)?;
    }
    // A bound past the objective's range over the box: the derived constraint
    // has a right-hand side above its coefficient sum, so it propagates to a
    // contradiction on its own.
    if refute {
        w.rup(">= 1")?;
        return conclude_infeasible(&mut w, ub, objective_offset, used_axiom, logged_solution);
    }

    w.raw("output NONE;")?;
    w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
    w.raw("end pseudo-Boolean proof;")?;

    Ok(ProofSummary {
        used_unchecked_axiom: used_axiom,
        logged_solution,
        lower_bound: lb,
        infeasible: false,
    })
}

pub fn vac(
    problem: &Problem<'_>,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
) -> StopReason {
    vac_with_stats(
        problem,
        rc,
        ticks,
        on_event,
        upper_bound,
        rc_fixed,
        verify_dual_each_iteration,
        false,
        PropagationOptions::default(),
        DEFAULT_FOLD_MIN,
        ScheduleOptions::default(),
        &mut VacStats::default(),
        &mut CertLog::new(verify_dual_each_iteration),
        None,
        &mut Propagators::empty(),
        &mut LearnedRows::default(),
    )
}

/// Which optional propagation steps the main loop runs. The knapsack step is
/// off by default; the others are on, and turning one off is a measurement
/// switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropagationOptions {
    /// The knapsack step of propagation (§7.2).
    pub knapsack: bool,
    /// Guided replay of the previous iteration's productive propagator calls.
    pub replay: bool,
    /// When integer conflict analysis learns cutting planes (§9.5).
    pub cuts: CutMode,
    /// Whether it also learns a row whose derivation rounds nothing, a
    /// non-negative combination of the model's rows that the LP implies.
    pub linear_cuts: bool,
    /// Whether learned rows propagate after the model's rows and the groups,
    /// except the row just learned, which propagates first in the pass that
    /// follows it.
    pub learned_last: bool,
    /// Whether the enqueue scan skips rows known quiet (§7.2). Off, every row
    /// is scheduled every pass; a quiet row deduces nothing, but rows queued
    /// at the scan run earlier than a fixing would have queued them, so the
    /// trajectory can differ. A measurement and checking switch.
    pub quiet_rows: bool,
    /// A seed for the varied order of the queue, or `None` to keep the scan's
    /// order throughout. In the varied order the instances a pass starts with
    /// are shuffled within each queue level, and so are the knapsack offers;
    /// the levels keep their order. It moves the trajectory, not what a pass
    /// can deduce. Which passes use it is `queue_vary_on_stall`'s choice.
    pub queue_seed: Option<u64>,
    /// With a seed, pop a random pending instance of the lowest level at
    /// every step rather than shuffling the pass's queue once.
    pub queue_random_pick: bool,
    /// With a seed, choose pass by pass between the default order and the
    /// varied one (shuffled, or random picks), greedily by the bound each
    /// gained per tick (`queue::OrderChoice`).
    pub queue_adaptive: bool,
    /// With a seed, keep the default order until the restarts would end the
    /// solve, then restart once more and run every later pass in the varied
    /// order. On by default; off, every pass is varied.
    pub queue_vary_on_stall: bool,
}

/// The default seed of the varied queue order (`PropagationOptions::queue_seed`).
/// The default order runs until the restarts stall, and the varied order
/// after that: on PB25 and MaxSAT 2024 this raised the bound on 78 of 460
/// instances whose bound depends on the order and lowered none, at 12% more
/// ticks (geometric mean; NOTEBOOK.md).
pub const DEFAULT_QUEUE_SEED: u64 = 1;

impl Default for PropagationOptions {
    fn default() -> Self {
        Self {
            knapsack: false,
            replay: true,
            cuts: CutMode::Off,
            linear_cuts: true,
            learned_last: true,
            quiet_rows: true,
            queue_seed: Some(DEFAULT_QUEUE_SEED),
            queue_random_pick: false,
            queue_adaptive: false,
            queue_vary_on_stall: true,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn vac_with_stats(
    problem: &Problem<'_>,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
    pure_lp: bool,
    propagation: PropagationOptions,
    fold_min: usize,
    schedule: ScheduleOptions,
    stats: &mut VacStats,
    cert: &mut CertLog,
    out_crisp: Option<&mut Vec<Option<bool>>>,
    groups: &mut Propagators,
    learned: &mut LearnedRows,
) -> StopReason {
    crate::trace_scope!("vac");
    let knapsack_propagation = propagation.knapsack;
    let mut queue_rng = propagation.queue_seed.map(crate::queue::QueueRng::new);
    let mut order_choice = (propagation.queue_adaptive && queue_rng.is_some())
        .then(crate::queue::OrderChoice::default);
    // Under `queue_vary_on_stall`, whether the solve has stalled in the
    // default order and switched to the varied one. The adaptive choice
    // decides every pass itself, so it overrides the switch.
    let vary_on_stall =
        propagation.queue_vary_on_stall && order_choice.is_none() && queue_rng.is_some();
    let mut stalled = false;
    let mut nc = problem.matrix.num_constraints();
    let nv = problem.var_index.num_vars();
    // Rows learned inside conflict analysis join the matrix during the run
    // (§9.5); the first copies the matrix and its column index here. The
    // propagator families keep the model they were built for, `problem`.
    let mut grown: Option<(ConstraintMatrix, VariableIndex)> = None;
    macro_rules! current {
        () => {
            match &grown {
                Some((matrix, var_index)) => Problem {
                    matrix,
                    var_index,
                    obj: problem.obj,
                    var_names: problem.var_names,
                },
                None => Problem {
                    matrix: problem.matrix,
                    var_index: problem.var_index,
                    obj: problem.obj,
                    var_names: problem.var_names,
                },
            }
        };
    }

    // Pure-LP mode: ignore the upper bound, which disables every reduced-cost
    // fixing path (the entry scan, FOIC's fixing, and the per-step fixing are all
    // gated on `Some(ub)`). BC-forcing is disabled separately in `prepare_pass`
    // (the closure is built empty, see `rebuild_BC_closure`). Together these leave
    // δ_∅ a pure LP-dual bound the terminal `verify_dual` can reconstruct exactly.
    let upper_bound = if pure_lp { None } else { upper_bound };
    // The objective's range over the box: a bound past it proves infeasibility,
    // with or without an upper bound.
    let obj_box = objective_box(problem.obj);

    // Build rc_fixed_set from the incoming rc_fixed list.
    let mut rc_fixed_set: Vec<Option<bool>> = vec![None; nv];
    for &(j, v) in rc_fixed.iter() {
        rc_fixed_set[j.0 as usize] = Some(v);
    }

    // Crisp closure assignment (rc-fixed *and* BC-forced literals), maintained
    // by `prepare_pass`. This is the fixed context conflict analysis folds into
    // the effective RHS; `rc_fixed_set` above stays pristine (rc-fixed only) for
    // FOIC and the rc-fixing scans, which consult `crisp_set` only to refuse
    // re-fixing an already-BC-forced literal (see `rc_fix_candidate`). Declared
    // before the entry scan (where it is still all-`None`: no closure exists
    // until `prepare_pass` below) so every scan takes the same context.
    let mut crisp_set: Vec<Option<bool>> = vec![None; nv];

    if let Some(ub) = upper_bound {
        rc_fix_scan(
            nv,
            rc,
            ub,
            &crisp_set,
            &mut RcFixSink {
                set: &mut rc_fixed_set,
                list: rc_fixed,
            },
            ticks,
        );
        cert.record(rc, nc, rc_fixed);
    }

    groups.layout(nc, nv);
    let mut root_cache =
        RootClosureCache::new(problem.matrix, nv, pure_lp, fold_min, cert.enabled, groups);
    root_cache.quiet.enabled = propagation.quiet_rows;
    root_cache.quiet.knapsack_runs = knapsack_propagation;
    let mut out_crisp = out_crisp;
    // The best dual solution a perturbed solve has left behind
    // ([`PerturbOptions`]); the solve reports it if nothing later beats it.
    let mut best_dual: Option<BestDual> = None;
    macro_rules! finish {
        ($reason:expr) => {{
            if restore_best(&best_dual, rc, rc_fixed, &crisp_set) {
                stats.perturb_restored = true;
            }
            groups.report(stats);
            if cert.enabled {
                cert.bc_forced = std::mem::take(&mut root_cache.bc_log);
            }
            // The closure export belongs with the `bc_log` transfer above: both
            // hand the stopping state to the certificate. `crisp_set` is exactly
            // what `bank_closure_forcings` has banked into `delta_zero`, so a
            // solve that stops early (budget, conflict) must export it too — the
            // emitter otherwise reads a stale (on a first solve, empty) closure,
            // treats every BC-forced variable as free, and folds the trivial
            // `x_k >= 0` axiom in place of the derived unit that banked the
            // bound.
            // A stop between an rc-fixing and the next `prepare_pass` (the budget
            // check after F∅IC) leaves those fixings out of `crisp_set`; they
            // are fixed all the same, and their columns are gone from the dual
            // the proof prices, so export them with the closure.
            if let Some(out) = out_crisp.as_deref_mut() {
                out.clear();
                out.extend_from_slice(&crisp_set);
                for &(j, v) in rc_fixed.iter() {
                    out[j.0 as usize].get_or_insert(v);
                }
            }
            return $reason;
        }};
    }
    macro_rules! stop_past_box {
        () => {
            if exceeds_box(rc, obj_box) {
                finish!(StopReason::Infeasible(InfeasibilitySource::ObjectiveBox));
            }
        };
    }
    // The root closure length the families last saw
    // ([`Propagators::root_closure_changed`]); it only grows.
    let mut closure_seen =
        match root_cache.prepare_pass(problem, rc, ticks, rc_fixed, &mut crisp_set, groups) {
            Ok(root_len) => {
                groups.root_closure_changed(problem.matrix, &root_cache.root_trail, ticks);
                Some(root_len)
            }
            // Conflict returns skip the tail that hands `bc_log` to the certificate
            // (below), so an Infeasible (BoundConsistency) proof would see an empty
            // `bc_forced` and lose the root-closure literals its group `pol`s must
            // fold. Transfer here too before bailing out.
            Err(reason) => finish!(reason),
        };

    // If the unconditional root closure fixes the complete assignment, its
    // reduced costs can be banked immediately and there is no residual search
    // problem for F∅IC or VAC to process.
    if root_cache.root_trail.len() == nv {
        bank_closure_forcings(&root_cache.root_trail, 0, rc);
        if verify_dual_each_iteration && let Some(ub) = upper_bound {
            verify_rc_fix_certificate(problem, problem.obj, ub, cert);
        }
        if verify_dual_each_iteration {
            verify_dual(problem.matrix, problem.obj, rc, "complete root closure");
        }
        finish!(StopReason::VACConsistent);
    }

    // Materialize and price the initial closure before preprocessing. The unit
    // rows keep the full dual identity exact while F∅IC folds these columns out
    // of its working rows.
    bank_closure_forcings(&root_cache.root_trail, 0, rc);

    // Preprocessing: one DAC pass of the group propagators, then the rows'
    // F∅IC.
    if !groups.is_empty() {
        crate::trace_scope!("group_dac");
        let mut steps = DualSteps {
            matrix: problem.matrix,
            var_index: problem.var_index,
            rc,
            ticks,
            upper_bound,
            crisp_set: &crisp_set,
            rc_fixed_set: &mut rc_fixed_set,
            rc_fixed,
            cert,
            applied: 0,
        };
        groups.dac(&mut steps);
        if steps.applied > 0 {
            if let Some(ub) = upper_bound {
                rc_fix_scan(
                    nv,
                    rc,
                    ub,
                    &crisp_set,
                    &mut RcFixSink {
                        set: &mut rc_fixed_set,
                        list: rc_fixed,
                    },
                    ticks,
                );
                cert.record(rc, problem.matrix.num_constraints(), rc_fixed);
            }
            if verify_dual_each_iteration {
                verify_dual(problem.matrix, problem.obj, rc, "group DAC");
            }
            on_event(VacEvent::Foic {
                bound: to_r(rc.delta_zero()),
                ticks: ticks.elapsed(),
                num_fixed: rc_fixed.len(),
            });
        }
    }
    // The caller's convergence tolerance, floored at zero: a negative one would
    // mean "never stop", which no schedule below is written to survive.
    let tolerance = schedule.tolerance.max(rzero());
    let theta_divisor = schedule.theta_divisor.max(2);
    let restart = schedule.restart;
    let perturb = schedule.perturb;
    let mut perturbations_left = perturb.map_or(0, |p| p.tries);
    let mut perturb_rng = crate::queue::QueueRng::new(perturb.map_or(0, |p| p.seed));
    let mut perturb_rows: Vec<ConstraintId> = Vec::new();
    let mut queue = groups.new_queue();
    // Rows holding a virtual seed, rebuilt by every pass's enqueue scan.
    // Rows the enqueue scan leaves for the knapsack alone, offered only if the
    // pass drains its queue without a conflict.
    let mut knapsack_offers: Vec<ConstraintId> = Vec::new();
    // The restart mode learns a row and ends the run; the row propagates first
    // in the run that follows, as in the other modes in the pass that follows.
    let promoted = match (problem.matrix.num_constraints() as u32).checked_sub(1) {
        Some(newest)
            if propagation.cuts == CutMode::Restart && newest >= groups.first_learned_row() =>
        {
            newest
        }
        _ => u32::MAX,
    };
    queue.set_learned_last(propagation.learned_last, promoted);
    foic_with_stats(
        problem.matrix,
        problem.var_index,
        problem.obj,
        rc,
        ticks,
        on_event,
        upper_bound,
        nv,
        &crisp_set,
        &mut rc_fixed_set,
        rc_fixed,
        verify_dual_each_iteration,
        obj_box,
        &mut queue,
        true,
        tolerance,
        stats,
        cert,
    );
    stop_past_box!();

    // Close the loop between F∅IC and bound consistency at the root. F∅IC's
    // steps raise the bound and so fix more columns by reduced cost; the
    // closure extended with those fixings forces more literals, each of which
    // removes a column from the knapsack of every row it sits in. Repeat until
    // F∅IC fixes nothing new.
    while !ticks.budget_exceeded() && rc_fixed.len() != root_cache.rc_fixed_len {
        let prev_root_len = root_cache.root_len;
        if let Err(reason) =
            root_cache.prepare_pass(problem, rc, ticks, rc_fixed, &mut crisp_set, groups)
        {
            finish!(reason);
        }
        if verify_dual_each_iteration {
            verify_dual(problem.matrix, problem.obj, rc, "root closure");
        }
        let mut visited = 0u64;
        for (j, _) in root_cache.root_trail.entries_from(prev_root_len) {
            for c in problem.var_index.constraints_of(j) {
                visited += 1;
                enqueue_foic(&mut queue, c);
            }
        }
        charge_span!(
            ticks,
            F0IC_WAKE_ALPHA * visited,
            "f0ic_wake",
            items = visited
        );
        stats.root_closure_rounds += 1;
        foic_with_stats(
            problem.matrix,
            problem.var_index,
            problem.obj,
            rc,
            ticks,
            on_event,
            upper_bound,
            nv,
            &crisp_set,
            &mut rc_fixed_set,
            rc_fixed,
            verify_dual_each_iteration,
            obj_box,
            &mut queue,
            false,
            tolerance,
            stats,
            cert,
        );
        stop_past_box!();
    }
    if ticks.budget_exceeded() {
        finish!(StopReason::BudgetExhausted);
    }

    // Candidate columns plus the gate bound for the per-step rc-fixing scan
    // (§3.4). Seeded *after* FOIC, which has already mutated `rc`/`rc_fixed_set`.
    let mut rc_fix_scan_state = upper_bound.map(|_| RcFixScan::new(nv, rc, &rc_fixed_set));

    // Auto-select initial theta: max rc side over all vars.
    let mut theta = initial_theta(nv, rc, &crisp_set);

    // Pre-allocate reusable structures.
    let mut dir = Direction::new(nv, nc);
    let mut conflict_buffers = ConflictBuffers::new(nv, nc);
    let mut cut_buffers = CutBuffers::default();
    let mut cut_chain = Vec::new();
    let mut propagation_buffers = PropagationBuffers::default();
    let mut ept_buffers = EptBuffers::default();
    let mut replay = Vec::<ReplayEntry>::new();
    let mut replay_pending = false;

    // The bound the current run of the schedule started from; while a
    // restarted run has not raised it, the tick count at which it is
    // abandoned; and the tick count at which the restarts end regardless.
    let mut run_entry = to_r(rc.delta_zero());
    let mut run_entry_steps = stats.ept_steps;
    let mut abandon_at: Option<u64> = None;
    let mut restart_cap: Option<u64> = None;
    let mut first_run_ticks: u64 = 0;
    let mut last_learned: Option<ConstraintId> = None;
    'run: loop {
        stats.last_run_end = RunEnd::ThetaFloor;
        'levels: while to_r(theta) >= tolerance {
            crate::trace_scope!("theta_level");
            if ticks.budget_exceeded() {
                finish!(StopReason::BudgetExhausted);
            }

            // The bound this theta level starts from, to measure what it gained.
            let level_entry_bound = to_r(rc.delta_zero());
            let mut improved = false;
            let mut theta_blocked = false;
            let mut consecutive_discards: u32 = 0;
            // Conflicts are analysed by cutting planes first until theta
            // changes (`CutMode::Level`).
            let mut integer_level = false;

            loop {
                crate::trace_scope!("vac_pass");
                // The bound this pass starts from, to measure what a step gained.
                let step_entry_bound = to_r(rc.delta_zero());
                stop_past_box!();
                if ticks.budget_exceeded() {
                    finish!(StopReason::BudgetExhausted);
                }
                if let Some(t) = abandon_at
                    && ticks.elapsed() > t
                {
                    if step_entry_bound > run_entry {
                        abandon_at = None;
                    } else if vary_on_stall && !stalled && stats.ept_steps > run_entry_steps {
                        // A stall too: carry on in the varied order, with a
                        // fresh budget from here.
                        stalled = true;
                        stats.queue_stall_switches += 1;
                        let spent = ticks.elapsed();
                        let percent = restart.map_or(0, |r| u64::from(r.budget_percent));
                        abandon_at =
                            Some(spent.saturating_add(spent.saturating_mul(percent) / 100));
                    } else {
                        stats.abandoned_restarts += 1;
                        stats.last_run_end = RunEnd::Abandoned;
                        // Not a restart; a perturbation may follow.
                        break 'levels;
                    }
                }
                if restart_cap.is_some_and(|c| ticks.elapsed() > c) {
                    stats.restart_capped = true;
                    stats.last_run_end = RunEnd::Capped;
                    // Not a restart; a perturbation may follow.
                    break 'levels;
                }

                // Rows learned in the last analysis join the per-row state.
                root_cache.add_rows(current!().matrix, groups);
                let root_len = match root_cache.prepare_pass(
                    &current!(),
                    rc,
                    ticks,
                    rc_fixed,
                    &mut crisp_set,
                    groups,
                ) {
                    Ok(root_len) => root_len,
                    Err(reason) => {
                        // See the pre-F∅IC conflict return above: hand the BC log to
                        // the certificate before bailing so the Infeasible proof's
                        // group `pol`s can fold the closure.
                        finish!(reason);
                    }
                };
                if closure_seen != Some(root_len) {
                    groups.root_closure_changed(problem.matrix, &root_cache.root_trail, ticks);
                    closure_seen = Some(root_len);
                }
                // The whole crisp closure sits in `[0, root_len)`, so `root_len` is
                // the CA wall: conflict analysis treats every closure literal as a
                // fixed fact (folded into the effective RHS via `crisp_set`) rather
                // than resolving it.

                // ── Phase 1: Virtual phase (incremental seed base, §2.1) ───────
                root_cache.apply_virtual_seeds(rc, theta, ticks, groups);
                let replay_start = root_cache.virtual_end;
                let (trail, slack, fmatrix, fcsc, quiet, le_allowance, root, seeded_rows) =
                    root_cache.working();
                // The queue is drained empty when propagation reaches a fixpoint,
                // but a conflict breaks out of the loop below with whatever it had
                // left — up to one occurrence per instance. Retiring a generation
                // resets that in O(1); see `PropQueue::clear`.
                {
                    crate::trace_scope!("queue_clear");
                    queue.clear();
                }
                if !groups.is_empty() {
                    groups.begin_pass(problem, trail, le_allowance, ticks, &mut queue);
                }
                // Propagation reads the folded matrix (crisp vars folded out); CA /
                // EPT / weaken / verify_dual below keep `problem` (the original).
                let folded_problem = Problem {
                    matrix: fmatrix,
                    var_index: fcsc,
                    obj: problem.obj,
                    var_names: problem.var_names,
                };
                // Enqueue seed scan on the FOLDED matrix, in ascending
                // `ConstraintId` order. A row is scheduled when it can force
                // something this pass:
                //   • it holds a virtual seed (a fixed entry that is not a closure
                //     literal), or
                //   • its bound consistency is not known quiet, or
                //   • it is not known quiet: its knapsack may force with nothing
                //     but the closure fixed, because reduced costs in it or theta
                //     have moved since it was last found inert. Bound consistency
                //     reads no reduced cost, so such a row whose bound
                //     consistency is quiet is offered to its knapsack alone,
                //     and only once the queue drains without a conflict: most
                //     passes end in one at bound consistency, and the offer
                //     would be paid for and never run.
                // Closure literals are not seeds: the closure is at a bound
                // consistency fixpoint, so they wake a row only through the
                // last case, exactly as if they had been substituted out of the
                // instance. Empty folded rows can force nothing.
                //
                // Pure-LP mode builds no closure, so a row that propagates with
                // nothing fixed (a unit row, say) has no seed and no crisp entry to
                // wake it. Such a row is scheduled every pass: its `≥` side is not
                // redundant on the empty trail, which `root_slack` holds in this
                // mode. Its propagations stay in this pass: a conflict they reach
                // becomes a direction whose EPT keeps the dual feasible, so δ_∅
                // remains an LP-dual bound. That test replaces the quiet set for
                // bound consistency: on the empty trail it is exact, while the
                // quiet set would never admit the rows that hold a literal such
                // a row forces again every pass, and would schedule them all.
                {
                    crate::trace_scope!("enqueue_scan");
                    // Visit, in ascending order, the rows that may need work:
                    // pending, seeded or with a `≤` side. The seeds are the
                    // trail above the closure; the seed base keeps the rows
                    // they reach.
                    let mut scanned: u64 = 0;
                    knapsack_offers.clear();
                    let seeded_words = seeded_rows.as_slice();
                    let words = quiet.pending.as_slice().len();
                    for w in 0..words {
                        let word = quiet.pending.as_slice()[w]
                            | quiet.le_rows.as_slice()[w]
                            | seeded_words.get(w).copied().unwrap_or(0);
                        for_each_bit(word, w * BLOCK_BITS, |c_idx| {
                            scanned += 1;
                            let c_id = ConstraintId(c_idx as u32);
                            if rc.blocked_constraint(c_id) {
                                return;
                            }
                            if fmatrix.row_len(c_id) > 0 {
                                let bc_unseeded = if pure_lp {
                                    !root.slack.max_side_redundant(c_id, 0)
                                } else {
                                    !quiet.enabled || !quiet.bc.contains(c_idx)
                                };
                                let knapsack_quiet = !knapsack_propagation
                                    || quiet.enabled && quiet.knapsack_quiet(c_idx);
                                if bc_unseeded || seeded_rows.contains(c_idx) {
                                    enqueue_bc(&mut queue, c_id);
                                } else if !knapsack_quiet {
                                    knapsack_offers.push(c_id);
                                }
                                // Pure-LP rows that propagate on the empty
                                // trail stay pending: they are scheduled
                                // every pass.
                                if !bc_unseeded && knapsack_quiet {
                                    quiet.pending.remove(c_idx);
                                }
                            } else {
                                quiet.pending.remove(c_idx);
                            }
                            // A `≤` side can be violated by the closure alone,
                            // which no seed wakes, so every row that has one
                            // is scheduled.
                            if le_allowance[c_idx] != NO_LE_SIDE {
                                enqueue_bc_le(&mut queue, c_id);
                            }
                        });
                    }
                    charge_span!(
                        ticks,
                        scanned * ENQUEUE_SCAN_ALPHA + words as u64 * ENQUEUE_WORD_ALPHA,
                        "enqueue_scan",
                        items = scanned
                    );
                }
                // Whether this pass runs in the varied order.
                let vary = match (order_choice.as_mut(), queue_rng.as_mut()) {
                    (Some(choice), Some(rng)) => {
                        let vary = choice.choose(rng, rc.delta_zero().to_f64(), ticks.elapsed());
                        if vary {
                            stats.queue_varied_passes += 1;
                        } else {
                            stats.queue_default_passes += 1;
                        }
                        vary
                    }
                    _ => queue_rng.is_some() && (stalled || !vary_on_stall),
                };
                if let Some(rng) = queue_rng.as_mut().filter(|_| vary) {
                    crate::trace_scope!("queue_shuffle");
                    // Under random picks the queue order is drawn at each pop.
                    let n = if propagation.queue_random_pick {
                        0
                    } else {
                        queue.shuffle(rng)
                    } + knapsack_offers.len();
                    rng.shuffle(&mut knapsack_offers);
                    charge_span!(
                        ticks,
                        n as u64 * QUEUE_SHUFFLE_ALPHA,
                        "queue_shuffle",
                        items = n as u64
                    );
                }

                // ── Phase 2: Propagation ───────────────────────────────────────
                let mut conflict = if replay_pending {
                    replay_pending = false;
                    replay_productive_propagators(
                        &replay,
                        &folded_problem,
                        trail,
                        slack,
                        rc,
                        theta,
                        le_allowance,
                        knapsack_propagation,
                        ticks,
                        &mut propagation_buffers,
                        &mut queue,
                        stats,
                        groups,
                    )
                } else {
                    None
                };

                let _propagation_scope = crate::trace::SpanGuard::new("propagation");
                // Bound consistency, then the tables, then knapsack fixing: the
                // levels of the queue.
                let mut pick_rng = queue_rng
                    .as_mut()
                    .filter(|_| vary && propagation.queue_random_pick);
                let mut dequeue = |queue: &mut PropQueue, ticks: &mut TickCounter| match pick_rng
                    .as_deref_mut()
                {
                    None => queue.dequeue(),
                    Some(rng) => {
                        let (p, draws) = queue.dequeue_random(rng);
                        charge_span!(
                            ticks,
                            draws as u64 * QUEUE_SHUFFLE_ALPHA,
                            "queue_pick",
                            items = draws as u64
                        );
                        p
                    }
                };
                while conflict.is_none() {
                    let Some(p) = dequeue(&mut queue, ticks).or_else(|| {
                        offer_knapsacks(
                            &mut knapsack_offers,
                            fmatrix,
                            slack,
                            root,
                            rc,
                            trail,
                            &propagation_buffers,
                            quiet,
                            &mut queue,
                            ticks,
                        );
                        dequeue(&mut queue, ticks)
                    }) else {
                        break;
                    };
                    stats.ordinary_propagator_calls += 1;
                    if !groups.is_row_prop(p) {
                        let (families, watches) = groups.split();
                        let mut io = Io {
                            trail,
                            slack,
                            var_index: fcsc,
                            queue: &mut queue,
                            rc,
                            ticks,
                            watches,
                            le_allowance,
                            family: 0,
                        };
                        conflict = families.propagate(p, &mut io);
                        continue;
                    }
                    let (c_id, part) = row_prop(p);
                    let trail_before = trail.len();
                    // A row called quiet, run unseeded with nothing but closure
                    // literals fixed in it and no bound on its slack, must
                    // deduce nothing. The scan skips such rows, so only
                    // `quiet_rows` off runs them.
                    #[cfg(debug_assertions)]
                    let called_quiet = !pure_lp
                        && !seeded_rows.contains(c_id.0 as usize)
                        && root.matches(slack, c_id)
                        && trail.slack_lb(c_id) == 0
                        && trail.slack_ub(c_id) == crate::trail::NO_SLACK_BOUND
                        && match part {
                            RowPart::Knapsack => quiet.knapsack_quiet(c_id.0 as usize),
                            RowPart::Bound(Side::Ge) => quiet.bc.contains(c_id.0 as usize),
                            _ => false,
                        };
                    let mut ctx = PropagationContext {
                        problem: &folded_problem,
                        trail,
                        slack,
                        rc,
                        theta: Some(theta),
                        knapsack: knapsack_propagation,
                        ticks,
                        groups: Some(groups),
                        le_allowance,
                    };
                    let result = match part {
                        RowPart::Knapsack => propagate_knapsack_split_with_buffers(
                            c_id,
                            &mut ctx,
                            &mut propagation_buffers,
                            &mut queue,
                        ),
                        RowPart::Bound(side) => propagate_bounds_split_with_buffers(
                            c_id,
                            side,
                            &mut ctx,
                            &mut propagation_buffers,
                            &mut queue,
                        ),
                        RowPart::Foic => unreachable!("F∅IC runs at the root only"),
                    };
                    #[cfg(debug_assertions)]
                    debug_assert!(
                        !called_quiet
                            || trail.len() == trail_before
                                && !matches!(result, PropResult::Conflict { .. }),
                        "row {} was quiet but deduced at theta {}",
                        c_id.0,
                        theta
                    );
                    match result {
                        PropResult::Conflict { constraint, kind } => {
                            conflict = Some((constraint, kind));
                        }
                        // Nothing forced with only closure literals fixed in the
                        // row: its bound consistency is inert until the closure
                        // grows, and with no knapsack offer left pending its
                        // knapsack is inert until a reduced cost in it moves.
                        PropResult::Ok
                            if trail.len() == trail_before
                                && !queue.contains(bc_prop(c_id, Side::Ge))
                                && !queue.contains(bc_prop(c_id, Side::Le))
                                && root.matches(slack, c_id) =>
                        {
                            if matches!(part, RowPart::Bound(_)) {
                                quiet.bc.insert(c_id.0 as usize);
                            }
                            if !queue.contains(knapsack_prop(c_id))
                                && propagation_buffers.knapsack_inert()
                            {
                                quiet.mark_knapsack(c_id);
                            }
                        }
                        PropResult::Ok => {}
                    }
                }

                drop(_propagation_scope);

                // Shadow validation (§1.1): the incrementally-maintained slack must
                // still match a fresh recomputation from the (folded) trail, conflict
                // or not. Checked against the folded matrix, which the working slack
                // is derived from.
                #[cfg(debug_assertions)]
                slack.assert_consistent(fmatrix, trail);

                if conflict.is_none() {
                    if let Some(choice) = order_choice.as_mut() {
                        choice.no_conflict();
                    }
                    // VAC-consistent at this theta level.
                    break;
                }

                let (mut conflict_c, mut kind) = conflict.unwrap();
                stats.conflict_analyses += 1;
                if last_learned == Some(conflict_c) {
                    stats.conflicts_on_new_row += 1;
                } else if conflict_c.0 >= groups.first_learned_row() {
                    stats.conflicts_on_old_row += 1;
                }
                last_learned = None;
                queue.set_learned_last(propagation.learned_last, u32::MAX);

                // ── Phase 3: Conflict analysis ─────────────────────────────────
                // Cutting-planes analysis of this conflict (§9.5): the last
                // resolvent joins the matrix and the dual as a row, and the
                // direction is analysed from it as the conflicting row. `None`
                // when nothing new is learned.
                macro_rules! integer_analysis {
                    () => {{
                        let cut_ctx = CutContext {
                            rc,
                            matrix: current!().matrix,
                            trail,
                            crisp: &crisp_set,
                            le_allowance,
                            walk_from: root_len.max(replay_start),
                            first_learned_row: groups.first_learned_row(),
                            linear: propagation.linear_cuts,
                            record: learned.record,
                            slack_defs: &learned.slack_defs,
                        };
                        let cut = analyze_integer(
                            conflict_c,
                            kind,
                            &cut_ctx,
                            &mut cut_buffers,
                            groups,
                            ticks,
                            learned.next_index(),
                            &mut cut_chain,
                        );
                        match cut {
                            Some(row) if !learned.is_known(&row) => {
                                let (matrix, var_index) = grown.get_or_insert_with(|| {
                                    (problem.matrix.clone(), problem.var_index.clone())
                                });
                                let c = ConstraintId(matrix.num_constraints() as u32);
                                matrix.push_row(&row.terms, row.rhs, false);
                                build_csc_into(var_index, matrix, nv);
                                let entries = matrix.nnz() as u64;
                                charge_span!(
                                    ticks,
                                    CUT_ADD_ROW_ALPHA * entries,
                                    "cut_add_row",
                                    items = entries
                                );
                                rc.push_constraint();
                                nc += 1;
                                dir.grow_constraints(nc);
                                conflict_buffers.grow_constraints(nc);
                                // Its slack form, propagated by its own family.
                                if let Some(form) = cut_buffers.slack_form.take()
                                    && groups.add_slack_form(c, &form, matrix)
                                {
                                    stats.slack_rows.violated +=
                                        u64::from(cut_buffers.slack_violated);
                                }
                                groups.layout(nc, nv);
                                queue = groups.new_queue();
                                // The new row propagates first in the next
                                // pass, for the conflict it causes.
                                queue.set_learned_last(propagation.learned_last, c.0);
                                learned.add_chain(cut_chain.drain(..), c);
                                stats.learned_rows += 1;
                                stats.learned_kinds[cut_buffers.kind as usize] += 1;
                                last_learned = Some(c);
                                true
                            }
                            _ => false,
                        }
                    }};
                }
                let in_analysis = propagation.cuts.in_analysis();
                let integer_first = propagation.cuts == CutMode::Always
                    || (propagation.cuts == CutMode::Level && integer_level);
                // A learned row that the trail violates is the conflict: the
                // direction is analysed from it. One whose derivation read a
                // slack's upper bound is usually satisfied here, because the
                // bound is substituted out and a model row has already forced
                // the literal it would force. Propagate the pass again, learned
                // rows first, for the conflict it causes.
                if integer_first && integer_analysis!() {
                    if cut_buffers.kind & LearnedKind::VIOLATED == 0 {
                        continue;
                    }
                    conflict_c = last_learned.take().expect("a row was just learned");
                    kind = ConflictKind::Undershoot;
                    queue.set_learned_last(propagation.learned_last, u32::MAX);
                    stats.conflicts_on_new_row += 1;
                }
                let integer_tried = integer_first;
                let ca_result = {
                    let mut conflict_ctx = ConflictContext {
                        matrix: current!().matrix,
                        trail,
                        rc,
                        theta,
                        wall: root_len,
                        seeds_end: replay_start,
                        rc_fixed_set: &crisp_set,
                        ticks,
                        var_names: problem.var_names,
                        groups,
                    };
                    analyze_conflict_with_buffers(
                        conflict_c,
                        kind,
                        &mut conflict_ctx,
                        &mut dir,
                        &mut conflict_buffers,
                    )
                };
                // No LP direction: analyse the same conflict by cutting planes.
                if matches!(ca_result, ConflictAnalysisResult::Abort)
                    && in_analysis
                    && !integer_tried
                {
                    integer_level |= propagation.cuts == CutMode::Level;
                    if integer_analysis!() {
                        continue;
                    }
                }
                let diagnostics = conflict_buffers.diagnostics();
                stats.conflict_resolutions = diagnostics.resolutions;
                stats.conflict_rounded_resolutions = diagnostics.rounded_resolutions;
                stats.conflict_selected_directions = diagnostics.selected_directions;
                stats.conflict_direction_vars = diagnostics.selected_direction_vars;
                stats.conflict_direction_rows = diagnostics.selected_direction_rows;
                stats.candidates = diagnostics.candidates;
                stats.learned_reasons_lp = diagnostics.learned_reasons;
                stats.learned_reasons_cuts = cut_buffers.learned_reasons;
                if matches!(ca_result, ConflictAnalysisResult::Abort) {
                    if propagation.cuts == CutMode::Restart {
                        let cut_ctx = CutContext {
                            rc,
                            matrix: current!().matrix,
                            trail,
                            crisp: &crisp_set,
                            le_allowance,
                            walk_from: root_len.max(replay_start),
                            first_learned_row: groups.first_learned_row(),
                            linear: propagation.linear_cuts,
                            record: learned.record,
                            slack_defs: &learned.slack_defs,
                        };
                        let first = learned.next_index();
                        if learn_cut(
                            conflict_c,
                            kind,
                            &cut_ctx,
                            &mut cut_buffers,
                            ticks,
                            first,
                            &mut cut_chain,
                        )
                        .is_some()
                            && learned.offer(cut_chain.drain(..))
                        {
                            stats.learned_rows += 1;
                            finish!(StopReason::Learned);
                        }
                    }
                    // A `≤` side reads the row's slack as an integer, so a conflict
                    // through one can be an integrality conflict with no LP
                    // counterpart (`2x + 2y = 1`). Look again at this theta with
                    // every `≤` side off, as the one-sided system: switching off
                    // only the sides this conflict read can take a retry per row,
                    // each a full pass, and on the PB corpus bought no bound.
                    if conflict_buffers.read_le_side() && root_cache.suppress_le_sides() {
                        crate::debug_eprintln!("[CA] abort: retry without the ≤ sides");
                        continue;
                    }
                    // Arithmetic overflow or R<=0: this theta level cannot make
                    // progress through the current conflict. Treat it as blocked
                    // instead of retrying the same analysis indefinitely.
                    theta_blocked = true;
                    break;
                }

                // Conflict analysis computed the selected direction's structural
                // step when it scored the candidates, against the same reduced costs.
                macro_rules! step_size {
                    () => {
                        match conflict_buffers.take_selected_step(&mut ept_buffers) {
                            Some(step) => step_size_from_structural(
                                &dir,
                                rc,
                                ticks,
                                &crisp_set,
                                &mut ept_buffers,
                                step,
                            ),
                            None => compute_step_size_with_buffers(
                                &dir,
                                rc,
                                ticks,
                                &crisp_set,
                                &mut ept_buffers,
                            ),
                        }
                    };
                }
                let selected_result = step_size!();
                // A zero step: analyse the same conflict by cutting planes.
                if matches!(selected_result, EptStepResult::Discard)
                    && in_analysis
                    && !integer_tried
                {
                    integer_level |= propagation.cuts == CutMode::Level;
                    if integer_analysis!() {
                        continue;
                    }
                }

                // ── Phase 4: Compute step size ─────────────────────────────────
                match selected_result {
                    EptStepResult::Infeasible => {
                        crate::debug_eprintln!("[EPT] infeasible");
                        // Capture the Farkas dual-ray before `finish!` discards the
                        // direction: the emitter replays it as a single `pol`
                        // contradiction (VeriPB checks it), rather than declining the
                        // proof and masking any bug on this path.
                        cert.record_farkas_ray(&dir, nc);
                        finish!(StopReason::Infeasible(
                            InfeasibilitySource::ElementaryProjection
                        ));
                    }
                    EptStepResult::Discard => {
                        // Variable zero-breakpoint discard. Nothing changes.
                        let zero = rzero();
                        let vn = |j: VarId| -> String {
                            problem
                                .var_names
                                .get(j.0 as usize)
                                .cloned()
                                .unwrap_or_else(|| format!("x{}", j.0))
                        };
                        let bottleneck_vars: Vec<_> = dir
                            .dirty_vars()
                            .iter()
                            .filter(|&&j| {
                                (to_r(dir.coeff(j)) > zero && to_r(rc.rc1(j)) == zero)
                                    || (to_r(dir.coeff(j)) < zero && to_r(rc.rc0(j)) == zero)
                            })
                            .map(|&j| format!("{}(c={})", vn(j), dir.coeff(j)))
                            .collect();
                        let total_vars = dir
                            .dirty_vars()
                            .iter()
                            .filter(|&&j| to_r(dir.coeff(j)) != zero)
                            .count();
                        let slack_info: Vec<_> = dir
                            .dirty_slacks()
                            .iter()
                            .filter(|&&i| to_r(dir.slack_coeff(i)) > zero)
                            .map(|&i| {
                                format!(
                                    "C{}:d={} rc_slack={}",
                                    i.0,
                                    dir.slack_coeff(i),
                                    rc.rc_slack(i),
                                )
                            })
                            .collect();
                        crate::debug_eprintln!(
                            "[EPT] discard (k=0)  vars={} bottleneck=[{}]  slacks: {}",
                            total_vars,
                            bottleneck_vars.join(", "),
                            slack_info.join(", "),
                        );
                        stats.discarded_directions += 1;
                        if propagation.cuts == CutMode::Restart {
                            let cut_ctx = CutContext {
                                rc,
                                matrix: current!().matrix,
                                trail,
                                crisp: &crisp_set,
                                le_allowance,
                                walk_from: root_len.max(replay_start),
                                first_learned_row: groups.first_learned_row(),
                                linear: propagation.linear_cuts,
                                record: learned.record,
                                slack_defs: &learned.slack_defs,
                            };
                            let first = learned.next_index();
                            if learn_cut(
                                conflict_c,
                                kind,
                                &cut_ctx,
                                &mut cut_buffers,
                                ticks,
                                first,
                                &mut cut_chain,
                            )
                            .is_some()
                                && learned.offer(cut_chain.drain(..))
                            {
                                stats.learned_rows += 1;
                                finish!(StopReason::Learned);
                            }
                        }
                        // As for an abort above: the zero step may be an
                        // integrality artefact of a `≤` side.
                        if conflict_buffers.read_le_side() && root_cache.suppress_le_sides() {
                            continue;
                        }
                        consecutive_discards += 1;
                        assert!(
                            consecutive_discards <= 1,
                            "BUG: consecutive k=0 discards at theta={theta} — \
                         same direction produced twice with no progress. \
                         vars={total_vars} slacks=[{}]",
                            slack_info.join(", "),
                        );
                        theta_blocked = true;
                        break;
                    }
                    EptStepResult::Step(k) => {
                        crate::debug_eprintln!("[EPT] step k={}", k);
                        if !apply_ept_with_buffers(&dir, k, rc, ticks, &crisp_set, &mut ept_buffers)
                        {
                            crate::debug_eprintln!(
                                "[EPT] abandoned: marked offending variables rounding_zero"
                            );
                            stats.blocked_epts += 1;
                            let mut newly_blocked = false;
                            let offenders = rounding_offenders(&ept_buffers).to_vec();
                            for &j in &offenders {
                                let Some(source) = dir.introduced_by(j) else {
                                    continue;
                                };
                                if !rc.blocked_constraint(source) {
                                    rc.set_blocked_constraint(source, true);
                                    newly_blocked = true;
                                }
                            }
                            assert!(
                                newly_blocked,
                                "BUG: EPT abandon at theta={} on C{} ({:?}) for k={} did not newly block any introducing constraint; offenders={:?}",
                                theta, conflict_c.0, kind, k, offenders
                            );
                            // The abandon path can mark rounding-zero outside the
                            // step's dirty set; force a seed-base rebuild (§2.1).
                            root_cache.invalidate_virtual_base();
                            consecutive_discards = 0;
                            continue;
                        }
                        stats.ept_steps += 1;
                        if !groups.is_empty() {
                            groups.direction_applied(&dir, *k.numer() as f64 / *k.denom() as f64);
                        }
                        if Dyadic::from_rational_exact(k).is_none() {
                            stats.nondyadic_steps += 1;
                        }
                        if verify_dual_each_iteration {
                            verify_dual(
                                current!().matrix,
                                problem.obj,
                                rc,
                                &format!("VAC step {} k={}", stats.ept_steps, k),
                            );
                        }
                        crate::direction_log::record(
                            &dir,
                            stats.ept_steps,
                            stats.restarts,
                            theta.to_f64(),
                            *k.numer() as f64 / *k.denom() as f64,
                            rc.delta_zero().to_f64(),
                            conflict_c,
                        );
                        improved = true;
                        consecutive_discards = 0;
                        if let (Some(ub), Some(scan)) = (upper_bound, rc_fix_scan_state.as_mut()) {
                            scan.after_step(
                                rc,
                                ub,
                                dir.dirty_vars(),
                                &crisp_set,
                                &mut RcFixSink {
                                    set: &mut rc_fixed_set,
                                    list: rc_fixed,
                                },
                                ticks,
                            );
                            cert.record(rc, nc, rc_fixed);
                        }
                        on_event(VacEvent::Step {
                            bound: to_r(rc.delta_zero()),
                            theta: to_r(theta),
                            ticks: ticks.elapsed(),
                            num_fixed: rc_fixed.len(),
                        });
                        if step_gain_is_negligible(rc, step_entry_bound, tolerance) {
                            stats.tolerance_stops += 1;
                            stats.last_run_end = RunEnd::Tolerance;
                            if restart.is_some() {
                                // Skipping `update_virtual_base_dirty` below;
                                // the restart still needs these rows awake.
                                root_cache.wake_projected_rows(
                                    dir.dirty_vars(),
                                    dir.dirty_slacks(),
                                    ticks,
                                );
                                break 'levels;
                            }
                            finish!(StopReason::VACConsistent);
                        }
                    }
                    EptStepResult::HeadroomCappedStep {
                        applied_k,
                        headroom_cap,
                        target_k,
                    } => {
                        crate::debug_eprintln!(
                            "[EPT] headroom-capped step k={} (headroom cap {}, target {})",
                            applied_k,
                            headroom_cap,
                            target_k
                        );
                        prepare_headroom_capped_effects(
                            &dir,
                            applied_k,
                            headroom_cap,
                            target_k,
                            rc,
                            &crisp_set,
                            &mut ept_buffers,
                        );
                        if !apply_ept_with_buffers(
                            &dir,
                            applied_k,
                            rc,
                            ticks,
                            &crisp_set,
                            &mut ept_buffers,
                        ) {
                            crate::debug_eprintln!(
                                "[EPT] abandoned after headroom cap: marked offending variables rounding_zero"
                            );
                            stats.blocked_epts += 1;
                            let mut newly_blocked = false;
                            let offenders = rounding_offenders(&ept_buffers).to_vec();
                            for &j in &offenders {
                                let Some(source) = dir.introduced_by(j) else {
                                    continue;
                                };
                                if !rc.blocked_constraint(source) {
                                    rc.set_blocked_constraint(source, true);
                                    newly_blocked = true;
                                }
                            }
                            assert!(
                                newly_blocked,
                                "BUG: EPT abandon at theta={} on C{} ({:?}) for k={} did not newly block any introducing constraint; offenders={:?}",
                                theta, conflict_c.0, kind, applied_k, offenders
                            );
                            // The abandon path can mark rounding-zero outside the
                            // step's dirty set; force a seed-base rebuild (§2.1).
                            root_cache.invalidate_virtual_base();
                            consecutive_discards = 0;
                            continue;
                        }
                        apply_prepared_headroom_capped_effects(rc, &ept_buffers);
                        if !groups.is_empty() {
                            groups.direction_applied(
                                &dir,
                                *applied_k.numer() as f64 / *applied_k.denom() as f64,
                            );
                        }
                        if Dyadic::from_rational_exact(applied_k).is_none() {
                            stats.nondyadic_steps += 1;
                        }
                        stats.ept_steps += 1;
                        if verify_dual_each_iteration {
                            verify_dual(
                                current!().matrix,
                                problem.obj,
                                rc,
                                &format!(
                                    "VAC headroom-capped step {} k={}",
                                    stats.ept_steps, applied_k
                                ),
                            );
                        }
                        crate::direction_log::record(
                            &dir,
                            stats.ept_steps,
                            stats.restarts,
                            theta.to_f64(),
                            *applied_k.numer() as f64 / *applied_k.denom() as f64,
                            rc.delta_zero().to_f64(),
                            conflict_c,
                        );
                        improved = true;
                        consecutive_discards = 0;
                        if let (Some(ub), Some(scan)) = (upper_bound, rc_fix_scan_state.as_mut()) {
                            scan.after_step(
                                rc,
                                ub,
                                dir.dirty_vars(),
                                &crisp_set,
                                &mut RcFixSink {
                                    set: &mut rc_fixed_set,
                                    list: rc_fixed,
                                },
                                ticks,
                            );
                            cert.record(rc, nc, rc_fixed);
                        }
                        on_event(VacEvent::Step {
                            bound: to_r(rc.delta_zero()),
                            theta: to_r(theta),
                            ticks: ticks.elapsed(),
                            num_fixed: rc_fixed.len(),
                        });
                    }
                }

                // Reaching here means a successful EPT step was applied this iteration
                // (Discard/Abort/no-conflict break out; EPT-abandon continues). The
                // step changed `rc` only for `dir.dirty_vars()`, so patch the virtual
                // seed base for those variables (§2.1).
                replay.clear();
                // Without replay the trace stays empty, and propagation starts from
                // the queues alone.
                let replay_from = if propagation.replay {
                    replay_start
                } else {
                    trail.len()
                };
                for (j, value) in trail.entries_from(replay_from) {
                    let Reason::Propagated {
                        constraint,
                        kind,
                        antecedent_end,
                    } = trail.reason(j)
                    else {
                        debug_assert!(false, "only propagated entries occur above virtual_end");
                        continue;
                    };
                    replay.push(ReplayEntry {
                        var: j,
                        value,
                        constraint,
                        kind,
                        antecedent_end,
                    });
                }
                replay_pending = !replay.is_empty();
                charge_span!(
                    ticks,
                    replay.len() as u64 * REPLAY_COLLECT_ALPHA,
                    "replay_collect",
                    items = replay.len() as u64
                );
                root_cache.update_virtual_base_dirty(
                    rc,
                    theta,
                    dir.dirty_vars(),
                    dir.dirty_slacks(),
                    ticks,
                    groups,
                );
            }

            on_event(VacEvent::Theta {
                bound: to_r(rc.delta_zero()),
                theta: to_r(theta),
                ticks: ticks.elapsed(),
                num_fixed: rc_fixed.len(),
            });
            stats.theta_levels += 1;

            // Stop once a theta level gains something, but no more than the
            // tolerance. What is left to win is finer than the caller asked to
            // distinguish, and chasing it is how `delta_zero` walks toward values
            // the backend cannot refine.
            //
            // A level that gains *nothing* is a different case and must not stop
            // the loop: theta is simply still too coarse to fix anything, and the
            // schedule's answer is to lower it and try again. Only a level that
            // moved the bound a little says the bound is converging.
            //
            // An unrepresentable difference counts as real progress: the tolerance
            // is a stopping rule for a converging bound, not another way for
            // arithmetic to end a solve.
            if step_gain_is_negligible(rc, level_entry_bound, tolerance) {
                stats.tolerance_stops += 1;
                stats.last_run_end = RunEnd::Tolerance;
                break;
            }

            if !improved || theta_blocked {
                // Perturbation at the end of the level: keep the dual solution
                // if it is the best yet, then move off it by a step of the
                // order of theta. The next level starts from the moved dual.
                if let Some(p) = perturb.as_ref()
                    && let Some(pct) = p.level_loss_pct
                {
                    let nk = (nv + nc) as u64;
                    charge_span!(ticks, PERTURB_KEEP_ALPHA * nk, "perturb_keep", items = nk);
                    if keep_best(&mut best_dual, rc) && stats.level_perturbations > 0 {
                        stats.perturb_new_best += 1;
                    }
                    let t = to_r(theta);
                    let budget =
                        checked_mul_wide(t, Rational::new(i64::from(pct), 100)).unwrap_or(t);
                    let nc_scan = current!().matrix.num_constraints() as u64;
                    charge_span!(
                        ticks,
                        PERTURB_SCAN_ALPHA * nc_scan,
                        "perturb_scan",
                        items = nc_scan
                    );
                    perturb_rows.clear();
                    perturb_rows.extend(
                        (0..nc_scan as u32)
                            .map(ConstraintId)
                            .filter(|&c| !rc.rc_slack(c).is_zero()),
                    );
                    let moved = perturb_random(
                        &mut perturb_rng,
                        current!().matrix,
                        rc,
                        upper_bound,
                        &crisp_set,
                        &mut rc_fixed_set,
                        rc_fixed,
                        &mut perturb_rows,
                        ticks,
                        budget,
                        Some(t),
                    );
                    stats.level_perturbations += 1;
                    stats.perturb_rows += moved;
                    if moved > 0 {
                        if upper_bound.is_some() {
                            cert.record(rc, nc, rc_fixed);
                            rc_fix_scan_state = Some(RcFixScan::new(nv, rc, &rc_fixed_set));
                        }
                        root_cache.wake_all_rows();
                    }
                }
                crate::trace_scope!("theta_schedule");
                // Next theta is the smaller of theta/theta_divisor and the largest
                // rc strictly below theta. The division ensures geometric
                // convergence; the rc
                // jump skips past regions where no variable would be newly fixed.
                charge_span!(
                    ticks,
                    nv as u64 * THETA_SCAN_ALPHA,
                    "theta_scan",
                    items = nv as u64
                );
                let zero = azero();
                let mut best_rc = zero;
                for j_idx in 0..nv {
                    let j = crate::model::VarId(j_idx as u32);
                    let m = rc.rc0(j).max(rc.rc1(j));
                    if m > zero && m < theta && m > best_rc {
                        best_rc = m;
                    }
                }
                if best_rc <= zero {
                    stats.last_run_end = RunEnd::NoReducedCost;
                    break;
                }
                // The division is only the accelerator, and it is not always
                // available: a backend value at the bottom of its representable
                // range has no representable quotient. The rc jump alone still
                // decreases theta strictly (`best_rc < theta` by construction), so
                // fall back to it rather than treating the missing half as fatal.
                theta = match theta.checked_div_int(theta_divisor) {
                    Some(lower_theta) => lower_theta.min(best_rc),
                    None => best_rc,
                };
                rc.reset_rounding_zero_flags();
                rc.reset_blocked_constraint_flags();
                root_cache.clear_le_suppression();
            }
        }
        // The run has ended at its finest level. Rerun the schedule from the top
        // if it raised the bound by more than the restart's minimum gain. As with
        // the tolerance, an unrepresentable difference counts as progress.
        if let Some(r) =
            restart.filter(|_| !matches!(stats.last_run_end, RunEnd::Abandoned | RunEnd::Capped))
        {
            let min_gain = r.min_gain.unwrap_or(tolerance);
            let gained =
                checked_add_wide(to_r(rc.delta_zero()), -run_entry).is_none_or(|g| g > min_gain);
            // A stall in the default order earns one more run, in the varied
            // one. Not after a run that applied no step: the dual state is
            // then the one it started from, and whether a theta level has a
            // conflict does not depend on the order, so the varied run would
            // find none either.
            let switch = !gained && vary_on_stall && !stalled && stats.ept_steps > run_entry_steps;
            if switch {
                stalled = true;
                stats.queue_stall_switches += 1;
            }
            if gained || switch {
                stats.restarts += 1;
                run_entry = to_r(rc.delta_zero());
                run_entry_steps = stats.ept_steps;
                let spent = ticks.elapsed();
                if stats.restarts == 1 {
                    first_run_ticks = spent;
                    restart_cap = r.max_ratio.map(|k| spent.saturating_mul(u64::from(k)));
                }
                abandon_at = Some(
                    spent.saturating_add(spent.saturating_mul(u64::from(r.budget_percent)) / 100),
                );
                theta = initial_theta(nv, rc, &crisp_set);
                rc.reset_rounding_zero_flags();
                rc.reset_blocked_constraint_flags();
                root_cache.clear_le_suppression();
                // The seed base is rebuilt when theta changes, which a restart
                // at the theta the run ended at would not do, leaving the `≤`
                // sides of the suppression just cleared switched off.
                root_cache.invalidate_virtual_base();
                continue 'run;
            }
        }
        // The restarts would end the solve here. Keep the dual solution if it
        // is the best yet, perturb the best one, and run again from there.
        if let Some(p) = perturb.as_ref()
            && perturbations_left > 0
            && restart.is_some()
        {
            perturbations_left -= 1;
            // Averaging: the best dual solution other than the one just
            // reached, kept before `keep_best` may replace it.
            let partner = if p.average && stats.perturbations > 0 {
                let nk = (nv + nc) as u64;
                charge_span!(ticks, PERTURB_KEEP_ALPHA * nk, "perturb_keep", items = nk);
                best_dual.as_ref().map(|b| b.rc.clone())
            } else {
                None
            };
            let new_best = keep_best(&mut best_dual, rc);
            if new_best && stats.perturbations > 0 {
                stats.perturb_new_best += 1;
            }
            let averaged = partner
                .and_then(|other| average_duals(&other, rc, rc_fixed, &crisp_set, ticks))
                .unwrap_or(0);
            if averaged == 0 && !new_best {
                restore_best(&best_dual, rc, rc_fixed, &crisp_set);
            }
            stats.perturbations += 1;
            let before = rc.delta_zero().to_f64();
            let moved = if averaged > 0 {
                stats.perturb_averages += 1;
                averaged
            } else {
                perturb_dual(
                    p,
                    &mut perturb_rng,
                    current!().matrix,
                    rc,
                    upper_bound,
                    &crisp_set,
                    &mut rc_fixed_set,
                    rc_fixed,
                    &mut perturb_rows,
                    ticks,
                )
            };
            crate::debug_eprintln!(
                "[perturb] {} rows moved, bound {} -> {}",
                moved,
                before,
                rc.delta_zero().to_f64()
            );
            if averaged == 0 {
                stats.perturb_rows += moved;
            }
            if upper_bound.is_some() {
                cert.record(rc, nc, rc_fixed);
                // The moves fixed columns outside the scan and changed
                // reduced costs throughout: seed it afresh, as after F∅IC.
                rc_fix_scan_state = Some(RcFixScan::new(nv, rc, &rc_fixed_set));
            }
            if moved > 0 {
                run_entry = to_r(rc.delta_zero());
                run_entry_steps = stats.ept_steps;
                let spent = ticks.elapsed();
                let percent = restart.map_or(0, |r| u64::from(r.budget_percent));
                abandon_at = Some(spent.saturating_add(spent.saturating_mul(percent) / 100));
                // The restarts after a perturbation get the cap afresh.
                let first = if first_run_ticks > 0 {
                    first_run_ticks
                } else {
                    spent
                };
                restart_cap = restart
                    .and_then(|r| r.max_ratio)
                    .map(|k| spent.saturating_add(first.saturating_mul(u64::from(k))));
                theta = initial_theta(nv, rc, &crisp_set);
                rc.reset_rounding_zero_flags();
                rc.reset_blocked_constraint_flags();
                root_cache.clear_le_suppression();
                root_cache.invalidate_virtual_base();
                root_cache.wake_all_rows();
                continue 'run;
            }
        }
        break;
    }
    if restore_best(&best_dual, rc, rc_fixed, &crisp_set) {
        stats.perturb_restored = true;
    }

    // Hand the interleaved BC-forced literal log to the certificate so both the
    // terminal verifier below and the downstream prooflog emitter consume it as a
    // solver fact (no re-propagation on the proof path). A variable may be *both*
    // BC-forced (rows force it) and rc-fixed (the scan also fixed it); it stays in
    // `bc_forced`, and the emitter derives it via the simpler BC `rup` unit and
    // skips its redundant reduced-cost `pol`.
    if cert.enabled {
        cert.bc_forced = std::mem::take(&mut root_cache.bc_log);
    }

    // Termination: when verification is requested, validate the full
    // reduced-cost-fixing certificate against the original instance — every fixing
    // re-proven from its own stored multipliers. Collection-only callers (FFI
    // export) skip this self-check and just keep the collected groups.
    if verify_dual_each_iteration && let Some(ub) = upper_bound {
        verify_rc_fix_certificate(&current!(), problem.obj, ub, cert);
    }

    // Final dual verification. The identity is checked after every
    // EPT step and FOIC pass above; this closing check also covers the case where
    // the solve converged with no improving step (so no per-iteration check fired).
    // Unit-row multipliers make the identity exact with either fixing mechanism.
    if verify_dual_each_iteration {
        verify_dual(current!().matrix, problem.obj, rc, "converged");
    }

    // Export the crisp closure (rc-fixed ∪ BC-forced) so the prooflog emitter can
    // fold exactly the BC-forced variables banked into δ_∅, rather than rebuilding
    // a (possibly over-forcing) maximal closure. This is the convergence exit;
    // `finish!` exports the same way for every early one. An rc-fixing made after
    // the last `prepare_pass` is not in `crisp_set` here either, so the rc-fixed
    // literals are added as on the early exits.
    if let Some(out) = out_crisp {
        out.clear();
        out.extend_from_slice(&crisp_set);
        for &(j, v) in rc_fixed.iter() {
            out[j.0 as usize].get_or_insert(v);
        }
    }

    groups.report(stats);
    StopReason::VACConsistent
}

/// Compute the initial theta: max over the columns the root closure leaves
/// free of max(rc0(j), rc1(j)). A fixed column's reduced cost names no
/// variable to fix, and folding it into the rows or substituting it out
/// must start at the same theta.
fn initial_theta(nv: usize, rc: &ReducedCosts, crisp_set: &[Option<bool>]) -> ActiveScalar {
    let zero = azero();
    let mut theta = zero;
    for j_idx in 0..nv {
        if crisp_set.get(j_idx).copied().flatten().is_some() {
            continue;
        }
        let j = crate::model::VarId(j_idx as u32);
        let max_rc = rc.rc0(j).max(rc.rc1(j));
        if max_rc > theta {
            theta = max_rc;
        }
    }
    theta
}

/// Run F∅IC preprocessing until convergence or budget exhausted.
///
/// For each constraint C, solve the knapsack LP over all variables with current
/// reduced costs. If the knapsack dual multiplier y_c exceeds rc_slack[C], apply
/// an EPT with step k = y_c - rc_slack[C]. Rows are scheduled on a queue: every
/// row once, in index order, and then each row that shares a column with a row
/// whose step raised the bound by more than the tolerance. Emits
/// [`VacEvent::Foic`] after each improving round.
#[allow(clippy::too_many_arguments)]
pub fn foic(
    matrix: &ConstraintMatrix,
    obj: &[i64],
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    nv: usize,
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
) {
    // Standalone FOIC has no BC closure; an all-`None` crisp context means the
    // rc-fixing scans behave exactly as before (one allocation, not a hot path).
    let crisp_set: Vec<Option<bool>> = vec![None; nv];
    // The column index spans every column the rows use, whatever `nv` says.
    let num_cols = (0..matrix.num_constraints())
        .flat_map(|i| matrix.row(ConstraintId(i as u32)))
        .map(|(j, _)| j.0 as usize + 1)
        .max()
        .unwrap_or(0)
        .max(nv);
    let var_index = build_csc(matrix, num_cols);
    let mut queue = row_queue(matrix.num_constraints());
    foic_with_stats(
        matrix,
        &var_index,
        obj,
        rc,
        ticks,
        on_event,
        upper_bound,
        nv,
        &crisp_set,
        rc_fixed_set,
        rc_fixed,
        verify_dual_each_iteration,
        objective_box(obj),
        &mut queue,
        true,
        DEFAULT_TOLERANCE,
        &mut VacStats::default(),
        &mut CertLog::new(false),
    );
}

/// F∅IC to its fixpoint on `queue`. With `schedule_all`, every row is
/// scheduled first, in index order, and `queue` must hold no row F∅IC instance;
/// otherwise the rows already on `queue` are the first round.
///
/// A round is the rows scheduled when the previous one ended; with
/// `schedule_all` the first is one sweep over the matrix. A row's
/// step depends only on the reduced costs of its columns, its own multiplier
/// and the root closure, so a step can only enable steps on rows sharing a
/// column with it. The step is maximal — the row's own knapsack admits no
/// further step afterwards — so the row does not reschedule itself. A step that
/// raises the bound by no more than `tolerance` schedules nothing: what it
/// would enable is finer than the caller asked for.
///
/// After each improving round the reduced-cost fixing scan runs over every
/// column, since a higher bound can make a column fixable without its own
/// reduced cost changing; then the dual is verified and a [`VacEvent::Foic`]
/// is emitted. The budget is checked between rounds.
#[allow(clippy::too_many_arguments)]
pub fn foic_with_stats(
    matrix: &ConstraintMatrix,
    var_index: &VariableIndex,
    obj: &[i64],
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    nv: usize,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
    objective_box: Option<ActiveScalar>,
    queue: &mut PropQueue,
    schedule_all: bool,
    tolerance: Rational,
    stats: &mut VacStats,
    cert: &mut CertLog,
) {
    crate::trace_scope!("foic_pass");
    if ticks.budget_exceeded() {
        return;
    }
    if schedule_all {
        for idx in 0..matrix.num_constraints() {
            enqueue_foic(queue, ConstraintId(idx as u32));
        }
    }
    let mut round_left = queue.len();
    let mut improved = false;
    let mut vars = Vec::new();
    let mut knapsack_buffers = KnapsackBuffers::default();

    while let Some(p) = queue.dequeue() {
        let (c_id, part) = row_prop(p);
        debug_assert_eq!(part, RowPart::Foic, "only F∅IC is scheduled here");
        let entry = rc.delta_zero();
        if foic_row(
            c_id,
            matrix,
            rc,
            ticks,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            &mut vars,
            &mut knapsack_buffers,
        ) {
            improved = true;
            // `rc` is a consistent dual here: this constraint's δ_∅/slacks are
            // committed and any fixings made inside used exactly these values.
            cert.record(rc, matrix.num_constraints(), rc_fixed);
            // The caller stops as infeasible (`InfeasibilitySource::ObjectiveBox`).
            if exceeds_box(rc, objective_box) {
                return;
            }
            // An unrepresentable gain counts as real progress, as in
            // `step_gain_is_negligible`.
            let moved = checked_add_wide(to_r(rc.delta_zero()), -to_r(entry))
                .is_none_or(|gain| gain > tolerance);
            if moved {
                let mut visited = 0u64;
                for (j, _) in matrix.row(c_id) {
                    if crisp_set.get(j.0 as usize).copied().flatten().is_some() {
                        continue;
                    }
                    for c2 in var_index.constraints_of(j) {
                        visited += 1;
                        if c2 != c_id {
                            enqueue_foic(queue, c2);
                        }
                    }
                }
                charge_span!(
                    ticks,
                    F0IC_WAKE_ALPHA * visited,
                    "f0ic_wake",
                    items = visited
                );
            }
        }

        round_left -= 1;
        if round_left > 0 {
            continue;
        }
        if improved {
            // Full scan catches variables made fixable by δ_∅ increases that
            // did not involve their own reduced cost changing.
            if let Some(ub) = upper_bound {
                rc_fix_scan(
                    nv,
                    rc,
                    ub,
                    crisp_set,
                    &mut RcFixSink {
                        set: rc_fixed_set,
                        list: rc_fixed,
                    },
                    ticks,
                );
                cert.record(rc, matrix.num_constraints(), rc_fixed);
            }
            // Per-round verification over the complete certificate ledger.
            if verify_dual_each_iteration {
                verify_dual(matrix, obj, rc, "FOIC pass");
            }
            on_event(VacEvent::Foic {
                bound: to_r(rc.delta_zero()),
                ticks: ticks.elapsed(),
                num_fixed: rc_fixed.len(),
            });
            stats.foic_passes += 1;
            improved = false;
        }
        if ticks.budget_exceeded() {
            return;
        }
        round_left = queue.len();
    }
}

/// Single-row multiplier steps on the dual, offered to group propagators for
/// their DAC pass ([`crate::propagator::PropagatorKind::dac`]).
///
/// A step adds `k` to the multiplier of one row, with the same checks as a
/// row's F∅IC step: it is refused, leaving the dual unchanged, when an update
/// is not representable or when it would lower `δ_∅`. The reduced-cost fixing
/// and the certificate follow each step.
pub struct DualSteps<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) var_index: &'a VariableIndex,
    pub(crate) rc: &'a mut ReducedCosts,
    pub(crate) ticks: &'a mut TickCounter,
    pub(crate) upper_bound: Option<Rational>,
    pub(crate) crisp_set: &'a [Option<bool>],
    pub(crate) rc_fixed_set: &'a mut [Option<bool>],
    pub(crate) rc_fixed: &'a mut Vec<(VarId, bool)>,
    pub(crate) cert: &'a mut CertLog,
    /// Steps applied so far.
    pub(crate) applied: u64,
}

impl DualSteps<'_> {
    pub fn matrix(&self) -> &ConstraintMatrix {
        self.matrix
    }

    pub fn var_index(&self) -> &VariableIndex {
        self.var_index
    }

    pub fn rc(&self) -> &ReducedCosts {
        self.rc
    }

    /// The value of `j` in the root closure, if it is fixed there. Such a
    /// variable is a constant of every row: a step leaves its reduced cost as it
    /// is.
    #[inline]
    pub fn crisp(&self, j: VarId) -> Option<bool> {
        self.crisp_set.get(j.0 as usize).copied().flatten()
    }

    pub fn ticks(&mut self) -> &mut TickCounter {
        self.ticks
    }

    /// Add `k` to the multiplier of row `c`. Returns whether the step was
    /// applied.
    pub fn step(&mut self, c: ConstraintId, k: ActiveScalar) -> bool {
        if self.rc.blocked_constraint(c) {
            return false;
        }
        let entries = self.matrix.row_len(c) as u64;
        charge_span!(
            self.ticks,
            DUAL_STEP_ALPHA * entries,
            "dual_step",
            items = entries
        );
        let applied = apply_constraint_ept(
            c,
            self.matrix,
            to_r(k),
            self.rc,
            self.upper_bound,
            self.crisp_set,
            self.rc_fixed_set,
            self.rc_fixed,
            false,
        );
        if applied {
            self.applied += 1;
            self.cert
                .record(self.rc, self.matrix.num_constraints(), self.rc_fixed);
        }
        applied
    }
}

/// F∅IC on row `c_id`: the maximal step on its multiplier. Returns whether a
/// step was applied.
#[allow(clippy::too_many_arguments)]
fn foic_row(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    vars: &mut Vec<KnapsackVar>,
    knapsack_buffers: &mut KnapsackBuffers,
) -> bool {
    // A row whose step was rejected as not representable stays blocked
    // until the next theta decrease. Rebuilding its knapsack would only
    // reach the same rejection.
    if rc.blocked_constraint(c_id) {
        return false;
    }

    charge_span!(ticks, F0IC_CONSTRAINT_BETA, "f0ic_constraint");

    // Build knapsack variables from this constraint row, excluding RC-fixed
    // variables. Fixed variables contribute a_j·v_j to the LHS as a
    // constant, so we subtract that from the residual instead.
    let mut residual = ActiveScalar::from(matrix.rhs(c_id));
    vars.clear();
    for (j, a_j) in matrix.row(c_id) {
        if let Some(v) = crisp_set.get(j.0 as usize).copied().flatten() {
            residual -= ActiveScalar::from(a_j) * ActiveScalar::from(v as i64);
        } else {
            vars.push(KnapsackVar {
                id: j,
                a_j,
                c_j: rc.knapsack_cost(j),
            });
        }
    }

    // rc_slack for inequality (as a ceiling), None for equality.
    let rc_slack_opt = if matrix.is_equality(c_id) {
        None
    } else {
        Some(rc.rc_slack(c_id))
    };

    let step = solve_knapsack_with_buffers(vars, rc_slack_opt, residual, ticks, knapsack_buffers);
    crate::flat_probe::count(crate::flat_probe::last_knapsack());
    let exact = to_r(step);
    // Coarsen to a backend-representable step (identity for Rational), so the
    // constraint EPT keeps every updated reduced cost representable.
    let k = ActiveScalar::coarsen_step_toward_zero(exact);
    if k <= rzero() {
        return false;
    }

    // On the dyadic backend the coarsest step can lose most of a non-dyadic
    // multiplier (11/10 becomes 1). Try first the finest step the main loop
    // would take, with the same ceiling on its denominator, and fall back to
    // the coarse step if it does not fit.
    if let Some(fine) = crate::ept::finest_step_candidate(
        k,
        exact,
        crate::ept::exp_ceiling(rc),
        crate::ept::magnitude_ceiling(rc),
    ) {
        vars.clear();
        vars.extend(
            matrix
                .row(c_id)
                .filter(|&(j, _)| rc.rounding_zero(j))
                .map(|(j, a_j)| KnapsackVar {
                    id: j,
                    a_j,
                    c_j: <ActiveScalar as Scalar>::zero(),
                }),
        );
        if apply_constraint_ept(
            c_id,
            matrix,
            fine,
            rc,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            false,
        ) {
            return true;
        }
        // A failed step changes no costs, only these flags: put them back.
        rc.set_blocked_constraint(c_id, false);
        for (j, _) in matrix.row(c_id) {
            rc.set_rounding_zero(j, false);
        }
        for v in vars.iter() {
            rc.set_rounding_zero(v.id, true);
        }
    }

    // Apply EPT for this constraint (returns false and flags vars on overflow).
    // δ_∅ is updated before variables inside, so targeted per-variable
    // checks are valid immediately after each variable is committed.
    apply_constraint_ept(
        c_id,
        matrix,
        k,
        rc,
        upper_bound,
        crisp_set,
        rc_fixed_set,
        rc_fixed,
        false,
    )
}

/// Apply a direct EPT for step size `k` along constraint `c_id`.
///
/// **All arithmetic is pre-checked using i128 intermediates before any state
/// is modified.**  This covers every Ratio<i64> cross-multiplication that
/// would otherwise be unchecked:
///   - `k × a_j` for each variable
///   - the node-consistency update `s + k×a_j` and `rc1 - k×a_j`
///   - the per-variable δ_∅ shift and its accumulation
///   - `k × rhs` and the final `δ_∅ + total_increment`
///   - the new `rc_slack + k`
///
/// If updating some variable rc would become unrepresentable, the EPT is
/// skipped entirely: those variables are flagged `rounding_zero` and the
/// function returns `false`. No state is changed on failure.
///
/// Returns `true` when the EPT was successfully applied.
///
/// A step that would lower δ_∅ is refused unless `allow_loss`, which only
/// a perturbation ([`PerturbOptions`]) passes.
///
/// Maximum magnitude for rc_signed after an EPT update.
///
/// Keeps i64::MAX / 4 headroom so that downstream arithmetic (conflict
/// analysis, EPT step-size, knapsack) can cross-multiply without overflow.
/// When an update would push any variable's |rc_signed| past this limit the
/// entire constraint EPT is rejected, same as an arithmetic overflow.
const RC_SAFE_MAX: i64 = i64::MAX / 4;

#[allow(clippy::too_many_arguments)]
fn apply_constraint_ept(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    k: Rational,
    rc: &mut ReducedCosts,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    allow_loss: bool,
) -> bool {
    let zero = rzero();
    let rc_safe_max = Rational::from(RC_SAFE_MAX);

    // ── Helper: an intermediate that does not fit rejects the step ──────
    //
    // Every use is in the pre-check phase below, before the first mutation, so
    // returning here leaves this constraint exactly as it was — equivalent to
    // choosing step 0, the same decision the representability checks make.
    //
    // This is reachable, not a bug. `delta_zero` converges toward the optimum
    // through exactly representable increments, each consuming one more bit of
    // a bounded significand; once it nears a value the backend cannot refine
    // further, an intermediate here no longer fits. Blocking the constraint
    // keeps the next pass from rebuilding the same knapsack to fail the same
    // way, and the flag clears on the next theta decrease.
    macro_rules! overflow {
        () => {{
            rc.set_blocked_constraint(c_id, true);
            return false;
        }};
    }

    let mut rounding_offenders: Vec<VarId> = Vec::new();

    // ── Pre-check rc_slack update ─────────────────────────────────────────
    let new_slack = match checked_add_wide(to_r(rc.rc_slack(c_id)), k) {
        Some(v) => v,
        None => overflow!(),
    };
    // Representable in the active backend? (identity for Rational; the
    // power-of-two test for Dyadic). Not representable rejects the step, on the
    // same terms as `overflow!`: nothing has been mutated, so the row is left as
    // it was and blocked for this theta level.
    let Some(new_slack) = ActiveScalar::from_rational(new_slack) else {
        overflow!();
    };

    // ── Pre-check k × rhs (will be reduced by fixed-variable contributions) ─
    let mut rhs_product = match checked_mul_wide(k, Rational::from(matrix.rhs(c_id))) {
        Some(v) => v,
        None => overflow!(),
    };

    // ── Pre-check per-variable updates and accumulate δ_∅ increment ──────
    // RC-fixed variables are absent: their constant LHS contribution a_j·v_j
    // is subtracted from the rhs_product instead of updating their rc.
    let mut dz_increment = zero;
    let mut var_updates: Vec<(crate::model::VarId, ActiveScalar)> = Vec::new();
    let mut fixed_updates: Vec<(crate::model::VarId, ActiveScalar, ActiveScalar)> = Vec::new();

    for (j, a_j) in matrix.row(c_id) {
        // k × a_j
        let k_aj = match checked_mul_wide(k, Rational::from(a_j)) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };

        // Fixed by the root closure: fold k·a_j·v_j into the rhs
        // adjustment and leave its reduced cost unchanged.
        if let Some(v) = crisp_set.get(j.0 as usize).copied().flatten() {
            let fixed_contribution = match checked_mul_wide(k_aj, Rational::from(v as i64)) {
                Some(fv) => fv,
                None => overflow!(),
            };
            rhs_product = match checked_add_wide(rhs_product, -fixed_contribution) {
                Some(v) => v,
                None => overflow!(),
            };
            let raw_s = match checked_add_wide(to_r(rc.rc_signed(j)), k_aj) {
                Some(value) => value,
                None => {
                    rounding_offenders.push(j);
                    continue;
                }
            };
            let transfer = if v {
                if raw_s < zero { -raw_s } else { zero }
            } else if raw_s > zero {
                raw_s
            } else {
                zero
            };
            let new_s = if transfer == zero { raw_s } else { zero };
            let Some(new_s) = ActiveScalar::from_rational(new_s) else {
                rounding_offenders.push(j);
                continue;
            };
            let old_unit = to_r(
                rc.unit_multiplier(j)
                    .expect("crisp variable has a materialized unit row"),
            );
            let Some(new_unit) =
                checked_add_wide(old_unit, transfer).and_then(ActiveScalar::from_rational)
            else {
                rounding_offenders.push(j);
                continue;
            };
            fixed_updates.push((j, new_s, new_unit));
            continue;
        }

        let s = to_r(rc.rc_signed(j));
        let rc0 = if s > zero { s } else { zero };
        let rc1 = if s < zero { -s } else { zero };

        // rc1_after = rc1 − k_aj  (= rc1 + (−k_aj))
        let rc1_after = match checked_add_wide(rc1, -k_aj) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };
        let shift = rc0.min(rc1_after);

        // new signed value
        let new_s = match checked_add_wide(s, k_aj) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };

        // Reject if new rc would leave insufficient headroom for downstream ops.
        if new_s > rc_safe_max || new_s < -rc_safe_max {
            rounding_offenders.push(j);
            continue;
        }

        // Representability in the active backend; non-representable → block.
        let Some(new_s) = ActiveScalar::from_rational(new_s) else {
            rounding_offenders.push(j);
            continue;
        };

        // accumulate δ_∅ shift
        dz_increment = match checked_add_wide(dz_increment, shift) {
            Some(v) => v,
            None => overflow!(),
        };

        var_updates.push((j, new_s));
    }

    if !rounding_offenders.is_empty() {
        rounding_offenders.sort_unstable();
        rounding_offenders.dedup();
        for j in rounding_offenders {
            rc.set_rounding_zero(j, true);
        }
        return false;
    }

    // ── Check total δ_∅ increment and final δ_∅ value ────────────────────
    let total_dz_increment = match checked_add_wide(dz_increment, rhs_product) {
        Some(v) => v,
        None => overflow!(),
    };
    // δ_∅ is monotone: a projection must never *lower* the bound. A positive
    // knapsack step `k` gives a node-consistent projection, but the net
    // increment `k·rhs + Σ shift` can still be negative — e.g. an equality with
    // negative rhs whose only priced variable has zero objective (nothing to
    // bank via `shift`), so the increment collapses to `k·rhs < 0`. Committing
    // such a step both violates monotonicity and parks the dual at a strictly
    // worse fixpoint that can block reaching the true optimum. Skip it (leaving
    // this constraint unchanged is equivalent to choosing step 0).
    if total_dz_increment < zero && !allow_loss {
        return false;
    }
    let new_delta_zero = match checked_add_wide(to_r(rc.delta_zero()), total_dz_increment) {
        Some(v) => v,
        None => overflow!(),
    };

    // Reject if the new bound would exceed the headroom limit.
    if new_delta_zero > rc_safe_max || new_delta_zero < -rc_safe_max {
        overflow!();
    }
    let Some(new_delta_zero) = ActiveScalar::from_rational(new_delta_zero) else {
        overflow!();
    };

    // ── All checks passed — apply: δ_∅ first, then per-variable ─────────
    rc.set_delta_zero(new_delta_zero);
    rc.set_rc_slack(c_id, new_slack);
    for (j, new_s, new_unit) in fixed_updates {
        rc.set_signed(j, new_s);
        rc.set_unit_multiplier(j, new_unit);
    }
    if let Some(ub) = upper_bound {
        for (j, new_s) in var_updates {
            let old_s = rc.rc_signed(j);
            rc.set_signed(j, new_s);
            watch_rc_step(c_id, j, old_s, new_s, &k);
            rc_fix_check_one(
                j,
                rc,
                ub,
                crisp_set,
                &mut RcFixSink {
                    set: rc_fixed_set,
                    list: rc_fixed,
                },
            );
        }
    } else {
        for (j, new_s) in var_updates {
            let old_s = rc.rc_signed(j);
            rc.set_signed(j, new_s);
            watch_rc_step(c_id, j, old_s, new_s, &k);
        }
    }
    true
}

/// How large a reduced-cost step the watchpoint below reports.
const RC_STEP_WATCH: i64 = 100_000;

/// Report a reduced cost that moves by a large step during F∅IC.
///
/// Only a reader ever sees this, so nothing is computed unless debug output is
/// installed: the comparison widens two dual values to `Rational` and subtracts
/// them, which is real work on a path that runs once per updated variable.
///
/// The difference is taken through checked arithmetic. Two values that each fit
/// in `Ratio<i64>` can have a difference that does not — dual values acquire
/// large denominators, and subtracting them multiplies those denominators out —
/// and a step too large to represent is exactly the event this watchpoint is
/// looking for, so it is reported rather than computed.
#[inline]
fn watch_rc_step(
    c_id: ConstraintId,
    j: VarId,
    old_s: ActiveScalar,
    new_s: ActiveScalar,
    k: &Rational,
) {
    if !crate::debug::debug_output_enabled() {
        return;
    }
    let large = match (old_s.to_rational(), new_s.to_rational()) {
        (Some(old), Some(new)) => {
            checked_sub_wide(new, old).is_none_or(|step| step.abs() > Rational::from(RC_STEP_WATCH))
        }
        _ => true,
    };
    if large {
        crate::debug_eprintln!(
            "[FOIC-WATCH] C{} var={} rc_signed: {} -> {} (k={})",
            c_id.0,
            j.0,
            old_s,
            new_s,
            k
        );
    }
}

#[cfg(test)]
mod replay_tests {
    use super::{REPLAY_UNPRODUCTIVE_LIMIT, ReplayEntry, VacStats, replay_productive_propagators};
    use crate::constraint_slack::ConstraintSlack;
    use crate::model::{ModelBuilder, Problem};
    use crate::propagation::{
        PropagationBuffers, PropagationContext, bc_prop, enqueue_bc,
        propagate_bounds_split_with_buffers, row_queue,
    };
    use crate::reduced_costs::ReducedCosts;
    use crate::scalar::a as r;
    use crate::ticks::TickCounter;
    use crate::ticks::costs::{REPLAY_ALPHA, REPLAY_BETA};
    use crate::trail::{PropagationKind, Trail};

    #[test]
    fn replay_calls_a_multi_pruning_propagator_once_and_keeps_extra_work() {
        let mut builder = ModelBuilder::new();
        let x = builder.add_variable(0);
        let y = builder.add_variable(0);
        let c = builder.add_constraint(&[(x, 1), (y, 1)], 2, false).unwrap();
        let model = builder.build();
        let problem = Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            obj: &model.obj,
            var_names: &[],
        };
        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let replay = [ReplayEntry {
            var: x,
            value: true,
            constraint: c,
            kind: PropagationKind::Bound,
            antecedent_end: 0,
        }];

        let mut trail = Trail::new(model.num_vars);
        let mut slack = ConstraintSlack::new(&model.matrix);
        let mut queue = row_queue(model.matrix.num_constraints());
        let mut buffers = PropagationBuffers::default();
        let mut ticks = TickCounter::unlimited();
        let mut stats = VacStats::default();
        enqueue_bc(&mut queue, c);
        assert_eq!(
            replay_productive_propagators(
                &replay,
                &problem,
                &mut trail,
                &mut slack,
                &rc,
                r(1),
                &[],
                true,
                &mut ticks,
                &mut buffers,
                &mut queue,
                &mut stats,
                &mut crate::propagator::Propagators::empty(),
            ),
            None
        );
        assert_eq!(trail.value(x), Some(true));
        assert_eq!(trail.value(y), Some(true));
        assert_eq!(stats.replay_calls, 1);
        assert_eq!(stats.replay_extra_literals, 1);

        let mut direct_trail = Trail::new(model.num_vars);
        let mut direct_slack = ConstraintSlack::new(&model.matrix);
        let mut direct_queue = row_queue(model.matrix.num_constraints());
        let mut direct_buffers = PropagationBuffers::default();
        let mut direct_ticks = TickCounter::unlimited();
        let mut ctx = PropagationContext {
            knapsack: true,
            problem: &problem,
            trail: &mut direct_trail,
            slack: &mut direct_slack,
            rc: &rc,
            theta: Some(r(1)),
            ticks: &mut direct_ticks,
            groups: None,
            le_allowance: &[],
        };
        assert!(matches!(
            propagate_bounds_split_with_buffers(
                c,
                crate::propagation::Side::Ge,
                &mut ctx,
                &mut direct_buffers,
                &mut direct_queue,
            ),
            crate::propagation::PropResult::Ok
        ));
        assert_eq!(
            ticks.elapsed(),
            direct_ticks.elapsed() + REPLAY_ALPHA + REPLAY_BETA
        );
    }

    #[test]
    fn replay_continues_after_an_unproductive_mismatch() {
        let mut builder = ModelBuilder::new();
        let x = builder.add_variable(0);
        let y = builder.add_variable(0);
        let changed = builder.add_constraint(&[(x, 1)], 0, false).unwrap();
        let still_productive = builder.add_constraint(&[(y, 1)], 1, false).unwrap();
        let model = builder.build();
        let problem = Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            obj: &model.obj,
            var_names: &[],
        };
        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let replay = [
            ReplayEntry {
                var: x,
                value: true,
                constraint: changed,
                kind: PropagationKind::Bound,
                antecedent_end: 0,
            },
            ReplayEntry {
                var: y,
                value: true,
                constraint: still_productive,
                kind: PropagationKind::Bound,
                antecedent_end: 1,
            },
        ];

        let mut trail = Trail::new(model.num_vars);
        let mut slack = ConstraintSlack::new(&model.matrix);
        let mut queue = row_queue(model.matrix.num_constraints());
        let mut buffers = PropagationBuffers::default();
        let mut ticks = TickCounter::unlimited();
        let mut stats = VacStats::default();
        enqueue_bc(&mut queue, changed);
        enqueue_bc(&mut queue, still_productive);

        assert_eq!(
            replay_productive_propagators(
                &replay,
                &problem,
                &mut trail,
                &mut slack,
                &rc,
                r(1),
                &[],
                true,
                &mut ticks,
                &mut buffers,
                &mut queue,
                &mut stats,
                &mut crate::propagator::Propagators::empty(),
            ),
            None
        );
        assert_eq!(trail.value(x), None);
        assert_eq!(trail.value(y), Some(true));
        assert_eq!(stats.replay_calls, 2);
        assert_eq!(stats.replay_productive_calls, 1);
        assert_eq!(stats.replay_unproductive_calls, 1);
        assert_eq!(stats.replay_failures, 1);
        assert_eq!(stats.replay_longest_unproductive_streak, 1);
    }

    #[test]
    fn replay_stops_after_the_unproductive_call_limit() {
        let mut builder = ModelBuilder::new();
        let mut replay = Vec::new();
        for antecedent_end in 0..=REPLAY_UNPRODUCTIVE_LIMIT {
            let var = builder.add_variable(0);
            let constraint = builder.add_constraint(&[(var, 1)], 0, false).unwrap();
            replay.push(ReplayEntry {
                var,
                value: true,
                constraint,
                kind: PropagationKind::Bound,
                antecedent_end: antecedent_end as u32,
            });
        }
        let model = builder.build();
        let problem = Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            obj: &model.obj,
            var_names: &[],
        };
        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let mut trail = Trail::new(model.num_vars);
        let mut slack = ConstraintSlack::new(&model.matrix);
        let mut queue = row_queue(model.matrix.num_constraints());
        for entry in &replay {
            enqueue_bc(&mut queue, entry.constraint);
        }
        let mut buffers = PropagationBuffers::default();
        let mut ticks = TickCounter::unlimited();
        let mut stats = VacStats::default();

        assert_eq!(
            replay_productive_propagators(
                &replay,
                &problem,
                &mut trail,
                &mut slack,
                &rc,
                r(1),
                &[],
                true,
                &mut ticks,
                &mut buffers,
                &mut queue,
                &mut stats,
                &mut crate::propagator::Propagators::empty(),
            ),
            None
        );
        assert_eq!(stats.replay_calls, REPLAY_UNPRODUCTIVE_LIMIT);
        assert_eq!(stats.replay_unproductive_calls, REPLAY_UNPRODUCTIVE_LIMIT);
        assert_eq!(
            stats.replay_longest_unproductive_streak,
            REPLAY_UNPRODUCTIVE_LIMIT
        );
        assert_eq!(
            queue.dequeue(),
            Some(bc_prop(
                replay[REPLAY_UNPRODUCTIVE_LIMIT as usize].constraint,
                crate::propagation::Side::Ge
            ))
        );
    }
}

#[cfg(test)]
mod le_allowance_tests {
    use super::le_allowance_at;
    use crate::propagation::NO_LE_SIDE;
    use crate::scalar::{a, ar};

    #[test]
    fn le_allowance_is_the_most_excess_that_costs_under_theta() {
        let theta = a(1);
        // No multiplier: excess is free, nothing is ruled out.
        assert_eq!(le_allowance_at(a(0), theta, 10), NO_LE_SIDE);
        // A multiplier at or above theta rules out one unit already.
        assert_eq!(le_allowance_at(a(1), theta, 10), 0);
        assert_eq!(le_allowance_at(a(3), theta, 10), 0);
        // theta / p = 8/3: two units cost 3/4, three cost 9/8.
        assert_eq!(le_allowance_at(ar(3, 8), theta, 10), 2);
        // theta / p = 4 exactly: four units reach theta, so three are allowed,
        // one fewer than floor(theta / p).
        assert_eq!(le_allowance_at(ar(1, 4), theta, 10), 3);
        assert_eq!(le_allowance_at(ar(1, 2), a(2), 10), 3);
        // An allowance the row cannot exceed leaves no `≤` side.
        assert_eq!(le_allowance_at(ar(1, 4), theta, 4), 3);
        assert_eq!(le_allowance_at(ar(1, 4), theta, 3), NO_LE_SIDE);
        assert_eq!(le_allowance_at(a(1), theta, 0), NO_LE_SIDE);
        // Far below theta the quotient is large, and the span rules it out
        // before any unit is counted.
        assert_eq!(le_allowance_at(ar(1, 1 << 40), theta, 10), NO_LE_SIDE);
    }
}

#[cfg(all(test, not(feature = "dyadic")))]
mod tests {
    use super::foic_row;
    use crate::knapsack::KnapsackBuffers;
    use crate::model::ConstraintId;
    use crate::model::ModelBuilder;
    use crate::rational::r;
    use crate::reduced_costs::ReducedCosts;
    use crate::ticks::TickCounter;

    #[test]
    fn foic_folds_root_closure_variables_out_of_knapsack_rows() {
        let mut b = ModelBuilder::new();
        let fixed = b.add_variable(5);
        let live = b.add_variable(1);
        let c = b
            .add_constraint(&[(fixed, 1), (live, 1)], 1, false)
            .unwrap();
        let model = b.build();
        let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let mut rc_fixed_set = vec![None; model.num_vars];
        let crisp_set = vec![Some(true), None];

        let improved = (0..model.matrix.num_constraints()).any(|i| {
            foic_row(
                ConstraintId(i as u32),
                &model.matrix,
                &mut rc,
                &mut TickCounter::unlimited(),
                None,
                &crisp_set,
                &mut rc_fixed_set,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut KnapsackBuffers::default(),
            )
        });

        assert!(!improved);
        assert_eq!(rc.rc1(fixed), r(5));
        assert_eq!(rc.rc1(live), r(1));
        assert_eq!(rc.rc_slack(c), r(0));
    }
}
