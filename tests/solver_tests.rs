use vac_lp::cuts::CutMode;
use vac_lp::rational::{r, rat};
use vac_lp::solver::{FixingKind, IterPhase, IterationInfo, SolveResult, Solver};

fn add_var(solver: &mut Solver, objective: i64) -> vac_lp::model::VarId {
    let var = solver.add_variable(objective).unwrap();
    solver.add_constraint(&[(var, 1)], 0, false).unwrap();
    solver.add_constraint(&[(var, -1)], -1, false).unwrap();
    var
}

#[test]
fn variables_solve_with_the_implicit_unit_box() {
    let mut solver = Solver::new();
    let variable = solver.add_variable(1).unwrap();
    let lower = solver.add_constraint(&[(variable, 1)], 0, false).unwrap();
    assert_eq!(lower, vac_lp::model::ConstraintId(0));

    // Box rows are optional: the implicit [0, 1] domain always applies,
    // whether the caller passes neither, one, or both bound rows.
    assert_eq!(solver.solve(), SolveResult::VACConsistent);

    let upper = solver.add_constraint(&[(variable, -1)], -1, false).unwrap();
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    assert_eq!(solver.dual_multiplier(upper), r(0));
}

#[test]
fn box_rows_are_ignored_and_report_zero_dual() {
    let mut solver = Solver::new();
    let positive = solver.add_variable(2).unwrap();
    let positive_lower = solver.add_constraint(&[(positive, 1)], 0, false).unwrap();
    let positive_upper = solver.add_constraint(&[(positive, -1)], -1, false).unwrap();
    let negative = solver.add_variable(-3).unwrap();
    let negative_lower = solver.add_constraint(&[(negative, 1)], 0, false).unwrap();
    let negative_upper = solver.add_constraint(&[(negative, -1)], -1, false).unwrap();

    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    // Caller-passed box rows never become model rows: the bound-row column
    // price is reconstructed by the client from the row duals and the true
    // objective.
    assert_eq!(solver.dual_multiplier(positive_lower), r(0));
    assert_eq!(solver.dual_multiplier(positive_upper), r(0));
    assert_eq!(solver.dual_multiplier(negative_lower), r(0));
    assert_eq!(solver.dual_multiplier(negative_upper), r(0));

    // Client-side minimal completion: nothing is priced onto either column,
    // so the slack is the objective coefficient itself. Positive slack sits
    // on the lower row for free; negative slack pays on the upper row.
    let positive_slack = r(2);
    let negative_slack = r(-3);
    let reconstructed = positive_slack.min(r(0)) + negative_slack.min(r(0));
    assert_eq!(reconstructed, solver.lower_bound());
}

#[test]
fn ignored_box_rows_stay_inspectable_and_modifiable() {
    let mut solver = Solver::new();
    let x = solver.add_variable(1).unwrap();
    let y = solver.add_variable(1).unwrap();
    let box_row = solver.add_constraint(&[(x, 1)], 0, false).unwrap();
    let _real = solver.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();

    // The ignored row's public ID stays inspectable.
    assert_eq!(solver.constraint_metadata(box_row), (0, false));
    assert_eq!(solver.constraint_num_terms(box_row), 1);
    assert_eq!(solver.constraint_term(box_row, 0), (x, 1));

    // Modifying within the implied box updates the stored metadata only.
    solver
        .modify_constraint(box_row, &[(x, -1)], -1, false)
        .unwrap();
    assert_eq!(solver.constraint_metadata(box_row), (-1, false));
    assert_eq!(solver.constraint_term(box_row, 0), (x, -1));
    assert_eq!(solver.dual_multiplier(box_row), r(0));
    assert_eq!(solver.num_constraints(), 1);

    // Tightening past the box materializes it as an ordinary model row.
    solver
        .modify_constraint(box_row, &[(x, 1)], 1, false)
        .unwrap();
    assert_eq!(solver.num_constraints(), 2);
    assert_eq!(solver.constraint_metadata(box_row), (1, false));
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    assert_eq!(solver.lower_bound(), r(1));
}

// ── Basic API: worked example §2.9 ───────────────────────────────────────────

#[test]
fn worked_example_via_solver_api() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
    let _c0 = s
        .add_constraint(&[(x0, 1), (x1, 1), (x2, 1)], 1, false)
        .unwrap();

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
    let x = add_var(&mut s, 0);
    let _c0 = s.add_constraint(&[(x, -1)], -3, true).unwrap();
    s.set_signed_rc(x, r(-2)); // rc0=0, rc1=2

    let result = s.solve();
    assert!(
        matches!(result, SolveResult::Infeasible),
        "expected Infeasible, got {:?}",
        result
    );
}

#[test]
fn root_bound_propagation_runs_before_foic() {
    let mut s = Solver::new();
    let t0 = add_var(&mut s, 0);
    let d0 = add_var(&mut s, 0);
    let d1 = add_var(&mut s, 0);
    let t1 = add_var(&mut s, 1614);
    s.add_constraint(&[(d0, 1), (d1, 1)], 1, false).unwrap();
    s.add_constraint(&[(t0, -1), (t1, -1)], 0, false).unwrap();
    s.add_constraint(&[(t0, 1), (d0, -1)], 0, false).unwrap();
    s.add_constraint(&[(t1, 1), (d1, -1)], 0, true).unwrap();

    let result = s.solve();
    assert_eq!(result, SolveResult::Infeasible);
}

