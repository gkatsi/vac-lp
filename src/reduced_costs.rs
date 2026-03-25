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

use num_traits::Zero;

use crate::model::{ConstraintId, VarId};
use crate::rational::{Rational, r};

pub struct ReducedCosts {
    /// Signed reduced cost: rc[j] = rc[j][0] - rc[j][1].
    rc: Vec<Rational>,
    /// Dual multiplier for each constraint (inequality: ≥ 0; equality: any sign).
    rc_slack: Vec<Rational>,
    /// Global lower bound δ_∅.
    delta_zero: Rational,
    /// Set when a variable's rc is too small for progress at current θ.
    rounding_zero: Vec<bool>,
    /// Set when an inequality slack bottlenecks the step size.
    rounding_zero_slack: Vec<bool>,
}

impl ReducedCosts {
    /// Initialise from objective coefficients and constraint count.
    ///
    /// For variable j with `obj[j] = c`:
    ///   rc[j][0] = 0, rc[j][1] = c → signed = -c
    pub fn new(obj: &[i64], num_constraints: usize) -> Self {
        Self {
            rc: obj.iter().map(|&c| r(-c)).collect(),
            rc_slack: vec![Rational::zero(); num_constraints],
            delta_zero: Rational::zero(),
            rounding_zero: vec![false; obj.len()],
            rounding_zero_slack: vec![false; num_constraints],
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Cost of setting x_j = 0:  max(rc_signed, 0).
    #[inline]
    pub fn rc0(&self, j: VarId) -> Rational {
        let s = self.rc[j.0 as usize];
        if s > Rational::zero() {
            s
        } else {
            Rational::zero()
        }
    }

    /// Cost of setting x_j = 1:  max(-rc_signed, 0).
    #[inline]
    pub fn rc1(&self, j: VarId) -> Rational {
        let s = self.rc[j.0 as usize];
        if s < Rational::zero() {
            -s
        } else {
            Rational::zero()
        }
    }

    /// Raw signed value `rc[j][0] - rc[j][1]`.
    #[inline]
    pub fn rc_signed(&self, j: VarId) -> Rational {
        self.rc[j.0 as usize]
    }

    /// Semantic cost of assigning `j = value`, including its explicit
    /// complement variable when one exists.
    #[inline]
    pub fn assignment_cost(
        &self,
        j: VarId,
        value: bool,
        complement_vars: &[Option<VarId>],
    ) -> Rational {
        let own = if value { self.rc1(j) } else { self.rc0(j) };
        match complement_vars.get(j.0 as usize).copied().flatten() {
            Some(k) => {
                if value {
                    own + self.rc0(k)
                } else {
                    own + self.rc1(k)
                }
            }
            None => own,
        }
    }

    /// Knapsack cost `c_j = rc[j][1] - rc[j][0] = -rc_signed`.
    #[inline]
    pub fn knapsack_cost(&self, j: VarId) -> Rational {
        -self.rc[j.0 as usize]
    }

    pub fn rc_slack(&self, i: ConstraintId) -> Rational {
        self.rc_slack[i.0 as usize]
    }

    pub fn delta_zero(&self) -> Rational {
        self.delta_zero
    }

    pub fn rounding_zero(&self, j: VarId) -> bool {
        self.rounding_zero[j.0 as usize]
    }

    pub fn rounding_zero_slack(&self, i: ConstraintId) -> bool {
        self.rounding_zero_slack[i.0 as usize]
    }

    // ── Incremental growth ────────────────────────────────────────────────────

    /// Append a new variable with objective coefficient `obj_coeff`.
    /// Initial state: rc1 = obj_coeff, rc0 = 0 (signed = -obj_coeff).
    pub fn push_variable(&mut self, obj_coeff: i64) {
        self.rc.push(r(-obj_coeff));
        self.rounding_zero.push(false);
    }

    /// Append a new constraint (slack dual multiplier = 0, not rounding-zero).
    pub fn push_constraint(&mut self) {
        self.rc_slack.push(Rational::zero());
        self.rounding_zero_slack.push(false);
    }

    // ── Mutators ──────────────────────────────────────────────────────────────

    pub fn set_signed(&mut self, j: VarId, value: Rational) {
        self.rc[j.0 as usize] = value;
    }

    pub fn set_rc_slack(&mut self, i: ConstraintId, value: Rational) {
        self.rc_slack[i.0 as usize] = value;
    }

    pub fn add_delta_zero(&mut self, delta: Rational) {
        self.delta_zero += delta;
    }

    pub fn set_delta_zero(&mut self, value: Rational) {
        self.delta_zero = value;
    }

    pub fn set_rounding_zero(&mut self, j: VarId, flag: bool) {
        self.rounding_zero[j.0 as usize] = flag;
    }

    pub fn set_rounding_zero_slack(&mut self, i: ConstraintId, flag: bool) {
        self.rounding_zero_slack[i.0 as usize] = flag;
    }

    /// Reset all rounding-zero flags (called on θ decrease).
    pub fn reset_rounding_zero_flags(&mut self) {
        self.rounding_zero.iter_mut().for_each(|f| *f = false);
        self.rounding_zero_slack.iter_mut().for_each(|f| *f = false);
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
    pub fn apply_ept_variable(&mut self, j: VarId, k_times_c_j: Rational) {
        let s = self.rc[j.0 as usize];
        let rc0 = if s > Rational::zero() {
            s
        } else {
            Rational::zero()
        };
        let rc1 = if s < Rational::zero() {
            -s
        } else {
            Rational::zero()
        };
        let rc1_after = rc1 - k_times_c_j;
        let shift = rc0.min(rc1_after);
        self.rc[j.0 as usize] = s + k_times_c_j;
        self.delta_zero += shift;
    }
}
