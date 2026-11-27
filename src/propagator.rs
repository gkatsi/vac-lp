//! Families of propagators, and the dispatch that schedules them
//! (docs/ALGORITHM.md §7.4).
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
//!   delivered through [`notify`](PropagatorKind::notify) to the instances
//!   that [registered](PropagatorKind::register) a watch on the variable or on
//!   its group, whichever propagator made it, with the queue to schedule
//!   instances on. A family delivers the fixings it makes to itself, through
//!   the index in its [`Io`]; the engine delivers them to the others.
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
//!   `Family { rule, data }`. `rule` is the family's own tag, handed back on
//!   replay and explanation; `data` is an annotation the family may record
//!   (an index into state it owns, valid for the pass), handed back on
//!   replay and explanation. The engine records which family made a
//!   propagation or conflict, and dispatches explanations and replays to it,
//!   so a family need not own the rows it names. The reason is the row named on the trail, or, when the
//!   family says the rule is [explained](PropagatorKind::explained), a
//!   combination of rows it supplies through
//!   [`explain`](PropagatorKind::explain).
//! - **Guided replay.** [`replay`](PropagatorKind::replay) re-runs a recorded
//!   propagation on its row under the current state.
//! - **Root closure changes.** [`root_closure_changed`](PropagatorKind::root_closure_changed)
//!   is called when the root closure is first built and whenever it grows,
//!   before the next pass, for a family whose state depends on it.
//! - **Explanation.** An explained propagation, or a `Family` conflict, is explained by
//!   rows added to the direction as it stands, using only literals fixed before
//!   the cutoff. For a propagation, the rows must cancel the pivot. For a
//!   conflict, conflict analysis has already added the conflict row with
//!   σ = +1.
//! - **Implicit zeros.** A family may leave variables off the trail that its
//!   rows fix to 0, listing each with its causes
//!   ([`implicit_zeros`](PropagatorKind::implicit_zeros)). Cutting-planes
//!   analysis reads such a variable as 0 from the first trail position at
//!   which a cause is 0, and resolves it through the cause's row there; a
//!   propagation that relies on it is then
//!   [implied by its row](PropagatorKind::implied_by_row) alone.

use crate::conflict::{Direction, ReasonRows};
use crate::constraint_slack::ConstraintSlack;
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{ConflictKind, NUM_LEVELS, ROW_PROPS};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::ConstraintMatrix;
use crate::sparse::VariableIndex;
use crate::ticks::TickCounter;
use crate::ticks::costs::{PROPAGATOR_LAYOUT_ALPHA, PROPAGATOR_WATCH_ALPHA};
use crate::trail::{Entry, Trail};
use crate::vac::{DualSteps, VacStats};

/// Variables a family leaves off the trail although its rows fix them to 0.
/// Each has *causes*, pairs `(z, c)`: once `z` is 0, row `c` alone implies
/// the variable is 0, its other terms aside (a table's tuple and the
/// marginalization rows of its values). The variable is 0 from the first
/// trail position at which a cause is 0. The family shares the index it
/// keeps anyway.
pub trait ImplicitZeros {
    /// The number of causes of `j`: 0 for a variable kept on the trail.
    fn num_causes(&self, j: VarId) -> usize;
    /// Cause `i` of `j`.
    fn cause(&self, j: VarId, i: usize) -> (VarId, ConstraintId);
}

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
    /// Who watches what, for a family delivering its own fixings to itself.
    pub watches: &'a WatchIndex,
    /// How far each inequality row may exceed its right-hand side inside the
    /// current theta level (see
    /// [`PropagationContext::le_allowance`](crate::propagation::PropagationContext::le_allowance)).
    /// Empty at the root.
    pub le_allowance: &'a [i64],
    /// Index of the running family, which [`push`](Self::push) records in a
    /// `Family` propagation. Set by the engine.
    pub family: u8,
}

impl Io<'_> {
    /// The domain-changing part of this state.
    #[inline(always)]
    fn update(&mut self) -> crate::assign::DomainUpdate<'_> {
        crate::assign::DomainUpdate {
            trail: &mut *self.trail,
            slack: &mut *self.slack,
            var_index: self.var_index,
            queue: &mut *self.queue,
            ticks: &mut *self.ticks,
        }
    }

    /// Fix `j` to `value` on the trail as a propagation of row `c`, patch the
    /// working slack and enqueue bound consistency on the rows containing `j`.
    /// The caller delivers the fixing to its own family's watches; the engine
    /// delivers it to the other families when the call returns.
    pub fn push(
        &mut self,
        j: VarId,
        value: bool,
        c: ConstraintId,
        kind: crate::trail::PropagationKind,
        antecedent_end: u32,
    ) {
        let kind = match kind {
            crate::trail::PropagationKind::Family { rule, data, .. } => {
                crate::trail::PropagationKind::Family {
                    family: self.family,
                    rule,
                    data,
                }
            }
            kind => kind,
        };
        let reason = crate::trail::Reason::Propagated {
            constraint: c,
            kind,
            antecedent_end,
        };
        self.update().fix(j, value, reason, None);
    }

    /// Tighten a slack bound and enqueue bound consistency on its row. The
    /// caller wakes its own family's instances over that slack.
    pub fn tighten_slack(&mut self, bound: crate::trail::SlackBound, reason: crate::trail::Reason) {
        self.update().tighten_slack(bound, reason);
    }

    /// Put on the trail a bound the literals of the slack's row imply
    /// ([`DomainUpdate::record_implied_slack`](crate::assign::DomainUpdate::record_implied_slack)).
    pub fn record_implied_slack(&mut self, bound: crate::trail::SlackBound) {
        let end = self.trail_end();
        self.update().record_implied_slack(bound, end);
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

/// The rows whose `≤` allowance may have changed since a family last saw
/// them ([`PropagatorKind::begin_le_pass`]): every row when `all`, else
/// those in `rows` (possibly repeated).
#[derive(Debug, Clone, Copy)]
pub struct LeChanges<'a> {
    pub all: bool,
    pub rows: &'a [ConstraintId],
}

