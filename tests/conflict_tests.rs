use vac_lp::conflict::{ConflictAnalysisResult, Direction, analyze_conflict};
use vac_lp::model::ModelBuilder;
use vac_lp::propagation::ConflictKind;
use vac_lp::rational::r;
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::ticks::TickCounter;
use vac_lp::trail::Trail;

fn ticks() -> TickCounter {
    TickCounter::unlimited()
}

// ── §2.9 worked example — undershoot, no resolution needed ───────────────────

#[test]
fn worked_example_undershoot_no_resolution() {
    // min x0+x1+x2 s.t. x0+x1+x2 >= 1.
    // Virtual phase: rc[xi][1]=1 >= θ=1 → fix all to 0.
    // Undershoot. σ=1. c_j = 1 for all j. d_C0=-1. R=1.
    // All rc[xi][1]=1 >= θ=1 → no resolution needed.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1), b.add_variable(1)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false);
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_decision(x[0], false);
    trail.push_decision(x[1], false);
    trail.push_decision(x[2], false);

    // obj=[1,1,1] → rc_signed=-1 → rc1=1 >= θ=1 → decisions to fix to 0.
    let rc = ReducedCosts::new(&[1, 1, 1], 1);
    let theta = r(1);

    let mut dir = Direction::new(3, 1);
    let result = analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Ok));
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(1));
    assert_eq!(dir.coeff(x[1]), r(1));
    assert_eq!(dir.coeff(x[2]), r(1));
    assert_eq!(dir.slack_coeff(c0), r(-1));
    assert_eq!(dir.eq_weight(c0), r(0)); // inequality: no eq_weight
}

#[test]
fn rc_fixed_literals_shift_initial_conflict_rhs() {
    // C0: x0 + x1 >= 2. With x0 RC-fixed to 1 and x1 fixed to 0 on the trail,
    // the residual conflict is just x1 >= 1, so conflict analysis must start
    // from rhs = 1 rather than the original rhs = 2.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 2, false);
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], true);
    trail.push_decision(x[1], false);

    let rc = ReducedCosts::new(&[0, 2], 1);
    let theta = r(1);
    let rc_fixed_set = vec![Some(true), None];

    let mut dir = Direction::new(2, 1);
    let result = analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &rc_fixed_set,
        &[],
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Ok));
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(0));
    assert_eq!(dir.coeff(x[1]), r(1));
    assert_eq!(dir.slack_coeff(c0), r(-1));
}

// ── Overshoot conflict on equality ───────────────────────────────────────────

#[test]
fn overshoot_equality_no_resolution() {
    // C: x0 - x1 = -1 (equality, b=-1). Fix x0=1 (rc0=2>=θ), x1=0 (rc1=2>=θ).
    // residual = -1 - 1×1 - (-1)×0 = -2. No free vars. lhs_min=0 > -2 → overshoot. σ=-1.
    // Direction: c_0=-1×1=-1, c_1=-1×(-1)=1. eq_weight[C0]=-1. R=-1×(-1)=1.
    // c_0<0: active x0=0, rc[x0][0]=2>=θ. c_1>0: active x1=1, rc[x1][1]=2>=θ. No resolution.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], -1)], -1, true); // equality, b=-1
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], true); // rc_signed=2 → rc0=2 >= θ → fix x0=1
    trail.push_decision(x[1], false); // rc_signed=-2 → rc1=2 >= θ → fix x1=0

    let mut rc = ReducedCosts::new(&[0, 0], 1);
    rc.set_signed(x[0], r(2)); // rc0=2, rc1=0
    rc.set_signed(x[1], r(-2)); // rc0=0, rc1=2
    let theta = r(1);

    let mut dir = Direction::new(2, 1);
    let result = analyze_conflict(
        c0,
        ConflictKind::Overshoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Ok));
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(-1)); // σ×a_0 = -1×1 = -1
    assert_eq!(dir.coeff(x[1]), r(1)); // σ×a_1 = -1×(-1) = 1
    assert_eq!(dir.slack_coeff(c0), r(0)); // equality: no slack
    assert_eq!(dir.eq_weight(c0), r(-1)); // σ=-1 set on equality
}

// ── Resolution against inequality propagated constraint ──────────────────────

