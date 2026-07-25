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
use crate::dyadic::Dyadic;
use crate::ept::EptStepResult;
use crate::ept::{
    EptBuffers, apply_ept_with_buffers, apply_prepared_headroom_capped_effects,
    compute_step_size_with_buffers, prepare_headroom_capped_effects, rounding_offenders,
};
use crate::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack_with_buffers};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{
    ConflictKind, PropResult, PropagationBuffers, PropagationContext,
    propagate_bounds_only_with_buffers, propagate_bounds_split_with_buffers,
    propagate_constraint_with_buffers, propagate_knapsack_split_with_buffers,
};
use crate::rational::Rational;
use crate::rational::{
    checked_add, checked_add_wide, checked_div_int, checked_mul_int, checked_mul_wide,
    checked_sub_wide,
};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::{ConstraintMatrix, VariableIndex, build_csc, build_csc_into};
use crate::ticks::{
    TickCounter,
    costs::{
        DOMAIN_WASTE_SWEEP_ALPHA, F0IC_CONSTRAINT_BETA, FOLD_ALPHA, FOLD_BETA, REPLAY_ALPHA,
        REPLAY_BETA,
    },
};
use crate::trail::{PropQueue, PropagationKind, Reason, Trail};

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
}

/// Aggregate counters from a single VAC solve.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VacStats {
    /// Number of improving F∅IC passes.
    pub foic_passes: u64,
    /// Number of completed VAC theta-level iterations.
    pub theta_levels: u64,
    /// Number of theta levels that ended the loop by gaining no more than the
    /// convergence tolerance. At most one per solve; zero means the loop ended
    /// for one of the other reasons.
    pub tolerance_stops: u64,
    /// Number of conflict analyses attempted inside VAC.
    pub conflict_analyses: u64,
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
    /// Box-bound pairs whose mutual dual waste was eagerly cancelled into
    /// `δ_∅` right after an applied conflict direction.
    pub eager_domain_harvests: u64,
    /// Conflict analyses that returned a valid direction.
    pub conflict_selected_directions: u64,
    /// Total nonzero variable coefficients in selected conflict directions.
    pub conflict_direction_vars: u64,
    /// Total nonzero constraint-row coefficients in selected conflict directions.
    pub conflict_direction_rows: u64,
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
/// are both backend-representable (always, for the common integer `ub`),
/// `native` is `Some` and no variable's reduced cost is ever lifted to
/// `Rational`. The exact rational context is retained for the fallback
/// (non-dyadic `ub`, or backend overflow); the decision is identical either way,
/// so fixings stay bit-identical.
struct FixTest {
    /// Native threshold `ub − δ_∅`, when representable in the active backend.
    native: Option<ActiveScalar>,
    /// Exact `δ_∅`, for the rational fallback.
    dz: Rational,
    /// Exact `ub`, for the rational fallback.
    ub: Rational,
    /// Rational threshold `ub − δ_∅` (`None` at extreme denominators), for the
    /// fallback's gcd-free compare.
    rational: Option<Rational>,
}

impl FixTest {
    #[inline]
    fn new(dz_scalar: ActiveScalar, ub: Rational) -> Self {
        // `native` is `Some` when `ub − δ_∅` is exact in the backend: for
        // `Dyadic` that holds for any integer `ub` (integer − dyadic is closed),
        // barring base overflow; `checked_sub` reports the rest as `None`.
        let native = ActiveScalar::from_rational(ub).and_then(|u| u.checked_sub(dz_scalar));
        let dz = to_r(dz_scalar);
        Self {
            native,
            dz,
            ub,
            rational: fix_threshold(dz, ub),
        }
    }

    /// True iff `δ_∅ + rc_val ≥ ub`. A single native compare on the fast path;
    /// the exact rational test (identical result) when the threshold is not
    /// backend-representable.
    #[inline]
    fn fixable(&self, rc_val: ActiveScalar) -> bool {
        match self.native {
            Some(t) => rc_val >= t,
            None => fixable_ge(to_r(rc_val), &self.rational, self.dz, self.ub),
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

#[inline]
fn rc_fix_check_one(
    j: VarId,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    set: &mut [Option<bool>],
    list: &mut Vec<(VarId, bool)>,
) {
    if set[j.0 as usize].is_some() {
        return;
    }
    let test = FixTest::new(rc.delta_zero(), ub);
    if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
        set[j.0 as usize] = Some(v);
        list.push((j, v));
    }
}

/// Scan all variables for reduced-cost fixing opportunities.
/// If `delta_zero + rc[j][v] >= ub`, variable `j` is fixed to `1-v`
/// (BC-forced literals per [`rc_fix_candidate`]). New fixings are appended to
/// `list` and recorded in `set`. O(nv).
#[allow(clippy::needless_range_loop)] // index needed for write-back
fn rc_fix_scan(
    nv: usize,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    set: &mut [Option<bool>],
    list: &mut Vec<(VarId, bool)>,
) {
    let test = FixTest::new(rc.delta_zero(), ub);
    for j_idx in 0..nv {
        if set[j_idx].is_some() {
            continue;
        }
        let j = VarId(j_idx as u32);
        if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
            set[j_idx] = Some(v);
            list.push((j, v));
        }
    }
}

/// Largest reduced cost that could still produce an rc-fixing, over all
/// currently *unfixed* variables. A free `j` is rc-fixable iff
/// `delta_zero + max(rc0(j), rc1(j)) >= ub`; a BC-forced `x_j = v` only via its
/// disagreeing side `rc_v(j)` (see [`rc_fix_candidate`]). So while
/// `delta_zero + max_unfixed_rc < ub`, no variable can be fixed and the O(nv)
/// [`rc_fix_scan`] can be skipped entirely (§3.4). O(nv). The max is taken with
/// native `ActiveScalar` comparisons (`to_r` is order-preserving, so the winner
/// is identical to the old rational scan), and returned in the active backend so
/// the gate in [`rc_fix_after_step`] stays native too.
#[allow(clippy::needless_range_loop)] // index needed for `set` lookup + VarId
fn max_unfixed_rc(
    nv: usize,
    rc: &ReducedCosts,
    crisp: &[Option<bool>],
    set: &[Option<bool>],
) -> ActiveScalar {
    let mut m = azero();
    for j_idx in 0..nv {
        if set[j_idx].is_some() {
            continue;
        }
        let j = VarId(j_idx as u32);
        let v = match crisp[j_idx] {
            Some(true) => rc.rc1(j),
            Some(false) => rc.rc0(j),
            None => rc.rc0(j).max(rc.rc1(j)),
        };
        if v > m {
            m = v;
        }
    }
    m
}

/// Incremental, scan-skipping replacement for the per-EPT-step
/// [`rc_fix_scan`] (§3.4). `bound` is a maintained *over-estimate* of
/// [`max_unfixed_rc`]: it starts equal to it and is bumped up by every EPT
/// step's dirty variables (whose reduced costs just changed), so it stays
/// `>=` the true max over unfixed vars between full scans.
///
/// While `delta_zero + bound < ub`, no unfixed variable can be rc-fixed
/// (`rc0,rc1 <= max(rc0,rc1) <= bound`), so the full O(nv) scan is provably a
/// no-op and is skipped. When the gate fires, a full [`rc_fix_scan`] runs
/// (identical fixings, identical order) and `bound` is re-tightened to the true
/// max over the *remaining* unfixed vars. The produced `rc_fixed` list is
/// therefore bit-identical to scanning every step.
#[allow(clippy::too_many_arguments)]
fn rc_fix_after_step(
    nv: usize,
    rc: &ReducedCosts,
    ub: Rational,
    dirty: &[VarId],
    bound: &mut ActiveScalar,
    crisp: &[Option<bool>],
    set: &mut [Option<bool>],
    list: &mut Vec<(VarId, bool)>,
) {
    // The step raised rc only for `dirty`; keep `bound` a valid over-estimate.
    for &j in dirty {
        let m = rc.rc0(j).max(rc.rc1(j));
        if m > *bound {
            *bound = m;
        }
    }
    if !FixTest::new(rc.delta_zero(), ub).fixable(*bound) {
        return;
    }
    rc_fix_scan(nv, rc, ub, crisp, set, list);
    *bound = max_unfixed_rc(nv, rc, crisp, set);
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
) -> Option<(ConstraintId, ConflictKind)> {
    trail.clear();
    slack.reset_to_empty();
    queue.clear();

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
        slack.on_fix(problem.var_index, j, v);
    }
    for c_idx in 0..problem.matrix.num_constraints() {
        queue.enqueue(ConstraintId(c_idx as u32));
    }

