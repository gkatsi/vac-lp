//! Propagators for tables: cost functions in the local polytope encoding.
//!
//! A cost function `f` over scope `(v_1, ..., v_r)` is encoded with a *tuple
//! indicator* `y_t` per allowed tuple and one *marginalization row*
//!
//! ```text
//! R_{k,a}:  Σ_{t : t_k = a} y_t − x_{v_k,a} = 0
//! ```
//!
//! per scope position `k` and value `a`, where `x_{v_k,a}` is the value
//! indicator. A [`TableGroups`] owns the marginalization rows of the declared
//! cost functions (a *group* per cost function) and propagates them as a
//! table instead of row by row, as a [`PropagatorKind`].
//!
//! **Root closure.** On the root trail the group propagates bound consistency
//! on each member row, to the row's own fixpoint, with reason the row itself.
//! Tuple indicators are ordinary trail variables there.
//!
//! **Working propagation.** Above the root, every variable of a group is an
//! ordinary trail variable, and virtual seeds fix tuple indicators like any
//! other variable (`rc0 ≥ θ` → 1, `rc1 ≥ θ` → 0). A tuple is *removed* when its
//! indicator is fixed to 0. Each row keeps a residual support, an entry whose
//! tuple is not removed, found by a circular search from the previous one. The
//! group
//!
//! - fixes the tuples of a row to 0 when its value indicator is fixed to 0
//!   ([`RULE_REMOVE`]; reason: the row);
//! - fixes a value indicator to 0 when its row has no support left
//!   ([`RULE_SUPPORT`], explained; reason: the row plus, for each tuple
//!   removed above the root, the reason row of its removal, so that the tuples
//!   cancel);
//! - fixes a value indicator to 1 when a tuple of its row is fixed to 1
//!   ([`RULE_TUPLE`]; reason: the row).
//!
//! Together with the normalization rows `Σ_a x_{v,a} = 1`, these rules deduce
//! every value indicator that bound consistency on the marginalization rows
//! deduces. A tuple indicator that a row's last support would force to 1 is left
//! free: the value indicators it would force follow from the normalization rows.
//!
//! **Base.** The virtual seeds change only for the variables an EPT step
//! touches, so the group keeps, in step with them, each row's support over the
//! seeds alone, the rows with none, the tuples seeded to 1 and the rows whose
//! value indicator is seeded to 0. A pass starts from these lists rather than
//! from the seeds.
//!
//! The member rows are removed from the working matrix that the row-by-row
//! propagators read, so they never enter the row queues, and tuple indicators
//! have no column there. Conflict analysis and EPT still read the original
//! matrix: every reason is a combination of original rows.

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
use crate::propagation::GROUP_LEVEL;
use crate::propagator::{Io, PropagatorKind, Registry, SEED_ONE, SEED_ZERO, Watch, WatchIndex};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{
        TABLE_BASE_ALPHA, TABLE_BUILD_ALPHA, TABLE_DAC_ALPHA, TABLE_EXPLAIN_ALPHA,
        TABLE_KILL_ALPHA, TABLE_PASS_ALPHA, TABLE_PATCH_ALPHA, TABLE_REMOVE_ALPHA,
        TABLE_REPLAY_ALPHA, TABLE_ROOT_ALPHA, TABLE_SUPPORT_ALPHA,
    },
};
use crate::trail::{PropagationKind, Reason, Trail};
use crate::vac::DualSteps;

const NONE: u32 = u32::MAX;
/// Payload of a table's watch on its group of tuple indicators, where a
/// value-indicator watch carries its member row.
const TUPLE_WATCH: u32 = u32::MAX;

/// Rule tag: the tuples of a row whose value indicator is 0 are fixed to 0.
pub const RULE_REMOVE: u8 = 0;
/// Rule tag: a value with no support left is fixed to 0.
pub const RULE_SUPPORT: u8 = 1;
/// Rule tag: a value with a tuple fixed to 1 is fixed to 1.
pub const RULE_TUPLE: u8 = 2;

const REMOVE: PropagationKind = PropagationKind::Group { rule: RULE_REMOVE };
const SUPPORT: PropagationKind = PropagationKind::GroupExplained { rule: RULE_SUPPORT };
const TUPLE: PropagationKind = PropagationKind::Group { rule: RULE_TUPLE };
const NO_SUPPORT: ConflictKind = ConflictKind::GroupExplained { rule: RULE_SUPPORT };

/// The declared tables of a model, their virtual base and their propagation
/// events. Rows, entries and tuples are numbered globally across groups.
#[derive(Default)]
pub struct TableGroups {
    // ── Structure ────────────────────────────────────────────────────────────
    /// `group_row_start[g]..group_row_start[g+1]`: the member rows of group `g`,
    /// in scope position order.
    group_row_start: Vec<u32>,
    /// `group_tuple_start[g]..group_tuple_start[g+1]`: the tuples of group `g`.
    group_tuple_start: Vec<u32>,
    /// The scope position whose value indicators have the largest variable
    /// index, per group: DAC moves the group's costs onto it.
    group_target: Vec<u32>,
    /// The groups in increasing order of their target's variable index.
    dac_order: Vec<u32>,
    row_constraint: Vec<ConstraintId>,
    row_position: Vec<u32>,
    row_value_var: Vec<VarId>,
    row_group: Vec<u32>,
    /// `row_entry_start[r]..row_entry_start[r+1]`: the entries of row `r`, one
    /// per tuple of the row.
    row_entry_start: Vec<u32>,
    entry_tuple: Vec<u32>,
    entry_row: Vec<u32>,
    tuple_var: Vec<VarId>,
    tuple_group: Vec<u32>,
    /// `tuple_entry_start[t]..tuple_entry_start[t+1]`: the entries of tuple `t`,
    /// one per scope position, in position order.
    tuple_entry_start: Vec<u32>,
    tuple_entries: Vec<u32>,
    /// Member row of each constraint, or `NONE`.
    row_of_constraint: Vec<u32>,
    /// Whether each constraint is a member row.
    owned: Vec<bool>,
    /// Tuple of each variable, or `NONE`.
    tuple_of_var: Vec<u32>,
    /// `value_row_start[j]..value_row_start[j+1]`: the member rows whose value
    /// indicator is `j`.
    value_row_start: Vec<u32>,
    value_rows: Vec<u32>,

