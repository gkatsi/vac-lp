//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack_with_buffers};
use crate::model::{ConstraintId, Problem};
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
use crate::reduced_costs::ReducedCosts;
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use crate::ticks::{
    TickCounter,
    costs::{FIX_COLUMN_ALPHA, PROP_ALPHA, PROP_BETA},
};
use crate::trail::{PropQueue, PropagationKind, Trail};
use std::fmt::Write;

/// Outcome of propagating one constraint.
/// Why a constraint conflict was detected.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ConflictKind {
    /// LHS_max < residual: the constraint cannot be satisfied (σ = +1).
    Undershoot,
    /// LHS_min > residual, equality only: the constraint is over-satisfied (σ = −1).
    Overshoot,
    /// y_c > rc_slack: the LP dual multiplier needs updating (σ = +1).
    LpDual,
}

impl ConflictKind {
    /// The sign σ used in conflict analysis: +1 for Undershoot/LpDual, −1 for Overshoot.
    pub fn overshoot(self) -> bool {
        matches!(self, ConflictKind::Overshoot)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PropResult {
    Ok,
    Conflict {
        constraint: ConstraintId,
        kind: ConflictKind,
    },
}

pub struct PropagationBuffers {
    knapsack_vars: Vec<KnapsackVar>,
    forcings: Vec<(crate::model::VarId, bool, bool)>,
    forcing_stamp: Vec<u32>,
    forcing_data: Vec<(bool, bool)>,
    forcing_generation: u32,
    ordered_forcings: Vec<(crate::model::VarId, bool, bool)>,
    constraint_str: String,
    debug_output: bool,
    knapsack: KnapsackBuffers,
}

impl Default for PropagationBuffers {
    fn default() -> Self {
        Self {
            knapsack_vars: Vec::new(),
            forcings: Vec::new(),
            forcing_stamp: Vec::new(),
            forcing_data: Vec::new(),
            forcing_generation: 0,
            ordered_forcings: Vec::new(),
            constraint_str: String::new(),
            debug_output: crate::debug::debug_output_enabled(),
            knapsack: KnapsackBuffers::default(),
        }
    }
}

impl PropagationBuffers {
    fn begin_forcing_generation(&mut self) {
        self.forcing_generation = self.forcing_generation.wrapping_add(1);
        if self.forcing_generation == 0 {
            self.forcing_stamp.fill(0);
            self.forcing_generation = 1;
        }
    }

    #[inline]
    fn forcing(&self, j: crate::model::VarId) -> Option<(bool, bool)> {
        let index = j.0 as usize;
        (self.forcing_stamp.get(index) == Some(&self.forcing_generation))
            .then(|| self.forcing_data[index])
    }

    #[inline]
    fn record_forcing(&mut self, j: crate::model::VarId, val: bool, is_lp: bool) {
        let index = j.0 as usize;
        if self.forcing_stamp.len() <= index {
            self.forcing_stamp.resize(index + 1, 0);
            self.forcing_data.resize(index + 1, (false, false));
        }
        self.forcing_stamp[index] = self.forcing_generation;
        self.forcing_data[index] = (val, is_lp);
    }
}

pub struct PropagationContext<'a> {
    pub problem: &'a Problem<'a>,
    pub trail: &'a mut Trail,
    /// Incremental per-constraint slack, kept in sync with `trail` as
    /// propagation fixes variables (§1.1).
    pub slack: &'a mut crate::constraint_slack::ConstraintSlack,
    pub rc: &'a ReducedCosts,
    pub theta: Option<ActiveScalar>,
    pub ticks: &'a mut TickCounter,
}

struct PreparedPropagation {
    residual: ActiveScalar,
    is_eq: bool,
}

fn fill_knapsack_vars(
    out: &mut Vec<KnapsackVar>,
    matrix: &crate::sparse::ConstraintMatrix,
    c_id: ConstraintId,
    rc: &ReducedCosts,
    trail: &Trail,
) {
    out.clear();
    out.reserve(matrix.row_len(c_id));
    for (j, a_j) in matrix.row(c_id) {
        if !trail.is_fixed(j) {
            out.push(KnapsackVar {
                id: j,
                a_j,
                c_j: rc.knapsack_cost(j),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_forcings(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    slack: &mut crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
    enqueue_constraint: &mut impl FnMut(ConstraintId),
    buffers: &mut PropagationBuffers,
    vname: &impl Fn(crate::model::VarId) -> String,
) -> PropResult {
    let antecedent_end = trail
        .len()
        .try_into()
        .expect("trail length must fit in the reason representation");
    buffers.begin_forcing_generation();
    buffers.ordered_forcings.clear();

    for index in 0..buffers.forcings.len() {
        let (j, val, is_lp) = buffers.forcings[index];
        if let Some((prev, _)) = buffers.forcing(j) {
            if prev != val {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
        } else {
            buffers.record_forcing(j, val, is_lp);
            buffers.ordered_forcings.push((j, val, is_lp));
        }
    }

    for &(j, val, is_lp) in &buffers.ordered_forcings {
        if trail.is_fixed(j) {
            if trail.value(j) != Some(val) {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
            continue;
        }

        let reason = if is_lp { "LP-rc" } else { "bound" };
        if buffers.debug_output {
            eprintln!(
                "[PROP] C{} ({}) → {}={} [{}]",
                c_id.0,
                buffers.constraint_str,
                vname(j),
                val as u8,
                reason,
            );
        }
        let kind = if is_lp {
            PropagationKind::Knapsack
        } else {
            PropagationKind::Bound
        };
        trail.push_propagated(j, val, c_id, kind, antecedent_end);

        // Both loops below walk `j`'s column: the slack patch touches every row
        // containing `j`, then the re-enqueue visits the same rows again — two
        // passes, hence `2 · degree`.
        let degree = problem.var_index.degree(j);
        charge_span!(
            ticks,
            2 * FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = 2 * degree
        );

        slack.on_fix(problem.var_index, j, val);

        for other_c in problem.var_index.constraints_of(j) {
            if other_c != c_id {
                enqueue_constraint(other_c);
            }
        }
    }

    buffers.forcings.clear();
    PropResult::Ok
}

/// Propagate constraint `c_id`.
///
/// Reads the trail to determine which variables are fixed, computes the
/// residual, enforces bound-tightening, then runs the knapsack LP propagator.
/// Any forced assignments are pushed onto `trail` (with reason `c_id`) and
/// their other constraints are added to `queue` (excluding `c_id` itself).
pub fn propagate_constraint(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    theta: Option<ActiveScalar>,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let mut buffers = PropagationBuffers::default();
    let mut slack = crate::constraint_slack::ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, trail);
    let mut ctx = PropagationContext {
        problem,
        trail,
        slack: &mut slack,
        rc,
        theta,
        ticks,
    };
    propagate_constraint_with_buffers(c_id, &mut ctx, &mut buffers, queue)
}

pub fn propagate_constraint_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    let mut enqueue = |other_c| queue.enqueue(other_c);
    propagate_constraint_with_enqueuer(c_id, ctx, buffers, &mut enqueue)
}

fn propagate_constraint_with_enqueuer(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    enqueue_constraint: &mut impl FnMut(ConstraintId),
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    let prepared = match bound_consistency::<false>(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        buffers,
    ) {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };

    fill_knapsack_vars(
        &mut buffers.knapsack_vars,
        ctx.problem.matrix,
        c_id,
        ctx.rc,
        ctx.trail,
    );

    let slack_price = if prepared.is_eq {
        None
    } else {
        Some(ctx.rc.rc_slack(c_id))
    };
    let y_c = solve_knapsack_with_buffers(
        &buffers.knapsack_vars,
        slack_price,
        prepared.residual,
        ctx.ticks,
        &mut buffers.knapsack,
    );

    let lp_active = ctx.theta.is_none_or(|th| y_c > th);
    if y_c > ctx.rc.rc_slack(c_id) && lp_active {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::LpDual,
        };
    }

    if lp_active {
        for &(j, val) in buffers.knapsack.forced() {
            buffers.forcings.push((j, val, true));
        }
    }

    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        enqueue_constraint,
        buffers,
        &vname,
    )
}

/// Propagate only the bound-consistency part of a constraint.
///
/// This runs steps 1 and 2 of propagation, but skips the LP reduced-cost
/// deductions and LP-dual conflict checks from step 3. The forcing scan runs
/// to the row's own fixpoint (`forcing_scan_fixpoint`), so one call yields
/// every bound-consistency inference the row supports — this is the complete
/// propagator the root BC closure is built with.
pub fn propagate_bounds_only(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let mut buffers = PropagationBuffers::default();
    let mut slack = crate::constraint_slack::ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, trail);
    let mut ctx = PropagationContext {
        problem,
        trail,
        slack: &mut slack,
        rc,
        theta: None,
        ticks,
    };
    propagate_bounds_only_with_buffers(c_id, &mut ctx, &mut buffers, queue)
}

pub fn propagate_bounds_only_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    let mut enqueue = |other_c| queue.enqueue(other_c);
    propagate_bounds_only_with_enqueuer::<true>(c_id, ctx, buffers, &mut enqueue)
}

fn propagate_bounds_only_with_enqueuer<const WITHIN_ROW_FIXPOINT: bool>(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    enqueue_constraint: &mut impl FnMut(ConstraintId),
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    match bound_consistency::<WITHIN_ROW_FIXPOINT>(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        buffers,
    ) {
        Ok(_) => {}
        Err(result) => return result,
    };
    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        enqueue_constraint,
        buffers,
        &vname,
    )
}

pub fn propagate_bounds_split_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    bound_queue: &mut PropQueue,
    knapsack_queue: &mut PropQueue,
) -> PropResult {
    let mut enqueue = |other_c| bound_queue.enqueue(other_c);
    // Entry-state scan (not the fixpoint): these forcings land on the working
    // trail as conflict-analysis reasons — see `forcing_scan_fixpoint`.
    let result = propagate_bounds_only_with_enqueuer::<false>(c_id, ctx, buffers, &mut enqueue);
    if matches!(result, PropResult::Ok) {
        knapsack_queue.enqueue(c_id);
    }
    result
}

