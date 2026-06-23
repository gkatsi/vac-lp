//! Proof-log emission tests: structural checks on the OPB/PBP, the v1-scope
//! rejections, and (when `veripb` is on `PATH`) end-to-end verification that the
//! emitted certificate checks against the real proof checker.

use std::io::Write;
use std::process::Command;

use vac_lp::rational::r;
use vac_lp::solver::{ProofLogError, Solver};

/// Build the weighted set-cover instance
/// `min 10·x0 + x1 + x2 + x3  s.t.  x0+x1>=1, x0+x2>=1, x0+x3>=1`.
/// The integer optimum is 3 (x0=0); with `ub=4`, rc-fixing forces `x0=0` and
/// the objective ceiling clamps `x0`'s coefficient, exercising the bridge.
fn build_cover(ub: Option<i64>) -> Solver {
    let mut s = Solver::new();
    let x0 = s.add_variable(10);
    let x1 = s.add_variable(1);
    let x2 = s.add_variable(1);
    let x3 = s.add_variable(1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false);
    s.add_constraint(&[(x0, 1), (x2, 1)], 1, false);
    s.add_constraint(&[(x0, 1), (x3, 1)], 1, false);
    if let Some(u) = ub {
        s.set_upper_bound(r(u));
    }
    s.set_collect_certificate(true);
    s.solve();
    s
}

fn write_proof(s: &Solver) -> (String, String, bool) {
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
    (
        String::from_utf8(opb).unwrap(),
        String::from_utf8(pbp).unwrap(),
        summary.used_unchecked_axiom,
    )
}

/// Run `veripb opb pbp` if available; returns `Some(verified)` or `None` when
/// `veripb` is not installed.
fn run_veripb(opb: &str, pbp: &str) -> Option<bool> {
    let dir = std::env::temp_dir();
    let opb_path = dir.join(format!("vaclp_test_{}.opb", std::process::id()));
    let pbp_path = dir.join(format!("vaclp_test_{}.pbp", std::process::id()));
    std::fs::File::create(&opb_path)
        .unwrap()
        .write_all(opb.as_bytes())
        .unwrap();
    std::fs::File::create(&pbp_path)
        .unwrap()
        .write_all(pbp.as_bytes())
        .unwrap();
    let out = Command::new("veripb")
        .arg(&opb_path)
        .arg(&pbp_path)
        .output();
    let _ = std::fs::remove_file(&opb_path);
    let _ = std::fs::remove_file(&pbp_path);
    let out = out.ok()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(out.status.success() && combined.contains("VERIFIED"))
}

#[test]
fn prooflog_no_upper_bound_emits_final_bound_only() {
    let s = build_cover(None);
    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(!used_axiom, "no ub => no unchecked axiom");
    assert!(opb.contains("min: +10 x1 +1 x2 +1 x3 +1 x4"));
    assert!(
        !pbp.contains("\na "),
        "no axiom line without an upper bound"
    );
    assert!(pbp.contains("conclusion BOUNDS 3 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the no-ub proof");
    }
}

#[test]
fn prooflog_with_upper_bound_certifies_fixings() {
    let s = build_cover(Some(4));
    assert!(
        !s.fixed_literals().is_empty(),
        "ub=4 should produce an rc-fixing"
    );
    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(used_axiom, "ub present => unchecked axiom emitted");
    // obj <= ub-1 = 3.
    assert!(pbp.contains("a -10 x1 -1 x2 -1 x3 -1 x4 >= -3 ;"));
    assert!(pbp.contains("rup"), "a fixing literal is derived by rup");
    assert!(pbp.contains("conclusion BOUNDS 3 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the rc-fixing certificate");
    }
}

#[test]
fn prooflog_rejects_negative_objective() {
    let mut s = Solver::new();
    let x = s.add_variable(-1);
    let y = s.add_variable(1);
    s.add_constraint(&[(x, 1), (y, 1)], 1, false);
    s.solve();
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    match s.write_prooflog(&mut opb, &mut pbp) {
        Err(ProofLogError::Unsupported(_)) => {}
        other => panic!("expected Unsupported for negative objective, got {other:?}"),
    }
}

#[test]
fn prooflog_rejects_equality_constraint() {
    let mut s = Solver::new();
    let x = s.add_variable(1);
    let y = s.add_variable(1);
    s.add_constraint(&[(x, 1), (y, 1)], 1, true); // equality
    s.solve();
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    match s.write_prooflog(&mut opb, &mut pbp) {
        Err(ProofLogError::Unsupported(_)) => {}
        other => panic!("expected Unsupported for equality, got {other:?}"),
    }
}