    // ── Base ─────────────────────────────────────────────────────────────────
    /// Residual support of each row: an entry whose tuple is not removed, or
    /// `NONE` when the root closure and the seeds remove every tuple of the row.
    support: Vec<u32>,
    /// Rows with no tuple left over the seeds, per group. Filtered lazily.
    zero_rows: Vec<Vec<u32>>,
    in_zero: Vec<bool>,
    /// Tuples seeded to 1, per group. Filtered lazily.
    one_tuples: Vec<Vec<u32>>,
    in_one: Vec<bool>,
    /// Rows whose value indicator is seeded to 0, per group. Filtered lazily.
    seed_rows: Vec<Vec<u32>>,
    in_seed: Vec<bool>,
    /// Groups whose lists may be non-empty, so a pass visits these rather than
    /// every group.
    listed_groups: Vec<u32>,
    group_listed: Vec<bool>,

    // ── Events ───────────────────────────────────────────────────────────────
    /// Root closure (bound consistency on the member rows) rather than the
    /// working propagation.
    root_mode: bool,
    /// PropId of group 0; group `g` is instance `first_prop + g`.
    first_prop: u32,
    /// The group being run, or `NONE`. It is not enqueued again while it runs:
    /// its own events land in its `pending` list, which it is walking.
    running: u32,
    /// Rows to process, per group: in root mode rows with a newly fixed
    /// variable, otherwise rows whose value indicator is fixed to 0. A list is
    /// valid only for the groups in `pending_valid`, and is emptied lazily when
    /// its group first gets work in a pass.
    pending: Vec<Vec<u32>>,
    pending_valid: StampSet<u32>,
    row_pending: StampSet<u32>,
    /// The groups that still have to act on their virtual base in this pass.
    pass_start: StampSet<u32>,

    // ── DAC scratch ──────────────────────────────────────────────────────────
    /// Per tuple: the cost left on its indicator, `−rc_signed(y_t)`.
    dac_tuple_cost: Vec<ActiveScalar>,
    /// Per tuple: the value-indicator costs of the positions not yet extended.
    dac_rest: Vec<ActiveScalar>,
    /// Per row of a target position: the cost to project onto its value
    /// indicator.
    dac_project: Vec<Option<ActiveScalar>>,
}

impl TableGroups {
    /// A model with no declared tables.
    pub fn empty() -> Self {
        Self {
            group_row_start: vec![0],
            group_tuple_start: vec![0],
            row_entry_start: vec![0],
            tuple_entry_start: vec![0],
            running: NONE,
            ..Self::default()
        }
    }

    /// Index the declared tables of `matrix`. `groups[g][k]` lists the
    /// marginalization rows of scope position `k` of cost function `g`.
    ///
    /// The caller has validated the declaration: each row is an equality with
    /// right-hand side 0, one value indicator with coefficient −1 and tuple
    /// indicators with coefficient +1; every position partitions the same
    /// tuple set; value indicators are distinct within a group; tuple
    /// indicators occur in no other row; no row belongs to two groups.
    ///
    /// A row with no tuple (`−x = 0`) is left to the row-by-row propagators, and
    /// a cost function with no tuple declares no group.
    pub fn build(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        groups: &[Vec<Vec<ConstraintId>>],
        ticks: &mut TickCounter,
    ) -> Self {
        crate::trace_scope!("table_build");
        let nc = matrix.num_constraints();
        let mut s = Self::empty();
        if groups.is_empty() {
            return s;
        }
        s.row_of_constraint = vec![NONE; nc];
        s.owned = vec![false; nc];
        s.tuple_of_var = vec![NONE; num_vars];
        let mut scanned: u64 = 0;

        for positions in groups {
            let Some(first) = positions.first() else {
                continue;
            };
            let g = (s.group_row_start.len() - 1) as u32;
            let arity = positions.len() as u32;
            let tuples_before = s.tuple_var.len();
            for &c in first {
                for (j, a) in matrix.row(c) {
                    if a == 1 {
                        s.tuple_of_var[j.0 as usize] = s.tuple_var.len() as u32;
                        s.tuple_var.push(j);
                        s.tuple_group.push(g);
                    }
                }
            }
            if s.tuple_var.len() == tuples_before {
                continue;
            }
            let mut slots = *s.tuple_entry_start.last().expect("non-empty start array");
            for _ in tuples_before..s.tuple_var.len() {
                slots += arity;
                s.tuple_entry_start.push(slots);
            }
            s.tuple_entries.resize(slots as usize, NONE);

            for (k, rows) in positions.iter().enumerate() {
                for &c in rows {
                    let len = matrix.row_len(c);
                    scanned += len as u64;
                    if len < 2 {
                        continue;
                    }
                    let r = s.row_constraint.len() as u32;
                    debug_assert!(matrix.is_equality(c) && matrix.rhs(c) == 0);
                    debug_assert!(!s.owned[c.0 as usize], "row declared twice");
                    let mut value_var = None;
                    for (j, a) in matrix.row(c) {
                        if a == 1 {
                            let t = s.tuple_of_var[j.0 as usize];
                            debug_assert_ne!(t, NONE, "tuple missing from the first position");
                            let e = s.entry_tuple.len() as u32;
                            s.entry_tuple.push(t);
                            s.entry_row.push(r);
                            let slot = s.tuple_entry_start[t as usize] as usize + k;
                            debug_assert_eq!(s.tuple_entries[slot], NONE);
                            s.tuple_entries[slot] = e;
                        } else {
                            debug_assert_eq!(a, -1);
                            value_var = Some(j);
                        }
                    }
                    s.row_constraint.push(c);
                    s.row_position.push(k as u32);
                    s.row_value_var
                        .push(value_var.expect("marginalization row has a value indicator"));
                    s.row_group.push(g);
                    s.row_entry_start.push(s.entry_tuple.len() as u32);
                    s.row_of_constraint[c.0 as usize] = r;
                    s.owned[c.0 as usize] = true;
                }
            }
            debug_assert!(
                s.tuple_entries[s.tuple_entry_start[tuples_before] as usize..]
                    .iter()
                    .all(|&e| e != NONE),
                "a position does not partition the tuples"
            );
            s.group_row_start.push(s.row_constraint.len() as u32);
            s.group_tuple_start.push(s.tuple_var.len() as u32);
            let rows = s.group_row_start[g as usize] as usize..s.row_constraint.len();
            let target = rows
                .max_by_key(|&r| s.row_value_var[r])
                .map_or(0, |r| s.row_position[r]);
            s.group_target.push(target);
        }
        s.dac_order = (0..s.num_groups() as u32).collect();
        s.dac_order.sort_by_key(|&g| {
            let rows =
                s.group_row_start[g as usize] as usize..s.group_row_start[g as usize + 1] as usize;
            rows.map(|r| s.row_value_var[r]).max()
        });

        let num_rows = s.row_constraint.len();
        s.value_row_start = vec![0; num_vars + 1];
        for &x in &s.row_value_var {
            s.value_row_start[x.0 as usize + 1] += 1;
        }
        for j in 0..num_vars {
            s.value_row_start[j + 1] += s.value_row_start[j];
        }
        s.value_rows = vec![0; num_rows];
        let mut fill = s.value_row_start[..num_vars].to_vec();
        for (r, &x) in s.row_value_var.iter().enumerate() {
            let slot = &mut fill[x.0 as usize];
            s.value_rows[*slot as usize] = r as u32;
            *slot += 1;
        }

        let num_groups = s.num_groups();
        let num_tuples = s.tuple_var.len();
        s.support = vec![NONE; num_rows];
        s.zero_rows = vec![Vec::new(); num_groups];
        s.in_zero = vec![false; num_rows];
        s.one_tuples = vec![Vec::new(); num_groups];
        s.in_one = vec![false; num_tuples];
        s.seed_rows = vec![Vec::new(); num_groups];
        s.in_seed = vec![false; num_rows];
        s.group_listed = vec![false; num_groups];
        s.pending = vec![Vec::new(); num_groups];
        s.pending_valid = StampSet::new(num_groups);
        s.row_pending = StampSet::new(num_rows);
        s.pass_start = StampSet::new(num_groups);
        s.dac_tuple_cost = vec![<ActiveScalar as Scalar>::zero(); num_tuples];
        s.dac_rest = vec![<ActiveScalar as Scalar>::zero(); num_tuples];
        s.dac_project = vec![None; num_rows];

        charge_span!(
            ticks,
            TABLE_BUILD_ALPHA * scanned,
            "table_build",
            items = scanned
        );
        s
    }

