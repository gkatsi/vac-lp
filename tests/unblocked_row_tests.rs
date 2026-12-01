//! A row unblocked when θ decreases must be propagated over the root
//! closure. Its own test binary: the step rule is process-global
//! (`vac_lp::ept::set_step_rule`), and setting it here would change the steps
//! of tests running beside it.

use vac_lp::rational::Rational;
use vac_lp::solver::{SolveResult, Solver};
use vac_lp::wcsp::{EncodeOptions, encode_local_polytope, parse_wcsp};

/// A step that the dyadic backend cannot represent blocks the knapsack row
/// `x0 + x4 + 3·x11 + 4·x12 ≥ 5`. While it is blocked, a reduced-cost fixing
/// extends the root closure and forces `x11 = 1` and `x12 = 0`, so the row
/// would force `x0 = x4 = 1`, but a blocked row propagates nothing. The flags
/// were cleared when θ decreased, but the row was never put back on the
/// closure's queue, and the closure check (debug builds) panicked at the next
/// extension. Found by `random_debug.py --tables` (CI pipeline 616857,
/// instance 2518), 2026-11-30; the run is that of `--upper-bound 26
/// --step-rule interior` (the optimum is 25). The rational backend never
/// blocks the row here and passes either way.
#[test]
fn unblocked_row_is_propagated_over_the_root_closure() {
    let text =
        std::fs::read_to_string("instances/fixtures/unblocked-row-root-closure.wcsp").unwrap();
    let wcsp = parse_wcsp(&text).unwrap();
    let (model, polytope) = encode_local_polytope(&wcsp, EncodeOptions::default()).unwrap();
    vac_lp::ept::set_step_rule(vac_lp::ept::StepRule::Interior);
    let mut s = Solver::from_model_with_budget(model, 10_000_000);
    for table in &polytope.tables {
        s.declare_table_group(&table.marginal_rows).unwrap();
    }
    s.set_upper_bound(Rational::from(26));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(s.lower_bound() <= Rational::from(25));
}
