//! Public `Solver` API (§12).
//!
//! Owns all solver state: model data, reduced costs, and tick counter.
//! Supports incremental use: `add_constraint`, `decompose_slack`,
//! `modify_constraint`, and repeated `solve()` calls.

use std::io::{self, Write};
use std::time::Duration;
use std::time::Instant;

use num_traits::Zero;

use crate::dyadic::is_dyadic;
use crate::knapsack::{KnapsackVar, solve_knapsack};
use crate::model::{ConstraintId, Model, Problem, VarId};
use crate::prooflog::{ProofUnsupported, check_supported};
use crate::rational::{Rational, checked_add_wide, checked_mul_wide, floor_toward_zero};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::{ConstraintMatrix, build_csc};
use crate::ticks::TickCounter;
use crate::vac::{
    CertLog, DEFAULT_FOLD_MIN, InfeasibilitySource, ProofGoal, ProofSummary, RcFixGroup,
    StopReason, VacEvent, VacStats, emit_prooflog, vac_with_stats,
};

/// Why [`Solver::write_prooflog`] could not produce a proof log.
#[derive(Debug)]
pub enum ProofLogError {
    /// The instance is outside the proof-log v1 scope.
    Unsupported(ProofUnsupported),
    /// The objective was clamped by the upper-bound ceiling (`effective obj !=
    /// obj`); the proof does not yet bridge clamped coefficients.
    ObjectiveClamped,
    /// The instance is infeasible. The proof log certifies accumulated *lower
    /// bounds*, not infeasibility; there is no bound to reconstruct (any `δ_∅` is
    /// a stale partial). We emit nothing rather than claim a refutation the solver
    /// did not actually derive.
    Infeasible,
    /// The converged dual does not reconstruct the accumulated lower bound. The
    /// termination sweep ([`materialize_forcing_multipliers`](crate::vac))
    /// materializes BC-forcing multipliers (single- and multi-variable, via
    /// triangular back-substitution) whenever the bound is an LP dual. The
    /// remaining gap is **integer bounds** `δ_∅ > LP_opt`: BC-forcing can round a
    /// fractional variable to an integer and bank bound above the LP optimum (the
    /// MaxSAT-valid `δ_∅ ≤ IP_opt`), which *no* non-negative LP-dual `pol` can
    /// certify — the sweep reverts and the bound is left folded. The reported
    /// bound is still sound; it just isn't recoverable as a self-contained LP-dual
    /// certificate (certifying it needs the BC-forced derived units folded with
    /// the solver's exact bound-banking crisp_set).
    BoundNotCertifiable {
        /// The accumulated lower bound the solver reports (`ceil`-ed).
        reported: num_bigint::BigInt,
        /// The bound the converged dual actually reconstructs (`ceil`-ed).
        certifiable: num_bigint::BigInt,
    },
    /// Writing the `.opb` or `.pbp` failed.
    Io(io::Error),
    /// The most recent `solve()` ran without certificate collection, so the
    /// per-fixing dual certificates and BC-forced log needed to certify the
    /// bound are unavailable (or `solve()` was never called). Call
    /// [`set_collect_certificate(true)`](Solver::set_collect_certificate)
    /// before `solve()`.
    CertificateNotCollected,
}

impl std::fmt::Display for ProofLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofLogError::Unsupported(e) => write!(f, "{e}"),
            ProofLogError::ObjectiveClamped => write!(
                f,
                "proof log unsupported: the upper bound clamped an objective \
                 coefficient (effective objective differs from the objective)"
            ),
            ProofLogError::Infeasible => write!(
                f,
                "proof log unsupported: the instance is infeasible; the proof log \
                 certifies lower bounds, not infeasibility"
            ),
            ProofLogError::BoundNotCertifiable {
                reported,
                certifiable,
            } => write!(
                f,
                "proof log unsupported: the LP dual certifies only {certifiable}, \
                 but the solver accumulated {reported} (an integer bound banked by \
                 BC-forcing above the LP optimum, left folded); the bound is sound \
                 but not recoverable as a self-contained LP-dual certificate"
            ),
            ProofLogError::Io(e) => write!(f, "proof log I/O error: {e}"),
            ProofLogError::CertificateNotCollected => write!(
                f,
                "proof log unsupported: the most recent solve() ran without \
                 certificate collection; call set_collect_certificate(true) \
                 before solve()"
            ),
        }
    }
}

impl std::error::Error for ProofLogError {}

impl From<ProofUnsupported> for ProofLogError {
    fn from(e: ProofUnsupported) -> Self {
        ProofLogError::Unsupported(e)
    }
}

impl From<io::Error> for ProofLogError {
    fn from(e: io::Error) -> Self {
        ProofLogError::Io(e)
    }
}

/// Lift a stored `ActiveScalar` dual value into exact `Rational` at the public
/// API / FFI boundary (identity for the `Rational` backend; exact dyadic→
/// rational widening for `Dyadic`). The public solver contract is in rationals.
#[inline]
fn to_r(x: ActiveScalar) -> Rational {
    x.to_rational()
        .expect("active scalar value fits in Ratio<i64>")
}

/// Convert an exact `Rational` from the public API into the active backend,
/// panicking if it is not representable there. Callers of the public setters
/// supply values that are representable in the configured backend.
#[inline]
fn from_r(r: Rational) -> ActiveScalar {
    ActiveScalar::from_rational(r).expect("value representable in active scalar backend")
}

/// `Rational` zero, disambiguated from `Scalar::zero` (both traits in scope).
#[inline]
fn rzero() -> Rational {
    <Rational as Zero>::zero()
}

/// Which phase of the solver produced this progress event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IterPhase {
    /// F∅IC preprocessing pass.
    Foic,
    /// EPT step applied inside the VAC inner loop.
    VacStep,
    /// VAC outer theta-level pass completed.
    Vac,
}

/// Progress snapshot reported by [`Solver::solve_verbose`] after each event.
pub struct IterationInfo {
    /// Which phase produced this event.
    pub phase: IterPhase,
    /// Current lower bound δ_∅.
    pub bound: Rational,
    /// Current theta threshold. Zero for [`IterPhase::Foic`] events.
    pub theta: Rational,
    /// Increase in bound since the previous event in this `solve()` call
    /// (or relative to the bound at solve entry for the first event).
    pub bound_delta: Rational,
    /// Total ticks elapsed since the start of this `solve()` call.
    pub ticks: u64,
    /// Ticks charged since the previous event in this `solve()` call
    /// (or since solve entry for the first event).
    pub ticks_delta: u64,
    /// Number of variables fixed by reduced-cost fixing so far in this `solve()` call.
    pub num_fixed_literals: usize,
}