    pub fn num_groups(&self) -> usize {
        self.group_row_start.len().saturating_sub(1)
    }

    pub fn num_rows(&self) -> usize {
        self.row_constraint.len()
    }

    pub fn num_tuples(&self) -> usize {
        self.tuple_var.len()
    }

    pub fn is_empty(&self) -> bool {
        self.num_groups() == 0
    }

    /// Per-constraint membership mask (empty when no table is declared).
    fn owned_rows(&self) -> &[bool] {
        &self.owned
    }

    #[inline]
    pub fn is_owned(&self, c: ConstraintId) -> bool {
        self.owned.get(c.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    pub fn is_tuple(&self, j: VarId) -> bool {
        self.tuple_of_var
            .get(j.0 as usize)
            .is_some_and(|&t| t != NONE)
    }

    #[inline]
    fn row_entries(&self, r: u32) -> std::ops::Range<usize> {
        self.row_entry_start[r as usize] as usize..self.row_entry_start[r as usize + 1] as usize
    }

    #[inline]
    fn tuple_entry_range(&self, t: u32) -> std::ops::Range<usize> {
        self.tuple_entry_start[t as usize] as usize..self.tuple_entry_start[t as usize + 1] as usize
    }

    #[inline]
    fn blocked(&self, rc: &ReducedCosts, r: u32) -> bool {
        rc.blocked_constraint(self.row_constraint[r as usize])
    }

    // ── Events ───────────────────────────────────────────────────────────────

    #[inline]
    fn mark_pending(&mut self, r: u32, queue: &mut PropQueue) {
        if !self.row_pending.insert(r as usize) {
            return;
        }
        let g = self.row_group[r as usize];
        self.enqueue_group(g, queue);
        self.pending[g as usize].push(r);
    }

    /// Schedule group `g`, unless it is the one running, and make its pending
    /// list valid for this pass.
    #[inline]
    fn enqueue_group(&mut self, g: u32, queue: &mut PropQueue) {
        if self.pending_valid.insert(g as usize) {
            self.pending[g as usize].clear();
        }
        if g != self.running {
            queue.enqueue(PropId(self.first_prop + g), GROUP_LEVEL);
        }
    }

    #[inline]
    fn list_group(&mut self, g: u32) {
        if !self.group_listed[g as usize] {
            self.group_listed[g as usize] = true;
            self.listed_groups.push(g);
        }
    }

    /// Deliver the fixing of `j` to `value` to this family's `watches` on `j`
    /// or on its group.
    ///
    /// In root mode every fixing of a member variable schedules its rows. In the
    /// working propagation only a value indicator fixed to 0 is an event: it
    /// removes the tuples of its rows.
    #[inline]
    fn notify(&mut self, j: VarId, value: bool, watches: &[Watch], queue: &mut PropQueue) {
        for w in watches {
            if w.data == TUPLE_WATCH {
                // A tuple indicator: its rows are the entries of its tuple.
                if self.root_mode {
                    let t = self.tuple_of_var[j.0 as usize];
                    for i in self.tuple_entry_range(t) {
                        let r = self.entry_row[self.tuple_entries[i] as usize];
                        self.mark_pending(r, queue);
                    }
                }
            } else if self.root_mode || !value {
                self.mark_pending(w.data, queue);
            }
        }
    }

    /// Deliver a fixing this family made to its own watches.
    #[inline]
    fn notify_own(&mut self, j: VarId, value: bool, watches: &WatchIndex, queue: &mut PropQueue) {
        let own = self.first_prop..self.first_prop + self.num_groups() as u32;
        self.notify(
            j,
            value,
            WatchIndex::run(watches.on_var(j), own.clone()),
            queue,
        );
        self.notify(
            j,
            value,
            WatchIndex::run(watches.on_group_of(j), own),
            queue,
        );
    }

    /// A watch on each member row's value indicator, with the row as payload,
    /// in row order; one group per cost function over its tuple indicators.
    fn register(&self, reg: &mut Registry) {
        for (r, &x) in self.row_value_var.iter().enumerate() {
            let prop = PropId(self.first_prop + self.row_group[r]);
            reg.watch(
                x,
                Watch {
                    prop,
                    data: r as u32,
                },
            );
        }
        for g in 0..self.num_groups() {
            let tuples = self.group_tuple_start[g] as usize..self.group_tuple_start[g + 1] as usize;
            let group = reg.group(tuples.map(|t| self.tuple_var[t]));
            let prop = PropId(self.first_prop + g as u32);
            reg.watch_group(
                group,
                Watch {
                    prop,
                    data: TUPLE_WATCH,
                },
            );
        }
    }

    /// Forget the work scheduled in the previous pass, in O(1). Its queue
    /// entries were discarded with the queue.
    fn reset_events(&mut self) {
        self.running = NONE;
        self.pending_valid.clear();
        self.row_pending.clear();
        self.pass_start.clear();
    }

    /// Start a root closure pass. With `all`, every member row is scheduled
    /// (the closure is rebuilt from scratch); otherwise only rows touched by
    /// later [`notify_fix`](Self::notify_fix) calls are.
    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        self.reset_events();
        self.root_mode = true;
        if all {
            for r in 0..self.num_rows() as u32 {
                self.mark_pending(r, queue);
            }
        }
    }

    /// Start a working propagation pass on `trail`, which holds the root
    /// closure and the virtual seeds. Schedules the groups whose base lists a
    /// row without tuples, a tuple seeded to 1 or a value indicator seeded to 0.
    fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue) {
        crate::trace_scope!("table_begin_pass");
        self.reset_events();
        self.root_mode = false;
        let mut listed: u64 = 0;
        let mut i = 0;
        while i < self.listed_groups.len() {
            let g = self.listed_groups[i] as usize;
            listed += (self.zero_rows[g].len() + self.one_tuples[g].len() + self.seed_rows[g].len())
                as u64;
            let support = &self.support;
            let in_zero = &mut self.in_zero;
            self.zero_rows[g].retain(|&r| {
                let keep = support[r as usize] == NONE;
                in_zero[r as usize] = keep;
                keep
            });
            let tuple_var = &self.tuple_var;
            let in_one = &mut self.in_one;
            self.one_tuples[g].retain(|&t| {
                let keep = trail.value(tuple_var[t as usize]) == Some(true);
                in_one[t as usize] = keep;
                keep
            });
            let row_value_var = &self.row_value_var;
            let in_seed = &mut self.in_seed;
            self.seed_rows[g].retain(|&r| {
                let keep = trail.value(row_value_var[r as usize]) == Some(false);
                in_seed[r as usize] = keep;
                keep
            });
            if !self.zero_rows[g].is_empty()
                || !self.one_tuples[g].is_empty()
                || !self.seed_rows[g].is_empty()
            {
                self.pass_start.insert(g);
                self.enqueue_group(g as u32, queue);
                i += 1;
            } else {
                self.group_listed[g] = false;
                self.listed_groups.swap_remove(i);
            }
        }
        charge_span!(
            ticks,
            TABLE_PASS_ALPHA * listed,
            "table_begin_pass",
            items = listed
        );
    }

