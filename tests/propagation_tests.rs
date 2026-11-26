use vac_lp::constraint_slack::ConstraintSlack;
use vac_lp::model::{ConstraintId, ModelBuilder, Problem, VarId};
use vac_lp::propagation::{
    ConflictKind, NO_LE_SIDE, PropResult, PropagationBuffers, PropagationContext, Side,
    knapsack_prop, propagate_bounds_split_with_buffers, propagate_constraint,
    propagate_constraint_with_buffers, propagate_knapsack_split_with_buffers, row_prop, row_queue,
};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::a as r;
// `rat` is only used by the Rational-only (non-dyadic-valued) tests below.
#[cfg(not(feature = "dyadic"))]
use vac_lp::scalar::ar as rat;
use vac_lp::ticks::TickCounter;
use vac_lp::trail::Trail;

// Helpers ─────────────────────────────────────────────────────────────────────

fn ticks() -> TickCounter {
    TickCounter::unlimited()
}

// ── Step 1: Undershoot conflict ───────────────────────────────────────────────

#[test]
fn undershoot_conflict_all_fixed_zero() {
    // C: x0 + x1 + x2 ≥ 1 (stored as x0+x1+x2 - s = 1, inequality).
    // Fix all to 0. residual=1, lhs_max=0 < 1 → conflict (undershoot).
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_virtual(x[0], false);
    trail.push_virtual(x[1], false);
    trail.push_virtual(x[2], false);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(
        res,
        PropResult::Conflict {
            constraint: _,
            kind: ConflictKind::Undershoot
        }
    ));
}

#[test]
fn undershoot_conflict_partially_fixed() {
    // C: x0 + x1 ≥ 1. Fix x0=0. Free: x1 (a=1). residual=1.
    // lhs_max = 1 = residual, no conflict. Force: lhs_max - a_1 = 0 < 1 → force x1=1.
    // Then re-propagate: all fixed, residual=0, lhs_max=0. 0 >= 0 OK.
    // Actually let's fix BOTH to 0 after: x0=0, fix x1=0 → conflict here.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], false);
    trail.push_virtual(x[1], false);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(
        res,
        PropResult::Conflict {
            constraint: _,
            kind: ConflictKind::Undershoot
        }
    ));
}

// ── Step 2: Overshoot conflict (equality) ────────────────────────────────────

#[test]
fn overshoot_conflict_equality() {
    // C: x0 + x1 = 1 (equality). Fix x0=1, x1=1.
    // residual = 1 - 1 - 1 = -1. No free vars. lhs_min=0 > -1 → overshoot conflict.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], true);
    trail.push_virtual(x[1], true);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(
        res,
        PropResult::Conflict {
            constraint: _,
            kind: ConflictKind::Overshoot
        }
    ));
}

#[test]
fn inequality_lhs_min_exceeds_residual_is_not_conflict() {
    // C: x0 + x1 ≥ 1 (inequality). Fix x0=1, x1=1.
    // residual = 1 - 1 - 1 = -1. No free vars. lhs_min=0 > -1 → slack absorbs, OK.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], true);
    trail.push_virtual(x[1], true);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
}

// ── Step 2: Bound tightening (forcing) ───────────────────────────────────────

#[test]
fn force_positive_coeff_to_one() {
    // C: x0 + x1 ≥ 1. Fix x0=0. Free: x1 (a=1). residual=1.
    // lhs_max=1=residual, no undershoot. lhs_max - a_1 = 0 < 1 → force x1=1.
    // Costs=0 so knapsack y_c=0 = rc_slack=0, LP conflict not triggered.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], false);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert!(trail.is_fixed(x[1]));
    assert_eq!(trail.value(x[1]), Some(true));
}

#[test]
fn simultaneous_forcings_preserve_discovery_order() {
    // C: x0 + x1 + x2 >= 2. With x0=0, both x1 and x2 are forced to 1 by
    // bound propagation. They should be pushed in row/discovery order, not in
    // hash iteration order.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 2, false)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_virtual(x[0], false);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );

    assert!(matches!(res, PropResult::Ok));
    let trail_vars: Vec<_> = trail.iter().collect();
    assert_eq!(trail_vars, vec![x[0], x[1], x[2]]);
}

