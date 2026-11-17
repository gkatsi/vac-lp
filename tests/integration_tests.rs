//! Integration tests (§11.2): known-optimal bounds, incrementality,
//! determinism, and regression guard on the fixture instances.

use vac_lp::model::VarId;
use vac_lp::rational::Rational;
use vac_lp::solver::{SolveResult, Solver};

// Used only by the Rational-only regression-bound test (gated out under dyadic).
#[cfg(not(feature = "dyadic"))]
use std::fs;
#[cfg(not(feature = "dyadic"))]
use std::path::Path;
#[cfg(not(feature = "dyadic"))]
use vac_lp::rational::rat;

// ── helpers ───────────────────────────────────────────────────────────────────

fn r(n: i64) -> Rational {
    Rational::from(n)
}

fn parse_fixture_lp(input: &str) -> vac_lp::model::Model {
    vac_lp::lp_parser::parse_cli_input(input, vac_lp::lp_parser::InputFormat::Lp, true)
        .unwrap()
        .0
}

fn parse_fixture_mps(input: &str) -> vac_lp::model::Model {
    vac_lp::lp_parser::parse_cli_input(input, vac_lp::lp_parser::InputFormat::Mps, true)
        .unwrap()
        .0
}

fn add_vars(s: &mut Solver, objs: &[i64]) -> Vec<u32> {
    objs.iter()
        .map(|&objective| {
            let var = s.add_variable(objective).unwrap();
            s.add_constraint(&[(var, 1)], 0, false).unwrap();
            s.add_constraint(&[(var, -1)], -1, false).unwrap();
            var.0
        })
        .collect()
}

fn add_ineq(s: &mut Solver, pairs: &[(u32, i64)], rhs: i64) {
    let terms: Vec<(VarId, i64)> = pairs.iter().map(|&(v, c)| (VarId(v), c)).collect();
    s.add_constraint(&terms, rhs, false).unwrap();
}

fn add_eq(s: &mut Solver, pairs: &[(u32, i64)], rhs: i64) {
    let terms: Vec<(VarId, i64)> = pairs.iter().map(|&(v, c)| (VarId(v), c)).collect();
    s.add_constraint(&terms, rhs, true).unwrap();
}

// ── known-optimal lower bounds ────────────────────────────────────────────────

/// §2.9 worked example: x1+x2+x3 >= 1, obj = x1+x2+x3. LP bound = 1.
#[test]
fn worked_example_lb_is_one() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(1));
}

/// two_constraints.lp: x1+x2>=1, x2+x3>=1. Both contribute 1/2 each → lb=1.
#[test]
fn two_constraints_lb_is_one() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
    add_ineq(&mut s, &[(xs[1], 1), (xs[2], 1)], 1);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(s.lower_bound() >= r(1), "lb={}", s.lower_bound());
}

/// equality.lp: x1+x2=1, obj=2x1+3x2. LP bound = 2 (cheapest = x1).
#[test]
fn equality_lb_is_two() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[2, 3]);
    add_eq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(s.lower_bound() >= r(2), "lb={}", s.lower_bound());
}

/// Regression for a conflict-analysis cycle in which resolving x2 through the
/// first equality reintroduced x5, then resolving x5 through the second
/// equality reintroduced x2. Each variable may be resolved only once during a
/// conflict analysis; the relaxation has optimum 2.
#[test]
fn reintroduced_propagated_literal_is_not_resolved_twice() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 2, 1, 0, 0]);
    add_eq(&mut s, &[(xs[0], 2), (xs[1], 1), (xs[2], 1), (xs[4], 2)], 2);
    add_eq(&mut s, &[(xs[0], 1), (xs[1], 1), (xs[4], 2)], 2);
    add_ineq(&mut s, &[(xs[1], 1), (xs[2], 2)], 1);

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(2));
}

/// chain4.lp: 4-cycle. LP bound = 2.
#[test]
fn chain4_lb_is_two() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
    add_ineq(&mut s, &[(xs[1], 1), (xs[2], 1)], 1);
    add_ineq(&mut s, &[(xs[2], 1), (xs[3], 1)], 1);
    add_ineq(&mut s, &[(xs[3], 1), (xs[0], 1)], 1);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(2));
}

