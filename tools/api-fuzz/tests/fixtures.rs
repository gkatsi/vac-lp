//! Every committed incremental fixture, run under the harness's oracles.
//!
//! `tests/api_trace_tests.rs` in `vac-lp` replays each fixture and asserts only
//! that it returns. A fixture is kept because it once broke something, so that
//! is a low bar: a fixture that replays cleanly can still report a bound its
//! proof does not certify, or no longer reach the state it was kept for. This
//! runs each one through `execute`, with the proof, witness, dual and
//! observation oracles a campaign applies.

use std::path::{Path, PathBuf};

use vac_api_fuzz::{ApiProgram, ExecuteConfig, execute};

/// Fixtures the harness cannot run, with the failure that says so. Each is a
/// limit of the harness, not a finding, and is listed so that lifting the limit
/// or changing the fixture is noticed here rather than silently absorbed.
const OUT_OF_SCOPE: &[(&str, &str, &str)] = &[
    (
        "conflict-reintroduced-fixed-var-double-fold.ndjson",
        "MalformedTrace",
        "minimized outside the harness: its rows carry neither a result ID nor an alias",
    ),
    (
        "load-worked-example.json",
        "UnsupportedSetup",
        "starts from a loaded model, and the executor runs empty-model traces only",
    ),
    (
        "modify-after-solve.json",
        "MalformedTrace",
        "names its variables by alias, and the model mirror takes numeric IDs",
    ),
];

fn fixtures() -> Vec<PathBuf> {
    let directory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../instances/incremental-fixtures");
    let mut fixtures: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            (name.ends_with(".ndjson") || name.ends_with(".json"))
                && !name.ends_with(".observations.json")
        })
        .collect();
    fixtures.sort();
    assert!(!fixtures.is_empty(), "incremental fixture corpus is empty");
    fixtures
}

#[test]
fn every_incremental_fixture_passes_the_oracles() {
    let config = ExecuteConfig::new();
    let mut unexpected = Vec::new();
    for fixture in fixtures() {
        let name = fixture.file_name().unwrap().to_str().unwrap().to_owned();
        let out_of_scope = OUT_OF_SCOPE.iter().find(|(listed, ..)| *listed == name);
        // A minimized fixture usually has certificate collection stripped, which
        // would fail the proof oracle for a reason that belongs to the fixture.
        let program = ApiProgram::read(&fixture)
            .unwrap_or_else(|error| panic!("{name}: {error}"))
            .collecting_certificates();
        let trace = tempfile::NamedTempFile::new().unwrap();
        let outcome = execute(&program, trace.path(), &config);
        match (outcome, out_of_scope) {
            (Ok(report), None) => {
                if report.checkpoints.is_empty() {
                    unexpected.push(format!("{name}: no solve was checked"));
                }
                // With the checker linked, every solve's bound is certified; a
                // solve that produced no proof is a skipped oracle, not a pass.
                if config.proof && report.proofs() != report.checkpoints.len() {
                    unexpected.push(format!(
                        "{name}: {} of {} solves certified",
                        report.proofs(),
                        report.checkpoints.len()
                    ));
                }
            }
            (Err(failure), Some((_, kind, _))) if failure.kind == *kind => {}
            (Ok(_), Some((_, kind, why))) => unexpected.push(format!(
                "{name}: listed as out of scope ({why}, expecting {kind}) but it now passes"
            )),
            (Err(failure), _) => {
                unexpected.push(format!("{name}: {}: {}", failure.kind, failure.message))
            }
        }
    }
    assert!(unexpected.is_empty(), "{}", unexpected.join("\n"));
}

#[test]
fn every_out_of_scope_entry_names_a_fixture() {
    let names: Vec<_> = fixtures()
        .iter()
        .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
        .collect();
    for (listed, ..) in OUT_OF_SCOPE {
        assert!(
            names.iter().any(|name| name == listed),
            "{listed} is not a fixture"
        );
    }
}