    /// Process the scheduled work of group instance `p`: bound consistency on
    /// its rows in root mode, table propagation otherwise. Returns the first
    /// conflict found.
    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        crate::trace_scope!("table_propagate");
        let g = p.0 - self.first_prop;
        debug_assert!(self.pending_valid.contains(g as usize));
        self.running = g;
        let conflict = if self.root_mode {
            self.root_group(g, io)
        } else {
            self.working_group(g, io)
        };
        self.running = NONE;
        if conflict.is_some() {
            return conflict;
        }
        for &r in &self.pending[g as usize] {
            self.row_pending.remove(r as usize);
        }
        self.pending[g as usize].clear();
        None
    }

    fn force(
        &mut self,
        io: &mut Io<'_>,
        j: VarId,
        value: bool,
        r: u32,
        kind: PropagationKind,
        antecedent_end: u32,
    ) {
        let c = self.row_constraint[r as usize];
        crate::debug_eprintln!("[TABLE] C{} ({:?}) → x{}={}", c.0, kind, j.0, value as u8);
        io.push(j, value, c, kind, antecedent_end);
        self.notify_own(j, value, io.watches, io.queue);
    }

    // ── Root closure ─────────────────────────────────────────────────────────

    fn root_group(&mut self, g: u32, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let mut cursor = 0;
        while cursor < self.pending[g as usize].len() {
            let r = self.pending[g as usize][cursor];
            cursor += 1;
            // Off the schedule before it runs, so a fixing made by a later row
            // of this group schedules it again.
            self.row_pending.remove(r as usize);
            if let Some(conflict) = self.root_row(r, io) {
                return Some(conflict);
            }
        }
        None
    }

    /// Bound consistency on member row `r`, `Σ y_t − x = 0`, to the row's
    /// fixpoint.
    fn root_row(&mut self, r: u32, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let c = self.row_constraint[r as usize];
        if io.rc.blocked_constraint(c) {
            return None;
        }
        let x = self.row_value_var[r as usize];
        let entries = self.row_entries(r);
        let mut ones = 0u32;
        let mut free = 0u32;
        let mut last_free = None;
        for e in entries.clone() {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            match io.trail.value(y) {
                Some(true) => ones += 1,
                Some(false) => {}
                None => {
                    free += 1;
                    last_free = Some(y);
                }
            }
        }
        let n = entries.len() as u64;
        charge_span!(io.ticks, TABLE_ROOT_ALPHA * n, "table_root_row", items = n);
        let end = io.trail_end();
        let overshoot = Some((c, ConflictKind::Overshoot));
        let zero_free = match io.trail.value(x) {
            Some(true) => {
                if ones > 1 {
                    return overshoot;
                }
                if ones == 0 {
                    if free == 0 {
                        return Some((c, ConflictKind::Undershoot));
                    }
                    if free == 1 {
                        let y = last_free.expect("one free tuple");
                        self.force(io, y, true, r, PropagationKind::Bound, end);
                    }
                    false
                } else {
                    true
                }
            }
            Some(false) => {
                if ones > 0 {
                    return overshoot;
                }
                true
            }
            None => {
                if ones > 1 {
                    return overshoot;
                }
                if ones == 1 {
                    self.force(io, x, true, r, PropagationKind::Bound, end);
                    true
                } else {
                    if free == 0 {
                        self.force(io, x, false, r, PropagationKind::Bound, end);
                    }
                    false
                }
            }
        };
        if zero_free && free > 0 {
            for e in entries {
                let y = self.tuple_var[self.entry_tuple[e] as usize];
                if !io.trail.is_fixed(y) {
                    self.force(io, y, false, r, PropagationKind::Bound, end);
                }
            }
        }
        None
    }

    // ── Base ─────────────────────────────────────────────────────────────────

    /// Whether tuple `t` is removed by the root closure or the seeds.
    #[inline]
    fn base_removed(&self, t: u32, root_trail: &Trail, seeds: &[i8]) -> bool {
        let y = self.tuple_var[t as usize];
        seeds[y.0 as usize] == SEED_ZERO || root_trail.value(y) == Some(false)
    }

    /// A support of row `r` over the root closure and the seeds, searched
    /// circularly from entry `from` (from the first entry when `from` is `NONE`).
    fn find_base_support(
        &self,
        r: u32,
        from: u32,
        root_trail: &Trail,
        seeds: &[i8],
        visited: &mut u64,
    ) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let offset = if from == NONE {
            n - 1
        } else {
            from as usize - start
        };
        for step in 1..=n {
            *visited += 1;
            let e = start + (offset + step) % n;
            if !self.base_removed(self.entry_tuple[e], root_trail, seeds) {
                return e as u32;
            }
        }
        NONE
    }

    fn list_zero_row(&mut self, r: u32, root_trail: &Trail) {
        let ri = r as usize;
        if !self.in_zero[ri] && root_trail.value(self.row_value_var[ri]) != Some(false) {
            self.in_zero[ri] = true;
            self.zero_rows[self.row_group[ri] as usize].push(r);
            self.list_group(self.row_group[ri]);
        }
    }

    /// Rebuild the base over the root closure and the virtual seeds `seeds`
    /// (indexed by variable, [`SEED_ONE`]/[`SEED_ZERO`]/0).
    fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        crate::trace_scope!("table_base_rebuild");
        for &g in &self.listed_groups {
            let g = g as usize;
            self.group_listed[g] = false;
            for &r in &self.zero_rows[g] {
                self.in_zero[r as usize] = false;
            }
            self.zero_rows[g].clear();
            for &t in &self.one_tuples[g] {
                self.in_one[t as usize] = false;
            }
            self.one_tuples[g].clear();
            for &r in &self.seed_rows[g] {
                self.in_seed[r as usize] = false;
            }
            self.seed_rows[g].clear();
        }
        self.listed_groups.clear();
        let mut visited: u64 = 0;
        for r in 0..self.num_rows() as u32 {
            let ri = r as usize;
            let current = self.support[ri];
            if current != NONE
                && !self.base_removed(self.entry_tuple[current as usize], root_trail, seeds)
            {
                visited += 1;
            } else {
                // The search tests `current` last.
                let found = self.find_base_support(r, current, root_trail, seeds, &mut visited);
                self.support[ri] = found;
                if found == NONE {
                    self.list_zero_row(r, root_trail);
                }
            }
            if seeds[self.row_value_var[ri].0 as usize] == SEED_ZERO {
                self.in_seed[ri] = true;
                self.seed_rows[self.row_group[ri] as usize].push(r);
                self.list_group(self.row_group[ri]);
            }
        }
        for t in 0..self.num_tuples() {
            if seeds[self.tuple_var[t].0 as usize] == SEED_ONE {
                self.in_one[t] = true;
                self.one_tuples[self.tuple_group[t] as usize].push(t as u32);
                self.list_group(self.tuple_group[t]);
            }
        }
        let items = visited + self.num_tuples() as u64;
        charge_span!(
            ticks,
            TABLE_BASE_ALPHA * items,
            "table_base_rebuild",
            items = items
        );
    }

    /// Patch the base for variables whose seed changed, given as
    /// `(variable, previous seed)`; `seeds` holds the new seeds.
    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        if self.is_empty() || changes.is_empty() {
            return;
        }
        crate::trace_scope!("table_base_patch");
        let mut touched: u64 = 0;
        for &(j, old) in changes {
            let idx = j.0 as usize;
            let new = seeds[idx];
            let t = self.tuple_of_var[idx];
            if t != NONE {
                if new == SEED_ZERO {
                    for i in self.tuple_entry_range(t) {
                        touched += 1;
                        let e = self.tuple_entries[i];
                        let r = self.entry_row[e as usize];
                        if self.support[r as usize] != e {
                            continue;
                        }
                        let found = self.find_base_support(r, e, root_trail, seeds, &mut touched);
                        self.support[r as usize] = found;
                        if found == NONE {
                            self.list_zero_row(r, root_trail);
                        }
                    }
                } else if old == SEED_ZERO {
                    for i in self.tuple_entry_range(t) {
                        touched += 1;
                        let e = self.tuple_entries[i];
                        let r = self.entry_row[e as usize] as usize;
                        if self.support[r] == NONE {
                            self.support[r] = e;
                        }
                    }
                }
                if new == SEED_ONE && !self.in_one[t as usize] {
                    self.in_one[t as usize] = true;
                    self.one_tuples[self.tuple_group[t as usize] as usize].push(t);
                    self.list_group(self.tuple_group[t as usize]);
                }
            } else if new == SEED_ZERO && idx + 1 < self.value_row_start.len() {
                let rows =
                    self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize;
                for i in rows {
                    touched += 1;
                    let r = self.value_rows[i];
                    if !self.in_seed[r as usize] {
                        self.in_seed[r as usize] = true;
                        self.seed_rows[self.row_group[r as usize] as usize].push(r);
                        self.list_group(self.row_group[r as usize]);
                    }
                }
            }
        }
        charge_span!(
            ticks,
            TABLE_PATCH_ALPHA * touched,
            "table_base_patch",
            items = touched
        );
    }

    // ── Working propagation ──────────────────────────────────────────────────

    /// A support of row `r` other than entry `from`: an entry whose tuple
    /// indicator is not fixed to 0, searched circularly from `from`.
    fn find_support(&self, r: u32, from: u32, trail: &Trail, tested: &mut u64) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let offset = from as usize - start;
        for step in 1..n {
            *tested += 1;
            let e = start + (offset + step) % n;
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            if trail.value(y) != Some(false) {
                return e as u32;
            }
        }
        NONE
    }

    fn working_group(&mut self, g: u32, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let gi = g as usize;
        if self.pass_start.contains(gi) {
            self.pass_start.remove(gi);
            let listed = (self.zero_rows[gi].len()
                + self.one_tuples[gi].len()
                + self.seed_rows[gi].len()) as u64;
            charge_span!(
                io.ticks,
                TABLE_PASS_ALPHA * listed,
                "table_pass_start",
                items = listed
            );
            let mut i = 0;
            while i < self.zero_rows[gi].len() {
                let r = self.zero_rows[gi][i];
                i += 1;
                if self.blocked(io.rc, r) {
                    continue;
                }
                let x = self.row_value_var[r as usize];
                match io.trail.value(x) {
                    None => {
                        let end = io.trail_end();
                        self.force(io, x, false, r, SUPPORT, end);
                    }
                    Some(true) => {
                        return Some((self.row_constraint[r as usize], NO_SUPPORT));
                    }
                    Some(false) => {}
                }
            }
            let mut i = 0;
            while i < self.one_tuples[gi].len() {
                let t = self.one_tuples[gi][i];
                i += 1;
                for k in self.tuple_entry_range(t) {
                    let r = self.entry_row[self.tuple_entries[k] as usize];
                    if self.blocked(io.rc, r) {
                        continue;
                    }
                    let x = self.row_value_var[r as usize];
                    match io.trail.value(x) {
                        None => {
                            let end = io.trail_end();
                            self.force(io, x, true, r, TUPLE, end);
                        }
                        Some(false) => {
                            return Some((
                                self.row_constraint[r as usize],
                                ConflictKind::Overshoot,
                            ));
                        }
                        Some(true) => {}
                    }
                }
            }
            let mut i = 0;
            while i < self.seed_rows[gi].len() {
                let r = self.seed_rows[gi][i];
                i += 1;
                if let Some(conflict) = self.remove_row_tuples(r, io) {
                    return Some(conflict);
                }
            }
        }

        let mut cursor = 0;
        while cursor < self.pending[gi].len() {
            let r = self.pending[gi][cursor];
            cursor += 1;
            if let Some(conflict) = self.remove_row_tuples(r, io) {
                return Some(conflict);
            }
        }
        None
    }

    /// Row `r`'s value indicator is fixed to 0: its free tuples are fixed to 0.
    /// Every row that used one of them as its support looks for another, and a
    /// row without one loses its value.
    fn remove_row_tuples(
        &mut self,
        r: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        if self.blocked(io.rc, r) {
            return None;
        }
        debug_assert_eq!(io.trail.value(self.row_value_var[r as usize]), Some(false));
        let c = self.row_constraint[r as usize];
        let start = io.trail.len();
        let end = io.trail_end();
        let entries = self.row_entries(r);
        let scanned = entries.len() as u64;
        let mut removed: u64 = 0;
        let mut conflict = None;
        for e in entries {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            match io.trail.value(y) {
                Some(false) => {}
                Some(true) => {
                    conflict = Some((c, ConflictKind::Overshoot));
                    break;
                }
                None => {
                    // A tuple indicator has no column in the working matrix:
                    // no slack to patch and no row to enqueue.
                    io.trail.push_propagated(y, false, c, REMOVE, end);
                    removed += 1;
                }
            }
        }
        charge_span!(
            io.ticks,
            TABLE_REMOVE_ALPHA * scanned,
            "table_remove_tuples",
            items = scanned
        );
        if conflict.is_some() || removed == 0 {
            return conflict;
        }

        // The tuples just removed are the trail entries pushed above.
        let mut visited: u64 = 0;
        let mut tested: u64 = 0;
        'entries: for p in start..start + removed as usize {
            let t = self.tuple_of_var[io.trail.var_at(p).0 as usize];
            for i in self.tuple_entry_range(t) {
                let e2 = self.tuple_entries[i];
                visited += 1;
                let r2 = self.entry_row[e2 as usize];
                if r2 == r || self.support[r2 as usize] != e2 || self.blocked(io.rc, r2) {
                    continue;
                }
                let x2 = self.row_value_var[r2 as usize];
                let v2 = io.trail.value(x2);
                if v2 == Some(false) {
                    continue;
                }
                let found = self.find_support(r2, e2, io.trail, &mut tested);
                if found != NONE {
                    self.support[r2 as usize] = found;
                    continue;
                }
                match v2 {
                    None => {
                        let end = io.trail_end();
                        self.force(io, x2, false, r2, SUPPORT, end);
                    }
                    _ => {
                        conflict = Some((self.row_constraint[r2 as usize], NO_SUPPORT));
                        break 'entries;
                    }
                }
            }
        }
        charge_span!(
            io.ticks,
            TABLE_KILL_ALPHA * visited,
            "table_check_supports",
            items = visited
        );
        charge_span!(
            io.ticks,
            TABLE_SUPPORT_ALPHA * tested,
            "table_support_search",
            items = tested
        );
        conflict
    }

    // ── Guided replay ────────────────────────────────────────────────────────

    /// Re-run a [`REMOVE`] propagation on row `c`.
    fn replay_remove(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if io.trail.value(self.row_value_var[r as usize]) != Some(false) {
            return None;
        }
        self.remove_row_tuples(r, io)
    }

    /// Re-run a [`SUPPORT`] propagation on row `c`.
    fn replay_support(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r) {
            return None;
        }
        let x = self.row_value_var[r as usize];
        let v = io.trail.value(x);
        if v == Some(false) {
            return None;
        }
        let mut tested: u64 = 0;
        let current = self.support[r as usize];
        let supported = current != NONE && {
            tested += 1;
            let y = self.tuple_var[self.entry_tuple[current as usize] as usize];
            if io.trail.value(y) != Some(false) {
                true
            } else {
                let found = self.find_support(r, current, io.trail, &mut tested);
                if found != NONE {
                    self.support[r as usize] = found;
                }
                found != NONE
            }
        };
        charge_span!(
            io.ticks,
            TABLE_SUPPORT_ALPHA * tested,
            "table_support_search",
            items = tested
        );
        if supported {
            return None;
        }
        match v {
            None => {
                let end = io.trail_end();
                self.force(io, x, false, r, SUPPORT, end);
                None
            }
            _ => Some((c, NO_SUPPORT)),
        }
    }

    /// Re-run a [`TUPLE`] propagation on row `c`.
    fn replay_tuple(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r) {
            return None;
        }
        let x = self.row_value_var[r as usize];
        let v = io.trail.value(x);
        if v == Some(true) {
            return None;
        }
        let entries = self.row_entries(r);
        let n = entries.len() as u64;
        charge_span!(
            io.ticks,
            TABLE_REPLAY_ALPHA * n,
            "table_replay_tuple",
            items = n
        );
        let has_one = entries
            .into_iter()
            .any(|e| io.trail.value(self.tuple_var[self.entry_tuple[e] as usize]) == Some(true));
        if !has_one {
            return None;
        }
        match v {
            None => {
                let end = io.trail_end();
                self.force(io, x, true, r, TUPLE, end);
                None
            }
            _ => Some((c, ConflictKind::Overshoot)),
        }
    }

    // ── Explanations ─────────────────────────────────────────────────────────

    /// Cancel the tuples of member row `c` that the direction still charges
    /// for. Each tuple indicator with a positive coefficient `d` that the table
    /// fixed to 0 gets `−d` times the reason row of that fixing, which moves the
    /// charge onto that row's value indicator. Tuple indicators fixed by a
    /// virtual seed or below the wall are kept.
    ///
    /// Tuples are cancelled one at a time against the direction as it stands, as
    /// row-by-row resolution does: a tuple that an earlier reason row already
    /// cancelled needs no row of its own. Taking one reason row per tuple
    /// regardless would subtract a shared row once for every value it explains,
    /// and the surplus weight on its other tuples cuts the step.
    fn explain_support(
        &self,
        c: ConstraintId,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        let zero = <ActiveScalar as Scalar>::zero();
        let entries = self.row_entries(r);
        let examined = entries.len() as u64;
        charge_span!(
            reason.ticks(),
            TABLE_EXPLAIN_ALPHA * examined,
            "table_explain",
            items = examined
        );
        for e in entries {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            let d = reason.coeff(y);
            if d <= zero {
                continue;
            }
            let trail = reason.trail();
            let position = trail.position(y);
            debug_assert!(
                trail.value(y) == Some(false) && position.is_some_and(|p| p < end as usize),
                "tuple {} of C{} is not removed before the cutoff",
                y.0,
                c.0
            );
            let position = position?;
            if position < reason.wall() || position >= end as usize {
                continue;
            }
            let row = match trail.reason(y) {
                Reason::Virtual => continue,
                Reason::Propagated {
                    constraint,
                    kind: REMOVE,
                    ..
                } => constraint,
                Reason::Propagated { .. } => {
                    debug_assert!(false, "tuple {} fixed above the wall by a row", y.0);
                    return None;
                }
            };
            reason.add_row(row, -d, true)?;
        }
        Some(())
    }
}

