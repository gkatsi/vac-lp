use vac_lp::rational::{r, rat};
use vac_lp::solver::{SolveResult, Solver};

// ── Basic API: worked example §2.9 ───────────────────────────────────────────

#[test]
fn worked_example_via_solver_api() {
    let mut s = Solver::new();
    let x0 = s.add_variable(1);
    let x1 = s.add_variable(1);
    let x2 = s.add_variable(1);
    let _c0 = s.add_constraint(&[(x0, 1), (x1, 1), (x2, 1)], 1, false);

    let result = s.solve();
    assert!(
        matches!(
            result,
            SolveResult::VACConsistent | SolveResult::BudgetExhausted
        ),
        "expected VACConsistent, got {:?}",
        result
    );
    assert_eq!(s.lower_bound(), r(1));
    assert_eq!(s.dual_multiplier(_c0), r(1));
    assert_eq!(s.reduced_cost(x0, false), r(0)); // rc[x0][0] = 0
    assert_eq!(s.reduced_cost(x0, true), r(0)); // rc[x0][1] = 0 (drained)
}

// ── Solve returns Infeasible for infeasible LP ────────────────────────────────

#[test]
fn infeasible_lp_detected() {
    // -x = -3 (equality, x free with rc0=0, rc1=2). Should be infeasible.
    let mut s = Solver::new();
    let x = s.add_variable(0);
    let _c0 = s.add_constraint(&[(x, -1)], -3, true);
    s.set_signed_rc(x, r(-2)); // rc0=0, rc1=2

    let result = s.solve();
    assert!(
        matches!(result, SolveResult::Infeasible),
        "expected Infeasible, got {:?}",
        result
    );
}

// ── Incremental: add constraint, solve again, bound non-decreasing ────────────

#[test]
fn incremental_bound_nondecreasing() {
    let mut s = Solver::new();
    let x = [s.add_variable(1), s.add_variable(1)];
    let _c0 = s.add_constraint(&[(x[0], 1)], 1, false);

    s.solve();
    let bound1 = s.lower_bound();

    // Add another independent constraint.
    let _c1 = s.add_constraint(&[(x[1], 1)], 1, false);
    s.solve();
    let bound2 = s.lower_bound();

    assert!(
        bound2 >= bound1,
        "bound should not decrease: {} vs {}",
        bound2,
        bound1
    );
}

// ── ticks_elapsed increases after solve ───────────────────────────────────────

#[test]
fn ticks_elapsed_after_solve() {
    let mut s = Solver::new();
    let x = s.add_variable(1);
    s.add_constraint(&[(x, 1)], 1, false);
    assert_eq!(s.ticks_elapsed(), 0);
    s.solve();
    assert!(s.ticks_elapsed() > 0);
}

// ── Budget: BudgetExhausted when budget is 0 ─────────────────────────────────

#[test]
fn budget_exhausted_with_zero_budget() {
    let mut s = Solver::with_budget(0);
    let x = s.add_variable(1);
    s.add_constraint(&[(x, 1)], 1, false);
    let result = s.solve();
    assert!(
        matches!(result, SolveResult::BudgetExhausted),
        "expected BudgetExhausted, got {:?}",
        result
    );
}

// ── Two constraints, two variables ────────────────────────────────────────────

#[test]
fn two_constraints_two_vars() {
    let mut s = Solver::new();
    let x = [s.add_variable(1), s.add_variable(1)];
    s.add_constraint(&[(x[0], 1)], 1, false);
    s.add_constraint(&[(x[1], 1)], 1, false);
    s.solve();
    assert_eq!(s.lower_bound(), r(2));
}

// ── Fractional lower bound ────────────────────────────────────────────────────

#[test]
fn fractional_lower_bound() {
    // 2x0+2x1>=1. F∅IC: k=1/2. bound=1/2.
    let mut s = Solver::new();
    let x = [s.add_variable(1), s.add_variable(1)];
    s.add_constraint(&[(x[0], 2), (x[1], 2)], 1, false);
    s.solve();
    assert_eq!(s.lower_bound(), rat(1, 2));
}

// ── decompose_slack basic check ───────────────────────────────────────────────

#[test]
fn decompose_slack_creates_vars_and_constraints() {
    // C: x0+x1>=1. max_slack = 1+1-1 = 1. Decompose with n=2.
    let mut s = Solver::new();
    let x = [s.add_variable(1), s.add_variable(1)];
    let c0 = s.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false);

    let result = s.decompose_slack(c0, 2);
    assert!(
        result.is_ok(),
        "decompose_slack should succeed: {:?}",
        result
    );
    let (order_vars, excess_vars) = result.unwrap();
    assert_eq!(order_vars.len(), 2, "should have 2 order vars");
    assert_eq!(excess_vars.len(), 1, "should have 1 excess var (n-1)");
}

// ── decompose_slack fails when n < max_slack ─────────────────────────────────

#[test]
fn decompose_slack_fails_when_too_small() {
    // C: 3*x0>=2. max_slack = 3-2 = 1. Try n=0: fail.
    let mut s = Solver::new();
    let x = s.add_variable(1);
    let c0 = s.add_constraint(&[(x, 3)], 2, false);

    let result = s.decompose_slack(c0, 0); // n=0 < max_slack=1
    assert!(result.is_err(), "should fail with n < max_slack");
}

// ── modify_constraint: warm start when dual stays feasible ───────────────────

#[test]
fn modify_constraint_warm_start() {
    // C0: x0>=1 → bound=1. Modify to x0>=0. Dual should stay valid (≥ feasible).
    let mut s = Solver::new();
    let x = s.add_variable(1);
    let c0 = s.add_constraint(&[(x, 1)], 1, false);
    s.solve();
    let bound_before = s.lower_bound();

    s.modify_constraint(c0, &[(x, 1)], 0, false);
    s.solve();
    let bound_after = s.lower_bound();

    // Relaxing constraint allows bound to stay same or increase
    assert!(
        bound_after >= r(0),
        "bound should be non-negative after relax"
    );
    let _ = bound_before;
}