#[test]
fn bound_propagation_precedes_virtual_phase_after_foic() {
    let mut s = Solver::new();
    let t16 = add_var(&mut s, 1619);
    let t10 = add_var(&mut s, 1591);
    let d9 = add_var(&mut s, 0);
    let d10 = add_var(&mut s, 0);
    let d16 = add_var(&mut s, 0);
    let t9 = add_var(&mut s, 0);
    s.add_constraint(&[(d9, 1), (d10, 1), (d16, 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(t9, -1), (t10, -1)], 0, false).unwrap();
    s.add_constraint(&[(t9, 1), (d9, -1)], 0, false).unwrap();
    s.add_constraint(&[(d10, -1)], 0, false).unwrap();
    s.add_constraint(&[(t16, 1), (d16, -1)], 0, true).unwrap();
    s.set_upper_bound(r(100000000));

    let mut iters: Vec<IterationInfo> = Vec::new();
    let result = s.solve_verbose(|info| iters.push(info));

    assert_eq!(result, SolveResult::VACConsistent);
    assert!(
        !iters.iter().any(|i| i.phase == IterPhase::VacStep),
        "root bound propagation should prevent the bad VAC step"
    );
}

#[test]
fn initial_reduced_cost_fixing_runs_before_first_vac_pass() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 10);
    s.set_upper_bound(r(5));

    let result = s.solve();

    assert_eq!(result, SolveResult::VACConsistent);
    assert_eq!(s.fixed_literals(), &[(x, false)]);
}

#[test]
fn upper_bound_ceiling_includes_negative_objective_mass() {
    let mut s = Solver::new();
    let x_neg = add_var(&mut s, -7);
    let x_pos = add_var(&mut s, 20);
    s.set_upper_bound(r(10));

    let result = s.solve();

    assert_eq!(result, SolveResult::VACConsistent);
    assert_eq!(s.reduced_cost(x_neg, false), r(7));
    assert_eq!(s.reduced_cost(x_pos, true), r(17));
    let _ = (x_neg, x_pos);
}

// A negative objective coefficient is encoded as a non-negative unary cost on
// the complement literal (`−a·x = −a + a·x̄`); the constant `−a` must be folded
// back into the reported bound, which may then be negative. Here the LP minimum
// of `−3x + 2y` s.t. `x + y ≥ 1` (x,y ∈ [0,1]) is `−3` at x=1, y=0.
#[test]
fn negative_objective_coefficient_yields_negative_bound() {
    let mut s = Solver::new();
    let x = add_var(&mut s, -3);
    let y = add_var(&mut s, 2);
    s.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();

    let result = s.solve();

    assert_eq!(result, SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(-3));
}

// The §3.4 scan-skipping gate must never miss a reduced-cost fixing: after a
// ub solve, *no unfixed variable* may satisfy the fixing condition at the final
// δ_∅. (`reduced_cost(j,false)` = rc0(j) → fix-to-1 when δ_∅+rc0 ≥ ub;
// `reduced_cost(j,true)` = rc1(j) → fix-to-0 when δ_∅+rc1 ≥ ub.)
#[test]
fn rc_fix_gate_is_complete_after_ub_solve() {
    let mut s = Solver::new();
    let xs: Vec<_> = (0..8).map(|k| add_var(&mut s, 3 + k)).collect();
    // A few overlapping covering constraints to drive multi-step EPT + fixing.
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false)
        .unwrap();
    s.set_upper_bound(r(12));

    let result = s.solve();
    assert_eq!(result, SolveResult::VACConsistent);

    let ub = r(12);
    let lb = s.lower_bound();
    let fixed: std::collections::HashSet<_> = s.fixed_literals().iter().map(|&(j, _)| j).collect();
    for &j in &xs {
        if fixed.contains(&j) {
            continue;
        }
        assert!(
            lb + s.reduced_cost(j, false) < ub,
            "unfixed {j:?} would fix to 1 (δ_∅ {lb} + rc0 ≥ {ub}): gate skipped a fixing",
        );
        assert!(
            lb + s.reduced_cost(j, true) < ub,
            "unfixed {j:?} would fix to 0 (δ_∅ {lb} + rc1 ≥ {ub}): gate skipped a fixing",
        );
    }
}

// With dual verification enabled, a ub solve that rc-fixes variables drives the
// termination certificate verifier (`verify_rc_fix_certificate`), which panics
// on any fixing it cannot re-prove from that fixing's own stored dual
// multipliers. A clean solve therefore certifies every rc-fixing.
#[test]
fn rc_fix_certificate_validates_under_verification() {
    let mut s = Solver::new();
    let xs: Vec<_> = (0..8).map(|k| add_var(&mut s, 3 + k)).collect();
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false)
        .unwrap();
    // ub above the LP optimum: fixings are then carried by the reduced costs
    // (δ_∅ < ub), not by the bound alone — the non-degenerate certificate regime.
    s.set_upper_bound(r(21));
    s.set_verify_dual_each_iteration(true);

    let result = s.solve();

    assert_eq!(result, SolveResult::VACConsistent);
    assert!(
        !s.fixed_literals().is_empty(),
        "expected rc-fixings so the certificate path is exercised",
    );
}

