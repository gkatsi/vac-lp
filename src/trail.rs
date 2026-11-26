//! Trail (assignment stack).

use crate::model::{ConstraintId, VarId};

const NOT_ON_TRAIL: u32 = u32::MAX;

/// Why a variable was fixed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// Fixed in the virtual phase (rc ≥ θ).
    Virtual,
    /// Forced by propagation on this constraint.
    Propagated {
        constraint: ConstraintId,
        kind: PropagationKind,
        /// Trail length at the entry state used to compute the propagation.
        antecedent_end: u32,
    },
}

/// Propagator that produced a trail assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PropagationKind {
    Bound,
    Knapsack,
    /// A propagator family ([`crate::propagator`]) fixed the variable. `rule`
    /// and `data` are the family's own: a tag for the rule it applied, handed
    /// back on replay, and an annotation it may record, handed back with the
    /// tag on explanation. The family says whether the row named on the trail
    /// is the whole reason, or only part of a combination of rows it supplies
    /// ([`crate::propagator::PropagatorKind::explained`]). `family` is the
    /// family's index, which the engine fills in.
    Family {
        family: u8,
        rule: u8,
        data: u32,
    },
}

/// A bound on the slack `s = a·x − b` of an inequality row, as it was pushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlackBound {
    pub row: ConstraintId,
    /// `s >= value` when set, `s <= value` otherwise.
    pub lower: bool,
    pub value: i64,
}

/// One trail entry: a literal, or a bound on a row's slack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Lit(VarId, bool),
    Bound(SlackBound),
}

/// A slack bound on the trail, with what it replaced and why it holds.
#[derive(Clone, Debug)]
struct BoundEntry {
    bound: SlackBound,
    previous: i64,
    reason: Reason,
    /// Its trail position.
    pos: u32,
}

/// Entries at or above this encode the index of a slack bound plus one; below
/// it, `±(var+1)` encodes a literal. Variable ids stay below it.
const BOUND_TAG: i32 = 1 << 30;

/// The upper bound of a slack nothing has bounded.
pub const NO_SLACK_BOUND: i64 = i64::MAX;

/// Chronological assignment stack.
///
/// Each variable appears at most once. Position lookup is O(1) via the
/// `position` array (indexed by VarId). Bounds on the slacks of inequality
/// rows share the chronology: a slack may be bounded several times, each
/// bound tighter than the one before, and truncation restores the previous.
#[derive(Clone)]
pub struct Trail {
    /// Entries in push order.  Encoding: (1+var)*(2*value-1)
    ///   (var, true)  →  (var+1) as i32
    ///   (var, false) → -(var+1) as i32
    /// and `BOUND_TAG + k` for the slack bound `bounds[k]`.
    literals: Vec<i32>,
    /// Slack bounds in push order.
    bounds: Vec<BoundEntry>,
    /// Current lower and upper bound pushed for each row's slack, `0` and
    /// [`NO_SLACK_BOUND`] past the end.
    slack_lb: Vec<i64>,
    slack_ub: Vec<i64>,
    /// `position[j]` = index in `literals` where VarId(j) was pushed,
    /// or NOT_ON_TRAIL if not yet fixed.
    position: Vec<u32>,
    /// `assigned[j]` = the value of VarId(j) as `UNASSIGNED`, `FALSE` or `TRUE`.
    /// It repeats what `position` and `literals` say, so that reading a value
    /// is one byte from a dense array rather than two dependent loads; table
    /// support checks read one per tuple.
    assigned: Vec<u8>,
    /// `reason[j]` = why VarId(j) was fixed (valid only if on trail).
    reason: Vec<Reason>,
}

const UNASSIGNED: u8 = 0;
const FALSE: u8 = 1;
const TRUE: u8 = 2;

#[inline]
fn assigned_byte(value: bool) -> u8 {
    if value { TRUE } else { FALSE }
}

#[cfg(feature = "mem-profile")]
impl Trail {
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.literals)
            + vec_bytes(&self.bounds)
            + vec_bytes(&self.slack_lb)
            + vec_bytes(&self.slack_ub)
            + vec_bytes(&self.position)
            + vec_bytes(&self.assigned)
            + vec_bytes(&self.reason)
    }
}

