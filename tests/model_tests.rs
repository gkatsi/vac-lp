use vac_lp::model::{ConstraintId, ModelBuilder, VarId};

// ── VarId / ConstraintId ─────────────────────────────────────────────────────

#[test]
fn var_ids_are_sequential() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(2);
    let z = b.add_variable(3);
    assert_eq!(x, VarId(0));
    assert_eq!(y, VarId(1));
    assert_eq!(z, VarId(2));
}

#[test]
fn constraint_ids_are_sequential() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    let c0 = b.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
    let c1 = b.add_constraint(&[(x, 1)], 1, true).unwrap();
    assert_eq!(c0, ConstraintId(0));
    assert_eq!(c1, ConstraintId(1));
}

// ── Model dimensions ─────────────────────────────────────────────────────────

#[test]
fn empty_model() {
    let m = ModelBuilder::new().build();
    assert_eq!(m.num_vars, 0);
    assert_eq!(m.num_constraints, 0);
}

#[test]
fn single_inequality() {
    // x1 + x2 + x3 >= 1
    let mut b = ModelBuilder::new();
    let x: Vec<_> = (0..3).map(|_| b.add_variable(1)).collect();
    b.add_constraint(&[(x[0], 1), (x[1], 1), (x[2], 1)], 1, false)
        .unwrap();
    let m = b.build();
    assert_eq!(m.num_vars, 3);
    assert_eq!(m.num_constraints, 7);
}

// ── CSR correctness ──────────────────────────────────────────────────────────

#[test]
fn csr_coefficients() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(2);
    b.add_constraint(&[(x, 3), (y, 5)], 4, false).unwrap();
    let m = b.build();
    let c0 = ConstraintId(0);
    let entries: Vec<_> = m.matrix.row(c0).collect();
    assert_eq!(entries.len(), 2);
    // Order of iteration within a row follows insertion order.
    assert!(entries.contains(&(VarId(0), 3)));
    assert!(entries.contains(&(VarId(1), 5)));
}

#[test]
fn csr_rhs() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    b.add_constraint(&[(x, 1)], 7, false).unwrap();
    let m = b.build();
    assert_eq!(m.matrix.rhs(ConstraintId(0)), 7);
}

#[test]
fn csr_is_equality_flags() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    b.add_constraint(&[(x, 1)], 1, false).unwrap(); // inequality
    b.add_constraint(&[(y, 1)], 1, true).unwrap(); // equality
    let m = b.build();
    assert!(!m.matrix.is_equality(ConstraintId(0)));
    assert!(m.matrix.is_equality(ConstraintId(1)));
}

#[test]
fn csr_zero_coefficients_dropped() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    b.add_constraint(&[(x, 0), (y, 2)], 1, false).unwrap();
    let m = b.build();
    let entries: Vec<_> = m.matrix.row(ConstraintId(0)).collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0], (VarId(1), 2));
}

#[test]
fn csr_multiple_constraints() {
    // C0: x + y >= 1
    // C1: y + z = 2
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    let z = b.add_variable(1);
    b.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
    b.add_constraint(&[(y, 1), (z, 1)], 2, true).unwrap();
    let m = b.build();
    assert_eq!(m.matrix.num_constraints(), 8);
    let c0: Vec<_> = m.matrix.row(ConstraintId(0)).collect();
    let c1: Vec<_> = m.matrix.row(ConstraintId(1)).collect();
    assert_eq!(c0.len(), 2);
    assert_eq!(c1.len(), 2);
}

// ── CSC correctness ──────────────────────────────────────────────────────────

#[test]
fn csc_variable_appears_in_correct_constraints() {
    // C0: x + y >= 1
    // C1: y + z = 2
    // x appears in: C0 only
    // y appears in: C0, C1
    // z appears in: C1 only
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    let z = b.add_variable(1);
    b.add_constraint(&[(x, 1), (y, 1)], 1, false).unwrap();
    b.add_constraint(&[(y, 1), (z, 1)], 2, true).unwrap();
    let m = b.build();

    let cx: Vec<_> = m.var_index.constraints_of(x).collect();
    let cy: Vec<_> = m.var_index.constraints_of(y).collect();
    let cz: Vec<_> = m.var_index.constraints_of(z).collect();

    assert!(cx.contains(&ConstraintId(0)));
    assert_eq!(cx.len(), 3);
    assert!(cy.contains(&ConstraintId(0)));
    assert!(cy.contains(&ConstraintId(1)));
    assert_eq!(cy.len(), 4);
    assert!(cz.contains(&ConstraintId(1)));
    assert_eq!(cz.len(), 3);
}

