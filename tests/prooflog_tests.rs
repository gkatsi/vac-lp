//! Proof-log emission tests: structural checks on the OPB/PBP, the v1-scope
//! rejections, and (when `veripb` is on `PATH`) end-to-end verification that the
//! emitted certificate checks against the real proof checker.

use std::io::Write;
use std::process::Command;

use vac_lp::cuts::CutMode;
use vac_lp::rational::{r, rat};
use vac_lp::solver::{MisuseError, ProofLogError, Solver};
use vac_lp::vac::ProofEmitError;

fn add_var(solver: &mut Solver, objective: i64) -> vac_lp::model::VarId {
    let var = solver.add_variable(objective).unwrap();
    solver.add_constraint(&[(var, 1)], 0, false).unwrap();
    solver.add_constraint(&[(var, -1)], -1, false).unwrap();
    var
}

fn parse_fixture(input: &str) -> vac_lp::model::Model {
    vac_lp::lp_parser::parse_cli_input(input, vac_lp::lp_parser::InputFormat::Lp, true)
        .unwrap()
        .0
}

/// Build the weighted set-cover instance
/// `min 10·x0 + x1 + x2 + x3  s.t.  x0+x1>=1, x0+x2>=1, x0+x3>=1`.
/// The integer optimum is 3 (x0=0); with `ub=4`, rc-fixing forces `x0=0` and
/// the objective ceiling clamps `x0`'s coefficient, exercising the bridge.
fn build_cover(ub: Option<i64>) -> Solver {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 10);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
    let x3 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, 1), (x2, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, 1), (x3, 1)], 1, false).unwrap();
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
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // Unique per call: tests run in parallel and would otherwise clobber each
    // other's temp files (same process id), making veripb read the wrong proof.
    let uniq = format!(
        "{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir();
    let opb_path = dir.join(format!("vaclp_test_{uniq}.opb"));
    let pbp_path = dir.join(format!("vaclp_test_{uniq}.pbp"));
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
    Some(out.status.success() && accepted(&combined, pbp.contains("\na ")))
}

/// Whether the checker reports the proof as established.
///
/// The conclusion is `s VERIFIED ...` for a derivation checked outright and
/// `s UNDER ASSERTIONS ...` for one resting on an unchecked axiom, so the
/// latter is accepted only for a proof that actually carries an `a` line.
/// `s VERIFIED` is accepted either way, since checkers before the conclusion
/// split report it in both cases.
fn accepted(output: &str, used_axiom: bool) -> bool {
    output.contains("s VERIFIED") || (used_axiom && output.contains("s UNDER ASSERTIONS"))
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

/// A constant kept outside the model's objective (a weighted CSP's arity-0
/// cost) goes into the OPB objective and the conclusion, so the certified bound
/// is the one the caller reports; the derivation itself does not change. With
/// an upper bound, the axiom stays in the model's objective.
#[test]
fn prooflog_objective_offset_is_certified_with_the_bound() {
    for ub in [None, Some(4)] {
        let mut s = build_cover(ub);
        s.set_objective_offset(72);
        let (opb, pbp, _) = write_proof(&s);
        assert!(opb.contains("min: +10 x1 +1 x2 +1 x3 +1 x4 +72 ;"));
        assert!(pbp.contains("conclusion BOUNDS 75 INF"), "ub {ub:?}");
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(
                ok,
                "veripb must verify the bound with its offset (ub {ub:?})"
            );
        }
    }
}

/// A model with no variables and no rows bounds the empty objective by 0, and
/// the dual reconstruction has nothing to combine. The conclusion is still
/// checked against the constraint database, which here is empty, so the trivial
/// bound must be carried by an explicit derivation rather than left implicit.
#[test]
fn prooflog_empty_model_derives_its_trivial_bound() {
    let mut s = Solver::new();
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(!used_axiom, "no ub => no unchecked axiom");
    assert!(pbp.contains("rup >= 0 ;"), "trivial bound is derived");
    assert!(pbp.contains("conclusion BOUNDS 0 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the empty-model proof:\n{pbp}");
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
fn prooflog_within_equality_cascade_infeasibility_emits_refutation() {
    // Fuzzer #15509: `2 x0 + x2 = 1` (as `-2 x0 - x2 = -1`) and `2 x1 + x2 = 2`
    // have no 0/1 solution (x0=0,x2=1 forces x1=1/2) but are LP-feasible
    // (LP_opt = 3/2). The within-equality cascade (x0=0 ⇒ x2=1) used to be
    // missed by BC — the forcing scan read only the row's entry state — so the
    // conflict surfaced via an elementary-projection step and write_prooflog
    // DECLINED (a Farkas/LP argument RUP cannot replay). Running each side of
    // the equality to its fixpoint reaches the cascade, the conflict is detected by bound
    // consistency, and a `rup` refutation is emitted.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 3);
    let x1 = add_var(&mut s, 0);
    let x2 = add_var(&mut s, 3);
    s.add_constraint(&[(x0, -2), (x2, -1)], -1, true).unwrap();
    s.add_constraint(&[(x1, 2), (x2, 1)], 2, true).unwrap();
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s
        .write_prooflog(&mut opb, &mut pbp)
        .expect("a BC-detected conflict must emit a rup refutation");
    assert!(summary.infeasible);
    let (opb, pbp) = (
        String::from_utf8(opb).unwrap(),
        String::from_utf8(pbp).unwrap(),
    );
    assert!(
        pbp.contains("conclusion BOUNDS INF INF"),
        "no ub ⇒ unconditional infeasibility:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the refutation:\n{opb}\n---\n{pbp}");
    }
}

#[test]
fn prooflog_bc_infeasible_emits_refutation() {
    // A cross-constraint bound-consistency conflict: `x0 + x1 >= 2` forces both to
    // 1, then `x0 + x1 <= 1` conflicts. Our BC reaches this contradiction (it is a
    // genuine unit-propagation proof), so write_prooflog emits a `rup` refutation.
    // No upper bound ⇒ unconditional infeasibility, optimum +∞ (`BOUNDS INF INF`).
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 0);
    let x1 = add_var(&mut s, 0);
    s.add_constraint(&[(x0, 1), (x1, 1)], 2, false).unwrap();
    s.add_constraint(&[(x0, -1), (x1, -1)], -1, false).unwrap();
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("refutation");
    assert!(summary.infeasible, "summary must flag the refutation");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(
        pbp.contains("rup >= 1 ;"),
        "closes with a rup contradiction:\n{pbp}"
    );
    assert!(
        pbp.contains("conclusion BOUNDS INF INF"),
        "unconditional infeasibility concludes optimum +inf:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the refutation:\n{opb}\n---\n{pbp}");
    }
}

