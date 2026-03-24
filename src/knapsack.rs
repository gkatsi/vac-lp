//! Continuous knapsack LP solver (§2.8).
//!
//! Solves the LP:
//!   min  Σ c_j x_j  +  rc_slack · s
//!   s.t. Σ a_j x_j  -  s  =  residual,   0 ≤ x_j ≤ 1,   s ≥ 0
//!
//! For equality constraints, `rc_slack = None` (no slack variable).
//! The dual multiplier `y_c` equals the ratio at the split variable,
//! or `rc_slack` when the split is at the slack boundary.

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::model::VarId;
use crate::rational::{Rational, checked_add_wide, checked_div_wide, checked_mul_wide};
use crate::ticks::{
    TickCounter,
    costs::{KNAPSACK_SORT_ALPHA, KNAPSACK_SORT_BETA},
};

pub struct KnapsackVar {
    pub id: VarId,
    pub a_j: i64,
    pub c_j: Rational,
}

pub struct KnapsackResult {
    pub y_c: Rational,
    /// `true` = force to 1 (rc_knapsack < 0); `false` = force to 0 (rc_knapsack > 0).
    pub forced: Vec<(VarId, bool)>,
}

pub fn solve_knapsack(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    ticks: &mut TickCounter,
) -> KnapsackResult {
    let n = vars.len() as u64;
    if n > 0 {
        let log2n = u64::BITS as u64 - n.leading_zeros() as u64;
        charge_span!(
            ticks,
            KNAPSACK_SORT_ALPHA * n * log2n + KNAPSACK_SORT_BETA * n,
            "knapsack_sort"
        );
    }

    // Compute ratios; variables whose ratio overflows are marked None
    // and sorted last (infinitely expensive).
    let ratios: Vec<Option<Rational>> = vars.iter().map(ratio).collect();

    let mut order: Vec<usize> = (0..vars.len()).collect();
    order.sort_by(|&i, &j| match (ratios[i], ratios[j]) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });

    let zero = Rational::zero();
    let mut remaining = residual;
    let mut y_c: Option<Rational> = None;

    // ── Greedy scan ────────────────────────────────────────────────────────
    //
    // We track `remaining = residual - (accumulated LHS from chosen vars)`.
    //
    // Phase A — positive deficit (remaining > 0):
    //   Only a_j > 0 variables help. Include each until remaining reaches 0.
    //   The variable that brings remaining to exactly 0 (or below) is the split.
    //
    // Phase A — negative deficit (remaining < 0, arises when residual < 0 or
    //   after setting positive-a vars drives remaining past 0 from above):
    //   Only a_j < 0 variables bring remaining back toward 0.
    //   The variable that brings remaining to exactly 0 (or above) is the split.
    //
    // Phase B — remaining = 0, inequality only:
    //   For a_j > 0: include if ratio < rc_slack (cost savings via slack).
    //   For a_j < 0: skip (would create a deficit).
    //   The first variable with ratio >= rc_slack ends Phase B; y_c = rc_slack.

    'scan: for &i in &order {
        let v = &vars[i];
        // Skip variables with overflowed ratios — they are infinitely expensive.
        let r_i = match ratios[i] {
            Some(r) => r,
            None => break 'scan,
        };
        let contribution = Rational::from(v.a_j);

        if remaining > zero {
            // Phase A (positive deficit): need a_j > 0 to reduce remaining.
            if v.a_j > 0 {
                if contribution >= remaining {
                    y_c = Some(r_i);
                    break 'scan;
                }
                remaining -= contribution;
            }
            // a_j <= 0: skip (moves remaining in wrong direction)
        } else if remaining < zero {
            // Phase A (negative deficit): need a_j < 0 to bring remaining toward 0.
            if v.a_j < 0 {
                // contribution <= remaining means |a_j| >= |remaining| — overshoots 0.
                if contribution <= remaining {
                    y_c = Some(r_i);
                    break 'scan;
                }
                remaining -= contribution; // remaining moves toward 0 (increases)
            } else if v.a_j > 0 {
                // Phase B logic for excess: include if ratio < rc_slack.
                match rc_slack {
                    None => break 'scan,
                    Some(sp) => {
                        if r_i < sp {
                            remaining -= contribution;
                        } else {
                            y_c = Some(sp);
                            break 'scan;
                        }
                    }
                }
            }
        } else {
            // remaining = 0: Phase B.
            if v.a_j > 0 {
                match rc_slack {
                    None => {
                        // Equality: no slack to absorb. y_c is bounded from
                        // above by this variable's ratio (the cheapest
                        // positive-a variable). Only record if Phase A didn't
                        // already establish y_c from a split.
                        if y_c.is_none() {
                            y_c = Some(r_i);
                        }
                        break 'scan;
                    }
                    Some(sp) => {
                        if r_i < sp {
                            remaining -= contribution;
                        } else {
                            y_c = Some(sp);
                            break 'scan;
                        }
                    }
                }
            }
            // a_j < 0: skip (creates deficit from exact balance)
        }
    }

    // Default y_c if loop completed without explicit split.
    let y_c = y_c.unwrap_or_else(|| match rc_slack {
        Some(sp) => sp,
        None => order.last().and_then(|&i| ratios[i]).unwrap_or(zero),
    });

    // Pass 2: rc_knapsack = c_j - y_c * a_j
    let mut forced = Vec::new();
    for v in vars {
        // Use checked arithmetic to avoid overflow when y_c or c_j is large.
        let y_a = match checked_mul_wide(y_c, Rational::from(v.a_j)) {
            Some(v) => v,
            None => continue, // overflow: skip forcing this variable
        };
        let rc_k = match checked_add_wide(v.c_j, -y_a) {
            Some(v) => v,
            None => continue,
        };
        if rc_k > zero {
            forced.push((v.id, false));
        } else if rc_k < zero {
            forced.push((v.id, true));
        }
    }

    KnapsackResult { y_c, forced }
}

#[inline]
fn ratio(v: &KnapsackVar) -> Option<Rational> {
    if v.a_j == 0 {
        Some(Rational::from(i64::MAX))
    } else {
        checked_div_wide(v.c_j, Rational::from(v.a_j))
    }
}
