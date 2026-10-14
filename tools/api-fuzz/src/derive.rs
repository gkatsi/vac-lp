//! Alternative histories: a second program reaching the same caller-visible
//! model by a different route, or an equivalent model under a different
//! encoding.
//!
//! A derivation is another *test execution*, never an expected result for the
//! program it came from. The campaign validates each history independently
//! against the same oracles; it does not compare lower bounds, fixings, events,
//! or ticks between two histories, either of which may be valid while reaching
//! a different fixpoint.

use std::collections::{HashMap, HashSet};

use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

use crate::minimize::repair_actions;
use crate::state::program_is_valid;
use crate::{ApiProgram, ModelState};

/// A program derived from another, labelled with the transformation that built
/// it. The label names the fixture a failure is preserved as.
#[derive(Debug, Clone)]
pub struct Derived {
    pub name: &'static str,
    pub program: ApiProgram,
}

/// A transformation over a program's actions. `None` means the transformation
/// does not apply to this program.
type Transform = fn(&[TraceRecord]) -> Option<Vec<TraceRecord>>;

/// Every transformation, in a fixed order, so that which ones a campaign runs
/// is reproducible from the seed alone.
const TRANSFORMS: &[(&str, Transform)] = &[
    // Incremental-history transformations: the same final model, reached with
    // different retained state.
    ("defer-solves", defer_solves),
    ("solve-each-change", solve_each_change),
    ("repeat-final-solve", repeat_final_solve),
    ("direct-final-row", direct_final_row),
    ("split-upper-bound", split_upper_bound),
    // Equivalent-model transformations: a different encoding of a model with
    // the same feasible set and the same integer optimum.
    ("permute-variables", permute_variables),
    ("reverse-terms", reverse_terms),
    ("scale-rows", scale_rows),
    ("pad-zero-terms", pad_zero_terms),
    ("duplicate-row", duplicate_row),
    ("implied-box-row", implied_box_row),
];

/// Every derivation of `program` that is a valid action program in its own
/// right and differs from it. A transformation whose result would violate a
/// documented precondition is skipped: an invalid program is a property of this
/// harness, not a solver finding.
pub fn derive(program: &ApiProgram) -> Vec<Derived> {
    let header = program.records()[0].clone();
    // A derivation reaches the same model by another route, so whatever a
    // capture observed along the old one no longer describes it. Drop the
    // observations before transforming rather than leaving each transformation
    // to reason about records it does not act on.
    let actions: Vec<_> = program
        .actions()
        .iter()
        .filter(|record| !matches!(record, TraceRecord::ObserveSolve { .. }))
        .cloned()
        .collect();
    let base = repair_actions(&actions);
    let mut derived = Vec::new();
    for (name, transform) in TRANSFORMS {
        let Some(candidate) = transform(&actions) else {
            continue;
        };
        let candidate = repair_actions(&candidate);
        if shape(&candidate) == shape(&base) || !program_is_valid(&candidate) {
            continue;
        }
        let mut records = Vec::with_capacity(candidate.len() + 1);
        records.push(header.clone());
        records.extend(candidate);
        derived.push(Derived {
            name,
            program: ApiProgram::from_records(records).expect("a derivation preserves the header"),
        });
    }
    derived
}

/// Hold every addition back to a single solve at the end, rather than solving
/// as the model grows.
fn defer_solves(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let solves = actions
        .iter()
        .filter(|action| matches!(action, TraceRecord::Solve))
        .count();
    if solves < 2 {
        return None;
    }
    let mut out: Vec<_> = actions
        .iter()
        .filter(|action| !matches!(action, TraceRecord::Solve))
        .cloned()
        .collect();
    out.push(TraceRecord::Solve);
    Some(out)
}

/// Solve after every edit, rather than at the points the program chose. A solve
/// commits dual state that entering pure-LP mode must precede, so only edits
/// after the last such record gain one.
fn solve_each_change(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let first = actions
        .iter()
        .rposition(|action| matches!(action, TraceRecord::SetPureLp { .. }))
        .map_or(0, |index| index + 1);
    let mut out = Vec::with_capacity(2 * actions.len());
    let mut inserted = false;
    for (index, action) in actions.iter().enumerate() {
        out.push(action.clone());
        let edits = matches!(
            action,
            TraceRecord::AddVariable { .. }
                | TraceRecord::AddConstraint { .. }
                | TraceRecord::ModifyConstraint { .. }
                | TraceRecord::DecomposeSlack { .. }
                | TraceRecord::SetUpperBound { .. }
        );
        if index >= first && edits && !matches!(actions.get(index + 1), Some(TraceRecord::Solve)) {
            out.push(TraceRecord::Solve);
            inserted = true;
        }
    }
    inserted.then_some(out)
}