#[test]
fn prooflog_bc_infeasible_under_ub_certifies_bound() {
    // A ub-dependent conflict: `min x0 s.t. x0 >= 1` is feasible (opt 1), but the
    // unchecked axiom `obj <= ub-1 = 0` forces x0 = 0, which conflicts with
    // `x0 >= 1`. That is not "infeasible" — it proves no solution has `obj <= 0`,
    // i.e. the lower bound `obj >= 1`. The conclusion is `BOUNDS 1 INF`, not
    // `INF INF`, because the refutation rests on the ub axiom.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.set_upper_bound(r(1));
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("refutation");
    assert!(summary.infeasible, "summary must flag the refutation");
    assert_eq!(summary.lower_bound.to_string(), "1");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(
        pbp.contains("conclusion BOUNDS 1 INF"),
        "a ub-dependent conflict certifies obj >= ub, not INF INF:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the bound refutation:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_negative_objective_verifies() {
    // `min -x0 + x1  s.t.  x0 + x1 >= 1`; integer optimum -1 (x0=1). A negative
    // objective column is encoded internally on the complement literal; the final
    // `pol` prices `~x0` for the negative `d·obj` and VeriPB checks the bound.
    let mut s = Solver::new();
    let x = add_var(&mut s, -1);
    let y = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _) = write_proof(&s);
    assert!(pbp.contains("~x1"), "expected a complement literal:\n{pbp}");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the negative-objective proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_equality_constraint_positive_dual_verifies() {
    // `min x0+x1+x2  s.t.  x0+x1>=1, x1+x2=1`; integer optimum 1. The equality
    // splits into a `>=` and a `<=` row in the OPB and is used with a
    // non-negative dual (the `>=` row).
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x1, 1), (x2, 1)], 1, true).unwrap(); // equality
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _used) = write_proof(&s);
    // The equality `x1+x2=1` appears as both orientations.
    assert!(
        opb.contains("+1 x2 +1 x3 >= 1 ;") && opb.contains("-1 x2 -1 x3 >= -1 ;"),
        "equality must split into >= and <= rows:\n{opb}"
    );
    assert!(pbp.contains("conclusion BOUNDS 1 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the equality proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_equality_constraint_negative_dual_verifies() {
    // `min 3·x0 + 2·x2  s.t.  x1−x2=0, −x0+x1+x2>=1`; lower bound 1. The
    // equality's converged dual is negative (−1), so the final-bound `pol`
    // selects the equality's `<=` row (`−a·x >= −b`) with the non-negative
    // multiplier `|dual|`, exercising the sign-dependent row choice.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 3);
    let x1 = add_var(&mut s, 0);
    let x2 = add_var(&mut s, 2);
    s.add_constraint(&[(x1, 1), (x2, -1)], 0, true).unwrap(); // x1 = x2
    s.add_constraint(&[(x0, -1), (x1, 1), (x2, 1)], 1, false)
        .unwrap();
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _used) = write_proof(&s);
    assert!(pbp.contains("conclusion BOUNDS 1 INF"), "{pbp}");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the negative-dual equality proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_multivariable_bc_forcing_materialized() {
    // RECONSTRUCTION of an uncommitted WIP test lost to a `git checkout`; the
    // exact original instance is gone (see the data-loss note in memory). It
    // covered the *multi-variable* analogue of
    // `prooflog_bc_forcing_multiplier_materialized`: more than one BC-forced
    // primary, so the termination sweep's back-substitution loop materializes
    // *several* forcing multipliers, not just one.
    //
    // `min x1  s.t.  x0>=1, x1>=1, -2x0+x1=-1`; optimum 1. Both `x0>=1` and
    // `x1>=1` force their variable by bound consistency, giving two forcing
    // primaries for `materialize_forcing_multipliers` to process; the equality
    // `-2x0+x1=-1` is consistent at the forced point (x0=x1=1). The converged
    // dual leaves both forcing multipliers at 0 (the bound is banked into δ_∅ by
    // folding the forced vars), so the raw dual reconstructs less than 1; the
    // sweep materializes them (rc_slack[x1>=1]=rc1(x1)=1), and the `pol`
    // certifies the full bound 1.
    //
    // NB: here both forced vars are pinned by their own `>=1` rows, so the bound
    // reconstructs from the materialized forcing multipliers (the floored path).
    // The companion `prooflog_integer_bound_folds_var_forced_to_one` covers a var
    // forced to 1 *through* the equality, which needs the forced-to-1 fold.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 0);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.add_constraint(&[(x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, -2), (x1, 1)], -1, true).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "1");
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 1 INF"),
        "multi-variable forcing bound 1 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the multi-variable materialized-forcing proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_bc_forcing_multiplier_materialized() {
    // `min 2x0+x2+3x3  s.t.  x0+x1+x3>=2, -x0+x1+x2+x3=1, x0>=1`; optimum 3.
    // Bound consistency forces x0=1 from `x0>=1`. The converged dual leaves that
    // forcing constraint's multiplier at 0 (the unit of bound it contributes is
    // banked into δ_∅ by folding x0), so reconstructing from the raw dual yields
    // only 2. The termination sweep materializes the forcing multiplier
    // (rc_slack[x0>=1] = rc1(x0) = 1), so the converged dual reconstructs the
    // full bound 3 and the `pol` certifies it.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 2);
    let x1 = add_var(&mut s, 0);
    let x2 = add_var(&mut s, 1);
    let x3 = add_var(&mut s, 3);
    s.add_constraint(&[(x0, 1), (x1, 1), (x3, 1)], 2, false)
        .unwrap();
    s.add_constraint(&[(x0, -1), (x1, 1), (x2, 1), (x3, 1)], 1, true)
        .unwrap();
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 3 INF"),
        "full bound 3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the materialized-forcing-multiplier proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_integer_bound_above_lp_certified_by_folding() {
    // `min 3x0  s.t.  x0 + 2x1 = 1`. LP optimum is 0 (x0=0, x1=0.5); the integer
    // optimum is 3 (only feasible point x0=1, x1=0). BC-forcing rounds x1≤0.5 to
    // x1=0, banking δ_∅=3 > LP_opt. No LP dual over the original columns certifies
    // 3 (it would force a negative reduced cost on x1), but folding the derived
    // unit `x1≤0` into the final pol does: the equality's dual y=3 on the folded
    // row gives 3x0 ≥ 3. The fold-aware emitter certifies it.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 3);
    let x1 = add_var(&mut s, 0);
    s.add_constraint(&[(x0, 1), (x1, 2)], 1, true).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "3");
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 3 INF"),
        "integer bound 3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the fold-certified integer bound:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_integer_bound_folds_multiple_bc_forced_vars() {
    // `min 3x0  s.t.  x0 + 2x1 + 4x2 = 1`. Integer optimum 3 (x0=1, x1=x2=0);
    // LP optimum 0. BC-forcing rounds both x1 and x2 down to 0, then the equality
    // pins x0=1. Certifying the bound folds *two* derived units (`x1≤0`, `x2≤0`)
    // into the final pol — multipliers 2·3 and 4·3 — leaving 3x0 ≥ 3. Exercises
    // the multi-variable fold path and unit ordering.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 3);
    let x1 = add_var(&mut s, 0);
    let x2 = add_var(&mut s, 0);
    s.add_constraint(&[(x0, 1), (x1, 2), (x2, 4)], 1, true)
        .unwrap();
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "3");
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 3 INF"),
        "integer bound 3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the multi-fold proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_integer_bound_folds_var_forced_to_one() {
    // `min x0+x1  s.t.  x0-2x1=-1`; the only feasible point is x0=x1=1. Bound
    // consistency forces x1=1 (x1=0 would force x0=-1), and the other side of
    // the row then forces x0=1 from the updated row state, so the
    // closure banks both objective coefficients: bound 2 = IP_opt (LP_opt = 0;
    // before the fixpoint only x1 was reached and the bound was 1). The final
    // bound `pol` prices the converged dual over the rows reduced by the closure
    // (each derived unit `x>=1` substituted via the `b'_i = b_i - a_{ik}` rule)
    // and banks each forced-to-1 variable's objective directly on its unit.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, -2)], -1, true).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "2");
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("rup +1 x2 >= 1 ;"),
        "x1 (internal x2) must be derived as forced to 1:\n{pbp}"
    );
    assert!(
        pbp.contains("conclusion BOUNDS 2 INF"),
        "forced-to-1 integer bound 2 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the forced-to-1 fold proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_folds_rc_fixed_unit_into_final_bound() {
    // Integer-bound fold regression: `min x0 + 3x1 + 2x2  s.t.
    // −2x0 + 2x1 + x2 + x3 >= 2`, ub = 3. At δ_∅ = 0 rc-fixing derives x1 = 0
    // (rc1 = 3 ≥ ub); the closure then forces x0 = 0, x2 = 1, x3 = 1 and banks
    // obj[x2] = 2, so δ_∅ = 2 = IP_opt above LP_opt = 3/2. The converged dual
    // y = 2 over-charges the *rc-fixed* column x1 (lhs = 4 > obj = 3): flooring
    // x1 loses that 1 and reconstructs only 1. The final pol must fold the
    // rc-fixed derived unit `~x1 >= 1` (already in the database from its
    // group's `rup`) like any other crisp literal; the shortfall 2 is then
    // banked on the forced-to-1 unit x2, certifying the bound 2.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 3);
    let x2 = add_var(&mut s, 2);
    let x3 = add_var(&mut s, 0);
    s.add_constraint(&[(x0, -2), (x1, 2), (x2, 1), (x3, 1)], 2, false)
        .unwrap();
    s.set_upper_bound(r(3));
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "2");
    let (opb, pbp, used) = write_proof(&s);
    assert!(used, "the rc-fixing rests on the ub axiom");
    assert!(
        pbp.contains("conclusion BOUNDS 2 INF"),
        "integer bound 2 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the rc-fixed-unit fold proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_integer_bound_zero_dual_banks_from_unit() {
    // `min 2·x1  s.t.  -x0 + 2·x1 = 1` (fixture
    // `instances/fixtures/prooflog-integer-bound-zero-dual.lp`). The LP optimum is 1
    // (x1 = 0.5); integrality rounds x1 up to 1, banking δ_∅ = 2 *above* the LP
    // optimum. The converged dual is all-zero (the bound was banked by
    // bound-consistency forcing, not by any constraint multiplier), so the
    // reduced-row dual sum is 0; x1's full objective weight (2) is banked directly
    // on its derived unit `x1 >= 1`, i.e. `pol <unit> 2 *` ⇒ `2·x1 >= 2`.
    let input =
        std::fs::read_to_string("instances/fixtures/prooflog-integer-bound-zero-dual.lp").unwrap();
    let model = parse_fixture(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound().ceil().to_integer().to_string(), "2");
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("rup +1 x2 >= 1 ;"),
        "x1 (internal x2) must be derived as forced to 1:\n{pbp}"
    );
    assert!(
        pbp.contains("conclusion BOUNDS 2 INF"),
        "zero-dual integer bound 2 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the zero-dual integer-bound proof:\n{opb}\n---\n{pbp}"
        );
    }
}

// The dyadic backend coarsens this instance to a different (still valid) bound
// (8, not 9), so the exact-bound proof assertions below are reference-backend
// only; dyadic bound coverage is in dyadic_regression.sh.
#[cfg(not(feature = "dyadic"))]
#[test]
fn prooflog_chained_forcing_integer_bound_banks_off_branch() {
    // Off-branch integer-lift banking (fixture
    // `instances/fixtures/prooflog-integer-bound-chained-forcing.lp`):
    // `min 3·x0 + 3·x1 + 3·x2  s.t.  -x0 + 2·x2 = 1, x1 = 1`. The single equality
    // chains two forcings (x2 = 1, then x0 = 1) and the direct equality forces x1;
    // all three pin to 1, banking δ_∅ = 9 above LP_opt = 4.5.
    //
    // The final bound `pol` prices the converged dual over the rows reduced by the
    // closure (all three variables substituted out via their derived units) and
    // banks each forced-to-1 variable's objective (3) directly on its unit,
    // reconstructing δ_∅ = 9. This guards that forced-to-1 variables bank
    // correctly regardless of their sign in the reduced rows.
    let input =
        std::fs::read_to_string("instances/fixtures/prooflog-integer-bound-chained-forcing.lp")
            .unwrap();
    let model = parse_fixture(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound(), r(9));
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 9 INF"),
        "off-branch integer bound 9 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the off-branch chained-forcing proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_negative_objective_with_equality_verifies() {
    // As above but with an equality row (emitted as a `>=`/`<=` pair): the
    // complement encoding of the negative column is orthogonal to the row split.
    let mut s = Solver::new();
    let x = add_var(&mut s, -1);
    let y = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1), (y, 1)], 1, true).unwrap();
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _) = write_proof(&s);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the negative-objective equality proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_negative_objective_with_upper_bound_verifies() {
    // Negative objective column under an incumbent upper bound, so reduced-cost
    // fixing is active. The fixing/conflict tests run in the complement-encoded
    // space and must compare `δ_∅` against the ceiling `ub' = ub − Σ min(obj,0)`,
    // not the raw ub, or a spurious fixing is banked that VeriPB rejects.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 5);
    let x1 = add_var(&mut s, -2);
    let x2 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, 1), (x2, 1)], 1, false).unwrap();
    s.set_upper_bound(r(3));
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _) = write_proof(&s);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the negative-objective rc-fixing proof:\n{opb}\n---\n{pbp}"
        );
    }
}

/// The upper-bound ceiling clamps a negative objective coefficient toward 0
/// (here `−3` to `−1`: `ub − Σ min(obj, 0) = −2 + 3 = 1`), lowering the cost of
/// its complement literal. The final bound's bridge from the clamped objective
/// to the real one must then use `~x0 >= 0`; it used `x0 >= 0` with a negative
/// multiplier, which VeriPB does not parse. Found by a proof fuzz, 2026-11-16.
#[test]
fn prooflog_upper_bound_clamps_a_negative_coefficient() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, -3);
    let _x1 = add_var(&mut s, 2);
    let x2 = add_var(&mut s, 0);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.add_constraint(&[(x2, 1)], 1, false).unwrap();
    s.set_upper_bound(r(-2));
    s.set_collect_certificate(true);
    s.solve();
    assert_eq!(s.lower_bound(), r(-3));
    let (opb, pbp, _) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS -3 INF"),
        "the bound -3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the clamped negative-coefficient proof:\n{opb}\n---\n{pbp}"
        );
    }
}