// `4·x0 >= 1` BC-forces x0 = 1 in the root closure. Its reduced cost is banked
// on the materialized `x0 >= 1` row before F∅IC; the complete dual identity
// therefore remains exact while F∅IC folds x0 out of its working rows. The
// independent covering row adds one more, reaching the integer optimum 11.
#[cfg(not(feature = "dyadic"))]
#[test]
fn closure_banking_uses_materialized_unit_before_foic() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 10);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
    s.add_constraint(&[(x0, 4)], 1, false).unwrap();
    s.add_constraint(&[(x1, 1), (x2, 1)], 1, false).unwrap();

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(11));
}

// Certificate collection is exposed independently of verification: enabling it
// (without per-iteration verify) populates `certificate_groups()`. The groups
// partition `fixed_literals` in order, each carries one multiplier per
// constraint, and the per-group prefix markers are a running prefix sum.
#[test]
fn certificate_collection_exposes_groups() {
    let mut s = Solver::new();
    let xs: Vec<_> = (0..8).map(|k| add_var(&mut s, 3 + k)).collect();
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false)
        .unwrap();
    s.set_upper_bound(r(21));
    s.set_collect_certificate(true); // collection only — no per-iteration verify

    let result = s.solve();
    assert_eq!(result, SolveResult::VACConsistent);

    let groups = s.certificate_groups();
    assert!(!groups.is_empty(), "expected collected certificate groups");

    // Groups partition fixed_literals in solve order.
    let cert_fixings: Vec<_> = groups
        .iter()
        .flat_map(|g| g.fixings().iter().copied())
        .collect();
    assert_eq!(cert_fixings.as_slice(), s.fixed_literals());

    // Each group: one multiplier per constraint (uniform), and prefix_len is the
    // running prefix sum of fixings.
    let width = groups[0].num_multipliers();
    assert!(width > 0);
    let mut running = 0usize;
    for g in groups {
        assert_eq!(g.num_multipliers(), width);
        assert_eq!(g.prefix_len(), running);
        running += g.fixings().len();
    }
}

#[test]
fn certificate_groups_expose_decomposition_chain_multipliers() {
    let mut s = Solver::new();
    let xs: Vec<_> = (0..8).map(|k| add_var(&mut s, 3 + k)).collect();
    let decomposed = s
        .add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false)
        .unwrap();
    s.decompose_slack(decomposed, 2).unwrap();
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false)
        .unwrap();
    s.set_upper_bound(r(21));
    s.set_collect_certificate(true);

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.decomposition_num_chain_constraints(decomposed), 1);
    assert!(!s.certificate_groups().is_empty());
    for group in 0..s.certificate_groups().len() {
        assert!(
            s.certificate_group_decomposition_chain_multiplier(group, decomposed, 0,)
                .is_some()
        );
    }
    assert!(
        s.certificate_group_decomposition_chain_multiplier(0, decomposed, 1,)
            .is_none()
    );
}

// ── Permanent constraint fold behind the wall (§2.2) ──────────────────────────

// The fold rewrites a *working* copy of the matrix (below-wall-fixed vars folded
// out) that the propagation gather reads, while CA/EPT keep the original. It must
// be bit-identical: solving with aggressive folding (`fold_min = 1`, so every
// closure growth refolds) must produce the exact same lower bound *and* the exact
// same reduced-cost fixings as solving with folding disabled (`fold_min = MAX`).
// This is the only automated coverage of the ub / rc-fixing path the fold targets
// (the regression suite runs with no upper bound). Debug builds additionally run
// the per-pass `assert_consistent` shadow check against the folded matrix.
#[test]
fn fold_behind_wall_is_bit_identical_to_no_fold() {
    // A chain of overlapping cover constraints with a tight upper bound, so
    // reduced-cost fixing + BC-forcing build a non-empty crisp closure that the
    // fold actually rewrites (verified: `fold_min = 1` exercises the refold path).
    fn build() -> Solver {
        let mut s = Solver::new();
        let xs: Vec<_> = (0..8).map(|k| add_var(&mut s, 3 + k)).collect();
        s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false)
            .unwrap();
        s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false)
            .unwrap();
        s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false)
            .unwrap();
        s.set_upper_bound(r(21));
        s.set_collect_certificate(true);
        s
    }

    let solve_with = |fold_min: usize| {
        let mut s = build();
        s.set_fold_min(fold_min);
        let result = s.solve();
        let fixings: Vec<_> = s
            .certificate_groups()
            .iter()
            .flat_map(|g| g.fixings().iter().copied())
            .collect();
        (result, s.lower_bound(), fixings)
    };

    let (folded_result, folded_bound, folded_fixings) = solve_with(1);
    let (plain_result, plain_bound, plain_fixings) = solve_with(usize::MAX);

    assert_eq!(folded_result, plain_result, "stop reason must match");
    assert_eq!(
        folded_bound, plain_bound,
        "fold must not change the lower bound",
    );
    assert_eq!(
        folded_fixings, plain_fixings,
        "fold must not change the rc-fixings (set or order)",
    );
    // Sanity: the upper bound really did drive fixings, so the fold path was
    // genuinely exercised rather than trivially degenerate.
    assert!(
        !plain_fixings.is_empty(),
        "test instance did not force any rc-fixing; fold path not exercised",
    );
}

// ── Incremental: add constraint, solve again, bound non-decreasing ────────────

#[test]
fn incremental_bound_nondecreasing() {
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
    let _c0 = s.add_constraint(&[(x[0], 1)], 1, false).unwrap();

    s.solve();
    let bound1 = s.lower_bound();

    // Add another independent constraint.
    let _c1 = s.add_constraint(&[(x[1], 1)], 1, false).unwrap();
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
    let x = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    assert_eq!(s.ticks_elapsed(), 0);
    s.solve();
    assert!(s.ticks_elapsed() > 0);
}

