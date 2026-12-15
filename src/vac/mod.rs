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
    ClauseMinimization, CutBuffers, CutContext, CutMode, CutRow, Derivation, LEARN_STALL_ROWS,
    LearnedKind, LearnedRow, LearnedRows, LoggedRow, Placements, analyze_integer, learn_cut,
    veripb_row,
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
use crate::propagator::{ImplicitZeros, Io, Propagators, SEED_ONE, SEED_ZERO};
use crate::queue::PropQueue;
use crate::rational::Rational;
use crate::rational::{checked_add_wide, checked_mul_wide, checked_sub_wide};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::slack_literals::{SlackLiteral, SlackLiterals, linearization, ordering_row};
use crate::sparse::{ConstraintMatrix, VariableIndex, build_csc};
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{
        ADD_COLUMN_ALPHA, ADD_COLUMN_OBJ_ALPHA, BC_REBUILD_ENQUEUE_ALPHA, BC_REBUILD_RESET_ALPHA,
        BUCKET_READ_ALPHA, BUCKET_RELIST_ALPHA, CUT_ADD_ROW_ALPHA, DUAL_STEP_ALPHA,
        ENQUEUE_SCAN_ALPHA, ENQUEUE_WITNESS_ALPHA, ENQUEUE_WORD_ALPHA, F0IC_CONSTRAINT_BETA,
        F0IC_WAKE_ALPHA, FIX_COLUMN_ALPHA, FOLD_ALPHA, FOLD_BETA, GROW_COLUMN_ALPHA,
        KNAPSACK_INERT_ALPHA, LE_ALLOWANCE_EVAL_ALPHA, LE_ALLOWANCE_PATCH_ALPHA,
        LE_ALLOWANCE_PATCH_BETA, LE_ALLOWANCE_SCAN_ALPHA, PERTURB_AVERAGE_ALPHA,
        PERTURB_KEEP_ALPHA, PERTURB_ROW_ALPHA, PERTURB_SCAN_ALPHA, QUEUE_SHUFFLE_ALPHA,
        QUIET_WAKE_ALPHA, RC_FIX_COLUMN_ALPHA, RC_FIX_FULL_ALPHA, RC_FIX_GATE_ALPHA,
        RC_FIX_GATE_BETA, REPLAY_ALPHA, REPLAY_BETA, REPLAY_COLLECT_ALPHA, ROOT_RANGE_ALPHA,
        ROOT_RANGE_PATCH_ALPHA, SEED_ROW_COUNT_ALPHA, SEEDED_ROW_SCAN_ALPHA,
        SLACK_LITERAL_FORM_ALPHA, SLACK_RESTORE_ALPHA, THETA_SCAN_ALPHA, TRAIL_POP_ALPHA,
        VSEED_APPLY_ALPHA, VSEED_EVAL_ALPHA, VSEED_PATCH_ALPHA, VSEED_SORT_ALPHA,
    },
};
use crate::trail::{Entry, PropagationKind, Reason, Trail};
use fixedbitset::FixedBitSet;

mod buckets;
mod cert;
mod closure;
mod foic;
mod lsq;
mod options;
mod oracle;
mod perturb;
mod prooflog_emit;
mod rc_fix;
mod replay;
mod root_cache;
mod runs;
mod test_columns;
mod verify;

pub use cert::*;
use closure::*;
pub use foic::*;
pub use options::*;
pub use oracle::OracleStats;
use oracle::{Oracle, OracleSite};

/// The source reported for a direction from the oracle (`src/vac/oracle.rs`)
/// in the direction log, in place of a conflicting row.
const ORACLE_DIRECTION: ConstraintId = ConstraintId(u32::MAX);
use buckets::MagnitudeBuckets;
use perturb::*;
pub use prooflog_emit::*;
use rc_fix::*;
use replay::*;
use root_cache::*;
use runs::*;
use verify::*;

