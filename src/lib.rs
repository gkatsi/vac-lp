pub mod api_trace;
mod assign;
pub mod clauses;
pub mod conflict;
pub mod constraint_slack;
pub mod cuts;
pub mod debug;
pub mod direction_log;
pub mod dyadic;
pub mod ept;
pub mod feasibility_lp;
pub mod ffi;
pub mod flat_probe;
#[cfg(feature = "highs")]
pub mod highs;
pub mod knapsack;
pub mod lp_parser;
#[cfg(feature = "mem-profile")]
pub mod memprof;
pub mod oracle_log;

/// Evaluate `$e`, and under `mem-profile` note as `$name` the heap it left
/// allocated (live after less live before).
#[macro_export]
macro_rules! mem_built {
    ($name:expr, $e:expr) => {{
        #[cfg(feature = "mem-profile")]
        let __before = $crate::memprof::live();
        let __value = $e;
        #[cfg(feature = "mem-profile")]
        $crate::memprof::note($name, $crate::memprof::live().saturating_sub(__before));
        __value
    }};
}
pub mod model;
pub mod nested;
pub mod prooflog;
pub mod propagation;
pub mod propagator;
pub mod queue;
pub mod rational;
pub mod reduced_costs;
pub mod scalar;
pub(crate) mod slack_literals;
pub mod slack_rows;
pub mod solver;
pub mod sparse;
pub mod stamp;
pub mod table;
pub mod ticks;
pub mod trace;
pub mod trail;
pub mod vac;
pub mod wcsp;