/// covering5.lp: 5-cycle, whose LP relaxation optimum is 5/2. F∅IC stops at 2
/// with every row priced at 1: each row is covered by its two literals, but
/// the priced rows cover every literal twice. At theta = 1 a row priced at 1
/// may not be over-satisfied, and conflict analysis lowers the multipliers to
/// 1/2, reaching the LP optimum.
#[test]
fn covering5_reaches_the_lp_optimum() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
    add_ineq(&mut s, &[(xs[1], 1), (xs[2], 1)], 1);
    add_ineq(&mut s, &[(xs[2], 1), (xs[3], 1)], 1);
    add_ineq(&mut s, &[(xs[3], 1), (xs[4], 1)], 1);
    add_ineq(&mut s, &[(xs[4], 1), (xs[0], 1)], 1);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), Rational::new(5, 2));
}

// ── incrementality: lower bound never decreases across solve() calls ──────────

#[test]
fn repeated_solve_nondecreasing_bound() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1);

    s.solve();
    let lb1 = s.lower_bound();
    s.solve();
    let lb2 = s.lower_bound();
    s.solve();
    let lb3 = s.lower_bound();

    assert!(lb2 >= lb1, "lb must not decrease: {} < {}", lb2, lb1);
    assert!(lb3 >= lb2, "lb must not decrease: {} < {}", lb3, lb2);
}

#[test]
fn incremental_add_constraint_nondecreasing() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
    s.solve();
    let lb1 = s.lower_bound();

    // Adding a second constraint can only improve (or maintain) the bound.
    add_ineq(&mut s, &[(xs[2], 1), (xs[3], 1)], 1);
    s.solve();
    let lb2 = s.lower_bound();

    assert!(
        lb2 >= lb1,
        "adding a constraint must not decrease lb: {} < {}",
        lb2,
        lb1
    );
}

// ── determinism ───────────────────────────────────────────────────────────────

#[test]
fn two_runs_give_identical_bound() {
    let build = || {
        let mut s = Solver::new();
        let xs = add_vars(&mut s, &[1, 1, 1, 1, 1]);
        add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1)], 1);
        add_ineq(&mut s, &[(xs[1], 1), (xs[2], 1)], 1);
        add_ineq(&mut s, &[(xs[2], 1), (xs[3], 1)], 1);
        add_ineq(&mut s, &[(xs[3], 1), (xs[4], 1)], 1);
        add_ineq(&mut s, &[(xs[4], 1), (xs[0], 1)], 1);
        s.solve();
        s.lower_bound()
    };
    assert_eq!(build(), build());
}

#[test]
fn two_runs_give_identical_ticks() {
    let run = || {
        let mut s = Solver::new();
        let xs = add_vars(&mut s, &[1, 1, 1]);
        add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1);
        s.solve();
        s.ticks_elapsed()
    };
    assert_eq!(run(), run());
}

// ── regression guard: specific bounds that were correct and must stay so ──────

/// After the §2.9 fix: worked example must converge, not loop.
#[test]
fn regression_worked_example_converges() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1]);
    add_ineq(&mut s, &[(xs[0], 1), (xs[1], 1), (xs[2], 1)], 1);
    let result = s.solve();
    assert_eq!(result, SolveResult::VACConsistent);
}

#[test]
fn complete_root_closure_skips_optimization() {
    let input = std::fs::read_to_string("instances/fixtures/ept-overflow-3.mps").unwrap();
    let model = parse_fixture_mps(&input);
    let mut solver = Solver::from_model_with_budget(model, u64::MAX);

    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    assert_eq!(solver.lower_bound(), r(1));
    assert_eq!(solver.stats().foic_passes, 0);
    assert_eq!(solver.stats().theta_levels, 0);
}

/// This instance is infeasible: `C0 + 2·C1` implies `x0 + x1 = −1`, impossible
/// over `[0, 1]`. Without conflict-analysis weakening the resolvent keeps the
/// full combination (`−2x0 − 2x1 ≥ 2`, unsatisfiable over the box), so the
/// solver refutes it. Under the old weakening this refutation was relaxed away
/// and the solver instead stopped at a vacuous finite bound.
#[test]
fn conflict_analysis_refutes_infeasible_box_combination() {
    let input = std::fs::read_to_string("instances/fixtures/eager-domain-dual-harvest.lp").unwrap();
    let model = parse_fixture_lp(&input);
    let mut solver = Solver::from_model_with_budget(model, u64::MAX);

    assert_eq!(solver.solve(), SolveResult::Infeasible);
}