/// Load a `.lp` fixture, set an incumbent upper bound, solve with certificate
/// collection, and return the solver ready for proof emission.
fn solve_fixture_with_ub(name: &str, ub: i64) -> Solver {
    let input = std::fs::read_to_string(format!("instances/fixtures/{name}")).unwrap();
    let model = parse_fixture(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    s.set_upper_bound(r(ub));
    s.set_collect_certificate(true);
    s.solve();
    s
}

/// Gap 1 (root-closure BC co-variable): a variable forced by the rows alone must
/// be derived as a `rup` unit *before* the rc-fixing group's `pol`s so they fold
/// (not floor) it. Regression for the `fix x=0 does not propagate` emitter panic.
#[test]
fn prooflog_root_forced_bc_covariable_folds() {
    let s = solve_fixture_with_ub("prooflog-root-forced-bc-covariable.lp", 5);
    assert_eq!(s.lower_bound(), r(3));
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 3 INF"),
        "root-forced BC co-variable bound 3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the root-forced BC co-variable proof:\n{opb}\n---\n{pbp}"
        );
    }
}

/// A variable that is both BC-forced (rows force it) and rc-fixed is derived via
/// its BC `rup` unit, and its redundant reduced-cost `pol` is skipped. Regression
/// for the same emitter panic on the overlap case.
#[test]
fn prooflog_bc_forced_and_rc_fixed_variable() {
    let s = solve_fixture_with_ub("prooflog-bc-forced-and-rc-fixed.lp", 8);
    assert_eq!(s.lower_bound(), r(3));
    let (opb, pbp, _used) = write_proof(&s);
    assert!(
        pbp.contains("conclusion BOUNDS 3 INF"),
        "BC-forced-and-rc-fixed bound 3 must be certified:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the BC-forced-and-rc-fixed proof:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_infeasible_bc_forced_reaches_emitter() {
    // Fuzzer `panic_009891`: `min 3x0+3x1+2x2+2x3+3x4` with the single equality
    // `x0 + 2x1 + x2 − 2x3 + 2x4 = −1` and `ub = 4`. `IP_opt = 4` (x2=x3=1), so
    // `ub` is below the optimum: the instance is infeasible under `obj <= ub-1 = 3`.
    //
    // The rows alone bound-consistency-force `x0=0, x2=1, x3=0` (OPB `~x1, x4, ~x5`);
    // F∅IC then banks δ_∅ to 4 and the per-step scan rc-fixes every variable, whose
    // seeded closure is bound-inconsistent → `InfeasibilitySource::BoundConsistency`.
    // The refutation folds those root-closure literals into each group `pol` and
    // closes with `rup >= 1`.
    //
    // Regression: the BC-forced log is handed to the certificate at the *tail* of
    // `vac_with_stats`, which every conflict return skips — so `bc_forced` reached
    // the emitter empty and the group `pol` had no closure to fold, tripping the
    // pol self-check ("fix x1=1 does not propagate"). The fix hands the log over on
    // the conflict path too.
    let mut s = Solver::new();
    let objs = [3, 3, 2, 2, 3];
    let v: Vec<_> = objs.iter().map(|&o| add_var(&mut s, o)).collect();
    s.add_constraint(
        &[(v[0], 1), (v[1], 2), (v[2], 1), (v[3], -2), (v[4], 2)],
        -1,
        true,
    )
    .unwrap();
    s.set_upper_bound(r(4));
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("refutation");
    assert!(summary.infeasible);
    assert_eq!(summary.lower_bound.to_string(), "4");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    // The root-closure BC literals are emitted as `rup` units (they'd be absent
    // if the conflict path dropped `bc_forced`), the groups fold them via `pol`,
    // and the refutation closes with `rup >= 1`.
    assert!(
        pbp.contains("rup +1 ~x2 >= 1 ;")
            && pbp.contains("rup +1 x4 >= 1 ;")
            && pbp.contains("rup +1 ~x5 >= 1 ;"),
        "root-closure BC literals must reach the emitter as rup units:\n{pbp}"
    );
    assert!(
        pbp.contains("pol") && pbp.contains("rup >= 1 ;"),
        "groups fold the closure via pol, then close:\n{pbp}"
    );
    assert!(
        pbp.contains("conclusion BOUNDS 4 INF"),
        "a ub-dependent conflict certifies obj >= ub:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify:\n{opb}\n---\n{pbp}");
    }
}

/// A perturbation move fixes a column by its reduced cost, and a later row of
/// the same move lowers the bound below what justified the fixing. The
/// certificate is taken at the fixing, not after the move; taken after, the
/// fixing's `pol` does not propagate (VeriPB rejects the `rup` unit). Found by
/// the proof fuzz, 2026-11-17; the run is that of `--upper-bound 24
/// --cut-mode always --perturb-each-level 100 --tick-budget 10000000`.
#[test]
fn prooflog_fixing_inside_a_perturbation_move() {
    let input =
        std::fs::read_to_string("instances/fixtures/prooflog-perturb-level-fixing.lp").unwrap();
    let mut s = Solver::from_model_with_budget(parse_fixture(&input), 10_000_000);
    s.set_cut_mode(CutMode::Always);
    s.set_perturb(Some(vac_lp::vac::PerturbOptions {
        tries: 0,
        mode: vac_lp::vac::PerturbMode::Random,
        loss_ppm: 1000,
        grid_bits: 10,
        seed: vac_lp::vac::DEFAULT_QUEUE_SEED,
        level_loss_pct: Some(100),
        average: false,
    }));
    s.set_upper_bound(r(24));
    s.set_collect_certificate(true);
    s.solve();
    let (opb, pbp, _used) = write_proof(&s);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the proof:\n{opb}\n---\n{pbp}");
    }
}

#[test]
fn prooflog_infeasible_reduced_cost_fixing_pol() {
    // A genuine reduced-cost-magnitude refutation (δ_∅=3 < ub-1=6, so *not* closed
    // by the bound alone): `min x0+x1+2x2+3x3+x4`, `ub=7`, infeasible under
    // `obj <= 6`. The solver rc-fixes `x1=0` (δ_∅+rc1 = 3+4 ≥ 7) and `x2=0`
    // (3+5 ≥ 7); neither is a unit-propagation consequence, so each needs its
    // reduced-cost `pol` in the database before the closing `rup >= 1`. (A `rup`
    // for the fixing literal alone would not verify.)
    let mut s = Solver::new();
    let objs = [1, 1, 2, 3, 1];
    let v: Vec<_> = objs.iter().map(|&o| add_var(&mut s, o)).collect();
    s.add_constraint(&[(v[0], -1), (v[3], 2)], -1, false)
        .unwrap();
    s.add_constraint(&[(v[1], 2), (v[3], -1), (v[4], -2)], -1, false)
        .unwrap();
    s.add_constraint(&[(v[0], -2), (v[1], 1), (v[3], -2), (v[4], 2)], -1, true)
        .unwrap();
    s.add_constraint(&[(v[0], -2), (v[2], -1), (v[3], -1), (v[4], 2)], 0, false)
        .unwrap();
    s.set_upper_bound(r(7));
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("refutation");
    assert!(summary.infeasible);
    assert_eq!(summary.lower_bound.to_string(), "7");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(
        pbp.contains("pol") && pbp.contains("rup >= 1 ;"),
        "each rc-fixing is a pol, then the refutation closes:\n{pbp}"
    );
    assert!(pbp.contains("conclusion BOUNDS 7 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify:\n{opb}\n---\n{pbp}");
    }
}

#[test]
fn prooflog_infeasible_elementary_projection_farkas_pol() {
    // An LP/Farkas infeasibility that bound consistency does *not* catch: the two
    // rows are individually satisfiable over the [0,1] box, but no integer bound
    // propagation forces a conflict — the infeasibility only appears as a
    // non-negative combination of the rows (a Farkas dual-ray). The solver stops
    // on an elementary-projection conflict, and write_prooflog emits that ray as a
    // single `pol` deriving a `0 >= positive` contradiction, rather than declining.
    // (Found by the randomized prooflog sweep; raw variables, no box rows, so the
    // instance is exactly the one the solver reported infeasible.)
    let mut s = Solver::new();
    let x: Vec<_> = (0..3).map(|_| s.add_variable(1).unwrap()).collect();
    s.add_constraint(&[(x[0], 1), (x[1], -1), (x[2], -1)], 0, false)
        .unwrap();
    s.add_constraint(&[(x[0], 2), (x[1], -2), (x[2], -1)], -1, true)
        .unwrap();
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);
    assert_eq!(
        s.infeasibility_source(),
        Some(vac_lp::vac::InfeasibilitySource::ElementaryProjection),
        "this instance must exercise the LP/Farkas conflict, not bound consistency"
    );

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s
        .write_prooflog(&mut opb, &mut pbp)
        .expect("LP conflict must emit a Farkas refutation, not decline");
    assert!(summary.infeasible, "summary must flag the refutation");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(
        pbp.contains("pol "),
        "the refutation is a Farkas `pol`, not a `rup`:\n{pbp}"
    );
    assert!(
        pbp.contains("conclusion BOUNDS INF INF"),
        "no upper bound ⇒ unconditional infeasibility:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the Farkas refutation:\n{opb}\n---\n{pbp}"
        );
    }
}

/// An rc-fixing whose group dual is a dual of the LP *reduced* by the
/// already-fixed variables: the fixing (`x1 = 0`) is certified by combining the
/// dual with the *reduced* rows (each original row substituted by the prefix
/// assignment, emitted as its own `pol`), not the original rows. Regression for
/// the `fix x1=0 does not propagate` self-check the reduced-row rewrite removed.
#[test]
fn prooflog_reduced_cost_fixing_to_zero_reduced_row_verifies() {
    let s = solve_fixture_with_ub("reduced-cost-fixing-not-propagating.lp", 3);
    assert_eq!(s.lower_bound(), r(2));
    let (opb, pbp, _used) = write_proof(&s);
    assert!(pbp.contains("conclusion BOUNDS 2 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the reduced-row proof:\n{opb}\n---\n{pbp}"
        );
    }
}

/// The fix-to-one sibling: the non-propagating fixing sets a variable to 1.
/// Folding the resulting closure out of F∅IC reaches the incumbent as a bound
/// without a terminal conflict. Regression for the `fix x2=1 does not
/// propagate` self-check.
#[test]
fn prooflog_reduced_cost_fixing_to_one_reduced_row_verifies() {
    let s = solve_fixture_with_ub("reduced-cost-fixing-to-one-not-propagating.lp", 3);
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("bound proof");
    assert!(!summary.infeasible);
    assert_eq!(summary.lower_bound.to_string(), "3");
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(pbp.contains("conclusion BOUNDS 3 INF"));
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(
            ok,
            "veripb must verify the reduced-row bound:\n{opb}\n---\n{pbp}"
        );
    }
}

#[test]
fn prooflog_without_collection_is_rejected() {
    // Solving without set_collect_certificate(true) leaves `certificate` and
    // `bc_forced_log` empty; emitting a proof from that state would fold
    // rc-fixed literals as plain `rup` units VeriPB cannot replay. Declined
    // rather than silently emitting an unverifiable proof.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.solve();

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    match s.write_prooflog(&mut opb, &mut pbp) {
        Err(ProofLogError::CertificateNotCollected) => {}
        other => panic!("expected CertificateNotCollected, got {other:?}"),
    }
}

