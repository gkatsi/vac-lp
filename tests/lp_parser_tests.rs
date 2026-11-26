use vac_lp::lp_parser::{
    InputFormat, ParseError, detect_input_format, parse_cli_input, parse_lp as parse_lp_strict,
    parse_mps as parse_mps_strict, parse_with_warnings, read_lp_file,
};
use vac_lp::model::{ConstraintId, Model, Problem, VarId};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::scalar::a as r;

// Most tests below exercise syntax or model assembly and intentionally use the
// command-line normalization mode. Tests of the public parsing contract call
// `parse_lp_strict` / `parse_mps_strict` explicitly.
fn parse_lp(input: &str) -> Result<(Model, String), ParseError> {
    parse_cli_input(input, InputFormat::Lp, true)
        .map(|(model, warnings)| (model, warnings.render(false)))
}

fn parse_mps(input: &str) -> Result<(Model, String), ParseError> {
    parse_cli_input(input, InputFormat::Mps, true)
        .map(|(model, warnings)| (model, warnings.render(false)))
}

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
    vac(
        &Problem {
            matrix: &model.matrix,
            var_index: &model.var_index,
            var_names: vac_lp::model::VarNames::empty(),
            obj: &model.obj,
        },
        &mut rc,
        &mut TickCounter::unlimited(),
        &mut |_| {},
        None,
        &mut Vec::<(VarId, bool)>::new(),
        false,
    );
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

#[test]
fn strict_api_rejects_missing_bounds_and_clamp_adds_them() {
    let input = "
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 >= 1

End
";
    let error = parse_lp_strict(input).err().unwrap().to_string();
    assert!(error.contains("missing explicit lower and upper bounds"));

    let (model, warning) = parse_lp(input).unwrap();
    assert!(
        warning.contains("Normalizing all user variables"),
        "expected bounds warning, got: {:?}",
        warning
    );
    // The bounds it adds are the [0, 1] box, which needs no row.
    assert_eq!(model.num_constraints, 1);
}

#[test]
fn print_non01_vars_warning_includes_actual_names() {
    let input = "
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 >= 1

Bounds
  x2 <= 2

End
";
    let (_model, warnings) = parse_cli_input(input, InputFormat::Lp, true).unwrap();
    let warning = warnings.render(true);
    assert!(warning.contains("Normalizing all user variables"));
    assert!(warning.contains("x1"));
    assert!(warning.contains("x2"));
}

#[test]
fn explicit_boolean_bounds_do_not_warn_about_normalization() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1

Bounds
  0 <= x1 <= 1

End
";
    let (_model, warning) = parse_lp(input).unwrap();
    assert!(
        !warning.contains("Normalizing all user variables"),
        "did not expect bounds warning, got: {:?}",
        warning
    );
}

#[test]
fn non_boolean_bounds_warning_emitted() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1

Bounds
  x1 <= 2

End
";
    // Out-of-[0,1] bounds are rejected by default and only clamped under `clamp`.
    assert!(matches!(parse_lp_strict(input), Err(ParseError::Syntax(_))));
    let (_model, warnings) = parse_cli_input(input, InputFormat::Lp, true).unwrap();
    assert!(
        warnings
            .render(false)
            .contains("Normalizing all user variables"),
        "expected normalization warning under --clamp"
    );
}

#[test]
fn one_sided_bound_requires_clamp() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1

Bounds
  x1<=1

End
";
    let error = parse_lp_strict(input).err().unwrap().to_string();
    assert!(error.contains("missing explicit lower bound"));

    let (_model, warning) = parse_lp(input).unwrap();
    assert!(
        warning.contains("Normalizing all user variables") || warning.is_empty(),
        "expected successful parse, got warning: {:?}",
        warning
    );
}

#[test]
fn compact_interval_bound_syntax_is_accepted() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 1

Bounds
  0<=x1<=1

End
";
    let (_model, warning) = parse_lp(input).unwrap();
    assert!(
        !warning.contains("Normalizing all user variables"),
        "did not expect normalization warning, got: {:?}",
        warning
    );
}

#[test]
fn explicit_zero_point_bound_is_accepted() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 = 0

