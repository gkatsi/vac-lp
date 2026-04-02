//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{
    KnapsackOptions, KnapsackScratch, KnapsackVar, SplitPivotCacheMetrics,
    solve_knapsack_with_options,
};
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

struct PreparedPropagation {
    row: Vec<(crate::model::VarId, i64)>,
    residual: Rational,
    is_eq: bool,
    constraint_str: String,
    forcings: Vec<(crate::model::VarId, bool, bool)>,
}

pub struct PropagationOptions<'a> {
    pub cached_split_pivot: &'a mut Option<Rational>,
    pub metrics: &'a mut SplitPivotCacheMetrics,
    pub knapsack_scratch: &'a mut KnapsackScratch,
}

fn fill_knapsack_vars(
    out: &mut Vec<KnapsackVar>,
    row: &[(crate::model::VarId, i64)],
    rc: &ReducedCosts,
    trail: &Trail,
) {
    out.clear();
    out.reserve(row.len().saturating_sub(out.capacity()));
    for &(j, a_j) in row {
        if !trail.is_fixed(j) {
            out.push(KnapsackVar {
                id: j,
                a_j,
                c_j: rc.knapsack_cost(j),
            });
        }
    }
}

fn apply_forcings(
    c_id: ConstraintId,
    constraint_str: &str,
    problem: &Problem<'_>,
    trail: &mut Trail,
    queue: &mut PropQueue,
    forcings: Vec<(crate::model::VarId, bool, bool)>,
    vname: &impl Fn(crate::model::VarId) -> String,
) -> PropResult {
    let mut seen = std::collections::HashMap::new();
    let mut ordered = Vec::new();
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
            ordered.push((j, val, is_lp));
        }
    }

    for (j, val, is_lp) in ordered {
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
        crate::debug_eprintln!(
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

    PropResult::Ok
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
    let mut no_cached_split_pivot = None;
    let mut no_metrics = SplitPivotCacheMetrics::default();
    let mut knapsack_scratch = KnapsackScratch::default();
    propagate_constraint_with_options(
        c_id,
        problem,
        trail,
        rc,
        theta,
        queue,
        ticks,
        PropagationOptions {
            cached_split_pivot: &mut no_cached_split_pivot,
            metrics: &mut no_metrics,
            knapsack_scratch: &mut knapsack_scratch,
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn propagate_constraint_with_options(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    theta: Option<Rational>,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
    options: PropagationOptions<'_>,
) -> PropResult {
    let PropagationOptions {
        cached_split_pivot,
        metrics,
        knapsack_scratch,
    } = options;
    let mut prepared = match prepare_constraint_propagation(c_id, problem, trail, ticks) {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };

    let mut kn_vars = Vec::with_capacity(prepared.row.len());
    fill_knapsack_vars(&mut kn_vars, &prepared.row, rc, trail);

    let slack_price = if prepared.is_eq {
        None
    } else {
        Some(rc.rc_slack(c_id))
    };
    let kr = solve_knapsack_with_options(
        &kn_vars,
        slack_price,
        prepared.residual,
        ticks,
        KnapsackOptions {
            cached_split_pivot,
            metrics,
            scratch: knapsack_scratch,
        },
    );

    let lp_active = theta.is_none_or(|th| kr.y_c > th);
    if kr.y_c > rc.rc_slack(c_id) && lp_active {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::LpDual,
        };
    }

    if lp_active {
        for (j, val) in kr.forced {
            prepared.forcings.push((j, val, true));
        }
    }

    let vname = |j: crate::model::VarId| -> String {
        problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    apply_forcings(
        c_id,
        &prepared.constraint_str,
        problem,
        trail,
        queue,
        prepared.forcings,
        &vname,
    )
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
    let prepared = match prepare_constraint_propagation(c_id, problem, trail, ticks) {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };
    let vname = |j: crate::model::VarId| -> String {
        problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let _ = rc;
    apply_forcings(
        c_id,
        &prepared.constraint_str,
        problem,
        trail,
        queue,
        prepared.forcings,
        &vname,
    )
}

fn prepare_constraint_propagation(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    ticks: &mut TickCounter,
) -> Result<PreparedPropagation, PropResult> {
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

    let constraint_str = if crate::debug::debug_output_enabled() {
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
    } else {
        String::new()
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
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Undershoot,
        });
    }
    if is_eq && lhs_min > residual {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Overshoot,
        });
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

    Ok(PreparedPropagation {
        row,
        residual,
        is_eq,
        constraint_str,
        forcings,
    })
}
