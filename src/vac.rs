//! VAC algorithm: F∅IC preprocessing and full VAC loop (§2.2, §2.3a).

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::{ConflictAnalysisResult, Direction, analyze_conflict};
use crate::ept::{EptStepResult, apply_ept, compute_step_size};
use crate::knapsack::{KnapsackVar, solve_knapsack};
use crate::model::ConstraintId;
use crate::propagation::{PropResult, propagate_constraint};
use crate::rational::Rational;
use crate::rational::{checked_add_wide, checked_mul_wide};
use crate::reduced_costs::ReducedCosts;
use crate::sparse::{ConstraintMatrix, VariableIndex};
use crate::ticks::{TickCounter, costs::F0IC_CONSTRAINT_BETA};
use crate::trail::{PropQueue, Trail};

/// Progress event emitted by [`vac`] and [`foic`].
pub enum VacEvent {
    /// An F∅IC pass completed and improved the bound.
    Foic { bound: Rational, ticks: u64 },
    /// An EPT step was applied inside the VAC inner loop.
    Step {
        bound: Rational,
        theta: Rational,
        ticks: u64,
    },
    /// A VAC outer theta-level pass completed.
    Theta {
        bound: Rational,
        theta: Rational,
        ticks: u64,
    },
}

/// Why `vac` stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum StopReason {
    /// The problem is VAC-consistent (no further improvement found at ε level).
    VACConsistent,
    /// The primal LP is infeasible (step size computation returned Infeasible).
    Infeasible,
    /// Tick budget was exhausted.
    BudgetExhausted,
}

/// Run the full VAC algorithm: F∅IC preprocessing then the theta-schedule loop.
///
/// - `ε` = 1/1_000_000 (minimum theta threshold).
/// - Automatically selects initial θ = max(rc[j][v]) over all variables/sides.
/// - Halves θ when a theta level finds no improvement.
/// - Emits [`VacEvent::Foic`] after each improving F∅IC pass and
///   [`VacEvent::Theta`] at the end of each outer-loop VAC pass.
pub fn vac(
    matrix: &ConstraintMatrix,
    var_index: &VariableIndex,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
) -> StopReason {
    // F∅IC preprocessing.
    foic(matrix, rc, ticks, on_event);
    if ticks.budget_exceeded() {
        return StopReason::BudgetExhausted;
    }

    let nc = matrix.num_constraints();
    let nv = var_index.num_vars();

    let epsilon = Rational::new(1i64, 1_000_000i64);

    // Auto-select initial theta: max rc side over all vars.
    let mut theta = initial_theta(nv, rc);

    // Pre-allocate reusable structures.
    let mut trail = Trail::new(nv);
    let mut queue = PropQueue::new(nc);
    let mut dir = Direction::new(nv, nc);

    while theta >= epsilon {
        if ticks.budget_exceeded() {
            return StopReason::BudgetExhausted;
        }

        let mut improved = false;

        loop {
            if ticks.budget_exceeded() {
                return StopReason::BudgetExhausted;
            }

            // ── Phase 1: Virtual phase ─────────────────────────────────────
            trail.clear();
            queue.clear();

            for j_idx in 0..nv {
                let j = crate::model::VarId(j_idx as u32);
                if rc.rounding_zero(j) {
                    continue;
                }
                // rc[j][0] = max(signed, 0). rc[j][0] >= theta → rc_signed >= theta → fix j=1
                // rc[j][1] = max(-signed, 0). rc[j][1] >= theta → -signed >= theta → fix j=0
                if rc.rc0(j) >= theta {
                    trail.push_decision(j, true);
                } else if rc.rc1(j) >= theta {
                    trail.push_decision(j, false);
                }
            }

            // Initialize propagation queue with all constraints containing a fixed var.
            for c_idx in 0..nc {
                let c_id = ConstraintId(c_idx as u32);
                if matrix.row(c_id).any(|(j, _)| trail.is_fixed(j)) {
                    queue.enqueue(c_id);
                }
            }

            // ── Phase 2: Propagation ───────────────────────────────────────
            let mut conflict: Option<(ConstraintId, bool)> = None;

            while let Some(c_id) = queue.dequeue() {
                match propagate_constraint(
                    c_id, matrix, var_index, &mut trail, rc, &mut queue, ticks,
                ) {
                    PropResult::Ok => {}
                    PropResult::Conflict {
                        constraint,
                        overshoot,
                    } => {
                        conflict = Some((constraint, overshoot));
                        break;
                    }
                }
            }

            if conflict.is_none() {
                // VAC-consistent at this theta level.
                break;
            }

            let (conflict_c, overshoot) = conflict.unwrap();

            // ── Phase 3: Conflict analysis ─────────────────────────────────
            let ca_result = analyze_conflict(
                conflict_c, overshoot, matrix, &trail, rc, theta, &mut dir, ticks,
            );

            if matches!(ca_result, ConflictAnalysisResult::Abort) {
                // Arithmetic overflow or R<=0: discard this direction, continue.
                continue;
            }

            // ── Phase 4: Compute step size ─────────────────────────────────
            match compute_step_size(&dir, rc, ticks) {
                EptStepResult::Infeasible => {
                    return StopReason::Infeasible;
                }
                EptStepResult::Discard => {
                    // k=0 bottleneck already handled by compute_step_size
                    // (sets rounding_zero_slack flags). Continue.
                    continue;
                }
                EptStepResult::Step(k) => {
                    apply_ept(&dir, k, rc, ticks);
                    improved = true;
                    on_event(VacEvent::Step {
                        bound: rc.delta_zero(),
                        theta,
                        ticks: ticks.elapsed(),
                    });
                }
            }
        }

        on_event(VacEvent::Theta {
            bound: rc.delta_zero(),
            theta,
            ticks: ticks.elapsed(),
        });

        if !improved {
            // If no variable has a reduced cost strictly below theta, halving
            // theta can never expose a new variable to fix: stop early.
            let any_below = (0..nv).any(|j_idx| {
                let j = crate::model::VarId(j_idx as u32);
                let m = rc.rc0(j).max(rc.rc1(j));
                m > Rational::zero() && m < theta
            });
            if !any_below {
                break;
            }
            // No progress at this theta level — halve theta.
            theta /= Rational::from(2i64);
            rc.reset_rounding_zero_flags();
        }
    }

    StopReason::VACConsistent
}

