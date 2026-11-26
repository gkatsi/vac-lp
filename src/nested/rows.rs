//! Storage of the derived rows and bound consistency on one of them.
//!
//! A derived row is `Q·S − Σ_i P_i·T_i` for a row `S` (its *head*) and rows
//! `T_i` (its *members*), with integer weights, `Q` positive, written over the
//! variables left free by the root closure:
//!
//! ```text
//!   L  ≤  Σ_j e_j x_j  ≤  U
//!   U = K + Q·u_S + Σ_{P_i<0} |P_i|·u_{T_i}   (S on its ≤ side, the T_i that are
//!                                             subtracted on their ≥ sides, the
//!                                             others on their ≤ sides)
//!   L = K − Σ_{P_i>0} P_i·u_{T_i}             (every side the reverse)
//!   K = Q·b_S − Σ_i P_i·b_{T_i} − (the closure's contribution to Σ_j e_j x_j)
//! ```
//!
//! where `u_c` is row `c`'s `≤`-side allowance: 0 for an equality, the theta
//! allowance for a priced inequality. A side exists only while every row it
//! reads on its `≤` side has one. The members of a nesting are all
//! subtracted; a row merged modulo equivalences (§7.7) adds some of them.

use crate::model::{ConstraintId, VarId};
use crate::propagation::NO_LE_SIDE;
use crate::reduced_costs::ReducedCosts;
use crate::trail::Trail;
use std::ops::Range;

/// One row of a combination: the row and its weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Weighted {
    pub row: ConstraintId,
    pub weight: i64,
    /// Whether the row is an equality, whose `≤` side always exists.
    pub equality: bool,
}

/// A derived row: the head, its members and its coefficients.
#[derive(Debug, Clone)]
pub struct Combination {
    pub head: Weighted,
    /// Into [`DerivedRows::members`].
    members: Range<u32>,
    /// Into [`DerivedRows::vars`] / [`DerivedRows::coeffs`].
    entries: Range<u32>,
    /// `K` of the module documentation.
    pub constant: i64,
}

/// What bound consistency found on a derived row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// `Σ e_j x_j ≤ U`: the head on its `≤` side.
    Upper,
    /// `Σ e_j x_j ≥ L`: the members on their `≤` sides.
    Lower,
}

/// The derived rows of a model, grouped by head.
#[derive(Debug, Default)]
pub struct DerivedRows {
    combinations: Vec<Combination>,
    members: Vec<Weighted>,
    vars: Vec<VarId>,
    coeffs: Vec<i64>,
    /// Combinations of each head constraint, `head_start[c]..head_start[c + 1]`.
    head_start: Vec<u32>,
    /// The constraints that head at least one combination.
    heads: Vec<ConstraintId>,
}

impl DerivedRows {
    /// No derived rows, over `num_rows` constraints.
    pub fn empty(num_rows: usize) -> Self {
        Self {
            head_start: vec![0; num_rows + 1],
            ..Self::default()
        }
    }

    /// Start building over `num_rows` constraints. Combinations must then be
    /// [pushed](Self::push) in increasing order of head.
    pub fn clear(&mut self, num_rows: usize) {
        self.combinations.clear();
        self.members.clear();
        self.vars.clear();
        self.coeffs.clear();
        self.heads.clear();
        self.head_start.clear();
        self.head_start.resize(num_rows + 1, 0);
    }

    /// Append a combination. Heads must not decrease.
    pub fn push(
        &mut self,
        head: Weighted,
        members: &[Weighted],
        entries: impl IntoIterator<Item = (VarId, i64)>,
        constant: i64,
    ) {
        if let Some(last) = self.combinations.last() {
            debug_assert!(last.head.row <= head.row, "heads must not decrease");
        }
        if self.heads.last() != Some(&head.row) {
            self.heads.push(head.row);
        }
        let m0 = self.members.len() as u32;
        self.members.extend_from_slice(members);
        let e0 = self.vars.len() as u32;
        for (j, e) in entries {
            self.vars.push(j);
            self.coeffs.push(e);
        }
        self.combinations.push(Combination {
            head,
            members: m0..self.members.len() as u32,
            entries: e0..self.vars.len() as u32,
            constant,
        });
        self.head_start[head.row.0 as usize + 1] = self.combinations.len() as u32;
    }

