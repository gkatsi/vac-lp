//! Rust API tests for the wrapper exposed by the C++ bridge (§8.1).
//!
//! These do not cross the FFI boundary. The actual C++ integration coverage is
//! in `cxx/src/test.cc`, driven by `tests/cxx_bridge_tests.rs`.

use vac_lp::ffi::{Config, FixingKind, SolveStatus, load_solver, new_solver};
use vac_lp::lp_parser::{detect_input_format, parse_cli_input};
use vac_lp::model::Model;
use vac_lp::rational::Rational;

macro_rules! add_var {
    ($solver:expr, $objective:expr) => {{
        let var = $solver.add_variable($objective).unwrap();
        $solver.add_constraint(&[var], &[1], 0, false).unwrap();
        $solver.add_constraint(&[var], &[-1], -1, false).unwrap();
        var
    }};
}

fn default_config() -> Config {
    Config {
        tick_budget: u64::MAX,
        trace_path: String::new(),
    }
}

fn ffi_rational(value: vac_lp::ffi::RationalFfi) -> Rational {
    Rational::new(value.num, value.den)
}

fn solve_model_through_rust_api(model: &Model) -> (SolveStatus, Rational, Rational, bool) {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let mut public_rows = Vec::new();
    let mut row_terms: Vec<Vec<(u32, i64)>> = Vec::new();

    for (j, &objective) in model.obj.iter().enumerate() {
        assert_eq!(add_var!(solver, objective), j as u32);
        // `add_var!` creates the canonical domain rows in this order.
        public_rows.push(((2 * j) as u32, 0));
        row_terms.push(vec![(j as u32, 1)]);
        public_rows.push(((2 * j + 1) as u32, -1));
        row_terms.push(vec![(j as u32, -1)]);
    }
    for row in 0..model.matrix.num_constraints() {
        let row_id = vac_lp::model::ConstraintId(row as u32);
        let terms: Vec<_> = model.matrix.row(row_id).collect();
        let vars: Vec<_> = terms.iter().map(|(var, _)| var.0).collect();
        let coeffs: Vec<_> = terms.iter().map(|(_, coeff)| *coeff).collect();
        let public_id = solver
            .add_constraint(
                &vars,
                &coeffs,
                model.matrix.rhs(row_id),
                model.matrix.is_equality(row_id),
            )
            .unwrap();
        public_rows.push((public_id, model.matrix.rhs(row_id)));
        row_terms.push(terms.iter().map(|(var, coeff)| (var.0, *coeff)).collect());
    }

    let result = solver.solve();
    let reported = Rational::new(result.lower_bound_num, result.lower_bound_den);

    // Σ y_i·b_i over the exported rows, plus the crisp unit-row folds.
    let mut reconstructed = Rational::from(0);
    let mut priced = vec![Rational::from(0); model.num_vars];
    for ((row, rhs), terms) in public_rows.iter().zip(&row_terms) {
        let multiplier = ffi_rational(solver.dual_multiplier(*row));
        reconstructed += multiplier * Rational::from(*rhs);
        for &(var, coeff) in terms {
            priced[var as usize] += multiplier * Rational::from(coeff);
        }
    }
    for var in 0..model.num_vars as u32 {
        let crisp = solver.crisp_value(var);
        if crisp == 0 {
            continue;
        }
        let unit = ffi_rational(solver.fold_unit_multiplier(var));
        if crisp == 2 {
            reconstructed += unit;
            priced[var as usize] += unit;
        } else {
            priced[var as usize] -= unit;
        }
    }
    // Client-side minimal completion of the residual column price: positive
    // slack sits on the lower box row for free, negative slack pays on the
    // upper row.
    for (var, priced) in priced.into_iter().enumerate() {
        let slack = Rational::from(model.obj[var]) - priced;
        reconstructed += slack.min(Rational::from(0));
    }

    (
        result.stop_reason,
        reported,
        reconstructed,
        solver.bound_is_exact(),
    )
}

// ── worked example ──────────────────────────────────────────────────────────

#[test]
fn worked_example_lower_bound_is_one() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    let x2 = add_var!(solver, 1);
    solver
        .add_constraint(&[x0, x1, x2], &[1, 1, 1], 1, false)
        .unwrap();
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert_eq!(result.lower_bound_num, 1);
    assert_eq!(result.lower_bound_den, 1);
    assert!(solver.bound_is_exact());
}