/// A family of propagators over rows it owns. See the module documentation
/// for the contract.
pub trait PropagatorKind {
    /// Per-constraint mask of the rows this family owns (possibly shorter than
    /// the number of constraints; missing entries are not owned).
    fn owned_rows(&self) -> &[bool];

    /// Number of instances.
    fn num_props(&self) -> usize;

    /// PropIds to hold free after the instances at each layout, for instances
    /// added later: a family that grows into them needs no new layout. Only
    /// for a family that keeps its own index
    /// ([`notified_of_every_fixing`](Self::notified_of_every_fixing)), since
    /// the shared watch index is built at layout. None by default.
    fn spare_props(&self) -> usize {
        0
    }

    /// The family's instances are `first..first + num_props()`. Called once
    /// per solve, before anything is enqueued.
    fn set_first_prop(&mut self, first: u32);

    /// Register the family's watches: on variables, and on groups of
    /// variables it declares. Called once per solve, after
    /// [`set_first_prop`](Self::set_first_prop).
    fn register(&self, reg: &mut Registry);

    /// Whether every fixing is delivered to [`notify`](Self::notify), with no
    /// watches, rather than through the watch index. For a family whose
    /// interest in variables changes during the solve and keeps its own index.
    fn notified_of_every_fixing(&self) -> bool {
        false
    }

    /// The root closure was first built, or grew; `root_trail` holds it. Called
    /// before the next pass.
    fn root_closure_changed(
        &mut self,
        _matrix: &ConstraintMatrix,
        _root_trail: &Trail,
        _ticks: &mut TickCounter,
    ) {
    }

    /// A run of the θ schedule ended; the root closure is the one the
    /// families last saw. Whether the family added rows no run has used.
    fn run_ended(
        &mut self,
        _matrix: &ConstraintMatrix,
        _root_trail: &Trail,
        _ticks: &mut TickCounter,
    ) -> bool {
        false
    }

    /// Add the family's counters to the solve's statistics.
    fn report(&self, _stats: &mut VacStats) {}

    /// `j` was fixed to `value` on the trail being propagated. `watches` is
    /// this family's run of the watches on `j`, or on `j`'s group; the family
    /// decides which of its instances to enqueue, and at which level.
    fn notify(&mut self, j: VarId, value: bool, watches: &[Watch], queue: &mut PropQueue);

    /// Start a root closure pass: discard scheduled work, and with `all`
    /// schedule every owned row.
    fn begin_root(&mut self, all: bool, queue: &mut PropQueue);

    /// Rebuild the base over the root closure and the virtual seeds (indexed by
    /// variable, [`SEED_ONE`]/[`SEED_ZERO`]/0). `rc` is the current dual.
    fn rebuild_base(
        &mut self,
        root_trail: &Trail,
        seeds: &[i8],
        rc: &ReducedCosts,
        ticks: &mut TickCounter,
    );

