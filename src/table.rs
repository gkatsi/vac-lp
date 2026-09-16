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
//! table instead of row by row.
//!
//! **Root closure.** On the root trail the group propagates bound consistency
//! on each member row, to the row's own fixpoint, with reason the row itself.
//! Tuple indicators are ordinary trail variables there.
//!
//! **Virtual phase.** Above the root, tuple indicators never go on the trail.
//! Their virtual state — fixed to 0 or 1 by the root closure or by the virtual
//! phase (`rc ≥ θ`), or free — is kept in a base that is rebuilt and patched in
//! lock-step with the virtual seed base of the VAC loop. A tuple is *removed*
//! when its virtual state is 0 or when a value indicator of one of its rows is
//! fixed to 0 on the working trail. The propagator maintains a residual support
//! (a tuple not removed) for each row and
//!
//! - fixes a value indicator to 0 when its row has no support left
//!   ([`PropagationKind::TableSupport`]; reason: the row plus, for each tuple,
//!   a row whose value fixed to 0 removed it — see
//!   [`TableGroups::removing_row`]);
//! - fixes a value indicator to 1 when a tuple of its row is fixed to 1 by the
//!   virtual phase ([`PropagationKind::TableTuple`]; reason: the row).
//!
//! Together with the normalization rows `Σ_a x_{v,a} = 1`, these rules deduce
//! everything bound consistency on the marginalization rows deduces.
//!
//! The member rows are removed from the working matrix that the row-by-row
//! propagators read, so they never enter the row queues. Conflict analysis and
//! EPT still read the original matrix: every reason is a combination of
//! original rows.

#[allow(unused_imports)]
use crate::charge_span;
use crate::constraint_slack::ConstraintSlack;
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::{ConstraintMatrix, VariableIndex};
use crate::ticks::{
    TickCounter,
    costs::{
        FIX_COLUMN_ALPHA, TABLE_BASE_ALPHA, TABLE_BUILD_ALPHA, TABLE_KILL_ALPHA, TABLE_PASS_ALPHA,
        TABLE_PATCH_ALPHA, TABLE_PATCH_SCAN_ALPHA, TABLE_REPLAY_ALPHA, TABLE_ROOT_ALPHA,
        TABLE_SUPPORT_ALPHA,
    },
};
use crate::trail::{PropQueue, PropagationKind, Trail};

const NONE: u32 = u32::MAX;

/// Virtual state of a tuple: free.
const FREE: u8 = 0;
/// Virtual state of a tuple: fixed to 0 by the root closure or the virtual phase.
const ZERO: u8 = 1;
/// Virtual state of a tuple: fixed to 1 by the virtual phase.
const ONE: u8 = 2;

/// The working state a table propagator reads and writes.
pub struct TableIo<'a> {
    pub trail: &'a mut Trail,
    /// Slack of the working matrix, kept in sync with `trail`.
    pub slack: &'a mut ConstraintSlack,
    /// Column index of the working matrix: the rows re-enqueued when a value
    /// indicator is fixed.
    pub var_index: &'a VariableIndex,
    pub queue: &'a mut PropQueue,
    pub rc: &'a ReducedCosts,
    pub ticks: &'a mut TickCounter,
}

/// The declared tables of a model, their virtual base and their propagation
/// events. Rows, entries and tuples are numbered globally across groups.
#[derive(Default)]
pub struct TableGroups {
    // ── Structure ────────────────────────────────────────────────────────────
    /// `group_row_start[g]..group_row_start[g+1]`: the member rows of group `g`.
    group_row_start: Vec<u32>,
    row_constraint: Vec<ConstraintId>,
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

    // ── Virtual base ─────────────────────────────────────────────────────────
    tuple_state: Vec<u8>,
    /// Number of tuples of each row whose virtual state is not 0.
    row_alive: Vec<u32>,
    /// Residual support of each row: an entry whose tuple's virtual state is not
    /// 0, or `NONE` when `row_alive` is 0.
    support: Vec<u32>,
    /// Rows with no tuple left in the virtual base, per group. Filtered lazily.
    zero_rows: Vec<Vec<u32>>,
    in_zero: Vec<bool>,
    /// Tuples fixed to 1 by the virtual phase, per group. Filtered lazily.
    one_tuples: Vec<Vec<u32>>,
    in_one: Vec<bool>,
    /// Groups whose `zero_rows` or `one_tuples` may be non-empty, so a pass
    /// visits these rather than every group.
    listed_groups: Vec<u32>,
    group_listed: Vec<bool>,