End
";
    let (model, warning) = parse_lp(input).unwrap();
    assert!(
        !warning.contains("Non-[0,1] bounds"),
        "did not expect non-boolean warning, got: {:?}",
        warning
    );
    // Only the upper bound is not implied by the box: -x1 >= 0.
    assert_eq!(model.num_constraints, 2);
    assert_eq!(model.matrix.rhs(ConstraintId(1)), 0);
    assert_eq!(
        model.matrix.row(ConstraintId(1)).collect::<Vec<_>>(),
        vec![(VarId(0), -1)]
    );
}

#[test]
fn explicit_one_point_bound_is_accepted() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 = 1

End
";
    let (model, warning) = parse_lp(input).unwrap();
    assert!(
        !warning.contains("Non-[0,1] bounds"),
        "did not expect non-boolean warning, got: {:?}",
        warning
    );
    // Only the lower bound is not implied by the box: x1 >= 1.
    assert_eq!(model.num_constraints, 2);
    assert_eq!(model.matrix.rhs(ConstraintId(1)), 1);
    assert_eq!(
        model.matrix.row(ConstraintId(1)).collect::<Vec<_>>(),
        vec![(VarId(0), 1)]
    );
}

#[test]
fn non_boolean_bounds_are_clamped_into_boolean_range() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  -2 <= x1 <= 3

End
";
    // Rejected by default; clamped to [0,1] under `clamp`.
    assert!(matches!(parse_lp_strict(input), Err(ParseError::Syntax(_))));
    let (model, warnings) = parse_cli_input(input, InputFormat::Lp, true).unwrap();
    assert!(
        warnings
            .render(false)
            .contains("Normalizing all user variables"),
        "expected normalization warning under --clamp"
    );
    // Clamped to the [0, 1] box, which needs no row.
    assert_eq!(model.num_constraints, 1);
}

#[test]
fn upper_bound_below_zero_is_rejected() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 <= -1

End
";
    let result = parse_lp(input);
    assert!(matches!(result, Err(ParseError::Syntax(_))));
}

#[test]
fn lower_bound_above_one_is_rejected() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 >= 2

End
";
    let result = parse_lp(input);
    assert!(matches!(result, Err(ParseError::Syntax(_))));
}

#[test]
fn repeated_bounds_are_intersected() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 <= 0
  x1 <= 1

End
";
    let (model, _warning) = parse_lp(input).unwrap();
    // Only the upper bound is not implied by the box: -x1 >= 0.
    assert_eq!(model.num_constraints, 2);
    assert_eq!(model.matrix.rhs(ConstraintId(1)), 0);
    assert_eq!(
        model.matrix.row(ConstraintId(1)).collect::<Vec<_>>(),
        vec![(VarId(0), -1)]
    );
}

#[test]
fn contradictory_repeated_bounds_are_rejected() {
    let input = "
Minimize
  obj: x1

Subject To
  c1: x1 >= 0

Bounds
  x1 >= 1
  x1 <= 0

End
";
    let result = parse_lp(input);
    assert!(matches!(result, Err(ParseError::Syntax(_))));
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

// ── Multi-line constraints ────────────────────────────────────────────────────

/// Operator and RHS on the continuation line.
#[test]
fn multiline_constraint_operator_on_continuation() {
    let input = "
Minimize
  obj: x1 + x2 + x3

Subject To
  c1: x1 + x2
      + x3 >= 1

Binary
  x1 x2 x3

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 1, "no rows for the [0, 1] box");
    assert_eq!(model.num_vars, 3);
    assert_eq!(model.matrix.rhs(ConstraintId(0)), 1);
    let row: Vec<_> = model.matrix.row(ConstraintId(0)).collect();
    assert_eq!(row.len(), 3, "all three terms should be in the constraint");
}

/// Multiple multi-line constraints in sequence; label signals new constraint.
#[test]
fn multiline_constraint_two_constraints_with_labels() {
    let input = "
Minimize
  obj: x1 + x2 + x3 + x4

Subject To
  c1: x1
      + x2 >= 1
  c2: x3
      + x4 >= 1

Binary
  x1 x2 x3 x4

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 2, "no rows for the [0, 1] box");
}