// Compares against exact rational LP optima in expected.tsv; the dyadic backend
// coarsens to different (still valid) bounds, covered by dyadic_regression.sh.
#[cfg(not(feature = "dyadic"))]
#[test]
fn regression_test_instances_match_expected_bounds() {
    let expected = [
        (
            "bound-exceeds-residual-dual.lp",
            SolveResult::VACConsistent,
            r(3),
        ),
        (
            // Must converge in bounded time: a hang here means conflict
            // analysis resolved through a literal forced after its reason
            // (see the fixture header).
            "ca-alternating-reason-loop.lp",
            SolveResult::VACConsistent,
            rat(5, 3),
        ),
        (
            "closure-bank-order-foic.lp",
            SolveResult::VACConsistent,
            // Folding the partial root closure out of F∅IC preserves its
            // reduced costs for banking and reaches the integer optimum.
            r(11),
        ),
        ("denominator-explosion.lp", SolveResult::VACConsistent, r(2)),
        ("diminishing-step.lp", SolveResult::VACConsistent, r(1610)),
        (
            "dual_feasibility_violation-2.lp",
            SolveResult::VACConsistent,
            // Bound consistency to each row's fixpoint chains C1→C2→C0→C4 and the
            // closure banks the forced t6_39_11_16=1 (obj 1619), which is the
            // exact optimum (LP = IP = 1619); the bound was 0 before.
            r(1619),
        ),
        (
            "dual_feasibility_violation-3.lp",
            SolveResult::VACConsistent,
            r(1621),
        ),
        (
            "dual_feasibility_violation-4.lp",
            SolveResult::VACConsistent,
            r(1622),
        ),
        (
            "dual_feasibility_violation.lp",
            SolveResult::Infeasible,
            r(0),
        ),
        (
            "dyadic-to-r-overflow.lp",
            SolveResult::VACConsistent,
            rat(1, 6),
        ),
        (
            // Infeasible over [0, 1]: `C0 + 2·C1 ⟹ x0 + x1 = −1`. Conflict
            // analysis now keeps the full combination and refutes it, where the
            // old weakening relaxed the refutation into a vacuous finite bound.
            "eager-domain-dual-harvest.lp",
            SolveResult::Infeasible,
            r(0),
        ),
        (
            "ept-overflow-2.lp",
            SolveResult::VACConsistent,
            rat(1313611302398400461, 1313681671142578125),
        ),
        // Re-pinned five times: dropping conflict-analysis weakening (22897
        // before), waking rows by reduced-cost change rather than by closure
        // literals (22700 before), the interior step rule (22635.4 before),
        // the near step rule and watched clauses as the default
        // (173477773865/7558272 before, still the bound under
        // `--no-retract`), then retraction as the default. Still a valid
        // bound, VeriPB-verified.
        (
            "ept-overflow.lp",
            SolveResult::VACConsistent,
            rat(362125, 16),
        ),
        (
            "foic-nonimproving-equality-step.lp",
            SolveResult::VACConsistent,
            r(1),
        ),
        (
            "negative-objective-foic.lp",
            SolveResult::VACConsistent,
            rat(-13, 2),
        ),
        ("negative-objective.lp", SolveResult::VACConsistent, r(-3)),
        (
            // Re-pinned three times: dropping conflict-analysis weakening
            // changed this trajectory (3417968/1953125 before), then the
            // convergence tolerance ended its tail (610351038212/152587890625
            // before), then restarting the theta schedule took it 4e-6 further
            // (366210216604/91552734375 before). This bound converges on 4 from
            // below through fifths, so the tolerance gives up the last few
            // 1e-6 of a bound that was never going to reach it. Same ceiling.
            // Re-pinned a fourth time when the solver began stopping once the
            // bound passes the objective's range: the objective is `2a`, so
            // a bound of 4 already proved the instance infeasible (which it
            // is, as an LP), and the solve now stops on passing 2.
            "non-blocked-abandoned-ept.lp",
            SolveResult::Infeasible,
            rat(12, 5),
        ),
        (
            "prooflog-bc-forced-and-rc-fixed.lp",
            SolveResult::VACConsistent,
            r(3),
        ),
        (
            "prooflog-infeasible-parity.lp",
            SolveResult::Infeasible,
            // Bound consistency to each row's fixpoint finds the conflict at the very
            // first closure build, before F∅IC banks anything, so the stale
            // δ_∅ reported alongside Infeasible is 0 (it was 3 when the
            // conflict was only reached later via elementary projection).
            r(0),
        ),
        (
            "prooflog-integer-bound-chained-forcing.lp",
            SolveResult::VACConsistent,
            r(9),
        ),
        (
            "prooflog-integer-bound-zero-dual.lp",
            SolveResult::VACConsistent,
            r(2),
        ),
        (
            "prooflog-perturb-level-fixing.lp",
            SolveResult::VACConsistent,
            r(23),
        ),
        (
            "prooflog-root-forced-bc-covariable.lp",
            SolveResult::VACConsistent,
            r(3),
        ),
        (
            "reduced-cost-fixing-not-propagating.lp",
            SolveResult::VACConsistent,
            rat(3, 2),
        ),
        (
            "reduced-cost-fixing-to-one-not-propagating.lp",
            SolveResult::VACConsistent,
            rat(5, 2),
        ),
        // Default options; the failure it was saved for needs the options of
        // `tests/released_clause_tests.rs`.
        (
            "released-clause-root-closure.lp",
            SolveResult::VACConsistent,
            rat(-2, 3),
        ),
        (
            "repeated-offenders.lp",
            SolveResult::VACConsistent,
            r(1537228672809129216),
        ),
        ("slack-bottleneck.lp", SolveResult::VACConsistent, rat(1, 2)),
        ("worked_example.lp", SolveResult::VACConsistent, r(1)),
        ("zero-updates-2.lp", SolveResult::VACConsistent, r(1616)),
        ("zero-updates-3.lp", SolveResult::VACConsistent, r(1)),
        ("zero-updates.lp", SolveResult::VACConsistent, rat(1, 2)),
    ];

    let mut files: Vec<_> = fs::read_dir("instances/fixtures")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "lp"))
        .collect();
    files.sort();

    let expected_names: Vec<_> = expected.iter().map(|(name, _, _)| *name).collect();
    let found_names: Vec<_> = files
        .iter()
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .expect("invalid fixture filename")
        })
        .collect();
    assert_eq!(
        found_names, expected_names,
        "update regression expectations for instances/fixtures/"
    );

    // Every fixture runs before anything is reported, so one change of
    // trajectory shows all the pins it moves at once.
    let mut changed = Vec::new();
    for ((name, expected_result, expected_bound), path) in expected.iter().zip(&files) {
        let input = fs::read_to_string(path).unwrap();
        let model = parse_fixture_lp(&input);
        let mut s = Solver::from_model_with_budget(model, u64::MAX);
        let result = s.solve();
        let bound = s.lower_bound();
        if result != *expected_result || bound != *expected_bound {
            changed.push(format!(
                "{}: expected {expected_result:?} {expected_bound}, got {result:?} {bound}",
                Path::new(name).display()
            ));
        }
    }
    assert!(
        changed.is_empty(),
        "fixtures changed:\n{}",
        changed.join("\n")
    );
}

