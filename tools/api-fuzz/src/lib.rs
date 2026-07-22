//! Model-aware generation and validation of incremental VAC solver API traces.

pub mod derive;
pub mod execute;
pub mod generate;
pub mod minimize;
pub mod mutate;
pub mod oracle;
pub mod program;
pub mod state;

pub use derive::{Derived, derive};
pub use execute::{
    ExecuteConfig, ExecutionFailure, ExecutionReport, SolveCheckpoint, check_determinism, execute,
    is_finding,
};
pub use generate::{GenerateConfig, generate};
pub use minimize::{MinimizeError, minimize_failure};
pub use mutate::mutate;
pub use oracle::{
    DualValidationError, ProofCheck, proof_checker_available, validate_pure_lp_dual, verify_proof,
};
pub use program::ApiProgram;
pub use state::{ModelError, ModelState, RejectKind, program_is_valid};
