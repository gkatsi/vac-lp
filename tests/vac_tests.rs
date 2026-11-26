use vac_lp::model::{ModelBuilder, Problem, VarId};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::{a as r, ar as rat};
use vac_lp::ticks::TickCounter;
use vac_lp::vac::{StopReason, VacEvent, vac};

// ── Worked example §2.9: min x0+x1+x2 s.t. x0+x1+x2>=1 ─────────────────────
//
// F∅IC: δ_∅=1, rc1(xi)=0. VAC loop: θ=1. Virtual phase: all rc1=0<θ → free.
// Propagation: knapsack over free vars. rc1=0, rc_slack=1. y_c=1=rc_slack.
// k=0. Consistent → no improvement → halve θ. θ=1/2<ε=1: stop.
// Result: StopReason::Optimal (actually VACConsistent), δ_∅=1.

#[test]
fn worked_example_delta_zero_is_one() {
    let mut b = ModelBuilder::new();
    let _x = [b.add_variable(1), b.add_variable(1), b.add_variable(1)];
    let _c0 = b
        .add_constraint(&[(_x[0], 1), (_x[1], 1), (_x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::unlimited();
    let reason = vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(
        matches!(
            reason,
            StopReason::VACConsistent | StopReason::BudgetExhausted
        ),
        "expected VACConsistent or BudgetExhausted, got {:?}",
        reason
    );
    assert_eq!(rc.delta_zero(), r(1), "δ_∅ should be 1");
}

// ── Infeasible LP: -x=-3 with x fixed to 0 → Infeasible immediately ─────────

#[test]
fn infeasible_returns_infeasible() {
    // -x = -3 (equality). x=free, obj=0. θ=0 (no rc). Virtual: nothing fixed.
    // Propagation: residual=-3. LHS_max=0<-3: undershoot? No, -3<0...
    // Actually: LHS_max = max(-1,0)*1_free = 0. residual=-3. LHS_max=0>-3. LHS_min=-1<-3? No.
    // Hmm let me think again: constraint is -x=-3 → -1*x = -3 → b=-3.
    // LHS_max = max(-1,0)*1 = 0. LHS_min = min(-1,0)*1 = -1.
    // residual=-3. LHS_max=0>=-3. LHS_min=-1>-3: no conflict in phase 2.
    // But LHS_min=-1 > residual=-3? No, -1 > -3 is false. So no overshoot.
    // This becomes infeasible only when x=0 is forced.
    //
    // Actually simpler: just use EPT infeasible case: direction gives Infeasible.
    // From ept_tests: C: -x=-3, rc_signed=-2 → rc0=0,rc1=2. c_x=1, R=3.
    // Step size → Infeasible. So vac returns StopReason::Infeasible.
    let mut b = ModelBuilder::new();
    let x = b.add_variable(0);
    let _c0 = b.add_constraint(&[(x, -1)], -3, true).unwrap(); // -x=-3 equality
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x, r(-2)); // rc0=0, rc1=2
    let mut ticks = TickCounter::unlimited();
    let reason = vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(
        matches!(reason, StopReason::Infeasible(_)),
        "expected Infeasible, got {:?}",
        reason
    );
}

// ── Budget exhaustion stops early ────────────────────────────────────────────

#[test]
fn budget_exhaustion_stops_early() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1), b.add_variable(1)];
    let _c0 = b
        .add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::new(0); // Tiny budget
    let reason = vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(
        matches!(reason, StopReason::BudgetExhausted),
        "expected BudgetExhausted, got {:?}",
        reason
    );
}

// ── Determinism: same input always gives same output ─────────────────────────

#[test]
fn deterministic_output() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(2)];
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let run = || {
        let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
        let mut ticks = TickCounter::unlimited();
        vac(
            &Problem {
                matrix: &model.matrix,
                var_index: &model.var_index,
                var_names: vac_lp::model::VarNames::empty(),
                obj: &model.obj,
            },
            &mut rc,
            &mut ticks,
            &mut |_| {},
            None,
            &mut Vec::<(VarId, bool)>::new(),
            false,
        );
        rc.delta_zero()
    };

    assert_eq!(run(), run());
}