/// Compute the initial theta: max over all variables of max(rc0(j), rc1(j)).
fn initial_theta(nv: usize, rc: &ReducedCosts) -> Rational {
    let zero = Rational::zero();
    let mut theta = zero;
    for j_idx in 0..nv {
        let j = crate::model::VarId(j_idx as u32);
        let max_rc = rc.rc0(j).max(rc.rc1(j));
        if max_rc > theta {
            theta = max_rc;
        }
    }
    theta
}

/// Run F∅IC preprocessing until convergence or budget exhausted.
///
/// For each constraint C (in order), solve the knapsack LP over all variables
/// with current reduced costs. If the knapsack dual multiplier y_c exceeds
/// rc_slack[C], apply an EPT with step k = y_c - rc_slack[C].
/// Repeat until no constraint improves.
/// Emits [`VacEvent::Foic`] after each improving pass.
pub fn foic(
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
) {
    loop {
        if ticks.budget_exceeded() {
            return;
        }
        let improved = foic_pass(matrix, rc, ticks);
        if !improved {
            return;
        }
        on_event(VacEvent::Foic {
            bound: rc.delta_zero(),
            ticks: ticks.elapsed(),
        });
    }
}

/// Single pass over all constraints. Returns `true` if any constraint improved.
fn foic_pass(matrix: &ConstraintMatrix, rc: &mut ReducedCosts, ticks: &mut TickCounter) -> bool {
    let zero = Rational::zero();
    let mut improved = false;

    for idx in 0..matrix.num_constraints() {
        let c_id = ConstraintId(idx as u32);

        charge_span!(ticks, F0IC_CONSTRAINT_BETA, "f0ic_constraint");

        // Build knapsack variables from this constraint row.
        let vars: Vec<KnapsackVar> = matrix
            .row(c_id)
            .map(|(j, a_j)| KnapsackVar {
                id: j,
                a_j,
                c_j: rc.knapsack_cost(j),
            })
            .collect();

        // rc_slack for inequality (as a ceiling), None for equality.
        let rc_slack_opt = if matrix.is_equality(c_id) {
            None
        } else {
            Some(rc.rc_slack(c_id))
        };

        let residual = Rational::from(matrix.rhs(c_id));
        let kr = solve_knapsack(&vars, rc_slack_opt, residual, ticks);

        let k = kr.y_c - rc.rc_slack(c_id);
        if k <= zero {
            continue;
        }

        // Apply EPT for this constraint (returns false and flags vars on overflow).
        if apply_constraint_ept(c_id, matrix, k, rc) {
            improved = true;
        }
    }

    improved
}