// ── Budget: BudgetExhausted when budget is 0 ─────────────────────────────────

#[test]
fn budget_exhausted_with_zero_budget() {
    let mut s = Solver::with_budget(0);
    let x = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    let result = s.solve();
    assert!(
        matches!(result, SolveResult::BudgetExhausted),
        "expected BudgetExhausted, got {:?}",
        result
    );
}

#[test]
fn budget_exit_preserves_bound_consistency_events() {
    let mut s = Solver::with_budget(0);
    let x = add_var(&mut s, 10);
    let _y = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    s.set_collect_certificate(true);

    assert_eq!(s.solve(), SolveResult::BudgetExhausted);
    assert_eq!(s.bc_forced_literals(), &[(x, true, 0)]);
    assert!(s.fixing_events().iter().any(|event| {
        event.var == x && event.value && event.kind == FixingKind::BoundConsistency
    }));
}

#[test]
fn adding_negative_variable_after_reduced_cost_fixing_is_rejected() {
    let mut s = Solver::new();
    let _x = add_var(&mut s, 5);
    s.set_upper_bound(r(3));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(!s.fixed_literals().is_empty());

    // The retained fixing certificate assumes non-negative later columns, so a
    // negative-objective addition is reported rather than silently accepted.
    let next = vac_lp::model::VarId(s.num_variables() as u32);
    assert_eq!(
        s.add_variable(-10),
        Err(vac_lp::solver::MisuseError::NegativeObjectiveAfterFixing { var: next })
    );
}

#[test]
fn adding_nonnegative_variable_after_reduced_cost_fixing_is_supported() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 5);
    s.set_upper_bound(r(3));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.fixed_literals(), &[(x, false)]);

    let y = add_var(&mut s, 0);
    s.add_constraint(&[(y, 1)], 1, false).unwrap();

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.fixed_literals(), &[(x, false)]);
    assert_eq!(s.crisp_closure()[y.0 as usize], Some(true));
}

// ── Two constraints, two variables ────────────────────────────────────────────

#[test]
fn two_constraints_two_vars() {
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
    s.add_constraint(&[(x[0], 1)], 1, false).unwrap();
    s.add_constraint(&[(x[1], 1)], 1, false).unwrap();
    s.solve();
    assert_eq!(s.lower_bound(), r(2));
}

// ── Fractional lower bound ────────────────────────────────────────────────────

#[test]
fn fractional_lower_bound() {
    // 2x0+2x1>=1. F∅IC: k=1/2. bound=1/2.
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
    s.add_constraint(&[(x[0], 2), (x[1], 2)], 1, false).unwrap();
    s.solve();
    assert_eq!(s.lower_bound(), rat(1, 2));
}

// ── decompose_slack basic check ───────────────────────────────────────────────

#[test]
fn decompose_slack_creates_vars_and_constraints() {
    // C: x0+x1>=1. max_slack = 1+1-1 = 1. Decompose with n=2.
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
    let c0 = s.add_constraint(&[(x[0], 1), (x[1], 1)], 1, false).unwrap();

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
    let x = add_var(&mut s, 1);
    let c0 = s.add_constraint(&[(x, 3)], 2, false).unwrap();

    let result = s.decompose_slack(c0, 0); // n=0 < max_slack=1
    assert!(result.is_err(), "should fail with n < max_slack");
}

// ── modify_constraint: warm start when dual stays feasible ───────────────────

#[test]
fn modify_constraint_warm_start() {
    // C0: x0>=1 → bound=1. Modify to x0>=0. Dual should stay valid (≥ feasible).
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    let c0 = s.add_constraint(&[(x, 1)], 1, false).unwrap();
    s.solve();
    let bound_before = s.lower_bound();

    s.modify_constraint(c0, &[(x, 1)], 0, false).unwrap();
    s.solve();
    let bound_after = s.lower_bound();

    // Relaxing constraint allows bound to stay same or increase
    assert!(
        bound_after >= r(0),
        "bound should be non-negative after relax"
    );
    let _ = bound_before;
}

#[test]
fn modify_constraint_revalidates_warm_start_before_initial_rc_fixing() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 10);
    let c0 = s.add_constraint(&[(x, 1)], 1, false).unwrap();

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(10));

    s.modify_constraint(c0, &[(x, -1)], 0, false).unwrap();
    s.set_upper_bound(r(5));

    let result = s.solve();

    assert_eq!(result, SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(0));
    assert_eq!(s.fixed_literals(), &[(x, false)]);
}

// The modified row forces the Boolean variable to one. A complete root closure
// now terminates at the integer optimum instead of retaining the fractional LP
// bound reached by a fresh F∅IC run.
#[cfg(not(feature = "dyadic"))]
#[test]
fn modify_constraint_complete_closure_reaches_integer_optimum() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 10);
    let c0 = s.add_constraint(&[(x, 1)], 1, false).unwrap();
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    s.modify_constraint(c0, &[(x, 4)], 1, false).unwrap();
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    let mut fresh = Solver::new();
    let x_fresh = add_var(&mut fresh, 10);
    fresh.add_constraint(&[(x_fresh, 4)], 1, false).unwrap();
    assert_eq!(fresh.solve(), SolveResult::VACConsistent);

    assert_eq!(s.lower_bound(), r(10));
    assert_eq!(s.lower_bound(), fresh.lower_bound());
}

