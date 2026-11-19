//! Conflict analysis and direction computation (§2.4).
//!
//! Extracts an improving direction from a conflicting constraint via
//! CDCL-style backward trail traversal and reason resolution.

#[allow(unused_imports)]
use crate::charge_span;
use crate::cuts::CutBuffers;
use crate::ept::{DirectionVars, EptBuffers, SweepBuffers, SweepEnd, structural_step};
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
use crate::propagator::Propagators;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{
        CA_BETA, CA_MARK_ALPHA, CA_RESET_ALPHA, CA_RHS_GATE_ALPHA, CA_SEED_ALPHA,
        CA_TRAIL_SCAN_ALPHA, RESOLUTION_ALPHA, RESOLUTION_BETA,
    },
};
use crate::trail::{Entry, PropagationKind, Reason, Trail};

const NO_INTRODUCER: u32 = u32::MAX;

/// Significant bits of a resolution multiplier the backend cannot hold exactly
/// (see the resolution step).
const LAMBDA_BITS: u32 = 24;

/// Dense direction representation (§4.6).
///
/// Stores `Σ_j c_j × x_j + Σ_i d_i × s_i = R`. Uses dirty lists so the
/// dense arrays can be reset in O(dirty) rather than O(all) time.
#[derive(Clone)]
pub struct Direction {
    /// Dense coefficient array indexed by VarId.
    coeff: Vec<ActiveScalar>,
    /// Dense slack coefficient array indexed by ConstraintId.
    slack_coeff: Vec<ActiveScalar>,
    /// Dense equality resolution weight indexed by ConstraintId.
    eq_weight: Vec<ActiveScalar>,
    /// Right-hand side.
    pub rhs: ActiveScalar,
    /// Variables with non-zero (or recently non-zero) coeff.
    dirty_vars: Vec<VarId>,
    /// Membership flag for `dirty_vars`, keeping it duplicate-free: set the
    /// first time a variable is pushed, cleared on `reset`. A variable whose
    /// coefficient is cancelled to zero and later re-introduced during the same
    /// analysis must not be pushed a second time — otherwise summing consumers
    /// (e.g. the fixed-variable RHS fold) would count it twice.
    in_dirty: Vec<bool>,
    /// Constraints with non-zero (or recently non-zero) slack_coeff.
    dirty_slacks: Vec<ConstraintId>,
    /// Equality constraints with non-zero (or recently non-zero) eq_weight.
    dirty_eq_weights: Vec<ConstraintId>,
    /// Constraint that first introduced each currently-active variable into the
    /// direction during this conflict analysis.
    introduced_by: Vec<u32>,
    /// Live counts of genuinely non-zero entries, maintained by every writer
    /// below. The dirty lists keep entries that cancellation has since driven
    /// back to zero, so a count of the *active* support previously meant
    /// re-scanning all three lists. Every writer already branches on the
    /// zero/non-zero transition, so maintaining these costs one increment
    /// inside an existing branch and removes the scans entirely.
    nonzero_vars: usize,
    nonzero_slacks: usize,
    nonzero_eq_weights: usize,
}

const NO_SPLIT: u32 = u32::MAX;

/// A row `i` whose slack has a priced literal `ℓ = [s_i ≥ t]`
/// (docs/SLACK_VARIABLES_PLAN.md, "Pricing the literal"). Part of row `i`'s
/// multiplier sits on the literal's defining row (A) `a_i·x − t·ℓ ≥ b_i`,
/// which has the same terms over `x` and the same right-hand side. A
/// candidate direction that takes row `i`'s multiplier down shares that
/// weight between the two rows in proportion to what each can give,
/// `alpha` of it on (A), so that the step may take both down together, as far
/// as it could take row `i`'s before the literal was priced. The share on (A)
/// puts `t` times its weight on `ℓ`, whose reduced cost pays for it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Split {
    pub row: ConstraintId,
    pub defining: ConstraintId,
    pub var: VarId,
    pub t: i64,
    /// `E / (E + p_i)` for `E = min(μ_A, rc1(ℓ)/t)`, rounded toward zero; 0
    /// when not computed.
    pub alpha: ActiveScalar,
}

/// Significant bits of a split's share (see [`Split`]).
const SPLIT_BITS: u32 = 30;

/// The rows whose slack has a priced literal, and the shares applied to the
/// candidate being scored. Kept apart from [`Direction`], which is swapped
/// with the snapshot.
#[derive(Default)]
pub(crate) struct Splits {
    /// By row: an index into `splits`, or [`NO_SPLIT`].
    split_of: Vec<u32>,
    /// By increasing row. A literal's defining row comes after the row of its
    /// slack, so a row that is another split's defining row is shared after
    /// it, with the weight that split moved onto it: otherwise that weight
    /// would fall on the row's multiplier alone and shorten the step.
    splits: Vec<Split>,
    /// The shares moved by the last [`Self::apply`]: split index and weight.
    applied: Vec<(u32, ActiveScalar)>,
    /// Splits visited since the count was last taken.
    pub(crate) visited: u64,
}

impl Splits {
    /// Share the weights a candidate puts on `split.row` with its literal's
    /// defining row from now on. Its share is set by [`Self::refresh`].
    pub(crate) fn add(&mut self, split: Split) {
        let i = split.row.0 as usize;
        if self.split_of.len() <= i {
            self.split_of.resize(i + 1, NO_SPLIT);
        }
        debug_assert_eq!(self.split_of[i], NO_SPLIT, "one priced literal per slack");
        let at = self.splits.partition_point(|s| s.row < split.row);
        self.splits.insert(
            at,
            Split {
                alpha: ActiveScalar::zero(),
                ..split
            },
        );
        self.index_from(at);
    }

    /// Record the positions of the splits from `at` on.
    fn index_from(&mut self, at: usize) {
        for (k, split) in self.splits.iter().enumerate().skip(at) {
            self.split_of[split.row.0 as usize] = k as u32;
        }
    }