/// Repeat the solve the program ends on, with nothing in between.
fn repeat_final_solve(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    matches!(actions.last(), Some(TraceRecord::Solve)).then(|| {
        let mut out = actions.to_vec();
        out.push(TraceRecord::Solve);
        out
    })
}

/// State each row in its final form when it is added, rather than adding it and
/// modifying it later.
fn direct_final_row(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let layout = Layout::of(actions);
    let mut added = HashMap::new();
    let mut modified = HashMap::new();
    for (index, action) in actions.iter().enumerate() {
        let Some(row) = layout.writes_row[index] else {
            continue;
        };
        match action {
            TraceRecord::AddConstraint { .. } => {
                added.insert(row, index);
            }
            TraceRecord::ModifyConstraint { .. } => {
                modified.insert(row, index);
            }
            _ => {}
        }
    }

    let mut folded = HashMap::new();
    for (row, modify) in modified {
        let Some(&add) = added.get(&row) else {
            continue;
        };
        let TraceRecord::ModifyConstraint {
            terms,
            rhs,
            equality,
            ..
        } = &actions[modify]
        else {
            continue;
        };
        // The final row can only be stated up front if every variable it names
        // already exists there.
        let available = layout.vars_before[add] as u32;
        let reaches_forward = terms.iter().any(|term| match &term.var {
            IdRef::Id(id) => *id >= available,
            IdRef::Alias(_) => true,
        });
        if !reaches_forward {
            folded.insert(row, (terms.clone(), *rhs, *equality));
        }
    }
    if folded.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(actions.len());
    for (index, action) in actions.iter().enumerate() {
        let row = layout.writes_row[index];
        match action {
            TraceRecord::AddConstraint { result, alias, .. } => {
                if let Some((terms, rhs, equality)) = row.and_then(|row| folded.get(&row)) {
                    out.push(TraceRecord::AddConstraint {
                        terms: terms.clone(),
                        rhs: *rhs,
                        equality: *equality,
                        result: *result,
                        alias: alias.clone(),
                    });
                    continue;
                }
            }
            TraceRecord::ModifyConstraint { .. }
                if row.is_some_and(|row| folded.contains_key(&row)) =>
            {
                continue;
            }
            _ => {}
        }
        out.push(action.clone());
    }
    Some(out)
}

/// Reach the first cutoff in two monotone steps with a solve between them,
/// rather than in one.
fn split_upper_bound(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let index = actions
        .iter()
        .position(|action| matches!(action, TraceRecord::SetUpperBound { .. }))?;
    let TraceRecord::SetUpperBound { value, .. } = &actions[index] else {
        return None;
    };
    // This is the program's first cutoff, so a looser one cannot relax a bound
    // the solver already holds.
    let looser = value.parse::<i64>().ok()?.checked_add(1)?;
    let mut out = actions.to_vec();
    out.splice(
        index..index,
        [
            TraceRecord::SetUpperBound {
                value: looser.to_string(),
                // A looser cutoff is not the one the program's solution
                // justifies, so this step rests on an assumption whatever the
                // step after it does.
                incumbent: None,
            },
            TraceRecord::Solve,
        ],
    );
    Some(out)
}