impl Trail {
    pub fn new(num_vars: usize) -> Self {
        assert!(
            num_vars < BOUND_TAG as usize,
            "too many variables for the trail"
        );
        Self {
            literals: Vec::new(),
            bounds: Vec::new(),
            slack_lb: Vec::new(),
            slack_ub: Vec::new(),
            position: vec![NOT_ON_TRAIL; num_vars],
            assigned: vec![UNASSIGNED; num_vars],
            reason: vec![Reason::Virtual; num_vars],
        }
    }

    /// Make room for variables up to `num_vars` (columns added during a
    /// run), all off the trail.
    pub fn grow_vars(&mut self, num_vars: usize) {
        assert!(
            num_vars < BOUND_TAG as usize,
            "too many variables for the trail"
        );
        if num_vars > self.position.len() {
            self.position.resize(num_vars, NOT_ON_TRAIL);
            self.assigned.resize(num_vars, UNASSIGNED);
            self.reason.resize(num_vars, Reason::Virtual);
        }
    }

    // ── Encoding helpers ──────────────────────────────────────────────────

    /// Encode `(var, value)` as a literal integer.
    #[inline]
    pub fn encode(var: VarId, value: bool) -> i32 {
        let base = (var.0 + 1) as i32;
        if value { base } else { -base }
    }

    /// Decode a literal back to `(VarId, value)`.
    #[inline]
    pub fn decode(lit: i32) -> (VarId, bool) {
        debug_assert!(lit < BOUND_TAG, "a slack bound is not a literal");
        if lit > 0 {
            (VarId((lit - 1) as u32), true)
        } else {
            (VarId((-lit - 1) as u32), false)
        }
    }

    // ── Mutation ──────────────────────────────────────────────────────────

    /// Push a virtual-phase assignment.
    pub fn push_virtual(&mut self, var: VarId, value: bool) {
        self.push_fixing(var, value, Reason::Virtual);
    }

    /// Push an assignment with its reason.
    #[inline]
    pub fn push_fixing(&mut self, var: VarId, value: bool, reason: Reason) {
        let pos = self.literals.len() as u32;
        self.position[var.0 as usize] = pos;
        self.assigned[var.0 as usize] = assigned_byte(value);
        self.reason[var.0 as usize] = reason;
        self.literals.push(Self::encode(var, value));
    }

    /// Put the virtual entries in `start..end` in variable order, the order
    /// in which a full rebuild of the segment pushes them.
    pub fn sort_virtual(&mut self, start: usize, end: usize) {
        self.literals[start..end].sort_unstable_by_key(|&lit| lit.unsigned_abs());
        for pos in start..end {
            let (j, _) = Self::decode(self.literals[pos]);
            self.position[j.0 as usize] = pos as u32;
        }
    }

    /// Push a propagated assignment.
    pub fn push_propagated(
        &mut self,
        var: VarId,
        value: bool,
        constraint: ConstraintId,
        kind: PropagationKind,
        antecedent_end: u32,
    ) {
        self.push_fixing(
            var,
            value,
            Reason::Propagated {
                constraint,
                kind,
                antecedent_end,
            },
        );
    }

    /// Push a bound on row `row`'s slack, tighter than its current one.
    pub fn push_slack_bound(&mut self, bound: SlackBound, reason: Reason) {
        let i = bound.row.0 as usize;
        if i >= self.slack_lb.len() {
            self.slack_lb.resize(i + 1, 0);
            self.slack_ub.resize(i + 1, NO_SLACK_BOUND);
        }
        let slot = if bound.lower {
            &mut self.slack_lb[i]
        } else {
            &mut self.slack_ub[i]
        };
        debug_assert!(if bound.lower {
            bound.value > *slot
        } else {
            bound.value < *slot
        });
        let previous = std::mem::replace(slot, bound.value);
        let k = self.bounds.len();
        assert!(k < (i32::MAX - BOUND_TAG) as usize, "too many slack bounds");
        let pos = self.literals.len() as u32;
        self.literals.push(BOUND_TAG + k as i32);
        self.bounds.push(BoundEntry {
            bound,
            previous,
            reason,
            pos,
        });
    }

