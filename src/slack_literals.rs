//! Literals on the slacks of the model's inequalities
//! (docs/SLACK_VARIABLES_PLAN.md, stage V): the 0/1 column `ℓ = [s ≥ t]` for
//! the slack `s = a·x − b` of row `a·x ≥ b`, `s ∈ [0, U]`, defined by
//!
//! (A) `a·x − t·ℓ ≥ b`, that is `s ≥ t·ℓ`, which holds at `ℓ = 0`, and
//! (B) `−a·x + (U−t+1)·ℓ ≥ −b − (t−1)`, that is `s ≤ (t−1) + (U−t+1)·ℓ`,
//!     which holds at `ℓ = 1`.
//!
//! Cutting-planes analysis creates one where a reason's term on a slack
//! bounded by its `≤` side's allowance `u` (a virtual bound, which has no
//! reason) would stop the divided reason from forcing its pivot: the term is
//! replaced by `u + (U−u)·ℓ`, `t = u+1`, a constant and a literal that the
//! virtual bound makes false.

use std::collections::HashMap;

use crate::cuts::{CutRow, Derivation, DerivationStep, LearnedRow};
use crate::model::{ConstraintId, VarId};
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use crate::slack_rows::SlackForm;
use crate::sparse::ConstraintMatrix;

/// One side of a literal's definition, and the value of the literal at
/// which it holds whatever `x` is: (A) at 0, (B) at 1.
#[derive(Clone, Debug)]
pub(crate) struct DefiningRow {
    pub row: LearnedRow,
    pub value: bool,
}

/// The slack forms of the rows (A) and (B) of `ℓ = [s_e ≥ t]`, the
/// linearization of `ℓ ⇔ s_e ≥ t` over `s_e` itself: `s_e − t·ℓ ≥ 0` and
/// `width·ℓ − s_e ≥ −(t−1)`, `width = U−t+1`. Bound consistency on them
/// carries a literal's value to the slack's bounds and a bound, the virtual
/// one included, to the literal; a slack left with no value is a conflict.
/// The rows themselves propagate what the literals of row `e` imply, so the
/// forms act only on explicit bounds.
pub(crate) fn linearization(
    e: ConstraintId,
    literal: VarId,
    t: i64,
    width: i64,
) -> Option<[SlackForm; 2]> {
    let form = |c: i64, g: i64, rhs: i64| SlackForm {
        terms: vec![(literal, c)],
        slacks: vec![(e, g)],
        rhs,
        scale: 1,
        explicit_bounds_only: true,
    };
    Some([
        form(t.checked_neg()?, 1, 0),
        form(width, -1, 1i64.checked_sub(t)?),
    ])
}

/// The rows (A) and (B) defining `ℓ = [s_e ≥ t]`, over the variables of row
/// `e` and `ℓ`, for `1 ≤ t ≤ U`. `None` when a number does not fit.
pub(crate) fn defining_rows(
    matrix: &ConstraintMatrix,
    e: ConstraintId,
    literal: VarId,
    t: i64,
    upper: i64,
) -> Option<[DefiningRow; 2]> {
    debug_assert!(
        (1..=upper).contains(&t),
        "a threshold inside the slack's range"
    );
    let b = matrix.rhs(e);
    let mut ge: Vec<(VarId, i64)> = matrix.row(e).collect();
    let mut le = ge
        .iter()
        .map(|&(k, a)| Some((k, a.checked_neg()?)))
        .collect::<Option<Vec<_>>>()?;
    ge.push((literal, t.checked_neg()?));
    le.push((literal, upper.checked_sub(t)?.checked_add(1)?));
    let le_rhs = b.checked_neg()?.checked_sub(t - 1)?;
    Some([
        DefiningRow {
            row: LearnedRow { terms: ge, rhs: b },
            value: false,
        },
        DefiningRow {
            row: LearnedRow {
                terms: le,
                rhs: le_rhs,
            },
            value: true,
        },
    ])
}

/// A literal in the model: its column and the rows (A) and (B) defining it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlackLiteral {
    pub var: VarId,
    pub rows: [ConstraintId; 2],
}