    /// Share row `row`'s weights with the defining row of the literal priced
    /// on its slack now, `(defining, var, t)`, in place of the one before;
    /// with `None`, with none.
    pub(crate) fn set(&mut self, row: ConstraintId, priced: Option<(ConstraintId, VarId, i64)>) {
        let i = row.0 as usize;
        match (
            self.split_of.get(i).copied().filter(|&k| k != NO_SPLIT),
            priced,
        ) {
            (Some(k), Some((defining, var, t))) => {
                self.splits[k as usize] = Split {
                    row,
                    defining,
                    var,
                    t,
                    alpha: ActiveScalar::zero(),
                };
            }
            (Some(k), None) => {
                self.splits.remove(k as usize);
                self.split_of[i] = NO_SPLIT;
                self.index_from(k as usize);
            }
            (None, Some((defining, var, t))) => self.add(Split {
                row,
                defining,
                var,
                t,
                alpha: ActiveScalar::zero(),
            }),
            (None, None) => {}
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.splits.is_empty()
    }

    /// Append the rows whose priced literal `fixed` has at 1. What such a
    /// literal receives is lost from a step's gain, so its slack is priced
    /// again. Returns the number of splits read.
    pub(crate) fn fixed_true_rows(
        &self,
        fixed: &[Option<bool>],
        out: &mut Vec<ConstraintId>,
    ) -> u64 {
        out.extend(
            self.splits
                .iter()
                .filter(|s| fixed.get(s.var.0 as usize) == Some(&Some(true)))
                .map(|s| s.row),
        );
        self.splits.len() as u64
    }

    /// Set each split's share from the reduced costs as they stand, before an
    /// analysis. Returns the number of splits.
    pub(crate) fn refresh(&mut self, rc: &ReducedCosts) -> u64 {
        let zero = ActiveScalar::zero();
        for split in &mut self.splits {
            let p = rc.rc_slack(split.row).max(zero);
            let (mu, literal) = (rc.rc_slack(split.defining), rc.rc1(split.var));
            // A defining row blocked after a step through it failed to round
            // takes no share, or the next analysis would repeat that step.
            split.alpha = if mu <= zero || literal <= zero || rc.blocked_constraint(split.defining)
            {
                zero
            } else if p == zero {
                // All of it, whatever the capacity: no division to fail.
                ActiveScalar::from(1)
            } else {
                // `E = min(μ_A, rc1(ℓ)/t)`. A share that cannot be formed is
                // 0, which leaves the step its cap `p_i/w` on row `i`.
                let capacity = match mu.checked_mul_int(split.t) {
                    Some(through_a) if literal >= through_a => Some(mu),
                    _ => literal.checked_div_toward_zero(ActiveScalar::from(split.t), SPLIT_BITS),
                };
                capacity
                    .filter(|&e| e > zero)
                    .and_then(|e| {
                        e.checked_add(p)
                            .and_then(|sum| e.checked_div_toward_zero(sum, SPLIT_BITS))
                    })
                    .unwrap_or(zero)
            };
        }
        self.splits.len() as u64
    }

    /// Move each split's share of the weight `dir` puts on its row, where
    /// that weight takes the row's multiplier down (`d_i > 0`), to the
    /// literal's defining row. [`Self::undo`] moves it back.
    pub(crate) fn apply(&mut self, dir: &mut Direction) -> Result<(), crate::rational::Overflow> {
        let overflow = crate::rational::Overflow;
        let zero = ActiveScalar::zero();
        self.applied.clear();
        self.visited += self.splits.len() as u64;
        for (k, split) in self.splits.iter().enumerate() {
            let d = dir.slack_coeff(split.row);
            if split.alpha == zero || d <= zero {
                continue;
            }
            let shared = split.alpha.checked_mul_narrow(d).ok_or(overflow)?;
            if shared == zero {
                continue;
            }
            Self::shift(dir, split, shared)?;
            self.applied.push((k as u32, shared));
        }
        Ok(())
    }

    /// Check the last [`Self::apply`] against the step it stands for: the
    /// shared direction `dir` gains at least what the unshared one gains with
    /// each multiplier moved back from (A) to row `i`, its capacity
    /// `E = min(μ_A, rc1(ℓ)/t)` (docs/SLACK_VARIABLES_PLAN.md, "Analysis of
    /// that bound"). The gain is the quantity kept: where `ℓ`'s reduced cost
    /// runs out, the shared step can end earlier and gain as much.
    #[cfg(debug_assertions)]
    pub(crate) fn assert_shares_lose_no_gain(
        &self,
        dir: &Direction,
        rc: &ReducedCosts,
        rc_fixed_set: &[Option<bool>],
    ) {
        if self.applied.is_empty() {
            return;
        }
        let mut back = dir.clone();
        let (mut rows, mut vars) = (Vec::new(), Vec::new());
        // The share is rounded toward zero, which shortens row `i`'s cap by
        // up to this much of its weight.
        const ROUNDING: f64 = 1.0 / (1u64 << 28) as f64;
        let mut limit = f64::INFINITY;
        for &(k, shared) in self.applied.iter().rev() {
            let split = &self.splits[k as usize];
            Self::shift(&mut back, split, ActiveScalar::zero() - shared)
                .expect("undoing a share that was applied");
            let p = rc.rc_slack(split.row).to_f64().max(0.0);
            let t = split.t as f64;
            let capacity = rc
                .rc_slack(split.defining)
                .to_f64()
                .min(rc.rc1(split.var).to_f64() / t);
            rows.push((split.row, capacity));
            rows.push((split.defining, -capacity));
            vars.push((split.var, t * capacity));
            if p > 0.0 {
                // The weight the share was taken from, shares moved onto
                // this row included.
                let w = dir.slack_coeff(split.row).to_f64() + shared.to_f64();
                limit = limit.min(p / (w * (p / (capacity + p)) + w * ROUNDING));
            }
        }
        let shared = best_gain(dir, rc, rc_fixed_set, &[], &[], f64::INFINITY);
        let moved = best_gain(&back, rc, rc_fixed_set, &rows, &vars, limit);
        debug_assert!(
            shared >= moved - 1e-9 * (1.0 + moved.abs()),
            "a shared step gains {shared}, the step with the multipliers moved back {moved}"
        );
    }

    /// Undo the last [`Self::apply`].
    pub(crate) fn undo(&mut self, dir: &mut Direction) -> Result<(), crate::rational::Overflow> {
        let overflow = crate::rational::Overflow;
        for &(k, shared) in self.applied.iter().rev() {
            let split = &self.splits[k as usize];
            Self::shift(
                dir,
                split,
                ActiveScalar::zero().checked_sub(shared).ok_or(overflow)?,
            )?;
        }
        self.applied.clear();
        Ok(())
    }

    /// Move the weight `shared` from `split.row` to its defining row: the
    /// weight `−shared` on (A) puts `t·shared` on `ℓ`.
    fn shift(
        dir: &mut Direction,
        split: &Split,
        shared: ActiveScalar,
    ) -> Result<(), crate::rational::Overflow> {
        let overflow = crate::rational::Overflow;
        let on_var = shared.checked_mul_int(split.t).ok_or(overflow)?;
        let j = split.var;
        let coeff = dir.coeff(j).checked_add_narrow(on_var).ok_or(overflow)?;
        dir.add_slack_coeff(
            split.row,
            ActiveScalar::zero().checked_sub(shared).ok_or(overflow)?,
        )?;
        dir.add_slack_coeff(split.defining, shared)?;
        dir.set_coeff_with_source(j, coeff, Some(split.defining));
        Ok(())
    }
}

/// The most `dir` can gain, its piecewise-linear gain maximized up to `limit`
/// and its rows' caps, with `rows` added to those rows' multipliers and `vars`
/// to those columns' signed reduced costs. For debug assertions.
#[cfg(debug_assertions)]
fn best_gain(
    dir: &Direction,
    rc: &ReducedCosts,
    rc_fixed_set: &[Option<bool>],
    rows: &[(ConstraintId, f64)],
    vars: &[(VarId, f64)],
    limit: f64,
) -> f64 {
    let mut cap = limit;
    for &i in dir.dirty_slacks() {
        let d = dir.slack_coeff(i).to_f64();
        if d > 0.0 {
            let moved: f64 = rows.iter().filter(|r| r.0 == i).map(|r| r.1).sum();
            cap = cap.min(((rc.rc_slack(i).to_f64() + moved) / d).max(0.0));
        }
    }
    let mut slope = dir.rhs.to_f64();
    let mut breakpoints = Vec::new();
    for &j in dir.dirty_vars() {
        let c = dir.coeff(j).to_f64();
        if c == 0.0 {
            continue;
        }
        match rc_fixed_set.get(j.0 as usize).copied().flatten() {
            Some(true) => slope -= c,
            Some(false) => {}
            None => {
                let moved: f64 = vars.iter().filter(|v| v.0 == j).map(|v| v.1).sum();
                let s = rc.rc_signed(j).to_f64() + moved;
                let budget = if c > 0.0 {
                    (-s).max(0.0)
                } else {
                    slope -= c;
                    s.max(0.0)
                };
                breakpoints.push((budget / c.abs(), c.abs()));
            }
        }
    }
    breakpoints.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut k, mut gain) = (0.0, 0.0);
    for (at, drop) in breakpoints {
        if slope <= 0.0 || k >= cap {
            return gain;
        }
        let next = at.min(cap);
        gain += slope * (next - k);
        k = next;
        slope -= drop;
    }
    if slope > 0.0 && k < cap {
        gain += slope * (cap - k);
    }
    gain
}

impl Direction {
    /// Allocate a fresh direction buffer sized for `num_vars` variables and
    /// `num_constraints` constraints. Allocated once and reused via `reset`.
    pub fn new(num_vars: usize, num_constraints: usize) -> Self {
        let zero = ActiveScalar::zero();
        Self {
            coeff: vec![zero; num_vars],
            slack_coeff: vec![zero; num_constraints],
            eq_weight: vec![zero; num_constraints],
            rhs: zero,
            dirty_vars: Vec::new(),
            in_dirty: vec![false; num_vars],
            dirty_slacks: Vec::new(),
            dirty_eq_weights: Vec::new(),
            introduced_by: vec![NO_INTRODUCER; num_vars],
            nonzero_vars: 0,
            nonzero_slacks: 0,
            nonzero_eq_weights: 0,
        }
    }

    /// Make room for `num_constraints` constraints (rows added during a run).
    pub fn grow_constraints(&mut self, num_constraints: usize) {
        let zero = ActiveScalar::zero();
        self.slack_coeff.resize(num_constraints, zero);
        self.eq_weight.resize(num_constraints, zero);
    }

    /// Make room for `num_vars` variables (columns added during a run).
    pub fn grow_vars(&mut self, num_vars: usize) {
        self.coeff.resize(num_vars, ActiveScalar::zero());
        self.in_dirty.resize(num_vars, false);
        self.introduced_by.resize(num_vars, NO_INTRODUCER);
    }

    /// Number of variables with a non-zero coefficient.
    pub fn nonzero_vars(&self) -> usize {
        self.nonzero_vars
    }

    /// Number of rows the direction prices: non-zero slack coefficients plus
    /// non-zero equality resolution weights.
    pub fn nonzero_rows(&self) -> usize {
        self.nonzero_slacks + self.nonzero_eq_weights
    }

    /// Coefficient `c_j` of variable `j`.
    #[inline]
    pub fn coeff(&self, j: VarId) -> ActiveScalar {
        self.coeff[j.0 as usize]
    }

    /// Slack coefficient `d_i` for inequality constraint `i`.
    #[inline]
    pub fn slack_coeff(&self, i: ConstraintId) -> ActiveScalar {
        self.slack_coeff[i.0 as usize]
    }

    /// Equality resolution weight for constraint `i`.
    #[inline]
    pub fn eq_weight(&self, i: ConstraintId) -> ActiveScalar {
        self.eq_weight[i.0 as usize]
    }

    /// Variables with possibly non-zero coefficients. Duplicate-free (each
    /// variable appears at most once), but may contain zero-valued entries left
    /// behind by cancellation; callers that care about only non-zero
    /// coefficients should filter.
    pub fn dirty_vars(&self) -> &[VarId] {
        &self.dirty_vars
    }

    /// Constraints with possibly non-zero slack coefficients.
    pub fn dirty_slacks(&self) -> &[ConstraintId] {
        &self.dirty_slacks
    }

    /// Equality constraints with possibly non-zero resolution weights.
    pub fn dirty_eq_weights(&self) -> &[ConstraintId] {
        &self.dirty_eq_weights
    }

    #[inline]
    pub fn introduced_by(&self, j: VarId) -> Option<ConstraintId> {
        let source = self.introduced_by[j.0 as usize];
        (source != NO_INTRODUCER).then_some(ConstraintId(source))
    }

    /// Reset the direction to zero, ready for the next conflict analysis.
    /// O(dirty) cost — does not clear the full dense arrays.
    pub fn reset(&mut self) {
        let zero = ActiveScalar::zero();
        for &j in &self.dirty_vars {
            self.coeff[j.0 as usize] = zero;
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
            self.in_dirty[j.0 as usize] = false;
        }
        for &i in &self.dirty_slacks {
            self.slack_coeff[i.0 as usize] = zero;
        }
        for &i in &self.dirty_eq_weights {
            self.eq_weight[i.0 as usize] = zero;
        }
        self.dirty_vars.clear();
        self.dirty_slacks.clear();
        self.dirty_eq_weights.clear();
        self.rhs = zero;
        self.nonzero_vars = 0;
        self.nonzero_slacks = 0;
        self.nonzero_eq_weights = 0;
    }

    /// Copy only the active entries from `other`, reusing the dense buffers.
    pub fn copy_from_active(&mut self, other: &Direction) {
        if std::ptr::eq(self, other) {
            return;
        }
        debug_assert_eq!(self.coeff.len(), other.coeff.len());
        debug_assert_eq!(self.slack_coeff.len(), other.slack_coeff.len());
        debug_assert_eq!(self.eq_weight.len(), other.eq_weight.len());

        self.reset();
        self.rhs = other.rhs;
        let zero = ActiveScalar::zero();

        for &j in &other.dirty_vars {
            let value = other.coeff[j.0 as usize];
            if value == zero || self.coeff[j.0 as usize] != zero {
                continue;
            }
            self.coeff[j.0 as usize] = value;
            self.introduced_by[j.0 as usize] = other.introduced_by[j.0 as usize];
            self.dirty_vars.push(j);
            self.in_dirty[j.0 as usize] = true;
            self.nonzero_vars += 1;
        }
        for &i in &other.dirty_slacks {
            let value = other.slack_coeff[i.0 as usize];
            if value == zero || self.slack_coeff[i.0 as usize] != zero {
                continue;
            }
            self.slack_coeff[i.0 as usize] = value;
            self.dirty_slacks.push(i);
            self.nonzero_slacks += 1;
        }
        for &i in &other.dirty_eq_weights {
            let value = other.eq_weight[i.0 as usize];
            if value == zero || self.eq_weight[i.0 as usize] != zero {
                continue;
            }
            self.eq_weight[i.0 as usize] = value;
            self.dirty_eq_weights.push(i);
            self.nonzero_eq_weights += 1;
        }
    }