/// Constraint without a label, split across lines.
#[test]
fn multiline_constraint_no_label() {
    let input = "
Minimize
  obj: x1 + x2

Subject To
  x1
  + x2 >= 1

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 1);
    let row: Vec<_> = model.matrix.row(ConstraintId(0)).collect();
    assert_eq!(row.len(), 2);
}

// ── Error messages include line numbers ───────────────────────────────────────

#[test]
fn error_includes_line_number() {
    // No leading newline so lines are deterministic:
    // 1: Minimize  2: obj  3: (blank)  4: Subject To  5: c1 (float here)
    let input = "Minimize\n  obj: x1\n\nSubject To\n  c1: x1 >= 1.5\n\nBinary\n  x1\n\nEnd\n";
    let result = parse_lp(input);
    match result {
        Err(ParseError::FloatCoefficient(msg)) => {
            assert!(
                msg.contains("line 5"),
                "expected 'line 5' in error message, got: {:?}",
                msg
            );
        }
        Err(e) => panic!("expected FloatCoefficient error, got: {}", e),
        Ok(_) => panic!("expected error, got Ok"),
    }
}

// ── Unlabeled single-variable bound constraint following a complete constraint ─

#[test]
fn bound_constraint_after_complete_constraint() {
    // A variable-bound line (no label, single variable, operator, RHS) that
    // immediately follows a complete labeled constraint must be treated as a
    // separate constraint, not appended to the previous one.
    let input = "
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 >= 1
  x2 >= 0

Binary
  x1 x2

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 2);
}

// ── New unlabeled constraint after a complete constraint ──────────────────────

/// A constraint whose LHS spans many continuation lines starts with no label
/// and no operator; the previous constraint is already complete. This must
/// begin a new group, not be appended to the finished one.
#[test]
fn unlabeled_multiline_constraint_after_complete_constraint() {
    let input = "
Minimize
  obj: x1 + x2 + x3

Subject To
  c1: x1 >= 1
  +1 x2
  +1 x3 >= 1

Binary
  x1 x2 x3

End
";
    let (model, _) = parse_lp(input).unwrap();
    assert_eq!(model.num_constraints, 2);
    assert_eq!(model.matrix.rhs(ConstraintId(1)), 1);
    let row: Vec<_> = model.matrix.row(ConstraintId(1)).collect();
    assert_eq!(row.len(), 2);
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

// ── Compressed input: read_lp_file transparently decompresses .gz / .xz ──────

#[test]
fn read_lp_file_handles_gz_and_xz() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let lp = "\
Minimize
  obj: x1 + x2

Subject To
  c1: x1 + x2 >= 1

Binary
  x1 x2

End
";

    // Helper: pipe `lp` through a compressor and write the result to `path`.
    let compress_to = |program: &str, path: &std::path::Path| {
        let mut child = Command::new(program)
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(std::fs::File::create(path).unwrap()))
            .spawn()
            .unwrap_or_else(|_| panic!("{program} not available"));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(lp.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    };

    let dir = std::env::temp_dir();
    let plain = dir.join("vac_lp_read_test.lp");
    let gz = dir.join("vac_lp_read_test.lp.gz");
    let xz = dir.join("vac_lp_read_test.lp.xz");

    std::fs::write(&plain, lp).unwrap();
    compress_to("gzip", &gz);
    compress_to("xz", &xz);

    let from_plain = read_lp_file(&plain).unwrap();
    assert_eq!(from_plain, lp);
    assert_eq!(read_lp_file(&gz).unwrap(), lp);
    assert_eq!(read_lp_file(&xz).unwrap(), lp);

    // All three parse to identical models.
    let (m_plain, _) = parse_lp(&from_plain).unwrap();
    let (m_gz, _) = parse_lp(&read_lp_file(&gz).unwrap()).unwrap();
    let (m_xz, _) = parse_lp(&read_lp_file(&xz).unwrap()).unwrap();
    assert_eq!(m_plain.num_vars, m_gz.num_vars);
    assert_eq!(m_plain.num_vars, m_xz.num_vars);
    assert_eq!(m_plain.num_constraints, m_gz.num_constraints);
    assert_eq!(m_plain.num_constraints, m_xz.num_constraints);

    let _ = std::fs::remove_file(&plain);
    let _ = std::fs::remove_file(&gz);
    let _ = std::fs::remove_file(&xz);
}

