//! CPLEX `.lp` format parser (§10).
//!
//! Parses a subset of the CPLEX LP format: `Minimize`/`Maximize`,
//! `Subject To`, `Bounds`, `Binary`/`Generals`, `End`.
//! All coefficients and RHS values must be integers — floats are rejected.
//! `Maximize` negates the objective.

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

/// Structured warnings emitted while normalizing an LP file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParseWarnings {
    /// `Binary`/`Generals` were present; solving proceeds on the LP relaxation.
    pub integrality_relaxed: bool,
    /// Variables missing explicit Boolean bounds.
    pub missing_bounds_vars: Vec<String>,
    /// Variables with explicit bounds outside `[0,1]`.
    pub non_boolean_bounds_vars: Vec<String>,
}

impl ParseWarnings {
    /// True when no warning should be printed.
    pub fn is_empty(&self) -> bool {
        !self.integrality_relaxed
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

/// Parse a CPLEX `.lp` file. Returns `(Model, warning_message)`.
pub fn parse_lp(input: &str) -> Result<(Model, String), ParseError> {
    parse_lp_with_warnings(input).map(|(model, warnings)| (model, warnings.render(false)))
}

/// Parse a CPLEX `.lp` file and return structured warning details.
pub fn parse_lp_with_warnings(input: &str) -> Result<(Model, ParseWarnings), ParseError> {
    // ── Pass 1: split into labeled lines, detect section boundaries ──────────
    let mut minimize = true;
    let mut obj_terms: Vec<(i64, String)> = Vec::new(); // (coeff, var_name)
    let mut raw_constraints: Vec<RawConstraint> = Vec::new();
    let mut has_subject_to = false;
    let mut integrality_warning = false;

    // Variable name → index (insertion order).
    let mut var_order: Vec<String> = Vec::new();
    let mut var_map: HashMap<String, usize> = HashMap::new();

    let mut section = Section::None;

    // We accumulate multi-word section headers specially; store pending obj/constraint text.
    // Each entry carries the 1-based source line number for error reporting.
    let mut pending_obj_lines: Vec<(String, usize)> = Vec::new();
    let mut pending_constraint_lines: Vec<(String, usize)> = Vec::new();
    let mut pending_bound_lines: Vec<(String, usize)> = Vec::new();
    let mut pending_binary_lines: Vec<String> = Vec::new();

    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;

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
                pending_obj_lines.push((line.to_string(), i));
            }
            Section::SubjectTo => {
                pending_constraint_lines.push((line.to_string(), i));
            }
            Section::Bounds => {
                pending_bound_lines.push((line.to_string(), i));
            }
            Section::Binary => {
                pending_binary_lines.push(line.to_string());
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
    let mut constraint_groups: Vec<(String, usize)> = Vec::new();
    let mut current_group = String::new();
    let mut current_line_num = 0usize;
    for (line, line_num) in &pending_constraint_lines {
        let complete = current_group.contains(">=")
            || current_group.contains("<=")
            || current_group.contains('=');
        if !current_group.is_empty() && complete {
            constraint_groups.push((current_group.clone(), current_line_num));
            current_group = line.clone();
            current_line_num = *line_num;
        } else if current_group.is_empty() {
            current_group = line.clone();
            current_line_num = *line_num;
        } else {
            current_group.push(' ');
            current_group.push_str(line);
        }
    }
    if !current_group.is_empty() {
        constraint_groups.push((current_group, current_line_num));
    }
    for (group, line_num) in &constraint_groups {
        let line = strip_label(group);
        let rc = parse_constraint(line, &mut var_order, &mut var_map)
            .map_err(|e| e.with_line(*line_num))?;
        raw_constraints.push(rc);
    }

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

    // ── Build model ───────────────────────────────────────────────────────────
    let mut b = ModelBuilder::new();

    let nv = var_order.len();
    let mut obj_vec = vec![0i64; nv];
    for (coeff, var_name) in &obj_terms {
        let idx = *var_map.get(var_name.as_str()).unwrap();
        let c = if minimize { *coeff } else { -coeff };
        obj_vec[idx] += c;
    }
    for &c in &obj_vec {
        b.add_variable(c);
    }

    for raw in &raw_constraints {
        let terms: Vec<(crate::model::VarId, i64)> = raw
            .terms
            .iter()
            .map(|(c, name)| {
                let idx = *var_map.get(name.as_str()).unwrap();
                (crate::model::VarId(idx as u32), *c)
            })
            .collect();
        match raw.op {
            Op::Ge => {
                b.add_constraint(&terms, raw.rhs, false);
            }
            Op::Le => {
                let neg: Vec<_> = terms.iter().map(|&(v, c)| (v, -c)).collect();
                b.add_constraint(&neg, -raw.rhs, false);
            }
            Op::Eq => {
                b.add_constraint(&terms, raw.rhs, true);
            }
        }
    }

    let mut normalized_bounds: Vec<NormalizedBounds> = Vec::with_capacity(nv);
    for name in &var_order {
        let normalized = normalize_bounds(bounds.get(name))
            .map_err(|e| ParseError::Syntax(format!("bounds for {}: {}", name, e)))?;
        normalized_bounds.push(normalized);
    }
    for (idx, normalized) in normalized_bounds.iter().enumerate() {
        let var = crate::model::VarId(idx as u32);
        b.add_constraint(&[(var, 1)], normalized.effective.lower, false);
        b.add_constraint(&[(var, -1)], -normalized.effective.upper, false);
    }

    let mut model = b.build();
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
        },
    ))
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
    terms: Vec<(i64, String)>,
    op: Op,
    rhs: i64,
}

#[derive(Default)]
struct ExplicitBounds {
    lower: Option<i64>,
    upper: Option<i64>,
    has_lower: bool,
    has_upper: bool,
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

fn normalize_bounds(explicit: Option<&ExplicitBounds>) -> Result<NormalizedBounds, ParseError> {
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
) -> Result<Vec<(i64, String)>, ParseError> {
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
        let var_name = s[..var_end].to_string();
        s = &s[var_end..];

        if !var_map.contains_key(&var_name) {
            var_map.insert(var_name.clone(), var_order.len());
            var_order.push(var_name.clone());
        }

        terms.push((sign * coeff, var_name));
    }

    Ok(terms)
}
