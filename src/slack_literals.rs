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

use crate::cuts::{CutRow, Derivation, DerivationStep, LearnedRow};
use crate::model::{ConstraintId, VarId};
use crate::reduced_costs::ReducedCosts;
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
    /// The literal on each slack that carries part of its row's multiplier
    /// ([`Self::reprice`]), with its threshold: at most one per slack.
    priced: HashMap<ConstraintId, (SlackLiteral, i64)>,
    /// Scratch: the multipliers of a slack's rows (A) before a repricing.
    before: Vec<ActiveScalar>,
    /// For each row, the slack whose literals it bears on: the slack's own
    /// row and its literals' rows (A) and (B).
    slack_of_row: Vec<Option<ConstraintId>>,
    /// For each literal's row (A) or (B), the slack of the literal; for a
    /// learned row that joined a chain ([`Self::adopt`]), the slack it joined
    /// under.
    parent_of_row: Vec<Option<ConstraintId>>,
    /// The learned rows that joined a chain, by the slack they joined under.
    adopted: HashMap<ConstraintId, Vec<ConstraintId>>,
    /// Scratch: the slacks a step touched ([`Self::touched`]).
    touched: Vec<ConstraintId>,
    /// Whether [`Self::reprice`] does nothing
    /// ([`PropagationOptions::slack_literal_pricing`](crate::vac::options::PropagationOptions::slack_literal_pricing) off).
    unpriced: bool,
}

/// The neighbours of a literal just inserted among its slack's literals: the
/// literal with the next lower threshold and the one with the next higher.
pub(crate) type Neighbours = [Option<(i64, SlackLiteral)>; 2];

/// What [`SlackLiterals::reprice`] did on one slack.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Repricing {
    /// Whether any multiplier moved.
    pub changed: bool,
    /// The literal priced now, with its threshold.
    pub priced: Option<(SlackLiteral, i64)>,
}

impl SlackLiterals {
    /// Price the literals or not
    /// ([`PropagationOptions::slack_literal_pricing`](crate::vac::options::PropagationOptions::slack_literal_pricing)).
    pub fn set_pricing(&mut self, pricing: bool) {
        self.unpriced = !pricing;
    }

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