/// Permute the variables, rewriting every term consistently: the same model
/// under a different numbering. Only variables added back to back are
/// permuted, so that no row comes to name a variable added after it.
fn permute_variables(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let mut out = actions.to_vec();
    let mut remap = HashMap::new();
    let mut index = 0;
    while index < out.len() {
        if !matches!(out[index], TraceRecord::AddVariable { .. }) {
            index += 1;
            continue;
        }
        let start = index;
        while index < out.len() && matches!(out[index], TraceRecord::AddVariable { .. }) {
            index += 1;
        }
        let run = &mut out[start..index];
        if run.len() < 2 {
            continue;
        }
        // The result IDs stay in ascending order; the variables carrying them
        // reverse, so each one is declared under a different ID.
        let ids: Vec<u32> = run
            .iter()
            .map(|action| match action {
                TraceRecord::AddVariable { result, .. } => *result,
                _ => unreachable!("the run holds variable additions only"),
            })
            .collect();
        run.reverse();
        for (position, action) in run.iter_mut().enumerate() {
            let TraceRecord::AddVariable { result, .. } = action else {
                unreachable!("the run holds variable additions only")
            };
            remap.insert(*result, ids[position]);
            *result = ids[position];
        }
    }
    if remap.is_empty() {
        return None;
    }
    for action in &mut out {
        match action {
            TraceRecord::AddConstraint { terms, .. }
            | TraceRecord::ModifyConstraint { terms, .. } => {
                for term in terms.iter_mut() {
                    if let IdRef::Id(id) = &mut term.var
                        && let Some(&renamed) = remap.get(id)
                    {
                        *id = renamed;
                    }
                }
            }
            // The incumbent names variables too: an assignment left under the
            // old numbering would be a different assignment, and the proof
            // would log a solution the model does not have.
            TraceRecord::SetUpperBound {
                incumbent: Some(incumbent),
                ..
            } => {
                for var in incumbent.iter_mut() {
                    if let Some(&renamed) = remap.get(var) {
                        *var = renamed;
                    }
                }
                incumbent.sort_unstable();
            }
            _ => {}
        }
    }
    Some(out)
}

/// State the terms of every row in the opposite order.
fn reverse_terms(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let mut out = actions.to_vec();
    let mut reversed = false;
    for action in &mut out {
        if let TraceRecord::AddConstraint { terms, .. }
        | TraceRecord::ModifyConstraint { terms, .. } = action
            && terms.len() > 1
        {
            terms.reverse();
            reversed = true;
        }
    }
    reversed.then_some(out)
}

/// Multiply every row and its right-hand side by a positive constant, which
/// leaves the feasible set and the integer optimum unchanged. A row some
/// `decompose_slack` targets keeps its scale: scaling it would widen the slack
/// the decomposition is sized for.
fn scale_rows(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    const FACTOR: i64 = 2;
    let layout = Layout::of(actions);
    let mut out = actions.to_vec();
    let mut scaled = false;
    for (index, action) in out.iter_mut().enumerate() {
        let Some(row) = layout.writes_row[index] else {
            continue;
        };
        if layout.decomposed.contains(&row) || layout.table_rows.contains(&row) {
            continue;
        }
        let (TraceRecord::AddConstraint { terms, rhs, .. }
        | TraceRecord::ModifyConstraint { terms, rhs, .. }) = action
        else {
            continue;
        };
        let scaled_terms: Option<Vec<_>> = terms
            .iter()
            .map(|term| {
                Some(TraceTerm {
                    var: term.var.clone(),
                    coefficient: term.coefficient.checked_mul(FACTOR)?,
                })
            })
            .collect();
        let (Some(scaled_terms), Some(scaled_rhs)) = (scaled_terms, rhs.checked_mul(FACTOR)) else {
            continue;
        };
        *terms = scaled_terms;
        *rhs = scaled_rhs;
        scaled = true;
    }
    scaled.then_some(out)
}

/// Carry an explicit zero coefficient on every row: an algebraically identical
/// row over a wider support.
fn pad_zero_terms(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let layout = Layout::of(actions);
    let mut out = actions.to_vec();
    let mut padded = false;
    for (index, action) in out.iter_mut().enumerate() {
        let available = layout.vars_before[index] as u32;
        let (TraceRecord::AddConstraint { terms, .. }
        | TraceRecord::ModifyConstraint { terms, .. }) = action
        else {
            continue;
        };
        let named: HashSet<u32> = terms
            .iter()
            .filter_map(|term| match &term.var {
                IdRef::Id(id) => Some(*id),
                IdRef::Alias(_) => None,
            })
            .collect();
        // A decomposition excess variable must name no other row: the exact
        // dual validator recovers that chain's multiplier from its price.
        let Some(var) =
            (0..available).find(|var| !named.contains(var) && !layout.excess.contains(var))
        else {
            continue;
        };
        terms.push(TraceTerm {
            var: IdRef::Id(var),
            coefficient: 0,
        });
        padded = true;
    }
    padded.then_some(out)
}

