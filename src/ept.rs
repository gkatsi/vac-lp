//! EPT (Edge-Point Transition) step-size computation and application (§2.5).
//!
//! Given a direction from conflict analysis, computes the optimal step size k
//! and applies the EPT update to reduced costs.

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::Direction;
use crate::rational::{Rational, checked_add_wide, checked_mul_wide};
use crate::reduced_costs::ReducedCosts;
use crate::ticks::{
    TickCounter,
    costs::{EPT_ALPHA, KNAPSACK_SORT_ALPHA, KNAPSACK_SORT_BETA},
};

#[derive(Default)]
pub struct EptBuffers {
    breakpoints: Vec<(Rational, Rational)>,
    var_updates: Vec<(crate::model::VarId, Rational)>,
    rounding_offenders: Vec<crate::model::VarId>,
    slack_updates: Vec<(crate::model::ConstraintId, Rational)>,
    eq_updates: Vec<(crate::model::ConstraintId, Rational)>,
}

/// Outcome of step-size computation.
#[derive(Debug)]
pub enum EptStepResult {
    /// Proceed with this positive step size.
    Step(Rational),
    /// Optimal k is 0 — direction provides no progress; caller should discard it.
    Discard,
    /// Slope stays positive after all breakpoints and no hard constraint bounds k
    /// — the LP is (primal) infeasible.
    Infeasible,
}

fn effective_rhs(dir: &Direction, rc_fixed_set: &[Option<bool>]) -> Option<Rational> {
    let mut rhs = dir.rhs;
    for &j in dir.dirty_vars() {
        let c_j = dir.coeff(j);
        if c_j == Rational::zero() {
            continue;
        }
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            rhs = checked_add_wide(rhs, -c_j * Rational::from(v as i64))?;
        }
    }
    Some(rhs)
}

/// Compute the optimal EPT step size along `dir`.
///
/// Performs the piecewise-linear sweep:
/// 1. Hard constraints from `d_i > 0` inequality slacks (k ≤ rc_slack[i] / d_i).
/// 2. Breakpoints from direction variables (positive-coeff breakpoints at rc1/c_j,
///    negative-coeff breakpoints at rc0/|c_j|).
pub fn compute_step_size(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
) -> EptStepResult {
    let mut buffers = EptBuffers::default();
    compute_step_size_with_buffers(dir, rc, ticks, rc_fixed_set, &mut buffers)
}

