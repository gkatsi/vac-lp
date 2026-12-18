//! Public `Solver` API (§12).
//!
//! Owns all solver state: model data, reduced costs, and tick counter.
//! Supports incremental use: `add_constraint`, `decompose_slack`,
//! `modify_constraint`, and repeated `solve()` calls.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use num_traits::Zero;

use crate::api_trace::{
    ApiTraceWriter, IdRef, TraceFixing, TraceFixingEvent, TraceRecord, TraceSetup, rational,
    terms as trace_terms,
};
use crate::charge_span;
use crate::cuts::{
    ClauseMinimization, CutMode, CutRow, Derivation, LearnedConstraint, LearnedRows, LoggedRow,
    PendingRow, Placement, ProofTracer, RowRef,
};
use crate::dyadic::is_dyadic;
use crate::model::{ConstraintId, Model, Problem, VarId};
use crate::nested::{DetectLimits, NestedRows};
use crate::propagator::Propagators;
use crate::rational::{
    Rational, add_rounding_down, checked_add_wide, checked_mul_wide, floor_toward_zero,
};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::slack_rows::SlackRows;
use crate::sparse::{ConstraintMatrix, build_csc};
use crate::table::{TableExplanation, TableGroups, TableOptions};
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    TABLE_VALIDATE_ALPHA, WARM_START_FALLBACK_ALPHA, WARM_START_ROW_ALPHA, WARM_START_SIGN_ALPHA,
    WARM_START_VAR_ALPHA,
};
use crate::vac::{
    CertLog, DEFAULT_FOLD_MIN, DEFAULT_RESTART, DEFAULT_THETA_DIVISOR, DEFAULT_TOLERANCE,
    InfeasibilitySource, LoopOptions, OracleOptions, ProofEmitError, ProofGoal, ProofStream,
    ProofSummary, PropagationOptions, RcFixGroup, RestartOptions, ScheduleOptions, StopReason,
    VacEvent, VacStats, emit_prooflog, vac_with_stats,
};

/// Why [`Solver::write_prooflog`] could not produce a proof log.
#[derive(Debug)]
pub enum ProofLogError {
    /// The instance is infeasible. The proof log certifies accumulated *lower
    /// bounds*, not infeasibility; there is no bound to reconstruct (any `δ_∅` is
    /// a stale partial). We emit nothing rather than claim a refutation the solver
    /// did not actually derive.
    Infeasible,
    /// The proof emitter failed: an I/O error writing the `.opb`/`.pbp`, an
    /// unsupported non-integer upper bound, or a missing provenance invariant (an
    /// emitter/solver bug, not a user-input error — see [`ProofEmitError`]).
    Emit(ProofEmitError),
    /// A `solve()` since the fixing ledger was last invalidated ran without
    /// certificate collection, so the
    /// per-fixing dual certificates and BC-forced log needed to certify the
    /// bound are unavailable (or `solve()` was never called). Call
    /// [`set_collect_certificate(true)`](Solver::set_collect_certificate)
    /// before `solve()`.
    CertificateNotCollected,
    /// The model lacks explicit canonical bounds for one or more variables.
    InvalidModel,
    /// A row or column was added or edited after the last `solve()`. The proof
    /// would state the bound that solve reached over the rows as they stand
    /// now — two different models — so it is declined. Call `solve()` again
    /// before writing the proof.
    ModelEditedSinceSolve,
    /// [`stream_proof`](Solver::stream_proof) was called after a solve that
    /// fixed variables or learned rows, or twice: the stream would miss what
    /// that solve did.
    StreamAfterSolve,
    /// [`finish_proof`](Solver::finish_proof) was called with no stream open.
    NoStream,
    /// The model or the fixings were edited while the proof was being
    /// streamed. The stream's formula is the model it started with, so it
    /// cannot certify a bound over another.
    ModelEditedWhileStreaming,
}

impl std::fmt::Display for ProofLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofLogError::Infeasible => write!(
                f,
                "proof log unsupported: the instance is infeasible; the proof log \
                 certifies lower bounds, not infeasibility"
            ),
            ProofLogError::Emit(e) => write!(f, "{e}"),
            ProofLogError::CertificateNotCollected => write!(
                f,
                "proof log unsupported: a solve() ran without certificate \
                 collection; call set_collect_certificate(true) before the \
                 first solve() whose fixings the proof must certify"
            ),
            ProofLogError::InvalidModel => write!(
                f,
                "proof log unsupported: the model lacks explicit canonical variable bounds"
            ),
            ProofLogError::ModelEditedSinceSolve => write!(
                f,
                "proof log unsupported: the model was edited after the last \
                 solve(); the bound was reached on a different model. Call \
                 solve() again before writing the proof"
            ),
            ProofLogError::StreamAfterSolve => write!(
                f,
                "proof log unsupported: a proof stream must be opened before the \
                 first solve() that fixes variables or learns rows, and only once"
            ),
            ProofLogError::NoStream => write!(f, "no proof stream is open"),
            ProofLogError::ModelEditedWhileStreaming => write!(
                f,
                "proof log unsupported: the model was edited while the proof was \
                 streamed; the stream certifies the model it started with"
            ),
        }
    }
}

impl std::error::Error for ProofLogError {}

/// A precondition of a model-building call was violated: the client is misusing
/// the API. Returned by the fallible builders ([`Solver::add_variable`],
/// [`Solver::add_constraint`], [`Solver::modify_constraint`],
/// [`Solver::decompose_slack`], [`Solver::try_set_upper_bound`], and
/// [`ModelBuilder::add_constraint`](crate::model::ModelBuilder::add_constraint))
/// so a caller learns it is off-contract rather than silently corrupting the
/// model, tripping a debug-only assert, or panicking deep in the solver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MisuseError {
    /// A constraint's terms name the same variable more than once. Rows are
    /// stored as sparse columns, so a repeat would occupy two independent
    /// entries of one column; callers must combine repeated terms first.
    RepeatedTerm {
        /// The row, when already assigned an ID (`modify_constraint`); `None`
        /// while `add_constraint` is still validating the incoming terms.
        constraint: Option<ConstraintId>,
        var: VarId,
    },
    /// A term references a variable ID that has not been added.
    UnknownVariable { var: VarId },
    /// A term references a column a solve added (a slack literal or a test
    /// column). Such a column is defined by rows of the solver's own and is
    /// not part of the caller's model.
    AddedColumn { var: VarId },
    /// A constraint ID that names no public row.
    UnknownConstraint { constraint: ConstraintId },
    /// A negative-objective variable was added after reduced-cost fixing. The
    /// retained fixing certificate assumes every later column has a
    /// non-negative objective coefficient; a negative one may invalidate it.
    NegativeObjectiveAfterFixing { var: VarId },
    /// `modify_constraint` targeted a row that is not a modifiable public model
    /// row (a derived unit row introduced by the solver).
    NotModifiable { constraint: ConstraintId },
    /// `decompose_slack` targeted a row that cannot be decomposed (a derived
    /// unit row, an ignored box row, an equality, or an already-decomposed row).
    RowNotDecomposable {
        constraint: ConstraintId,
        reason: &'static str,
    },
    /// `decompose_slack` was given too few slack values to cover the row.
    InvalidDecomposition {
        constraint: ConstraintId,
        n: u32,
        min_slack: u32,
    },
    /// An upper bound may only be tightened; the requested value is looser than
    /// the one already installed.
    UpperBoundNotTightened {
        current: Rational,
        requested: Rational,
    },
    /// The incumbent supplied with an upper bound does not satisfy the model.
    /// `row` is the internal row index, which counts the solver's own
    /// decomposition chains alongside the caller's.
    IncumbentInfeasible { row: u32 },
    /// The incumbent supplied with an upper bound is not worth that bound. A
    /// cutoff is justified by a solution of exactly that value; a better
    /// solution justifies a better cutoff.
    IncumbentObjectiveMismatch {
        objective: i64,
        upper_bound: Rational,
    },
    /// [`Solver::declare_table_group`] was given rows that are not the
    /// marginalization rows of one cost function. `constraint` is the offending
    /// public row, when a single row is at fault.
    InvalidTableGroup {
        constraint: Option<ConstraintId>,
        reason: &'static str,
    },
}

impl std::fmt::Display for MisuseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MisuseError::RepeatedTerm { constraint, var } => match constraint {
                Some(c) => write!(
                    f,
                    "API misuse: variable {} appears more than once in constraint {}",
                    var.0, c.0
                ),
                None => write!(
                    f,
                    "API misuse: variable {} appears more than once in a constraint's terms",
                    var.0
                ),
            },
            MisuseError::UnknownVariable { var } => {
                write!(f, "API misuse: unknown variable {}", var.0)
            }
            MisuseError::AddedColumn { var } => write!(
                f,
                "API misuse: variable {} is a column the solver added; a caller's row may not mention it",
                var.0
            ),
            MisuseError::UnknownConstraint { constraint } => {
                write!(f, "API misuse: unknown constraint {}", constraint.0)
            }
            MisuseError::NegativeObjectiveAfterFixing { var } => write!(
                f,
                "API misuse: variable {} added with a negative objective coefficient after \
                 reduced-cost fixing; this may invalidate the retained fixing certificate",
                var.0
            ),
            MisuseError::NotModifiable { constraint } => write!(
                f,
                "API misuse: constraint {} is not a modifiable public row (it is a derived unit row)",
                constraint.0
            ),
            MisuseError::RowNotDecomposable { constraint, reason } => {
                write!(
                    f,
                    "API misuse: cannot decompose constraint {}: {reason}",
                    constraint.0
                )
            }
            MisuseError::InvalidDecomposition {
                constraint,
                n,
                min_slack,
            } => write!(
                f,
                "API misuse: decompose_slack(constraint {}, n={n}) needs n >= {min_slack}",
                constraint.0
            ),
            MisuseError::UpperBoundNotTightened { current, requested } => write!(
                f,
                "API misuse: upper bound may only be tightened (current {current}, requested {requested})"
            ),
            MisuseError::IncumbentInfeasible { row } => write!(
                f,
                "API misuse: the incumbent supplied with the upper bound violates internal row {row}"
            ),
            MisuseError::IncumbentObjectiveMismatch {
                objective,
                upper_bound,
            } => write!(
                f,
                "API misuse: the incumbent supplied with the upper bound is worth {objective}, \
                 not the bound {upper_bound} it is meant to justify"
            ),
            MisuseError::InvalidTableGroup { constraint, reason } => match constraint {
                Some(c) => write!(
                    f,
                    "API misuse: invalid table group at constraint {}: {reason}",
                    c.0
                ),
                None => write!(f, "API misuse: invalid table group: {reason}"),
            },
        }
    }
}

impl std::error::Error for MisuseError {}

/// Rows at or below this length use an allocation-free O(k^2) duplicate scan;
/// longer rows switch to a hash set so a dense parsed constraint (tens of
/// thousands of columns) cannot incur quadratic comparison cost.
const DEDUP_LINEAR_SCAN_LIMIT: usize = 32;

/// Validate the `terms` of a row against a model with `num_vars` variables:
/// reject an out-of-range variable ([`MisuseError::UnknownVariable`]) or a
/// variable that names the row more than once ([`MisuseError::RepeatedTerm`],
/// with `constraint: None` — callers that know the row's ID remap it). Shared
/// by [`Solver`] and [`ModelBuilder`](crate::model::ModelBuilder) so their
/// term contracts cannot drift.
pub(crate) fn validate_row_terms(terms: &[(VarId, i64)], num_vars: u32) -> Result<(), MisuseError> {
    for &(var, _) in terms {
        if var.0 >= num_vars {
            return Err(MisuseError::UnknownVariable { var });
        }
    }
    if terms.len() <= DEDUP_LINEAR_SCAN_LIMIT {
        for (i, &(var, _)) in terms.iter().enumerate() {
            if terms[..i].iter().any(|&(other, _)| other == var) {
                return Err(MisuseError::RepeatedTerm {
                    constraint: None,
                    var,
                });
            }
        }
    } else {
        let mut seen = HashSet::with_capacity(terms.len());
        for &(var, _) in terms {
            if !seen.insert(var) {
                return Err(MisuseError::RepeatedTerm {
                    constraint: None,
                    var,
                });
            }
        }
    }
    Ok(())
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
    /// F∅IC step on one row, within a pass.
    FoicStep,
    /// EPT step applied inside the VAC inner loop.
    VacStep,
    /// VAC outer theta-level pass completed.
    Vac,
    /// The oracle was asked for a direction at a level's fixpoint.
    /// [`IterationInfo::direction`] says whether it returned one.
    Oracle,
    /// The oracle was asked for a direction on a rung of the ladder tried
    /// where the restarts would end the solve.
    OracleStall,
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
    /// For an oracle event, whether the oracle returned a direction; false
    /// for the others.
    pub direction: bool,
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

/// A single-variable inequality `a·x >= rhs` already implied by the implicit
/// Boolean domain `x ∈ [0, 1]` (i.e. `rhs <= min(0, a)`). Such rows carry no
/// information, and materializing them in the matrix lets dual mass park on
/// them opposite the column's unary reduced cost, making `δ_∅` under-report
/// the bound its own ledger supports. They are recognized as box bounds and
/// never enter the matrix; tighter singleton rows remain real constraints.
/// Replace row `c` of `matrix`, keeping `var_degree` (each variable's
/// number of rows) in step.
fn replace_model_row(
    matrix: &mut ConstraintMatrix,
    var_degree: &mut [u32],
    c: ConstraintId,
    terms: &[(VarId, i64)],
    rhs: i64,
    is_equality: bool,
) {
    for (var, _) in matrix.row(c) {
        var_degree[var.0 as usize] -= 1;
    }
    matrix.replace_row(c, terms, rhs, is_equality);
    for &(var, coefficient) in terms {
        if coefficient != 0 {
            var_degree[var.0 as usize] += 1;
        }
    }
}

fn implied_by_unit_box(terms: &[(VarId, i64)], rhs: i64, is_equality: bool) -> bool {
    if is_equality {
        return false;
    }
    let mut nonzero = terms.iter().copied().filter(|(_, coeff)| *coeff != 0);
    let Some((_, coeff)) = nonzero.next() else {
        return false;
    };
    if nonzero.next().is_some() {
        return false;
    }
    rhs <= coeff.min(0)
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
    /// Times the root closure was extended with the reduced-cost fixings F∅IC
    /// made, and F∅IC resumed on the rows over the new closure literals.
    pub root_closure_rounds: u64,
    /// Number of completed VAC theta-level iterations.
    pub theta_levels: u64,
    /// Theta levels that ended the loop by gaining no more than the
    /// convergence tolerance.
    pub tolerance_stops: u64,
    /// Passes run in the varied queue order, and in the default order, under
    /// [`Solver::set_queue_adaptive`].
    pub queue_varied_passes: u64,
    pub queue_default_passes: u64,
    /// Restarts made by [`Solver::set_queue_vary_on_stall`] switching orders.
    pub queue_stall_switches: u64,
    /// See [`crate::vac::VacStats::perturbations`].
    pub perturbations: u64,
    pub perturb_rows: u64,
    pub perturb_new_best: u64,
    pub perturb_restored: bool,
    pub perturb_averages: u64,
    pub level_perturbations: u64,
    /// Times the theta schedule was rerun from its initial level.
    pub restarts: u64,
    /// Restarted runs abandoned for using their tick budget without raising
    /// the bound.
    /// Runs earned by rows found at a run's end (see `VacStats`).
    pub earned_runs: u64,
    pub abandoned_restarts: u64,
    /// Whether the restarts ended at [`RestartOptions::max_ratio`].
    pub restart_capped: bool,
    /// Why the last run of the theta schedule ended.
    pub last_run_end: crate::vac::RunEnd,
    /// Rows derived from nested supports (docs/ALGORITHM.md §7.6).
    pub nested: crate::nested::NestedStats,
    /// Learned rows propagated in slack form.
    pub slack_rows: crate::slack_rows::SlackRowStats,
    /// Watched clauses (`set_watched_clauses`).
    pub clauses: crate::clauses::ClauseStats,
    /// Passes that kept the trail across a step (`set_retract`).
    pub retract: crate::vac::RetractStats,
    /// Directions from the oracle LP ([`Solver::set_oracle`]).
    pub oracle: crate::vac::OracleStats,
    /// Number of conflict analyses attempted inside VAC.
    pub conflict_analyses: u64,
    /// Rows learned by integer conflict analysis (§9.5), over the whole solve.
    pub learned_rows: u64,
    /// Columns the solve added (each a literal defined by learned rows), over
    /// the whole solve.
    pub columns_added: u64,
    /// Rows learned in the last VAC run by kind, indexed by the bits of
    /// `cuts::LearnedKind`.
    pub learned_kinds: [u64; 8],
    /// Learned rows that are clauses, cardinality rows, and general rows,
    /// and their literals.
    pub learned_shapes: [u64; 3],
    pub learned_shape_literals: [u64; 3],
    /// Conflicts on the row learned last, and on an older learned row.
    pub conflicts_on_new_row: u64,
    pub conflicts_on_old_row: u64,
    /// Learned rows used as reasons in LP and in integer conflict analysis.
    pub learned_reasons_lp: u64,
    pub learned_reasons_cuts: u64,
    /// Integer conflict analyses whose resolvent stopped being in conflict.
    pub cut_lost_conflicts: u64,
    /// Entries cutting-planes analysis left unresolved because the reason,
    /// divided, no longer forced its pivot, and those of them whose reason
    /// read a virtual bound no literal replaced (`--slack-literals`).
    pub cut_unresolved: u64,
    pub cut_unresolved_virtual: u64,
    /// The unresolved entries by cause
    /// ([`unresolved_cause`](crate::cuts::unresolved_cause), by bit index; the
    /// last is none of them). An entry can have several.
    pub cut_unresolved_causes: [u64; crate::cuts::unresolved_cause::COUNT],
    /// Times integer analysis stopped after
    /// [`LEARN_STALL_ROWS`](crate::cuts::LEARN_STALL_ROWS) rows learned without
    /// raising the bound.
    pub learning_stalls: u64,
    /// Chains of literals blocked for wanting a literal at depth 2
    /// (`--slack-literals`).
    pub literal_family_blocks: u64,
    /// Reason terms on a slack replaced by a literal (`--slack-literals`).
    pub cut_literal_substitutions: u64,
    /// Reason terms on a slack replaced by its definition (`--slack-literals`).
    pub cut_slack_expansions: u64,
    /// Reason terms on a slack cancelled with the reason of the slack's bound
    /// (`--slack-literals`).
    pub cut_slack_reductions: u64,
    /// Ordering rows between literals of one slack (`--slack-literals`).
    pub ordering_rows: u64,
    /// Explanations read against the resolvent: prepared as a reason, and
    /// added unchanged.
    pub cut_explained_prepared: u64,
    pub cut_explained_unchanged: u64,
    /// Variables off the trail (a table's dead tuples) that integer conflict
    /// analysis resolved through the row of their first value at 0.
    pub cut_implicit_resolved: u64,
    /// Table tuples some learned row contains, and the fixings to 0 and to 1
    /// of such tuples that groups deriving liveness pushed above the root.
    pub table_observed_tuples: u64,
    pub table_observed_fixed: u64,
    pub table_observed_ones: u64,
    /// Literals clause minimization removed from integer conflict analysis's resolvents.
    pub cut_minimized_literals: u64,
    /// Number of successful EPT steps applied.
    pub ept_steps: u64,
    /// Number of EPT attempts abandoned because of rounding offenders.
    pub blocked_epts: u64,
    /// Number of directions discarded before applying any EPT.
    pub discarded_directions: u64,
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
    /// Updates of the bound rounded down because the exact sum did not fit
    /// (`ReducedCosts::bound_plus`); the bound the dual proves is higher.
    pub bound_roundings: u64,
}

#[cfg(feature = "mem-profile")]
impl Solver {
    /// Record the heap sizes of the solver's model-sized fields.
    pub fn memprof_notes(&self) {
        use crate::memprof::{note, vec_bytes};
        note(
            "public box rows",
            vec_bytes(&self.public_box_row) + self.box_rows.heap_bytes(),
        );
        note("variable names", self.var_names.heap_bytes());
        note("original matrix (CSR)", self.matrix.heap_bytes());
        note(
            "public/internal id maps",
            vec_bytes(&self.public_to_internal_constraint.0)
                + vec_bytes(&self.public_model_constraints)
                + self.public_unit_constraint.capacity()
                    * (std::mem::size_of::<(u32, (VarId, bool))>() + 1)
                + vec_bytes(&self.unit_row_for_var),
        );
        note(
            "objective and per-variable",
            vec_bytes(&self.obj)
                + vec_bytes(&self.var_degree)
                + vec_bytes(&self.added_column)
                + vec_bytes(&self.bc_closure),
        );
        note(
            "certificate groups",
            self.certificate
                .iter()
                .map(|g| g.heap_bytes())
                .sum::<usize>(),
        );
    }
}

/// `public_box_row` entry of a public ID with no row in `box_rows`.
const NO_BOX_ROW: u32 = u32::MAX;

/// Absent entry of a [`PublicToInternal`] or of `unit_row_for_var`.
const NO_ROW: u32 = u32::MAX;

/// Public constraint ID -> internal row, if it has one: an
/// `Option<ConstraintId>` per public ID, stored in 4 bytes.
#[derive(Default)]
struct PublicToInternal(Vec<u32>);

impl PublicToInternal {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn push(&mut self, c: Option<ConstraintId>) {
        self.0.push(c.map_or(NO_ROW, |c| c.0));
    }
    fn set(&mut self, public: usize, c: ConstraintId) {
        self.0[public] = c.0;
    }
    /// The internal row of `public`, which must be a public ID.
    fn at(&self, public: usize) -> Option<ConstraintId> {
        let c = self.0[public];
        (c != NO_ROW).then_some(ConstraintId(c))
    }
    /// `None` when `public` is out of range, else its internal row if any.
    fn get(&self, public: usize) -> Option<Option<ConstraintId>> {
        (public < self.0.len()).then(|| self.at(public))
    }
    fn iter(&self) -> impl Iterator<Item = Option<ConstraintId>> + '_ {
        self.0
            .iter()
            .map(|&c| (c != NO_ROW).then_some(ConstraintId(c)))
    }
}