// ── MPS parser ────────────────────────────────────────────────────────────────

#[test]
fn detect_input_format_strips_compression_suffix() {
    assert_eq!(detect_input_format("foo.lp"), InputFormat::Lp);
    assert_eq!(detect_input_format("foo.mps"), InputFormat::Mps);
    assert_eq!(detect_input_format("foo.lp.gz"), InputFormat::Lp);
    assert_eq!(detect_input_format("foo.mps.gz"), InputFormat::Mps);
    assert_eq!(detect_input_format("foo.mps.xz"), InputFormat::Mps);
    assert_eq!(detect_input_format("path/to/foo.MPS"), InputFormat::Mps);
    // Unknown / missing extensions fall back to the LP reader.
    assert_eq!(detect_input_format("foo"), InputFormat::Lp);
    assert_eq!(detect_input_format("foo.txt.gz"), InputFormat::Lp);
}

/// An MPS instance and an LP instance describing the same 0/1 problem must
/// produce identical models.
#[test]
fn mps_matches_equivalent_lp() {
    let lp = "\
Minimize
  obj: x1 + 2 x2 + x3
Subject To
  c1: x1 + x2 + x3 >= 1
  c2: x1 + x2 <= 1
  c3: x2 + x3 = 1
Binary
  x1 x2 x3
End
";
    let mps = "\
NAME          example
ROWS
 N  obj
 G  c1
 L  c2
 E  c3
COLUMNS
    MARKER                 'MARKER'                 'INTORG'
    x1        obj            1.0   c1             1.0
    x1        c2             1.0
    x2        obj            2.0   c1             1.0
    x2        c2             1.0   c3             1.0
    x3        obj            1.0   c1             1.0
    x3        c3             1.0
    MARKER                 'MARKER'                 'INTEND'
RHS
    rhs       c1             1.0   c2             1.0
    rhs       c3             1.0
ENDATA
";
    let (m_lp, _) = parse_lp(lp).unwrap();
    let (m_mps, w_mps) = parse_cli_input(mps, InputFormat::Mps, true).unwrap();

    assert_eq!(m_mps.var_names, m_lp.var_names);
    assert_eq!(m_mps.obj, m_lp.obj);
    assert_eq!(m_mps.num_vars, m_lp.num_vars);
    assert_eq!(m_mps.num_constraints, m_lp.num_constraints);
    // The INTORG/INTEND markers flag relaxed integrality, like LP `Binary`.
    assert!(w_mps.integrality_relaxed);
}

#[test]
fn mps_objsense_max_negates_objective() {
    let mps = "\
NAME          test
OBJSENSE
    MAX
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            3   c1             1
RHS
    rhs       c1             1
ENDATA
";
    let (model, _) = parse_mps(mps).unwrap();
    // Maximize negates the stored (minimization) objective.
    assert_eq!(model.obj, vec![-3]);
}

#[test]
fn mps_ranges_expand_to_two_constraints() {
    // A ranged G row `c1 >= 1` with range 2 becomes 1 <= c1 <= 3.
    let with_range = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
RANGES
    rng       c1             2
ENDATA
";
    let no_range = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
ENDATA
";
    let (m_range, _) = parse_mps(with_range).unwrap();
    let (m_plain, _) = parse_mps(no_range).unwrap();
    // The ranged row contributes one extra (upper-bound) constraint.
    assert_eq!(m_range.num_constraints, m_plain.num_constraints + 1);
}

#[test]
fn mps_rejects_fractional_value() {
    let mps = "\
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1.5
RHS
    rhs       c1             1
ENDATA
";
    assert!(matches!(
        parse_mps(mps),
        Err(ParseError::FloatCoefficient(_))
    ));
}

#[test]
fn mps_bounds_fx_and_bv() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
    x2        obj            1   c1             1
BOUNDS
 FX BND       x1             1
 BV BND       x2
ENDATA
";
    let (_model, warnings) = parse_with_warnings(mps, InputFormat::Mps).unwrap();
    // FX x1 = 1 is a valid Boolean fixing; BV is binary. Neither is flagged.
    assert!(warnings.non_boolean_bounds_vars.is_empty());
}