/// Why the solver stopped.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SolveResult {
    /// VAC-consistent: no further improvement found.
    VACConsistent,
    /// The LP is (primal) infeasible.
    Infeasible,
    /// Tick budget was exhausted.
    BudgetExhausted,
}

/// Aggregate counters from the most recent `solve()` call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SolveStats {
    /// Number of improving F∅IC passes.
    pub foic_passes: u64,
    /// Number of completed VAC theta-level iterations.
    pub theta_levels: u64,
    /// Number of conflict analyses attempted inside VAC.
    pub conflict_analyses: u64,
    /// Number of successful EPT steps applied.
    pub ept_steps: u64,
    /// Number of EPT attempts abandoned because of rounding offenders.
    pub blocked_epts: u64,
    /// Number of directions discarded before applying any EPT.
    pub discarded_directions: u64,
    /// Number of rounding-zero variables left set when the solve stopped.
    pub blocked_vars_at_stop: usize,
    /// Number of blocked constraints left set when the solve stopped.
    pub blocked_constraints_at_stop: usize,
    /// Wall-clock time spent in the `solve()` call.
    pub elapsed: Duration,

    // ── Scalar-backend study: dyadic-representability of the actual run ──────
    // Pure instrumentation (the solve runs on exact `Ratio<i64>`); these measure
    // how much a dyadic `{base,exp}` backend would have had to coarsen/block.
    /// Of `ept_steps`, how many used a non-dyadic step size `k`.
    pub nondyadic_steps: u64,
    /// Variables whose final `rc_signed` is not dyadic-representable.
    pub nondyadic_rc: usize,
    /// Total variables scanned (denominator for `nondyadic_rc`).
    pub total_rc: usize,
    /// Constraints whose final `rc_slack` is not dyadic-representable.
    pub nondyadic_slacks: usize,
    /// Total constraints scanned (denominator for `nondyadic_slacks`).
    pub total_slacks: usize,
    /// Whether the final lower bound `δ_∅` is dyadic-representable.
    pub bound_is_dyadic: bool,
}

struct ConstraintData {
    terms: Vec<(VarId, i64)>,
    rhs: i64,
    is_equality: bool,
    decomposition: Option<Decomposition>,
}

#[allow(dead_code)]
struct Decomposition {
    order_vars: Vec<VarId>,
    excess_vars: Vec<VarId>,
    chain_constraints: Vec<ConstraintId>,
}

/// High-level VAC solver.
pub struct Solver {
    /// Objective coefficients for each Boolean variable.
    obj: Vec<i64>,
    /// Constraint data for both exposed and hidden internal constraints.
    constraints: Vec<ConstraintData>,
    /// CSR representation of the constraint matrix, kept up-to-date on every
    /// structural change. The CSC (`VariableIndex`) is derived from this at
    /// solve time when `csc_dirty` is true.
    matrix: ConstraintMatrix,
    /// True when the CSR has changed since the last CSC build.
    csc_dirty: bool,
    /// Current reduced costs. Grown incrementally alongside `obj`/`constraints`.
    rc: ReducedCosts,
    /// Upper bound on the optimum used for reduced-cost fixing (if set).
    upper_bound: Option<Rational>,
    /// Whether to verify the dual solution after every iteration inside `solve()`
    /// (each EPT step and FOIC pass, plus a final check). Requires
    /// [`pure_lp`](Self::pure_lp); the check is an exact LP-dual oracle
    /// (see `vac::verify_dual`).
    verify_dual_each_iteration: bool,
    /// Pure-LP mode: solve the raw LP relaxation. Disables both reduced-cost fixing
    /// and bound-consistency forcing (no crisp closure, CA wall 0), so δ_∅ moves
    /// only by EPT/FOIC dual ascent and is an exact LP-dual bound (`≤ LP_opt`). The
    /// full solver's tighter BC integer bounds (δ_∅ > LP_opt) are given up here;
    /// they are certified by `--prooflog` + VeriPB instead. Enables the exact
    /// per-iteration [`verify_dual`](vac::verify_dual) check.
    pure_lp: bool,
    /// Geometric floor for the permanent constraint fold behind the wall (§2.2).
    /// `usize::MAX` disables folding (identity working matrix). Defaults to
    /// [`vac::DEFAULT_FOLD_MIN`]; exposed for tuning and the fold differential
    /// test via [`set_fold_min`](Self::set_fold_min).
    fold_min: usize,
    /// Whether to collect per-fixing dual certificates during `solve()` for
    /// export. Independent of `verify_dual_each_iteration`: collection is cheap
    /// (a multiplier snapshot per fixing event), the per-iteration verify is not.
    collect_certificate: bool,
    /// Whether the most recent `solve()` call collected certificates (i.e.
    /// `collect_certificate || verify_dual_each_iteration` at that time).
    /// `write_prooflog` requires this — collection off means `certificate` and
    /// `bc_forced_log` below are empty, so rc-fixed literals in `bc_closure`
    /// would be emitted as unverifiable plain `rup` units. Starts `false`, which
    /// also rejects a `write_prooflog` call before any `solve()`.
    last_solve_collected_certificate: bool,
    /// Reduced-cost-fixing certificate groups from the most recent `solve()`,
    /// populated when `collect_certificate` (or verification) is enabled.
    certificate: Vec<RcFixGroup>,
    /// BC-forced closure literals interleaved with `certificate`, each tagged with
    /// the rc-fixed prefix length at which it became forced. The prooflog emitter
    /// consumes this to emit a `rup` unit for every BC-forced literal in group
    /// order without re-running propagation.
    bc_forced_log: Vec<(VarId, bool, usize)>,
    /// Variables fixed by reduced-cost fixing in the most recent `solve()` call.
    fixed_literals: Vec<(VarId, bool)>,
    /// Converged crisp closure (rc-fixed ∪ BC-forced) from the most recent
    /// `solve()`, indexed by internal `VarId`. Captured for the prooflog
    /// emitter, which folds exactly the BC-forced entries into the bound `pol`.
    bc_closure: Vec<Option<bool>>,
    /// Budget per `solve()` call (u64::MAX = unlimited).
    budget: u64,
    /// Ticks elapsed in the most recent `solve()` call.
    last_ticks: u64,
    /// Aggregate stats from the most recent `solve()` call.
    last_stats: SolveStats,
    /// Public constraint -> internal constraint.
    public_to_internal_constraint: Vec<ConstraintId>,
    /// Optional names for public variables (from LP parser).
    var_names: Vec<String>,
    /// True when a structural constraint edit requires warm-start revalidation
    /// before the next `solve()`.
    warm_start_dirty: bool,
    /// Result of the most recent `solve()` call. `write_prooflog` consults it to
    /// emit an infeasibility refutation rather than a lower-bound certificate.
    last_result: SolveResult,
    /// How the most recent `solve()` established infeasibility (if it did).
    /// `write_prooflog` emits a `rup` refutation only for a `BoundConsistency`
    /// conflict — a proof we actually derived; an `ElementaryProjection` conflict
    /// is an LP/Farkas argument RUP cannot replay, so it is declined.
    last_infeasibility_source: Option<InfeasibilitySource>,
}

