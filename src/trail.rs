//! Trail (assignment stack) and propagation queue (§4.4, §4.5).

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
    /// A group propagator ([`crate::group`]) fixed the variable. The reason is
    /// the row; `rule` is the propagator's own tag, handed back on replay.
    Group {
        rule: u8,
    },
    /// A group propagator fixed the variable for a reason that is a
    /// combination of rows: the row named on the trail plus rows the
    /// propagator supplies through [`crate::group::GroupPropagator::explain`].
    GroupExplained {
        rule: u8,
    },
}

/// Chronological assignment stack.
///
/// Each variable appears at most once. Position lookup is O(1) via the
/// `position` array (indexed by VarId).
#[derive(Clone)]
pub struct Trail {
    /// Literals in push order.  Encoding: (1+var)*(2*value-1)
    ///   (var, true)  →  (var+1) as i32
    ///   (var, false) → -(var+1) as i32
    literals: Vec<i32>,
    /// `position[j]` = index in `literals` where VarId(j) was pushed,
    /// or NOT_ON_TRAIL if not yet fixed.
    position: Vec<u32>,
    /// `reason[j]` = why VarId(j) was fixed (valid only if on trail).
    reason: Vec<Reason>,
}

impl Trail {
    pub fn new(num_vars: usize) -> Self {
        Self {
            literals: Vec::new(),
            position: vec![NOT_ON_TRAIL; num_vars],
            reason: vec![Reason::Virtual; num_vars],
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
        if lit > 0 {
            (VarId((lit - 1) as u32), true)
        } else {
            (VarId((-lit - 1) as u32), false)
        }
    }

    // ── Mutation ──────────────────────────────────────────────────────────

    /// Push a virtual-phase assignment.
    pub fn push_virtual(&mut self, var: VarId, value: bool) {
        let pos = self.literals.len() as u32;
        self.position[var.0 as usize] = pos;
        self.reason[var.0 as usize] = Reason::Virtual;
        self.literals.push(Self::encode(var, value));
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
        let pos = self.literals.len() as u32;
        self.position[var.0 as usize] = pos;
        self.reason[var.0 as usize] = Reason::Propagated {
            constraint,
            kind,
            antecedent_end,
        };
        self.literals.push(Self::encode(var, value));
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
        for (idx, &lit) in other.literals.iter().enumerate() {
            let (j, _) = Self::decode(lit);
            self.position[j.0 as usize] = idx as u32;
            self.reason[j.0 as usize] = other.reason[j.0 as usize].clone();
        }
    }

    /// Truncate the trail to `len` entries, unfixing variables pushed after
    /// position `len`. O(entries removed).
    pub fn truncate(&mut self, len: usize) {
        for &lit in &self.literals[len..] {
            let (j, _) = Self::decode(lit);
            self.position[j.0 as usize] = NOT_ON_TRAIL;
        }
        self.literals.truncate(len);
    }

    /// Pop the most recently pushed literal, unfixing its variable.
    pub(crate) fn pop(&mut self) -> Option<(VarId, bool)> {
        let (j, value) = Self::decode(self.literals.pop()?);
        self.position[j.0 as usize] = NOT_ON_TRAIL;
        Some((j, value))
    }

    /// Change the value of an existing virtual assignment in place.
    pub(crate) fn update_virtual(&mut self, var: VarId, value: bool) {
        let pos = self.position(var).expect("virtual assignment is on trail");
        debug_assert!(matches!(self.reason(var), Reason::Virtual));
        self.literals[pos] = Self::encode(var, value);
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
        if pos < self.literals.len() {
            let (moved, _) = Self::decode(self.literals[pos]);
            self.position[moved.0 as usize] = pos as u32;
        }
    }

    // ── Query ─────────────────────────────────────────────────────────────

    pub fn is_fixed(&self, var: VarId) -> bool {
        self.position[var.0 as usize] != NOT_ON_TRAIL
    }

    /// Return the fixed value of `var`, or `None` if not fixed.
    pub fn value(&self, var: VarId) -> Option<bool> {
        let pos = self.position[var.0 as usize];
        if pos == NOT_ON_TRAIL {
            return None;
        }
        let (_, val) = Self::decode(self.literals[pos as usize]);
        Some(val)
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
    pub fn iter_rev(&self) -> impl Iterator<Item = VarId> + '_ {
        self.literals.iter().rev().map(|&lit| Self::decode(lit).0)
    }

    /// Iterate over trail variables above position `wall` (i.e. positions
    /// `[wall, len)`) from most-recently-pushed down to `wall`, stopping *at*
    /// the wall. Used by conflict analysis to avoid traversing the contiguous
    /// prefix of rc/foic-fixed literals, which it must never cross (§2.4).
    /// `wall` is clamped to `len()`.
    pub fn iter_rev_above(&self, wall: usize) -> impl Iterator<Item = VarId> + '_ {
        let wall = wall.min(self.literals.len());
        self.literals[wall..]
            .iter()
            .rev()
            .map(|&lit| Self::decode(lit).0)
    }