    #[cfg(all(test, not(feature = "dyadic")))]
    pub(crate) fn set_slack_coeff_for_test(&mut self, i: ConstraintId, value: ActiveScalar) {
        let old = self.slack_coeff[i.0 as usize];
        if old == ActiveScalar::zero() && value != ActiveScalar::zero() {
            self.dirty_slacks.push(i);
            self.nonzero_slacks += 1;
        } else if old != ActiveScalar::zero() && value == ActiveScalar::zero() {
            self.nonzero_slacks -= 1;
        }
        self.slack_coeff[i.0 as usize] = value;
    }

    /// Add `delta` to the slack coefficient of inequality `i`: the weight
    /// `−delta` on row `i`, whose terms the caller adds.
    pub fn add_slack_coeff(
        &mut self,
        i: ConstraintId,
        delta: ActiveScalar,
    ) -> Result<(), crate::rational::Overflow> {
        let old = self.slack_coeff[i.0 as usize];
        let new_val = old
            .checked_add_narrow(delta)
            .ok_or(crate::rational::Overflow)?;
        if old == ActiveScalar::zero() && new_val != ActiveScalar::zero() {
            self.dirty_slacks.push(i);
            self.nonzero_slacks += 1;
        } else if old != ActiveScalar::zero() && new_val == ActiveScalar::zero() {
            self.nonzero_slacks -= 1;
        }
        self.slack_coeff[i.0 as usize] = new_val;
        Ok(())
    }

    pub fn add_eq_weight(
        &mut self,
        i: ConstraintId,
        delta: ActiveScalar,
    ) -> Result<(), crate::rational::Overflow> {
        let old = self.eq_weight[i.0 as usize];
        let new_val = old
            .checked_add_narrow(delta)
            .ok_or(crate::rational::Overflow)?;
        if old == ActiveScalar::zero() && new_val != ActiveScalar::zero() {
            self.dirty_eq_weights.push(i);
            self.nonzero_eq_weights += 1;
        } else if old != ActiveScalar::zero() && new_val == ActiveScalar::zero() {
            self.nonzero_eq_weights -= 1;
        }
        self.eq_weight[i.0 as usize] = new_val;
        Ok(())
    }

    pub fn set_coeff(&mut self, j: VarId, value: ActiveScalar) {
        let old = self.coeff[j.0 as usize];
        if value != ActiveScalar::zero() && !self.in_dirty[j.0 as usize] {
            self.dirty_vars.push(j);
            self.in_dirty[j.0 as usize] = true;
        }
        if old == ActiveScalar::zero() && value != ActiveScalar::zero() {
            self.nonzero_vars += 1;
        } else if old != ActiveScalar::zero() && value == ActiveScalar::zero() {
            self.nonzero_vars -= 1;
        }
        self.coeff[j.0 as usize] = value;
        if value == ActiveScalar::zero() {
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
        }
    }

    pub fn set_coeff_with_source(
        &mut self,
        j: VarId,
        value: ActiveScalar,
        source: Option<ConstraintId>,
    ) {
        let old = self.coeff[j.0 as usize];
        if old == ActiveScalar::zero() && value != ActiveScalar::zero() {
            if !self.in_dirty[j.0 as usize] {
                self.dirty_vars.push(j);
                self.in_dirty[j.0 as usize] = true;
            }
            self.introduced_by[j.0 as usize] = source.map_or(NO_INTRODUCER, |c| c.0);
            self.nonzero_vars += 1;
        } else if value == ActiveScalar::zero() {
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
            if old != ActiveScalar::zero() {
                self.nonzero_vars -= 1;
            }
        }
        self.coeff[j.0 as usize] = value;
    }
}

/// Result of conflict analysis.
pub enum ConflictAnalysisResult {
    /// Direction was successfully computed; `dir.rhs > 0`.
    Ok,
    /// Analysis was aborted: arithmetic overflow or `R ≤ 0`.
    Abort,
}

/// Mark trail-fixed variables that are in the "clausal reason" for a conflict
/// or propagation on constraint `c_id`.
///
/// For undershoot/LP-dual (overshoot=false): marks variable j when
/// `max(a_j, 0) − a_j·val_j > 0` — the assignment decreases the LHS.
///
/// For overshoot (overshoot=true, equality only): marks variable j when
/// `a_j·val_j − min(a_j, 0) > 0` — the assignment increases the LHS beyond
/// the minimum.
///
/// `exclude` is skipped (the propagated variable in propagation reasons).
fn mark_reason(
    c_id: ConstraintId,
    overshoot: bool,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    marked: &mut StampSet<u32>,
    propagation: Option<(VarId, u32)>,
) {
    for (j, a_j) in matrix.row(c_id) {
        if propagation.is_some_and(|(propagated, _)| j == propagated)
            || !trail.is_fixed(j)
            || propagation.is_some_and(|(_, end)| {
                trail
                    .position(j)
                    .is_some_and(|position| position >= end as usize)
            })
        {
            continue;
        }
        let val = if trail.value(j) == Some(true) {
            1i64
        } else {
            0i64
        };
        let damage = if overshoot {
            a_j * val - a_j.min(0)
        } else {
            a_j.max(0) - a_j * val
        };
        if damage > 0 {
            marked.insert(j.0 as usize);
        }
    }
}

fn damages_current_direction(trail: &Trail, j: VarId, c_j: ActiveScalar) -> bool {
    let zero = ActiveScalar::zero();
    match trail.value(j) {
        Some(false) => c_j > zero,
        Some(true) => c_j < zero,
        None => false,
    }
}

/// A candidate's score and its structural step.
type Scored = (f64, SweepEnd);

pub(crate) struct ConflictBuffers {
    /// Preserves the first candidate (the pre-resolution direction) across the
    /// resolution loop, which mutates the working direction into the second
    /// candidate, so that selection can swap the winner back into the working
    /// direction.
    snapshot: Direction,
    /// The priced literals' shares of their rows' weights.
    pub(crate) splits: Splits,
    /// The candidate being scored, gathered, and the first candidate's while
    /// the resolution loop builds the second (kept with `snapshot`).
    vars: DirectionVars,
    snapshot_vars: DirectionVars,
    /// The breakpoints of the candidate being scored.
    sweep: SweepBuffers,
    /// The structural step of the candidate the last analysis selected, which
    /// the step computation takes rather than computing it again.
    selected_step: Option<SweepEnd>,
    /// The clausal reason: variables whose fixing contributed to the conflict
    /// or to a propagation resolved through. Cleared per analysis.
    marked: StampSet<u32>,
    /// Whether the last analysis read an inequality's `≤` side (see
    /// [`crate::propagation::PropagationContext::le_allowance`]): as the
    /// conflict, or as the reason for a literal it resolved.
    read_le_side: bool,
    e_row: Vec<(VarId, i64)>,
    /// Slacks an explanation left a rounding residual on, in this analysis.
    residual_slacks: Vec<ConstraintId>,
    diagnostics: ConflictDiagnostics,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConflictDiagnostics {
    pub(crate) resolutions: u64,
    /// Resolutions whose multiplier was rounded, leaving a residual on the
    /// resolved variable (dyadic backend only).
    pub(crate) rounded_resolutions: u64,
    pub(crate) selected_directions: u64,
    pub(crate) selected_direction_vars: u64,
    pub(crate) selected_direction_rows: u64,
    /// Resolutions on a learned row.
    pub(crate) learned_reasons: u64,
    pub(crate) candidates: CandidateStats,
}

/// How conflict analysis chose between its two candidate directions.
///
/// The analysis scores the conflicting row as it stands *before* resolution and
/// again after, and keeps whichever the proxy prefers. These counters record
/// how often the pre-resolution aggregation is what actually gets applied, which
/// is the only justification for carrying it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CandidateStats {
    /// The resolution loop eliminated nothing, so the two candidates are the
    /// same aggregation and there was no choice to make.
    pub unresolved: u64,
    /// Both scored; the resolvent won on strictly greater proxy score.
    pub both_resolvent: u64,
    /// Both scored; the pre-resolution aggregation won. Selection is by
    /// strictly-greater score, so a tie lands here.
    pub both_pre: u64,
    /// Only the resolvent scored as a direction.
    pub resolvent_only: u64,
    /// The resolvent was not a direction — resolution spent the violation — and
    /// the pre-resolution aggregation was applied instead.
    pub pre_only: u64,
    /// Neither candidate was a direction; the analysis aborts.
    pub neither: u64,
}

impl CandidateStats {
    /// Analyses whose *selected* direction is the pre-resolution aggregation
    /// rather than the resolvent.
    pub fn pre_resolution_wins(&self) -> u64 {
        self.both_pre + self.pre_only
    }

    /// Analyses where a choice between two distinct candidates existed.
    pub fn contested(&self) -> u64 {
        self.both_pre + self.both_resolvent
    }
}

impl ConflictBuffers {
    pub(crate) fn new(num_vars: usize, num_constraints: usize) -> Self {
        Self {
            snapshot: Direction::new(num_vars, num_constraints),
            vars: DirectionVars::default(),
            snapshot_vars: DirectionVars::default(),
            splits: Splits::default(),
            sweep: SweepBuffers::default(),
            selected_step: None,
            marked: StampSet::new(num_vars),
            read_le_side: false,
            e_row: Vec::new(),
            residual_slacks: Vec::new(),
            diagnostics: ConflictDiagnostics::default(),
        }
    }

    /// Make room for `num_constraints` constraints (rows added during a run).
    pub(crate) fn grow_constraints(&mut self, num_constraints: usize) {
        self.snapshot.grow_constraints(num_constraints);
    }

    /// Make room for `num_vars` variables (columns added during a run).
    pub(crate) fn grow_vars(&mut self, num_vars: usize) {
        self.snapshot.grow_vars(num_vars);
        self.marked.resize(num_vars);
    }

