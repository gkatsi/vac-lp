//! The isolating parent and the `--replay` child speak the same protocol.
//!
//! `isolate.rs` tests the parent against stand-in children — a child that
//! hangs, one that dies on a signal, one that talks too much — because those
//! are the outcomes a real solver run will not produce on demand. This tests
//! the other half: that the real binary, run as a child, says something the
//! parent understands.

use std::path::Path;
use std::time::Duration;

use vac_api_fuzz::{GenerateConfig, Isolated, generate, replay_command, run_isolated};

fn proof_checker() -> Option<&'static Path> {
    let veripb = Path::new("veripb");
    if vac_api_fuzz::proof_checker_available(veripb) {
        Some(veripb)
    } else {
        eprintln!("skipping: veripb is not available");
        None
    }
}

#[test]
fn a_child_replays_a_program_and_reports_what_it_checked() {
    let Some(veripb) = proof_checker() else {
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("program.ndjson");
    let program = generate(
        7,
        GenerateConfig {
            max_actions: 12,
            ..GenerateConfig::default()
        },
    );
    program.write_ndjson(&trace).unwrap();

    let command = replay_command(
        Path::new(env!("CARGO_BIN_EXE_vac-api-fuzz")),
        &trace,
        directory.path(),
        veripb,
        &[],
    );
    let outcome = run_isolated(command, Duration::from_secs(120)).unwrap();
    let Isolated::Passed {
        checkpoints,
        proofs,
    } = outcome
    else {
        panic!("a generated program should pass its oracles in a child: {outcome:?}");
    };
    // The counts are the point: an isolating campaign never sees the solves
    // itself, and reports what the child checked on its behalf.
    assert!(checkpoints > 0, "the child reported no solve checkpoints");
    assert_eq!(proofs, 1, "the child reported no proof");
}

/// A child given a program it cannot run reports a classification, not a crash
/// of its own — and the parent reads it back as one.
#[test]
fn a_child_reports_a_failure_the_parent_can_classify() {
    let Some(veripb) = proof_checker() else {
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("not-a-program.ndjson");
    std::fs::write(&trace, "{\"record\":\"solve\"}\n").unwrap();

    let command = replay_command(
        Path::new(env!("CARGO_BIN_EXE_vac-api-fuzz")),
        &trace,
        directory.path(),
        veripb,
        &[],
    );
    let outcome = run_isolated(command, Duration::from_secs(60)).unwrap();
    // A trace with no header is not a program at all, so the child refuses it
    // before running anything. Whatever it says, the parent must come back with
    // a verdict rather than a mystery.
    assert!(outcome.is_failure(), "{outcome:?}");
    assert!(
        !outcome.kind().is_empty() && outcome.kind() != "Passed",
        "{outcome:?}"
    );
}
