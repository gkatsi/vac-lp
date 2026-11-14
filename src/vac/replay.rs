//! Guided replay of the previous pass's productive propagator calls.

use super::*;

#[derive(Clone, Copy)]
pub(super) struct ReplayEntry {
    pub(super) var: VarId,
    pub(super) value: bool,
    pub(super) constraint: ConstraintId,
    pub(super) kind: PropagationKind,
    pub(super) antecedent_end: u32,
}

pub(super) const REPLAY_UNPRODUCTIVE_LIMIT: u64 = 256;

/// Re-run the productive propagator calls from the previous projection
/// iteration. The saved trail is only a scheduling hint: every retained or new
/// assignment is produced again by a sound propagator under the current state.
/// A changed batch does not invalidate later calls in the trace. Replay stops
/// only after 256 consecutive calls produce no assignment, or after exhausting
/// the saved trace; ordinary FIFO propagation then continues from the queues.
#[allow(clippy::too_many_arguments)]
pub(super) fn replay_productive_propagators(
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
            PropagationKind::Bound if groups.owner_of(c_id).is_some() => {
                let family = groups.owner_of(c_id).expect("checked");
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
                match families.replay(c_id, family, crate::propagator::LE_REPLAY_RULE, 0, &mut io) {
                    None => PropResult::Ok,
                    Some((constraint, kind)) => PropResult::Conflict { constraint, kind },
                }
            }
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