#[test]
fn csc_with_coeff_matches_csr_rows() {
    // C0: x - 2y >= 1 ; C1: 3y + z = 2
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let y = b.add_variable(1);
    let z = b.add_variable(1);
    b.add_constraint(&[(x, 1), (y, -2)], 1, false).unwrap();
    b.add_constraint(&[(y, 3), (z, 1)], 2, true).unwrap();
    let m = b.build();

    // Every (constraint, coeff) reported by the CSC for a variable must match
    // that variable's coefficient in the corresponding CSR row, and the set of
    // constraints must equal `constraints_of`.
    for j in [x, y, z] {
        let plain: Vec<_> = m.var_index.constraints_of(j).collect();
        let with_coeff: Vec<_> = m.var_index.constraints_of_with_coeff(j).collect();
        assert_eq!(with_coeff.len(), plain.len());
        for (cid, coeff) in with_coeff {
            assert!(plain.contains(&cid));
            let csr_coeff = m.matrix.row(cid).find(|&(v, _)| v == j).map(|(_, a)| a);
            assert_eq!(csr_coeff, Some(coeff), "mismatch for {j:?} in {cid:?}");
        }
    }
}

#[test]
fn csc_variable_in_no_constraints() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    let _y = b.add_variable(1); // not used in any constraint
    b.add_constraint(&[(x, 1)], 1, false).unwrap();
    let m = b.build();
    let cy: Vec<_> = m.var_index.constraints_of(VarId(1)).collect();
    assert_eq!(cy.len(), 2);
}

#[test]
fn missing_domain_rows_are_added_once() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    b.add_constraint(&[(x, 1)], 0, false).unwrap();
    let m = b.build();

    assert_eq!(m.num_constraints, 2);
    assert_eq!(m.matrix.rhs(ConstraintId(0)), 0);
    assert_eq!(m.matrix.rhs(ConstraintId(1)), -1);
}

#[test]
fn existing_domain_rows_are_not_duplicated() {
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    b.add_constraint(&[(x, 1)], 0, false).unwrap();
    b.add_constraint(&[(x, -1)], -1, false).unwrap();
    let m = b.build();

    assert_eq!(m.num_constraints, 2);
}

#[test]
fn csc_num_vars() {
    let mut b = ModelBuilder::new();
    for _ in 0..5 {
        b.add_variable(1);
    }
    let m = b.build();
    assert_eq!(m.var_index.num_vars(), 5);
}

// ── CSR/CSC consistency ───────────────────────────────────────────────────────

/// For every (var, constraint) pair in CSR, verify CSC contains the constraint
/// for that variable.
#[test]
fn csr_csc_consistency() {
    let mut b = ModelBuilder::new();
    let vars: Vec<_> = (0..4).map(|_| b.add_variable(1)).collect();
    // C0: x0 + 2*x1 + x3 >= 3
    b.add_constraint(&[(vars[0], 1), (vars[1], 2), (vars[3], 1)], 3, false)
        .unwrap();
    // C1: x1 + x2 = 1
    b.add_constraint(&[(vars[1], 1), (vars[2], 1)], 1, true)
        .unwrap();
    // C2: x0 + x2 + x3 >= 2
    b.add_constraint(&[(vars[0], 1), (vars[2], 1), (vars[3], 1)], 2, false)
        .unwrap();
    let m = b.build();

    for ci in 0..m.num_constraints {
        let cid = ConstraintId(ci as u32);
        for (vid, _) in m.matrix.row(cid) {
            let found = m.var_index.constraints_of(vid).any(|c| c == cid);
            assert!(
                found,
                "var {:?} in CSR row {:?} but not in CSC column",
                vid, cid
            );
        }
    }
}

// ── Objective coefficients ───────────────────────────────────────────────────

#[test]
fn objective_coefficients_preserved() {
    let mut b = ModelBuilder::new();
    b.add_variable(3);
    b.add_variable(7);
    b.add_variable(0);
    let m = b.build();
    assert_eq!(m.obj, vec![3, 7, 0]);
}

// ── ModelBuilder API-misuse reporting ────────────────────────────────────────

#[test]
fn model_builder_rejects_a_repeated_variable() {
    use vac_lp::solver::MisuseError;
    let mut b = ModelBuilder::new();
    let x = b.add_variable(1);
    assert_eq!(
        b.add_constraint(&[(x, 1), (x, 1)], 1, false),
        Err(MisuseError::RepeatedTerm {
            constraint: None,
            var: x,
        })
    );
}

#[test]
fn model_builder_rejects_an_unknown_variable() {
    use vac_lp::solver::MisuseError;
    let mut b = ModelBuilder::new();
    b.add_variable(1);
    let ghost = VarId(3);
    assert_eq!(
        b.add_constraint(&[(ghost, 1)], 1, false),
        Err(MisuseError::UnknownVariable { var: ghost })
    );
}