/// `dyadic-to-r-overflow.lp` (proof-log fuzz, seed 2 #7035) solves cleanly on the
/// exact-rational backend and converges to the LP relaxation bound 1/6.
#[cfg(not(feature = "dyadic"))]
#[test]
fn dyadic_to_r_overflow_solves_on_rational() {
    let input = fs::read_to_string("instances/fixtures/dyadic-to-r-overflow.lp").unwrap();
    let model = parse_fixture_lp(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), rat(1, 6));
}

/// The tolerance is a knob, and a coarser one must stop sooner for a weaker but
/// still valid bound. Raising it to `2^-4` on the instance whose bound crawls
/// toward `1/6` stops the crawl earlier and lands strictly lower, and lowering
/// it below the default lets the crawl run further. The crawl also needs the
/// solver to recover from an integrality conflict on a row's `≤` side: at
/// small theta `2 x2 + 2 x4 >= 1` reads as `2 x2 + 2 x4 = 1`.
#[cfg(feature = "dyadic")]
#[test]
fn a_coarser_tolerance_stops_sooner_for_less_bound() {
    let input = std::fs::read_to_string("instances/fixtures/dyadic-to-r-overflow.lp").unwrap();
    let bound_at = |tolerance: Rational| {
        let model = parse_fixture_lp(&input);
        let mut s = Solver::from_model_with_budget(model, u64::MAX);
        s.set_tolerance(tolerance);
        assert_eq!(s.solve(), SolveResult::VACConsistent);
        s.lower_bound()
    };

    // The response is monotone but stepped: this bound advances in jumps, so a
    // range of tolerances lands in the same place. These three straddle two of
    // the steps.
    let coarse = bound_at(Rational::new(1, 2));
    let default = bound_at(vac_lp::vac::DEFAULT_TOLERANCE);
    let fine = bound_at(Rational::new(1, 1i64 << 40));

    assert!(coarse < default, "{coarse} should be below {default}");
    assert!(default < fine, "{default} should be below {fine}");
    // Every one of them is a lower bound on the same LP optimum.
    assert!(fine < Rational::new(1, 6), "{fine} stays below the optimum");
}