    propagate_BC_to_fixpoint(problem, rc, ticks, trail, slack, queue, propagation_buffers)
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
) -> Option<(ConstraintId, ConflictKind)> {
    queue.clear();

    for &(j, v) in new_fixings {
        match trail.value(j) {
            None => {
                trail.push_virtual(j, v);
                slack.on_fix(problem.var_index, j, v);
                for c_id in problem.var_index.constraints_of(j) {
                    queue.enqueue(c_id);
                }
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

    propagate_BC_to_fixpoint(problem, rc, ticks, trail, slack, queue, propagation_buffers)
}

/// Drain `queue`, propagating bound consistency over `trail`/`slack` to a
/// fixpoint. Returns the first conflict encountered, if any.
#[allow(non_snake_case)] // BC = bound consistency
fn propagate_BC_to_fixpoint(
    problem: &Problem<'_>,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    trail: &mut Trail,
    slack: &mut ConstraintSlack,
    queue: &mut PropQueue,
    propagation_buffers: &mut PropagationBuffers,
) -> Option<(ConstraintId, ConflictKind)> {
    while let Some(c_id) = queue.dequeue() {
        let mut ctx = PropagationContext {
            problem,
            trail,
            slack,
            rc,
            theta: None,
            ticks,
        };
        match propagate_bounds_only_with_buffers(c_id, &mut ctx, propagation_buffers, queue) {
            PropResult::Ok => {}
            PropResult::Conflict { constraint, kind } => return Some((constraint, kind)),
        }
    }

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
/// bound consistency reaches its within-row fixpoint) would never have its
/// cost banked, and the bound would stall at the LP relaxation. rc-fixed seeds
/// are skipped: they are fixed by `obj < ub`, not a constraint, and keep their
/// bound contribution in their own rc.
fn bank_closure_forcings(trail: &Trail, from: usize, rc: &mut ReducedCosts) {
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
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
    bound_queue: &mut PropQueue,
    knapsack_queue: &mut PropQueue,
    stats: &mut VacStats,
) -> Option<(ConstraintId, ConflictKind)> {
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
        ticks.charge((batch_end - cursor) as u64 * REPLAY_ALPHA + REPLAY_BETA);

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
                bound_queue.cancel(c_id);
                let mut ctx = PropagationContext {
                    problem,
                    trail,
                    slack,
                    rc,
                    theta: Some(theta),
                    ticks,
                };
                propagate_bounds_split_with_buffers(
                    c_id,
                    &mut ctx,
                    buffers,
                    bound_queue,
                    knapsack_queue,
                )
            }
            PropagationKind::Knapsack => {
                // The optimized split knapsack propagator assumes the complete
                // bound queue is empty. Guided replay deliberately runs useful
                // calls early, so use the combined propagator, which establishes
                // this row's bound consistency before solving its knapsack LP.
                bound_queue.cancel(c_id);
                knapsack_queue.cancel(c_id);
                let mut ctx = PropagationContext {
                    problem,
                    trail,
                    slack,
                    rc,
                    theta: Some(theta),
                    ticks,
                };
                propagate_constraint_with_buffers(c_id, &mut ctx, buffers, bound_queue)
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
    /// `root_slack` with every current virtual seed applied. Used for rebuilds
    /// and the large-suffix dense fallback instead of replaying every seed.
    vbase_slack: ConstraintSlack,
    /// Whether `seed_value` / `vbase_slack` are valid for the current theta/root.
    vbase_valid: bool,
    /// Theta the seed base was built for; a change forces a full rebuild.
    vbase_theta: Option<ActiveScalar>,
    /// Root epoch (`rc_fixed_len`) the seed base was built for.
    vbase_rc_fixed_len: usize,
    /// Pure-LP mode: build no BC closure (see `rebuild_BC_closure`), so the solve
    /// runs on the raw LP relaxation with an empty crisp set and wall 0.
    pure_lp: bool,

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
    /// Per-constraint marker (indexed by `ConstraintId`): `true` iff the row lost
    /// ≥1 entry to the fold **and** still has ≥1 surviving (unfixed) entry — i.e.
    /// a *partially*-crisp row. Such a row is enqueued every iteration regardless
    /// of whether it currently holds a virtual seed: its knapsack LP-rc forcing
    /// can newly fire from rc drift, and the folded matrix no longer shows its
    /// crisp entries. Fully-crisp rows (folded row empty) are *not* marked — they
    /// can never force and the closure already proved them feasible, so skipping
    /// them is a bit-identical no-op. Recomputed at each refold.
    is_partial_crisp: Vec<bool>,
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

impl RootClosureCache {
    fn new(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        pure_lp: bool,
        fold_min: usize,
        collect_bc: bool,
    ) -> Self {
        let num_constraints = matrix.num_constraints();
        // Start with an identity fold (no crisp members): the folded matrix is a
        // structural copy of the original, so every slack built from it equals a
        // slack built from the original. The first refold happens once the
        // closure lands (see `prepare_pass`).
        let mut folded_matrix = ConstraintMatrix::empty();
        folded_matrix.fold_below_wall_into(matrix, &[]);
        let folded_csc = build_csc(&folded_matrix, num_vars);
        Self {
            root_trail: Trail::new(num_vars),
            trail: Trail::new(num_vars),
            root_slack: ConstraintSlack::new(&folded_matrix),
            slack: ConstraintSlack::new(&folded_matrix),
            queue: PropQueue::new(num_constraints),
            propagation_buffers: PropagationBuffers::default(),
            valid: false,
            rc_fixed_len: 0,
            root_len: 0,
            virtual_end: 0,
            slack_matches_vbase: false,
            seed_value: vec![0i8; num_vars],
            virtual_changes: Vec::new(),
            vbase_slack: ConstraintSlack::new(&folded_matrix),
            vbase_valid: false,
            vbase_theta: None,
            vbase_rc_fixed_len: usize::MAX,
            pure_lp,
            folded_matrix,
            folded_csc,
            folded_len: 0,
            is_partial_crisp: vec![false; num_constraints],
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
    ) -> Result<usize, StopReason> {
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
            )
            .is_some();
            self.rc_fixed_len = rc_fixed.len();
            for (j, v) in self.root_trail.entries_from(prev_root_len) {
                crisp_set[j.0 as usize] = Some(v);
            }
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
            let propagated_len = self.trail.len() - self.virtual_end;
            if propagated_len <= MAX_INCREMENTAL_SLACK_ROLLBACK_LITERALS {
                // Small restart: pop and undo the suffix in one pass. Working
                // slack then describes the old persistent virtual prefix.
                while self.trail.len() > self.virtual_end {
                    let (j, value) = self.trail.pop().expect("propagated suffix is non-empty");
                    self.slack.on_unfix(&self.folded_csc, j, value);
                }
                self.slack_matches_vbase = false;
            } else {
                // Large restart: the seeded snapshot already contains virtual
                // changes recorded after the preceding EPT.
                self.slack.restore_from(&self.vbase_slack);
                self.trail.truncate(self.virtual_end);
                self.slack_matches_vbase = true;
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
        if self.fold_min != usize::MAX
            && ((self.folded_len == 0 && self.root_len > 0)
                || self.root_len >= 2 * self.folded_len.max(self.fold_min))
        {
            let nv = crisp_set.len();
            let nnz = problem.matrix.nnz() as u64;
            ticks.charge(nnz * FOLD_ALPHA + FOLD_BETA);
            self.folded_matrix
                .fold_below_wall_into(problem.matrix, crisp_set);
            build_csc_into(&mut self.folded_csc, &self.folded_matrix, nv);
            // Mark partially-crisp rows (lost ≥1 entry, still non-empty) so the
            // per-iteration enqueue scan can run on the *folded* matrix yet still
            // enqueue rows whose only fixed vars are crisp (no live seed).
            let nc = problem.matrix.num_constraints();
            self.is_partial_crisp.clear();
            self.is_partial_crisp.resize(nc, false);
            for c_idx in 0..nc {
                let c = ConstraintId(c_idx as u32);
                let fl = self.folded_matrix.row_len(c);
                self.is_partial_crisp[c_idx] = fl > 0 && fl < problem.matrix.row_len(c);
            }
            // `restore_from` does not carry `max_abs`, so refresh the static base
            // (incl. `max_abs`) on every slack whose forcing-scan gate reads the
            // folded rows. The residual/lhs are reset to the folded base = full
            // closure state; the working slack is re-seeded next iteration.
            self.root_slack.recompute_static_from(&self.folded_matrix);
            self.slack.recompute_static_from(&self.folded_matrix);
            self.vbase_slack.recompute_static_from(&self.folded_matrix);
            self.folded_len = self.root_len;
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
    fn apply_virtual_seeds(&mut self, rc: &ReducedCosts, theta: ActiveScalar) {
        let rebuild = !self.vbase_valid
            || self.vbase_theta.as_ref() != Some(&theta)
            || self.vbase_rc_fixed_len != self.rc_fixed_len;
        if rebuild {
            self.rebuild_virtual_base(rc, theta);
        }

        #[cfg(debug_assertions)]
        self.assert_seeds_match_scan(rc, &theta);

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
        } else {
            for &j in &self.virtual_changes {
                let seed = self.seed_value[j.0 as usize];
                if seed == 0 {
                    if !self.slack_matches_vbase {
                        let old_value = self
                            .trail
                            .value(j)
                            .expect("removed virtual assignment is on trail");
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
                            self.slack.on_unfix(&self.folded_csc, j, old_value);
                            self.slack.on_fix(&self.folded_csc, j, new_value);
                        }
                        self.trail.update_virtual(j, new_value);
                    }
                } else {
                    let new_value = seed == 1;
                    if !self.slack_matches_vbase {
                        self.slack.on_fix(&self.folded_csc, j, new_value);
                    }
                    self.trail.push_virtual(j, new_value);
                    self.virtual_end += 1;
                }
            }
            self.virtual_changes.clear();
        }

        #[cfg(debug_assertions)]
        self.assert_virtual_trail_matches_seeds();

        // The working slack (root + seeds) must match the working trail exactly.
        // Checked against the *folded* matrix: the crisp members remain on the
        // working trail but are absent from the folded rows / folded RHS, so a
        // fresh recompute from the folded matrix matches the folded slack.
        #[cfg(debug_assertions)]
        self.slack
            .assert_consistent(&self.folded_matrix, &self.trail);
    }

    /// Full rebuild of the seed base from a fresh `nv` scan.
    fn rebuild_virtual_base(&mut self, rc: &ReducedCosts, theta: ActiveScalar) {
        self.virtual_changes.clear();
        self.vbase_slack.restore_from(&self.root_slack);
        self.seed_value.iter_mut().for_each(|s| *s = 0);
        let nv = self.seed_value.len();
        for j_idx in 0..nv {
            let j = VarId(j_idx as u32);
            if let Some(v) = virtual_seed_value(&self.root_trail, rc, theta, j) {
                self.seed_value[j_idx] = if v { 1 } else { 2 };
                self.vbase_slack.on_fix(&self.folded_csc, j, v);
            }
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
    ) {
        // If the base is stale for any other reason, skip — the next
        // `apply_virtual_seeds` will rebuild from scratch.
        if !self.vbase_valid
            || self.vbase_theta.as_ref() != Some(&theta)
            || self.vbase_rc_fixed_len != self.rc_fixed_len
        {
            return;
        }
        for &j in dirty {
            let new = match virtual_seed_value(&self.root_trail, rc, theta, j) {
                Some(true) => 1i8,
                Some(false) => 2,
                None => 0,
            };
            let old = self.seed_value[j.0 as usize];
            if new == old {
                continue;
            }
            if old != 0 {
                self.vbase_slack.on_unfix(&self.folded_csc, j, old == 1);
            }
            if new != 0 {
                self.vbase_slack.on_fix(&self.folded_csc, j, new == 1);
            }
            self.seed_value[j.0 as usize] = new;
            self.virtual_changes.push(j);
        }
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
        &[bool],
    ) {
        (
            &mut self.trail,
            &mut self.slack,
            &self.folded_matrix,
            &self.folded_csc,
            &self.is_partial_crisp,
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
                Some(true) => 1i8,
                Some(false) => 2,
                None => 0,
            };
            debug_assert_eq!(
                self.seed_value[j_idx], expect,
                "virtual seed drift at {j:?} (theta={theta})"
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

fn find_domain_bound_rows(
    matrix: &ConstraintMatrix,
    nv: usize,
) -> (Vec<Option<ConstraintId>>, Vec<Option<ConstraintId>>) {
    let mut lower = vec![None; nv];
    let mut upper = vec![None; nv];
    for c_idx in 0..matrix.num_constraints() {
        let c_id = ConstraintId(c_idx as u32);
        if matrix.is_equality(c_id) {
            continue;
        }
        if matrix.row_len(c_id) != 1 {
            continue;
        }
        let (j, a_j) = matrix
            .row(c_id)
            .next()
            .expect("row_len == 1 guarantees exactly one entry");
        match (a_j, matrix.rhs(c_id)) {
            (1, 0) => lower[j.0 as usize] = Some(c_id),
            (-1, -1) => upper[j.0 as usize] = Some(c_id),
            _ => {}
        }
    }
    (lower, upper)
}

/// Eagerly cancel the box-bound pair waste left behind by an applied conflict
/// direction. Conflict-analysis weakening deposits dual mass on the box-bound
/// rows, and mass on *both* rows of a pair prices the vacuous `0 >= -1` —
/// pure waste no EPT/F∅IC move can reclaim (their moves only ever raise row
/// duals). Without this pass the waste hides `δ_∅` mass until solve exit,
/// weakening the mid-run `δ_∅ >= ub` conflict test and the `δ_∅ + rc >= ub`
/// fixing scans.
///
/// Only the pure pair cancellation is performed eagerly: it leaves every
/// reduced cost untouched, so rc-driven heuristics (virtual seeding, theta
/// scheduling, knapsack pricing) see exactly the state they would have seen
/// without it, while `δ_∅` gets strictly stronger. The rc-opposing
/// projections are deliberately left to the solve-exit canonicalization
/// ([`ReducedCosts::harvest_domain_pair`]): draining rc into `δ_∅` mid-run
/// starves those heuristics and measurably weakens final bounds.
///
/// Sweeps the box-bound rows among the direction's dirty slack rows — the
/// only place a new deposit can land — and returns the number of pairs
/// cancelled.
fn cancel_direction_domain_waste(
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    lower_bounds: &[Option<ConstraintId>],
    upper_bounds: &[Option<ConstraintId>],
    dir: &Direction,
    ticks: &mut TickCounter,
) -> u64 {
    ticks.charge(dir.dirty_slacks().len() as u64 * DOMAIN_WASTE_SWEEP_ALPHA);
    let mut count = 0u64;
    for &i in dir.dirty_slacks() {
        if matrix.is_equality(i) || matrix.row_len(i) != 1 {
            continue;
        }
        let (j, _) = matrix
            .row(i)
            .next()
            .expect("row_len == 1 guarantees exactly one entry");
        let (Some(lower), Some(upper)) = (lower_bounds[j.0 as usize], upper_bounds[j.0 as usize])
        else {
            continue;
        };
        if i != lower && i != upper {
            continue;
        }
        // A pair whose rows are both dirty is cancelled on the first visit
        // and no-ops on the second, so it is counted once.
        if rc.cancel_domain_pair_waste(lower, upper) {
            count += 1;
        }
    }
    count
}

/// Reusable scratch for [`weaken_direction_with_root_units`], threaded from the
/// VAC inner loop so the per-iteration / per-dirty-var weakening does not
/// allocate in the steady state (§3.3). All four buffers are cleared and
/// reused on each call; capacity is retained across calls.
#[derive(Default)]
struct WeakenBuffers {
    /// Snapshot of `dir.dirty_vars()` taken before the loop mutates `dir`.
    vars: Vec<VarId>,
    /// The reason row currently being weakened against.
    row: Vec<(VarId, i64)>,
    /// Per-candidate slack-coefficient updates accumulated by `try_apply`.
    slack_updates: Vec<(ConstraintId, Rational)>,
    /// Per-candidate equality-weight updates accumulated by `try_apply`.
    eq_updates: Vec<(ConstraintId, Rational)>,
}

#[allow(clippy::too_many_arguments)]
fn weaken_direction_with_root_units(
    matrix: &ConstraintMatrix,
    trail: &Trail,
    root_len: usize,
    lower_bounds: &[Option<ConstraintId>],
    upper_bounds: &[Option<ConstraintId>],
    dir: &mut Direction,
    rc: &ReducedCosts,
    buffers: &mut WeakenBuffers,
) -> bool {
    fn accumulate_constraint_update(
        updates: &mut Vec<(ConstraintId, Rational)>,
        row: ConstraintId,
        delta: Rational,
    ) -> Result<(), crate::rational::Overflow> {
        if delta == rzero() {
            return Ok(());
        }
        if let Some((_, total)) = updates.iter_mut().find(|(id, _)| *id == row) {
            *total = checked_add(*total, delta)?;
        } else {
            updates.push((row, delta));
        }
        Ok(())
    }

    enum CandidateResult {
        Applied,
        NotApplicable,
        Overflow,
    }

    let zero = rzero();
    // Disjoint borrows of the four scratch fields so the `row` slice and the
    // `slack_updates`/`eq_updates` buffers can be held simultaneously.
    let WeakenBuffers {
        vars,
        row: row_buf,
        slack_updates,
        eq_updates,
    } = buffers;
    vars.clear();
    vars.extend_from_slice(dir.dirty_vars());

    for &j in vars.iter() {
        let c_j = to_r(dir.coeff(j));
        if c_j == zero {
            continue;
        }
        let active_rc = if c_j > zero {
            to_r(rc.rc1(j))
        } else {
            to_r(rc.rc0(j))
        };
        if active_rc != zero {
            continue;
        }
        let Some(pos) = trail.position(j) else {
            continue;
        };
        if pos >= root_len {
            continue;
        }
        let Reason::Propagated {
            constraint: reason_c,
            ..
        } = trail.reason(j)
        else {
            continue;
        };
        let Some(val_j) = trail.value(j) else {
            continue;
        };

        row_buf.clear();
        row_buf.extend(matrix.row(reason_c));
        let row: &[(VarId, i64)] = row_buf;
        let Some(a_j) = row.iter().find(|(k, _)| *k == j).map(|(_, a)| *a) else {
            continue;
        };

        let try_apply = |dir: &mut Direction,
                         slack_updates: &mut Vec<(ConstraintId, Rational)>,
                         eq_updates: &mut Vec<(ConstraintId, Rational)>,
                         reason_mult: i64,
                         unit_coeff: i64,
                         unit_rhs: i64,
                         use_lower_for_positive: bool|
         -> CandidateResult {
            let matches_unit = if !val_j {
                unit_coeff < 0 && unit_rhs == 0
            } else {
                unit_coeff > 0 && unit_rhs == unit_coeff
            };
            if !matches_unit {
                return CandidateResult::NotApplicable;
            }

            let Some(alpha) = checked_div_int(-c_j, unit_coeff) else {
                return CandidateResult::Overflow;
            };
            if alpha < zero {
                return CandidateResult::NotApplicable;
            }

            let Some(reason_delta) = checked_mul_int(alpha, reason_mult) else {
                return CandidateResult::Overflow;
            };
            slack_updates.clear();
            eq_updates.clear();
            if matrix.is_equality(reason_c) {
                eq_updates.push((reason_c, reason_delta));
            } else {
                slack_updates.push((reason_c, -reason_delta));
            }

            let mut bound_rhs_delta = zero;
            for &(k, a_k) in row {
                if k == j || a_k == 0 {
                    continue;
                }
                let (bound_row, mult, bound_rhs) = if use_lower_for_positive {
                    if a_k > 0 {
                        (
                            lower_bounds[k.0 as usize].unwrap_or_else(|| {
                                panic!("missing lower bound row for var {}", k.0)
                            }),
                            a_k,
                            0i64,
                        )
                    } else {
                        (
                            upper_bounds[k.0 as usize].unwrap_or_else(|| {
                                panic!("missing upper bound row for var {}", k.0)
                            }),
                            -a_k,
                            -1i64,
                        )
                    }
                } else if a_k > 0 {
                    (
                        upper_bounds[k.0 as usize]
                            .unwrap_or_else(|| panic!("missing upper bound row for var {}", k.0)),
                        a_k,
                        -1i64,
                    )
                } else {
                    (
                        lower_bounds[k.0 as usize]
                            .unwrap_or_else(|| panic!("missing lower bound row for var {}", k.0)),
                        -a_k,
                        0i64,
                    )
                };
                let Some(bound_delta) = checked_mul_int(alpha, mult) else {
                    return CandidateResult::Overflow;
                };
                if accumulate_constraint_update(slack_updates, bound_row, -bound_delta).is_err() {
                    return CandidateResult::Overflow;
                }
                let Some(rhs_term) = checked_mul_int(bound_delta, bound_rhs) else {
                    return CandidateResult::Overflow;
                };
                let Some(total_rhs) = checked_add(bound_rhs_delta, rhs_term).ok() else {
                    return CandidateResult::Overflow;
                };
                bound_rhs_delta = total_rhs;
            }

            // The aggregate's RHS is `Σ multiplier · b` over the rows just
            // added: the reason row at `reason_delta`, plus the bound rows
            // already priced into `bound_rhs_delta`. `unit_rhs` is the RHS of
            // the *derived unit*, which has those same bound rows netted out
            // of it — charging it here would count them a second time and
            // understate the direction.
            let Some(rhs_delta) = checked_mul_int(reason_delta, matrix.rhs(reason_c)) else {
                return CandidateResult::Overflow;
            };
            let Some(rhs_total) = checked_add(rhs_delta, bound_rhs_delta).ok() else {
                return CandidateResult::Overflow;
            };
            let Some(new_rhs) = checked_add(to_r(dir.rhs), rhs_total).ok() else {
                return CandidateResult::Overflow;
            };
            for &(i, delta) in eq_updates.iter() {
                if checked_add(to_r(dir.eq_weight(i)), delta).is_err() {
                    return CandidateResult::Overflow;
                }
            }
            for &(i, delta) in slack_updates.iter() {
                if checked_add(to_r(dir.slack_coeff(i)), delta).is_err() {
                    return CandidateResult::Overflow;
                }
            }

            for &(i, delta) in eq_updates.iter() {
                let Some(delta) = ActiveScalar::from_rational(delta) else {
                    return CandidateResult::Overflow;
                };
                if dir.add_eq_weight(i, delta).is_err() {
                    return CandidateResult::Overflow;
                }
            }
            for &(i, delta) in slack_updates.iter() {
                let Some(delta) = ActiveScalar::from_rational(delta) else {
                    return CandidateResult::Overflow;
                };
                if dir.add_slack_coeff(i, delta).is_err() {
                    return CandidateResult::Overflow;
                }
            }
            let Some(new_rhs) = ActiveScalar::from_rational(new_rhs) else {
                return CandidateResult::Overflow;
            };
            dir.rhs = new_rhs;
            dir.set_coeff(j, azero());
            CandidateResult::Applied
        };

        let try_apply_bound = |dir: &mut Direction,
                               bound_row: ConstraintId,
                               unit_coeff: i64,
                               unit_rhs: i64|
         -> CandidateResult {
            let Some(alpha) = checked_div_int(-c_j, unit_coeff) else {
                return CandidateResult::Overflow;
            };
            if alpha < zero {
                return CandidateResult::NotApplicable;
            }

            let Some(rhs_delta) = checked_mul_int(alpha, unit_rhs) else {
                return CandidateResult::Overflow;
            };
            let Some(new_rhs) = checked_add(to_r(dir.rhs), rhs_delta).ok() else {
                return CandidateResult::Overflow;
            };
            let slack_delta = -alpha;
            if checked_add(to_r(dir.slack_coeff(bound_row)), slack_delta).is_err() {
                return CandidateResult::Overflow;
            }
            if slack_delta != zero {
                let Some(slack_delta) = ActiveScalar::from_rational(slack_delta) else {
                    return CandidateResult::Overflow;
                };
                if dir.add_slack_coeff(bound_row, slack_delta).is_err() {
                    return CandidateResult::Overflow;
                }
            }
            let Some(new_rhs) = ActiveScalar::from_rational(new_rhs) else {
                return CandidateResult::Overflow;
            };
            dir.rhs = new_rhs;
            dir.set_coeff(j, azero());
            CandidateResult::Applied
        };

        let Some(upper_sum) = row
            .iter()
            .filter(|(k, _)| *k != j)
            .try_fold(0i64, |acc, &(_, a_k)| acc.checked_add(a_k.max(0)))
        else {
            return false;
        };
        let Some(cand1_rhs_i64) = matrix.rhs(reason_c).checked_sub(upper_sum) else {
            return false;
        };
        match try_apply(dir, slack_updates, eq_updates, 1, a_j, cand1_rhs_i64, false) {
            CandidateResult::Applied => continue,
            CandidateResult::Overflow => return false,
            CandidateResult::NotApplicable => {}
        }

        if matrix.is_equality(reason_c) {
            let Some(lower_sum) = row
                .iter()
                .filter(|(k, _)| *k != j)
                .try_fold(0i64, |acc, &(_, a_k)| acc.checked_add(a_k.min(0)))
            else {
                return false;
            };
            let Some(cand2_rhs_i64) = lower_sum.checked_sub(matrix.rhs(reason_c)) else {
                return false;
            };
            // A successful application has already zeroed this variable's
            // coefficient; falling through would re-weaken it against its own
            // bound row using the stale pre-application `c_j`, depositing a
            // second time and charging the bound row's RHS again.
            match try_apply(
                dir,
                slack_updates,
                eq_updates,
                -1,
                -a_j,
                cand2_rhs_i64,
                true,
            ) {
                CandidateResult::Applied => continue,
                CandidateResult::Overflow => return false,
                CandidateResult::NotApplicable => {}
            }
        }

        let bound_fallback = if c_j < zero {
            lower_bounds[j.0 as usize].map(|row| (row, 1, 0))
        } else {
            upper_bounds[j.0 as usize].map(|row| (row, -1, -1))
        };
        if let Some((bound_row, unit_coeff, unit_rhs)) = bound_fallback {
            match try_apply_bound(dir, bound_row, unit_coeff, unit_rhs) {
                CandidateResult::Applied => continue,
                CandidateResult::Overflow => return false,
                CandidateResult::NotApplicable => {}
            }
        }
    }

    true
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
fn step_gain_is_negligible(rc: &ReducedCosts, entry: Rational, tolerance: Rational) -> bool {
    checked_add_wide(to_r(rc.delta_zero()), -entry)
        .is_some_and(|gain| gain > rzero() && gain <= tolerance)
}

fn verify_dual(matrix: &ConstraintMatrix, obj: &[i64], rc: &ReducedCosts, label: &str) {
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
    /// The lower bound asserted in the conclusion, `ceil(δ_∅)`. For an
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
    nv: usize,
    orig_id: usize,
    token: &str,
    coeffs: &[(usize, num_bigint::BigInt)],
    rhs: &num_bigint::BigInt,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<ReducedRow> {
    use crate::prooflog::{PolBuilder, Term};
    use num_bigint::BigInt;
    use num_traits::{One, Zero};
    let mut pb = PolBuilder::new(nv);
    pb.add(
        &Term {
            token: token.to_string(),
            coeffs,
            rhs: rhs.clone(),
        },
        &BigInt::one(),
    );
    let mut reduced = false;
    for (k, entry) in assign.iter().enumerate() {
        if let Some((v, uid)) = *entry {
            let a = pb.coeff(k).clone();
            if !a.is_zero() {
                prooflog_fold_var(&mut pb, k, v, uid, &a);
                reduced = true;
            }
        }
    }
    if !reduced {
        return Ok((orig_id, coeffs.to_vec(), rhs.clone()));
    }
    let prog = pb.finish(None);
    let id = w.pol(&prog)?;
    let rc: Vec<(usize, BigInt)> = (0..nv)
        .filter_map(|k| {
            let c = pb.coeff(k);
            if c.is_zero() {
                None
            } else {
                Some((k, c.clone()))
            }
        })
        .collect();
    Ok((id, rc, pb.rhs().clone()))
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
    nv: usize,
    rr: &mut ReducedRow,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<()> {
    let token = format!("{}", rr.0);
    *rr = reduce_row(w, nv, rr.0, &token, &rr.1, &rr.2, assign)?;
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

/// Emit an OPB 0/1 ILP and a VeriPB (`.pbp`) cutting-planes proof of the lower
/// bound that certifies every reduced-cost fixing. See [`crate::prooflog`] for
/// the proof shape and scope (non-negative objective; inequalities and
/// equalities, the latter split into `>=`/`<=` rows); callers must validate the
/// scope first, and must ensure the converged dual reconstructs the bound (no
/// rounding-zero loss).
///
/// `obj` is the original objective (for the OPB and the conclusion); `eff_obj`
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
    eff_obj: &[i64],
    ub: Option<Rational>,
    rc: &ReducedCosts,
    groups: &[RcFixGroup],
    bc_forced: &[(VarId, bool, usize)],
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
    write_opb(opb, obj, matrix)?;

    // Row layout: each inequality is one `>=` row; each equality is a `>=` row
    // plus a `<=` row (`Σ −a x >= −b`). A `pol` selects the row whose
    // non-negative multiplier matches the sign of the (signed) dual.
    let rows = opb_rows(matrix);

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

    // ---- unchecked axiom: obj <= ub-1  <=>  Σ -obj_j x_j >= 1-ub ----
    let mut used_axiom = false;
    // The upper-bound axiom's reduced form (map entry): its pbp id, coeffs, rhs,
    // reduced by the crisp prefix as the group `pol`s consume it.
    let mut red_ub: Option<ReducedRow> = None;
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
        let mut body = String::new();
        for (j, c) in &coeffs {
            body.push_str(&format!(" {} x{}", c, j + 1));
        }
        body.push_str(&format!(" >= {rhs}"));
        let id = w.axiom(&body)?;
        used_axiom = true;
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
                reduce_cached(&mut w, nv, &mut red_ge[i], &crisp)?;
            } else {
                let le = red_le[i]
                    .as_mut()
                    .expect("negative multiplier needs a `<=` row");
                reduce_cached(&mut w, nv, le, &crisp)?;
            }
        }
        reduce_cached(&mut w, nv, red_ub.as_mut().unwrap(), &crisp)?;

        for &(j, v) in group.fixings() {
            let ji = j.0 as usize;
            // Already derived as a BC `rup` unit (the variable is both BC-forced
            // and rc-fixed): the literal is in the database, so skip the redundant
            // reduced-cost `pol`.
            if bc_unit_id[ji].is_some() {
                continue;
            }
            // `Σ m_i · reduced_row_i + D · reduced_ub`, then floor the remaining
            // free variables (prefix variables already have zero coefficient in
            // the reduced rows). We emit this faithfully and let VeriPB verify it
            // propagates the fixing — the emitter does not re-check it.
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
            for k in 0..nv {
                if k == ji {
                    continue;
                }
                let a = b.coeff(k).clone();
                if !a.is_zero() {
                    prooflog_floor_var(&mut b, k, &a);
                }
            }
            let prog = b.finish(None);
            w.pol(&prog)?;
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
    let (final_bound, bc_closure): (Rational, &[Option<bool>]) = match goal {
        ProofGoal::Bound {
            final_bound,
            bc_closure,
        } => (final_bound, bc_closure),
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
                            reduce_cached(&mut w, nv, &mut red_ge[i], &crisp)?;
                        } else {
                            let le = red_le[i]
                                .as_mut()
                                .expect("negative Farkas multiplier needs a `<=` row");
                            reduce_cached(&mut w, nv, le, &crisp)?;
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
            w.raw("output NONE;")?;
            // A ub-dependent conflict (rc-fixings rest on the unchecked `obj <=
            // ub-1` axiom) refutes `obj <= ub-1`, i.e. certifies the lower bound
            // `obj >= ub`. A ub-independent conflict (no axiom) is unconditional
            // infeasibility, optimum +∞. `used_axiom ⇔ ub.is_some()`.
            let lb = match ub {
                Some(u) => {
                    w.raw(&format!("conclusion BOUNDS {} INF;", u.numer()))?;
                    BigInt::from(*u.numer())
                }
                None => {
                    w.raw("conclusion BOUNDS INF INF;")?;
                    BigInt::zero()
                }
            };
            w.raw("end pseudo-Boolean proof;")?;
            return Ok(ProofSummary {
                used_unchecked_axiom: used_axiom,
                lower_bound: lb,
                infeasible: true,
            });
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
            reduce_cached(&mut w, nv, &mut red_ge[i], &crisp)?;
        } else {
            let le = red_le[i]
                .as_mut()
                .expect("negative multiplier needs a `<=` row");
            reduce_cached(&mut w, nv, le, &crisp)?;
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
    let lb = reported;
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

    w.raw("output NONE;")?;
    w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
    w.raw("end pseudo-Boolean proof;")?;

    Ok(ProofSummary {
        used_unchecked_axiom: used_axiom,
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
        DEFAULT_FOLD_MIN,
        DEFAULT_TOLERANCE,
        &mut VacStats::default(),
        &mut CertLog::new(verify_dual_each_iteration),
        None,
    )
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
    fold_min: usize,
    tolerance: Rational,
    stats: &mut VacStats,
    cert: &mut CertLog,
    out_crisp: Option<&mut Vec<Option<bool>>>,
) -> StopReason {
    let nc = problem.matrix.num_constraints();
    let nv = problem.var_index.num_vars();

    // Pure-LP mode: ignore the upper bound, which disables every reduced-cost
    // fixing path (the entry scan, FOIC's fixing, and the per-step fixing are all
    // gated on `Some(ub)`). BC-forcing is disabled separately in `prepare_pass`
    // (the closure is built empty, see `rebuild_BC_closure`). Together these leave
    // δ_∅ a pure LP-dual bound the terminal `verify_dual` can reconstruct exactly.
    let upper_bound = if pure_lp { None } else { upper_bound };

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
        rc_fix_scan(nv, rc, ub, &crisp_set, &mut rc_fixed_set, rc_fixed);
        cert.record(rc, nc, rc_fixed);
    }

    let mut root_cache = RootClosureCache::new(problem.matrix, nv, pure_lp, fold_min, cert.enabled);
    let mut out_crisp = out_crisp;
    macro_rules! finish {
        ($reason:expr) => {{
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
            if let Some(out) = out_crisp.as_deref_mut() {
                out.clear();
                out.extend_from_slice(&crisp_set);
            }
            return $reason;
        }};
    }
    let (lower_bounds, upper_bounds) = find_domain_bound_rows(problem.matrix, nv);
    if let Err(reason) = root_cache
        .prepare_pass(problem, rc, ticks, rc_fixed, &mut crisp_set)
        .map(|_| ())
    {
        // Conflict returns skip the tail that hands `bc_log` to the certificate
        // (below), so an Infeasible (BoundConsistency) proof would see an empty
        // `bc_forced` and lose the root-closure literals its group `pol`s must
        // fold. Transfer here too before bailing out.
        finish!(reason);
    }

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

    // F∅IC preprocessing.
    foic_with_stats(
        problem.matrix,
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
        pure_lp,
        stats,
        cert,
    );
    if ticks.budget_exceeded() {
        finish!(StopReason::BudgetExhausted);
    }

    // Over-estimate of `max_unfixed_rc`, maintained across EPT steps so the
    // per-step rc-fixing scan can be skipped when no variable can fix (§3.4).
    // Computed *after* FOIC, which has already mutated `rc`/`rc_fixed_set`.
    let mut rc_fix_bound = upper_bound.map(|_| max_unfixed_rc(nv, rc, &crisp_set, &rc_fixed_set));

    // The caller's convergence tolerance, floored at zero: a negative one would
    // mean "never stop", which no schedule below is written to survive.
    let tolerance = tolerance.max(rzero());

    // Auto-select initial theta: max rc side over all vars.
    let mut theta = initial_theta(nv, rc);

    // Pre-allocate reusable structures.
    let mut dir = Direction::new(nv, nc);
    let mut weakened_dir = Direction::new(nv, nc);
    let mut conflict_buffers = ConflictBuffers::new(nv, nc);
    let mut propagation_buffers = PropagationBuffers::default();
    let mut ept_buffers = EptBuffers::default();
    let mut weaken_buffers = WeakenBuffers::default();
    let mut bound_queue = PropQueue::new(nc);
    let mut knapsack_queue = PropQueue::new(nc);
    let mut replay = Vec::<ReplayEntry>::new();
    let mut replay_pending = false;

    while to_r(theta) >= tolerance {
        if ticks.budget_exceeded() {
            finish!(StopReason::BudgetExhausted);
        }

        // The bound this theta level starts from, to measure what it gained.
        let level_entry_bound = to_r(rc.delta_zero());
        let mut improved = false;
        let mut theta_blocked = false;
        let mut consecutive_discards: u32 = 0;

        loop {
            // The bound this pass starts from, to measure what a step gained.
            let step_entry_bound = to_r(rc.delta_zero());
            if ticks.budget_exceeded() {
                finish!(StopReason::BudgetExhausted);
            }

            let root_len =
                match root_cache.prepare_pass(problem, rc, ticks, rc_fixed, &mut crisp_set) {
                    Ok(root_len) => root_len,
                    Err(reason) => {
                        // See the pre-F∅IC conflict return above: hand the BC log to
                        // the certificate before bailing so the Infeasible proof's
                        // group `pol`s can fold the closure.
                        finish!(reason);
                    }
                };
            // The whole crisp closure sits in `[0, root_len)`, so `root_len` is
            // the CA wall: conflict analysis treats every closure literal as a
            // fixed fact (folded into the effective RHS via `crisp_set`) rather
            // than resolving it.

            // ── Phase 1: Virtual phase (incremental seed base, §2.1) ───────
            root_cache.apply_virtual_seeds(rc, theta);
            let replay_start = root_cache.virtual_end;
            let (trail, slack, fmatrix, fcsc, is_partial_crisp) = root_cache.working();
            // Propagation reads the folded matrix (crisp vars folded out); CA /
            // EPT / weaken / verify_dual below keep `problem` (the original).
            let folded_problem = Problem {
                matrix: fmatrix,
                var_index: fcsc,
                obj: problem.obj,
                var_names: problem.var_names,
            };
            bound_queue.clear();
            knapsack_queue.clear();

            // Enqueue seed scan on the FOLDED matrix. A constraint needs
            // propagation this iteration iff it has an unfixed var that a forcing
            // could touch. Two cases, in ascending `ConstraintId` order to match
            // the pre-fold trajectory exactly:
            //   • `is_partial_crisp[c]` — the row has permanent crisp fixings plus
            //     surviving unfixed vars; its LP-rc forcing can fire from rc drift
            //     even with no live seed, and the folded rows hide the crisp
            //     entries, so mark it unconditionally.
            //   • a folded entry is currently fixed (a virtual seed) — the
            //     remaining rows-with-a-fixed-var the original scan would catch.
            // Fully-crisp rows (empty folded row) are skipped: they can force
            // nothing and the closure already proved them feasible — a
            // bit-identical no-op the original scan wasted work on.
            // `is_partial_crisp` has one entry per constraint, so iterating it
            // visits every `ConstraintId` in ascending order (== `0..nc`).
            for (c_idx, &partial) in is_partial_crisp.iter().enumerate() {
                let c_id = ConstraintId(c_idx as u32);
                if rc.blocked_constraint(c_id) {
                    continue;
                }
                if partial || fmatrix.row(c_id).any(|(j, _)| trail.is_fixed(j)) {
                    bound_queue.enqueue(c_id);
                }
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
                    ticks,
                    &mut propagation_buffers,
                    &mut bound_queue,
                    &mut knapsack_queue,
                    stats,
                )
            } else {
                None
            };

            while conflict.is_none() && (!bound_queue.is_empty() || !knapsack_queue.is_empty()) {
                if let Some(c_id) = bound_queue.dequeue() {
                    stats.ordinary_propagator_calls += 1;
                    let mut ctx = PropagationContext {
                        problem: &folded_problem,
                        trail,
                        slack,
                        rc,
                        theta: Some(theta),
                        ticks,
                    };
                    match propagate_bounds_split_with_buffers(
                        c_id,
                        &mut ctx,
                        &mut propagation_buffers,
                        &mut bound_queue,
                        &mut knapsack_queue,
                    ) {
                        PropResult::Ok => {}
                        PropResult::Conflict { constraint, kind } => {
                            conflict = Some((constraint, kind));
                            break;
                        }
                    }
                } else if let Some(c_id) = knapsack_queue.dequeue() {
                    stats.ordinary_propagator_calls += 1;
                    let mut ctx = PropagationContext {
                        problem: &folded_problem,
                        trail,
                        slack,
                        rc,
                        theta: Some(theta),
                        ticks,
                    };
                    match propagate_knapsack_split_with_buffers(
                        c_id,
                        &mut ctx,
                        &mut propagation_buffers,
                        &mut bound_queue,
                        &mut knapsack_queue,
                    ) {
                        PropResult::Ok => {}
                        PropResult::Conflict { constraint, kind } => {
                            conflict = Some((constraint, kind));
                            break;
                        }
                    }
                }
            }

            // Shadow validation (§1.1): the incrementally-maintained slack must
            // still match a fresh recomputation from the (folded) trail, conflict
            // or not. Checked against the folded matrix, which the working slack
            // is derived from.
            #[cfg(debug_assertions)]
            slack.assert_consistent(fmatrix, trail);

            if conflict.is_none() {
                // VAC-consistent at this theta level.
                break;
            }

            let (conflict_c, kind) = conflict.unwrap();
            stats.conflict_analyses += 1;

            // ── Phase 3: Conflict analysis ─────────────────────────────────
            let mut conflict_ctx = ConflictContext {
                matrix: problem.matrix,
                trail,
                rc,
                theta,
                wall: root_len,
                rc_fixed_set: &crisp_set,
                ticks,
                var_names: problem.var_names,
            };
            let ca_result = analyze_conflict_with_buffers(
                conflict_c,
                kind,
                &mut conflict_ctx,
                &mut dir,
                &mut conflict_buffers,
            );
            let diagnostics = conflict_buffers.diagnostics();
            stats.conflict_resolutions = diagnostics.resolutions;
            stats.conflict_selected_directions = diagnostics.selected_directions;
            stats.conflict_direction_vars = diagnostics.selected_direction_vars;
            stats.conflict_direction_rows = diagnostics.selected_direction_rows;
            if matches!(ca_result, ConflictAnalysisResult::Abort) {
                // Arithmetic overflow or R<=0: this theta level cannot make
                // progress through the current conflict. Treat it as blocked
                // instead of retrying the same analysis indefinitely.
                theta_blocked = true;
                break;
            }

            let selected_result = loop {
                let original_result =
                    compute_step_size_with_buffers(&dir, rc, ticks, &crisp_set, &mut ept_buffers);
                let mut selected_result = original_result;
                weakened_dir.copy_from_active(&dir);
                let weakened = weaken_direction_with_root_units(
                    problem.matrix,
                    trail,
                    root_len,
                    &lower_bounds,
                    &upper_bounds,
                    &mut weakened_dir,
                    rc,
                    &mut weaken_buffers,
                );
                if weakened {
                    let weakened_result = compute_step_size_with_buffers(
                        &weakened_dir,
                        rc,
                        ticks,
                        &crisp_set,
                        &mut ept_buffers,
                    );
                    let prefer_weakened = match (&selected_result, &weakened_result) {
                        (EptStepResult::Infeasible, _) => false,
                        (_, EptStepResult::Infeasible) => true,
                        (EptStepResult::Discard, EptStepResult::Step(_)) => true,
                        (
                            EptStepResult::Discard,
                            EptStepResult::HeadroomCappedStep { applied_k, .. },
                        ) => *applied_k > rzero(),
                        (EptStepResult::Step(_), EptStepResult::Discard) => false,
                        (EptStepResult::HeadroomCappedStep { .. }, EptStepResult::Discard) => false,
                        (EptStepResult::Discard, EptStepResult::Discard) => false,
                        (EptStepResult::Step(k0), EptStepResult::Step(k1)) => k1 > k0,
                        (
                            EptStepResult::Step(k0),
                            EptStepResult::HeadroomCappedStep { applied_k: k1, .. },
                        ) => k1 > k0,
                        (
                            EptStepResult::HeadroomCappedStep { applied_k: k0, .. },
                            EptStepResult::Step(k1),
                        ) => k1 >= k0,
                        (
                            EptStepResult::HeadroomCappedStep { applied_k: k0, .. },
                            EptStepResult::HeadroomCappedStep { applied_k: k1, .. },
                        ) => k1 > k0,
                    };
                    if prefer_weakened {
                        selected_result = weakened_result;
                        std::mem::swap(&mut dir, &mut weakened_dir);
                    }
                }
                if matches!(selected_result, EptStepResult::Discard)
                    && conflict_buffers.select_fallback(&mut dir)
                {
                    continue;
                }
                break selected_result;
            };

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
                    if !apply_ept_with_buffers(&dir, k, rc, ticks, &crisp_set, &mut ept_buffers) {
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
                    stats.eager_domain_harvests += cancel_direction_domain_waste(
                        problem.matrix,
                        rc,
                        &lower_bounds,
                        &upper_bounds,
                        &dir,
                        ticks,
                    );
                    stats.ept_steps += 1;
                    if Dyadic::from_rational_exact(k).is_none() {
                        stats.nondyadic_steps += 1;
                    }
                    if verify_dual_each_iteration {
                        verify_dual(
                            problem.matrix,
                            problem.obj,
                            rc,
                            &format!("VAC step {} k={}", stats.ept_steps, k),
                        );
                    }
                    improved = true;
                    consecutive_discards = 0;
                    if let (Some(ub), Some(bound)) = (upper_bound, rc_fix_bound.as_mut()) {
                        rc_fix_after_step(
                            nv,
                            rc,
                            ub,
                            dir.dirty_vars(),
                            bound,
                            &crisp_set,
                            &mut rc_fixed_set,
                            rc_fixed,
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
                    stats.eager_domain_harvests += cancel_direction_domain_waste(
                        problem.matrix,
                        rc,
                        &lower_bounds,
                        &upper_bounds,
                        &dir,
                        ticks,
                    );
                    if Dyadic::from_rational_exact(applied_k).is_none() {
                        stats.nondyadic_steps += 1;
                    }
                    stats.ept_steps += 1;
                    if verify_dual_each_iteration {
                        verify_dual(
                            problem.matrix,
                            problem.obj,
                            rc,
                            &format!(
                                "VAC headroom-capped step {} k={}",
                                stats.ept_steps, applied_k
                            ),
                        );
                    }
                    improved = true;
                    consecutive_discards = 0;
                    if let (Some(ub), Some(bound)) = (upper_bound, rc_fix_bound.as_mut()) {
                        rc_fix_after_step(
                            nv,
                            rc,
                            ub,
                            dir.dirty_vars(),
                            bound,
                            &crisp_set,
                            &mut rc_fixed_set,
                            rc_fixed,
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
            for (j, value) in trail.entries_from(replay_start) {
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
            ticks.charge(replay.len() as u64 * REPLAY_ALPHA);
            root_cache.update_virtual_base_dirty(rc, theta, dir.dirty_vars());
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
            break;
        }

        if !improved || theta_blocked {
            // Next theta is the smaller of theta/2 and the largest rc strictly
            // below theta. The halving ensures geometric convergence; the rc
            // jump skips past regions where no variable would be newly fixed.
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
                break;
            }
            // The halving is only the accelerator, and it is not always
            // available: a backend value at the bottom of its representable
            // range has no representable half. The rc jump alone still
            // decreases theta strictly (`best_rc < theta` by construction), so
            // fall back to it rather than treating the missing half as fatal.
            theta = match theta.checked_div_int(2) {
                Some(half_theta) => half_theta.min(best_rc),
                None => best_rc,
            };
            rc.reset_rounding_zero_flags();
            rc.reset_blocked_constraint_flags();
        }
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
        verify_rc_fix_certificate(problem, problem.obj, ub, cert);
    }

    // Final dual verification. The identity is checked after every
    // EPT step and FOIC pass above; this closing check also covers the case where
    // the solve converged with no improving step (so no per-iteration check fired).
    // Unit-row multipliers make the identity exact with either fixing mechanism.
    if verify_dual_each_iteration {
        verify_dual(problem.matrix, problem.obj, rc, "converged");
    }

    // Export the crisp closure (rc-fixed ∪ BC-forced) so the prooflog emitter can
    // fold exactly the BC-forced variables banked into δ_∅, rather than rebuilding
    // a (possibly over-forcing) maximal closure. This is the convergence exit;
    // `finish!` exports the same way for every early one.
    if let Some(out) = out_crisp {
        out.clear();
        out.extend_from_slice(&crisp_set);
    }

    StopReason::VACConsistent
}

/// Compute the initial theta: max over all variables of max(rc0(j), rc1(j)).
fn initial_theta(nv: usize, rc: &ReducedCosts) -> ActiveScalar {
    let zero = azero();
    let mut theta = zero;
    for j_idx in 0..nv {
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
/// For each constraint C (in order), solve the knapsack LP over all variables
/// with current reduced costs. If the knapsack dual multiplier y_c exceeds
/// rc_slack[C], apply an EPT with step k = y_c - rc_slack[C].
/// Repeat until no constraint improves.
/// Emits [`VacEvent::Foic`] after each improving pass.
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
    foic_with_stats(
        matrix,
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
        // Public `foic` has no pure-LP plumbing; per-pass verification is a no-op
        // here (it requires pure-LP). `vac_with_stats` drives the real check.
        false,
        &mut VacStats::default(),
        &mut CertLog::new(false),
    );
}

#[allow(clippy::too_many_arguments)]
pub fn foic_with_stats(
    matrix: &ConstraintMatrix,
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
    _pure_lp: bool,
    stats: &mut VacStats,
    cert: &mut CertLog,
) {
    loop {
        if ticks.budget_exceeded() {
            return;
        }
        let improved = foic_pass(
            matrix,
            obj,
            rc,
            ticks,
            upper_bound,
            nv,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            cert,
        );
        if !improved {
            return;
        }
        // Per-pass verification over the complete certificate ledger.
        if verify_dual_each_iteration {
            verify_dual(matrix, obj, rc, "FOIC pass");
        }
        on_event(VacEvent::Foic {
            bound: to_r(rc.delta_zero()),
            ticks: ticks.elapsed(),
            num_fixed: rc_fixed.len(),
        });
        stats.foic_passes += 1;
    }
}

/// Single pass over all constraints. Returns `true` if any constraint improved.
#[allow(clippy::too_many_arguments)]
fn foic_pass(
    matrix: &ConstraintMatrix,
    _obj: &[i64],
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    upper_bound: Option<Rational>,
    nv: usize,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    cert: &mut CertLog,
) -> bool {
    let zero = rzero();
    let mut improved = false;
    let mut vars = Vec::new();
    let mut knapsack_buffers = KnapsackBuffers::default();

    for idx in 0..matrix.num_constraints() {
        let c_id = ConstraintId(idx as u32);

        // A row whose step was rejected as not representable stays blocked
        // until the next theta decrease. Rebuilding its knapsack would only
        // reach the same rejection.
        if rc.blocked_constraint(c_id) {
            continue;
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

        let y_c = solve_knapsack_with_buffers(
            &vars,
            rc_slack_opt,
            residual,
            ticks,
            &mut knapsack_buffers,
        );

        let k = match checked_add_wide(to_r(y_c), -to_r(rc.rc_slack(c_id))) {
            Some(v) => v,
            None => continue, // overflow in y_c - rc_slack; skip this constraint
        };
        // Coarsen to a backend-representable step (identity for Rational), so the
        // constraint EPT keeps every updated reduced cost representable.
        let k = ActiveScalar::coarsen_step_toward_zero(k);
        if k <= zero {
            continue;
        }

        // Apply EPT for this constraint (returns false and flags vars on overflow).
        // δ_∅ is updated before variables inside, so targeted per-variable
        // checks are valid immediately after each variable is committed.
        if apply_constraint_ept(
            c_id,
            matrix,
            k,
            rc,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
        ) {
            improved = true;
            // `rc` is a consistent dual here: this constraint's δ_∅/slacks are
            // committed and any fixings made inside used exactly these values.
            cert.record(rc, matrix.num_constraints(), rc_fixed);
        }
    }

    // Full scan catches variables made fixable by δ_∅ increases that did not
    // involve their own reduced cost changing.
    if improved && let Some(ub) = upper_bound {
        rc_fix_scan(nv, rc, ub, crisp_set, rc_fixed_set, rc_fixed);
        cert.record(rc, matrix.num_constraints(), rc_fixed);
    }

    improved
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
    if total_dz_increment < zero {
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
            rc_fix_check_one(j, rc, ub, crisp_set, rc_fixed_set, rc_fixed);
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
        PropagationBuffers, PropagationContext, propagate_bounds_split_with_buffers,
    };
    use crate::reduced_costs::ReducedCosts;
    use crate::scalar::a as r;
    use crate::ticks::TickCounter;
    use crate::ticks::costs::{REPLAY_ALPHA, REPLAY_BETA};
    use crate::trail::{PropQueue, PropagationKind, Trail};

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
        let mut bound_queue = PropQueue::new(model.matrix.num_constraints());
        let mut knapsack_queue = PropQueue::new(model.matrix.num_constraints());
        let mut buffers = PropagationBuffers::default();
        let mut ticks = TickCounter::unlimited();
        let mut stats = VacStats::default();
        bound_queue.enqueue(c);
        assert_eq!(
            replay_productive_propagators(
                &replay,
                &problem,
                &mut trail,
                &mut slack,
                &rc,
                r(1),
                &mut ticks,
                &mut buffers,
                &mut bound_queue,
                &mut knapsack_queue,
                &mut stats,
            ),
            None
        );
        assert_eq!(trail.value(x), Some(true));
        assert_eq!(trail.value(y), Some(true));
        assert_eq!(stats.replay_calls, 1);
        assert_eq!(stats.replay_extra_literals, 1);

        let mut direct_trail = Trail::new(model.num_vars);
        let mut direct_slack = ConstraintSlack::new(&model.matrix);
        let mut direct_bound_queue = PropQueue::new(model.matrix.num_constraints());
        let mut direct_knapsack_queue = PropQueue::new(model.matrix.num_constraints());
        let mut direct_buffers = PropagationBuffers::default();
        let mut direct_ticks = TickCounter::unlimited();
        let mut ctx = PropagationContext {
            problem: &problem,
            trail: &mut direct_trail,
            slack: &mut direct_slack,
            rc: &rc,
            theta: Some(r(1)),
            ticks: &mut direct_ticks,
        };
        assert!(matches!(
            propagate_bounds_split_with_buffers(
                c,
                &mut ctx,
                &mut direct_buffers,
                &mut direct_bound_queue,
                &mut direct_knapsack_queue,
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
        let mut bound_queue = PropQueue::new(model.matrix.num_constraints());
        let mut knapsack_queue = PropQueue::new(model.matrix.num_constraints());
        let mut buffers = PropagationBuffers::default();
        let mut ticks = TickCounter::unlimited();
        let mut stats = VacStats::default();
        bound_queue.enqueue(changed);
        bound_queue.enqueue(still_productive);

        assert_eq!(
            replay_productive_propagators(
                &replay,
                &problem,
                &mut trail,
                &mut slack,
                &rc,
                r(1),
                &mut ticks,
                &mut buffers,
                &mut bound_queue,
                &mut knapsack_queue,
                &mut stats,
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
        let mut bound_queue = PropQueue::new(model.matrix.num_constraints());
        let mut knapsack_queue = PropQueue::new(model.matrix.num_constraints());
        for entry in &replay {
            bound_queue.enqueue(entry.constraint);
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
                &mut ticks,
                &mut buffers,
                &mut bound_queue,
                &mut knapsack_queue,
                &mut stats,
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
            bound_queue.dequeue(),
            Some(replay[REPLAY_UNPRODUCTIVE_LIMIT as usize].constraint)
        );
    }
}

#[cfg(all(test, not(feature = "dyadic")))]
mod tests {
    use super::{
        CertLog, WeakenBuffers, find_domain_bound_rows, foic_pass, weaken_direction_with_root_units,
    };
    use crate::conflict::Direction;
    use crate::model::{ConstraintId, ModelBuilder};
    use crate::rational::{Rational, r};
    use crate::reduced_costs::ReducedCosts;
    use crate::sparse::ConstraintMatrix;
    use crate::ticks::TickCounter;
    use crate::trail::{PropagationKind, Trail};

    /// The aggregate RHS the direction's own row multipliers support,
    /// `Σ_i mult_i · b_i` (`mult_i = −slack_coeff(i)` for an inequality,
    /// `eq_weight(i)` for an equality). A direction claims the inequality
    /// `Σ_j c_j x_j >= rhs`, so `rhs` must equal this sum — offset by
    /// `base_rhs` for the tests below, which seed a bare coefficient without
    /// the rows that would have introduced it.
    fn rhs_supported_by_multipliers(
        matrix: &ConstraintMatrix,
        dir: &Direction,
        base_rhs: Rational,
    ) -> Rational {
        let mut total = base_rhs;
        for i in 0..matrix.num_constraints() {
            let c = ConstraintId(i as u32);
            let mult = if matrix.is_equality(c) {
                dir.eq_weight(c)
            } else {
                -dir.slack_coeff(c)
            };
            if mult != r(0) {
                total += mult * r(matrix.rhs(c));
            }
        }
        total
    }

    #[test]
    fn root_unit_weakening_uses_lower_bound_for_negative_coeff() {
        let mut b = ModelBuilder::new();
        let x = b.add_variable(0);
        let y = b.add_variable(0);
        let reason_c = b.add_constraint(&[(x, -1), (y, -1)], 0, false).unwrap();
        let model = b.build();

        let mut trail = Trail::new(model.num_vars);
        trail.push_propagated(x, false, reason_c, PropagationKind::Bound, 0);

        let mut dir = Direction::new(model.num_vars, model.matrix.num_constraints());
        dir.set_coeff(x, r(-1));
        dir.rhs = r(1);

        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let (lower_bounds, upper_bounds) = find_domain_bound_rows(&model.matrix, model.num_vars);

        assert!(weaken_direction_with_root_units(
            &model.matrix,
            &trail,
            1,
            &lower_bounds,
            &upper_bounds,
            &mut dir,
            &rc,
            &mut WeakenBuffers::default(),
        ));

        let lower_x = lower_bounds[x.0 as usize].expect("missing x >= 0 row");
        assert_eq!(dir.coeff(x), r(0));
        assert_eq!(dir.slack_coeff(lower_x), r(-1));
        assert_eq!(dir.rhs, r(1));
        assert_eq!(
            dir.rhs,
            rhs_supported_by_multipliers(&model.matrix, &dir, r(1))
        );
    }

    /// Weakening against the row that propagated a root unit prices the row's
    /// *other* variables at their box bounds, and those bounds' RHS must be
    /// charged exactly once. `3x + y >= 4` forces `x = 1` (because `y <= 1`),
    /// and the aggregate `1·(3x + y >= 4) + 1·(−y >= −1)` is `3x >= 3` — so
    /// the weakened direction's RHS is `1·4 + 1·(−1) = 3`, not `2`.
    #[test]
    fn root_unit_weakening_charges_bound_row_rhs_once() {
        let mut b = ModelBuilder::new();
        let x = b.add_variable(0);
        let y = b.add_variable(0);
        let reason_c = b.add_constraint(&[(x, 3), (y, 1)], 4, false).unwrap();
        let model = b.build();

        let mut trail = Trail::new(model.num_vars);
        trail.push_propagated(x, true, reason_c, PropagationKind::Bound, 0);

        let mut dir = Direction::new(model.num_vars, model.matrix.num_constraints());
        dir.set_coeff(x, r(-3));
        dir.rhs = r(0);

        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let (lower_bounds, upper_bounds) = find_domain_bound_rows(&model.matrix, model.num_vars);

        assert!(weaken_direction_with_root_units(
            &model.matrix,
            &trail,
            1,
            &lower_bounds,
            &upper_bounds,
            &mut dir,
            &rc,
            &mut WeakenBuffers::default(),
        ));

        let upper_y = upper_bounds[y.0 as usize].expect("missing -y >= -1 row");
        assert_eq!(dir.coeff(x), r(0));
        assert_eq!(dir.slack_coeff(reason_c), r(-1));
        assert_eq!(dir.slack_coeff(upper_y), r(-1));
        assert_eq!(
            dir.rhs,
            rhs_supported_by_multipliers(&model.matrix, &dir, r(0))
        );
        assert_eq!(dir.rhs, r(3));
    }

    /// The same charge-once requirement on the equality branch, which enters
    /// the aggregate with a negative multiplier. `x − y = −1` forces `x = 0`
    /// (because `y <= 1`), and `−1·(x − y = −1) + 1·(−y >= −1)` is `−x >= 0` —
    /// so the weakened direction's RHS is `(−1)·(−1) + 1·(−1) = 0`, not `−1`.
    #[test]
    fn root_unit_weakening_charges_bound_row_rhs_once_for_equalities() {
        let mut b = ModelBuilder::new();
        let x = b.add_variable(0);
        let y = b.add_variable(0);
        let reason_c = b.add_constraint(&[(x, 1), (y, -1)], -1, true).unwrap();
        let model = b.build();

        let mut trail = Trail::new(model.num_vars);
        trail.push_propagated(x, false, reason_c, PropagationKind::Bound, 0);

        let mut dir = Direction::new(model.num_vars, model.matrix.num_constraints());
        dir.set_coeff(x, r(1));
        dir.rhs = r(0);

        let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let (lower_bounds, upper_bounds) = find_domain_bound_rows(&model.matrix, model.num_vars);

        assert!(weaken_direction_with_root_units(
            &model.matrix,
            &trail,
            1,
            &lower_bounds,
            &upper_bounds,
            &mut dir,
            &rc,
            &mut WeakenBuffers::default(),
        ));

        let upper_y = upper_bounds[y.0 as usize].expect("missing -y >= -1 row");
        assert_eq!(dir.coeff(x), r(0));
        assert_eq!(dir.eq_weight(reason_c), r(-1));
        assert_eq!(dir.slack_coeff(upper_y), r(-1));
        assert_eq!(
            dir.rhs,
            rhs_supported_by_multipliers(&model.matrix, &dir, r(0))
        );
        assert_eq!(dir.rhs, r(0));
    }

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

        let improved = foic_pass(
            &model.matrix,
            &model.obj,
            &mut rc,
            &mut TickCounter::unlimited(),
            None,
            model.num_vars,
            &crisp_set,
            &mut rc_fixed_set,
            &mut Vec::new(),
            &mut CertLog::new(false),
        );

        assert!(!improved);
        assert_eq!(rc.rc1(fixed), r(5));
        assert_eq!(rc.rc1(live), r(1));
        assert_eq!(rc.rc_slack(c), r(0));
    }
}