// ── DAC ──────────────────────────────────────────────────────────────────────

impl TableGroups {
    /// The cost a value indicator can give up: its `rc1`, or nothing when the
    /// root closure fixed it.
    fn dac_value_cost(steps: &DualSteps<'_>, x: VarId) -> ActiveScalar {
        if steps.crisp(x).is_some() {
            <ActiveScalar as Scalar>::zero()
        } else {
            steps.rc().rc1(x)
        }
    }

    /// The normalization row `Σ_a x_{v,a} = 1` of the variable at position `k`
    /// of group `g`: an equality with right-hand side 1 and unit coefficients
    /// over every value indicator of the position (and possibly values with no
    /// member row).
    fn normalization_row(&self, steps: &DualSteps<'_>, g: u32, k: u32) -> Option<ConstraintId> {
        let rows = self.group_row_start[g as usize] as usize
            ..self.group_row_start[g as usize + 1] as usize;
        let mut position_rows = rows.filter(|&r| self.row_position[r] == k);
        let first = position_rows.next()?;
        let values = 1 + position_rows.count();
        let matrix = steps.matrix();
        let in_position = |j: VarId| {
            let idx = j.0 as usize;
            idx + 1 < self.value_row_start.len()
                && self.value_rows
                    [self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize]
                    .iter()
                    .any(|&r| self.row_group[r as usize] == g && self.row_position[r as usize] == k)
        };
        steps
            .var_index()
            .constraints_of(self.row_value_var[first])
            .find(|&c| {
                matrix.is_equality(c)
                    && matrix.rhs(c) == 1
                    && !self.is_owned(c)
                    && matrix.row(c).all(|(_, a)| a == 1)
                    && matrix.row(c).filter(|&(j, _)| in_position(j)).count() == values
            })
    }

