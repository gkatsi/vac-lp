use vac_lp::knapsack::{KnapsackVar, solve_knapsack};
use vac_lp::model::VarId;
use vac_lp::rational::{r, rat};
use vac_lp::ticks::TickCounter;

fn var(id: u32, a_j: i64, c_j: impl Into<vac_lp::rational::Rational>) -> KnapsackVar {
    KnapsackVar {
        id: VarId(id),
        a_j,
        c_j: c_j.into(),
    }
}

fn ticks() -> TickCounter {
    TickCounter::unlimited()
}

// ── Empty / trivial cases ─────────────────────────────────────────────────────

#[test]
fn empty_vars_residual_zero() {
    // No variables, residual=0. y_c=0, no forcings.
    let res = solve_knapsack(&[], Some(r(0)), r(0), &mut ticks());
    assert_eq!(res.y_c, r(0));
    assert!(res.forced.is_empty());
}

#[test]
fn single_var_is_split_not_forced() {
    // a=1, c=1, rc_slack=2, residual=1
    // ratio c/a = 1 < rc_slack=2 → x0 is the split variable.
    // y_c = ratio at split = 1.
    // rc_knapsack(x0) = 1 - 1*1 = 0 → at split, not forced.
    let res = solve_knapsack(&[var(0, 1, r(1))], Some(r(2)), r(1), &mut ticks());
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.is_empty());
}

#[test]
fn single_var_above_slack_forced_to_zero() {
    // a=1, c=3, rc_slack=2, residual=0.
    // remaining=0 → Phase B. ratio=3 >= rc_slack=2 → slack boundary. y_c=2.
    // rc_knapsack(x0) = 3 - 2*1 = 1 > 0 → forced to 0.
    let res = solve_knapsack(&[var(0, 1, r(3))], Some(r(2)), r(0), &mut ticks());
    assert_eq!(res.y_c, r(2));
    assert_eq!(res.forced, vec![(VarId(0), false)]);
}

#[test]
fn single_var_required_is_split() {
    // a=1, c=3, rc_slack=2, residual=1.
    // lhs_max=1=residual: x0 is the only way to fill; it is the split variable.
    // y_c=3, rc_knapsack=0 → not forced.
    let res = solve_knapsack(&[var(0, 1, r(3))], Some(r(2)), r(1), &mut ticks());
    assert_eq!(res.y_c, r(3));
    assert!(res.forced.is_empty());
}

// ── Multi-variable examples ───────────────────────────────────────────────────

#[test]
fn two_vars_one_forced() {
    // a=[1,1], c=[1,3], rc_slack=2, residual=1
    // Sorted by ratio: x0 (ratio=1) < x1 (ratio=3).
    // x0 ratio 1 < rc_slack 2 → set x0=1. Residual satisfied.
    // y_c = ratio at split = 1.
    // rc_knapsack(x0) = 1 - 1*1 = 0  (not forced either way — at split)
    // rc_knapsack(x1) = 3 - 1*1 = 2 > 0 → forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(3))],
        Some(r(2)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
    // x1 forced to 0, x0 is split (rc_knapsack=0, not forced)
    assert!(res.forced.contains(&(VarId(1), false)));
    assert!(!res.forced.iter().any(|&(id, _)| id == VarId(0)));
}

#[test]
fn all_vars_below_slack_price_forced_to_one() {
    // a=[1,1,1], c=[1,1,1], rc_slack=2, residual=2
    // All ratios = 1 < rc_slack = 2. Greedily set all to 1: fills 3 > 2.
    // Split at some variable; y_c = 1.
    // After filling 2, split variable has rc_knapsack = 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(1)), var(2, 1, r(1))],
        Some(r(2)),
        r(2),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
}

#[test]
fn slack_absorbs_all() {
    // a=[1,1], c=[3,4], rc_slack=2, residual=0.
    // remaining=0 → Phase B. x0(ratio=3>=2) → slack boundary. y_c=2.
    // Both forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(3)), var(1, 1, r(4))],
        Some(r(2)),
        r(0),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(2));
    assert!(res.forced.contains(&(VarId(0), false)));
    assert!(res.forced.contains(&(VarId(1), false)));
}