// ── Two independent constraints ───────────────────────────────────────────────

#[test]
fn two_independent_constraints() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let _c0 = b.add_constraint(&[(x[0], 1)], 1, false).unwrap();
    let _c1 = b.add_constraint(&[(x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::unlimited();
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(rc.delta_zero(), r(2));
}

// ── Theta halving: instance needs multiple theta levels ──────────────────────

#[test]
fn theta_halving_increases_bound() {
    // min x0+x1  s.t. x0+x1>=2 (forces both to 1).
    // F∅IC: k=1, δ_∅=2. VAC: θ=1. Virtual: rc1(xi)=0 < θ=1 → free.
    // Propagate: residual=2. Fill both: y_c=0. k=0-1=-1<0. Consistent.
    // No improvement → θ/=2. θ=1/2. No rc >= θ (all 0). Consistent again.
    // No improvement → θ/=2 → ... until ε. Result: δ_∅=2.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 2, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::unlimited();
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(rc.delta_zero(), r(2));
}

// ── Early termination: no costs strictly in (0, theta) ───────────────────────

#[test]
fn stops_early_when_no_costs_below_theta() {
    // x0 + 2*x1 >= 2, obj=[1, 3].
    //
    // After F0IC: rc0(x0)=1/2, all other rcs=0, delta_zero=3.
    // theta = 1/2.  At theta=1/2: x0 is fixed (rc0=1/2 >= theta). Propagation
    // forces x1=1. No conflict. improved=false.
    //
    // All positive rcs are {1/2} = {theta}; none are strictly less than theta.
    // Therefore halving theta can never expose a new variable to fix, so VAC
    // must stop immediately after the single theta-level pass.
    //
    // Without the optimisation the loop halves theta ~20 times (from 1/2 down
    // to epsilon = 1e-6) emitting a Theta event each time.
    let mut b = ModelBuilder::new();
    let x0 = b.add_variable(1);
    let x1 = b.add_variable(3);
    b.add_constraint(&[(x0, 1), (x1, 2)], 2, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut theta_events = 0u32;
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut TickCounter::unlimited(),
        &mut |event| {
            if matches!(event, VacEvent::Theta { .. }) {
                theta_events += 1;
            }
        },
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    // With the optimization and explicit Boolean bounds, this now either stops
    // before the theta loop or after a single theta-level pass.
    // Without early termination it would still emit ~20 events
    // (halving 1/2 → 1/4 → … → < 1e-6).
    assert!(
        theta_events <= 1,
        "expected at most 1 theta-level pass, got {theta_events}"
    );
}

// ── Consecutive k=0 discards via variable-breakpoint path ────────────────────
//
// Reproduces the infinite-loop bug: resolution through an equality introduces
// unfixed variables (v1..v5) with c_j > 0 and rc1=0 into the direction.  Their
// zero-breakpoints drain the slope to ≤ 0 at k=0 (variable path, not slack).
// Nothing changes between iterations → same conflict → same direction → loop.
//
// Model (9 variables, 3 constraints):
//   C0: a + b >= 2                              (conflict constraint)
//   C1: 3a - v1 - v2 - v3 - v4 - v5 - p = 1   (equality; forces a=1 when p=0)
//   C2: q - b >= 0                              (forces b=0 when q=0)
//   obj:  a=0, b=0, v1..v5=0, p=2, q=2
//   theta=2: p,q virtually fixed to 0.
//
// Direction after conflict analysis: c_q=1, c_p=1/3, c_v1..v5=1/3, R=5/3.
// Slope at k=0: R - 5*(1/3) = 0 ≤ 0. Discard. No slack hard cap.
#[test]
fn consecutive_variable_breakpoint_discards() {
    let mut b = ModelBuilder::new();
    // Variables: a, b, v1..v5, p, q. Objectives all 0 except p=2, q=2.
    let a = b.add_variable(0);
    let bv = b.add_variable(0);
    let v1 = b.add_variable(0);
    let v2 = b.add_variable(0);
    let v3 = b.add_variable(0);
    let v4 = b.add_variable(0);
    let v5 = b.add_variable(0);
    let p = b.add_variable(2);
    let q = b.add_variable(2);

    // C0: a + b >= 2
    b.add_constraint(&[(a, 1), (bv, 1)], 2, false).unwrap();
    // C1: 3a - v1 - v2 - v3 - v4 - v5 - p = 1 (equality)
    b.add_constraint(
        &[
            (a, 3),
            (v1, -1),
            (v2, -1),
            (v3, -1),
            (v4, -1),
            (v5, -1),
            (p, -1),
        ],
        1,
        true,
    )
    .unwrap();
    // C2: q - b >= 0
    b.add_constraint(&[(q, 1), (bv, -1)], 0, false).unwrap();

    let model = b.build();
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::unlimited();
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );
}

// ── Step events emitted after each inner-loop EPT ────────────────────────────

#[test]
fn step_events_emitted_after_each_ept() {
    // C0: x0 + x1 >= 1, C1: x0 - x1 = 0, obj=[0,0].
    //
    // No root bound propagation fires on the empty trail.
    // We manually set rc1(x0)=2 and rc_slack[C1]=2 so F0IC skips.
    // VAC virtual phase (theta=2): x0 is fixed to 0.
    // Bound propagation on C1 forces x1=0, which conflicts with C0.
    // Conflict analysis then produces a genuine EPT step, which must emit a
    // Step event even with the new pre-virtual bound-propagation phase.
    // Total: at least 1 Step event.
    let mut b = ModelBuilder::new();
    let x0 = b.add_variable(0);
    let x1 = b.add_variable(0);
    let _c0 = b.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    let c1 = b.add_constraint(&[(x0, 1), (x1, -1)], 0, true).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    rc.set_signed(x0, r(-2)); // rc1(x0) = 2
    rc.set_rc_slack(c1, r(2)); // F0IC on C1: k = y_c - 2 = 0 → skip

    let mut step_events = 0u32;
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut TickCounter::unlimited(),
        &mut |event| {
            if matches!(event, VacEvent::Step { .. }) {
                step_events += 1;
            }
        },
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(step_events >= 1, "expected Step events, got {step_events}");
}

#[test]
fn root_unit_weakening_restores_nonzero_step() {
    let mut b = ModelBuilder::new();
    let a = b.add_variable(1);
    let b0 = b.add_variable(0);
    let c = b.add_variable(0);
    let d = b.add_variable(0);
    let e = b.add_variable(0);
    let f = b.add_variable(0);
    let g = b.add_variable(0);
    let h = b.add_variable(0);
    let i = b.add_variable(0);
    let j = b.add_variable(0);
    let k = b.add_variable(0);
    let y = b.add_variable(0);

    b.add_constraint(&[(g, 1), (f, 1)], 1, false).unwrap();
    b.add_constraint(&[(j, 1), (k, -1)], 0, false).unwrap();
    b.add_constraint(&[(j, -1), (f, 1)], 0, false).unwrap();
    b.add_constraint(&[(e, -1), (d, 1)], 0, false).unwrap();
    b.add_constraint(&[(h, 1), (g, -1)], 0, false).unwrap();
    b.add_constraint(&[(e, 1), (f, -1)], 0, false).unwrap();
    b.add_constraint(&[(b0, -1), (c, -1)], 0, false).unwrap();
    b.add_constraint(&[(h, -1), (i, 1)], 0, false).unwrap();
    b.add_constraint(&[(y, -1), (k, 1)], 0, false).unwrap();
    b.add_constraint(&[(b0, 1), (a, 1), (d, -1)], 0, false)
        .unwrap();
    b.add_constraint(&[(c, 1), (y, 1), (i, -1)], 0, false)
        .unwrap();

    let model = b.build();
    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut ticks = TickCounter::unlimited();
    let reason = vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(reason, StopReason::VACConsistent);
    assert_eq!(rc.delta_zero(), rat(1, 2));
}