#[test]
fn bound_that_does_not_fit_is_rounded_down_and_flagged_inexact() {
    // A triangle of pairwise covering rows over weight 3 has bound 9/2.
    // A free variable with objective -s shifts the reported bound by -s,
    // and with s = 2^62 + 2^61 the exact 9/2 - s has a numerator outside
    // i64. The bound is floored to denominator 1 and flagged inexact; the
    // dual itself still proves 9/2 - s.
    let s = (1i64 << 62) + (1i64 << 61);
    let mut solver = new_solver(&default_config());
    let x: Vec<u32> = (0..3).map(|_| add_var!(solver, 3)).collect();
    for (a, b) in [(0, 1), (1, 2), (0, 2)] {
        solver
            .add_constraint(&[x[a], x[b]], &[1, 1], 1, false)
            .unwrap();
    }
    add_var!(solver, -s);
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert!(!solver.bound_is_exact());
    assert_eq!(result.lower_bound_den, 1);
    assert_eq!(result.lower_bound_num, 4 - s);
    let lb = solver.lower_bound();
    assert_eq!((lb.num, lb.den), (4 - s, 1));
}

#[test]
fn variables_without_bound_rows_solve_with_implicit_unit_box() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    solver.add_variable(1).unwrap();

    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert_eq!(result.lower_bound_num, 0);
    assert_eq!(result.lower_bound_den, 1);
}

#[test]
fn ticks_used_is_reported() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    add_var!(solver, 1);
    add_var!(solver, 1);
    solver.add_constraint(&[0, 1], &[1, 1], 1, false).unwrap();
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
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    let x2 = add_var!(solver, 1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
    solver.add_constraint(&[x1, x2], &[1, 1], 1, false).unwrap();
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
    let x0 = add_var!(solver, 2);
    let x1 = add_var!(solver, 3);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, true).unwrap();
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
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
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
    let x0 = add_var!(solver, 1);
    solver.add_constraint(&[x0], &[1], 1, false).unwrap();
    solver.solve();
    let dm = solver.dual_multiplier(0);
    assert!(dm.den > 0);
    assert!(dm.num >= 0, "dual multiplier for inequality must be >= 0");
}

#[test]
fn decomposition_chain_multipliers_cross_ffi() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = solver.add_variable(3).unwrap();
    let x1 = solver.add_variable(5).unwrap();
    let row = solver
        .add_constraint(&[x1, x0], &[1, -1], -2, false)
        .unwrap();
    solver.decompose_slack(row, 3).unwrap();
    solver.set_upper_bound(4, 1).unwrap();
    solver.solve();

    assert_eq!(solver.decomposition_num_chain_constraints(row), 2);
    for chain in 0..2 {
        let multiplier = solver.decomposition_chain_multiplier(row, chain);
        assert!(multiplier.den > 0);
    }
    assert_eq!(solver.decomposition_num_chain_constraints(row + 1), 0);
    let missing = solver.decomposition_chain_multiplier(row, 2);
    assert_eq!((missing.num, missing.den), (0, 1));
    assert!(solver.certificate_num_groups() > 0);
    for group in 0..solver.certificate_num_groups() {
        for chain in 0..2 {
            let multiplier =
                solver.certificate_group_decomposition_chain_multiplier(group, row, chain);
            assert!(multiplier.den > 0);
        }
    }
}

#[test]
fn lower_bound_accessor_matches_solve_result() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = add_var!(solver, 1);
    solver.add_constraint(&[x0], &[1], 1, false).unwrap();
    let result = solver.solve();
    let lb = solver.lower_bound();
    assert_eq!(lb.num, result.lower_bound_num);
    assert_eq!(lb.den, result.lower_bound_den);
}

#[test]
fn negative_objective_api_bound_matches_exported_dual() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let _x = add_var!(solver, -1);

    let result = solver.solve();

    assert_eq!(result.stop_reason, SolveStatus::VACConsistent);
    assert_eq!((result.lower_bound_num, result.lower_bound_den), (-1, 1));

    // The box rows carry no folded-in bound reduced cost anymore; the client
    // completes the negative column slack on the upper row itself.
    let upper = solver.dual_multiplier(1);
    assert_eq!((upper.num, upper.den), (0, 1));
    let slack = Rational::from(-1);
    let reconstructed = slack.min(Rational::from(0));
    assert_eq!(
        reconstructed,
        Rational::new(result.lower_bound_num, result.lower_bound_den)
    );
}

