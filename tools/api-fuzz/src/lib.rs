//! Model-aware generation and validation of incremental VAC solver API traces.

pub mod coverage;
pub mod derive;
pub mod execute;
pub mod ffi_check;
pub mod generate;
pub mod isolate;
pub mod minimize;
pub mod mutate;
pub mod oracle;
pub mod program;
pub mod state;

pub use coverage::{ActionKind, Coverage, StateClass};
pub use derive::{Derived, derive};
pub use execute::{
    ExecuteConfig, ExecutionFailure, ExecutionReport, SolveCheckpoint, check_determinism,
    completed_trace, execute, execute_in_memory, is_finding,
};
pub use ffi_check::{FfiOutcome, check_ffi_contract};

/// The scalar backend this binary was built against. A trace's observations are
/// this backend's — two backends agree on whether a bound is *valid*, not on
/// which bound a tick budget stops at — so anything that records or compares
/// them has to say which one produced it.
pub const fn backend() -> &'static str {
    if cfg!(feature = "dyadic") {
        "dyadic"
    } else {
        "rational"
    }
}

/// The name a sibling binary built against the other backend goes by, for
/// `--other-backend` discovery.
pub const fn other_backend() -> &'static str {
    if cfg!(feature = "dyadic") {
        "rational"
    } else {
        "dyadic"
    }
}
pub use generate::{Choices, GenerateConfig, generate, generate_from_bytes, generate_with};
pub use isolate::{DEFAULT_TIMEOUT, Isolated, read_verdict, replay_command, run_isolated};
pub use minimize::{MinimizeError, Reproducer, minimize_failure, minimize_failure_with};
pub use mutate::mutate;
#[cfg(feature = "checker")]
pub use oracle::verify_proof;
pub use oracle::{DualValidationError, ExpectedConclusion, ProofCheck, validate_pure_lp_dual};
pub use program::ApiProgram;
pub use state::{ModelError, ModelState, RejectKind, program_is_valid};