    /// Iterate over trail variables in push order.
    pub fn iter(&self) -> impl Iterator<Item = VarId> + '_ {
        self.literals.iter().map(|&lit| Self::decode(lit).0)
    }

    /// Iterate `(var, value)` for the trail entries at positions `[start, len)`,
    /// in push order. Used to harvest the literals an incremental closure
    /// extension appended (`start` = the previous trail length).
    pub fn entries_from(&self, start: usize) -> impl Iterator<Item = (VarId, bool)> + '_ {
        let start = start.min(self.literals.len());
        self.literals[start..].iter().map(|&lit| Self::decode(lit))
    }

    /// The variable at trail position `i`.
    #[inline]
    pub fn var_at(&self, i: usize) -> VarId {
        Self::decode(self.literals[i]).0
    }

    /// Number of assignments currently on the trail.
    pub fn len(&self) -> usize {
        self.literals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.literals.is_empty()
    }
}

// ── Propagation queue ─────────────────────────────────────────────────────────

/// FIFO constraint propagation queue with deduplication.
///
/// The pending occurrences live in a reusable `Vec` consumed by a monotonically
/// advancing `head` cursor, rather than a `VecDeque`. Enqueue appends, dequeue
/// advances the cursor, and `clear` resets the surviving flags before truncating
/// the vector and cursor. This drops the ring-buffer index arithmetic while
/// keeping allocation reuse: the backing capacity is retained across the
/// clear-fill-drain cycle that bounds each projection iteration. Occurrences
/// before the cursor have already been consumed, so the length grows only within
/// a single iteration.
pub struct PropQueue {
    queue: Vec<ConstraintId>,
    head: usize,
    /// Membership stamp: constraint `i` is queued iff `stamp[i] == generation`.
    /// Stamping rather than flagging is what makes `clear` O(1); the array is
    /// the same byte per constraint the flag was.
    stamp: Vec<u8>,
    /// Stale occurrence count in the low 24 bits, tagged in the top 8 with the
    /// generation it belongs to. A word left behind by an earlier generation
    /// reads as zero, so it retires with the stamps and costs `dequeue` the same
    /// single load an untagged count did.
    stale: Vec<u32>,
    queued: usize,
    /// Cycles over `1..=u8::MAX`, never 0 — `stamp[i] = 0` and `stale[i] = 0`
    /// therefore mean "not queued" and "no stale occurrences" under every
    /// generation, which is what lets both arrays be abandoned rather than
    /// walked.
    generation: u8,
}

/// Low bits of a `stale` word: the count. 16.7 M cancellations of one
/// constraint between two clears, against a `u32`'s 4.3 G — a bound the
/// `expect` below still checks rather than assumes.
const STALE_COUNT_MASK: u32 = 0x00ff_ffff;
const STALE_GEN_SHIFT: u32 = 24;

impl PropQueue {
    pub fn new(num_constraints: usize) -> Self {
        Self {
            queue: Vec::new(),
            head: 0,
            stamp: vec![0; num_constraints],
            stale: vec![0; num_constraints],
            queued: 0,
            generation: 1,
        }
    }

