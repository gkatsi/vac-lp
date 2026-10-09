//! Unit tests for incremental per-constraint slack (§1.1).

use vac_lp::constraint_slack::ConstraintSlack;
use vac_lp::model::{ConstraintId, VarId};
use vac_lp::sparse::{ConstraintEntry, VariableIndex, build};
use vac_lp::trail::Trail;

/// Build a small system:
///   C0: x0 + x1 + x2 >= 2
///   C1: x0 - 2 x2 >= -1
///   C2: 3 x1 + x2 = 2   (equality)
/// over 3 variables.
fn fixture() -> (vac_lp::sparse::ConstraintMatrix, VariableIndex) {
    let entries = vec![
        ConstraintEntry {
            vars: vec![(VarId(0), 1), (VarId(1), 1), (VarId(2), 1)],
            rhs: 2,
            is_equality: false,
        },
        ConstraintEntry {
            vars: vec![(VarId(0), 1), (VarId(2), -2)],
            rhs: -1,
            is_equality: false,
        },
        ConstraintEntry {
            vars: vec![(VarId(1), 3), (VarId(2), 1)],
            rhs: 2,
            is_equality: true,
        },
    ];
    build(&entries, 3)
}

fn assert_matches_recompute(
    slack: &ConstraintSlack,
    matrix: &vac_lp::sparse::ConstraintMatrix,
    trail: &Trail,
) {
    for i in 0..slack.num_constraints() {
        let c = ConstraintId(i as u32);
        let (r, lmax, lmin) = ConstraintSlack::recompute_one(matrix, trail, c);
        assert_eq!(slack.residual(c), r, "residual mismatch at {c:?}");
        assert_eq!(slack.lhs_max(c), lmax, "lhs_max mismatch at {c:?}");
        assert_eq!(slack.lhs_min(c), lmin, "lhs_min mismatch at {c:?}");
    }
}

#[test]
fn base_state_matches_empty_trail() {
    let (matrix, _csc) = fixture();
    let trail = Trail::new(3);
    let slack = ConstraintSlack::new(&matrix);
    assert_matches_recompute(&slack, &matrix, &trail);

    // C0: lhs_max = 3, lhs_min = 0, residual = 2.
    assert_eq!(slack.lhs_max(ConstraintId(0)), 3);
    assert_eq!(slack.lhs_min(ConstraintId(0)), 0);
    assert_eq!(slack.residual(ConstraintId(0)), 2);
    // C1: lhs_max = 1 (from x0), lhs_min = -2 (from x2), residual = -1.
    assert_eq!(slack.lhs_max(ConstraintId(1)), 1);
    assert_eq!(slack.lhs_min(ConstraintId(1)), -2);
    assert_eq!(slack.residual(ConstraintId(1)), -1);
}

#[test]
fn on_fix_matches_recompute() {
    let (matrix, csc) = fixture();
    let mut trail = Trail::new(3);
    let mut slack = ConstraintSlack::new(&matrix);

    // Fix x0 = 1.
    trail.push_virtual(VarId(0), true);
    slack.on_fix(&csc, VarId(0), true);
    assert_matches_recompute(&slack, &matrix, &trail);

    // Fix x2 = 0.
    trail.push_virtual(VarId(2), false);
    slack.on_fix(&csc, VarId(2), false);
    assert_matches_recompute(&slack, &matrix, &trail);

    // Fix x1 = 1.
    trail.push_virtual(VarId(1), true);
    slack.on_fix(&csc, VarId(1), true);
    assert_matches_recompute(&slack, &matrix, &trail);
}

#[test]
fn fix_then_unfix_returns_to_base() {
    let (matrix, csc) = fixture();
    let base = ConstraintSlack::new(&matrix);
    let mut slack = ConstraintSlack::new(&matrix);

    slack.on_fix(&csc, VarId(0), true);
    slack.on_fix(&csc, VarId(1), false);
    slack.on_fix(&csc, VarId(2), true);
    slack.on_unfix(&csc, VarId(2), true);
    slack.on_unfix(&csc, VarId(1), false);
    slack.on_unfix(&csc, VarId(0), true);

    for i in 0..slack.num_constraints() {
        let c = ConstraintId(i as u32);
        assert_eq!(slack.residual(c), base.residual(c));
        assert_eq!(slack.lhs_max(c), base.lhs_max(c));
        assert_eq!(slack.lhs_min(c), base.lhs_min(c));
    }
}

