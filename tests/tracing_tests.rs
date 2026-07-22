//! Tests for Perfetto tracing (§7.1).

// ── charge_span! charges ticks ───────────────────────────────────────────────

#[test]
fn charge_span_charges_ticks() {
    use vac_lp::charge_span;
    use vac_lp::ticks::TickCounter;

    let mut t = TickCounter::new(u64::MAX);
    charge_span!(t, 42, "test_charge");
    assert_eq!(t.elapsed(), 42);
}

// ── Tracing: set_trace_output / finish_trace ──────────────────────────────────

mod tracing {
    use std::path::PathBuf;
    use vac_lp::solver::Solver;

    fn add_var(solver: &mut Solver, objective: i64) -> vac_lp::model::VarId {
        let var = solver.add_variable(objective).unwrap();
        solver.add_constraint(&[(var, 1)], 0, false).unwrap();
        solver.add_constraint(&[(var, -1)], -1, false).unwrap();
        var
    }
    use vac_lp::trace::{finish_trace, set_trace_output};

    #[test]
    fn trace_file_written_after_solve() {
        let path: PathBuf = std::env::temp_dir().join("vac_lp_trace_test.pftrace");
        let _ = std::fs::remove_file(&path);

        set_trace_output(path.clone());

        let mut s = Solver::new();
        let x = add_var(&mut s, 1);
        s.add_constraint(&[(x, 1)], 1, false).unwrap();
        s.solve();

        finish_trace();

        assert!(path.exists(), "trace file should be written");
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.is_empty(), "trace file should not be empty");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trace_file_contains_events() {
        let path: PathBuf = std::env::temp_dir().join("vac_lp_trace_events.pftrace");
        let _ = std::fs::remove_file(&path);

        set_trace_output(path.clone());

        let mut s = Solver::new();
        let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
        s.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();
        s.solve();

        let events = finish_trace();

        assert!(
            events > 0,
            "should have recorded at least one event, got {}",
            events
        );

        let _ = std::fs::remove_file(&path);
    }
}
