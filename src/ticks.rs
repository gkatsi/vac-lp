//! Deterministic time via compile-time tick costs (§6.1).

/// Tick cost model constants.
///
/// Fitted so that **one tick is one nanosecond** on the calibration workload
/// (`problem.lp`, dyadic, this machine). The unit is a convenience, not a
/// promise: `vac-calibrate` reports about 1.0 ns/tick per region there, and
/// roughly 11× that on `af-synthesis`, whose propagation is memory-bound. No
/// choice of constants removes that — it is a property of the instance, not of
/// the cost model. What the fit does guarantee is that the regions stay in
/// proportion *within* a run, which is what a deterministic budget needs.
///
/// Re-fit with `vac-calibrate <instances...>` and the span coverage report: a
/// region reading far from the others' ns/tick is mis-scaled, and one with a
/// low R² is missing a term. Constants are relative to each other; scaling them
/// all by a common factor only changes what a budget number buys.
pub mod costs {
    /// Knapsack sort: α·n·log₂(n) + β·n where n = free variables
    pub const KNAPSACK_SORT_ALPHA: u64 = 7;
    pub const KNAPSACK_SORT_BETA: u64 = 7;
    /// Constraint propagation: α·nnz per forcing scan, β per propagator call.
    pub const PROP_ALPHA: u64 = 3;
    pub const PROP_BETA: u64 = 8;
    /// Resolution step: α·nnz + β  (nnz = non-zeros in explaining constraint)
    pub const RESOLUTION_ALPHA: u64 = 21;
    pub const RESOLUTION_BETA: u64 = 34;
    /// EPT application: α·n  (n = dirty variables in direction)
    pub const EPT_ALPHA: u64 = 19;
    /// F∅IC: per-constraint overhead during preprocessing
    pub const F0IC_CONSTRAINT_BETA: u64 = 44;
    /// VAC iteration fixed overhead
    pub const VAC_ITERATION: u64 = 100;
    /// Constraint fold behind the wall: α·nnz + β. Charged once per (geometric)
    /// refold, which rewrites the working matrix + CSC over all `nnz` original
    /// entries. Not exercised by the calibration runs (the fold fires once, at
    /// the root); priced as a matrix scan, like propagation's forcing pass.
    pub const FOLD_ALPHA: u64 = 3;
    pub const FOLD_BETA: u64 = 8;
    /// Guided propagation replay: α per literal re-checked, β per batch. This
    /// prices the propagator calls the replay drives, which is why it is far
    /// above the collection cost below despite both being "per literal".
    pub const REPLAY_ALPHA: u64 = 29;
    pub const REPLAY_BETA: u64 = 29;
    /// Replay collection: α per trail entry copied into the replay list. Split
    /// from `REPLAY_ALPHA` because the two differ by ~7× — copying a trail entry is
    /// not re-running a propagator, and one constant cannot price both.
    pub const REPLAY_COLLECT_ALPHA: u64 = 4;

    // ── Conflict analysis, outside the resolution steps ──────────────────────
    //
    // `RESOLUTION_*` above prices one resolution against the explaining row it
    // reads. It does not price the walk that finds those rows, nor the work
    // done once per analysis around the loop. Both scale with quantities no
    // reason row determines, so no value of `RESOLUTION_ALPHA` expresses them.
    // On the calibration workload the walk is 77% of the resolution loop's
    // time, so leaving it unpriced put that region 15× off the others.

    /// Resolution trail walk: α per trail entry above the wall. The loop visits
    /// every entry in `(wall, trail.len())` and resolves only those with a
    /// non-zero direction coefficient, so its cost carries a trail-length term
    /// independent of how many resolutions actually happen.
    pub const CA_TRAIL_SCAN_ALPHA: u64 = 2;
    /// Direction reset: α per entry cleared (the previous analysis's support).
    pub const CA_RESET_ALPHA: u64 = 4;
    /// Conflict analysis fixed overhead, per analysis.
    pub const CA_BETA: u64 = 20;
    /// Reason marking: α·nnz over the row being marked.
    pub const CA_MARK_ALPHA: u64 = 3;
    /// Candidate scoring: α per direction entry scanned (variables and slacks)
    /// plus a sort of the breakpoints, σ·b·log₂(b) over the b breakpoints built.
    pub const CA_SCORE_ALPHA: u64 = 2;
    pub const CA_SCORE_SORT_ALPHA: u64 = 2;
    /// Effective-RHS fold: α per direction variable folded. Prices the two
    /// sites that run the identical walk — the final `R ≤ 0` check and the gate
    /// `score_candidate` applies before it builds any breakpoints.
    pub const CA_RHS_ALPHA: u64 = 1;

    // ── Column-indexed work ──────────────────────────────────────────────────
    //
    // Every constant above prices a *row*: `n · ALPHA + BETA` over the non-zeros
    // of one constraint. Fixing a variable is the other direction — it walks the
    // variable's column, patching the slack of every row containing it and then
    // re-enqueueing those rows. Both passes are O(degree(j)), and on an instance
    // with high column degree they dominate: `a2864-99blp`'s root closure spends
    // 68 ms where a purely row-indexed model accounts for 2.

    /// Applying one fixing across its column: α per column entry, for **one**
    /// pass. A site that patches the slack and then re-enqueues the affected
    /// rows walks the column twice and charges `2 · degree · α`; the root
    /// closure, which enqueues every row separately, walks it once. Pricing a
    /// single pass keeps one constant for one kind of work.
    ///
    /// Fitted on `a2864-99blp`, whose root closure is 97.6% this charge point:
    /// 37.4 M column entries in 68.1 ms, or 1.82 ns each. A scattered
    /// read-modify-write into three constraint-indexed arrays, so it prices
    /// above `PROP_ALPHA`'s sequential row scan, as expected.
    pub const FIX_COLUMN_ALPHA: u64 = 2;

    // ── Reduced-cost fixing ──────────────────────────────────────────────────
    //
    // The rc-fixing scan runs once per successful EPT step and is the dominant
    // cost of an upper-bound run — 25% of `problem.lp --upper-bound 200000`
    // before it was priced at all, which is why ticks used to undercount that
    // path by a third.

    /// Post-step gate: α per dirty variable folded into the scan's bound,
    /// β per step to rebuild the fixing threshold. Measured 2.35 ns per dirty
    /// variable — a scattered read of the variable's reduced cost, so above the
    /// scan's sequential 3 ns per *two* columns. β is not separately
    /// identifiable here (every step folds thousands of dirty variables, so the
    /// fit cannot separate the two terms) and is priced from what the threshold
    /// construction does: one representability test and one subtraction.
    pub const RC_FIX_GATE_ALPHA: u64 = 2;
    pub const RC_FIX_GATE_BETA: u64 = 16;
    /// Post-step column scan: α per column still unfixed. One `f64` filter
    /// comparison each, and the exact test on the few that survive it. At
    /// 3.34 ns per column against a 16-byte reduced cost, this is now a
    /// streaming cost rather than a decision cost.
    pub const RC_FIX_COLUMN_ALPHA: u64 = 3;
    /// Full scan over every column (the root and post-F∅IC passes): α per
    /// column. Twice `RC_FIX_COLUMN_ALPHA` because it has no filter — every
    /// column pays the exact comparison, measured 7.4 ns against 3.34.
    pub const RC_FIX_FULL_ALPHA: u64 = 7;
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
