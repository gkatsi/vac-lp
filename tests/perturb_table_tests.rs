//! Runs of small weighted CSPs under perturbation and learning that once
//! panicked in debug builds. Found by `random_debug.py --tables` on
//! 2026-12-14, under the rational backend only. Their own test binary, as for
//! `unblocked_row_tests.rs`: the runs read process-global state.

use vac_lp::cuts::CutMode;
use vac_lp::solver::{SolveResult, Solver};
use vac_lp::wcsp::{EncodeOptions, encode_local_polytope, parse_wcsp};

/// Solve a fixture as `vac-lp --perturb-on-stall 6 --perturb-mode both
/// --perturb-average --cut-mode always` does, with the tick budget
/// `random_debug.py` gives it.
fn solve_perturbed(path: &str) -> SolveResult {
    let text = std::fs::read_to_string(path).unwrap();
    let wcsp = parse_wcsp(&text).unwrap();
    let (model, polytope) = encode_local_polytope(&wcsp, EncodeOptions::default()).unwrap();
    let mut s = Solver::from_model_with_budget(model, 10_000_000);
    s.set_cut_mode(CutMode::Always);
    s.set_perturb(Some(vac_lp::vac::PerturbOptions {
        tries: 6,
        mode: vac_lp::vac::PerturbMode::Both,
        loss_ppm: 1000,
        grid_bits: 10,
        seed: vac_lp::vac::DEFAULT_QUEUE_SEED,
        level_loss_pct: None,
        average: true,
    }));
    for table in &polytope.tables {
        s.declare_table_group(&table.marginal_rows).unwrap();
    }
    s.solve()
}

/// A row learned in a pass and blocked at once was unblocked before the
/// pass folded the new rows into the working matrix, and the closure
/// extension propagated it there, past the matrix's last row (an index out
/// of bounds). Unfolded rows now join the closure with the other new rows.
/// GitLab pipeline 629493, instance 130, minimized.
#[test]
fn unblocked_row_not_yet_folded() {
    let result = solve_perturbed("instances/fixtures/unblocked-learned-row-not-folded.wcsp");
    assert_ne!(result, SolveResult::Infeasible);
}

/// Minimization removed a literal with a clausal reason whose sign it read
/// from the trail, where the column is 1, while the resolvent reads it as an
/// implicit zero of a table: the reason doubled the literal instead of
/// cancelling it. GitHub run 49373178547, instance 939.
#[test]
fn minimize_reads_an_implicit_zero_where_the_resolvent_does() {
    let result = solve_perturbed("instances/fixtures/minimize-implicit-zero-literal.wcsp");
    assert_ne!(result, SolveResult::Infeasible);
}