#[test]
fn prooflog_rejects_fractional_upper_bound() {
    // `set_upper_bound` accepts any Rational; the `.pbp` upper-bound axiom
    // `obj <= ub - 1` only makes sense for an integer `ub`. This must be
    // reported as an error, not reached as a reachable `assert!` inside the
    // emitter (fuzzing found a fractional ub is real user input, not just an
    // internal invariant).
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.set_upper_bound(rat(5, 2));
    s.set_collect_certificate(true);
    s.solve();

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    match s.write_prooflog(&mut opb, &mut pbp) {
        Err(ProofLogError::Emit(ProofEmitError::FractionalUpperBound(ubv))) => {
            assert_eq!(ubv, rat(5, 2));
        }
        other => panic!("expected FractionalUpperBound, got {other:?}"),
    }
}

#[test]
fn prooflog_certifies_a_bound_reached_over_several_solves() {
    // A sequence of incremental solves yields one proof, of the bound the
    // sequence ends on. A later solve records a certificate group only for what
    // it newly fixes, so the fixings of earlier solves must keep the provenance
    // those solves recorded: the second solve here fixes nothing new, and used
    // to discard the first solve's group and leave `x1` unaccounted for.
    let mut s = Solver::new();
    s.set_collect_certificate(true);
    let x0 = add_var(&mut s, 1);
    s.set_upper_bound(r(1));
    s.solve();
    s.solve();
    assert_eq!(s.fixed_literals(), &[(x0, false)]);

    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(used_axiom, "the cutoff is an unchecked axiom");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the bound reached over two solves");
    }
}

#[test]
fn prooflog_certifies_fixings_carried_across_an_added_row() {
    // As above, with the model growing between solves: the retained group has
    // no multiplier for the row added after it was recorded, which prices that
    // row at zero rather than reading off the end of the multiplier vector.
    let mut s = Solver::new();
    s.set_collect_certificate(true);
    let x0 = add_var(&mut s, 4);
    let x1 = add_var(&mut s, 4);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.set_upper_bound(r(4));
    s.solve();
    let fixed_after_first = s.fixed_literals().to_vec();
    assert!(!fixed_after_first.is_empty(), "the first solve rc-fixes");

    s.add_constraint(&[(x0, 1)], 0, false).unwrap();
    s.solve();

    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(used_axiom);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the bound across the added row");
    }
}

#[test]
fn prooflog_rejects_a_gap_in_certificate_collection() {
    // Collection off for one solve leaves that solve's fixings without a group;
    // a later collecting solve records only its own, so the gap is permanent
    // and the proof must be declined rather than emitted with a fixing that no
    // group justifies.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1)], 1, false).unwrap();
    s.set_upper_bound(r(2));
    s.solve();
    s.set_collect_certificate(true);
    s.solve();

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    match s.write_prooflog(&mut opb, &mut pbp) {
        Err(ProofLogError::CertificateNotCollected) => {}
        other => panic!("expected CertificateNotCollected, got {other:?}"),
    }
}

#[test]
fn prooflog_certifies_a_bound_the_budget_cut_short() {
    // A solve that stops on the tick budget has still banked its bound-
    // consistency forcings into delta_zero, so the proof must fold their derived
    // units. The closure export used to sit only on the convergence exit: an
    // early stop left the emitter reading a stale (here empty) closure, which
    // reads every forced variable as free and folds the trivial `x_k >= 0` axiom
    // instead of the unit that banked the bound. The final `pol` then fell short
    // of the reported bound by exactly the banked objective.
    //
    // Sweep the budget rather than pin one value: the tick count of a given stop
    // differs between the two scalar backends and moves with any change to the
    // work performed, so a fixed budget would silently stop covering the early
    // exit. Every reachable stopping point must certify.
    let mut cut_short = 0;
    for budget in (100..=1500).step_by(100) {
        let mut s = Solver::with_budget(budget);
        let x0 = add_var(&mut s, 0);
        let x1 = add_var(&mut s, 1);
        let x2 = add_var(&mut s, 1);
        let _x3 = add_var(&mut s, 1);
        let x4 = add_var(&mut s, 3);
        let _x5 = add_var(&mut s, 1);
        s.set_collect_certificate(true);
        // `256 x1 >= 255` forces x1 = 1 over the Boolean domain, banking its
        // objective coefficient; the other rows keep the solve busy long enough
        // that the smaller budgets stop it before it converges.
        s.add_constraint(&[(x4, -3), (x0, 10)], -4, false).unwrap();
        s.add_constraint(&[(x1, 256)], 255, false).unwrap();
        s.add_constraint(&[(x2, 3), (x0, -1), (x4, 3)], 2, false)
            .unwrap();
        if s.solve() != vac_lp::solver::SolveResult::BudgetExhausted {
            continue;
        }
        cut_short += 1;

        let (opb, pbp, _) = write_proof(&s);
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(
                ok,
                "veripb must verify the bound reached under budget {budget}"
            );
        }
    }
    assert!(
        cut_short != 0,
        "no budget in the sweep stopped the solve early, so nothing covered the early exit"
    );
}

#[test]
fn prooflog_refuses_a_model_edited_after_the_last_solve() {
    // The proof states the bound the last `solve()` reached, over the rows as
    // they stand when it is written. An edit in between makes those two
    // different models, so the claim need not follow from the rows emitted --
    // VeriPB rightly rejects it. Refuse at the API instead of emitting a proof
    // whose only guarantee is rejection.
    let solved = || {
        let mut s = Solver::new();
        let x0 = add_var(&mut s, 1);
        let x1 = add_var(&mut s, 1);
        s.set_collect_certificate(true);
        let c = s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
        s.solve();
        (s, x0, c)
    };

    let (s, ..) = solved();
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    s.write_prooflog(&mut opb, &mut pbp)
        .expect("the unedited model certifies");

    // Every shape of model edit closes the proof until the next solve.
    for edit in 0..3 {
        let (mut s, x0, c) = solved();
        match edit {
            0 => s.modify_constraint(c, &[], 0, false).unwrap(),
            1 => {
                s.add_constraint(&[(x0, 1)], 1, false).unwrap();
            }
            _ => {
                s.add_variable(1).unwrap();
            }
        }
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        assert!(
            matches!(
                s.write_prooflog(&mut opb, &mut pbp),
                Err(ProofLogError::ModelEditedSinceSolve)
            ),
            "edit {edit} must close the proof until the next solve"
        );
        // Re-solving re-establishes it: the refusal is about staleness, not
        // about the edit being unsupported.
        s.solve();
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        assert!(
            !matches!(
                s.write_prooflog(&mut opb, &mut pbp),
                Err(ProofLogError::ModelEditedSinceSolve)
            ),
            "edit {edit} must certify again after re-solving"
        );
    }
}

// ── Logged incumbents ─────────────────────────────────────────────────────────

/// The cutoff the solver reasons from is `obj <= ub - 1`. Supplied on its own it
/// is an assumption and the proof says so; supplied with the solution it comes
/// from, VeriPB derives it and the certified bound rests on the model alone.
#[test]
fn prooflog_logged_incumbent_replaces_the_unchecked_axiom() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 10);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
    let x3 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, 1), (x2, 1)], 1, false).unwrap();
    s.add_constraint(&[(x0, 1), (x3, 1)], 1, false).unwrap();
    // The cover's optimum: the three cheap columns, worth 3.
    s.try_set_upper_bound_with_incumbent(r(3), &[x1, x2, x3])
        .unwrap();
    s.set_collect_certificate(true);
    s.solve();

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
    let (opb, pbp) = (
        String::from_utf8(opb).unwrap(),
        String::from_utf8(pbp).unwrap(),
    );
    assert!(!summary.used_unchecked_axiom, "the cutoff is derived");
    assert!(summary.logged_solution, "from a logged solution");
    assert!(!pbp.contains("\na "), "no axiom line survives:\n{pbp}");
    assert!(
        pbp.contains("soli ~x1 x2 x3 x4"),
        "the solution is logged in full:\n{pbp}"
    );
    assert!(pbp.contains(" : 3 ;"), "with its objective value:\n{pbp}");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the logged-solution proof:\n{pbp}");
    }
}

/// A cutoff is justified by a solution of exactly that value. A better solution
/// justifies a better cutoff, and a worse one justifies nothing.
#[test]
fn an_incumbent_must_be_worth_the_bound_it_justifies() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    let error = s
        .try_set_upper_bound_with_incumbent(r(4), &[x0])
        .unwrap_err();
    assert!(
        matches!(
            error,
            vac_lp::solver::MisuseError::IncumbentObjectiveMismatch { objective: 1, .. }
        ),
        "got {error:?}"
    );
}

#[test]
fn an_incumbent_must_satisfy_the_model() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    // The all-zero assignment is worth 0 but leaves the cover row unsatisfied.
    let error = s.try_set_upper_bound_with_incumbent(r(0), &[]).unwrap_err();
    assert!(
        matches!(
            error,
            vac_lp::solver::MisuseError::IncumbentInfeasible { .. }
        ),
        "got {error:?}"
    );
}

/// A slack decomposition introduces columns the caller never saw, so the
/// incumbent it supplied would no longer be a full assignment. The solver
/// extends it: the row's slack under the incumbent decides the order and excess
/// variables exactly as the decomposition's chain requires.
#[test]
fn prooflog_logged_incumbent_survives_a_decomposition() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    let row = s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.try_set_upper_bound_with_incumbent(r(1), &[x0]).unwrap();
    s.decompose_slack(row, 1).unwrap();
    s.set_collect_certificate(true);
    s.solve();

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
    let (opb, pbp) = (
        String::from_utf8(opb).unwrap(),
        String::from_utf8(pbp).unwrap(),
    );
    assert!(summary.logged_solution);
    // x0 = 1, x1 = 0, and the single order variable takes the row's slack, 0.
    assert!(
        pbp.contains("soli x1 ~x2 ~x3 : 1 ;"),
        "the extended solution is logged:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the extended-solution proof:\n{pbp}");
    }
}