    /// Close the head index once every combination is pushed.
    pub fn finish(&mut self) {
        for c in 1..self.head_start.len() {
            self.head_start[c] = self.head_start[c].max(self.head_start[c - 1]);
        }
    }

    /// Free the head index of an empty set of rows: it is as long as the
    /// model has rows. [`clear`](Self::clear) restores it.
    pub fn release_if_empty(&mut self) {
        if self.combinations.is_empty() {
            *self = Self::default();
        }
    }

    pub fn len(&self) -> usize {
        self.combinations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.combinations.is_empty()
    }

    /// The constraints that head a combination, increasing.
    pub fn heads(&self) -> &[ConstraintId] {
        &self.heads
    }

    /// The combinations headed by `c`, as indices.
    pub fn of_head(&self, c: ConstraintId) -> Range<usize> {
        let i = c.0 as usize;
        match self.head_start.get(i + 1) {
            Some(&end) => self.head_start[i] as usize..end as usize,
            None => 0..0,
        }
    }

    pub fn get(&self, k: usize) -> &Combination {
        &self.combinations[k]
    }

    pub fn members(&self, comb: &Combination) -> &[Weighted] {
        &self.members[comb.members.start as usize..comb.members.end as usize]
    }

    /// The combination's entries `(j, e_j)`.
    pub fn entries(&self, comb: &Combination) -> impl Iterator<Item = (VarId, i64)> + '_ {
        let r = comb.entries.start as usize..comb.entries.end as usize;
        self.vars[r.clone()]
            .iter()
            .copied()
            .zip(self.coeffs[r].iter().copied())
    }

    pub fn num_entries(&self, comb: &Combination) -> usize {
        (comb.entries.end - comb.entries.start) as usize
    }

    /// Total entries over every combination.
    pub fn total_entries(&self) -> usize {
        self.vars.len()
    }

    /// The bounds `(L, U)` of combination `comb` under the allowances, `None`
    /// for a side that does not exist: a row it reads on its `≤` side has
    /// none, a row of the combination is blocked, or the bound overflows.
    pub fn bounds(
        &self,
        comb: &Combination,
        allowance: &[i64],
        rc: &ReducedCosts,
    ) -> (Option<i64>, Option<i64>) {
        let members = self.members(comb);
        if rc.blocked_constraint(comb.head.row)
            || members.iter().any(|m| rc.blocked_constraint(m.row))
        {
            return (None, None);
        }
        // `|P|·u` of a member read on its `≤` side by the side that reads
        // members of `sign` there.
        let widen = |acc: i64, m: &Weighted, sign: i64| -> Option<i64> {
            if m.weight.signum() != sign {
                return Some(acc);
            }
            let u = le_allowance(*m, allowance)?;
            acc.checked_add(m.weight.checked_abs()?.checked_mul(u)?)
        };
        let upper = le_allowance(comb.head, allowance)
            .and_then(|u| comb.head.weight.checked_mul(u))
            .and_then(|qu| members.iter().try_fold(qu, |acc, m| widen(acc, m, -1)))
            .and_then(|w| comb.constant.checked_add(w));
        let lower = members
            .iter()
            .try_fold(0, |acc, m| widen(acc, m, 1))
            .and_then(|w| comb.constant.checked_sub(w));
        (lower, upper)
    }
}

/// The `≤`-side allowance of `row`, or `None` when it has no `≤` side.
fn le_allowance(row: Weighted, allowance: &[i64]) -> Option<i64> {
    if row.equality {
        return Some(0);
    }
    match allowance.get(row.row.0 as usize) {
        Some(&u) if u != NO_LE_SIDE => Some(u),
        _ => None,
    }
}

