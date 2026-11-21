//! The one way a propagation changes a domain.
//!
//! A change has to reach four places: the trail, the row activities, the
//! propagation queue and the propagator families watching the variable. Every
//! fixing and every slack bound made during propagation goes through
//! [`DomainUpdate`], so that a new kind of change or a new subscriber is added
//! here rather than at each call site.
//!
//! Seeds laid down at the start of a pass do not come through here: they are
//! applied in bulk against the folded matrix, and what they wake is worked out
//! from the difference between two passes.

use crate::constraint_slack::ConstraintSlack;
use crate::model::{ConstraintId, VarId};
use crate::propagation::enqueue_bc;
use crate::propagator::Propagators;
use crate::queue::PropQueue;
use crate::sparse::VariableIndex;
use crate::ticks::TickCounter;
use crate::ticks::costs::{FIX_COLUMN_ALPHA, SLACK_IMPLIED_PUSH_ALPHA};
use crate::trail::{PropagationKind, Reason, SlackBound, Trail};

/// The state a domain change updates.
pub(crate) struct DomainUpdate<'a> {
    pub trail: &'a mut Trail,
    pub slack: &'a mut ConstraintSlack,
    pub var_index: &'a VariableIndex,
    pub queue: &'a mut PropQueue,
    pub ticks: &'a mut TickCounter,
}

impl DomainUpdate<'_> {
    /// Put `j = value` on the trail and update the activities of its rows,
    /// charging `walks` passes over its column.
    #[inline(always)]
    fn record(&mut self, j: VarId, value: bool, reason: Reason, walks: u64) {
        debug_assert!(self.trail.value(j).is_none(), "variable fixed twice");
        self.trail.push_fixing(j, value, reason);
        let degree = self.var_index.degree(j);
        if degree == 0 {
            return;
        }
        crate::charge_span!(
            self.ticks,
            walks * FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = walks * degree
        );
        self.slack.on_fix(self.var_index, j, value);
    }

    /// Fix `j` without scheduling anything, for a caller about to schedule
    /// every row itself.
    #[inline(always)]
    pub fn fix_unscheduled(&mut self, j: VarId, value: bool, reason: Reason) {
        self.record(j, value, reason, 1);
    }

    /// Fix `j` and schedule bound consistency on its rows, except `source`.
    ///
    /// The families are not told. A family making the fixing delivers it to
    /// itself, and the engine delivers it to the others when the family returns.
    #[inline(always)]
    pub fn fix(&mut self, j: VarId, value: bool, reason: Reason, source: Option<ConstraintId>) {
        self.record(j, value, reason, 2);
        for c in self.var_index.constraints_of(j) {
            if Some(c) != source {
                enqueue_bc(self.queue, c);
            }
        }
    }

    /// Fix `j` from outside the families, and wake the ones watching it.
    #[inline(always)]
    pub fn fix_and_notify(
        &mut self,
        j: VarId,
        value: bool,
        reason: Reason,
        source: Option<ConstraintId>,
        families: Option<&mut Propagators>,
    ) {
        self.fix(j, value, reason, source);
        if let Some(families) = families {
            families.notify_fix(j, value, self.queue);
        }
    }

    /// Tighten a slack bound and schedule bound consistency on its row. The
    /// family making the change wakes its own instances over that slack.
    #[inline]
    pub fn tighten_slack(&mut self, bound: SlackBound, reason: Reason) {
        let row = bound.row;
        self.trail.push_slack_bound(bound, reason);
        enqueue_bc(self.queue, row);
    }

    /// Put on the trail a bound that the literals of the slack's own row
    /// imply, with that row as its reason ([`PropagationKind::Bound`]). Every
    /// reader of a slack bound reads the tighter of the trail's and the one
    /// the row's literals imply, so the entry tells no one anything new and
    /// schedules nothing; it makes the bound one that conflict analysis can
    /// resolve.
    #[inline]
    pub fn record_implied_slack(&mut self, bound: SlackBound, antecedent_end: u32) {
        crate::charge_span!(
            self.ticks,
            SLACK_IMPLIED_PUSH_ALPHA,
            "slack_implied_push",
            items = 1
        );
        let reason = Reason::Propagated {
            constraint: bound.row,
            kind: PropagationKind::Bound,
            antecedent_end,
        };
        self.trail.push_slack_bound(bound, reason);
    }
}