/// Fixings made before a decomposition keep their certificates, which cite the
/// row as it was. The proof states the decomposed model and must still verify.
#[test]
fn prooflog_fixings_made_before_a_decomposition_verify() {
    let mut s = Solver::new();
    s.set_collect_certificate(true);
    // A triangle of cost 2 per column, bound 3, and a column of cost 4 in one
    // of its rows: the cutoff rules it out only once the row has a price.
    let x: Vec<_> = (0..3).map(|_| add_var(&mut s, 2)).collect();
    let dear = add_var(&mut s, 4);
    let rows = [
        s.add_constraint(&[(x[0], 1), (x[1], 1), (dear, 1)], 1, false)
            .unwrap(),
        s.add_constraint(&[(x[1], 1), (x[2], 1)], 1, false).unwrap(),
        s.add_constraint(&[(x[0], 1), (x[2], 1)], 1, false).unwrap(),
    ];
    s.set_upper_bound(r(5));
    s.solve();
    let bound = s.lower_bound();
    let fixed = s.fixed_literals().to_vec();
    let unit_rows = s.fixing_events().len();
    assert!(!s.certificate_groups().is_empty());
    assert!(
        rows.iter()
            .any(|&c| s.certificate_group_multiplier(0, c) != Some(r(0)))
    );

    for &row in &rows {
        s.decompose_slack(row, 2).unwrap();
        assert_eq!(s.fixed_literals(), fixed, "the fixings stay");
        s.solve();
        assert!(s.lower_bound() >= bound);
        let (opb, pbp, _) = write_proof(&s);
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "veripb must verify:\n{opb}\n{pbp}");
        }
    }
    assert!(unit_rows > 0);
    assert!(
        s.fixing_events()
            .iter()
            .all(|e| !fixed.contains(&(e.var, e.value))),
        "a fixing is reported once"
    );
}

/// A cutoff below a column's cost fixes the column by the objective alone. The
/// bound then rests on that fixing: the row charges the column more than the
/// cutoff.
#[test]
fn prooflog_a_cutoff_that_clamps_a_cost_verifies() {
    for (cost, coefficient, rhs, least) in [(26, 3, 1, 0), (-26, -3, -2, -26)] {
        let mut s = Solver::new();
        s.set_collect_certificate(true);
        let priced = add_var(&mut s, cost);
        let z = add_var(&mut s, 5);
        s.add_constraint(&[(priced, coefficient), (z, 1)], rhs, false)
            .unwrap();
        s.solve();
        assert_eq!(s.lower_bound(), r(least + 5));

        s.set_upper_bound(r(least + 10));
        s.solve();
        assert_eq!(s.lower_bound(), r(least + 5), "cost {cost}");
        assert!(s.fixed_literals().contains(&(priced, cost < 0)));
        let (opb, pbp, _) = write_proof(&s);
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "veripb must verify:\n{opb}\n{pbp}");
        }
    }
}

/// A cutoff supplied on its own retires the solution that justified the last
/// one: that solution was worth at least as much as the old bound, so it cannot
/// justify a tighter one.
#[test]
fn a_bare_upper_bound_retires_the_logged_solution() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.try_set_upper_bound_with_incumbent(r(1), &[x0]).unwrap();
    s.set_upper_bound(r(0));
    s.set_collect_certificate(true);
    s.solve();

    let (_, pbp, used_axiom) = write_proof(&s);
    assert!(used_axiom, "the tighter cutoff rests on an assumption");
    assert!(!pbp.contains("soli"), "no solution is claimed:\n{pbp}");
}

/// A bare cutoff the solver rejects as a relaxation installs nothing, so it
/// retires nothing either: the logged solution still justifies the cutoff in
/// force, and the proof still derives it rather than asserting it.
#[test]
fn a_rejected_bare_upper_bound_keeps_the_logged_solution() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.try_set_upper_bound_with_incumbent(r(1), &[x0]).unwrap();
    s.try_set_upper_bound(r(2))
        .expect_err("a looser cutoff is a relaxation");
    s.set_collect_certificate(true);
    s.solve();

    let (opb, pbp, used_axiom) = write_proof(&s);
    assert!(!used_axiom, "the cutoff is still derived:\n{pbp}");
    assert!(pbp.contains("soli"), "from the logged solution:\n{pbp}");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the logged-solution proof:\n{pbp}");
    }
}

/// Past the cutoff the solver's bound is conditional, and a logged solution
/// makes that visible: `BOUNDS lb INF` with `lb > ub` is a claim the logged
/// solution itself refutes, and VeriPB rejects it
/// (`ConclusionBoundsLBLargerBestSolution`). The strongest truthful claim is
/// `obj >= ub`, so the conclusion is clamped there.
///
/// The cutoff is the cover's own optimum, so the restricted system
/// `obj <= ub - 1` is contradictory and delta-zero runs past 4.
#[test]
fn a_logged_solution_clamps_the_conclusion_to_its_own_cutoff() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 4);
    let x1 = add_var(&mut s, 3);
    let x2 = add_var(&mut s, 2);
    s.add_constraint(&[(x0, 4), (x1, 1), (x2, 3)], 4, false)
        .unwrap();
    s.try_set_upper_bound_with_incumbent(r(4), &[x0]).unwrap();
    s.set_collect_certificate(true);
    s.solve();

    // The clamp is load-bearing only if the solver really did run past the
    // cutoff, so this is asserted rather than assumed.
    assert!(
        s.lower_bound() > r(4),
        "delta-zero past the cutoff: {}",
        s.lower_bound()
    );

    let (opb, pbp) = {
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        let summary = s.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
        assert!(summary.logged_solution, "the cutoff is derived");
        assert_eq!(
            summary.lower_bound, 4,
            "clamped to the cutoff the solution justifies"
        );
        (
            String::from_utf8(opb).unwrap(),
            String::from_utf8(pbp).unwrap(),
        )
    };
    assert!(
        pbp.contains("conclusion BOUNDS 4 INF"),
        "the conclusion is the clamped bound:\n{pbp}"
    );
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the clamped conclusion:\n{pbp}");
    }
}

/// The bound `min 2r + q` over `4r + q ≥ 1`, `r + q ≤ 1` reaches with the
/// learned row `r + q ≥ 1`. The optimum along the last direction is flat
/// (the first row's multiplier anywhere in [0, 1/3]); the near step rule
/// takes the end 1/3, which the dyadic backend rounds, so the bound stops
/// 2^-29 short of the integer optimum 1.
fn learned_row_bound() -> vac_lp::rational::Rational {
    if cfg!(feature = "dyadic") {
        rat(536870911, 536870912)
    } else {
        r(1)
    }
}

/// A row learned by integer conflict analysis is not written to the OPB: the
/// proof derives it by division and states it with `ia`, and the bound above
/// the LP optimum (1/2) rests on it. In every cut mode.
#[test]
fn prooflog_derives_learned_row() {
    for mode in [
        CutMode::Restart,
        CutMode::Retry,
        CutMode::Level,
        CutMode::Always,
    ] {
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.set_collect_certificate(true);
        s.solve();
        assert_eq!(s.lower_bound(), learned_row_bound(), "{mode:?}");
        assert_eq!(s.num_learned_rows(), 1, "{mode:?}");
        let (opb, pbp, _) = write_proof(&s);
        assert!(
            opb.contains("#constraint= 2"),
            "learned row kept out of the OPB"
        );
        assert!(pbp.contains("\nia +1 x1 +1 x2 >= 1 : "), "{mode:?}:\n{pbp}");
        assert!(pbp.contains("conclusion BOUNDS 1 INF"));
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(
                ok,
                "{mode:?}: veripb must verify the learned row and the bound:\n{pbp}"
            );
        }
    }
}

/// What a caller's tracer saw.
#[derive(Default)]
struct Traced {
    /// Each learned row's id and the VeriPB lines deriving it.
    learned: Vec<(vac_lp::model::ConstraintId, Vec<String>)>,
    deleted: Vec<vac_lp::model::ConstraintId>,
    /// Columns the solve added, with how many rows had been learned before.
    added: Vec<(vac_lp::model::VarId, usize)>,
}

struct Recorder(std::rc::Rc<std::cell::RefCell<Traced>>);

impl vac_lp::cuts::ProofTracer for Recorder {
    fn learned(&mut self, row: &vac_lp::cuts::LearnedConstraint<'_>) {
        // The caller's proof numbers its model rows 1, 2, … in id order, and
        // each learned row by the `ia` line that states it.
        let mut traced = self.0.borrow_mut();
        let ids: Vec<(vac_lp::model::ConstraintId, i64)> = {
            let mut at = 2;
            traced
                .learned
                .iter()
                .map(|(id, lines)| {
                    at += lines.len() as i64;
                    (*id, at)
                })
                .collect()
        };
        let lines = row
            .veripb_lines(|r, le| match r {
                vac_lp::cuts::RowRef::Constraint(c) if !le && c.0 < 2 => Some(i64::from(c.0) + 1),
                vac_lp::cuts::RowRef::Constraint(c) if !le => {
                    ids.iter().find(|(id, _)| *id == c).map(|&(_, at)| at)
                }
                _ => None,
            })
            .expect("every cited row is known");
        traced.learned.push((row.id, lines));
    }

    fn variable_added(&mut self, j: vac_lp::model::VarId) {
        let mut traced = self.0.borrow_mut();
        let before = traced.learned.len();
        traced.added.push((j, before));
    }

    fn deleted(&mut self, id: vac_lp::model::ConstraintId) {
        self.0.borrow_mut().deleted.push(id);
    }
}

/// A connected tracer receives each learned row, under a public id, with a
/// derivation from the caller's rows that VeriPB checks in the caller's own
/// proof; the row's multiplier is read like any other. Editing a model row
/// removes the learned rows and says so.
#[test]
fn proof_tracer_receives_checkable_learned_rows() {
    proof_tracer_receives_checkable_learned_rows_in(CutMode::Restart);
}

/// The same for the modes that learn inside the analysis: each intermediate
/// constraint is reported and checked, and the bound rests on the last.
#[test]
fn proof_tracer_receives_checkable_learned_chains() {
    for mode in [CutMode::Retry, CutMode::Level, CutMode::Always] {
        let traced = std::rc::Rc::new(std::cell::RefCell::new(Traced::default()));
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        s.add_constraint(&[(r_, 3), (q, 1)], 1, false).unwrap();
        s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.connect_proof_tracer(Box::new(Recorder(traced.clone())));
        s.solve();
        assert_eq!(s.lower_bound(), r(1), "{mode:?}");
        let traced = traced.borrow();
        let last = traced.learned.last().expect("a row is learned").0;
        assert!(s.dual_multiplier(last) > r(0), "{mode:?}");
        let lines: Vec<String> = traced.learned.iter().flat_map(|(_, l)| l.clone()).collect();
        let opb = "* #variable= 2 #constraint= 2\nmin: +2 x1 +1 x2 ;\n+3 x1 +1 x2 >= 1 ;\n-1 x1 -1 x2 >= -1 ;\n";
        let pbp = format!(
            "pseudo-Boolean proof version 3.0\nf 2;\n{}\noutput NONE;\nconclusion NONE;\nend pseudo-Boolean proof;\n",
            lines.join("\n")
        );
        if let Some(ok) = run_veripb(opb, &pbp) {
            assert!(
                ok,
                "{mode:?}: veripb must check the traced derivations:\n{pbp}"
            );
        }
    }
}

