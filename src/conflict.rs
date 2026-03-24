//! Conflict analysis and direction computation (§2.4).
//!
//! Extracts an improving direction from a conflicting constraint via
//! CDCL-style backward trail traversal with complement substitution and
//! resolution.

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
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
#[derive(Clone)]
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
    marked: &mut [bool],
    exclude: Option<VarId>,
) {
    for (j, a_j) in matrix.row(c_id) {
        if Some(j) == exclude || !trail.is_fixed(j) {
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
            marked[j.0 as usize] = true;
        }
    }
}

/// Analyse the conflict at `conflict_c` and fill `dir` with the resulting
/// direction. Internally resets `dir` before use.
///
/// `kind` determines σ: `Overshoot` → σ = −1, otherwise σ = +1.
///
/// RC-fixed variables (those with `rc_fixed_set[j] = Some(v)`) are treated as
/// absent: their constant contribution `σ · a_j · v` is folded into the RHS
/// instead of adding them to the direction.
#[allow(clippy::too_many_arguments)]
pub fn analyze_conflict(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    theta: Rational,
    dir: &mut Direction,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    var_names: &[String],
) -> ConflictAnalysisResult {
    dir.reset();

    let vname = |j: VarId| -> String {
        var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };

    let zero = Rational::zero();
    let sigma: Rational = if kind.overshoot() {
        Rational::from(-1i64)
    } else {
        Rational::from(1i64)
    };

    // ── Initialise direction from conflicting constraint ───────────────────

    dir.rhs = sigma * Rational::from(matrix.rhs(conflict_c));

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

    {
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
        eprintln!(
            "[CA] init: conflict C{} ({}{}{}) {} rhs={}",
            conflict_c.0,
            lhs,
            rel,
            matrix.rhs(conflict_c),
            match kind {
                ConflictKind::Undershoot => "undershoot",
                ConflictKind::Overshoot => "overshoot",
                ConflictKind::LpDual => "LP-dual",
            },
            dir.rhs,
        );

        // Print reduced costs of variables in the conflict constraint.
        if kind == ConflictKind::LpDual {
            // Collect unfixed variables with their knapsack ratio c_j/a_j, sorted.
            let mut vars: Vec<(VarId, i64, Rational)> = matrix
                .row(conflict_c)
                .filter(|&(k, _)| !trail.is_fixed(k))
                .map(|(k, a)| (k, a, rc.knapsack_cost(k)))
                .collect();
            vars.sort_by(|a, b| {
                let ra = if a.1 != 0 {
                    a.2 / Rational::from(a.1)
                } else {
                    Rational::from(i64::MAX)
                };
                let rb = if b.1 != 0 {
                    b.2 / Rational::from(b.1)
                } else {
                    Rational::from(i64::MAX)
                };
                ra.cmp(&rb)
            });
            // Greedy scan to find the split variable (same logic as knapsack solver).
            let mut residual = Rational::from(matrix.rhs(conflict_c));
            for &(k, a_k, _) in &vars {
                if trail.is_fixed(k) && trail.value(k) == Some(true) {
                    residual -= Rational::from(a_k);
                }
            }
            let mut remaining = residual;
            let mut split_id: Option<VarId> = None;
            for &(k, a_k, _) in &vars {
                let contribution = Rational::from(a_k);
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
                    let ratio = if a != 0 {
                        format!("{}", c / Rational::from(a))
                    } else {
                        "∞".to_string()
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
            eprintln!(
                "[CA] LP-dual vars (sorted by ratio): rc_slack={}",
                rc.rc_slack(conflict_c),
            );
            for p in &parts {
                eprintln!("[CA]   {}", p);
            }
        } else {
            let parts: Vec<String> = matrix
                .row(conflict_c)
                .map(|(k, _)| format!("{}(rc0={} rc1={})", vname(k), rc.rc0(k), rc.rc1(k),))
                .collect();
            eprintln!("[CA] rcs: {}", parts.join(" "));
        }
    }

    // ── Resolution loop ────────────────────────────────────────────────────
    //
    // Walk the trail backwards (latest → earliest). For each variable j on
    // the trail, if j is in the current direction with active_rc < θ, process
    // it immediately. Variables added to the direction by Propagated resolution
    // are always at earlier trail positions, so a single backwards pass
    // processes them in the correct order — O(trail + total_row_sizes).
    //
    // Each constraint is used at most once for resolution. Re-using a constraint
    // would cancel the RHS contribution from the first use (same multipliers,
    // opposite sign), driving R toward 0. The conflict constraint is pre-marked
    // used to prevent circular resolution; this also subsumes the earlier
    // `e_id == conflict_c` guard.
    let nc = matrix.num_constraints();
    let mut used_for_resolution = vec![false; nc];
    used_for_resolution[conflict_c.0 as usize] = true;

    // ── Clausal reason marking ──────────────────────────────────────────
    //
    // Only resolve variables that are part of the "removal chain": literals
    // whose trail assignment *decreases* the slack of the conflicting (or
    // explaining) constraint. This prevents resolution from pulling in
    // variables through equality constraints that don't contribute to the
    // conflict, which would introduce zero-breakpoint variables and cause
    // infinite k=0 discard loops.
    let nv = dir.coeff.len();
    let mut marked = vec![false; nv];
    mark_reason(
        conflict_c,
        kind.overshoot(),
        matrix,
        trail,
        &mut marked,
        None,
    );
    eprintln!(
        "[CA] reason: {}",
        marked
            .iter()
            .enumerate()
            .filter(|&(_, &m)| m)
            .map(|(i, _)| vname(VarId(i as u32)))
            .collect::<Vec<_>>()
            .join(", ")
    );

    for j in trail.iter_rev() {
        let c_j = dir.coeff[j.0 as usize];
        if c_j == zero {
            continue;
        }
        // RC-fixed variable introduced during resolution: substitute and eliminate.
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            eprintln!(
                "[CA] {}: rc-fixed={}, substitute c_j={} → rhs {}->{}",
                vname(j),
                v as u8,
                c_j,
                dir.rhs,
                dir.rhs - c_j * Rational::from(v as i64)
            );
            dir.rhs -= c_j * Rational::from(v as i64);
            dir.coeff[j.0 as usize] = zero;
            continue;
        }
        if rc.rounding_zero(j) {
            eprintln!("[CA] {}: skip (rounding_zero)", vname(j));
            continue;
        }
        let active_rc = if c_j > zero { rc.rc1(j) } else { rc.rc0(j) };
        if active_rc >= theta {
            eprintln!(
                "[CA] {}: skip (active_rc={} >= theta={})",
                vname(j),
                active_rc,
                theta
            );
            continue;
        }
        match trail.reason(j) {
            Reason::Decision => {
                // Complement substitution: x_j = 1 - (1-x_j).
                // R -= c_j (use old c_j), then negate c_j.
                // No marking check: complement substitution is always safe
                // (doesn't introduce new variables into the direction).
                eprintln!(
                    "[CA] {}: complement-subst c_j={} → -{}, rhs {}->{}",
                    vname(j),
                    c_j,
                    c_j,
                    dir.rhs,
                    dir.rhs - c_j
                );
                dir.rhs -= c_j;
                dir.coeff[j.0 as usize] = -c_j;
                // j remains in dirty_vars (coeff flipped, still non-zero)
            }
            Reason::Propagated(e_id) => {
                // Only resolve variables that are in the clausal reason.
                // This prevents resolution from pulling in zero-breakpoint
                // variables through equality constraints that don't contribute
                // to the conflict.
                if !marked[j.0 as usize] {
                    eprintln!("[CA] {}: skip (not in clausal reason)", vname(j));
                    continue;
                }
                // Each constraint is used at most once. Re-using a constraint
                // would cancel the RHS gain from the first use (second λ is
                // the negative of the first). The conflict constraint is
                // pre-marked, so this also covers the circular-resolution case.
                if used_for_resolution[e_id.0 as usize] {
                    eprintln!(
                        "[CA] {}: skip (C{} already used for resolution)",
                        vname(j),
                        e_id.0
                    );
                    continue;
                }
                used_for_resolution[e_id.0 as usize] = true;
                // Collect E's row once (used for tick charge and iteration).
                let e_row: Vec<(VarId, i64)> = matrix.row(e_id).collect();
                eprintln!(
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
                    "conflict_resolution"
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
                // Overshoot forcing (equality only): the complement.
                let val_j = trail.value(j).unwrap_or(false);
                let prop_overshoot = matrix.is_equality(e_id) && ((a_e_j > 0) != val_j);
                mark_reason(e_id, prop_overshoot, matrix, trail, &mut marked, Some(j));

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
                let old_rhs = dir.rhs;
                dir.rhs = match checked_add(dir.rhs, rhs_delta) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                eprintln!(
                    "[CA]   λ={} rhs: {}→{}  dir: {}",
                    lambda,
                    old_rhs,
                    dir.rhs,
                    dir.dirty_vars
                        .iter()
                        .filter(|&&k| dir.coeff[k.0 as usize] != zero)
                        .map(|&k| format!("{}={}", vname(k), dir.coeff[k.0 as usize]))
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
        }
    }

    // Defensive check: discard direction if R ≤ 0.
    if dir.rhs <= zero {
        eprintln!("[CA] abort: R={} <= 0", dir.rhs);
        return ConflictAnalysisResult::Abort;
    }

    eprintln!(
        "[CA] done: rhs={} vars: {}",
        dir.rhs,
        dir.dirty_vars
            .iter()
            .filter(|&&j| dir.coeff[j.0 as usize] != zero)
            .map(|&j| format!("{}={}", vname(j), dir.coeff[j.0 as usize]))
            .collect::<Vec<_>>()
            .join(", ")
    );
    ConflictAnalysisResult::Ok
}

/// Analyse a propagated literal at the root and derive a direction from its
/// explanation chain.
///
/// The resulting direction keeps `target` in the row and resolves away earlier
/// propagated antecedents through their reason constraints, producing a valid
/// aggregate certificate over the original constraints.
#[allow(clippy::too_many_arguments)]
pub fn analyze_propagation(
    target: VarId,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    dir: &mut Direction,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    root_certificates: &[Option<Direction>],
    _var_names: &[String],
) -> ConflictAnalysisResult {
    dir.reset();

    let zero = Rational::zero();
    let val_target = match trail.value(target) {
        Some(v) => v,
        None => return ConflictAnalysisResult::Abort,
    };
    let reason_c = match trail.reason(target) {
        Reason::Propagated(c_id) => c_id,
        Reason::Decision => return ConflictAnalysisResult::Abort,
    };

    let reason_row: Vec<(VarId, i64)> = matrix.row(reason_c).collect();
    let a_reason_target = reason_row
        .iter()
        .find(|(k, _)| *k == target)
        .map(|(_, a)| *a)
        .expect("explaining constraint must contain target");
    let prop_overshoot = matrix.is_equality(reason_c) && ((a_reason_target > 0) != val_target);
    let sigma: Rational = if prop_overshoot {
        Rational::from(-1i64)
    } else {
        Rational::from(1i64)
    };

    dir.rhs = sigma * Rational::from(matrix.rhs(reason_c));
    for &(j, a_j) in &reason_row {
        let c_j = sigma * Rational::from(a_j);
        if c_j == zero {
            continue;
        }
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            dir.rhs -= c_j * Rational::from(v as i64);
            continue;
        }
        if dir.coeff[j.0 as usize] == zero {
            dir.dirty_vars.push(j);
        }
        dir.coeff[j.0 as usize] = c_j;
    }

    if matrix.is_equality(reason_c) {
        dir.eq_weight[reason_c.0 as usize] = sigma;
        dir.dirty_eq_weights.push(reason_c);
    } else {
        dir.slack_coeff[reason_c.0 as usize] = -sigma;
        dir.dirty_slacks.push(reason_c);
    }

    let nc = matrix.num_constraints();
    let mut used_for_resolution = vec![false; nc];
    used_for_resolution[reason_c.0 as usize] = true;

    let nv = dir.coeff.len();
    let mut marked = vec![false; nv];
    mark_reason(
        reason_c,
        prop_overshoot,
        matrix,
        trail,
        &mut marked,
        Some(target),
    );

    let resolve_with_certificate =
        |j: VarId, cert: &Direction, dir: &mut Direction| -> ConflictAnalysisResult {
            let gamma = cert.coeff(j);
            if gamma == zero {
                return ConflictAnalysisResult::Abort;
            }
            let lambda = match checked_div(-dir.coeff[j.0 as usize], gamma) {
                Ok(v) => v,
                Err(_) => return ConflictAnalysisResult::Abort,
            };

            dir.coeff[j.0 as usize] = zero;

            let rhs_delta = match checked_mul(lambda, cert.rhs) {
                Ok(v) => v,
                Err(_) => return ConflictAnalysisResult::Abort,
            };
            dir.rhs = match checked_add(dir.rhs, rhs_delta) {
                Ok(v) => v,
                Err(_) => return ConflictAnalysisResult::Abort,
            };

            for &i in cert.dirty_slacks() {
                let d_i = cert.slack_coeff(i);
                if d_i == zero {
                    continue;
                }
                let term = match checked_mul(lambda, d_i) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                let old = dir.slack_coeff(i);
                let new_val = match checked_add(old, term) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                if old == zero && new_val != zero {
                    dir.dirty_slacks.push(i);
                }
                dir.slack_coeff[i.0 as usize] = new_val;
            }

            for &i in cert.dirty_eq_weights() {
                let w_i = cert.eq_weight(i);
                if w_i == zero {
                    continue;
                }
                let term = match checked_mul(lambda, w_i) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                let old = dir.eq_weight(i);
                let new_val = match checked_add(old, term) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };
                if old == zero && new_val != zero {
                    dir.dirty_eq_weights.push(i);
                }
                dir.eq_weight[i.0 as usize] = new_val;
            }

            ConflictAnalysisResult::Ok
        };

    let mut elimination_steps = 0usize;
    loop {
        elimination_steps += 1;
        if elimination_steps > nc + nv {
            return ConflictAnalysisResult::Abort;
        }
        let vars_on_trail: Vec<VarId> = dir
            .dirty_vars
            .iter()
            .copied()
            .filter(|&j| j != target && dir.coeff[j.0 as usize] != zero && trail.is_fixed(j))
            .collect();
        let Some(j) = trail.latest_in_trail(&vars_on_trail) else {
            break;
        };

        let c_j = dir.coeff[j.0 as usize];
        if c_j == zero {
            continue;
        }
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            dir.rhs -= c_j * Rational::from(v as i64);
            dir.coeff[j.0 as usize] = zero;
            continue;
        }
        if let Some(cert) = root_certificates.get(j.0 as usize).and_then(Option::as_ref) {
            if matches!(
                resolve_with_certificate(j, cert, dir),
                ConflictAnalysisResult::Abort
            ) {
                return ConflictAnalysisResult::Abort;
            }
            continue;
        }

        match trail.reason(j) {
            Reason::Decision => {
                let val = if trail.value(j) == Some(true) {
                    1i64
                } else {
                    0i64
                };
                dir.rhs -= c_j * Rational::from(val);
                dir.coeff[j.0 as usize] = zero;
            }
            Reason::Propagated(e_id) => {
                if !marked[j.0 as usize] {
                    let val = if trail.value(j) == Some(true) {
                        1i64
                    } else {
                        0i64
                    };
                    dir.rhs -= c_j * Rational::from(val);
                    dir.coeff[j.0 as usize] = zero;
                    continue;
                }
                if used_for_resolution[e_id.0 as usize] {
                    return ConflictAnalysisResult::Abort;
                }
                used_for_resolution[e_id.0 as usize] = true;

                let e_row: Vec<(VarId, i64)> = matrix.row(e_id).collect();
                let nnz = e_row.len() as u64;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * nnz + RESOLUTION_BETA,
                    "propagation_resolution"
                );

                let a_e_j = e_row
                    .iter()
                    .find(|(k, _)| *k == j)
                    .map(|(_, a)| *a)
                    .expect("explaining constraint must contain resolved variable");

                let val_j = trail.value(j).unwrap_or(false);
                let e_overshoot = matrix.is_equality(e_id) && ((a_e_j > 0) != val_j);
                mark_reason(e_id, e_overshoot, matrix, trail, &mut marked, Some(j));

                let lambda = match checked_div(-c_j, Rational::from(a_e_j)) {
                    Ok(v) => v,
                    Err(_) => return ConflictAnalysisResult::Abort,
                };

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
                dir.coeff[j.0 as usize] = zero;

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

                let rhs_delta = match checked_mul(lambda, Rational::from(matrix.rhs(e_id))) {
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

    let target_coeff = dir.coeff[target.0 as usize];
    if dir.rhs <= zero || target_coeff == zero {
        return ConflictAnalysisResult::Abort;
    }
    if (val_target && target_coeff <= zero) || (!val_target && target_coeff >= zero) {
        return ConflictAnalysisResult::Abort;
    }
    if dir
        .dirty_vars
        .iter()
        .any(|&j| j != target && dir.coeff[j.0 as usize] != zero)
    {
        return ConflictAnalysisResult::Abort;
    }

    ConflictAnalysisResult::Ok
}