#[test]
fn force_positive_coeff_to_zero_overshoot() {
    // C: x0 + x1 = 1 (equality). Fix x0=1. Free: x1 (a=1).
    // residual = 1 - 1 = 0. lhs_min = 0 = residual. lhs_min + a_1 = 1 > 0 → force x1=0.
    // Costs=0 so knapsack y_c=0 = rc_slack=0, LP conflict not triggered.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], true);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert!(trail.is_fixed(x[1]));
    assert_eq!(trail.value(x[1]), Some(false));
}

#[test]
fn contradiction_with_trail_is_conflict() {
    // C: x0 + x1 ≥ 1. x0=0 fixed. Force x1=1.
    // But x1 is already fixed to 0 → contradiction conflict.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], false);
    trail.push_virtual(x[1], false); // x1 pre-fixed to 0

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    // lhs_max=0 < residual=1 → undershoot conflict
    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Conflict { .. }));
}

// ── Step 3: Knapsack propagation ──────────────────────────────────────────────

#[test]
fn knapsack_forces_expensive_var_to_zero() {
    // C: x0 + x1 ≥ 1 (inequality). All free. rc[x0]=-3 (signed), rc[x1]=-0 (signed).
    // c_0 = -rc_signed(x0) = 3, c_1 = 0. rc_slack[C] = 0.
    // Knapsack: sort by c/a: x1(0), x0(3). rc_slack=0.
    // y_c = 0 (slack boundary). rc_knapsack(x0) = 3 - 0 = 3 > 0 → force x0=0.
    // rc_knapsack(x1) = 0 - 0 = 0 → split.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(3), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    // rc_slack starts at 0 by default
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert!(trail.is_fixed(x[0]));
    assert_eq!(trail.value(x[0]), Some(false));
}

#[test]
fn knapsack_forces_cheap_var_to_one() {
    // C: x0 + x1 ≥ 1 (inequality). All free. c_0 = 0, c_1 = 3. rc_slack[C] = 2.
    // x0 fills the row exactly, so the optimal steps are the interval [0, 3]:
    // at 3, rc_knapsack(x0) = 0 - 3 < 0 → forced 1; at 0,
    // rc_knapsack(x1) = 3 > 0 → forced 0. The only optimum is x0 = 1, x1 = 0.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(3)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_rc_slack(c, r(2));
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert_eq!(trail.value(x[0]), Some(true));
    assert_eq!(trail.value(x[1]), Some(false));
}

#[test]
fn knapsack_does_not_force_on_mixed_sign_zero_balance() {
    // C: -x0 + x1 >= 0. All free. rc_knapsack(x0)=0, rc_knapsack(x1)=0,
    // rc_slack[C]=1616. The zero-cost feasible solution is x0=x1=s=0, so LP-rc
    // must not force x1=1 merely because slack is expensive.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], -1), (x[1], 1)], 0, false)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(model.num_vars);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_rc_slack(c, r(1616));
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert_eq!(trail.value(x[0]), None);
    assert_eq!(trail.value(x[1]), None);
}

// ── Enqueuing ────────────────────────────────────────────────────────────────

