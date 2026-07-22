//! Coverage-guided frontend over the same action engine as the deterministic
//! runner.
//!
//! libFuzzer supplies bytes; the shared generator decodes them into a valid API
//! program and the shared executor runs it. Only the cheap in-process oracles
//! run here — incumbent witnesses, the API-contract mirror, the exact dual
//! validator in pure-LP mode, and panics. VeriPB is an external process per
//! program, so proof checking belongs to the second stage that revisits saved
//! corpus entries:
//!
//! ```text
//! cargo +nightly fuzz run api_program
//! cargo run -p vac-api-fuzz -- --corpus-dir fuzz/corpus/api_program
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use vac_api_fuzz::{
    ExecuteConfig, GenerateConfig, execute_in_memory, generate_from_bytes, is_finding,
    program_is_valid,
};

fuzz_target!(|data: &[u8]| {
    let program = generate_from_bytes(data, GenerateConfig::default());
    // The decoder's own contract, checked on every input because a decoder that
    // starts emitting invalid programs would otherwise show up as a flood of
    // solver findings.
    assert!(program_is_valid(program.actions()), "decoded an invalid program");

    let config = ExecuteConfig::new("veripb").without_proof();
    if let Err(failure) = execute_in_memory(&program, &config) {
        // A non-finding is a rejected input, not a defect. Everything else is
        // reported by panicking, which is how libFuzzer is told to keep the
        // bytes: `--corpus-dir` then re-runs them under the full oracles.
        assert!(!is_finding(failure.kind), "{failure}");
    }
});