    /// Stale occurrences recorded for `index` in the current generation.
    #[inline]
    fn stale_count(&self, index: usize) -> u32 {
        let word = self.stale[index];
        if (word >> STALE_GEN_SHIFT) as u8 == self.generation {
            word & STALE_COUNT_MASK
        } else {
            0
        }
    }

    #[inline]
    fn set_stale_count(&mut self, index: usize, count: u32) {
        self.stale[index] = ((self.generation as u32) << STALE_GEN_SHIFT) | count;
    }

    /// Enqueue a constraint. No-op if already in the queue.
    pub fn enqueue(&mut self, id: ConstraintId) {
        let index = id.0 as usize;
        if self.stamp[index] != self.generation {
            self.stamp[index] = self.generation;
            self.queued += 1;
            self.queue.push(id);
        }
    }

    /// Remove a scheduled constraint in O(1). Its occurrence is left in the
    /// FIFO and counted as stale. Re-enqueues append after every stale
    /// occurrence, so dequeue can skip the stale count before accepting the
    /// newest occurrence without storing a generation in every queue entry.
    pub fn cancel(&mut self, id: ConstraintId) {
        let index = id.0 as usize;
        if self.stamp[index] == self.generation {
            self.stamp[index] = 0;
            let count = self.stale_count(index) + 1;
            assert!(
                count <= STALE_COUNT_MASK,
                "propagation queue stale count overflow"
            );
            self.set_stale_count(index, count);
            self.queued -= 1;
        }
    }

    /// Dequeue the next constraint, or `None` if empty.
    /// Clears the membership stamp so the constraint can be re-enqueued.
    pub fn dequeue(&mut self) -> Option<ConstraintId> {
        while self.head < self.queue.len() {
            let id = self.queue[self.head];
            self.head += 1;
            let index = id.0 as usize;
            let stale = self.stale_count(index);
            if stale > 0 {
                self.set_stale_count(index, stale - 1);
                continue;
            }
            debug_assert_eq!(self.stamp[index], self.generation);
            self.stamp[index] = 0;
            self.queued -= 1;
            return Some(id);
        }
        debug_assert_eq!(self.queued, 0);
        None
    }

    pub fn is_empty(&self) -> bool {
        self.queued == 0
    }

