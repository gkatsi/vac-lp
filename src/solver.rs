//! Public `Solver` API (§12).
//!
//! Owns all solver state: model data, reduced costs, and tick counter.
//! Supports incremental use: `add_constraint`, `decompose_slack`,
//! `modify_constraint`, and repeated `solve()` calls.

use std::cell::OnceCell;
use std::io::Write;
use std::time::Duration;
use std::time::Instant;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{Signed, ToPrimitive, Zero};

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
    CertLog, DEFAULT_FOLD_MIN, InfeasibilitySource, ProofEmitError, ProofGoal, ProofSummary,
    RcFixGroup, StopReason, VacEvent, VacStats, emit_prooflog, vac_with_stats,
};

/// Why [`Solver::write_prooflog`] could not produce a proof log.
#[derive(Debug)]
pub enum ProofLogError {
    /// The instance is outside the proof-log v1 scope.
    Unsupported(ProofUnsupported),
    /// The instance is infeasible. The proof log certifies accumulated *lower
    /// bounds*, not infeasibility; there is no bound to reconstruct (any `δ_∅` is
    /// a stale partial). We emit nothing rather than claim a refutation the solver
    /// did not actually derive.
    Infeasible,
    /// The proof emitter failed: an I/O error writing the `.opb`/`.pbp`, an
    /// unsupported non-integer upper bound, or a missing provenance invariant (an
    /// emitter/solver bug, not a user-input error — see [`ProofEmitError`]).
    Emit(ProofEmitError),
    /// The most recent `solve()` ran without certificate collection, so the
    /// per-fixing dual certificates and BC-forced log needed to certify the
    /// bound are unavailable (or `solve()` was never called). Call
    /// [`set_collect_certificate(true)`](Solver::set_collect_certificate)
    /// before `solve()`.
    CertificateNotCollected,
    /// The model lacks explicit canonical bounds for one or more variables.
    InvalidModel,
}

