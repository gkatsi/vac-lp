#[cfg(not(feature = "dyadic"))]
use vac_lp::model::ConstraintId;
use vac_lp::model::{ModelBuilder, VarId};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::{a as r, ar as rat};
use vac_lp::ticks::TickCounter;
use vac_lp::vac::foic;

fn unlimited() -> TickCounter {
    TickCounter::unlimited()
}

// ── Worked example §2.9: single constraint x0+x1+x2>=1, obj=1 each ──────────

#[test]
fn worked_example_delta_zero_is_one() {
    // min x0+x1+x2  s.t. x0+x1+x2>=1
    // F∅IC: knapsack over all 3 vars. rc1(xi)=1, rc_slack(C0)=0.
    // All ratios equal, rc_slack=None-equivalent=Some(0).
    // y_c = 1 (ratio of the split var). k = y_c - rc_slack = 1-0 = 1.
    // Apply EPT: rc[xi][1] -= k*1 = 0. rc_slack[C0] += 1. delta_zero += 1*1.
    let mut b = ModelBuilder::new();
    let _x = [b.add_variable(1), b.add_variable(1), b.add_variable(1)];
    let _c0 = b
        .add_constraint(&[(_x[0], 1), (_x[1], 1), (_x[2], 1)], 1, false)
        .unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(rc.delta_zero(), r(1));
    assert_eq!(rc.rc_slack(_c0), r(1));
    // All rc1 should be driven to 0
    assert_eq!(rc.rc1(_x[0]), r(0));
    assert_eq!(rc.rc1(_x[1]), r(0));
    assert_eq!(rc.rc1(_x[2]), r(0));
}

// ── Two independent constraints: each improves independently ─────────────────

