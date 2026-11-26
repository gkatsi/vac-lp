//! CPLEX `.lp` and `.mps` format parsers (§10).
//!
//! Parses a subset of the CPLEX LP format: `Minimize`/`Maximize`,
//! `Subject To`, `Bounds`, `Binary`/`Generals`, `End`, and the corresponding
//! subset of fixed/free MPS (`ROWS`, `COLUMNS`, `RHS`, `RANGES`, `BOUNDS`).
//! All coefficients and RHS values must be integers — floats are rejected
//! (an integral value written as `1.0`/`-3.00`/`1e2` is accepted).
//! `Maximize` (and MPS `OBJSENSE MAX`) negates the objective.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use crate::model::{Model, ModelBuilder};

/// Read an LP instance from `path`, transparently decompressing based on the
/// file extension:
///
/// - `.gz`  — gzip (DEFLATE)
/// - `.xz`  — xz / LZMA2
/// - anything else — read as-is
///
/// The decompressed contents are returned as a UTF-8 `String`.
pub fn read_lp_file(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    let bytes = match ext.as_deref() {
        Some("gz") => {
            let mut buf = Vec::new();
            flate2::read::GzDecoder::new(reader).read_to_end(&mut buf)?;
            buf
        }
        Some("xz") => {
            let mut reader = reader;
            let mut buf = Vec::new();
            lzma_rs::xz_decompress(&mut reader, &mut buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            buf
        }
        _ => {
            let mut reader = reader;
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            buf
        }
    };

    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Input file format, distinguishing the two textual problem formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    /// CPLEX `.lp` format.
    Lp,
    /// Fixed/free MPS format.
    Mps,
}

/// Determine the input format from the file name, ignoring any `.gz`/`.xz`
/// compression suffix. A `.mps` (`.mps.gz`, `.mps.xz`) extension selects the
/// MPS reader; everything else falls back to the LP reader.
pub fn detect_input_format(path: impl AsRef<Path>) -> InputFormat {
    let path = path.as_ref();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    // For a compressed file, the format is given by the extension *inside* the
    // compression suffix, e.g. `foo.mps.gz` -> `mps`.
    let format_ext = match ext.as_deref() {
        Some("gz") | Some("xz") => Path::new(path.file_stem().unwrap_or_default())
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase),
        other => other.map(str::to_string),
    };

    match format_ext.as_deref() {
        Some("mps") => InputFormat::Mps,
        _ => InputFormat::Lp,
    }
}

/// Parse problem `content` strictly according to `format`, returning the model
/// and structured warnings.
pub fn parse_with_warnings(
    content: &str,
    format: InputFormat,
) -> Result<(Model, ParseWarnings), ParseError> {
    parse_cli_input(content, format, false)
}

/// Command-line parser entry point. Unlike the public parsing API, this can
/// opt into normalizing missing or wider bounds.
#[doc(hidden)]
pub fn parse_cli_input(
    content: &str,
    format: InputFormat,
    clamp: bool,
) -> Result<(Model, ParseWarnings), ParseError> {
    match format {
        InputFormat::Lp => parse_lp_impl(content, clamp),
        InputFormat::Mps => parse_mps_impl(content, clamp),
    }
}

/// Structured warnings emitted while normalizing an LP file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParseWarnings {
    /// `Binary`/`Generals` were present; solving proceeds on the LP relaxation.
    pub integrality_relaxed: bool,
    /// Variables missing explicit Boolean bounds.
    pub missing_bounds_vars: Vec<String>,
    /// Variables with explicit bounds outside `[0,1]`.
    pub non_boolean_bounds_vars: Vec<String>,
    /// One or more indicator constraints were linearized via a big-M encoding.
    pub indicators_linearized: bool,
}

impl ParseWarnings {
    /// True when no warning should be printed.
    pub fn is_empty(&self) -> bool {
        !self.integrality_relaxed
            && !self.indicators_linearized
            && self.missing_bounds_vars.is_empty()
            && self.non_boolean_bounds_vars.is_empty()
    }

    fn normalized_var_count(&self) -> usize {
        self.missing_bounds_vars.len() + self.non_boolean_bounds_vars.len()
    }

    fn bounds_summary(&self, include_hint: bool) -> Option<String> {
        let count = self.normalized_var_count();
        if count == 0 {
            return None;
        }
        let mut msg = format!(
            "Normalizing all user variables to explicit 0 <= x <= 1 bounds for {} variables.",
            count
        );
        if include_hint {
            msg.push_str(" Use --print-non01-vars to see the affected variable list.");
        }
        Some(msg)
    }

    fn bounds_verbose(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.missing_bounds_vars.is_empty() {
            parts.push(format!(
                "Missing explicit [0,1] bounds for: {}.",
                self.missing_bounds_vars.join(", ")
            ));
        }
        if !self.non_boolean_bounds_vars.is_empty() {
            parts.push(format!(
                "Non-[0,1] bounds for: {}.",
                self.non_boolean_bounds_vars.join(", ")
            ));
        }
        self.bounds_summary(false).map(|summary| {
            if parts.is_empty() {
                summary
            } else {
                format!("{} {}", summary, parts.join(" "))
            }
        })
    }

    /// Render warnings for CLI output.
    pub fn render(&self, print_non01_vars: bool) -> String {
        let mut warnings = Vec::new();
        if self.integrality_relaxed {
            warnings.push(
                "Solving LP relaxation — integrality constraints are relaxed to [0,1] bounds."
                    .to_string(),
            );
        }
        if self.indicators_linearized {
            warnings.push(
                "Indicator constraints linearized with a big-M encoding — the LP relaxation may \
                 be weaker than the original problem."
                    .to_string(),
            );
        }
        if let Some(bounds) = if print_non01_vars {
            self.bounds_verbose()
        } else {
            self.bounds_summary(true)
        } {
            warnings.push(bounds);
        }
        warnings.join(" ")
    }
}

/// Error variants from LP parsing.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    /// A floating-point coefficient or RHS was encountered.
    FloatCoefficient(String),
    /// A required section was missing.
    MissingSection(String),
    /// Syntax error with message.
    Syntax(String),
}