#[test]
fn forced_vars_constraints_enqueued() {
    // C0: x0 + x1 ≥ 1. C1: x1 + x2 ≥ 1.
    // Propagate C0 with x0=0 fixed. Force x1=1.
    // x1 is in C1 → C1 must be enqueued (not C0).
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let c1 = b.add_constraint(&[(x[1], 1), (x[2], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_virtual(x[0], false);

    // Costs=0 so knapsack y_c=0 = rc_slack=0; LP conflict not triggered.
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    propagate_constraint(
        c0,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );

    assert!(trail.is_fixed(x[1]));
    // C1 should be enqueued (x1 was forced and is in C1)
    // C0 should not be re-enqueued (it's the current constraint)
    let mut dequeued = Vec::new();
    while let Some(p) = queue.dequeue() {
        dequeued.push(row_prop(p).0);
    }
    assert!(dequeued.contains(&c1));
    assert!(!dequeued.contains(&c0));
}

// ── Step 3: Knapsack LP conflict ──────────────────────────────────────────────

#[test]
fn knapsack_lp_conflict_when_y_c_exceeds_rc_slack() {
    // C: x0 + x1 >= 1 (inequality). Both free. knapsack_cost(x0)=5, (x1)=5.
    // rc_slack[C] = 0.
    // Knapsack: sort by ratio 5/1=5. Phase A: first var contribution=1 >= remaining=1
    // → split at ratio 5. y_c = 5 > rc_slack = 0 → LP conflict.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(5), b.add_variable(5)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(
        matches!(
            res,
            PropResult::Conflict {
                constraint: _,
                kind: ConflictKind::LpDual
            }
        ),
        "expected LP conflict, got {res:?}"
    );
    // No variables should have been propagated onto the trail.
    assert!(!trail.is_fixed(x[0]));
    assert!(!trail.is_fixed(x[1]));
}

#[test]
fn lp_dual_conflict_fires_when_a_sub_theta_price_covers_theta() {
    // C: x0 + ... + x9 >= 9, every rc1 = 1, theta = 2. The knapsack fills nine
    // items at ratio 1, so y_c = 1 — half the threshold, and the price gate
    // alone would stay shut. But raising the row's multiplier by 1 banks
    // 1 * 9 = 9, four and a half thresholds' worth, so the conflict must fire.
    let mut b = ModelBuilder::new();
    let x: Vec<_> = (0..10).map(|_| b.add_variable(1)).collect();
    let row: Vec<_> = x.iter().map(|&j| (j, 1)).collect();
    let c = b.add_constraint(&row, 9, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(x.len());
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        Some(r(2)), // theta = 2 = 2 * y_c
        &mut queue,
        &mut t,
    );
    assert!(
        matches!(
            res,
            PropResult::Conflict {
                constraint: _,
                kind: ConflictKind::LpDual
            }
        ),
        "expected LP-dual conflict from a sub-theta price on a wide row, got {res:?}"
    );
    // The forcing gate is the narrower one and is unchanged: nothing is forced.
    assert!(x.iter().all(|&j| !trail.is_fixed(j)));
}

#[test]
fn lp_dual_conflict_declines_when_the_banked_bound_is_under_theta() {
    // Same shape, one unit of residual: y_c = 1 banks 1 * 1 = 1 < theta = 2.
    // Below a threshold's worth, so the conflict stays suppressed and the
    // theta schedule is left to lower the threshold instead.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        Some(r(2)),
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert!(!trail.is_fixed(x[0]));
    assert!(!trail.is_fixed(x[1]));
}

#[test]
fn knapsack_step_off_leaves_the_lp_dual_conflict_undetected() {
    // The model of `knapsack_lp_conflict_when_y_c_exceeds_rc_slack`, propagated
    // with the knapsack step switched off: bound consistency has nothing to say
    // about `x0 + x1 >= 1` with both free, so the row comes back clean. The
    // deduction is not lost for good — once theta falls far enough to fix the
    // costly literals away, the row fails bound consistency instead.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(5), b.add_variable(5)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let problem = Problem {
        matrix: &model.matrix,
        var_index: &model.var_index,
        var_names: vac_lp::model::VarNames::empty(),
        obj: &model.obj,
    };
    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut slack = ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, &trail);
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut buffers = PropagationBuffers::default();
    let mut t = ticks();
    let mut ctx = PropagationContext {
        problem: &problem,
        trail: &mut trail,
        slack: &mut slack,
        rc: &rc,
        theta: None,
        knapsack: false,
        ticks: &mut t,
        groups: None,
        le_allowance: &[],
    };

    let res = propagate_constraint_with_buffers(c, &mut ctx, &mut buffers, &mut queue);
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert!(!trail.is_fixed(x[0]));
    assert!(!trail.is_fixed(x[1]));
}

// ── The `≤` side of an inequality ────────────────────────────────────────────