fn proof_tracer_receives_checkable_learned_rows_in(mode: CutMode) {
    let traced = std::rc::Rc::new(std::cell::RefCell::new(Traced::default()));
    let mut s = Solver::new();
    let r_ = s.add_variable(2).unwrap();
    let q = s.add_variable(1).unwrap();
    let c0 = s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
    s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
    s.set_cut_mode(mode);
    s.connect_proof_tracer(Box::new(Recorder(traced.clone())));
    s.solve();
    assert_eq!(s.lower_bound(), learned_row_bound());

    // The proof defines the slacks the derivation reads, each side a
    // constraint of its own, before the row.
    let n = traced.borrow().learned.len();
    let (id, _) = traced.borrow().learned[n - 1].clone();
    assert_eq!(
        id.0 as usize,
        1 + n,
        "a learned row takes the next public id"
    );
    let lines: Vec<String> = traced
        .borrow()
        .learned
        .iter()
        .flat_map(|(_, l)| l.clone())
        .collect();
    assert!(
        s.dual_multiplier(id) > r(0),
        "the bound rests on the learned row"
    );
    let opb = "* #variable= 2 #constraint= 2\nmin: +2 x1 +1 x2 ;\n+4 x1 +1 x2 >= 1 ;\n-1 x1 -1 x2 >= -1 ;\n";
    let pbp = format!(
        "pseudo-Boolean proof version 3.0\nf 2;\n{}\noutput NONE;\nconclusion NONE;\nend pseudo-Boolean proof;\n",
        lines.join("\n")
    );
    if let Some(ok) = run_veripb(opb, &pbp) {
        assert!(ok, "veripb must check the traced derivation:\n{pbp}");
    }

    assert!(
        s.modify_constraint(id, &[(r_, 1)], 1, false).is_err(),
        "a learned row is not modifiable"
    );
    s.modify_constraint(c0, &[(r_, 4), (q, 1)], 1, false)
        .unwrap();
    let ids: Vec<_> = traced.borrow().learned.iter().map(|(id, _)| *id).collect();
    assert_eq!(traced.borrow().deleted, ids);
    assert_eq!(s.dual_multiplier(id), r(0));
    // Solving again learns the row anew, under a new id.
    s.solve();
    assert_eq!(s.lower_bound(), learned_row_bound());
    assert_eq!(traced.borrow().learned.len(), 2 * n);
    assert_eq!(traced.borrow().learned[2 * n - 1].0.0 as usize, 1 + 2 * n);
}

#[test]
fn prooflog_infeasible_past_the_objective_box() {
    // LP-infeasible (row 0 forces every variable to 0, row 2 then fails), but
    // without bound consistency or an upper bound nothing proves it: F∅IC's
    // coordinate ascent raises the bound without limit. Once the bound passes
    // `Σ max(c_j, 0) = 5`, the largest objective over the box, the solver stops
    // as infeasible, and the derived bound refutes itself.
    let mut s = Solver::with_budget(1_000_000);
    let x: Vec<_> = [-4, 2, 3]
        .iter()
        .map(|&c| s.add_variable(c).unwrap())
        .collect();
    s.add_constraint(&[(x[0], -1), (x[1], -1), (x[2], -2)], 0, false)
        .unwrap();
    s.add_constraint(&[(x[0], 2), (x[1], 2), (x[2], 3)], 3, false)
        .unwrap();
    s.add_constraint(&[(x[0], 2), (x[1], -2)], 1, true).unwrap();
    s.set_pure_lp(true);
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), vac_lp::solver::SolveResult::Infeasible);
    assert_eq!(
        s.infeasibility_source(),
        Some(vac_lp::vac::InfeasibilitySource::ObjectiveBox)
    );
    assert!(s.lower_bound() > r(5));

    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = s.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
    assert!(summary.infeasible);
    let opb = String::from_utf8(opb).unwrap();
    let pbp = String::from_utf8(pbp).unwrap();
    assert!(pbp.contains("conclusion BOUNDS INF INF"), "{pbp}");
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify:\n{opb}\n---\n{pbp}");
    }
}

/// `--test-columns`: a column added during the solve, a literal on a model
/// row's slack, defined by two learned rows introduced by redundance. The
/// written proof checks, and a tracer hears of the column before any row that
/// mentions it, and can check what it is told.
#[test]
fn columns_added_during_a_solve_are_proved_and_traced() {
    for mode in [CutMode::Retry, CutMode::Level, CutMode::Always] {
        let traced = std::rc::Rc::new(std::cell::RefCell::new(Traced::default()));
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.set_test_columns(2);
        s.set_collect_certificate(true);
        s.connect_proof_tracer(Box::new(Recorder(traced.clone())));
        s.solve();
        let added = s.stats().columns_added;
        assert!(added >= 1, "{mode:?}: a column is added");
        assert_eq!(s.num_variables(), 2 + added as usize, "{mode:?}");

        let (opb, pbp, _) = write_proof(&s);
        assert!(
            opb.contains("#constraint= 2"),
            "{mode:?}: definitions are learned"
        );
        assert!(pbp.contains(": x3 -> 0"), "{mode:?}:\n{pbp}");
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "{mode:?}: veripb must verify the proof:\n{pbp}");
        }

        let traced = traced.borrow();
        assert_eq!(traced.added.len() as u64, added, "{mode:?}");
        for &(j, before) in &traced.added {
            let name = format!("x{} ", j.0 + 1);
            assert!(
                traced.learned[..before]
                    .iter()
                    .all(|(_, lines)| lines.iter().all(|l| !l.contains(&name))),
                "{mode:?}: x{} is announced before it is used",
                j.0 + 1
            );
            assert!(
                traced.learned[before]
                    .1
                    .iter()
                    .any(|l| l.starts_with("red ") && l.contains(&format!(": x{} -> ", j.0 + 1))),
                "{mode:?}: the next row defines it"
            );
        }
        let lines: Vec<String> = traced.learned.iter().flat_map(|(_, l)| l.clone()).collect();
        let opb = "* #variable= 2 #constraint= 2\nmin: +2 x1 +1 x2 ;\n+4 x1 +1 x2 >= 1 ;\n-1 x1 -1 x2 >= -1 ;\n";
        let pbp = format!(
            "pseudo-Boolean proof version 3.0\nf 2;\n{}\noutput NONE;\nconclusion NONE;\nend pseudo-Boolean proof;\n",
            lines.join("\n")
        );
        if let Some(ok) = run_veripb(opb, &pbp) {
            assert!(ok, "{mode:?}: veripb must check the traced rows:\n{pbp}");
        }
    }
}

/// Columns announced to a tracer, and the variables of each row it is told
/// of, in order.
#[derive(Default)]
struct Announced {
    events: Vec<Result<vac_lp::model::VarId, Vec<vac_lp::model::VarId>>>,
}

struct ColumnRecorder(std::rc::Rc<std::cell::RefCell<Announced>>);

impl vac_lp::cuts::ProofTracer for ColumnRecorder {
    fn learned(&mut self, row: &vac_lp::cuts::LearnedConstraint<'_>) {
        let vars = row.terms.iter().map(|&(j, _)| j).collect();
        self.0.borrow_mut().events.push(Err(vars));
    }

    fn variable_added(&mut self, j: vac_lp::model::VarId) {
        self.0.borrow_mut().events.push(Ok(j));
    }
}

/// Solve a small model with `--slack-literals --cut-mode always`, check the
/// bound against the enumerated optimum and the proof with VeriPB, and return
/// the statistics.
fn solve_with_slack_literals(
    obj: &[i64],
    rows: &[(&[(usize, i64)], i64)],
) -> vac_lp::solver::SolveStats {
    let optimum = (0u32..1 << obj.len())
        .filter(|m| {
            let at = |j: usize| i64::from(m >> j & 1);
            rows.iter()
                .all(|(t, b)| t.iter().map(|&(j, a)| a * at(j)).sum::<i64>() >= *b)
        })
        .map(|m| {
            (0..obj.len())
                .map(|j| obj[j] * i64::from(m >> j & 1))
                .sum::<i64>()
        })
        .min()
        .expect("the model is feasible");
    let mut s = Solver::new();
    let x: Vec<_> = obj.iter().map(|&c| s.add_variable(c).unwrap()).collect();
    for (t, b) in rows {
        let row: Vec<_> = t.iter().map(|&(j, a)| (x[j], a)).collect();
        s.add_constraint(&row, *b, false).unwrap();
    }
    s.set_cut_mode(CutMode::Always);
    s.set_slack_literals(true);
    s.set_collect_certificate(true);
    s.solve();
    assert!(s.lower_bound() <= r(optimum), "below the optimum");
    let (opb, pbp, _) = write_proof(&s);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify the proof:\n{pbp}");
    }
    s.stats()
}

/// A reason that the division by the pivot's coefficient would stop
/// propagating, because of a slack term bounded by the literals of its own
/// row, has that term replaced by the slack's definition.
#[test]
fn slack_terms_are_expanded_and_proved() {
    let stats = solve_with_slack_literals(
        &[9, 9, 7, 1, 4],
        &[
            (&[(0, 6), (1, 2), (3, 6)], 7),
            (&[(0, 4), (1, 5), (2, 6)], 7),
        ],
    );
    assert!(stats.cut_slack_expansions >= 1, "a term is expanded");
}

/// The same, for a term whose bound a learned row pushed: it is cancelled
/// with that row, divided by the slack's coefficient.
#[test]
fn slack_terms_are_reduced_and_proved() {
    let stats = solve_with_slack_literals(
        &[9, 0, 9, 2, 8, 5],
        &[
            (&[(0, 2), (5, 3)], 2),
            (&[(1, -3), (2, -4), (4, 5), (5, 4)], -1),
            (&[(0, 4), (1, 3), (2, 4), (4, 6)], 8),
        ],
    );
    assert!(stats.cut_slack_reductions >= 1, "a term is reduced");
}

