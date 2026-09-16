//! Incremental API trace recording and fixture replay.

use std::fs;
use std::path::Path;

use vac_lp::api_trace::replay_file;
use vac_lp::rational::r;
use vac_lp::solver::{SolveResult, Solver};

#[test]
fn all_incremental_fixtures_replay() {
    let directory = Path::new("instances/incremental-fixtures");
    let mut fixtures: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("json" | "ndjson")
            )
        })
        // A `.observations.json` sibling records what one backend reported when
        // a fixture ran: its bounds, ticks and fixing order. That is a reading
        // aid, not an input — replaying it here would assert one backend's
        // numbers under both.
        .filter(|path| {
            !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".observations.json"))
        })
        .collect();
    fixtures.sort();
    assert!(!fixtures.is_empty(), "incremental fixture corpus is empty");

    for fixture in fixtures {
        // A `crash-` fixture reproduces a solver panic that is still open, so
        // it is replayed to keep it valid input but is not expected to return.
        if fixture
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("crash-"))
        {
            let path = fixture.clone();
            let outcome = std::panic::catch_unwind(move || replay_file(&path));
            if let Ok(replay) = outcome {
                replay.unwrap_or_else(|error| panic!("{}: {error}", fixture.display()));
            }
            continue;
        }
        let summary =
            replay_file(&fixture).unwrap_or_else(|error| panic!("{}: {error}", fixture.display()));
        assert!(
            summary.solves > 0,
            "{} has no solve calls",
            fixture.display()
        );
    }
}

#[test]
fn recorded_ndjson_replays() {
    let path = std::env::temp_dir().join(format!(
        "vac-lp-api-trace-{}-{}.ndjson",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ));

    let mut solver = Solver::new();
    solver.enable_api_trace(&path).unwrap();
    let x = solver.add_variable(10).unwrap();
    let row = solver.add_constraint(&[(x, 1)], 1, false).unwrap();
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    solver.modify_constraint(row, &[(x, -1)], 0, false).unwrap();
    solver.set_upper_bound(5.into());
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    solver.finish_api_trace().unwrap();

    let summary = replay_file(&path).unwrap();
    assert_eq!(summary.solves, 2);
    fs::remove_file(path).unwrap();
}

