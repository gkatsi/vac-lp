//! The bound-consistency closure of the reduced-cost fixings at the root.

use super::*;
#[cfg(debug_assertions)]
use crate::queue::PropId;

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
///
/// Rows from `new_rows` on joined the matrix (learned rows) after the closure
/// was last built or extended, and the rows in `released` were given back by
/// a group propagator since; both are enqueued too, so that the closure is
/// the one a rebuild would reach.
#[allow(non_snake_case)] // BC = bound consistency
#[allow(clippy::too_many_arguments)]
pub(super) fn extend_BC_closure(
    problem: &Problem<'_>,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    new_fixings: &[(VarId, bool)],
    new_rows: usize,
    released: &[ConstraintId],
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
    for i in new_rows..problem.matrix.num_constraints() {
        enqueue_bc(queue, ConstraintId(i as u32));
    }
    for &c in released {
        enqueue_bc(queue, c);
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
    groups.check_root_closure(problem.matrix, trail, rc);
    #[cfg(debug_assertions)]
    check_row_closure(
        problem.matrix,
        trail,
        rc,
        &[],
        OffTrail {
            implicit: groups.implicit_zeros().as_deref(),
            pending: false,
            waits: false,
        },
        |_| false,
        |c| format!("root closure, owner {:?}", groups.owner_of(c)),
    );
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

/// The variables a family keeps off the trail, as [`check_row_closure`]
/// reads them.
#[cfg(debug_assertions)]
#[derive(Clone, Copy)]
pub(super) struct OffTrail<'a> {
    /// Their causes, from which their values follow.
    pub implicit: Option<&'a dyn ImplicitZeros>,
    /// A family has yet to push them: the rows that contain one are skipped.
    pub pending: bool,
    /// Row propagators are still queued, and a free variable kept off the
    /// trail is not reported forced: a family that derives liveness leaves
    /// the only tuple left in a row to the normalization rows, which set its
    /// values.
    pub waits: bool,
}

/// Debug builds: an independent check that no propagation was missed. Every
/// unblocked row of `matrix` (input and learned rows, whoever propagates them)
/// that has no propagation pending (`pending` false) must be closed under
/// bound consistency recomputed from scratch: satisfiable, with no free
/// variable forced. At a fixpoint nothing is pending and every row is
/// checked; after a conflict, or between two propagator runs, a row whose
/// propagator is queued or was cut short is skipped.
///
/// It reads only the rows, the trail, the slacks' bounds and `≤` allowances,
/// and the variables a family keeps off the trail ([`OffTrail`]); none of
/// the incremental state propagation keeps (the folded matrix, the running
/// slacks, the quiet flags, the families' own indices). So it catches a
/// deduction any propagator missed: state left off the trail, a copy of the
/// state patched out of step, a row not woken when one of its variables was
/// fixed.
#[cfg(debug_assertions)]
pub(super) fn check_row_closure(
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    allowance: &[i64],
    off_trail: OffTrail<'_>,
    pending: impl Fn(ConstraintId) -> bool,
    describe: impl Fn(ConstraintId) -> String,
) {
    let OffTrail {
        implicit,
        pending: implicit_pending,
        waits: implicit_waits,
    } = off_trail;
    // A variable a family keeps off the trail is 0 once one of its causes is
    // (a tuple, once one of its values is), through a row that is not
    // blocked, since a blocked row implies nothing. It is 1 once all of them
    // are 1 and no row is queued: a tuple whose values are all 1 is the only
    // one left in its rows once the normalization rows have removed the other
    // values, and until then two values of one variable can both be 1.
    let value = |j: VarId| {
        trail.value(j).or_else(|| {
            let implicit = implicit?;
            let n = implicit.num_causes(j);
            let mut all_one = n > 0;
            for i in 0..n {
                let (z, row) = implicit.cause(j, i);
                if rc.blocked_constraint(row) {
                    all_one = false;
                    continue;
                }
                match trail.value(z) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => all_one = false,
                }
            }
            (all_one && !implicit_waits).then_some(true)
        })
    };
    for i in 0..matrix.num_constraints() {
        let c = ConstraintId(i as u32);
        if rc.blocked_constraint(c) || pending(c) {
            continue;
        }
        let (lb, le) = crate::propagation::side_bounds(matrix, allowance, trail, c);
        if implicit_pending
            && matrix
                .row(c)
                .any(|(j, _)| trail.value(j).is_none() && value(j).is_some())
        {
            continue;
        }
        let (mut fixed, mut max_free, mut min_free) = (0i128, 0i128, 0i128);
        for (j, a) in matrix.row(c) {
            let a = a as i128;
            match value(j) {
                Some(true) => fixed += a,
                Some(false) => {}
                None if a > 0 => max_free += a,
                None => min_free += a,
            }
        }
        let ge_rhs = matrix.rhs(c) as i128 + lb as i128;
        let le_rhs = le.map(|u| matrix.rhs(c) as i128 + u as i128);
        let max = fixed + max_free;
        let min = fixed + min_free;
        assert!(
            max >= ge_rhs && le_rhs.is_none_or(|u| min <= u),
            "missed conflict on row {i} ({}): activity in [{min}, {max}], sides [{ge_rhs}, \
             {le_rhs:?}]",
            describe(c)
        );
        for (j, a) in matrix.row(c) {
            if value(j).is_some() || implicit_waits && implicit.is_some_and(|z| z.num_causes(j) > 0)
            {
                continue;
            }
            let a = a as i128;
            // The activity range with `j` fixed to the value that loses most.
            let ge_forced = max - a.abs() < ge_rhs;
            let le_forced = le_rhs.is_some_and(|u| min + a.abs() > u);
            assert!(
                !ge_forced && !le_forced,
                "missed propagation on row {i} ({}): x{} (coefficient {a}) is free but forced \
                 by its {} side; activity in [{min}, {max}], sides [{ge_rhs}, {le_rhs:?}]",
                describe(c),
                j.0,
                if ge_forced { "≥" } else { "≤" },
            );
        }
    }
}