    /// Restore what slack bound `k`, the last one, replaced, and remove it.
    fn undo_bound(&mut self, k: usize) {
        debug_assert_eq!(k + 1, self.bounds.len());
        let entry = self.bounds.pop().expect("the bound is on the trail");
        let i = entry.bound.row.0 as usize;
        if entry.bound.lower {
            self.slack_lb[i] = entry.previous;
        } else {
            self.slack_ub[i] = entry.previous;
        }
    }

    /// The entry an encoded trail value stands for.
    #[inline]
    fn entry(&self, code: i32) -> Entry {
        if code >= BOUND_TAG {
            Entry::Bound(self.bounds[(code - BOUND_TAG) as usize].bound)
        } else {
            let (j, value) = Self::decode(code);
            Entry::Lit(j, value)
        }
    }

    /// Clear the trail (unfix all variables). O(len), not O(num_vars):
    /// `position[j]` is `NOT_ON_TRAIL` for every variable off the trail, so only
    /// the entries actually present need resetting. A dense fill here cost the
    /// root closure a pass over the whole variable array on every rebuild —
    /// 0.4 ms of a 0.48 ms region on a million-variable instance, and uncharged.
    pub fn clear(&mut self) {
        self.truncate(0);
    }

    /// Replace the current trail with `other` in O(len(self) + len(other)).
    ///
    /// This avoids cloning the dense `position` / `reason` buffers for every
    /// restart: only variables that are on either trail are touched.
    pub fn reset_from(&mut self, other: &Trail) {
        self.truncate(0);
        self.literals.extend_from_slice(&other.literals);
        self.bounds.extend_from_slice(&other.bounds);
        for entry in &other.bounds {
            let i = entry.bound.row.0 as usize;
            if i >= self.slack_lb.len() {
                self.slack_lb.resize(i + 1, 0);
                self.slack_ub.resize(i + 1, NO_SLACK_BOUND);
            }
            if entry.bound.lower {
                self.slack_lb[i] = entry.bound.value;
            } else {
                self.slack_ub[i] = entry.bound.value;
            }
        }
        for (idx, &lit) in other.literals.iter().enumerate() {
            if lit >= BOUND_TAG {
                continue;
            }
            let (j, value) = Self::decode(lit);
            self.position[j.0 as usize] = idx as u32;
            self.assigned[j.0 as usize] = assigned_byte(value);
            self.reason[j.0 as usize] = other.reason[j.0 as usize].clone();
        }
    }

    /// Truncate the trail to `len` entries, unfixing variables pushed after
    /// position `len`. O(entries removed).
    pub fn truncate(&mut self, len: usize) {
        for idx in (len..self.literals.len()).rev() {
            let lit = self.literals[idx];
            if lit >= BOUND_TAG {
                self.undo_bound((lit - BOUND_TAG) as usize);
                continue;
            }
            let (j, _) = Self::decode(lit);
            self.position[j.0 as usize] = NOT_ON_TRAIL;
            self.assigned[j.0 as usize] = UNASSIGNED;
        }
        self.literals.truncate(len);
    }

    /// Pop the most recently pushed entry, unfixing its variable or restoring
    /// the slack bound it replaced.
    pub(crate) fn pop(&mut self) -> Option<Entry> {
        let code = self.literals.pop()?;
        if code >= BOUND_TAG {
            let k = (code - BOUND_TAG) as usize;
            let bound = self.bounds[k].bound;
            self.undo_bound(k);
            return Some(Entry::Bound(bound));
        }
        let (j, value) = Self::decode(code);
        self.position[j.0 as usize] = NOT_ON_TRAIL;
        self.assigned[j.0 as usize] = UNASSIGNED;
        Some(Entry::Lit(j, value))
    }

    /// The entries from position `from` on.
    pub(crate) fn suffix(&self, from: usize) -> &[i32] {
        &self.literals[from..]
    }

    /// Take the entries from `from` on off the trail, leaving them assigned
    /// for [`Self::unassign_detached`] or [`Self::reattach`].
    pub(crate) fn truncate_detached(&mut self, from: usize) {
        debug_assert!(self.literals[from..].iter().all(|&code| code < BOUND_TAG));
        self.literals.truncate(from);
    }

    /// Unassign a detached variable.
    pub(crate) fn unassign_detached(&mut self, var: VarId) {
        self.position[var.0 as usize] = NOT_ON_TRAIL;
        self.assigned[var.0 as usize] = UNASSIGNED;
    }