/// Progress event emitted by [`vac`] and [`foic`].
pub enum VacEvent {
    /// An F∅IC pass completed and improved the bound.
    Foic {
        bound: Rational,
        ticks: u64,
        num_fixed: usize,
    },
    /// An F∅IC step on one row raised the bound.
    FoicStep {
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
    /// The oracle was asked for a direction at threshold `theta`, at a
    /// level's fixpoint or on a rung of the ladder where the restarts end
    /// (`stall`); `direction` says whether it returned one. A step it gives
    /// follows as a [`VacEvent::Step`].
    Oracle {
        bound: Rational,
        theta: Rational,
        ticks: u64,
        num_fixed: usize,
        stall: bool,
        direction: bool,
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

/// What keeping the trail across a step did (*Experimental*
/// [`PropagationOptions::retract`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetractStats {
    /// Passes after a step, the ones that could keep the trail.
    pub eligible: u64,
    /// Passes that kept the trail and retracted part of it.
    pub passes: u64,
    /// Passes after a step that rolled back instead: a rebuilt base, or a
    /// family, knapsack, slack bound or allowance change that does not
    /// allow a retraction.
    pub fallbacks: u64,
    /// The fallbacks by cause: the root closure grew or rows joined; the seed
    /// base was rebuilt (θ moved); a family cannot retract; every
    /// allowance moved; knapsack or a slack bound; retracting would have
    /// read more entries than replaying (the last cause, `fallback_cost`).
    pub fallback_closure: u64,
    pub fallback_rebuild: u64,
    pub fallback_family: u64,
    pub fallback_le_all: u64,
    pub fallback_other: u64,
    /// Propagations kept and retracted, summed over the retracting passes.
    pub kept: u64,
    pub retracted: u64,
    pub fallback_cost: u64,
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
    /// Runs earned by rows a propagator family added at a run's end, where
    /// the solve would otherwise have ended (`DetectLimits::defer_root`).
    pub earned_runs: u64,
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
    /// Columns added during the run.
    pub columns_added: u64,
    /// Learned rows by kind, indexed by the bits of `cuts::LearnedKind`.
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
    /// The unresolved entries by cause (`cuts::unresolved_cause`, by bit
    /// index; the last is none of them). An entry can have several.
    pub cut_unresolved_causes: [u64; crate::cuts::unresolved_cause::COUNT],
    /// Times integer analysis stopped after [`LEARN_STALL_ROWS`] rows learned
    /// without raising the bound, until it rose again.
    pub learning_stalls: u64,
    /// Chains of literals blocked: analysis wanted a literal at depth 2 on
    /// one, and the bound had not risen by the next analysis.
    pub literal_family_blocks: u64,
    /// Reason terms on a slack replaced by a literal (`--slack-literals`).
    pub cut_literal_substitutions: u64,
    /// Reason terms on a slack replaced by its definition (`--slack-literals`).
    pub cut_slack_expansions: u64,
    /// Reason terms on a slack cancelled with the reason of the slack's bound
    /// (`--slack-literals`).
    pub cut_slack_reductions: u64,
    /// The ordering rows added between literals of one slack.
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
    /// Rows derived from nested supports (docs/ALGORITHM.md §7.6).
    pub nested: crate::nested::NestedStats,
    /// Learned rows propagated in slack form.
    pub slack_rows: crate::slack_rows::SlackRowStats,
    /// Clauses propagated with watched literals.
    pub clauses: crate::clauses::ClauseStats,
    /// Passes that kept the trail across a step (*Experimental* `retract`).
    pub retract: RetractStats,
    /// Directions from the oracle LP at fixpoints.
    pub oracle: OracleStats,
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

/// A chain of literals that wanted a literal at depth 2 is blocked unless
/// the bound rose, by the next analysis, by more than the tolerance and by at
/// least this fraction of the average gain of a step in the theta level.
const BLOCK_RISE_FRACTION: i64 = 4;

/// Whether a rise of the bound from `before` to `now` counts as progress
/// for [`BLOCK_RISE_FRACTION`]: more than `tolerance`, and at least
/// `1/BLOCK_RISE_FRACTION` of the level's average step gain, `(now −
/// level_entry) / level_steps`. An overflow counts as progress.
fn block_rise_counts(
    before: ActiveScalar,
    now: ActiveScalar,
    level_entry: Rational,
    level_steps: i64,
    tolerance: Rational,
) -> bool {
    let now = to_r(now);
    let Some(rise) = checked_sub_wide(now, to_r(before)) else {
        return true;
    };
    if rise <= tolerance {
        return false;
    }
    if level_steps == 0 {
        return true;
    }
    let scaled = checked_mul_wide(rise, Rational::from(level_steps * BLOCK_RISE_FRACTION));
    match (scaled, checked_sub_wide(now, level_entry)) {
        (Some(scaled), Some(gained)) => scaled >= gained,
        _ => true,
    }
}

fn step_gain_is_negligible(rc: &ReducedCosts, entry: Rational, tolerance: Rational) -> bool {
    checked_add_wide(to_r(rc.delta_zero()), -entry)
        .is_some_and(|gain| gain > rzero() && gain <= tolerance)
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
        LoopOptions {
            verify_dual_each_iteration,
            ..LoopOptions::default()
        },
        &mut VacStats::default(),
        &mut CertLog::new(verify_dual_each_iteration),
        None,
        &mut Propagators::empty(),
        &mut LearnedRows::default(),
    )
}

/// After an EPT step was abandoned for a rounding failure, block every row
/// that introduced an offending column into the direction, so the next
/// analysis at this theta finds another one. A block that blocks nothing new
/// would repeat the same direction forever.
fn block_rounding_introducers(
    dir: &Direction,
    rc: &mut ReducedCosts,
    ept_buffers: &EptBuffers,
    theta: ActiveScalar,
    conflict_c: ConstraintId,
    kind: ConflictKind,
    k: Rational,
) {
    let mut newly_blocked = false;
    let offenders = rounding_offenders(ept_buffers);
    for &j in offenders {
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
}

/// The largest reduced-cost magnitude strictly below `theta`, by a scan of
/// every column. `None` when there is none.
fn largest_rc_below(
    nv: usize,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    ticks: &mut TickCounter,
) -> Option<ActiveScalar> {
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
    (best_rc > zero).then_some(best_rc)
}

/// The theta of the next level: the smaller of `theta / divisor` and
/// `best_rc`, the largest reduced cost strictly below `theta`. The division
/// ensures geometric convergence; the jump skips levels where no variable
/// would be newly fixed.
fn next_theta(theta: ActiveScalar, best_rc: ActiveScalar, divisor: i64) -> ActiveScalar {
    // The division is only the accelerator, and it is not always
    // available: a backend value at the bottom of its representable
    // range has no representable quotient. The rc jump alone still
    // decreases theta strictly (`best_rc < theta` by construction), so
    // fall back to it rather than treating the missing half as fatal.
    match theta.checked_div_int(divisor) {
        Some(lower_theta) => lower_theta.min(best_rc),
        None => best_rc,
    }
}

/// Record the propagations of a pass above `from` for guided replay in the
/// next one.
fn collect_replay(
    trail: &Trail,
    from: usize,
    replay: &mut Vec<ReplayEntry>,
    ticks: &mut TickCounter,
) {
    replay.clear();
    for (j, value) in trail.entries_from(from) {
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
    charge_span!(
        ticks,
        replay.len() as u64 * REPLAY_COLLECT_ALPHA,
        "replay_collect",
        items = replay.len() as u64
    );
}

/// Write the fixed context a solve stops with into `out`: the closure, plus
/// any rc-fixing made after the closure was last rebuilt.
fn export_closure(
    out: &mut Vec<Option<bool>>,
    crisp_set: &[Option<bool>],
    rc_fixed: &[(VarId, bool)],
) {
    out.clear();
    out.extend_from_slice(crisp_set);
    for &(j, v) in rc_fixed {
        out[j.0 as usize].get_or_insert(v);
    }
}

/// Describe a direction discarded with a zero step: report its bottleneck
/// columns under `--debug`, and return its number of columns and its rows,
/// for the check that the same direction does not come back.
fn report_discard(
    dir: &Direction,
    rc: &ReducedCosts,
    var_names: &crate::model::VarNames,
) -> (usize, Vec<String>) {
    let zero = rzero();
    let vn = |j: VarId| -> String {
        var_names
            .get(j.0 as usize)
            .map(str::to_string)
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
    (total_vars, slack_info)
}

/// What cutting-planes analysis reads of a pass, fixed once propagation ends.
#[derive(Clone, Copy)]
struct CutSite<'a> {
    trail: &'a Trail,
    crisp: &'a [Option<bool>],
    le_allowance: &'a [i64],
    walk_from: usize,
    linear: bool,
    minimize: ClauseMinimization,
    /// The memo of where variables are fixed, sized for `crisp`.
    placements: &'a Placements,
}

impl<'a> CutSite<'a> {
    /// The analysis context, with a new memo of where variables are fixed.
    fn context(
        self,
        rc: &'a ReducedCosts,
        problem: Problem<'a>,
        first_learned_row: u32,
        learned: &'a LearnedRows,
        implicit: Option<&'a dyn ImplicitZeros>,
        literals: Option<&'a SlackLiterals>,
    ) -> CutContext<'a> {
        self.placements.begin();
        CutContext {
            rc,
            matrix: problem.matrix,
            var_index: problem.var_index,
            trail: self.trail,
            crisp: self.crisp,
            implicit,
            le_allowance: self.le_allowance,
            walk_from: self.walk_from,
            first_learned_row,
            linear: self.linear,
            minimize: self.minimize,
            record: learned.record,
            slack_defs: &learned.slack_defs,
            literals,
            placements: self.placements,
        }
    }
}

/// The rows and columns a run added to its model (§9.5): a copy of the
/// matrix and its column index, made when the first row is learned, and of
/// the objective, made when the first column is added.
struct Grown {
    matrix: ConstraintMatrix,
    var_index: VariableIndex,
    /// Empty until a column is added; the model's objective until then.
    obj: Vec<i64>,
}

/// The model the main loop works on: `problem` with the rows and columns
/// added so far, once there are any (§9.5).
fn current<'a>(grown: &'a Option<Grown>, problem: &Problem<'a>) -> Problem<'a> {
    match grown {
        Some(g) => Problem {
            matrix: &g.matrix,
            var_index: &g.var_index,
            obj: if g.obj.is_empty() {
                problem.obj
            } else {
                &g.obj
            },
            var_names: problem.var_names,
        },
        None => Problem {
            matrix: problem.matrix,
            var_index: problem.var_index,
            obj: problem.obj,
            var_names: problem.var_names,
        },
    }
}

/// The run's own copy of the model, made on the first row or column added.
fn grow_model<'g>(grown: &'g mut Option<Grown>, problem: &Problem<'_>) -> &'g mut Grown {
    grown.get_or_insert_with(|| {
        crate::trace_scope!("grow_model_clone");
        Grown {
            matrix: problem.matrix.clone(),
            var_index: problem.var_index.clone(),
            obj: Vec::new(),
        }
    })
}

/// Append `Σ terms ≥ rhs` to the run's model as a row with multiplier 0, and
/// tell the families. Returns its id.
fn push_run_row(
    grown: &mut Option<Grown>,
    problem: &Problem<'_>,
    terms: &[(VarId, i64)],
    rhs: i64,
    rc: &mut ReducedCosts,
    groups: &mut Propagators,
    ticks: &mut TickCounter,
) -> ConstraintId {
    let g = grow_model(grown, problem);
    let c = ConstraintId(g.matrix.num_constraints() as u32);
    g.matrix.push_row(terms, rhs, false);
    let entries = g.var_index.append_row(c, g.matrix.row(c));
    charge_span!(
        ticks,
        CUT_ADD_ROW_ALPHA * entries,
        "cut_add_row",
        items = entries
    );
    rc.push_constraint();
    groups.row_learned(c, terms, ticks);
    c
}

/// Append a 0/1 column with objective 0 to the run's model and to the dual,
/// with reduced cost 0. Returns its id.
fn push_run_column(
    grown: &mut Option<Grown>,
    problem: &Problem<'_>,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
) -> VarId {
    let g = grow_model(grown, problem);
    if g.obj.len() < problem.obj.len() {
        g.obj.extend_from_slice(problem.obj);
        let n = problem.obj.len() as u64;
        charge_span!(ticks, ADD_COLUMN_OBJ_ALPHA * n, "add_column_obj", items = n);
    }
    let j = VarId(g.var_index.num_vars() as u32);
    g.obj.push(0);
    g.var_index.push_column();
    rc.push_variable(0);
    charge_span!(ticks, ADD_COLUMN_ALPHA, "add_column");
    j
}

#[allow(clippy::too_many_arguments)]
pub fn vac_with_stats(
    problem: &Problem<'_>,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    rc_fixed: &mut Vec<(VarId, bool)>,
    opts: LoopOptions,
    stats: &mut VacStats,
    cert: &mut CertLog,
    out_crisp: Option<&mut Vec<Option<bool>>>,
    groups: &mut Propagators,
    learned: &mut LearnedRows,
) -> StopReason {
    crate::trace_scope!("vac");
    let LoopOptions {
        verify_dual_each_iteration,
        pure_lp,
        propagation,
        fold_min,
        schedule,
        oracle: oracle_opts,
        foic: foic_opts,
    } = opts;
    // Exact tracking of what rounding takes off the bound, for the checks.
    rc.set_track_bound_loss(verify_dual_each_iteration);
    let knapsack_propagation = propagation.knapsack;
    // Debug builds: check the rows' closure after every propagator run, not
    // only at the end of each pass (`check_pass_closure`). Slow.
    #[cfg(debug_assertions)]
    let check_every_run = std::env::var_os("VACLP_CHECK_EVERY_RUN").is_some();
    let mut order = QueueOrder::new(&propagation);
    let mut nc = problem.matrix.num_constraints();
    // The rows of the model, before any learned row (`--test-columns`).
    let model_rows = nc.min(groups.first_learned_row() as usize);
    let mut hook = test_columns::TestColumns::new(propagation.test_columns);
    // `--slack-literals`: the literals on slacks are `learned.literals`, kept
    // across solves; the chain positions of the rows defining those an
    // analysis creates.
    let slack_literals_on = propagation.slack_literals;
    let mut defining: Vec<(usize, ConstraintId, VarId, ConstraintId)> = Vec::new();
    // The ordering rows between a new literal and its neighbours, for the
    // matrix after the row learned with it.
    // The literals learned in the pass, for the allowances (`RootClosureCache::add_literal`).
    let mut literals_added: Vec<(ConstraintId, ConstraintId, i64)> = Vec::new();
    let mut ordering: Vec<(ConstraintId, VarId, LearnedRow, Derivation<CutRow>)> = Vec::new();
    let mut ordering_at: Vec<ConstraintId> = Vec::new();
    let mut nv = problem.var_index.num_vars();
    // Rows learned inside conflict analysis join the matrix during the run
    // (§9.5); the first copies the matrix and its column index here, and the
    // solve hands the matrix back in `learned`. The propagator families keep
    // the model they were built for, `problem`.
    let mut grown: Option<Grown> = None;

    // Pure-LP mode: ignore the upper bound, which disables every reduced-cost
    // fixing path (the entry scan, FOIC's fixing, and the per-step fixing are all
    // gated on `Some(ub)`). BC-forcing is disabled separately in `prepare_pass`
    // (the closure is built empty, see `rebuild_BC_closure`). Together these leave
    // δ_∅ a pure LP-dual bound the terminal `verify_dual` can reconstruct exactly.
    let upper_bound = if pure_lp { None } else { upper_bound };
    // The objective's range over the box: a bound past it proves infeasibility,
    // with or without an upper bound.
    let obj_box = crate::mem_built!("vac: objective box", objective_box(problem.obj));

    // Build rc_fixed_set from the incoming rc_fixed list.
    let mut rc_fixed_set: Vec<Option<bool>> = crate::mem_built!("vac: fixed set", vec![None; nv]);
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
    let mut crisp_set: Vec<Option<bool>> = crate::mem_built!("vac: crisp set", vec![None; nv]);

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
        cert.record(rc, current(&grown, problem).matrix, rc_fixed);
    }

    crate::mem_built!("vac: propagator layout", groups.layout(nc, nv, ticks));
    let mut root_cache = {
        crate::trace_scope!("root_cache_new");
        RootClosureCache::new(
            problem.matrix,
            nv,
            pure_lp,
            fold_min,
            cert.collecting(),
            groups,
        )
    };
    root_cache.replay_on_fallback = propagation.replay;
    root_cache.quiet.enabled = propagation.quiet_rows;
    root_cache.quiet.knapsack_runs = knapsack_propagation;
    root_cache.theta_buckets = schedule.theta_buckets;
    if slack_literals_on {
        root_cache.set_literals(&learned.literals);
    }
    let mut out_crisp = out_crisp;
    // The caller's convergence tolerance, floored at zero: a negative one would
    // mean "never stop", which no schedule below is written to survive.
    let tolerance = schedule.tolerance.max(rzero());
    let theta_divisor = schedule.theta_divisor.max(2);
    let mut runs = crate::mem_built!(
        "vac: run control",
        RunControl::new(&schedule, tolerance, nv)
    );
    macro_rules! finish {
        ($reason:expr) => {{
            if restore_best(&runs.best, rc, rc_fixed, &crisp_set) {
                stats.perturb_restored = true;
            }
            groups.report(stats);
            cert.stream_bc(&mut root_cache.bc_log);
            cert.stream_learned(learned, current(&grown, problem).matrix);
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
                export_closure(out, &crisp_set, rc_fixed);
            }
            learned.matrix = grown.take().map(|g| g.matrix);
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
                cert.stream_bc(&mut root_cache.bc_log);
                groups.root_closure_changed(problem.matrix, &root_cache.root_trail, ticks);
                // Without restarts no run follows the first, so a detection
                // held for its end (`DetectLimits::defer_root`) runs now.
                if !runs.restarts() {
                    groups.run_ended(problem.matrix, &root_cache.root_trail, ticks);
                }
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
                cert.record(rc, problem.matrix, rc_fixed);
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
    // Owned rows whose slack an adopted slack form reads, given back to the
    // linear rows at the start of the next pass.
    let mut to_release: Vec<ConstraintId> = Vec::new();
    // The propagators are built for each solve: the literals an earlier solve
    // added get their `ℓ ⇔ s ≥ t` again.
    if slack_literals_on && !learned.literals.slacks().is_empty() {
        crate::trace_scope!("slack_literal_forms");
        let matrix = problem.matrix;
        let mut read = 0u64;
        let mut any = false;
        for &e in learned.literals.slacks() {
            if !groups.releasable(e) {
                continue;
            }
            for &(t, l) in learned.literals.literals_of(e) {
                read += matrix.row_len(l.rows[1]) as u64;
                let width = matrix.row(l.rows[1]).find(|&(k, _)| k == l.var);
                let forms = width.and_then(|(_, w)| linearization(e, l.var, t, w));
                for (form, row) in forms.into_iter().flatten().zip(l.rows) {
                    any |= groups.add_slack_form(row, &form, matrix);
                }
            }
            if groups.is_owned(e) {
                to_release.push(e);
            }
        }
        charge_span!(
            ticks,
            SLACK_LITERAL_FORM_ALPHA * read,
            "slack_literal_forms",
            items = read
        );
        if any {
            groups.rows_added(nc, nv, true, ticks);
        }
    }
    let mut queue = crate::mem_built!("vac: queue", groups.new_queue());
    // Rows holding a virtual seed, rebuilt by every pass's enqueue scan.
    // Rows the enqueue scan leaves for the knapsack alone, offered only if the
    // pass drains its queue without a conflict.
    let mut knapsack_offers: Vec<ConstraintId> = Vec::new();
    // The restart mode learns a row and ends the run; the row propagates first
    // in the run that follows, as in the other modes in the pass that follows.
    let promoted = match (problem.matrix.num_constraints() as u32).checked_sub(1) {
        Some(newest)
            if propagation.cuts.learns_and_stops() && newest >= groups.first_learned_row() =>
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
        foic_opts,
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
        cert.stream_bc(&mut root_cache.bc_log);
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
            foic_opts,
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
    let mut rc_fix_scan_state = crate::mem_built!(
        "vac: rc-fixing scan",
        upper_bound.map(|_| RcFixScan::new(nv, rc, &rc_fixed_set))
    );

    // Auto-select initial theta: max rc side over all vars.
    let mut theta = initial_theta(nv, rc, &crisp_set);

    // Pre-allocate reusable structures.
    let mut dir = crate::mem_built!("vac: direction", Direction::new(nv, nc));
    let mut conflict_buffers =
        crate::mem_built!("vac: conflict buffers", ConflictBuffers::new(nv, nc));
    let mut cut_buffers = CutBuffers::default();
    let mut placements = Placements::default();
    let mut cut_chain = Vec::new();
    let mut literal_forms: Vec<(crate::slack_rows::SlackForm, ConstraintId)> = Vec::new();
    let mut propagation_buffers = PropagationBuffers::default();
    let mut ept_buffers = EptBuffers::default();
    let mut replay = Vec::<ReplayEntry>::new();
    let mut oracle = Oracle::default();
    // The `≤`-side allowances at a threshold of the stall ladder.
    let mut stall_allowance: Vec<i64> = Vec::new();
    let mut replay_pending = false;
    // The row of the conflict the last step came from (`retract`).
    let mut last_conflict_row: Option<ConstraintId> = None;
    // The ticks the last pass that propagated from the base spent up to its
    // conflict, handed to the cache before the next pass.
    let mut replay_spent: Option<u64> = None;

    runs.begin(rc, stats);
    let mut last_learned: Option<ConstraintId> = None;
    // The bound when a row was last learned with a gain since, or when a
    // perturbation last moved the dual solution, and the rows learned since
    // then (`LEARN_STALL_ROWS`).
    let mut learn_stall = (rc.delta_zero(), 0u32);
    // The chains of literals to block (see `literal_family_blocks`), with the
    // bound when they were named; scratch for a chain's rows.
    let mut family_blocks: (ActiveScalar, Vec<ConstraintId>) = (rc.delta_zero(), Vec::new());
    let mut family_rows: Vec<ConstraintId> = Vec::new();
    let mut to_block: Vec<ConstraintId> = Vec::new();
    // The chains blocked so far, and whether blocks were cleared since they
    // were last applied (`persistent_chain_blocks`).
    let mut chain_roots: Vec<ConstraintId> = Vec::new();
    let mut reblock_chains = false;
    'run: loop {
        stats.last_run_end = RunEnd::ThetaFloor;
        'levels: while to_r(theta) >= tolerance {
            crate::trace_scope!("theta_level");
            #[cfg(feature = "mem-profile")]
            {
                root_cache.memprof_parts();
                crate::memprof::note("reduced costs", rc.heap_bytes());
                rc.memprof_parts();
            }
            if ticks.budget_exceeded() {
                finish!(StopReason::BudgetExhausted);
            }

            // The bound this theta level starts from, to measure what it gained.
            let level_entry_bound = to_r(rc.delta_zero());
            // The steps that raised the bound in this level, for
            // `block_rise_counts`.
            let mut level_steps: i64 = 0;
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
                // Blocks are cleared when theta changes: the chains blocked
                // before, again (`persistent_chain_blocks`).
                if std::mem::take(&mut reblock_chains) {
                    for &root in &chain_roots {
                        family_rows.clear();
                        learned.literals.family(root, &mut family_rows);
                        for &c in &family_rows {
                            rc.set_blocked_constraint(c, true);
                        }
                    }
                    if !chain_roots.is_empty() {
                        root_cache.invalidate_virtual_base();
                    }
                }
                for root in to_block.drain(..) {
                    if rc.blocked_constraint(root) {
                        continue;
                    }
                    if propagation.persistent_chain_blocks && !chain_roots.contains(&root) {
                        chain_roots.push(root);
                    }
                    family_rows.clear();
                    learned.literals.family(root, &mut family_rows);
                    for &c in &family_rows {
                        rc.set_blocked_constraint(c, true);
                    }
                    // A blocked row (A) changes its slack's allowance.
                    root_cache.invalidate_virtual_base();
                    stats.literal_family_blocks += 1;
                }
                stop_past_box!();
                if ticks.budget_exceeded() || runs.iterations_exhausted(stats) {
                    finish!(StopReason::BudgetExhausted);
                }
                if runs.ends_before_pass(step_entry_bound, ticks, stats, &mut order) {
                    break 'levels;
                }

                debug_assert_eq!(crisp_set.len(), nv, "per-column state is in step");
                root_cache.add_rows(current(&grown, problem).matrix, groups);
                for e in to_release.drain(..) {
                    if groups.release(e) {
                        root_cache.release_row(current(&grown, problem).matrix, e, groups);
                    }
                }
                if let Some(spent) = replay_spent.take() {
                    root_cache.note_replay_pass(spent);
                }
                let pass_start = ticks.elapsed();
                let root_len = match root_cache.prepare_pass(
                    &current(&grown, problem),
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
                cert.stream_bc(&mut root_cache.bc_log);
                if closure_seen != Some(root_len) {
                    groups.root_closure_changed(problem.matrix, &root_cache.root_trail, ticks);
                    closure_seen = Some(root_len);
                }
                // The whole crisp closure sits in `[0, root_len)`, so `root_len` is
                // the CA wall: conflict analysis treats every closure literal as a
                // fixed fact (folded into the effective RHS via `crisp_set`) rather
                // than resolving it.

                // ── Phase 1: Virtual phase (incremental seed base, §2.1) ───────
                root_cache.apply_virtual_seeds(&current(&grown, problem), rc, theta, ticks, groups);
                // A pass that kept the last trail carries over its queue and
                // has nothing to replay.
                let kept = root_cache.kept;
                if root_cache.fallback_replay_ready {
                    root_cache.fallback_replay_ready = false;
                    std::mem::swap(&mut replay, &mut root_cache.fallback_replay);
                    replay_pending = !replay.is_empty();
                }
                let replay_start = root_cache.virtual_end;
                // The queue is drained empty when propagation reaches a fixpoint,
                // but a conflict breaks out of the loop below with whatever it had
                // left — up to one occurrence per instance. Retiring a generation
                // resets that in O(1); see `PropQueue::clear`.
                if !kept {
                    crate::trace_scope!("queue_clear");
                    queue.clear();
                }
                if !groups.is_empty() {
                    if kept {
                        groups.begin_kept_pass(
                            problem,
                            &root_cache.trail,
                            root_cache.virtual_end,
                            &root_cache.le_allowance,
                            ticks,
                            &mut queue,
                        );
                    } else {
                        groups.begin_pass(
                            problem,
                            &root_cache.trail,
                            &root_cache.le_allowance,
                            ticks,
                            &mut queue,
                        );
                    }
                }
                if !groups.is_empty() {
                    groups.begin_le_pass(
                        &root_cache.quiet.le_rows,
                        &root_cache.le_allowance,
                        crate::propagator::LeChanges {
                            all: root_cache.le_changed_all,
                            rows: &root_cache.le_changed,
                        },
                        ticks,
                        &mut queue,
                    );
                }
                root_cache.le_changed.clear();
                root_cache.le_changed_all = false;
                root_cache.enqueue_scan(rc, &mut queue, &mut knapsack_offers, ticks);
                if kept {
                    root_cache.enqueue_retracted(&mut queue, groups, ticks);
                    // The step may have left the last conflict standing.
                    if let Some(c) = last_conflict_row
                        && !groups.recheck_row(c, &mut queue)
                    {
                        if !root_cache.bc_quiet_now(c) {
                            enqueue_bc(&mut queue, c);
                        }
                        if root_cache
                            .le_allowance
                            .get(c.0 as usize)
                            .is_some_and(|&u| u != NO_LE_SIDE)
                        {
                            enqueue_bc_le(&mut queue, c);
                        }
                    }
                }
                stats.retract = root_cache.retract_stats;
                // This pass's queue order; a varied one shuffles the queue and
                // the knapsack offers before the replay below adds to the queue.
                let mut pick_rng =
                    order.begin_pass(rc, &mut queue, &mut knapsack_offers, ticks, stats);
                let (trail, slack, fmatrix, fcsc, quiet, le_allowance, root, seeded_rows) =
                    root_cache.working();
                // Read only by a debug assertion below.
                #[cfg(not(debug_assertions))]
                let _ = seeded_rows;
                // Propagation reads the folded matrix (crisp vars folded out); CA /
                // EPT / weaken / verify_dual below keep `problem` (the original).
                let folded_problem = Problem {
                    matrix: fmatrix,
                    var_index: fcsc,
                    obj: problem.obj,
                    var_names: problem.var_names,
                };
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
                // The propagator that ran last, and whether to check the rows
                // after every run rather than at the end of the pass.
                #[cfg(debug_assertions)]
                let mut last_prop: Option<crate::queue::PropId> = None;
                while conflict.is_none() {
                    #[cfg(debug_assertions)]
                    if check_every_run {
                        check_pass_closure(
                            current(&grown, problem).matrix,
                            trail,
                            rc,
                            le_allowance,
                            groups,
                            &queue,
                            None,
                            None,
                            pure_lp,
                        );
                    }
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
                    #[cfg(debug_assertions)]
                    {
                        last_prop = Some(p);
                    }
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
                    // The feasibility test of the `≥` side also reads the `≤`
                    // side, whose allowance a step moves under a quiet row: an
                    // overshoot there is the `≤` side's, which the scan
                    // schedules every pass. A pass that keeps the trail keeps
                    // the queue, and with it the `≥` side of a row since
                    // called quiet.
                    #[cfg(debug_assertions)]
                    debug_assert!(
                        !called_quiet
                            || trail.len() == trail_before
                                && !matches!(
                                    result,
                                    PropResult::Conflict { kind, .. }
                                        if kind != ConflictKind::Overshoot
                                ),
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
                        // A blocked row ran nothing, which says nothing of
                        // the row once the block is cleared.
                        PropResult::Ok
                            if trail.len() == trail_before
                                && !rc.blocked_constraint(c_id)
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
                #[cfg(debug_assertions)]
                {
                    if conflict.is_none() {
                        groups.check_root_closure(current(&grown, problem).matrix, trail, rc);
                    }
                    check_pass_closure(
                        current(&grown, problem).matrix,
                        trail,
                        rc,
                        le_allowance,
                        groups,
                        &queue,
                        conflict.and(last_prop),
                        conflict.map(|(c, _)| c),
                        pure_lp,
                    );
                }

                // Shadow validation (§1.1): the incrementally-maintained slack must
                // still match a fresh recomputation from the (folded) trail, conflict
                // or not. Checked against the folded matrix, which the working slack
                // is derived from.
                #[cfg(debug_assertions)]
                slack.assert_consistent(fmatrix, trail);

                // The bookkeeping after an accepted step, shared by the
                // directions of conflict analysis and of the oracle.
                macro_rules! after_step {
                    ($k:expr, $capped:expr, $source:expr) => {{
                        let k = $k;
                        let capped = $capped;
                        let source = $source;
                        if capped {
                            apply_prepared_headroom_capped_effects(rc, &ept_buffers);
                        }
                        stats.ept_steps += 1;
                        let k_f64 = *k.numer() as f64 / *k.denom() as f64;
                        if !groups.is_empty() {
                            groups.direction_applied(&dir, k_f64);
                        }
                        if Dyadic::from_rational_exact(k).is_none() {
                            stats.nondyadic_steps += 1;
                        }
                        if verify_dual_each_iteration {
                            let what = if capped {
                                "VAC headroom-capped step"
                            } else {
                                "VAC step"
                            };
                            verify_dual(
                                current(&grown, problem).matrix,
                                current(&grown, problem).obj,
                                rc,
                                &format!("{what} {} k={}", stats.ept_steps, k),
                            );
                        }
                        crate::direction_log::record(
                            &dir,
                            stats.ept_steps,
                            stats.restarts,
                            theta.to_f64(),
                            k_f64,
                            rc.delta_zero().to_f64(),
                            source,
                        );
                        improved = true;
                        level_steps += 1;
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
                            cert.record(rc, current(&grown, problem).matrix, rc_fixed);
                        }
                        on_event(VacEvent::Step {
                            bound: to_r(rc.delta_zero()),
                            theta: to_r(theta),
                            ticks: ticks.elapsed(),
                            num_fixed: rc_fixed.len(),
                        });
                        // Only an uncapped step is tested against the tolerance here;
                        // the end of the theta level tests the capped ones too.
                        if !capped && step_gain_is_negligible(rc, step_entry_bound, tolerance) {
                            stats.tolerance_stops += 1;
                            stats.last_run_end = RunEnd::Tolerance;
                            if runs.restarts() {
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

                        // Reaching here means a successful EPT step was applied this iteration
                        // (Discard/Abort/no-conflict break out; EPT-abandon continues). The
                        // step changed `rc` only for `dir.dirty_vars()`, so patch the virtual
                        // seed base for those variables (§2.1).
                        // Without replay the trace stays empty, and propagation starts from
                        // the queues alone.
                        let replay_from = if propagation.replay {
                            replay_start
                        } else {
                            trail.len()
                        };
                        if propagation.retract {
                            // The suffix stays on the trail; a fallback
                            // records it for replay then.
                            root_cache.keep_suffix = true;
                            root_cache.retract_stats.eligible += 1;
                            last_conflict_row = conflict.map(|(c, _)| c);
                            replay_pending = false;
                        } else {
                            collect_replay(trail, replay_from, &mut replay, ticks);
                            replay_pending = !replay.is_empty();
                        }
                        root_cache.update_virtual_base_dirty(
                            rc,
                            theta,
                            dir.dirty_vars(),
                            dir.dirty_slacks(),
                            ticks,
                            groups,
                        );
                    }};
                }
                // An oracle direction, taken through the usual step. On a step
                // the iteration ends (`continue`). `$discard` runs when the
                // step computation gives the direction up, `$abandon` when the
                // step cannot be applied; either may diverge.
                macro_rules! oracle_step {
                    ($due:expr, $discard:block, $abandon:block) => {{
                        let found = $due && {
                            let found = oracle.direction(
                                &oracle_opts,
                                &OracleSite {
                                    matrix: current(&grown, problem).matrix,
                                    rc,
                                    theta,
                                    crisp: &crisp_set,
                                    le_allowance,
                                    rung: 0,
                                },
                                &mut dir,
                                ticks,
                                &mut stats.oracle,
                            );
                            on_event(VacEvent::Oracle {
                                bound: to_r(rc.delta_zero()),
                                theta: to_r(theta),
                                ticks: ticks.elapsed(),
                                num_fixed: rc_fixed.len(),
                                stall: false,
                                direction: found,
                            });
                            found
                        };
                        if found {
                            let step = match compute_step_size_with_buffers(
                                &dir,
                                rc,
                                ticks,
                                &crisp_set,
                                &mut ept_buffers,
                            ) {
                                EptStepResult::Step(k) => Some((k, false)),
                                EptStepResult::HeadroomCappedStep {
                                    applied_k,
                                    headroom_cap,
                                    target_k,
                                } => {
                                    prepare_headroom_capped_effects(
                                        &dir,
                                        applied_k,
                                        headroom_cap,
                                        target_k,
                                        rc,
                                        &crisp_set,
                                        &mut ept_buffers,
                                    );
                                    Some((applied_k, true))
                                }
                                EptStepResult::Infeasible => {
                                    cert.record_farkas_ray(&dir, nc);
                                    finish!(StopReason::Infeasible(
                                        InfeasibilitySource::ElementaryProjection
                                    ));
                                }
                                EptStepResult::Discard => {
                                    stats.oracle.discarded += 1;
                                    None
                                }
                            };
                            match step {
                                None => $discard,
                                Some((k, capped)) => {
                                    if !apply_ept_with_buffers(
                                        &dir,
                                        k,
                                        rc,
                                        ticks,
                                        &crisp_set,
                                        &mut ept_buffers,
                                    ) {
                                        stats.oracle.abandoned += 1;
                                        root_cache.invalidate_virtual_base();
                                        $abandon
                                    } else {
                                        stats.oracle.steps += 1;
                                        after_step!(k, capped, ORACLE_DIRECTION);
                                        continue;
                                    }
                                }
                            }
                        }
                    }};
                }
                if conflict.is_none() {
                    // A fixpoint: propagation finds no conflict at this theta.
                    // The oracle may still find the restricted LP infeasible.
                    // A direction that gives no step ends the level, as no
                    // direction does.
                    oracle_step!(oracle.at_fixpoint(&oracle_opts, theta, ticks), {}, {});
                    order.no_conflict();
                    // VAC-consistent at this theta level.
                    break;
                }

                // What propagating from the base cost, for weighing a
                // retraction against it.
                if !kept {
                    replay_spent = Some(ticks.elapsed() - pass_start);
                }
                let (mut conflict_c, mut kind) = conflict.unwrap();
                // From here on the pass only reads the trail.
                let trail: &Trail = trail;
                placements.reserve(crisp_set.len());
                let site = CutSite {
                    trail,
                    crisp: &crisp_set,
                    le_allowance,
                    walk_from: root_len.max(replay_start),
                    linear: propagation.linear_cuts,
                    minimize: propagation.cut_minimize,
                    placements: &placements,
                };
                stats.conflict_analyses += 1;
                if last_learned == Some(conflict_c) {
                    stats.conflicts_on_new_row += 1;
                } else if conflict_c.0 >= groups.first_learned_row() {
                    stats.conflicts_on_old_row += 1;
                }
                last_learned = None;
                queue.set_learned_last(propagation.learned_last, u32::MAX);

                // ── Phase 3: Conflict analysis ─────────────────────────────────
                // The per-column state of the loop takes in the columns the
                // last analysis added. Only where the pass ends right after:
                // the trail and the closure are borrowed until then, and a
                // learned row over a new column propagates in the next pass.
                macro_rules! sync_columns {
                    () => {{
                        let added = nv - crisp_set.len();
                        if added > 0 {
                            crate::trace_scope!("grow_columns");
                            for j in crisp_set.len()..nv {
                                crisp_set.push(None);
                                rc_fixed_set.push(None);
                                if let Some(scan) = rc_fix_scan_state.as_mut() {
                                    scan.push_column(VarId(j as u32), rc);
                                }
                            }
                            root_cache.add_columns(nv);
                            runs.columns_added(nv);
                            charge_span!(
                                ticks,
                                GROW_COLUMN_ALPHA * added as u64,
                                "grow_columns",
                                items = added as u64
                            );
                        }
                        // The literals learned in the pass, for the allowances.
                        for (e, a, t) in literals_added.drain(..) {
                            root_cache.add_literal(e, a, t);
                        }
                    }};
                }
                // `--test-columns`: a column `ℓ = [s_e ≥ t]` for the slack of
                // model row `e`, with its two defining rows, each introduced
                // in the proof by redundance on `ℓ`.
                macro_rules! test_column {
                    ($e:expr, $definition:expr) => {{
                        let (e, definition): (
                            ConstraintId,
                            [crate::slack_literals::DefiningRow; 2],
                        ) = ($e, $definition);
                        let j = push_run_column(&mut grown, problem, rc, ticks);
                        debug_assert_eq!(j.0 as usize, nv, "the column defined is the next");
                        nv += 1;
                        dir.grow_vars(nv);
                        conflict_buffers.grow_vars(nv);
                        groups.columns_added(nv);
                        learned.add_column(j);
                        stats.columns_added += 1;
                        for side in definition {
                            let c = push_run_row(
                                &mut grown,
                                problem,
                                &side.row.terms,
                                side.row.rhs,
                                rc,
                                groups,
                                ticks,
                            );
                            nc += 1;
                            dir.grow_constraints(nc);
                            conflict_buffers.grow_constraints(nc);
                            learned.add_introduced(
                                side.row,
                                crate::cuts::Introduction {
                                    var: j,
                                    value: side.value,
                                },
                                e,
                                c,
                            );
                        }
                        if groups.rows_added(nc, nv, false, ticks) {
                            queue = groups.new_queue();
                            queue.set_learned_last(
                                propagation.learned_last,
                                last_learned.map_or(u32::MAX, |c| c.0),
                            );
                        }
                    }};
                }
                // Cutting-planes analysis of this conflict (§9.5): the last
                // resolvent joins the matrix and the dual as a row, and the
                // direction is analysed from it as the conflicting row. `None`
                // when nothing new is learned.
                macro_rules! integer_analysis {
                    () => {{
                        let now = rc.delta_zero();
                        // The chains on which the last analysis wanted a
                        // literal at depth 2: blocked, with every row defining
                        // a literal on them, unless the bound rose since by
                        // enough (`block_rise_counts`).
                        if !family_blocks.1.is_empty()
                            && block_rise_counts(
                                family_blocks.0,
                                now,
                                level_entry_bound,
                                level_steps,
                                tolerance,
                            )
                        {
                            family_blocks.1.clear();
                        }
                        // Blocked when the next pass starts, since the root
                        // closure is in use until then.
                        to_block.append(&mut family_blocks.1);
                        if now > learn_stall.0 {
                            learn_stall = (now, 0);
                        }
                        if learn_stall.1 >= LEARN_STALL_ROWS {
                            // Rows learned without end, none raising the
                            // bound: learn none until it rises. Without
                            // literals on slacks, a row violated only through
                            // a slack's allowance cannot state it, and the
                            // analysis can learn a progression of such rows.
                            // With them it states every slack bound its
                            // conflict rests on, and no run is known to get
                            // here.
                            debug_assert!(
                                !slack_literals_on || learn_stall.1 > LEARN_STALL_ROWS,
                                "{LEARN_STALL_ROWS} rows learned with slack literals, none raising the bound"
                            );
                            if learn_stall.1 == LEARN_STALL_ROWS {
                                stats.learning_stalls += 1;
                                learn_stall.1 += 1;
                            }
                            false
                        } else {
                            let implicit = groups.implicit_zeros();
                            let cut_ctx = site.context(
                                rc,
                                current(&grown, problem),
                                groups.first_learned_row(),
                                learned,
                                implicit.as_deref(),
                                slack_literals_on.then_some(&learned.literals),
                            );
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
                            family_blocks.0 = now;
                            family_blocks.1.append(&mut cut_buffers.family_blocks);
                            match cut {
                                Some(row) if !learned.is_known(&row) => {
                                    // The literals on slacks the analysis created:
                                    // their columns, then their defining rows,
                                    // which precede the learned row in the chain.
                                    defining.clear();
                                    for literal in cut_buffers.new_literals.drain(..) {
                                        let j = push_run_column(&mut grown, problem, rc, ticks);
                                        debug_assert_eq!(
                                            j, literal.var,
                                            "the column the analysis named"
                                        );
                                        assert!(
                                            literal.chain_at != usize::MAX,
                                            "its rows are in the chain"
                                        );
                                        nv += 1;
                                        dir.grow_vars(nv);
                                        conflict_buffers.grow_vars(nv);
                                        groups.columns_added(nv);
                                        learned.add_column(j);
                                        stats.columns_added += 1;
                                        let mut rows = [ConstraintId(0); 2];
                                        for (side, defining_row) in literal.rows.iter().enumerate()
                                        {
                                            rows[side] = push_run_row(
                                                &mut grown,
                                                problem,
                                                &defining_row.row.terms,
                                                defining_row.row.rhs,
                                                rc,
                                                groups,
                                                ticks,
                                            );
                                            nc += 1;
                                            dir.grow_constraints(nc);
                                            conflict_buffers.grow_constraints(nc);
                                            defining.push((
                                                literal.chain_at + side,
                                                rows[side],
                                                j,
                                                literal.e,
                                            ));
                                        }
                                        if let Some(registry) =
                                            slack_literals_on.then_some(&mut learned.literals)
                                        {
                                            let created = SlackLiteral { var: j, rows };
                                            let width = literal.rows[1]
                                                .row
                                                .terms
                                                .iter()
                                                .find(|&&(k, _)| k == j)
                                                .map(|&(_, c)| c);
                                            literal_forms.extend(
                                                width
                                                    .and_then(|w| {
                                                        linearization(literal.e, j, literal.t, w)
                                                    })
                                                    .into_iter()
                                                    .flatten()
                                                    .zip(rows),
                                            );
                                            let [lower, higher] =
                                                registry.insert(literal.e, literal.t, created);
                                            literals_added.push((literal.e, rows[0], literal.t));
                                            // The ordering rows to its neighbours,
                                            // through which a false literal makes
                                            // the higher ones false.
                                            let this = (literal.t, created);
                                            if let Some(lower) = lower {
                                                let (row, derivation) = ordering_row(lower, this);
                                                ordering.push((literal.e, j, row, derivation));
                                            }
                                            if let Some(higher) = higher {
                                                let (row, derivation) = ordering_row(this, higher);
                                                ordering.push((
                                                    literal.e,
                                                    higher.1.var,
                                                    row,
                                                    derivation,
                                                ));
                                            }
                                        }
                                    }
                                    let c = push_run_row(
                                        &mut grown, problem, &row.terms, row.rhs, rc, groups, ticks,
                                    );
                                    nc += 1;
                                    dir.grow_constraints(nc);
                                    conflict_buffers.grow_constraints(nc);
                                    // Its slack form, propagated by its own family.
                                    let mut form_added = false;
                                    if let Some(form) = cut_buffers.slack_form.take()
                                        && groups.add_slack_form(
                                            c,
                                            &form,
                                            current(&grown, problem).matrix,
                                        )
                                    {
                                        form_added = true;
                                        stats.slack_rows.violated +=
                                            u64::from(cut_buffers.slack_violated);
                                        // The form reads its slacks' rows: a family
                                        // owning one gives it back to the rows.
                                        to_release.extend(
                                            form.slacks
                                                .iter()
                                                .map(|&(e, _)| e)
                                                .filter(|&e| groups.is_owned(e)),
                                        );
                                    }
                                    // The literals' `ℓ ⇔ s ≥ t`, over their slacks.
                                    for (form, row) in literal_forms.drain(..) {
                                        let e = form.slacks[0].0;
                                        if groups.releasable(e)
                                            && groups.add_slack_form(
                                                row,
                                                &form,
                                                current(&grown, problem).matrix,
                                            )
                                        {
                                            form_added = true;
                                            if groups.is_owned(e) {
                                                to_release.push(e);
                                            }
                                        }
                                    }
                                    // The ordering rows of the literals created,
                                    // after the row learned with them.
                                    ordering_at.clear();
                                    for (_, _, row, _) in &ordering {
                                        ordering_at.push(push_run_row(
                                            &mut grown, problem, &row.terms, row.rhs, rc, groups,
                                            ticks,
                                        ));
                                        nc += 1;
                                        dir.grow_constraints(nc);
                                        conflict_buffers.grow_constraints(nc);
                                    }
                                    if groups.rows_added(nc, nv, form_added, ticks) {
                                        queue = groups.new_queue();
                                    } else {
                                        queue.clear();
                                    }
                                    // The new row propagates first in the next
                                    // pass, for the conflict it causes.
                                    queue.set_learned_last(propagation.learned_last, c.0);
                                    learned.add_chain(cut_chain.drain(..), c, &defining);
                                    for ((e, var, row, derivation), &at) in
                                        ordering.drain(..).zip(&ordering_at)
                                    {
                                        learned.add_derived(row, derivation, at, (var, e));
                                        stats.ordering_rows += 1;
                                    }
                                    stats.learned_rows += 1;
                                    learn_stall.1 += 1;
                                    cut_buffers.slack_bound_literals |=
                                        cut_buffers.kind & LearnedKind::VIOLATED == 0;
                                    stats.learned_kinds[cut_buffers.kind as usize] += 1;
                                    let (shape, len) = cut_buffers.shape;
                                    stats.learned_shapes[shape as usize] += 1;
                                    stats.learned_shape_literals[shape as usize] += len;
                                    last_learned = Some(c);
                                    if let Some(definition) = hook.column_for(
                                        problem.matrix,
                                        conflict_c,
                                        model_rows,
                                        VarId(nv as u32),
                                    ) {
                                        test_column!(conflict_c, definition);
                                    }
                                    // A group may price the rows just added.
                                    cert.stream_learned(
                                        learned,
                                        current(&grown, problem).matrix,
                                    );
                                    true
                                }
                                _ => false,
                            }
                        }
                    }};
                }
                let in_analysis = propagation.cuts.in_analysis();
                let integer_first = propagation.cuts.integer_first(integer_level);
                // A learned row that the trail violates is the conflict: the
                // direction is analysed from it. One whose derivation read a
                // slack's upper bound is usually satisfied here, because the
                // bound is substituted out and a model row has already forced
                // the literal it would force. Propagate the pass again, learned
                // rows first, for the conflict it causes.
                if integer_first && integer_analysis!() {
                    // A row over a new column conflicts in the next pass.
                    if cut_buffers.kind & LearnedKind::VIOLATED == 0 || crisp_set.len() < nv {
                        sync_columns!();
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
                        matrix: current(&grown, problem).matrix,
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
                    integer_level |= propagation.cuts.fallback_holds_for_level();
                    if integer_analysis!() {
                        sync_columns!();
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
                stats.cut_lost_conflicts = cut_buffers.lost_conflicts;
                stats.cut_unresolved = cut_buffers.unresolved;
                stats.cut_unresolved_virtual = cut_buffers.unresolved_virtual;
                stats.cut_unresolved_causes = cut_buffers.unresolved_causes;
                stats.cut_literal_substitutions = cut_buffers.literal_substitutions;
                stats.cut_slack_expansions = cut_buffers.slack_expansions;
                stats.cut_slack_reductions = cut_buffers.slack_reductions;
                stats.cut_explained_prepared = cut_buffers.explained_prepared;
                stats.cut_explained_unchanged = cut_buffers.explained_unchanged;
                stats.cut_implicit_resolved = cut_buffers.implicit_resolved;
                stats.cut_minimized_literals = cut_buffers.minimizer.removed;
                if matches!(ca_result, ConflictAnalysisResult::Abort) {
                    if propagation.cuts.learns_and_stops() {
                        let implicit = groups.implicit_zeros();
                        let cut_ctx = site.context(
                            rc,
                            current(&grown, problem),
                            groups.first_learned_row(),
                            learned,
                            implicit.as_deref(),
                            None,
                        );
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
                    integer_level |= propagation.cuts.fallback_holds_for_level();
                    if integer_analysis!() {
                        sync_columns!();
                        continue;
                    }
                }

                // ── Phase 4: Compute step size ─────────────────────────────────
                let (k, capped) = match selected_result {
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
                        let (total_vars, slack_info) = report_discard(&dir, rc, problem.var_names);
                        stats.discarded_directions += 1;
                        if propagation.cuts.learns_and_stops() {
                            let implicit = groups.implicit_zeros();
                            let cut_ctx = site.context(
                                rc,
                                current(&grown, problem),
                                groups.first_learned_row(),
                                learned,
                                implicit.as_deref(),
                                None,
                            );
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
                        (k, false)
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
                        (applied_k, true)
                    }
                };
                if !apply_ept_with_buffers(&dir, k, rc, ticks, &crisp_set, &mut ept_buffers) {
                    crate::debug_eprintln!(
                        "[EPT] abandoned{}: marked offending variables rounding_zero",
                        if capped { " after headroom cap" } else { "" }
                    );
                    stats.blocked_epts += 1;
                    block_rounding_introducers(&dir, rc, &ept_buffers, theta, conflict_c, kind, k);
                    // The abandon path can mark rounding-zero outside the
                    // step's dirty set; force a seed-base rebuild (§2.1).
                    root_cache.invalidate_virtual_base();
                    consecutive_discards = 0;
                    continue;
                }
                cut_buffers.slack_bound_literals = false;
                after_step!(k, capped, conflict_c);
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
                let moved = runs.perturb_level(
                    current(&grown, problem).matrix,
                    rc,
                    theta,
                    Fixings {
                        upper_bound,
                        crisp_set: &crisp_set,
                        set: &mut rc_fixed_set,
                        list: rc_fixed,
                        cert,
                    },
                    ticks,
                    stats,
                );
                if moved > 0 {
                    if upper_bound.is_some() {
                        cert.record(rc, current(&grown, problem).matrix, rc_fixed);
                        rc_fix_scan_state = Some(RcFixScan::new(nv, rc, &rc_fixed_set));
                    }
                    // The move can lower the bound: count rows learned
                    // without a gain from here.
                    learn_stall = (rc.delta_zero(), 0);
                    root_cache.wake_all_rows();
                    // The move changed reduced costs outside any step.
                    root_cache.invalidate_virtual_base();
                }
                crate::trace_scope!("theta_schedule");
                // A seed base current at this theta follows it down by a
                // patch; otherwise the next pass rebuilds it.
                let lowering = root_cache.lowering_ready(theta, rc_fixed.len());
                let below = if lowering {
                    root_cache.largest_rc_below(rc, theta, ticks)
                } else {
                    largest_rc_below(nv, rc, theta, ticks)
                };
                let Some(best_rc) = below else {
                    stats.last_run_end = RunEnd::NoReducedCost;
                    break;
                };
                let lower = next_theta(theta, best_rc, theta_divisor);
                if lowering {
                    root_cache.begin_lowering(rc, theta, lower, ticks);
                }
                theta = lower;
                rc.reset_rounding_zero_flags();
                root_cache.unblock_rows(rc);
                reblock_chains = true;
                root_cache.clear_le_suppression();
                if lowering {
                    root_cache.lower_theta(rc, theta, ticks, groups);
                }
            }
        }
        // Work held for a run's end is done only if another run may use it.
        // Rows it adds serve the runs that follow anyway; if none would, they
        // earn one of their own, after the stall oracle and the perturbations.
        let rows_added = runs.may_restart(stats)
            && groups.run_ended(problem.matrix, &root_cache.root_trail, ticks);
        if runs.restart(rc, ticks, stats, &mut order) {
            theta = initial_theta(nv, rc, &crisp_set);
            rc.reset_rounding_zero_flags();
            root_cache.unblock_rows(rc);
            reblock_chains = true;
            root_cache.clear_le_suppression();
            // The seed base is rebuilt when theta changes, which a restart
            // at the theta the run ended at would not do, leaving the `≤`
            // sides of the suppression just cleared switched off.
            root_cache.invalidate_virtual_base();
            continue 'run;
        }
        // The restarts would end the solve here. First a direction from the
        // oracle, at a ladder of thresholds from the largest reduced cost
        // down (`OracleOptions::stall_tries`): the restricted problem at a
        // threshold above the one the run ended at frees more columns.
        if oracle.stall_due(&oracle_opts) {
            crate::trace_scope!("oracle_stall");
            stats.oracle.stall_ladders += 1;
            let mut eps = oracle.ladder_top(&oracle_opts, initial_theta(nv, rc, &crisp_set));
            let mut stepped = false;
            let mut rung_index = 0u32;
            while eps > azero() && oracle.applies(&oracle_opts, eps, ticks) {
                // A rung that crossed the solve's tick budget or deadline ends
                // the ladder, as the budget ends any other phase.
                if ticks.budget_exceeded() {
                    finish!(StopReason::BudgetExhausted);
                }
                stats.oracle.stall_rungs += 1;
                rung_index += 1;
                let before = ticks.elapsed();
                root_cache.allowances_at(rc, eps, &mut stall_allowance, ticks);
                oracle.charge_own(ticks.elapsed() - before, &mut stats.oracle);
                let found = oracle.direction(
                    &oracle_opts,
                    &OracleSite {
                        matrix: current(&grown, problem).matrix,
                        rc,
                        theta: eps,
                        crisp: &crisp_set,
                        le_allowance: &stall_allowance,
                        rung: rung_index,
                    },
                    &mut dir,
                    ticks,
                    &mut stats.oracle,
                );
                on_event(VacEvent::Oracle {
                    bound: to_r(rc.delta_zero()),
                    theta: to_r(eps),
                    ticks: ticks.elapsed(),
                    num_fixed: rc_fixed.len(),
                    stall: true,
                    direction: found,
                });
                if found {
                    let step = match compute_step_size_with_buffers(
                        &dir,
                        rc,
                        ticks,
                        &crisp_set,
                        &mut ept_buffers,
                    ) {
                        EptStepResult::Step(k) => Some((k, false)),
                        EptStepResult::HeadroomCappedStep {
                            applied_k,
                            headroom_cap,
                            target_k,
                        } => {
                            prepare_headroom_capped_effects(
                                &dir,
                                applied_k,
                                headroom_cap,
                                target_k,
                                rc,
                                &crisp_set,
                                &mut ept_buffers,
                            );
                            Some((applied_k, true))
                        }
                        EptStepResult::Infeasible => {
                            cert.record_farkas_ray(&dir, nc);
                            finish!(StopReason::Infeasible(
                                InfeasibilitySource::ElementaryProjection
                            ));
                        }
                        EptStepResult::Discard => {
                            stats.oracle.discarded += 1;
                            None
                        }
                    };
                    if let Some((k, capped)) = step {
                        if apply_ept_with_buffers(&dir, k, rc, ticks, &crisp_set, &mut ept_buffers)
                        {
                            if capped {
                                apply_prepared_headroom_capped_effects(rc, &ept_buffers);
                            }
                            stats.oracle.steps += 1;
                            stats.ept_steps += 1;
                            // The bookkeeping of any accepted step (`after_step!`)
                            // that applies outside a theta level.
                            let k_f64 = *k.numer() as f64 / *k.denom() as f64;
                            if !groups.is_empty() {
                                groups.direction_applied(&dir, k_f64);
                            }
                            if Dyadic::from_rational_exact(k).is_none() {
                                stats.nondyadic_steps += 1;
                            }
                            if verify_dual_each_iteration {
                                verify_dual(
                                    current(&grown, problem).matrix,
                                    current(&grown, problem).obj,
                                    rc,
                                    &format!("oracle stall step {} k={}", stats.ept_steps, k),
                                );
                            }
                            crate::direction_log::record(
                                &dir,
                                stats.ept_steps,
                                stats.restarts,
                                eps.to_f64(),
                                k_f64,
                                rc.delta_zero().to_f64(),
                                ORACLE_DIRECTION,
                            );
                            if let (Some(ub), Some(scan)) =
                                (upper_bound, rc_fix_scan_state.as_mut())
                            {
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
                                cert.record(rc, current(&grown, problem).matrix, rc_fixed);
                            }
                            on_event(VacEvent::Step {
                                bound: to_r(rc.delta_zero()),
                                theta: to_r(eps),
                                ticks: ticks.elapsed(),
                                num_fixed: rc_fixed.len(),
                            });
                            stepped = true;
                            break;
                        }
                        stats.oracle.abandoned += 1;
                        rc.reset_rounding_zero_flags();
                    }
                }
                match eps.checked_div_int(2) {
                    Some(e) => eps = e,
                    None => break,
                }
            }
            oracle.ladder_done(stepped.then_some(eps));
            if !stepped && ticks.budget_exceeded() {
                finish!(StopReason::BudgetExhausted);
            }
            if stepped {
                stats.oracle.stall_steps += 1;
                learn_stall = (rc.delta_zero(), 0);
                runs.begin_after_move(rc, ticks, stats);
                theta = initial_theta(nv, rc, &crisp_set);
                rc.reset_rounding_zero_flags();
                root_cache.unblock_rows(rc);
                reblock_chains = true;
                root_cache.clear_le_suppression();
                root_cache.invalidate_virtual_base();
                root_cache.wake_all_rows();
                continue 'run;
            }
        }
        // Then move the dual solution and run again from there.
        if let Some(moved) = runs.perturb_run(
            current(&grown, problem).matrix,
            rc,
            Fixings {
                upper_bound,
                crisp_set: &crisp_set,
                set: &mut rc_fixed_set,
                list: rc_fixed,
                cert,
            },
            ticks,
            stats,
        ) {
            if upper_bound.is_some() {
                cert.record(rc, current(&grown, problem).matrix, rc_fixed);
                // The moves fixed columns outside the scan and changed
                // reduced costs throughout: seed it afresh, as after F∅IC.
                rc_fix_scan_state = Some(RcFixScan::new(nv, rc, &rc_fixed_set));
            }
            if moved > 0 {
                learn_stall = (rc.delta_zero(), 0);
                runs.begin_after_move(rc, ticks, stats);
                theta = initial_theta(nv, rc, &crisp_set);
                rc.reset_rounding_zero_flags();
                root_cache.unblock_rows(rc);
                reblock_chains = true;
                root_cache.clear_le_suppression();
                root_cache.invalidate_virtual_base();
                root_cache.wake_all_rows();
                continue 'run;
            }
        }
        if rows_added {
            stats.earned_runs += 1;
            runs.begin_after_move(rc, ticks, stats);
            theta = initial_theta(nv, rc, &crisp_set);
            rc.reset_rounding_zero_flags();
            root_cache.unblock_rows(rc);
            reblock_chains = true;
            root_cache.clear_le_suppression();
            root_cache.invalidate_virtual_base();
            root_cache.wake_all_rows();
            continue 'run;
        }
        break;
    }
    if restore_best(&runs.best, rc, rc_fixed, &crisp_set) {
        stats.perturb_restored = true;
    }

    // Hand the interleaved BC-forced literal log to the certificate so both the
    // terminal verifier below and the downstream prooflog emitter consume it as a
    // solver fact (no re-propagation on the proof path). A variable may be *both*
    // BC-forced (rows force it) and rc-fixed (the scan also fixed it); it stays in
    // `bc_forced`, and the emitter derives it via the simpler BC `rup` unit and
    // skips its redundant reduced-cost `pol`.
    cert.stream_bc(&mut root_cache.bc_log);
    cert.stream_learned(learned, current(&grown, problem).matrix);
    if cert.enabled {
        cert.bc_forced = std::mem::take(&mut root_cache.bc_log);
    }

    // Termination: when verification is requested, validate the full
    // reduced-cost-fixing certificate against the original instance — every fixing
    // re-proven from its own stored multipliers. Collection-only callers (FFI
    // export) skip this self-check and just keep the collected groups.
    if verify_dual_each_iteration && let Some(ub) = upper_bound {
        verify_rc_fix_certificate(
            &current(&grown, problem),
            current(&grown, problem).obj,
            ub,
            cert,
        );
    }

    // Final dual verification. The identity is checked after every
    // EPT step and FOIC pass above; this closing check also covers the case where
    // the solve converged with no improving step (so no per-iteration check fired).
    // Unit-row multipliers make the identity exact with either fixing mechanism.
    if verify_dual_each_iteration {
        verify_dual(
            current(&grown, problem).matrix,
            current(&grown, problem).obj,
            rc,
            "converged",
        );
    }

    // Export the crisp closure (rc-fixed ∪ BC-forced) so the prooflog emitter can
    // fold exactly the BC-forced variables banked into δ_∅, rather than rebuilding
    // a (possibly over-forcing) maximal closure. This is the convergence exit;
    // `finish!` exports the same way for every early one. An rc-fixing made after
    // the last `prepare_pass` is not in `crisp_set` here either, so the rc-fixed
    // literals are added as on the early exits.
    if let Some(out) = out_crisp {
        export_closure(out, &crisp_set, rc_fixed);
    }

    groups.report(stats);
    learned.matrix = grown.map(|g| g.matrix);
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
            var_names: crate::model::VarNames::empty(),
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
            var_names: crate::model::VarNames::empty(),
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
            var_names: crate::model::VarNames::empty(),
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
                false,
            )
        });

        assert!(!improved);
        assert_eq!(rc.rc1(fixed), r(5));
        assert_eq!(rc.rc1(live), r(1));
        assert_eq!(rc.rc_slack(c), r(0));
    }
}
