//! Propagators for structured groups of rows (BOUND_QUALITY.md §3).
//!
//! A group propagator owns a set of rows of the model and propagates them in
//! place of the row-by-row propagators. Its rows are removed from the working
//! matrix, so the row queues never see them; conflict analysis and EPT still
//! read the original matrix, so every explanation a group gives is a
//! combination of original rows.
//!
//! The contract, in the order the VAC loop uses it:
//!
//! - **Events.** Every fixing of a variable on the trail being propagated is
//!   reported through [`notify_fix`](GroupPropagator::notify_fix), whichever
//!   propagator made it.
//! - **Root closure.** [`begin_root`](GroupPropagator::begin_root) starts bound
//!   consistency on the root trail; `all` asks for every owned row to be
//!   scheduled. Propagations there have kind
//!   [`PropagationKind::Bound`](crate::trail::PropagationKind::Bound), with the
//!   owned row as reason.
//! - **Base.** The virtual seeds (`rc0 ≥ θ` → 1, `rc1 ≥ θ` → 0) change only for
//!   the variables an EPT step touches. A group can keep state in step with
//!   them: [`rebuild_base`](GroupPropagator::rebuild_base) when θ or the root
//!   closure changes, [`patch_base`](GroupPropagator::patch_base) after a step.
//! - **Working propagation.** [`begin_pass`](GroupPropagator::begin_pass) runs
//!   once the working trail holds the root closure and the seeds; then
//!   [`propagate`](GroupPropagator::propagate) is called while the group is not
//!   [idle](GroupPropagator::is_idle), alternating with the row queues.
//!   Propagations have kind `Group { rule }` (reason: the row named on the
//!   trail) or `GroupExplained { rule }` (reason: a combination of rows the
//!   group supplies through [`explain`](GroupPropagator::explain)). `rule` is
//!   the group's own tag, handed back on replay and explanation.
//! - **Guided replay.** [`replay`](GroupPropagator::replay) re-runs a recorded
//!   propagation on its row under the current state.
//! - **Explanation.** A `GroupExplained` propagation or conflict is explained by
//!   rows added to the direction as it stands, using only literals fixed before
//!   the cutoff. For a propagation, the rows must cancel the pivot. For a
//!   conflict, conflict analysis has already added the conflict row with
//!   σ = +1.

use crate::conflict::ReasonRows;
use crate::constraint_slack::ConstraintSlack;
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::VariableIndex;
use crate::ticks::TickCounter;
use crate::trail::{PropQueue, Trail};
use crate::vac::DualSteps;

/// Virtual seed encoding shared with the VAC loop: fixed to 1.
pub const SEED_ONE: i8 = 1;
/// Virtual seed encoding shared with the VAC loop: fixed to 0.
pub const SEED_ZERO: i8 = 2;

/// The working state a group propagator reads and writes.
pub struct GroupIo<'a> {
    pub trail: &'a mut Trail,
    /// Slack of the working matrix, kept in sync with `trail`.
    pub slack: &'a mut ConstraintSlack,
    /// Column index of the working matrix: the rows re-enqueued when a variable
    /// is fixed.
    pub var_index: &'a VariableIndex,
    pub queue: &'a mut PropQueue,
    pub rc: &'a ReducedCosts,
    pub ticks: &'a mut TickCounter,
}

impl GroupIo<'_> {
    /// Fix `j` to `value` on the trail as a propagation of row `c`, patch the
    /// working slack and enqueue the rows containing `j`. The caller notifies
    /// the groups.
    pub fn push(
        &mut self,
        j: VarId,
        value: bool,
        c: ConstraintId,
        kind: crate::trail::PropagationKind,
        antecedent_end: u32,
    ) {
        use crate::ticks::costs::FIX_COLUMN_ALPHA;
        self.trail
            .push_propagated(j, value, c, kind, antecedent_end);
        // The same two column walks as a row propagator's fixing: slack patch,
        // then re-enqueue.
        let degree = self.var_index.degree(j);
        crate::charge_span!(
            self.ticks,
            2 * FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = 2 * degree
        );
        self.slack.on_fix(self.var_index, j, value);
        for other in self.var_index.constraints_of(j) {
            self.queue.enqueue(other);
        }
    }

    /// The trail length, as a reason cutoff.
    #[inline]
    pub fn trail_end(&self) -> u32 {
        self.trail
            .len()
            .try_into()
            .expect("trail length must fit in the reason representation")
    }
}

/// A propagator for a group of rows. See the module documentation for the
/// contract.
pub trait GroupPropagator {
    /// Per-constraint mask of the rows this propagator owns (possibly shorter
    /// than the number of constraints; missing entries are not owned).
    fn owned_rows(&self) -> &[bool];

    /// `j` was fixed to `value` on the trail being propagated.
    fn notify_fix(&mut self, j: VarId, value: bool);

    /// Start a root closure pass: discard scheduled work, and with `all`
    /// schedule every owned row.
    fn begin_root(&mut self, all: bool);

