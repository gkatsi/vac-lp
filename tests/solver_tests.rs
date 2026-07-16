use vac_lp::rational::{r, rat};
use vac_lp::solver::{FixingKind, IterPhase, IterationInfo, SolveResult, Solver};

fn add_var(solver: &mut Solver, objective: i64) -> vac_lp::model::VarId {
    let var = solver.add_variable(objective);
    solver.add_constraint(&[(var, 1)], 0, false);
    solver.add_constraint(&[(var, -1)], -1, false);
    var
}

#[test]
fn solve_rejects_a_variable_missing_explicit_domain_rows() {
    let mut solver = Solver::new();
    let variable = solver.add_variable(1);
    let lower = solver.add_constraint(&[(variable, 1)], 0, false);
    assert_eq!(lower, vac_lp::model::ConstraintId(0));

    assert_eq!(solver.solve(), SolveResult::InvalidModel);
    assert_eq!(solver.ticks_elapsed(), 0);

    let upper = solver.add_constraint(&[(variable, -1)], -1, false);
    assert_eq!(solver.solve(), SolveResult::VACConsistent);

    solver.modify_constraint(upper, &[(variable, -1)], -2, false);
    assert_eq!(solver.solve(), SolveResult::InvalidModel);
}

#[test]
fn explicit_domain_rows_report_bound_dual_multipliers() {
    let mut solver = Solver::new();
    let positive = solver.add_variable(2);
    let positive_lower = solver.add_constraint(&[(positive, 1)], 0, false);
    let positive_upper = solver.add_constraint(&[(positive, -1)], -1, false);
    let negative = solver.add_variable(-3);
    let negative_lower = solver.add_constraint(&[(negative, 1)], 0, false);
    let negative_upper = solver.add_constraint(&[(negative, -1)], -1, false);

    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    assert_eq!(solver.dual_multiplier(positive_lower), r(2));
    assert_eq!(solver.dual_multiplier(positive_upper), r(0));
    assert_eq!(solver.dual_multiplier(negative_lower), r(0));
    assert_eq!(solver.dual_multiplier(negative_upper), r(3));

    let reconstructed = solver.dual_multiplier(positive_lower) * r(0)
        + solver.dual_multiplier(positive_upper) * r(-1)
        + solver.dual_multiplier(negative_lower) * r(0)
        + solver.dual_multiplier(negative_upper) * r(-1);
    assert_eq!(reconstructed, solver.lower_bound());
}

// ── Basic API: worked example §2.9 ───────────────────────────────────────────

#[test]
fn worked_example_via_solver_api() {
    let mut s = Solver::new();
    let x0 = add_var(&mut s, 1);
    let x1 = add_var(&mut s, 1);
    let x2 = add_var(&mut s, 1);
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
    let x = add_var(&mut s, 0);
    let _c0 = s.add_constraint(&[(x, -1)], -3, true);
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
    s.add_constraint(&[(d0, 1), (d1, 1)], 1, false);
    s.add_constraint(&[(t0, -1), (t1, -1)], 0, false);
    s.add_constraint(&[(t0, 1), (d0, -1)], 0, false);
    s.add_constraint(&[(t1, 1), (d1, -1)], 0, true);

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
    s.add_constraint(&[(d9, 1), (d10, 1), (d16, 1)], 1, false);
    s.add_constraint(&[(t9, -1), (t10, -1)], 0, false);
    s.add_constraint(&[(t9, 1), (d9, -1)], 0, false);
    s.add_constraint(&[(d10, -1)], 0, false);
    s.add_constraint(&[(t16, 1), (d16, -1)], 0, true);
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
    s.add_constraint(&[(x, 1), (y, 1)], 1, false);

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
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false);
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false);
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false);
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
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false);
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false);
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false);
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
    s.add_constraint(&[(x0, 4)], 1, false);
    s.add_constraint(&[(x1, 1), (x2, 1)], 1, false);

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
    s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false);
    s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false);
    s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false);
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
        s.add_constraint(&[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1, false);
        s.add_constraint(&[(xs[2], 1), (xs[3], 1), (xs[4], 1)], 1, false);
        s.add_constraint(&[(xs[4], 1), (xs[5], 1), (xs[6], 1), (xs[7], 1)], 2, false);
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
    let x = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false);
    assert_eq!(s.ticks_elapsed(), 0);
    s.solve();
    assert!(s.ticks_elapsed() > 0);
}

// ── Budget: BudgetExhausted when budget is 0 ─────────────────────────────────

#[test]
fn budget_exhausted_with_zero_budget() {
    let mut s = Solver::with_budget(0);
    let x = add_var(&mut s, 1);
    s.add_constraint(&[(x, 1)], 1, false);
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
    s.add_constraint(&[(x, 1)], 1, false);
    s.set_collect_certificate(true);

    assert_eq!(s.solve(), SolveResult::BudgetExhausted);
    assert_eq!(s.bc_forced_literals(), &[(x, true, 0)]);
    assert!(s.fixing_events().iter().any(|event| {
        event.var == x && event.value && event.kind == FixingKind::BoundConsistency
    }));
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "adding variables after reduced-cost fixing is unsupported")]
fn adding_variable_after_reduced_cost_fixing_is_rejected_in_debug_builds() {
    let mut s = Solver::new();
    let _x = add_var(&mut s, 5);
    s.set_upper_bound(r(3));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(!s.fixed_literals().is_empty());

    let _y = add_var(&mut s, -10);
}

// ── Two constraints, two variables ────────────────────────────────────────────

#[test]
fn two_constraints_two_vars() {
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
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
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
    s.add_constraint(&[(x[0], 2), (x[1], 2)], 1, false);
    s.solve();
    assert_eq!(s.lower_bound(), rat(1, 2));
}