impl ParseError {
    /// Prepend "line N: " to the message inside the error.
    fn with_line(self, line: usize) -> Self {
        match self {
            ParseError::FloatCoefficient(s) => {
                ParseError::FloatCoefficient(format!("line {}: {}", line, s))
            }
            ParseError::MissingSection(s) => {
                ParseError::MissingSection(format!("line {}: {}", line, s))
            }
            ParseError::Syntax(s) => ParseError::Syntax(format!("line {}: {}", line, s)),
        }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::FloatCoefficient(s) => write!(f, "float coefficient not allowed: {}", s),
            ParseError::MissingSection(s) => write!(f, "missing section: {}", s),
            ParseError::Syntax(s) => write!(f, "syntax error: {}", s),
        }
    }
}

/// Parse a CPLEX `.lp` file in strict mode. Returns `(Model, warning_message)`.
pub fn parse_lp(input: &str) -> Result<(Model, String), ParseError> {
    parse_lp_impl(input, false).map(|(model, warnings)| (model, warnings.render(false)))
}

fn parse_lp_impl(input: &str, clamp: bool) -> Result<(Model, ParseWarnings), ParseError> {
    // ── Pass 1: split into labeled lines, detect section boundaries ──────────
    let mut minimize = true;
    let mut obj_terms: Vec<(i64, usize)> = Vec::new(); // (coeff, variable index)
    let mut raw_constraints: Vec<RawConstraint> = Vec::new();
    let mut has_subject_to = false;
    let mut integrality_warning = false;

    // Variable name → index (insertion order).
    let mut var_order: Vec<String> = Vec::new();
    let mut var_map: HashMap<String, usize> = HashMap::new();

    let mut section = Section::None;

    // We accumulate multi-word section headers specially; store pending obj/constraint text.
    // Each entry carries the 1-based source line number for error reporting.
    // The lines borrow from `input`: a copy of each would double the text.
    let mut pending_obj_lines: Vec<(&str, usize)> = Vec::new();
    let mut pending_constraint_lines: Vec<(&str, usize)> = Vec::new();
    let mut pending_bound_lines: Vec<(&str, usize)> = Vec::new();
    let mut pending_binary_lines: Vec<&str> = Vec::new();

    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        let i = index + 1;

        if line.is_empty() || line.starts_with('\\') {
            continue; // skip blank lines and comments
        }

        let line_lower = line.to_lowercase();

        // Detect section keywords (may span two tokens for "Subject To").
        if line_lower == "minimize"
            || line_lower.starts_with("minimize ")
            || line_lower.starts_with("minimize\t")
        {
            minimize = true;
            section = Section::Objective;
            continue;
        }
        if line_lower == "maximize"
            || line_lower.starts_with("maximize ")
            || line_lower.starts_with("maximize\t")
        {
            minimize = false;
            section = Section::Objective;
            continue;
        }
        // "Subject To" or "subject to"
        if line_lower == "subject to"
            || line_lower.starts_with("subject to ")
            || line_lower == "st"
            || line_lower.starts_with("st ")
        {
            has_subject_to = true;
            section = Section::SubjectTo;
            continue;
        }
        if line_lower == "bounds" || line_lower.starts_with("bounds ") {
            section = Section::Bounds;
            continue;
        }
        if line_lower == "binary"
            || line_lower.starts_with("binary ")
            || line_lower == "generals"
            || line_lower.starts_with("generals ")
        {
            integrality_warning = true;
            section = Section::Binary;
            continue;
        }
        if line_lower == "end" {
            break;
        }

        match section {
            Section::None => {} // ignore
            Section::Objective => {
                pending_obj_lines.push((line, i));
            }
            Section::SubjectTo => {
                pending_constraint_lines.push((line, i));
            }
            Section::Bounds => {
                pending_bound_lines.push((line, i));
            }
            Section::Binary => {
                pending_binary_lines.push(line);
            }
        }
    }

    if !has_subject_to {
        return Err(ParseError::MissingSection("Subject To".to_string()));
    }

    // ── Register variables from Binary section first if they appear there ─────
    // (We register on first-seen across all sections, so actually objective/constraint
    //  sections come first in processing order.)

    // ── Parse objective ───────────────────────────────────────────────────────
    for (line, line_num) in &pending_obj_lines {
        // Strip optional "obj:" label.
        let line = strip_label(line);
        let terms =
            parse_terms(line, &mut var_order, &mut var_map).map_err(|e| e.with_line(*line_num))?;
        obj_terms.extend(terms);
    }

    // ── Parse constraints ─────────────────────────────────────────────────────
    // Join continuation lines: a new constraint starts only when the current
    // accumulated group is complete (contains an operator) AND the new line
    // carries a label. Otherwise the new line is a continuation.
    // Each group is parsed as soon as it is complete, through one buffer.
    let mut current_group = String::new();
    let mut current_line_num = 0usize;
    let mut parse_group = |group: &str, line_num: usize| -> Result<(), ParseError> {
        let rc = parse_constraint(strip_label(group), &mut var_order, &mut var_map)
            .map_err(|e| e.with_line(line_num))?;
        raw_constraints.push(rc);
        Ok(())
    };
    for &(line, line_num) in &pending_constraint_lines {
        let complete = current_group.contains(">=")
            || current_group.contains("<=")
            || current_group.contains('=');
        if !current_group.is_empty() && complete {
            parse_group(&current_group, current_line_num)?;
            current_group.clear();
            current_group.push_str(line);
            current_line_num = line_num;
        } else if current_group.is_empty() {
            current_group.push_str(line);
            current_line_num = line_num;
        } else {
            current_group.push(' ');
            current_group.push_str(line);
        }
    }
    if !current_group.is_empty() {
        parse_group(&current_group, current_line_num)?;
    }
    drop(pending_constraint_lines);

    // ── Parse bounds ─────────────────────────────────────────────────────────
    let mut bounds: HashMap<String, ExplicitBounds> = HashMap::new();
    for (line, line_num) in &pending_bound_lines {
        let line = strip_label(line);
        let parsed = parse_bound(line, &mut var_order, &mut var_map);
        let (var_name, lower, upper) = parsed.map_err(|e| e.with_line(*line_num))?;
        let entry = bounds.entry(var_name).or_default();
        if let Some(lb) = lower {
            entry.lower = Some(entry.lower.map_or(lb, |prev| prev.max(lb)));
            entry.has_lower = true;
        }
        if let Some(ub) = upper {
            entry.upper = Some(entry.upper.map_or(ub, |prev| prev.min(ub)));
            entry.has_upper = true;
        }
    }

    // ── Register variables from Binary section (new vars only) ───────────────
    for line in &pending_binary_lines {
        for word in line.split_whitespace() {
            if !var_map.contains_key(word) {
                var_map.insert(word.to_string(), var_order.len());
                var_order.push(word.to_string());
            }
        }
    }

    assemble_model(AssembledProblem {
        minimize,
        obj_terms,
        raw_constraints,
        var_order,
        bounds,
        integrality_warning,
        // The LP format has no indicator constraints.
        indicators_linearized: false,
        clamp,
    })
}