#[allow(dead_code)]
struct Decomposition {
    order_vars: Vec<VarId>,
    excess_vars: Vec<VarId>,
    chain_constraints: Vec<ConstraintId>,
}

/// A constraint learned by integer conflict analysis (§9.5).
struct LearnedEntry {
    /// Its matrix row, or `None` for one kept for the proof only: a step of a
    /// later row's derivation, defined by its derivation alone. Its public row
    /// reads `0 ≥ 0`.
    internal: Option<ConstraintId>,
    public: ConstraintId,
    /// How it follows from earlier rows, when recorded.
    derivation: Option<Derivation<CutRow>>,
    /// False once removed: the row is then `0 ≥ 0` and is never cited again.
    live: bool,
    /// For a row that defines a column added during a solve, the column and
    /// the model row whose slack it reads ([`PendingRow::defines`]).
    defines: Option<(VarId, ConstraintId)>,
}

/// High-level VAC solver.
struct EmbeddedGroup {
    closure: Vec<Option<bool>>,
    unit_multipliers: Vec<Option<Rational>>,
}

/// Runs in a row that learn rows in the restart cut mode ([`CutMode::Restart`])
/// without raising the bound, after which the solve ends. Without it the
/// solve can go on until the budget: on small table models the analysis
/// learns, round after round, the previous row plus one fixed row, a row
/// never seen before that adds nothing (docs/NOTEBOOK.md, "Restart mode
/// learned rows without end"). In 20000 such models one gained after a stall
/// of more than 20 runs, none after more than 50.
pub const RESTART_STALL_ROUNDS: u32 = 50;