/// Companion to `dyadic_to_r_overflow_solves_on_rational`. The LP bound here is
/// `1/6`, which no dyadic represents, so the backend approaches it one
/// significand bit at a time. The convergence tolerance ends that walk once a
/// step gains no more than `2^-20`, leaving a 33-bit denominator rather than the
/// 61-bit one the walk used to reach.
///
/// What is given up is `~1.5e-10` of bound; both values have the same ceiling,
/// which is what a caller consumes. What is bought is that the significand never
/// runs out — the state where the next exact operation on `delta_zero` has
/// nowhere to go.
///
/// A restart of the theta schedule reopens the walk, since the run before it
/// gained far more than the tolerance; the restarted run gains `2^-35`, no more
/// than the tolerance, so the walk ends two bits further on. That stall earns
/// one more run in the varied queue order (`queue_vary_on_stall`), which takes
/// the walk two bits further again.
#[cfg(feature = "dyadic")]
#[test]
fn dyadic_to_r_overflow_stops_at_the_tolerance() {
    let input = std::fs::read_to_string("instances/fixtures/dyadic-to-r-overflow.lp").unwrap();
    for (restart, bound) in [
        (None, Rational::new(1431655765, 1i64 << 33)),
        (
            vac_lp::vac::DEFAULT_RESTART,
            Rational::new(22906492245, 1i64 << 37),
        ),
    ] {
        let mut s = Solver::from_model_with_budget(parse_fixture_lp(&input), u64::MAX);
        s.set_restart(restart);
        assert_eq!(s.solve(), SolveResult::VACConsistent);
        assert_eq!(s.lower_bound(), bound, "restart {restart:?}");
        assert_eq!(
            s.lower_bound().ceil().to_integer(),
            1,
            "the ceiling a caller consumes is unchanged"
        );
    }
}

/// Regression: `verify_dual`'s bound identity
/// `delta_zero == Σ rc_slack·b − Σ rc0` omitted the negative-objective offset
/// `Σ min(obj,0)`, so an instance with negative objective coefficients panicked
/// under `--verify-dual`. The terminal `--pure-lp` check must not panic; the
/// certified LP bound is `-13/2`. (The dyadic backend coarsens to a looser but
/// still valid bound and is covered by `scripts/dyadic_regression.sh`.)
#[cfg(not(feature = "dyadic"))]
#[test]
fn verify_dual_handles_negative_objective_offset() {
    let input = fs::read_to_string("instances/fixtures/negative-objective-foic.lp").unwrap();
    let model = parse_fixture_lp(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    s.set_pure_lp(true);
    s.set_verify_dual_each_iteration(true);
    let result = s.solve(); // panics here pre-fix
    assert_eq!(result, SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), rat(-13, 2));
}