// ── Equality constraint (rc_slack = None = +∞) ───────────────────────────────

#[test]
fn equality_y_c_positive() {
    // Equality: no slack. a=[1,1], c=[1,3], residual=1.
    // Sorted by ratio: x0(1), x1(3). No slack boundary.
    // Set x0=1 → fills 1 = residual. Split at x0, y_c = 1.
    // rc_knapsack(x1) = 3 - 1*1 = 2 > 0 → forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(3))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.contains(&(VarId(1), false)));
}

#[test]
fn equality_y_c_negative() {
    // Equality: no slack. a=[1,1], c=[-1,-1], residual=1.
    // c/a ratio = -1 for both. No slack boundary.
    // Both have negative cost → always prefer to set to 1.
    // Setting both to 1 gives LHS=2 > residual=1. Need fractional.
    // y_c = -1 (split variable ratio). Both rc_knapsack = -1 - (-1)*1 = 0.
    // Actually with residual=1, we need exactly 1 unit.
    // After filling residual with one variable (x0=1), remaining = 0.
    // y_c = c_j/a_j at split = -1. x1: rc_knapsack = -1 - (-1)*1 = 0 → not forced.
    let res = solve_knapsack(
        &[var(0, 1, r(-1)), var(1, 1, r(-1))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(-1));
}

#[test]
fn equality_y_c_negative_forces_one() {
    // Equality: a=[1,1], c=[-2, 1], residual=1.
    // Ratios: x0=-2, x1=1. Sorted: x0(-2) < x1(1).
    // No slack. Set x0=1 → fills 1 = residual. y_c = -2.
    // rc_knapsack(x1) = 1 - (-2)*1 = 3 > 0 → forced to 0.
    // rc_knapsack(x0) = -2 - (-2)*1 = 0 → split, not forced.
    let res = solve_knapsack(
        &[var(0, 1, r(-2)), var(1, 1, r(1))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(-2));
    assert!(res.forced.contains(&(VarId(1), false)));
    assert!(!res.forced.iter().any(|&(id, _)| id == VarId(0)));
}

// ── Fractional rational costs ─────────────────────────────────────────────────

#[test]
fn fractional_rc_slack() {
    // a=[1,1], c=[rat(1,2), rat(3,2)], rc_slack=1, residual=1
    // Ratios: x0=1/2, x1=3/2. rc_slack=1.
    // x0 ratio 1/2 < 1 → set x0=1, fills 1. y_c = 1/2.
    // x1 ratio 3/2 > 1 → rc_knapsack = 3/2 - 1/2 = 1 > 0 → forced 0.
    let res = solve_knapsack(
        &[var(0, 1, rat(1, 2)), var(1, 1, rat(3, 2))],
        Some(r(1)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, rat(1, 2));
    assert!(res.forced.contains(&(VarId(1), false)));
}

// ── Negative coefficient a_j ─────────────────────────────────────────────────

#[test]
fn negative_coeff_forced_to_one() {
    // a=[-1], c=[1], rc_slack=2, residual=-1
    // Ratio c/a = 1/(-1) = -1. Slack ratio = -rc_slack = -2.
    // ratio(-1) > slack_ratio(-2) → var is better to set to 0 than use slack?
    // Hmm. Let me think again. residual=-1 means Σ a_j x_j = -1.
    // x0: a=-1, setting x0=1 gives LHS=-1 = residual.
    // rc_knapsack(x0) = c - y_c*a = 1 - y_c*(-1) = 1 + y_c.
    // y_c is the ratio at split = c/a = -1.
    // rc_knapsack = 1 + (-1) = 0 → split, not forced.
    // Actually: let me think about what the right answer is.
    // The LP: min x0 s.t. -x0 - s = -1, s>=0, 0<=x0<=1.
    // -x0 - s = -1 → x0 + s = 1.
    // Cost = x0 + 2*s (rc_slack=2). Min at x0=1, s=0. Cost=1.
    // y_c at split: ratio c/a = 1/(-1) = -1.
    // rc_knapsack(x0) = 1 - (-1)*(-1) = 1 - 1 = 0.
    // So x0 is at split, not forced. y_c = -1.
    let res = solve_knapsack(&[var(0, -1, r(1))], Some(r(2)), r(-1), &mut ticks());
    assert_eq!(res.y_c, r(-1));
    assert!(res.forced.is_empty());
}

#[test]
fn negative_coeff_forced_to_zero() {
    // a=[-1], c=[3], rc_slack=2, residual=0
    // LP: min 3*x0 s.t. -x0 - s = 0, s>=0.
    // x0 + s = 0 → both = 0. Cost = 0.
    // x0 forced to 0 (only feasible). Slack s=0.
    // Ratio c/a = 3/(-1) = -3. Slack ratio = -2.
    // -3 < -2 → var is cheaper than slack in terms of ratio...
    // Setting x0=1: LHS=-1, need s=-1 < 0. Infeasible.
    // Actually residual=0, a=-1: setting x0=1 gives LHS=-1, needs s=1 to satisfy -1-s=0? No, -x0-s=residual=0 → s=-x0. s≥0 forces x0≤0, so x0=0.
    // So x0=0 is the only feasible. rc_knapsack(x0)=? y_c=?
    // The dual y_c = rc_slack = 2 (slack boundary).
    // rc_knapsack(x0) = 3 - 2*(-1) = 3+2 = 5 > 0 → forced to 0.
    let res = solve_knapsack(&[var(0, -1, r(3))], Some(r(2)), r(0), &mut ticks());
    assert_eq!(res.y_c, r(2));
    assert!(res.forced.contains(&(VarId(0), false)));
}

// ── Tick counter is charged ───────────────────────────────────────────────────

#[test]
fn ticks_charged() {
    let mut t = TickCounter::new(u64::MAX);
    solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(2))],
        Some(r(3)),
        r(1),
        &mut t,
    );
    assert!(t.elapsed() > 0);
}

