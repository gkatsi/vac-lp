//! Model-aware generation and validation of incremental VAC solver API traces.

pub mod generate;
pub mod program;
pub mod state;

pub use generate::{GenerateConfig, generate};
pub use program::ApiProgram;
pub use state::{ModelError, ModelState};