    pub(crate) fn diagnostics(&self) -> ConflictDiagnostics {
        self.diagnostics
    }

    /// Whether the last analysis read an inequality's `≤` side.
    pub(crate) fn read_le_side(&self) -> bool {
        self.read_le_side
    }

    /// The structural step of the candidate the last analysis selected, if it
    /// has not been taken yet, handing the gathered direction to `ept` with it.
    /// Both hold for the selected direction against the reduced costs the
    /// analysis ran on.
    pub(crate) fn take_selected_step(&mut self, ept: &mut EptBuffers) -> Option<SweepEnd> {
        let step = self.selected_step.take()?;
        std::mem::swap(&mut self.vars, ept.direction_vars_mut());
        Some(step)
    }

    /// Score a candidate aggregation, or `None` if it is not a direction.
    ///
    /// A candidate is an aggregation `Σ c_j x_j ≥ R` that some point of the box
    /// violates once the crisp closure is folded in: `R` exceeds the least
    /// left-hand side, `Σ_{c_j < 0} c_j` over the free variables, which is what
    /// a positive margin `R + Σ_{c_j < 0} |c_j|` says. Resolution does not
    /// preserve that: cancelling a variable against a reason that propagated it
    /// with slack to spare spends the slack, and the resolvent can come out
    /// true of every point in the box. Such an aggregation is not a direction,
    /// so it scores `None`: every positive step along it lowers δ_∅. The margin
    /// and not `R` is the test: a conflict on a `≤` side puts negative
    /// coefficients on the variables virtually fixed at 1, and its `R` is then
    /// negative however good the direction.
    ///
    /// The score is `margin · k` for the candidate's structural step `k`,
    /// returned with the step so that the winner's need not be computed again.
    fn score_candidate(
        &mut self,
        dir: &Direction,
        rc: &ReducedCosts,
        rc_fixed_set: &[Option<bool>],
        ticks: &mut TickCounter,
    ) -> Option<Scored> {
        crate::trace_scope!("ca_score_candidate");
        // The gate below is one pass over the direction's variables, gathering
        // them for the structural step and the prechecks, and nothing more,
        // scoped separately so the region keeps one charge point. It is charged
        // apart from the step because a candidate the gate rejects returns here.
        let effective_rhs = {
            crate::trace_scope!("ca_score_rhs_check");
            let folded = dir.dirty_vars().len() as u64;
            charge_span!(
                ticks,
                CA_RHS_GATE_ALPHA * folded,
                "ca_score_rhs",
                items = folded
            );
            self.vars.gather(dir, rc_fixed_set);
            self.vars.margin()
        };
        let margin = effective_rhs.filter(|&m| m > ActiveScalar::zero())?;
        // The structural step charges for itself.
        let step = structural_step(dir, rc, ticks, &mut self.vars, &mut self.sweep);
        let score = match step {
            SweepEnd::Step(k) | SweepEnd::Flat(k, _) | SweepEnd::Range(k, _, _) => {
                margin.to_f64() * ActiveScalar::quotient_approx(k)
            }
            SweepEnd::Infeasible => f64::INFINITY,
            SweepEnd::Discard | SweepEnd::ZeroCap => return None,
        };
        Some((score, step))
    }

    /// Place the winning candidate in `dir` and the runner-up in `snapshot`,
    /// returning the winning score.
    ///
    /// Conflict analysis produces at most two candidates: the first is preserved
    /// in `snapshot` (the resolution loop having mutated the working direction
    /// into the second, which is left in `dir`). The winner is selected by
    /// strictly-greater score, so a tie keeps the first candidate — matching the
    /// previous selection order. Swapping rather than copying leaves the winner
    /// in `dir` without an extra active-support copy of either candidate.
    fn select_candidate(
        &mut self,
        dir: &mut Direction,
        score_first: Option<Scored>,
        score_second: Option<Scored>,
        resolved: bool,
    ) -> Option<Scored> {
        let counts = &mut self.diagnostics.candidates;
        match (score_first, score_second) {
            (None, None) => {
                counts.neither += 1;
                None
            }
            (None, Some(second)) => {
                // The second candidate already occupies `dir`; no runner-up.
                if resolved {
                    counts.resolvent_only += 1;
                } else {
                    counts.unresolved += 1;
                }
                Some(second)
            }
            (Some(first), None) => {
                // Only the first candidate is a direction; bring it back. With
                // no resolution behind it that *is* the resolvent, unchanged.
                if resolved {
                    counts.pre_only += 1;
                } else {
                    counts.unresolved += 1;
                }
                std::mem::swap(dir, &mut self.snapshot);
                std::mem::swap(&mut self.vars, &mut self.snapshot_vars);
                Some(first)
            }
            (Some(first), Some(second)) => {
                if second.0 > first.0 {
                    // Second wins and already occupies `dir`.
                    counts.both_resolvent += 1;
                    Some(second)
                } else {
                    // First wins; swap it into `dir`.
                    counts.both_pre += 1;
                    std::mem::swap(dir, &mut self.snapshot);
                    std::mem::swap(&mut self.vars, &mut self.snapshot_vars);
                    Some(first)
                }
            }
        }
    }

    fn prepare_for_conflict(&mut self, _matrix: &ConstraintMatrix, nv: usize) {
        if self.marked.len() != nv {
            self.marked.resize(nv);
        }
    }
}

pub(crate) struct ConflictContext<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) trail: &'a Trail,
    pub(crate) rc: &'a ReducedCosts,
    pub(crate) theta: ActiveScalar,
    /// Trail position of the wall: the contiguous prefix `[0, wall)` holds the
    /// rc/foic-fixed `Virtual` literals. Conflict analysis never traverses below
    /// this point (§2.4); below-wall fixed variables pulled into the direction by
    /// resolution stay as constants, folded into the effective RHS exactly as
    /// before.
    pub(crate) wall: usize,
    /// End of the virtual seed segment `[wall, seeds_end)`, which the pass lays
    /// down before propagating. Its literals are terminal: analysis keeps them
    /// and resolves none, so the walk stops here rather than at the wall. A
    /// value at or below `wall` means no segment.
    pub(crate) seeds_end: usize,
    pub(crate) rc_fixed_set: &'a [Option<bool>],
    pub(crate) ticks: &'a mut TickCounter,
    pub(crate) var_names: &'a [String],
    /// Group propagators, which explain their propagations on the trail.
    pub(crate) groups: &'a mut Propagators,
}

/// Analyse the conflict at `conflict_c` and fill `dir` with the resulting
/// direction. Internally resets `dir` before use.
///
/// `kind` determines σ: `Overshoot` → σ = −1, otherwise σ = +1.
/// The rows a group propagator adds to a direction to explain a propagation
/// or a conflict ([`crate::propagator::PropagatorKind::explain`]).
///
/// The rows go into an LP direction, or into the integer resolvent of
/// cutting-planes analysis ([`crate::cuts`]), which an explanation reads the
/// same way: a positive coefficient on a false literal is a charge to cancel.
pub struct ReasonRows<'a> {
    matrix: &'a ConstraintMatrix,
    trail: &'a Trail,
    rc: &'a ReducedCosts,
    wall: usize,
    target: ReasonTarget<'a>,
    /// The propagated variable and its reason cutoff, when explaining a
    /// propagation.
    pivot: Option<(VarId, u32)>,
    ticks: &'a mut TickCounter,
    /// Matrix entries added to the direction.
    entries: u64,
    /// What the explanation leaves on the pivot: `c_j + λ·a` when `λ` was
    /// rounded ([`Self::pivot_multiplier`]), otherwise 0.
    pivot_residual: ActiveScalar,
}

/// The multiplier `λ = -c / a` that cancels a coefficient `c` through a
/// combination holding `a`, rounded toward zero when it is not representable,
/// and the residual `c + λ·a`, of `c`'s sign and at most `2^-LAMBDA_BITS·|c|`.
fn rounded_multiplier(c: ActiveScalar, a: i64) -> Option<(ActiveScalar, ActiveScalar)> {
    let lambda = (-c).checked_div_toward_zero(ActiveScalar::from(a), LAMBDA_BITS)?;
    let residual = lambda
        .checked_mul_narrow(ActiveScalar::from(a))
        .and_then(|t| c.checked_add_narrow(t))?;
    Some((lambda, residual))
}

/// The multiplier `λ > 0` that cancels the slack coefficient `sigma` through
/// a term `g·s`, leaving `sigma + λ·g ≤ 0`: rounded so that what is left, if
/// anything, is a little more weight on the slack's row. A positive remainder
/// would spend the row's multiplier, which may be 0, and stop the step. `None`
/// when `sigma` and `g` have the same sign or a number does not fit.
pub(crate) fn slack_multiplier(sigma: ActiveScalar, g: i64) -> Option<ActiveScalar> {
    let zero = ActiveScalar::zero();
    let (lambda, left) = rounded_multiplier(sigma, g)?;
    if lambda <= zero {
        return None;
    }
    if left <= zero {
        return Some(lambda);
    }
    // Twice a quotient rounded toward zero to several bits is above the
    // quotient.
    let g_abs = ActiveScalar::from(g.abs());
    let half = left.checked_div_toward_zero(g_abs, 8)?;
    lambda.checked_add_narrow(half.checked_add_narrow(half)?)
}

enum ReasonTarget<'a> {
    Direction {
        dir: &'a mut Direction,
        marked: &'a mut StampSet<u32>,
        /// Set when the explanation reads an inequality's `≤` side (§9.4).
        read_le_side: &'a mut bool,
    },
    Cut(
        &'a mut CutBuffers,
        &'a std::collections::HashMap<ConstraintId, usize>,
    ),
}

impl<'a> ReasonRows<'a> {
    /// Rows for the integer resolvent `buf`. There is no wall: a direction
    /// treats a value fixed below it as a constant, so an explanation leaves
    /// the tuples it kills charged, but the resolvent reads a tuple that is
    /// dead only by its values as free. The explanation must move that charge
    /// onto the value, a false literal the learned row keeps.
    pub(crate) fn cut(
        matrix: &'a ConstraintMatrix,
        trail: &'a Trail,
        rc: &'a ReducedCosts,
        ticks: &'a mut TickCounter,
        buf: &'a mut CutBuffers,
        slack_defs: &'a std::collections::HashMap<ConstraintId, usize>,
    ) -> Self {
        ReasonRows {
            matrix,
            trail,
            rc,
            wall: 0,
            target: ReasonTarget::Cut(buf, slack_defs),
            pivot: None,
            ticks,
            entries: 0,
            pivot_residual: ActiveScalar::zero(),
        }
    }