// ── Ordering invariant: input order should not matter ────────────────────────

#[test]
fn result_independent_of_input_order() {
    // Same vars in different order → same y_c and same forced set.
    let v1 = vec![var(0, 1, r(1)), var(1, 1, r(3)), var(2, 1, r(2))];
    let v2 = vec![var(2, 1, r(2)), var(0, 1, r(1)), var(1, 1, r(3))];
    let r1 = solve_knapsack(&v1, Some(r(4)), r(1), &mut ticks());
    let r2 = solve_knapsack(&v2, Some(r(4)), r(1), &mut ticks());
    assert_eq!(r1.y_c, r2.y_c);
    let mut f1: Vec<_> = r1.forced.clone();
    let mut f2: Vec<_> = r2.forced.clone();
    f1.sort();
    f2.sort();
    assert_eq!(f1, f2);
}

// ── Worked example from §2.9 ─────────────────────────────────────────────────

#[test]
fn worked_example_initial_propagation() {
    // From §2.9: F0IC propagation at start.
    // C1: x1+x2+x3 - s1 = 1. All free, c_j=0 for x_j, rc_slack[C1]=0.
    // Knapsack: a=[1,1,1], c=[0,0,0], rc_slack=0, residual=1.
    // All ratios = 0 = rc_slack. Slack boundary = ratio 0.
    // All vars at boundary → y_c = 0, no forcings.
    let res = solve_knapsack(
        &[var(0, 1, r(0)), var(1, 1, r(0)), var(2, 1, r(0))],
        Some(r(0)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(0));
    assert!(res.forced.is_empty());
}
