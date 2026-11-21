//! `--test-columns` (*Tooling*, [`PropagationOptions::test_columns`]): a
//! test of the columns a run can add (docs/NOTEBOOK.md, "The slack-variables
//! plan, closed", stage V0). After a learned row, it adds the literal `ℓ = [s_e ≥ t]` on the slack
//! of the conflicting model row `e`, `t = ⌈U/2⌉`, with its two defining rows;
//! nothing uses them.
//!
//! [`PropagationOptions::test_columns`]: super::options::PropagationOptions

use crate::model::{ConstraintId, VarId};
use crate::slack_literals::{DefiningRow, defining_rows};
use crate::sparse::ConstraintMatrix;

/// Decides when the hook adds a column, and what it defines.
pub(super) struct TestColumns {
    limit: u32,
    added: u32,
}

impl TestColumns {
    pub fn new(limit: u32) -> Self {
        Self { limit, added: 0 }
    }

    /// The definition of the column `literal` to add for conflicting row
    /// `e`, if one is due: `e` is an inequality of the model (`e <
    /// model_rows`) whose slack ranges over `[0, U]`, `U ≥ 1`, and every
    /// number fits (see [`defining_rows`]).
    pub fn column_for(
        &mut self,
        matrix: &ConstraintMatrix,
        e: ConstraintId,
        model_rows: usize,
        literal: VarId,
    ) -> Option<[DefiningRow; 2]> {
        if self.added >= self.limit || e.0 as usize >= model_rows || matrix.is_equality(e) {
            return None;
        }
        let max = matrix
            .row(e)
            .try_fold(0i64, |sum, (_, a)| sum.checked_add(a.max(0)))?;
        let u = max.checked_sub(matrix.rhs(e))?;
        if u < 1 {
            return None;
        }
        let rows = defining_rows(matrix, e, literal, u / 2 + u % 2, u)?;
        self.added += 1;
        Some(rows)
    }
}
