//! Conflict analysis and direction computation (§2.4).
//!
//! Extracts an improving direction from a conflicting constraint via
//! CDCL-style backward trail traversal with complement substitution and
//! resolution.

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::model::{ConstraintId, VarId};
use crate::rational::{Rational, checked_add, checked_div, checked_mul};
use crate::reduced_costs::ReducedCosts;
use crate::sparse::ConstraintMatrix;
use crate::ticks::{
    TickCounter,
    costs::{RESOLUTION_ALPHA, RESOLUTION_BETA},
};
use crate::trail::{Reason, Trail};

/// Dense direction representation (§4.6).
///
/// Stores `Σ_j c_j × x_j + Σ_i d_i × s_i = R`. Uses dirty lists so the
/// dense arrays can be reset in O(dirty) rather than O(all) time.
pub struct Direction {
    /// Dense coefficient array indexed by VarId.
    coeff: Vec<Rational>,
    /// Dense slack coefficient array indexed by ConstraintId.
    slack_coeff: Vec<Rational>,
    /// Dense equality resolution weight indexed by ConstraintId.
    eq_weight: Vec<Rational>,
    /// Right-hand side.
    pub rhs: Rational,
    /// Variables with non-zero (or recently non-zero) coeff.
    dirty_vars: Vec<VarId>,
    /// Constraints with non-zero (or recently non-zero) slack_coeff.
    dirty_slacks: Vec<ConstraintId>,
    /// Equality constraints with non-zero (or recently non-zero) eq_weight.
    dirty_eq_weights: Vec<ConstraintId>,
}

impl Direction {
    /// Allocate a fresh direction buffer sized for `num_vars` variables and
    /// `num_constraints` constraints. Allocated once and reused via `reset`.
    pub fn new(num_vars: usize, num_constraints: usize) -> Self {
        let zero = Rational::zero();
        Self {
            coeff: vec![zero; num_vars],
            slack_coeff: vec![zero; num_constraints],
            eq_weight: vec![zero; num_constraints],
            rhs: zero,
            dirty_vars: Vec::new(),
            dirty_slacks: Vec::new(),
            dirty_eq_weights: Vec::new(),
        }
    }

    /// Coefficient `c_j` of variable `j`.
    #[inline]
    pub fn coeff(&self, j: VarId) -> Rational {
        self.coeff[j.0 as usize]
    }

    /// Slack coefficient `d_i` for inequality constraint `i`.
    #[inline]
    pub fn slack_coeff(&self, i: ConstraintId) -> Rational {
        self.slack_coeff[i.0 as usize]
    }

    /// Equality resolution weight for constraint `i`.
    #[inline]
    pub fn eq_weight(&self, i: ConstraintId) -> Rational {
        self.eq_weight[i.0 as usize]
    }

    /// Variables with possibly non-zero coefficients (may contain duplicates
    /// or zero-valued entries; callers should filter).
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

    /// Reset the direction to zero, ready for the next conflict analysis.
    /// O(dirty) cost — does not clear the full dense arrays.
    pub fn reset(&mut self) {
        let zero = Rational::zero();
        for &j in &self.dirty_vars {
            self.coeff[j.0 as usize] = zero;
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
    }
}

/// Result of conflict analysis.
pub enum ConflictAnalysisResult {
    /// Direction was successfully computed; `dir.rhs > 0`.
    Ok,
    /// Analysis was aborted: arithmetic overflow or `R ≤ 0`.
    Abort,
}

/// Analyse the conflict at `conflict_c` and fill `dir` with the resulting
/// direction. Internally resets `dir` before use.
///
/// `overshoot = true` means the conflict was an overshoot (equality,
/// `LHS_min > residual`, σ = −1); `false` means undershoot (σ = +1).
///
/// RC-fixed variables (those with `rc_fixed_set[j] = Some(v)`) are treated as
/// absent: their constant contribution `σ · a_j · v` is folded into the RHS
/// instead of adding them to the direction.
#[allow(clippy::too_many_arguments)]
pub fn analyze_conflict(
    conflict_c: ConstraintId,
    overshoot: bool,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    theta: Rational,
    dir: &mut Direction,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
) -> ConflictAnalysisResult {
    dir.reset();

    let zero = Rational::zero();
    let sigma: Rational = if overshoot {
        Rational::from(-1i64)
    } else {
        Rational::from(1i64)
    };

    // ── Initialise direction from conflicting constraint ───────────────────

    for (j, a_j) in matrix.row(conflict_c) {
        let c_j = sigma * Rational::from(a_j);
        if c_j == zero {
            continue;
        }
        // RC-fixed: substitute constant value into RHS; don't add to direction.
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            dir.rhs -= c_j * Rational::from(v as i64);
            continue;
        }
        if dir.coeff[j.0 as usize] == zero {
            dir.dirty_vars.push(j);
        }
        dir.coeff[j.0 as usize] = c_j;
    }