    /// Patch the base for the variables whose seed changed, given with their
    /// previous seed; `seeds` holds the new ones.
    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    );

    /// Leave the base in the state [`Self::rebuild_base`] would, where a patch
    /// left it in another order. Nothing by default.
    fn relist_base(&mut self, _root_trail: &Trail, _seeds: &[i8], _ticks: &mut TickCounter) {}

    /// Start a pass above the root on `trail`, which holds the root closure
    /// and the virtual seeds, and enqueue the instances that need running.
    /// `problem` is the model (not the folded working matrix), and
    /// `le_allowance` the pass's `≤`-side allowance of each row, as in
    /// [`Io::le_allowance`].
    fn begin_pass(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    );

    /// Whether the family can keep its state across a step that keeps the
    /// trail and retracts only some of its entries (*Experimental*,
    /// [`LoopOptions`](crate::vac::LoopOptions) `retract`): it is then told
    /// of each retracted literal ([`retracted`](Self::retracted)) and the
    /// pass starts with [`begin_kept_pass`](Self::begin_kept_pass). Each of
    /// its propagations that it does not [explain](Self::explained) itself
    /// must be implied by its row alone and the entries before it; the
    /// others are always retracted.
    fn supports_retract(&self) -> bool {
        false
    }

    /// A literal fixed to `value` was taken off the trail, which may keep
    /// entries pushed after it. Only for a family that
    /// [supports retraction](Self::supports_retract).
    fn retracted(&mut self, _j: VarId, _value: bool) {}

    /// Charge what the [`retracted`](Self::retracted) calls of one
    /// retraction read, inside the region that read it.
    fn charge_retracted(&mut self, _ticks: &mut TickCounter) {}

    /// The entries [`Self::retracted`] would read for the literal `j =
    /// value`, to weigh retracting it against replaying it.
    fn retract_cost(&self, _j: VarId, _value: bool) -> u64 {
        0
    }

    /// The entries propagating the literal `j = value` afresh would read.
    fn replay_cost(&self, _j: VarId, _value: bool) -> u64 {
        0
    }

    /// At the start of a kept pass, for each retracted variable `j`: queue
    /// what may now force it for another reason.
    fn wake_retracted(&mut self, _j: VarId, _queue: &mut PropQueue) {}

    /// Row `c` must be checked again at the start of the next kept pass: it
    /// found the last conflict, which the step may not have removed.
    fn recheck_row(&mut self, _c: ConstraintId, _queue: &mut PropQueue) {}

    /// [`begin_pass`](Self::begin_pass) for a pass that starts from the
    /// previous pass's trail with some entries retracted, rather than from
    /// the base, which is its first `base_len` entries. The default is
    /// `begin_pass`, right for a family whose state does not depend on the
    /// trail between passes.
    fn begin_kept_pass(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        _base_len: usize,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        self.begin_pass(problem, trail, le_allowance, ticks, queue);
    }

    /// Whether the family propagates the `≤` sides of the inequalities it
    /// owns: the rows then keep their allowance inside a theta level, and the
    /// family is handed the rows that have one at the start of each pass
    /// ([`begin_le_pass`](Self::begin_le_pass)). A `≤`-side forcing is pushed
    /// with kind [`PropagationKind::Bound`](crate::trail::PropagationKind::Bound),
    /// which conflict analysis reads on the side it forces, and is replayed
    /// through [`replay`](Self::replay) with rule [`LE_REPLAY_RULE`].
    fn le_side(&self) -> bool {
        false
    }

    /// After [`begin_pass`](Self::begin_pass), for a family with
    /// [`le_side`](Self::le_side): `le_rows` holds every row whose allowance
    /// in `le_allowance` may be finite (a superset), and `changed` the rows
    /// whose allowance may have changed since the last call.
    fn begin_le_pass(
        &mut self,
        _le_rows: &fixedbitset::FixedBitSet,
        _le_allowance: &[i64],
        _changed: LeChanges<'_>,
        _ticks: &mut TickCounter,
        _queue: &mut PropQueue,
    ) {
    }

    /// Run instance `p`. Returns the first conflict found.
    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)>;

    /// Whether instance `p` is idempotent: its own inferences create no new
    /// work for itself. The engine then suppresses its self-events while it
    /// runs ([`PropQueue::begin_run`]); a family should not store them either.
    fn idempotent(&self, p: PropId) -> bool;

    /// Debug builds: check that the root closure on `trail` is closed under
    /// bound consistency on every owned row that is not blocked, nor left open
    /// by a blocked row of `matrix` ([`rows_open_under_blocking`](Self::rows_open_under_blocking)).
    fn check_root_closure(&self, _matrix: &ConstraintMatrix, _trail: &Trail, _rc: &ReducedCosts) {}

    /// Re-run a recorded propagation `Family { rule, data }` on row `c`.
    fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)>;

    /// One pass of directional arc consistency (DAC) over the owned rows
    /// before the VAC loop, made of single-row multiplier steps. The row-by-row
    /// F∅IC runs after it.
    fn dac(&mut self, _steps: &mut DualSteps<'_>) {}

    /// Whether a propagation by `rule` needs [`explain`](Self::explain): its
    /// row alone does not imply it. Otherwise conflict analysis resolves it
    /// through the row, as a bound-consistency propagation.
    fn explained(&self, rule: u8) -> bool;

    /// Whether cutting-planes analysis, which reads the family's
    /// [implicit zeros](Self::implicit_zeros) as fixed, finds a propagation or
    /// conflict by `rule` implied by its row alone, although
    /// [`explain`](Self::explain) explains it to LP analysis.
    fn implied_by_row(&self, _rule: u8) -> bool {
        false
    }

    /// Whether the family's rows reach their bound-consistency fixpoint only
    /// together with rows it does not own (a table's rows with the
    /// normalization rows of its variables). The debug closure check then
    /// leaves them unchecked while such a row's propagation is pending.
    fn closed_with_outside_rows(&self) -> bool {
        false
    }

    /// Debug builds: push to `out` the family's rows that a blocked row can
    /// leave short of their bound-consistency fixpoint, because the family
    /// makes a deduction of theirs through the blocked row. The closure check
    /// leaves them unchecked.
    #[cfg(debug_assertions)]
    fn rows_open_under_blocking(
        &self,
        _matrix: &ConstraintMatrix,
        _rc: &ReducedCosts,
        _out: &mut Vec<ConstraintId>,
    ) {
    }

    /// The variables this family leaves off the trail although its rows fix
    /// them to 0 ([`ImplicitZeros`]). Asked once, when the family is added;
    /// one family at most has them.
    fn implicit_zeros(&self) -> Option<std::sync::Arc<dyn ImplicitZeros>> {
        None
    }

    /// An EPT step of size `step` (approximately) applied `dir`, the direction
    /// built by the last conflict analysis of the pass.
    fn direction_applied(&mut self, _dir: &Direction, _step: f64) {}

    /// Explain an [explained](Self::explained) propagation `Family { rule,
    /// data }` of `pivot` (with its coefficient in the direction) on row `c`,
    /// or the conflict on `c` when `pivot` is `None`, using literals fixed
    /// before trail entry `end`. `None` when no explanation can be built
    /// (overflow).
    #[allow(clippy::too_many_arguments)]
    fn explain(
        &mut self,
        c: ConstraintId,
        rule: u8,
        data: u32,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()>;

    /// Whether cutting-planes conflict analysis lets [`explain`](Self::explain)
    /// read the resolvent plus the explanation, leaving to the resolvent what
    /// it already offsets, rather than the explanation alone. The analysis
    /// then prepares the explanation as a reason when that keeps the
    /// conflict, and adds it unchanged otherwise. Meant for explanations
    /// summed from sides of equalities, which the assignment leaves tight but
    /// at unassigned literals.
    fn explains_against_resolvent(&self) -> bool {
        false
    }

    /// Explain a bound on the slack of row `slack_row` that the propagation
    /// `Family { rule, data }` on row `c` pushed, given the slack's
    /// coefficient `sigma` in the direction, which the rows added must cancel.
    /// Only a family that pushes slack bounds is asked.
    #[allow(clippy::too_many_arguments)]
    fn explain_slack(
        &mut self,
        _c: ConstraintId,
        _rule: u8,
        _data: u32,
        _slack_row: ConstraintId,
        _sigma: ActiveScalar,
        _reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        None
    }

    /// Conflict analysis learned row `c`, `Σ terms ≥ rhs`, which joins the
    /// working matrix. A family that keeps some of its variables off the
    /// trail can start pushing those the row contains.
    fn row_learned(&mut self, _c: ConstraintId, _terms: &[(VarId, i64)], _ticks: &mut TickCounter) {
    }

    /// Columns were added during the run, up to `num_vars`. They are in none
    /// of the family's instances, but every hook that takes a variable may now
    /// be called with one, so per-variable state must cover them.
    fn columns_added(&mut self, _num_vars: usize) {}

    /// Whether [`release`](Self::release) can give rows back.
    fn releasable(&self) -> bool {
        false
    }

    /// Give owned row `c` back to the linear rows for the rest of the solve:
    /// the family stops propagating it, and the caller restores the row in
    /// the working matrix. Returns whether it did. Called between passes.
    fn release(&mut self, _c: ConstraintId) -> bool {
        false
    }

    /// The slack form this family propagates for row `c`, if it propagates
    /// one: cutting-planes analysis reads it as the reason of what it forced.
    fn slack_form(&self, _c: ConstraintId) -> Option<crate::slack_rows::SlackFormRef<'_>> {
        None
    }

    /// Propagate `form`, the slack form of learned row `row`, if this family
    /// propagates slack forms. Returns whether it took it.
    fn add_slack_form(
        &mut self,
        _row: ConstraintId,
        _form: &crate::slack_rows::SlackForm,
        _matrix: &ConstraintMatrix,
    ) -> bool {
        false
    }
}