/// Bound consistency on one derived row: the forcings go to `forced`, and a
/// violated side is returned.
pub fn scan(
    rows: &DerivedRows,
    comb: &Combination,
    (lower, upper): (Option<i64>, Option<i64>),
    trail: &Trail,
    forced: &mut Vec<(VarId, bool, Side)>,
) -> Option<Side> {
    forced.clear();
    // The least and greatest left-hand side over the free variables.
    let mut lo: i128 = 0;
    let mut hi: i128 = 0;
    for (j, e) in rows.entries(comb) {
        let e = i128::from(e);
        match trail.value(j) {
            Some(true) => {
                lo += e;
                hi += e;
            }
            Some(false) => {}
            None => {
                lo += e.min(0);
                hi += e.max(0);
            }
        }
    }
    if let Some(u) = upper
        && lo > i128::from(u)
    {
        return Some(Side::Upper);
    }
    if let Some(l) = lower
        && hi < i128::from(l)
    {
        return Some(Side::Lower);
    }
    let room_up = upper.map(|u| i128::from(u) - lo);
    let room_down = lower.map(|l| hi - i128::from(l));
    for (j, e) in rows.entries(comb) {
        if trail.is_fixed(j) {
            continue;
        }
        let size = i128::from(e).abs();
        // Moving x_j off the value that minimises the left-hand side costs
        // |e_j| of room under U, and symmetrically for L.
        if room_up.is_some_and(|r| size > r) {
            forced.push((j, e < 0, Side::Upper));
        } else if room_down.is_some_and(|r| size > r) {
            forced.push((j, e > 0, Side::Lower));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(c: u32, weight: i64, equality: bool) -> Weighted {
        Weighted {
            row: ConstraintId(c),
            weight,
            equality,
        }
    }

    #[test]
    fn combinations_are_grouped_by_head() {
        let mut rows = DerivedRows::empty(4);
        rows.clear(4);
        rows.push(w(1, 1, true), &[w(0, 1, false)], [(VarId(0), 1)], 0);
        rows.push(w(1, 1, true), &[w(0, 1, false), w(2, 1, false)], [], -1);
        rows.push(w(3, 2, false), &[w(2, 1, false)], [(VarId(1), 1)], 1);
        rows.finish();
        assert_eq!(rows.heads(), &[ConstraintId(1), ConstraintId(3)]);
        assert_eq!(rows.of_head(ConstraintId(0)), 0..0);
        assert_eq!(rows.of_head(ConstraintId(1)), 0..2);
        assert_eq!(rows.of_head(ConstraintId(2)), 2..2);
        assert_eq!(rows.of_head(ConstraintId(3)), 2..3);
        assert_eq!(rows.members(rows.get(1)).len(), 2);
    }

    #[test]
    fn the_scan_forces_against_both_bounds() {
        // x0 + x1 + x2 ≤ 1 and ≥ 1 once x0 is fixed to 0.
        let mut rows = DerivedRows::empty(1);
        rows.clear(1);
        let entries = [(VarId(0), 1), (VarId(1), 1), (VarId(2), 1)];
        rows.push(w(0, 1, true), &[], entries, 1);
        rows.finish();
        let mut trail = Trail::new(3);
        let mut forced = Vec::new();
        trail.push_virtual(VarId(1), true);
        assert_eq!(
            scan(&rows, rows.get(0), (Some(1), Some(1)), &trail, &mut forced),
            None
        );
        assert_eq!(
            forced,
            vec![
                (VarId(0), false, Side::Upper),
                (VarId(2), false, Side::Upper)
            ]
        );
        trail.push_virtual(VarId(2), true);
        assert_eq!(
            scan(&rows, rows.get(0), (Some(1), Some(1)), &trail, &mut forced),
            Some(Side::Upper)
        );
    }
}