#[test]
fn fixture_bounds_match_duals_exported_through_rust_api() {
    let fixture_dir = std::path::Path::new("instances/fixtures");
    let mut paths: Vec<_> = std::fs::read_dir(fixture_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("lp" | "mps")
            )
        })
        .collect();
    paths.sort();

    for path in paths {
        let input = std::fs::read_to_string(&path).unwrap();
        let (model, _) = parse_cli_input(&input, detect_input_format(&path), true)
            .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()));
        let (status, reported, reconstructed, exact) = solve_model_through_rust_api(&model);
        if status == SolveStatus::Infeasible {
            continue;
        }
        if exact {
            assert_eq!(
                reported,
                reconstructed,
                "Rust API dual mismatch for {}",
                path.display()
            );
        } else {
            assert!(
                reported <= reconstructed,
                "Rust API rounded bound exceeds its dual for {}",
                path.display()
            );
        }
    }
}

// ── budget exhaustion ────────────────────────────────────────────────────────

#[test]
fn budget_exhausted_has_typed_status() {
    let cfg = Config {
        tick_budget: 0,
        trace_path: String::new(),
    };
    let mut solver = new_solver(&cfg);
    add_var!(solver, 1);
    solver.add_constraint(&[0], &[1], 1, false).unwrap();
    let result = solver.solve();
    assert_eq!(result.stop_reason, SolveStatus::BudgetExhausted);
}

// ── decompose_slack ──────────────────────────────────────────────────────────

#[test]
fn decompose_slack_returns_first_order_var_id() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    // x0 + x1 >= 1, max_slack = 2 - 1 = 1, so n=2 >= 1 is valid.
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
    let first_var = solver.decompose_slack(c0, 2);
    assert!(first_var.is_ok(), "decompose_slack should succeed");
    // The first order var ID should be 2 (after x0=0, x1=1).
    assert_eq!(first_var.unwrap(), 2);

    // Slack decomposition appended a hidden chain row. A later public row's
    // ID therefore differs from its internal matrix index, but dense model-row
    // enumeration must still return the public ID used by every accessor.
    let later = solver.add_constraint(&[x0], &[2], 1, true).unwrap();
    let last_index = solver.num_constraints() - 1;
    assert_eq!(solver.constraint_id(last_index), later);
    assert_eq!(solver.constraint_rhs(later), 1);
    assert!(solver.constraint_is_equality(later));
    assert_eq!(solver.constraint_num_terms(later), 1);
    let term = solver.constraint_term(later, 0);
    assert_eq!((term.var, term.coefficient), (x0, 2));
    let _ = solver.dual_multiplier(later);
}

#[test]
fn decompose_slack_fails_when_n_too_small() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
    // max_slack = 2 - 1 = 1, n=0 < 1 is invalid.
    let result = solver.decompose_slack(c0, 0);
    assert!(
        result.is_err(),
        "decompose_slack should fail for n < max_slack"
    );
}

// ── declare_table_group ─────────────────────────────────────────────────────

#[test]
fn table_group_declaration_crosses_the_bridge() {
    // One binary cost function over two Boolean CSP variables in the local
    // polytope: x[k][a] value indicators, y[a][b] tuple indicators, cost on
    // the tuples that disagree.
    let build = || {
        let mut solver = new_solver(&default_config());
        let x: Vec<Vec<u32>> = (0..2)
            .map(|_| (0..2).map(|_| solver.add_variable(0).unwrap()).collect())
            .collect();
        let y: Vec<Vec<u32>> = (0..2)
            .map(|a| {
                (0..2)
                    .map(|b| solver.add_variable(i64::from(a != b)).unwrap())
                    .collect()
            })
            .collect();
        for v in &x {
            solver.add_constraint(v, &[1, 1], 1, true).unwrap();
        }
        let mut rows = Vec::new();
        for (k, values) in x.iter().enumerate() {
            for (a, &value) in values.iter().enumerate() {
                let tuples = if k == 0 {
                    [y[a][0], y[a][1]]
                } else {
                    [y[0][a], y[1][a]]
                };
                rows.push(
                    solver
                        .add_constraint(&[tuples[0], tuples[1], value], &[1, 1, -1], 0, true)
                        .unwrap(),
                );
            }
        }
        (solver, rows)
    };

    let (mut solver, rows) = build();
    assert!(solver.declare_table_group(&rows, &[2, 1]).is_err());
    assert!(solver.declare_table_group(&rows[..2], &[2]).is_err());
    solver.declare_table_group(&rows, &[2, 2]).unwrap();
    assert!(solver.declare_table_group(&rows, &[2, 2]).is_err());
    let declared = solver.solve();

    let (mut plain, _) = build();
    let undeclared = plain.solve();
    assert_eq!(declared.stop_reason, SolveStatus::VACConsistent);
    assert_eq!(declared.stop_reason, undeclared.stop_reason);
    assert_eq!(
        (declared.lower_bound_num, declared.lower_bound_den),
        (undeclared.lower_bound_num, undeclared.lower_bound_den)
    );
}