    if matrix.is_equality(conflict_c) {
        dir.eq_weight[conflict_c.0 as usize] = sigma;
        dir.dirty_eq_weights.push(conflict_c);
    } else {
        dir.slack_coeff[conflict_c.0 as usize] = -sigma;
        dir.dirty_slacks.push(conflict_c);
    }

    dir.rhs = sigma * Rational::from(matrix.rhs(conflict_c));

    // ── Resolution loop ────────────────────────────────────────────────────
    //
    // Walk the trail backwards (latest → earliest). For each variable j on
    // the trail, if j is in the current direction with active_rc < θ, process
    // it immediately. Variables added to the direction by Propagated resolution
    // are always at earlier trail positions, so a single backwards pass
    // processes them in the correct order — O(trail + total_row_sizes).

    for j in trail.iter_rev() {
        let c_j = dir.coeff[j.0 as usize];
        if c_j == zero {
            continue;
        }
        // RC-fixed variable introduced during resolution: substitute and eliminate.
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            dir.rhs -= c_j * Rational::from(v as i64);
            dir.coeff[j.0 as usize] = zero;
            continue;
        }
        if rc.rounding_zero(j) {
            continue;
        }
        let active_rc = if c_j > zero { rc.rc1(j) } else { rc.rc0(j) };
        if active_rc >= theta {
            continue;
        }

        match trail.reason(j) {
            Reason::Decision => {
                // Complement substitution: x_j = 1 - (1-x_j).
                // R -= c_j (use old c_j), then negate c_j.
                dir.rhs -= c_j;
                dir.coeff[j.0 as usize] = -c_j;
                // j remains in dirty_vars (coeff flipped, still non-zero)
            }
            Reason::Propagated(e_id) => {
                // Collect E's row once (used for tick charge and iteration).
                let e_row: Vec<(VarId, i64)> = matrix.row(e_id).collect();
                let nnz = e_row.len() as u64;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * nnz + RESOLUTION_BETA,
                    "conflict_resolution"
                );

                // Find a_{E,j}.
                let a_e_j = e_row
                    .iter()
                    .find(|(k, _)| *k == j)
                    .map(|(_, a)| *a)
                    .expect("explaining constraint must contain resolved variable");

                // λ = -c_j / a_{E,j}
                let lambda = match checked_div(-c_j, Rational::from(a_e_j)) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };

                // Update other variables in E.
                for &(k, a_k) in &e_row {
                    if k == j {
                        continue;
                    }
                    let term = match checked_mul(lambda, Rational::from(a_k)) {
                        Ok(v) => v,
                        Err(_) => return ConflictAnalysisResult::Abort,
                    };
                    let old = dir.coeff[k.0 as usize];
                    let new_val = match checked_add(old, term) {
                        Ok(v) => v,
                        Err(_) => return ConflictAnalysisResult::Abort,
                    };
                    if old == zero && new_val != zero {
                        dir.dirty_vars.push(k);
                    }
                    dir.coeff[k.0 as usize] = new_val;
                }

                // Zero out resolved variable.
                dir.coeff[j.0 as usize] = zero;

                // Update slack or eq_weight for E.
                if matrix.is_equality(e_id) {
                    let old_ew = dir.eq_weight[e_id.0 as usize];
                    let new_ew = match checked_add(old_ew, lambda) {
                        Ok(v) => v,
                        Err(_) => return ConflictAnalysisResult::Abort,
                    };
                    if old_ew == zero && new_ew != zero {
                        dir.dirty_eq_weights.push(e_id);
                    }
                    dir.eq_weight[e_id.0 as usize] = new_ew;
                } else {
                    // d_E += λ × (−1)
                    let old_sc = dir.slack_coeff[e_id.0 as usize];
                    let new_sc = match checked_add(old_sc, -lambda) {
                        Ok(v) => v,
                        Err(_) => return ConflictAnalysisResult::Abort,
                    };
                    if old_sc == zero && new_sc != zero {
                        dir.dirty_slacks.push(e_id);
                    }
                    dir.slack_coeff[e_id.0 as usize] = new_sc;
                }

                // Update RHS: R += λ × b_E.
                let b_e = Rational::from(matrix.rhs(e_id));
                let rhs_delta = match checked_mul(lambda, b_e) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                dir.rhs = match checked_add(dir.rhs, rhs_delta) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
            }
        }
    }

    // Defensive check: discard direction if R ≤ 0.
    if dir.rhs <= zero {
        return ConflictAnalysisResult::Abort;
    }

    ConflictAnalysisResult::Ok
}