#[test]
fn decomposition_records_one_atomic_operation() {
    let path = std::env::temp_dir().join(format!(
        "vac-lp-api-decompose-{}.ndjson",
        std::process::id()
    ));
    let mut solver = Solver::new();
    solver.enable_api_trace(&path).unwrap();
    let x = solver.add_variable(1).unwrap();
    let y = solver.add_variable(1).unwrap();
    let row = solver.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
    let (order, excess) = solver.decompose_slack(row, 2).unwrap();
    assert_eq!(order.len(), 2);
    assert_eq!(excess.len(), 1);
    solver.finish_api_trace().unwrap();

    let trace = fs::read_to_string(&path).unwrap();
    assert_eq!(trace.matches(r#""record":"add_variable""#).count(), 2);
    assert_eq!(trace.matches(r#""record":"decompose_slack""#).count(), 1);
    replay_file(&path).unwrap();
    fs::remove_file(path).unwrap();
}

#[test]
fn a_rejected_modify_of_a_derived_unit_row_leaves_the_trace_replayable() {
    // `modify_constraint` on a solver-introduced derived unit row returns
    // `NotModifiable`. Every precondition is checked before the call is
    // recorded, so the rejected edit must not land in the trace — otherwise
    // replay would re-issue it, hit the same rejection, and abort, breaking the
    // guarantee that a recorded trace replays cleanly.
    let path = std::env::temp_dir().join(format!(
        "vac-lp-api-reject-modify-{}.ndjson",
        std::process::id()
    ));
    let mut solver = Solver::new();
    solver.enable_api_trace(&path).unwrap();
    let x0 = solver.add_variable(3).unwrap();
    let x1 = solver.add_variable(5).unwrap();
    solver.add_constraint(&[(x0, 1)], 0, false).unwrap();
    solver.add_constraint(&[(x0, -1)], -1, false).unwrap();
    solver.add_constraint(&[(x1, 1)], 0, false).unwrap();
    solver.add_constraint(&[(x1, -1)], -1, false).unwrap();
    solver
        .add_constraint(&[(x0, 1), (x1, 1)], 1, false)
        .unwrap();
    solver.set_upper_bound(r(4));
    // Collecting the certificate materializes the reduced-cost fixing as a
    // derived unit row exposed through `fixing_events`.
    solver.set_collect_certificate(true);
    assert_eq!(solver.solve(), SolveResult::VACConsistent);

    let unit_row = solver
        .fixing_events()
        .first()
        .expect("scenario must produce a derived unit row")
        .unit_row;
    assert!(matches!(
        solver.modify_constraint(unit_row, &[(x0, 1)], 1, false),
        Err(vac_lp::solver::MisuseError::NotModifiable { .. })
    ));
    solver.finish_api_trace().unwrap();

    let trace = fs::read_to_string(&path).unwrap();
    assert_eq!(
        trace.matches(r#""record":"modify_constraint""#).count(),
        0,
        "a rejected modify must not be recorded"
    );
    // The decisive check: the persisted trace still replays to the end.
    replay_file(&path).unwrap();
    fs::remove_file(path).unwrap();
}

#[test]
fn tracing_must_start_before_solver_calls() {
    let mut solver = Solver::new();
    solver.add_variable(1).unwrap();
    let error = solver
        .enable_api_trace(std::env::temp_dir().join("too-late.ndjson"))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn calls_are_flushed_before_they_return() {
    let path =
        std::env::temp_dir().join(format!("vac-lp-api-precall-{}.ndjson", std::process::id()));
    let mut solver = Solver::new();
    solver.enable_api_trace(&path).unwrap();
    solver.try_set_upper_bound(10.into()).unwrap();
    assert!(solver.try_set_upper_bound(11.into()).is_err());
    solver.finish_api_trace().unwrap();

    let trace = fs::read_to_string(&path).unwrap();
    assert!(
        trace.lines().any(|line| line.contains(r#""value":"11""#)),
        "the rejected call must be durable for reproduction"
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn a_table_declaration_is_recorded_and_replayed() {
    let path = std::env::temp_dir().join(format!("vac-lp-api-table-{}.ndjson", std::process::id()));
    let mut solver = Solver::new();
    solver.enable_api_trace(&path).unwrap();
    // One binary cost function over two Boolean CSP variables, in the local
    // polytope: value indicators x, tuple indicators y (cost on y[1][1]).
    let x: Vec<Vec<_>> = (0..2)
        .map(|_| (0..2).map(|_| solver.add_variable(0).unwrap()).collect())
        .collect();
    let y: Vec<Vec<_>> = (0..2)
        .map(|a| {
            (0..2)
                .map(|b| solver.add_variable(i64::from(a == 1 && b == 1)).unwrap())
                .collect()
        })
        .collect();
    for v in &x {
        solver
            .add_constraint(&[(v[0], 1), (v[1], 1)], 1, true)
            .unwrap();
    }
    let positions: Vec<Vec<_>> = (0..2)
        .map(|k| {
            (0..2)
                .map(|a| {
                    let tuples = if k == 0 {
                        [y[a][0], y[a][1]]
                    } else {
                        [y[0][a], y[1][a]]
                    };
                    solver
                        .add_constraint(&[(tuples[0], 1), (tuples[1], 1), (x[k][a], -1)], 0, true)
                        .unwrap()
                })
                .collect()
        })
        .collect();
    solver.declare_table_group(&positions).unwrap();
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    solver.finish_api_trace().unwrap();

    let trace = fs::read_to_string(&path).unwrap();
    assert_eq!(
        trace.matches(r#""record":"declare_table_group""#).count(),
        1
    );
    let summary = replay_file(&path).unwrap();
    assert_eq!(summary.solves, 1);
    fs::remove_file(path).unwrap();
}
