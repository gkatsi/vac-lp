//! `--test-columns` (*Tooling*, [`PropagationOptions::test_columns`]): a
//! test of the columns a run can add (docs/SLACK_VARIABLES_PLAN.md, stage
//! V0). After a learned row, it adds the literal `ℓ = [s_e ≥ t]` on the slack
//! of the conflicting model row `e`, `t = ⌈U/2⌉`, with its two defining rows;
//! nothing uses them.
//!
//! [`PropagationOptions::test_columns`]: super::options::PropagationOptions

use crate::model::{ConstraintId, VarId};
use crate::sparse::ConstraintMatrix;

/// One side of a column's definition: `terms + coefficient·ℓ ≥ rhs`, which
/// holds at `ℓ = value`.
pub(super) struct DefiningRow {
    pub terms: Vec<(VarId, i64)>,
    pub coefficient: i64,
    pub rhs: i64,
    pub value: bool,
}

/// Decides when the hook adds a column, and what it defines.
pub(super) struct TestColumns {
    limit: u32,
    added: u32,
}

impl TestColumns {
    pub fn new(limit: u32) -> Self {
        Self { limit, added: 0 }
    }

    /// The definition of the column to add for conflicting row `e`, if one
    /// is due: `e` is an inequality of the model (`e < model_rows`) whose
    /// slack ranges over `[0, U]`, `U ≥ 1`, and every number fits.
    /// `a·x − t·ℓ ≥ b` holds at `ℓ = 0` and `−a·x + (U−t+1)·ℓ ≥ −b − (t−1)`
    /// at `ℓ = 1`.
    pub fn column_for(
        &mut self,
        matrix: &ConstraintMatrix,
        e: ConstraintId,
        model_rows: usize,
    ) -> Option<[DefiningRow; 2]> {
        if self.added >= self.limit || e.0 as usize >= model_rows || matrix.is_equality(e) {
            return None;
        }
        let b = matrix.rhs(e);
        let max = matrix
            .row(e)
            .try_fold(0i64, |sum, (_, a)| sum.checked_add(a.max(0)))?;
        let u = max.checked_sub(b)?;
        if u < 1 {
            return None;
        }
        let t = u / 2 + u % 2;
        let ge: Vec<(VarId, i64)> = matrix.row(e).collect();
        let le = ge
            .iter()
            .map(|&(k, a)| Some((k, a.checked_neg()?)))
            .collect::<Option<Vec<_>>>()?;
        let le_coefficient = u.checked_sub(t)?.checked_add(1)?;
        let le_rhs = b.checked_neg()?.checked_sub(t.checked_sub(1)?)?;
        self.added += 1;
        Some([
            DefiningRow {
                terms: ge,
                coefficient: -t,
                rhs: b,
                value: false,
            },
            DefiningRow {
                terms: le,
                coefficient: le_coefficient,
                rhs: le_rhs,
                value: true,
            },
        ])
    }
}