impl Solver {
    /// Create a new solver with unlimited budget.
    pub fn new() -> Self {
        Self::with_budget(u64::MAX)
    }

    /// Create a solver with a per-`solve()` tick budget.
    pub fn with_budget(budget: u64) -> Self {
        Self {
            obj: Vec::new(),
            constraints: Vec::new(),
            matrix: ConstraintMatrix::empty(),
            csc_dirty: false,
            rc: ReducedCosts::new(&[], 0),
            upper_bound: None,
            verify_dual_each_iteration: false,
            pure_lp: false,
            fold_min: DEFAULT_FOLD_MIN,
            collect_certificate: false,
            last_solve_collected_certificate: false,
            certificate: Vec::new(),
            bc_forced_log: Vec::new(),
            fixed_literals: Vec::new(),
            bc_closure: Vec::new(),
            budget,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: Vec::new(),
            var_names: Vec::new(),
            warm_start_dirty: false,
            last_result: SolveResult::VACConsistent,
            last_infeasibility_source: None,
        }
    }

    /// Build a solver directly from an existing normalized model.
    ///
    /// Unlike incremental construction via [`add_variable`](Self::add_variable),
    /// this path reuses the model rows as-is and does not append domain rows.
    ///
    /// The public constraint mapping follows the imported model row order.
    /// When the model already contains canonical domain constraints (for
    /// example after [`ModelBuilder::build`](crate::model::ModelBuilder::build)
    /// or LP parsing), those synthetic rows remain visible through
    /// [`dual_multiplier`](Self::dual_multiplier), and later
    /// [`add_constraint`](Self::add_constraint) calls return IDs after them.
    pub fn from_model_with_budget(model: Model, budget: u64) -> Self {
        let Model {
            matrix,
            obj,
            num_vars: _,
            num_constraints: _,
            var_names,
            var_index: _,
        } = model;
        let num_constraints = matrix.num_constraints();
        let constraints = (0..num_constraints)
            .map(|i| {
                let c_id = ConstraintId(i as u32);
                ConstraintData {
                    terms: matrix.row(c_id).collect(),
                    rhs: matrix.rhs(c_id),
                    is_equality: matrix.is_equality(c_id),
                    decomposition: None,
                }
            })
            .collect();
        Self {
            obj: obj.clone(),
            constraints,
            matrix,
            csc_dirty: false,
            rc: ReducedCosts::new(&obj, num_constraints),
            upper_bound: None,
            verify_dual_each_iteration: false,
            pure_lp: false,
            fold_min: DEFAULT_FOLD_MIN,
            collect_certificate: false,
            last_solve_collected_certificate: false,
            certificate: Vec::new(),
            bc_forced_log: Vec::new(),
            fixed_literals: Vec::new(),
            bc_closure: Vec::new(),
            budget,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: (0..num_constraints)
                .map(|i| ConstraintId(i as u32))
                .collect(),
            var_names,
            warm_start_dirty: false,
            last_result: SolveResult::VACConsistent,
            last_infeasibility_source: None,
        }
    }

    /// Set variable names for debug output (e.g. from the LP parser).
    /// `names[j]` is the name of `VarId(j as u32)`.
    pub fn set_var_names(&mut self, names: Vec<String>) {
        self.var_names = names;
    }

    /// Add a variable. Returns its `VarId`.
    pub fn add_variable(&mut self, obj_coeff: i64) -> VarId {
        let id = VarId(self.obj.len() as u32);
        self.obj.push(obj_coeff);
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
        self.rc.push_variable(obj_coeff);
        self.warm_start_dirty = true;
        for &(coeff, rhs) in &[(1, 0), (-1, -1)] {
            self.constraints.push(ConstraintData {
                terms: vec![(id, coeff)],
                rhs,
                is_equality: false,
                decomposition: None,
            });
            self.matrix.push_row(&[(id, coeff)], rhs, false);
            self.rc.push_constraint();
        }
        self.csc_dirty = true;
        id
    }

