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
    /// Knapsack sort: α per p·log₂(p) comparison-unit, p = the variables
    /// sorted: the whole row when it is short, else each prefix the scan
    /// reached.
    pub const KNAPSACK_SORT_ALPHA: u64 = 7;
    /// Knapsack selection: α per variable of a long row compared against the
    /// prefix of smallest ratios, n = the row's length less the prefix's.
    /// 4.5 ns per variable on scpn2.
    pub const KNAPSACK_SELECT_ALPHA: u64 = 5;
    /// Knapsack weighted selection: α per variable passed over, n = the part's
    /// length summed over the partitioning rounds, plus the variables outside
    /// the window that the margin pass reads (or the row's length, for a row
    /// found to have one ratio). 5.4 ns per variable on pb-fit2d, n3div36,
    /// supportcase19 and KE_610_007.
    pub const KNAPSACK_PARTITION_ALPHA: u64 = 5;
    /// The two passes the knapsack makes over every variable on every call —
    /// the sign transform on the way in, the reduced-cost pricing loop on the
    /// way out. One constant covers both deliberately: they run the same
    /// number of times on every call, so no workload separates them and a
    /// constant each would be unidentifiable.
    pub const KNAPSACK_LINEAR_ALPHA: u64 = 5;
    /// The sort-free pre-pass that decides whether a knapsack solve can deduce
    /// anything at all: one read of every entry in the row, cheaper per entry
    /// than the greedy fill because it neither transforms nor writes.
    pub const KNAPSACK_INERT_ALPHA: u64 = 2;
    /// Greedy fill, per entry the scan actually reached. It breaks at the
    /// split variable, typically far short of n, so this is charged after the
    /// loop against its true trip count rather than up front against n.
    pub const KNAPSACK_SCAN_ALPHA: u64 = 2;
    /// EPT breakpoints: α per breakpoint, n = direction entries with a
    /// non-zero coefficient, for building them and finding the first.
    /// Conflict analysis pays it once per candidate it scores; the selected
    /// candidate's step is not computed again. 21.6 ns per breakpoint on
    /// 1UBI.13p.19aa and scen07.
    pub const EPT_BREAKPOINT_ALPHA: u64 = 20;
    /// EPT sweep: α per breakpoint past the first, n = those breakpoints, for
    /// selecting the one where the slope runs out. Paid only by a direction
    /// whose slope is still positive past its first breakpoint. Not fitted:
    /// the difference between the build-and-sweep constant it was split from
    /// (33.7 ns) and the build's fit, since no instance measured sweeps
    /// enough to time it.
    pub const EPT_SWEEP_ALPHA: u64 = 12;
    /// The end of a flat optimum under the interior step rule: one pass over
    /// the breakpoints for the least one past the step, an exact comparison
    /// each. Not fitted: a guess below the build pass (`EPT_BREAKPOINT_ALPHA`),
    /// which also reads a reduced cost and divides.
    pub const EPT_FLAT_END_ALPHA: u64 = 4;
    /// The interval of optimal dual steps: one pass over every variable,
    /// after the greedy scan, for the weight tied at the split and the next
    /// ratio above it.
    pub const KNAPSACK_INTERVAL_ALPHA: u64 = 2;
    /// Constraint propagation: α·nnz per forcing scan, β per propagator call.
    pub const PROP_ALPHA: u64 = 3;
    pub const PROP_BETA: u64 = 8;
    /// Resolution step: α·nnz + β  (nnz = non-zeros in explaining constraint)
    pub const RESOLUTION_ALPHA: u64 = 21;
    pub const RESOLUTION_BETA: u64 = 34;
    /// EPT application: α·n  (n = dirty variables in direction). Writing the
    /// updates a precheck left in the buffers, 4.4 ns each on 1UBI.13p.19aa
    /// and scen07; the precheck is priced apart.
    pub const EPT_ALPHA: u64 = 4;
    /// EPT precheck: α per direction entry (variables with a non-zero
    /// coefficient, and slacks) whose update a precheck computes. The step
    /// computation runs one or several, and the application one more when the
    /// step it is given was not the last one prechecked. 12.4 ns per entry on
    /// 1UBI.13p.19aa and scen07, reading the direction gathered into one list
    /// (32.6 ns when it read the dense arrays).
    pub const EPT_PRECHECK_ALPHA: u64 = 12;
    /// F∅IC: per-constraint overhead during preprocessing
    pub const F0IC_CONSTRAINT_BETA: u64 = 44;
    /// F∅IC: α per column entry visited to schedule the rows that share a
    /// column with a row whose step moved the bound. Uncalibrated.
    pub const F0IC_WAKE_ALPHA: u64 = 2;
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
    /// Retraction (*Experimental* `retract`): α per suffix entry
    /// tested, per column entry of a retracted or changed variable marked,
    /// and per kept entry pushed back.
    pub const RETRACT_SWEEP_ALPHA: u64 = 1;
    pub const RETRACT_TAINT_ALPHA: u64 = 1;
    pub const RETRACT_KEEP_ALPHA: u64 = 1;
    /// Not a charge point: the price the decision to retract puts on each
    /// family entry a retraction will read, a watcher walked and a short
    /// clause searched (`CLAUSE_WATCH_ALPHA + 2 * CLAUSE_SEARCH_ALPHA`).
    pub const RETRACT_RECHECK_ALPHA: u64 = CLAUSE_WATCH_ALPHA + 2 * CLAUSE_SEARCH_ALPHA;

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
    /// Reason marking: α·nnz over the row being marked. A stamp write per
    /// entry, scattered across an array indexed by variable and far larger
    /// than L2, so it costs a miss rather than a store: 12.7 ns measured.
    pub const CA_MARK_ALPHA: u64 = 13;
    /// Direction seeding: α per entry of the conflicting row written into the
    /// direction. A second pass over the same row as the marking above, priced
    /// separately because it is the dearer of the two: a scattered write into a
    /// variable-indexed array too large for L2 plus a dirty-list push, against
    /// marking's single stamp: 21.7 ns measured against the marking's 12.7.
    pub const CA_SEED_ALPHA: u64 = 22;
    /// Effective-RHS fold: α per direction variable. The gate `score_candidate`
    /// applies before building any breakpoints walks a candidate's list,
    /// folding the fixed variables into the RHS and gathering the others for
    /// the step computation: 7.5 ns per entry on 1UBI.13p.19aa and scen07. The
    /// final `R ≤ 0` check reuses the value the gate computed.
    pub const CA_RHS_GATE_ALPHA: u64 = 7;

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

    // ── VAC-loop maintenance ─────────────────────────────────────────────────
    //
    // The bookkeeping around a projection iteration: restoring the working
    // slack, rebuilding or patching the virtual seed segment, choosing the rows
    // to enqueue, and picking the next theta. None of it is propagation or
    // projection, and all of it was uncharged until now — 12.0% of the solve
    // without an upper bound. Each is a bounded scan whose size is known at the
    // charge site. Column fan-out inside them (`on_fix`/`on_unfix`) is priced by
    // `FIX_COLUMN_ALPHA` above, not re-priced here.

    /// Dense slack snapshot copy (`ConstraintSlack::restore_from`): α per
    /// constraint. Three `copy_from_slice` calls over constraint-indexed arrays,
    /// so this is sequential bandwidth and prices well below a scattered column
    /// patch. This is the `O(num_constraints)` shape the cross-instance tick
    /// error was missing (`docs/NOTEBOOK.md`, 2026-07-25).
    pub const SLACK_RESTORE_ALPHA: u64 = 1;
    /// Virtual-seed evaluation, dense rebuild: α per variable passed to
    /// `virtual_seed_value` by the sequential `0..nv` scan. Measured 5.51 ns —
    /// a scattered read of the variable's reduced cost, reached in index order.
    /// Cross-checks against `THETA_SCAN_ALPHA`, which walks the same array with
    /// a different predicate and measures 6.57.
    pub const VSEED_EVAL_ALPHA: u64 = 6;
    /// Virtual-seed evaluation, sparse patch: α per variable in the step's dirty
    /// list. The identical call measures **14.4 ns** here against 5.51 in the
    /// rebuild — same work, but reached through a scattered dirty list rather
    /// than in index order, so it is a separate constant rather than a blend.
    pub const VSEED_PATCH_ALPHA: u64 = 14;
    /// `≤`-side allowance, dense rebuild: α per row visited by the sequential
    /// scan over constraints, alongside the seed rebuild. Most rows have no
    /// multiplier and return at once.
    pub const LE_ALLOWANCE_SCAN_ALPHA: u64 = 2;
    /// `≤`-side allowance, dense rebuild: α per row with a positive multiplier,
    /// which computes `ceil(theta / p)` with exact comparisons.
    pub const LE_ALLOWANCE_EVAL_ALPHA: u64 = 4;
    /// `≤`-side allowance, sparse patch: α per row in the step's dirty slack
    /// list, one scattered read of the multiplier and the row's span and the
    /// evaluation above.
    pub const LE_ALLOWANCE_PATCH_ALPHA: u64 = 10;
    /// `≤`-side allowance, sparse patch: β per call.
    pub const LE_ALLOWANCE_PATCH_BETA: u64 = 100;
    /// `≤`-side allowance: α per literal on a row's slack read for a blocked
    /// row (A) (`--slack-literals`), one scattered read of its block flag.
    pub const LE_ALLOWANCE_LITERAL_ALPHA: u64 = 2;
    /// Virtual segment application: α per trail entry pushed, patched, or
    /// removed while installing the seed segment.
    pub const VSEED_APPLY_ALPHA: u64 = 2;
    /// Bound-consistency closure rebuild, reset: α per constraint. Three
    /// constraint-indexed arrays copied back to their base values, so a
    /// sequential `memcpy` of a scalar each rather than any per-entry work.
    pub const BC_REBUILD_RESET_ALPHA: u64 = 1;
    /// Bound-consistency closure rebuild, initial enqueue: α per constraint. The
    /// rebuild starts from an empty state, so every constraint is enqueued
    /// unconditionally — a queue push and a membership-flag write each.
    pub const BC_REBUILD_ENQUEUE_ALPHA: u64 = 1;
    /// Per-iteration enqueue scan: α per constraint visited. A visited
    /// constraint is tested for a blocked flag and its quiet and seed state,
    /// reads of constraint-indexed arrays in ascending order.
    ///
    /// Identified exactly by the upper-bound run, where the row probe below
    /// never fires: 1777 scans charging 7033 items each — `num_constraints`,
    /// with no probe term — took 25.7 ms, or 2.05 ns per constraint.
    pub const ENQUEUE_SCAN_ALPHA: u64 = 2;
    /// Seeded queue order (`--queue-seed`): α per pending occurrence or
    /// knapsack offer shuffled, one SplitMix64 draw and a swap. Not yet
    /// calibrated.
    pub const QUEUE_SHUFFLE_ALPHA: u64 = 2;
    /// Enqueue scan bitmap walk: α per 64-row word of the rows to visit, each
    /// the union of three words (pending, `≤` side, seeded). Not yet
    /// calibrated.
    pub const ENQUEUE_WORD_ALPHA: u64 = 1;
    /// Seeded rows, incrementally: α per column entry of a seed entering or
    /// leaving the seed base, each setting one row's bit — after comparing
    /// the row's two activity ranges when the seed leaves. A random access
    /// per entry; not separately calibrated.
    pub const SEED_ROW_COUNT_ALPHA: u64 = 3;
    /// Seeded rows, on a seed-base rebuild: α per constraint, one comparison
    /// of the row's activity range in the seed base and at the root over four
    /// constraint-indexed arrays. Sequential, like [`SLACK_RESTORE_ALPHA`];
    /// not separately calibrated.
    pub const SEEDED_ROW_SCAN_ALPHA: u64 = 1;
    /// Root slack range snapshot: α per constraint whose range is taken, one
    /// subtraction over two constraint-indexed arrays: every row after a fresh
    /// root closure, the new rows when rows are added. Sequential, like
    /// [`SLACK_RESTORE_ALPHA`]; not separately calibrated.
    pub const ROOT_RANGE_ALPHA: u64 = 1;
    /// Root slack range patch: α per column entry of a literal the root
    /// closure gains, each re-reading one row's range. A scattered access per
    /// entry, priced like [`FIX_COLUMN_ALPHA`]; not separately calibrated.
    pub const ROOT_RANGE_PATCH_ALPHA: u64 = 2;
    /// Enqueue scan knapsack filter: α per woken row whose cached witness, a
    /// free literal covering the row, is tested before the row is queued.
    /// Not yet calibrated; one row entry, one reduced cost and a few compares.
    pub const ENQUEUE_WITNESS_ALPHA: u64 = 4;
    /// Waking rows after a projection: α per column entry of a variable whose
    /// reduced cost the step changed, each clearing one row's quiet stamp.
    /// Not yet calibrated; priced like the column fan-out of a fixing.
    pub const QUIET_WAKE_ALPHA: u64 = 2;
    /// Theta schedule: α per variable scanned for the largest reduced cost below
    /// the current theta. Measured 6.57 ns: two reduced-cost reads, a max and
    /// three comparisons, over an array too large for L2.
    pub const THETA_SCAN_ALPHA: u64 = 7;
    /// Reduced-cost buckets of the θ schedule: α per bucket entry read when
    /// lowering θ (a key and a reduced cost, both reached at random).
    /// Fitted 9.2–9.8 ns/entry (2026-11-11).
    pub const BUCKET_READ_ALPHA: u64 = 10;
    /// Reduced-cost buckets: α per column when the lists are rebuilt from
    /// the keys, a sequential read and a push. Fitted 1.5 ns/column
    /// (2026-11-11).
    pub const BUCKET_RELIST_ALPHA: u64 = 2;
    /// Seed segment put back in variable order after θ is lowered by a
    /// patch: α per entry (a sort of small integers and a position write).
    /// Uncalibrated.
    pub const VSEED_SORT_ALPHA: u64 = 4;
    /// Perturbation: α per row scanned for a nonzero multiplier. Not fitted.
    pub const PERTURB_SCAN_ALPHA: u64 = 2;
    /// Perturbation: α per nonzero of a row whose multiplier is moved, an
    /// exact projection of the row onto the reduced costs. Not fitted.
    pub const PERTURB_ROW_ALPHA: u64 = 20;
    /// Perturbation: α per column and row of the dual solution copied when it
    /// is the best so far. Not fitted.
    pub const PERTURB_KEEP_ALPHA: u64 = 2;
    /// Averaging two dual solutions: α per column and row of the midpoint.
    /// Not fitted.
    pub const PERTURB_AVERAGE_ALPHA: u64 = 4;
    // ── Warm-start revalidation ──────────────────────────────────────────────
    //
    // Run once per `solve()` when the model has been edited since the last one.
    // It rebuilds the dual from the stored row multipliers in wide rational
    // arithmetic and then re-prices every row against a knapsack relaxation.
    // The knapsack calls charged a *discarded* counter until now, so this whole
    // phase — 13.3 ms of `problem.lp --upper-bound 200000`, 429 ns/tick — was
    // outside every budget while still emitting trace events.

    /// Warm-start dual rebuild: α per matrix entry visited, for **one** pass.
    /// Both sites charge it separately — the multiplier accumulation into
    /// `signed` and the knapsack's per-row candidate build — because each
    /// performs one wide-rational multiply-add per entry.
    ///
    /// Fitted on the accumulation walk, which isolates it: 323,505 entries in
    /// 7.30/9.24/8.96 ms over three runs, a median 27.7 ns each. That is an
    /// order above `PROP_ALPHA`'s row scan because every entry costs a
    /// `Rational` multiply and add — gcd normalization, not a machine word —
    /// and lands in `signed` by a scattered write. The candidate build rides
    /// along on 631 of those entries, 0.2% of the constant's traffic.
    pub const WARM_START_ROW_ALPHA: u64 = 27;
    /// Warm-start per-variable pass: α per variable per pass over `signed`.
    /// Three passes run (unit rows, objective, ceiling transfer) and are
    /// charged together at one point rather than three points pricing the
    /// identical walk; the caller's `set_signed` install is a fourth pass and
    /// charges separately because it runs only when the rebuild succeeds.
    /// Measured 1.65 ns per variable per pass: two of the three passes skip
    /// every unfixed variable after one lookup.
    pub const WARM_START_VAR_ALPHA: u64 = 2;
    /// Warm-start reconstruction failure: α per variable. The fallback path
    /// collects the fixed assignments, allocates a fresh `ReducedCosts` over
    /// every variable and constraint, and re-banks the fixings. Measured
    /// 8.4 ns per variable — allocation and initialization, which is why it is
    /// four times a rational pass rather than a fraction of one.
    pub const WARM_START_FALLBACK_ALPHA: u64 = 8;
    /// Warm-start sign-feasibility scan: α per row. One sequential read of the
    /// row's multiplier and a comparison, measured 0.43 ns — below the integer
    /// floor, so this is priced at the minimum and over-charges ~2×. The whole
    /// scan is 7 k ticks against the rebuild's 7 M, so the rounding is inert.
    ///
    /// Charged up front for the whole scan although a sign-infeasible row can
    /// end it early. Like `CA_TRAIL_SCAN_ALPHA`, this approximates a bounded
    /// loop that normally runs to completion, rather than billing for a
    /// distinct expensive phase that is frequently skipped — the knapsack loop
    /// below is the latter and charges per row.
    pub const WARM_START_SIGN_ALPHA: u64 = 1;

    /// Working-trail rollback: α per literal popped off the propagated suffix.
    /// The column fan-out of the accompanying `on_unfix` is priced separately by
    /// `FIX_COLUMN_ALPHA`, so this is the pop itself: measured 10.72 ns per
    /// literal including an average column degree of 2.3, hence 8 net.
    pub const TRAIL_POP_ALPHA: u64 = 8;

    // ── Table propagator (local polytope cost functions) ─────────────────────
    //
    // A table owns the marginalization rows of one cost function and replaces
    // row-by-row propagation on them. Its work is indexed by *tuple entries* —
    // a tuple indicator's occurrence in one marginalization row, `arity` per
    // tuple — rather than by row or column. Build, validation, base patch and
    // the tuple skips are fitted (docs/NOTEBOOK.md, "Table propagation for WCSP cost
    // functions"). The propagation constants sit in regions whose item counts
    // move together, so only those regions' overall rates were checked.

    /// Building the table index from the declared rows: α per row entry.
    pub const TABLE_BUILD_ALPHA: u64 = 11;
    /// Checking a declared group against the rows at the start of a solve: α per
    /// row term, each a hash-set or hash-map operation.
    pub const TABLE_VALIDATE_ALPHA: u64 = 16;
    /// Base rebuild: α per tuple entry tested for a support, and per tuple
    /// tested for a seed to 1.
    pub const TABLE_BASE_ALPHA: u64 = 3;
    /// Base patch after a projection: α per tuple entry of a tuple whose seed
    /// changed (and per entry its support search tests), and per row of a value
    /// indicator seeded to 0.
    pub const TABLE_PATCH_ALPHA: u64 = 8;
    /// Table base: α per list entry when the lists of the listed groups are
    /// filtered and sorted into the order a rebuild gives them. Fitted
    /// 6.1 ns/entry (2026-11-11).
    pub const TABLE_RELIST_ALPHA: u64 = 6;
    /// Pass start: α per listed row or tuple filtered and acted on, and in a
    /// full root closure per tuple and row of a group scanned for a fixing.
    pub const TABLE_PASS_ALPHA: u64 = 2;
    /// Tuple removal: α per tuple entry of a row whose value indicator is fixed
    /// to 0, a trail lookup and, for a free tuple, a trail push.
    pub const TABLE_REMOVE_ALPHA: u64 = 3;
    /// A learned row joins the matrix: α per term looked up as a tuple
    /// indicator, and per member row a newly observed tuple is listed under.
    /// Uncalibrated.
    pub const TABLE_OBSERVE_ALPHA: u64 = 3;
    /// Removal of the observed tuples of a row whose value indicator is fixed
    /// to 0 above the root, in a group that derives liveness: α per list node
    /// walked, a trail lookup of its tuple indicator and, for a free one, a
    /// push. Uncalibrated.
    pub const TABLE_OBSERVED_REMOVE_ALPHA: u64 = 4;
    /// The observed tuples of a row whose value indicator is fixed to 1 above
    /// the root, in a group that derives liveness: α per list node walked and
    /// per value indicator of its tuple looked up, to find a tuple whose
    /// values are all 1. Uncalibrated.
    pub const TABLE_OBSERVED_ONE_ALPHA: u64 = 3;
    /// Support sweep: α per member row visited, a lookup of its value
    /// indicator and of its support's tuple indicator. Uncalibrated.
    pub const TABLE_SWEEP_ALPHA: u64 = 3;
    /// A tuple fixed to 1: α per scope position, a trail lookup of the value
    /// indicator and, when it is free, a trail push. Uncalibrated.
    pub const TABLE_TUPLE_ALPHA: u64 = 3;
    /// Support search: α per tuple entry tested, a trail lookup of its tuple
    /// indicator.
    pub const TABLE_SUPPORT_ALPHA: u64 = 4;
    /// Explanation: α per tuple indicator of a row examined for cancellation
    /// against the reason of its removal.
    pub const TABLE_EXPLAIN_ALPHA: u64 = 4;

    // ── Watched clauses (docs/ALGORITHM.md §7.1, "Clauses") ────────────────
    //
    // Fitted with `vac-calibrate`: the watch, search, base and index constants
    // on five MaxSAT/PB instances (docs/NOTEBOOK.md, "Watched clauses",
    // calibration), the `≤`-side constants refitted on nine (2026-11-15,
    // "Retracting instead of replaying", ticks).

    /// A watcher visited when its literal is made false: α per watcher, a
    /// trail lookup of its blocker and, past it, a load of the clause's watches.
    pub const CLAUSE_WATCH_ALPHA: u64 = 13;
    /// Search for a replacement watch: α per literal of the clause read.
    pub const CLAUSE_SEARCH_ALPHA: u64 = 9;
    /// Watches chosen against the base (rebuild, patch, pass start): α per
    /// literal read.
    pub const CLAUSE_BASE_ALPHA: u64 = 2;
    /// `≤` side of a clause: α per literal read when counting its true
    /// literals. Fitted at 14.7 ns per literal (2026-11-15, nine MaxSAT/PB
    /// instances, default configuration, at 2.2 ns/tick).
    pub const CLAUSE_LE_ALPHA: u64 = 6;
    /// Indexing the clauses with a `≤` side by literal (rebuilt with θ or the
    /// base, extended after a step): α per literal indexed.
    pub const CLAUSE_LE_INDEX_ALPHA: u64 = 4;
    /// Reading the `≤` index of a literal for the clauses to check at the
    /// start of a pass (a literal made true by a base patch, since the base,
    /// or by the start check): α per entry read, with a stamp test. Fitted
    /// at 10.6 ns per entry once the clauses queued are priced apart
    /// (`CLAUSE_LE_QUEUED_ALPHA`); before that split the fit read 26–39 ns
    /// per entry and no constant suited ebay and the rest at once.
    pub const CLAUSE_LE_CANDIDATE_ALPHA: u64 = 5;
    /// A clause queued by the start check: α per heap push and pop and per
    /// call of the `≤` check, beyond the literals it reads. Fitted at 19.2 ns
    /// per clause.
    pub const CLAUSE_LE_QUEUED_ALPHA: u64 = 9;
    /// A literal on the propagation queue that the start check looks up in
    /// the `≤` index (made true since the base): α per literal, whether or
    /// not its list is empty. Fitted at about 3.4 ns per literal on wolfram,
    /// where a pass's replay leaves some 17 000 on the queue and nearly all
    /// their lists are empty; unpriced, this walk read 10× its instance's
    /// average rate.
    pub const CLAUSE_LE_SEED_ALPHA: u64 = 2;
    /// Covering explanation: α per scope position of a charged tuple looked up
    /// as a candidate row (its value indicator, position and row), plus the
    /// greedy's pass over the candidates. Uncalibrated.
    pub const TABLE_COVER_ALPHA: u64 = 5;
    /// Support sweep with derived liveness: α per member row visited, a
    /// lookup of its value indicator and, for its residual support, of the
    /// tuple indicator and of one other position's value indicator. Also
    /// prices the bitset sweep's visit of a row (its value and blocked bits);
    /// fitted there at 3.9–4.1 ns/row, region `table_masked_sweep`, pooled
    /// (`vac-calibrate --pool`, 50 to 800). The unmasked sweep is uncalibrated.
    pub const TABLE_DERIVED_SWEEP_ALPHA: u64 = 4;
    /// Support search with derived liveness: α per other position looked up
    /// (one per tuple entry tested at arity 2), with the tuple indicator.
    /// Also prices the residual support's positions beyond the first.
    /// Uncalibrated.
    pub const TABLE_DERIVED_SUPPORT_ALPHA: u64 = 5;
    /// Binary explanation: α per tuple of a row examined for cancellation
    /// against the row of the other position's removed value. Uncalibrated.
    pub const TABLE_BIN_EXPLAIN_ALPHA: u64 = 5;
    /// Bitset support test (binary tables): α per 64-bit word of a row's
    /// bitset ANDed with the other position's mask. Fitted at 2.0–2.8 ns/word
    /// in `table_masked_sweep` (pooled, 50 to 800).
    pub const TABLE_MASK_TEST_ALPHA: u64 = 2;
    /// Domain mask built from the trail, once per pass and domain: α per
    /// value, a lookup of its indicator. Fitted at 1.1–1.3 ns/value, region
    /// `table_mask_build` (pooled, 50 to 800).
    pub const TABLE_MASK_BUILD_ALPHA: u64 = 1;
    /// Row bitsets rebuilt with the base: α per tuple of a binary table, its
    /// base status written to its two rows. Fitted at 4.0–4.1 ns/tuple in
    /// `table_base_rebuild`, jointly with `TABLE_BASE_ALPHA`.
    pub const TABLE_BASE_BITS_ALPHA: u64 = 4;
    /// Blocked rows recorded in the bitset overlays, once per pass: α per
    /// blocked constraint listed. Uncalibrated: no calibration workload
    /// blocked a row.
    pub const TABLE_BLOCKED_SYNC_ALPHA: u64 = 3;
    /// Guided replay of a value or a tuple fixed to 1: α per tuple entry of the
    /// reason row scanned for a tuple fixed to 1, or for the one tuple left.
    pub const TABLE_REPLAY_ALPHA: u64 = 2;
    /// Table DAC: α per tuple entry visited while computing the costs to
    /// project and the extensions that make room for them. Uncalibrated.
    pub const TABLE_DAC_ALPHA: u64 = 4;
    /// A single-row multiplier step requested by a group propagator during
    /// DAC: α per row entry checked and updated in wide arithmetic.
    /// Uncalibrated.
    pub const DUAL_STEP_ALPHA: u64 = 20;
    /// Nested-support detection, indexing: α per row entry turned into a
    /// literal of a closure-reduced support, and per row. Calibrated on 15
    /// MaxSAT and PB instances against F∅IC's rate in the same traces
    /// (docs/NOTEBOOK.md, "Nested-row detection: cheaper search"), as are the
    /// five below; 2.1–4.0 ns per tick before, by instance.
    pub const NESTED_INDEX_ALPHA: u64 = 32;
    /// Nested-support detection, search: α per literal of a queried row whose
    /// column is considered: its length read, against the best column so far.
    pub const NESTED_RAREST_ALPHA: u64 = 1;
    /// Nested-support detection, search: α per probe, of the binary searches
    /// in a column (counted as `⌊log₂ len⌋ + 1` for a column of length `len`)
    /// and of the single probes that reject a column. Mostly cache misses,
    /// and most of the search's time: a joint fit puts nearly all of it here.
    pub const NESTED_LOOKUP_ALPHA: u64 = 14;
    /// Nested-support detection, search: α per column entry read and its
    /// signature compared. The reads stream.
    pub const NESTED_SEARCH_ALPHA: u64 = 1;
    /// Nested-support detection, search: α per support entry of a candidate
    /// superset tested for membership in the queried row. From 0.5 to 5 ns
    /// with the cache footprint of the rows tested.
    pub const NESTED_CONTAIN_ALPHA: u64 = 1;
    /// Nested-support detection, chains: α per entry of a remainder updated
    /// or emitted as a derived row.
    pub const NESTED_CHAIN_ALPHA: u64 = 5;
    /// Near-pair search (`--near-nesting`): α per literal of a queried row
    /// looked up in its column. One binary search where the exact search does
    /// three, but the first pays the cache misses: 22–30 ns against 35–41.
    /// Calibrated on eight instances (docs/NOTEBOOK.md, nested supports), as is
    /// the one below.
    pub const NESTED_NEAR_LOOKUP_ALPHA: u64 = 16;
    /// Near-pair search: α per column entry read and its signature compared.
    /// Uncalibrated (at most 15% of the pass).
    pub const NESTED_NEAR_SEARCH_ALPHA: u64 = 1;
    /// Near-pair search: α per support entry of a candidate superset tested
    /// for membership in the queried row, 0.5–2 ns. The near search tests
    /// the short rows that an exact search's signature test discards.
    pub const NESTED_NEAR_CONTAIN_ALPHA: u64 = 1;
    /// Near-pair chains: α per entry of a remainder updated or of a candidate
    /// read. As the exact chains; the two share a region, and so a fit.
    pub const NESTED_NEAR_CHAIN_ALPHA: u64 = 2;
    /// Rows found at fixpoints, merged into the kept store: α per entry
    /// copied. Streaming; its fit is not separated from the index in the
    /// same region, which accounts for that region's time on its own.
    pub const NESTED_MERGE_ALPHA: u64 = 1;
    /// Head index of the rows found at fixpoints: α per (variable, head)
    /// pair collected, sorted and deduplicated, ~34 ns.
    pub const NESTED_INDEX_PAIR_ALPHA: u64 = 10;
    /// Head index of the rows found at fixpoints: α per variable offset
    /// cleared or summed, ~3 ns.
    pub const NESTED_INDEX_VAR_ALPHA: u64 = 1;
    /// Rows found at fixpoints: α per entry of a combination expanded over
    /// the model rows and hashed against the known ones, ~11 ns.
    pub const NESTED_FIXPOINT_ROW_ALPHA: u64 = 3;
    /// Derived-row wake-ups: α per head enqueued by a fixing or a pass start,
    /// and per entry of the head index rebuilt. Uncalibrated.
    pub const NESTED_PASS_ALPHA: u64 = 1;
    /// Bound consistency on a derived row: α per entry, two trail lookups.
    /// Uncalibrated.
    pub const NESTED_SCAN_ALPHA: u64 = 3;
    /// Explanation: α per row of a combination added to the direction (the
    /// row entries themselves are priced by conflict analysis). Uncalibrated.
    pub const NESTED_EXPLAIN_ALPHA: u64 = 2;
    /// Bound consistency on a learned row's slack form: α per literal and
    /// slack term, one trail or slack lookup each. Uncalibrated.
    pub const SLACK_ROWS_SCAN_ALPHA: u64 = 3;
    /// Laying out the families' instances again: α per variable (the watch
    /// index's offsets are cleared and summed) and per PropId laid out.
    /// Uncalibrated.
    pub const PROPAGATOR_LAYOUT_ALPHA: u64 = 1;
    /// The same layout: α per watch registered and bucketed into the index.
    /// Uncalibrated.
    pub const PROPAGATOR_WATCH_ALPHA: u64 = 2;
    /// A slack form's literal sum at the base: α per term summed when the
    /// base is rebuilt, and per (seed change, form) pair patched. One trail
    /// or seed lookup and an add each. Uncalibrated.
    pub const SLACK_ROWS_BASE_ALPHA: u64 = 2;
    /// A slack bound its row's literals imply, put on the trail before a slack
    /// form propagates with it: one trail entry, undone with the pass.
    /// Uncalibrated.
    pub const SLACK_IMPLIED_PUSH_ALPHA: u64 = 2;
    /// Explaining a slack form's propagation: α per row of the combination
    /// added to the direction (the row entries themselves are priced by
    /// conflict analysis). Uncalibrated.
    pub const SLACK_ROWS_EXPLAIN_ALPHA: u64 = 2;
    /// Rows merged modulo equivalences, finding the two-literal rows and the
    /// candidates: α per matrix entry read, a union-find lookup each.
    /// Uncalibrated.
    pub const EQUIV_PREPARE_ALPHA: u64 = 3;
    /// Checking at a pass start whether a two-literal row is exact: α per
    /// row. Uncalibrated.
    pub const EQUIV_CHECK_ALPHA: u64 = 1;
    /// Rebuilding the classes and the merged rows: α per forest entry and per
    /// candidate entry read. Uncalibrated.
    pub const EQUIV_BUILD_ALPHA: u64 = 3;
    /// Reading the rows through the fixings at a fixpoint for the ones left
    /// with two free variables: α per entry read, a trail lookup each.
    /// Uncalibrated.
    pub const EQUIV_FIXPOINT_SCAN_ALPHA: u64 = 2;
    /// Integer conflict analysis: α per entry of the conflicting row, of each
    /// reason resolved, and of each surplus substituted back. Fitted jointly
    /// with `CUT_TRAIL_ALPHA` and `CUT_SATURATE_ALPHA` on 8 MaxSAT / PB
    /// instances under `--cut-mode always`: 11.9 ns per entry, runs averaging
    /// 2.0 ns/tick.
    pub const CUT_ALPHA: u64 = 6;
    /// The walk of integer conflict analysis down the trail: α per entry
    /// passed, resolved or kept (the implicit zeros it files, the test whether
    /// the entry resolves, keeping it). Every entry above the walk's start is
    /// passed whatever is resolved, as `CA_TRAIL_SCAN_ALPHA` prices for the
    /// LP analysis. Fitted: 17.4 ns per entry.
    pub const CUT_TRAIL_ALPHA: u64 = 9;
    /// Saturating the resolvent in integer conflict analysis, after each
    /// resolution step: α per entry of the resolvent and of its slacks, for
    /// the two passes together (1.8 ns per entry; a price per pass would be
    /// half a tick).
    pub const CUT_SATURATE_ALPHA: u64 = 1;
    /// Minimizing the resolvent along clausal reasons (`--cut-minimize`):
    /// α per entry read, of the reasons and of the failures kept. Fitted on
    /// the same instances under `--cut-minimize step`: 6.7 ns per entry
    /// (0.88× the runs' 1.83 ns/tick average).
    pub const CUT_MINIMIZE_REASONS_ALPHA: u64 = 4;
    /// Minimizing the resolvent through its rows (`--cut-minimize step`): α
    /// per entry read, of the rows and of the columns walked. Fitted on the
    /// same instances: 4.8 ns per entry, with a per-call intercept the
    /// formula does not express (R² 0.37).
    pub const CUT_MINIMIZE_ROWS_ALPHA: u64 = 3;
    /// Adding a row learned inside conflict analysis to a column index during
    /// the run: α per entry written, the row's own and those of the columns
    /// moved or compacted to make room. Uncalibrated.
    pub const CUT_ADD_ROW_ALPHA: u64 = 2;
    /// Adding a 0/1 column during the run to the model's state: its
    /// objective entry, the column index, the reduced costs, the direction
    /// and analysis buffers, the propagators. Flat per column. Uncalibrated.
    pub const ADD_COLUMN_ALPHA: u64 = 16;
    /// The run's first added column copying the model's objective, which it
    /// then extends: α per entry copied. Uncalibrated.
    pub const ADD_COLUMN_OBJ_ALPHA: u64 = 1;
    /// At the start of a solve (`--slack-literals`), each entry of a literal's
    /// row (B) read for its coefficient, to give the literal its slack forms.
    /// α per entry. Uncalibrated.
    pub const SLACK_LITERAL_FORM_ALPHA: u64 = 1;
    /// The loop's per-column state taking in the added columns before the
    /// next pass (closure, trails, rc-fixing scan, root cache), α per column.
    /// Uncalibrated.
    pub const GROW_COLUMN_ALPHA: u64 = 16;
    /// Building the oracle's restricted LP: α per matrix entry and column
    /// read (`oracle_restrict`). Measured 2026-11-23 at 1.1–2.0× its trace's
    /// average on five instances under the least-squares oracle (NOTEBOOK.md,
    /// "Calibrating the least-squares oracle's ticks"); left at 2. Also
    /// prices the least-L1 certificate LP's build (`oracle_sparse_build`),
    /// which was not measured.
    pub const ORACLE_BUILD_ALPHA: u64 = 2;
    /// Rounding an oracle certificate to integer weights: α per row of the
    /// restricted LP (`oracle_round`). Calibrated with the next two, on the
    /// same traces: 2.4–12× the average at 1, 0.81–1.58× at 3 (4.4× on one
    /// trace where the region totals 1 ms).
    pub const ORACLE_ROUND_ALPHA: u64 = 3;
    /// Building the direction from the weighted rows in exact arithmetic:
    /// α per matrix entry of those rows (`oracle_rebuild`). 1.9–3.2× the
    /// average at 4 (10.5–11.3 ns per entry, R² ≥ 0.98), 0.80–1.29× at 10.
    pub const ORACLE_REBUILD_ALPHA: u64 = 10;
    /// The certificate's floating-point margin test: α per column of the
    /// direction and per weight (`oracle_margin`). 0.80–1.38× the average.
    pub const ORACLE_MARGIN_ALPHA: u64 = 2;
    /// Each LP handed to HiGHS: α per matrix entry, for loading, scaling and
    /// the first factorization. With `ORACLE_SIMPLEX_ITEMS_PER_TICK`, a
    /// deterministic guess at HiGHS's time, not a measurement of our code:
    /// fitted to HiGHS's wall time per call (`--oracle-call-log`) on 171
    /// instances on the cluster, summed per instance and converted to ticks
    /// at the instance's ns/tick without the oracle (per-instance error 2.8×,
    /// geometric, at worst 7× under; `NOTEBOOK.md`, "A cost model for HiGHS
    /// from its calls"). Ticks are realistic only with the oracle off
    /// (`docs/TICKS.md`).
    pub const ORACLE_SETUP_ALPHA: u64 = 15;
    /// HiGHS's simplex: one tick per this many (iteration × matrix entry),
    /// rounded up. Per entry rather than per row and column: an iteration's
    /// cost follows the matrix, and rows + columns underprice dense LPs up
    /// to 29×. See `ORACLE_SETUP_ALPHA`.
    pub const ORACLE_SIMPLEX_ITEMS_PER_TICK: u64 = 2;
    /// Ticks for `work` simplex items (iteration × matrix entry).
    pub const fn oracle_simplex_ticks(work: u64) -> u64 {
        work.div_ceil(ORACLE_SIMPLEX_ITEMS_PER_TICK)
    }
    /// The oracle's least-squares backend, each call: α per matrix entry, row
    /// and free column of the restricted LP, for the row weights, the
    /// transpose and the starting residual (`oracle_lsq_setup`). Free columns
    /// counted since 2026-11-23: setup walks each, empty or not. Calibrated 2026-11-23 with
    /// `vac-calibrate` on five PB25/MSE24 instances under the least-squares
    /// oracle: 1.6–3.9× its trace's average at α = 3 (R² 0.96 over all five),
    /// 0.69–1.64× at 7 (NOTEBOOK.md, "Calibrating the least-squares oracle's
    /// ticks").
    pub const LSQ_SETUP_ALPHA: u64 = 7;
    /// One coordinate-descent pass of the least-squares backend: α per matrix
    /// entry, row and free column of the restricted LP (each column's
    /// gradient and update, each slack's update; `oracle_lsq_passes`). Calibrated as
    /// `LSQ_SETUP_ALPHA`: 0.67–1.09× the trace's average, left at 2.
    pub const LSQ_PASS_ALPHA: u64 = 2;
    /// The least-squares backend's end of call: α per free column and row of
    /// the restricted LP (the warm start saved, the residual projected into
    /// the ray; `oracle_lsq_finish`). Calibrated as `LSQ_SETUP_ALPHA`:
    /// 0.42–1.17× the trace's average at α = 2 and 1.06–2.69× at α = 1, so
    /// 2. About 0.1% of the oracle's time.
    pub const LSQ_FINISH_ALPHA: u64 = 2;
    /// The oracle's comparison of a restricted problem with the last call's
    /// (`OracleOptions::skip_identical`): α per model column and row
    /// (`oracle_compare`). Not calibrated: one read of each, priced at the
    /// least of the oracle's per-item constants.
    pub const ORACLE_COMPARE_ALPHA: u64 = 1;
    /// A sample of the least-squares point for `OracleOptions::lsq_stop` or
    /// `lsq_extend` (the objective, the margin of the projected residual and
    /// its norm; `oracle_lsq_sample`): α per matrix entry, row and free
    /// column of the restricted LP. Not calibrated: one sweep of the
    /// entries like a pass, priced as `LSQ_PASS_ALPHA`.
    pub const LSQ_SAMPLE_ALPHA: u64 = 2;
}