/// Regression for the `bound-exceeds-residual-dual` fixture, the lone case that
/// used to red the dyadic-soundness gate. The full solver BC-forces `c3: x1 >= 1`
/// and banks δ_∅ = 3 (the integer optimum), whose forcing multiplier is only
/// materialized at termination — so `--verify-dual` used to panic mid-solve.
/// `--pure-lp` builds no closure at all, so the solve runs on the raw LP
/// relaxation: δ_∅ = 5/2 ≤ LP_opt (both backends), and the terminal `verify_dual`
/// certifies it with an exact dual identity, no panic.
#[test]
fn pure_lp_verify_dual_certifies_lp_bound() {
    let input =
        std::fs::read_to_string("instances/fixtures/bound-exceeds-residual-dual.lp").unwrap();
    let model = parse_fixture_lp(&input);
    let mut s = Solver::from_model_with_budget(model, u64::MAX);
    s.set_pure_lp(true);
    s.set_verify_dual_each_iteration(true);
    assert_eq!(s.solve(), SolveResult::VACConsistent); // panicked pre-fix
    // The LP optimum. Before every row was scheduled in pure-LP mode, the unit
    // row c3 was never propagated and the solve stopped at 5/2.
    assert_eq!(s.lower_bound(), r(3));
}

#[test]
fn verify_dual_includes_bound_consistency_unit_rows() {
    let mut s = Solver::new();
    let x = VarId(add_vars(&mut s, &[10])[0]);
    s.add_constraint(&[(x, 1)], 1, false).unwrap();
    s.set_verify_dual_each_iteration(true);

    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert_eq!(s.lower_bound(), r(10));
}

/// Negative-coefficient constraint: -x1 >= -1 ↔ x1 <= 1 (always satisfied).
/// Lower bound should be 0 (trivially feasible).
#[test]
fn negative_coeff_trivial_lb() {
    let mut s = Solver::new();
    let x = add_vars(&mut s, &[1])[0];
    let terms = vec![(VarId(x), -1i64)];
    s.add_constraint(&terms, -1, false).unwrap(); // -x1 >= -1, always true
    s.solve();
    assert!(s.lower_bound() >= r(0));
}

// ── scheduling rows at the start of a propagation pass (docs/ALGORITHM.md §7.2) ────

/// `x4 >= 1` puts x4 in the root closure. The second instance substitutes it
/// out of the other rows and keeps every row and column id. A row is scheduled
/// by its seeds and its quietness, never by the closure literals in it, so the
/// two instances follow the same trajectory. When the scan scheduled every row
/// holding a fixed entry, the rows folded over x4 ran on every pass ahead of
/// the seeded rows, and the folded instance stopped at 9 against 10.
#[test]
fn closure_literals_folded_or_substituted_schedule_alike() {
    const FOLDED: &str = "Minimize
 4 x0 + 6 x1 + 7 x2 + 4 x4 + 1 x5
Subject To
 1 x4 >= 1
 1 x0 + 1 x4 + 1 x5 >= 2
 2 x2 + 1 x0 + 1 x4 >= 2
 1 x5 + 1 x2 + 2 x1 >= 2
Bounds
 0 <= x0 <= 1
 0 <= x1 <= 1
 0 <= x2 <= 1
 0 <= x4 <= 1
 0 <= x5 <= 1
End
";
    const SUBSTITUTED: &str = "Minimize
 4 x0 + 6 x1 + 7 x2 + 4 x4 + 1 x5
Subject To
 1 x4 >= 1
 1 x0 + 1 x5 >= 1
 2 x2 + 1 x0 >= 1
 1 x5 + 1 x2 + 2 x1 >= 2
Bounds
 0 <= x0 <= 1
 0 <= x1 <= 1
 0 <= x2 <= 1
 0 <= x4 <= 1
 0 <= x5 <= 1
End
";
    let run = |input: &str| {
        let mut s = Solver::from_model_with_budget(parse_fixture_lp(input), u64::MAX);
        assert_eq!(s.solve(), SolveResult::VACConsistent);
        let stats = s.stats();
        (
            s.lower_bound(),
            stats.theta_levels,
            stats.conflict_analyses,
            stats.restarts,
        )
    };
    assert_eq!(run(FOLDED), run(SUBSTITUTED));
}