/// The format-independent contents of a parsed problem, ready to be turned
/// into a [`Model`]. Both the `.lp` and `.mps` front-ends populate this and
/// hand it to [`assemble_model`] so the two formats produce identical models.
struct AssembledProblem {
    minimize: bool,
    obj_terms: Vec<(i64, usize)>,
    raw_constraints: Vec<RawConstraint>,
    var_order: Vec<String>,
    bounds: HashMap<String, ExplicitBounds>,
    integrality_warning: bool,
    indicators_linearized: bool,
    /// When true, restrict out-of-`[0,1]` variable bounds to `[0,1]` (and warn)
    /// instead of rejecting the instance.
    clamp: bool,
}

/// Turn an [`AssembledProblem`] into a [`Model`], normalizing every variable to
/// explicit `0 <= x <= 1` bounds and emitting the corresponding warnings.
fn assemble_model(p: AssembledProblem) -> Result<(Model, ParseWarnings), ParseError> {
    let AssembledProblem {
        minimize,
        obj_terms,
        raw_constraints,
        var_order,
        bounds,
        integrality_warning,
        indicators_linearized,
        clamp,
    } = p;

    let mut b = ModelBuilder::new();

    let nv = var_order.len();
    let mut obj_vec = vec![0i64; nv];
    for &(coeff, idx) in &obj_terms {
        let c = if minimize { coeff } else { -coeff };
        obj_vec[idx] += c;
    }
    for &c in &obj_vec {
        b.add_variable(c);
    }

    // Rows are consumed one at a time, so each one's term list is freed as soon
    // as the model holds it.
    let mut combined = vec![0i64; nv];
    let mut in_row = vec![false; nv];
    let mut order: Vec<usize> = Vec::new();
    let mut terms: Vec<(crate::model::VarId, i64)> = Vec::new();
    for raw in raw_constraints {
        // Both front-ends may list a variable more than once in one row (MPS
        // accumulates repeated column entries); the model builder requires
        // distinct columns, so combine coefficients per variable here, dropping
        // any that cancel to zero.
        order.clear();
        for &(c, idx) in &raw.terms {
            if !in_row[idx] {
                in_row[idx] = true;
                order.push(idx);
            }
            combined[idx] += c;
        }
        terms.clear();
        for &idx in &order {
            if combined[idx] != 0 {
                terms.push((crate::model::VarId(idx as u32), combined[idx]));
            }
            combined[idx] = 0;
            in_row[idx] = false;
        }
        let to_parse_error = |e: crate::solver::MisuseError| ParseError::Syntax(e.to_string());
        match raw.op {
            Op::Ge => {
                b.add_constraint(&terms, raw.rhs, false)
                    .map_err(to_parse_error)?;
            }
            Op::Le => {
                let neg: Vec<_> = terms.iter().map(|&(v, c)| (v, -c)).collect();
                b.add_constraint(&neg, -raw.rhs, false)
                    .map_err(to_parse_error)?;
            }
            Op::Eq => {
                b.add_constraint(&terms, raw.rhs, true)
                    .map_err(to_parse_error)?;
            }
        }
    }

    let mut normalized_bounds: Vec<NormalizedBounds> = Vec::with_capacity(nv);
    for name in &var_order {
        let normalized = normalize_bounds(bounds.get(name), clamp)
            .map_err(|e| ParseError::Syntax(format!("bounds for {}: {}", name, e)))?;
        normalized_bounds.push(normalized);
    }
    for (idx, normalized) in normalized_bounds.iter().enumerate() {
        // A bound the `[0, 1]` box already implies needs no row.
        let var = crate::model::VarId(idx as u32);
        if normalized.effective.lower > 0 {
            b.add_constraint(&[(var, 1)], normalized.effective.lower, false)
                .expect("single-term bound row is always valid");
        }
        if normalized.effective.upper < 1 {
            b.add_constraint(&[(var, -1)], -normalized.effective.upper, false)
                .expect("single-term bound row is always valid");
        }
    }

    let mut model = b.build_without_domain_rows();
    model.var_names = var_order;
    let mut missing_bounds_vars: Vec<String> = Vec::new();
    let mut non_boolean_bounds_vars: Vec<String> = Vec::new();
    for (idx, name) in model.var_names.iter().enumerate() {
        match normalized_bounds[idx].warning {
            BoundsWarning::None => {}
            BoundsWarning::Missing => missing_bounds_vars.push(name.clone()),
            BoundsWarning::NonBoolean => non_boolean_bounds_vars.push(name.clone()),
        }
    }
    Ok((
        model,
        ParseWarnings {
            integrality_relaxed: integrality_warning,
            missing_bounds_vars,
            non_boolean_bounds_vars,
            indicators_linearized,
        },
    ))
}

// ── MPS parser ──────────────────────────────────────────────────────────────

/// Parse a fixed/free MPS file in strict mode. Returns `(Model, warning)`.
pub fn parse_mps(input: &str) -> Result<(Model, String), ParseError> {
    parse_mps_impl(input, false).map(|(model, warnings)| (model, warnings.render(false)))
}

