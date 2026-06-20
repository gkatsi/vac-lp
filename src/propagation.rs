//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack_with_buffers};
use crate::model::{ConstraintId, Problem};
use crate::rational::Rational;
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};

/// Lift a stored `ActiveScalar` dual value into exact `Rational` (identity for
/// the `Rational` backend; exact dyadic→rational widening for `Dyadic`).
#[inline]
fn to_r(x: ActiveScalar) -> Rational {
    x.to_rational()
        .expect("active scalar value fits in Ratio<i64>")
}
use crate::reduced_costs::ReducedCosts;
use crate::ticks::{
    TickCounter,
    costs::{PROP_ALPHA, PROP_BETA},
};
use crate::trail::{PropQueue, Trail};
use std::collections::HashMap;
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

#[derive(Default)]
pub struct PropagationBuffers {
    knapsack_vars: Vec<KnapsackVar>,
    forcings: Vec<(crate::model::VarId, bool, bool)>,
    forcing_seen: HashMap<u32, (bool, bool)>,
    ordered_forcings: Vec<(crate::model::VarId, bool, bool)>,
    constraint_str: String,
    knapsack: KnapsackBuffers,
}

pub struct PropagationContext<'a> {
    pub problem: &'a Problem<'a>,
    pub trail: &'a mut Trail,
    /// Incremental per-constraint slack, kept in sync with `trail` as
    /// propagation fixes variables (§1.1).
    pub slack: &'a mut crate::constraint_slack::ConstraintSlack,
    pub rc: &'a ReducedCosts,
    pub theta: Option<Rational>,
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
    enqueue_constraint: &mut impl FnMut(ConstraintId),
    buffers: &mut PropagationBuffers,
    vname: &impl Fn(crate::model::VarId) -> String,
) -> PropResult {
    buffers.forcing_seen.clear();
    buffers.ordered_forcings.clear();

    for &(j, val, is_lp) in &buffers.forcings {
        if let Some(&(prev, _)) = buffers.forcing_seen.get(&j.0) {
            if prev != val {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
        } else {
            buffers.forcing_seen.insert(j.0, (val, is_lp));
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
        crate::debug_eprintln!(
            "[PROP] C{} ({}) → {}={} [{}]",
            c_id.0,
            buffers.constraint_str,
            vname(j),
            val as u8,
            reason,
        );
        trail.push_propagated(j, val, c_id);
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
    theta: Option<Rational>,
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

    let prepared =
        match bound_consistency(c_id, ctx.problem, ctx.trail, ctx.slack, ctx.ticks, buffers) {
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

    let lp_active = ctx.theta.is_none_or(|th| to_r(y_c) > th);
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
        enqueue_constraint,
        buffers,
        &vname,
    )
}

/// Propagate only the bound-consistency part of a constraint.
///
/// This runs steps 1 and 2 of propagation, but skips the LP reduced-cost
/// deductions and LP-dual conflict checks from step 3.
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
    propagate_bounds_only_with_enqueuer(c_id, ctx, buffers, &mut enqueue)
}

fn propagate_bounds_only_with_enqueuer(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    enqueue_constraint: &mut impl FnMut(ConstraintId),
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    match bound_consistency(c_id, ctx.problem, ctx.trail, ctx.slack, ctx.ticks, buffers) {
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
    let result = propagate_bounds_only_with_enqueuer(c_id, ctx, buffers, &mut enqueue);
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
    build_constraint_debug_str(c_id, ctx.problem, ctx.trail, buffers);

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

    let lp_active = ctx.theta.is_none_or(|th| to_r(y_c) > th);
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
        &mut enqueue,
        buffers,
        &vname,
    )
}

/// Render constraint `c_id` into `buffers.constraint_str` for debug output, e.g.
/// `2x[1]+y[U]-z[0]≥3` (value tags: 1/0/U for fixed-true/fixed-false/unfixed).
///
/// The buffer is always cleared; it is only populated when debug output is on,
/// so the cost in normal runs is a single `clear()`.
fn build_constraint_debug_str(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    buffers: &mut PropagationBuffers,
) {
    buffers.constraint_str.clear();
    if !crate::debug::debug_output_enabled() {
        return;
    }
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
/// scan is the one remaining O(nnz) pass; it is skipped entirely when the slack
/// proves no variable can be forced (`lhs_max − max_abs ≥ residual` for
/// inequalities), and only charged when it actually runs. Returns the residual
/// and `is_eq` for the caller's subsequent knapsack step.
fn bound_consistency(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    slack: &crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
) -> Result<PreparedPropagation, PropResult> {
    let matrix = problem.matrix;
    let is_eq = matrix.is_equality(c_id);

    build_constraint_debug_str(c_id, problem, trail, buffers);

    check_bound_feasibility(c_id, matrix, slack, ticks)?;

    let residual = slack.residual(c_id);
    let lhs_max = slack.lhs_max(c_id);
    let lhs_min = slack.lhs_min(c_id);

    // Collect forcings before applying (avoids borrow split on trail).
    buffers.forcings.clear();

    if !slack.forcing_scan_redundant(c_id, is_eq) {
        let nnz = matrix.row_len(c_id) as u64;
        charge_span!(ticks, PROP_ALPHA * nnz, "constraint_prop_forcing");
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

    Ok(PreparedPropagation {
        residual: ActiveScalar::from(residual),
        is_eq,
    })
}