// ── Strict vs --clamp handling of non-0/1 bounds ─────────────────────────────

/// An MPS integer variable with an explicit lower and no `UP` is unbounded
/// above; strict mode (the default) rejects it, `clamp` restricts it to [0,1].
/// This is the `8div-n59k10` `s27` pattern.
#[test]
fn mps_unbounded_above_rejected_unless_clamped() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    s        obj           -1   c1             1
BOUNDS
 LI bnd       s              0
ENDATA
";
    // Strict: rejected because `s` has domain [0, +inf).
    assert!(matches!(parse_mps_strict(mps), Err(ParseError::Syntax(_))));
    // --clamp: accepted, restricted to [0,1].
    let (model, _) = parse_cli_input(mps, InputFormat::Mps, true).unwrap();
    assert_eq!(model.num_vars, 1);
}

/// `MI` (lower = -inf) is likewise rejected in strict mode.
#[test]
fn mps_unbounded_below_rejected_unless_clamped() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x        obj            1   c1             1
BOUNDS
 MI bnd       x
 UP bnd       x              1
ENDATA
";
    assert!(matches!(parse_mps_strict(mps), Err(ParseError::Syntax(_))));
    assert!(parse_cli_input(mps, InputFormat::Mps, true).is_ok());
}

/// A finite upper bound above 1 is rejected by default, clamped under `clamp`.
#[test]
fn mps_finite_upper_above_one_rejected_unless_clamped() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x        obj            1   c1             1
BOUNDS
 UP bnd       x              5
ENDATA
";
    assert!(matches!(parse_mps_strict(mps), Err(ParseError::Syntax(_))));
    assert!(parse_cli_input(mps, InputFormat::Mps, true).is_ok());
}

/// The MPS default lower bound does not count as an explicit declaration.
#[test]
fn mps_one_sided_binary_bound_requires_clamp() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x        obj            1   c1             1
BOUNDS
 UP bnd       x              1
ENDATA
";
    assert!(matches!(parse_mps_strict(mps), Err(ParseError::Syntax(_))));
    assert!(parse_cli_input(mps, InputFormat::Mps, true).is_ok());
}

/// An LP variable with an explicit upper bound above 1 is rejected by default.
#[test]
fn lp_upper_above_one_rejected_unless_clamped() {
    let input = "
Minimize
  obj: x1
Subject To
  c1: x1 >= 1
Bounds
  x1 <= 2
End
";
    assert!(matches!(parse_lp_strict(input), Err(ParseError::Syntax(_))));
    assert!(parse_cli_input(input, InputFormat::Lp, true).is_ok());
}

// ── MPS indicator constraints (big-M linearization) ─────────────────────────

/// `y = 1 -> x1 + x2 <= 1`. With `maxL = 2`, the smallest big-M is `2 - 1 = 1`,
/// giving `x1 + x2 + y <= 2` (stored negated as a `>=` row).
#[test]
fn mps_indicator_le_trigger_one() {
    let mps = "\
NAME          test
ROWS
 N  obj
 L  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
INDICATORS
 IF c1 y 1
ENDATA
";
    let (model, w) = parse_cli_input(mps, InputFormat::Mps, true).unwrap();
    assert!(w.indicators_linearized);
    // Variable order: x1, x2, then y (registered in INDICATORS).
    assert_eq!(
        model.var_names.iter().collect::<Vec<_>>(),
        vec!["x1", "x2", "y"]
    );
    // The indicator constraint is row 0; `<=` is stored negated as `>=`.
    assert_eq!(model.matrix.rhs(ConstraintId(0)), -2);
    assert_eq!(
        model.matrix.row(ConstraintId(0)).collect::<Vec<_>>(),
        vec![(VarId(0), -1), (VarId(1), -1), (VarId(2), -1)]
    );
}

/// `y = 1 -> x1 + x2 >= 1`. With `minL = 0`, the smallest big-M is `1 - 0 = 1`,
/// giving `x1 + x2 - y >= 0`.
#[test]
fn mps_indicator_ge_trigger_one() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
INDICATORS
 IF c1 y 1