/// Propagate one side of `x0 + x1 + x2 >= 1` with `x0 = 1` and the given
/// `≤`-side allowance, returning the result and the trail.
fn propagate_le_side_of_cover(allowance: i64, fix_x1: bool) -> (PropResult, Trail, [VarId; 3]) {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();

    let problem = Problem {
        matrix: &model.matrix,
        var_index: &model.var_index,
        var_names: vac_lp::model::VarNames::empty(),
        obj: &model.obj,
    };
    let mut trail = Trail::new(3);
    trail.push_virtual(x[0], true);
    if fix_x1 {
        trail.push_virtual(x[1], true);
    }
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut slack = ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, &trail);
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut buffers = PropagationBuffers::default();
    let mut t = ticks();
    let allowances = [allowance];
    let mut ctx = PropagationContext {
        problem: &problem,
        trail: &mut trail,
        slack: &mut slack,
        rc: &rc,
        theta: Some(r(1)),
        knapsack: false,
        ticks: &mut t,
        groups: None,
        le_allowance: &allowances,
    };
    let res = propagate_bounds_split_with_buffers(c, Side::Le, &mut ctx, &mut buffers, &mut queue);
    (res, trail, x)
}

#[test]
fn an_allowance_of_zero_forces_the_rest_of_a_satisfied_cover_to_zero() {
    // `x0 = 1` already meets the right-hand side, and with no excess allowed
    // the `≤` side `x0 + x1 + x2 <= 1` rules out every other literal.
    let (res, trail, x) = propagate_le_side_of_cover(0, false);
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert_eq!(trail.value(x[1]), Some(false));
    assert_eq!(trail.value(x[2]), Some(false));
}

#[test]
fn an_allowance_of_one_leaves_room_for_a_second_literal() {
    let (res, trail, x) = propagate_le_side_of_cover(1, false);
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert!(!trail.is_fixed(x[1]));
    assert!(!trail.is_fixed(x[2]));
}

#[test]
fn no_le_side_leaves_the_inequality_one_sided() {
    let (res, trail, x) = propagate_le_side_of_cover(NO_LE_SIDE, true);
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert!(!trail.is_fixed(x[2]));
}

#[test]
fn excess_beyond_the_allowance_is_an_overshoot() {
    // `x0 = x1 = 1` exceeds the right-hand side by one unit, which an allowance
    // of zero rules out.
    let (res, _, _) = propagate_le_side_of_cover(0, true);
    assert!(
        matches!(
            res,
            PropResult::Conflict {
                constraint: _,
                kind: ConflictKind::Overshoot
            }
        ),
        "got {res:?}"
    );
    // One unit of excess is within an allowance of one; the third literal
    // is forced out instead.
    let (res, trail, x) = propagate_le_side_of_cover(1, true);
    assert!(matches!(res, PropResult::Ok), "got {res:?}");
    assert_eq!(trail.value(x[2]), Some(false));
}

// ── Tick counter ─────────────────────────────────────────────────────────────

#[test]
fn ticks_charged_for_propagation() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = TickCounter::new(u64::MAX);

    propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(t.elapsed() > 0);
}

// ── No-op on fully satisfied constraint ──────────────────────────────────────

#[test]
fn satisfied_constraint_no_conflict() {
    // C: x0 + x1 ≥ 1. x0 = 1 fixed. residual = 0.
    // lhs_max = 1 (x1 free), lhs_min = 0. 1 >= 0 and 0 <= 0. OK, no structural conflict.
    // Knapsack: free vars = {x1}, c_1 = 0 (rc_signed=0 → cost=0), rc_slack=0.
    // Phase B: x1 ratio = 0/1 = 0. rc_slack = 0. ratio >= rc_slack → y_c = 0.
    // rc_knapsack(x1) = 0 - 0*1 = 0 → split, not forced.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_virtual(x[0], true);

    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert!(!trail.is_fixed(x[1]));
}

// ── Theta-gated LP-rc: knapsack forcing suppressed when y_c ≤ θ ─────────────

