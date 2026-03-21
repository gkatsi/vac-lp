//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{KnapsackVar, solve_knapsack};
use crate::model::ConstraintId;
use crate::rational::Rational;
use crate::reduced_costs::ReducedCosts;
use crate::sparse::{ConstraintMatrix, VariableIndex};
use crate::ticks::{
    TickCounter,
    costs::{PROP_ALPHA, PROP_BETA},
};
use crate::trail::{PropQueue, Trail};

/// Outcome of propagating one constraint.
#[derive(Debug, PartialEq, Eq)]
pub enum PropResult {
    Ok,
    Conflict {
        constraint: ConstraintId,
        /// `true` = overshoot (equality, LHS_min > residual),
        /// `false` = undershoot (LHS_max < residual or contradiction).
        overshoot: bool,
    },
}

/// Propagate constraint `c_id`.
///
/// Reads the trail to determine which variables are fixed, computes the
/// residual, enforces bound-tightening, then runs the knapsack LP propagator.
/// Any forced assignments are pushed onto `trail` (with reason `c_id`) and
/// their other constraints are added to `queue` (excluding `c_id` itself).
pub fn propagate_constraint(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    var_index: &VariableIndex,
    trail: &mut Trail,
    rc: &ReducedCosts,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let row: Vec<_> = matrix.row(c_id).collect();
    let nnz = row.len() as u64;
    let is_eq = matrix.is_equality(c_id);

    charge_span!(ticks, PROP_ALPHA * nnz + PROP_BETA, "constraint_prop");

    // ── Step 1: Compute residual ────────────────────────────────────────────

    let mut residual = Rational::from(matrix.rhs(c_id));
    for &(j, a_j) in &row {
        if trail.is_fixed(j) {
            let val = if trail.value(j) == Some(true) {
                1i64
            } else {
                0i64
            };
            residual -= Rational::from(a_j * val);
        }
    }

    // ── Step 2: Feasibility check and bound-tightening ──────────────────────

    let zero = Rational::from(0i64);
    let mut lhs_min = zero;
    let mut lhs_max = zero;
    for &(j, a_j) in &row {
        if trail.is_fixed(j) {
            continue;
        }
        if a_j > 0 {
            lhs_max += Rational::from(a_j);
        } else {
            lhs_min += Rational::from(a_j);
        }
    }

    if lhs_max < residual {
        return PropResult::Conflict {
            constraint: c_id,
            overshoot: false,
        };
    }
    if is_eq && lhs_min > residual {
        return PropResult::Conflict {
            constraint: c_id,
            overshoot: true,
        };
    }

    // Collect forcings before applying (avoids borrow split on trail).
    let mut forcings: Vec<(_, bool)> = Vec::new();

    for &(j, a_j) in &row {
        if trail.is_fixed(j) {
            continue;
        }
        if a_j > 0 && lhs_max - Rational::from(a_j) < residual {
            forcings.push((j, true));
        } else if a_j < 0 && lhs_max + Rational::from(a_j) < residual {
            forcings.push((j, false));
        }
        if is_eq {
            if a_j > 0 && lhs_min + Rational::from(a_j) > residual {
                forcings.push((j, false));
            } else if a_j < 0 && lhs_min - Rational::from(a_j) > residual {
                forcings.push((j, true));
            }
        }
    }

    // ── Step 3: Knapsack LP propagation ─────────────────────────────────────

    let kn_vars: Vec<KnapsackVar> = row
        .iter()
        .filter(|&&(j, _)| !trail.is_fixed(j))
        .map(|&(j, a_j)| KnapsackVar {
            id: j,
            a_j,
            c_j: rc.knapsack_cost(j),
        })
        .collect();

    let slack_price = if is_eq { None } else { Some(rc.rc_slack(c_id)) };
    let kr = solve_knapsack(&kn_vars, slack_price, residual, ticks);
    for (j, val) in kr.forced {
        forcings.push((j, val));
    }

    // ── Apply forcings ───────────────────────────────────────────────────────

    // Deduplicate: for each var, keep the first forcing encountered.
    // If two forcings disagree for the same var, that is a contradiction.
    let mut seen = std::collections::HashMap::new();
    for (j, val) in forcings {
        if let Some(&prev) = seen.get(&j.0) {
            if prev != val {
                return PropResult::Conflict {
                    constraint: c_id,
                    overshoot: false,
                };
            }
        } else {
            seen.insert(j.0, val);
        }
    }

    for (&raw_id, &val) in &seen {
        use crate::model::VarId;
        let j = VarId(raw_id);

        if trail.is_fixed(j) {
            if trail.value(j) != Some(val) {
                return PropResult::Conflict {
                    constraint: c_id,
                    overshoot: false,
                };
            }
            continue; // already fixed to same value
        }

        trail.push_propagated(j, val, c_id);

        // Enqueue all other constraints containing j.
        for other_c in var_index.constraints_of(j) {
            if other_c != c_id {
                queue.enqueue(other_c);
            }
        }
    }

    PropResult::Ok
}