    // ── Events ───────────────────────────────────────────────────────────────
    /// Root closure (bound consistency on the member rows) rather than the
    /// working propagation.
    root_mode: bool,
    group_queue: Vec<u32>,
    queue_head: usize,
    group_queued: Vec<bool>,
    /// Rows to process, per group: in root mode rows with a newly fixed
    /// variable, otherwise rows whose value indicator is fixed to 0.
    pending: Vec<Vec<u32>>,
    row_pending: Vec<bool>,
    /// Whether the group still has to act on its virtual base in this pass.
    pass_start: Vec<bool>,
}

/// Virtual state of tuple indicator `y`. Must agree with the virtual seed
/// decision of the VAC loop (`vac::virtual_seed_value`), except that a tuple
/// the root closure fixes to 1 counts as free: its rows' value indicators are
/// fixed to 1 on the root trail already.
#[inline]
fn virtual_state(root_trail: &Trail, rc: &ReducedCosts, theta: ActiveScalar, y: VarId) -> u8 {
    match root_trail.value(y) {
        Some(false) => ZERO,
        Some(true) => FREE,
        None => {
            if rc.rounding_zero(y) {
                FREE
            } else if rc.rc0(y) >= theta {
                ONE
            } else if rc.rc1(y) >= theta {
                ZERO
            } else {
                FREE
            }
        }
    }
}