#[test]
fn warm_start_revalidation_overflow_falls_back_to_cold_solve() {
    let big = i64::MAX / 4;

    let mut s = Solver::new();
    let x = add_var(&mut s, big);
    let c0 = s.add_constraint(&[(x, 1)], 1, false).unwrap();
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    s.modify_constraint(c0, &[(x, 5)], 1, false).unwrap();
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    let mut fresh = Solver::new();
    let x_fresh = add_var(&mut fresh, big);
    fresh.add_constraint(&[(x_fresh, 5)], 1, false).unwrap();
    assert_eq!(fresh.solve(), SolveResult::VACConsistent);

    assert_eq!(s.lower_bound(), fresh.lower_bound());
}

// ── solve_verbose reports per-theta-pass progress ─────────────────────────────

#[test]
fn solve_verbose_reports_iterations() {
    // Use obj=[1,2]: after F∅IC x0 absorbs the constraint, leaving rc1(x1)=1>0,
    // so initial_theta=1 and the VAC loop body executes at least once.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 2);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();

    let mut iters: Vec<IterationInfo> = Vec::new();
    let result = s.solve_verbose(|info| iters.push(info));

    assert_eq!(result, SolveResult::VACConsistent);
    assert!(!iters.is_empty(), "should report at least one iteration");
    // Bounds are non-decreasing across iterations.
    for w in iters.windows(2) {
        assert!(w[1].bound >= w[0].bound, "bounds must be non-decreasing");
    }
    // Ticks are strictly increasing (each iteration does work).
    for w in iters.windows(2) {
        assert!(w[1].ticks > w[0].ticks, "ticks must increase");
    }
    // Final bound is 1.
    assert_eq!(iters.last().unwrap().bound, r(1));
}

#[test]
fn solve_verbose_reports_foic_iterations() {
    // Same instance: F∅IC does real work (tightens bound from 0 to 1),
    // so at least one F∅IC iteration must be reported.
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 2);
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();

    let mut iters: Vec<IterationInfo> = Vec::new();
    s.solve_verbose(|info| iters.push(info));

    let foic_count = iters.iter().filter(|i| i.phase == IterPhase::Foic).count();
    assert!(foic_count >= 1, "should report at least one F∅IC iteration");

    // All F∅IC iterations precede all VAC iterations.
    let first_vac = iters.iter().position(|i| i.phase == IterPhase::Vac);
    let last_foic = iters.iter().rposition(|i| i.phase == IterPhase::Foic);
    if let (Some(fv), Some(lf)) = (first_vac, last_foic) {
        assert!(lf < fv, "F∅IC iterations must precede VAC iterations");
    }
}

// ── Exported certificates price client box rows like any other row ───────────

// vac-lp works with reduced costs internally, but its exported certificates
// must look like a traditional LP solver's: one dual multiplier per client
// row — box rows included — with zero dual slack on every column,
//
//     Σ_i y_i·A_ij + y_lb_j − y_ub_j + (crisp unit-row fold) = c_j ,
//
// so a client can reconstruct the reported bound from the exported
// multipliers alone, with no access to internal reduced-cost state.
//
// Shared scenario: min 3·x0 + 5·x1 s.t. x0 + x1 >= 1, ub = 4. The initial
// vertex (x0 = 1, bound 3) has rc(x1) = 2 and 3 + 2 > 4, so x1 is rc-fixed
// false and bound consistency then forces x0 true; the final bound is 3.

struct BoxColumn {
    var: vac_lp::model::VarId,
    objective: i64,
    lower: vac_lp::model::ConstraintId,
    upper: vac_lp::model::ConstraintId,
}

fn add_box_column(s: &mut Solver, objective: i64) -> BoxColumn {
    let var = s.add_variable(objective).unwrap();
    let lower = s.add_constraint(&[(var, 1)], 0, false).unwrap();
    let upper = s.add_constraint(&[(var, -1)], -1, false).unwrap();
    BoxColumn {
        var,
        objective,
        lower,
        upper,
    }
}

fn box_pricing_scenario() -> (Solver, vac_lp::model::ConstraintId, [BoxColumn; 2]) {
    let mut s = Solver::new();
    let x0 = add_box_column(&mut s, 3);
    let x1 = add_box_column(&mut s, 5);
    let core = s
        .add_constraint(&[(x0.var, 1), (x1.var, 1)], 1, false)
        .unwrap();
    s.set_upper_bound(r(4));
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(3));
    assert_eq!(s.fixed_literals(), &[(x1.var, false)]);
    (s, core, [x0, x1])
}

