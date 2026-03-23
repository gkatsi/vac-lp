//! VAC algorithm: F∅IC preprocessing and full VAC loop (§2.2, §2.3a).

use num_traits::Zero;

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::{ConflictAnalysisResult, Direction, analyze_conflict};
use crate::ept::{EptStepResult, apply_ept, compute_step_size};
use crate::knapsack::{KnapsackVar, solve_knapsack};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{ConflictKind, PropResult, propagate_constraint};
use crate::rational::Rational;
use crate::rational::{checked_add_wide, checked_mul_wide};
use crate::reduced_costs::ReducedCosts;
use crate::sparse::ConstraintMatrix;
use crate::ticks::{TickCounter, costs::F0IC_CONSTRAINT_BETA};
use crate::trail::{PropQueue, Trail};

/// Progress event emitted by [`vac`] and [`foic`].
pub enum VacEvent {
    /// An F∅IC pass completed and improved the bound.
    Foic {
        bound: Rational,
        ticks: u64,
        num_fixed: usize,
    },
    /// An EPT step was applied inside the VAC inner loop.
    Step {
        bound: Rational,
        theta: Rational,
        ticks: u64,
        num_fixed: usize,
    },
    /// A VAC outer theta-level pass completed.
    Theta {
        bound: Rational,
        theta: Rational,
        ticks: u64,
        num_fixed: usize,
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

/// Check a single variable for a reduced-cost fixing opportunity.
/// If `delta_zero + rc[j][v] >= ub`, appends the fixing to `list` and `set`. O(1).
#[inline]
fn rc_fix_check_one(
    j: VarId,
    rc: &ReducedCosts,
    ub: Rational,
    set: &mut [Option<bool>],
    list: &mut Vec<(VarId, bool)>,
) {
    if set[j.0 as usize].is_some() {
        return;
    }
    let fix_val = if rc.delta_zero() + rc.rc0(j) >= ub {
        Some(true)
    } else if rc.delta_zero() + rc.rc1(j) >= ub {
        Some(false)
    } else {
        None
    };
    if let Some(v) = fix_val {
        set[j.0 as usize] = Some(v);
        list.push((j, v));
    }
}

/// Scan all variables for reduced-cost fixing opportunities.
/// If `delta_zero + rc[j][v] >= ub`, variable `j` is fixed to `1-v`.
/// New fixings are appended to `list` and recorded in `set`. O(nv).
#[allow(clippy::needless_range_loop)] // index needed for write-back
fn rc_fix_scan(
    nv: usize,
    rc: &ReducedCosts,
    ub: Rational,
    set: &mut [Option<bool>],
    list: &mut Vec<(VarId, bool)>,
) {
    for j_idx in 0..nv {
        if set[j_idx].is_some() {
            continue;
        }
        let j = VarId(j_idx as u32);
        let fix_val = if rc.delta_zero() + rc.rc0(j) >= ub {
            Some(true) // setting x_j=0 costs >= ub → fix x_j=1
        } else if rc.delta_zero() + rc.rc1(j) >= ub {
            Some(false) // setting x_j=1 costs >= ub → fix x_j=0
        } else {
            None
        };
        if let Some(v) = fix_val {
            set[j_idx] = Some(v);
            list.push((j, v));
        }
    }
}

/// Run the full VAC algorithm: F∅IC preprocessing then the theta-schedule loop.
///
/// - `ε` = 1/1_000_000 (minimum theta threshold).
/// - Automatically selects initial θ = max(rc[j][v]) over all variables/sides.
/// - Halves θ when a theta level finds no improvement.
/// - Emits [`VacEvent::Foic`] after each improving F∅IC pass and
///   [`VacEvent::Theta`] at the end of each outer-loop VAC pass.
/// - When `upper_bound` is provided, performs reduced-cost fixing after every
///   EPT step and appends newly fixed `(VarId, value)` pairs to `rc_fixed`.
pub fn vac(
    problem: &Problem<'_>,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    rc_fixed: &mut Vec<(VarId, bool)>,
) -> StopReason {
    let nc = problem.matrix.num_constraints();
    let nv = problem.var_index.num_vars();

    // Build rc_fixed_set from the incoming rc_fixed list.
    let mut rc_fixed_set: Vec<Option<bool>> = vec![None; nv];
    for &(j, v) in rc_fixed.iter() {
        rc_fixed_set[j.0 as usize] = Some(v);
    }

    // F∅IC preprocessing.
    foic(
        problem.matrix,
        rc,
        ticks,
        on_event,
        upper_bound,
        nv,
        &mut rc_fixed_set,
        rc_fixed,
    );
    if ticks.budget_exceeded() {
        return StopReason::BudgetExhausted;
    }

    let epsilon = Rational::new(1i64, 1_000_000i64);

    // Auto-select initial theta: max rc side over all vars.
    let mut theta = initial_theta(nv, rc);

    // Pre-allocate reusable structures.
    let mut trail = Trail::new(nv);
    let mut queue = PropQueue::new(nc);
    let mut dir = Direction::new(nv, nc);

    // Seed the trail with all RC-fixed literals found during F∅IC.
    // `in_trail` tracks how many rc_fixed entries have been pushed to the trail.
    for &(j, v) in rc_fixed.iter() {
        trail.push_decision(j, v);
    }
    let mut in_trail = rc_fixed.len();

    while theta >= epsilon {
        if ticks.budget_exceeded() {
            return StopReason::BudgetExhausted;
        }

        let mut improved = false;
        let mut consecutive_discards: u32 = 0;

        loop {
            if ticks.budget_exceeded() {
                return StopReason::BudgetExhausted;
            }

            // ── Restore persistent state ───────────────────────────────────
            // Truncate back to the RC-fixed prefix, then push any newly
            // discovered RC-fixed literals (found during a previous EPT step).
            trail.truncate(in_trail);
            for &(j, v) in &rc_fixed[in_trail..] {
                trail.push_decision(j, v);
            }
            in_trail = rc_fixed.len();
            queue.clear();

            // ── Phase 1: Virtual phase ─────────────────────────────────────
            let vn = |j: VarId| -> String {
                problem
                    .var_names
                    .get(j.0 as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("x{}", j.0))
            };
            for j_idx in 0..nv {
                let j = crate::model::VarId(j_idx as u32);
                if trail.is_fixed(j) {
                    continue; // already fixed by RC fixing
                }
                if rc.rounding_zero(j) {
                    continue;
                }
                if rc.rc0(j) >= theta {
                    eprintln!("[VIRT] {}=1 (rc0={} >= theta={})", vn(j), rc.rc0(j), theta);
                    trail.push_decision(j, true);
                } else if rc.rc1(j) >= theta {
                    eprintln!("[VIRT] {}=0 (rc1={} >= theta={})", vn(j), rc.rc1(j), theta);
                    trail.push_decision(j, false);
                }
            }

            // Initialize propagation queue: RC-fixed constraints first so they
            // are propagated before theta-based fixings.
            for &(j, _) in &rc_fixed[..in_trail] {
                for c_id in problem.var_index.constraints_of(j) {
                    queue.enqueue(c_id);
                }
            }
            for c_idx in 0..nc {
                let c_id = ConstraintId(c_idx as u32);
                if problem.matrix.row(c_id).any(|(j, _)| trail.is_fixed(j)) {
                    queue.enqueue(c_id);
                }
            }

            // ── Phase 2: Propagation ───────────────────────────────────────
            let mut conflict: Option<(ConstraintId, ConflictKind)> = None;

            while let Some(c_id) = queue.dequeue() {
                match propagate_constraint(
                    c_id,
                    problem,
                    &mut trail,
                    rc,
                    Some(theta),
                    &mut queue,
                    ticks,
                ) {
                    PropResult::Ok => {}
                    PropResult::Conflict { constraint, kind } => {
                        conflict = Some((constraint, kind));
                        break;
                    }
                }
            }

            if conflict.is_none() {
                // VAC-consistent at this theta level.
                break;
            }

            let (conflict_c, kind) = conflict.unwrap();

            // ── Phase 3: Conflict analysis ─────────────────────────────────
            let ca_result = analyze_conflict(
                conflict_c,
                kind,
                problem.matrix,
                &trail,
                rc,
                theta,
                &mut dir,
                ticks,
                &rc_fixed_set,
                problem.var_names,
            );

            if matches!(ca_result, ConflictAnalysisResult::Abort) {
                // Arithmetic overflow or R<=0: discard this direction, continue.
                consecutive_discards = 0; // different path, not the same stuck loop
                continue;
            }

            // ── Phase 4: Compute step size ─────────────────────────────────
            match compute_step_size(&dir, rc, ticks, &rc_fixed_set) {
                EptStepResult::Infeasible => {
                    eprintln!("[EPT] infeasible");
                    return StopReason::Infeasible;
                }
                EptStepResult::Discard => {
                    // k=0 bottleneck already handled by compute_step_size
                    // (sets rounding_zero_slack flags). Continue.
                    let zero = crate::rational::Rational::zero();
                    let vn = |j: VarId| -> String {
                        problem
                            .var_names
                            .get(j.0 as usize)
                            .cloned()
                            .unwrap_or_else(|| format!("x{}", j.0))
                    };
                    let bottleneck_vars: Vec<_> = dir
                        .dirty_vars()
                        .iter()
                        .filter(|&&j| {
                            (dir.coeff(j) > zero && rc.rc1(j) == zero)
                                || (dir.coeff(j) < zero && rc.rc0(j) == zero)
                        })
                        .map(|&j| format!("{}(c={})", vn(j), dir.coeff(j)))
                        .collect();
                    let total_vars = dir
                        .dirty_vars()
                        .iter()
                        .filter(|&&j| dir.coeff(j) != zero)
                        .count();
                    let slack_info: Vec<_> = dir
                        .dirty_slacks()
                        .iter()
                        .filter(|&&i| dir.slack_coeff(i) > zero)
                        .map(|&i| {
                            format!(
                                "C{}:d={} rc_slack={} rz={}",
                                i.0,
                                dir.slack_coeff(i),
                                rc.rc_slack(i),
                                rc.rounding_zero_slack(i),
                            )
                        })
                        .collect();
                    eprintln!(
                        "[EPT] discard (k=0)  vars={} bottleneck=[{}]  slacks: {}",
                        total_vars,
                        bottleneck_vars.join(", "),
                        slack_info.join(", "),
                    );
                    consecutive_discards += 1;
                    assert!(
                        consecutive_discards <= 1,
                        "BUG: consecutive k=0 discards at theta={theta} — \
                         same direction produced twice with no progress. \
                         vars={total_vars} slacks=[{}]",
                        slack_info.join(", "),
                    );
                    continue;
                }
                EptStepResult::Step(k) => {
                    eprintln!("[EPT] step k={}", k);
                    apply_ept(&dir, k, rc, ticks, &rc_fixed_set);
                    improved = true;
                    consecutive_discards = 0;
                    if let Some(ub) = upper_bound {
                        rc_fix_scan(nv, rc, ub, &mut rc_fixed_set, rc_fixed);
                    }
                    on_event(VacEvent::Step {
                        bound: rc.delta_zero(),
                        theta,
                        ticks: ticks.elapsed(),
                        num_fixed: rc_fixed.len(),
                    });
                }
            }
        }

        on_event(VacEvent::Theta {
            bound: rc.delta_zero(),
            theta,
            ticks: ticks.elapsed(),
            num_fixed: rc_fixed.len(),
        });

        if !improved {
            // Next theta is the smaller of theta/2 and the largest rc strictly
            // below theta. The halving ensures geometric convergence; the rc
            // jump skips past regions where no variable would be newly fixed.
            let zero = Rational::zero();
            let half_theta = theta / Rational::from(2i64);
            let mut best_rc = zero;
            for j_idx in 0..nv {
                let j = crate::model::VarId(j_idx as u32);
                let m = rc.rc0(j).max(rc.rc1(j));
                if m > zero && m < theta && m > best_rc {
                    best_rc = m;
                }
            }
            if best_rc <= zero {
                break;
            }
            theta = half_theta.min(best_rc);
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
#[allow(clippy::too_many_arguments)]
pub fn foic(
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    nv: usize,
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
) {
    loop {
        if ticks.budget_exceeded() {
            return;
        }
        let improved = foic_pass(matrix, rc, ticks, upper_bound, nv, rc_fixed_set, rc_fixed);
        if !improved {
            return;
        }
        on_event(VacEvent::Foic {
            bound: rc.delta_zero(),
            ticks: ticks.elapsed(),
            num_fixed: rc_fixed.len(),
        });
    }
}

/// Single pass over all constraints. Returns `true` if any constraint improved.
fn foic_pass(
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    upper_bound: Option<Rational>,
    nv: usize,
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
) -> bool {
    let zero = Rational::zero();
    let mut improved = false;

    for idx in 0..matrix.num_constraints() {
        let c_id = ConstraintId(idx as u32);

        charge_span!(ticks, F0IC_CONSTRAINT_BETA, "f0ic_constraint");

        // Build knapsack variables from this constraint row, excluding RC-fixed
        // variables. Fixed variables contribute a_j·v_j to the LHS as a
        // constant, so we subtract that from the residual instead.
        let mut residual = Rational::from(matrix.rhs(c_id));
        let vars: Vec<KnapsackVar> = matrix
            .row(c_id)
            .filter_map(|(j, a_j)| {
                if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
                    residual -= Rational::from(a_j) * Rational::from(v as i64);
                    None
                } else {
                    Some(KnapsackVar {
                        id: j,
                        a_j,
                        c_j: rc.knapsack_cost(j),
                    })
                }
            })
            .collect();

        // rc_slack for inequality (as a ceiling), None for equality.
        let rc_slack_opt = if matrix.is_equality(c_id) {
            None
        } else {
            Some(rc.rc_slack(c_id))
        };

        let kr = solve_knapsack(&vars, rc_slack_opt, residual, ticks);

        let k = kr.y_c - rc.rc_slack(c_id);
        if k <= zero {
            continue;
        }

        // Apply EPT for this constraint (returns false and flags vars on overflow).
        // δ_∅ is updated before variables inside, so targeted per-variable
        // checks are valid immediately after each variable is committed.
        if apply_constraint_ept(c_id, matrix, k, rc, upper_bound, rc_fixed_set, rc_fixed) {
            improved = true;
        }
    }

    // Full scan catches variables made fixable by δ_∅ increases that did not
    // involve their own reduced cost changing.
    if improved && let Some(ub) = upper_bound {
        rc_fix_scan(nv, rc, ub, rc_fixed_set, rc_fixed);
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
    upper_bound: Option<Rational>,
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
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

    // ── Pre-check k × rhs (will be reduced by fixed-variable contributions) ─
    let mut rhs_product = match checked_mul_wide(k, Rational::from(matrix.rhs(c_id))) {
        Some(v) => v,
        None => overflow!(),
    };

    // ── Pre-check per-variable updates and accumulate δ_∅ increment ──────
    // RC-fixed variables are absent: their constant LHS contribution a_j·v_j
    // is subtracted from the rhs_product instead of updating their rc.
    let mut dz_increment = zero;
    let mut var_updates: Vec<(crate::model::VarId, Rational)> = Vec::new();

    for (j, a_j) in matrix.row(c_id) {
        // k × a_j
        let k_aj = match checked_mul_wide(k, Rational::from(a_j)) {
            Some(v) => v,
            None => overflow!(),
        };

        // RC-fixed: fold k·a_j·v_j into the rhs adjustment; skip rc update.
        if let Some(v) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            let fixed_contribution = match checked_mul_wide(k_aj, Rational::from(v as i64)) {
                Some(fv) => fv,
                None => overflow!(),
            };
            rhs_product = match checked_add_wide(rhs_product, -fixed_contribution) {
                Some(v) => v,
                None => overflow!(),
            };
            continue;
        }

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

    // ── All checks passed — apply: δ_∅ first, then per-variable ─────────
    rc.add_delta_zero(total_dz_increment);
    rc.set_rc_slack(c_id, new_slack);
    if let Some(ub) = upper_bound {
        for (j, new_s) in var_updates {
            rc.set_signed(j, new_s);
            rc_fix_check_one(j, rc, ub, rc_fixed_set, rc_fixed);
        }
    } else {
        for (j, new_s) in var_updates {
            rc.set_signed(j, new_s);
        }
    }
    true
}