    /// The multiplier that cancels the pivot's coefficient `c_j` through a
    /// combination holding `a` of it, or `None` if there is none. In a
    /// direction it is rounded as a row's is, and the pivot keeps the
    /// residual; a learned row needs it exact.
    pub fn pivot_multiplier(&mut self, c_j: ActiveScalar, a: i64) -> Option<ActiveScalar> {
        let lambda = if self.is_cut() {
            (-c_j).checked_div_narrow(ActiveScalar::from(a))?
        } else {
            let (lambda, residual) = rounded_multiplier(c_j, a)?;
            self.pivot_residual = residual;
            lambda
        };
        (lambda > ActiveScalar::zero()).then_some(lambda)
    }

    /// Matrix entries added so far.
    pub(crate) fn entries(&self) -> u64 {
        self.entries
    }

    /// Whether the rows are summed into a learned row with integer weights
    /// rather than into an LP direction.
    pub fn is_cut(&self) -> bool {
        matches!(self.target, ReasonTarget::Cut(..))
    }

    /// The trail being analysed.
    pub fn trail(&self) -> &Trail {
        self.trail
    }

    /// The dual state, for the rows conflict analysis must not use.
    pub fn rc(&self) -> &ReducedCosts {
        self.rc
    }

    /// Trail position of the wall: literals below it are never resolved.
    pub fn wall(&self) -> usize {
        self.wall
    }

    /// The direction's coefficient of `j`.
    pub fn coeff(&self, j: VarId) -> ActiveScalar {
        match &self.target {
            ReasonTarget::Direction { dir, .. } => dir.coeff(j),
            ReasonTarget::Cut(buf, _) => buf.coeff_scalar(j),
        }
    }

    /// The coefficient of `j` in row `c` of the matrix, 0 when absent.
    pub fn row_coeff(&mut self, c: ConstraintId, j: VarId) -> i64 {
        self.entries += self.matrix.row_len(c) as u64;
        self.matrix
            .row(c)
            .find(|&(k, _)| k == j)
            .map_or(0, |(_, a)| a)
    }

    /// The tick counter, for the propagator's own work.
    pub fn ticks(&mut self) -> &mut TickCounter {
        self.ticks
    }

    /// Record that the explanation read an inequality row's `≤` side, so a
    /// conflict through it that yields no direction retries the theta level
    /// with the `≤` sides off (docs/ALGORITHM.md §9.4).
    pub fn note_le_side(&mut self) {
        if let ReasonTarget::Direction { read_le_side, .. } = &mut self.target {
            **read_le_side = true;
        }
    }

    /// Add `weight` times row `c` to the direction. With `mark`, the row's
    /// fixed variables join the reason, as for a row that propagated the pivot
    /// (or that conflicts, when there is none). `None` on arithmetic overflow.
    pub fn add_row(&mut self, c: ConstraintId, weight: ActiveScalar, mark: bool) -> Option<()> {
        let (dir, marked) = match &mut self.target {
            ReasonTarget::Direction { dir, marked, .. } => (&mut **dir, &mut **marked),
            ReasonTarget::Cut(buf, defs) => {
                self.entries += self.matrix.row_len(c) as u64;
                return buf.add_reason_row(self.matrix, defs, c, weight);
            }
        };
        for (k, a_k) in self.matrix.row(c) {
            self.entries += 1;
            let new_val = weight
                .checked_mul_narrow(ActiveScalar::from(a_k))
                .and_then(|term| dir.coeff[k.0 as usize].checked_add_narrow(term))?;
            dir.set_coeff_with_source(k, new_val, Some(c));
        }
        if self.matrix.is_equality(c) {
            dir.add_eq_weight(c, weight).ok()?;
        } else {
            dir.add_slack_coeff(c, -weight).ok()?;
        }
        dir.rhs = weight
            .checked_mul_narrow(ActiveScalar::from(self.matrix.rhs(c)))
            .and_then(|delta| dir.rhs.checked_add_narrow(delta))?;
        if mark {
            mark_reason(
                c,
                weight < ActiveScalar::zero(),
                self.matrix,
                self.trail,
                marked,
                self.pivot,
            );
        }
        Some(())
    }
}

#[allow(clippy::too_many_arguments)]
pub fn analyze_conflict(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    dir: &mut Direction,
    ticks: &mut TickCounter,
    var_names: &[String],
) -> ConflictAnalysisResult {
    let mut groups = Propagators::empty();
    let mut ctx = ConflictContext {
        matrix,
        trail,
        rc,
        theta,
        wall: 0,
        seeds_end: 0,
        rc_fixed_set: &[],
        ticks,
        var_names,
        groups: &mut groups,
    };
    let mut buffers = ConflictBuffers::new(dir.coeff.len(), dir.slack_coeff.len());
    analyze_conflict_with_buffers(conflict_c, kind, &mut ctx, dir, &mut buffers)
}