// ── decompose_slack basic check ───────────────────────────────────────────────

#[test]
fn decompose_slack_creates_vars_and_constraints() {
    // C: x0+x1>=1. max_slack = 1+1-1 = 1. Decompose with n=2.
    let mut s = Solver::new();
    let x = [add_var(&mut s, 1), add_var(&mut s, 1)];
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
    let x = add_var(&mut s, 1);
    let c0 = s.add_constraint(&[(x, 3)], 2, false);

    let result = s.decompose_slack(c0, 0); // n=0 < max_slack=1
    assert!(result.is_err(), "should fail with n < max_slack");
}

// ── modify_constraint: warm start when dual stays feasible ───────────────────

#[test]
fn modify_constraint_warm_start() {
    // C0: x0>=1 → bound=1. Modify to x0>=0. Dual should stay valid (≥ feasible).
    let mut s = Solver::new();
    let x = add_var(&mut s, 1);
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

#[test]
fn modify_constraint_revalidates_warm_start_before_initial_rc_fixing() {
    let mut s = Solver::new();
    let x = add_var(&mut s, 10);
    let c0 = s.add_constraint(&[(x, 1)], 1, false);

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(10));

    s.modify_constraint(c0, &[(x, -1)], 0, false);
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
    let c0 = s.add_constraint(&[(x, 1)], 1, false);
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    s.modify_constraint(c0, &[(x, 4)], 1, false);
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    let mut fresh = Solver::new();
    let x_fresh = add_var(&mut fresh, 10);
    fresh.add_constraint(&[(x_fresh, 4)], 1, false);
    assert_eq!(fresh.solve(), SolveResult::VACConsistent);

    assert_eq!(s.lower_bound(), r(10));
    assert_eq!(s.lower_bound(), fresh.lower_bound());
}

#[test]
fn warm_start_revalidation_overflow_falls_back_to_cold_solve() {
    let big = i64::MAX / 4;

    let mut s = Solver::new();
    let x = add_var(&mut s, big);
    let c0 = s.add_constraint(&[(x, 1)], 1, false);
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    s.modify_constraint(c0, &[(x, 5)], 1, false);
    assert_eq!(s.solve(), SolveResult::VACConsistent);

    let mut fresh = Solver::new();
    let x_fresh = add_var(&mut fresh, big);
    fresh.add_constraint(&[(x_fresh, 5)], 1, false);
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
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false);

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
    s.add_constraint(&[(x0, 1), (x1, 1)], 1, false);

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
    let var = s.add_variable(objective);
    let lower = s.add_constraint(&[(var, 1)], 0, false);
    let upper = s.add_constraint(&[(var, -1)], -1, false);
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
    let core = s.add_constraint(&[(x0.var, 1), (x1.var, 1)], 1, false);
    s.set_upper_bound(r(4));
    s.set_collect_certificate(true);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(3));
    assert_eq!(s.fixed_literals(), &[(x1.var, false)]);
    (s, core, [x0, x1])
}

#[test]
fn final_certificate_has_zero_dual_slack_per_column() {
    let (s, core, columns) = box_pricing_scenario();

    // Both the row multipliers and the crisp unit-row folds are part of the
    // same exported combination: rebalancing weight between them (e.g. when
    // a fixing drains a row into a unit fold) must keep every column's
    // slack at zero, which pins the box duals of the row's other columns.
    for column in &columns {
        let unit = match s.crisp_closure()[column.var.0 as usize] {
            Some(true) => s.fold_unit_multiplier(column.var).unwrap_or(r(0)),
            Some(false) => -s.fold_unit_multiplier(column.var).unwrap_or(r(0)),
            None => r(0),
        };
        let priced = s.dual_multiplier(core) + s.dual_multiplier(column.lower)
            - s.dual_multiplier(column.upper)
            + unit;
        assert_eq!(
            priced,
            r(column.objective),
            "column {:?}: exported dual slack must be zero",
            column.var
        );
    }

    // The same combination prices the reported bound: Σ y_i·b_i over the
    // core row (b = 1), the box uppers (b = −1), and the crisp unit rows
    // (b = 1 for a true fix, 0 for a false fix).
    let mut value = s.dual_multiplier(core);
    for column in &columns {
        value -= s.dual_multiplier(column.upper);
        if s.crisp_closure()[column.var.0 as usize] == Some(true) {
            value += s.fold_unit_multiplier(column.var).unwrap_or(r(0));
        }
    }
    assert_eq!(value, s.lower_bound());
}

#[test]
fn fixing_certificate_groups_price_client_box_rows() {
    let (s, core, columns) = box_pricing_scenario();

    let num_groups = s.certificate_groups().len();
    assert!(num_groups > 0, "expected collected certificate groups");

    // Each fixing group is a complete dual certificate in its own right and
    // must price the client box rows exactly like the final certificate does
    // (`certificate_group_multiplier` on a box-row id, not internal rc state).
    for group in 0..num_groups {
        let multiplier = |id| s.certificate_group_multiplier(group, id).unwrap_or(r(0));
        for column in &columns {
            let unit = match s.certificate_group_crisp_value(group, column.var) {
                Some(true) => s
                    .certificate_group_unit_multiplier(group, column.var)
                    .unwrap_or(r(0)),
                Some(false) => -s
                    .certificate_group_unit_multiplier(group, column.var)
                    .unwrap_or(r(0)),
                None => r(0),
            };
            let priced =
                multiplier(core) + multiplier(column.lower) - multiplier(column.upper) + unit;
            assert_eq!(
                priced,
                r(column.objective),
                "group {group} column {:?}: exported dual slack must be zero",
                column.var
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

    let later = solver.add_constraint(&[(columns[0].var, 2)], 1, true);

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
