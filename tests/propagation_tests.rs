use vac_lp::model::{ModelBuilder, Problem};
use vac_lp::propagation::{ConflictKind, PropResult, propagate_constraint};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::a as r;
// `rat` is only used by the Rational-only (non-dyadic-valued) tests below.
#[cfg(not(feature = "dyadic"))]
use vac_lp::scalar::ar as rat;
use vac_lp::ticks::TickCounter;
use vac_lp::trail::{PropQueue, Trail};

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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    // lhs_max=0 < residual=1 → undershoot conflict
    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    // Knapsack: sort by ratio: x0(0), x1(3). residual=1.
    // Phase A: x0 ratio 0 < rc_slack 2. contribution=1 >= remaining=1 → split at x0. y_c = 0.
    // rc_knapsack(x0) = 0 - 0*1 = 0 → split, not forced.
    // rc_knapsack(x1) = 3 - 0*1 = 3 > 0 → forced 0.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(3)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_rc_slack(c, r(2));
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None,
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    assert_eq!(trail.value(x[0]), None); // split variable, not forced
    assert_eq!(trail.value(x[1]), Some(false)); // rc_knapsack > 0 → forced 0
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    propagate_constraint(
        c0,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    while let Some(c) = queue.dequeue() {
        dequeued.push(c);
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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

// ── Tick counter ─────────────────────────────────────────────────────────────

#[test]
fn ticks_charged_for_propagation() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = TickCounter::new(u64::MAX);

    propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
fn lp_rc_forcing_active_when_y_c_exceeds_theta() {
    // Same costs but theta = None (no gate) and inequality with rc_slack >= y_c
    // so no LP-dual conflict fires, only forcings.
    //
    // x1 + x2 >= 1 (inequality). rc_slack = 1 (>= y_c = 1/10).
    // Knapsack: y_c = 1/10. rc_knapsack(x2) = 1/2 - 1/10 = 2/5 > 0 → force x2=0.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap(); // inequality
    let model = b.build();

    let mut trail = Trail::new(2);
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x[0], rat(-1, 10)); // rc1(x1) = 1/10, knapsack_cost = 1/10
    rc.set_signed(x[1], rat(-1, 2)); // rc1(x2) = 1/2, knapsack_cost = 1/2
    rc.set_rc_slack(c, r(1)); // rc_slack = 1 >= y_c, so no LP-dual conflict
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = propagate_constraint(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
            obj: &model.obj,
        },
        &mut trail,
        &rc,
        None, // no theta gate: all LP deductions active
        &mut queue,
        &mut t,
    );
    assert!(matches!(res, PropResult::Ok));
    // x2 SHOULD be forced to 0 (rc_knapsack > 0).
    assert!(
        trail.is_fixed(x[1]),
        "x2 should be forced when theta gate is off"
    );
    assert_eq!(trail.value(x[1]), Some(false));
}

// ── Within-row forcing fixpoint ───────────────────────────────────────────────

#[test]
fn equality_within_row_cascade_reaches_fixpoint() {
    // -2·x0 - x2 = -1 (i.e. 2·x0 + x2 = 1): the max side forces x0 = 0 (taking
    // x0 = 1 overshoots to -2 < -1), and *after folding that in* the min side
    // forces x2 = 1. The second forcing only appears once the row state is
    // updated, so it needs the within-row fixpoint: with the old entry-state
    // scan, x2 was missed until the constraint was re-propagated (which
    // `apply_forcings` never queues — it excludes the forcing row itself).
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c = b
        .add_constraint(&[(x[0], -2), (x[1], -1)], -1, true)
        .unwrap();
    let model = b.build();

    let mut trail = Trail::new(2);
    let rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = vac_lp::propagation::propagate_bounds_only(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
    let mut queue = PropQueue::new(model.matrix.num_constraints());
    let mut t = ticks();

    let res = vac_lp::propagation::propagate_bounds_only(
        c,
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: &[],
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