ENDATA
";
    let (model, _) = parse_mps(mps).unwrap();
    assert_eq!(model.matrix.rhs(ConstraintId(0)), 0);
    assert_eq!(
        model.matrix.row(ConstraintId(0)).collect::<Vec<_>>(),
        vec![(VarId(0), 1), (VarId(1), 1), (VarId(2), -1)]
    );
}

/// `y = 0 -> x1 + x2 <= 1`. Trigger value 0 flips the sign of the `M` term:
/// `x1 + x2 - y <= 1` (stored negated).
#[test]
fn mps_indicator_le_trigger_zero() {
    let mps = "\
NAME          test
ROWS
 N  obj
 L  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
INDICATORS
 IF c1 y 0
ENDATA
";
    let (model, _) = parse_mps(mps).unwrap();
    assert_eq!(model.matrix.rhs(ConstraintId(0)), -1);
    assert_eq!(
        model.matrix.row(ConstraintId(0)).collect::<Vec<_>>(),
        vec![(VarId(0), -1), (VarId(1), -1), (VarId(2), 1)]
    );
}

/// When the controlled row already holds over the whole `[0,1]` box (`M <= 0`),
/// the indicator is trivially satisfiable and emits no constraint.
#[test]
fn mps_indicator_redundant_row_is_skipped() {
    // x1 + x2 <= 5 is always true for binaries, so nothing is emitted.
    let mps = "\
NAME          test
ROWS
 N  obj
 L  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             5
INDICATORS
 IF c1 y 1
ENDATA
";
    let (model, _) = parse_mps(mps).unwrap();
    // No row remains: bounds within the [0, 1] box add none.
    assert_eq!(model.num_constraints, 0);
}

/// An equality indicator linearizes into both a `<=` and a `>=` big-M row.
#[test]
fn mps_indicator_equality_emits_two_rows() {
    let mps = "\
NAME          test
ROWS
 N  obj
 E  c1
COLUMNS
    x1        obj            1   c1             1
    x2        c1             1
RHS
    rhs       c1             1
INDICATORS
 IF c1 y 1
ENDATA
";
    let (model, _) = parse_mps(mps).unwrap();
    // Two indicator rows; bounds within the [0, 1] box add none.
    assert_eq!(model.num_constraints, 2);
}

#[test]
fn mps_indicator_rejects_bad_trigger_value() {
    let mps = "\
ROWS
 N  obj
 L  c1
COLUMNS
    x1        obj            1   c1             1
RHS
    rhs       c1             1
INDICATORS
 IF c1 y 2
ENDATA
";
    assert!(matches!(parse_mps(mps), Err(ParseError::Syntax(_))));
}

#[test]
fn mps_indicator_unknown_row_errors() {
    let mps = "\
ROWS
 N  obj
 L  c1
COLUMNS
    x1        obj            1   c1             1
RHS
    rhs       c1             1
INDICATORS
 IF nosuchrow y 1
ENDATA
";
    assert!(matches!(parse_mps(mps), Err(ParseError::Syntax(_))));
}

#[test]
fn mps_missing_objective_row_errors() {
    let mps = "\
NAME          test
ROWS
 G  c1
COLUMNS
    x1        c1             1
RHS
    rhs       c1             1
ENDATA
";
    assert!(matches!(parse_mps(mps), Err(ParseError::MissingSection(_))));
}

#[test]
fn mps_missing_name_errors() {
    let mps = "\
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
RHS
    rhs       c1             1
ENDATA
";
    assert!(matches!(parse_mps(mps), Err(ParseError::MissingSection(_))));
}

#[test]
fn mps_missing_endata_errors() {
    let mps = "\
NAME          test
ROWS
 N  obj
 G  c1
COLUMNS
    x1        obj            1   c1             1
RHS
    rhs       c1             1
";
    assert!(matches!(parse_mps(mps), Err(ParseError::MissingSection(_))));
}

#[test]
fn mps_columns_before_rows_errors() {
    let mps = "\
NAME          test
COLUMNS
    x1        obj            1   c1             1
ROWS
 N  obj
 G  c1
ENDATA
";
    assert!(matches!(parse_mps(mps), Err(ParseError::Syntax(_))));
}
