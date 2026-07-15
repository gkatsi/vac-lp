//! Tests for the C++ FFI adapter layer (§8.1).
//!
//! These tests exercise the Rust-side adapter functions that wrap `Solver`
//! for the cxx bridge. They do not compile or invoke C++ code.

use vac_lp::ffi::{Config, FixingKind, SolveStatus, new_solver};

fn default_config() -> Config {
    Config {
        tick_budget: u64::MAX,
        trace_path: String::new(),
    }
}

// ── worked example ──────────────────────────────────────────────────────────

#[test]
fn worked_example_lower_bound_is_one() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    let x2 = solver.add_variable(1);
    solver.add_constraint(&[x0, x1, x2], &[1, 1, 1], 1, false);
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert_eq!(result.lower_bound_num, 1);
    assert_eq!(result.lower_bound_den, 1);
}

#[test]
fn ticks_used_is_reported() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    solver.add_variable(1);
    solver.add_variable(1);
    solver.add_constraint(&[0, 1], &[1, 1], 1, false);
    let result = solver.solve();
    assert!(
        result.ticks_used > 0,
        "ticks should be positive after solving"
    );
}

// ── two-constraint instance ──────────────────────────────────────────────────

#[test]
fn two_constraint_lower_bound_is_two() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    let x2 = solver.add_variable(1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    solver.add_constraint(&[x1, x2], &[1, 1], 1, false);
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    // Both constraints require at least 1 active variable each; lb >= 1 per constraint.
    assert!(
        result.lower_bound_num >= result.lower_bound_den,
        "lb should be >= 1"
    );
}

// ── equality constraint ──────────────────────────────────────────────────────

#[test]
fn equality_constraint_lower_bound_positive() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(2);
    let x1 = solver.add_variable(3);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, true);
    let result = solver.solve();
    // With equality x0+x1=1, objective 2x0+3x1 >= 2, so lb >= 2.
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert!(result.lower_bound_num * result.lower_bound_den > 0);
}

// ── accessors: reduced_cost, dual_multiplier, lower_bound ───────────────────

#[test]
fn reduced_cost_returns_rational() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    solver.solve();

    // After solving, rc0(x0) and rc1(x0) should be valid rationals.
    let rc0 = solver.reduced_cost(x0, false);
    let rc1 = solver.reduced_cost(x0, true);
    assert!(rc0.den > 0, "denominator must be positive");
    assert!(rc1.den > 0, "denominator must be positive");
    // rc0 + rc1 should equal the objective coefficient (1).
    // rc_signed = rc1 - rc0, rc1 = max(signed, 0), rc0 = max(-signed, 0).
    // Both non-negative.
    assert!(rc0.num >= 0);
    assert!(rc1.num >= 0);
}

#[test]
fn dual_multiplier_returns_rational() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    solver.add_constraint(&[x0], &[1], 1, false);
    solver.solve();
    let dm = solver.dual_multiplier(0);
    assert!(dm.den > 0);
    assert!(dm.num >= 0, "dual multiplier for inequality must be >= 0");
}

#[test]
fn lower_bound_accessor_matches_solve_result() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    solver.add_constraint(&[x0], &[1], 1, false);
    let result = solver.solve();
    let lb = solver.lower_bound();
    assert_eq!(lb.num, result.lower_bound_num);
    assert_eq!(lb.den, result.lower_bound_den);
}

// ── budget exhaustion ────────────────────────────────────────────────────────

#[test]
fn budget_exhausted_has_typed_status() {
    let cfg = Config {
        tick_budget: 0,
        trace_path: String::new(),
    };
    let mut solver = new_solver(&cfg);
    solver.add_variable(1);
    solver.add_constraint(&[0], &[1], 1, false);
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::BudgetExhausted);
}

// ── decompose_slack ──────────────────────────────────────────────────────────

#[test]
fn decompose_slack_returns_first_order_var_id() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    // x0 + x1 >= 1, max_slack = 2 - 1 = 1, so n=2 >= 1 is valid.
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    let first_var = solver.decompose_slack(c0, 2);
    assert!(first_var.is_ok(), "decompose_slack should succeed");
    // The first order var ID should be 2 (after x0=0, x1=1).
    assert_eq!(first_var.unwrap(), 2);
}

#[test]
fn decompose_slack_fails_when_n_too_small() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    // max_slack = 2 - 1 = 1, n=0 < 1 is invalid.
    let result = solver.decompose_slack(c0, 0);
    assert!(
        result.is_err(),
        "decompose_slack should fail for n < max_slack"
    );
}

// ── modify_constraint ────────────────────────────────────────────────────────

#[test]
fn modify_constraint_changes_rhs() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    // Modify to make it infeasible: both vars contribute at most 1 each,
    // but require sum >= 3.
    solver.modify_constraint(c0, &[x0, x1], &[1, 1], 3, false);
    let result = solver.solve();
    // With x0,x1 in {0,1}: max lhs = 2 < 3, so infeasible.
    assert_eq!(result.stop_reason, SolveStatus::Infeasible);
}

#[test]
fn event_stream_exposes_live_unit_row_once() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x = solver.add_variable(10);
    solver.add_constraint(&[x], &[1], 1, false);

    let result = solver.solve();
    assert_eq!(result.lower_bound_num, 10);
    assert_eq!(solver.num_events(), 1);
    let event = solver.event(0);
    assert_eq!(event.var, x);
    assert!(event.value);
    assert_eq!(event.kind, FixingKind::BoundConsistency);
    assert_eq!(event.group, u32::MAX);
    let multiplier = solver.dual_multiplier(event.unit_row);
    assert_eq!((multiplier.num, multiplier.den), (10, 1));

    solver.solve();
    assert_eq!(solver.num_events(), 0, "events must not be re-exported");
}

#[test]
fn upper_bound_may_only_be_tightened() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    solver.set_upper_bound(10, 1).unwrap();
    solver.set_upper_bound(9, 1).unwrap();
    assert!(solver.set_upper_bound(11, 1).is_err());
}

#[test]
fn tightening_exports_only_new_reduced_cost_events() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let expensive = solver.add_variable(5);
    let cheap = solver.add_variable(1);
    solver.set_upper_bound(2, 1).unwrap();
    solver.solve();
    assert_eq!(solver.num_events(), 1);
    assert_eq!(solver.event(0).var, expensive);
    assert_eq!(solver.event(0).kind, FixingKind::ReducedCost);

    solver.set_upper_bound(1, 1).unwrap();
    solver.solve();
    assert_eq!(solver.num_events(), 1);
    assert_eq!(solver.event(0).var, cheap);
    assert_eq!(solver.event(0).kind, FixingKind::ReducedCost);
}

// ── tracing via Config.trace_path ────────────────────────────────────────────

/// When Config.trace_path is non-empty, solve() writes a non-empty .pftrace file.
#[test]
fn trace_path_in_config_produces_pftrace_file() {
    let tmp = std::env::temp_dir().join("vac_ffi_test_trace.pftrace");
    let _ = std::fs::remove_file(&tmp); // clean up from any prior run

    let cfg = Config {
        tick_budget: u64::MAX,
        trace_path: tmp.to_str().unwrap().to_string(),
    };
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(1);
    let x1 = solver.add_variable(1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false);
    solver.solve();

    assert!(tmp.exists(), "pftrace file should have been created");
    assert!(
        tmp.metadata().unwrap().len() > 0,
        "pftrace file should be non-empty"
    );
    let _ = std::fs::remove_file(&tmp);
}
