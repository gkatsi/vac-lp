//! A clause the watched-clause family gives back to the linear rows must be
//! propagated over the root closure. Its own test binary: the step rule is
//! process-global (`vac_lp::ept::set_step_rule`), and setting it here would
//! change the steps of tests running beside it.

use vac_lp::cuts::CutMode;
use vac_lp::rational::r;
use vac_lp::solver::{SolveResult, Solver};

/// A learned row's slack form reads `x3 + x6 ≥ 1`, so the family releases
/// that clause. In the same pass new fixings extend the root closure and the
/// equality row forces `x3 = 0`; the clause was no longer propagated by the
/// family and not yet refolded into the working matrix, so `x6 = 1` was
/// missed, and the closure check (debug builds) panicked at the next
/// extension. Found by `random_debug.py` (seed 6), 2026-11-17; the run is
/// that of `--upper-bound 7 --step-rule random --perturb-on-stall 3
/// --cut-mode always`.
#[test]
fn released_clause_is_propagated_over_the_root_closure() {
    let input =
        std::fs::read_to_string("instances/fixtures/released-clause-root-closure.lp").unwrap();
    let model =
        vac_lp::lp_parser::parse_cli_input(&input, vac_lp::lp_parser::InputFormat::Lp, true)
            .unwrap()
            .0;
    vac_lp::ept::set_step_rule(vac_lp::ept::StepRule::Random);
    vac_lp::ept::set_step_random(vac_lp::vac::DEFAULT_QUEUE_SEED, 2);
    let mut s = Solver::from_model_with_budget(model, 10_000_000);
    s.set_cut_mode(CutMode::Always);
    s.set_perturb(Some(vac_lp::vac::PerturbOptions {
        tries: 3,
        mode: vac_lp::vac::PerturbMode::Random,
        loss_ppm: 1000,
        grid_bits: 10,
        seed: vac_lp::vac::DEFAULT_QUEUE_SEED,
        level_loss_pct: None,
        average: false,
    }));
    s.set_upper_bound(r(7));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    // The optimum is 6.
    assert!(s.lower_bound() <= r(6));
}