#[test]
fn client_completion_reconstructs_the_final_bound() {
    let (s, core, columns) = box_pricing_scenario();

    // Row duals and crisp unit-row folds are the whole export; the residual
    // column price stays with the client. Complete it minimally per column
    // (positive slack sits on the lower box row for free, negative slack
    // pays on the upper row) and the reported bound falls out exactly.
    let mut reconstructed = r(0);
    // Σ y_i·b_i over the core row (b = 1), the box rows (their genuine slack
    // duals, b = 0 and −1), and the crisp unit rows (b = 1 for a true fix,
    // 0 for a false fix).
    reconstructed += s.dual_multiplier(core);
    for column in &columns {
        reconstructed -= s.dual_multiplier(column.upper);
        if s.crisp_closure()[column.var.0 as usize] == Some(true) {
            reconstructed += s.fold_unit_multiplier(column.var).unwrap_or(r(0));
        }
    }
    for column in &columns {
        let unit = match s.crisp_closure()[column.var.0 as usize] {
            Some(true) => s.fold_unit_multiplier(column.var).unwrap_or(r(0)),
            Some(false) => -s.fold_unit_multiplier(column.var).unwrap_or(r(0)),
            None => r(0),
        };
        let priced = s.dual_multiplier(core) + s.dual_multiplier(column.lower)
            - s.dual_multiplier(column.upper)
            + unit;
        let slack = r(column.objective) - priced;
        reconstructed += slack.min(r(0));
    }
    assert_eq!(reconstructed, s.lower_bound());
}

#[test]
fn fixing_certificate_groups_justify_fixings_via_column_slack() {
    let (s, core, columns) = box_pricing_scenario();

    let num_groups = s.certificate_groups().len();
    assert!(num_groups > 0, "expected collected certificate groups");

    // Each fixing group is a complete dual certificate in its own right: its
    // bound (reconstructed with minimal client-side completion) plus the
    // fixed column's positive slack must reach the incumbent upper bound —
    // that is what justifies fixing the variable to false.
    for (group_index, group) in s.certificate_groups().iter().enumerate() {
        let multiplier = |id| {
            s.certificate_group_multiplier(group_index, id)
                .unwrap_or(r(0))
        };
        let mut bound = multiplier(core);
        for column in &columns {
            bound -= multiplier(column.upper);
            if s.certificate_group_crisp_value(group_index, column.var) == Some(true) {
                bound += s
                    .certificate_group_unit_multiplier(group_index, column.var)
                    .unwrap_or(r(0));
            }
        }
        let slack_of = |column: &BoxColumn| {
            let unit = match s.certificate_group_crisp_value(group_index, column.var) {
                Some(true) => s
                    .certificate_group_unit_multiplier(group_index, column.var)
                    .unwrap_or(r(0)),
                Some(false) => -s
                    .certificate_group_unit_multiplier(group_index, column.var)
                    .unwrap_or(r(0)),
                None => r(0),
            };
            r(column.objective)
                - (multiplier(core) + multiplier(column.lower) - multiplier(column.upper) + unit)
        };
        for column in &columns {
            bound += slack_of(column).min(r(0));
        }
        for &(var, value) in group.fixings() {
            assert!(!value, "scenario only fixes to false");
            let column = columns
                .iter()
                .find(|column| column.var == var)
                .expect("fixing refers to a scenario column");
            assert!(
                bound + slack_of(column) >= r(4),
                "group {group_index}: bound {:?} + slack {:?} must reach the upper bound",
                bound,
                slack_of(column)
            );
        }
    }
}

#[test]
fn public_row_inspection_remains_aligned_after_a_derived_unit_row() {
    let (mut solver, _core, columns) = box_pricing_scenario();
    let event = solver
        .fixing_events()
        .first()
        .copied()
        .expect("scenario must produce a derived unit row");

    let later = solver
        .add_constraint(&[(columns[0].var, 2)], 1, true)
        .unwrap();

    assert_ne!(later.0 as usize, solver.num_constraints() - 1);
    assert_eq!(solver.constraint_id(solver.num_constraints() - 1), later);
    assert_eq!(solver.constraint_metadata(event.unit_row), (0, false));
    assert_eq!(solver.constraint_num_terms(event.unit_row), 1);
    assert_eq!(solver.constraint_term(event.unit_row, 0), (event.var, -1));
    assert_eq!(solver.constraint_metadata(later), (1, true));
    assert_eq!(solver.constraint_num_terms(later), 1);
    assert_eq!(solver.constraint_term(later, 0), (columns[0].var, 2));

    // Both accessors consume exactly the same public IDs even though `later`
    // maps past the derived row to a different internal matrix index.
    let _ = solver.dual_multiplier(event.unit_row);
    let _ = solver.dual_multiplier(later);
}

// ── Huge weights stay representable across the export interface ─────────────

// Regression test for the MSE22/23 crash: with objective coefficients near
// 5·10^16, the objective-ceiling clamp leaves a residual `c_j − effective c_j`
// of the same magnitude, and the *combined* box-row adjustment
// `(c_j − effective c_j) − rc[j]` needs a numerator of ~2.75·10^19 once the
// reduced cost carries a dyadic denominator (exact values observed on
// MSE22Unique/86db83ff…wcnf, column 175: 42196596023005721·512 +
// 5898330730165197995 = 27502987893944127147 > i64::MAX, odd, so nothing
// cancels against the denominator 512) — unrepresentable in `Ratio<i64>`.
// The solver therefore no longer combines the two terms: box rows export
// only their genuine slack dual, and the client reconstructs the residual
// column price in wide arithmetic on its side of the interface. Each
// exported piece fits `Ratio<i64>` by construction.
#[test]
fn huge_weight_columns_export_without_box_pricing() {
    let mut s = Solver::new();
    let x = s.add_variable(53716773230359624).unwrap();
    let lower = s.add_constraint(&[(x, 1)], 0, false).unwrap();
    let upper = s.add_constraint(&[(x, -1)], -1, false).unwrap();
    // Incumbent upper bound clamps the effective objective coefficient to
    // floor(ub) = 11520177207353903, leaving residual 42196596023005721.
    s.set_upper_bound(r(11520177207353903));
    // Signed reduced cost observed at the end of solve() on the crashing
    // instance. Under the retired export this combination panicked inside
    // the box-adjustment refresh.
    s.set_signed_rc(x, rat(-5898330730165197995, 512));

    assert_eq!(s.dual_multiplier(lower), r(0));
    assert_eq!(s.dual_multiplier(upper), r(0));
}

