use vac_lp::model::{ConstraintId, VarId};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::{a as r, ar as rat};

// ── Initialization ────────────────────────────────────────────────────────────

#[test]
fn init_positive_obj() {
    // obj_j = 3 → rc[j][1] = 3, rc[j][0] = 0 → signed = -3
    let rc = ReducedCosts::new(&[3], 0);
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(3));
    assert_eq!(rc.rc_signed(VarId(0)), r(-3));
}

#[test]
fn init_zero_obj() {
    let rc = ReducedCosts::new(&[0], 0);
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(0));
    assert_eq!(rc.rc_signed(VarId(0)), r(0));
}

#[test]
fn init_multiple_variables() {
    let rc = ReducedCosts::new(&[1, 5, 0, 2], 0);
    assert_eq!(rc.rc1(VarId(0)), r(1));
    assert_eq!(rc.rc1(VarId(1)), r(5));
    assert_eq!(rc.rc1(VarId(2)), r(0));
    assert_eq!(rc.rc1(VarId(3)), r(2));
}

#[test]
fn init_with_objective_ceiling_clamps_coefficients() {
    let rc = ReducedCosts::new_with_ceiling(&[20, -7], 0, Some(r(17)));
    assert_eq!(rc.rc1(VarId(0)), r(17));
    assert_eq!(rc.rc0(VarId(1)), r(7));
}

#[test]
fn init_rc_slack_zero() {
    let rc = ReducedCosts::new(&[1, 2], 3);
    for i in 0..3u32 {
        assert_eq!(rc.rc_slack(ConstraintId(i)), r(0));
    }
}

#[test]
fn init_delta_zero_is_zero() {
    let rc = ReducedCosts::new(&[1, 2], 2);
    assert_eq!(rc.delta_zero(), r(0));
}

#[test]
fn init_flags_false() {
    let rc = ReducedCosts::new(&[1, 2, 3], 2);
    for i in 0..3u32 {
        assert!(!rc.rounding_zero(VarId(i)));
    }
}

// ── Signed representation invariants ─────────────────────────────────────────

#[test]
fn node_consistency_holds_after_init() {
    let rc = ReducedCosts::new(&[0, 1, 5, 100], 0);
    for i in 0..4u32 {
        let v = VarId(i);
        assert_eq!(rc.rc0(v).min(rc.rc1(v)), r(0), "var {i}");
    }
}

#[test]
fn set_signed_positive_gives_rc0() {
    let mut rc = ReducedCosts::new(&[0], 0);
    rc.set_signed(VarId(0), r(4));
    assert_eq!(rc.rc0(VarId(0)), r(4));
    assert_eq!(rc.rc1(VarId(0)), r(0));
}

#[test]
fn rc1_from_negative_signed() {
    let rc = ReducedCosts::new(&[7], 0); // signed = -7
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(7));
}

// ── Knapsack cost ─────────────────────────────────────────────────────────────

#[test]
fn knapsack_cost_equals_minus_signed() {
    // c_j = -rc_signed
    let rc = ReducedCosts::new(&[3], 0); // signed = -3
    assert_eq!(rc.knapsack_cost(VarId(0)), r(3));
}

#[test]
fn knapsack_cost_zero() {
    let rc = ReducedCosts::new(&[0], 0);
    assert_eq!(rc.knapsack_cost(VarId(0)), r(0));
}

// ── Mutation ─────────────────────────────────────────────────────────────────

#[test]
fn set_rc_slack() {
    let mut rc = ReducedCosts::new(&[], 2);
    rc.set_rc_slack(ConstraintId(1), rat(3, 2));
    assert_eq!(rc.rc_slack(ConstraintId(1)), rat(3, 2));
}

#[test]
fn add_delta_zero() {
    let mut rc = ReducedCosts::new(&[], 0);
    rc.add_delta_zero(rat(1, 2));
    rc.add_delta_zero(rat(1, 2));
    assert_eq!(rc.delta_zero(), r(1));
}

#[test]
fn set_and_reset_rounding_zero() {
    let mut rc = ReducedCosts::new(&[1], 0);
    rc.set_rounding_zero(VarId(0), true);
    assert!(rc.rounding_zero(VarId(0)));
    rc.set_rounding_zero(VarId(0), false);
    assert!(!rc.rounding_zero(VarId(0)));
}

#[test]
fn reset_rounding_zero_flags() {
    let mut rc = ReducedCosts::new(&[1, 2], 2);
    rc.set_rounding_zero(VarId(0), true);
    rc.set_rounding_zero(VarId(1), true);
    rc.reset_rounding_zero_flags();
    assert!(!rc.rounding_zero(VarId(0)));
    assert!(!rc.rounding_zero(VarId(1)));
}