    /// Add a constraint. Returns its `ConstraintId`.
    ///
    /// Constraint IDs are allocated from the solver's current public row set.
    /// Calls to [`solve`](Self::solve) may append missing canonical Boolean
    /// domain rows, so later IDs are not guaranteed to be consecutive with
    /// only the user-authored constraints.
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let id = ConstraintId(self.public_to_internal_constraint.len() as u32);
        let internal_id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintData {
            terms: terms.to_vec(),
            rhs,
            is_equality,
            decomposition: None,
        });
        self.matrix.push_row(terms, rhs, is_equality);
        self.rc.push_constraint();
        self.public_to_internal_constraint.push(internal_id);
        self.csc_dirty = true;
        id
    }

    /// Run VAC from the current state. Resets the tick counter.
    ///
    /// Before solving, the solver adds any missing canonical Boolean domain
    /// rows `x >= 0` and `-x >= -1`. These rows become part of the public
    /// constraint set, so solving can cause later [`add_constraint`](Self::add_constraint)
    /// calls to return IDs after newly inserted synthetic rows.
    pub fn solve(&mut self) -> SolveResult {
        self.solve_impl(&mut |_| {})
    }

    /// Run VAC, calling `on_iter(info)` after each F∅IC pass and VAC theta-level pass.
    pub fn solve_verbose<F: FnMut(IterationInfo)>(&mut self, on_iter: F) -> SolveResult {
        self.solve_impl(on_iter)
    }

    fn solve_impl<F: FnMut(IterationInfo)>(&mut self, mut on_iter: F) -> SolveResult {
        let start = Instant::now();
        let mut ticks = TickCounter::new(self.budget);
        self.ensure_domain_rows_present();
        let effective_obj = self.effective_objective();
        self.revalidate_warm_start_if_needed(&effective_obj);
        let var_index = build_csc(&self.matrix, self.obj.len());
        self.csc_dirty = false;
        // Reported bounds are on the original objective; `δ_∅` bounds the
        // shifted (all-non-negative) objective, so shift every reported value
        // back by `Σ min(obj[j], 0)`. See `lower_bound`.
        let bound_offset = self.objective_sum_negative();
        let mut prev_bound = to_r(self.rc.delta_zero()) + bound_offset;
        let mut prev_ticks = 0u64;
        let mut rc_fixed: Vec<(VarId, bool)> = Vec::new();
        let mut vac_stats = VacStats::default();
        // Collect per-fixing certificates when requested (or implied by the
        // per-iteration dual verification, which re-checks them at termination).
        let collecting = self.verify_dual_each_iteration || self.collect_certificate;
        let mut cert = CertLog::new(collecting);
        let var_names = self.internal_var_names();
        let problem = Problem {
            matrix: &self.matrix,
            var_index: &var_index,
            obj: &effective_obj,
            var_names: &var_names,
        };
        let reason = vac_with_stats(
            &problem,
            &mut self.rc,
            &mut ticks,
            &mut |event| {
                let (phase, bound, theta, total_ticks, num_fixed) = match event {
                    VacEvent::Foic {
                        bound,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::Foic, bound, rzero(), t, num_fixed),
                    VacEvent::Step {
                        bound,
                        theta,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::VacStep, bound, theta, t, num_fixed),
                    VacEvent::Theta {
                        bound,
                        theta,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::Vac, bound, theta, t, num_fixed),
                };
                let bound = bound + bound_offset;
                let bound_delta = checked_add_wide(bound, -prev_bound).unwrap_or_else(|| {
                    panic!(
                        "IterationInfo bound_delta overflow: bound={} prev_bound={}",
                        bound, prev_bound
                    )
                });
                on_iter(IterationInfo {
                    phase,
                    bound,
                    theta,
                    bound_delta,
                    ticks: total_ticks,
                    ticks_delta: total_ticks - prev_ticks,
                    num_fixed_literals: num_fixed,
                });
                prev_bound = bound;
                prev_ticks = total_ticks;
            },
            self.upper_bound,
            &mut rc_fixed,
            self.verify_dual_each_iteration,
            self.pure_lp,
            self.fold_min,
            &mut vac_stats,
            &mut cert,
            Some(&mut self.bc_closure),
        );
        let blocked_vars_at_stop = self.rc.num_rounding_zero_vars();
        let blocked_constraints_at_stop = self.rc.num_blocked_constraints();
        self.rc.reset_rounding_zero_flags();
        self.rc.reset_blocked_constraint_flags();
        self.last_ticks = ticks.elapsed();

        // Scalar-backend study: scan the final dual state for dyadic
        // representability (pure measurement; the solve ran on `Ratio<i64>`).
        let total_rc = var_index.num_vars();
        let total_slacks = self.matrix.num_constraints();
        let nondyadic_rc = (0..total_rc)
            .filter(|&j| !is_dyadic(to_r(self.rc.rc_signed(VarId(j as u32)))))
            .count();
        let nondyadic_slacks = (0..total_slacks)
            .filter(|&i| !is_dyadic(to_r(self.rc.rc_slack(ConstraintId(i as u32)))))
            .count();
        let bound_is_dyadic = is_dyadic(to_r(self.rc.delta_zero()));

        self.last_stats = SolveStats {
            foic_passes: vac_stats.foic_passes,
            theta_levels: vac_stats.theta_levels,
            conflict_analyses: vac_stats.conflict_analyses,
            ept_steps: vac_stats.ept_steps,
            blocked_epts: vac_stats.blocked_epts,
            discarded_directions: vac_stats.discarded_directions,
            blocked_vars_at_stop,
            blocked_constraints_at_stop,
            elapsed: start.elapsed(),
            nondyadic_steps: vac_stats.nondyadic_steps,
            nondyadic_rc,
            total_rc,
            nondyadic_slacks,
            total_slacks,
            bound_is_dyadic,
        };
        self.fixed_literals = rc_fixed;
        let (groups, bc_forced) = cert.into_parts();
        self.certificate = groups;
        self.bc_forced_log = bc_forced;
        self.last_solve_collected_certificate = collecting;
        self.last_infeasibility_source = None;
        let result = match reason {
            StopReason::VACConsistent => SolveResult::VACConsistent,
            StopReason::Infeasible(src) => {
                self.last_infeasibility_source = Some(src);
                SolveResult::Infeasible
            }
            StopReason::BudgetExhausted => SolveResult::BudgetExhausted,
        };
        self.last_result = result;
        result
    }

    // ── Upper bound / RC fixing ────────────────────────────────────────────────

    /// Set an upper bound on the optimum. After each EPT step in `solve()`,
    /// any variable whose reduced cost satisfies `delta_zero + rc[j][v] >= ub`
    /// is permanently fixed to `1-v`. The fixed literals are accessible via
    /// [`fixed_literals`](Self::fixed_literals) after the call returns.
    pub fn set_upper_bound(&mut self, ub: Rational) {
        self.upper_bound = Some(ub);
        self.warm_start_dirty = true;
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
    }

    /// Clear the upper bound set by [`set_upper_bound`](Self::set_upper_bound).
    pub fn clear_upper_bound(&mut self) {
        self.upper_bound = None;
        self.warm_start_dirty = true;
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
    }

    /// Enable or disable per-iteration dual verification inside `solve()` (after
    /// each EPT step and FOIC pass, plus a final check). Requires
    /// [`set_pure_lp(true)`](Self::set_pure_lp): the check is an exact LP-dual
    /// oracle, sound only when reduced-cost fixing and BC-forcing are both off.
    pub fn set_verify_dual_each_iteration(&mut self, enabled: bool) {
        self.verify_dual_each_iteration = enabled;
    }

    /// Enable or disable pure-LP mode: solve the raw LP relaxation with no
    /// reduced-cost fixing and no bound-consistency forcing, so δ_∅ is an exact
    /// LP-dual bound (`≤ LP_opt`). Required for
    /// [`set_verify_dual_each_iteration`](Self::set_verify_dual_each_iteration).
    pub fn set_pure_lp(&mut self, enabled: bool) {
        self.pure_lp = enabled;
    }

    /// Set the geometric floor for the permanent constraint fold behind the wall
    /// (§2.2): the working matrix is refolded once the crisp closure reaches `2×`
    /// the last-folded size but never below `fold_min` members. `usize::MAX`
    /// disables folding entirely (the propagation gather runs on the full,
    /// unfolded matrix) — used by the fold differential test and as a tuning knob.
    /// Defaults to [`DEFAULT_FOLD_MIN`].
    pub fn set_fold_min(&mut self, fold_min: usize) {
        self.fold_min = fold_min;
    }

    /// Enable or disable collection of per-fixing dual certificates during
    /// `solve()`, for export via [`certificate_groups`](Self::certificate_groups).
    /// Collection is cheap (one multiplier snapshot per fixing event) and
    /// independent of [`set_verify_dual_each_iteration`](Self::set_verify_dual_each_iteration),
    /// which collects anyway in order to re-check at termination.
    pub fn set_collect_certificate(&mut self, enabled: bool) {
        self.collect_certificate = enabled;
    }

    /// Variables fixed by reduced-cost fixing in the most recent `solve()` call.
    /// Each entry is `(VarId, value)` where `value` is the forced assignment.
    pub fn fixed_literals(&self) -> &[(VarId, bool)] {
        &self.fixed_literals
    }

    /// The reduced-cost-fixing certificate groups from the most recent `solve()`,
    /// in solve order (empty unless certificate collection or verification was
    /// enabled). Each [`RcFixGroup`] holds the consistent dual multipliers that
    /// justify a batch of rc-fixings — the linear-combination coefficients a
    /// downstream proof (`veripb` `pol` line) consumes. The certificate for the
    /// final folded LP is the live dual: [`dual_multiplier`](Self::dual_multiplier)
    /// per constraint with [`lower_bound`](Self::lower_bound).
    pub fn certificate_groups(&self) -> &[RcFixGroup] {
        &self.certificate
    }

    /// Write an OPB 0/1 ILP (`opb`) and a VeriPB proof (`pbp`) of the lower
    /// bound that certifies every reduced-cost fixing from the most recent
    /// `solve()`.
    ///
    /// Requires [`set_collect_certificate(true)`](Self::set_collect_certificate)
    /// before that `solve()`: without it, `certificate` and `bc_forced_log` are
    /// empty and rc-fixed literals sitting in the converged closure would be
    /// emitted as plain `rup` units that VeriPB cannot actually replay. Returns
    /// [`ProofLogError::CertificateNotCollected`] otherwise (including when
    /// `solve()` was never called). When an upper bound is set it is injected as
    /// an *unchecked* axiom — the proof certifies only the lower bound. Requires
    /// a non-negative objective; inequalities and equalities are both handled
    /// (an equality is split into a `>=` and a `<=` row). Returns
    /// [`ProofLogError::BoundNotCertifiable`] when a rounding-zero overflow left
    /// the accumulated bound unrecoverable from the converged dual.
    pub fn write_prooflog(
        &self,
        opb: &mut dyn Write,
        pbp: &mut dyn Write,
    ) -> Result<ProofSummary, ProofLogError> {
        check_supported(&self.obj, &self.matrix)?;
        if !self.last_solve_collected_certificate {
            return Err(ProofLogError::CertificateNotCollected);
        }

        // Infeasible instances have no lower bound to certify. Emit a refutation
        // only when the solver *itself* derived the infeasibility by bound
        // consistency — a unit-propagation proof VeriPB's RUP faithfully replays
        // (RUP ⊇ our BC). An elementary-projection (LP/Farkas) conflict is not
        // `rup`-replayable, so it is declined rather than delegated to VeriPB.
        if self.last_result == SolveResult::Infeasible {
            if self.last_infeasibility_source != Some(InfeasibilitySource::BoundConsistency) {
                return Err(ProofLogError::Infeasible);
            }
            let effective_obj = self.effective_objective();
            let var_index = build_csc(&self.matrix, self.obj.len());
            let var_names = self.internal_var_names();
            let problem = Problem {
                matrix: &self.matrix,
                var_index: &var_index,
                obj: &self.obj,
                var_names: &var_names,
            };
            return Ok(emit_prooflog(
                &problem,
                &self.obj,
                &effective_obj,
                self.upper_bound,
                &self.rc,
                &self.certificate,
                &self.bc_forced_log,
                ProofGoal::Infeasible,
                opb,
                pbp,
            )?);
        }

        // Precheck + fold decision. The final-bound `pol` reconstructs δ_∅ from
        // the converged dual two ways:
        //   floored: `recon = Σ_i y_i·b_i − Σ_j max(−signed(j), 0)` (every var
        //            floored by its reduced cost),
        //   folded:  `recon = Σ_i y_i·b'_i − Σ_{j free} max(−signed(j), 0)`, where
        //            `b'_i = b_i − Σ_{j BC-forced} a_{ij}·v_j` substitutes the
        //            BC-forced facts via their derived units.
        // The termination sweep (`materialize_forcing_multipliers`) materializes
        // LP-sound forcing multipliers so the *floored* form reconstructs the bound;
        // prefer it when it works (it matches the established behavior and never
        // over-folds the maximal closure). When the sweep reverts — an integer bound
        // `δ_∅ > LP_opt` banked by BC-forcing, which no non-negative LP dual covers —
        // the floored form falls short and the *folded* form recovers it via the
        // derived units. `fold_bc` records which form the emitter must use; neither
        // matching (e.g. a rounding-zero overflow discarded the certifying dual)
        // bails cleanly. The bound is sound regardless.
        let fold_bc;
        {
            use num_bigint::BigInt;
            use num_rational::Ratio as BigRatio;
            let to_big =
                |r: Rational| BigRatio::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()));
            let zero = BigRatio::from(BigInt::from(0));
            // BC-forced = in the converged crisp closure but not rc-fixed.
            let mut rc_fixed_set = vec![false; self.obj.len()];
            for &(j, _) in &self.fixed_literals {
                rc_fixed_set[j.0 as usize] = true;
            }
            // A BC-forced variable is folded: a var forced to 0 leaves `b'_i = b_i`
            // and is just dropped from the floor sum; a var forced to 1 also
            // substitutes `b'_i = b_i − a_{ij}`, i.e. drops `Σ_i y_i·a_{ij}` from
            // the bound. (rc-fixed variables are handled by their groups, not here.)
            let forced_to = |j: usize| -> Option<bool> {
                self.bc_closure
                    .get(j)
                    .copied()
                    .flatten()
                    .filter(|_| !rc_fixed_set[j])
            };
            let mut lhs = vec![zero.clone(); self.obj.len()];
            let mut recon = zero.clone();
            for i in 0..self.matrix.num_constraints() {
                let cid = ConstraintId(i as u32);
                let y = to_big(to_r(self.rc.rc_slack(cid)));
                recon += &y * BigInt::from(self.matrix.rhs(cid));
                for (j, a) in self.matrix.row(cid) {
                    lhs[j.0 as usize] += &y * BigInt::from(a);
                }
            }
            // `recon` is now `Σ y·b`. The floored and folded forms differ in whether
            // folded vars keep their floor charge, and (for vars forced to 1) in the
            // `b'` substitution `Σ y·b' = Σ y·b − Σ_{forced-to-1} Σ_i y_i·a_{ij}`.
            let mut recon_floor = recon.clone();
            let mut recon_fold = recon;
            for (j, &obj_j) in self.obj.iter().enumerate() {
                let signed = BigRatio::from(BigInt::from(obj_j)) - &lhs[j];
                if signed < zero {
                    recon_floor += &signed; // every var floored
                    if forced_to(j).is_none() {
                        recon_fold += &signed; // folded vars dropped from the floor sum
                    }
                }
                if forced_to(j) == Some(true) {
                    recon_fold -= &lhs[j]; // b' substitution for a var pinned to 1
                }
            }
            let reported = to_big(self.lower_bound()).ceil().to_integer();
            if recon_floor.ceil().to_integer() == reported {
                fold_bc = false;
            } else if recon_fold.ceil().to_integer() == reported {
                fold_bc = true;
            } else {
                // Integer bound `δ_∅ > LP_opt`: the LP-fold reconstructs `recon_fold`;
                // the residual `δ_∅ − recon_fold` is banked from the integrality of the
                // forced-to-1 literals. Each such literal can shift up to `obj_j` of its
                // objective weight onto its derived unit `x_j ≥ 1` — regardless of the
                // sign of `T_r` / `lhs[j]` (an off-branch var, `lhs[j] > 0`, banked by
                // the LP dual through its column, still absorbs up to `obj_j` more; see
                // `emit_prooflog`/`prooflog_fold_to_one`). Certifiable iff the residual
                // is non-negative and covered by that capacity; the emitter distributes
                // it identically.
                let dz = to_big(self.lower_bound());
                let shortfall = &dz - &recon_fold;
                let mut capacity = zero.clone();
                for (j, &obj_j) in self.obj.iter().enumerate() {
                    if forced_to(j) == Some(true) {
                        capacity += BigRatio::from(BigInt::from(obj_j));
                    }
                }
                if shortfall >= zero && shortfall <= capacity {
                    fold_bc = true;
                } else {
                    return Err(ProofLogError::BoundNotCertifiable {
                        reported,
                        certifiable: recon_floor.ceil().to_integer(),
                    });
                }
            }
        }

        let effective_obj = self.effective_objective();
        let var_index = build_csc(&self.matrix, self.obj.len());
        let var_names = self.internal_var_names();
        let problem = Problem {
            matrix: &self.matrix,
            var_index: &var_index,
            obj: &self.obj,
            var_names: &var_names,
        };
        let summary = emit_prooflog(
            &problem,
            &self.obj,
            &effective_obj,
            self.upper_bound,
            &self.rc,
            &self.certificate,
            &self.bc_forced_log,
            ProofGoal::Bound {
                final_bound: self.lower_bound(),
                // Fold the converged BC-forced closure into the final pol only when
                // the floored reconstruction falls short (an integer bound);
                // otherwise pass an empty closure so the emitter floors every
                // variable (the established path that never over-folds the maximal
                // closure).
                bc_closure: if fold_bc { &self.bc_closure } else { &[] },
            },
            opb,
            pbp,
        )?;
        Ok(summary)
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Reduced cost for `(var, value)`.
    pub fn reduced_cost(&self, var: VarId, value: bool) -> Rational {
        if value {
            to_r(self.rc.rc1(var))
        } else {
            to_r(self.rc.rc0(var))
        }
    }

    /// Dual multiplier (`rc_slack[i]`) for constraint `i`.
    pub fn dual_multiplier(&self, constraint: ConstraintId) -> Rational {
        to_r(
            self.rc
                .rc_slack(self.public_to_internal_constraint[constraint.0 as usize]),
        )
    }

    /// Current lower bound on the original objective.
    ///
    /// Internally the solver minimises a *shifted* objective in which each
    /// negative coefficient `obj[j] = −a` is encoded as a non-negative unary
    /// cost `a` on the complement literal `x̄_j` (`−a·x_j = −a + a·x̄_j`). That
    /// shift adds `Σ_{obj[j]<0} |obj[j]|` to every objective value, so `δ_∅`
    /// bounds the *shifted* objective from below. We subtract the shift back
    /// out here (`objective_sum_negative()` is `Σ min(obj[j], 0) ≤ 0`) to
    /// report a valid lower bound on the original objective, which may be
    /// negative.
    pub fn lower_bound(&self) -> Rational {
        to_r(self.rc.delta_zero()) + self.objective_sum_negative()
    }

    /// Ticks elapsed in the last `solve()` call.
    pub fn ticks_elapsed(&self) -> u64 {
        self.last_ticks
    }

    /// Aggregate counters from the last `solve()` call.
    pub fn stats(&self) -> SolveStats {
        self.last_stats
    }

    /// Directly set the signed rc for a variable. For test setup only.
    pub fn set_signed_rc(&mut self, var: VarId, value: Rational) {
        self.rc.set_signed(var, from_r(value));
    }

    // ── Incrementality ────────────────────────────────────────────────────────

    /// Decompose the continuous slack of inequality `c_id` into a unary
    /// encoding with `n` order variables and `n-1` chain equality constraints.
    ///
    /// Requires `n ≥ max_slack = Σ_{a_j>0} a_j - b_i`.
    /// Returns `(order_vars, excess_vars)` on success.
    pub fn decompose_slack(
        &mut self,
        c_id: ConstraintId,
        n: u32,
    ) -> Result<(Vec<VarId>, Vec<VarId>), String> {
        {
            let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
            let cd = &self.constraints[internal_c.0 as usize];
            if cd.is_equality {
                return Err("cannot decompose equality constraint".to_string());
            }
            if cd.decomposition.is_some() {
                return Err("already decomposed".to_string());
            }
            let max_slack =
                (cd.terms.iter().map(|&(_, c)| c.max(0)).sum::<i64>() - cd.rhs).max(0) as u32;
            if n < max_slack {
                return Err(format!("n={} < max_slack={}", n, max_slack));
            }
        }

        let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
        let old_rc_slack = self.rc.rc_slack(internal_c);

        // Allocate order + excess variables.
        let mut order_vars = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let v = self.add_variable(0);
            order_vars.push(v);
        }
        let mut excess_vars = Vec::with_capacity((n as usize).saturating_sub(1));
        for _ in 0..n.saturating_sub(1) {
            let v = self.add_variable(0);
            excess_vars.push(v);
        }

        // Modify original constraint: becomes equality, order vars replace slack.
        {
            let cd = &mut self.constraints[internal_c.0 as usize];
            cd.is_equality = true;
            for &ov in &order_vars {
                cd.terms.push((ov, -1));
            }
        }

        // Add chain constraints o_k - e_k = o_{k+1}.
        let mut chain_constraints = Vec::new();
        let chain_terms: Vec<_> = (0..(n as usize).saturating_sub(1))
            .map(|k| {
                vec![
                    (order_vars[k], 1i64),
                    (excess_vars[k], -1i64),
                    (order_vars[k + 1], -1i64),
                ]
            })
            .collect();
        for terms in &chain_terms {
            let chain_id = ConstraintId(self.constraints.len() as u32);
            chain_constraints.push(chain_id);
            self.constraints.push(ConstraintData {
                terms: terms.clone(),
                rhs: 0,
                is_equality: true,
                decomposition: None,
            });
            self.rc.push_constraint();
        }

        // Record decomposition.
        self.constraints[internal_c.0 as usize].decomposition = Some(Decomposition {
            order_vars: order_vars.clone(),
            excess_vars: excess_vars.clone(),
            chain_constraints,
        });

        // Rebuild CSR (constraint data changed); set inherited dual on order vars.
        self.rebuild_matrix();
        for &ov in &order_vars {
            self.rc.set_signed(ov, -old_rc_slack);
        }
        self.rc.set_rc_slack(internal_c, ActiveScalar::from(0));

        Ok((order_vars, excess_vars))
    }

    /// Replace coefficients/RHS/type of constraint `c_id`.
    /// Reverts any decomposition. Best-effort warm start (keeps existing dual).
    pub fn modify_constraint(
        &mut self,
        c_id: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) {
        let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
        // If decomposed, revert: the order/excess vars are removed.
        // Full reset is conservative but safe.
        if self.constraints[internal_c.0 as usize]
            .decomposition
            .is_some()
        {
            // Remove vars added by decomposition (all vars after original count).
            // For simplicity, do a full reset of rc state.
            self.constraints[internal_c.0 as usize].decomposition = None;
            // Remove chain constraints (they were appended at the end).
            // Truncate back to the state before decomposition is complex;
            // for now we do a state reset. Structural cleanup of chain
            // constraints is left for future work.
            let effective_obj = self.effective_objective();
            self.rc = ReducedCosts::new_with_ceiling(
                &effective_obj,
                self.constraints.len(),
                self.objective_ceiling().map(from_r),
            );
        }

        let cd = &mut self.constraints[internal_c.0 as usize];
        cd.terms = terms.to_vec();
        cd.rhs = rhs;
        cd.is_equality = is_equality;

        self.rebuild_matrix();
        self.warm_start_dirty = true;
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Rebuild the CSR from `self.constraints` (used after modify/decompose).
    fn rebuild_matrix(&mut self) {
        self.matrix = ConstraintMatrix::empty();
        for cd in &self.constraints {
            self.matrix.push_row(&cd.terms, cd.rhs, cd.is_equality);
        }
        self.csc_dirty = true;
    }

    fn append_public_constraint(
        &mut self,
        terms: Vec<(VarId, i64)>,
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let internal_id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintData {
            terms: terms.clone(),
            rhs,
            is_equality,
            decomposition: None,
        });
        self.matrix.push_row(&terms, rhs, is_equality);
        self.rc.push_constraint();
        self.public_to_internal_constraint.push(internal_id);
        self.csc_dirty = true;
        self.warm_start_dirty = true;
        internal_id
    }

    fn ensure_domain_rows_present(&mut self) {
        let nv = self.obj.len();
        let mut has_lower = vec![false; nv];
        let mut has_upper = vec![false; nv];
        for cd in &self.constraints {
            if cd.is_equality {
                continue;
            }
            let mut nonzero = cd.terms.iter().filter(|(_, c)| *c != 0);
            let Some(&(var, coeff)) = nonzero.next() else {
                continue;
            };
            if nonzero.next().is_some() {
                continue;
            }
            match (coeff, cd.rhs) {
                (1, 0) => has_lower[var.0 as usize] = true,
                (-1, -1) => has_upper[var.0 as usize] = true,
                _ => {}
            }
        }
        for idx in 0..nv {
            let var = VarId(idx as u32);
            if !has_lower[idx] {
                self.append_public_constraint(vec![(var, 1)], 0, false);
            }
            if !has_upper[idx] {
                self.append_public_constraint(vec![(var, -1)], -1, false);
            }
        }
    }

    fn revalidate_warm_start_if_needed(&mut self, effective_obj: &[i64]) {
        if !self.warm_start_dirty {
            return;
        }

        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));

        let Some((signed, delta_zero)) = self.try_rebuild_warm_start_state(effective_obj) else {
            self.rc = ReducedCosts::new_with_ceiling(
                effective_obj,
                self.constraints.len(),
                self.objective_ceiling().map(from_r),
            );
            self.warm_start_dirty = false;
            return;
        };

        for (j_idx, slot) in signed.iter().enumerate() {
            self.rc.set_signed(VarId(j_idx as u32), from_r(*slot));
        }
        self.rc.set_delta_zero(from_r(delta_zero));
        self.rc.reset_rounding_zero_flags();
        self.rc.reset_blocked_constraint_flags();
        self.warm_start_dirty = false;
    }

    fn try_rebuild_warm_start_state(
        &self,
        effective_obj: &[i64],
    ) -> Option<(Vec<Rational>, Rational)> {
        let zero = rzero();

        // Sign-feasibility is necessary but not sufficient.
        for i_raw in 0..self.matrix.num_constraints() {
            let i = ConstraintId(i_raw as u32);
            if !self.matrix.is_equality(i) && to_r(self.rc.rc_slack(i)) < rzero() {
                return None;
            }
        }

        let mut signed = vec![zero; effective_obj.len()];
        let mut delta_zero = zero;

        for i_raw in 0..self.matrix.num_constraints() {
            let i = ConstraintId(i_raw as u32);
            let y = to_r(self.rc.rc_slack(i));
            let rhs_term = checked_mul_wide(y, Rational::from(self.matrix.rhs(i)))?;
            delta_zero = checked_add_wide(delta_zero, rhs_term)?;
            for (j, a) in self.matrix.row(i) {
                let contrib = checked_mul_wide(y, Rational::from(a))?;
                signed[j.0 as usize] = checked_add_wide(signed[j.0 as usize], contrib)?;
            }
        }

        for (j_idx, slot) in signed.iter_mut().enumerate() {
            let neg_obj =
                checked_mul_wide(Rational::from(effective_obj[j_idx]), Rational::from(-1))?;
            *slot = checked_add_wide(*slot, neg_obj)?;
        }

        // Keep a warm start only if every current multiplier is still within
        // the row price that F∅IC would accept. F∅IC can raise multipliers,
        // never lower them.
        let mut ticks = TickCounter::unlimited();
        for i_raw in 0..self.matrix.num_constraints() {
            let i = ConstraintId(i_raw as u32);
            let mut vars = Vec::new();
            for (j, a_j) in self.matrix.row(i) {
                let c_j = checked_mul_wide(signed[j.0 as usize], Rational::from(-1))?;
                vars.push(KnapsackVar {
                    id: j,
                    a_j,
                    c_j: from_r(c_j),
                });
            }
            let kr = solve_knapsack(
                &vars,
                if self.matrix.is_equality(i) {
                    None
                } else {
                    Some(self.rc.rc_slack(i))
                },
                ActiveScalar::from(self.matrix.rhs(i)),
                &mut ticks,
            );
            if self.rc.rc_slack(i) > kr.y_c {
                return None;
            }
        }

        for s in &signed {
            if *s > zero {
                let neg_rc0 = checked_mul_wide(*s, Rational::from(-1))?;
                delta_zero = checked_add_wide(delta_zero, neg_rc0)?;
            }
        }

        Some((signed, delta_zero))
    }

    fn objective_sum_negative(&self) -> Rational {
        self.obj
            .iter()
            .filter(|&&c| c < 0)
            .map(|&c| Rational::from(c))
            .fold(rzero(), |acc, c| acc + c)
    }

    fn objective_ceiling(&self) -> Option<Rational> {
        let ub = self.upper_bound?;
        Some(ub - self.objective_sum_negative())
    }

    fn effective_objective(&self) -> Vec<i64> {
        let Some(ceiling) = self.objective_ceiling() else {
            return self.obj.clone();
        };
        let cap = floor_toward_zero(ceiling.max(rzero()));
        self.obj.iter().map(|&c| c.clamp(-cap, cap)).collect()
    }

    fn internal_var_names(&self) -> Vec<String> {
        let mut names = vec![String::new(); self.obj.len()];
        for (idx, slot) in names.iter_mut().enumerate() {
            *slot = self
                .var_names
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("x{}", idx));
        }
        names
    }

    fn _reset_state(&mut self) {
        let effective_obj = self.effective_objective();
        self.rc = ReducedCosts::new_with_ceiling(
            &effective_obj,
            self.constraints.len(),
            self.objective_ceiling().map(from_r),
        );
    }
}