/// State the model's last row a second time. A duplicate row adds nothing to
/// the feasible set.
fn duplicate_row(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let model = replay(actions)?;
    let excess = model.excess_variables();
    let row = model.rows.iter().rev().find(|row| {
        row.decomposition.is_none()
            && !row.terms.is_empty()
            && !row.terms.iter().any(|(var, _)| excess.contains(var))
    })?;
    let mut out = actions.to_vec();
    out.push(TraceRecord::AddConstraint {
        terms: row
            .terms
            .iter()
            .map(|&(var, coefficient)| TraceTerm {
                var: IdRef::Id(var),
                coefficient,
            })
            .collect(),
        rhs: row.rhs,
        equality: row.equality,
        result: None,
        alias: Some("duplicate".to_owned()),
    });
    out.push(TraceRecord::Solve);
    Some(out)
}

/// State a bound the Boolean domain already implies.
fn implied_box_row(actions: &[TraceRecord]) -> Option<Vec<TraceRecord>> {
    let model = replay(actions)?;
    let var = u32::try_from(model.variables.len().checked_sub(1)?).ok()?;
    let mut out = actions.to_vec();
    out.push(TraceRecord::AddConstraint {
        terms: vec![TraceTerm {
            var: IdRef::Id(var),
            coefficient: 1,
        }],
        rhs: 0,
        equality: false,
        result: None,
        alias: Some("implied".to_owned()),
    });
    out.push(TraceRecord::Solve);
    Some(out)
}

fn replay(actions: &[TraceRecord]) -> Option<ModelState> {
    let mut model = ModelState::default();
    for action in actions {
        model.apply(action).ok()?;
    }
    Some(model)
}

/// Comparable form of a program, for recognizing a transformation that left it
/// unchanged.
fn shape(actions: &[TraceRecord]) -> String {
    format!("{actions:?}")
}

/// Per-action facts about the model the program is building.
struct Layout {
    /// Variables in existence before each action.
    vars_before: Vec<usize>,
    /// The row each `add_constraint` or `modify_constraint` writes.
    writes_row: Vec<Option<usize>>,
    /// Rows some `decompose_slack` targets.
    decomposed: HashSet<usize>,
    /// Variables introduced as decomposition excess.
    excess: HashSet<u32>,
    /// Marginalization rows some `declare_table_group` names: their
    /// coefficients are fixed by the table encoding.
    table_rows: HashSet<usize>,
}

impl Layout {
    fn of(actions: &[TraceRecord]) -> Self {
        let mut layout = Self {
            vars_before: Vec::with_capacity(actions.len()),
            writes_row: vec![None; actions.len()],
            decomposed: HashSet::new(),
            excess: HashSet::new(),
            table_rows: HashSet::new(),
        };
        let mut aliases = HashMap::new();
        let mut variables = 0usize;
        let mut rows = 0usize;
        for (index, action) in actions.iter().enumerate() {
            layout.vars_before.push(variables);
            match action {
                TraceRecord::AddVariable { .. } => variables += 1,
                TraceRecord::AddConstraint { alias, .. } => {
                    if let Some(alias) = alias {
                        aliases.insert(alias.clone(), rows);
                    }
                    layout.writes_row[index] = Some(rows);
                    rows += 1;
                }
                TraceRecord::ModifyConstraint { constraint, .. } => {
                    layout.writes_row[index] = resolve(constraint, &aliases);
                }
                TraceRecord::DecomposeSlack {
                    constraint,
                    n,
                    excess_vars,
                    ..
                } => {
                    if let Some(row) = resolve(constraint, &aliases) {
                        layout.decomposed.insert(row);
                    }
                    layout.excess.extend(excess_vars.iter().copied());
                    variables += (2 * *n as usize).saturating_sub(1);
                }
                TraceRecord::DeclareTableGroup { positions } => {
                    layout.table_rows.extend(
                        positions
                            .iter()
                            .flatten()
                            .filter_map(|row| resolve(row, &aliases)),
                    );
                }
                _ => {}
            }
        }
        layout
    }
}