// ── EPT variable update with projection ──────────────────────────────────────
//
// apply_ept_variable(j, k_times_c_j) does:
//   rc0_before = max(signed, 0)
//   rc1_after_raw = max(-signed, 0) - k_times_c_j
//   shift = min(rc0_before, rc1_after_raw)
//   signed += k_times_c_j   (= rc0_before - rc1_after_raw, post-projection)
//   delta_zero += shift

#[test]
fn ept_no_overshoot_no_change_to_delta() {
    // signed=-3 (rc0=0, rc1=3), k*c_j=2 → signed=-1, shift=min(0,1)=0
    let mut rc = ReducedCosts::new(&[3], 0);
    rc.apply_ept_variable(VarId(0), r(2));
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(1));
    assert_eq!(rc.delta_zero(), r(0));
}

#[test]
fn ept_exact_breakpoint_no_delta_change() {
    // signed=-3, k*c_j=3 → signed=0, shift=min(0,0)=0
    let mut rc = ReducedCosts::new(&[3], 0);
    rc.apply_ept_variable(VarId(0), r(3));
    assert_eq!(rc.rc_signed(VarId(0)), r(0));
    assert_eq!(rc.delta_zero(), r(0));
}

#[test]
fn ept_overshoot_costs_delta() {
    // signed=-3 (rc0=0, rc1=3), k*c_j=5 → signed=2, shift=min(0,-2)=-2
    // delta -= 2; signed=2 → rc0=2, rc1=0
    let mut rc = ReducedCosts::new(&[3], 0);
    rc.apply_ept_variable(VarId(0), r(5));
    assert_eq!(rc.rc0(VarId(0)), r(2));
    assert_eq!(rc.rc1(VarId(0)), r(0));
    assert_eq!(rc.delta_zero(), r(-2));
}

#[test]
fn ept_cj_negative_active_rc0_gives_gain() {
    // signed=3 (rc0=3, rc1=0), k*c_j=-2 → signed=1
    // rc1_after_raw = 0 - (-2) = 2; shift = min(3, 2) = 2 → delta += 2
    let mut rc = ReducedCosts::new(&[0], 0);
    rc.set_signed(VarId(0), r(3));
    rc.apply_ept_variable(VarId(0), r(-2));
    assert_eq!(rc.rc0(VarId(0)), r(1));
    assert_eq!(rc.rc1(VarId(0)), r(0));
    assert_eq!(rc.delta_zero(), r(2));
}

#[test]
fn ept_cj_negative_gain_capped_at_rc0() {
    // signed=1 (rc0=1, rc1=0), k*c_j=-3 → signed=-2
    // rc1_after_raw = 0-(-3) = 3; shift = min(1, 3) = 1 → delta += 1
    let mut rc = ReducedCosts::new(&[0], 0);
    rc.set_signed(VarId(0), r(1));
    rc.apply_ept_variable(VarId(0), r(-3));
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(2));
    assert_eq!(rc.delta_zero(), r(1));
}

#[test]
fn ept_cj_negative_rc1_active_no_gain() {
    // signed=-2 (rc0=0, rc1=2), k*c_j=-3 → signed=-5
    // rc1_after_raw = 2-(-3) = 5; shift = min(0, 5) = 0 → delta unchanged
    let mut rc = ReducedCosts::new(&[2], 0);
    rc.apply_ept_variable(VarId(0), r(-3));
    assert_eq!(rc.rc0(VarId(0)), r(0));
    assert_eq!(rc.rc1(VarId(0)), r(5));
    assert_eq!(rc.delta_zero(), r(0));
}

#[test]
fn ept_multiple_vars_accumulate_delta() {
    // var0: overshoot → delta -= 2; var1: gain → delta += 2; net = 0
    let mut rc = ReducedCosts::new(&[3, 0], 0);
    rc.set_signed(VarId(1), r(3));
    rc.apply_ept_variable(VarId(0), r(5)); // overshoot, delta=-2
    rc.apply_ept_variable(VarId(1), r(-2)); // gain, delta=+2
    assert_eq!(rc.delta_zero(), r(0));
}

// ── Box-bound dual harvest (harvest_domain_pair) ──────────────────────────────
//
// The three elementary projections that cancel clashing dual mass among a
// column's box-bound row pair and its signed rc into delta_0. The first two
// tests enshrine the exact final-ledger states observed on the OLLLP
// regression instances that exposed the delta_0 under-report (2026-07-17):
// per column, the report gap is y_u + max(0,s) - max(0, s + y_u - y_l).