/// Deterministic tick counter for budget-bounded solving.
pub struct TickCounter {
    elapsed: u64,
    budget: u64, // u64::MAX = unlimited
    /// A wall-clock deadline, which ends the budget too when it passes.
    /// Not deterministic: a measurement tool (`--time-limit`), never a default.
    deadline: Option<std::time::Instant>,
}

impl TickCounter {
    pub fn new(budget: u64) -> Self {
        Self {
            elapsed: 0,
            budget,
            deadline: None,
        }
    }

    pub fn unlimited() -> Self {
        Self::new(u64::MAX)
    }

    /// Also end the budget at `deadline`.
    pub fn with_deadline(mut self, deadline: Option<std::time::Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    #[inline(always)]
    pub fn charge(&mut self, amount: u64) {
        self.elapsed = self.elapsed.saturating_add(amount);
    }

    #[inline(always)]
    pub fn budget_exceeded(&self) -> bool {
        self.elapsed >= self.budget
            || self
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
    }

    /// Whether the budget is spent once `pending` more ticks are charged:
    /// for a phase that charges its work when it ends.
    #[inline]
    pub fn budget_exceeded_with(&self, pending: u64) -> bool {
        self.elapsed.saturating_add(pending) >= self.budget
            || self
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
    }

    pub fn elapsed(&self) -> u64 {
        self.elapsed
    }

    pub fn reset(&mut self) {
        self.elapsed = 0;
    }
}