pub fn propagate_knapsack_split_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    bound_queue: &mut PropQueue,
    _knapsack_queue: &mut PropQueue,
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    // A row with no unfixed variables has a degenerate knapsack LP: there is no
    // variable left to force, and the bound pass (drained before any knapsack
    // item) has already settled feasibility. Skip the gather and solve entirely
    // (§2.1) — 80–99% of knapsack calls on problem/judgment. Every unfixed var
    // has a nonzero coefficient, so it contributes to lhs_max (a>0) or lhs_min
    // (a<0); both zero ⟺ the row is fully fixed. Uses existing state, so the
    // check adds no per-fix maintenance.
    if ctx.slack.lhs_max(c_id) == 0 && ctx.slack.lhs_min(c_id) == 0 {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    // The driver (vac.rs) drains `bound_queue` to empty before dequeuing any
    // knapsack item, so the whole problem is at a bound-consistency fixpoint
    // whenever this runs: `c_id` is already bound-consistent and its feasibility
    // test cannot fail here. We therefore skip the bound pass entirely and read
    // the incrementally-maintained residual directly (O(1)); only the knapsack
    // LP step (step 3) remains.
    let is_eq = ctx.problem.matrix.is_equality(c_id);
    let residual = ActiveScalar::from(ctx.slack.residual(c_id));
    if buffers.debug_output {
        build_constraint_debug_str(c_id, ctx.problem, ctx.trail, buffers);
    }

    fill_knapsack_vars(
        &mut buffers.knapsack_vars,
        ctx.problem.matrix,
        c_id,
        ctx.rc,
        ctx.trail,
    );

    let slack_price = if is_eq {
        None
    } else {
        Some(ctx.rc.rc_slack(c_id))
    };
    let y_c = solve_knapsack_with_buffers(
        &buffers.knapsack_vars,
        slack_price,
        residual,
        ctx.ticks,
        &mut buffers.knapsack,
    );

    let lp_active = ctx.theta.is_none_or(|th| y_c > th);
    if y_c > ctx.rc.rc_slack(c_id) && lp_active {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::LpDual,
        };
    }

    buffers.forcings.clear();
    if lp_active {
        for &(j, val) in buffers.knapsack.forced() {
            buffers.forcings.push((j, val, true));
        }
    }

    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let mut enqueue = |other_c| bound_queue.enqueue(other_c);
    apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        &mut enqueue,
        buffers,
        &vname,
    )
}