impl std::fmt::Display for ProofLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofLogError::Unsupported(e) => write!(f, "{e}"),
            ProofLogError::Infeasible => write!(
                f,
                "proof log unsupported: the instance is infeasible; the proof log \
                 certifies lower bounds, not infeasibility"
            ),
            ProofLogError::Emit(e) => write!(f, "{e}"),
            ProofLogError::CertificateNotCollected => write!(
                f,
                "proof log unsupported: the most recent solve() ran without \
                 certificate collection; call set_collect_certificate(true) \
                 before solve()"
            ),
            ProofLogError::InvalidModel => write!(
                f,
                "proof log unsupported: the model lacks explicit canonical variable bounds"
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

impl From<ProofEmitError> for ProofLogError {
    fn from(e: ProofEmitError) -> Self {
        ProofLogError::Emit(e)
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
    /// One or more variables lack an explicit canonical `0 <= x <= 1` bound row.
    InvalidModel,
}

fn canonical_domain_row(
    terms: &[(VarId, i64)],
    rhs: i64,
    is_equality: bool,
) -> Option<(VarId, usize)> {
    if is_equality {
        return None;
    }
    let mut nonzero = terms.iter().copied().filter(|(_, coeff)| *coeff != 0);
    let (var, coeff) = nonzero.next()?;
    if nonzero.next().is_some() {
        return None;
    }
    match (coeff, rhs) {
        (1, 0) => Some((var, 0)),
        (-1, -1) => Some((var, 1)),
        _ => None,
    }
}

fn collect_domain_rows(
    matrix: &ConstraintMatrix,
    num_vars: usize,
) -> Vec<[Option<ConstraintId>; 2]> {
    let mut rows = vec![[None; 2]; num_vars];
    for index in 0..matrix.num_constraints() {
        let constraint = ConstraintId(index as u32);
        let terms: Vec<_> = matrix.row(constraint).collect();
        if let Some((var, side)) = canonical_domain_row(
            &terms,
            matrix.rhs(constraint),
            matrix.is_equality(constraint),
        ) {
            rows[var.0 as usize][side] = Some(constraint);
        }
    }
    rows
}

fn reverse_domain_rows(
    rows: &[[Option<ConstraintId>; 2]],
    num_constraints: usize,
) -> Vec<Option<(VarId, u8)>> {
    let mut reverse = vec![None; num_constraints];
    for (var_index, bounds) in rows.iter().enumerate() {
        for (side, row) in bounds.iter().enumerate() {
            if let Some(row) = row {
                reverse[row.0 as usize] = Some((VarId(var_index as u32), side as u8));
            }
        }
    }
    reverse
}

fn to_big_rational(value: Rational) -> BigRational {
    BigRational::new(BigInt::from(*value.numer()), BigInt::from(*value.denom()))
}

fn narrow_big_rational(value: BigRational) -> Option<Rational> {
    Some(Rational::new(
        value.numer().to_i64()?,
        value.denom().to_i64()?,
    ))
}

fn compute_box_adjustments(
    matrix: &ConstraintMatrix,
    objective: &[i64],
    row_multipliers: &[Rational],
    closure: &[Option<bool>],
    unit_multipliers: &[Option<Rational>],
) -> Vec<Option<Rational>> {
    let mut priced = vec![BigRational::zero(); objective.len()];
    for (row, &multiplier) in row_multipliers.iter().enumerate() {
        let multiplier = to_big_rational(multiplier);
        for (column, coefficient) in matrix.row(ConstraintId(row as u32)) {
            priced[column.0 as usize] += &multiplier * BigInt::from(coefficient);
        }
    }
    for (var_index, value) in closure.iter().copied().enumerate() {
        let Some(value) = value else { continue };
        let Some(unit) = unit_multipliers[var_index] else {
            continue;
        };
        let unit = to_big_rational(unit);
        if value {
            priced[var_index] += unit;
        } else {
            priced[var_index] -= unit;
        }
    }
    priced
        .into_iter()
        .zip(objective)
        .map(|(price, &coefficient)| {
            narrow_big_rational(BigRational::from_integer(BigInt::from(coefficient)) - price)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixingKind {
    BoundConsistency,
    ReducedCost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixingEvent {
    pub var: VarId,
    pub value: bool,
    pub kind: FixingKind,
    pub group: Option<u32>,
    pub unit_row: ConstraintId,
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
    /// Propagated literals eliminated during conflict analysis.
    pub conflict_resolutions: u64,
    /// Later assignments encountered while making elimination rows chronological.
    pub conflict_cutoff_literals: u64,
    /// Later assignments eliminated by exact algebraic cancellation.
    pub conflict_cutoff_cancellations: u64,
    /// Domain-bound rows added to eliminate those later assignments.
    pub conflict_cutoff_bound_rows: u64,
    /// Conflict analyses that returned a valid direction.
    pub conflict_selected_directions: u64,
    /// Total nonzero variable coefficients in selected conflict directions.
    pub conflict_direction_vars: u64,
    /// Total nonzero constraint-row coefficients in selected conflict directions.
    pub conflict_direction_rows: u64,
    pub replay_attempts: u64,
    pub replay_calls: u64,
    pub replay_productive_calls: u64,
    pub replay_unproductive_calls: u64,
    pub replay_longest_unproductive_streak: u64,
    pub replay_reproduced_batches: u64,
    pub replay_reproduced_literals: u64,
    pub replay_extra_literals: u64,
    pub replay_failures: u64,
    pub replay_conflicts: u64,
    pub ordinary_propagator_calls: u64,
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
struct EmbeddedGroup {
    closure: Vec<Option<bool>>,
    unit_multipliers: Vec<Option<Rational>>,
    box_adjustments: OnceCell<Vec<Option<Rational>>>,
}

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
    /// (each EPT step and FOIC pass, plus a final check) over original and
    /// derived fixing rows.
    verify_dual_each_iteration: bool,
    /// Pure-LP mode: solve the raw LP relaxation. Disables both reduced-cost fixing
    /// and bound-consistency forcing (no crisp closure, CA wall 0), so δ_∅ moves
    /// only by EPT/FOIC dual ascent and is an exact LP-dual bound (`≤ LP_opt`). The
    /// full solver's tighter BC integer bounds (δ_∅ > LP_opt) are given up here.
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
    embedded_groups: Vec<EmbeddedGroup>,
    /// Budget per `solve()` call (u64::MAX = unlimited).
    budget: u64,
    /// Ticks elapsed in the most recent `solve()` call.
    last_ticks: u64,
    /// Aggregate stats from the most recent `solve()` call.
    last_stats: SolveStats,
    /// Public constraint -> internal constraint.
    public_to_internal_constraint: Vec<Option<ConstraintId>>,
    /// Public IDs of ordinary model rows, in insertion order. Derived unit
    /// rows share the public ID namespace but are exported separately.
    public_model_constraints: Vec<ConstraintId>,
    /// Certificate-only unit row represented by each public constraint ID.
    public_unit_constraint: Vec<Option<(VarId, bool)>>,
    /// Stable unit-row ID for each variable once it becomes fixed.
    unit_row_for_var: Vec<[Option<ConstraintId>; 2]>,
    /// Internal canonical box-bound rows for each variable: lower, then upper.
    domain_row_for_var: Vec<[Option<ConstraintId>; 2]>,
    /// Reverse lookup for canonical box-bound rows. Non-selected and non-bound
    /// internal rows contain `None`.
    domain_side_for_internal: Vec<Option<(VarId, u8)>>,
    /// Residual column price assigned to each variable's selected box row in
    /// the final exported dual. Positive values price the lower row; negative
    /// values price the upper row.
    final_box_adjustment: Vec<Rational>,
    /// New fixing events produced by the most recent solve, in derivation order.
    /// Events returned by an earlier solve are not repeated.
    fixing_events: Vec<FixingEvent>,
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
            embedded_groups: Vec::new(),
            budget,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: Vec::new(),
            public_model_constraints: Vec::new(),
            public_unit_constraint: Vec::new(),
            unit_row_for_var: Vec::new(),
            domain_row_for_var: Vec::new(),
            domain_side_for_internal: Vec::new(),
            final_box_adjustment: Vec::new(),
            fixing_events: Vec::new(),
            var_names: Vec::new(),
            warm_start_dirty: false,
            last_result: SolveResult::VACConsistent,
            last_infeasibility_source: None,
        }
    }

    /// Build a solver directly from an existing normalized model.
    ///
    /// This path reuses the model rows as-is and does not append domain rows.
    /// [`solve`](Self::solve) returns [`SolveResult::InvalidModel`] if the model
    /// lacks either canonical box-bound row for any variable.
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
        let domain_row_for_var = collect_domain_rows(&matrix, obj.len());
        let domain_side_for_internal = reverse_domain_rows(&domain_row_for_var, num_constraints);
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
            embedded_groups: Vec::new(),
            budget,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: (0..num_constraints)
                .map(|i| Some(ConstraintId(i as u32)))
                .collect(),
            public_model_constraints: (0..num_constraints)
                .map(|i| ConstraintId(i as u32))
                .collect(),
            public_unit_constraint: vec![None; num_constraints],
            unit_row_for_var: vec![[None; 2]; obj.len()],
            domain_row_for_var,
            domain_side_for_internal,
            final_box_adjustment: obj
                .iter()
                .map(|&coefficient| Rational::from(coefficient))
                .collect(),
            fixing_events: Vec::new(),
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

    /// Add a variable without adding any constraints. The caller must provide
    /// canonical `x >= 0` and `-x >= -1` rows before calling [`solve`](Self::solve).
    /// Returns its `VarId`.
    pub fn add_variable(&mut self, obj_coeff: i64) -> VarId {
        debug_assert!(
            self.fixed_literals.is_empty(),
            "adding variables after reduced-cost fixing is unsupported: the retained fixing certificate may no longer be valid"
        );
        let id = VarId(self.obj.len() as u32);
        self.obj.push(obj_coeff);
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
        self.rc.push_variable(obj_coeff);
        self.unit_row_for_var.push([None; 2]);
        self.domain_row_for_var.push([None; 2]);
        self.final_box_adjustment.push(Rational::from(obj_coeff));
        self.warm_start_dirty = true;
        self.csc_dirty = true;
        id
    }

    fn add_internal_variable(&mut self, obj_coeff: i64) -> VarId {
        let var = self.add_variable(obj_coeff);
        self.add_constraint(&[(var, 1)], 0, false);
        self.add_constraint(&[(var, -1)], -1, false);
        var
    }

    /// Add a constraint. Returns its `ConstraintId`.
    ///
    /// A canonical single-variable row `x >= 0` or `-x >= -1` is registered as
    /// that variable's lower or upper box bound, respectively.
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
        self.public_to_internal_constraint.push(Some(internal_id));
        self.public_model_constraints.push(id);
        self.public_unit_constraint.push(None);
        self.domain_side_for_internal.push(None);
        if let Some((var, side)) = canonical_domain_row(terms, rhs, is_equality) {
            if let Some(previous) = self.domain_row_for_var[var.0 as usize][side] {
                self.domain_side_for_internal[previous.0 as usize] = None;
            }
            self.domain_row_for_var[var.0 as usize][side] = Some(internal_id);
            self.domain_side_for_internal[internal_id.0 as usize] = Some((var, side as u8));
        }
        self.csc_dirty = true;
        id
    }

    /// Run VAC from the current state. Resets the tick counter.
    ///
    /// Returns [`SolveResult::InvalidModel`] without running VAC when any
    /// variable lacks an explicit canonical `x >= 0` or `-x >= -1` row.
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
        if self
            .domain_row_for_var
            .iter()
            .any(|bounds| bounds.iter().any(Option::is_none))
        {
            self.last_ticks = 0;
            self.last_stats = SolveStats {
                elapsed: start.elapsed(),
                ..SolveStats::default()
            };
            self.last_result = SolveResult::InvalidModel;
            self.last_infeasibility_source = None;
            self.fixing_events.clear();
            return SolveResult::InvalidModel;
        }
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
        let mut rc_fixed = self.fixed_literals.clone();
        let existing_rc_fixings = rc_fixed.len();
        let mut vac_stats = VacStats::default();
        // Collect per-fixing certificates when requested (or implied by the
        // per-iteration dual verification, which re-checks them at termination).
        let collecting = self.verify_dual_each_iteration || self.collect_certificate;
        let mut cert = CertLog::with_recorded_prefix(collecting, existing_rc_fixings);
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
            conflict_resolutions: vac_stats.conflict_resolutions,
            conflict_cutoff_literals: vac_stats.conflict_cutoff_literals,
            conflict_cutoff_cancellations: vac_stats.conflict_cutoff_cancellations,
            conflict_cutoff_bound_rows: vac_stats.conflict_cutoff_bound_rows,
            conflict_selected_directions: vac_stats.conflict_selected_directions,
            conflict_direction_vars: vac_stats.conflict_direction_vars,
            conflict_direction_rows: vac_stats.conflict_direction_rows,
            replay_attempts: vac_stats.replay_attempts,
            replay_calls: vac_stats.replay_calls,
            replay_productive_calls: vac_stats.replay_productive_calls,
            replay_unproductive_calls: vac_stats.replay_unproductive_calls,
            replay_longest_unproductive_streak: vac_stats.replay_longest_unproductive_streak,
            replay_reproduced_batches: vac_stats.replay_reproduced_batches,
            replay_reproduced_literals: vac_stats.replay_reproduced_literals,
            replay_extra_literals: vac_stats.replay_extra_literals,
            replay_failures: vac_stats.replay_failures,
            replay_conflicts: vac_stats.replay_conflicts,
            ordinary_propagator_calls: vac_stats.ordinary_propagator_calls,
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
        let mut event_data = Vec::new();
        let mut bc_event_index = 0;
        for (group_index, group) in self.certificate.iter().enumerate() {
            while bc_event_index < self.bc_forced_log.len()
                && self.bc_forced_log[bc_event_index].2 <= group.prefix_len()
            {
                let (var, value, _) = self.bc_forced_log[bc_event_index];
                event_data.push((var, value, FixingKind::BoundConsistency, None));
                bc_event_index += 1;
            }
            for &(var, value) in group.fixings() {
                event_data.push((
                    var,
                    value,
                    FixingKind::ReducedCost,
                    Some(group_index as u32),
                ));
            }
        }
        while bc_event_index < self.bc_forced_log.len() {
            let (var, value, _) = self.bc_forced_log[bc_event_index];
            event_data.push((var, value, FixingKind::BoundConsistency, None));
            bc_event_index += 1;
        }
        self.fixing_events.clear();
        for (var, value, kind, group) in event_data {
            let (unit_row, is_new) = self.ensure_unit_constraint(var, value);
            if is_new {
                self.fixing_events.push(FixingEvent {
                    var,
                    value,
                    kind,
                    group,
                    unit_row,
                });
            }
        }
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
        self.embedded_groups.clear();
        let mut prefix_closure = vec![None; self.obj.len()];
        let mut bc_index = 0;
        for group in &self.certificate {
            while bc_index < self.bc_forced_log.len()
                && self.bc_forced_log[bc_index].2 <= group.prefix_len()
            {
                let (var, value, _) = self.bc_forced_log[bc_index];
                prefix_closure[var.0 as usize] = Some(value);
                bc_index += 1;
            }
            let unit_multipliers = (0..self.obj.len())
                .map(|j| group.unit_multiplier(VarId(j as u32)))
                .collect();
            self.embedded_groups.push(EmbeddedGroup {
                closure: prefix_closure.clone(),
                unit_multipliers,
                box_adjustments: OnceCell::new(),
            });
            for &(var, value) in group.fixings() {
                prefix_closure[var.0 as usize] = Some(value);
            }
        }
        self.refresh_final_box_adjustments(&effective_obj);
        result
    }

    // ── Upper bound / RC fixing ────────────────────────────────────────────────

    /// Set an upper bound on the optimum. After each EPT step in `solve()`,
    /// any variable whose reduced cost satisfies `delta_zero + rc[j][v] >= ub`
    /// is permanently fixed to `1-v`. The fixed literals are accessible via
    /// [`fixed_literals`](Self::fixed_literals) after the call returns.
    pub fn set_upper_bound(&mut self, ub: Rational) {
        self.try_set_upper_bound(ub)
            .expect("upper bound may only be tightened");
    }

    pub fn try_set_upper_bound(&mut self, ub: Rational) -> Result<(), String> {
        if let Some(old) = self.upper_bound
            && ub > old
        {
            return Err(format!(
                "upper bound may only be tightened (current {old}, requested {ub})"
            ));
        }
        self.upper_bound = Some(ub);
        self.warm_start_dirty = true;
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
        Ok(())
    }

    /// Enable or disable per-iteration dual verification inside `solve()` (after
    /// each EPT step and FOIC pass, plus a final check). The check evaluates the
    /// complete certificate, including derived fixing rows.
    pub fn set_verify_dual_each_iteration(&mut self, enabled: bool) {
        self.verify_dual_each_iteration = enabled;
    }

    /// Enable or disable pure-LP mode: solve the raw LP relaxation with no
    /// reduced-cost fixing and no bound-consistency forcing, so δ_∅ is an exact
    /// LP-dual bound (`≤ LP_opt`).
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

    /// Variables fixed by reduced-cost fixing in this optimization session.
    /// The list grows monotonically as the incumbent upper bound is tightened.
    pub fn fixed_literals(&self) -> &[(VarId, bool)] {
        &self.fixed_literals
    }

    /// BC-derived literals from the most recent solve, in proof order.
    /// The prefix is the number of reduced-cost fixings that were active
    /// when bound consistency derived the literal.
    pub fn bc_forced_literals(&self) -> &[(VarId, bool, usize)] {
        &self.bc_forced_log
    }

    /// Complete crisp closure from the most recent solve.
    pub fn crisp_closure(&self) -> &[Option<bool>] {
        &self.bc_closure
    }

    /// Multiplier for the explicit unit row corresponding to `var` in the
    /// unfolded final certificate.
    pub fn fold_unit_multiplier(&self, var: VarId) -> Option<Rational> {
        self.rc.unit_multiplier(var).map(to_r)
    }

    pub fn fixing_events(&self) -> &[FixingEvent] {
        &self.fixing_events
    }

    pub fn certificate_group_multiplier(
        &self,
        group_index: usize,
        constraint: ConstraintId,
    ) -> Option<Rational> {
        let index = constraint.0 as usize;
        let group = self.certificate.get(group_index)?;
        match *self.public_to_internal_constraint.get(index)? {
            Some(internal) => {
                if internal.0 as usize >= group.num_multipliers() {
                    return None;
                }
                let mut multiplier = group.multiplier(internal.0 as usize);
                if let Some((var, side)) = self.domain_side_for_internal[internal.0 as usize] {
                    let adjustments = self.certificate_group_box_adjustments(group_index)?;
                    let adjustment = adjustments[var.0 as usize]?;
                    if (side == 0 && adjustment > rzero()) || (side == 1 && adjustment < rzero()) {
                        multiplier = checked_add_wide(multiplier, adjustment.abs())?;
                    }
                }
                Some(multiplier)
            }
            None => self
                .public_unit_constraint
                .get(index)?
                .map(|(var, value)| group.unit_multiplier_for(var, value))
                .flatten(),
        }
    }

    pub fn certificate_group_crisp_value(&self, group: usize, var: VarId) -> Option<bool> {
        self.embedded_groups
            .get(group)?
            .closure
            .get(var.0 as usize)
            .copied()
            .flatten()
    }

    pub fn certificate_group_unit_multiplier(&self, group: usize, var: VarId) -> Option<Rational> {
        self.embedded_groups
            .get(group)?
            .unit_multipliers
            .get(var.0 as usize)
            .copied()
            .flatten()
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
    /// (an equality is split into a `>=` and a `<=` row). The final bound `pol`
    /// prices the converged dual over the rows reduced by the crisp closure (the
    /// reduced-constraint map), so it reconstructs `δ_∅` directly — including an
    /// integer bound `δ_∅ > LP_opt` banked by bound-consistency forcing.
    pub fn write_prooflog(
        &self,
        opb: &mut dyn Write,
        pbp: &mut dyn Write,
    ) -> Result<ProofSummary, ProofLogError> {
        if self.last_result == SolveResult::InvalidModel {
            return Err(ProofLogError::InvalidModel);
        }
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

        // The emitter owns the whole final-bound reconstruction now: it picks the
        // floored form (never over-folds) or, for an integer bound δ_∅ > LP_opt,
        // the form that folds the converged BC-forced closure, emits it, and lets
        // VeriPB verify. We pass the full converged closure and the reported bound;
        // there is no separate certifiability precheck here.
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
                bc_closure: &self.bc_closure,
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

    /// Dual multiplier for constraint `i`.
    ///
    /// Canonical box-bound rows absorb the corresponding bound reduced cost:
    /// `x >= 0` receives `rc1(x)` and `-x >= -1` receives `rc0(x)`. This lifts
    /// the solver's implicit-bound dual representation to the explicit rows
    /// supplied through the public API.
    pub fn dual_multiplier(&self, constraint: ConstraintId) -> Rational {
        let index = constraint.0 as usize;
        match self.public_to_internal_constraint[index] {
            Some(internal) => {
                let mut multiplier = to_r(self.rc.rc_slack(internal));
                if let Some((var, side)) = self.domain_side_for_internal[internal.0 as usize] {
                    let adjustment = self.final_box_adjustment[var.0 as usize];
                    if (side == 0 && adjustment > rzero()) || (side == 1 && adjustment < rzero()) {
                        multiplier = checked_add_wide(multiplier, adjustment.abs())
                            .expect("exported box-row multiplier fits the Rational interface");
                    }
                }
                multiplier
            }
            None => {
                let (var, value) = self.public_unit_constraint[index]
                    .expect("certificate-only row has unit metadata");
                if self.rc.fixed_value(var) == Some(value) {
                    to_r(
                        self.rc
                            .unit_multiplier(var)
                            .expect("unit row has a live multiplier"),
                    )
                } else {
                    Rational::from(0)
                }
            }
        }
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

    /// Number of variables in the current internal model.
    pub fn num_variables(&self) -> usize {
        self.obj.len()
    }

    /// Number of ordinary model rows available for export.
    ///
    /// Use [`constraint_id`](Self::constraint_id) to map each dense enumeration
    /// index to its stable public constraint ID. Derived unit rows share that
    /// public ID namespace but are exported through the fixing APIs instead.
    pub fn num_constraints(&self) -> usize {
        self.public_model_constraints.len()
    }

    /// Stable public ID of the `index`-th ordinary model row.
    pub fn constraint_id(&self, index: usize) -> ConstraintId {
        self.public_model_constraints[index]
    }

    /// Original objective coefficient for `var`.
    pub fn objective_coefficient(&self, var: VarId) -> i64 {
        self.obj[var.0 as usize]
    }

    /// Right-hand side and equality flag for a public row.
    pub fn constraint_metadata(&self, constraint: ConstraintId) -> (i64, bool) {
        let index = constraint.0 as usize;
        match self.public_to_internal_constraint[index] {
            Some(internal) => {
                let row = &self.constraints[internal.0 as usize];
                (row.rhs, row.is_equality)
            }
            None => {
                let (_, value) = self.public_unit_constraint[index]
                    .expect("certificate-only row has unit metadata");
                (i64::from(value), false)
            }
        }
    }

    /// Number of stored terms in a public row.
    pub fn constraint_num_terms(&self, constraint: ConstraintId) -> usize {
        let index = constraint.0 as usize;
        match self.public_to_internal_constraint[index] {
            Some(internal) => self.constraints[internal.0 as usize].terms.len(),
            None => {
                self.public_unit_constraint[index].expect("certificate-only row has unit metadata");
                1
            }
        }
    }

    /// A stored term in a public row.
    pub fn constraint_term(&self, constraint: ConstraintId, index: usize) -> (VarId, i64) {
        let constraint_index = constraint.0 as usize;
        match self.public_to_internal_constraint[constraint_index] {
            Some(internal) => self.constraints[internal.0 as usize].terms[index],
            None => {
                assert_eq!(index, 0, "unit rows contain exactly one term");
                let (var, value) = self.public_unit_constraint[constraint_index]
                    .expect("certificate-only row has unit metadata");
                (var, if value { 1 } else { -1 })
            }
        }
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
        self.refresh_final_box_adjustment(var);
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
            let internal_c = self.public_to_internal_constraint[c_id.0 as usize]
                .expect("cannot decompose a derived unit row");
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

        let internal_c = self.public_to_internal_constraint[c_id.0 as usize]
            .expect("cannot decompose a derived unit row");
        let old_rc_slack = self.rc.rc_slack(internal_c);

        // Allocate order + excess variables.
        let mut order_vars = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let v = self.add_internal_variable(0);
            order_vars.push(v);
        }
        let mut excess_vars = Vec::with_capacity((n as usize).saturating_sub(1));
        for _ in 0..n.saturating_sub(1) {
            let v = self.add_internal_variable(0);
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
        let effective_obj = self.effective_objective();
        self.refresh_final_box_adjustments(&effective_obj);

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
        self.invalidate_fixing_ledger();
        let internal_c = self.public_to_internal_constraint[c_id.0 as usize]
            .expect("cannot modify a derived unit row");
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
        let effective_obj = self.effective_objective();
        self.refresh_final_box_adjustments(&effective_obj);
        self.warm_start_dirty = true;
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn certificate_group_box_adjustments(&self, group_index: usize) -> Option<&[Option<Rational>]> {
        let group = self.certificate.get(group_index)?;
        let embedded = self.embedded_groups.get(group_index)?;
        Some(
            embedded
                .box_adjustments
                .get_or_init(|| {
                    let row_multipliers = (0..group.num_multipliers())
                        .map(|row| group.multiplier(row))
                        .collect::<Vec<_>>();
                    compute_box_adjustments(
                        &self.matrix,
                        &self.obj,
                        &row_multipliers,
                        &embedded.closure,
                        &embedded.unit_multipliers,
                    )
                })
                .as_slice(),
        )
    }

    fn refresh_final_box_adjustments(&mut self, effective_obj: &[i64]) {
        self.final_box_adjustment.clear();
        self.final_box_adjustment.reserve(self.obj.len());
        for (var_index, (&objective, &effective)) in self.obj.iter().zip(effective_obj).enumerate()
        {
            let objective_residual = Rational::from(objective - effective);
            let adjustment = checked_add_wide(
                objective_residual,
                -to_r(self.rc.rc_signed(VarId(var_index as u32))),
            )
            .expect("exported box-row adjustment fits the Rational interface");
            self.final_box_adjustment.push(adjustment);
        }
    }

    fn refresh_final_box_adjustment(&mut self, var: VarId) {
        let index = var.0 as usize;
        let objective = self.obj[index];
        let effective = self.effective_objective_coefficient(objective);
        self.final_box_adjustment[index] = checked_add_wide(
            Rational::from(objective - effective),
            -to_r(self.rc.rc_signed(var)),
        )
        .expect("exported box-row adjustment fits the Rational interface");
    }

    fn rebuild_domain_row_indexes(&mut self) {
        self.domain_row_for_var = collect_domain_rows(&self.matrix, self.obj.len());
        self.domain_side_for_internal =
            reverse_domain_rows(&self.domain_row_for_var, self.matrix.num_constraints());
    }

    fn invalidate_export_caches(&mut self) {
        for group in &mut self.embedded_groups {
            group.box_adjustments.take();
        }
    }

    /// Rebuild the CSR from `self.constraints` (used after modify/decompose).
    fn rebuild_matrix(&mut self) {
        self.matrix = ConstraintMatrix::empty();
        for cd in &self.constraints {
            self.matrix.push_row(&cd.terms, cd.rhs, cd.is_equality);
        }
        self.rebuild_domain_row_indexes();
        self.invalidate_export_caches();
        self.csc_dirty = true;
    }

    fn ensure_unit_constraint(&mut self, var: VarId, value: bool) -> (ConstraintId, bool) {
        let value_index = value as usize;
        if let Some(id) = self.unit_row_for_var[var.0 as usize][value_index] {
            return (id, false);
        }
        let id = ConstraintId(self.public_to_internal_constraint.len() as u32);
        self.public_to_internal_constraint.push(None);
        self.public_unit_constraint.push(Some((var, value)));
        self.unit_row_for_var[var.0 as usize][value_index] = Some(id);
        (id, true)
    }

    fn invalidate_fixing_ledger(&mut self) {
        self.rc.clear_fixing_rows();
        self.fixed_literals.clear();
        self.bc_closure.clear();
        self.certificate.clear();
        self.bc_forced_log.clear();
        self.embedded_groups.clear();
        self.fixing_events.clear();
        self.unit_row_for_var.fill([None; 2]);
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
        &mut self,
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

        // Certificate-only unit rows participate in the same dual. They stay
        // outside `matrix`, so include their column and RHS contributions
        // explicitly when rebuilding after an incumbent tightening.
        for (j_idx, slot) in signed.iter_mut().enumerate() {
            let j = VarId(j_idx as u32);
            let Some(value) = self.rc.fixed_value(j) else {
                continue;
            };
            let unit = to_r(
                self.rc
                    .unit_multiplier(j)
                    .expect("fixed variable has a unit multiplier"),
            );
            let coeff = Rational::from(if value { 1 } else { -1 });
            *slot = checked_add_wide(*slot, checked_mul_wide(unit, coeff)?)?;
            if value {
                delta_zero = checked_add_wide(delta_zero, unit)?;
            }
        }

        for (j_idx, slot) in signed.iter_mut().enumerate() {
            let neg_obj =
                checked_mul_wide(Rational::from(effective_obj[j_idx]), Rational::from(-1))?;
            *slot = checked_add_wide(*slot, neg_obj)?;
        }

        // Tightening the objective ceiling can expose additional reduced cost
        // on a fixed value. Absorb it immediately on the already-derived unit
        // row so the retained assignment remains node-consistent.
        let mut unit_updates = Vec::new();
        for (j_idx, slot) in signed.iter_mut().enumerate() {
            let j = VarId(j_idx as u32);
            let Some(value) = self.rc.fixed_value(j) else {
                continue;
            };
            let transfer = if value {
                if *slot < zero { -*slot } else { zero }
            } else if *slot > zero {
                *slot
            } else {
                zero
            };
            if transfer == zero {
                continue;
            }
            let old = to_r(self.rc.unit_multiplier(j)?);
            let new = checked_add_wide(old, transfer)?;
            unit_updates.push((j, from_r(new)));
            if value {
                delta_zero = checked_add_wide(delta_zero, transfer)?;
            }
            *slot = zero;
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

        // The reconstruction above evaluates the dual against the signed
        // objective coefficients, so `delta_zero` currently bounds the
        // original (unshifted) effective objective.  Internally δ_∅ bounds the
        // non-negative complement encoding instead: each negative coefficient
        // `-a*x` is represented as `a*(1-x)`, whose objective differs by `a`.
        // Restore that constant here; `lower_bound()` removes the original
        // objective offset when reporting the public bound.
        let effective_negative_sum = effective_obj
            .iter()
            .filter(|&&c| c < 0)
            .try_fold(rzero(), |sum, &c| checked_add_wide(sum, Rational::from(c)))?;
        let complement_offset = checked_mul_wide(effective_negative_sum, Rational::from(-1))?;
        delta_zero = checked_add_wide(delta_zero, complement_offset)?;

        for (j, multiplier) in unit_updates {
            self.rc.set_unit_multiplier(j, multiplier);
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
        self.obj
            .iter()
            .map(|&coefficient| self.effective_objective_coefficient(coefficient))
            .collect()
    }

    fn effective_objective_coefficient(&self, coefficient: i64) -> i64 {
        let Some(ceiling) = self.objective_ceiling() else {
            return coefficient;
        };
        let cap = floor_toward_zero(ceiling.max(rzero()));
        coefficient.clamp(-cap, cap)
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
        let internal_c = s.public_to_internal_constraint[c0.0 as usize].unwrap();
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
    fn solve_rejects_imported_models_with_missing_domain_rows() {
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

        assert_eq!(result, SolveResult::InvalidModel);
        assert_eq!(s.matrix.num_constraints(), 1);
        assert_eq!(s.public_to_internal_constraint.len(), 1);
    }

    #[test]
    fn box_adjustment_accumulation_survives_large_cancelling_products() {
        let mut matrix = ConstraintMatrix::empty();
        matrix.push_row(&[(VarId(0), i64::MAX)], 0, true);
        matrix.push_row(&[(VarId(0), -i64::MAX)], 0, true);

        let adjustments = compute_box_adjustments(&matrix, &[0], &[r(2), r(2)], &[None], &[None]);

        assert_eq!(adjustments, vec![Some(r(0))]);
    }

    #[test]
    fn canonical_domain_rows_have_constant_time_reverse_lookup() {
        let mut solver = Solver::new();
        let variable = solver.add_variable(1);
        let first_lower = solver.add_constraint(&[(variable, 1)], 0, false);
        let upper = solver.add_constraint(&[(variable, -1)], -1, false);
        let selected_lower = solver.add_constraint(&[(variable, 1)], 0, false);

        assert_eq!(
            solver.domain_side_for_internal[first_lower.0 as usize],
            None
        );
        assert_eq!(
            solver.domain_side_for_internal[upper.0 as usize],
            Some((variable, 1))
        );
        assert_eq!(
            solver.domain_side_for_internal[selected_lower.0 as usize],
            Some((variable, 0))
        );
    }
}