pub struct Solver {
    /// Objective coefficients for each Boolean variable.
    obj: Vec<i64>,
    /// The slack decomposition of each decomposed model row, by internal row.
    decompositions: HashMap<ConstraintId, Decomposition>,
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
    /// The incumbent that justifies `upper_bound`: a feasible assignment whose
    /// objective value *is* that bound, indexed by column. Supplied by the
    /// caller through
    /// [`try_set_upper_bound_with_incumbent`](Self::try_set_upper_bound_with_incumbent)
    /// and kept extended through the columns the solver introduces itself. With
    /// one, the proof log derives `obj <= ub - 1` from a logged solution
    /// (VeriPB's `soli`) instead of asserting it as an unchecked axiom.
    incumbent: Option<Vec<bool>>,
    /// Whether to verify the dual solution after every iteration inside `solve()`
    /// (each EPT step and FOIC pass, plus a final check) over original and
    /// derived fixing rows.
    verify_dual_each_iteration: bool,
    /// Pure-LP mode: solve the raw LP relaxation. Disables both reduced-cost fixing
    /// and bound-consistency forcing (no crisp closure, CA wall 0), so δ_∅ moves
    /// only by EPT/FOIC dual ascent and is an exact LP-dual bound (`≤ LP_opt`). The
    /// full solver's tighter BC integer bounds (δ_∅ > LP_opt) are given up here.
    pure_lp: bool,
    /// Whether the knapsack step of propagation (§7.2) runs; off by default.
    /// Off leaves bound consistency as the only propagator; deductions are
    /// deferred to smaller theta rather than lost.
    knapsack_propagation: bool,
    /// When conflict analysis learns cutting planes (§9.5).
    cut_mode: CutMode,
    /// Whether it learns rows whose derivation rounds nothing.
    linear_cuts: bool,
    /// When integer conflict analysis minimizes a clausal resolvent.
    cut_minimize: ClauseMinimization,
    /// Whether learned rows propagate after the model's rows.
    learned_last: bool,
    /// Whether the last run learned a row to restart with.
    restart_learned: bool,
    /// The rows learned so far, and every row added to the model.
    learned: LearnedRows,
    learned_entries: Vec<LearnedEntry>,
    /// Told of each learned row as it is added, and of its removal.
    proof_tracer: Option<Box<dyn ProofTracer>>,
    /// The proof being written as the solves go
    /// ([`stream_proof`](Solver::stream_proof)), held between solves.
    proof_stream: Option<Box<ProofStream<'static>>>,
    /// Whether a proof was streamed at all, and whether the model was edited
    /// since it started.
    streaming: bool,
    stream_broken: bool,
    /// Whether propagation replays the previous iteration's productive
    /// propagator calls first (§7.3).
    replay: bool,
    /// Whether a step keeps the trail and retracts what it invalidates.
    retract: bool,
    /// Whether the enqueue scan skips rows known quiet (§7.2).
    quiet_rows: bool,
    queue_seed: Option<u64>,
    queue_random_pick: bool,
    queue_adaptive: bool,
    queue_vary_on_stall: bool,
    /// See [`PropagationOptions::test_columns`].
    test_columns: u32,
    /// [`set_iteration_budget`](Self::set_iteration_budget).
    iteration_budget: Option<u64>,
    /// See [`PropagationOptions::slack_literals`].
    slack_literals: bool,
    /// See [`PropagationOptions::persistent_chain_blocks`].
    persistent_chain_blocks: bool,
    oracle: OracleOptions,
    /// Geometric floor for the permanent constraint fold behind the wall (§2.2).
    /// `usize::MAX` disables folding (identity working matrix). Defaults to
    /// [`vac::DEFAULT_FOLD_MIN`]; exposed for tuning and the fold differential
    /// test via [`set_fold_min`](Self::set_fold_min).
    fold_min: usize,
    /// Constant added to the objective in the proof log only
    /// ([`set_objective_offset`](Self::set_objective_offset)).
    objective_offset: i64,
    /// Convergence tolerance: the loop stops once theta falls to it, or once a
    /// whole theta level gains no more bound than it. Defaults to
    /// [`vac::DEFAULT_TOLERANCE`]; see [`set_tolerance`](Self::set_tolerance).
    tolerance: Rational,
    /// Factor theta falls by between levels; see
    /// [`set_theta_divisor`](Self::set_theta_divisor).
    theta_divisor: i64,
    /// See [`set_theta_buckets`](Self::set_theta_buckets).
    theta_buckets: bool,
    /// Whether and how the theta schedule is rerun from the top once it ends.
    /// Defaults to [`vac::DEFAULT_RESTART`]; see [`set_restart`](Self::set_restart).
    restart: Option<RestartOptions>,
    /// Off by default; see [`set_perturb`](Self::set_perturb).
    perturb: Option<crate::vac::PerturbOptions>,
    /// See [`set_foic`](Self::set_foic).
    foic: crate::vac::FoicOptions,
    /// Whether to collect per-fixing dual certificates during `solve()` for
    /// export. Independent of `verify_dual_each_iteration`: collection is cheap
    /// (a multiplier snapshot per fixing event), the per-iteration verify is not.
    collect_certificate: bool,
    /// Whether at least one `solve()` has run and *every* `solve()` since the
    /// fixing ledger was last invalidated collected certificates.
    ///
    /// `write_prooflog` requires this. A solve with collection off records
    /// neither a group for what it rc-fixes nor an entry for what bound
    /// consistency forces, and those literals would be emitted as unverifiable
    /// plain `rup` units. Since the log is now accumulated rather than rebuilt
    /// each solve, a later collecting solve records only its own facts and does
    /// not repair the gap — hence `certificate_gap` is sticky. Starts `false`,
    /// which also rejects a `write_prooflog` call before any `solve()`.
    certificate_complete: bool,
    /// Set by any `solve()` that ran without certificate collection; cleared
    /// only when the fixing ledger is invalidated, which discards the facts the
    /// missing provenance would have covered.
    certificate_gap: bool,
    /// Reduced-cost-fixing certificate groups, populated when
    /// `collect_certificate` (or verification) is enabled.
    ///
    /// Accumulated over every `solve()` since the ledger was last invalidated,
    /// in solve order, because `fixed_literals` is: a `solve()` carries the
    /// existing fixings in as a recorded prefix and records a group only for
    /// what it newly fixes, so a per-solve certificate would leave a fixing an
    /// earlier solve made without provenance. Both are dropped together by
    /// [`invalidate_fixing_ledger`](Self::invalidate_fixing_ledger).
    certificate: Vec<RcFixGroup>,
    /// BC-forced closure literals interleaved with `certificate`, each tagged with
    /// the rc-fixed prefix length at which it became forced. The prooflog emitter
    /// consumes this to emit a `rup` unit for every BC-forced literal in group
    /// order without re-running propagation. Accumulated with `certificate`.
    bc_forced_log: Vec<(VarId, bool, usize)>,
    /// The Farkas dual-ray of the most recent solve's elementary-projection (LP)
    /// conflict, used to emit its infeasibility refutation as a single `pol`.
    /// Replaced each solve (an infeasibility is terminal); `None` after a feasible
    /// solve or a bound-consistency conflict.
    farkas_ray: Option<Vec<Rational>>,
    /// Variables fixed by reduced-cost fixing, accumulated over every `solve()`
    /// since the ledger was last invalidated.
    fixed_literals: Vec<(VarId, bool)>,
    /// Converged crisp closure (rc-fixed ∪ BC-forced) from the most recent
    /// `solve()`, indexed by internal `VarId`. Captured for the prooflog
    /// emitter, which folds exactly the BC-forced entries into the bound `pol`.
    bc_closure: Vec<Option<bool>>,
    embedded_groups: Vec<EmbeddedGroup>,
    /// Budget per `solve()` call (u64::MAX = unlimited).
    budget: u64,
    /// Wall-clock limit per `solve()` call, and the deadline of the call in
    /// progress.
    time_limit: Option<Duration>,
    deadline: Option<Instant>,
    /// Ticks elapsed in the most recent `solve()` call.
    last_ticks: u64,
    /// Aggregate stats from the most recent `solve()` call.
    last_stats: SolveStats,
    /// Public constraint -> internal constraint.
    public_to_internal_constraint: PublicToInternal,
    /// Public IDs of ordinary model rows, in insertion order. Derived unit
    /// rows share the public ID namespace but are exported separately.
    public_model_constraints: Vec<ConstraintId>,
    /// The unit row each certificate-only public constraint ID represents.
    public_unit_constraint: HashMap<u32, (VarId, bool)>,
    /// Ignored box-bound row represented by each public constraint ID.
    /// Per public ID, its row in `box_rows`, or [`NO_BOX_ROW`].
    public_box_row: Vec<u32>,
    /// Rows kept outside the matrix: caller-passed rows implied by the
    /// implicit `[0, 1]` box (kept so the public ID stays inspectable and
    /// modifiable), and an empty row for each proof-only learned constraint.
    box_rows: ConstraintMatrix,
    /// Stable unit-row ID for each variable once it becomes fixed, per value
    /// (`NO_ROW` for none).
    unit_row_for_var: Vec<[u32; 2]>,
    /// New fixing events produced by the most recent solve, in derivation order.
    /// Events returned by an earlier solve are not repeated.
    fixing_events: Vec<FixingEvent>,
    /// Optional names for public variables (from LP parser).
    var_names: crate::model::VarNames,
    /// True when a structural constraint edit requires warm-start revalidation
    /// before the next `solve()`.
    warm_start_dirty: bool,
    /// True when a row or column was added or edited since the last `solve()`.
    ///
    /// The proof is written against the model as it stands *now* while the
    /// bound and duals it certifies were derived from the model as it stood at
    /// the last `solve()`. If those disagree, the claim does not follow from
    /// the rows we emit, so `write_prooflog` refuses rather than emit a proof
    /// whose only guarantee is that VeriPB will reject it. Distinct from
    /// `warm_start_dirty`, which is about what the *next* solve must redo.
    model_edited_since_solve: bool,
    /// Result of the most recent `solve()` call. `write_prooflog` consults it to
    /// emit an infeasibility refutation rather than a lower-bound certificate.
    last_result: SolveResult,
    /// How the most recent `solve()` established infeasibility (if it did).
    /// `write_prooflog` emits a `rup` refutation only for a `BoundConsistency`
    /// conflict — a proof we actually derived; an `ElementaryProjection` conflict
    /// is an LP/Farkas argument RUP cannot replay, so it is declined.
    last_infeasibility_source: Option<InfeasibilitySource>,
    /// Incremental API-call trace. This is distinct from the Perfetto
    /// performance trace in [`crate::trace`].
    api_trace: Option<ApiTraceWriter>,
    /// Nesting depth for public operations implemented through other public
    /// operations. Only the outer operation belongs in the API trace.
    api_trace_suppression_depth: usize,
    /// Declared tables ([`declare_table_group`](Self::declare_table_group)):
    /// per cost function, the public marginalization rows of each scope
    /// position. Validated again against the current rows at every solve.
    table_groups: Vec<Vec<Vec<ConstraintId>>>,
    /// Public rows named by a table declaration.
    table_declared_rows: HashSet<ConstraintId>,
    /// Number of matrix rows each variable occurs in.
    var_degree: Vec<u32>,
    /// Whether each column was added by a solve (a slack literal or a test
    /// column) rather than by the caller. Such a column is a function of the
    /// other columns, defined by its rows; a caller's row may not mention it.
    added_column: Vec<bool>,
    /// Whether declared tables are propagated as tables (see
    /// [`set_table_propagation`](Self::set_table_propagation)).
    table_propagation: bool,
    /// Whether clauses are propagated with watched literals (see
    /// [`set_watched_clauses`](Self::set_watched_clauses)).
    watched_clauses: bool,
    /// How declared tables are propagated above the root (see
    /// [`set_binary_tables`](Self::set_binary_tables),
    /// [`set_derived_tables`](Self::set_derived_tables) and
    /// [`set_table_explanation`](Self::set_table_explanation)).
    table_options: TableOptions,
    /// Whether rows derived from nested supports are propagated, and how they
    /// are found (see [`set_nested_rows`](Self::set_nested_rows)).
    nested_rows: Option<DetectLimits>,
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
            decompositions: HashMap::new(),
            matrix: ConstraintMatrix::empty(),
            csc_dirty: false,
            rc: ReducedCosts::new(&[], 0),
            upper_bound: None,
            incumbent: None,
            verify_dual_each_iteration: false,
            pure_lp: false,
            knapsack_propagation: false,
            cut_mode: CutMode::Off,
            linear_cuts: true,
            cut_minimize: ClauseMinimization::Step,
            learned_last: true,
            restart_learned: false,
            learned: LearnedRows::default(),
            learned_entries: Vec::new(),
            proof_tracer: None,
            proof_stream: None,
            streaming: false,
            stream_broken: false,
            replay: true,
            retract: true,
            quiet_rows: true,
            queue_seed: Some(crate::vac::DEFAULT_QUEUE_SEED),
            queue_random_pick: false,
            queue_adaptive: false,
            queue_vary_on_stall: true,
            test_columns: 0,
            iteration_budget: None,
            slack_literals: true,
            persistent_chain_blocks: false,
            oracle: OracleOptions::default(),
            fold_min: DEFAULT_FOLD_MIN,
            objective_offset: 0,
            tolerance: DEFAULT_TOLERANCE,
            theta_divisor: DEFAULT_THETA_DIVISOR,
            theta_buckets: true,
            restart: DEFAULT_RESTART,
            perturb: None,
            foic: crate::vac::FoicOptions::default(),
            collect_certificate: false,
            certificate_complete: false,
            certificate_gap: false,
            certificate: Vec::new(),
            bc_forced_log: Vec::new(),
            farkas_ray: None,
            fixed_literals: Vec::new(),
            bc_closure: Vec::new(),
            embedded_groups: Vec::new(),
            budget,
            time_limit: None,
            deadline: None,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: PublicToInternal::default(),
            public_model_constraints: Vec::new(),
            public_unit_constraint: HashMap::new(),
            public_box_row: Vec::new(),
            box_rows: ConstraintMatrix::empty(),
            unit_row_for_var: Vec::new(),
            fixing_events: Vec::new(),
            var_names: crate::model::VarNames::new(),
            warm_start_dirty: false,
            model_edited_since_solve: false,
            last_result: SolveResult::VACConsistent,
            last_infeasibility_source: None,
            api_trace: None,
            api_trace_suppression_depth: 0,
            table_groups: Vec::new(),
            table_declared_rows: HashSet::new(),
            var_degree: Vec::new(),
            added_column: Vec::new(),
            table_propagation: true,
            watched_clauses: true,
            table_options: TableOptions::default(),
            nested_rows: Some(DetectLimits::default()),
        }
    }

    /// Build a solver directly from an existing normalized model.
    ///
    /// The public constraint mapping follows the imported model row order.
    /// Rows already implied by the implicit `[0, 1]` domain (for example the
    /// box-bound rows [`ModelBuilder::build`](crate::model::ModelBuilder::build)
    /// or LP parsing produce) keep their public IDs but never enter the
    /// matrix, exactly as in [`add_constraint`](Self::add_constraint); later
    /// `add_constraint` calls return IDs after them.
    pub fn from_model_with_budget(model: Model, budget: u64) -> Self {
        let Model {
            matrix,
            obj,
            num_vars: _,
            num_constraints: _,
            var_names,
            var_index: _,
        } = model;
        let num_public = matrix.num_constraints();
        let mut kept_matrix = ConstraintMatrix::empty();
        let mut box_rows = ConstraintMatrix::empty();
        let mut public_to_internal = PublicToInternal(Vec::with_capacity(num_public));
        let mut public_model = Vec::with_capacity(num_public);
        let mut public_box = Vec::with_capacity(num_public);
        let mut terms = Vec::new();
        for i in 0..num_public {
            let c_id = ConstraintId(i as u32);
            terms.clear();
            terms.extend(matrix.row(c_id));
            let rhs = matrix.rhs(c_id);
            let is_equality = matrix.is_equality(c_id);
            if implied_by_unit_box(&terms, rhs, is_equality) {
                public_to_internal.push(None);
                public_box.push(box_rows.num_constraints() as u32);
                box_rows.push_row(&terms, rhs, is_equality);
                continue;
            }
            public_box.push(NO_BOX_ROW);
            let internal_id = ConstraintId(kept_matrix.num_constraints() as u32);
            kept_matrix.push_row(&terms, rhs, is_equality);
            public_to_internal.push(Some(internal_id));
            public_model.push(c_id);
        }
        drop(matrix);
        kept_matrix.shrink_to_fit();
        box_rows.shrink_to_fit();
        let num_internal = kept_matrix.num_constraints();
        let mut var_degree = vec![0u32; obj.len()];
        for &j in kept_matrix.col_indices() {
            var_degree[j as usize] += 1;
        }
        Self {
            obj: obj.clone(),
            decompositions: HashMap::new(),
            matrix: kept_matrix,
            csc_dirty: true,
            rc: ReducedCosts::new(&obj, num_internal),
            upper_bound: None,
            incumbent: None,
            verify_dual_each_iteration: false,
            pure_lp: false,
            knapsack_propagation: false,
            cut_mode: CutMode::Off,
            linear_cuts: true,
            cut_minimize: ClauseMinimization::Step,
            learned_last: true,
            restart_learned: false,
            learned: LearnedRows::default(),
            learned_entries: Vec::new(),
            proof_tracer: None,
            proof_stream: None,
            streaming: false,
            stream_broken: false,
            replay: true,
            retract: true,
            quiet_rows: true,
            queue_seed: Some(crate::vac::DEFAULT_QUEUE_SEED),
            queue_random_pick: false,
            queue_adaptive: false,
            queue_vary_on_stall: true,
            test_columns: 0,
            iteration_budget: None,
            slack_literals: true,
            persistent_chain_blocks: false,
            oracle: OracleOptions::default(),
            fold_min: DEFAULT_FOLD_MIN,
            objective_offset: 0,
            tolerance: DEFAULT_TOLERANCE,
            theta_divisor: DEFAULT_THETA_DIVISOR,
            theta_buckets: true,
            restart: DEFAULT_RESTART,
            perturb: None,
            foic: crate::vac::FoicOptions::default(),
            collect_certificate: false,
            certificate_complete: false,
            certificate_gap: false,
            certificate: Vec::new(),
            bc_forced_log: Vec::new(),
            farkas_ray: None,
            fixed_literals: Vec::new(),
            bc_closure: Vec::new(),
            embedded_groups: Vec::new(),
            budget,
            time_limit: None,
            deadline: None,
            last_ticks: 0,
            last_stats: SolveStats::default(),
            public_to_internal_constraint: public_to_internal,
            public_model_constraints: public_model,
            public_unit_constraint: HashMap::new(),
            public_box_row: public_box,
            box_rows,
            unit_row_for_var: vec![[NO_ROW; 2]; obj.len()],
            fixing_events: Vec::new(),
            var_names,
            warm_start_dirty: false,
            model_edited_since_solve: false,
            last_result: SolveResult::VACConsistent,
            last_infeasibility_source: None,
            api_trace: None,
            api_trace_suppression_depth: 0,
            table_groups: Vec::new(),
            table_declared_rows: HashSet::new(),
            added_column: vec![false; var_degree.len()],
            var_degree,
            table_propagation: true,
            watched_clauses: true,
            table_options: TableOptions::default(),
            nested_rows: Some(DetectLimits::default()),
        }
    }

    /// Start recording subsequent incremental API calls as NDJSON.
    ///
    /// Call this before adding variables or constraints. Each completed call is
    /// flushed immediately, so a solver crash leaves a replayable prefix. Use
    /// [`finish_api_trace`](Self::finish_api_trace) to surface delayed I/O errors.
    pub fn enable_api_trace(&mut self, path: impl AsRef<Path>) -> std::io::Result<()> {
        if !self.obj.is_empty()
            || !self.public_to_internal_constraint.is_empty()
            || self.upper_bound.is_some()
            || self.verify_dual_each_iteration
            || self.pure_lp
            || self.fold_min != DEFAULT_FOLD_MIN
            || self.tolerance != DEFAULT_TOLERANCE
            || self.theta_divisor != DEFAULT_THETA_DIVISOR
            || self.restart != DEFAULT_RESTART
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "API tracing must be enabled before configuring or modifying the solver",
            ));
        }
        self.enable_api_trace_with_setup(
            path,
            TraceSetup::Empty {
                budget: self.budget,
            },
        )
    }

    pub(crate) fn enable_api_trace_with_setup(
        &mut self,
        path: impl AsRef<Path>,
        setup: TraceSetup,
    ) -> std::io::Result<()> {
        if self.api_trace.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "API tracing is already enabled",
            ));
        }
        self.api_trace = Some(ApiTraceWriter::create(path, setup)?);
        if self.collect_certificate {
            self.record_api_call(TraceRecord::SetCollectCertificate { enabled: true });
        }
        Ok(())
    }

    /// Flush and disable incremental API tracing.
    pub fn finish_api_trace(&mut self) -> std::io::Result<()> {
        match self.api_trace.take() {
            Some(writer) => writer.finish(),
            None => Ok(()),
        }
    }

    fn record_api_call(&mut self, record: TraceRecord) {
        if self.api_trace_suppression_depth == 0
            && let Some(writer) = &mut self.api_trace
        {
            writer.record(&record);
        }
    }

    /// Set variable names for debug output (e.g. from the LP parser).
    /// `names[j]` is the name of `VarId(j as u32)`.
    pub fn set_var_names(&mut self, names: Vec<String>) {
        self.var_names = names.iter().collect();
    }

    /// Add a variable with the implicit Boolean domain `x ∈ [0, 1]`.
    /// Returns its `VarId`.
    /// Add a 0/1 variable with objective coefficient `obj_coeff`. Returns its
    /// [`VarId`].
    ///
    /// # Errors
    /// [`MisuseError::NegativeObjectiveAfterFixing`] if `obj_coeff < 0` after a
    /// solve has reduced-cost-fixed any variable: the retained fixing
    /// certificate assumes later columns are non-negative.
    pub fn add_variable(&mut self, obj_coeff: i64) -> Result<VarId, MisuseError> {
        let id = VarId(self.obj.len() as u32);
        if obj_coeff < 0 && !self.fixed_literals.is_empty() {
            return Err(MisuseError::NegativeObjectiveAfterFixing { var: id });
        }
        self.record_api_call(TraceRecord::AddVariable {
            objective: obj_coeff,
            result: id.0,
            alias: None,
            witness: None,
        });
        self.obj.push(obj_coeff);
        // A column the incumbent never mentioned takes its default value. It
        // occurs in no row yet, so the assignment stays feasible, and `false`
        // contributes nothing to the objective, so it stays worth `upper_bound`.
        if let Some(incumbent) = &mut self.incumbent {
            incumbent.push(false);
        }
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
        self.rc.push_variable(obj_coeff);
        self.var_degree.push(0);
        self.added_column.push(false);
        self.unit_row_for_var.push([NO_ROW; 2]);
        // The column is in no row, so the dual stands as it is. A negative
        // cost raises the ceiling, though, which can clamp the others less.
        if obj_coeff < 0 && self.upper_bound.is_some() {
            self.warm_start_dirty = true;
        }
        self.csc_dirty = true;
        self.note_model_edit();
        Ok(id)
    }

    /// Validate that `terms` name only known variables, each at most once.
    ///
    /// A row is stored as a sparse row of distinct columns, so a repeated
    /// variable would occupy two independent entries of the same column and the
    /// propagation and knapsack routines would not read it as one coefficient.
    ///
    /// A column a solve added may not be mentioned either: it is defined by
    /// its rows, and a caller's row over it would make the model, and the
    /// proof's statement of it, depend on a definition that only the proof
    /// log introduces.
    fn validate_terms(&self, terms: &[(VarId, i64)]) -> Result<(), MisuseError> {
        validate_row_terms(terms, self.obj.len() as u32)?;
        if let Some(&(var, _)) = terms
            .iter()
            .find(|(var, _)| self.added_column[var.0 as usize])
        {
            return Err(MisuseError::AddedColumn { var });
        }
        Ok(())
    }

    /// Add a constraint. Returns its `ConstraintId`.
    ///
    /// A single-variable inequality already implied by the implicit `[0, 1]`
    /// domain (`x >= 0`, `-x >= -1`, or looser) is recognized as a box bound
    /// and ignored: it keeps its public ID but never enters the matrix, and
    /// [`dual_multiplier`](Self::dual_multiplier) reports zero for it.
    ///
    /// # Errors
    /// [`MisuseError::UnknownVariable`] or [`MisuseError::RepeatedTerm`] if
    /// `terms` names an unknown variable or names one variable twice, and
    /// [`MisuseError::AddedColumn`] if it names a column a solve added.
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> Result<ConstraintId, MisuseError> {
        self.validate_terms(terms)?;
        let id = ConstraintId(self.public_to_internal_constraint.len() as u32);
        self.record_api_call(TraceRecord::AddConstraint {
            terms: trace_terms(terms),
            rhs,
            equality: is_equality,
            result: Some(id.0),
            alias: None,
        });
        if implied_by_unit_box(terms, rhs, is_equality) {
            self.public_to_internal_constraint.push(None);
            self.public_box_row
                .push(self.box_rows.num_constraints() as u32);
            self.box_rows.push_row(terms, rhs, is_equality);
            // An ignored box row never reaches the proof, but the rule stays
            // uniform: every public model edit marks, so "was the model edited
            // after the last solve?" needs no per-row reasoning to answer.
            self.note_model_edit();
            return Ok(id);
        }
        self.public_to_internal_constraint.push(None);
        self.public_box_row.push(NO_BOX_ROW);
        self.materialize_public_row(id, terms, rhs, is_equality);
        Ok(id)
    }

    /// Bind public ID `id` to a fresh internal model row.
    fn materialize_public_row(
        &mut self,
        id: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) {
        let internal_id = self.push_model_row(terms, rhs, is_equality);
        self.rc.push_constraint();
        self.public_to_internal_constraint
            .set(id.0 as usize, internal_id);
        self.public_model_constraints.push(id);
        self.note_model_edit();
    }

    /// Declare the marginalization rows of one cost function in the local
    /// polytope encoding, so the solver propagates them as a table.
    ///
    /// `marginal_rows[k]` lists the rows of scope position `k`, each of the form
    /// `Σ_{t : t_k = a} y_t − x_{k,a} = 0`: an equality with right-hand side 0,
    /// one value indicator `x_{k,a}` with coefficient −1 and the tuple
    /// indicators `y_t` with coefficient +1. Every position must partition the
    /// same set of tuple indicators, the value indicators of the group must be
    /// distinct, and a tuple indicator must occur in no other row. A position
    /// may omit values; a value with no tuple (`−x = 0`) may be listed and stays
    /// an ordinary row.
    ///
    /// The declaration changes how the rows are propagated, never the model:
    /// the bound, the duals and the proof log still refer to the rows. A later
    /// [`modify_constraint`](Self::modify_constraint) or
    /// [`decompose_slack`](Self::decompose_slack) that breaks these conditions
    /// makes the solver propagate the group row by row again. So does a
    /// position without a normalization row `Σ_a x_{k,a} = 1` over all its
    /// value indicators, which is checked at each solve rather than here.
    ///
    /// # Errors
    /// [`MisuseError::UnknownConstraint`] for an unknown row, or
    /// [`MisuseError::InvalidTableGroup`] when the rows do not form a table or a
    /// row was already declared.
    pub fn declare_table_group(
        &mut self,
        marginal_rows: &[Vec<ConstraintId>],
    ) -> Result<(), MisuseError> {
        for rows in marginal_rows {
            for &c in rows {
                if c.0 as usize >= self.public_to_internal_constraint.len() {
                    return Err(MisuseError::UnknownConstraint { constraint: c });
                }
                if self.table_declared_rows.contains(&c) {
                    return Err(MisuseError::InvalidTableGroup {
                        constraint: Some(c),
                        reason: "the row already belongs to a table group",
                    });
                }
            }
        }
        let degree = |var: VarId| self.var_degree[var.0 as usize] as u64;
        self.resolve_table_group(marginal_rows, &degree, None, &mut 0)?;
        self.record_api_call(TraceRecord::DeclareTableGroup {
            positions: marginal_rows
                .iter()
                .map(|rows| rows.iter().map(|&c| IdRef::from(c)).collect())
                .collect(),
        });
        for rows in marginal_rows {
            self.table_declared_rows.extend(rows.iter().copied());
        }
        self.table_groups.push(marginal_rows.to_vec());
        Ok(())
    }

    /// Whether declared tables are propagated as tables (the default) or row by
    /// row. Measurement switch; not written to the API trace.
    ///
    /// *Ablation*: `--no-tables`. docs/NOTEBOOK.md, "Table propagation for WCSP
    /// cost functions"; retained.
    pub fn set_table_propagation(&mut self, enabled: bool) {
        self.table_propagation = enabled;
    }

    /// Whether the model's clauses (unit coefficients, degree 1) are
    /// propagated with two watched literals instead of running sums. A clause
    /// so propagated has no `≤` side, and a learned row's slack form over it
    /// is not propagated.
    ///
    /// On by default; *Ablation*: `--no-watched-clauses`. docs/NOTEBOOK.md,
    /// "Watched clauses" and "Near and watched clauses as the default".
    pub fn set_watched_clauses(&mut self, enabled: bool) {
        self.watched_clauses = enabled;
    }

    /// Whether tables of arity 2 are propagated as binary cost functions above
    /// the root (the default), which fix no tuple indicator to 0, or by the
    /// general table algorithm. Measurement switch; not written to the API
    /// trace.
    pub fn set_binary_tables(&mut self, enabled: bool) {
        self.table_options.binary = enabled;
    }

    /// Whether tables of arity 3 and more derive the liveness of their tuples
    /// from their value indicators above the root (the default), which fixes
    /// no tuple indicator to 0, or fix their tuples to 0. Measurement switch;
    /// not written to the API trace.
    pub fn set_derived_tables(&mut self, enabled: bool) {
        self.table_options.derived = enabled;
    }

    /// Whether binary tables that derive liveness test supports through
    /// bitsets (the default) or tuple by tuple. Both remove the same values in
    /// the same order. Measurement switch; not written to the API trace.
    ///
    /// *Ablation*: `--no-table-bitsets`. docs/ALGORITHM.md §7.5, "Bitset supports".
    pub fn set_table_bitsets(&mut self, enabled: bool) {
        self.table_options.bitsets = enabled;
    }

    /// How tables explain a value removed for lack of support: through the row
    /// that removed each tuple (the default), or by a cover chosen among every
    /// removed value that kills a tuple. Measurement switch; not written to the
    /// API trace.
    pub fn set_table_explanation(&mut self, explanation: TableExplanation) {
        self.table_options.explanation = explanation;
    }

    /// Whether rows derived from pairs of rows with nested supports are
    /// propagated above the root (docs/ALGORITHM.md §7.6), and with what detection
    /// limits; `None` turns them off. On by default. Measurement switch; not
    /// written to the API trace.
    ///
    /// *Ablation*: `--no-nested-rows`. docs/NOTEBOOK.md, "Rows derived from nested
    /// supports"; retained. The experimental parts are labelled on
    /// [`DetectLimits`].
    pub fn set_nested_rows(&mut self, limits: Option<DetectLimits>) {
        self.nested_rows = limits;
    }

    /// Check a table declaration against the current rows and translate it to
    /// internal row IDs. `degree(y)` counts the matrix rows of `y`. `owned`
    /// (indexed by internal row) marks rows claimed by earlier groups; the
    /// group's rows are marked on success. Without it (checking one
    /// declaration as it is made) nothing is sized by the model: a buffer of
    /// one flag per row for each declaration made building a model of many
    /// tables quadratic.
    fn resolve_table_group(
        &self,
        marginal_rows: &[Vec<ConstraintId>],
        degree: &dyn Fn(VarId) -> u64,
        mut owned: Option<&mut Vec<bool>>,
        scanned: &mut u64,
    ) -> Result<Vec<Vec<ConstraintId>>, MisuseError> {
        let invalid = |constraint: Option<ConstraintId>, reason: &'static str| {
            MisuseError::InvalidTableGroup { constraint, reason }
        };
        if marginal_rows.is_empty() {
            return Err(invalid(
                None,
                "a table group needs at least one scope position",
            ));
        }
        let arity = marginal_rows.len() as u64;
        if let Some(owned) = owned.as_deref_mut() {
            owned.resize(self.matrix.num_constraints(), false);
        }
        let mut internal = Vec::with_capacity(marginal_rows.len());
        let mut in_group = HashSet::new();
        let mut value_vars = HashSet::new();
        // Tuple indicator -> the last position it was seen in.
        let mut tuples: std::collections::HashMap<VarId, usize> = std::collections::HashMap::new();
        for (k, rows) in marginal_rows.iter().enumerate() {
            let mut position = Vec::with_capacity(rows.len());
            let mut seen_here = 0usize;
            for &c in rows {
                let Some(Some(ic)) = self.public_to_internal_constraint.get(c.0 as usize) else {
                    return Err(invalid(Some(c), "not a model row"));
                };
                if self.decompositions.contains_key(&ic) {
                    return Err(invalid(Some(c), "the row is decomposed"));
                }
                if owned.as_deref().is_some_and(|o| o[ic.0 as usize]) || !in_group.insert(ic) {
                    return Err(invalid(Some(c), "the row is listed twice"));
                }
                if !self.matrix.is_equality(ic) || self.matrix.rhs(ic) != 0 {
                    return Err(invalid(Some(c), "not an equality with right-hand side 0"));
                }
                let mut value_var = None;
                *scanned += self.matrix.row_len(ic) as u64;
                for (var, coefficient) in self.matrix.row(ic) {
                    match coefficient {
                        0 => {}
                        -1 if value_var.is_none() => value_var = Some(var),
                        1 => {
                            if degree(var) != arity {
                                return Err(invalid(
                                    Some(c),
                                    "a tuple indicator occurs in a row outside the table",
                                ));
                            }
                            if k == 0 {
                                if tuples.insert(var, 0).is_some() {
                                    return Err(invalid(
                                        Some(c),
                                        "a tuple occurs twice in a position",
                                    ));
                                }
                            } else {
                                match tuples.get_mut(&var) {
                                    Some(last) if *last + 1 == k => *last = k,
                                    Some(_) => {
                                        return Err(invalid(
                                            Some(c),
                                            "a tuple occurs twice in a position",
                                        ));
                                    }
                                    None => {
                                        return Err(invalid(
                                            Some(c),
                                            "the positions do not share one tuple set",
                                        ));
                                    }
                                }
                            }
                            seen_here += 1;
                        }
                        _ => {
                            return Err(invalid(
                                Some(c),
                                "not a marginalization row (coefficients must be one −1 and +1s)",
                            ));
                        }
                    }
                }
                let Some(value_var) = value_var else {
                    return Err(invalid(Some(c), "the row has no value indicator"));
                };
                if !value_vars.insert(value_var) {
                    return Err(invalid(
                        Some(c),
                        "a value indicator occurs twice in the group",
                    ));
                }
                position.push(ic);
            }
            if seen_here != tuples.len() {
                return Err(invalid(None, "the positions do not share one tuple set"));
            }
            internal.push(position);
        }
        if let Some(owned) = owned {
            for &ic in internal.iter().flatten() {
                owned[ic.0 as usize] = true;
            }
        }
        Ok(internal)
    }

    /// Whether every position of a resolved table group has a normalization
    /// row `Σ_a x_{v,a} = 1`: an equality with right-hand side 1 and unit
    /// coefficients over every value indicator of the position (and possibly
    /// values with no member row). The table propagator is as strong as bound
    /// consistency on its rows only together with these rows, so a group
    /// without them is propagated row by row.
    fn has_normalization_rows(
        &self,
        positions: &[Vec<ConstraintId>],
        var_index: &crate::sparse::VariableIndex,
        scanned: &mut u64,
    ) -> bool {
        let value_var = |c: ConstraintId| {
            self.matrix
                .row(c)
                .find(|&(_, a)| a == -1)
                .map(|(j, _)| j)
                .expect("a marginalization row has a value indicator")
        };
        positions.iter().all(|rows| {
            let Some(&first) = rows.first() else {
                return true;
            };
            let values: HashSet<VarId> = rows.iter().map(|&c| value_var(c)).collect();
            *scanned += rows.len() as u64;
            var_index.constraints_of(value_var(first)).any(|c| {
                *scanned += self.matrix.row_len(c) as u64;
                self.matrix.is_equality(c)
                    && self.matrix.rhs(c) == 1
                    && self.matrix.row(c).all(|(_, a)| a == 1)
                    && self
                        .matrix
                        .row(c)
                        .filter(|(j, _)| values.contains(j))
                        .count()
                        == values.len()
            })
        })
    }

    /// Run VAC from the current state. Resets the tick counter.
    pub fn solve(&mut self) -> SolveResult {
        self.solve_impl(&mut |_| {})
    }

    /// Run VAC, calling `on_iter(info)` after each F∅IC pass and VAC theta-level pass.
    pub fn solve_verbose<F: FnMut(IterationInfo)>(&mut self, on_iter: F) -> SolveResult {
        self.solve_impl(on_iter)
    }

    /// Solve, and while a run learns rows, add them and solve again within
    /// what is left of the budget, until [`RESTART_STALL_ROUNDS`] runs in a
    /// row end without raising the bound.
    fn solve_impl<F: FnMut(IterationInfo)>(&mut self, mut on_iter: F) -> SolveResult {
        let budget = self.budget;
        let start = Instant::now();
        self.deadline = self.time_limit.map(|d| start + d);
        let mut spent = 0u64;
        let mut best = self.lower_bound();
        let mut stalled = 0u32;
        loop {
            let result = self.solve_once(&mut on_iter);
            spent = spent.saturating_add(self.last_ticks);
            let late = self.deadline.is_some_and(|d| Instant::now() >= d);
            if self.lower_bound() > best {
                best = self.lower_bound();
                stalled = 0;
            } else {
                stalled += 1;
            }
            if !self.restart_learned || spent >= budget || late || stalled >= RESTART_STALL_ROUNDS {
                self.budget = budget;
                self.last_ticks = spent;
                self.last_stats.elapsed = start.elapsed();
                return result;
            }
            self.budget = budget - spent;
        }
    }

    fn solve_once<F: FnMut(IterationInfo)>(&mut self, mut on_iter: F) -> SolveResult {
        crate::trace_scope!("solve");
        self.record_api_call(TraceRecord::Solve);
        let start = Instant::now();
        let mut ticks = TickCounter::new(self.budget).with_deadline(self.deadline);
        let effective_obj = {
            crate::trace_scope!("effective_objective");
            crate::mem_built!("solve: effective objective", self.effective_objective())
        };
        let priced_out = self.fix_priced_out(&effective_obj);
        {
            crate::trace_scope!("warm_start_revalidate");
            self.revalidate_warm_start_if_needed(&effective_obj, &mut ticks);
        }
        let var_index = {
            crate::trace_scope!("build_csc");
            build_csc(&self.matrix, self.obj.len())
        };
        #[cfg(feature = "mem-profile")]
        {
            crate::memprof::note("original matrix (CSR)", self.matrix.heap_bytes());
            crate::memprof::note("original column index (CSC)", var_index.heap_bytes());
        }
        self.csc_dirty = false;
        let mut propagators = Propagators::empty();
        if self.table_propagation && !self.table_groups.is_empty() {
            crate::trace_scope!("table_declarations");
            let degree = |var: VarId| var_index.degree(var);
            let mut owned = Vec::new();
            let mut scanned = 0u64;
            // A group the rows no longer support, or without normalization
            // rows, is propagated row by row.
            let groups: Vec<_> = self
                .table_groups
                .iter()
                .filter_map(|group| {
                    let resolved = self
                        .resolve_table_group(group, &degree, Some(&mut owned), &mut scanned)
                        .ok()?;
                    if !self.has_normalization_rows(&resolved, &var_index, &mut scanned) {
                        // Leave the rows to the row propagators.
                        for &ic in resolved.iter().flatten() {
                            owned[ic.0 as usize] = false;
                        }
                        return None;
                    }
                    Some(resolved)
                })
                .collect();
            charge_span!(
                ticks,
                TABLE_VALIDATE_ALPHA * scanned,
                "table_validate",
                items = scanned
            );
            let tables = TableGroups::build(
                &self.matrix,
                self.obj.len(),
                &groups,
                self.table_options,
                &mut ticks,
            );
            if !tables.is_empty() {
                propagators.push(Box::new(tables));
            }
        }
        if let Some(limits) = self.nested_rows {
            let mut owned = propagators.owned_rows().to_vec();
            owned.resize(self.matrix.num_constraints(), false);
            propagators.push(Box::new(crate::mem_built!(
                "solve: nested rows (built)",
                NestedRows::new(
                    self.matrix.num_constraints(),
                    self.obj.len(),
                    &owned,
                    limits
                )
            )));
        }
        if self.watched_clauses {
            crate::trace_scope!("watched_clauses_build");
            let mut taken = propagators.owned_rows().to_vec();
            taken.resize(self.matrix.num_constraints(), false);
            let rows_end = self
                .learned_entries
                .iter()
                .find_map(|entry| entry.internal)
                .map_or(self.matrix.num_constraints(), |c| c.0 as usize);
            let clauses =
                crate::clauses::WatchedClauses::new(&self.matrix, self.obj.len(), rows_end, &taken);
            #[cfg(feature = "mem-profile")]
            {
                crate::memprof::note("watched clauses", clauses.heap_bytes());
                clauses.memprof_parts();
            }
            let nnz = self.matrix.nnz() as u64;
            charge_span!(
                ticks,
                crate::ticks::costs::CLAUSE_BASE_ALPHA * nnz,
                "watched_clauses_build",
                items = nnz
            );
            if !clauses.is_empty() {
                propagators.push(Box::new(clauses));
            }
        }
        // Rows learned inside conflict analysis keep their slacks, propagated
        // by a family of their own.
        if self.cut_mode.in_analysis() {
            propagators.push(Box::new(crate::mem_built!(
                "solve: slack rows",
                SlackRows::new()
            )));
        }
        self.learned.record =
            self.collect_certificate || self.proof_tracer.is_some() || self.proof_stream.is_some();
        self.learned.first_index = self.learned_entries.len();
        // A learned row is used only if it propagates ahead of the model rows
        // that force the same literals; rows learned during the run join after
        // the model's.
        if self.cut_mode != CutMode::Off {
            let first = self
                .learned_entries
                .iter()
                .find_map(|entry| entry.internal)
                .unwrap_or(ConstraintId(self.matrix.num_constraints() as u32));
            propagators.set_first_learned_row(first);
        }
        // From here on the bound and duals describe the model as it stands now.
        self.model_edited_since_solve = false;
        // Reported bounds are on the original objective; `δ_∅` bounds the
        // shifted (all-non-negative) objective, so shift every reported value
        // back by `Σ min(obj[j], 0)`. See `lower_bound`.
        let bound_offset = self.objective_sum_negative();
        // The rc-fixing and `δ_∅ ≥ ub` conflict tests run in the internal
        // (complement-encoded) objective space, where `δ_∅` is shifted up by
        // `Σ|min(obj,0)|`. Compare it against the matching ceiling
        // `ub' = ub − Σ min(obj,0)`, not the raw ub, or a negative objective
        // column over-fixes. For a non-negative objective `ub' = ub`.
        let objective_ceiling = self.objective_ceiling();
        let mut prev_bound = add_rounding_down(to_r(self.rc.delta_zero()), bound_offset);
        let mut prev_ticks = 0u64;
        let mut rc_fixed = crate::mem_built!("solve: fixed literals", self.fixed_literals.clone());
        let existing_rc_fixings = rc_fixed.len();
        let mut vac_stats = VacStats::default();
        // Collect per-fixing certificates when requested (or implied by the
        // per-iteration dual verification, which re-checks them at termination).
        let collecting = self.verify_dual_each_iteration || self.collect_certificate;
        if let Some(stream) = self.proof_stream.as_mut() {
            // A tighter upper bound since the last solve gets its own cutoff,
            // which the groups from here on price.
            stream.cutoff(self.upper_bound, self.incumbent.as_deref(), &self.obj);
        }
        let mut cert = crate::mem_built!(
            "solve: certificate log",
            CertLog::with_recorded_prefix(collecting, existing_rc_fixings).with_stream(
                self.proof_stream.take(),
                self.collect_certificate || self.proof_tracer.is_some(),
            )
        );
        if !priced_out.is_empty() {
            // Their certificate is the objective alone: every row multiplier 0.
            rc_fixed.extend(priced_out);
            let mut objective_dual = ReducedCosts::new_with_ceiling(
                &effective_obj,
                self.matrix.num_constraints(),
                objective_ceiling.map(from_r),
            );
            for &(var, value) in &self.fixed_literals {
                objective_dual.materialize_fixing(var, value);
            }
            cert.record(&mut objective_dual, &self.matrix, &rc_fixed);
        }
        let problem = Problem {
            matrix: &self.matrix,
            var_index: &var_index,
            obj: &effective_obj,
            var_names: &self.var_names,
        };
        let reason = vac_with_stats(
            &problem,
            &mut self.rc,
            &mut ticks,
            &mut |event| {
                let mut direction = false;
                let (phase, bound, theta, total_ticks, num_fixed) = match event {
                    VacEvent::Foic {
                        bound,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::Foic, bound, rzero(), t, num_fixed),
                    VacEvent::FoicStep {
                        bound,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::FoicStep, bound, rzero(), t, num_fixed),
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
                    VacEvent::Oracle {
                        bound,
                        theta,
                        ticks: t,
                        num_fixed,
                        stall,
                        direction: found,
                    } => {
                        direction = found;
                        let phase = if stall {
                            IterPhase::OracleStall
                        } else {
                            IterPhase::Oracle
                        };
                        (phase, bound, theta, t, num_fixed)
                    }
                };
                let bound = add_rounding_down(bound, bound_offset);
                // Reporting must never end a solve. A difference these two
                // cannot express is a fact about the observer's arithmetic, not
                // about the bound, so report no delta and carry on.
                let bound_delta = checked_add_wide(bound, -prev_bound).unwrap_or_else(rzero);
                on_iter(IterationInfo {
                    phase,
                    bound,
                    theta,
                    bound_delta,
                    ticks: total_ticks,
                    ticks_delta: total_ticks - prev_ticks,
                    num_fixed_literals: num_fixed,
                    direction,
                });
                prev_bound = bound;
                prev_ticks = total_ticks;
            },
            objective_ceiling,
            &mut rc_fixed,
            LoopOptions {
                verify_dual_each_iteration: self.verify_dual_each_iteration,
                pure_lp: self.pure_lp,
                propagation: PropagationOptions {
                    knapsack: self.knapsack_propagation,
                    replay: self.replay,
                    retract: self.retract,
                    cuts: self.cut_mode,
                    linear_cuts: self.linear_cuts,
                    cut_minimize: self.cut_minimize,
                    learned_last: self.learned_last,
                    quiet_rows: self.quiet_rows,
                    queue_seed: self.queue_seed,
                    queue_random_pick: self.queue_random_pick,
                    queue_adaptive: self.queue_adaptive,
                    queue_vary_on_stall: self.queue_vary_on_stall,
                    test_columns: self.test_columns,
                    slack_literals: self.slack_literals,
                    persistent_chain_blocks: self.persistent_chain_blocks,
                },
                fold_min: self.fold_min,
                schedule: ScheduleOptions {
                    theta_divisor: self.theta_divisor,
                    theta_buckets: self.theta_buckets,
                    tolerance: self.tolerance,
                    restart: self.restart,
                    perturb: self.perturb,
                    iteration_budget: self.iteration_budget,
                },
                oracle: self.oracle,
                foic: self.foic,
            },
            &mut vac_stats,
            &mut cert,
            Some(&mut self.bc_closure),
            &mut propagators,
            &mut self.learned,
        );
        let blocked_vars_at_stop = self.rc.num_rounding_zero_vars();
        let blocked_constraints_at_stop = self.rc.num_blocked_constraints();
        self.rc.reset_rounding_zero_flags();
        self.rc.reset_blocked_constraint_flags();
        self.last_ticks = ticks.elapsed();
        // Rows learned during the run are already in its dual state; log them
        // before anything reads the model's size.
        // The solve's matrix holds the model's rows and those it added.
        if let Some(matrix) = self.learned.matrix.take() {
            self.matrix = matrix;
        }
        let pending = std::mem::take(&mut self.learned.pending);
        let columns = std::mem::take(&mut self.learned.columns);
        self.restart_learned = pending.iter().any(|p| p.placement == Placement::Restart);
        for &(_, j) in &columns {
            self.absorb_column(j);
        }
        debug_assert_eq!(self.rc.num_vars(), self.obj.len());
        self.log_learned(pending, &columns);
        self.extend_incumbent(&columns);

        // Scalar-backend study: scan the final dual state for dyadic
        // representability (pure measurement; the solve ran on `Ratio<i64>`).
        let total_rc = var_index.num_vars();
        let total_slacks = self.matrix.num_constraints();
        let (nondyadic_rc, nondyadic_slacks, bound_is_dyadic) = {
            crate::trace_scope!("dyadic_scan");
            let nondyadic_rc = (0..total_rc)
                .filter(|&j| !is_dyadic(to_r(self.rc.rc_signed(VarId(j as u32)))))
                .count();
            let nondyadic_slacks = (0..total_slacks)
                .filter(|&i| !is_dyadic(to_r(self.rc.rc_slack(ConstraintId(i as u32)))))
                .count();
            let bound_is_dyadic = is_dyadic(to_r(self.rc.delta_zero()));
            (nondyadic_rc, nondyadic_slacks, bound_is_dyadic)
        };

        self.last_stats = SolveStats {
            foic_passes: vac_stats.foic_passes,
            root_closure_rounds: vac_stats.root_closure_rounds,
            theta_levels: vac_stats.theta_levels,
            tolerance_stops: vac_stats.tolerance_stops,
            queue_varied_passes: vac_stats.queue_varied_passes,
            queue_default_passes: vac_stats.queue_default_passes,
            queue_stall_switches: vac_stats.queue_stall_switches,
            perturbations: vac_stats.perturbations,
            perturb_rows: vac_stats.perturb_rows,
            perturb_new_best: vac_stats.perturb_new_best,
            perturb_restored: vac_stats.perturb_restored,
            perturb_averages: vac_stats.perturb_averages,
            level_perturbations: vac_stats.level_perturbations,
            restarts: vac_stats.restarts,
            earned_runs: vac_stats.earned_runs,
            abandoned_restarts: vac_stats.abandoned_restarts,
            restart_capped: vac_stats.restart_capped,
            last_run_end: vac_stats.last_run_end,
            nested: vac_stats.nested,
            slack_rows: vac_stats.slack_rows,
            clauses: vac_stats.clauses,
            retract: vac_stats.retract,
            oracle: vac_stats.oracle,
            conflict_analyses: vac_stats.conflict_analyses,
            learned_rows: self.num_learned_rows() as u64,
            columns_added: vac_stats.columns_added,
            learned_kinds: vac_stats.learned_kinds,
            learned_shapes: vac_stats.learned_shapes,
            learned_shape_literals: vac_stats.learned_shape_literals,
            conflicts_on_new_row: vac_stats.conflicts_on_new_row,
            conflicts_on_old_row: vac_stats.conflicts_on_old_row,
            learned_reasons_lp: vac_stats.learned_reasons_lp,
            learned_reasons_cuts: vac_stats.learned_reasons_cuts,
            cut_lost_conflicts: vac_stats.cut_lost_conflicts,
            cut_unresolved: vac_stats.cut_unresolved,
            cut_unresolved_virtual: vac_stats.cut_unresolved_virtual,
            cut_unresolved_causes: vac_stats.cut_unresolved_causes,
            learning_stalls: vac_stats.learning_stalls,
            literal_family_blocks: vac_stats.literal_family_blocks,
            cut_literal_substitutions: vac_stats.cut_literal_substitutions,
            cut_slack_expansions: vac_stats.cut_slack_expansions,
            cut_slack_reductions: vac_stats.cut_slack_reductions,
            ordering_rows: vac_stats.ordering_rows,
            cut_explained_prepared: vac_stats.cut_explained_prepared,
            cut_explained_unchanged: vac_stats.cut_explained_unchanged,
            cut_implicit_resolved: vac_stats.cut_implicit_resolved,
            table_observed_tuples: vac_stats.table_observed_tuples,
            table_observed_fixed: vac_stats.table_observed_fixed,
            table_observed_ones: vac_stats.table_observed_ones,
            cut_minimized_literals: vac_stats.cut_minimized_literals,
            ept_steps: vac_stats.ept_steps,
            blocked_epts: vac_stats.blocked_epts,
            discarded_directions: vac_stats.discarded_directions,
            conflict_resolutions: vac_stats.conflict_resolutions,
            conflict_rounded_resolutions: vac_stats.conflict_rounded_resolutions,
            conflict_selected_directions: vac_stats.conflict_selected_directions,
            conflict_direction_vars: vac_stats.conflict_direction_vars,
            conflict_direction_rows: vac_stats.conflict_direction_rows,
            candidates: vac_stats.candidates,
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
            bound_roundings: self.rc.bound_roundings(),
        };
        self.fixed_literals = rc_fixed;
        // Append rather than replace: this solve recorded groups only for the
        // fixings it added past the prefix it inherited, so the fixings earlier
        // solves made keep the provenance those solves recorded. Their
        // `prefix_len` offsets continue from the inherited prefix, so the
        // accumulated log stays in solve order.
        self.proof_stream = cert.take_stream();
        let (groups, bc_forced, farkas_ray) = cert.into_parts();
        self.certificate.extend(groups);
        self.bc_forced_log.extend(bc_forced);
        // An infeasibility is terminal, so the ray describes this solve's conflict
        // outright; replace rather than accumulate. A feasible solve clears it.
        self.farkas_ray = farkas_ray;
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
        self.certificate_gap |= !collecting;
        self.certificate_complete = !self.certificate_gap;
        self.last_infeasibility_source = None;
        let result = match reason {
            StopReason::VACConsistent => SolveResult::VACConsistent,
            StopReason::Infeasible(src) => {
                self.last_infeasibility_source = Some(src);
                SolveResult::Infeasible
            }
            StopReason::BudgetExhausted => SolveResult::BudgetExhausted,
            // The caller adds the rows and solves again.
            StopReason::Learned => SolveResult::VACConsistent,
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
            });
            for &(var, value) in group.fixings() {
                prefix_closure[var.0 as usize] = Some(value);
            }
        }
        let lower_bound = self.lower_bound();
        let fixed = self
            .fixed_literals
            .iter()
            .map(|&(var, value)| TraceFixing {
                var: var.into(),
                value,
            })
            .collect();
        let events = self
            .fixing_events
            .iter()
            .map(|event| TraceFixingEvent {
                var: event.var.into(),
                value: event.value,
                kind: event.kind.into(),
                group: event.group,
                unit_row: event.unit_row.into(),
            })
            .collect();
        self.record_api_call(TraceRecord::ObserveSolve {
            result: result.into(),
            lower_bound: rational(&lower_bound),
            fixed,
            events,
            ticks: None,
        });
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

    pub fn try_set_upper_bound(&mut self, ub: Rational) -> Result<(), MisuseError> {
        self.record_api_call(TraceRecord::SetUpperBound {
            value: rational(&ub),
            incumbent: None,
        });
        self.install_upper_bound(ub)?;
        // A cutoff supplied without a solution to justify it retires whatever
        // solution justified the last one: that one was worth at least this
        // much, or this call would be a relaxation. Only once the cutoff is
        // installed, so a rejected call leaves the logged solution in place.
        self.incumbent = None;
        Ok(())
    }

    /// Set the upper bound and name the solution it comes from: `incumbent`
    /// lists the variables that solution assigns 1, and its objective value must
    /// be exactly `ub`.
    ///
    /// This is the difference between a proof that rests on an assumption and
    /// one that does not. `set_upper_bound` alone leaves `obj <= ub - 1`
    /// unjustified, and the emitted proof declares it as an unchecked axiom
    /// (VeriPB rule `a`); with an incumbent the proof logs the solution itself
    /// and VeriPB *derives* `obj <= ub - 1` from it, so the certified lower
    /// bound rests on nothing but the model.
    ///
    /// A client whose cutoff is stronger than any solution it holds — the
    /// probe of a binary search, say — has nothing to log here and should call
    /// [`try_set_upper_bound`](Self::try_set_upper_bound).
    ///
    /// The columns solves added ([`SolveStats::columns_added`]) are set by
    /// the solver from the rows that define them, whatever `incumbent` says.
    ///
    /// The assignment is checked against the model once, here. Afterwards it is
    /// the caller's standing claim: columns the solver introduces are extended
    /// into it, but a row added later that the incumbent violates is not
    /// diagnosed again — it surfaces as a rejected `soli` line when the proof is
    /// checked.
    pub fn try_set_upper_bound_with_incumbent(
        &mut self,
        ub: Rational,
        incumbent: &[VarId],
    ) -> Result<(), MisuseError> {
        self.record_api_call(TraceRecord::SetUpperBound {
            value: rational(&ub),
            incumbent: Some(incumbent.iter().map(|var| var.0).collect()),
        });
        let mut assignment = vec![false; self.obj.len()];
        for &var in incumbent {
            if var.0 as usize >= assignment.len() {
                return Err(MisuseError::UnknownVariable { var });
            }
            assignment[var.0 as usize] = true;
        }
        // The columns solves added are functions of the other columns: the
        // solver sets them, whatever `incumbent` says.
        let added: Vec<VarId> = self
            .learned_entries
            .iter()
            .filter_map(|e| e.defines.map(|(j, _)| j))
            .collect();
        self.define_columns(&mut assignment, added);
        if let Some(row) = self.unsatisfied_row(&assignment) {
            return Err(MisuseError::IncumbentInfeasible { row });
        }
        let objective: i64 = self
            .obj
            .iter()
            .zip(&assignment)
            .filter(|&(_, value)| *value)
            .map(|(&coefficient, _)| coefficient)
            .sum();
        if Rational::from(objective) != ub {
            return Err(MisuseError::IncumbentObjectiveMismatch {
                objective,
                upper_bound: ub,
            });
        }
        self.install_upper_bound(ub)?;
        self.incumbent = Some(assignment);
        Ok(())
    }

    /// The first internal row `assignment` does not satisfy, if any.
    fn unsatisfied_row(&self, assignment: &[bool]) -> Option<u32> {
        (0..self.matrix.num_constraints() as u32)
            .map(ConstraintId)
            .position(|c| {
                let lhs: i64 = self
                    .matrix
                    .row(c)
                    .filter(|(var, _)| assignment[var.0 as usize])
                    .map(|(_, coefficient)| coefficient)
                    .sum();
                if self.matrix.is_equality(c) {
                    lhs != self.matrix.rhs(c)
                } else {
                    lhs < self.matrix.rhs(c)
                }
            })
            .map(|row| row as u32)
    }

    fn install_upper_bound(&mut self, ub: Rational) -> Result<(), MisuseError> {
        if let Some(old) = self.upper_bound
            && ub > old
        {
            return Err(MisuseError::UpperBoundNotTightened {
                current: old,
                requested: ub,
            });
        }
        // The dual prices the clamped objective: it stands as it is unless the
        // new ceiling clamps some coefficient further.
        let before = self.effective_objective();
        self.upper_bound = Some(ub);
        if self.effective_objective() != before {
            self.warm_start_dirty = true;
        }
        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));
        Ok(())
    }

    /// Enable or disable per-iteration dual verification inside `solve()` (after
    /// each EPT step and FOIC pass, plus a final check). The check evaluates the
    /// complete certificate, including derived fixing rows.
    pub fn set_verify_dual_each_iteration(&mut self, enabled: bool) {
        self.record_api_call(TraceRecord::SetVerifyDualEachIteration { enabled });
        self.verify_dual_each_iteration = enabled;
    }

    /// Enable or disable the knapsack step of propagation (§7.2). Default off.
    ///
    /// With it off, bound consistency is the only propagator. No conflict is
    /// lost outright: a row the knapsack would have priced above the threshold
    /// fails bound consistency once theta has fallen far enough to fix its
    /// cheap literals away, so the conflict arrives at a later theta level.
    /// On the corpora measured the step raises few bounds for about a tenth of
    /// the wall time (docs/NOTEBOOK.md, "The knapsack step on the cluster corpora").
    pub fn set_knapsack_propagation(&mut self, enabled: bool) {
        self.record_api_call(TraceRecord::SetKnapsackPropagation { enabled });
        self.knapsack_propagation = enabled;
    }

    /// Learn cutting planes from conflicts that yield no LP direction, in the
    /// restart mode ([`CutMode::Restart`]); see [`set_cut_mode`](Self::set_cut_mode).
    pub fn set_learn_cuts(&mut self, enabled: bool) {
        self.set_cut_mode(if enabled {
            CutMode::Restart
        } else {
            CutMode::Off
        });
    }

    /// When conflict analysis learns cutting planes (§9.5; off by default). A
    /// learned row is valid for every integer solution, so the bound can pass
    /// the LP optimum. In the restart mode each one ends the VAC run, is added
    /// to the model as an internal row and the solve continues from the dual
    /// state it reached. In the other modes the analysis learns it, adds it at
    /// once and takes its direction from it; every intermediate resolvent is
    /// kept, outside the model, when derivations are recorded. Not written to
    /// the API trace. With certificate collection on, the proof log derives
    /// each learned constraint from the model's rows and earlier ones.
    pub fn set_cut_mode(&mut self, mode: CutMode) {
        self.cut_mode = mode;
    }

    /// Whether integer conflict analysis learns a row whose derivation rounds
    /// nothing: no division leaves a remainder on the degree, no saturation
    /// lowers a coefficient, and no learned row is used (on by default). Such
    /// a row is a non-negative combination of the model's rows and bounds, so
    /// the LP implies it; but a later analysis that starts from it can round.
    /// Off, the conflict goes to LP analysis instead. A measurement switch.
    pub fn set_learn_linear_cuts(&mut self, enabled: bool) {
        self.linear_cuts = enabled;
    }

    /// When integer conflict analysis minimizes a resolvent that is a clause,
    /// removing the literals its reasons imply, as MiniSat minimizes learned
    /// clauses (off by default). *Experimental*.
    pub fn set_cut_minimize(&mut self, when: ClauseMinimization) {
        self.cut_minimize = when;
    }

    /// End each `solve()` once `limit` of wall-clock time has passed, as an
    /// exhausted tick budget ends it (`SolveResult::BudgetExhausted`). Not
    /// deterministic: the same call can stop at a different bound. *Tooling*,
    /// for comparing configurations by time on one machine; `None` (the
    /// default) has no limit.
    pub fn set_time_limit(&mut self, limit: Option<Duration>) {
        self.time_limit = limit;
    }

    /// Whether the last `solve()` reached its wall-clock limit.
    pub fn time_limit_reached(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// Whether learned rows propagate after the model's rows and the
    /// propagator groups rather than before them (on by default). The row
    /// learned last still propagates first in the pass that follows it.
    pub fn set_learned_rows_last(&mut self, enabled: bool) {
        self.learned_last = enabled;
    }

    /// Number of rows learned by integer conflict analysis and added to the
    /// model, removed ones included.
    pub fn num_learned_rows(&self) -> usize {
        self.learned_entries
            .iter()
            .filter(|entry| entry.internal.is_some())
            .count()
    }

    /// Public ids of the learned rows still in the model, in the order they
    /// were learned. Read them with [`constraint_term`](Self::constraint_term)
    /// and [`constraint_metadata`](Self::constraint_metadata); each is `≥`.
    pub fn live_learned_rows(&self) -> Vec<ConstraintId> {
        self.learned_entries
            .iter()
            .filter(|entry| entry.live && entry.internal.is_some())
            .map(|entry| entry.public)
            .collect()
    }

    /// The column that learned row `c` defines, if it is a live defining row
    /// of a column a solve added. Such a row is part of the model, not a cut:
    /// without it the column is unconstrained.
    pub fn defined_column(&self, c: ConstraintId) -> Option<VarId> {
        self.learned_entries
            .iter()
            .find(|entry| entry.public == c && entry.live)
            .and_then(|entry| entry.defines.map(|(j, _)| j))
    }

    /// Number of constraints learned by integer conflict analysis, those kept
    /// for the proof only included.
    pub fn num_learned_constraints(&self) -> usize {
        self.learned_entries.len()
    }

    /// Connect `tracer`, replacing any connected before. It is told of each
    /// row learned from now on, with its derivation from rows it knows, and of
    /// each learned row removed (docs/VERIPB.md, "Proof tracing").
    pub fn connect_proof_tracer(&mut self, tracer: Box<dyn ProofTracer>) {
        self.proof_tracer = Some(tracer);
    }

    /// Disconnect the proof tracer, returning it.
    pub fn disconnect_proof_tracer(&mut self) -> Option<Box<dyn ProofTracer>> {
        self.proof_tracer.take()
    }

    /// The row each internal row is to the caller: a public constraint (a
    /// model row or a learned row) or a chain equality of a decomposed one.
    fn internal_row_refs(&self) -> Vec<Option<RowRef>> {
        let mut refs = vec![None; self.matrix.num_constraints()];
        for (public, internal) in self.public_to_internal_constraint.iter().enumerate() {
            let Some(internal) = internal else { continue };
            let constraint = ConstraintId(public as u32);
            refs[internal.0 as usize] = Some(RowRef::Constraint(constraint));
            if let Some(decomposition) = self.decompositions.get(&internal) {
                for (index, chain) in decomposition.chain_constraints.iter().enumerate() {
                    refs[chain.0 as usize] = Some(RowRef::DecompositionChain { constraint, index });
                }
            }
        }
        refs
    }

    fn is_learned(&self, c: ConstraintId) -> bool {
        self.learned_entries.iter().any(|entry| entry.public == c)
    }

    /// Remove the learned rows, because model row `edited` changed or was
    /// decomposed and their derivations cite it as it was. Each becomes
    /// `0 ≥ 0` with multiplier 0, keeping its id; the caller rebuilds the
    /// matrix and the warm start. The rows that define a column stay, since
    /// they follow from no other row, unless they read the slack of a row that
    /// goes: `edited`, a learned row, or a defining row that goes. The column
    /// is then retired, an unused column with objective 0 whose id is not
    /// reused. (Kept, the definition `a·x − t·ℓ ≥ b` of a literal on a dropped
    /// row would still impose `a·x ≥ b`.)
    fn drop_learned_rows(&mut self, edited: ConstraintId) {
        if !self.learned_entries.iter().any(|entry| entry.live) {
            self.learned.forget();
            return;
        }
        // The internal rows that go, by id: `edited` and every learned row
        // that defines no column, then the definitions over those, to a
        // fixpoint.
        let mut gone = vec![false; self.matrix.num_constraints()];
        gone[edited.0 as usize] = true;
        for entry in &self.learned_entries {
            if entry.live
                && entry.defines.is_none()
                && let Some(internal) = entry.internal
            {
                gone[internal.0 as usize] = true;
            }
        }
        let mut drop = vec![false; self.learned_entries.len()];
        loop {
            let mut changed = false;
            for (k, entry) in self.learned_entries.iter().enumerate() {
                if !entry.live || drop[k] {
                    continue;
                }
                let goes = match entry.defines {
                    None => true,
                    Some((_, e)) => gone.get(e.0 as usize).copied().unwrap_or(false),
                };
                if goes {
                    drop[k] = true;
                    if let Some(internal) = entry.internal
                        && !gone[internal.0 as usize]
                    {
                        gone[internal.0 as usize] = true;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for (k, entry) in self.learned_entries.iter_mut().enumerate() {
            if !drop[k] {
                continue;
            }
            entry.live = false;
            // A literal whose slack went is retired; its column stays.
            if let Some((var, _)) = entry.defines {
                self.learned.literals.retire(var);
            }
            match entry.internal {
                Some(internal) => {
                    let equality = self.matrix.is_equality(internal);
                    replace_model_row(
                        &mut self.matrix,
                        &mut self.var_degree,
                        internal,
                        &[],
                        0,
                        equality,
                    );
                    self.csc_dirty = true;
                    self.model_edited_since_solve = true;
                    self.stream_broken |= self.streaming;
                    self.rc.set_rc_slack(internal, ActiveScalar::from(0));
                }
                None => {
                    let b = self.public_box_row[entry.public.0 as usize];
                    if b != NO_BOX_ROW {
                        let b = ConstraintId(b);
                        let equality = self.box_rows.is_equality(b);
                        self.box_rows.replace_row(b, &[], 0, equality);
                    }
                }
            }
            if let Some(tracer) = self.proof_tracer.as_mut() {
                tracer.deleted(entry.public);
            }
        }
        self.learned.forget();
        self.warm_start_dirty = true;
    }

    /// A column added during the solve, which `rc` already holds: the rest
    /// of the model's per-column state takes it in, as `add_variable` would
    /// with objective 0.
    fn absorb_column(&mut self, j: VarId) {
        assert_eq!(j.0 as usize, self.obj.len(), "columns join in order");
        self.obj.push(0);
        if let Some(incumbent) = &mut self.incumbent {
            // Set once its defining rows are in ([`Solver::extend_incumbent`]).
            incumbent.push(false);
        }
        self.var_degree.push(0);
        self.added_column.push(true);
        self.unit_row_for_var.push([NO_ROW; 2]);
        self.csc_dirty = true;
    }

    /// Give the incumbent the value its defining rows force on each column
    /// the solve added.
    fn extend_incumbent(&mut self, columns: &[(usize, VarId)]) {
        if let Some(mut incumbent) = self.incumbent.take() {
            self.define_columns(&mut incumbent, columns.iter().map(|&(_, j)| j));
            self.incumbent = Some(incumbent);
        }
    }

    /// Set each of `columns` in `assignment` to the value its live defining
    /// rows force. A column is a function of the slack of a model row, which
    /// an assignment satisfying that row fixes, so exactly one value
    /// satisfies its definitions; a retired column, in no row, is 0.
    fn define_columns(&self, assignment: &mut [bool], columns: impl IntoIterator<Item = VarId>) {
        let columns: Vec<VarId> = columns.into_iter().collect();
        let mut definitions: HashMap<VarId, Vec<ConstraintId>> =
            columns.iter().map(|&j| (j, Vec::new())).collect();
        for e in self.learned_entries.iter().filter(|e| e.live) {
            if let (Some((j, _)), Some(c)) = (e.defines, e.internal)
                && let Some(rows) = definitions.get_mut(&j)
            {
                rows.push(c);
            }
        }
        for j in columns {
            let rows = &definitions[&j];
            let holds = |assignment: &[bool]| {
                rows.iter().all(|c| {
                    let lhs: i128 = self
                        .matrix
                        .row(*c)
                        .filter(|&(k, _)| assignment[k.0 as usize])
                        .map(|(_, a)| i128::from(a))
                        .sum();
                    lhs >= i128::from(self.matrix.rhs(*c))
                })
            };
            assignment[j.0 as usize] = false;
            if !holds(assignment) {
                assignment[j.0 as usize] = true;
            }
        }
    }

    /// Log the constraints a solve learned, in order, under fresh public ids:
    /// add each row to the model (one added during the run already has its
    /// multiplier; one learned to restart with gets multiplier 0), keep each
    /// proof-only constraint outside it, and tell the proof tracer, which
    /// hears of each added column (`columns`, by the index of the first row
    /// after it) before the rows that mention it.
    fn log_learned(&mut self, pending: Vec<PendingRow>, columns: &[(usize, VarId)]) {
        let first = self.learned_entries.len();
        // The matrix's rows before the first the solve added.
        let mut rows_seen = self.matrix.num_constraints()
            - pending
                .iter()
                .filter(|p| matches!(p.placement, Placement::Row(_)))
                .count();
        for PendingRow {
            row,
            derivation,
            placement,
            defines,
        } in pending
        {
            let public = ConstraintId(self.public_to_internal_constraint.len() as u32);
            let internal = match placement {
                Placement::ProofOnly => {
                    self.public_to_internal_constraint.push(None);
                    self.public_box_row
                        .push(self.box_rows.num_constraints() as u32);
                    self.box_rows.push_row(&[], 0, false);
                    None
                }
                Placement::Row(c) => {
                    // Already in the matrix, from the solve's.
                    debug_assert!(row.is_none(), "the matrix holds the row");
                    debug_assert_eq!(c.0 as usize, rows_seen, "rows join in order");
                    rows_seen += 1;
                    self.public_to_internal_constraint.push(Some(c));
                    self.public_box_row.push(NO_BOX_ROW);
                    self.count_model_row(c);
                    Some(c)
                }
                Placement::Restart => {
                    let row = row.expect("a row added after the solve has terms");
                    self.rc.push_constraint();
                    let id = self.push_model_row(&row.terms, row.rhs, false);
                    if let Some(stream) = self.proof_stream.as_mut() {
                        stream.bind_row(self.learned_entries.len(), id);
                    }
                    self.public_to_internal_constraint.push(Some(id));
                    self.public_box_row.push(NO_BOX_ROW);
                    Some(id)
                }
            };
            self.learned_entries.push(LearnedEntry {
                internal,
                public,
                derivation,
                live: true,
                defines,
            });
        }
        if self.proof_tracer.is_none()
            || (first == self.learned_entries.len() && columns.is_empty())
        {
            return;
        }
        let mut columns = columns.iter().peekable();
        let refs = self.internal_row_refs();
        let publics: Vec<ConstraintId> = self.learned_entries.iter().map(|e| e.public).collect();
        for index in first..self.learned_entries.len() {
            // The columns added before this constraint was learned.
            while let Some(&(_, j)) = columns.next_if(|&&(at, _)| at <= index - first) {
                if let Some(tracer) = self.proof_tracer.as_mut() {
                    tracer.variable_added(j);
                }
            }
            let entry = &self.learned_entries[index];
            let derivation = entry
                .derivation
                .as_ref()
                .expect("recorded while a tracer is connected")
                .map_rows(|c| match c {
                    CutRow::Row(c) => refs[c.0 as usize].expect("every cited row has a public id"),
                    CutRow::Learned(k) => RowRef::Constraint(publics[k]),
                });
            let (terms, rhs) = self.learned_terms(entry);
            let public = entry.public;
            let row = LearnedConstraint {
                id: public,
                stated: entry.internal.is_some(),
                terms: &terms,
                rhs,
                derivation: &derivation,
            };
            if let Some(tracer) = self.proof_tracer.as_mut() {
                tracer.learned(&row);
            }
        }
        for &(_, j) in columns {
            if let Some(tracer) = self.proof_tracer.as_mut() {
                tracer.variable_added(j);
            }
        }
    }

    /// The terms and right-hand side of a learned constraint.
    fn learned_terms(&self, entry: &LearnedEntry) -> (Vec<(VarId, i64)>, i64) {
        let (rows, c) = match entry.internal {
            Some(c) => (&self.matrix, c),
            None => {
                let b = self.public_box_row[entry.public.0 as usize];
                assert_ne!(b, NO_BOX_ROW, "a proof-only constraint keeps its row");
                (&self.box_rows, ConstraintId(b))
            }
        };
        (rows.row(c).collect(), rows.rhs(c))
    }

    /// Enable or disable guided replay (enabled by default). Replay reruns the
    /// propagator calls that were productive in the previous iteration before
    /// ordinary queue-driven propagation; with it off, each iteration
    /// propagates from the queues alone. The fixpoint is the same, but the
    /// order it is reached in, and so the conflict found, can differ.
    ///
    /// Measurement switch, not part of the replayable API surface, for the
    /// same reason as [`set_knapsack_propagation`](Self::set_knapsack_propagation).
    pub fn set_replay(&mut self, enabled: bool) {
        self.replay = enabled;
    }

    /// Keep the trail across a step and retract only what the step
    /// invalidates (default on). Off, every step rolls back to the seeds and
    /// replays (*Ablation*).
    pub fn set_retract(&mut self, enabled: bool) {
        self.retract = enabled;
    }

    /// Enable or disable skipping the rows known quiet at the start of a
    /// propagation pass (§7.2). Default on. Off, every row is scheduled every
    /// pass, which moves rows earlier in the queue and so can change the
    /// trajectory; debug builds then check that each row called quiet
    /// deduces nothing when it runs.
    ///
    /// Measurement switch, not part of the replayable API surface, for the
    /// same reason as [`set_knapsack_propagation`](Self::set_knapsack_propagation).
    pub fn set_quiet_rows(&mut self, enabled: bool) {
        self.quiet_rows = enabled;
    }

    /// The seed of the varied queue order, in which the rows a propagation
    /// pass starts with are shuffled within each queue level; `None` keeps
    /// the scan's ascending row order in every pass. The default is
    /// `Some(DEFAULT_QUEUE_SEED)`, used once the restarts stall (see
    /// [`set_queue_vary_on_stall`](Self::set_queue_vary_on_stall)). The same
    /// seed gives the same trajectory. Different seeds reach different VAC
    /// fixpoints, so the spread of bounds over seeds says how much the queue
    /// order alone moves an instance (docs/BOUND_QUALITY.md §8.5).
    ///
    /// Not part of the replayable API surface, for the same reason as
    /// [`set_knapsack_propagation`](Self::set_knapsack_propagation).
    pub fn set_queue_seed(&mut self, seed: Option<u64>) {
        self.queue_seed = seed;
    }

    /// With a queue seed, take a random pending instance of the lowest queue
    /// level at every pop instead of shuffling each pass once
    /// (docs/BOUND_QUALITY.md §8.5). No effect without a seed. Measurement switch.
    pub fn set_queue_random_pick(&mut self, enabled: bool) {
        self.queue_random_pick = enabled;
    }

    /// With a queue seed, choose pass by pass between the default queue
    /// order and the varied one (shuffled, or random picks with
    /// [`set_queue_random_pick`](Self::set_queue_random_pick)), greedily by
    /// the bound each has gained per tick (docs/BOUND_QUALITY.md §8.5). No effect
    /// without a seed. Measurement switch.
    pub fn set_queue_adaptive(&mut self, enabled: bool) {
        self.queue_adaptive = enabled;
    }

    /// With a queue seed, run in the default queue order until the restarts
    /// would end the solve, then restart once more and run in the varied
    /// order from then on (docs/BOUND_QUALITY.md §8.5). On by default; off, every
    /// pass runs in the varied order. Needs restarts. No effect without a
    /// seed.
    /// Directions from the Farkas certificate of the LP restricted at a
    /// theta level's fixpoint or at a stall ([`OracleOptions`]). The default
    /// HiGHS backend needs the cargo feature `highs` and does nothing without
    /// it; the least-squares backend needs no feature.
    pub fn set_oracle(&mut self, oracle: OracleOptions) {
        self.oracle = oracle;
    }

    pub fn set_queue_vary_on_stall(&mut self, enabled: bool) {
        self.queue_vary_on_stall = enabled;
    }

    /// Add up to `n` slack-threshold columns, with their defining rows,
    /// during each solve ([`PropagationOptions::test_columns`]). *Tooling*.
    /// Like [`Solver::set_cut_mode`] it is not recorded in an API trace,
    /// though the columns take `VarId`s as learned rows take constraint ids:
    /// a trace replays to the same ids under the same settings.
    pub fn set_test_columns(&mut self, n: u32) {
        self.test_columns = n;
    }

    /// End each solve before the first pass after `n` VAC iterations, as the
    /// tick budget does (`ScheduleOptions::iteration_budget`); `None` sets no
    /// limit. Tooling: for comparing configurations at an equal iteration
    /// count. Not recorded in an API trace.
    pub fn set_iteration_budget(&mut self, n: Option<u64>) {
        self.iteration_budget = n;
    }

    /// In cutting-planes analysis during a solve, replace a reason's term on
    /// a slack under its `≤` side's allowance by a literal on the slack, a
    /// column the solve adds with its defining rows
    /// ([`PropagationOptions::slack_literals`]). *Experimental*, off by
    /// default; not recorded in an API trace, like [`Solver::set_cut_mode`].
    pub fn set_slack_literals(&mut self, enabled: bool) {
        self.slack_literals = enabled;
    }

    /// Keep a blocked chain of literals blocked for the rest of the solve
    /// ([`PropagationOptions::persistent_chain_blocks`]). *Experimental*, off
    /// by default; not recorded in an API trace.
    pub fn set_persistent_chain_blocks(&mut self, enabled: bool) {
        self.persistent_chain_blocks = enabled;
    }

    /// Enable or disable pure-LP mode: solve the raw LP relaxation with no
    /// reduced-cost fixing and no bound-consistency forcing, so δ_∅ is an exact
    /// LP-dual bound (`≤ LP_opt`).
    pub fn set_pure_lp(&mut self, enabled: bool) {
        self.record_api_call(TraceRecord::SetPureLp { enabled });
        self.pure_lp = enabled;
    }

    /// Set the geometric floor for the permanent constraint fold behind the wall
    /// (§2.2): the working matrix is refolded once the crisp closure reaches `2×`
    /// the last-folded size but never below `fold_min` members. `usize::MAX`
    /// disables folding entirely (the propagation gather runs on the full,
    /// unfolded matrix) — used by the fold differential test and as a tuning knob.
    /// Defaults to [`DEFAULT_FOLD_MIN`].
    pub fn set_fold_min(&mut self, fold_min: usize) {
        self.record_api_call(TraceRecord::SetFoldMin { value: fold_min });
        self.fold_min = fold_min;
    }

    /// Set the convergence tolerance. The VAC loop stops once the
    /// variable-fixing threshold theta falls to it, and once a whole theta level
    /// gains no more bound than it.
    ///
    /// Defaults to [`DEFAULT_TOLERANCE`] (`2^-20`). The bound is consumed as
    /// `ceil(delta_zero)`, so a tolerance well below 1 costs nothing a caller
    /// can observe while keeping the solver from chasing increments it cannot
    /// represent. Raising it stops sooner and weakens the bound; lowering it
    /// runs longer for less. A negative value is treated as zero.
    ///
    /// The bound stays a valid lower bound at any tolerance: stopping early
    /// only forgoes improvement, it never overstates.
    pub fn set_tolerance(&mut self, tolerance: Rational) {
        self.record_api_call(TraceRecord::SetTolerance {
            value: tolerance.to_string(),
        });
        self.tolerance = tolerance;
    }

    /// The convergence tolerance in force.
    pub fn tolerance(&self) -> Rational {
        self.tolerance
    }

    /// Set the factor the variable-fixing threshold theta falls by when a
    /// level fixes nothing new: the next level is at the smaller of
    /// `theta / divisor` and the largest reduced cost below theta.
    ///
    /// Defaults to [`DEFAULT_THETA_DIVISOR`] (2). A larger divisor visits fewer
    /// levels, each with a coarser threshold. Values below 2 are read as 2.
    /// Prefer powers of two: with the dyadic backend any other divisor leaves
    /// theta to the reduced-cost jump whenever the quotient is not
    /// representable. The bound stays valid at any divisor.
    pub fn set_theta_divisor(&mut self, divisor: i64) {
        self.record_api_call(TraceRecord::SetThetaDivisor { value: divisor });
        self.theta_divisor = divisor;
    }

    /// The theta divisor in force.
    pub fn theta_divisor(&self) -> i64 {
        self.theta_divisor
    }

    /// Whether lowering theta patches the seed base from columns bucketed by
    /// reduced-cost magnitude (the default) or rebuilds it from every column.
    /// Same levels and steps either way. Measurement switch; not written to
    /// the API trace.
    ///
    /// *Ablation*: `--no-theta-buckets`. docs/ALGORITHM.md §6.3, "Lowering θ".
    pub fn set_theta_buckets(&mut self, enabled: bool) {
        self.theta_buckets = enabled;
    }

    /// Set whether the theta schedule is rerun from its initial level once a
    /// run of it ends; `None` runs it once.
    ///
    /// Lowering theta leaves the coarse levels behind, but the dual moves made
    /// at the fine levels can open new progress at the coarse ones. With a
    /// restart, a run that raised the bound by more than
    /// [`RestartOptions::min_gain`] (by default the convergence tolerance) is
    /// followed by another from the top. A restarted run that has used
    /// [`RestartOptions::budget_percent`] of the ticks spent before it without
    /// raising the bound ends the solve, and so does reaching
    /// [`RestartOptions::max_ratio`] times the ticks of the first run.
    ///
    /// Defaults to [`DEFAULT_RESTART`]. The bound stays valid either way: a
    /// restart only continues from the dual state the previous run left.
    pub fn set_restart(&mut self, restart: Option<RestartOptions>) {
        self.record_api_call(TraceRecord::SetRestart {
            enabled: restart.is_some(),
            min_gain: restart.and_then(|r| r.min_gain).map(|g| g.to_string()),
            budget_percent: restart.map_or(0, |r| r.budget_percent),
            max_ratio: restart.and_then(|r| r.max_ratio),
        });
        self.restart = restart;
    }

    /// Perturbation on stall ([`crate::vac::PerturbOptions`]): where the
    /// restarts would end the solve, move the dual solution off its fixpoint
    /// by a step that may lower the bound and run again, reporting the best
    /// dual solution reached. Needs restarts. Off by default.
    pub fn set_perturb(&mut self, perturb: Option<crate::vac::PerturbOptions>) {
        self.perturb = perturb;
    }

    /// How far F∅IC runs before the main loop ([`crate::vac::FoicOptions`]).
    /// *Experimental*; the default runs it to its fixpoint. Not recorded in
    /// an API trace.
    pub fn set_foic(&mut self, foic: crate::vac::FoicOptions) {
        self.foic = foic;
    }

    /// The restart policy in force.
    pub fn restart(&self) -> Option<RestartOptions> {
        self.restart
    }

    /// Enable or disable collection of per-fixing dual certificates during
    /// `solve()`, for export via [`certificate_groups`](Self::certificate_groups).
    /// Collection is cheap (one multiplier snapshot per fixing event) and
    /// independent of [`set_verify_dual_each_iteration`](Self::set_verify_dual_each_iteration),
    /// which collects anyway in order to re-check at termination.
    ///
    /// Set this before the first `solve()`, and leave it set: the accumulated
    /// certificate has no way to fill in a solve that ran without it, so
    /// [`write_prooflog`](Self::write_prooflog) declines afterwards.
    pub fn set_collect_certificate(&mut self, enabled: bool) {
        self.record_api_call(TraceRecord::SetCollectCertificate { enabled });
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
        match self.public_to_internal_constraint.get(index)? {
            Some(internal) => {
                if internal.0 as usize >= group.num_multipliers() {
                    return None;
                }
                Some(group.multiplier(internal.0 as usize))
            }
            None => self
                .public_unit_constraint
                .get(&(index as u32))
                .and_then(|&(var, value)| group.unit_multiplier_for(var, value)),
        }
    }

    /// Multiplier for one internal chain-equality row created by
    /// [`decompose_slack`](Self::decompose_slack), from a reduced-cost
    /// certificate group.
    ///
    /// The public constraint identifies the decomposition and `chain_index`
    /// follows the order of its excess variables. A group retained from before
    /// the decomposition prices the new chain row at zero.
    pub fn certificate_group_decomposition_chain_multiplier(
        &self,
        group_index: usize,
        constraint: ConstraintId,
        chain_index: usize,
    ) -> Option<Rational> {
        let group = self.certificate.get(group_index)?;
        let internal = self
            .public_to_internal_constraint
            .get(constraint.0 as usize)??;
        let chain = *self
            .decompositions
            .get(&internal)?
            .chain_constraints
            .get(chain_index)?;
        Some(group.multiplier(chain.0 as usize))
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

    /// A constant the caller keeps outside the model's objective, such as a
    /// weighted CSP's arity-0 cost. [`write_prooflog`](Self::write_prooflog)
    /// writes it as the OPB objective's constant term and adds it to the bound
    /// the conclusion states, so the certified bound is the one the caller
    /// reports. Nothing else uses it: [`lower_bound`](Self::lower_bound) and
    /// the upper bound stay in the model's objective. Not written to the API
    /// trace.
    pub fn set_objective_offset(&mut self, offset: i64) {
        self.objective_offset = offset;
    }

    /// Write an OPB 0/1 ILP (`opb`) and a VeriPB proof (`pbp`) of the lower
    /// bound the solver currently reports, certifying every reduced-cost fixing
    /// behind it.
    ///
    /// **This exists to be checked, not to be consumed.** It is public so the
    /// API fuzzer (`tools/api-fuzz`) can use an external proof checker as its
    /// soundness oracle without reimplementing the solver's dual bookkeeping;
    /// it is also useful when debugging the solver itself. Callers are not
    /// expected to consume the proofs a solve produces, and the emitter is not
    /// held to a stability contract for that purpose. See `docs/VERIPB.md` for the
    /// proof conventions and `docs/FUZZING.md` for how the fuzzer drives this.
    ///
    /// A sequence of incremental solves is certified by **one** proof, of the
    /// bound the sequence ends on: the fixing ledger and its certificate
    /// accumulate across solves, so this describes the whole sequence rather
    /// than the last `solve()` alone.
    ///
    /// Requires [`set_collect_certificate(true)`](Self::set_collect_certificate)
    /// before the first `solve()` whose fixings the proof must certify: without
    /// it, `certificate` and `bc_forced_log` are empty and rc-fixed literals
    /// sitting in the converged closure would be emitted as plain `rup` units
    /// that VeriPB cannot actually replay. Collection is all-or-nothing — a
    /// solve that ran without it leaves a permanent gap, since a later solve
    /// records only its own facts. Returns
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
        if self.model_edited_since_solve {
            return Err(ProofLogError::ModelEditedSinceSolve);
        }
        // A removed row is `0 ≥ 0` and needs no derivation.
        let learned_rows: Vec<_> = self
            .learned_entries
            .iter()
            .map(|entry| self.learned_terms(entry))
            .collect();
        let learned: Option<Vec<LoggedRow<'_>>> = self
            .learned_entries
            .iter()
            .zip(&learned_rows)
            .map(|(entry, (terms, rhs))| {
                let derivation = match (&entry.derivation, entry.live) {
                    (_, false) => None,
                    (Some(d), true) => Some(d),
                    (None, true) => return None,
                };
                Some(LoggedRow {
                    row: entry.internal,
                    terms,
                    rhs: *rhs,
                    derivation,
                })
            })
            .collect();
        let Some(learned) = learned else {
            return Err(ProofLogError::CertificateNotCollected);
        };
        if !self.certificate_complete {
            return Err(ProofLogError::CertificateNotCollected);
        }

        let goal = self.proof_goal()?;
        let effective_obj = self.effective_objective();
        let var_index = build_csc(&self.matrix, self.obj.len());
        let problem = Problem {
            matrix: &self.matrix,
            var_index: &var_index,
            obj: &self.obj,
            var_names: &self.var_names,
        };
        Ok(emit_prooflog(
            &problem,
            &self.obj,
            self.objective_offset,
            &effective_obj,
            self.upper_bound,
            self.incumbent.as_deref(),
            &self.rc,
            &self.certificate,
            &self.bc_forced_log,
            &learned,
            goal,
            opb,
            pbp,
        )?)
    }

    /// Write the proof as the solves go: the model to `opb` now, and to `pbp`
    /// the header now, then each learned row, bound-consistency literal and
    /// group of reduced-cost fixings as the solves make them, and the final
    /// bound at [`finish_proof`](Self::finish_proof). The solver then keeps
    /// none of them, so the memory the proof costs does not grow with the
    /// number of fixings; [`write_prooflog`](Self::write_prooflog) needs them
    /// all stored until the end.
    ///
    /// Call it once the model is built, before the first `solve()` that fixes
    /// variables or learns rows. The model must not change afterwards: rows,
    /// columns or the fixing ledger edited while streaming make
    /// [`finish_proof`](Self::finish_proof) refuse. The upper bound may be
    /// tightened between solves; each new one gets its own cutoff.
    ///
    /// Streaming does not change the solve: its trajectory, ticks and bound
    /// are those of a solve without a proof.
    pub fn stream_proof(
        &mut self,
        opb: &mut dyn Write,
        pbp: Box<dyn Write>,
    ) -> Result<(), ProofLogError> {
        if self.streaming || !self.learned_entries.is_empty() || !self.fixed_literals.is_empty() {
            return Err(ProofLogError::StreamAfterSolve);
        }
        if self.last_result == SolveResult::InvalidModel {
            return Err(ProofLogError::InvalidModel);
        }
        let derived = vec![false; self.matrix.num_constraints()];
        crate::prooflog::write_opb(
            opb,
            &self.obj,
            self.objective_offset,
            &self.matrix,
            &derived,
        )
        .map_err(|e| ProofLogError::Emit(e.into()))?;
        let mut stream = ProofStream::new(pbp, self.obj.len(), &self.matrix, &derived)
            .map_err(|e| ProofLogError::Emit(e.into()))?;
        stream.cutoff(self.upper_bound, self.incumbent.as_deref(), &self.obj);
        self.proof_stream = Some(Box::new(stream));
        self.streaming = true;
        self.stream_broken = false;
        Ok(())
    }

    /// Finish the proof [`stream_proof`](Self::stream_proof) opened: the
    /// final bound of the last solve (or the refutation of an infeasible
    /// one), the conclusion, and a flush. Refuses as
    /// [`write_prooflog`](Self::write_prooflog) does, and when the model was
    /// edited while streaming.
    pub fn finish_proof(&mut self) -> Result<ProofSummary, ProofLogError> {
        let stream = self.proof_stream.take().ok_or(ProofLogError::NoStream)?;
        if self.stream_broken {
            return Err(ProofLogError::ModelEditedWhileStreaming);
        }
        let goal = self.proof_goal()?;
        let effective_obj = self.effective_objective();
        Ok(stream.finish(
            &self.matrix,
            self.objective_offset,
            &self.obj,
            &effective_obj,
            self.upper_bound,
            &self.rc,
            goal,
        )?)
    }

    /// What the proof of the last solve certifies: its bound, or the
    /// infeasibility it found.
    fn proof_goal(&self) -> Result<ProofGoal<'_>, ProofLogError> {
        if self.last_result == SolveResult::InvalidModel {
            return Err(ProofLogError::InvalidModel);
        }
        if self.model_edited_since_solve {
            return Err(ProofLogError::ModelEditedSinceSolve);
        }
        // Infeasible instances have no lower bound to certify, only a refutation.
        // A bound-consistency conflict is a unit-propagation proof VeriPB's RUP
        // faithfully replays (RUP ⊇ our BC). An elementary-projection (LP/Farkas)
        // conflict is not `rup`-replayable, but its dual-ray is a single-`pol`
        // cutting-planes refutation — emit that and let VeriPB check it. Declining
        // would only mask a bug on that path (see docs/VERIPB.md, Engineering
        // Principles). The ray is captured at the conflict; if the source is an
        // LP conflict but no ray was recorded, the provenance is missing and a
        // faithful proof cannot be rendered, so decline rather than emit a wrong
        // one.
        // A bound past the objective's range over the box is refuted by the
        // derived bound itself.
        let past_box = self.last_infeasibility_source == Some(InfeasibilitySource::ObjectiveBox);
        if self.last_result == SolveResult::Infeasible && !past_box {
            let farkas_ray = match self.last_infeasibility_source {
                Some(InfeasibilitySource::BoundConsistency) => None,
                Some(InfeasibilitySource::ElementaryProjection) => {
                    match self.farkas_ray.as_deref() {
                        Some(ray) => Some(ray),
                        None => return Err(ProofLogError::Infeasible),
                    }
                }
                Some(InfeasibilitySource::ObjectiveBox) | None => {
                    return Err(ProofLogError::Infeasible);
                }
            };
            return Ok(ProofGoal::Infeasible { farkas_ray });
        }
        // The emitter owns the whole final-bound reconstruction: it picks the
        // floored form (never over-folds) or, for an integer bound δ_∅ > LP_opt,
        // the form that folds the converged BC-forced closure, emits it, and lets
        // VeriPB verify. We pass the full converged closure and the reported bound;
        // there is no separate certifiability precheck here.
        Ok(ProofGoal::Bound {
            final_bound: self.lower_bound(),
            bc_closure: &self.bc_closure,
            refute: past_box,
        })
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
    /// Recognized box-bound rows always report zero: they never enter the
    /// matrix, so no dual mass can live on them. The column price
    /// `c_j − Σ_i y_i A_ij` that a complete certificate places on the
    /// `[0, 1]` bounds is determined by the row duals and the true
    /// objective, so the client reconstructs it exactly on its side of the
    /// interface (where the true, unclamped objective lives and the
    /// arithmetic is wide enough for weight×denominator products).
    pub fn dual_multiplier(&self, constraint: ConstraintId) -> Rational {
        let index = constraint.0 as usize;
        match self.public_to_internal_constraint.at(index) {
            Some(internal) => to_r(self.rc.rc_slack(internal)),
            // Certificate-only unit row, or a recognized box row (no unit
            // metadata): box rows never enter the matrix, so no dual mass
            // can live on them.
            None => match self.public_unit_constraint.get(&(index as u32)).copied() {
                Some((var, value)) if self.rc.fixed_value(var) == Some(value) => to_r(
                    self.rc
                        .unit_multiplier(var)
                        .expect("unit row has a live multiplier"),
                ),
                _ => Rational::from(0),
            },
        }
    }

    /// Dual multipliers of the internal chain-equality rows created by
    /// [`decompose_slack`](Self::decompose_slack) for constraint `c_id`, in the
    /// order of its excess variables (chain `k` couples order variables `k` and
    /// `k+1` through excess variable `k`). Empty when the constraint was never
    /// decomposed.
    ///
    /// These free equality multipliers are the only part of the pure-LP dual a
    /// client cannot reconstruct from the exported row multipliers and reduced
    /// costs: an excess variable pinned at a `[0, 1]` bound has an exported
    /// reduced cost of zero while its chain multiplier is nonzero, so nothing
    /// the client can see carries that price. The solver holds the true value,
    /// so it exports it here rather than leaving the client to recover it.
    pub fn decomposition_chain_multipliers(&self, c_id: ConstraintId) -> Vec<Rational> {
        let Some(internal_c) = self.public_to_internal_constraint.at(c_id.0 as usize) else {
            return Vec::new();
        };
        match self.decompositions.get(&internal_c) {
            Some(decomposition) => decomposition
                .chain_constraints
                .iter()
                .map(|&chain| to_r(self.rc.rc_slack(chain)))
                .collect(),
            None => Vec::new(),
        }
    }

    /// Number of internal chain equalities owned by a public decomposed row.
    pub fn decomposition_num_chain_constraints(&self, c_id: ConstraintId) -> usize {
        self.public_to_internal_constraint
            .get(c_id.0 as usize)
            .flatten()
            .and_then(|internal| self.decompositions.get(&internal))
            .map_or(0, |decomposition| decomposition.chain_constraints.len())
    }

    /// Current dual multiplier for one internal chain equality.
    pub fn decomposition_chain_multiplier(
        &self,
        c_id: ConstraintId,
        chain_index: usize,
    ) -> Option<Rational> {
        let internal = self.public_to_internal_constraint.get(c_id.0 as usize)??;
        let chain = *self
            .decompositions
            .get(&internal)?
            .chain_constraints
            .get(chain_index)?;
        Some(to_r(self.rc.rc_slack(chain)))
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
    /// negative. When the exact difference does not fit `Ratio<i64>` it is
    /// rounded down, which keeps it a lower bound.
    pub fn lower_bound(&self) -> Rational {
        add_rounding_down(to_r(self.rc.delta_zero()), self.objective_sum_negative())
    }

    /// Whether [`lower_bound`](Self::lower_bound) is the exact value of the
    /// dual the solver holds. It is not after an update of `δ_∅` was rounded
    /// down (`ReducedCosts::bound_plus`), or when removing the objective shift
    /// was: the dual then proves a higher bound than the one reported.
    pub fn bound_is_exact(&self) -> bool {
        self.rc.bound_loss().is_some_and(num_traits::Zero::is_zero)
            && checked_add_wide(to_r(self.rc.delta_zero()), self.objective_sum_negative()).is_some()
    }

    /// How the most recent solve established infeasibility, or `None` if it did
    /// not report infeasibility. Distinguishes a bound-consistency conflict (a
    /// `rup` refutation) from an elementary-projection / LP conflict (a Farkas
    /// `pol` refutation).
    pub fn infeasibility_source(&self) -> Option<InfeasibilitySource> {
        self.last_infeasibility_source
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
        match self.public_to_internal_constraint.at(index) {
            Some(internal) => (self.matrix.rhs(internal), self.matrix.is_equality(internal)),
            None => match self.box_row(constraint) {
                Some(b) => (self.box_rows.rhs(b), self.box_rows.is_equality(b)),
                None => {
                    let (_, value) = self
                        .public_unit_constraint
                        .get(&(index as u32))
                        .copied()
                        .expect("certificate-only row has unit metadata");
                    (i64::from(value), false)
                }
            },
        }
    }

    /// Number of stored terms in a public row.
    pub fn constraint_num_terms(&self, constraint: ConstraintId) -> usize {
        let index = constraint.0 as usize;
        match self.public_to_internal_constraint.at(index) {
            Some(internal) => self.matrix.row_len(internal),
            None => match self.box_row(constraint) {
                Some(b) => self.box_rows.row_len(b),
                None => {
                    self.public_unit_constraint
                        .get(&(index as u32))
                        .copied()
                        .expect("certificate-only row has unit metadata");
                    1
                }
            },
        }
    }

    /// A stored term in a public row.
    pub fn constraint_term(&self, constraint: ConstraintId, index: usize) -> (VarId, i64) {
        let constraint_index = constraint.0 as usize;
        match self.public_to_internal_constraint.at(constraint_index) {
            Some(internal) => self
                .matrix
                .row_entry(internal, index)
                .expect("term index in range"),
            None => match self.box_row(constraint) {
                Some(b) => self
                    .box_rows
                    .row_entry(b, index)
                    .expect("term index in range"),
                None => {
                    assert_eq!(index, 0, "unit rows contain exactly one term");
                    let (var, value) = self
                        .public_unit_constraint
                        .get(&(constraint_index as u32))
                        .copied()
                        .expect("certificate-only row has unit metadata");
                    (var, if value { 1 } else { -1 })
                }
            },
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
    ) -> Result<(Vec<VarId>, Vec<VarId>), MisuseError> {
        if c_id.0 as usize >= self.public_to_internal_constraint.len() {
            return Err(MisuseError::UnknownConstraint { constraint: c_id });
        }
        let first_var = self.obj.len() as u32;
        self.record_api_call(TraceRecord::DecomposeSlack {
            constraint: c_id.into(),
            n,
            order_vars: (first_var..first_var + n).collect(),
            excess_vars: (first_var + n..first_var + n + n.saturating_sub(1)).collect(),
            order_aliases: Vec::new(),
            excess_aliases: Vec::new(),
        });
        {
            let Some(internal_c) = self.public_to_internal_constraint.at(c_id.0 as usize) else {
                return Err(MisuseError::RowNotDecomposable {
                    constraint: c_id,
                    reason: "it is a derived unit row or an ignored box row",
                });
            };
            if self.is_learned(c_id) {
                return Err(MisuseError::RowNotDecomposable {
                    constraint: c_id,
                    reason: "it is a learned row",
                });
            }
            if self.matrix.is_equality(internal_c) {
                return Err(MisuseError::RowNotDecomposable {
                    constraint: c_id,
                    reason: "it is an equality constraint",
                });
            }
            if self.decompositions.contains_key(&internal_c) {
                return Err(MisuseError::RowNotDecomposable {
                    constraint: c_id,
                    reason: "it is already decomposed",
                });
            }
            let max_slack = (self
                .matrix
                .row(internal_c)
                .map(|(_, c)| c.max(0))
                .sum::<i64>()
                - self.matrix.rhs(internal_c))
            .max(0) as u32;
            if n < max_slack {
                return Err(MisuseError::InvalidDecomposition {
                    constraint: c_id,
                    n,
                    min_slack: max_slack,
                });
            }
        }

        let internal_c = self
            .public_to_internal_constraint
            .at(c_id.0 as usize)
            .expect("cannot decompose a derived unit row");
        let old_rc_slack = self.rc.rc_slack(internal_c);

        // Allocate order + excess variables.
        // `decompose_slack` is one public API action. Suppress the nested
        // `add_variable` records or replay would allocate every variable twice.
        self.api_trace_suppression_depth += 1;
        let mut order_vars = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let v = self
                .add_variable(0)
                .expect("internal add_variable(0) cannot violate a precondition");
            order_vars.push(v);
        }
        let mut excess_vars = Vec::with_capacity((n as usize).saturating_sub(1));
        for _ in 0..n.saturating_sub(1) {
            let v = self
                .add_variable(0)
                .expect("internal add_variable(0) cannot violate a precondition");
            excess_vars.push(v);
        }
        self.api_trace_suppression_depth -= 1;

        // Extend the incumbent over the new columns. The row's slack under the
        // incumbent decides them: `s` order variables are 1, and the excess
        // variable that closes the chain at `s` is 1. `s` lies in `0..=n`
        // because the incumbent satisfies the row and `n` covers its maximum
        // slack, so this always extends rather than failing.
        if let Some(incumbent) = &self.incumbent {
            let slack: i64 = self
                .matrix
                .row(internal_c)
                .filter(|(var, _)| incumbent[var.0 as usize])
                .map(|(_, coefficient)| coefficient)
                .sum::<i64>()
                - self.matrix.rhs(internal_c);
            let incumbent = self.incumbent.as_mut().expect("checked just above");
            for (index, var) in order_vars.iter().enumerate() {
                incumbent[var.0 as usize] = (index as i64) < slack;
            }
            for (index, var) in excess_vars.iter().enumerate() {
                incumbent[var.0 as usize] = index as i64 + 1 == slack;
            }
        }

        // The fixings stay, with their unit rows, multipliers and
        // certificates: what follows from the row follows from the new
        // equality's `≥` half. Propagation on it forces the same literals, and
        // in a combination that gives it multiplier `y` each order variable
        // costs `y ≥ 0`, so dropping it loses nothing. Learned rows are the
        // exception. Their derivations cite the row as it was, so they go,
        // and with them the fixings that may rest on them, as in
        // `modify_constraint`.
        if self.learned_entries.iter().any(|entry| entry.live) {
            self.invalidate_fixing_ledger();
        }
        self.drop_learned_rows(internal_c);

        // Modify original constraint: becomes equality, order vars replace slack.
        {
            let mut terms: Vec<_> = self.matrix.row(internal_c).collect();
            terms.extend(order_vars.iter().map(|&ov| (ov, -1)));
            let rhs = self.matrix.rhs(internal_c);
            self.set_model_row(internal_c, &terms, rhs, true);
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
            let chain_id = self.push_model_row(terms, 0, true);
            chain_constraints.push(chain_id);
            self.rc.push_constraint();
        }

        // Record decomposition.
        self.decompositions.insert(
            internal_c,
            Decomposition {
                order_vars: order_vars.clone(),
                excess_vars: excess_vars.clone(),
                chain_constraints,
            },
        );

        // The row keeps its multiplier `y`, now that of the equality: δ_∅ and
        // the reduced costs of the row's own variables include it. Each order
        // variable is in the row with coefficient -1, so it takes the slack's
        // whole reduced cost. The chain rows start at 0, and so do the excess
        // variables.
        for &ov in &order_vars {
            self.rc.set_signed(ov, -old_rc_slack);
        }

        Ok((order_vars, excess_vars))
    }

    /// Replace coefficients/RHS/type of constraint `c_id`.
    /// Reverts any decomposition. Best-effort warm start (keeps existing dual).
    ///
    /// As in [`add_constraint`](Self::add_constraint), `terms` must name each
    /// variable at most once.
    ///
    /// An ignored box row keeps working here: while the new content is still
    /// implied by the implicit `[0, 1]` box only its stored metadata changes,
    /// and tightening it past the box materializes it as an ordinary model
    /// row. (A model row modified INTO implied-box form stays a model row —
    /// vacuous but valid.)
    /// Replace the terms, RHS, and equality flag of an existing public row.
    ///
    /// # Errors
    /// [`MisuseError::UnknownConstraint`] for an out-of-range ID,
    /// [`MisuseError::NotModifiable`] for a derived unit row, or
    /// [`MisuseError::UnknownVariable`] / [`MisuseError::RepeatedTerm`] /
    /// [`MisuseError::AddedColumn`] for bad terms.
    pub fn modify_constraint(
        &mut self,
        c_id: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> Result<(), MisuseError> {
        let index = c_id.0 as usize;
        if index >= self.public_to_internal_constraint.len() {
            return Err(MisuseError::UnknownConstraint { constraint: c_id });
        }
        self.validate_terms(terms).map_err(|error| match error {
            MisuseError::RepeatedTerm { var, .. } => MisuseError::RepeatedTerm {
                constraint: Some(c_id),
                var,
            },
            other => other,
        })?;
        // Reject a derived unit row or a learned row before recording, so a
        // rejected call never lands in the API trace and every persisted record
        // stays replayable.
        if (self.public_to_internal_constraint.at(index).is_none() && self.box_row(c_id).is_none())
            || self.is_learned(c_id)
        {
            return Err(MisuseError::NotModifiable { constraint: c_id });
        }
        self.record_api_call(TraceRecord::ModifyConstraint {
            constraint: IdRef::from(c_id),
            terms: trace_terms(terms),
            rhs,
            equality: is_equality,
        });
        if self.public_to_internal_constraint.at(index).is_none() {
            // Resolved above to a box row (the derived-unit case already returned).
            let b = self.box_row(c_id).expect("resolved above");
            if implied_by_unit_box(terms, rhs, is_equality) {
                self.box_rows.replace_row(b, terms, rhs, is_equality);
                self.note_model_edit();
            } else {
                self.box_rows.replace_row(b, &[], 0, false);
                self.public_box_row[index] = NO_BOX_ROW;
                self.materialize_public_row(c_id, terms, rhs, is_equality);
            }
            return Ok(());
        }
        self.invalidate_fixing_ledger();
        let internal_c = self
            .public_to_internal_constraint
            .at(index)
            .expect("resolved above");
        self.drop_learned_rows(internal_c);
        // If decomposed, revert: the order/excess vars are removed.
        // Full reset is conservative but safe.
        if self.decompositions.remove(&internal_c).is_some() {
            // Remove vars added by decomposition (all vars after original count).
            // For simplicity, do a full reset of rc state.
            // Remove chain constraints (they were appended at the end).
            // Truncate back to the state before decomposition is complex;
            // for now we do a state reset. Structural cleanup of chain
            // constraints is left for future work.
            let effective_obj = self.effective_objective();
            self.rc = ReducedCosts::new_with_ceiling(
                &effective_obj,
                self.matrix.num_constraints(),
                self.objective_ceiling().map(from_r),
            );
        }

        self.set_model_row(internal_c, terms, rhs, is_equality);
        self.warm_start_dirty = true;
        Ok(())
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Append an internal row to the matrix and count its variables'
    /// occurrences.
    fn push_model_row(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let id = ConstraintId(self.matrix.num_constraints() as u32);
        self.matrix.push_row(terms, rhs, is_equality);
        for &(var, coefficient) in terms {
            if coefficient != 0 {
                self.var_degree[var.0 as usize] += 1;
            }
        }
        self.csc_dirty = true;
        id
    }

    /// Count row `c`, which a solve added to the matrix, in the column
    /// degrees.
    fn count_model_row(&mut self, c: ConstraintId) {
        for (var, coefficient) in self.matrix.row(c) {
            if coefficient != 0 {
                self.var_degree[var.0 as usize] += 1;
            }
        }
        self.csc_dirty = true;
    }

    /// Replace internal row `c` of the matrix (used by modify/decompose).
    fn set_model_row(
        &mut self,
        c: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) {
        replace_model_row(
            &mut self.matrix,
            &mut self.var_degree,
            c,
            terms,
            rhs,
            is_equality,
        );
        self.csc_dirty = true;
        self.note_model_edit();
    }

    /// The row in `box_rows` of public ID `c`, if it has one.
    fn box_row(&self, c: ConstraintId) -> Option<ConstraintId> {
        let b = self.public_box_row[c.0 as usize];
        (b != NO_BOX_ROW).then_some(ConstraintId(b))
    }

    fn ensure_unit_constraint(&mut self, var: VarId, value: bool) -> (ConstraintId, bool) {
        let value_index = value as usize;
        let id = self.unit_row_for_var[var.0 as usize][value_index];
        if id != NO_ROW {
            return (ConstraintId(id), false);
        }
        let id = ConstraintId(self.public_to_internal_constraint.len() as u32);
        self.public_to_internal_constraint.push(None);
        self.public_unit_constraint.insert(id.0, (var, value));
        self.public_box_row.push(NO_BOX_ROW);
        self.unit_row_for_var[var.0 as usize][value_index] = id.0;
        (id, true)
    }

    /// The model changed: the last solve's bound no longer describes it, and a
    /// proof being streamed no longer certifies it.
    fn note_model_edit(&mut self) {
        self.model_edited_since_solve = true;
        self.stream_broken |= self.streaming;
    }

    fn invalidate_fixing_ledger(&mut self) {
        self.stream_broken |= self.streaming;
        self.rc.clear_fixing_rows();
        self.fixed_literals.clear();
        self.bc_closure.clear();
        self.certificate.clear();
        self.certificate_gap = false;
        self.bc_forced_log.clear();
        self.embedded_groups.clear();
        self.fixing_events.clear();
        self.unit_row_for_var.fill([NO_ROW; 2]);
    }

    /// Fix the columns whose cost alone reaches the cutoff, before the rebuild
    /// prices them at the clamped cost: no better solution pays that cost.
    /// What their multipliers then charge above it goes to the unit row, so
    /// the bound keeps it. Returns the fixings, for the caller to certify.
    ///
    /// Without a rebuild there is no excess to move, and the solve's own scan
    /// finds such columns. Pure-LP mode fixes nothing. A fractional cutoff
    /// clamps to its floor, which does not reach it, and so fixes nothing here.
    fn fix_priced_out(&mut self, effective_obj: &[i64]) -> Vec<(VarId, bool)> {
        let Some(ceiling) = self.objective_ceiling() else {
            return Vec::new();
        };
        if !self.warm_start_dirty || self.pure_lp {
            return Vec::new();
        }
        let mut rc_fixed = vec![false; self.obj.len()];
        for &(var, _) in &self.fixed_literals {
            rc_fixed[var.0 as usize] = true;
        }
        let mut fixings = Vec::new();
        for (j, (&cost, &effective)) in self.obj.iter().zip(effective_obj).enumerate() {
            if cost == effective || rc_fixed[j] || Rational::from(effective.abs()) < ceiling {
                continue;
            }
            let (var, value) = (VarId(j as u32), cost < 0);
            // A column propagation forced to the other value is recorded all
            // the same: the closure then finds the conflict.
            if self.rc.fixed_value(var) != Some(value) {
                self.rc.materialize_fixing(var, value);
                fixings.push((var, value));
            }
        }
        fixings
    }

    fn revalidate_warm_start_if_needed(&mut self, effective_obj: &[i64], ticks: &mut TickCounter) {
        if !self.warm_start_dirty {
            return;
        }

        self.rc
            .set_objective_ceiling(self.objective_ceiling().map(from_r));

        let num_vars = self.rc.num_vars() as u64;
        let Some((signed, delta_zero)) = self.try_rebuild_warm_start_state(effective_obj, ticks)
        else {
            crate::trace_scope!("warm_start_fallback");
            charge_span!(
                ticks,
                WARM_START_FALLBACK_ALPHA * num_vars,
                "warm_start_fallback",
                items = num_vars
            );
            let fixed_values: Vec<_> = (0..self.rc.num_vars())
                .filter_map(|index| {
                    let var = VarId(index as u32);
                    self.rc.fixed_value(var).map(|value| (var, value))
                })
                .collect();
            self.rc = ReducedCosts::new_with_ceiling(
                effective_obj,
                self.matrix.num_constraints(),
                self.objective_ceiling().map(from_r),
            );
            // A failed dual warm-start reconstruction may discard row
            // multipliers, but it must not discard permanent fixing rows.
            // Rebuild their simplest valid dual representation from the
            // fixed assignments and the fresh objective reduced costs.
            for (var, value) in fixed_values {
                self.rc.bank_forced_value(var, value);
            }
            self.warm_start_dirty = false;
            return;
        };

        crate::trace_scope!("warm_start_install");
        charge_span!(
            ticks,
            WARM_START_VAR_ALPHA * num_vars,
            "warm_start_install",
            items = num_vars
        );
        for (j_idx, slot) in signed.iter().enumerate() {
            self.rc.set_signed(VarId(j_idx as u32), from_r(*slot));
        }
        self.rc.set_delta_zero(from_r(delta_zero));
        // Recomputed from the dual, so exact.
        self.rc.set_bound_loss(Some(num_traits::Zero::zero()));
        self.rc.reset_rounding_zero_flags();
        self.rc.reset_blocked_constraint_flags();
        self.warm_start_dirty = false;
    }

    fn try_rebuild_warm_start_state(
        &mut self,
        effective_obj: &[i64],
        ticks: &mut TickCounter,
    ) -> Option<(Vec<Rational>, Rational)> {
        let zero = rzero();
        let num_constraints = self.matrix.num_constraints();
        let num_vars = effective_obj.len() as u64;

        // An inequality's multiplier must be non-negative. This is all that
        // dual feasibility asks; the reduced costs are recomputed below.
        {
            crate::trace_scope!("warm_start_sign_scan");
            let nc = num_constraints as u64;
            charge_span!(
                ticks,
                WARM_START_SIGN_ALPHA * nc,
                "warm_start_sign_scan",
                items = nc
            );
            for i_raw in 0..num_constraints {
                let i = ConstraintId(i_raw as u32);
                if !self.matrix.is_equality(i) && to_r(self.rc.rc_slack(i)) < rzero() {
                    return None;
                }
            }
        }

        let mut signed = vec![zero; effective_obj.len()];
        let mut delta_zero = zero;

        {
            crate::trace_scope!("warm_start_dual_rebuild");
            let entries = self.matrix.nnz() as u64;
            charge_span!(
                ticks,
                WARM_START_ROW_ALPHA * entries,
                "warm_start_dual_rebuild",
                items = entries
            );
            for i_raw in 0..num_constraints {
                let i = ConstraintId(i_raw as u32);
                let y = to_r(self.rc.rc_slack(i));
                let rhs_term = checked_mul_wide(y, Rational::from(self.matrix.rhs(i)))?;
                delta_zero = checked_add_wide(delta_zero, rhs_term)?;
                for (j, a) in self.matrix.row(i) {
                    let contrib = checked_mul_wide(y, Rational::from(a))?;
                    signed[j.0 as usize] = checked_add_wide(signed[j.0 as usize], contrib)?;
                }
            }
        }

        let unit_updates = {
            crate::trace_scope!("warm_start_var_passes");
            // Three sequential passes over `signed`, each doing one lookup and
            // at most one wide-rational update per variable. Charged once for
            // all three rather than at each, which would be three charge points
            // pricing the identical walk.
            charge_span!(
                ticks,
                WARM_START_VAR_ALPHA * 3 * num_vars,
                "warm_start_var_passes",
                items = num_vars
            );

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
            unit_updates
        };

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

        // Multipliers of the right sign are a valid dual whatever the rows now
        // say, so the rebuilt bound is sound. An edited row can make it worse
        // than no dual at all, though, and F∅IC never lowers a multiplier to
        // repair it: start afresh then.
        if delta_zero < zero {
            return None;
        }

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
        let cap = self
            .objective_ceiling()
            .map(|ceiling| floor_toward_zero(ceiling.max(rzero())));
        self.obj
            .iter()
            .map(|&coefficient| match cap {
                Some(cap) => coefficient.clamp(-cap, cap),
                None => coefficient,
            })
            .collect()
    }

    fn _reset_state(&mut self) {
        let effective_obj = self.effective_objective();
        self.rc = ReducedCosts::new_with_ceiling(
            &effective_obj,
            self.matrix.num_constraints(),
            self.objective_ceiling().map(from_r),
        );
    }
}

impl Default for Solver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod warm_start_tests {
    use super::*;
    use crate::rational::r;

    fn revalidate_warm_start(s: &mut Solver) {
        let effective_obj = s.effective_objective();
        s.warm_start_dirty = true;
        s.revalidate_warm_start_if_needed(&effective_obj, &mut TickCounter::new(u64::MAX));
    }

    /// A decomposition leaves the same dual behind: the row's multiplier, the
    /// reduced costs and the bound, both at once and after the rebuild.
    #[test]
    fn decompose_slack_keeps_the_dual() {
        let mut s = Solver::new();
        let x: Vec<_> = (0..3).map(|_| s.add_variable(2).unwrap()).collect();
        let rows: Vec<_> = [(0, 1), (1, 2), (0, 2)]
            .iter()
            .map(|&(a, b)| s.add_constraint(&[(x[a], 1), (x[b], 1)], 1, false).unwrap())
            .collect();
        s.solve();
        let bound = s.lower_bound();
        let costs: Vec<_> = x.iter().map(|&v| s.rc.rc_signed(v)).collect();
        let duals: Vec<_> = rows.iter().map(|&c| s.dual_multiplier(c)).collect();
        assert!(duals.iter().any(|&y| y > r(0)));

        for (&c, &y) in rows.iter().zip(&duals) {
            let (order, excess) = s.decompose_slack(c, 1).unwrap();
            assert!(excess.is_empty());
            for rebuilt in [false, true] {
                if rebuilt {
                    revalidate_warm_start(&mut s);
                }
                assert_eq!(s.lower_bound(), bound);
                assert_eq!(s.dual_multiplier(c), y);
                assert_eq!(to_r(s.rc.rc_signed(order[0])), -y);
                for (&v, &cost) in x.iter().zip(&costs) {
                    assert_eq!(s.rc.rc_signed(v), cost);
                }
            }
        }
    }

    /// The dual a solve ended with, over the rows and columns it had.
    #[derive(Debug, PartialEq)]
    struct Dual {
        bound: Rational,
        costs: Vec<ActiveScalar>,
        rows: Vec<Rational>,
        units: Vec<Option<(bool, ActiveScalar)>>,
    }

    impl Dual {
        fn of(s: &Solver, columns: usize, rows: &[ConstraintId]) -> Self {
            let columns = (0..columns as u32).map(VarId);
            Self {
                bound: s.lower_bound(),
                costs: columns.clone().map(|j| s.rc.rc_signed(j)).collect(),
                rows: rows.iter().map(|&c| s.dual_multiplier(c)).collect(),
                units: columns
                    .map(|j| s.rc.fixed_value(j).zip(s.rc.unit_multiplier(j)))
                    .collect(),
            }
        }
    }

    /// `hub` costs 3 and covers five rows, each also covered by its own column
    /// of cost 1. `2w ≥ 1` forces `w = 1` by rounding and `hub + 2w ≤ 2` then
    /// `hub = 0`, which the LP does not see. The bound is thus 5, where the LP
    /// has 3, and unit rows carry the difference.
    fn solved_hub() -> (Solver, VarId, Vec<ConstraintId>) {
        let mut s = Solver::new();
        s.set_collect_certificate(true);
        let hub = s.add_variable(3).unwrap();
        let w = s.add_variable(0).unwrap();
        s.add_constraint(&[(w, 2)], 1, false).unwrap();
        s.add_constraint(&[(hub, -1), (w, -2)], -2, false).unwrap();
        let mut rows = Vec::new();
        for _ in 0..5 {
            let x = s.add_variable(1).unwrap();
            rows.push(s.add_constraint(&[(hub, 1), (x, 1)], 1, false).unwrap());
        }
        s.set_upper_bound(r(8));
        s.solve();
        assert_eq!(s.lower_bound(), r(5));
        let units = (0..s.num_variables()).filter_map(|j| s.rc.unit_multiplier(VarId(j as u32)));
        assert!(units.into_iter().any(|u| u > ActiveScalar::from(0)));
        (s, hub, rows)
    }

    /// Every edit that leaves the old dual valid keeps all of it: bound,
    /// reduced costs, row multipliers and unit rows. None needs a rebuild, and
    /// one finds the same dual.
    #[test]
    fn edits_that_only_add_keep_the_dual() {
        type Edit = fn(&mut Solver, VarId, &[ConstraintId]);
        let edits: [(&str, Edit); 5] = [
            ("add_variable", |s, _, _| {
                s.add_variable(4).unwrap();
            }),
            ("add_constraint", |s, hub, _| {
                let x = s.add_variable(1).unwrap();
                s.add_constraint(&[(hub, 1), (x, 1)], 1, false).unwrap();
            }),
            ("set_upper_bound", |s, _, _| s.set_upper_bound(r(7))),
            ("decompose_slack", |s, _, rows| {
                s.decompose_slack(rows[0], 1).unwrap();
            }),
            ("decompose_slack of every row", |s, _, rows| {
                for &c in rows {
                    s.decompose_slack(c, 2).unwrap();
                }
            }),
        ];
        for (name, edit) in edits {
            let (mut s, hub, rows) = solved_hub();
            let columns = s.num_variables();
            let before = Dual::of(&s, columns, &rows);
            let fixed = s.fixed_literals().to_vec();
            edit(&mut s, hub, &rows);
            assert_eq!(Dual::of(&s, columns, &rows), before, "{name}, at once");
            assert!(!s.warm_start_dirty, "{name} needs no rebuild");
            revalidate_warm_start(&mut s);
            assert_eq!(Dual::of(&s, columns, &rows), before, "{name}, rebuilt");
            assert_eq!(s.fixed_literals(), fixed, "{name}");
            s.solve();
            assert!(s.lower_bound() >= before.bound, "{name}, solved");
        }
    }

    /// `priced` costs 26, or -26 with its literals swapped, and carries 3·5 of
    /// the row's multiplier; `z` costs 5. The bound is 5 above the least
    /// objective, and the cutoff 10 above it clamps the cost of `priced` below
    /// what it carries. Fixing `priced` keeps the bound.
    #[test]
    fn a_cutoff_that_clamps_a_cost_keeps_the_bound() {
        for negative in [false, true] {
            let mut s = Solver::new();
            let (cost, coefficient, rhs, least) = if negative {
                (-26, -3, -2, -26)
            } else {
                (26, 3, 1, 0)
            };
            let priced = s.add_variable(cost).unwrap();
            let z = s.add_variable(5).unwrap();
            s.add_constraint(&[(priced, coefficient), (z, 1)], rhs, false)
                .unwrap();
            s.rc.set_rc_slack(ConstraintId(0), ActiveScalar::from(5));
            revalidate_warm_start(&mut s);
            assert_eq!(s.lower_bound(), r(least + 5));

            s.set_upper_bound(r(least + 10));
            let effective_obj = s.effective_objective();
            assert_eq!(s.fix_priced_out(&effective_obj), [(priced, negative)]);
            s.revalidate_warm_start_if_needed(&effective_obj, &mut TickCounter::new(u64::MAX));
            assert_eq!(s.lower_bound(), r(least + 5), "cost {cost}");
            assert_eq!(s.rc.unit_multiplier(priced), Some(ActiveScalar::from(5)));
        }
    }

    /// A multiplier above its row's optimum is still a valid dual, and the
    /// solver's own steps leave such rows: the rebuild must keep it.
    #[test]
    fn warm_start_keeps_a_multiplier_above_the_row_optimum() {
        let mut s = Solver::new();
        let x = s.add_variable(2).unwrap();
        let y = s.add_variable(3).unwrap();
        let c = s.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
        // 4·1 − (4 − 2) − (4 − 3) = 1, where a multiplier of 2 gives 2.
        s.rc.set_rc_slack(ConstraintId(0), ActiveScalar::from(4));
        revalidate_warm_start(&mut s);
        assert_eq!(s.dual_multiplier(c), r(4));
        assert_eq!(s.lower_bound(), r(1));
    }

    /// An edit can leave a dual that is valid but worse than none.
    #[test]
    fn warm_start_drops_a_dual_worse_than_none() {
        let mut s = Solver::new();
        let x = s.add_variable(10).unwrap();
        let y = s.add_variable(10).unwrap();
        let c = s.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
        s.solve();
        assert_eq!(s.lower_bound(), r(10));

        s.modify_constraint(c, &[(x, 1), (y, -5)], -5, false)
            .unwrap();
        revalidate_warm_start(&mut s);
        assert_eq!(s.dual_multiplier(c), r(0));
        assert_eq!(s.lower_bound(), r(0));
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
        let x0 = s.add_variable(1).unwrap();
        let x1 = s.add_variable(1).unwrap();
        let c0 = s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();

        let (order_vars, excess_vars) = s.decompose_slack(c0, 2).unwrap();
        let internal_c = s.public_to_internal_constraint.at(c0.0 as usize).unwrap();
        let decomp = &s.decompositions[&internal_c];
        let chain = decomp.chain_constraints[0];
        let terms = &s.matrix.row(chain).collect::<Vec<_>>();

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
    fn decomposition_chain_multipliers_expose_chain_row_duals() {
        // A slack decomposition whose excess variable is pinned at a box bound:
        // its reduced cost reads zero while the chain multiplier is nonzero, so
        // no exported quantity carries that dual price. The accessor reports the
        // chain-row slacks directly, one per excess variable, in order.
        let mut s = Solver::new();
        let x0 = s.add_variable(0).unwrap();
        let x1 = s.add_variable(0).unwrap();
        let c0 = s.add_constraint(&[(x1, 1), (x0, -1)], -2, false).unwrap();
        let (order, excess) = s.decompose_slack(c0, 3).unwrap();
        let x7 = s.add_variable(1).unwrap();
        s.set_pure_lp(true);
        let c8 = s
            .add_constraint(&[(order[0], -1), (x7, 1)], 0, true)
            .unwrap();
        s.solve();

        let chain = s.decomposition_chain_multipliers(c0);
        let internal_c = s.public_to_internal_constraint.at(c0.0 as usize).unwrap();
        let expected: Vec<_> = s.decompositions[&internal_c]
            .chain_constraints
            .iter()
            .map(|&id| to_r(s.rc.rc_slack(id)))
            .collect();
        assert_eq!(
            chain.len(),
            excess.len(),
            "one multiplier per excess variable"
        );
        assert_eq!(
            chain, expected,
            "the exported values are the chain-row slacks"
        );
        assert_ne!(
            chain[0],
            Rational::from(0),
            "the box-pinned excess variable's chain multiplier is nonzero, \
             so its reduced cost cannot stand in for it"
        );
        assert!(
            s.decomposition_chain_multipliers(c8).is_empty(),
            "a constraint that was never decomposed exposes no chain multipliers"
        );
    }

    #[test]
    fn reduced_cost_reports_signed_costs_directly() {
        let mut s = Solver::new();
        let x = s.add_variable(0).unwrap();
        s.rc.set_signed(x, r(3));
        assert_eq!(s.reduced_cost(x, false), r(3));
        assert_eq!(s.reduced_cost(x, true), r(0));
    }

    #[test]
    fn from_model_strips_implied_box_rows_but_keeps_their_public_ids() {
        let mut b = ModelBuilder::new();
        let x = b.add_variable(1);
        b.add_constraint(&[(x, 1)], 1, false).unwrap();
        // build() appends the canonical x >= 0 and -x >= -1 rows.
        let model = b.build();
        let num_public = model.num_constraints;
        assert_eq!(num_public, 3);

        let s = Solver::from_model_with_budget(model, u64::MAX);

        assert_eq!(s.public_to_internal_constraint.len(), num_public);
        // Only the kept model row: the `[0, 1]` domain is implicit, so the
        // recognized box rows leave nothing behind in the working matrix.
        assert_eq!(s.matrix.num_constraints(), 1);
        assert_eq!(s.num_constraints(), 1);
        assert_eq!(s.dual_multiplier(ConstraintId(1)), Rational::from(0));
        assert_eq!(s.dual_multiplier(ConstraintId(2)), Rational::from(0));
    }

    #[test]
    fn imported_models_solve_with_implicit_unit_box() {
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
            var_names: crate::model::VarNames::new(),
        };

        let mut s = Solver::from_model_with_budget(model, u64::MAX);
        let result = s.solve();

        assert_ne!(result, SolveResult::InvalidModel);
        assert_eq!(s.lower_bound(), r(1));
    }

    #[test]
    fn implied_box_rows_are_recognized_and_ignored() {
        let mut solver = Solver::new();
        let variable = solver.add_variable(1).unwrap();
        let lower = solver.add_constraint(&[(variable, 1)], 0, false).unwrap();
        let upper = solver.add_constraint(&[(variable, -1)], -1, false).unwrap();
        let loose = solver.add_constraint(&[(variable, -1)], -2, false).unwrap();
        let tight = solver.add_constraint(&[(variable, 1)], 1, false).unwrap();

        for id in [lower, upper, loose] {
            assert_eq!(
                solver.public_to_internal_constraint.at(id.0 as usize),
                None,
                "implied box row must not become a model row"
            );
            assert_eq!(solver.dual_multiplier(id), Rational::from(0));
        }
        assert!(
            solver
                .public_to_internal_constraint
                .at(tight.0 as usize)
                .is_some()
        );
        // Only the kept tight row; the recognized box rows are dropped.
        assert_eq!(solver.matrix.num_constraints(), 1);
        assert_eq!(solver.num_constraints(), 1);
    }
}