// ── Watch index ──────────────────────────────────────────────────────────────

/// A registration: the instance a fixing wakes, and a payload its family
/// chooses (for a table, the member row). Stored as-is in the index, so a
/// family is handed its registrations as a slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watch {
    pub prop: PropId,
    pub data: u32,
}

const NO_GROUP: u32 = u32::MAX;

/// The rule a `Bound` propagation on an owned row is replayed with: the
/// family re-runs every side of the row.
pub const LE_REPLAY_RULE: u8 = u8::MAX;

/// No family owns the row.
const NO_OWNER: u8 = u8::MAX;

/// Which instances each fixing wakes, for every family but the linear rows
/// (which use the column index of their matrix). Two indexes over variables:
///
/// - the **variable watches**, a CSC of [`Watch`]es per variable;
/// - the **group watches**: a variable may belong to one *group* (for a table,
///   the tuple indicators of one cost function), and a fixing of it wakes the
///   watchers of its group. A constraint over many variables of one group
///   registers once on the group rather than once per variable.
///
/// Each list is sorted by family, so a fixing is delivered in one call per
/// (list, family) run. Built once per solve, after the PropIds are laid out.
#[derive(Default)]
pub struct WatchIndex {
    var_start: Vec<u32>,
    var_watches: Vec<Watch>,
    group_of_var: Vec<u32>,
    group_start: Vec<u32>,
    group_watches: Vec<Watch>,
}

impl WatchIndex {
    /// The watches on `j`.
    #[inline]
    pub fn on_var(&self, j: VarId) -> &[Watch] {
        let idx = j.0 as usize;
        match self.var_start.get(idx + 1) {
            Some(&end) => &self.var_watches[self.var_start[idx] as usize..end as usize],
            None => &[],
        }
    }

    /// The watches on the group of `j`, if it belongs to one.
    #[inline]
    pub fn on_group_of(&self, j: VarId) -> &[Watch] {
        match self.group_of_var.get(j.0 as usize) {
            Some(&g) if g != NO_GROUP => {
                let g = g as usize;
                &self.group_watches[self.group_start[g] as usize..self.group_start[g + 1] as usize]
            }
            _ => &[],
        }
    }

    /// The run of `list` whose instances are in `props`: a family's own
    /// registrations, found without knowing where the other families' are.
    #[inline]
    pub fn run(list: &[Watch], props: std::ops::Range<u32>) -> &[Watch] {
        let start = list
            .iter()
            .position(|w| props.contains(&w.prop.0))
            .unwrap_or(list.len());
        let len = list[start..]
            .iter()
            .position(|w| !props.contains(&w.prop.0))
            .unwrap_or(list.len() - start);
        &list[start..start + len]
    }
}

/// Collects the registrations of every family at layout.
#[derive(Default)]
pub struct Registry {
    num_vars: usize,
    vars: Vec<(u32, Watch)>,
    group_of_var: Vec<u32>,
    num_groups: u32,
    groups: Vec<(u32, Watch)>,
}

/// A group of variables declared through [`Registry::group`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupId(u32);

impl Registry {
    fn begin(&mut self, num_vars: usize) {
        self.num_vars = num_vars;
        self.vars.clear();
        self.groups.clear();
        self.group_of_var.clear();
        self.group_of_var.resize(num_vars, NO_GROUP);
        self.num_groups = 0;
    }

    /// Wake `w.prop` on every fixing of `j`.
    pub fn watch(&mut self, j: VarId, w: Watch) {
        self.vars.push((j.0, w));
    }

    /// Declare a group of variables. A variable belongs to at most one group.
    pub fn group(&mut self, vars: impl IntoIterator<Item = VarId>) -> GroupId {
        let g = self.num_groups;
        self.num_groups += 1;
        for j in vars {
            let slot = &mut self.group_of_var[j.0 as usize];
            assert_eq!(*slot, NO_GROUP, "x{} is in two watch groups", j.0);
            *slot = g;
        }
        GroupId(g)
    }

    /// Wake `w.prop` on every fixing of a variable of `group`.
    pub fn watch_group(&mut self, group: GroupId, w: Watch) {
        self.groups.push((group.0, w));
    }

