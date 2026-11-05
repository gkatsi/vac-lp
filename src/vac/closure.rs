//! The bound-consistency closure of the reduced-cost fixings at the root.

use super::*;

/// Recompute the bound-consistency (BC) closure of the `rc_fixed` set from an
/// empty state: seed every fixed variable, enqueue all constraints, and
/// propagate bound consistency to a fixpoint. Returns the conflict (→ prune) if
/// the fixed set is bound-inconsistent. See [`extend_BC_closure`] for the
/// incremental counterpart used when `rc_fixed` only grows.
#[allow(non_snake_case)] // BC = bound consistency
#[allow(clippy::too_many_arguments)]
pub(super) fn rebuild_BC_closure(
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
pub(super) fn extend_BC_closure(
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
pub(super) fn propagate_BC_to_fixpoint(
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
pub(super) fn bank_closure_forcings(trail: &Trail, from: usize, rc: &mut ReducedCosts) {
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