#[test]
fn infeasible_root_closure_reports_the_literals_it_derived() {
    // A bound-consistency conflict on the first closure build is an early exit,
    // and every exit exports the crisp closure. The literals propagated ahead of
    // the conflict are the stopping state the certificate log already records,
    // so the closure must report them rather than an all-`None` vector claiming
    // nothing was forced.
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    let y = add_var(&mut s, 1);
    s.set_collect_certificate(true);
    // `x >= 1` forces x = 1; `-x >= 0` then conflicts with it.
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    s.add_constraint(&[(x, -1)], 0, false).unwrap();
    s.add_constraint(&[(y, 1), (x, 1)], 1, false).unwrap();

    assert_eq!(s.solve(), SolveResult::Infeasible);
    assert_eq!(s.crisp_closure()[x.0 as usize], Some(true));
}

// ── API-misuse reporting ─────────────────────────────────────────────────────

use vac_lp::model::{ConstraintId, VarId};
use vac_lp::solver::MisuseError;

#[test]
fn add_constraint_rejects_a_repeated_variable() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    // The same column twice would occupy two independent sparse entries.
    assert_eq!(
        s.add_constraint(&[(x, 1), (x, 1)], 1, false),
        Err(MisuseError::RepeatedTerm {
            constraint: None,
            var: x,
        })
    );
}

#[test]
fn add_constraint_rejects_an_unknown_variable() {
    let mut s = Solver::new();
    add_var(&mut s, 1);
    let ghost = VarId(7);
    assert_eq!(
        s.add_constraint(&[(ghost, 1)], 1, false),
        Err(MisuseError::UnknownVariable { var: ghost })
    );
}

#[test]
fn modify_constraint_rejects_an_unknown_constraint() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    let ghost = ConstraintId(99);
    assert_eq!(
        s.modify_constraint(ghost, &[(x, 1)], 1, false),
        Err(MisuseError::UnknownConstraint { constraint: ghost })
    );
}

#[test]
fn decompose_slack_rejects_an_equality_row() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
    let y = add_var(&mut s, 1);
    let eq = s.add_constraint(&[(x, 1), (y, 1)], 1, true).unwrap();
    assert!(matches!(
        s.decompose_slack(eq, 2),
        Err(MisuseError::RowNotDecomposable { constraint, .. }) if constraint == eq
    ));
}

#[test]
fn try_set_upper_bound_rejects_a_relaxation() {
    let mut s = Solver::new();
    add_var(&mut s, 1);
    s.try_set_upper_bound(r(1)).unwrap();
    assert!(matches!(
        s.try_set_upper_bound(r(5)),
        Err(MisuseError::UpperBoundNotTightened { .. })
    ));
}

#[test]
fn valid_builder_calls_return_ok() {
    let mut s = Solver::new();
    let x = s.add_variable(1).unwrap();
    let c = s.add_constraint(&[(x, 1)], 1, false);
    assert!(c.is_ok());
    assert!(s.modify_constraint(c.unwrap(), &[(x, 1)], 0, false).is_ok());
}