/// Debug builds: [`check_row_closure`] on the working pass, with the rows
/// whose propagation is pending: a side of the row queued, the row of the
/// propagator `cut_short` by a conflict, or a row owned by a family with an
/// instance queued or cut short. `conflict` is the row a conflict was
/// reported on, if any; the family owning it is taken as cut short. Under
/// `pure_lp`, rows with no variable on the trail are skipped too.
#[cfg(debug_assertions)]
#[allow(clippy::too_many_arguments)]
pub(super) fn check_pass_closure(
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    allowance: &[i64],
    groups: &Propagators,
    queue: &PropQueue,
    cut_short: Option<PropId>,
    conflict: Option<ConstraintId>,
    pure_lp: bool,
) {
    let mut families = Vec::new();
    let rows_queued = queue.len() > groups.pending_families(queue, &mut families);
    let mut cut_row = None;
    if let Some(p) = cut_short {
        if groups.is_row_prop(p) {
            cut_row = Some(row_prop(p).0);
        } else {
            families[groups.family_of_prop(p) as usize] = true;
        }
    }
    if let Some(f) = conflict.and_then(|c| groups.owner_of(c)) {
        families[f as usize] = true;
    }
    // A row outside the families is queued, cut short or in conflict: the
    // rows of a family that reaches its fixpoint only with such rows are not
    // checked.
    let outside_pending =
        rows_queued || cut_row.is_some() || conflict.is_some_and(|c| groups.owner_of(c).is_none());
    // A family makes some deductions of its rows through a single row; the
    // rows it leaves open while such a row is blocked are not checked.
    let mut open = vec![false; matrix.num_constraints()];
    for c in groups.rows_open_under_blocking(matrix, rc) {
        if let Some(o) = open.get_mut(c.0 as usize) {
            *o = true;
        }
    }
    // A family pushes to the trail, when it runs, the variables it keeps off
    // it that other rows contain; until then a row with such a variable is
    // not checked.
    let implicit = groups.implicit_zeros();
    check_row_closure(
        matrix,
        trail,
        rc,
        allowance,
        OffTrail {
            implicit: implicit.as_deref(),
            pending: families.contains(&true),
            waits: rows_queued,
        },
        |c| {
            cut_row == Some(c)
                || conflict == Some(c)
                // Without the root closure (pure LP), only a row a fixing has
                // woken has run; the bound consistency of an untouched row
                // would be integer reasoning on the root state.
                || pure_lp && matrix.row(c).all(|(j, _)| trail.value(j).is_none())
                || queue.contains(bc_prop(c, Side::Ge))
                || queue.contains(bc_prop(c, Side::Le))
                || groups.owner_of(c).is_some_and(|f| {
                    families[f as usize]
                        || outside_pending && groups.closed_with_outside_rows(f)
                })
                || open[c.0 as usize]
        },
        |c| {
            format!(
                "working pass, owner {:?}, learned {}, after conflict {}, families pending \
                 {families:?}",
                groups.owner_of(c),
                c.0 >= groups.first_learned_row(),
                conflict.is_some(),
            )
        },
    );
}
