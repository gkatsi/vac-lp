//! Families of propagators, and the dispatch that schedules them
//! (PROPAGATORS.md).
//!
//! A propagator *instance* ([`PropId`]) is one filtering algorithm on one
//! constraint; a *family* ([`PropagatorKind`]) owns the state of all its
//! instances and runs them. The engine holds one box per family, so dispatch is
//! one virtual call per invocation, and one [`PropQueue`] schedules every
//! instance at a level its family chooses.
//!
//! The linear rows are the first family. Their bound consistency and knapsack
//! fixing are dispatched directly by the propagation loops rather than through
//! a box, since they are most of the calls; their PropIds come first
//! ([`crate::propagation::bc_prop`], [`crate::propagation::knapsack_prop`]).
//!
//! The other families own a set of rows of the model and propagate them in
//! place of the row-by-row propagators. Their rows are removed from the working
//! matrix, so the linear rows' instances never see them; conflict analysis and
//! EPT still read the original matrix, so every explanation a family gives is
//! a combination of original rows.
//!
//! The contract, in the order the VAC loop uses it:
//!
//! - **Events.** Every fixing of a variable on the trail being propagated is
//!   reported through [`notify_fix`](PropagatorKind::notify_fix), whichever
//!   propagator made it, with the queue to schedule instances on.
//! - **Root closure.** [`begin_root`](PropagatorKind::begin_root) starts bound
//!   consistency on the root trail; `all` asks for every owned row to be
//!   scheduled. Propagations there have kind
//!   [`PropagationKind::Bound`](crate::trail::PropagationKind::Bound), with the
//!   owned row as reason.
//! - **Base.** The virtual seeds (`rc0 ≥ θ` → 1, `rc1 ≥ θ` → 0) change only for
//!   the variables an EPT step touches. A family can keep state in step with
//!   them: [`rebuild_base`](PropagatorKind::rebuild_base) when θ or the root
//!   closure changes, [`patch_base`](PropagatorKind::patch_base) after a step.
//! - **Propagation above the root.** [`begin_pass`](PropagatorKind::begin_pass)
//!   runs once the working trail holds the root closure and the seeds, and
//!   enqueues what needs running; then each dequeued instance is
//!   [run](PropagatorKind::propagate). Propagations have kind
//!   `Group { rule }` (reason: the row named on the trail) or
//!   `GroupExplained { rule }` (reason: a combination of rows the family
//!   supplies through [`explain`](PropagatorKind::explain)). `rule` is the
//!   family's own tag, handed back on replay and explanation.
//! - **Guided replay.** [`replay`](PropagatorKind::replay) re-runs a recorded
//!   propagation on its row under the current state.
//! - **Explanation.** A `GroupExplained` propagation or conflict is explained by
//!   rows added to the direction as it stands, using only literals fixed before
//!   the cutoff. For a propagation, the rows must cancel the pivot. For a
//!   conflict, conflict analysis has already added the conflict row with
//!   σ = +1.

use crate::conflict::ReasonRows;
use crate::constraint_slack::ConstraintSlack;
use crate::model::{ConstraintId, VarId};
use crate::propagation::{ConflictKind, NUM_LEVELS, ROW_PROPS, enqueue_bc};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::VariableIndex;
use crate::ticks::TickCounter;
use crate::trail::Trail;
use crate::vac::DualSteps;

/// Virtual seed encoding shared with the VAC loop: fixed to 1.
pub const SEED_ONE: i8 = 1;
/// Virtual seed encoding shared with the VAC loop: fixed to 0.
pub const SEED_ZERO: i8 = 2;

/// The working state a propagator reads and writes.
pub struct Io<'a> {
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

impl Io<'_> {
    /// Fix `j` to `value` on the trail as a propagation of row `c`, patch the
    /// working slack and enqueue bound consistency on the rows containing `j`.
    /// The caller notifies the families.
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
            enqueue_bc(self.queue, other);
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

/// A family of propagators over rows it owns. See the module documentation
/// for the contract.
pub trait PropagatorKind {
    /// Per-constraint mask of the rows this family owns (possibly shorter than
    /// the number of constraints; missing entries are not owned).
    fn owned_rows(&self) -> &[bool];

    /// Number of instances.
    fn num_props(&self) -> usize;

    /// The family's instances are `first..first + num_props()`. Called once
    /// per solve, before anything is enqueued.
    fn set_first_prop(&mut self, first: u32);

    /// `j` was fixed to `value` on the trail being propagated.
    fn notify_fix(&mut self, j: VarId, value: bool, queue: &mut PropQueue);

    /// Start a root closure pass: discard scheduled work, and with `all`
    /// schedule every owned row.
    fn begin_root(&mut self, all: bool, queue: &mut PropQueue);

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

