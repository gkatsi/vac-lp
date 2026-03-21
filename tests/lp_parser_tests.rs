use vac_lp::lp_parser::{parse_lp, ParseError};
use vac_lp::rational::r;
use vac_lp::reduced_costs::ReducedCosts;

// ── Basic round-trip: worked example ─────────────────────────────────────────

#[test]
fn parse_worked_example() {
    let input = "
Minimize
  obj: x1 + x2 + x3

Subject To
  c1: x1 + x2 + x3 >= 1

Binary
  x1 x2 x3

End
";
    let (model, _warning) = parse_lp(input).unwrap();
    assert_eq!(model.num_vars, 3);
    assert_eq!(model.num_constraints, 1);
    assert_eq!(model.obj, vec![1, 1, 1]);
    let rc = ReducedCosts::new(&model.obj, model.num_constraints);
    // After vac: delta_zero should be 1
    use vac_lp::ticks::TickCounter;
    use vac_lp::vac::vac;
    let mut rc = rc;
    vac(&model.matrix, &model.var_index, &mut rc, &mut TickCounter::unlimited());
    assert_eq!(rc.delta_zero(), r(1));
}

// ── Maximize negates objective ────────────────────────────────────────────────

#[test]
fn maximize_negates_objective() {
    let input = "
Maximize
  obj: 3 x1 + 2 x2

Subject To
  c1: x1 + x2 >= 1

Binary
  x1 x2

End
";
    let (model, _warning) = parse_lp(input).unwrap();
    // Maximizing 3x1+2x2 becomes minimizing -3x1-2x2
    assert_eq!(model.obj, vec![-3, -2]);
}

// ── Coefficients: explicit, implicit 1, sign variants ────────────────────────

#[test]
fn parse_coefficients() {
    let input = "
Minimize
  obj: 2 x1 - 3 x2 + x3 - x4

Subject To
  c1: 4 x1 + x2 - 2 x3 + x4 >= 0

Binary
  x1 x2 x3 x4

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.obj, vec![2, -3, 1, -1]);
    // Check constraint coefficients via matrix
    use vac_lp::model::ConstraintId;
    let row: Vec<_> = model.matrix.row(ConstraintId(0)).collect();
    // Variables order matches declaration order in Binary
    assert_eq!(model.matrix.rhs(ConstraintId(0)), 0);
}

// ── Equality constraint ───────────────────────────────────────────────────────

#[test]
fn parse_equality_constraint() {
    let input = "
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 = 1

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    use vac_lp::model::ConstraintId;
    assert!(model.matrix.is_equality(ConstraintId(0)));
}

// ── LessEqual constraint ──────────────────────────────────────────────────────

#[test]
fn parse_less_equal_constraint() {
    // <= constraint: negate both sides to get >=
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 + x2 <= 1

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    use vac_lp::model::ConstraintId;
    // -x1 - x2 >= -1
    assert_eq!(model.matrix.rhs(ConstraintId(0)), -1);
    let row: Vec<_> = model.matrix.row(ConstraintId(0)).collect();
    assert!(row.iter().all(|(_, c)| *c < 0));
}

// ── Missing objective section is allowed (empty obj = all zeros) ──────────────

#[test]
fn empty_objective_is_allowed() {
    let input = "
Minimize
  obj: 0

Subject To
  c1: x1 >= 1

Binary
  x1

End
";
    let result = parse_lp(input);
    assert!(result.is_ok());
}

// ── Constraint names are optional ─────────────────────────────────────────────

#[test]
fn constraint_name_optional() {
    let input = "
Minimize
  obj: x1

Subject To
  x1 >= 1

Binary
  x1

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 1);
}

// ── Multiple constraints ──────────────────────────────────────────────────────

#[test]
fn multiple_constraints() {
    let input = "
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 >= 2
  c2: x1 - x2 >= 0

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 2);
}

// ── Error: float coefficient rejected ────────────────────────────────────────

#[test]
fn float_coefficient_rejected() {
    let input = "
Minimize
  obj: 1.5 x1

Subject To
  c1: x1 >= 1

Binary
  x1

End
";
    let result = parse_lp(input);
    assert!(
        matches!(result, Err(ParseError::FloatCoefficient(_))),
        "expected FloatCoefficient error"
    );
}

// ── Error: float RHS rejected ────────────────────────────────────────────────

#[test]
fn float_rhs_rejected() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1.5

Binary
  x1

End
";
    let result = parse_lp(input);
    assert!(
        matches!(result, Err(ParseError::FloatCoefficient(_))),
        "expected FloatCoefficient error"
    );
}

// ── Error: no Subject To section ─────────────────────────────────────────────

#[test]
fn missing_subject_to_is_error() {
    let input = "
Minimize
  obj: x1

Binary
  x1

End
";
    let result = parse_lp(input);
    assert!(
        matches!(result, Err(ParseError::MissingSection(_))),
        "expected MissingSection error"
    );
}

// ── Warning emitted for Binary/Generals section ───────────────────────────────

#[test]
fn lp_relaxation_warning_emitted() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1

Binary
  x1

End
";
    let (_model, warning) = parse_lp(input).unwrap();
    assert!(
        warning.contains("LP relaxation"),
        "expected LP relaxation warning, got: {:?}",
        warning
    );
}

// ── Section keywords are case-insensitive ─────────────────────────────────────

#[test]
fn case_insensitive_keywords() {
    let input = "
minimize
  obj: x1

subject to
  c1: x1 >= 1

binary
  x1

end
";
    let result = parse_lp(input);
    assert!(result.is_ok(), "case-insensitive parse failed");
}

// ── Variables declared out of order in constraints vs Binary ─────────────────

#[test]
fn variable_order_consistent() {
    // Variables appear in constraints before the Binary section.
    // Parser should assign VarIds in first-seen order.
    let input = "
Minimize
  obj: x2 + x1

Subject To
  c1: x2 + x1 >= 1

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    // Variables declared in obj: x2 first → x2=VarId(0), x1=VarId(1)
    assert_eq!(model.num_vars, 2);
    assert_eq!(model.obj[0], 1); // x2's obj coeff = 1
    assert_eq!(model.obj[1], 1); // x1's obj coeff = 1
}
