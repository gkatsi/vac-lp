//! Reduced costs, slack dual multipliers, and node consistency (§4.3).
//!
//! Signed representation: one value per variable, `rc[j] = rc[j][0] - rc[j][1]`.
//! The node-consistency invariant `min(rc[0], rc[1]) = 0` always holds because:
//!   rc[j] > 0  ⟹  rc[j][0] = rc[j],  rc[j][1] = 0
//!   rc[j] < 0  ⟹  rc[j][0] = 0,      rc[j][1] = -rc[j]
//!   rc[j] = 0  ⟹  both zero
//!
//! EPT updates (`apply_ept_variable`) fold the node-consistency projection
//! into the update, computing the delta_zero shift from the raw intermediate
//! values before committing the new signed value.

use crate::model::{ConstraintId, VarId};
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};

pub struct ReducedCosts {
    /// Signed reduced cost: rc[j] = rc[j][0] - rc[j][1].
    rc: Vec<ActiveScalar>,
    /// Dual multiplier for each constraint (inequality: ≥ 0; equality: any sign).
    rc_slack: Vec<ActiveScalar>,
    /// Value fixed for each variable, when a derived unit row has been
    /// materialized in the certificate ledger.
    fixed_value: Vec<Option<bool>>,
    /// Multiplier of the derived unit row for each fixed variable.  The row is
    /// `-x_j >= 0` for `false` and `x_j >= 1` for `true`.
    unit_multiplier: Vec<ActiveScalar>,
    /// Global lower bound δ_∅.
    delta_zero: ActiveScalar,
    /// Set when a variable should be ignored for the remainder of the current
    /// solve/theta phase because an attempted EPT would make its rc
    /// unrepresentable.
    rounding_zero: Vec<bool>,
    /// Set when a constraint should be ignored for the remainder of the current
    /// theta phase during conflict analysis because it introduced a
    /// rounding-zero blocker into the direction.
    blocked_constraint: Vec<bool>,
    /// Optional objective ceiling used to clamp objective coefficients before
    /// they are converted into signed reduced costs.
    objective_ceiling: Option<ActiveScalar>,
}

impl ReducedCosts {
    /// Initialise from objective coefficients and constraint count.
    ///
    /// For variable j with `obj[j] = c`:
    ///   rc[j][0] = 0, rc[j][1] = c → signed = -c
    pub fn new(obj: &[i64], num_constraints: usize) -> Self {
        Self::new_with_ceiling(obj, num_constraints, None)
    }