#[test]
fn resolution_against_inequality() {
    // C0 (inequality): x0 - x1 >= 0 → explaining constraint for x1.
    // C1 (inequality): x1 + x2 >= 1 → conflict constraint.
    // Trail: x0=0 (decision, rc[x0][1]=2), x2=0 (decision, rc[x2][1]=2),
    //         x1=0 (propagated by C0).
    // rc[x1][1]=0 < θ=1.
    //
    // Conflict analysis on C1: σ=1. c_1=1, c_2=1, d_C1=-1, R=1.
    // x1: |c_1|=1, rc[x1][1]=0<θ, propagated by C0 (inequality).
    //   λ = -1/a_{C0,x1} = -1/(-1) = 1.
    //   c_0 += 1×1 = 1. c_1=0. d_C0 += 1×(-1) = -1. R += 1×0 = 1.
    // x0: c_0=1, active rc[x0][1]=2 >= θ. ✓ (no more qualifying vars)
    // Result: c_0=1, c_2=1, d_C0=-1, d_C1=-1, R=1.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], -1)], 0, false);
    let c1 = b.add_constraint(&[(x[1], 1), (x[2], 1)], 1, false);
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_decision(x[0], false); // rc_signed=-2 → rc1=2 >= θ → fix x0=0
    trail.push_decision(x[2], false);
    trail.push_propagated(x[1], false, c0);

    let mut rc = ReducedCosts::new(&[0, 0, 0], 2);
    rc.set_signed(x[0], r(-2)); // rc0=0, rc1=2
    rc.set_signed(x[2], r(-2)); // rc0=0, rc1=2
    let theta = r(1);

    let mut dir = Direction::new(3, 2);
    let result = analyze_conflict(
        c1,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Ok));
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(1));
    assert_eq!(dir.coeff(x[1]), r(0)); // eliminated
    assert_eq!(dir.coeff(x[2]), r(1));
    assert_eq!(dir.slack_coeff(c0), r(-1));
    assert_eq!(dir.slack_coeff(c1), r(-1));
    assert_eq!(dir.eq_weight(c0), r(0)); // inequality
    assert_eq!(dir.eq_weight(c1), r(0)); // inequality
}

// ── Resolution against equality + explicit complement row ────────────────────

#[test]
fn resolution_equality_and_complement_substitution() {
    // E0 resolves x1 out of the conflict row. The explicit complement row
    // x0 + x0bar = 1 then resolves the decision literal x0, moving the
    // direction onto x0bar instead of flipping x0 in place.
    let mut b = ModelBuilder::new();
    let x = [
        b.add_variable(0),
        b.add_variable(0),
        b.add_variable(0),
        b.add_variable(0),
    ];
    let e0 = b.add_constraint(&[(x[0], 1), (x[1], -1)], 1, true); // equality
    let c1 = b.add_constraint(&[(x[1], 1), (x[2], 1)], 1, false); // inequality
    let ec = b.add_constraint(&[(x[0], 1), (x[3], 1)], 1, true); // x0 + x0bar = 1
    let model = b.build();

    let mut trail = Trail::new(4);
    trail.push_decision(x[0], true); // rc_signed=2 → rc0=2 >= θ → fix x0=1
    trail.push_decision(x[2], false); // rc_signed=-2 → rc1=2 >= θ → fix x2=0
    trail.push_propagated(x[1], false, e0);

    let mut rc = ReducedCosts::new(&[0, 0, 0, 0], 3);
    rc.set_signed(x[0], r(2)); // rc0=2, rc1=0
    rc.set_signed(x[2], r(-2)); // rc0=0, rc1=2
    let theta = r(1);

    let mut dir = Direction::new(4, 3);
    let complement_rows = vec![Some(ec), None, None, Some(ec)];
    let result = analyze_conflict(
        c1,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &complement_rows,
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Ok));
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(0)); // eliminated by complement equality
    assert_eq!(dir.coeff(x[1]), r(0)); // eliminated
    assert_eq!(dir.coeff(x[2]), r(1));
    assert_eq!(dir.coeff(x[3]), r(-1)); // moved onto x0bar
    assert_eq!(dir.slack_coeff(c1), r(-1));
    assert_eq!(dir.eq_weight(e0), r(1)); // resolution multiplier for equality
    assert_eq!(dir.eq_weight(ec), r(-1)); // resolution multiplier for complement equality
}