/// `--slack-literals`: a reason's term on a slack under a virtual bound,
/// which the division would lose, is replaced by a literal on the slack, a
/// column the solve adds with its two defining rows. The proof checks, and a
/// tracer hears of each column before any row that mentions it. Without the
/// option, nothing is added. (A random LP of `random_debug.py`; optimum 10.)
#[test]
fn slack_literals_are_added_proved_and_traced() {
    for literals in [false, true] {
        let announced = std::rc::Rc::new(std::cell::RefCell::new(Announced::default()));
        let mut s = Solver::new();
        let x: Vec<_> = [2, 3, 1, 8]
            .iter()
            .map(|&c| s.add_variable(c).unwrap())
            .collect();
        let row = |t: &[(usize, i64)]| -> Vec<_> { t.iter().map(|&(j, a)| (x[j], a)).collect() };
        s.add_constraint(&row(&[(1, 2), (2, -2), (3, 2), (0, -1)]), 1, true)
            .unwrap();
        s.add_constraint(&row(&[(0, 2), (2, 1), (1, 2), (3, -1)]), 0, false)
            .unwrap();
        s.add_constraint(&row(&[(3, 3), (2, 1), (0, 1)]), 2, false)
            .unwrap();
        s.add_constraint(&row(&[(3, 3), (2, 2), (0, 1), (1, 3)]), 2, false)
            .unwrap();
        s.add_constraint(&row(&[(1, -3), (3, -1), (2, -1)]), -4, false)
            .unwrap();
        s.set_cut_mode(CutMode::Always);
        s.set_slack_literals(literals);
        s.set_collect_certificate(true);
        s.connect_proof_tracer(Box::new(ColumnRecorder(announced.clone())));
        s.solve();
        assert!(s.lower_bound() <= r(10), "{literals}: below the optimum");
        let stats = s.stats();
        if !literals {
            assert_eq!(stats.columns_added, 0);
            assert_eq!(stats.cut_literal_substitutions, 0);
            continue;
        }
        assert!(stats.columns_added >= 1, "a literal is added");
        assert!(stats.cut_literal_substitutions >= 1, "a term is replaced");
        let (opb, pbp, _) = write_proof(&s);
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "veripb must verify the proof:\n{pbp}");
        }
        let mut known = x.len();
        let mut columns = 0;
        for event in &announced.borrow().events {
            match event {
                Ok(j) => {
                    assert_eq!(j.0 as usize, known, "columns are announced in order");
                    known += 1;
                    columns += 1;
                }
                Err(vars) => assert!(
                    vars.iter().all(|j| (j.0 as usize) < known),
                    "a row mentions only announced columns: {vars:?}"
                ),
            }
        }
        assert_eq!(columns, stats.columns_added);
    }
}

/// Editing a model row removes the learned rows, except the definitions of
/// columns on the other rows' slacks: those stay, and the column stays. A
/// column on the edited row's slack is retired: its definitions go, the
/// column stays, unused. The next solve's proof checks either way.
#[test]
fn editing_a_row_retires_only_the_columns_on_its_slack() {
    for mode in [CutMode::Retry, CutMode::Level, CutMode::Always] {
        let traced = std::rc::Rc::new(std::cell::RefCell::new(Traced::default()));
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        let c0 = s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        let c1 = s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.set_test_columns(4);
        s.set_collect_certificate(true);
        s.connect_proof_tracer(Box::new(Recorder(traced.clone())));
        s.solve();
        assert!(s.num_variables() > 2, "{mode:?}: a column is added");
        // A definition of a column on row 0's slack restates row 0's terms.
        let definitions: Vec<(vac_lp::model::ConstraintId, bool)> = traced
            .borrow()
            .learned
            .iter()
            .filter_map(|(id, lines)| {
                // A column's definition introduces `x3`, `x4`, …; a slack
                // bit's has a name of its own.
                let red = lines.iter().find(|l| {
                    l.starts_with("red ")
                        && l.rsplit_once(": x").is_some_and(|(_, w)| {
                            w.split_once(' ')
                                .and_then(|(k, _)| k.parse::<u32>().ok())
                                .is_some_and(|k| k >= 3)
                        })
                })?;
                Some((
                    *id,
                    red.starts_with("red +4 x1 +1 x2 ") || red.starts_with("red -4 x1 -1 x2 "),
                ))
            })
            .collect();
        assert!(
            definitions.iter().all(|&(_, on_row_0)| on_row_0),
            "{mode:?}: the hook defines columns on row 0's slack"
        );
        // Editing row 1 keeps them; editing row 0 retires them.
        for (edited, terms, rhs, retired) in [
            (c1, [(r_, -1), (q, -1)], -1, false),
            (c0, [(r_, 4), (q, 1)], 1, true),
        ] {
            let nv = s.num_variables();
            traced.borrow_mut().deleted.clear();
            s.modify_constraint(edited, &terms, rhs, false).unwrap();
            assert_eq!(s.num_variables(), nv, "{mode:?}: the columns stay");
            let deleted = traced.borrow().deleted.clone();
            for &(id, _) in &definitions {
                assert_eq!(
                    deleted.contains(&id),
                    retired,
                    "{mode:?}: definition {id:?} after editing {edited:?}"
                );
            }
            assert!(!deleted.is_empty(), "{mode:?}: the other learned rows go");
            s.solve();
            let (opb, pbp, _) = write_proof(&s);
            if let Some(ok) = run_veripb(&opb, &pbp) {
                assert!(ok, "{mode:?}: veripb must verify after the edit:\n{pbp}");
            }
        }
    }
}

/// A literal on the slack of a learned row goes with that row when a model
/// row is edited: its definition `a·x − t·ℓ ≥ b` still imposes the learned
/// row `a·x ≥ b`, which the edit may no longer imply. Here the edit relaxes
/// row 0 to nothing, and the next bound stays at most the new optimum.
#[test]
fn editing_a_row_retires_the_literals_on_learned_rows() {
    let objective = [9, 5, 7, 4, 0, 1, 8];
    let rows: [(&[(usize, i64)], i64); 3] = [
        (&[(0, 3), (3, 1), (4, 3), (5, 1), (6, 3)], 8),
        (&[(3, -2), (5, -1), (6, 2)], 0),
        (&[(0, -2), (2, -1), (6, 1)], -1),
    ];
    let mut s = Solver::new();
    let x: Vec<_> = objective
        .iter()
        .map(|&c| s.add_variable(c).unwrap())
        .collect();
    let terms = |t: &[(usize, i64)]| -> Vec<_> { t.iter().map(|&(j, a)| (x[j], a)).collect() };
    let ids: Vec<_> = rows
        .iter()
        .map(|&(t, b)| s.add_constraint(&terms(t), b, false).unwrap())
        .collect();
    s.set_cut_mode(CutMode::Always);
    s.set_slack_literals(true);
    s.set_collect_certificate(true);
    s.solve();
    let row = |s: &Solver, c: vac_lp::model::ConstraintId| {
        let mut t: Vec<_> = (0..s.constraint_num_terms(c))
            .map(|i| s.constraint_term(c, i))
            .collect();
        t.sort();
        (t, s.constraint_metadata(c).0)
    };
    // The definitions (A) `a·x − t·ℓ ≥ b` whose `a·x ≥ b` is a learned row.
    let learned = s.live_learned_rows();
    let on_learned: Vec<_> = learned
        .iter()
        .copied()
        .filter(|&c| {
            let (t, b) = row(&s, c);
            let Some(&(lit, _)) = t.iter().find(|&&(v, a)| v.0 as usize >= x.len() && a < 0) else {
                return false;
            };
            let rest: Vec<_> = t.into_iter().filter(|&(v, _)| v != lit).collect();
            learned
                .iter()
                .any(|&l| l != c && row(&s, l) == (rest.clone(), b))
        })
        .collect();
    assert!(
        !on_learned.is_empty(),
        "a literal is defined on a learned row's slack"
    );

    s.modify_constraint(ids[0], &terms(rows[0].0), 0, false)
        .unwrap();
    let live = s.live_learned_rows();
    for c in &on_learned {
        assert!(
            !live.contains(c),
            "definition {c:?} goes with its learned row"
        );
    }
    s.solve();
    let optimum = (0..1u32 << x.len())
        .filter(|&m| {
            rows.iter().enumerate().all(|(i, &(t, b))| {
                let b = if i == 0 { 0 } else { b };
                t.iter()
                    .filter(|&&(j, _)| m >> j & 1 == 1)
                    .map(|&(_, a)| a)
                    .sum::<i64>()
                    >= b
            })
        })
        .map(|m| {
            (0..x.len())
                .filter(|&j| m >> j & 1 == 1)
                .map(|j| objective[j])
                .sum::<i64>()
        })
        .min()
        .unwrap();
    assert!(
        s.lower_bound() <= r(optimum),
        "bound {} above the optimum {optimum} after the edit",
        s.lower_bound()
    );
    let (opb, pbp, _) = write_proof(&s);
    if let Some(ok) = run_veripb(&opb, &pbp) {
        assert!(ok, "veripb must verify after the edit:\n{pbp}");
    }
}

/// The literals on slacks stay across solves: a later solve reprices and
/// reuses them, and defines no second literal at a threshold of a slack that
/// has one. Each proof checks. (Found by `slack_literals_across_solves` in
/// `prooflog_fuzz.rs`, seed 1, with a registry made afresh for each solve:
/// the fourth solve defined again the literal the third had.)
#[test]
fn slack_literals_are_kept_across_solves() {
    let objective = [-1, 4, 5, 9, -1, -1, -1, 6];
    type Row = (&'static [(usize, i64)], i64);
    let rows: [Row; 5] = [
        (&[(0, 2), (2, -1), (6, -3), (7, 3)], 1),
        (&[(1, -3), (2, -3), (4, -3)], -1),
        (&[(0, 4), (1, 2), (2, -3), (4, -3)], 2),
        (&[(0, 2), (7, 3)], 3),
        (&[(0, -1), (5, 1)], -1),
    ];
    let mut s = Solver::new();
    let x: Vec<_> = objective
        .iter()
        .map(|&c| s.add_variable(c).unwrap())
        .collect();
    let terms = |t: &[(usize, i64)]| -> Vec<_> { t.iter().map(|&(j, a)| (x[j], a)).collect() };
    let ids: Vec<_> = rows
        .iter()
        .map(|&(t, b)| s.add_constraint(&terms(t), b, false).unwrap())
        .collect();
    s.set_cut_mode(CutMode::Always);
    s.set_slack_literals(true);
    // The scenario was found without minimization, which on it defines no
    // literal in the third solve.
    s.set_cut_minimize(vac_lp::cuts::ClauseMinimization::Off);
    s.set_collect_certificate(true);
    // The definitions (A) `a·x − t·ℓ ≥ b` of the live literals on the slacks
    // of model rows, as `(a, b, t)`: such a row followed by its (B), `−a·x +
    // u·ℓ ≥ b'` over the same `ℓ`. A learned row with one literal is not one.
    let shape = |s: &Solver, c| {
        let mut rest = Vec::new();
        let mut added = Vec::new();
        for i in 0..s.constraint_num_terms(c) {
            let (v, a) = s.constraint_term(c, i);
            if (v.0 as usize) < x.len() {
                rest.push((v, a));
            } else {
                added.push((v, a));
            }
        }
        rest.sort();
        match added[..] {
            [(l, a)] => Some((rest, l, a, s.constraint_metadata(c).0)),
            _ => None,
        }
    };
    let definitions = |s: &Solver| {
        let live = s.live_learned_rows();
        let mut found = Vec::new();
        for (k, &c) in live.iter().enumerate() {
            let Some((rest, l, a, b)) = shape(s, c) else {
                continue;
            };
            let Some(&next) = live.get(k + 1) else {
                continue;
            };
            if a >= 0 || next.0 != c.0 + 1 {
                continue;
            }
            let Some((other, m, u, _)) = shape(s, next) else {
                continue;
            };
            let negated: Vec<_> = rest.iter().map(|&(v, y)| (v, -y)).collect();
            if m == l && u > 0 && other == negated {
                found.push((rest, b, -a));
            }
        }
        found
    };
    let solve = |s: &mut Solver, step: &str| {
        s.solve();
        let mut found = definitions(s);
        let n = found.len();
        found.sort();
        found.dedup();
        assert_eq!(found.len(), n, "{step}: two literals at one threshold");
        let (opb, pbp, _) = write_proof(s);
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "{step}: veripb must verify:\n{pbp}");
        }
        n
    };
    solve(&mut s, "first solve");
    s.modify_constraint(ids[2], &terms(&[(0, -2), (1, 4), (2, 3), (7, 1)]), 2, false)
        .unwrap();
    solve(&mut s, "second solve");
    s.modify_constraint(
        ids[1],
        &terms(&[(1, 1), (2, 2), (3, 4), (5, 4), (7, -3)]),
        4,
        false,
    )
    .unwrap();
    assert_eq!(solve(&mut s, "third solve"), 1, "a literal is defined");
    s.add_constraint(&terms(&[(0, 3), (1, 3), (2, -2), (5, -2)]), 2, false)
        .unwrap();
    // It is reused, not defined again.
    assert_eq!(solve(&mut s, "fourth solve"), 1);
}