pub fn compute_step_size_with_buffers(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) -> EptStepResult {
    let zero = Rational::zero();

    // ── Step 1: Compute hard_cap from d_i > 0 slacks ──────────────────────

    let mut hard_cap: Option<Rational> = None;
    for &i in dir.dirty_slacks() {
        let d_i = dir.slack_coeff(i);
        if d_i > zero {
            let cap = rc.rc_slack(i) / d_i;
            hard_cap = Some(match hard_cap {
                None => cap,
                Some(prev) => prev.min(cap),
            });
        }
    }

    // ── Step 2: Zero hard_cap is a solver bug ────────────────────────────

    if hard_cap == Some(zero) {
        let offenders: Vec<_> = dir
            .dirty_slacks()
            .iter()
            .filter(|&&i| dir.slack_coeff(i) > zero && rc.rc_slack(i) == zero)
            .map(|&i| format!("C{}:d={}", i.0, dir.slack_coeff(i)))
            .collect();
        panic!(
            "compute_step_size: slack bottleneck forces k=0 (bug): {}",
            offenders.join(", ")
        );
    }

    // ── Step 3: Collect breakpoints and compute initial slope ─────────────

    let n_nonzero = dir
        .dirty_vars()
        .iter()
        .filter(|&&j| dir.coeff(j) != zero)
        .count() as u64;

    if n_nonzero > 0 {
        let log2n = (u64::BITS - n_nonzero.leading_zeros()) as u64;
        charge_span!(
            ticks,
            KNAPSACK_SORT_ALPHA * n_nonzero * log2n + KNAPSACK_SORT_BETA * n_nonzero,
            "knapsack_sort"
        );
    }

    let Some(rhs) = effective_rhs(dir, rc_fixed_set) else {
        return EptStepResult::Discard;
    };
    buffers.breakpoints.clear();
    let mut slope = rhs; // initial slope = effective R (starts with zero c_j<0 contribution)

    for &j in dir.dirty_vars() {
        let c_j = dir.coeff(j);
        if c_j == zero {
            continue;
        }
        // RC-fixed: infinite reduced cost in the forbidden direction → no breakpoint.
        if rc_fixed_set.get(j.0 as usize).copied().flatten().is_some() {
            continue;
        }
        if c_j > zero {
            // Breakpoint where rc1(j) is exhausted.
            let k_val = rc.rc1(j) / c_j;
            buffers.breakpoints.push((k_val, -c_j));
        } else {
            // c_j < 0: gain |c_j| per unit of k until rc0(j) is exhausted.
            let abs_c = -c_j;
            slope += abs_c; // initial slope includes gain from this direction term
            let k_val = rc.rc0(j) / abs_c;
            buffers.breakpoints.push((k_val, -abs_c));
        }
    }

    buffers
        .breakpoints
        .sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

    // Debug: show slope profile for large steps
    {
        let big = Rational::from(1_000_000i64);
        if buffers.breakpoints.last().is_some_and(|(k, _)| *k > big) {
            let n_pos = buffers
                .breakpoints
                .iter()
                .filter(|(_, d)| *d < zero)
                .count();
            let n_neg = buffers
                .breakpoints
                .iter()
                .filter(|(_, d)| *d > zero)
                .count();
            let small_pos = buffers
                .breakpoints
                .iter()
                .filter(|&&(k, d)| d < zero && k < big)
                .count();
            crate::debug_eprintln!(
                "[STEP] rhs={} slope_init={} n_pos={} n_neg={} small_pos_breakpoints={}",
                rhs,
                slope,
                n_pos,
                n_neg,
                small_pos,
            );
            // Show first 10 breakpoints
            for (i, (k_t, d)) in buffers.breakpoints.iter().enumerate().take(10) {
                crate::debug_eprintln!("[STEP]   bp[{}] k={} delta={}", i, k_t, d);
            }
            if buffers.breakpoints.len() > 10 {
                crate::debug_eprintln!("[STEP]   ... {} more", buffers.breakpoints.len() - 10);
                // Show last 3
                for (i, (k_t, d)) in buffers
                    .breakpoints
                    .iter()
                    .enumerate()
                    .rev()
                    .take(3)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    crate::debug_eprintln!("[STEP]   bp[{}] k={} delta={}", i, k_t, d);
                }
            }
        }
    }

    // ── Step 4: Sweep ─────────────────────────────────────────────────────

    for (k_t, delta) in &buffers.breakpoints {
        // Hard cap takes priority over the next breakpoint.
        if let Some(cap) = hard_cap
            && cap < *k_t
        {
            return EptStepResult::Step(cap);
        }
        slope += delta;
        if slope <= zero {
            return if *k_t > zero {
                EptStepResult::Step(*k_t)
            } else {
                EptStepResult::Discard
            };
        }
    }

    // Slope still positive after all breakpoints.
    match hard_cap {
        Some(cap) if cap > zero => EptStepResult::Step(cap),
        _ => EptStepResult::Infeasible,
    }
}

/// Apply the EPT update for step size `k` along `dir`.
///
/// Updates:
/// - Each dirty variable j: `apply_ept_variable(j, k × c_j)` (updates rc and δ_∅ projection).
/// - Each dirty inequality slack i: `rc_slack[i] -= k × d_i`.
/// - Each dirty equality weight i: `rc_slack[i] += k × eq_weight[i]`.
/// - `δ_∅ += k × R`.
///
/// Returns `true` on success, `false` if any intermediate value overflows i64.
/// On overflow, dirty variables are flagged `rounding_zero` and no updates are
/// applied, so the caller should treat this as a discard.
pub fn apply_ept(
    dir: &Direction,
    k: Rational,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
) -> bool {
    let mut buffers = EptBuffers::default();
    apply_ept_with_buffers(dir, k, rc, ticks, rc_fixed_set, &mut buffers)
}