#[test]
fn two_independent_constraints_delta_zero_is_two() {
    // min x0+x1  s.t. x0>=1, x1>=1 (independent)
    // F∅IC pass 1: C0: y_c=1, k=1; C1: y_c=1, k=1. delta_zero=2.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let _c0 = b.add_constraint(&[(x[0], 1)], 1, false).unwrap();
    let _c1 = b.add_constraint(&[(x[1], 1)], 1, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(rc.delta_zero(), r(2));
    assert_eq!(rc.rc_slack(_c0), r(1));
    assert_eq!(rc.rc_slack(_c1), r(1));
}

// ── Multi-pass convergence: two constraints sharing a variable ────────────────

#[test]
fn multi_pass_converges() {
    // C0: x0+x1>=2, obj=[1,1]. After pass 1: C0 improves but doesn't drain rc fully.
    // Actually: rc1(x0)=1, rc1(x1)=1. knapsack residual=2. Sort: ratio=1 each.
    // Fill x0: remaining=2-1=1. Fill x1: remaining=1-1=0. y_c=1. k=1-0=1.
    // After k=1: rc[x0][1]=0, rc[x1][1]=0. delta_zero=2. rc_slack[C0]=1.
    // Pass 2: knapsack again, y_c=0 (all rc1=0, slack cost=1). k=0-1=-1<0. No improvement.
    // So this converges in 1 pass. Need a case where 2 passes help.
    //
    // C0: x0>=1 (a=1,b=1), C1: x0+x1>=1 (a=1,1,b=1). obj=[2,1].
    // Pass 1:
    //   C0: rc1(x0)=2, rc_slack(C0)=0. Knapsack: sort by ratio=rc1/a=2/1=2.
    //       Residual=1. Fill x0: remaining=1-1=0 at x0. y_c=2. k=2-0=2.
    //       Apply: rc[x0][1]-=2*1=0. rc_slack[C0]+=2. delta_zero+=2*1=2.
    //   C1: rc1(x0)=0 (already drained), rc1(x1)=1. rc_slack(C1)=0.
    //       Knapsack: vars sorted: x0 ratio=0, x1 ratio=1. Residual=1.
    //       Fill x0 (a=1): remaining=1-1=0. y_c=0. k=0-0=0. No improvement.
    //       Actually x0 has rc1=0 so ratio=0, x1 has rc1=1 so ratio=1.
    //       Greedy: take x0 first (lowest cost). x0 fills 1. remaining=0. y_c=0. k=0.
    //       Hmm that's just 1 pass where C1 doesn't improve.
    //
    // Let me think of a case where C1 improves on pass 2 after C0 improves first.
    // C0: x0>=1. C1: -x0+x1>=0 (equivalent: x1>=x0).
    // obj=[1,2]. rc1(x0)=1, rc1(x1)=2.
    // Pass 1:
    //   C0: vars=[x0,a=1], b=1. rc_slack=0.
    //       Knapsack: rc1(x0)=1/1=1. Residual=1. Fill x0: remaining=0. y_c=1. k=1.
    //       Apply: rc[x0][1]-=1. rc_slack[C0]=1. delta_zero+=1.
    //   C1: vars=[x0,a=-1],[x1,a=1], b=0. rc_slack=0.
    //       Knapsack: rc1/a matters. For a=-1: contribution is negative.
    //       This gets complex. Let's use the simpler 2-var case.
    //
    // Simpler: C0: 2*x0+x1>=3, C1: x0+2*x1>=3. obj=[2,2].
    // This is symmetric. Pass 1 improves both. Pass 2: all rc1=0, no improvement.
    //
    // REAL multi-pass test:
    // C0: x0>=1, C1: x0+x1>=2. obj=[1,1].
    // Pass 1:
    //   C0: rc1(x0)=1. Knapsack: y_c=1, k=1. Apply: rc[x0][1]=0, rc_slack[C0]=1, delta_zero=1.
    //   C1: rc1(x0)=0, rc1(x1)=1. Knapsack residual=2.
    //       Sort: x0 ratio=0, x1 ratio=1. Fill x0 (a=1,rc1=0 cost): remaining=2-1=1.
    //       Fill x1 (a=1,rc1=1): remaining=1-1=0. y_c=1. k=1-0=1.
    //       Apply: rc[x0][1]-=1*1=0 (already 0, no change). rc[x1][1]-=1*1=0.
    //       rc_slack[C1]+=1. delta_zero+=1*2=3. Hmm wait delta_zero += k*b = 1*2=2.
    //       So after pass 1: delta_zero=1+2=3.
    //   Pass 2: C0: y_c=0, k=0. C1: y_c=0, k=0. No improvement.
    //   Only 1 pass needed. Still can't get 2-pass case easily.
    //
    // The summary mentioned: "two constraints sharing variables where F∅IC on constraint 1
    // changes rc values that allow constraint 2 to improve on the next pass".
    // Let me look at this more carefully.
    //
    // The loop structure is: repeat{ for each C: if improved → k } until no pass improves.
    // For 2 passes: C0 improves in pass 1, and its effect on rc causes C1 to NOT improve
    // in pass 1 (even though it would later), but to improve in pass 2.
    //
    // That means in pass 1, when we process C1, C0's EPT hasn't happened yet for C1.
    // But wait—in the inner loop, C0's EPT IS applied before C1 is processed!
    // So within a single pass, constraints processed later benefit from earlier ones.
    //
    // For a SECOND PASS to be needed: pass 1 must change rc such that in pass 2,
    // some constraint that returned k=0 in pass 1 now returns k>0.
    //
    // Example: C0: x0+x1>=2 and C1: x0+x1>=2 (duplicate constraints).
    // obj=[1,1]. Both slacks start at 0.
    // Pass 1: C0: y_c=1 (fill x0 then x1, y_c=1). k=1. Apply: rc[x0][1]=0, rc[x1][1]=0.
    //          rc_slack[C0]=1. delta_zero+=2.
    //          C1: rc1(x0)=rc1(x1)=0. Knapsack: all ratios=0. residual=2.
    //          Fill x0: remaining=1. Fill x1: remaining=0. y_c=0. k=0-1=-1<0. No improvement.
    //          improved=true (from C0).
    // Pass 2: C0: y_c=0 (all rc1=0). k=0-1=-1<0. No. C1: same. No.
    //         improved=false. Done. Total passes=2.
    //
    // This is the test! Two identical constraints.

    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    // Two identical constraints
    let _c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 2, false).unwrap();
    let _c1 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 2, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    // delta_zero = 2 (from C0's k=1 * b=2 = 2; C1 adds nothing)
    assert_eq!(rc.delta_zero(), r(2));
    // rc_slack[C0]=1, rc_slack[C1]=0
    assert_eq!(rc.rc_slack(_c0), r(1));
    assert_eq!(rc.rc_slack(_c1), r(0));
}