/// Parse a fixed/free MPS file.
///
/// Supports the `OBJSENSE`, `ROWS`, `COLUMNS` (with `INTORG`/`INTEND` integer
/// markers), `RHS`, `RANGES`, and `BOUNDS` sections. The first `N` row is the
/// objective; further `N` rows are treated as free (ignored). As with the LP
/// parser, all numeric values must denote integers and every variable is
/// normalized to `0 <= x <= 1` bounds.
///
fn parse_mps_impl(input: &str, clamp: bool) -> Result<(Model, ParseWarnings), ParseError> {
    let mut minimize = true;
    let mut integrality_warning = false;

    let mut var_order: Vec<String> = Vec::new();
    let mut var_map: HashMap<String, usize> = HashMap::new();
    let mut bounds: HashMap<String, ExplicitBounds> = HashMap::new();

    // Rows in declaration order, plus name -> index for the constraint rows.
    let mut rows: Vec<MpsRow> = Vec::new();
    let mut row_index: HashMap<String, usize> = HashMap::new();
    let mut obj_row: Option<String> = None;
    let mut obj_terms: Vec<(i64, usize)> = Vec::new();

    let mut section = MpsSection::None;
    let mut in_integer_marker = false;
    let mut seen_name = false;
    let mut seen_rows = false;
    let mut seen_columns = false;
    let mut ended_with_endata = false;

    for (line_idx, raw_line) in input.lines().enumerate() {
        let line_num = line_idx + 1;
        // Comments and blank lines.
        if raw_line.trim_start().starts_with('*') || raw_line.trim().is_empty() {
            continue;
        }

        // A section header starts in column 1 (no leading whitespace).
        let is_header = !raw_line.starts_with([' ', '\t']);
        if is_header {
            let mut words = raw_line.split_whitespace();
            let keyword = words.next().unwrap_or("").to_ascii_uppercase();
            section = match keyword.as_str() {
                "NAME" => {
                    seen_name = true;
                    MpsSection::Name
                }
                "OBJSENSE" => {
                    // The sense may be on the same line or the next data line.
                    if let Some(sense) = words.next() {
                        minimize = parse_objsense(sense, line_num)?;
                    }
                    MpsSection::ObjSense
                }
                "ROWS" => {
                    seen_rows = true;
                    MpsSection::Rows
                }
                "COLUMNS" => {
                    if !seen_rows {
                        return Err(ParseError::Syntax(format!(
                            "line {}: COLUMNS section before ROWS",
                            line_num
                        )));
                    }
                    seen_columns = true;
                    MpsSection::Columns
                }
                "RHS" => MpsSection::Rhs,
                "RANGES" => MpsSection::Ranges,
                "BOUNDS" => MpsSection::Bounds,
                "INDICATORS" => MpsSection::Indicators,
                "ENDATA" => {
                    ended_with_endata = true;
                    break;
                }
                other => {
                    return Err(ParseError::Syntax(format!(
                        "line {}: unknown MPS section: {}",
                        line_num, other
                    )));
                }
            };
            continue;
        }

        let fields: Vec<&str> = raw_line.split_whitespace().collect();
        if fields.is_empty() {
            continue;
        }

        match section {
            MpsSection::None | MpsSection::Name => {}
            MpsSection::ObjSense => {
                minimize = parse_objsense(fields[0], line_num)?;
            }
            MpsSection::Rows => {
                if fields.len() < 2 {
                    return Err(ParseError::Syntax(format!(
                        "line {}: malformed ROWS entry",
                        line_num
                    )));
                }
                let rtype = fields[0].to_ascii_uppercase();
                let name = fields[1].to_string();
                match rtype.as_str() {
                    "N" => {
                        // First N row is the objective; later N rows are free.
                        if obj_row.is_none() {
                            obj_row = Some(name);
                        }
                    }
                    "L" | "G" | "E" => {
                        let op = match rtype.as_str() {
                            "L" => Op::Le,
                            "G" => Op::Ge,
                            _ => Op::Eq,
                        };
                        row_index.insert(name.clone(), rows.len());
                        rows.push(MpsRow {
                            op,
                            terms: Vec::new(),
                            rhs: 0,
                            range: None,
                            indicator: None,
                        });
                    }
                    other => {
                        return Err(ParseError::Syntax(format!(
                            "line {}: unknown row type: {}",
                            line_num, other
                        )));
                    }
                }
            }
            MpsSection::Columns => {
                // Integer-section markers: `<name> 'MARKER' 'INTORG'|'INTEND'`.
                if raw_line.contains("'MARKER'") {
                    if raw_line.contains("'INTORG'") {
                        in_integer_marker = true;
                        integrality_warning = true;
                    } else if raw_line.contains("'INTEND'") {
                        in_integer_marker = false;
                    }
                    continue;
                }
                if fields.len() < 3 {
                    return Err(ParseError::Syntax(format!(
                        "line {}: malformed COLUMNS entry",
                        line_num
                    )));
                }
                let col = register_var(fields[0], &mut var_order, &mut var_map);
                if in_integer_marker {
                    integrality_warning = true;
                }
                // Remaining fields come in (row, value) pairs.
                let mut rest = &fields[1..];
                while rest.len() >= 2 {
                    let row_name = rest[0];
                    let value = parse_mps_int(rest[1]).map_err(|e| e.with_line(line_num))?;
                    if Some(row_name) == obj_row.as_deref() {
                        obj_terms.push((value, col));
                    } else if let Some(&idx) = row_index.get(row_name) {
                        rows[idx].terms.push((value, col));
                    } else {
                        return Err(ParseError::Syntax(format!(
                            "line {}: COLUMNS references unknown row: {}",
                            line_num, row_name
                        )));
                    }
                    rest = &rest[2..];
                }
                if rest.len() == 1 {
                    return Err(ParseError::Syntax(format!(
                        "line {}: dangling row name without value",
                        line_num
                    )));
                }
            }
            MpsSection::Rhs => {
                // `<rhsname> <row> <val> [<row> <val>]`; the leading set name is
                // optional in free MPS, so detect it by whether field 0 is a row.
                let entries = mps_named_entries(&fields, &row_index, obj_row.as_deref());
                for (row_name, val_str) in entries {
                    let val = parse_mps_int(val_str).map_err(|e| e.with_line(line_num))?;
                    if Some(row_name) == obj_row.as_deref() {
                        // RHS on the objective is a constant offset; ignored,
                        // matching the LP parser which drops constant terms.
                        continue;
                    }
                    match row_index.get(row_name) {
                        Some(&idx) => rows[idx].rhs = val,
                        None => {
                            return Err(ParseError::Syntax(format!(
                                "line {}: RHS references unknown row: {}",
                                line_num, row_name
                            )));
                        }
                    }
                }
            }
            MpsSection::Ranges => {
                let entries = mps_named_entries(&fields, &row_index, obj_row.as_deref());
                for (row_name, val_str) in entries {
                    let val = parse_mps_int(val_str).map_err(|e| e.with_line(line_num))?;
                    match row_index.get(row_name) {
                        Some(&idx) => rows[idx].range = Some(val),
                        None => {
                            return Err(ParseError::Syntax(format!(
                                "line {}: RANGES references unknown row: {}",
                                line_num, row_name
                            )));
                        }
                    }
                }
            }
            MpsSection::Bounds => {
                // `<type> <bndname> <col> [<value>]`.
                if fields.len() < 3 {
                    return Err(ParseError::Syntax(format!(
                        "line {}: malformed BOUNDS entry",
                        line_num
                    )));
                }
                let btype = fields[0].to_ascii_uppercase();
                let col = fields[2];
                ensure_var_registered(col, &mut var_order, &mut var_map);
                let value = fields
                    .get(3)
                    .map(|s| parse_mps_int(s).map_err(|e| e.with_line(line_num)))
                    .transpose()?;
                apply_mps_bound(&btype, col, value, &mut bounds)
                    .map_err(|e| e.with_line(line_num))?;
            }
            MpsSection::Indicators => {
                // `IF  <row>  <binary_var>  <0|1>`.
                if fields.len() < 4 || !fields[0].eq_ignore_ascii_case("IF") {
                    return Err(ParseError::Syntax(format!(
                        "line {}: malformed INDICATORS entry (expected `IF row var value`)",
                        line_num
                    )));
                }
                let row_name = fields[1];
                let trigger_var = fields[2];
                let trigger_val = parse_mps_int(fields[3]).map_err(|e| e.with_line(line_num))?;
                if trigger_val != 0 && trigger_val != 1 {
                    return Err(ParseError::Syntax(format!(
                        "line {}: indicator trigger value must be 0 or 1, got {}",
                        line_num, trigger_val
                    )));
                }
                let trigger_var = register_var(trigger_var, &mut var_order, &mut var_map);
                match row_index.get(row_name) {
                    Some(&idx) => {
                        if rows[idx].indicator.is_some() {
                            return Err(ParseError::Syntax(format!(
                                "line {}: row {} already has an indicator",
                                line_num, row_name
                            )));
                        }
                        rows[idx].indicator = Some((trigger_var, trigger_val));
                    }
                    None => {
                        return Err(ParseError::Syntax(format!(
                            "line {}: INDICATORS references unknown row: {}",
                            line_num, row_name
                        )));
                    }
                }
            }
        }
    }

    if !seen_name {
        return Err(ParseError::MissingSection("NAME".to_string()));
    }
    if !seen_rows {
        return Err(ParseError::MissingSection("ROWS".to_string()));
    }
    if !seen_columns {
        return Err(ParseError::MissingSection("COLUMNS".to_string()));
    }
    if !ended_with_endata {
        return Err(ParseError::MissingSection("ENDATA".to_string()));
    }
    if obj_row.is_none() {
        return Err(ParseError::MissingSection("objective (N) row".to_string()));
    }

    // In MPS a variable with an explicit lower but no finite `UP` (and any
    // `PL`/`FR` variable) has a +∞ upper bound. Flag those so strict mode can
    // reject them rather than silently clamping to 1.
    for entry in bounds.values_mut() {
        if !entry.has_upper {
            entry.upper_unbounded = true;
        }
    }

    // Expand rows (applying RANGES and INDICATORS) into single-sided
    // RawConstraints.
    let mut indicators_linearized = false;
    let mut raw_constraints: Vec<RawConstraint> = Vec::with_capacity(rows.len());
    for row in rows {
        if row.indicator.is_some() {
            indicators_linearized = true;
        }
        expand_mps_row(row, &mut raw_constraints)?;
    }

    assemble_model(AssembledProblem {
        minimize,
        obj_terms,
        raw_constraints,
        var_order,
        bounds,
        integrality_warning,
        indicators_linearized,
        clamp,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MpsSection {
    None,
    Name,
    ObjSense,
    Rows,
    Columns,
    Rhs,
    Ranges,
    Bounds,
    Indicators,
}

/// A constraint row accumulated while scanning an MPS file.
struct MpsRow {
    op: Op,
    terms: Vec<(i64, usize)>,
    rhs: i64,
    range: Option<i64>,
    /// `Some((trigger_var, trigger_value))` when an `INDICATORS` entry makes
    /// this row conditional; the row is enforced only when `trigger_var ==
    /// trigger_value`.
    indicator: Option<(usize, i64)>,
}

fn parse_objsense(sense: &str, line_num: usize) -> Result<bool, ParseError> {
    match sense.to_ascii_uppercase().as_str() {
        "MIN" | "MINIMIZE" => Ok(true),
        "MAX" | "MAXIMIZE" => Ok(false),
        other => Err(ParseError::Syntax(format!(
            "line {}: unknown OBJSENSE: {}",
            line_num, other
        ))),
    }
}

/// Parse an MPS numeric field that must denote an integer. Plain integers,
/// integral decimals (`1.0`, `-3.00`), and integral scientific notation (`1e2`)
/// are accepted; genuinely fractional values are rejected as floats.
fn parse_mps_int(s: &str) -> Result<i64, ParseError> {
    if let Ok(v) = s.parse::<i64>() {
        return Ok(v);
    }
    match s.parse::<f64>() {
        // 2^53 is the largest f64 with exact unit spacing; stay strictly inside.
        Ok(v) if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 => {
            Ok(v as i64)
        }
        _ => Err(ParseError::FloatCoefficient(s.to_string())),
    }
}

/// Split RHS/RANGES data fields into `(row_name, value)` pairs, skipping the
/// optional leading set-name column. The set name is present when an odd number
/// of fields remain after treating field 0 as a name, or when field 0 is not a
/// known row.
fn mps_named_entries<'a>(
    fields: &'a [&'a str],
    row_index: &HashMap<String, usize>,
    obj_row: Option<&str>,
) -> Vec<(&'a str, &'a str)> {
    let is_row = |name: &str| row_index.contains_key(name) || Some(name) == obj_row;
    // If field 0 names a row and the remaining count is even, there is no set
    // name; otherwise field 0 is the (ignored) set name.
    let start = if !fields.is_empty() && is_row(fields[0]) && fields.len().is_multiple_of(2) {
        0
    } else {
        1
    };
    let mut out = Vec::new();
    let mut i = start;
    while i + 1 < fields.len() {
        out.push((fields[i], fields[i + 1]));
        i += 2;
    }
    out
}

/// Apply a single MPS BOUNDS entry to the explicit-bounds map.
fn apply_mps_bound(
    btype: &str,
    col: &str,
    value: Option<i64>,
    bounds: &mut HashMap<String, ExplicitBounds>,
) -> Result<(), ParseError> {
    let need_value =
        || value.ok_or_else(|| ParseError::Syntax(format!("bound {} requires a value", btype)));
    let entry = bounds.entry(col.to_string()).or_default();
    match btype {
        "UP" | "UI" => {
            let v = need_value()?;
            entry.upper = Some(v);
            entry.has_upper = true;
        }
        "LO" | "LI" => {
            let v = need_value()?;
            entry.lower = Some(v);
            entry.has_lower = true;
        }
        "FX" => {
            let v = need_value()?;
            entry.lower = Some(v);
            entry.upper = Some(v);
            entry.has_lower = true;
            entry.has_upper = true;
        }
        "BV" => {
            entry.lower = Some(0);
            entry.upper = Some(1);
            entry.has_lower = true;
            entry.has_upper = true;
        }
        // Infinite bounds. `MI`/`FR` make the lower side −∞; the +∞ upper of
        // `PL`/`FR` (and of any variable left without a finite `UP`) is detected
        // after parsing by `mark_unbounded_uppers`.
        "MI" => entry.lower_unbounded = true,
        "FR" => entry.lower_unbounded = true,
        "PL" => {}
        other => {
            return Err(ParseError::Syntax(format!("unknown bound type: {}", other)));
        }
    }
    Ok(())
}

/// Expand one MPS row into the single-sided constraints it contributes,
/// appending them to `out`. A row may carry at most one of a RANGES range or an
/// INDICATORS trigger.
fn expand_mps_row(row: MpsRow, out: &mut Vec<RawConstraint>) -> Result<(), ParseError> {
    let MpsRow {
        op,
        terms,
        rhs,
        range,
        indicator,
    } = row;

    if let Some((trigger_var, trigger_val)) = indicator {
        if range.is_some() {
            return Err(ParseError::Syntax(
                "a row cannot have both a RANGES range and an INDICATORS trigger".to_string(),
            ));
        }
        expand_indicator_row(op, terms, rhs, trigger_var, trigger_val, out);
        return Ok(());
    }

    match range {
        None => out.push(RawConstraint { terms, op, rhs }),
        Some(r) => {
            // Two-sided bounds per the MPS RANGES convention.
            let (lower, upper) = match op {
                Op::Le => (rhs - r.abs(), rhs),
                Op::Ge => (rhs, rhs + r.abs()),
                Op::Eq => {
                    if r >= 0 {
                        (rhs, rhs + r)
                    } else {
                        (rhs + r, rhs)
                    }
                }
            };
            out.push(RawConstraint {
                terms: terms.clone(),
                op: Op::Ge,
                rhs: lower,
            });
            out.push(RawConstraint {
                terms,
                op: Op::Le,
                rhs: upper,
            });
        }
    }
    Ok(())
}

/// Add `coeff * var` to a term list, merging into an existing entry for `var`.
fn add_term(terms: &mut Vec<(i64, usize)>, coeff: i64, var: usize) {
    if let Some(entry) = terms.iter_mut().find(|&&mut (_, j)| j == var) {
        entry.0 += coeff;
    } else {
        terms.push((coeff, var));
    }
}

/// Linearize an indicator row `trigger_var == trigger_val -> (terms op rhs)`
/// using the smallest big-M derived from the `[0,1]` variable box.
///
/// For `L(x) = Σ a_j x_j` over `x_j ∈ {0,1}`, the activity bounds are
/// `maxL = Σ max(a_j, 0)` and `minL = Σ min(a_j, 0)`. With `M` chosen so the
/// relaxed row is exactly vacuous in the off-state:
/// `L ≤ rhs` uses `M = maxL - rhs`, and `L ≥ rhs` uses `M = rhs - minL`.
///
/// When `M ≤ 0` the row already holds for every point in the box, so the
/// indicator is trivially satisfiable and contributes no constraint.
fn expand_indicator_row(
    op: Op,
    terms: Vec<(i64, usize)>,
    rhs: i64,
    trigger_var: usize,
    trigger_val: i64,
    out: &mut Vec<RawConstraint>,
) {
    match op {
        Op::Le => push_indicator_le(terms, rhs, trigger_var, trigger_val, out),
        Op::Ge => push_indicator_ge(terms, rhs, trigger_var, trigger_val, out),
        Op::Eq => {
            // An equality is the conjunction of `≤ rhs` and `≥ rhs`.
            push_indicator_le(terms.clone(), rhs, trigger_var, trigger_val, out);
            push_indicator_ge(terms, rhs, trigger_var, trigger_val, out);
        }
    }
}

fn push_indicator_le(
    mut terms: Vec<(i64, usize)>,
    rhs: i64,
    trigger_var: usize,
    trigger_val: i64,
    out: &mut Vec<RawConstraint>,
) {
    let max_l: i64 = terms.iter().map(|(c, _)| (*c).max(0)).sum();
    let m = max_l - rhs;
    if m <= 0 {
        return; // `L ≤ rhs` already holds for every point in [0,1]^n.
    }
    // Active iff trigger_var == trigger_val:
    //   val 1:  L + M y ≤ rhs + M
    //   val 0:  L − M y ≤ rhs
    if trigger_val == 1 {
        add_term(&mut terms, m, trigger_var);
        out.push(RawConstraint {
            terms,
            op: Op::Le,
            rhs: rhs + m,
        });
    } else {
        add_term(&mut terms, -m, trigger_var);
        out.push(RawConstraint {
            terms,
            op: Op::Le,
            rhs,
        });
    }
}

fn push_indicator_ge(
    mut terms: Vec<(i64, usize)>,
    rhs: i64,
    trigger_var: usize,
    trigger_val: i64,
    out: &mut Vec<RawConstraint>,
) {
    let min_l: i64 = terms.iter().map(|(c, _)| (*c).min(0)).sum();
    let m = rhs - min_l;
    if m <= 0 {
        return; // `L ≥ rhs` already holds for every point in [0,1]^n.
    }
    // Active iff trigger_var == trigger_val:
    //   val 1:  L − M y ≥ rhs − M
    //   val 0:  L + M y ≥ rhs
    if trigger_val == 1 {
        add_term(&mut terms, -m, trigger_var);
        out.push(RawConstraint {
            terms,
            op: Op::Ge,
            rhs: rhs - m,
        });
    } else {
        add_term(&mut terms, m, trigger_var);
        out.push(RawConstraint {
            terms,
            op: Op::Ge,
            rhs,
        });
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Objective,
    SubjectTo,
    Bounds,
    Binary,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Ge,
    Le,
    Eq,
}

struct RawConstraint {
    terms: Vec<(i64, usize)>,
    op: Op,
    rhs: i64,
}

#[derive(Default)]
struct ExplicitBounds {
    lower: Option<i64>,
    upper: Option<i64>,
    has_lower: bool,
    has_upper: bool,
    /// The variable's true upper bound is +∞ (MPS: an explicit lower with no
    /// `UP`, or `PL`/`FR`). Such a variable is not 0/1-representable.
    upper_unbounded: bool,
    /// The variable's true lower bound is −∞ (MPS: `MI`/`FR`).
    lower_unbounded: bool,
}

#[derive(Clone, Copy)]
struct EffectiveBounds {
    lower: i64,
    upper: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundsWarning {
    None,
    Missing,
    NonBoolean,
}

#[derive(Clone, Copy)]
struct NormalizedBounds {
    effective: EffectiveBounds,
    warning: BoundsWarning,
}

/// Strip an optional "name:" label from the front of a line.
fn strip_label(s: &str) -> &str {
    let word_end = s
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    let after = s[word_end..].trim_start_matches([' ', '\t']);
    if after.starts_with(':') {
        after.strip_prefix(':').unwrap().trim_start()
    } else {
        s
    }
}

/// Parse a constraint line "terms >= rhs" / "<= rhs" / "= rhs".
fn parse_constraint(
    s: &str,
    var_order: &mut Vec<String>,
    var_map: &mut HashMap<String, usize>,
) -> Result<RawConstraint, ParseError> {
    let (lhs_str, op, rhs_str) = if let Some(p) = s.find(">=") {
        (&s[..p], Op::Ge, s[p + 2..].trim())
    } else if let Some(p) = s.find("<=") {
        (&s[..p], Op::Le, s[p + 2..].trim())
    } else if let Some(p) = s.find('=') {
        (&s[..p], Op::Eq, s[p + 1..].trim())
    } else {
        return Err(ParseError::Syntax(format!("no operator in: {}", s)));
    };

    if rhs_str.contains('.') {
        return Err(ParseError::FloatCoefficient(rhs_str.to_string()));
    }
    let rhs = rhs_str
        .parse::<i64>()
        .map_err(|_| ParseError::Syntax(format!("bad RHS: {}", rhs_str)))?;

    let terms = parse_terms(lhs_str.trim(), var_order, var_map)?;
    Ok(RawConstraint { terms, op, rhs })
}

fn parse_bound_number(s: &str) -> Result<i64, ParseError> {
    if s.contains('.') {
        return Err(ParseError::FloatCoefficient(s.to_string()));
    }
    s.parse::<i64>()
        .map_err(|_| ParseError::Syntax(format!("bad bound: {}", s)))
}

/// The index of `var_name`, registering it first if it is new.
fn register_var(
    var_name: &str,
    var_order: &mut Vec<String>,
    var_map: &mut HashMap<String, usize>,
) -> usize {
    if let Some(&j) = var_map.get(var_name) {
        return j;
    }
    let j = var_order.len();
    var_map.insert(var_name.to_string(), j);
    var_order.push(var_name.to_string());
    j
}

fn ensure_var_registered(
    var_name: &str,
    var_order: &mut Vec<String>,
    var_map: &mut HashMap<String, usize>,
) -> String {
    if !var_map.contains_key(var_name) {
        var_map.insert(var_name.to_string(), var_order.len());
        var_order.push(var_name.to_string());
    }
    var_name.to_string()
}

fn parse_bound(
    s: &str,
    var_order: &mut Vec<String>,
    var_map: &mut HashMap<String, usize>,
) -> Result<(String, Option<i64>, Option<i64>), ParseError> {
    let mut normalized = String::with_capacity(s.len() + 8);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '<' | '>' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                normalized.push(' ');
                normalized.push(chars[i]);
                normalized.push('=');
                normalized.push(' ');
                i += 2;
            }
            '=' => {
                normalized.push(' ');
                normalized.push('=');
                normalized.push(' ');
                i += 1;
            }
            c => {
                normalized.push(c);
                i += 1;
            }
        }
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    match tokens.as_slice() {
        [var, free] if free.eq_ignore_ascii_case("free") => {
            let var_name = ensure_var_registered(var, var_order, var_map);
            Ok((var_name, None, None))
        }
        [lo, "<=", var, "<=", hi] => {
            let lower = parse_bound_number(lo)?;
            let upper = parse_bound_number(hi)?;
            let var_name = ensure_var_registered(var, var_order, var_map);
            Ok((var_name, Some(lower), Some(upper)))
        }
        [lhs, "<=", rhs] => {
            if let Ok(lower) = parse_bound_number(lhs) {
                let var_name = ensure_var_registered(rhs, var_order, var_map);
                return Ok((var_name, Some(lower), None));
            }
            let upper = parse_bound_number(rhs)?;
            let var_name = ensure_var_registered(lhs, var_order, var_map);
            Ok((var_name, None, Some(upper)))
        }
        [lhs, ">=", rhs] => {
            if let Ok(upper) = parse_bound_number(lhs) {
                let var_name = ensure_var_registered(rhs, var_order, var_map);
                return Ok((var_name, None, Some(upper)));
            }
            let lower = parse_bound_number(rhs)?;
            let var_name = ensure_var_registered(lhs, var_order, var_map);
            Ok((var_name, Some(lower), None))
        }
        [var, "=", val] => {
            let bound = parse_bound_number(val)?;
            let var_name = ensure_var_registered(var, var_order, var_map);
            Ok((var_name, Some(bound), Some(bound)))
        }
        _ => Err(ParseError::Syntax(format!("unsupported bound: {}", s))),
    }
}

fn normalize_bounds(
    explicit: Option<&ExplicitBounds>,
    clamp: bool,
) -> Result<NormalizedBounds, ParseError> {
    if !clamp {
        let Some(bounds) = explicit else {
            return Err(ParseError::Syntax(
                "missing explicit lower and upper bounds within [0,1]; pass --clamp to add them"
                    .to_string(),
            ));
        };
        if !bounds.has_lower || !bounds.has_upper {
            let missing = match (bounds.has_lower, bounds.has_upper) {
                (false, false) => "lower and upper",
                (false, true) => "lower",
                (true, false) => "upper",
                (true, true) => unreachable!(),
            };
            return Err(ParseError::Syntax(format!(
                "missing explicit {missing} bound within [0,1]; pass --clamp to add it"
            )));
        }
    }

    let lower_decl = explicit.and_then(|b| b.lower).unwrap_or(0);
    let upper_decl = explicit.and_then(|b| b.upper).unwrap_or(1);

    if upper_decl < 0 {
        return Err(ParseError::Syntax(format!(
            "upper bound {} is below 0",
            upper_decl
        )));
    }
    if lower_decl > 1 {
        return Err(ParseError::Syntax(format!(
            "lower bound {} is above 1",
            lower_decl
        )));
    }
    if lower_decl > upper_decl {
        return Err(ParseError::Syntax(format!(
            "lower bound {} exceeds upper bound {}",
            lower_decl, upper_decl
        )));
    }

    // Unless clamping is explicitly requested, refuse a variable whose declared
    // domain extends outside [0,1]: silently clamping it would drop feasible
    // values and can yield a bound that is invalid for the original problem.
    if !clamp && let Some(b) = explicit {
        if b.upper_unbounded {
            return Err(ParseError::Syntax(
                "unbounded above (not 0/1-representable); pass --clamp to restrict it to [0,1]"
                    .to_string(),
            ));
        }
        if b.lower_unbounded {
            return Err(ParseError::Syntax(
                "unbounded below (not 0/1-representable); pass --clamp to restrict it to [0,1]"
                    .to_string(),
            ));
        }
        if upper_decl > 1 {
            return Err(ParseError::Syntax(format!(
                "upper bound {} exceeds 1 (not 0/1-representable); pass --clamp to restrict it to \
                 [0,1]",
                upper_decl
            )));
        }
        if lower_decl < 0 {
            return Err(ParseError::Syntax(format!(
                "lower bound {} is below 0 (not 0/1-representable); pass --clamp to restrict it to \
                 [0,1]",
                lower_decl
            )));
        }
    }

    let lower = lower_decl.max(0);
    let upper = upper_decl.min(1);
    if lower > upper {
        return Err(ParseError::Syntax(format!(
            "normalized bounds [{} , {}] are infeasible",
            lower, upper
        )));
    }

    let warning = match explicit {
        None => BoundsWarning::Missing,
        Some(explicit)
            if explicit.has_lower
                && explicit.has_upper
                && ((explicit.lower == Some(0) && explicit.upper == Some(1))
                    || (explicit.lower == Some(0) && explicit.upper == Some(0))
                    || (explicit.lower == Some(1) && explicit.upper == Some(1))) =>
        {
            BoundsWarning::None
        }
        Some(_) => BoundsWarning::NonBoolean,
    };

    Ok(NormalizedBounds {
        effective: EffectiveBounds { lower, upper },
        warning,
    })
}

/// Parse a linear expression string into `(coeff, var_name)` pairs.
fn parse_terms(
    s: &str,
    var_order: &mut Vec<String>,
    var_map: &mut HashMap<String, usize>,
) -> Result<Vec<(i64, usize)>, ParseError> {
    let mut terms = Vec::new();
    let mut s = s.trim();

    loop {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }

        // Sign.
        let sign: i64;
        if s.starts_with('+') {
            sign = 1;
            s = s[1..].trim_start();
        } else if s.starts_with('-') {
            sign = -1;
            s = s[1..].trim_start();
        } else {
            sign = 1;
        }

        if s.is_empty() {
            break;
        }

        // Coefficient (optional integer before variable name).
        let (coeff, rest): (i64, &str);
        if s.starts_with(|c: char| c.is_ascii_digit()) {
            let num_end = s
                .find(|c: char| !c.is_ascii_digit() && c != '.')
                .unwrap_or(s.len());
            let num_str = &s[..num_end];
            if num_str.contains('.') {
                return Err(ParseError::FloatCoefficient(num_str.to_string()));
            }
            coeff = num_str
                .parse::<i64>()
                .map_err(|_| ParseError::Syntax(format!("bad number: {}", num_str)))?;
            rest = s[num_end..].trim_start();
        } else {
            coeff = 1;
            rest = s;
        }

        s = rest;

        // Variable name.
        let var_end = s
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(s.len());
        if var_end == 0 {
            break;
        }
        let var = register_var(&s[..var_end], var_order, var_map);
        s = &s[var_end..];

        terms.push((sign * coeff, var));
    }

    Ok(terms)
}