    /// Move the `rc0` of the value indicators at position `k` of group `g` onto
    /// the `rc1` of the other values: `−q` on the normalization row, with `q`
    /// the largest such `rc0`. This loses no bound (every value with `rc0 > 0`
    /// gives it up in full, and at most one value is 1), and it lets the table
    /// extend those costs.
    fn move_zero_costs(&self, steps: &mut DualSteps<'_>, g: u32, k: u32) {
        let rows = self.group_row_start[g as usize] as usize
            ..self.group_row_start[g as usize + 1] as usize;
        let zero = <ActiveScalar as Scalar>::zero();
        let mut q = zero;
        for r in rows.filter(|&r| self.row_position[r] == k) {
            let x = self.row_value_var[r];
            if steps.crisp(x).is_none() {
                q = q.max(steps.rc().rc0(x));
            }
        }
        if q <= zero {
            return;
        }
        let Some(c) = self.normalization_row(steps, g, k) else {
            return;
        };
        // Values without a member row are on the row too.
        for (j, _) in steps.matrix().row(c) {
            if steps.crisp(j).is_none() {
                q = q.max(steps.rc().rc0(j));
            }
        }
        steps.step(c, -q);
    }

    /// One pass of directional arc consistency (DAC) over group `g`. Its cost
    /// is moved onto the value indicators of the target position `τ`: for each
    /// value `a`, the least cost of a tuple with `t_τ = a`, counting its
    /// indicator's cost and the `rc1` of its other value indicators. Each other
    /// position in turn extends from its value indicators into the tuples just
    /// what they need to reach that least cost, given what the later positions
    /// can still supply; then the cost is projected onto `x_{τ,a}`. The unary
    /// projection into the bound is left to the rows' F∅IC.
    ///
    /// Returns `None` when a step is refused or the arithmetic does not fit;
    /// the steps already applied leave the bound where it was.
    fn dac_group(&mut self, steps: &mut DualSteps<'_>, g: u32) -> Option<()> {
        let zero = <ActiveScalar as Scalar>::zero();
        let gi = g as usize;
        let target = self.group_target[gi];
        let rows = self.group_row_start[gi] as usize..self.group_row_start[gi + 1] as usize;
        let tuples = self.group_tuple_start[gi] as usize..self.group_tuple_start[gi + 1] as usize;
        let Some(first_tuple) = tuples.clone().next() else {
            return Some(());
        };
        let arity = self.tuple_entry_range(first_tuple as u32).len() as u32;
        let entries = (tuples.len() as u64) * arity as u64;
        charge_span!(
            steps.ticks(),
            TABLE_DAC_ALPHA * entries,
            "table_dac",
            items = entries
        );

        for k in (0..arity).filter(|&k| k != target) {
            self.move_zero_costs(steps, g, k);
        }

        let live = |steps: &DualSteps<'_>, t: usize| steps.crisp(self.tuple_var[t]) != Some(false);
        for r in rows.clone() {
            self.dac_project[r] = None;
        }
        for t in tuples.clone() {
            if !live(steps, t) {
                continue;
            }
            let y = self.tuple_var[t];
            let cost = if steps.crisp(y).is_some() {
                zero
            } else {
                -steps.rc().rc_signed(y)
            };
            let mut rest = zero;
            let slots = self.tuple_entry_range(t as u32);
            for (k, slot) in slots.clone().enumerate() {
                if k as u32 == target {
                    continue;
                }
                let r = self.entry_row[self.tuple_entries[slot] as usize];
                let x = self.row_value_var[r as usize];
                rest = rest.checked_add_narrow(Self::dac_value_cost(steps, x))?;
            }
            self.dac_tuple_cost[t] = cost;
            self.dac_rest[t] = rest;
            let r =
                self.entry_row[self.tuple_entries[slots.start + target as usize] as usize] as usize;
            let total = cost.checked_add_narrow(rest)?;
            self.dac_project[r] = Some(self.dac_project[r].map_or(total, |p| p.min(total)));
        }
        let mut any = false;
        for r in rows.clone() {
            if self.row_position[r] == target {
                let p = self.dac_project[r].unwrap_or(zero).max(zero);
                self.dac_project[r] = Some(p);
                any |= p > zero;
            }
        }
        if !any {
            return Some(());
        }

        // Extend, one position at a time. Invariant, for every live tuple:
        // cost + (rc1 of this position's value) + rest ≥ project.
        for k in (0..arity).filter(|&k| k != target) {
            for t in tuples.clone() {
                if !live(steps, t) {
                    continue;
                }
                let slot = self.tuple_entry_start[t] as usize + k as usize;
                let x =
                    self.row_value_var[self.entry_row[self.tuple_entries[slot] as usize] as usize];
                self.dac_rest[t] =
                    self.dac_rest[t].checked_add_narrow(-Self::dac_value_cost(steps, x))?;
            }
            for r in rows.clone().filter(|&r| self.row_position[r] == k) {
                let mut need = zero;
                for e in self.row_entries(r as u32) {
                    let t = self.entry_tuple[e] as usize;
                    if !live(steps, t) {
                        continue;
                    }
                    let slot = self.tuple_entry_start[t] as usize + target as usize;
                    let project = self.dac_project
                        [self.entry_row[self.tuple_entries[slot] as usize] as usize]
                        .expect("target rows are priced");
                    let gap = project
                        .checked_add_narrow(-self.dac_tuple_cost[t])?
                        .checked_add_narrow(-self.dac_rest[t])?;
                    need = need.max(gap);
                }
                let extend = need.min(Self::dac_value_cost(steps, self.row_value_var[r]));
                if extend <= zero {
                    continue;
                }
                if !steps.step(self.row_constraint[r], -extend) {
                    return None;
                }
                for e in self.row_entries(r as u32) {
                    let t = self.entry_tuple[e] as usize;
                    self.dac_tuple_cost[t] = self.dac_tuple_cost[t].checked_add_narrow(extend)?;
                }
            }
        }

        for r in rows.filter(|&r| self.row_position[r] == target) {
            let project = self.dac_project[r].expect("target rows are priced");
            if project > zero && !steps.step(self.row_constraint[r], project) {
                return None;
            }
        }
        Some(())
    }
}