/// The literals a run has added, by slack and threshold.
#[derive(Default)]
pub(crate) struct SlackLiterals {
    by_threshold: HashMap<(ConstraintId, i64), SlackLiteral>,
    /// Each slack's literals, by increasing threshold.
    by_slack: HashMap<ConstraintId, Vec<(i64, SlackLiteral)>>,
    /// The slacks with literals, in the order of their first, so that a pass
    /// over them does not depend on hashing.
    slacks: Vec<ConstraintId>,
    /// For each column, the slack and threshold of the literal it is.
    of_var: Vec<Option<(ConstraintId, i64)>>,
    /// For each literal's row (A) or (B), the slack of the literal.
    parent_of_row: Vec<Option<ConstraintId>>,
}

/// The neighbours of a literal just inserted among its slack's literals: the
/// literal with the next lower threshold and the one with the next higher.
pub(crate) type Neighbours = [Option<(i64, SlackLiteral)>; 2];

impl SlackLiterals {
    /// The literal `[s_e ≥ t]`, if the run has it.
    pub fn get(&self, e: ConstraintId, t: i64) -> Option<SlackLiteral> {
        self.by_threshold.get(&(e, t)).copied()
    }

    /// The slack of the literal that row `c` defines, if `c` is a literal's
    /// row (A) or (B).
    pub fn parent(&self, c: ConstraintId) -> Option<ConstraintId> {
        self.parent_of_row.get(c.0 as usize).copied().flatten()
    }

    /// How many literals lie between row `c` and a slack that is no
    /// literal's row: 0 when `c` defines no literal, 1 for a row (A) or (B) of
    /// a literal on such a slack, 2 one level further. `[s_A ≥ k]`, with
    /// `s_A = s_e − t·ℓ`, is not a threshold on `s_e` when `k < t`, and a
    /// chain of literals each on the last one's row (A) is a union of up to
    /// `2^d` intervals of `s_e` at depth `d`.
    pub fn depth(&self, mut c: ConstraintId) -> usize {
        let mut d = 0;
        while let Some(e) = self.parent(c) {
            d += 1;
            c = e;
        }
        d
    }

    /// The row at the top of `c`'s chain: `c` itself at depth 0.
    pub fn root(&self, mut c: ConstraintId) -> ConstraintId {
        while let Some(e) = self.parent(c) {
            c = e;
        }
        c
    }

    /// Append row `root`, the rows defining the literals on its slack, those
    /// defining the literals on their slacks, and so on, to `out`.
    pub fn family(&self, root: ConstraintId, out: &mut Vec<ConstraintId>) {
        let mut i = out.len();
        out.push(root);
        while i < out.len() {
            let s = out[i];
            i += 1;
            for &(_, l) in self.literals_of(s) {
                out.extend(l.rows);
            }
        }
    }

    /// The slack and threshold of literal `j`; `None` for any other column.
    #[inline]
    pub fn threshold_of(&self, j: VarId) -> Option<(ConstraintId, i64)> {
        self.of_var.get(j.0 as usize).copied().flatten()
    }

    /// Add `literal = [s_e ≥ t]`, new; returns its neighbours on the slack.
    pub fn insert(&mut self, e: ConstraintId, t: i64, literal: SlackLiteral) -> Neighbours {
        let j = literal.var.0 as usize;
        if self.of_var.len() <= j {
            self.of_var.resize(j + 1, None);
        }
        self.of_var[j] = Some((e, t));
        for c in literal.rows {
            let i = c.0 as usize;
            if self.parent_of_row.len() <= i {
                self.parent_of_row.resize(i + 1, None);
            }
            self.parent_of_row[i] = Some(e);
        }
        let previous = self.by_threshold.insert((e, t), literal);
        debug_assert!(previous.is_none(), "a literal is created once");
        let list = self.by_slack.entry(e).or_insert_with(|| {
            self.slacks.push(e);
            Vec::new()
        });
        let at = list.partition_point(|&(s, _)| s < t);
        list.insert(at, (t, literal));
        [
            at.checked_sub(1).map(|k| list[k]),
            list.get(at + 1).copied(),
        ]
    }