    /// Push a detached propagation back, its reason cutoff moved to `end`.
    pub(crate) fn reattach(&mut self, code: i32, end: u32) {
        let (var, _) = Self::decode(code);
        self.position[var.0 as usize] = self.literals.len() as u32;
        self.literals.push(code);
        if let Reason::Propagated { antecedent_end, .. } = &mut self.reason[var.0 as usize] {
            *antecedent_end = end;
        }
    }

    /// Change the value of an existing virtual assignment in place.
    pub(crate) fn update_virtual(&mut self, var: VarId, value: bool) {
        let pos = self.position(var).expect("virtual assignment is on trail");
        debug_assert!(matches!(self.reason(var), Reason::Virtual));
        self.literals[pos] = Self::encode(var, value);
        self.assigned[var.0 as usize] = assigned_byte(value);
    }

    /// Remove a virtual assignment by moving the last virtual entry into its
    /// slot. The trail must contain exactly `virtual_end` root/virtual entries.
    ///
    /// This deliberately does not preserve virtual-assignment order. It keeps
    /// every virtual assignment below subsequently propagated assignments while
    /// making removal O(1).
    pub(crate) fn swap_remove_virtual(
        &mut self,
        var: VarId,
        virtual_start: usize,
        virtual_end: usize,
    ) {
        debug_assert_eq!(self.literals.len(), virtual_end);
        let pos = self.position(var).expect("virtual assignment is on trail");
        debug_assert!((virtual_start..virtual_end).contains(&pos));
        debug_assert!(matches!(self.reason(var), Reason::Virtual));

        self.literals.swap_remove(pos);
        self.position[var.0 as usize] = NOT_ON_TRAIL;
        self.assigned[var.0 as usize] = UNASSIGNED;
        if pos < self.literals.len() {
            let (moved, _) = Self::decode(self.literals[pos]);
            self.position[moved.0 as usize] = pos as u32;
        }
    }

    // ── Query ─────────────────────────────────────────────────────────────

    #[inline]
    pub fn is_fixed(&self, var: VarId) -> bool {
        self.assigned[var.0 as usize] != UNASSIGNED
    }

    /// Return the fixed value of `var`, or `None` if not fixed.
    #[inline]
    pub fn value(&self, var: VarId) -> Option<bool> {
        debug_assert_eq!(
            self.assigned[var.0 as usize] == UNASSIGNED,
            self.position[var.0 as usize] == NOT_ON_TRAIL
        );
        match self.assigned[var.0 as usize] {
            UNASSIGNED => None,
            v => Some(v == TRUE),
        }
    }

    /// The lower bound pushed for row `row`'s slack, `0` if none.
    #[inline]
    pub fn slack_lb(&self, row: ConstraintId) -> i64 {
        self.slack_lb.get(row.0 as usize).copied().unwrap_or(0)
    }

    /// The upper bound pushed for row `row`'s slack, [`NO_SLACK_BOUND`] if
    /// none.
    #[inline]
    pub fn slack_ub(&self, row: ConstraintId) -> i64 {
        self.slack_ub
            .get(row.0 as usize)
            .copied()
            .unwrap_or(NO_SLACK_BOUND)
    }

    /// The lower (`lower`) or upper bound pushed for row `row`'s slack as it
    /// stood before trail position `end`. O(slack bounds pushed since).
    pub fn slack_bound_before(&self, row: ConstraintId, lower: bool, end: usize) -> i64 {
        let mut value = if lower {
            self.slack_lb(row)
        } else {
            self.slack_ub(row)
        };
        for entry in self.bounds.iter().rev() {
            if (entry.pos as usize) < end {
                break;
            }
            if entry.bound.row == row && entry.bound.lower == lower {
                value = entry.previous;
            }
        }
        value
    }

    /// The last bound pushed on row `row`'s slack on that side before trail
    /// position `end`, with its reason. O(slack bounds pushed).
    pub fn slack_bound_entry_before(
        &self,
        row: ConstraintId,
        lower: bool,
        end: usize,
    ) -> Option<(i64, &Reason)> {
        self.bounds
            .iter()
            .rev()
            .find(|x| (x.pos as usize) < end && x.bound.row == row && x.bound.lower == lower)
            .map(|x| (x.bound.value, &x.reason))
    }

