use vac_lp::ticks::{TickCounter, costs};

// ── TickCounter basic behaviour ───────────────────────────────────────────────

#[test]
fn starts_at_zero() {
    let t = TickCounter::new(1000);
    assert_eq!(t.elapsed(), 0);
    assert!(!t.budget_exceeded());
}

#[test]
fn charge_accumulates() {
    let mut t = TickCounter::new(1000);
    t.charge(100);
    t.charge(200);
    assert_eq!(t.elapsed(), 300);
}

#[test]
fn budget_exceeded_when_equal() {
    let mut t = TickCounter::new(100);
    t.charge(100);
    assert!(t.budget_exceeded());
}

#[test]
fn budget_exceeded_when_over() {
    let mut t = TickCounter::new(100);
    t.charge(150);
    assert!(t.budget_exceeded());
}

#[test]
fn budget_not_exceeded_below() {
    let mut t = TickCounter::new(100);
    t.charge(99);
    assert!(!t.budget_exceeded());
}

#[test]
fn unlimited_never_exceeded() {
    let mut t = TickCounter::unlimited();
    t.charge(u64::MAX / 2);
    assert!(!t.budget_exceeded());
}

#[test]
fn reset_clears_elapsed() {
    let mut t = TickCounter::new(1000);
    t.charge(500);
    t.reset();
    assert_eq!(t.elapsed(), 0);
    assert!(!t.budget_exceeded());
}

// ── Cost constants are non-zero ───────────────────────────────────────────────

#[test]
#[allow(clippy::assertions_on_constants)]
fn cost_constants_nonzero() {
    assert!(costs::KNAPSACK_SORT_ALPHA > 0);
    assert!(costs::KNAPSACK_SELECT_ALPHA > 0);
    assert!(costs::KNAPSACK_LINEAR_ALPHA > 0);
    assert!(costs::KNAPSACK_SCAN_ALPHA > 0);
    assert!(costs::KNAPSACK_INTERVAL_ALPHA > 0);
    assert!(costs::EPT_BREAKPOINT_ALPHA > 0);
    assert!(costs::EPT_SWEEP_ALPHA > 0);
    assert!(costs::PROP_ALPHA > 0);
    assert!(costs::PROP_BETA > 0);
    assert!(costs::RESOLUTION_ALPHA > 0);
    assert!(costs::RESOLUTION_BETA > 0);
    assert!(costs::EPT_ALPHA > 0);
    assert!(costs::F0IC_CONSTRAINT_BETA > 0);
    assert!(costs::F0IC_WAKE_ALPHA > 0);
    assert!(costs::VAC_ITERATION > 0);
    assert!(costs::REPLAY_COLLECT_ALPHA > 0);
    assert!(costs::CA_TRAIL_SCAN_ALPHA > 0);
    assert!(costs::CA_RESET_ALPHA > 0);
    assert!(costs::CA_BETA > 0);
    assert!(costs::CA_MARK_ALPHA > 0);
    assert!(costs::BC_REBUILD_RESET_ALPHA > 0);
    assert!(costs::BC_REBUILD_ENQUEUE_ALPHA > 0);
    assert!(costs::CA_SEED_ALPHA > 0);
    assert!(costs::CA_RHS_GATE_ALPHA > 0);
    assert!(costs::WARM_START_ROW_ALPHA > 0);
    assert!(costs::WARM_START_VAR_ALPHA > 0);
    assert!(costs::WARM_START_SIGN_ALPHA > 0);
    assert!(costs::WARM_START_FALLBACK_ALPHA > 0);
    assert!(costs::FIX_COLUMN_ALPHA > 0);
    assert!(costs::RC_FIX_GATE_ALPHA > 0);
    assert!(costs::RC_FIX_GATE_BETA > 0);
    assert!(costs::RC_FIX_COLUMN_ALPHA > 0);
    assert!(costs::RC_FIX_FULL_ALPHA > 0);
    assert!(costs::FOLD_ALPHA > 0);
    assert!(costs::FOLD_BETA > 0);
    assert!(costs::REPLAY_ALPHA > 0);
    assert!(costs::REPLAY_BETA > 0);
    assert!(costs::SLACK_RESTORE_ALPHA > 0);
    assert!(costs::VSEED_EVAL_ALPHA > 0);
    assert!(costs::LE_ALLOWANCE_EVAL_ALPHA > 0);
    assert!(costs::LE_ALLOWANCE_PATCH_ALPHA > 0);
    assert!(costs::LE_ALLOWANCE_PATCH_BETA > 0);
    assert!(costs::LE_ALLOWANCE_SCAN_ALPHA > 0);
    assert!(costs::VSEED_PATCH_ALPHA > 0);
    assert!(costs::VSEED_APPLY_ALPHA > 0);
    assert!(costs::ENQUEUE_SCAN_ALPHA > 0);
    assert!(costs::SEED_ROW_COUNT_ALPHA > 0);
    assert!(costs::THETA_SCAN_ALPHA > 0);
    assert!(costs::BUCKET_READ_ALPHA > 0);
    assert!(costs::BUCKET_RELIST_ALPHA > 0);
    assert!(costs::TRAIL_POP_ALPHA > 0);
    assert!(costs::TABLE_BUILD_ALPHA > 0);
    assert!(costs::TABLE_BASE_ALPHA > 0);
    assert!(costs::TABLE_PATCH_ALPHA > 0);
    assert!(costs::TABLE_RELIST_ALPHA > 0);
    assert!(costs::TABLE_PASS_ALPHA > 0);
    assert!(costs::TABLE_SWEEP_ALPHA > 0);
    assert!(costs::TABLE_SUPPORT_ALPHA > 0);
    assert!(costs::TABLE_TUPLE_ALPHA > 0);
    assert!(costs::TABLE_EXPLAIN_ALPHA > 0);
    assert!(costs::TABLE_COVER_ALPHA > 0);
    assert!(costs::TABLE_DERIVED_SWEEP_ALPHA > 0);
    assert!(costs::TABLE_DERIVED_SUPPORT_ALPHA > 0);
    assert!(costs::TABLE_BIN_EXPLAIN_ALPHA > 0);
    assert!(costs::TABLE_MASK_TEST_ALPHA > 0);
    assert!(costs::TABLE_MASK_BUILD_ALPHA > 0);
    assert!(costs::TABLE_BASE_BITS_ALPHA > 0);
    assert!(costs::TABLE_BLOCKED_SYNC_ALPHA > 0);
    assert!(costs::TABLE_REPLAY_ALPHA > 0);
    assert!(costs::TABLE_VALIDATE_ALPHA > 0);
    assert!(costs::TABLE_REMOVE_ALPHA > 0);
    assert!(costs::TABLE_DAC_ALPHA > 0);
    assert!(costs::DUAL_STEP_ALPHA > 0);
    assert!(costs::LSQ_SETUP_ALPHA > 0);
    assert!(costs::LSQ_PASS_ALPHA > 0);
    assert!(costs::LSQ_FINISH_ALPHA > 0);
    assert!(costs::ORACLE_ROUND_ALPHA > 0);
    assert!(costs::ORACLE_REBUILD_ALPHA > 0);
    assert!(costs::ORACLE_MARGIN_ALPHA > 0);
}