// Uses non-dyadic rc values (1/10), so it only runs on the Rational backend.
#[cfg(not(feature = "dyadic"))]
#[test]
fn lp_rc_forcing_suppressed_when_y_c_within_theta() {
    // x1 + x2 = 1 (equality). rc1(x1) = 1/10, rc1(x2) = 1/2. theta = 1.
    // Both variables are free (rc < theta).
    //
    // Knapsack: c_1 = 1/10, c_2 = 1/2. Ratios: x1=1/10, x2=1/2.
    // Split at x1 (fills residual=1). y_c = 1/10.
    // rc_knapsack(x2) = 1/2 - 1/10 = 2/5 > 0 → would force x2=0.
    //
    // But y_c = 1/10 < theta = 1: the LP deduction is within the virtual-phase
    // budget. With the theta gate, the forcing is suppressed and x2 stays free.
    // Without the gate, x2 would be spuriously forced to 0.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true).unwrap(); // equality
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x[0], rat(-1, 10)); // rc1(x1) = 1/10
    rc.set_signed(x[1], rat(-1, 2)); // rc1(x2) = 1/2
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        Some(r(1)), // theta = 1: gate LP-rc forcings
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    // x2 must NOT be forced — the knapsack's y_c = 1/10 < theta = 1.
    assert!(
        !trail.is_fixed(x[1]),
        "x2 should not be forced when y_c < theta"
    );
    assert!(
        !trail.is_fixed(x[0]),
        "x1 should not be forced when y_c < theta"
    );
}

// Uses non-dyadic rc values (1/10), so it only runs on the Rational backend.
#[cfg(not(feature = "dyadic"))]
#[test]
fn lp_dual_conflict_fires_below_the_current_multiplier() {
    // x1 + x2 >= 1 (inequality), multiplier already 1, knapsack costs 1/10 and
    // 1/2 (net of that multiplier). Raising it by a further 1/10 gains 1/10:
    // the knapsack's dual is that *change*, so the row is a conflict whatever
    // the multiplier it starts from. (Comparing the change with the multiplier
    // itself, as the solver once did, hid it.)
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x[0], rat(-1, 10));
    rc.set_signed(x[1], rat(-1, 2));
    rc.set_rc_slack(c, r(1));
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(
        res,
        PropResult::Conflict {
            kind: ConflictKind::LpDual,
            ..
        }
    ));
}

#[test]
fn lp_rc_forcing_active_without_theta_gate() {
    // x1 + x2 >= 1 (inequality), rc_slack = 2. Knapsack costs 0 and 1: x1
    // fills the row at no cost, so the optimal changes to the multiplier are
    // [0, 1] and the step is 0 — no conflict. With no theta gate the forcings
    // apply: at 1 x1 is priced below its ratio (forced 1), at 0 x2 above it
    // (forced 0).
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x[1], r(-1));
    rc.set_rc_slack(c, r(2));
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None, // no theta gate: all LP deductions active
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert_eq!(trail.value(x[0]), Some(true));
    assert_eq!(trail.value(x[1]), Some(false));
}

// ── A row's bound-consistency fixpoint ────────────────────────────────────────

#[test]
fn equality_within_row_cascade_reaches_fixpoint() {
    // -2·x0 - x2 = -1 (i.e. 2·x0 + x2 = 1): the max side forces x0 = 0 (taking
    // x0 = 1 overshoots to -2 < -1), and *after folding that in* the min side
    // forces x2 = 1. The second forcing only appears once the row state is
    // updated: the `≤` side, run as its own call after the `≥` side, finds it.
    // With one entry-state scan of both sides, x2 was missed until the row was
    // propagated again.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], -2), (x[1], -1)], -1, true)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = vac_lp::propagation::propagate_bounds_only(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert_eq!(trail.value(x[0]), Some(false), "x0 forced to 0 (max side)");
    assert_eq!(
        trail.value(x[1]),
        Some(true),
        "x2 forced to 1 by the cascade within the same propagation"
    );
}