#[test]
fn reset_to_empty_restores_base() {
    let (matrix, csc) = fixture();
    let base = ConstraintSlack::new(&matrix);
    let mut slack = ConstraintSlack::new(&matrix);

    slack.on_fix(&csc, VarId(0), true);
    slack.on_fix(&csc, VarId(2), true);
    slack.reset_to_empty();

    for i in 0..slack.num_constraints() {
        let c = ConstraintId(i as u32);
        assert_eq!(slack.residual(c), base.residual(c));
        assert_eq!(slack.lhs_max(c), base.lhs_max(c));
        assert_eq!(slack.lhs_min(c), base.lhs_min(c));
    }
}

#[test]
fn rebuild_from_trail_matches_recompute() {
    let (matrix, csc) = fixture();
    let mut trail = Trail::new(3);
    trail.push_virtual(VarId(0), true);
    trail.push_propagated(
        VarId(2),
        false,
        ConstraintId(1),
        vac_lp::trail::PropagationKind::Bound,
        1,
    );
    trail.push_virtual(VarId(1), true);

    let mut slack = ConstraintSlack::new(&matrix);
    // Dirty it first to prove rebuild fully resets.
    slack.on_fix(&csc, VarId(1), false);
    slack.rebuild_from_trail(&csc, &trail);

    assert_matches_recompute(&slack, &matrix, &trail);
}

#[test]
fn forcing_scan_gate_for_inequality() {
    let (matrix, csc) = fixture();
    let mut slack = ConstraintSlack::new(&matrix);

    // C0: x0+x1+x2>=2, base lhs_max=3, max_abs=1, residual=2.
    // lhs_max - max_abs = 2 >= residual(2) → no forcing possible yet.
    assert!(slack.max_side_redundant(ConstraintId(0), 0));

    // Fix x0=0: lhs_max drops to 2, residual stays 2.
    // lhs_max - max_abs = 1 < 2 → forcing now possible (x1,x2 both required).
    slack.on_fix(&csc, VarId(0), false);
    assert!(!slack.max_side_redundant(ConstraintId(0), 0));
}

#[test]
fn forcing_scan_gate_for_the_min_side_of_an_equality() {
    // x0 + x1 = 1: lhs_min = 0, max_abs = 1, residual = 1.
    let entries = vec![ConstraintEntry {
        vars: vec![(VarId(0), 1), (VarId(1), 1)],
        rhs: 1,
        is_equality: true,
    }];
    let (matrix, csc) = build(&entries, 2);
    let mut slack = ConstraintSlack::new(&matrix);
    // lhs_min + max_abs = 1 <= residual: nothing is forced to 0 yet.
    assert!(slack.min_side_redundant(ConstraintId(0), 0));

    // Fix x0 = 1: residual drops to 0, so x1 is forced to 0.
    slack.on_fix(&csc, VarId(0), true);
    assert!(!slack.min_side_redundant(ConstraintId(0), 0));
}

#[test]
fn forcing_gate_accounts_for_negative_coefficients() {
    // Regression: the gate must use the largest ABSOLUTE coefficient, not the
    // largest positive one, because a negative coefficient can force too.
    // Constraint: x0 - 5 x1 >= -1, nothing fixed.
    let entries = vec![ConstraintEntry {
        vars: vec![(VarId(0), 1), (VarId(1), -5)],
        rhs: -1,
        is_equality: false,
    }];
    let (matrix, _csc) = build(&entries, 2);
    let slack = ConstraintSlack::new(&matrix);

    // lhs_max = 1, residual = -1, max_abs = 5. x1 is forced to 0
    // (lhs_max + a = 1 + (-5) = -4 < -1), so the scan must NOT be skipped.
    // A max_pos-based gate (1 - 1 = 0 >= -1) would wrongly skip it.
    assert!(!slack.max_side_redundant(ConstraintId(0), 0));
}