    /// Bucket the registrations into `index`, stably: families register in
    /// PropId order, so each list comes out sorted by family, and within a
    /// family in registration order.
    fn finish(&mut self, index: &mut WatchIndex) {
        fn bucket(n: usize, items: &[(u32, Watch)], start: &mut Vec<u32>, out: &mut Vec<Watch>) {
            start.clear();
            start.resize(n + 1, 0);
            for &(k, _) in items {
                start[k as usize + 1] += 1;
            }
            for k in 0..n {
                start[k + 1] += start[k];
            }
            out.clear();
            out.resize(
                items.len(),
                Watch {
                    prop: PropId(0),
                    data: 0,
                },
            );
            let mut fill: Vec<u32> = start[..n].to_vec();
            for &(k, w) in items {
                out[fill[k as usize] as usize] = w;
                fill[k as usize] += 1;
            }
        }
        bucket(
            self.num_vars,
            &self.vars,
            &mut index.var_start,
            &mut index.var_watches,
        );
        bucket(
            self.num_groups as usize,
            &self.groups,
            &mut index.group_start,
            &mut index.group_watches,
        );
        std::mem::swap(&mut index.group_of_var, &mut self.group_of_var);
    }
}

/// The families of propagators of a model, other than the linear rows, the
/// layout of every instance's PropId, and the watch index that delivers
/// fixings to them.
#[derive(Default)]
pub struct Propagators {
    families: Families,
    index: WatchIndex,
    registry: Registry,
    /// The first learned row (§9.5), if any.
    first_learned_row: Option<u32>,
    implicit: Option<std::sync::Arc<dyn ImplicitZeros>>,
}

/// The families themselves, apart from the watch index so that a running
/// family can read the index through its [`Io`].
#[derive(Default)]
pub struct Families {
    kinds: Vec<Box<dyn PropagatorKind>>,
    /// First PropId of each family, increasing. The linear rows' instances are
    /// `0..rows_end`.
    first: Vec<u32>,
    rows_end: u32,
    /// The rows `0..rows_end` has instances for: the rows laid out, and
    /// room for rows learned later (see [`Propagators::rows_added`]).
    row_capacity: usize,
    /// Incremented by every layout, so that a holder of a queue can tell
    /// whether the instances it was built over have moved.
    generation: u64,
    num_props: usize,
    /// The family of each instance from `rows_end` on, the free PropIds held
    /// for a family ([`PropagatorKind::spare_props`]) included.
    kind: Vec<u8>,
    /// The PropIds laid out for each family, its instances and the free ones.
    capacity: Vec<usize>,
    /// Whether each constraint is owned by some family.
    owned: Vec<bool>,
    /// The family owning each constraint, [`NO_OWNER`] for none.
    owner: Vec<u8>,
    /// The families notified of every fixing
    /// ([`PropagatorKind::notified_of_every_fixing`]).
    every_fixing: Vec<u8>,
}

impl Propagators {
    /// No family besides the linear rows.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Add a family. Its rows must not be owned by another one.
    pub fn push(&mut self, kind: Box<dyn PropagatorKind>) {
        let f = &mut self.families;
        let index = f.kinds.len();
        assert!(index < u8::MAX as usize, "too many propagator families");
        let mask = kind.owned_rows();
        if f.owned.len() < mask.len() {
            f.owned.resize(mask.len(), false);
            f.owner.resize(mask.len(), NO_OWNER);
        }
        for (c, &owned) in mask.iter().enumerate() {
            if owned {
                assert!(!f.owned[c], "row C{c} owned by two propagator families");
                f.owned[c] = true;
                f.owner[c] = index as u8;
            }
        }
        if kind.notified_of_every_fixing() {
            f.every_fixing.push(index as u8);
        }
        if let Some(implicit) = kind.implicit_zeros() {
            assert!(
                self.implicit.is_none(),
                "two families leave variables off the trail"
            );
            self.implicit = Some(implicit);
        }
        let f = &mut self.families;
        f.kinds.push(kind);
        f.first.push(0);
        f.capacity.push(0);
    }

    pub fn is_empty(&self) -> bool {
        self.families.kinds.is_empty()
    }

    /// Lay out the PropIds of `num_rows` linear rows, then of each family, and
    /// build the watch index over `num_vars` variables. Once per solve, before
    /// any queue is built.
    pub fn layout(&mut self, num_rows: usize, num_vars: usize, ticks: &mut TickCounter) {
        self.families.row_capacity = num_rows;
        self.relayout(num_vars, ticks);
    }

    /// Take in rows learned up to `num_rows`, and, with `families_grew`, new
    /// instances of some family. Lays the instances out again only when the
    /// rows outgrew the room left for them, which the new layout makes an
    /// eighth of the rows (the rows come before the families, so a row past
    /// the room moves every family's instances), or a family outgrew its
    /// free PropIds. Returns whether it laid them out again.
    pub fn rows_added(
        &mut self,
        num_rows: usize,
        num_vars: usize,
        families_grew: bool,
        ticks: &mut TickCounter,
    ) -> bool {
        let f = &mut self.families;
        if num_rows > f.row_capacity {
            f.row_capacity = num_rows + (num_rows / 8).max(64);
        } else if !families_grew
            || f.kinds
                .iter()
                .zip(&f.capacity)
                .all(|(kind, &cap)| kind.num_props() <= cap)
        {
            return false;
        }
        self.relayout(num_vars, ticks);
        true
    }

    /// Changes whenever the instances are laid out again: a queue built
    /// before then must be rebuilt.
    pub fn layout_generation(&self) -> u64 {
        self.families.generation
    }