// ── No double-use of a reason constraint ─────────────────────────────────────

#[test]
fn no_double_resolution_via_same_reason_constraint() {
    // C0 (reason):   x0 + x1 >= 1  (RHS=1)
    // C1 (conflict): x0 - x1 >= 0  (RHS=0, undershoot when x0=0 and x1=1)
    //
    // Trail: x0=0 Propagated(C0), x1=1 Propagated(C0)  — same reason.
    // rc1(x0)=5 (expensive to set 1), rc(x1)=0.
    // theta=10 > rc1(x0)=5, so without the fix x0 would be "resolved" too.
    //
    // Direction from C1 (σ=1): c_{x0}=1, c_{x1}=-1, rhs=0.
    // Trail reversed → x1 first, then x0.
    //   x1 (c=-1): Propagated(C0). λ=1. c_{x0}→2, rhs→1. Mark C0 used.
    //   x0 (c=2):  Propagated(C0) — already used → skip (leave c_{x0}=2).
    // Without fix: resolve x0 via C0 too: λ=-2, rhs→-1 → Abort.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(5), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false);
    let c1 = b.add_constraint(&[(x[0], 1), (x[1], -1)], 0, false);
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_propagated(x[0], false, c0);
    trail.push_propagated(x[1], true, c0);

    let rc = ReducedCosts::new(&[5, 0], 2);
    let theta = r(10);

    let mut dir = Direction::new(2, 2);
    let result = analyze_conflict(
        c1,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    assert!(
        matches!(result, ConflictAnalysisResult::Ok),
        "expected Ok, got Abort (double-resolution via C0 cancels rhs)"
    );
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(2)); // x0 left as boundary variable
    assert_eq!(dir.coeff(x[1]), r(0)); // x1 resolved away
}

// ── R ≤ 0 defensive check → Abort ────────────────────────────────────────────

#[test]
fn abort_when_rhs_nonpositive() {
    // Craft a case where resolution drives R to 0.
    // C_conflict (inequality): x1 >= 1. Trail: x1=0 (propagated by E0).
    // E0 (equality): x0 + x1 = 0 (rhs=0). x0=1 (decision).
    // rc[x1] = 0 everywhere. θ=1.
    //
    // Direction from C_conflict: c_1=1, d_C=-1, R=1.
    // x1: rc[x1][1]=0<θ. Propagated by E0.
    //   λ = -1/a_{E0,x1} = -1/1 = -1.
    //   c_0 += -1×1=-1. c_1=0. eq_weight[E0] += -1. R += -1×0 = 0. R stays 1.
    // Hmm, R stays 1. Let me use E0 with rhs=1:
    // E0: x0+x1=1. x0=1 (decision). λ=-1. R += -1×1 = -1 → R=0. Abort!
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let e0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, true); // equality, rhs=1
    let c_conflict = b.add_constraint(&[(x[1], 1)], 1, false); // x1 >= 1
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], true); // decision
    trail.push_propagated(x[1], false, e0); // x1=0 propagated by e0

    let mut rc = ReducedCosts::new(&[0, 0], 2);
    rc.set_signed(x[0], r(2)); // rc0=2 >= θ=1 → decision to fix x0=1
    let theta = r(1);

    let mut dir = Direction::new(2, 2);
    let result = analyze_conflict(
        c_conflict,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    // After resolution: R = 1 + (-1×1) = 0 → Abort.
    // Then c_0 = -1 which would need complement substitution giving c_0=1, R=-1 -> also Abort.
    // But we check R<=0 after the loop (or detect R=0 and abort).
    assert!(matches!(result, ConflictAnalysisResult::Abort));
}

// ── Overflow → Abort ─────────────────────────────────────────────────────────