    /// Forget literal `var`, whose defining rows were dropped
    /// (`Solver::drop_learned_rows`); nothing when it is not a literal, or
    /// was retired already.
    pub fn retire(&mut self, var: VarId) {
        let Some((e, t)) = self.threshold_of(var) else {
            return;
        };
        self.of_var[var.0 as usize] = None;
        self.by_threshold.remove(&(e, t));
        let Some(list) = self.by_slack.get_mut(&e) else {
            return;
        };
        if let Some(at) = list.iter().position(|&(_, l)| l.var == var) {
            let (_, literal) = list.remove(at);
            for c in literal.rows {
                if let Some(slot) = self.parent_of_row.get_mut(c.0 as usize) {
                    *slot = None;
                }
            }
        }
        if list.is_empty() {
            self.by_slack.remove(&e);
            self.slacks.retain(|&s| s != e);
        }
    }

    /// The literals on the slack of row `e`, by increasing threshold.
    pub fn literals_of(&self, e: ConstraintId) -> &[(i64, SlackLiteral)] {
        self.by_slack.get(&e).map_or(&[], Vec::as_slice)
    }

    /// The slacks with literals, in a fixed order.
    pub fn slacks(&self) -> &[ConstraintId] {
        &self.slacks
    }
}

/// The ordering row `ℓ_t − ℓ_t′ ≥ 0` between two literals of one slack,
/// `lower = (t, ℓ_t)` and `higher = (t′, ℓ_t′)` with `t < t′`: `ℓ_t′ = 1`
/// says `s ≥ t′`, which makes `ℓ_t = 1`. It is the sum of (A) of `ℓ_t′`,
/// `a·x − t′·ℓ_t′ ≥ b`, and (B) of `ℓ_t`, `−a·x + (U−t+1)·ℓ_t ≥ −b − (t−1)`,
/// in which `a·x` cancels, divided by `t′` and saturated. Unit propagation on
/// the two rows does not find it.
pub(crate) fn ordering_row(
    lower: (i64, SlackLiteral),
    higher: (i64, SlackLiteral),
) -> (LearnedRow, Derivation<CutRow>) {
    let ((t, low), (t_high, high)) = (lower, higher);
    debug_assert!(t < t_high, "ordered thresholds");
    let row = LearnedRow {
        terms: vec![(low.var, 1), (high.var, -1)],
        rhs: 0,
    };
    let mut step = DerivationStep::of_row(CutRow::Row(high.rows[0]), false, 1);
    step.extra.push((CutRow::Row(low.rows[1]), false, 1));
    step.pivot = t_high;
    step.saturate = true;
    let derivation = Derivation {
        steps: vec![step],
        ..Derivation::default()
    };
    (row, derivation)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two forms hold exactly where `ℓ = [s ≥ t]`, for every value of the
    /// slack: no more (each would be redundant) and no less (each is valid).
    #[test]
    fn linearization_states_the_equivalence() {
        let (e, l) = (ConstraintId(0), VarId(0));
        for upper in 1..=6i64 {
            for t in 1..=upper {
                let forms = linearization(e, l, t, upper - t + 1).unwrap();
                for s in 0..=upper {
                    for value in [0, 1] {
                        let holds = forms
                            .iter()
                            .all(|f| f.terms[0].1 * value + f.slacks[0].1 * s >= f.rhs);
                        assert_eq!(holds, (value == 1) == (s >= t), "U={upper} t={t} s={s}");
                    }
                }
                assert!(forms.iter().all(|f| f.explicit_bounds_only && f.scale == 1));
            }
        }
    }

    /// The ordering row between two literals of one slack is (A) of the
    /// higher plus (B) of the lower, divided by the higher threshold and
    /// saturated.
    #[test]
    fn the_ordering_row_cites_the_two_defining_rows() {
        let (low, high) = (
            SlackLiteral {
                var: VarId(5),
                rows: [ConstraintId(1), ConstraintId(2)],
            },
            SlackLiteral {
                var: VarId(6),
                rows: [ConstraintId(3), ConstraintId(4)],
            },
        );
        let (row, derivation) = ordering_row((2, low), (5, high));
        assert_eq!(row.terms, vec![(low.var, 1), (high.var, -1)]);
        assert_eq!(row.rhs, 0);
        let step = &derivation.steps[0];
        assert_eq!(step.row, CutRow::Row(high.rows[0]));
        assert_eq!(step.extra, vec![(CutRow::Row(low.rows[1]), false, 1)]);
        assert_eq!((step.pivot, step.saturate), (5, true));
    }
}