/// Render constraint `c_id` into `buffers.constraint_str` for debug output, e.g.
/// `2x[1]+y[U]-z[0]≥3` (value tags: 1/0/U for fixed-true/fixed-false/unfixed).
///
/// Called only when propagation debug output is enabled.
fn build_constraint_debug_str(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    buffers: &mut PropagationBuffers,
) {
    buffers.constraint_str.clear();
    let matrix = problem.matrix;
    let vname = |j: crate::model::VarId| -> String {
        problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    for (idx, (k, a)) in matrix.row(c_id).enumerate() {
        let val = match trail.value(k) {
            Some(true) => "1",
            Some(false) => "0",
            None => "U",
        };
        if idx > 0 && a > 0 {
            buffers.constraint_str.push('+');
        }
        if a == 1 {
            let _ = write!(buffers.constraint_str, "{}[{}]", vname(k), val);
        } else if a == -1 {
            let _ = write!(buffers.constraint_str, "-{}[{}]", vname(k), val);
        } else {
            let _ = write!(buffers.constraint_str, "{}{}[{}]", a, vname(k), val);
        }
    }
    let op = if matrix.is_equality(c_id) { '=' } else { '≥' };
    let _ = write!(buffers.constraint_str, "{}{}", op, matrix.rhs(c_id));
}

/// Step 1: the constant-time bound-consistency feasibility test.
///
/// `residual = rhs − Σ_{fixed to 1} a_ij`, `lhs_max = Σ_{unfixed,a>0} a_ij` and
/// `lhs_min = Σ_{unfixed,a<0} a_ij` are maintained incrementally (§1.1), so this
/// is an O(1) read rather than a row scan. Returns a conflict if the row cannot
/// be satisfied under the current partial assignment.
///
/// `#[inline(always)]`: O(1) on the hottest propagation path; once
/// `bound_consistency` gained its second (fixpoint) instantiation the inliner
/// started outlining this even under a plain `#[inline]` hint, costing ~4% of
/// executed instructions on `problem.lp` in call overhead.
#[inline(always)]
fn check_bound_feasibility(
    c_id: ConstraintId,
    matrix: &crate::sparse::ConstraintMatrix,
    slack: &crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
) -> Result<(), PropResult> {
    charge_span!(ticks, PROP_BETA, "constraint_prop");

    let residual = slack.residual(c_id);
    if slack.lhs_max(c_id) < residual {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Undershoot,
        });
    }
    if matrix.is_equality(c_id) && slack.lhs_min(c_id) > residual {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Overshoot,
        });
    }
    Ok(())
}