    /// The lower (`lower`) or upper bound on row `row`'s slack before trail
    /// position `end`, leaving out the bounds the row itself put there (what
    /// its literals imply, [`Self::is_implied_bound`]). O(slack bounds
    /// pushed).
    pub fn slack_bound_before_from_others(
        &self,
        row: ConstraintId,
        lower: bool,
        end: usize,
    ) -> i64 {
        self.bounds
            .iter()
            .rev()
            .find(|x| {
                (x.pos as usize) < end
                    && x.bound.row == row
                    && x.bound.lower == lower
                    && !Self::is_implied(x)
            })
            .map_or(if lower { 0 } else { NO_SLACK_BOUND }, |x| x.bound.value)
    }

    /// Whether the slack bound at trail position `pos` is one the literals of
    /// the slack's own row imply, with that row as its reason.
    pub fn is_implied_bound(&self, pos: usize) -> bool {
        let code = self.literals[pos];
        code >= BOUND_TAG && Self::is_implied(&self.bounds[(code - BOUND_TAG) as usize])
    }

    fn is_implied(x: &BoundEntry) -> bool {
        matches!(
            x.reason,
            Reason::Propagated {
                constraint,
                kind: PropagationKind::Bound,
                ..
            } if constraint == x.bound.row
        )
    }

    /// Whether any slack bound is on the trail.
    #[inline]
    pub fn has_slack_bounds(&self) -> bool {
        !self.bounds.is_empty()
    }

    /// The reason for the slack bound at trail position `pos`.
    pub fn bound_reason(&self, pos: usize) -> &Reason {
        let code = self.literals[pos];
        debug_assert!(code >= BOUND_TAG, "a literal is not a slack bound");
        &self.bounds[(code - BOUND_TAG) as usize].reason
    }

    /// The reason `var` was fixed, by reference (valid only if `is_fixed`).
    #[inline]
    pub fn reason_ref(&self, var: VarId) -> &Reason {
        &self.reason[var.0 as usize]
    }

    /// Return the reason `var` was fixed (valid only if `is_fixed`).
    pub fn reason(&self, var: VarId) -> Reason {
        self.reason[var.0 as usize].clone()
    }

    /// Return the push position of `var` on the trail, or `None` if unfixed.
    pub fn position(&self, var: VarId) -> Option<usize> {
        let pos = self.position[var.0 as usize];
        if pos == NOT_ON_TRAIL {
            None
        } else {
            Some(pos as usize)
        }
    }

    /// Among the given variables that are on the trail, return the one
    /// pushed latest (highest position index). Returns `None` if none
    /// are on the trail.
    pub fn latest_in_trail(&self, vars: &[VarId]) -> Option<VarId> {
        vars.iter()
            .filter(|&&v| self.is_fixed(v))
            .max_by_key(|&&v| self.position[v.0 as usize])
            .copied()
    }