    /// Drain the queue and reset all flags, in O(1).
    ///
    /// Retiring the generation invalidates every stamp and stale count at once,
    /// so nothing per-constraint is touched. Only the wrap needs the arrays
    /// zeroed, and it arrives once per 255 clears: an amortised 5/255 of a byte
    /// per constraint per clear, far below what any cost constant could express,
    /// which is why this carries no charge point (`TICKS.md`, "Charge for work
    /// actually performed").
    pub fn clear(&mut self) {
        self.queue.clear();
        self.head = 0;
        self.queued = 0;
        if self.generation == u8::MAX {
            self.stamp.fill(0);
            self.stale.fill(0);
            self.generation = 1;
        } else {
            self.generation += 1;
        }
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
    fn prop_queue_dequeues_in_fifo_order_and_deduplicates() {
        let mut q = PropQueue::new(4);
        q.enqueue(ConstraintId(2));
        q.enqueue(ConstraintId(0));
        q.enqueue(ConstraintId(2)); // duplicate: no second occurrence
        q.enqueue(ConstraintId(3));

        assert_eq!(q.dequeue(), Some(ConstraintId(2)));
        assert_eq!(q.dequeue(), Some(ConstraintId(0)));
        assert_eq!(q.dequeue(), Some(ConstraintId(3)));
        assert_eq!(q.dequeue(), None);
        assert!(q.is_empty());

        // Dequeue cleared the flags, so the same ids may be scheduled again.
        q.enqueue(ConstraintId(0));
        assert_eq!(q.dequeue(), Some(ConstraintId(0)));
    }

    #[test]
    fn prop_queue_cancel_skips_stale_occurrence_and_keeps_reenqueue() {
        let mut q = PropQueue::new(4);
        q.enqueue(ConstraintId(1));
        q.enqueue(ConstraintId(2));
        // Cancel 1: its occurrence stays in the vector, counted as stale.
        q.cancel(ConstraintId(1));
        assert!(!q.is_empty()); // 2 is still pending
        // Re-enqueue 1: appended after the stale occurrence.
        q.enqueue(ConstraintId(1));

        // 2 comes first; the stale occurrence of 1 is skipped, then its live one.
        assert_eq!(q.dequeue(), Some(ConstraintId(2)));
        assert_eq!(q.dequeue(), Some(ConstraintId(1)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn prop_queue_clear_after_partial_drain_resets_pending_suffix() {
        let mut q = PropQueue::new(4);
        q.enqueue(ConstraintId(0));
        q.enqueue(ConstraintId(1));
        q.cancel(ConstraintId(2)); // no-op: never enqueued
        q.enqueue(ConstraintId(2));
        q.enqueue(ConstraintId(3));

        // Drain part of the queue, advancing the cursor past 0 and 1.
        assert_eq!(q.dequeue(), Some(ConstraintId(0)));
        assert_eq!(q.dequeue(), Some(ConstraintId(1)));

        // Clear must reset the surviving suffix (2, 3) so they can be re-scheduled.
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.dequeue(), None);

        q.enqueue(ConstraintId(3));
        q.enqueue(ConstraintId(2));
        assert_eq!(q.dequeue(), Some(ConstraintId(3)));
        assert_eq!(q.dequeue(), Some(ConstraintId(2)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn clear_retires_a_stale_count_rather_than_leaving_it_to_skip_a_later_entry() {
        // The suffix walk `clear` replaced zeroed the stale counts as well as
        // the membership flags. A generation that retired only membership would
        // leave this count behind, and the re-enqueued 1 below would be skipped
        // as a stale occurrence and silently never propagated.
        let mut q = PropQueue::new(4);
        q.enqueue(ConstraintId(1));
        q.cancel(ConstraintId(1));

        q.clear();

        q.enqueue(ConstraintId(1));
        assert_eq!(q.dequeue(), Some(ConstraintId(1)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn the_generation_wrap_resets_both_arrays() {
        // The generation is a `u8` and cycles, so the wrap has to zero what it
        // has been abandoning. What survives a clear is precisely the state the
        // clear does *not* walk: a stamp still set because its constraint was
        // never dequeued, and a stale count still tagged with that generation.
        // Both are left behind here deliberately — a round that drains the queue
        // leaves nothing for the wrap to mishandle and tests nothing.
        let mut q = PropQueue::new(4);
        q.enqueue(ConstraintId(2));
        q.enqueue(ConstraintId(3));
        q.cancel(ConstraintId(3));
        q.clear();

        // Cycle the generation the whole way back to the value those two were
        // written under, so a missing reset makes them read as current again.
        for _ in 0..(u8::MAX as usize - 1) {
            q.clear();
        }

        // Without the wrap's reset, 2's stamp reads as membership and its
        // enqueue is dropped, and 3's stale count reads as one occurrence to
        // skip — so both constraints go silently unscheduled.
        q.enqueue(ConstraintId(2));
        q.enqueue(ConstraintId(3));
        assert_eq!(q.dequeue(), Some(ConstraintId(2)));
        assert_eq!(q.dequeue(), Some(ConstraintId(3)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn pop_returns_value_and_unfixes_variable() {
        let mut trail = Trail::new(2);
        trail.push_virtual(VarId(0), true);
        trail.push_propagated(VarId(1), false, ConstraintId(3), PropagationKind::Bound, 1);

        assert_eq!(trail.pop(), Some((VarId(1), false)));
        assert!(!trail.is_fixed(VarId(1)));
        assert_eq!(trail.value(VarId(0)), Some(true));
        assert_eq!(trail.pop(), Some((VarId(0), true)));
        assert!(trail.is_empty());
        assert_eq!(trail.pop(), None);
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
        // The trail is reusable: a fresh push lands at position 0.
        trail.push_virtual(VarId(5), true);
        assert_eq!(trail.position(VarId(5)), Some(0));
    }
}