#[test]
fn equality_cascade_exposes_conflict() {
    // 2·x0 - 3·x1 = -2 is infeasible over 0/1 (LHS ∈ {-3, -1, 0, 2}), but the
    // entry-state margins alone don't show it: the min side forces x0 = 0
    // (x0 = 1 leaves lhs_min + 2 = -1 > -2), and only *after* folding that in
    // is x1 forced by both sides at once (x1 = 0 undershoots, x1 = 1
    // overshoots). The old entry-state scan forced x0 = 0 and x1 = 1, returned
    // Ok, and left the row violated on the trail — the conflict had to be
    // rediscovered elsewhere. The fixpoint scan must detect it here.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], 2), (x[1], -3)], -2, true)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut t = ticks();

    let res = vac_lp::propagation::propagate_bounds_only(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        &mut queue,
        &mut t,
    );
    assert!(
        matches!(
            res,
            PropResult::Conflict {
                constraint: _,
                kind: ConflictKind::Undershoot
            }
        ),
        "cascade x0=0 leaves -3·x1 = -2: must conflict, got {res:?}"
    );
}

// ── Enqueue-time filtering of the knapsack queue ──────────────────────────────
//
// `propagate_bounds_split_with_buffers` offers a row to the knapsack queue only
// when the row could still deduce something once the bound queue has drained.
// The test is constant time and reads a witness the dequeue pre-pass left
// behind, so a row is filtered from its *second* offer onwards; the helper
// below therefore reports one answer per propagation round.

/// Propagate `c` once per round, applying that round's fixings first, and
/// report for each round whether the row was offered to the knapsack queue. A
/// round that is offered also runs the knapsack step, so the witness that step
/// records is visible to later rounds. Trail, slack and buffers persist across
/// rounds; reduced costs stay at their initial values, as they do within one
/// propagation pass.
fn knapsack_offers(
    model: &vac_lp::model::Model,
    c: ConstraintId,
    theta: Option<vac_lp::scalar::ActiveScalar>,
    rounds: &[&[(VarId, bool)]],
) -> Vec<bool> {
    knapsack_offers_at(model, c, theta, r(0), rounds)
}

/// [`knapsack_offers`] with row `c`'s multiplier set to `multiplier`.
fn knapsack_offers_at(
    model: &vac_lp::model::Model,
    c: ConstraintId,
    theta: Option<vac_lp::scalar::ActiveScalar>,
    multiplier: vac_lp::scalar::ActiveScalar,
    rounds: &[&[(VarId, bool)]],
) -> Vec<bool> {
    let problem = Problem {
        matrix: &model.matrix,
        var_index: &model.var_index,
        var_names: vac_lp::model::VarNames::empty(),
        obj: &model.obj,
    };
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_rc_slack(c, multiplier);
    let mut trail = Trail::new(model.obj.len());
    let mut slack = ConstraintSlack::new(problem.matrix);
    let mut queue = row_queue(model.matrix.num_constraints());
    let mut buffers = PropagationBuffers::default();
    let mut t = ticks();

    let mut offered = Vec::with_capacity(rounds.len());
    for fixings in rounds {
        for &(j, value) in *fixings {
            trail.push_virtual(j, value);
        }
        slack.rebuild_from_trail(problem.var_index, &trail);

        let mut ctx = PropagationContext {
            problem: &problem,
            trail: &mut trail,
            slack: &mut slack,
            rc: &rc,
            theta,
            knapsack: true,
            ticks: &mut t,
            groups: None,
            le_allowance: &[],
        };
        let res =
            propagate_bounds_split_with_buffers(c, Side::Ge, &mut ctx, &mut buffers, &mut queue);
        assert!(matches!(res, PropResult::Ok), "bound pass: {res:?}");
        let this_round = queue.contains(knapsack_prop(c));
        queue.cancel(knapsack_prop(c));
        offered.push(this_round);

        if this_round {
            let mut ctx = PropagationContext {
                problem: &problem,
                trail: &mut trail,
                slack: &mut slack,
                rc: &rc,
                theta,
                knapsack: true,
                ticks: &mut t,
                groups: None,
                le_allowance: &[],
            };
            let res = propagate_knapsack_split_with_buffers(c, &mut ctx, &mut buffers, &mut queue);
            assert!(matches!(res, PropResult::Ok), "knapsack pass: {res:?}");
        }
    }
    offered
}