    pub fn new_with_ceiling(
        obj: &[i64],
        num_constraints: usize,
        objective_ceiling: Option<ActiveScalar>,
    ) -> Self {
        Self {
            rc: obj
                .iter()
                .map(|&c| ActiveScalar::from_int(-clamp_objective_coeff(c, objective_ceiling)))
                .collect(),
            rc_slack: vec![ActiveScalar::zero(); num_constraints],
            fixed_value: vec![None; obj.len()],
            unit_multiplier: vec![ActiveScalar::zero(); obj.len()],
            delta_zero: ActiveScalar::zero(),
            rounding_zero: vec![false; obj.len()],
            blocked_constraint: vec![false; num_constraints],
            objective_ceiling,
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Cost of setting x_j = 0:  max(rc_signed, 0).
    #[inline]
    pub fn rc0(&self, j: VarId) -> ActiveScalar {
        let s = self.rc[j.0 as usize];
        if s > ActiveScalar::zero() {
            s
        } else {
            ActiveScalar::zero()
        }
    }

    /// Cost of setting x_j = 1:  max(-rc_signed, 0).
    #[inline]
    pub fn rc1(&self, j: VarId) -> ActiveScalar {
        let s = self.rc[j.0 as usize];
        if s < ActiveScalar::zero() {
            -s
        } else {
            ActiveScalar::zero()
        }
    }

    /// Raw signed value `rc[j][0] - rc[j][1]`.
    #[inline]
    pub fn rc_signed(&self, j: VarId) -> ActiveScalar {
        self.rc[j.0 as usize]
    }

    /// Knapsack cost `c_j = rc[j][1] - rc[j][0] = -rc_signed`.
    #[inline]
    pub fn knapsack_cost(&self, j: VarId) -> ActiveScalar {
        -self.rc[j.0 as usize]
    }

    pub fn rc_slack(&self, i: ConstraintId) -> ActiveScalar {
        self.rc_slack[i.0 as usize]
    }

    pub fn delta_zero(&self) -> ActiveScalar {
        self.delta_zero
    }

    pub fn rounding_zero(&self, j: VarId) -> bool {
        self.rounding_zero[j.0 as usize]
    }

    pub fn blocked_constraint(&self, i: ConstraintId) -> bool {
        self.blocked_constraint[i.0 as usize]
    }

    pub fn num_rounding_zero_vars(&self) -> usize {
        self.rounding_zero.iter().filter(|&&flag| flag).count()
    }

    pub fn num_vars(&self) -> usize {
        self.rc.len()
    }

    pub fn num_blocked_constraints(&self) -> usize {
        self.blocked_constraint.iter().filter(|&&flag| flag).count()
    }

    pub fn objective_ceiling(&self) -> Option<ActiveScalar> {
        self.objective_ceiling
    }

    pub fn fixed_value(&self, j: VarId) -> Option<bool> {
        self.fixed_value[j.0 as usize]
    }

    pub fn unit_multiplier(&self, j: VarId) -> Option<ActiveScalar> {
        self.fixed_value(j)
            .map(|_| self.unit_multiplier[j.0 as usize])
    }

    // ── Incremental growth ────────────────────────────────────────────────────

    /// Append a new variable with objective coefficient `obj_coeff`.
    /// Initial state: rc1 = obj_coeff, rc0 = 0 (signed = -obj_coeff).
    pub fn push_variable(&mut self, obj_coeff: i64) {
        self.rc.push(ActiveScalar::from_int(-clamp_objective_coeff(
            obj_coeff,
            self.objective_ceiling,
        )));
        self.rounding_zero.push(false);
        self.fixed_value.push(None);
        self.unit_multiplier.push(ActiveScalar::zero());
    }

    /// Append a new constraint (slack dual multiplier = 0).
    pub fn push_constraint(&mut self) {
        self.rc_slack.push(ActiveScalar::zero());
        self.blocked_constraint.push(false);
    }

    // ── Mutators ──────────────────────────────────────────────────────────────

    pub fn set_signed(&mut self, j: VarId, value: ActiveScalar) {
        self.rc[j.0 as usize] = value;
    }

    pub fn set_rc_slack(&mut self, i: ConstraintId, value: ActiveScalar) {
        self.rc_slack[i.0 as usize] = value;
    }

    pub fn set_unit_multiplier(&mut self, j: VarId, value: ActiveScalar) {
        debug_assert!(self.fixed_value(j).is_some());
        self.unit_multiplier[j.0 as usize] = value;
    }

    /// Materialize the derived unit row for `x_j = value` without changing the
    /// current dual value. Reduced-cost fixings use this path: node consistency
    /// already makes the retained value free.
    pub fn materialize_fixing(&mut self, j: VarId, value: bool) {
        // A disagreeing reduced-cost fixing is the explicit signal that the
        // incumbent-improving region is infeasible. Its opposite unit row is an
        // event/proof conclusion, not part of the live bound dual.
        if self.fixed_value(j).is_none() {
            self.fixed_value[j.0 as usize] = Some(value);
        }
    }

    pub fn add_delta_zero(&mut self, delta: ActiveScalar) {
        self.delta_zero += delta;
    }

    /// Bank the reduced cost of a *forced* assignment `x_j = v` into
    /// `delta_zero`, returning the banked amount.
    ///
    /// When bound consistency proves every remaining solution has `x_j = v`,
    /// every such solution pays the cost of that value — `rc1(j)` if `v`, else
    /// `rc0(j)` — so it moves from the variable's reduced cost into the bound
    /// (the elementary projection on the variable's own bound row). Idempotent:
    /// the forced value's reduced cost is zero afterwards, so re-banking the
    /// same fact (e.g. on a closure rebuild) banks nothing.
    pub fn bank_forced_value(&mut self, j: VarId, v: bool) -> ActiveScalar {
        if self.fixed_value(j).is_some_and(|old| old != v) {
            return ActiveScalar::zero();
        }
        self.materialize_fixing(j, v);
        let banked = if v { self.rc1(j) } else { self.rc0(j) };
        if banked <= ActiveScalar::zero() {
            return banked;
        }
        // The three updates are one move: the cost leaves the reduced cost,
        // appears on the unit multiplier, and lands in the bound. Only the
        // whole move keeps the dual feasible, so unless every part of it is
        // representable, none of it happens and nothing is banked. Declining
        // costs bound and nothing else — the fixing itself stands, its unit
        // multiplier simply stays where it was, and a later call can bank it
        // once `delta_zero` has room again.
        let s = self.rc[j.0 as usize];
        let moved = if v {
            s.checked_add(banked)
        } else {
            s.checked_sub(banked)
        };
        let (Some(new_rc), Some(new_multiplier), Some(new_delta_zero)) = (
            moved,
            self.unit_multiplier[j.0 as usize].checked_add(banked),
            self.delta_zero.checked_add(banked),
        ) else {
            return ActiveScalar::zero();
        };
        self.rc[j.0 as usize] = new_rc;
        self.unit_multiplier[j.0 as usize] = new_multiplier;
        self.delta_zero = new_delta_zero;
        banked
    }

    pub fn set_delta_zero(&mut self, value: ActiveScalar) {
        self.delta_zero = value;
    }

    pub fn set_rounding_zero(&mut self, j: VarId, flag: bool) {
        self.rounding_zero[j.0 as usize] = flag;
    }

    pub fn set_blocked_constraint(&mut self, i: ConstraintId, flag: bool) {
        self.blocked_constraint[i.0 as usize] = flag;
    }

    pub fn set_objective_ceiling(&mut self, objective_ceiling: Option<ActiveScalar>) {
        self.objective_ceiling = objective_ceiling;
    }

    pub fn clear_fixing_rows(&mut self) {
        self.fixed_value.fill(None);
        self.unit_multiplier.fill(ActiveScalar::zero());
    }

    /// Reset all rounding-zero flags (called on θ decrease).
    pub fn reset_rounding_zero_flags(&mut self) {
        self.rounding_zero.iter_mut().for_each(|f| *f = false);
    }

    /// Reset all blocked-constraint flags (called on theta decrease).
    pub fn reset_blocked_constraint_flags(&mut self) {
        self.blocked_constraint.iter_mut().for_each(|f| *f = false);
    }

    // ── Box-bound dual canonicalization ───────────────────────────────────────

    /// Cancel the mutual dual mass on one column's box-bound row pair
    /// (`x >= 0` at `lower`, `-x >= -1` at `upper`) into `δ_∅`: the pair
    /// prices `0 >= -1`, so `min(y_l, y_u)` is pure waste. Leaves the
    /// column's reduced cost untouched, so every rc-derived heuristic
    /// (virtual seeding, theta scheduling, knapsack pricing) is unaffected
    /// while `δ_∅` and every `δ_∅ + rc` fixing test get strictly stronger.
    /// Returns `true` when mass moved.
    pub fn cancel_domain_pair_waste(&mut self, lower: ConstraintId, upper: ConstraintId) -> bool {
        let zero = ActiveScalar::zero();
        let y_l = self.rc_slack(lower);
        let y_u = self.rc_slack(upper);
        let both = if y_l < y_u { y_l } else { y_u };
        if both <= zero {
            return false;
        }
        self.set_rc_slack(lower, y_l - both);
        self.set_rc_slack(upper, y_u - both);
        self.delta_zero += both;
        true
    }

    /// Cancel opposing dual mass among one column's two box-bound rows
    /// (`x >= 0` at `lower`, `-x >= -1` at `upper`) and its signed reduced
    /// cost, banking the freed amount into `δ_∅`.
    ///
    /// Three elementary projections, each preserving dual feasibility, the
    /// ledger identity, and `δ_∅ + rc` of every forbidden value:
    /// 1. mass on both rows cancels at pure profit (the pair prices `0 >= -1`);
    /// 2. upper-row dual opposing `rc1` releases `-x >= -1`, raising the
    ///    signed rc toward zero;
    /// 3. lower-row dual opposing `rc0` releases `x >= 0`, lowering the
    ///    signed rc toward zero.
    ///
    /// Steps 2/3 are skipped for fixed columns, whose retained-value cost is
    /// accounted through the unit-multiplier ledger instead.
    ///
    /// Returns `true` when the column's signed reduced cost changed, so
    /// callers can refresh rc-derived caches for the column.
    pub fn harvest_domain_pair(
        &mut self,
        j: VarId,
        lower: ConstraintId,
        upper: ConstraintId,
    ) -> bool {
        let zero = ActiveScalar::zero();
        self.cancel_domain_pair_waste(lower, upper);
        if self.fixed_value(j).is_some() {
            return false;
        }
        let s = self.rc[j.0 as usize];
        let y_u = self.rc_slack(upper);
        if y_u > zero && s < zero {
            let d = if y_u < -s { y_u } else { -s };
            self.set_rc_slack(upper, y_u - d);
            self.rc[j.0 as usize] = s + d;
            self.delta_zero += d;
            return true;
        }
        let y_l = self.rc_slack(lower);
        if y_l > zero && s > zero {
            let d = if y_l < s { y_l } else { s };
            self.set_rc_slack(lower, y_l - d);
            self.rc[j.0 as usize] = s - d;
            self.delta_zero += d;
            return true;
        }
        false
    }

    // ── EPT update with folded node-consistency projection ────────────────────

    /// Apply `rc[j][1] -= k_times_c_j` and fold node-consistency projection
    /// into `delta_zero`. This is the only correct way to update a variable's
    /// reduced cost during an EPT.
    ///
    /// Derivation:
    ///   rc0_before  = max(signed, 0)          (EPT doesn't change rc0 directly)
    ///   rc1_after   = max(-signed, 0) - k_times_c_j   (raw, may be negative)
    ///   shift       = min(rc0_before, rc1_after)
    ///   signed_new  = rc0_before - rc1_after = signed + k_times_c_j
    ///   delta_zero += shift
    ///
    /// When c_j > 0 (k_times_c_j > 0) and the EPT overshoots rc1:
    ///   rc1_after < 0 → shift < 0 → delta_zero decreases (cost).
    /// When c_j < 0 (k_times_c_j < 0) and rc0 > 0:
    ///   rc1_after > 0, both sides positive → shift > 0 → delta_zero increases (gain).
    pub fn apply_ept_variable(&mut self, j: VarId, k_times_c_j: ActiveScalar) {
        let s = self.rc[j.0 as usize];
        let rc0 = if s > ActiveScalar::zero() {
            s
        } else {
            ActiveScalar::zero()
        };
        let rc1 = if s < ActiveScalar::zero() {
            -s
        } else {
            ActiveScalar::zero()
        };
        let rc1_after = rc1 - k_times_c_j;
        let shift = rc0.min(rc1_after);
        self.rc[j.0 as usize] = s + k_times_c_j;
        self.delta_zero += shift;
    }
}

fn clamp_objective_coeff(coeff: i64, objective_ceiling: Option<ActiveScalar>) -> i64 {
    let Some(ceiling) = objective_ceiling else {
        return coeff;
    };
    let cap = ceiling.max(ActiveScalar::zero()).floor_toward_zero();
    coeff.clamp(-cap, cap)
}