// ── LP writer ───────────────────────────────────────────────────────────────

/// Write `model` in CPLEX `.lp` format, readable by [`parse_lp`] and by
/// external LP solvers.
///
/// The unit box is written as a `Bounds` section; the rows asserting it that
/// [`ModelBuilder::build`] adds are left out. `comment` lines, if any, go at
/// the top as `\` comments.
pub fn write_lp(model: &Model, comment: &[String], out: &mut impl io::Write) -> io::Result<()> {
    use crate::model::{ConstraintId, VarId};

    let name = |j: usize| -> String {
        model
            .var_names
            .get(j)
            .cloned()
            .unwrap_or_else(|| format!("x{j}"))
    };
    let write_terms = |out: &mut dyn io::Write, terms: &mut dyn Iterator<Item = (VarId, i64)>| {
        let mut first = true;
        for (j, c) in terms {
            if c == 0 {
                continue;
            }
            let sign = if c < 0 { "-" } else { "+" };
            if first && c > 0 {
                write!(out, " {} {}", c, name(j.0 as usize))?;
            } else {
                write!(out, " {} {} {}", sign, c.unsigned_abs(), name(j.0 as usize))?;
            }
            first = false;
        }
        if first {
            write!(out, " 0 {}", name(0))?;
        }
        Ok::<(), io::Error>(())
    };

    for line in comment {
        writeln!(out, "\\ {line}")?;
    }
    writeln!(out, "Minimize")?;
    write!(out, " obj:")?;
    if model.num_vars == 0 {
        writeln!(out)?;
    } else {
        write_terms(
            out,
            &mut model
                .obj
                .iter()
                .enumerate()
                .map(|(j, &c)| (VarId(j as u32), c)),
        )?;
        writeln!(out)?;
    }
    writeln!(out, "Subject To")?;
    for i in 0..model.num_constraints {
        let c_id = ConstraintId(i as u32);
        let rhs = model.matrix.rhs(c_id);
        let eq = model.matrix.is_equality(c_id);
        let mut row = model.matrix.row(c_id).filter(|&(_, c)| c != 0);
        if !eq
            && let Some((_, c)) = row.next()
            && row.next().is_none()
            && matches!((c, rhs), (1, 0) | (-1, -1))
        {
            continue;
        }
        write!(out, " c{i}:")?;
        write_terms(out, &mut model.matrix.row(c_id))?;
        writeln!(out, " {} {}", if eq { "=" } else { ">=" }, rhs)?;
    }
    writeln!(out, "Bounds")?;
    for j in 0..model.num_vars {
        writeln!(out, " 0 <= {} <= 1", name(j))?;
    }
    writeln!(out, "End")
}