/// Steps 1-2: feasibility test followed by the bound-consistency forcing scan.
///
/// Checks feasibility (`check_bound_feasibility`), then collects the variables
/// the row forces into `buffers.forcings` (tagged `false` = bound consistency,
/// as opposed to `true` = LP reduced cost from the knapsack step). The forcing
/// scan is skipped entirely when the slack proves no variable can be forced
/// (`lhs_max − max_abs ≥ residual` for inequalities), and only charged when it
/// actually runs. Returns the residual and `is_eq` for the caller's subsequent
/// knapsack step.
///
/// `WITHIN_ROW_FIXPOINT` selects the scan (see `forcing_scan_fixpoint` for why
/// both exist): `true` runs the row to its own forcing fixpoint and detects
/// cascade infeasibility — required for the root BC closure to be complete;
/// `false` runs the historical single entry-state pass — required wherever the
/// forcings become conflict-analysis reasons. A const generic (not a runtime
/// flag) so the dominant `false` instantiation compiles to exactly the
/// pre-fixpoint hot path.
fn bound_consistency<const WITHIN_ROW_FIXPOINT: bool>(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    slack: &crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
) -> Result<PreparedPropagation, PropResult> {
    let matrix = problem.matrix;
    let is_eq = matrix.is_equality(c_id);

    if buffers.debug_output {
        build_constraint_debug_str(c_id, problem, trail, buffers);
    }

    check_bound_feasibility(c_id, matrix, slack, ticks)?;

    let residual = slack.residual(c_id);
    let lhs_max = slack.lhs_max(c_id);
    let lhs_min = slack.lhs_min(c_id);

    // Collect forcings before applying (avoids borrow split on trail).
    buffers.forcings.clear();

    if !slack.forcing_scan_redundant(c_id, is_eq) {
        if WITHIN_ROW_FIXPOINT {
            forcing_scan_fixpoint(
                c_id,
                matrix,
                trail,
                ticks,
                buffers,
                is_eq,
                (residual, lhs_max, lhs_min),
            )?;
        } else {
            // Entry-state scan: every test reads the margins as they were when
            // the call started. On an equality this can miss a within-row
            // cascade (a min-side forcing enables a max-side one and vice
            // versa); the driver's knapsack step picks those up, and — unlike
            // the fixpoint scan — it never forces two variables of one row
            // from opposite sides in a single call, a reason shape conflict
            // analysis cannot resolve (it alternates between the two
            // literals without progress).
            let nnz = matrix.row_len(c_id) as u64;
            charge_span!(
                ticks,
                PROP_ALPHA * nnz,
                "constraint_prop_forcing",
                items = nnz
            );
            for (j, a_j) in matrix.row(c_id) {
                if trail.is_fixed(j) {
                    continue;
                }
                if a_j > 0 && lhs_max - a_j < residual {
                    buffers.forcings.push((j, true, false));
                } else if a_j < 0 && lhs_max + a_j < residual {
                    buffers.forcings.push((j, false, false));
                }
                if is_eq {
                    if a_j > 0 && lhs_min + a_j > residual {
                        buffers.forcings.push((j, false, false));
                    } else if a_j < 0 && lhs_min - a_j > residual {
                        buffers.forcings.push((j, true, false));
                    }
                }
            }
        }
    }

    Ok(PreparedPropagation {
        residual: ActiveScalar::from(residual),
        is_eq,
    })
}