pub(crate) fn analyze_conflict_with_buffers(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &mut ConflictContext<'_>,
    dir: &mut Direction,
    buffers: &mut ConflictBuffers,
) -> ConflictAnalysisResult {
    crate::trace_scope!("conflict_analysis");
    let ConflictContext {
        matrix,
        trail,
        rc,
        theta,
        wall,
        seeds_end,
        rc_fixed_set,
        ticks,
        var_names,
        groups,
    } = ctx;
    {
        crate::trace_scope!("ca_reset");
        // `reset` clears the previous analysis's support, so its cost is that
        // direction's size, not this conflict's.
        let previous_support = (dir.dirty_vars().len()
            + dir.dirty_slacks().len()
            + dir.dirty_eq_weights().len()) as u64;
        charge_span!(
            ticks,
            CA_RESET_ALPHA * previous_support + CA_BETA,
            "ca_reset",
            items = previous_support
        );
        dir.reset();
        buffers.selected_step = None;
    }

    let vname = |j: VarId| -> String {
        var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let format_direction = |dir: &Direction| -> String {
        let mut parts: Vec<String> = dir
            .dirty_vars()
            .iter()
            .filter(|&&j| dir.coeff(j) != ActiveScalar::zero())
            .map(|&j| format!("{}={}", vname(j), dir.coeff(j)))
            .collect();
        parts.extend(
            dir.dirty_slacks()
                .iter()
                .filter(|&&i| dir.slack_coeff(i) != ActiveScalar::zero())
                .map(|&i| format!("slack(C{})={}", i.0, dir.slack_coeff(i))),
        );
        parts.join(" ")
    };

    let zero = ActiveScalar::zero();
    let sigma: ActiveScalar = if kind.overshoot() {
        ActiveScalar::from(-1i64)
    } else {
        ActiveScalar::from(1i64)
    };

    // ── Initialise direction from conflicting constraint ───────────────────

    dir.rhs = sigma * ActiveScalar::from(matrix.rhs(conflict_c));

    {
        crate::trace_scope!("ca_seed_direction");
        // Seeding the direction is a second pass over the conflicting row,
        // distinct from the `mark_reason` walk priced by `CA_MARK_ALPHA` and
        // several times dearer per entry: each `set_coeff_with_source` is a
        // scattered write into a variable-indexed array too large for L2, plus
        // a dirty-list push, where marking writes one stamp. Scoped apart from
        // the marking so the two can be fitted at all — both scale with the
        // same `row_len(conflict_c)`, so a single constant covering them is
        // unidentifiable as well as wrong.
        let entries = matrix.row_len(conflict_c) as u64;
        charge_span!(
            ticks,
            CA_SEED_ALPHA * entries,
            "ca_seed_direction",
            items = entries
        );
        for (j, a_j) in matrix.row(conflict_c) {
            let c_j = sigma * ActiveScalar::from(a_j);
            if c_j == zero {
                continue;
            }
            dir.set_coeff_with_source(j, c_j, Some(conflict_c));
        }
    }

    // The direction is empty here, so neither addition can overflow.
    let seeded = if matrix.is_equality(conflict_c) {
        dir.add_eq_weight(conflict_c, sigma)
    } else {
        dir.add_slack_coeff(conflict_c, -sigma)
    };
    debug_assert!(seeded.is_ok());

    if crate::debug::debug_output_enabled() {
        let lhs = matrix
            .row(conflict_c)
            .map(|(k, a)| {
                let val = match trail.value(k) {
                    Some(true) => "1",
                    Some(false) => "0",
                    None => "U",
                };
                if a == 1 {
                    format!("{}[{}]", vname(k), val)
                } else if a == -1 {
                    format!("-{}[{}]", vname(k), val)
                } else {
                    format!("{}{}[{}]", a, vname(k), val)
                }
            })
            .collect::<Vec<_>>()
            .join("+")
            .replace("+-", "-");
        let rel = if matrix.is_equality(conflict_c) {
            "="
        } else {
            "≥"
        };
        crate::debug_eprintln!(
            "[CA] init: conflict C{} ({}{}{}) {} rhs={}",
            conflict_c.0,
            lhs,
            rel,
            matrix.rhs(conflict_c),
            match kind {
                ConflictKind::Undershoot => "undershoot",
                ConflictKind::Overshoot => "overshoot",
                ConflictKind::LpDual => "LP-dual",
                ConflictKind::Family { .. } => "family",
            },
            dir.rhs,
        );

        // Print reduced costs of variables in the conflict constraint.
        if kind == ConflictKind::LpDual {
            // Collect unfixed variables with their knapsack ratio c_j/a_j, sorted.
            let mut vars: Vec<(VarId, i64, ActiveScalar)> = matrix
                .row(conflict_c)
                .filter(|&(k, _)| !trail.is_fixed(k))
                .map(|(k, a)| (k, a, rc.knapsack_cost(k)))
                .collect();
            // A ratio the backend cannot represent sorts last, as in the
            // knapsack solver's own ordering.
            let ratio = |(_, a, c): &(VarId, i64, ActiveScalar)| -> Option<ActiveScalar> {
                if *a == 0 {
                    Some(ActiveScalar::from(i64::MAX))
                } else {
                    c.checked_div_int(*a)
                }
            };
            vars.sort_by(|a, b| match (ratio(a), ratio(b)) {
                (Some(ra), Some(rb)) => ra.cmp(&rb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            });
            // Greedy scan to find the split variable (same logic as knapsack solver).
            let mut residual = ActiveScalar::from(matrix.rhs(conflict_c));
            for &(k, a_k, _) in &vars {
                if trail.is_fixed(k) && trail.value(k) == Some(true) {
                    residual -= ActiveScalar::from(a_k);
                }
            }
            let mut remaining = residual;
            let mut split_id: Option<VarId> = None;
            for &(k, a_k, _) in &vars {
                let contribution = ActiveScalar::from(a_k);
                if remaining > zero {
                    if a_k > 0 {
                        if contribution >= remaining {
                            split_id = Some(k);
                            break;
                        }
                        remaining -= contribution;
                    }
                } else if remaining < zero {
                    if a_k < 0 {
                        if contribution <= remaining {
                            split_id = Some(k);
                            break;
                        }
                        remaining -= contribution;
                    }
                } else if a_k > 0 {
                    split_id = Some(k);
                    break;
                }
            }
            let parts: Vec<String> = vars
                .iter()
                .map(|&(k, a, c)| {
                    let ratio = if a == 0 {
                        "∞".to_string()
                    } else {
                        // Diagnostic only: a quotient the backend cannot
                        // represent is reported rather than computed.
                        match c.checked_div_int(a) {
                            Some(ratio) => format!("{ratio}"),
                            None => "n/a".to_string(),
                        }
                    };
                    let marker = if split_id == Some(k) { ">>" } else { "  " };
                    format!(
                        "{}{}(a={} rc0={} rc1={} ratio={})",
                        marker,
                        vname(k),
                        a,
                        rc.rc0(k),
                        rc.rc1(k),
                        ratio,
                    )
                })
                .collect();
            crate::debug_eprintln!(
                "[CA] LP-dual vars (sorted by ratio): rc_slack={}",
                rc.rc_slack(conflict_c),
            );
            for p in &parts {
                crate::debug_eprintln!("[CA]   {}", p);
            }
        } else {
            let parts: Vec<String> = matrix
                .row(conflict_c)
                .map(|(k, _)| format!("{}(rc0={} rc1={})", vname(k), rc.rc0(k), rc.rc1(k),))
                .collect();
            crate::debug_eprintln!("[CA] rcs: {}", parts.join(" "));
        }
    }

    // ── Single-pass chronological resolution ────────────────────────────────
    let nv = dir.coeff.len();
    buffers.prepare_for_conflict(matrix, nv);
    buffers.marked.clear();
    buffers.residual_slacks.clear();
    buffers.read_le_side = kind.overshoot() && !matrix.is_equality(conflict_c);
    // The per-resolution `mark_reason` calls inside the loop below re-read the
    // explaining row that `RESOLUTION_ALPHA` already prices; this one marks the
    // conflicting row once per analysis and is priced here.
    {
        crate::trace_scope!("ca_mark_conflict");
        charge_span!(
            ticks,
            CA_MARK_ALPHA * matrix.row_len(conflict_c) as u64,
            "ca_mark_conflict",
            items = matrix.row_len(conflict_c) as u64
        );
        mark_reason(
            conflict_c,
            kind.overshoot(),
            matrix,
            trail,
            &mut buffers.marked,
            None,
        );
    }
    if let ConflictKind::Family {
        family, rule, data, ..
    } = kind
    {
        // The row alone need not be violated: the propagator adds the rows that
        // make up the rest of the violated combination.
        crate::trace_scope!("ca_group_seed");
        let mut reason = ReasonRows {
            matrix,
            trail,
            rc,
            wall: *wall,
            target: ReasonTarget::Direction {
                dir: &mut *dir,
                marked: &mut buffers.marked,
                read_le_side: &mut buffers.read_le_side,
            },
            pivot: None,
            ticks,
            entries: 0,
            pivot_residual: zero,
        };
        let end = trail.len() as u32;
        let explained = groups.explain(conflict_c, family, rule, data, None, end, &mut reason);
        let entries = reason.entries;
        charge_span!(
            ticks,
            CA_SEED_ALPHA * entries,
            "ca_group_seed",
            items = entries
        );
        if explained.is_none() {
            return ConflictAnalysisResult::Abort;
        }
    }
    crate::debug_eprintln!(
        "[CA] reason: {}",
        buffers
            .marked
            .iter()
            .map(|i| vname(VarId(i as u32)))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // Score the first candidate (the pre-resolution direction) and preserve it,
    // since the resolution loop below mutates `dir` into the second candidate.
    // Each candidate is scored, and kept, with the priced literals' shares
    // moved to their defining rows; the resolution loop works on the unshared
    // weights, which it cancels against the rows that carry them.
    if buffers.splits.apply(dir).is_err() {
        return ConflictAnalysisResult::Abort;
    }
    let score_first = buffers.score_candidate(dir, rc, rc_fixed_set, ticks);
    #[cfg(debug_assertions)]
    buffers
        .splits
        .assert_shares_lose_no_gain(dir, rc, rc_fixed_set);
    if score_first.is_some() {
        crate::trace_scope!("ca_snapshot");
        buffers.snapshot.copy_from_active(dir);
        std::mem::swap(&mut buffers.vars, &mut buffers.snapshot_vars);
    }
    if buffers.splits.undo(dir).is_err() {
        return ConflictAnalysisResult::Abort;
    }

    let _ = theta;
    let mut resolution_progress = false;
    let _resolution_scope = crate::trace::SpanGuard::new("ca_resolution_loop");
    // The walk below visits every trail entry above the seeds and resolves only
    // those with a non-zero coefficient, so the scan is a cost in its own right
    // that `RESOLUTION_*` (priced per resolution, against the explaining row)
    // cannot express. Charged once here rather than per entry: the loop can
    // `return Abort` partway on overflow, which would skip an end-of-loop
    // charge, and a per-entry charge would add a call on the hottest path in
    // the analysis. Charging the whole walk up front over-charges only on the
    // rare abort, which is the safe direction for a budget.
    //
    // The walk stops at the end of the seed segment, not at the wall: a seed is
    // kept as it is (the `Reason::Virtual` arm below), so visiting one does
    // nothing, and seeds are most of the trail when every tuple indicator whose
    // reduced cost reaches theta is one.
    let walk_from = (*wall).max(*seeds_end);
    #[cfg(debug_assertions)]
    for j in trail
        .iter_rev_above(*wall)
        .skip(trail.len().saturating_sub(walk_from))
    {
        debug_assert!(
            matches!(trail.reason(j), Reason::Virtual),
            "non-seed literal inside the seed segment"
        );
    }
    let walked = trail.len().saturating_sub(walk_from) as u64;
    charge_span!(
        ticks,
        CA_TRAIL_SCAN_ALPHA * walked,
        "ca_trail_scan",
        items = walked
    );
    for pos in (walk_from.min(trail.len())..trail.len()).rev() {
        let j = match trail.entry_at(pos) {
            Entry::Lit(j, _) => j,
            Entry::Bound(bound) => {
                // A bound on a slack the direction reads at that bound (a
                // lower bound under a negative slack coefficient, an upper
                // bound under a positive one): resolve it through the rows
                // that pushed it. A negative coefficient a rounded resolution
                // left is weight on the row and is not resolved again; a
                // positive one that later explanations put on the same row
                // caps the step by the row's multiplier, which may be 0, and
                // is resolved.
                let sigma = dir.slack_coeff(bound.row);
                if sigma == zero
                    || (sigma < zero) != bound.lower
                    || (sigma < zero && buffers.residual_slacks.contains(&bound.row))
                {
                    continue;
                }
                let Reason::Propagated {
                    constraint: e_id,
                    kind: PropagationKind::Family { family, rule, data },
                    antecedent_end,
                } = *trail.bound_reason(pos)
                else {
                    continue;
                };
                if rc.blocked_constraint(e_id) {
                    continue;
                }
                crate::trace_scope!("ca_resolve_slack");
                crate::debug_eprintln!(
                    "[CA] slack(C{}) {} {}: resolve via C{} sigma={}",
                    bound.row.0,
                    if bound.lower { ">=" } else { "<=" },
                    bound.value,
                    e_id.0,
                    sigma
                );
                let mut reason = ReasonRows {
                    matrix,
                    trail,
                    rc,
                    wall: *wall,
                    target: ReasonTarget::Direction {
                        dir: &mut *dir,
                        marked: &mut buffers.marked,
                        read_le_side: &mut buffers.read_le_side,
                    },
                    // No variable is the pivot; the cutoff still applies.
                    pivot: Some((VarId(u32::MAX), antecedent_end)),
                    ticks,
                    entries: 0,
                    pivot_residual: zero,
                };
                let explained =
                    groups.explain_slack(e_id, family, rule, data, bound.row, sigma, &mut reason);
                let entries = reason.entries;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * entries + RESOLUTION_BETA,
                    "conflict_resolution",
                    items = entries
                );
                if explained.is_none() {
                    return ConflictAnalysisResult::Abort;
                }
                // What a rounded multiplier leaves is weight on the row, which
                // needs no bound on its slack: not resolved again.
                let left = dir.slack_coeff(bound.row);
                debug_assert!(left <= zero, "the slack must cancel");
                if left != zero {
                    buffers.residual_slacks.push(bound.row);
                    buffers.diagnostics.rounded_resolutions += 1;
                }
                buffers.diagnostics.resolutions += 1;
                resolution_progress = true;
                continue;
            }
        };
        let c_j = dir.coeff[j.0 as usize];
        if c_j == zero {
            continue;
        }
        if rc.rounding_zero(j) {
            crate::debug_eprintln!("[CA] {}: skip (rounding_zero)", vname(j));
            continue;
        }
        if !damages_current_direction(trail, j, c_j) {
            crate::debug_eprintln!(
                "[CA] {}: skip (assignment no longer damages c_j={})",
                vname(j),
                c_j
            );
            continue;
        }
        match trail.reason(j) {
            Reason::Virtual => {
                crate::debug_eprintln!("[CA] {}: keep virtual literal c_j={}", vname(j), c_j);
            }
            Reason::Propagated {
                constraint: e_id,
                kind: PropagationKind::Family { family, rule, data },
                antecedent_end,
            } if groups.explained(family, rule) => {
                crate::trace_scope!("ca_resolve_group");
                if !buffers.marked.contains(j.0 as usize) {
                    crate::debug_eprintln!("[CA] {}: skip (not in clausal reason)", vname(j));
                    continue;
                }
                if e_id == conflict_c || rc.blocked_constraint(e_id) {
                    crate::debug_eprintln!(
                        "[CA] {}: skip (C{} conflict row or blocked)",
                        vname(j),
                        e_id.0
                    );
                    continue;
                }
                crate::debug_eprintln!("[CA] {}: resolve via group C{}", vname(j), e_id.0);
                let mut reason = ReasonRows {
                    matrix,
                    trail,
                    rc,
                    wall: *wall,
                    target: ReasonTarget::Direction {
                        dir: &mut *dir,
                        marked: &mut buffers.marked,
                        read_le_side: &mut buffers.read_le_side,
                    },
                    pivot: Some((j, antecedent_end)),
                    ticks,
                    entries: 0,
                    pivot_residual: zero,
                };
                let explained = groups.explain(
                    e_id,
                    family,
                    rule,
                    data,
                    Some((j, c_j)),
                    antecedent_end,
                    &mut reason,
                );
                let entries = reason.entries;
                let residual = reason.pivot_residual;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * entries + RESOLUTION_BETA,
                    "conflict_resolution",
                    items = entries
                );
                if explained.is_none() {
                    return ConflictAnalysisResult::Abort;
                }
                dir.set_coeff_with_source(j, residual, None);
                buffers.diagnostics.rounded_resolutions += u64::from(!residual.is_zero());
                buffers.diagnostics.resolutions += 1;
                resolution_progress = true;
                crate::debug_eprintln!("[CA]   rhs: {}  dir: {}", dir.rhs, format_direction(dir));
            }
            Reason::Propagated {
                constraint: e_id,
                kind: prop_kind,
                antecedent_end,
            } => {
                // Separated from the enclosing scan so the two costs can be
                // priced independently: the walk visits every trail entry, this
                // arm runs only for the few that resolve, and one rate cannot
                // describe both.
                crate::trace_scope!("ca_resolve_one");
                let Some(_pos) = trail.position(j) else {
                    crate::debug_eprintln!("[CA] {}: skip (missing trail position)", vname(j));
                    continue;
                };
                // Only resolve variables that are in the clausal reason.
                // This prevents resolution from pulling in zero-breakpoint
                // variables through equality constraints that don't contribute
                // to the conflict.
                if !buffers.marked.contains(j.0 as usize) {
                    crate::debug_eprintln!("[CA] {}: skip (not in clausal reason)", vname(j));
                    continue;
                }
                if e_id == conflict_c {
                    // Forced by the conflict row's own `≤` side, then
                    // violated on its `≥` side: the row has no 0/1 point
                    // between its sides, an integrality conflict (§9.4).
                    let a_c_j = matrix
                        .row(e_id)
                        .find(|&(k, _)| k == j)
                        .map_or(0, |(_, a)| a);
                    buffers.read_le_side |= prop_kind == PropagationKind::Bound
                        && !matrix.is_equality(e_id)
                        && (a_c_j > 0) != trail.value(j).unwrap_or(false);
                    crate::debug_eprintln!(
                        "[CA] {}: skip (C{} is the conflict row)",
                        vname(j),
                        e_id.0
                    );
                    continue;
                }
                if rc.blocked_constraint(e_id) {
                    crate::debug_eprintln!("[CA] {}: skip (C{} blocked)", vname(j), e_id.0);
                    continue;
                }
                let active_rc = if c_j > zero { rc.rc1(j) } else { rc.rc0(j) };
                // Collect E's row into reusable scratch (used for tick charge and iteration).
                let mut e_row = std::mem::take(&mut buffers.e_row);
                e_row.clear();
                e_row.extend(matrix.row(e_id));
                crate::debug_eprintln!(
                    "[CA] {}: resolve via C{} ({}{}) c_j={} active_rc={}",
                    vname(j),
                    e_id.0,
                    e_row
                        .iter()
                        .map(|(k, a)| format!(
                            "{}{}",
                            if *a == 1 {
                                "".to_string()
                            } else if *a == -1 {
                                "-".to_string()
                            } else {
                                a.to_string()
                            },
                            vname(*k)
                        ))
                        .collect::<Vec<_>>()
                        .join("+")
                        .replace("+-", "-"),
                    if matrix.is_equality(e_id) {
                        format!("={}", matrix.rhs(e_id))
                    } else {
                        format!(">={}", matrix.rhs(e_id))
                    },
                    c_j,
                    active_rc,
                );
                let nnz = e_row.len() as u64;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * nnz + RESOLUTION_BETA,
                    "conflict_resolution",
                    items = nnz
                );

                // Find a_{E,j}.
                let a_e_j = e_row
                    .iter()
                    .find(|(k, _)| *k == j)
                    .map(|(_, a)| *a)
                    .expect("explaining constraint must contain resolved variable");

                // Mark the clausal reason for this propagation: which other
                // fixed variables contributed to forcing j?
                // Undershoot forcing: (a_e_j > 0 && val=true) or (a_e_j < 0 && val=false)
                // Overshoot forcing: the opposite sign case, from the `≤` side
                // of an equality, or of an inequality given one at this theta.
                // A knapsack forcing on an inequality keeps the `≥` reading.
                let val_j = trail.value(j).unwrap_or(false);
                let prop_overshoot = (matrix.is_equality(e_id)
                    || prop_kind == PropagationKind::Bound)
                    && ((a_e_j > 0) != val_j);
                buffers.read_le_side |= prop_overshoot && !matrix.is_equality(e_id);
                mark_reason(
                    e_id,
                    prop_overshoot,
                    matrix,
                    trail,
                    &mut buffers.marked,
                    Some((j, antecedent_end)),
                );

                // λ = -c_j / a_{E,j}. On the dyadic backend the quotient is not
                // representable when a_{E,j} has an odd factor that c_j lacks
                // (c_j = 1, a = 3); λ is then rounded toward zero, and j keeps
                // the residual c_j + λ·a_{E,j}, of c_j's sign and at most
                // 2^-LAMBDA_BITS·|c_j|. The direction is still a combination
                // of rows, so it stays valid; the residual lowers its gain by
                // at most its size per unit of step.
                let lambda =
                    match (-c_j).checked_div_toward_zero(ActiveScalar::from(a_e_j), LAMBDA_BITS) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                let residual = match lambda
                    .checked_mul_narrow(ActiveScalar::from(a_e_j))
                    .and_then(|t| c_j.checked_add_narrow(t))
                {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                buffers.diagnostics.rounded_resolutions += u64::from(!residual.is_zero());

                // Update other variables in E. Reasons are chronological — the
                // marking gate above never marks a literal fixed at or after the
                // propagation's entry state — so resolution only ever introduces
                // assignments earlier than the pivot. No weakening is needed to
                // keep the resolvent chronological (it once was, before reasons
                // were made chronological; see this commit's message).
                // A reason row may still contain a variable fixed *after* the
                // pivot — a sibling propagated in the same batch (same entry
                // state). Such a sibling is never itself resolved (the marking
                // gate above never marks a literal fixed at or after the entry
                // state), so it stays as a leftover coefficient and the single
                // reverse scan still terminates. Nothing to weaken away.
                for &(k, a_k) in &e_row {
                    if k == j {
                        continue;
                    }
                    let term = match lambda.checked_mul_narrow(ActiveScalar::from(a_k)) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    let old = dir.coeff[k.0 as usize];
                    let new_val = match old.checked_add_narrow(term) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    dir.set_coeff_with_source(k, new_val, Some(e_id));
                }

                // Zero out the resolved variable, or leave it the residual of
                // a rounded λ.
                dir.set_coeff_with_source(j, residual, None);

                // Update slack or eq_weight for E.
                let added = if matrix.is_equality(e_id) {
                    dir.add_eq_weight(e_id, lambda)
                } else {
                    // d_E += λ × (−1)
                    dir.add_slack_coeff(e_id, -lambda)
                };
                if added.is_err() {
                    return ConflictAnalysisResult::Abort;
                }

                // Update RHS: R += λ × b_E.
                let b_e = ActiveScalar::from(matrix.rhs(e_id));
                let rhs_delta = match lambda.checked_mul_narrow(b_e) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                let old_rhs = dir.rhs;
                dir.rhs = match dir.rhs.checked_add_narrow(rhs_delta) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                buffers.e_row = e_row;
                buffers.diagnostics.resolutions += 1;
                buffers.diagnostics.learned_reasons +=
                    u64::from(e_id.0 >= groups.first_learned_row());
                resolution_progress = true;
                crate::debug_eprintln!(
                    "[CA]   λ={} rhs: {}→{}  dir: {}",
                    lambda,
                    old_rhs,
                    dir.rhs,
                    format_direction(dir),
                );
            }
        }
    }

    drop(_resolution_scope);

    // Score the second candidate (the resolved direction, now in `dir`) and
    // place the winner in `dir`, leaving the runner-up in `snapshot`.
    // Without resolution the working direction is still the first candidate,
    // already scored above.
    let score_second = if resolution_progress {
        if buffers.splits.apply(dir).is_err() {
            return ConflictAnalysisResult::Abort;
        }
        let score = buffers.score_candidate(dir, rc, rc_fixed_set, ticks);
        #[cfg(debug_assertions)]
        buffers
            .splits
            .assert_shares_lose_no_gain(dir, rc, rc_fixed_set);
        score
    } else {
        None
    };
    // With neither scored and no resolution, `dir` is the first candidate
    // with its shares moved back: share them again, as it was scored.
    if score_first.is_none() && !resolution_progress && buffers.splits.apply(dir).is_err() {
        return ConflictAnalysisResult::Abort;
    }
    let best = buffers.select_candidate(dir, score_first, score_second, resolution_progress);
    buffers.selected_step = best.map(|(_, step)| step);
    let best_score = best.map(|(score, _)| score);

    // Defensive check: discard the direction if its margin is not positive
    // (see `score_candidate`). Use the *effective* RHS — the raw `dir.rhs`
    // with every crisp closure fact (rc-fixed and BC-forced) folded in. Those
    // facts are not resolved into `dir.rhs` (the wall sits above them, so CA
    // folds rather than resolves them), so the raw `dir.rhs` understates the
    // true RHS; comparing it to zero would wrongly abort an otherwise valid
    // direction. Every candidate that can end up in `dir` has been scored,
    // which computed the margin when it gathered it.
    let margin = buffers.vars.margin();
    #[cfg(debug_assertions)]
    {
        let mut fresh = DirectionVars::default();
        fresh.gather(dir, rc_fixed_set);
        debug_assert_eq!(fresh.margin(), margin);
    }
    if margin.is_none_or(|m| m <= zero) {
        crate::debug_eprintln!("[CA] abort: margin <= 0 (raw rhs={})", dir.rhs);
        return ConflictAnalysisResult::Abort;
    }

    // The direction maintains these counts as it is built, so reporting them
    // costs no scan of the dirty lists (which carry cancelled entries and would
    // have to be filtered).
    let selected_vars = dir.nonzero_vars() as u64;
    let selected_rows = dir.nonzero_rows() as u64;
    buffers.diagnostics.selected_direction_vars += selected_vars;
    buffers.diagnostics.selected_direction_rows += selected_rows;
    buffers.diagnostics.selected_directions += 1;
    crate::debug_eprintln!(
        "[CA-DIAG] score={} vars={} rows={}",
        best_score
            .as_ref()
            .map_or_else(|| "none".to_owned(), ToString::to_string),
        selected_vars,
        selected_rows,
    );

    crate::debug_eprintln!("[CA] done: rhs={} dir: {}", dir.rhs, format_direction(dir),);
    ConflictAnalysisResult::Ok
}

#[cfg(test)]
mod tests {
    use super::{Direction, rounded_multiplier, slack_multiplier};
    use crate::model::{ConstraintId, VarId};
    use crate::reduced_costs::ReducedCosts;
    use crate::scalar::Scalar;
    use crate::scalar::a as r;

    /// A multiplier that cannot be exact leaves a small remainder: on a
    /// variable, of the sign it had; on a slack, never positive.
    #[test]
    fn rounded_multipliers_leave_small_remainders() {
        let half = r(1).checked_div_narrow(r(2)).unwrap();
        for (c, a) in [(r(1), -3), (r(-1), 3), (r(218), -14), (r(7) * half, -90)] {
            let (lambda, left) = rounded_multiplier(c, a).unwrap();
            assert!(lambda > r(0));
            assert!(left == r(0) || (left > r(0)) == (c > r(0)));
            assert!(left.to_f64().abs() * 2f64.powi(20) <= c.to_f64().abs());
        }
        for (sigma, g) in [(r(1), -3), (r(-1), 3), (r(-1), 14), (r(7) * half, -90)] {
            let lambda = slack_multiplier(sigma, g).unwrap();
            let left = sigma + lambda * r(g);
            assert!(lambda > r(0) && left <= r(0));
            assert!(left.to_f64().abs() * 2f64.powi(20) <= sigma.to_f64().abs());
        }
        assert!(slack_multiplier(r(1), 3).is_none(), "the same sign");
    }

    /// The live non-zero counters must equal what a filtered scan of the dirty
    /// lists would report, through cancellation and re-introduction. They
    /// replace exactly that scan when conflict analysis records how large the
    /// selected direction was, so a drift here silently corrupts `SolveStats`.
    #[test]
    fn nonzero_counts_track_cancellation_and_reintroduction() {
        let zero = r(0);
        let mut dir = Direction::new(3, 2);
        let scanned = |d: &Direction| -> (usize, usize) {
            (
                d.dirty_vars()
                    .iter()
                    .filter(|&&j| d.coeff(j) != zero)
                    .count(),
                d.dirty_slacks()
                    .iter()
                    .filter(|&&i| d.slack_coeff(i) != zero)
                    .count()
                    + d.dirty_eq_weights()
                        .iter()
                        .filter(|&&i| d.eq_weight(i) != zero)
                        .count(),
            )
        };

        dir.set_coeff_with_source(VarId(0), r(2), None);
        dir.set_coeff(VarId(1), r(3));
        dir.add_slack_coeff(ConstraintId(0), r(1)).unwrap();
        dir.add_eq_weight(ConstraintId(1), r(1)).unwrap();
        assert_eq!((dir.nonzero_vars(), dir.nonzero_rows()), scanned(&dir));
        assert_eq!(dir.nonzero_vars(), 2);
        assert_eq!(dir.nonzero_rows(), 2);

        // Cancel to zero: the dirty lists keep the entries, the counts must not.
        dir.set_coeff(VarId(1), zero);
        dir.add_slack_coeff(ConstraintId(0), r(-1)).unwrap();
        assert_eq!((dir.nonzero_vars(), dir.nonzero_rows()), scanned(&dir));
        assert_eq!(dir.nonzero_vars(), 1);
        assert_eq!(dir.nonzero_rows(), 1);

        // Re-introduce the cancelled variable — already in `dirty_vars`, so the
        // count must rise without a second push.
        dir.set_coeff_with_source(VarId(1), r(5), None);
        assert_eq!((dir.nonzero_vars(), dir.nonzero_rows()), scanned(&dir));
        assert_eq!(dir.dirty_vars().len(), 2, "no duplicate push");

        // A copy carries only the active entries, so its counts are its own.
        let mut copy = Direction::new(3, 2);
        copy.set_coeff(VarId(2), r(7));
        copy.copy_from_active(&dir);
        assert_eq!((copy.nonzero_vars(), copy.nonzero_rows()), scanned(&copy));
        assert_eq!(copy.nonzero_vars(), dir.nonzero_vars());

        dir.reset();
        assert_eq!((dir.nonzero_vars(), dir.nonzero_rows()), (0, 0));
    }

    /// A variable whose coefficient is introduced, cancelled to zero, then
    /// re-introduced during the same conflict analysis must appear in
    /// `dirty_vars` exactly once. A duplicate entry would be double-counted by
    /// every consumer that sums over `dirty_vars` — notably the fixed-variable
    /// RHS fold, which would then over-credit the step and over-report δ_∅.
    /// Regression for the red6 trace, where a fixed variable resolved back into
    /// the direction inflated the bound by exactly 1.
    #[test]
    fn reintroduced_variable_stays_duplicate_free_and_folds_once() {
        let mut dir = Direction::new(1, 0);
        let v = VarId(0);

        // Introduce, cancel, re-introduce — the sequence conflict resolution
        // produces when a reason row adds a coefficient a later row removes and
        // a third row adds back.
        dir.set_coeff_with_source(v, r(-1), None);
        dir.set_coeff_with_source(v, r(0), None);
        dir.set_coeff_with_source(v, r(-1), None);

        assert_eq!(
            dir.dirty_vars().iter().filter(|&&j| j == v).count(),
            1,
            "re-introduced variable must not be listed twice"
        );

        // With the variable fixed to 1, the fold subtracts −c_j·v = 1 once.
        // A duplicate entry would subtract it twice, giving 2.
        dir.rhs = r(0);
        let mut vars = crate::ept::DirectionVars::default();
        assert_eq!(vars.gather(&dir, &[Some(true)]), Some(r(1)));
    }

    #[test]
    fn a_candidate_scores_its_structural_gain() {
        let rc = ReducedCosts::new(&[2], 0);
        let mut buffers = super::ConflictBuffers::new(1, 0);
        let mut ticks = super::TickCounter::unlimited();

        let mut dir = Direction::new(1, 0);
        dir.rhs = r(1);
        dir.set_coeff_with_source(VarId(0), r(1), None);
        let scored = buffers.score_candidate(&dir, &rc, &[None], &mut ticks);
        assert_eq!(scored.map(|(score, _)| score), Some(2.0));

        dir.set_coeff_with_source(VarId(0), r(2), None);
        let scored = buffers.score_candidate(&dir, &rc, &[None], &mut ticks);
        assert_eq!(scored.map(|(score, _)| score), Some(1.0));
    }

    #[test]
    fn candidate_selection_swaps_in_the_winning_first_candidate() {
        let rc = ReducedCosts::new(&[2], 0);
        let mut buffers = super::ConflictBuffers::new(1, 0);
        let mut ticks = super::TickCounter::unlimited();

        // First candidate: the pre-resolution direction, preserved in `snapshot`.
        let mut first = Direction::new(1, 0);
        first.rhs = r(1);
        first.set_coeff_with_source(VarId(0), r(1), None);
        let score_first = buffers.score_candidate(&first, &rc, &[None], &mut ticks);
        buffers.snapshot.copy_from_active(&first);

        // Second candidate: the resolved direction, left in the working `dir`.
        let mut dir = Direction::new(1, 0);
        dir.rhs = r(1);
        dir.set_coeff_with_source(VarId(0), r(2), None);
        let score_second = buffers.score_candidate(&dir, &rc, &[None], &mut ticks);

        let selected = buffers.select_candidate(&mut dir, score_first, score_second, true);
        assert_eq!(selected, score_first);
        // The first candidate scores higher, so it wins and lands in `dir`.
        assert_eq!(dir.coeff(VarId(0)), r(1));
    }

    /// Resolution can produce an aggregation the box already satisfies, once a
    /// cancellation has spent the slack the reason propagated with. It is not a
    /// direction — every positive step along it lowers δ_∅ — so it must not
    /// score, and the pre-resolution candidate must be the one applied.
    #[test]
    fn a_resolvent_the_box_already_satisfies_is_not_a_candidate() {
        let rc = ReducedCosts::new(&[2], 0);
        let mut buffers = super::ConflictBuffers::new(1, 0);
        let mut ticks = super::TickCounter::unlimited();

        let mut first = Direction::new(1, 0);
        first.rhs = r(1);
        first.set_coeff_with_source(VarId(0), r(1), None);
        let score_first = buffers.score_candidate(&first, &rc, &[None], &mut ticks);
        buffers.snapshot.copy_from_active(&first);

        // `x_0 ≥ -5`: satisfied by every point of the box, so no step along it
        // can gain bound.
        let mut dir = Direction::new(1, 0);
        dir.rhs = r(-5);
        dir.set_coeff_with_source(VarId(0), r(1), None);
        let score_second = buffers.score_candidate(&dir, &rc, &[None], &mut ticks);
        assert!(
            score_second.is_none(),
            "a vacuous resolvent was scored as a candidate"
        );

        let selected = buffers.select_candidate(&mut dir, score_first, score_second, true);
        assert_eq!(selected, score_first);
        // The first candidate is the only direction, so it wins and lands in `dir`.
        assert_eq!(dir.rhs, r(1));
        assert_eq!(buffers.diagnostics().candidates.pre_only, 1);
    }
}