fn resolve(reference: &IdRef, aliases: &HashMap<String, usize>) -> Option<usize> {
    match reference {
        IdRef::Id(id) => Some(*id as usize),
        IdRef::Alias(alias) => aliases.get(alias).copied(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GenerateConfig, generate};

    /// The property every derivation owes the campaign: it is a program the
    /// harness can execute, not one the mirror will reject as off-contract.
    #[test]
    fn derivations_are_valid_programs() {
        for seed in 0..64 {
            let program = generate(seed, GenerateConfig::default());
            for derived in derive(&program) {
                assert!(
                    program_is_valid(derived.program.actions()),
                    "seed {seed} derivation {} is not a valid program",
                    derived.name
                );
            }
        }
    }

    /// A derivation that reproduced its input would spend a solve and a proof
    /// check on a program the campaign has already run.
    #[test]
    fn derivations_differ_from_their_input() {
        for seed in 0..64 {
            let program = generate(seed, GenerateConfig::default());
            let base = shape(&repair_actions(program.actions()));
            for derived in derive(&program) {
                assert_ne!(
                    shape(derived.program.actions()),
                    base,
                    "seed {seed} derivation {} left the program unchanged",
                    derived.name
                );
            }
        }
    }

    #[test]
    fn derivation_is_deterministic() {
        let program = generate(11, GenerateConfig::default());
        let first = derive(&program);
        let second = derive(&program);
        let names: Vec<_> = first.iter().map(|derived| derived.name).collect();
        assert_eq!(
            names,
            second
                .iter()
                .map(|derived| derived.name)
                .collect::<Vec<_>>()
        );
        for (first, second) in first.iter().zip(&second) {
            assert_eq!(
                shape(first.program.actions()),
                shape(second.program.actions())
            );
        }
    }

    /// Across a campaign's worth of seeds every transformation should fire,
    /// otherwise one of them is dead weight that no run ever exercises.
    #[test]
    fn every_transformation_applies_to_some_program() {
        let mut seen = HashSet::new();
        for seed in 0..256 {
            let program = generate(seed, GenerateConfig::default());
            seen.extend(derive(&program).iter().map(|derived| derived.name));
        }
        for (name, _) in TRANSFORMS {
            assert!(seen.contains(name), "no generated program derives {name}");
        }
    }

    /// Renumbering the variables must renumber the assignment that justifies a
    /// cutoff. Left alone it names a different point, and the proof logs a
    /// solution the model does not have — which is what a campaign hit, as 52
    /// `soli` rejections reading "the given solution is conflicting with a
    /// constraint on the saved trail".
    #[test]
    fn permuting_renames_the_incumbent_too() {
        let actions = vec![
            TraceRecord::AddVariable {
                objective: 5,
                result: 0,
                alias: None,
                witness: Some(false),
            },
            TraceRecord::AddVariable {
                objective: 1,
                result: 1,
                alias: None,
                witness: Some(true),
            },
            TraceRecord::SetUpperBound {
                value: "1".to_owned(),
                incumbent: Some(vec![1]),
            },
            TraceRecord::Solve,
        ];
        let permuted = permute_variables(&actions).expect("two variables permute");
        // The cheap column is declared second now, so the solution worth 1
        // names id 1 before and id 0 after.
        let TraceRecord::SetUpperBound {
            incumbent: Some(incumbent),
            ..
        } = &permuted[2]
        else {
            panic!("the cutoff survives the permutation");
        };
        assert_eq!(incumbent, &vec![0]);
        assert!(
            program_is_valid(&permuted),
            "the permuted program still satisfies the mirror"
        );
    }

    /// Scaling a row must not change which rows the solver recognizes as box
    /// bounds, or the two histories would not describe the same model.
    #[test]
    fn scaling_preserves_the_model() {
        let program = generate(10, GenerateConfig::default());
        let Some(scaled) = scale_rows(program.actions()) else {
            panic!("seed 10 has a scalable row");
        };
        let before = replay(program.actions()).expect("the generated program is valid");
        let after = replay(&scaled).expect("scaling preserves validity");
        assert_eq!(before.rows.len(), after.rows.len());
        for (before, after) in before.rows.iter().zip(&after.rows) {
            assert_eq!(before.is_ignored_box(), after.is_ignored_box());
            assert_eq!(before.equality, after.equality);
        }
        assert!(after.witness_is_feasible());
    }
}