impl Default for Solver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(test, not(feature = "dyadic")))]
mod tests {
    use super::*;
    use crate::model::ModelBuilder;
    use crate::rational::r;

    #[test]
    fn decompose_slack_chain_rows_use_internal_ids() {
        let mut s = Solver::new();
        let x0 = s.add_variable(1);
        let x1 = s.add_variable(1);
        let c0 = s.add_constraint(&[(x0, 1), (x1, 1)], 1, false);

        let (order_vars, excess_vars) = s.decompose_slack(c0, 2).unwrap();
        let internal_c = s.public_to_internal_constraint[c0.0 as usize];
        let decomp = s.constraints[internal_c.0 as usize]
            .decomposition
            .as_ref()
            .unwrap();
        let chain = decomp.chain_constraints[0];
        let terms = &s.constraints[chain.0 as usize].terms;

        assert_eq!(
            terms,
            &vec![
                (order_vars[0], 1),
                (excess_vars[0], -1),
                (order_vars[1], -1),
            ]
        );
    }

    #[test]
    fn reduced_cost_reports_signed_costs_directly() {
        let mut s = Solver::new();
        let x = s.add_variable(0);
        s.rc.set_signed(x, r(3));
        assert_eq!(s.reduced_cost(x, false), r(3));
        assert_eq!(s.reduced_cost(x, true), r(0));
    }

