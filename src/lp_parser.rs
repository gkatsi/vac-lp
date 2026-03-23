//! CPLEX `.lp` format parser (§10).
//!
//! Parses a subset of the CPLEX LP format: `Minimize`/`Maximize`,
//! `Subject To`, `Bounds` (ignored), `Binary`/`Generals`, `End`.
//! All coefficients and RHS values must be integers — floats are rejected.
//! `Maximize` negates the objective.

use std::collections::HashMap;

use crate::model::{Model, ModelBuilder};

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
///
/// The `warning_message` is non-empty if integrality constraints were
/// encountered (`Binary`/`Generals` sections) — the LP relaxation is solved.
pub fn parse_lp(input: &str) -> Result<(Model, String), ParseError> {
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
            Section::Bounds => {} // ignore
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

    let mut model = b.build();
    model.var_names = var_order;
    let warning = if integrality_warning {
        "Solving LP relaxation — integrality constraints are relaxed to [0,1] bounds.".to_string()
    } else {
        String::new()
    };

    Ok((model, warning))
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