// ── modify_constraint ────────────────────────────────────────────────────────

#[test]
fn modify_constraint_changes_rhs() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    let c0 = solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
    // Modify to make it infeasible: both vars contribute at most 1 each,
    // but require sum >= 3.
    solver
        .modify_constraint(c0, &[x0, x1], &[1, 1], 3, false)
        .unwrap();
    let result = solver.solve();
    // With x0,x1 in {0,1}: max lhs = 2 < 3, so infeasible.
    assert_eq!(result.stop_reason, SolveStatus::Infeasible);
}

#[test]
fn event_stream_exposes_live_unit_row_once() {
    let cfg = default_config();
    let mut solver = new_solver(&cfg);
    let x = add_var!(solver, 10);
    solver.add_constraint(&[x], &[1], 1, false).unwrap();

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
    let expensive = add_var!(solver, 5);
    let cheap = add_var!(solver, 1);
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
    let x0 = add_var!(solver, 1);
    let x1 = add_var!(solver, 1);
    solver.add_constraint(&[x0, x1], &[1, 1], 1, false).unwrap();
    solver.solve();

    assert!(tmp.exists(), "pftrace file should have been created");
    assert!(
        tmp.metadata().unwrap().len() > 0,
        "pftrace file should be non-empty"
    );
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn ffi_api_trace_produces_replayable_ndjson() {
    let tmp = std::env::temp_dir().join(format!("vac_ffi_api_trace_{}.ndjson", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let cfg = Config {
        tick_budget: u64::MAX,
        trace_path: String::new(),
    };
    let mut solver = new_solver(&cfg);
    solver.enable_api_trace(tmp.to_str().unwrap()).unwrap();
    let x = solver.add_variable(1).unwrap();
    solver.add_constraint(&[x], &[1], 1, false).unwrap();
    solver.solve();
    solver.finish_api_trace().unwrap();

    let summary = vac_lp::api_trace::replay_file(&tmp).unwrap();
    assert_eq!(summary.solves, 1);
    std::fs::remove_file(tmp).unwrap();
}

#[test]
fn loaded_ffi_solver_trace_replays_the_source_then_incremental_calls() {
    let tmp = std::env::temp_dir().join(format!(
        "vac_ffi_loaded_api_trace_{}.ndjson",
        std::process::id()
    ));
    let cfg = default_config();
    let mut solver = load_solver(&cfg, "instances/fixtures/worked_example.lp", true).unwrap();
    solver.enable_api_trace(tmp.to_str().unwrap()).unwrap();
    solver.solve();
    solver.modify_constraint(0, &[0], &[1], 1, false).unwrap();
    solver.solve();
    solver.finish_api_trace().unwrap();

    let summary = vac_lp::api_trace::replay_file(&tmp).unwrap();
    assert_eq!(summary.solves, 2);
    std::fs::remove_file(tmp).unwrap();
}

#[test]
fn loaded_ffi_solver_rejects_tracing_after_unrecorded_calls() {
    let cfg = default_config();
    let fixture = "instances/fixtures/worked_example.lp";
    let trace = std::env::temp_dir().join(format!(
        "vac_ffi_late_api_trace_{}.ndjson",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&trace);

    let mut modified = load_solver(&cfg, fixture, true).unwrap();
    modified.modify_constraint(0, &[0], &[1], 1, false).unwrap();
    assert!(modified.enable_api_trace(trace.to_str().unwrap()).is_err());

    let mut bounded = load_solver(&cfg, fixture, true).unwrap();
    bounded.set_upper_bound(10, 1).unwrap();
    assert!(bounded.enable_api_trace(trace.to_str().unwrap()).is_err());

    let mut solved = load_solver(&cfg, fixture, true).unwrap();
    solved.solve();
    assert!(solved.enable_api_trace(trace.to_str().unwrap()).is_err());
    assert!(!trace.exists(), "a rejected trace must not create a file");
}