/// The within-row forcing fixpoint: scan against local copies of the row
/// scalars, updated as each forcing is collected, so a single call produces
/// *all* of the row's bound-consistency inferences.
///
/// A max-side forcing leaves `lhs_max − residual` unchanged, so an inequality
/// cannot cascade and one pass is complete. On an equality each side's forcing
/// shrinks the *other* side's margin, so a variable examined earlier in the
/// pass may become forced by a later one: rescan until a pass collects nothing
/// new. Because the margins move, the cascade can also expose infeasibility
/// (or force one variable from both sides) mid-scan; both are detected here —
/// with the entry-state scan those conflicts were silently applied to the
/// trail and had to be rediscovered elsewhere (elementary projection), which
/// `--prooflog` cannot replay as a `rup` refutation.
///
/// Used for the root BC closure, whose literals conflict analysis folds as
/// crisp facts rather than resolving. It must NOT be used where forcings
/// become CA reasons: an equality forcing two variables from opposite sides
/// gives both literals the same reason row with opposing signs, and CA's
/// resolution alternates between them without making progress.
#[allow(clippy::too_many_arguments)]
fn forcing_scan_fixpoint(
    c_id: ConstraintId,
    matrix: &crate::sparse::ConstraintMatrix,
    trail: &Trail,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
    is_eq: bool,
    (mut residual, mut lhs_max, mut lhs_min): (i64, i64, i64),
) -> Result<(), PropResult> {
    buffers.begin_forcing_generation();
    let nnz = matrix.row_len(c_id) as u64;
    loop {
        charge_span!(
            ticks,
            PROP_ALPHA * nnz,
            "constraint_prop_forcing",
            items = nnz
        );
        let pass_start = buffers.forcings.len();
        for (j, a_j) in matrix.row(c_id) {
            // The seen-set is consulted only once something was collected, so
            // the (dominant) no-forcing scan does not pay for hashing.
            if trail.is_fixed(j) || (!buffers.forcings.is_empty() && buffers.forcing(j).is_some()) {
                continue;
            }
            let force_max = if a_j > 0 {
                lhs_max - a_j < residual
            } else {
                lhs_max + a_j < residual
            };
            let force_min = is_eq
                && if a_j > 0 {
                    lhs_min + a_j > residual
                } else {
                    lhs_min - a_j > residual
                };
            let val = match (force_max, force_min) {
                (false, false) => continue,
                // Both sides force j, to opposite values: infeasible.
                (true, true) => {
                    return Err(PropResult::Conflict {
                        constraint: c_id,
                        kind: ConflictKind::Undershoot,
                    });
                }
                (true, false) => a_j > 0,
                (false, true) => a_j < 0,
            };
            buffers.forcings.push((j, val, false));
            buffers.record_forcing(j, val, false);
            if a_j > 0 {
                lhs_max -= a_j;
            } else {
                lhs_min -= a_j;
            }
            if val {
                residual -= a_j;
            }
            // A min-side forcing shrinks the max-side margin (and vice versa),
            // so the cascade itself can expose infeasibility.
            if lhs_max < residual {
                return Err(PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                });
            }
            if is_eq && lhs_min > residual {
                return Err(PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Overshoot,
                });
            }
        }
        if !is_eq || buffers.forcings.len() == pass_start {
            return Ok(());
        }
    }
}