// ── Budget exhaustion stops early ─────────────────────────────────────────────

#[test]
fn budget_exhaustion_stops_early() {
    // Use a budget of 0 ticks. foic should return immediately.
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let _c0 = b.add_constraint(&[(x, 1)], 1, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    let mut t = TickCounter::new(0); // 0-tick budget
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut t,
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    // With 0 budget, nothing should have been applied
    assert_eq!(rc.delta_zero(), r(0));
}

// ── Equality constraint F∅IC ──────────────────────────────────────────────────

#[test]
fn equality_constraint_foic() {
    // C: x0+x1=1 (equality). obj=[2,1].
    // Knapsack with rc_slack=None, residual=1.
    // rc1(x0)=2, rc1(x1)=1. Sort by ratio: x1 (ratio=1) < x0 (ratio=2).
    // Fill x1: remaining=1-1=0. y_c=1. k=1-0=1.
    // Apply: rc[x1][1]-=1. rc_slack[C] unchanged (equality: eq_weight, not slack).
    // Hmm, for F∅IC: no slack variable for equality. How is rc_slack updated?
    // Looking at PLAN: rc_slack[C] = current dual multiplier.
    // For equality constraints, we still track rc_slack (as eq_weight).
    // Step: k = y_c - rc_slack[C]. Apply: rc[x_j][1] -= k*a_j; rc_slack[C] += k; delta_zero += k*b.
    // After: rc[x1][1]=0. rc_slack[C]=1. delta_zero=1*1=1.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(2), b.add_variable(1)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true).unwrap(); // equality
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    // EPT applies k=1 to all vars: rc[x1][1] -= 1*1=0, rc[x0][1] -= 1*1 → 2-1=1.
    // δ_∅ += k*b = 1*1=1. rc_slack[C] += 1.
    assert_eq!(rc.delta_zero(), r(1));
    assert_eq!(rc.rc_slack(c0), r(1));
    assert_eq!(rc.rc1(x[1]), r(0));
    // x0 gets EPT too: rc1(x0) was 2, k*a_j = 1 → rc1(x0) = 1
    assert_eq!(rc.rc1(x[0]), r(1));
}

// ── Fractional step size ──────────────────────────────────────────────────────

#[test]
fn fractional_step_size() {
    // C: 2*x0 + 2*x1 >= 1. obj=[1,1].
    // rc1(x0)=1, rc1(x1)=1. ratios=1/2, 1/2.
    // Residual=1. Fill x0 (a=2): remaining=1-2=-1. Split at x0. y_c = rc1(x0)/a = 1/2.
    // k = 1/2 - 0 = 1/2.
    // Apply: rc[x0][1] -= 1/2*2=1 → 0. rc[x1][1] -= 1/2*2=1 → 0. Wait, both?
    // EPT applies k*a_j to ALL variables in constraint, not just split ones.
    // rc_slack[C] += 1/2. delta_zero += 1/2 * 1 = 1/2.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c0 = b.add_constraint(&[(x[0], 2), (x[1], 2)], 1, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert_eq!(rc.delta_zero(), rat(1, 2));
    assert_eq!(rc.rc_slack(c0), rat(1, 2));
}

// ── Equality rhs=0 with zero-rc variable: delta_zero must not go negative ─────

#[test]
fn equality_rhs_zero_zero_rc_variable_nonnegative_bound() {
    // C: x0 + x1 - x2 = 0 (equality, rhs=0). obj=[3, 0, 3].
    //
    // LP: min 3x0 + 0*x1 + 3x2 s.t. x0+x1-x2=0, x0,x1,x2 in {0,1}.
    // Only feasible with equality: x0=x1=x2=0 (cost=0) or x2=1 & x0+x1=1.
    // LP lower bound = 0 (all zero satisfies).
    //
    // Knapsack for this equality constraint with rhs=0:
    //   remaining=0. Phase B: first positive-a var is x1 (ratio=0, cheapest).
    //   y_c must be bounded by ratio(x1)=0, not by the last-sorted var (ratio=3).
    //   Without fix: y_c=3, k=3. Applying k=3 to x1 (rc1=0): rc1_after=-3,
    //   shift=-3. delta_zero goes negative (-3). WRONG.
    //   With fix: y_c=0, k=0. Skip. delta_zero stays at 0. CORRECT.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(3), b.add_variable(0), b.add_variable(3)];
    b.add_constraint(&[(x[0], 1), (x[1], 1), (x[2], -1)], 0, true)
        .unwrap(); // equality
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(
        rc.delta_zero() >= rat(0, 1),
        "lower bound went negative: {}",
        rc.delta_zero()
    );
}

// ── Large-cost: overflow handled with i128 intermediates ─────────────────────

// Rational-specific: on the dyadic backend this row's step coarsens to zero
// before `apply_constraint_ept` is reached, so the overflow path below is never
// entered there.
#[cfg(not(feature = "dyadic"))]
#[test]
fn large_cost_overflow_rejects_the_step_and_blocks_the_row() {
    // C: 6*x0 + x1 >= 7,  obj = [1537228672809129301, 1].
    //
    // Knapsack y_c = 1537228672809129301/6, so `apply_constraint_ept` computes
    // k * rhs = (L/6)*7, whose numerator L*7 = 10_760_600_709_663_905_107
    // exceeds i64::MAX.
    //
    // An intermediate that does not fit rejects the step. Nothing has been
    // mutated at that point, so the row is left exactly as it was — the same
    // outcome as choosing step 0 — and blocked, so the next pass does not
    // rebuild the same knapsack to fail the same way. The bound simply does not
    // improve here, which is sound: it is a lower bound.
    let mut b = ModelBuilder::new();
    let x0 = b.add_variable(1537228672809129301_i64);
    let x1 = b.add_variable(1);
    let _c0 = b.add_constraint(&[(x0, 6), (x1, 1)], 7, false).unwrap();
    let model = b.build();

    let mut rc = ReducedCosts::new(&model.obj, model.matrix.num_constraints());
    foic(
        &model.matrix,
        &model.obj,
        &mut rc,
        &mut unlimited(),
        &mut |_| {},
        None,
        0,
        &mut Vec::<Option<bool>>::new(),
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );

    assert!(
        rc.blocked_constraint(ConstraintId(0)),
        "the row whose step did not fit is blocked"
    );
    assert_eq!(
        rc.delta_zero(),
        rat(0, 1),
        "a rejected step leaves the bound where it was"
    );
}

// Dyadic-specific: the watchpoint widens two dual values to `Ratio<i64>` and
// subtracts them, and only dyadic values reach denominators whose product does
// not fit. On the rational backend the values are already `Ratio<i64>` the
// solver's own checked arithmetic keeps in range.
#[cfg(feature = "dyadic")]
#[test]
fn the_foic_watchpoint_survives_a_step_it_cannot_represent() {
    // The watchpoint is skipped entirely unless debug output is installed, so
    // the fixture that found this (`foic-watchpoint-rc-step-overflow.ndjson`)
    // replays without ever reaching it. Turn it on and replay: a reduced-cost
    // step too large for `Ratio<i64>` is what it is looking for, and must be
    // reported rather than panicked on.
    vac_lp::debug::set_debug_output_enabled(true);
    let replayed = std::panic::catch_unwind(|| {
        vac_lp::api_trace::replay_file(
            "instances/incremental-fixtures/foic-watchpoint-rc-step-overflow.ndjson",
        )
    });
    vac_lp::debug::set_debug_output_enabled(false);
    let summary = replayed
        .expect("the watchpoint must not panic")
        .expect("the fixture replays");
    assert!(summary.solves > 0);
}