    /// Iterate over trail variables from most-recently-pushed to first-pushed.
    /// Slack bounds are skipped.
    pub fn iter_rev(&self) -> impl Iterator<Item = VarId> + '_ {
        self.literals
            .iter()
            .rev()
            .filter(|&&lit| lit < BOUND_TAG)
            .map(|&lit| Self::decode(lit).0)
    }

    /// Iterate over trail variables above position `wall` (i.e. positions
    /// `[wall, len)`) from most-recently-pushed down to `wall`, stopping *at*
    /// the wall. Used by conflict analysis to avoid traversing the contiguous
    /// prefix of rc/foic-fixed literals, which it must never cross (§2.4).
    /// `wall` is clamped to `len()`. Slack bounds are skipped.
    pub fn iter_rev_above(&self, wall: usize) -> impl Iterator<Item = VarId> + '_ {
        let wall = wall.min(self.literals.len());
        self.literals[wall..]
            .iter()
            .rev()
            .filter(|&&lit| lit < BOUND_TAG)
            .map(|&lit| Self::decode(lit).0)
    }

    /// Iterate over trail variables in push order. Slack bounds are skipped.
    pub fn iter(&self) -> impl Iterator<Item = VarId> + '_ {
        self.literals
            .iter()
            .filter(|&&lit| lit < BOUND_TAG)
            .map(|&lit| Self::decode(lit).0)
    }

    /// Iterate `(var, value)` for the literals at positions `[start, len)`,
    /// in push order. Used to harvest the literals an incremental closure
    /// extension appended (`start` = the previous trail length). Slack bounds
    /// are skipped.
    pub fn entries_from(&self, start: usize) -> impl Iterator<Item = (VarId, bool)> + '_ {
        let start = start.min(self.literals.len());
        self.literals[start..]
            .iter()
            .filter(|&&lit| lit < BOUND_TAG)
            .map(|&lit| Self::decode(lit))
    }

    /// The entry at trail position `i`.
    #[inline]
    pub fn entry_at(&self, i: usize) -> Entry {
        self.entry(self.literals[i])
    }

    /// Number of assignments currently on the trail.
    pub fn len(&self) -> usize {
        self.literals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.literals.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_remove_virtual_repairs_the_moved_position() {
        let mut trail = Trail::new(4);
        trail.push_virtual(VarId(0), true);
        trail.push_virtual(VarId(1), false);
        trail.push_virtual(VarId(2), true);

        trail.swap_remove_virtual(VarId(1), 0, 3);

        assert_eq!(trail.len(), 2);
        assert!(!trail.is_fixed(VarId(1)));
        assert_eq!(trail.position(VarId(2)), Some(1));
        assert_eq!(trail.value(VarId(2)), Some(true));
    }

    #[test]
    fn update_virtual_changes_value_without_moving_it() {
        let mut trail = Trail::new(2);
        trail.push_virtual(VarId(1), false);

        trail.update_virtual(VarId(1), true);

        assert_eq!(trail.position(VarId(1)), Some(0));
        assert_eq!(trail.value(VarId(1)), Some(true));
        assert!(matches!(trail.reason(VarId(1)), Reason::Virtual));
    }
    #[test]
    fn pop_returns_value_and_unfixes_variable() {
        let mut trail = Trail::new(2);
        trail.push_virtual(VarId(0), true);
        trail.push_propagated(VarId(1), false, ConstraintId(3), PropagationKind::Bound, 1);

        assert_eq!(trail.pop(), Some(Entry::Lit(VarId(1), false)));
        assert!(!trail.is_fixed(VarId(1)));
        assert_eq!(trail.value(VarId(0)), Some(true));
        assert_eq!(trail.pop(), Some(Entry::Lit(VarId(0), true)));
        assert!(trail.is_empty());
        assert_eq!(trail.pop(), None);
    }

    #[test]
    fn reset_from_copies_values_and_clears_the_old_ones() {
        let mut source = Trail::new(4);
        source.push_virtual(VarId(0), false);
        source.push_propagated(VarId(2), true, ConstraintId(0), PropagationKind::Bound, 1);
        let mut trail = Trail::new(4);
        trail.push_virtual(VarId(1), true);
        trail.push_virtual(VarId(2), false);

        trail.reset_from(&source);

        assert_eq!(trail.value(VarId(0)), Some(false));
        assert_eq!(trail.value(VarId(1)), None);
        assert_eq!(trail.value(VarId(2)), Some(true));
        assert_eq!(trail.value(VarId(3)), None);
    }

    /// `clear` resets only the variables actually on the trail, which is correct
    /// exactly while `position[j] != NOT_ON_TRAIL` implies `j` is on it. The
    /// previous dense fill masked any path that broke that invariant; this
    /// pins it down after the mutators that repair positions out of order.
    #[test]
    fn clear_unfixes_every_variable_after_out_of_order_removals() {
        let mut trail = Trail::new(6);
        trail.push_virtual(VarId(0), true);
        trail.push_virtual(VarId(1), false);
        trail.push_virtual(VarId(2), true);
        // swap_remove_virtual moves the last virtual entry into the hole, so
        // VarId(2)'s position changes without it leaving the trail.
        trail.swap_remove_virtual(VarId(1), 0, 3);
        trail.push_propagated(VarId(3), true, ConstraintId(0), PropagationKind::Bound, 0);
        trail.push_propagated(VarId(4), false, ConstraintId(1), PropagationKind::Bound, 0);
        trail.truncate(trail.len() - 1);

        trail.clear();

        assert!(trail.is_empty());
        for j in 0..6u32 {
            assert!(
                !trail.is_fixed(VarId(j)),
                "variable {j} still fixed after clear"
            );
            assert_eq!(trail.position(VarId(j)), None);
        }
        for j in 0..6u32 {
            assert_eq!(trail.value(VarId(j)), None);
        }
        // The trail is reusable: a fresh push lands at position 0.
        trail.push_virtual(VarId(5), true);
        assert_eq!(trail.position(VarId(5)), Some(0));
    }

    fn bound(row: u32, lower: bool, value: i64) -> SlackBound {
        SlackBound {
            row: ConstraintId(row),
            lower,
            value,
        }
    }

    #[test]
    fn slack_bounds_tighten_and_truncation_restores_them() {
        let mut trail = Trail::new(3);
        assert_eq!(trail.slack_lb(ConstraintId(4)), 0);
        assert_eq!(trail.slack_ub(ConstraintId(4)), NO_SLACK_BOUND);
        trail.push_virtual(VarId(0), true);
        trail.push_slack_bound(bound(4, false, 5), Reason::Virtual);
        trail.push_propagated(VarId(1), false, ConstraintId(0), PropagationKind::Bound, 2);
        let after_first = trail.len();
        trail.push_slack_bound(bound(4, false, 2), Reason::Virtual);
        trail.push_slack_bound(bound(4, true, 1), Reason::Virtual);
        trail.push_propagated(VarId(2), true, ConstraintId(1), PropagationKind::Bound, 5);

        assert_eq!(trail.len(), 6);
        assert_eq!(trail.position(VarId(2)), Some(5));
        assert_eq!(
            (
                trail.slack_lb(ConstraintId(4)),
                trail.slack_ub(ConstraintId(4))
            ),
            (1, 2)
        );
        assert_eq!(trail.entry_at(3), Entry::Bound(bound(4, false, 2)));
        assert_eq!(
            trail.iter_rev().collect::<Vec<_>>(),
            [VarId(2), VarId(1), VarId(0)]
        );
        assert_eq!(trail.entries_from(1).count(), 2);
        // Each bound as it stood before a position.
        let ub_before = |end| trail.slack_bound_before(ConstraintId(4), false, end);
        assert_eq!([ub_before(6), ub_before(4), ub_before(3)], [2, 2, 5]);
        assert_eq!([ub_before(2), ub_before(1)], [5, NO_SLACK_BOUND]);
        let lb_before = |end| trail.slack_bound_before(ConstraintId(4), true, end);
        assert_eq!([lb_before(5), lb_before(4), lb_before(0)], [1, 0, 0]);
        assert_eq!(
            trail.slack_bound_before(ConstraintId(3), false, 0),
            NO_SLACK_BOUND
        );

        trail.truncate(after_first);
        assert_eq!(
            (
                trail.slack_lb(ConstraintId(4)),
                trail.slack_ub(ConstraintId(4))
            ),
            (0, 5)
        );
        assert!(!trail.is_fixed(VarId(2)));
        assert_eq!(trail.pop(), Some(Entry::Lit(VarId(1), false)));
        assert_eq!(trail.pop(), Some(Entry::Bound(bound(4, false, 5))));
        assert_eq!(trail.slack_ub(ConstraintId(4)), NO_SLACK_BOUND);
        assert!(!trail.has_slack_bounds());
    }

    #[test]
    fn reset_from_copies_slack_bounds() {
        let mut source = Trail::new(2);
        source.push_virtual(VarId(0), true);
        source.push_slack_bound(bound(1, true, 3), Reason::Virtual);
        let mut trail = Trail::new(2);
        trail.push_slack_bound(bound(0, false, 7), Reason::Virtual);

        trail.reset_from(&source);

        assert_eq!(trail.slack_ub(ConstraintId(0)), NO_SLACK_BOUND);
        assert_eq!(trail.slack_lb(ConstraintId(1)), 3);
        assert_eq!(trail.entry_at(1), Entry::Bound(bound(1, true, 3)));
        assert!(matches!(trail.bound_reason(1), Reason::Virtual));
        trail.clear();
        assert_eq!(trail.slack_lb(ConstraintId(1)), 0);
    }
}