impl TableGroups {
    /// A model with no declared tables.
    pub fn empty() -> Self {
        Self {
            group_row_start: vec![0],
            row_entry_start: vec![0],
            tuple_entry_start: vec![0],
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
        }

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
        s.tuple_state = vec![FREE; num_tuples];
        s.row_alive = vec![0; num_rows];
        s.support = vec![NONE; num_rows];
        s.zero_rows = vec![Vec::new(); num_groups];
        s.in_zero = vec![false; num_rows];
        s.one_tuples = vec![Vec::new(); num_groups];
        s.in_one = vec![false; num_tuples];
        s.group_listed = vec![false; num_groups];
        s.group_queued = vec![false; num_groups];
        s.pending = vec![Vec::new(); num_groups];
        s.row_pending = vec![false; num_rows];
        s.pass_start = vec![false; num_groups];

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
    pub fn owned_rows(&self) -> &[bool] {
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
    fn mark_pending(&mut self, r: u32) {
        if self.row_pending[r as usize] {
            return;
        }
        self.row_pending[r as usize] = true;
        let g = self.row_group[r as usize];
        self.pending[g as usize].push(r);
        self.enqueue_group(g);
    }

    #[inline]
    fn enqueue_group(&mut self, g: u32) {
        if !self.group_queued[g as usize] {
            self.group_queued[g as usize] = true;
            self.group_queue.push(g);
        }
    }

    #[inline]
    fn list_group(&mut self, g: u32) {
        if !self.group_listed[g as usize] {
            self.group_listed[g as usize] = true;
            self.listed_groups.push(g);
        }
    }

    /// Record that `j` was fixed to `value` on the trail being propagated.
    ///
    /// In root mode every fixing of a member variable schedules its rows. In the
    /// working propagation only a value indicator fixed to 0 is an event: it
    /// removes the tuples of its rows.
    #[inline]
    pub fn notify_fix(&mut self, j: VarId, value: bool) {
        let idx = j.0 as usize;
        if self.root_mode {
            if let Some(&t) = self.tuple_of_var.get(idx)
                && t != NONE
            {
                for i in self.tuple_entry_range(t) {
                    let r = self.entry_row[self.tuple_entries[i] as usize];
                    self.mark_pending(r);
                }
                return;
            }
        } else if value {
            return;
        }
        if idx + 1 < self.value_row_start.len() {
            let start = self.value_row_start[idx] as usize;
            let end = self.value_row_start[idx + 1] as usize;
            for i in start..end {
                let r = self.value_rows[i];
                self.mark_pending(r);
            }
        }
    }

    /// Every group with scheduled work is in `group_queue`, including those
    /// already processed when a conflict stopped the pass.
    fn reset_events(&mut self) {
        for &g in &self.group_queue {
            let g = g as usize;
            for &r in &self.pending[g] {
                self.row_pending[r as usize] = false;
            }
            self.pending[g].clear();
            self.group_queued[g] = false;
            self.pass_start[g] = false;
        }
        self.group_queue.clear();
        self.queue_head = 0;
    }

    /// Start a root closure pass. With `all`, every member row is scheduled
    /// (the closure is rebuilt from scratch); otherwise only rows touched by
    /// later [`notify_fix`](Self::notify_fix) calls are.
    pub fn begin_root(&mut self, all: bool) {
        self.reset_events();
        self.root_mode = true;
        if all {
            for r in 0..self.num_rows() as u32 {
                self.mark_pending(r);
            }
        }
    }

    /// Start a working propagation pass on `trail`, whose first `root_len`
    /// entries are the root closure. Schedules the rows whose value indicator
    /// the virtual phase fixed to 0, and the groups whose virtual base has a row
    /// without tuples or a tuple fixed to 1.
    pub fn begin_pass(&mut self, trail: &Trail, root_len: usize, ticks: &mut TickCounter) {
        crate::trace_scope!("table_begin_pass");
        self.reset_events();
        self.root_mode = false;
        // Above the root the trail holds only the virtual seeds.
        let seeds = trail.len().saturating_sub(root_len) as u64;
        for (x, value) in trail.entries_from(root_len) {
            if !value {
                self.notify_fix(x, false);
            }
        }
        let mut listed: u64 = 0;
        let mut i = 0;
        while i < self.listed_groups.len() {
            let g = self.listed_groups[i] as usize;
            let row_alive = &self.row_alive;
            let in_zero = &mut self.in_zero;
            listed += self.zero_rows[g].len() as u64;
            self.zero_rows[g].retain(|&r| {
                let keep = row_alive[r as usize] == 0;
                in_zero[r as usize] = keep;
                keep
            });
            let tuple_state = &self.tuple_state;
            let in_one = &mut self.in_one;
            listed += self.one_tuples[g].len() as u64;
            self.one_tuples[g].retain(|&t| {
                let keep = tuple_state[t as usize] == ONE;
                in_one[t as usize] = keep;
                keep
            });
            if !self.zero_rows[g].is_empty() || !self.one_tuples[g].is_empty() {
                self.pass_start[g] = true;
                self.enqueue_group(g as u32);
                i += 1;
            } else {
                self.group_listed[g] = false;
                self.listed_groups.swap_remove(i);
            }
        }
        let items = seeds + listed;
        charge_span!(
            ticks,
            TABLE_PASS_ALPHA * items,
            "table_begin_pass",
            items = items
        );
    }

    /// Whether no group has work scheduled.
    #[inline]
    pub fn is_idle(&self) -> bool {
        self.queue_head >= self.group_queue.len()
    }

    /// Process the scheduled work of the next group: bound consistency on its
    /// rows in root mode, table propagation otherwise. Returns the first
    /// conflict found.
    pub fn propagate(&mut self, io: &mut TableIo<'_>) -> Option<(ConstraintId, ConflictKind)> {
        crate::trace_scope!("table_propagate");
        if self.queue_head >= self.group_queue.len() {
            return None;
        }
        let g = self.group_queue[self.queue_head];
        self.queue_head += 1;
        let conflict = if self.root_mode {
            self.root_group(g, io)
        } else {
            self.working_group(g, io)
        };
        if conflict.is_some() {
            return conflict;
        }
        for &r in &self.pending[g as usize] {
            self.row_pending[r as usize] = false;
        }
        self.pending[g as usize].clear();
        self.group_queued[g as usize] = false;
        if self.queue_head >= self.group_queue.len() {
            self.group_queue.clear();
            self.queue_head = 0;
        }
        None
    }

    fn force(
        &mut self,
        io: &mut TableIo<'_>,
        j: VarId,
        value: bool,
        r: u32,
        kind: PropagationKind,
        antecedent_end: u32,
    ) {
        let c = self.row_constraint[r as usize];
        crate::debug_eprintln!("[TABLE] C{} ({:?}) → x{}={}", c.0, kind, j.0, value as u8);
        io.trail.push_propagated(j, value, c, kind, antecedent_end);
        // The same two column walks as a row propagator's fixing: slack patch,
        // then re-enqueue.
        let degree = io.var_index.degree(j);
        charge_span!(
            io.ticks,
            2 * FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = 2 * degree
        );
        io.slack.on_fix(io.var_index, j, value);
        for other in io.var_index.constraints_of(j) {
            io.queue.enqueue(other);
        }
        self.notify_fix(j, value);
    }

    #[inline]
    fn trail_end(trail: &Trail) -> u32 {
        trail
            .len()
            .try_into()
            .expect("trail length must fit in the reason representation")
    }

    // ── Root closure ─────────────────────────────────────────────────────────

    fn root_group(&mut self, g: u32, io: &mut TableIo<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let mut cursor = 0;
        while cursor < self.pending[g as usize].len() {
            let r = self.pending[g as usize][cursor];
            cursor += 1;
            // Off the schedule before it runs, so a fixing made by a later row
            // of this group schedules it again.
            self.row_pending[r as usize] = false;
            if let Some(conflict) = self.root_row(r, io) {
                return Some(conflict);
            }
        }
        None
    }

    /// Bound consistency on member row `r`, `Σ y_t − x = 0`, to the row's
    /// fixpoint.
    fn root_row(&mut self, r: u32, io: &mut TableIo<'_>) -> Option<(ConstraintId, ConflictKind)> {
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
        let end = Self::trail_end(io.trail);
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

    // ── Virtual base ─────────────────────────────────────────────────────────

    /// Rebuild the virtual base for threshold `theta` over the root trail.
    pub fn rebuild_base(
        &mut self,
        root_trail: &Trail,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("table_base_rebuild");
        for t in 0..self.num_tuples() {
            self.tuple_state[t] = virtual_state(root_trail, rc, theta, self.tuple_var[t]);
        }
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
        }
        self.listed_groups.clear();
        for r in 0..self.num_rows() as u32 {
            let mut alive = 0u32;
            let mut first = NONE;
            for e in self.row_entries(r) {
                if self.tuple_state[self.entry_tuple[e] as usize] != ZERO {
                    alive += 1;
                    if first == NONE {
                        first = e as u32;
                    }
                }
            }
            let ri = r as usize;
            self.row_alive[ri] = alive;
            let current = self.support[ri];
            if current == NONE
                || self.tuple_state[self.entry_tuple[current as usize] as usize] == ZERO
            {
                self.support[ri] = first;
            }
            if alive == 0 && root_trail.value(self.row_value_var[ri]) != Some(false) {
                self.in_zero[ri] = true;
                self.zero_rows[self.row_group[ri] as usize].push(r);
                self.list_group(self.row_group[ri]);
            }
        }
        for t in 0..self.num_tuples() {
            if self.tuple_state[t] == ONE {
                self.in_one[t] = true;
                self.one_tuples[self.tuple_group[t] as usize].push(t as u32);
                self.list_group(self.tuple_group[t]);
            }
        }
        let entries = self.entry_tuple.len() as u64;
        charge_span!(
            ticks,
            TABLE_BASE_ALPHA * entries,
            "table_base_rebuild",
            items = entries
        );
    }

    /// Patch the virtual base for the variables a projection changed.
    pub fn patch_base(
        &mut self,
        dirty: &[VarId],
        root_trail: &Trail,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
    ) {
        if self.is_empty() {
            return;
        }
        crate::trace_scope!("table_base_patch");
        charge_span!(
            ticks,
            TABLE_PATCH_SCAN_ALPHA * dirty.len() as u64,
            "table_base_patch_scan",
            items = dirty.len() as u64
        );
        let mut touched: u64 = 0;
        for &j in dirty {
            let Some(&t) = self.tuple_of_var.get(j.0 as usize) else {
                continue;
            };
            if t == NONE {
                continue;
            }
            let new = virtual_state(root_trail, rc, theta, j);
            let old = self.tuple_state[t as usize];
            if new == old {
                continue;
            }
            self.tuple_state[t as usize] = new;
            for i in self.tuple_entry_range(t) {
                touched += 1;
                let e = self.tuple_entries[i];
                let r = self.entry_row[e as usize] as usize;
                if old == ZERO {
                    self.row_alive[r] += 1;
                    if self.support[r] == NONE {
                        self.support[r] = e;
                    }
                } else if new == ZERO {
                    self.row_alive[r] -= 1;
                    if self.row_alive[r] == 0 {
                        self.support[r] = NONE;
                        if !self.in_zero[r]
                            && root_trail.value(self.row_value_var[r]) != Some(false)
                        {
                            self.in_zero[r] = true;
                            self.zero_rows[self.row_group[r] as usize].push(r as u32);
                            self.list_group(self.row_group[r]);
                        }
                    } else if self.support[r] == e {
                        let range = self.row_entries(r as u32);
                        let (start, n) = (range.start, range.len());
                        let offset = e as usize - start;
                        let mut found = NONE;
                        for step in 1..n {
                            touched += 1;
                            let e2 = start + (offset + step) % n;
                            if self.tuple_state[self.entry_tuple[e2] as usize] != ZERO {
                                found = e2 as u32;
                                break;
                            }
                        }
                        debug_assert_ne!(found, NONE, "row_alive > 0 but no tuple left");
                        self.support[r] = found;
                    }
                }
            }
            if new == ONE && !self.in_one[t as usize] {
                self.in_one[t as usize] = true;
                self.one_tuples[self.tuple_group[t as usize] as usize].push(t);
                self.list_group(self.tuple_group[t as usize]);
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

    /// Whether tuple `t`, not fixed to 0 in the virtual base, is not removed by
    /// a value indicator fixed to 0 in one of its unblocked rows.
    #[inline]
    fn tuple_alive(&self, t: u32, trail: &Trail, rc: &ReducedCosts, tested: &mut u64) -> bool {
        for i in self.tuple_entry_range(t) {
            *tested += 1;
            let r = self.entry_row[self.tuple_entries[i] as usize];
            if trail.value(self.row_value_var[r as usize]) == Some(false) && !self.blocked(rc, r) {
                return false;
            }
        }
        true
    }

    /// A support of row `r` other than entry `from`, searched circularly from
    /// `from`.
    fn find_support(
        &self,
        r: u32,
        from: u32,
        trail: &Trail,
        rc: &ReducedCosts,
        tested: &mut u64,
    ) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let offset = from as usize - start;
        for step in 1..n {
            let e = start + (offset + step) % n;
            let t = self.entry_tuple[e];
            if self.tuple_state[t as usize] != ZERO && self.tuple_alive(t, trail, rc, tested) {
                return e as u32;
            }
        }
        NONE
    }

    fn working_group(
        &mut self,
        g: u32,
        io: &mut TableIo<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let gi = g as usize;
        if self.pass_start[gi] {
            self.pass_start[gi] = false;
            let mut i = 0;
            while i < self.zero_rows[gi].len() {
                let r = self.zero_rows[gi][i];
                i += 1;
                if self.row_alive[r as usize] != 0 || self.blocked(io.rc, r) {
                    continue;
                }
                let x = self.row_value_var[r as usize];
                match io.trail.value(x) {
                    None => {
                        let end = Self::trail_end(io.trail);
                        self.force(io, x, false, r, PropagationKind::TableSupport, end);
                    }
                    Some(true) => {
                        return Some((self.row_constraint[r as usize], ConflictKind::TableSupport));
                    }
                    Some(false) => {}
                }
            }
            let mut i = 0;
            while i < self.one_tuples[gi].len() {
                let t = self.one_tuples[gi][i];
                i += 1;
                if self.tuple_state[t as usize] != ONE {
                    continue;
                }
                for k in self.tuple_entry_range(t) {
                    let r = self.entry_row[self.tuple_entries[k] as usize];
                    if self.blocked(io.rc, r) {
                        continue;
                    }
                    let x = self.row_value_var[r as usize];
                    match io.trail.value(x) {
                        None => {
                            let end = Self::trail_end(io.trail);
                            self.force(io, x, true, r, PropagationKind::TableTuple, end);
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
            let listed = (self.zero_rows[gi].len() + self.one_tuples[gi].len()) as u64;
            charge_span!(
                io.ticks,
                TABLE_PASS_ALPHA * listed,
                "table_pass_start",
                items = listed
            );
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

    /// Row `r`'s value indicator is fixed to 0: its tuples are removed. Every
    /// row that used one of them as its support looks for another, and a row
    /// without one loses its value.
    fn remove_row_tuples(
        &mut self,
        r: u32,
        io: &mut TableIo<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        if self.blocked(io.rc, r) {
            return None;
        }
        debug_assert_eq!(io.trail.value(self.row_value_var[r as usize]), Some(false));
        let mut visited: u64 = 0;
        let mut tested: u64 = 0;
        let mut conflict = None;
        'entries: for e in self.row_entries(r) {
            visited += 1;
            let t = self.entry_tuple[e];
            match self.tuple_state[t as usize] {
                ZERO => continue,
                ONE => {
                    conflict = Some((self.row_constraint[r as usize], ConflictKind::Overshoot));
                    break;
                }
                _ => {}
            }
            for i in self.tuple_entry_range(t) {
                let e2 = self.tuple_entries[i];
                if e2 as usize == e {
                    continue;
                }
                visited += 1;
                let r2 = self.entry_row[e2 as usize];
                if self.support[r2 as usize] != e2 || self.blocked(io.rc, r2) {
                    continue;
                }
                let x2 = self.row_value_var[r2 as usize];
                let v2 = io.trail.value(x2);
                if v2 == Some(false) {
                    continue;
                }
                let found = self.find_support(r2, e2, io.trail, io.rc, &mut tested);
                if found != NONE {
                    self.support[r2 as usize] = found;
                    continue;
                }
                match v2 {
                    None => {
                        let end = Self::trail_end(io.trail);
                        self.force(io, x2, false, r2, PropagationKind::TableSupport, end);
                    }
                    _ => {
                        conflict =
                            Some((self.row_constraint[r2 as usize], ConflictKind::TableSupport));
                        break 'entries;
                    }
                }
            }
        }
        charge_span!(
            io.ticks,
            TABLE_KILL_ALPHA * visited,
            "table_remove_tuples",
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

    /// Re-run a [`PropagationKind::TableSupport`] propagation on row `c`.
    pub fn replay_support(
        &mut self,
        c: ConstraintId,
        io: &mut TableIo<'_>,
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
            let t = self.entry_tuple[current as usize];
            if self.tuple_state[t as usize] != ZERO
                && self.tuple_alive(t, io.trail, io.rc, &mut tested)
            {
                true
            } else {
                let found = self.find_support(r, current, io.trail, io.rc, &mut tested);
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
                let end = Self::trail_end(io.trail);
                self.force(io, x, false, r, PropagationKind::TableSupport, end);
                None
            }
            _ => Some((c, ConflictKind::TableSupport)),
        }
    }

    /// Re-run a [`PropagationKind::TableTuple`] propagation on row `c`.
    pub fn replay_tuple(
        &mut self,
        c: ConstraintId,
        io: &mut TableIo<'_>,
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
            .any(|e| self.tuple_state[self.entry_tuple[e] as usize] == ONE);
        if !has_one {
            return None;
        }
        match v {
            None => {
                let end = Self::trail_end(io.trail);
                self.force(io, x, true, r, PropagationKind::TableTuple, end);
                None
            }
            _ => Some((c, ConflictKind::Overshoot)),
        }
    }

    // ── Explanations ─────────────────────────────────────────────────────────

    /// The tuple entries of member row `c`, empty when `c` is not a member row.
    pub fn member_entries(&self, c: ConstraintId) -> std::ops::Range<usize> {
        match self.row_of_constraint.get(c.0 as usize) {
            Some(&r) if r != NONE => self.row_entries(r),
            _ => 0..0,
        }
    }

    /// The tuple indicator of entry `e`, and whether the virtual base fixes it
    /// to 0 (a virtual literal, which an explanation keeps rather than cancels).
    pub fn entry_tuple(&self, e: usize) -> (VarId, bool) {
        let t = self.entry_tuple[e] as usize;
        (self.tuple_var[t], self.tuple_state[t] == ZERO)
    }

    /// A row that removes the tuple of entry `e` on the first `end` entries of
    /// `trail`: another row of the tuple, not blocked, whose value indicator is
    /// fixed to 0 there — the earliest such. `None` if there is none.
    pub fn removing_row(
        &self,
        e: usize,
        end: u32,
        trail: &Trail,
        rc: &ReducedCosts,
        examined: &mut u64,
    ) -> Option<ConstraintId> {
        let t = self.entry_tuple[e];
        let mut best: Option<(usize, u32)> = None;
        for i in self.tuple_entry_range(t) {
            let e2 = self.tuple_entries[i];
            if e2 as usize == e {
                continue;
            }
            *examined += 1;
            let r2 = self.entry_row[e2 as usize];
            let x2 = self.row_value_var[r2 as usize];
            if trail.value(x2) != Some(false) {
                continue;
            }
            let position = trail.position(x2).expect("fixed variable is on the trail");
            if position < end as usize
                && best.is_none_or(|(p, _)| position < p)
                && !self.blocked(rc, r2)
            {
                best = Some((position, r2));
            }
        }
        best.map(|(_, r2)| self.row_constraint[r2 as usize])
    }
}