    /// Learned row `c` joins the chain under slack `parent`, at the depth of
    /// a row (A) or (B) of a literal on it
    /// ([`PropagationOptions::chains_through_learning`](crate::vac::options::PropagationOptions::chains_through_learning)).
    pub fn adopt(&mut self, c: ConstraintId, parent: ConstraintId) {
        let i = c.0 as usize;
        if self.parent_of_row.len() <= i {
            self.parent_of_row.resize(i + 1, None);
        }
        self.parent_of_row[i] = Some(parent);
        self.adopted.entry(parent).or_default().push(c);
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
            if let Some(rows) = self.adopted.get(&s) {
                out.extend(rows);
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
        for c in [e, literal.rows[0], literal.rows[1]] {
            let i = c.0 as usize;
            if self.slack_of_row.len() <= i {
                self.slack_of_row.resize(i + 1, None);
            }
            self.slack_of_row[i] = Some(e);
        }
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

    /// The slacks with literals whose multipliers or reduced costs a step
    /// that changed `rows` and `vars` may have moved, each once, in the
    /// order found.
    pub fn touched(&mut self, rows: &[ConstraintId], vars: &[VarId]) -> &[ConstraintId] {
        self.touched.clear();
        let of_row = rows
            .iter()
            .filter_map(|c| self.slack_of_row.get(c.0 as usize).copied().flatten());
        let of_var = vars
            .iter()
            .filter_map(|j| self.of_var.get(j.0 as usize).copied().flatten())
            .map(|(e, _)| e);
        for e in of_row.chain(of_var) {
            // Few slacks have literals: a scan beats a stamp.
            if !self.touched.contains(&e) {
                self.touched.push(e);
            }
        }
        &self.touched
    }

    /// Whether the slack of row `e` can reach its priced literal's threshold
    /// under θ: `t·c < θ` for its whole cost `c = p_e + min(μ_A, rc1(ℓ)/t)`.
    /// The literal is then no longer the lowest the slack cannot reach, and
    /// gives its multiplier back.
    pub fn priced_reachable(
        &self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        e: ConstraintId,
    ) -> bool {
        let Some((l, t)) = self.priced(e) else {
            return false;
        };
        let zero = ActiveScalar::zero();
        let mu = rc.rc_slack(l.rows[0]).max(zero);
        let back = match mu.checked_mul_int(t) {
            Some(through_a) if rc.rc1(l.var) >= through_a => Some(mu),
            _ => rc
                .rc1(l.var)
                .max(zero)
                .checked_div_toward_zero(ActiveScalar::from(t), PRICE_BITS),
        };
        match back.and_then(|g| rc.rc_slack(e).max(zero).checked_add(g)) {
            Some(c) => c.cmp_scaled(t, theta, 1) == Ordering::Less,
            None => false,
        }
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
        if self.priced.get(&e).is_some_and(|&(l, _)| l.var == var) {
            self.priced.remove(&e);
        }
        let Some(list) = self.by_slack.get_mut(&e) else {
            return;
        };
        if let Some(at) = list.iter().position(|&(_, l)| l.var == var) {
            let (_, literal) = list.remove(at);
            for c in literal.rows {
                if let Some(slot) = self.slack_of_row.get_mut(c.0 as usize) {
                    *slot = None;
                }
                if let Some(slot) = self.parent_of_row.get_mut(c.0 as usize) {
                    *slot = None;
                }
            }
        }
        if list.is_empty() {
            self.by_slack.remove(&e);
            self.slacks.retain(|&s| s != e);
            if let Some(slot) = self.slack_of_row.get_mut(e.0 as usize) {
                *slot = None;
            }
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

    /// The priced literal on the slack of row `e`, if any.
    pub fn priced(&self, e: ConstraintId) -> Option<(SlackLiteral, i64)> {
        self.priced.get(&e).copied()
    }

    /// Give the multiplier of the priced literal on the slack of row `e`
    /// back to row `e`, as far as the literal's reduced cost allows, then
    /// price the lowest literal `ℓ_t` with `t·p_e ≥ θ`
    /// (docs/SLACK_VARIABLES_PLAN.md, "Pricing the literal"): it is the
    /// lowest threshold the slack cannot reach under θ, with `p_e` the whole
    /// multiplier moved back. A higher literal is false through the ordering
    /// rows, and a lower one is reachable and stays open. If `ℓ_t` is fixed to
    /// 1 (`fixed`), no literal is priced: a share of a step's weight on it
    /// would only cost gain. The bound does not change.
    pub fn reprice(
        &mut self,
        rc: &mut ReducedCosts,
        theta: ActiveScalar,
        e: ConstraintId,
        fixed: &[Option<bool>],
    ) -> Repricing {
        if self.unpriced {
            return Repricing::default();
        }
        let before = rc.rc_slack(e);
        let old = self.priced.remove(&e);
        let Some(list) = self.by_slack.get(&e) else {
            return Repricing::default();
        };
        self.before.clear();
        self.before
            .extend(list.iter().map(|&(_, l)| rc.rc_slack(l.rows[0])));
        // Every literal of the slack, not only the one priced: a dual solution
        // restored from before the last repricing may hold multipliers on others.
        for &(t, literal) in list {
            give_back(rc, e, literal, t);
        }
        let p = rc.rc_slack(e);
        let target = (p > ActiveScalar::zero())
            .then(|| {
                list.iter()
                    .find(|&&(t, _)| p.cmp_scaled(t, theta, 1) != Ordering::Less)
                    .copied()
            })
            .flatten()
            .filter(|&(_, l)| fixed.get(l.var.0 as usize) != Some(&Some(true)));
        let mut priced = None;
        if let Some((t, literal)) = target
            && price(rc, theta, e, literal, t).is_some()
        {
            self.priced.insert(e, (literal, t));
            priced = Some((literal, t));
        }
        let same = old.map(|(l, _)| l.var) == priced.map(|(l, _)| l.var)
            && rc.rc_slack(e) == before
            && list
                .iter()
                .zip(&self.before)
                .all(|(&(_, l), &mu)| rc.rc_slack(l.rows[0]) == mu);
        Repricing {
            changed: !same,
            priced,
        }
    }
}

/// Move back to row `e` the multiplier of `literal`'s row (A), as much of it
/// as `ℓ`'s reduced cost pays for: `min(μ_A, rc1(ℓ)/t)`, rounded down, so that
/// `rc1(ℓ)` stays nonnegative. Nothing moves when a number does not fit.
fn give_back(rc: &mut ReducedCosts, e: ConstraintId, literal: SlackLiteral, t: i64) {
    let zero = ActiveScalar::zero();
    let defining = literal.rows[0];
    let (mu, cost) = (rc.rc_slack(defining), rc.rc1(literal.var));
    if mu <= zero || cost <= zero {
        return;
    }
    let g = match mu.checked_mul_int(t) {
        Some(through_a) if cost >= through_a => Some(mu),
        _ => cost.checked_div_toward_zero(ActiveScalar::from(t), PRICE_BITS),
    };
    let Some(g) = g.filter(|&g| g > zero) else {
        return;
    };
    let moved = (|| {
        let new_p = rc.rc_slack(e).checked_add(g)?;
        let new_mu = mu.checked_sub(g)?;
        let new_s = rc
            .rc_signed(literal.var)
            .checked_add(g.checked_mul_int(t)?)?;
        Some((new_p, new_mu, new_s))
    })();
    if let Some((new_p, new_mu, new_s)) = moved {
        rc.set_rc_slack(e, new_p);
        rc.set_rc_slack(defining, new_mu);
        rc.set_signed(literal.var, new_s);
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
    // A literal that rows over it have made cost something at 0 is not
    // priced: the move would lower that cost, which is in the bound, and so
    // change the bound, which a repricing must not.
    if p <= zero || t <= 0 || rc.rc0(literal.var) > zero {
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

    /// The lowest literal the slack cannot reach under θ carries the price;
    /// when θ is lowered, a lower literal becomes that one and takes it.
    #[test]
    fn lowering_theta_moves_the_price_to_a_lower_literal() {
        let mut rc = ReducedCosts::new(&[0, 0, 0], 5);
        let e = ConstraintId(0);
        rc.set_rc_slack(e, ar(1, 4));
        let (four, eight) = (
            SlackLiteral {
                var: VarId(1),
                rows: [ConstraintId(1), ConstraintId(2)],
            },
            SlackLiteral {
                var: VarId(2),
                rows: [ConstraintId(3), ConstraintId(4)],
            },
        );
        let mut registry = SlackLiterals::default();
        assert!(matches!(registry.insert(e, 8, eight), [None, None]));
        // θ = 2: four units cost 1, eight cost 2.
        let at_two = registry.reprice(&mut rc, a(2), e, &[]);
        assert!(at_two.changed);
        assert_eq!(at_two.priced.map(|(l, t)| (l.var, t)), Some((eight.var, 8)));
        assert!(rc.rc1(eight.var) >= a(2));
        let neighbours = registry.insert(e, 4, four);
        assert!(matches!(neighbours, [None, Some((8, l))] if l == eight));
        // θ = 1: four units reach it, so `[s ≥ 4]` is the lowest unreachable.
        let at_one = registry.reprice(&mut rc, a(1), e, &[]);
        assert!(at_one.changed);
        assert_eq!(at_one.priced.map(|(l, t)| (l.var, t)), Some((four.var, 4)));
        assert!(rc.rc1(four.var) >= a(1));
        assert_eq!(rc.rc1(eight.var), a(0), "the price was given back");
        let total = [e, ConstraintId(1), ConstraintId(3)]
            .iter()
            .try_fold(a(0), |sum, &c| sum.checked_add(rc.rc_slack(c)));
        assert_eq!(total, Some(ar(1, 4)), "multipliers only moved");
        assert!(
            !registry.reprice(&mut rc, a(1), e, &[]).changed,
            "a fixpoint"
        );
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