    /// Rebuild the base over the root closure and the virtual seeds (indexed by
    /// variable, [`SEED_ONE`]/[`SEED_ZERO`]/0).
    fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter);

    /// Patch the base for the variables whose seed changed, given with their
    /// previous seed; `seeds` holds the new ones.
    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    );

    /// Start a working propagation pass on `trail`, which holds the root closure
    /// and the virtual seeds.
    fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter);

    /// Whether no work is scheduled.
    fn is_idle(&self) -> bool;

    /// Do some scheduled work. Returns the first conflict found.
    fn propagate(&mut self, io: &mut GroupIo<'_>) -> Option<(ConstraintId, ConflictKind)>;

    /// Re-run a recorded propagation of kind `rule` on owned row `c`.
    fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        io: &mut GroupIo<'_>,
    ) -> Option<(ConstraintId, ConflictKind)>;

    /// One pass of dual improvement over the owned rows before the VAC loop,
    /// made of single-row multiplier steps. The row-by-row F∅IC runs after it.
    fn tighten(&mut self, _steps: &mut DualSteps<'_>) {}

    /// Explain a `GroupExplained { rule }` propagation of `pivot` (with its
    /// coefficient in the direction) on row `c`, or the conflict on `c` when
    /// `pivot` is `None`, using literals fixed before trail entry `end`.
    /// `None` when no explanation can be built (overflow).
    fn explain(
        &self,
        c: ConstraintId,
        rule: u8,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()>;
}

const NO_OWNER: u8 = u8::MAX;

/// The group propagators of a model.
#[derive(Default)]
pub struct GroupPropagators {
    groups: Vec<Box<dyn GroupPropagator>>,
    /// Whether each constraint is owned by some group.
    owned: Vec<bool>,
    /// The group owning each constraint, or `NO_OWNER`.
    owner: Vec<u8>,
}

impl GroupPropagators {
    /// No group propagator.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Add a propagator. Its rows must not be owned by another one.
    pub fn push(&mut self, group: Box<dyn GroupPropagator>) {
        let index = self.groups.len();
        assert!(index < NO_OWNER as usize, "too many group propagators");
        let mask = group.owned_rows();
        if self.owned.len() < mask.len() {
            self.owned.resize(mask.len(), false);
            self.owner.resize(mask.len(), NO_OWNER);
        }
        for (c, &owned) in mask.iter().enumerate() {
            if owned {
                assert!(!self.owned[c], "row C{c} owned by two group propagators");
                self.owned[c] = true;
                self.owner[c] = index as u8;
            }
        }
        self.groups.push(group);
    }

    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Per-constraint ownership mask (may be shorter than the number of
    /// constraints, or empty).
    pub fn owned_rows(&self) -> &[bool] {
        &self.owned
    }

    #[inline]
    pub fn is_owned(&self, c: ConstraintId) -> bool {
        self.owned.get(c.0 as usize).copied().unwrap_or(false)
    }

    fn owner_index(&self, c: ConstraintId) -> usize {
        let index = self.owner[c.0 as usize];
        debug_assert_ne!(index, NO_OWNER, "C{} has no group propagator", c.0);
        index as usize
    }

    /// `j` was fixed to `value` by a row propagator (or a seed).
    #[inline]
    pub fn notify_fix(&mut self, j: VarId, value: bool) {
        for group in &mut self.groups {
            group.notify_fix(j, value);
        }
    }

    pub fn begin_root(&mut self, all: bool) {
        for group in &mut self.groups {
            group.begin_root(all);
        }
    }

    pub fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        for group in &mut self.groups {
            group.rebuild_base(root_trail, seeds, ticks);
        }
    }

    pub fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        if changes.is_empty() {
            return;
        }
        for group in &mut self.groups {
            group.patch_base(changes, root_trail, seeds, ticks);
        }
    }

    pub fn tighten(&mut self, steps: &mut DualSteps<'_>) {
        for group in &mut self.groups {
            group.tighten(steps);
        }
    }

    pub fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter) {
        for group in &mut self.groups {
            group.begin_pass(trail, ticks);
        }
    }

    #[inline]
    pub fn is_idle(&self) -> bool {
        self.groups.iter().all(|group| group.is_idle())
    }

    /// Run the first propagator with scheduled work.
    pub fn propagate(&mut self, io: &mut GroupIo<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let index = self.groups.iter().position(|group| !group.is_idle())?;
        let start = io.trail.len();
        let conflict = self.groups[index].propagate(io);
        self.notify_others(index, io.trail, start);
        conflict
    }

    /// A propagator is notified of its own fixings as it makes them; tell the
    /// others about the trail entries from `start` on.
    fn notify_others(&mut self, index: usize, trail: &Trail, start: usize) {
        if self.groups.len() < 2 {
            return;
        }
        for p in start..trail.len() {
            let j = trail.var_at(p);
            let value = trail.value(j).expect("a trail entry is fixed");
            for (other, group) in self.groups.iter_mut().enumerate() {
                if other != index {
                    group.notify_fix(j, value);
                }
            }
        }
    }

    pub fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        io: &mut GroupIo<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let index = self.owner_index(c);
        let start = io.trail.len();
        let conflict = self.groups[index].replay(c, rule, io);
        self.notify_others(index, io.trail, start);
        conflict
    }

    pub fn explain(
        &self,
        c: ConstraintId,
        rule: u8,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        self.groups[self.owner_index(c)].explain(c, rule, pivot, end, reason)
    }
}