#[test]
fn a_free_literal_covering_the_requirement_takes_the_row_off_the_queue() {
    // x0 + x1 >= 1 with both literals free: one of them alone satisfies the row
    // at no cost, so the knapsack dual cannot exceed rc_slack and the step has
    // nothing to bank. The first offer stands — no witness has been recorded
    // yet — and the pre-pass that then runs supplies one.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[], &[]]),
        [true, false]
    );
}

#[test]
fn costly_literals_leave_the_row_on_the_queue() {
    // The same row with both literals priced: coverage now costs something, so
    // the dual may exceed rc_slack and the row must be solved every time. The
    // price is kept under theta so the solve itself deduces nothing and the
    // rounds stay comparable.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[], &[]]),
        [true, true]
    );
}

#[test]
fn a_free_literal_takes_an_equality_row_off_the_queue() {
    // The knapsack's step on an equality is unbounded below, but a free
    // literal covering the requirement still keeps it at most zero, and a step
    // at most zero deduces nothing.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true).unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[], &[]]),
        [true, false]
    );
}

#[test]
fn a_free_literal_takes_the_row_off_the_queue_above_theta() {
    // The knapsack returns a change to the row's multiplier, so how large the
    // multiplier already is does not matter: a multiplier of 4 above a theta
    // of 2 still leaves the step at zero.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers_at(&model, c, Some(r(2)), r(4), &[&[], &[]]),
        [true, false]
    );
}

#[test]
fn without_a_threshold_every_row_is_offered() {
    // With no theta there is no gate to compare the dual against, so the filter
    // declines to rule the row out however cheap its literals are.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();
    assert_eq!(knapsack_offers(&model, c, None, &[&[], &[]]), [true, true]);
}

#[test]
fn a_row_already_satisfied_stays_off_the_queue_from_the_start() {
    // x0 + x1 + x2 >= 1 with x0 fixed to 1: the requirement is met, so the
    // knapsack LP is degenerate however the remaining literals are priced. This
    // reads off the incremental slack alone and needs no witness.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(5), b.add_variable(5), b.add_variable(5)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[(x[0], true)]]),
        [false]
    );
}

#[test]
fn a_fully_fixed_row_stays_off_the_queue_from_the_start() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(5), b.add_variable(5)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[(x[0], true), (x[1], true)]]),
        [false]
    );
}

#[test]
fn fixing_the_witness_away_puts_the_row_back_on_the_queue() {
    // 3*x0 + x1 + x2 + x3 >= 2: x0 alone covers the requirement, so the second
    // round is filtered. Fix x0 to 0 and no single free literal covers 2 any
    // more, so the row is offered again — the cached witness is re-derived
    // against the current trail rather than trusted.
    let mut b = ModelBuilder::new();
    let x = [
        b.add_variable(0),
        b.add_variable(0),
        b.add_variable(0),
        b.add_variable(0),
    ];
    let c = b
        .add_constraint(&[(x[0], 3), (x[1], 1), (x[2], 1), (x[3], 1)], 2, false)
        .unwrap();
    let model = b.build();
    assert_eq!(
        knapsack_offers(&model, c, Some(r(2)), &[&[], &[], &[(x[0], false)]]),
        [true, false, true]
    );
}

#[test]
fn a_negative_coefficient_literal_can_be_the_witness() {
    // x0 + x1 - 3*x2 >= -1 transforms to weight 3 on the complement of x2 and a
    // requirement of 2, which only that literal covers. It is free when its
    // objective coefficient is non-negative, and priced when it is not.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], -3)], -1, false)
        .unwrap();
    let free = b.build();
    assert_eq!(
        knapsack_offers(&free, c, Some(r(2)), &[&[], &[]]),
        [true, false]
    );

    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(-5)];
    let c = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], -3)], -1, false)
        .unwrap();
    let priced = b.build();
    assert_eq!(
        knapsack_offers(&priced, c, Some(r(2)), &[&[], &[]]),
        [true, true]
    );
}