/// Apply a direct EPT for step size `k` along constraint `c_id`.
///
/// **All arithmetic is pre-checked using i128 intermediates before any state
/// is modified.**  This covers every Ratio<i64> cross-multiplication that
/// would otherwise be unchecked:
///   - `k × a_j` for each variable
///   - the node-consistency update `s + k×a_j` and `rc1 - k×a_j`
///   - the per-variable δ_∅ shift and its accumulation
///   - `k × rhs` and the final `δ_∅ + total_increment`
///   - the new `rc_slack + k`
///
/// If any step overflows i64, the EPT is skipped entirely: all variables in
/// the row are flagged `rounding_zero` (suppressed until θ is halved) and the
/// function returns `false`.  No state is changed on failure.
///
/// Returns `true` when the EPT was successfully applied.
fn apply_constraint_ept(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    k: Rational,
    rc: &mut ReducedCosts,
) -> bool {
    let zero = Rational::zero();

    // ── Helper: flag all row variables and return false ───────────────────
    macro_rules! overflow {
        () => {{
            for (j, _) in matrix.row(c_id) {
                rc.set_rounding_zero(j, true);
            }
            return false;
        }};
    }

    // ── Pre-check rc_slack update ─────────────────────────────────────────
    let new_slack = match checked_add_wide(rc.rc_slack(c_id), k) {
        Some(v) => v,
        None => overflow!(),
    };

    // ── Pre-check k × rhs ─────────────────────────────────────────────────
    let rhs_product = match checked_mul_wide(k, Rational::from(matrix.rhs(c_id))) {
        Some(v) => v,
        None => overflow!(),
    };

    // ── Pre-check per-variable updates and accumulate δ_∅ increment ──────
    let mut dz_increment = zero;
    let mut var_updates: Vec<(crate::model::VarId, Rational)> = Vec::new();

    for (j, a_j) in matrix.row(c_id) {
        // k × a_j
        let k_aj = match checked_mul_wide(k, Rational::from(a_j)) {
            Some(v) => v,
            None => overflow!(),
        };

        let s = rc.rc_signed(j);
        let rc0 = if s > zero { s } else { zero };
        let rc1 = if s < zero { -s } else { zero };

        // rc1_after = rc1 − k_aj  (= rc1 + (−k_aj))
        let rc1_after = match checked_add_wide(rc1, -k_aj) {
            Some(v) => v,
            None => overflow!(),
        };
        let shift = rc0.min(rc1_after);

        // new signed value
        let new_s = match checked_add_wide(s, k_aj) {
            Some(v) => v,
            None => overflow!(),
        };

        // accumulate δ_∅ shift
        dz_increment = match checked_add_wide(dz_increment, shift) {
            Some(v) => v,
            None => overflow!(),
        };

        var_updates.push((j, new_s));
    }

    // ── Check total δ_∅ increment and final δ_∅ value ────────────────────
    let total_dz_increment = match checked_add_wide(dz_increment, rhs_product) {
        Some(v) => v,
        None => overflow!(),
    };
    if checked_add_wide(rc.delta_zero(), total_dz_increment).is_none() {
        overflow!();
    }

    // ── All checks passed — apply atomically ─────────────────────────────
    for (j, new_s) in var_updates {
        rc.set_signed(j, new_s);
    }
    rc.set_rc_slack(c_id, new_slack);
    rc.add_delta_zero(total_dz_increment);
    true
}