    fn relayout(&mut self, num_vars: usize, ticks: &mut TickCounter) {
        crate::trace_scope!("propagator_layout");
        let f = &mut self.families;
        f.generation += 1;
        let mut next = u32::try_from(ROW_PROPS * f.row_capacity).expect("PropIds must fit in u32");
        f.rows_end = next;
        f.kind.clear();
        for (k, ((kind, first), cap)) in f
            .kinds
            .iter_mut()
            .zip(&mut f.first)
            .zip(&mut f.capacity)
            .enumerate()
        {
            *first = next;
            kind.set_first_prop(next);
            debug_assert!(kind.spare_props() == 0 || kind.notified_of_every_fixing());
            let n = kind.num_props() + kind.spare_props();
            *cap = n;
            f.kind.extend(std::iter::repeat_n(k as u8, n));
            next = next
                .checked_add(u32::try_from(n).expect("PropIds must fit in u32"))
                .expect("PropIds must fit in u32");
        }
        f.num_props = next as usize;

        let laid = (num_vars + (f.num_props - f.rows_end as usize)) as u64;
        crate::charge_span!(
            ticks,
            PROPAGATOR_LAYOUT_ALPHA * laid,
            "propagator_layout",
            items = laid
        );
        self.registry.begin(num_vars);
        for kind in &f.kinds {
            kind.register(&mut self.registry);
        }
        let watches = (self.registry.vars.len() + self.registry.groups.len()) as u64;
        crate::charge_span!(
            ticks,
            PROPAGATOR_WATCH_ALPHA * watches,
            "propagator_watches",
            items = watches
        );
        self.registry.finish(&mut self.index);
    }

    /// A queue over every instance laid out by [`layout`](Self::layout).
    pub fn new_queue(&self) -> PropQueue {
        let mut queue = PropQueue::new(self.families.num_props, NUM_LEVELS);
        if let Some(c) = self.first_learned_row {
            queue.set_first_learned_row(c);
        }
        queue
    }

    /// Rows from `c` on are learned rows, propagated first.
    pub fn set_first_learned_row(&mut self, c: ConstraintId) {
        self.first_learned_row = Some(c.0);
    }

    /// The first learned row, or `u32::MAX` when there is none.
    pub fn first_learned_row(&self) -> u32 {
        self.first_learned_row.unwrap_or(u32::MAX)
    }

    /// Whether `p` is a linear row's instance.
    #[inline]
    pub fn is_row_prop(&self, p: PropId) -> bool {
        p.0 < self.families.rows_end
    }

    /// The family of non-row instance `p`.
    pub fn family_of_prop(&self, p: PropId) -> u8 {
        self.families.family_of(p) as u8
    }

    /// Debug checks: which families have an instance queued, one entry per
    /// family in `out`; returns the number of family instances queued.
    /// Linear in the number of instances.
    pub fn pending_families(&self, queue: &PropQueue, out: &mut Vec<bool>) -> usize {
        let f = &self.families;
        out.clear();
        out.resize(f.kinds.len(), false);
        let mut queued = 0;
        for p in f.rows_end..f.num_props as u32 {
            if queue.contains(PropId(p)) {
                out[f.family_of(PropId(p))] = true;
                queued += 1;
            }
        }
        queued
    }

    /// The families, and the watch index to build their [`Io`] with.
    #[inline]
    pub fn split(&mut self) -> (&mut Families, &WatchIndex) {
        (&mut self.families, &self.index)
    }

    /// Per-constraint ownership mask (may be shorter than the number of
    /// constraints, or empty).
    pub fn owned_rows(&self) -> &[bool] {
        &self.families.owned
    }

    #[inline]
    pub fn is_owned(&self, c: ConstraintId) -> bool {
        self.families
            .owned
            .get(c.0 as usize)
            .copied()
            .unwrap_or(false)
    }

    /// The family owning row `c`, if one does.
    #[inline]
    pub fn owner_of(&self, c: ConstraintId) -> Option<u8> {
        match self.families.owner.get(c.0 as usize) {
            Some(&f) if f != NO_OWNER => Some(f),
            _ => None,
        }
    }

    /// Whether row `c` is free of the families or can be given back to the
    /// linear rows ([`release`](Self::release)).
    #[inline]
    pub fn releasable(&self, c: ConstraintId) -> bool {
        self.owner_of(c)
            .is_none_or(|f| self.families.kinds[f as usize].releasable())
    }

    /// Give owned row `c` back to the linear rows for the rest of the solve
    /// ([`PropagatorKind::release`]). Returns whether it was owned and given
    /// back.
    pub fn release(&mut self, c: ConstraintId) -> bool {
        let Some(f) = self.owner_of(c) else {
            return false;
        };
        if !self.families.kinds[f as usize].release(c) {
            return false;
        }
        self.families.owned[c.0 as usize] = false;
        self.families.owner[c.0 as usize] = NO_OWNER;
        true
    }

    /// Whether a family owns row `c` and propagates its `≤` side.
    #[inline]
    pub fn owns_le_side(&self, c: ConstraintId) -> bool {
        self.owner_of(c)
            .is_some_and(|f| self.families.kinds[f as usize].le_side())
    }

    /// Hand the rows with a `≤` side to the families that propagate them.
    pub fn begin_le_pass(
        &mut self,
        le_rows: &fixedbitset::FixedBitSet,
        le_allowance: &[i64],
        changed: LeChanges<'_>,
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        for kind in &mut self.families.kinds {
            if kind.le_side() {
                kind.begin_le_pass(le_rows, le_allowance, changed, ticks, queue);
            }
        }
    }

    /// `j` was fixed to `value` by a linear row (or a seed): wake its watchers.
    #[inline]
    pub fn notify_fix(&mut self, j: VarId, value: bool, queue: &mut PropQueue) {
        if self.is_empty() {
            return;
        }
        self.families.deliver(&self.index, j, value, queue, None);
    }