#[test]
fn abort_on_overflow() {
    // L is large enough that L × 3 overflows i64.
    const L: i64 = 4_000_000_000_000_000_000;
    // C_conflict (inequality): L*x1 >= L → undershoot when x1=0.
    // E0 (equality): 3*x0 + x1 = 0.
    // Trail: x0=1 (decision, rc0=2), x1=0 (propagated by E0).
    // rc[x1]=0, θ=1.
    //
    // Direction: c_1=L, d_C=-1, R=L.
    // x1: |c_1|=L, rc[x1][1]=0<θ. Propagated by E0.
    //   λ = -L / a_{E0,x1} = -L/1 = -L.
    //   c_0 += (-L) × 3 = -3L → overflow → Abort.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0)];
    let e0 = b.add_constraint(&[(x[0], 3), (x[1], 1)], 0, true); // equality
    let c_conflict = b.add_constraint(&[(x[1], L)], L, false); // L*x1 >= L
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], true); // rc0=2>=θ → fix x0=1
    trail.push_propagated(x[1], false, e0); // x1=0 propagated by E0

    let mut rc = ReducedCosts::new(&[0, 0], 2);
    rc.set_signed(x[0], r(2));
    let theta = r(1);

    let mut dir = Direction::new(2, 2);
    let result = analyze_conflict(
        c_conflict,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    assert!(matches!(result, ConflictAnalysisResult::Abort));
}

// ── Tick counter is charged ───────────────────────────────────────────────────

#[test]
fn ticks_charged_for_resolution() {
    // The resolution_against_inequality test setup, just checking ticks.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(0), b.add_variable(0), b.add_variable(0)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], -1)], 0, false);
    let c1 = b.add_constraint(&[(x[1], 1), (x[2], 1)], 1, false);
    let model = b.build();

    let mut trail = Trail::new(3);
    trail.push_decision(x[0], false);
    trail.push_decision(x[2], false);
    trail.push_propagated(x[1], false, c0);

    let mut rc = ReducedCosts::new(&[0, 0, 0], 2);
    rc.set_signed(x[0], r(-2));
    rc.set_signed(x[2], r(-2));
    let theta = r(1);

    let mut t = TickCounter::new(u64::MAX);
    let mut dir = Direction::new(3, 2);
    analyze_conflict(
        c1,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut t,
        &[],
        &[],
        &[],
        &[],
    );
    assert!(t.elapsed() > 0);
}

// ── Direction reset reuses the buffer cleanly ─────────────────────────────────

#[test]
fn direction_reset_clears_state() {
    // Run two analyses on the same Direction buffer. After reset, second
    // analysis should see clean state from first run.
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false);
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], false);
    trail.push_decision(x[1], false);

    let rc = ReducedCosts::new(&[1, 1], 1);
    let theta = r(1);

    let mut dir = Direction::new(2, 1);

    // First analysis
    analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );
    assert_eq!(dir.coeff(x[0]), r(1));

    // Second analysis — should see fresh state (reset happens internally).
    analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );
    assert_eq!(dir.rhs, r(1));
    assert_eq!(dir.coeff(x[0]), r(1));
    assert_eq!(dir.coeff(x[1]), r(1));
}

// ── dirty_vars / dirty_slacks / dirty_eq_weights are populated ────────────────

#[test]
fn dirty_lists_populated() {
    // After analysis, dirty_vars should contain variables in the direction,
    // dirty_slacks should contain C0 (inequality slack).
    let mut b = ModelBuilder::new();
    let x = [b.add_variable(1), b.add_variable(1)];
    let c0 = b.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false);
    let model = b.build();

    let mut trail = Trail::new(2);
    trail.push_decision(x[0], false);
    trail.push_decision(x[1], false);

    let rc = ReducedCosts::new(&[1, 1], 1);
    let theta = r(1);

    let mut dir = Direction::new(2, 1);
    analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        theta,
        &mut dir,
        &mut ticks(),
        &[],
        &[],
        &[],
        &[],
    );

    // dirty_vars contains x0 and x1 (coeff != 0 after analysis)
    let dv: Vec<_> = dir.dirty_vars().to_vec();
    assert!(dv.contains(&x[0]));
    assert!(dv.contains(&x[1]));

    // dirty_slacks contains c0 (inequality)
    let ds: Vec<_> = dir.dirty_slacks().to_vec();
    assert!(ds.contains(&c0));

    // dirty_eq_weights is empty (no equality constraints)
    assert!(dir.dirty_eq_weights().is_empty());
}