pub fn apply_ept_with_buffers(
    dir: &Direction,
    k: Rational,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) -> bool {
    let zero = Rational::zero();
    let rc_limit = Rational::from(i64::MAX / 4);

    // ── Helper: non-variable overflow in apply_ept is a bug ──────────────
    macro_rules! overflow {
        () => {{
            panic!(
                "apply_ept: overflow with k={} rhs={} — step size too large (bug in compute_step_size or conflict analysis)",
                k, dir.rhs
            );
        }};
    }

    buffers.rounding_offenders.clear();

    // Charge for updating dirty variables (excluding RC-fixed ones).
    let n_dirty = dir
        .dirty_vars()
        .iter()
        .filter(|&&j| {
            dir.coeff(j) != zero && rc_fixed_set.get(j.0 as usize).copied().flatten().is_none()
        })
        .count() as u64;
    charge_span!(ticks, EPT_ALPHA * n_dirty, "ept_apply");

    // ── Pre-check all operations before mutating state ──────────────────

    // Pre-check per-variable updates: k * c_j and the resulting signed rc.
    buffers.var_updates.clear();
    let mut dz_increment = zero;

    for &j in dir.dirty_vars() {
        let c_j = dir.coeff(j);
        if c_j == zero || rc_fixed_set.get(j.0 as usize).copied().flatten().is_some() {
            continue;
        }

        let k_cj = match checked_mul_wide(k, c_j) {
            Some(v) => v,
            None => {
                buffers.rounding_offenders.push(j);
                continue;
            }
        };

        let s = rc.rc_signed(j);
        let rc0 = if s > zero { s } else { zero };
        let rc1 = if s < zero { -s } else { zero };

        let rc1_after = match checked_add_wide(rc1, -k_cj) {
            Some(v) => v,
            None => {
                buffers.rounding_offenders.push(j);
                continue;
            }
        };
        let shift = rc0.min(rc1_after);

        let new_s = match checked_add_wide(s, k_cj) {
            Some(v) => v,
            None => {
                buffers.rounding_offenders.push(j);
                continue;
            }
        };

        // Reject if new rc would leave insufficient headroom for downstream ops.
        // i64::MAX / 4 keeps a 4× safety margin for cross-multiplications.
        if new_s > rc_limit || new_s < -rc_limit {
            buffers.rounding_offenders.push(j);
            continue;
        }

        dz_increment = match checked_add_wide(dz_increment, shift) {
            Some(v) => v,
            None => overflow!(),
        };

        buffers.var_updates.push((j, new_s));
    }

    if !buffers.rounding_offenders.is_empty() {
        buffers.rounding_offenders.sort_unstable();
        buffers.rounding_offenders.dedup();
        for &j in &buffers.rounding_offenders {
            rc.set_rounding_zero(j, true);
        }
        return false;
    }

    // Pre-check slack updates: rc_slack[i] -= k * d_i.
    buffers.slack_updates.clear();

    for &i in dir.dirty_slacks() {
        let d_i = dir.slack_coeff(i);
        if d_i == zero {
            continue;
        }
        let k_di = match checked_mul_wide(k, d_i) {
            Some(v) => v,
            None => overflow!(),
        };
        let new_slack = match checked_add_wide(rc.rc_slack(i), -k_di) {
            Some(v) => v,
            None => overflow!(),
        };
        buffers.slack_updates.push((i, new_slack));
    }

    // Pre-check equality weight updates: rc_slack[i] += k * w_i.
    buffers.eq_updates.clear();

    for &i in dir.dirty_eq_weights() {
        let w_i = dir.eq_weight(i);
        if w_i == zero {
            continue;
        }
        let k_wi = match checked_mul_wide(k, w_i) {
            Some(v) => v,
            None => overflow!(),
        };
        let new_eq = match checked_add_wide(rc.rc_slack(i), k_wi) {
            Some(v) => v,
            None => overflow!(),
        };
        buffers.eq_updates.push((i, new_eq));
    }

    let rhs = match effective_rhs(dir, rc_fixed_set) {
        Some(v) => v,
        None => overflow!(),
    };

    // Pre-check global δ_∅ contribution: dz_increment += k * effective R.
    if rhs != zero {
        let k_rhs = match checked_mul_wide(k, rhs) {
            Some(v) => v,
            None => overflow!(),
        };
        dz_increment = match checked_add_wide(dz_increment, k_rhs) {
            Some(v) => v,
            None => overflow!(),
        };
    }

    let new_delta_zero = match checked_add_wide(rc.delta_zero(), dz_increment) {
        Some(v) => v,
        None => overflow!(),
    };

    // Reject if the new bound would exceed the headroom limit.
    let dz_limit = Rational::from(i64::MAX / 4);
    if new_delta_zero > dz_limit || new_delta_zero < -dz_limit {
        overflow!();
    }

    // ── All checks passed — apply using pre-computed values ────────────
    // We set values directly rather than using `+=` / `add_delta_zero`
    // because Ratio<i64> arithmetic can overflow internally even when the
    // reduced result fits in i64.

    for &(j, new_s) in &buffers.var_updates {
        rc.set_signed(j, new_s);
    }
    rc.set_delta_zero(new_delta_zero);

    for &(i, new_slack) in &buffers.slack_updates {
        rc.set_rc_slack(i, new_slack);
    }
    for &(i, new_eq) in &buffers.eq_updates {
        rc.set_rc_slack(i, new_eq);
    }

    true
}