    pub fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        for kind in &mut self.families.kinds {
            kind.begin_root(all, queue);
        }
    }

    pub fn rebuild_base(
        &mut self,
        root_trail: &Trail,
        seeds: &[i8],
        rc: &ReducedCosts,
        ticks: &mut TickCounter,
    ) {
        for kind in &mut self.families.kinds {
            kind.rebuild_base(root_trail, seeds, rc, ticks);
        }
    }

    pub fn relist_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        for kind in &mut self.families.kinds {
            kind.relist_base(root_trail, seeds, ticks);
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
        for kind in &mut self.families.kinds {
            kind.patch_base(changes, root_trail, seeds, ticks);
        }
    }

    pub fn dac(&mut self, steps: &mut DualSteps<'_>) {
        for kind in &mut self.families.kinds {
            kind.dac(steps);
        }
    }

    pub fn begin_pass(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        for kind in &mut self.families.kinds {
            kind.begin_pass(problem, trail, le_allowance, ticks, queue);
        }
    }

    pub fn num_families(&self) -> usize {
        self.families.kinds.len()
    }

    /// Whether every family can keep its state across a retraction
    /// ([`PropagatorKind::supports_retract`]).
    pub fn supports_retract(&self) -> bool {
        self.families.kinds.iter().all(|k| k.supports_retract())
    }

    pub fn retracted(&mut self, j: VarId, value: bool) {
        for kind in &mut self.families.kinds {
            kind.retracted(j, value);
        }
    }

    pub fn charge_retracted(&mut self, ticks: &mut TickCounter) {
        for kind in &mut self.families.kinds {
            kind.charge_retracted(ticks);
        }
    }

    pub fn retract_cost(&self, j: VarId, value: bool) -> u64 {
        self.families
            .kinds
            .iter()
            .map(|k| k.retract_cost(j, value))
            .sum()
    }

    pub fn replay_cost(&self, j: VarId, value: bool) -> u64 {
        self.families
            .kinds
            .iter()
            .map(|k| k.replay_cost(j, value))
            .sum()
    }

    pub fn wake_retracted(&mut self, j: VarId, queue: &mut PropQueue) {
        for kind in &mut self.families.kinds {
            kind.wake_retracted(j, queue);
        }
    }

    /// Give row `c`, which found the last conflict, back to its owner to
    /// check again. Returns whether a family owns it.
    pub fn recheck_row(&mut self, c: ConstraintId, queue: &mut PropQueue) -> bool {
        match self.owner_of(c) {
            Some(k) => {
                self.families.kinds[k as usize].recheck_row(c, queue);
                true
            }
            None => false,
        }
    }

    pub fn begin_kept_pass(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        base_len: usize,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        for kind in &mut self.families.kinds {
            kind.begin_kept_pass(problem, trail, base_len, le_allowance, ticks, queue);
        }
    }

    /// Debug builds: check every family's root closure on `trail`.
    pub fn check_root_closure(&self, matrix: &ConstraintMatrix, trail: &Trail, rc: &ReducedCosts) {
        if cfg!(debug_assertions) {
            for kind in &self.families.kinds {
                kind.check_root_closure(matrix, trail, rc);
            }
        }
    }

    /// Whether `family` explains its propagations by `rule`.
    pub fn explained(&self, family: u8, rule: u8) -> bool {
        self.families.kinds[family as usize].explained(rule)
    }

    /// See [`PropagatorKind::closed_with_outside_rows`].
    pub fn closed_with_outside_rows(&self, family: u8) -> bool {
        self.families.kinds[family as usize].closed_with_outside_rows()
    }

    /// See [`PropagatorKind::rows_open_under_blocking`]; every family's rows.
    #[cfg(debug_assertions)]
    pub fn rows_open_under_blocking(
        &self,
        matrix: &ConstraintMatrix,
        rc: &ReducedCosts,
    ) -> Vec<ConstraintId> {
        let mut out = Vec::new();
        for kind in &self.families.kinds {
            kind.rows_open_under_blocking(matrix, rc, &mut out);
        }
        out
    }

    /// See [`PropagatorKind::explains_against_resolvent`].
    pub fn explains_against_resolvent(&self, family: u8) -> bool {
        self.families.kinds[family as usize].explains_against_resolvent()
    }

    /// See [`PropagatorKind::implied_by_row`].
    pub fn implied_by_row(&self, family: u8, rule: u8) -> bool {
        self.families.kinds[family as usize].implied_by_row(rule)
    }

    /// The variables a family leaves off the trail although fixed to 0
    /// ([`ImplicitZeros`]); shared, so that an analysis can read them while it
    /// holds the families mutably.
    pub fn implicit_zeros(&self) -> Option<std::sync::Arc<dyn ImplicitZeros>> {
        self.implicit.clone()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn explain(
        &mut self,
        c: ConstraintId,
        family: u8,
        rule: u8,
        data: u32,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        self.families.kinds[family as usize].explain(c, rule, data, pivot, end, reason)
    }

    /// Explain a slack bound pushed by `family` (see
    /// [`PropagatorKind::explain_slack`]).
    #[allow(clippy::too_many_arguments)]
    pub fn explain_slack(
        &mut self,
        c: ConstraintId,
        family: u8,
        rule: u8,
        data: u32,
        slack_row: ConstraintId,
        sigma: ActiveScalar,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        self.families.kinds[family as usize].explain_slack(c, rule, data, slack_row, sigma, reason)
    }

    /// The slack form family `family` propagates for row `c`
    /// ([`PropagatorKind::slack_form`]).
    pub fn slack_form(
        &self,
        family: u8,
        c: ConstraintId,
    ) -> Option<crate::slack_rows::SlackFormRef<'_>> {
        self.families.kinds[family as usize].slack_form(c)
    }

    /// Hand `form`, the slack form of learned row `row`, to the family that
    /// propagates slack forms. Returns whether one took it; the caller lays
    /// the instances out again.
    pub fn add_slack_form(
        &mut self,
        row: ConstraintId,
        form: &crate::slack_rows::SlackForm,
        matrix: &ConstraintMatrix,
    ) -> bool {
        self.families
            .kinds
            .iter_mut()
            .any(|kind| kind.add_slack_form(row, form, matrix))
    }

    /// See [`PropagatorKind::row_learned`].
    pub fn row_learned(
        &mut self,
        c: ConstraintId,
        terms: &[(VarId, i64)],
        ticks: &mut TickCounter,
    ) {
        for kind in &mut self.families.kinds {
            kind.row_learned(c, terms, ticks);
        }
    }

    /// See [`PropagatorKind::columns_added`]. Call before the rows over the
    /// new columns are learned.
    pub fn columns_added(&mut self, num_vars: usize) {
        for kind in &mut self.families.kinds {
            kind.columns_added(num_vars);
        }
    }

    /// An EPT step of size `step` (approximately) applied `dir`.
    pub fn direction_applied(&mut self, dir: &Direction, step: f64) {
        for kind in &mut self.families.kinds {
            kind.direction_applied(dir, step);
        }
    }

    /// A run of the θ schedule ended. Whether a family added rows.
    pub fn run_ended(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        ticks: &mut TickCounter,
    ) -> bool {
        let mut added = false;
        for kind in &mut self.families.kinds {
            added |= kind.run_ended(matrix, root_trail, ticks);
        }
        added
    }

    /// The root closure was first built, or grew.
    pub fn root_closure_changed(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        ticks: &mut TickCounter,
    ) {
        crate::mem_built!("families: kept by a root-closure change", {
            for kind in &mut self.families.kinds {
                kind.root_closure_changed(matrix, root_trail, ticks);
            }
        });
    }

    /// Add every family's counters to `stats`.
    pub fn report(&self, stats: &mut VacStats) {
        for kind in &self.families.kinds {
            kind.report(stats);
        }
    }
}

