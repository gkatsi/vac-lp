//! Continuous knapsack LP solver (§2.8).
//!
//! Solves, for a single constraint `Σ a_j x_j - s = residual` (s ≥ 0 for
//! inequality; s absent for equality), the LP:
//!
//!   min  Σ c_j x_j  +  rc_slack · s
//!   s.t. Σ a_j x_j  -  s  =  residual
//!        0 ≤ x_j ≤ 1,   s ≥ 0
//!
//! The dual multiplier `y_c` equals the cost/coefficient ratio at the split
//! point. For equality constraints (`rc_slack = None`) the slack is absent and
//! `y_c` is unconstrained in sign.

use num_traits::Zero;

use crate::model::VarId;
use crate::rational::Rational;
use crate::ticks::{
    costs::{KNAPSACK_SORT_ALPHA, KNAPSACK_SORT_BETA},
    TickCounter,
};

/// A variable entry for the knapsack solver.
pub struct KnapsackVar {
    pub id: VarId,
    /// Coefficient of `x_j` in the constraint.
    pub a_j: i64,
    /// Knapsack cost `c_j = rc[j][1] - rc[j][0]`.
    pub c_j: Rational,
}

/// Result of the knapsack LP solve.
pub struct KnapsackResult {
    /// Dual multiplier for the constraint.
    pub y_c: Rational,
    /// Variables forced by the dual solution.
    /// `(VarId, true)` = forced to 1; `(VarId, false)` = forced to 0.
    pub forced: Vec<(VarId, bool)>,
}

/// Solve the continuous knapsack LP for one constraint.
///
/// `rc_slack` is the dual price of the slack variable (inequality cost).
/// Pass `None` for equality constraints (slack absent, `y_c` unconstrained).
pub fn solve_knapsack(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    ticks: &mut TickCounter,
) -> KnapsackResult {
    let n = vars.len() as u64;

    // Charge tick cost for sort.
    if n > 0 {
        let log2n = u64::BITS as u64 - n.leading_zeros() as u64; // ≈ log2(n)+1
        ticks.charge(KNAPSACK_SORT_ALPHA * n * log2n + KNAPSACK_SORT_BETA * n);
    }

    // Build (ratio, index) pairs for sorting.
    // ratio = c_j / a_j (exact rational).
    // Division by negative a_j flips ordering, which is handled naturally
    // by Rational comparison.
    let mut order: Vec<usize> = (0..vars.len()).collect();
    order.sort_by(|&i, &j| {
        let ri = ratio(&vars[i]);
        let rj = ratio(&vars[j]);
        ri.cmp(&rj)
    });

    // Slack boundary price: rc_slack for inequality, or +∞ for equality.
    // We represent +∞ as None and test explicitly.
    let slack_price = rc_slack;

    let zero = Rational::zero();
    let mut remaining = residual;
    let mut y_c: Option<Rational> = None;
    let mut split_reached = false;

    // Pass 1: greedy scan — set variables to 1 until residual filled or
    // we reach the slack boundary.
    //
    // For each variable in ascending ratio order:
    //   - If a_j > 0 and ratio < slack_price: set x_j = 1, subtract a_j.
    //   - If a_j < 0 and ratio < slack_price: setting x_j = 1 decreases LHS,
    //     we need more from other variables; but since this is the cheapest
    //     "effective" move per unit, we set x_j = 1.
    //   - Reaching slack boundary: slack absorbs remaining residual.
    //
    // The "split" occurs when filling one more variable would overshoot.
    // At the split variable y_c = ratio of that variable.

    // We track: for each sorted variable, whether it was set to 1 or 0
    // (or is the split variable).
    let mut assignments: Vec<Option<bool>> = vec![None; vars.len()]; // None = split

    for &i in &order {
        if split_reached {
            break;
        }
        let v = &vars[i];
        let r_i = ratio(v);

        // Check if this variable's ratio exceeds the slack boundary.
        let above_slack = match slack_price {
            None => false, // equality: no slack boundary
            Some(sp) => r_i > sp,
        };

        if above_slack {
            // Slack boundary reached: slack absorbs remaining.
            y_c = slack_price;
            split_reached = true;
            // Mark all remaining (including this var) as above boundary (set to 0).
            break;
        }

        // Decide: set x_j = 1 if it helps reach the residual.
        // For a_j > 0: setting x_j = 1 adds a_j to LHS; good if remaining > 0.
        // For a_j < 0: setting x_j = 1 subtracts |a_j| from LHS; only useful
        //   if we need to decrease the LHS (remaining < 0).
        let contribution = Rational::from(v.a_j);
        let helpful = if v.a_j > 0 { remaining > zero } else { remaining < zero };

        if helpful {
            if (v.a_j > 0 && contribution >= remaining)
                || (v.a_j < 0 && contribution <= remaining)
            {
                // This variable exactly fills or overshoots remaining → split.
                y_c = Some(r_i);
                assignments[i] = None; // split
                remaining = zero;
                split_reached = true;
            } else {
                // Set fully.
                assignments[i] = Some(true);
                remaining -= contribution;
            }
        } else {
            // Not helpful at this point: skip (leave x_j = 0 tentatively,
            // but don't force yet — wait for rc_knapsack computation).
            assignments[i] = Some(false);
        }
    }

    // If we exhausted all variables without reaching split, check slack.
    if !split_reached {
        // If residual remains and slack can absorb it (inequality): y_c = slack_price.
        // For equality, remaining residual after all variables means we're at the last
        // variable's ratio.
        y_c = match slack_price {
            Some(sp) => Some(sp),
            None => {
                // Equality: y_c is the ratio of the last variable in sorted order
                // (or 0 if no variables).
                if order.is_empty() {
                    Some(zero)
                } else {
                    Some(ratio(&vars[*order.last().unwrap()]))
                }
            }
        };
    }

    let y_c = y_c.unwrap_or(zero);

    // Pass 2: compute rc_knapsack(j) = c_j - y_c * a_j and collect forcings.
    let mut forced = Vec::new();
    for v in vars {
        let rc_k = v.c_j - y_c * Rational::from(v.a_j);
        if rc_k > zero {
            forced.push((v.id, false)); // force to 0
        } else if rc_k < zero {
            forced.push((v.id, true)); // force to 1
        }
        // rc_k == 0: split variable, not forced
    }

    KnapsackResult { y_c, forced }
}

#[inline]
fn ratio(v: &KnapsackVar) -> Rational {
    if v.a_j == 0 {
        // Undefined; treat as +∞ (never set to 1).
        // Use i64::MAX/1 as a sentinel.
        Rational::from(i64::MAX)
    } else {
        v.c_j / Rational::from(v.a_j)
    }
}