    /// Start a pass above the root on `trail`, which holds the root closure
    /// and the virtual seeds, and enqueue the instances that need running.
    fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue);

    /// Run instance `p`. Returns the first conflict found.
    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)>;

    /// Re-run a recorded propagation of kind `rule` on owned row `c`.
    fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)>;

    /// One pass of directional arc consistency (DAC) over the owned rows
    /// before the VAC loop, made of single-row multiplier steps. The row-by-row
    /// F∅IC runs after it.
    fn dac(&mut self, _steps: &mut DualSteps<'_>) {}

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

/// The families of propagators of a model, other than the linear rows, and
/// the layout of every instance's PropId.
#[derive(Default)]
pub struct Propagators {
    kinds: Vec<Box<dyn PropagatorKind>>,
    /// First PropId of each family, increasing. The linear rows' instances are
    /// `0..rows_end`.
    first: Vec<u32>,
    rows_end: u32,
    num_props: usize,
    /// Whether each constraint is owned by some family.
    owned: Vec<bool>,
    /// The family owning each constraint, or `NO_OWNER`.
    owner: Vec<u8>,
}

impl Propagators {
    /// No family besides the linear rows.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Add a family. Its rows must not be owned by another one.
    pub fn push(&mut self, kind: Box<dyn PropagatorKind>) {
        let index = self.kinds.len();
        assert!(index < NO_OWNER as usize, "too many propagator families");
        let mask = kind.owned_rows();
        if self.owned.len() < mask.len() {
            self.owned.resize(mask.len(), false);
            self.owner.resize(mask.len(), NO_OWNER);
        }
        for (c, &owned) in mask.iter().enumerate() {
            if owned {
                assert!(!self.owned[c], "row C{c} owned by two propagator families");
                self.owned[c] = true;
                self.owner[c] = index as u8;
            }
        }
        self.kinds.push(kind);
        self.first.push(0);
    }

    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    /// Lay out the PropIds of `num_rows` linear rows, then of each family.
    /// Once per solve, before any queue is built.
    pub fn layout(&mut self, num_rows: usize) {
        let mut next = u32::try_from(ROW_PROPS * num_rows).expect("PropIds must fit in u32");
        self.rows_end = next;
        for (kind, first) in self.kinds.iter_mut().zip(&mut self.first) {
            *first = next;
            kind.set_first_prop(next);
            next = next
                .checked_add(u32::try_from(kind.num_props()).expect("PropIds must fit in u32"))
                .expect("PropIds must fit in u32");
        }
        self.num_props = next as usize;
    }

    /// A queue over every instance laid out by [`layout`](Self::layout).
    pub fn new_queue(&self) -> PropQueue {
        PropQueue::new(self.num_props, NUM_LEVELS)
    }

    /// Whether `p` is a linear row's instance.
    #[inline]
    pub fn is_row_prop(&self, p: PropId) -> bool {
        p.0 < self.rows_end
    }

    /// The family of a non-row instance.
    #[inline]
    fn family_of(&self, p: PropId) -> usize {
        debug_assert!(!self.is_row_prop(p));
        self.first
            .iter()
            .rposition(|&f| f <= p.0)
            .expect("a laid-out PropId")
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
        debug_assert_ne!(index, NO_OWNER, "C{} has no propagator family", c.0);
        index as usize
    }

    /// `j` was fixed to `value` by a row propagator (or a seed).
    #[inline]
    pub fn notify_fix(&mut self, j: VarId, value: bool, queue: &mut PropQueue) {
        for kind in &mut self.kinds {
            kind.notify_fix(j, value, queue);
        }
    }

    pub fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        for kind in &mut self.kinds {
            kind.begin_root(all, queue);
        }
    }

    pub fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        for kind in &mut self.kinds {
            kind.rebuild_base(root_trail, seeds, ticks);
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
        for kind in &mut self.kinds {
            kind.patch_base(changes, root_trail, seeds, ticks);
        }
    }

    pub fn dac(&mut self, steps: &mut DualSteps<'_>) {
        for kind in &mut self.kinds {
            kind.dac(steps);
        }
    }

    pub fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue) {
        for kind in &mut self.kinds {
            kind.begin_pass(trail, ticks, queue);
        }
    }

    /// Run non-row instance `p`.
    pub fn propagate(
        &mut self,
        p: PropId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let index = self.family_of(p);
        let start = io.trail.len();
        let conflict = self.kinds[index].propagate(p, io);
        self.notify_others(index, io, start);
        conflict
    }

    /// A family is notified of its own fixings as it makes them; tell the
    /// others about the trail entries from `start` on.
    fn notify_others(&mut self, index: usize, io: &mut Io<'_>, start: usize) {
        if self.kinds.len() < 2 {
            return;
        }
        for p in start..io.trail.len() {
            let j = io.trail.var_at(p);
            let value = io.trail.value(j).expect("a trail entry is fixed");
            for (other, kind) in self.kinds.iter_mut().enumerate() {
                if other != index {
                    kind.notify_fix(j, value, io.queue);
                }
            }
        }
    }

    pub fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let index = self.owner_index(c);
        let start = io.trail.len();
        let conflict = self.kinds[index].replay(c, rule, io);
        self.notify_others(index, io, start);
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
        self.kinds[self.owner_index(c)].explain(c, rule, pivot, end, reason)
    }
}
