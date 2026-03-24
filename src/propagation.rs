//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{KnapsackVar, solve_knapsack};
use crate::model::{ConstraintId, Problem};
use crate::rational::Rational;
use crate::reduced_costs::ReducedCosts;
use crate::ticks::{
    TickCounter,
    costs::{PROP_ALPHA, PROP_BETA},
};
use crate::trail::{PropQueue, Trail};

/// Outcome of propagating one constraint.
/// Why a constraint conflict was detected.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ConflictKind {
    /// LHS_max < residual: the constraint cannot be satisfied (σ = +1).
    Undershoot,
    /// LHS_min > residual, equality only: the constraint is over-satisfied (σ = −1).
    Overshoot,
    /// y_c > rc_slack: the LP dual multiplier needs updating (σ = +1).
    LpDual,
}

impl ConflictKind {
    /// The sign σ used in conflict analysis: +1 for Undershoot/LpDual, −1 for Overshoot.
    pub fn overshoot(self) -> bool {
        matches!(self, ConflictKind::Overshoot)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PropResult {
    Ok,
    Conflict {
        constraint: ConstraintId,
        kind: ConflictKind,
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
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    theta: Option<Rational>,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    propagate_constraint_impl(c_id, problem, trail, rc, theta, true, queue, ticks)
}

/// Propagate only the bound-consistency part of a constraint.
///
/// This runs steps 1 and 2 of propagation, but skips the LP reduced-cost
/// deductions and LP-dual conflict checks from step 3.
pub fn propagate_bounds_only(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    propagate_constraint_impl(c_id, problem, trail, rc, None, false, queue, ticks)
}

#[allow(clippy::too_many_arguments)]
fn propagate_constraint_impl(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    theta: Option<Rational>,
    lp_enabled: bool,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let vname = |j: crate::model::VarId| -> String {
        problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let matrix = problem.matrix;
    let row: Vec<_> = matrix.row(c_id).collect();
    let nnz = row.len() as u64;
    let is_eq = matrix.is_equality(c_id);

    let constraint_str = {
        let lhs = row
            .iter()
            .map(|&(k, a)| {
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
        if is_eq {
            format!("{}={}", lhs, matrix.rhs(c_id))
        } else {
            format!("{}≥{}", lhs, matrix.rhs(c_id))
        }
    };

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
            kind: ConflictKind::Undershoot,
        };
    }
    if is_eq && lhs_min > residual {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Overshoot,
        };
    }

    // Collect forcings before applying (avoids borrow split on trail).
    // Tag: false = bound consistency (step 2), true = LP reduced cost (step 3).
    let mut forcings: Vec<(_, bool, bool)> = Vec::new();

    for &(j, a_j) in &row {
        if trail.is_fixed(j) {
            continue;
        }
        if a_j > 0 && lhs_max - Rational::from(a_j) < residual {
            forcings.push((j, true, false));
        } else if a_j < 0 && lhs_max + Rational::from(a_j) < residual {
            forcings.push((j, false, false));
        }
        if is_eq {
            if a_j > 0 && lhs_min + Rational::from(a_j) > residual {
                forcings.push((j, false, false));
            } else if a_j < 0 && lhs_min - Rational::from(a_j) > residual {
                forcings.push((j, true, false));
            }
        }
    }

    if !lp_enabled {
        // ── Apply forcings ───────────────────────────────────────────────────
        let mut seen = std::collections::HashMap::new();
        for (j, val, is_lp) in forcings {
            if let Some(&(prev, _)) = seen.get(&j.0) {
                if prev != val {
                    return PropResult::Conflict {
                        constraint: c_id,
                        kind: ConflictKind::Undershoot,
                    };
                }
            } else {
                seen.insert(j.0, (val, is_lp));
            }
        }

        for (&raw_id, &(val, is_lp)) in &seen {
            use crate::model::VarId;
            let j = VarId(raw_id);

            if trail.is_fixed(j) {
                if trail.value(j) != Some(val) {
                    return PropResult::Conflict {
                        constraint: c_id,
                        kind: ConflictKind::Undershoot,
                    };
                }
                continue;
            }

            let reason = if is_lp { "LP-rc" } else { "bound" };
            eprintln!(
                "[PROP] C{} ({}) → {}={} [{}]",
                c_id.0,
                constraint_str,
                vname(j),
                val as u8,
                reason,
            );
            trail.push_propagated(j, val, c_id);

            for other_c in problem.var_index.constraints_of(j) {
                if other_c != c_id {
                    queue.enqueue(other_c);
                }
            }
        }

        return PropResult::Ok;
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

    // LP conflict: y_c > rc_slack means the constraint's dual multiplier should
    // increase. When inside the virtual phase (theta is Some), only act when y_c
    // also exceeds theta — otherwise the LP deduction is within the virtual-phase
    // budget and would cause spurious conflicts that abort with R ≤ 0.
    let lp_active = theta.is_none_or(|th| kr.y_c > th);
    if kr.y_c > rc.rc_slack(c_id) && lp_active {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::LpDual,
        };
    }

    if lp_active {
        for (j, val) in kr.forced {
            forcings.push((j, val, true));
        }
    }

    // ── Apply forcings ───────────────────────────────────────────────────────

    // Deduplicate: for each var, keep the first forcing encountered.
    // If two forcings disagree for the same var, that is a contradiction.
    let mut seen = std::collections::HashMap::new();
    for (j, val, is_lp) in forcings {
        if let Some(&(prev, _)) = seen.get(&j.0) {
            if prev != val {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
        } else {
            seen.insert(j.0, (val, is_lp));
        }
    }

    for (&raw_id, &(val, is_lp)) in &seen {
        use crate::model::VarId;
        let j = VarId(raw_id);

        if trail.is_fixed(j) {
            if trail.value(j) != Some(val) {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
            continue; // already fixed to same value
        }

        let reason = if is_lp { "LP-rc" } else { "bound" };
        eprintln!(
            "[PROP] C{} ({}) → {}={} [{}]",
            c_id.0,
            constraint_str,
            vname(j),
            val as u8,
            reason,
        );
        trail.push_propagated(j, val, c_id);

        // Enqueue all other constraints containing j.
        for other_c in problem.var_index.constraints_of(j) {
            if other_c != c_id {
                queue.enqueue(other_c);
            }
        }
    }

    PropResult::Ok
}
