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

impl Trail {
    pub fn new(num_vars: usize) -> Self {
        Self {
            literals: Vec::new(),
            position: vec![NOT_ON_TRAIL; num_vars],
            assigned: vec![UNASSIGNED; num_vars],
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
        self.assigned[var.0 as usize] = assigned_byte(value);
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
        self.assigned[var.0 as usize] = assigned_byte(value);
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
            let (j, value) = Self::decode(lit);
            self.position[j.0 as usize] = idx as u32;
            self.assigned[j.0 as usize] = assigned_byte(value);
            self.reason[j.0 as usize] = other.reason[j.0 as usize].clone();
        }
    }

    /// Truncate the trail to `len` entries, unfixing variables pushed after
    /// position `len`. O(entries removed).
    pub fn truncate(&mut self, len: usize) {
        for &lit in &self.literals[len..] {
            let (j, _) = Self::decode(lit);
            self.position[j.0 as usize] = NOT_ON_TRAIL;
            self.assigned[j.0 as usize] = UNASSIGNED;
        }
        self.literals.truncate(len);
    }

    /// Pop the most recently pushed literal, unfixing its variable.
    pub(crate) fn pop(&mut self) -> Option<(VarId, bool)> {
        let (j, value) = Self::decode(self.literals.pop()?);
        self.position[j.0 as usize] = NOT_ON_TRAIL;
        self.assigned[j.0 as usize] = UNASSIGNED;
        Some((j, value))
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

        assert_eq!(trail.pop(), Some((VarId(1), false)));
        assert!(!trail.is_fixed(VarId(1)));
        assert_eq!(trail.value(VarId(0)), Some(true));
        assert_eq!(trail.pop(), Some((VarId(0), true)));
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
}