impl PropagatorKind for TableGroups {
    fn owned_rows(&self) -> &[bool] {
        TableGroups::owned_rows(self)
    }

    /// One instance per group.
    fn num_props(&self) -> usize {
        self.num_groups()
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn register(&self, reg: &mut Registry) {
        TableGroups::register(self, reg)
    }

    fn notify(&mut self, j: VarId, value: bool, watches: &[Watch], queue: &mut PropQueue) {
        TableGroups::notify(self, j, value, watches, queue)
    }

    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        TableGroups::begin_root(self, all, queue)
    }

    fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        TableGroups::rebuild_base(self, root_trail, seeds, ticks)
    }

    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        TableGroups::patch_base(self, changes, root_trail, seeds, ticks)
    }

    fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue) {
        TableGroups::begin_pass(self, trail, ticks, queue)
    }

    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        TableGroups::propagate(self, p, io)
    }

    fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        match rule {
            RULE_REMOVE => self.replay_remove(c, io),
            RULE_SUPPORT => self.replay_support(c, io),
            _ => self.replay_tuple(c, io),
        }
    }

    /// DAC, one pass over the groups in increasing order of their target
    /// variable, so each group moves its cost toward a later variable.
    fn dac(&mut self, steps: &mut DualSteps<'_>) {
        crate::trace_scope!("table_dac");
        for i in 0..self.dac_order.len() {
            if steps.ticks().budget_exceeded() {
                return;
            }
            let g = self.dac_order[i];
            let _ = self.dac_group(steps, g);
        }
    }

    /// The row, weighted to cancel the pivot, then the rows that removed its
    /// tuples ([`explain_support`](TableGroups::explain_support)).
    fn explain(
        &self,
        c: ConstraintId,
        rule: u8,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        debug_assert_eq!(rule, RULE_SUPPORT);
        if let Some((_, c_j)) = pivot {
            // The value indicator has coefficient −1 in its row, so the row's
            // weight is c_j.
            reason.add_row(c, c_j, false)?;
        }
        self.explain_support(c, end, reason)
    }
}
