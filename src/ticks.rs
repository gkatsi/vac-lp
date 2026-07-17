//! Deterministic time via compile-time tick costs (§6.1).

/// Tick cost model constants. Adjusted via the calibration tool (§7.3).
pub mod costs {
    /// Knapsack sort: α·n·log₂(n) + β·n where n = free variables
    pub const KNAPSACK_SORT_ALPHA: u64 = 1;
    pub const KNAPSACK_SORT_BETA: u64 = 1;
    /// Constraint propagation: α·nnz + β  (nnz = non-zeros in row)
    pub const PROP_ALPHA: u64 = 2;
    pub const PROP_BETA: u64 = 5;
    /// Resolution step: α·nnz + β  (nnz = non-zeros in explaining constraint)
    pub const RESOLUTION_ALPHA: u64 = 3;
    pub const RESOLUTION_BETA: u64 = 5;
    /// EPT application: α·n  (n = dirty variables in direction)
    pub const EPT_ALPHA: u64 = 2;
    /// F∅IC: per-constraint overhead during preprocessing
    pub const F0IC_CONSTRAINT_BETA: u64 = 5;
    /// VAC iteration fixed overhead
    pub const VAC_ITERATION: u64 = 100;
    /// Constraint fold behind the wall: α·nnz + β. Charged once per (geometric)
    /// refold, which rewrites the working matrix + CSC over all `nnz` original
    /// entries.
    pub const FOLD_ALPHA: u64 = 2;
    pub const FOLD_BETA: u64 = 5;
    /// Guided propagation replay: per saved/checked literal and per batch.
    pub const REPLAY_ALPHA: u64 = 1;
    pub const REPLAY_BETA: u64 = 1;
    /// Eager box-pair waste sweep after an applied direction: α per dirty
    /// slack row visited.
    pub const DOMAIN_WASTE_SWEEP_ALPHA: u64 = 1;
}

/// Deterministic tick counter for budget-bounded solving.
pub struct TickCounter {
    elapsed: u64,
    budget: u64, // u64::MAX = unlimited
}

impl TickCounter {
    pub fn new(budget: u64) -> Self {
        Self { elapsed: 0, budget }
    }

    pub fn unlimited() -> Self {
        Self {
            elapsed: 0,
            budget: u64::MAX,
        }
    }

    #[inline(always)]
    pub fn charge(&mut self, amount: u64) {
        self.elapsed = self.elapsed.saturating_add(amount);
    }

    #[inline(always)]
    pub fn budget_exceeded(&self) -> bool {
        self.elapsed >= self.budget
    }

    pub fn elapsed(&self) -> u64 {
        self.elapsed
    }

    pub fn reset(&mut self) {
        self.elapsed = 0;
    }
}
