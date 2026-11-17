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

use crate::cuts::LearnedRow;
use crate::model::{ConstraintId, VarId};
use crate::sparse::ConstraintMatrix;

/// One side of a literal's definition, and the value of the literal at
/// which it holds whatever `x` is: (A) at 0, (B) at 1.
#[derive(Clone, Debug)]
pub(crate) struct DefiningRow {
    pub row: LearnedRow,
    pub value: bool,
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
    /// For each column, the slack and threshold of the literal it is.
    of_var: Vec<Option<(ConstraintId, i64)>>,
}

impl SlackLiterals {
    /// The literal `[s_e ≥ t]`, if the run has it.
    pub fn get(&self, e: ConstraintId, t: i64) -> Option<SlackLiteral> {
        self.by_threshold.get(&(e, t)).copied()
    }

    /// The slack and threshold of literal `j`; `None` for any other column.
    #[inline]
    pub fn threshold_of(&self, j: VarId) -> Option<(ConstraintId, i64)> {
        self.of_var.get(j.0 as usize).copied().flatten()
    }

    pub fn insert(&mut self, e: ConstraintId, t: i64, literal: SlackLiteral) {
        let j = literal.var.0 as usize;
        if self.of_var.len() <= j {
            self.of_var.resize(j + 1, None);
        }
        self.of_var[j] = Some((e, t));
        self.by_threshold.insert((e, t), literal);
    }
}