    #[test]
    fn from_model_reuses_existing_rows_without_duplication() {
        let mut b = ModelBuilder::new();
        let x = b.add_variable(1);
        b.add_constraint(&[(x, 1)], 1, false);
        let model = b.build();
        let expected = model.num_constraints;

        let s = Solver::from_model_with_budget(model, u64::MAX);

        assert_eq!(s.constraints.len(), expected);
        assert_eq!(s.matrix.num_constraints(), expected);
        assert_eq!(s.public_to_internal_constraint.len(), expected);
    }

    #[test]
    fn solve_adds_missing_domain_rows_for_imported_models() {
        use crate::sparse;

        let constraints = vec![crate::sparse::ConstraintEntry {
            vars: vec![(VarId(0), 1)],
            rhs: 1,
            is_equality: false,
        }];
        let (matrix, var_index) = sparse::build(&constraints, 1);
        let model = Model {
            matrix,
            var_index,
            obj: vec![1],
            num_vars: 1,
            num_constraints: 1,
            var_names: Vec::new(),
        };

        let mut s = Solver::from_model_with_budget(model, u64::MAX);
        let result = s.solve();

        assert_eq!(result, SolveResult::VACConsistent);
        assert_eq!(s.matrix.num_constraints(), 3);
        assert_eq!(s.public_to_internal_constraint.len(), 3);
    }
}