pub(crate) fn rounding_offenders(buffers: &EptBuffers) -> &[crate::model::VarId] {
    &buffers.rounding_offenders
}

// ── Unit tests (require Direction internals) ──────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rational::r;
    use crate::ticks::TickCounter;

    fn ticks() -> TickCounter {
        TickCounter::unlimited()
    }

    /// Discard when k=0 due to slope = 0 after the sole zero-breakpoint.
    /// z has c=1, rc1(z)=0: breakpoint at 0. After zero-breakpoint: slope = R - c.
    /// We craft R=1, c=2 so slope drops to -1 at k=0 → Discard.
    /// But analyze_conflict gives c_j = a_j, and for undershoot R = rhs.
    /// Use C: 2*z >= 3 (a=2, rhs=3). With z=0 fixed, lhs_max=2<3 → undershoot.
    /// Direction: c_z=2, d_C=-1, R=3. rc1(z)=0 (obj=0). Breakpoint at 0: slope=3-2=1>0. NOT discard.
    ///
    /// Actually: initial slope = R = 3. At zero-breakpoint: slope = 3-2 = 1 > 0.
    /// That doesn't give Discard. For Discard: need initial slope - sum(c at k=0) ≤ 0.
    /// i.e., R ≤ sum(c_j for j with rc1(j)=0 and c_j>0).
    /// R = rhs (for undershoot). sum = a_z. Need rhs ≤ a_z.
    ///   But for undershoot: rhs > lhs_max ≥ a_z (for single variable). Contradiction!
    ///   (undershoot: lhs_max < rhs, so a_z < rhs → a_z < R, never slope ≤ 0).
    ///
    /// So variable-bottleneck-discard (k=0 via slope) can't happen with a single conflict
    /// constraint and no resolution. Would need resolved c_j > R. Skip this case in unit tests.
    ///
    /// Instead: test the zero-hard-cap assertion directly.
    #[test]
    #[should_panic(expected = "slack bottleneck forces k=0")]
    fn zero_hard_cap_slack_is_a_bug() {
        let mut dir = crate::conflict::Direction::new(0, 1);
        dir.set_slack_coeff_for_test(crate::model::ConstraintId(0), r(1));
        dir.rhs = r(1);

        let rc = crate::reduced_costs::ReducedCosts::new(&[], 1);
        let _ = compute_step_size(&dir, &rc, &mut ticks(), &[]);
    }
}