impl Families {
    #[inline]
    fn family_of(&self, p: PropId) -> usize {
        self.kind[(p.0 - self.rows_end) as usize] as usize
    }

    /// Hand each family its runs of the watches on `j` and on `j`'s group,
    /// and the fixing alone to the families notified of every fixing, except
    /// family `skip`.
    fn deliver(
        &mut self,
        index: &WatchIndex,
        j: VarId,
        value: bool,
        queue: &mut PropQueue,
        skip: Option<usize>,
    ) {
        for list in [index.on_var(j), index.on_group_of(j)] {
            let mut i = 0;
            while i < list.len() {
                let k = self.family_of(list[i].prop);
                let mut end = i + 1;
                while end < list.len() && self.family_of(list[end].prop) == k {
                    end += 1;
                }
                if skip != Some(k) {
                    self.kinds[k].notify(j, value, &list[i..end], queue);
                }
                i = end;
            }
        }
        for &k in &self.every_fixing {
            if skip != Some(k as usize) {
                self.kinds[k as usize].notify(j, value, &[], queue);
            }
        }
    }

    /// Record family `index` in a `Family` conflict it returned.
    fn stamp(
        index: usize,
        conflict: Option<(ConstraintId, ConflictKind)>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        conflict.map(|(c, kind)| match kind {
            ConflictKind::Family {
                rule,
                data,
                le_side,
                ..
            } => (
                c,
                ConflictKind::Family {
                    family: index as u8,
                    rule,
                    data,
                    le_side,
                },
            ),
            kind => (c, kind),
        })
    }

    /// Run non-row instance `p`.
    pub fn propagate(
        &mut self,
        p: PropId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let index = self.family_of(p);
        let start = io.trail.len();
        let idempotent = self.kinds[index].idempotent(p);
        if idempotent {
            io.queue.begin_run(p);
        }
        io.family = index as u8;
        let conflict = self.kinds[index].propagate(p, io);
        if idempotent {
            io.queue.end_run(p);
        }
        self.notify_others(index, io, start);
        Self::stamp(index, conflict)
    }

    /// A family delivers its own fixings to itself as it makes them; deliver
    /// the trail entries from `start` on to the others.
    fn notify_others(&mut self, index: usize, io: &mut Io<'_>, start: usize) {
        if self.kinds.len() < 2 && self.every_fixing.is_empty() {
            return;
        }
        for p in start..io.trail.len() {
            if let Entry::Lit(j, value) = io.trail.entry_at(p) {
                self.deliver(io.watches, j, value, io.queue, Some(index));
            }
        }
    }

    /// Re-run a recorded propagation `Family { family, rule, data }` on row
    /// `c`.
    pub fn replay(
        &mut self,
        c: ConstraintId,
        family: u8,
        rule: u8,
        data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let index = family as usize;
        let start = io.trail.len();
        io.family = family;
        let conflict = self.kinds[index].replay(c, rule, data, io);
        self.notify_others(index, io, start);
        Self::stamp(index, conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(prop: u32, data: u32) -> Watch {
        Watch {
            prop: PropId(prop),
            data,
        }
    }

    #[test]
    fn the_index_keeps_family_runs_in_registration_order() {
        let mut reg = Registry::default();
        reg.begin(4);
        // Family A (props 10..12), then family B (props 20..22).
        reg.watch(VarId(2), w(11, 7));
        reg.watch(VarId(0), w(10, 1));
        reg.watch(VarId(2), w(10, 3));
        let a = reg.group([VarId(1), VarId(3)]);
        reg.watch_group(a, w(10, 9));
        reg.watch(VarId(2), w(21, 5));
        reg.watch_group(a, w(20, 4));
        let mut index = WatchIndex::default();
        reg.finish(&mut index);

        assert_eq!(index.on_var(VarId(2)), &[w(11, 7), w(10, 3), w(21, 5)]);
        assert_eq!(index.on_var(VarId(1)), &[]);
        assert_eq!(index.on_group_of(VarId(3)), &[w(10, 9), w(20, 4)]);
        assert_eq!(index.on_group_of(VarId(0)), &[]);
        // Out of range: a variable added after the layout has no watches.
        assert_eq!(index.on_var(VarId(9)), &[]);
        assert_eq!(index.on_group_of(VarId(9)), &[]);

        let list = index.on_var(VarId(2));
        assert_eq!(WatchIndex::run(list, 10..12), &[w(11, 7), w(10, 3)]);
        assert_eq!(WatchIndex::run(list, 20..22), &[w(21, 5)]);
        assert_eq!(WatchIndex::run(list, 30..32), &[]);
    }
}
