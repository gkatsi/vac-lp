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

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::cuts::LearnedRow;
use crate::model::{ConstraintId, VarId};
use crate::reduced_costs::ReducedCosts;
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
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
    /// The literal on each slack that carries part of its row's multiplier
    /// ([`price`]), with its threshold: at most one per slack.
    priced: HashMap<ConstraintId, (SlackLiteral, i64)>,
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

    /// The priced literal on the slack of row `e`, if any.
    pub fn priced(&self, e: ConstraintId) -> Option<(SlackLiteral, i64)> {
        self.priced.get(&e).copied()
    }

    pub fn set_priced(&mut self, e: ConstraintId, literal: SlackLiteral, t: i64) {
        self.priced.insert(e, (literal, t));
    }
}

/// Significant bits of `θ/t` when the backend cannot hold it.
const PRICE_BITS: u32 = 40;

/// Price the literal `ℓ = [s_e ≥ t]` (docs/SLACK_VARIABLES_PLAN.md, "Pricing
/// the literal"): move `λ = min(p_e, θ/t)` of row `e`'s multiplier `p_e` to
/// the literal's row (A) `a·x − t·ℓ ≥ b`, which has the same terms over `x`
/// and the same right-hand side, so that only `ℓ`'s reduced cost changes: by
/// `t·λ ≥ θ`, the cost of `ℓ = 1`, which makes it virtually false at `θ`. The
/// bound does not change. `θ/t` is rounded up, so that the cost reaches `θ`;
/// `λ = p_e` reaches it too when `t ≥ ⌈θ/p_e⌉`, as for a literal created at
/// `e`'s allowance plus one. Returns `λ`, or `None` when nothing moved.
pub(crate) fn price(
    rc: &mut ReducedCosts,
    theta: ActiveScalar,
    e: ConstraintId,
    literal: SlackLiteral,
    t: i64,
) -> Option<ActiveScalar> {
    let zero = ActiveScalar::zero();
    let p = rc.rc_slack(e);
    if p <= zero || t <= 0 {
        return None;
    }
    let lambda = theta.checked_div_away_from_zero(ActiveScalar::from(t), PRICE_BITS)?;
    debug_assert_ne!(
        lambda.cmp_scaled(t, theta, 1),
        Ordering::Less,
        "t·λ reaches θ"
    );
    let lambda = lambda.min(p);
    let defining = literal.rows[0];
    let new_p = p.checked_sub(lambda)?;
    let new_mu = rc.rc_slack(defining).checked_add(lambda)?;
    let new_s = rc
        .rc_signed(literal.var)
        .checked_sub(lambda.checked_mul_int(t)?)?;
    rc.set_rc_slack(e, new_p);
    rc.set_rc_slack(defining, new_mu);
    rc.set_signed(literal.var, new_s);
    Some(lambda)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar::{a, ar};

    /// `θ/t` is not dyadic for `t = 3`; the price is rounded up on the
    /// quotient's own grid, so that `t·λ` reaches θ.
    #[test]
    fn the_price_reaches_theta() {
        let mut rc = ReducedCosts::new(&[0, 0], 2);
        let (e, defining) = (ConstraintId(0), ConstraintId(1));
        rc.set_rc_slack(e, ar(3, 8));
        let literal = SlackLiteral {
            var: VarId(1),
            rows: [defining, ConstraintId(1)],
        };
        let lambda = price(&mut rc, a(1), e, literal, 3).expect("a price");
        assert_ne!(lambda.cmp_scaled(3, a(1), 1), Ordering::Less);
        assert!(lambda <= ar(3, 8));
        assert!(rc.rc1(VarId(1)) >= a(1), "the literal is virtually false");
        assert_eq!(
            rc.rc_slack(e).checked_add(rc.rc_slack(defining)),
            Some(ar(3, 8))
        );
    }
}
