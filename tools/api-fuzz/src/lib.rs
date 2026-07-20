//! Model-aware generation and validation of incremental VAC solver API traces.

pub mod execute;
pub mod generate;
pub mod oracle;
pub mod program;
pub mod state;

pub use execute::{ExecutionFailure, ExecutionReport, SolveCheckpoint, execute};
pub use generate::{GenerateConfig, generate};
pub use oracle::{DualValidationError, ProofCheck, validate_pure_lp_dual, verify_proof};
pub use program::ApiProgram;
pub use state::{ModelError, ModelState};