/// A logged solution after a learned row whose derivation defines a slack in
/// binary: the `soli` line also gives the slack's bits their values at the
/// solution, which propagating the formula does not fix, so VeriPB accepts it.
#[test]
fn a_logged_solution_assigns_the_slack_bits() {
    for mode in [CutMode::Retry, CutMode::Level, CutMode::Always] {
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.set_collect_certificate(true);
        s.solve();
        s.try_set_upper_bound_with_incumbent(r(2), &[r_]).unwrap();
        s.solve();
        let (opb, pbp, _) = write_proof(&s);
        assert!(pbp.contains("soli x1 ~x2 "), "{mode:?}:\n{pbp}");
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "{mode:?}: veripb must accept the solution:\n{pbp}");
        }
    }
}

/// A caller's row may not mention a column a solve added: the proof states
/// the caller's rows in the OPB and introduces the column's definition later,
/// by redundance, which a row over the column in the OPB would contradict.
/// `add_constraint` and `modify_constraint` reject it, and keep rejecting it
/// once the column is retired.
#[test]
fn a_row_over_an_added_column_is_rejected() {
    let mut s = Solver::new();
    let r_ = s.add_variable(2).unwrap();
    let q = s.add_variable(1).unwrap();
    let c0 = s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
    s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
    s.set_cut_mode(CutMode::Always);
    s.set_test_columns(2);
    s.solve();
    assert!(s.stats().columns_added > 0);
    let l = vac_lp::model::VarId(2);
    // Its two defining rows are reported as such (`--write-mip` keeps them in
    // the model, not among the cuts); no other learned row defines it.
    let defining = s
        .live_learned_rows()
        .into_iter()
        .filter(|&c| s.defined_column(c) == Some(l))
        .count();
    assert_eq!(defining, 2);
    assert_eq!(
        s.add_constraint(&[(l, 1)], 1, false),
        Err(MisuseError::AddedColumn { var: l })
    );
    assert_eq!(
        s.modify_constraint(c0, &[(r_, 4), (q, 1), (l, 1)], 1, false),
        Err(MisuseError::AddedColumn { var: l })
    );
    // Editing the column's source row retires it; it stays off limits.
    s.modify_constraint(c0, &[(r_, 3), (q, 1)], 1, false)
        .unwrap();
    assert!(
        s.live_learned_rows()
            .into_iter()
            .all(|c| s.defined_column(c).is_none())
    );
    assert_eq!(
        s.add_constraint(&[(q, 1), (l, 1)], 1, false),
        Err(MisuseError::AddedColumn { var: l })
    );
}

/// `columns_added` counts the columns of the last solve, as the other
/// statistics do, not every column solves have added.
#[test]
fn columns_added_counts_the_last_solve() {
    let mut s = Solver::new();
    let r_ = s.add_variable(2).unwrap();
    let q = s.add_variable(1).unwrap();
    s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
    s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
    s.set_cut_mode(CutMode::Always);
    s.set_test_columns(2);
    s.solve();
    assert!(s.stats().columns_added > 0);
    s.set_test_columns(0);
    s.solve();
    assert_eq!(s.stats().columns_added, 0);
}

/// An added column is a function of the other columns, so the solver sets
/// it in an incumbent, whatever the caller says of it: here 1, since `r = 1`
/// leaves row 0 a slack of 3, at least the threshold 2. The proof's `soli`
/// line then checks. The second solve adds more columns while the incumbent
/// is held, and extends it over them the same way.
#[test]
fn an_incumbent_is_extended_over_added_columns() {
    for mode in [CutMode::Retry, CutMode::Level, CutMode::Always] {
        let mut s = Solver::new();
        let r_ = s.add_variable(2).unwrap();
        let q = s.add_variable(1).unwrap();
        s.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        s.add_constraint(&[(r_, -1), (q, -1)], -1, false).unwrap();
        s.set_cut_mode(mode);
        s.set_test_columns(2);
        s.set_collect_certificate(true);
        s.solve();
        assert!(s.stats().columns_added > 0, "{mode:?}");
        // The caller leaves x3 at 0; its definition forces 1.
        s.try_set_upper_bound_with_incumbent(r(2), &[r_])
            .expect("the solver sets the column itself");
        s.solve();
        let (opb, pbp, _) = write_proof(&s);
        assert!(pbp.contains("soli x1 ~x2 x3 "), "{mode:?}:\n{pbp}");
        if let Some(ok) = run_veripb(&opb, &pbp) {
            assert!(ok, "{mode:?}: veripb must accept the solution:\n{pbp}");
        }
    }
}

/// A `Write` the test can read back after the solver has dropped its handle.
#[derive(Clone, Default)]
struct SharedBuf(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A random small model: `(objective, rows as (terms, rhs, equality), ub)`,
/// with an upper bound near the optimum so reduced-cost fixing runs.
type RandomModel = (Vec<i64>, Vec<(Vec<(usize, i64)>, i64, bool)>, i64);

fn random_model(seed: u64) -> RandomModel {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = |lo: i64, hi: i64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        lo + (x % (hi - lo + 1) as u64) as i64
    };
    let nv = next(4, 10) as usize;
    let obj: Vec<i64> = (0..nv).map(|_| next(-3, 8)).collect();
    let mut rows = Vec::new();
    for _ in 0..next(2, 7) {
        let mut terms = Vec::new();
        for j in 0..nv {
            if next(0, 2) == 0 {
                terms.push((j, [1, 1, 2, 3, -1][next(0, 4) as usize]));
            }
        }
        let hi: i64 = terms.iter().map(|&(_, a)| a.max(0)).sum();
        rows.push((terms, next(0, hi.max(1)), next(0, 6) == 0));
    }
    let ub = obj.iter().map(|&o| o.max(0)).sum::<i64>() / 2 + 1;
    (obj, rows, ub)
}

fn random_solver(model: &RandomModel, mode: CutMode) -> Solver {
    let (obj, rows, ub) = model;
    let mut s = Solver::new();
    let vars: Vec<_> = obj.iter().map(|&o| add_var(&mut s, o)).collect();
    for (terms, rhs, equality) in rows {
        let terms: Vec<_> = terms.iter().map(|&(j, a)| (vars[j], a)).collect();
        if !terms.is_empty() {
            s.add_constraint(&terms, *rhs, *equality).unwrap();
        }
    }
    s.set_upper_bound(r(*ub));
    s.set_cut_mode(mode);
    s
}

/// A proof streamed during the solve is a proof of the same bound, by the
/// same run, as one written from the stored certificate afterwards: the
/// stream changes neither the ticks nor the bound, and the checker accepts
/// both. It also refuses what the stored path refuses.
#[test]
fn streamed_proof_matches_the_stored_one() {
    let mut checked = 0;
    for seed in 1..=60u64 {
        let model = random_model(seed);
        let mode = [CutMode::Off, CutMode::Always, CutMode::Restart][seed as usize % 3];

        let mut stored = random_solver(&model, mode);
        stored.set_collect_certificate(true);
        stored.solve();
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        let stored_proof = stored.write_prooflog(&mut opb, &mut pbp);

        let mut streamed = random_solver(&model, mode);
        let mut streamed_opb = Vec::new();
        let streamed_pbp = SharedBuf::default();
        streamed
            .stream_proof(&mut streamed_opb, Box::new(streamed_pbp.clone()))
            .unwrap();
        streamed.solve();
        let streamed_proof = streamed.finish_proof();

        assert_eq!(
            stored.ticks_elapsed(),
            streamed.ticks_elapsed(),
            "seed {seed}"
        );
        assert_eq!(stored.lower_bound(), streamed.lower_bound(), "seed {seed}");
        match (stored_proof, streamed_proof) {
            (Ok(a), Ok(b)) => {
                assert_eq!(a.lower_bound, b.lower_bound, "seed {seed}");
                assert_eq!(a.infeasible, b.infeasible, "seed {seed}");
                let opb = String::from_utf8(streamed_opb).unwrap();
                let pbp = String::from_utf8(streamed_pbp.0.borrow().clone()).unwrap();
                if let Some(verified) = run_veripb(&opb, &pbp) {
                    assert!(verified, "seed {seed}: streamed proof rejected\n{pbp}");
                    checked += 1;
                }
            }
            (Err(_), Err(_)) => {}
            (a, b) => panic!("seed {seed}: stored {a:?}, streamed {b:?}"),
        }
    }
    eprintln!("{checked} streamed proofs checked");
}

/// The stream refuses a model edited after it started, and a second stream.
#[test]
fn streamed_proof_refuses_an_edited_model() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    let mut opb = Vec::new();
    s.stream_proof(&mut opb, Box::new(SharedBuf::default()))
        .unwrap();
    assert!(matches!(
        s.stream_proof(&mut opb, Box::new(SharedBuf::default())),
        Err(ProofLogError::StreamAfterSolve)
    ));
    s.solve();
    add_var(&mut s, 2);
    s.solve();
    assert!(matches!(
        s.finish_proof(),
        Err(ProofLogError::ModelEditedWhileStreaming)
    ));
    assert!(matches!(s.finish_proof(), Err(ProofLogError::NoStream)));
}
