use vac_lp::model::{ModelBuilder, VarId};
use vac_lp::rational::r;
use vac_lp::reduced_costs::ReducedCosts;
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
    let _c0 = b.add_constraint(&[(_x[0], 1), (_x[1], 1), (_x[2], 1)], 1, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[1, 1, 1], 1);
    let mut ticks = TickCounter::unlimited();
    let reason = vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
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
    let _c0 = b.add_constraint(&[(x, -1)], -3, true); // -x=-3 equality
    let model = b.build();

    let mut rc = ReducedCosts::new(&[0], 1);
    rc.set_signed(x, r(-2)); // rc0=0, rc1=2
    let mut ticks = TickCounter::unlimited();
    let reason = vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
    );

    assert!(
        matches!(reason, StopReason::Infeasible),
        "expected Infeasible, got {:?}",
        reason
    );
}

// ── Budget exhaustion stops early ────────────────────────────────────────────

#[test]
fn budget_exhaustion_stops_early() {
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1), b.add_variable(1)];
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[1, 1, 1], 1);
    let mut ticks = TickCounter::new(0); // Tiny budget
    let reason = vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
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
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false);
    let model = b.build();

    let run = || {
        let mut rc = ReducedCosts::new(&[1, 2], 1);
        let mut ticks = TickCounter::unlimited();
        vac(
            &model.matrix,
            &model.var_index,
            &mut rc,
            &mut ticks,
            &mut |_| {},
            None,
            &mut Vec::<(VarId, bool)>::new(),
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
    let _c0 = b.add_constraint(&[(x[0], 1)], 1, false);
    let _c1 = b.add_constraint(&[(x[1], 1)], 1, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[1, 1], 2);
    let mut ticks = TickCounter::unlimited();
    vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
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
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 2, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[1, 1], 1);
    let mut ticks = TickCounter::unlimited();
    vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut ticks,
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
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
    b.add_constraint(&[(x0, 1), (x1, 2)], 2, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[1, 3], 1);
    let mut theta_events = 0u32;
    vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut TickCounter::unlimited(),
        &mut |event| {
            if matches!(event, VacEvent::Theta { .. }) {
                theta_events += 1;
            }
        },
        None,
        &mut Vec::<(VarId, bool)>::new(),
    );

    // With early termination: exactly 1 Theta event.
    // Without it: ~20 events (halving 1/2 → 1/4 → … → < 1e-6).
    assert_eq!(
        theta_events, 1,
        "expected 1 theta-level pass, got {theta_events}"
    );
}

// ── Step events emitted after each inner-loop EPT ────────────────────────────

#[test]
fn step_events_emitted_after_each_ept() {
    // x0 >= 1, obj=[0].  We manually set rc1(x0)=2 via set_signed and
    // rc_slack[C0]=2 so F0IC sees k = y_c - rc_slack = 2 - 2 = 0 and skips.
    // After F0IC: theta = max(rc0, rc1) over vars = 2.
    // VAC virtual phase (theta=2): rc1(x0)=2 >= theta → fix x0=0.
    // Propagation: C0 has LHS_max=0 < residual=1 → undershoot conflict.
    // Conflict analysis → EPT k applied → Step event emitted.
    // Total: at least 1 Step event.
    use vac_lp::model::ConstraintId;
    let mut b = ModelBuilder::new();
    let x0 = b.add_variable(0);
    let _c0 = b.add_constraint(&[(x0, 1)], 1, false);
    let model = b.build();

    let mut rc = ReducedCosts::new(&[0], 1);
    rc.set_signed(x0, r(-2)); // rc1(x0) = 2
    rc.set_rc_slack(ConstraintId(0), r(2)); // F0IC: k = y_c - 2 = 0 → skip

    let mut step_events = 0u32;
    vac(
        &model.matrix,
        &model.var_index,
        &mut rc,
        &mut TickCounter::unlimited(),
        &mut |event| {
            if matches!(event, VacEvent::Step { .. }) {
                step_events += 1;
            }
        },
        None,
        &mut Vec::<(VarId, bool)>::new(),
    );

    assert!(step_events >= 1, "expected Step events, got {step_events}");
}