/// `Σ_{j<12} x_j = 3` with `x_0 + … + x_4 ≥ 3` nested in it imply
/// `x_5 + … + x_11 ≤ 0`, which `x_10 + x_11 ≥ 1` contradicts. No single row
/// propagates anything, so only the derived row refutes the model.
#[test]
fn a_row_derived_from_nested_supports_refutes_the_model() {
    let solve = |nested: bool| {
        let mut s = Solver::new();
        let costs = [1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 1, 1];
        let xs: Vec<_> = costs.iter().map(|&c| s.add_variable(c).unwrap()).collect();
        let all: Vec<_> = xs.iter().map(|&x| (x, 1)).collect();
        s.add_constraint(&all, 3, true).unwrap();
        s.add_constraint(&all[..5], 3, false).unwrap();
        s.add_constraint(&all[10..], 1, false).unwrap();
        if !nested {
            s.set_nested_rows(None);
        }
        let result = s.solve();
        (result, s.stats().nested)
    };
    let (result, stats) = solve(true);
    assert_eq!(result, SolveResult::Infeasible);
    assert_eq!((stats.pairs, stats.conflicts), (2, 1));
    assert_eq!(solve(false).0, SolveResult::VACConsistent);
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

/// `min 2r + q` over `4r + q ≥ 1` and `r + q ≤ 1`: the LP optimum is 1/2 at
/// `r = 1/4`, the integer optimum 1 at `q = 1`. Once `q = 0` is seeded, the
/// `≥` side of the first row forces `r = 1` and its `≤` side fails: an integer
/// conflict, with no LP direction. Learning `r + q ≥ 1` (the row divided by 4,
/// rounded up) closes the gap. Its derivation rounds, so it is learned with
/// linear cuts off too.
#[test]
fn learned_cut_passes_the_lp_optimum() {
    let build = |mode: CutMode, linear: bool| {
        let mut solver = Solver::new();
        let r_ = solver.add_variable(2).unwrap();
        let q = solver.add_variable(1).unwrap();
        solver.add_constraint(&[(r_, 4), (q, 1)], 1, false).unwrap();
        solver
            .add_constraint(&[(r_, -1), (q, -1)], -1, false)
            .unwrap();
        solver.set_cut_mode(mode);
        solver.set_learn_linear_cuts(linear);
        solver
    };
    let mut plain = build(CutMode::Off, true);
    assert_eq!(plain.solve(), SolveResult::VACConsistent);
    assert!(plain.lower_bound() < r(1));
    assert_eq!(plain.num_learned_rows(), 0);

    for mode in [
        CutMode::Restart,
        CutMode::Retry,
        CutMode::Level,
        CutMode::Always,
    ] {
        for linear in [true, false] {
            let mut learning = build(mode, linear);
            let case = format!("{mode:?}, linear {linear}");
            assert_eq!(learning.solve(), SolveResult::VACConsistent, "{case}");
            assert_eq!(learning.lower_bound(), learned_row_bound(), "{case}");
            assert_eq!(learning.num_learned_rows(), 1, "{case}");
            assert_eq!(learning.stats().learned_rows, 1, "{case}");
        }
    }
}

/// The same problem with `3r + q ≥ 1`, whose LP optimum 2/3 is not dyadic.
/// Under the interior step rule the dyadic backend stopped at 7/9 in
/// `--cut-mode restart` (F∅IC took the midpoint 1/6 of a flat optimum on the
/// learned row and left no improving direction); the near rule reaches 1 in
/// every mode, on both backends.
#[test]
fn learned_cut_non_dyadic_lp_optimum() {
    for mode in [
        CutMode::Restart,
        CutMode::Retry,
        CutMode::Level,
        CutMode::Always,
    ] {
        let mut solver = Solver::new();
        let r_ = solver.add_variable(2).unwrap();
        let q = solver.add_variable(1).unwrap();
        solver.add_constraint(&[(r_, 3), (q, 1)], 1, false).unwrap();
        solver
            .add_constraint(&[(r_, -1), (q, -1)], -1, false)
            .unwrap();
        solver.set_cut_mode(mode);
        assert_eq!(solver.solve(), SolveResult::VACConsistent, "{mode:?}");
        assert_eq!(solver.lower_bound(), r(1), "{mode:?}");
    }
}

#[test]
fn converged_closure_includes_rc_fixings_after_the_last_pass() {
    // Weekly soak, seed 627286 (fixture
    // `prooflog-rejected-rc-fix-after-last-pass.ndjson`). Under the ascending
    // queue order the second solve rc-fixes x0 = 1 after its last propagation
    // pass and then converges. The convergence exit exported the closure without
    // that fixing, so the proof emitter priced x0 on `x0 >= 0` instead of its
    // derived unit and proved one less than the reported bound. The default
    // queue order no longer reaches this state, so the test pins the old one.
    let mut s = Solver::new();
    s.set_queue_seed(None);
    s.set_queue_vary_on_stall(false);
    s.set_collect_certificate(true);
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 256);
    let c0 = s.add_constraint(&[(x0, 19)], -4096, true).unwrap();
    s.modify_constraint(c0, &[(x0, 2), (x1, 2)], 1, false)
        .unwrap();
    let x2 = add_var(&mut s, 0);
    let (order, excess) = s.decompose_slack(c0, 3).unwrap();
    let c2 = s.add_constraint(&[(order[1], 0)], -1, false).unwrap();
    s.add_constraint(&[(order[0], 3), (x2, 0), (excess[1], 8)], 3, false)
        .unwrap();
    s.modify_constraint(c2, &[(x2, 1), (x0, -1), (x1, -2), (order[1], -1)], -2, true)
        .unwrap();
    s.solve();
    s.try_set_upper_bound_with_incumbent(r(256), &[x1, order[0], excess[0]])
        .unwrap();
    s.add_constraint(&[(order[1], 0), (excess[1], -25)], 0, true)
        .unwrap();
    s.set_theta_divisor(8);
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    assert!(s.fixed_literals().contains(&(x0, true)));
    for &(var, value) in s.fixed_literals() {
        assert_eq!(s.crisp_closure()[var.0 as usize], Some(value), "{var:?}");
    }
}

/// The least-squares oracle with a pass count of 0, which the API accepts and
/// the CLI does not: every batch still runs at least one pass, so the retry
/// loop ends (it once doubled 0 forever on a residual that was no
/// certificate).
#[test]
fn least_squares_oracle_with_zero_passes_terminates() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 2);
    let x2 = add_var(&mut s, 3);
    s.add_constraint(&[(x0, 1), (x1, 1), (x2, 1)], 1, false)
        .unwrap();
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false).unwrap();
    s.add_constraint(&[(x1, 1), (x2, 1)], 1, false).unwrap();
    s.set_oracle(vac_lp::vac::OracleOptions {
        enabled: true,
        backend: vac_lp::vac::OracleBackend::LeastSquares,
        at_fixpoints: true,
        stall_tries: 5,
        lsq_passes: 0,
        lsq_max_passes: 4,
        budget: None,
        ..Default::default()
    });
    let result = s.solve();
    assert!(
        matches!(result, SolveResult::VACConsistent),
        "got {result:?}"
    );
    assert!(s.lower_bound() >= r(2));
    assert!(s.stats().oracle.calls > 0, "the oracle was never called");
}