#[test]
fn harvest_red6_var150_ledger_state() {
    // red6 var 150: y_l=262, y_u=35, s=+35 → gap 70/4 of the whole-instance
    // mismatch (values here unscaled). Step 1 cancels the row pair (35),
    // step 3 cancels y_l against rc0 (35): delta_0 += 70, s = 0.
    let mut rc = ReducedCosts::new(&[0], 2);
    let (j, lower, upper) = (VarId(0), ConstraintId(0), ConstraintId(1));
    rc.set_signed(j, r(35));
    rc.set_rc_slack(lower, r(262));
    rc.set_rc_slack(upper, r(35));
    assert!(rc.harvest_domain_pair(j, lower, upper));
    assert_eq!(rc.delta_zero(), r(70));
    assert_eq!(rc.rc_slack(lower), r(192));
    assert_eq!(rc.rc_slack(upper), r(0));
    assert_eq!(rc.rc_signed(j), r(0));
}

#[test]
fn harvest_muser_amo_var1089_ledger_state() {
    // muser-amo var 1089: y_u=21, s=-3 → gap 3. Step 2 cancels the upper-row
    // dual against rc1: delta_0 += 3, s = 0, y_u = 18.
    let mut rc = ReducedCosts::new(&[0], 2);
    let (j, lower, upper) = (VarId(0), ConstraintId(0), ConstraintId(1));
    rc.set_signed(j, r(-3));
    rc.set_rc_slack(upper, r(21));
    assert!(rc.harvest_domain_pair(j, lower, upper));
    assert_eq!(rc.delta_zero(), r(3));
    assert_eq!(rc.rc_slack(lower), r(0));
    assert_eq!(rc.rc_slack(upper), r(18));
    assert_eq!(rc.rc_signed(j), r(0));
}

#[test]
fn harvest_fixed_column_cancels_pair_but_leaves_rc() {
    // A fixed column's retained-value cost is accounted through the
    // unit-multiplier ledger, so only the pure pair cancellation (step 1)
    // applies: min(5, 3) = 3 into delta_0, rc untouched.
    let mut rc = ReducedCosts::new(&[0], 2);
    let (j, lower, upper) = (VarId(0), ConstraintId(0), ConstraintId(1));
    rc.materialize_fixing(j, true);
    rc.set_signed(j, r(-2));
    rc.set_rc_slack(lower, r(5));
    rc.set_rc_slack(upper, r(3));
    assert!(!rc.harvest_domain_pair(j, lower, upper));
    assert_eq!(rc.delta_zero(), r(3));
    assert_eq!(rc.rc_slack(lower), r(2));
    assert_eq!(rc.rc_slack(upper), r(0));
    assert_eq!(rc.rc_signed(j), r(-2));
}

#[test]
fn harvest_canonical_column_is_a_no_op() {
    // Same-sign mass (y_l with s<0) is export-neutral, not a clash: nothing
    // moves and the caller is told the rc is unchanged.
    let mut rc = ReducedCosts::new(&[0], 2);
    let (j, lower, upper) = (VarId(0), ConstraintId(0), ConstraintId(1));
    rc.set_signed(j, r(-4));
    rc.set_rc_slack(lower, r(6));
    assert!(!rc.harvest_domain_pair(j, lower, upper));
    assert_eq!(rc.delta_zero(), r(0));
    assert_eq!(rc.rc_slack(lower), r(6));
    assert_eq!(rc.rc_signed(j), r(-4));
}

#[test]
fn cancel_pair_waste_leaves_rc_untouched() {
    // The eager mid-run form: only the mutual pair mass moves — min(4, 9) = 4
    // into delta_0 — and the signed rc stays exactly as it was, so rc-driven
    // heuristics are unaffected.
    let mut rc = ReducedCosts::new(&[0], 2);
    let (j, lower, upper) = (VarId(0), ConstraintId(0), ConstraintId(1));
    rc.set_signed(j, r(-5));
    rc.set_rc_slack(lower, r(4));
    rc.set_rc_slack(upper, r(9));
    assert!(rc.cancel_domain_pair_waste(lower, upper));
    assert_eq!(rc.delta_zero(), r(4));
    assert_eq!(rc.rc_slack(lower), r(0));
    assert_eq!(rc.rc_slack(upper), r(5));
    assert_eq!(rc.rc_signed(j), r(-5));
    // Idempotent: one side is now zero, so a second call moves nothing.
    assert!(!rc.cancel_domain_pair_waste(lower, upper));
}