/// With the quiet sets off every row is scheduled every pass, and debug builds
/// assert that a row the sets call quiet, run unseeded with nothing but
/// closure literals fixed in it, deduces nothing. Here a projection changes
/// the reduced costs in row 2, which has no seed and no fixed entry: unless
/// the projection takes the row out of the knapsack quiet set, the row is
/// skipped while its knapsack can deduce. The columns in no row are part of
/// the instance; without them the trajectory never reaches that state. The
/// knapsack step is off by default, and with it off nothing can wake.
#[cfg(debug_assertions)]
#[test]
fn a_projection_wakes_the_rows_whose_reduced_costs_it_changes() {
    const INPUT: &str = "Minimize
 1 x0 + 6 x1 + 6 x2 + 1 x3 + 2 x4 + 1 x5 + 5 x6 + 2 x7
Subject To
 1 x2 + 2 x4 >= 1
 1 x2 + 2 x1 + 1 x4 >= 2
 2 x2 + 2 x1 + 1 x7 >= 3
Bounds
 0 <= x0 <= 1
 0 <= x1 <= 1
 0 <= x2 <= 1
 0 <= x3 <= 1
 0 <= x4 <= 1
 0 <= x5 <= 1
 0 <= x6 <= 1
 0 <= x7 <= 1
End
";
    let mut s = Solver::from_model_with_budget(parse_fixture_lp(INPUT), u64::MAX);
    s.set_knapsack_propagation(true);
    s.set_quiet_rows(false);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
}

/// The same check over every fixture, with and without cutting-planes
/// analysis, whose learned rows join the instance during the run, and with
/// and without the knapsack step.
#[cfg(debug_assertions)]
#[test]
fn rows_called_quiet_deduce_nothing_on_the_fixtures() {
    let mut files: Vec<_> = std::fs::read_dir("instances/fixtures")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "lp"))
        .collect();
    files.sort();
    for path in &files {
        let input = std::fs::read_to_string(path).unwrap();
        for cuts in [vac_lp::cuts::CutMode::Off, vac_lp::cuts::CutMode::Always] {
            for knapsack in [false, true] {
                let mut s = Solver::from_model_with_budget(parse_fixture_lp(&input), u64::MAX);
                s.set_knapsack_propagation(knapsack);
                s.set_quiet_rows(false);
                s.set_cut_mode(cuts);
                s.solve();
            }
        }
    }
}

/// A blocked row stays out of a direction that a learned row's slack form
/// would otherwise explain through it. On the oracle with cutting planes,
/// this fixture's learned row C181 has a slack term on row C178, read at its
/// `≤`-side allowance. A projection abandoned for C178's columns blocked
/// C178, but the slack form still read the allowance, so the next conflict
/// on C181 added C178 again, produced the same direction, and the abandon
/// assertion fired with nothing left to block.
#[cfg(not(feature = "dyadic"))]
#[test]
fn a_slack_form_does_not_read_a_blocked_rows_allowance() {
    let input = std::fs::read_to_string("instances/fixtures/ept-overflow.lp").unwrap();
    let mut s = Solver::from_model_with_budget(parse_fixture_lp(&input), u64::MAX);
    s.set_cut_mode(vac_lp::cuts::CutMode::Always);
    assert_eq!(s.solve(), SolveResult::VACConsistent);
}

// ── dual solution feasibility spot-check ──────────────────────────────────────

/// For worked example with lb=1: the dual multiplier for c1 should equal 1/3
/// (symmetric solution). All rc values should be non-negative.
#[test]
fn dual_feasibility_worked_example() {
    let mut s = Solver::new();
    let xs = add_vars(&mut s, &[1, 1, 1]);
    let c0 = {
        let terms = [(VarId(xs[0]), 1), (VarId(xs[1]), 1), (VarId(xs[2]), 1)];
        s.add_constraint(&terms, 1, false).unwrap()
    };
    s.solve();

    // rc values must be non-negative (dual feasibility for minimisation).
    for &v in &xs {
        assert!(s.reduced_cost(VarId(v), false) >= r(0));
        assert!(s.reduced_cost(VarId(v), true) >= r(0));
    }
    // Dual multiplier for inequality must be >= 0.
    assert!(s.dual_multiplier(c0) >= r(0));
}
