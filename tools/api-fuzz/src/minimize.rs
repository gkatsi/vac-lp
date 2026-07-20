use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;

use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

use crate::{ApiProgram, ExecuteConfig, execute};

#[derive(Debug)]
pub struct MinimizeError(String);

impl fmt::Display for MinimizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MinimizeError {}

pub fn minimize_failure(
    program: &ApiProgram,
    expected_kind: &str,
    veripb: &Path,
) -> Result<ApiProgram, MinimizeError> {
    let config = ExecuteConfig::new(veripb);
    let temporary = tempfile::tempdir().map_err(|error| MinimizeError(error.to_string()))?;
    let candidate_path = temporary.path().join("candidate.ndjson");
    if !reproduces(program, expected_kind, &config, &candidate_path) {
        return Err(MinimizeError(format!(
            "input does not reproduce failure kind {expected_kind:?}"
        )));
    }

    let mut actions: Vec<_> = program
        .actions()
        .iter()
        .filter(|record| !matches!(record, TraceRecord::ObserveSolve { .. }))
        .cloned()
        .collect();
    let header = program.records()[0].clone();
    let mut granularity = 2usize;
    while actions.len() >= 2 {
        let chunk_size = actions.len().div_ceil(granularity);
        let mut reduced = false;
        for start in (0..actions.len()).step_by(chunk_size) {
            let end = (start + chunk_size).min(actions.len());
            let mut trial = actions.clone();
            trial.drain(start..end);
            let trial = repair_actions(&trial);
            // `repair_actions` can hand back an action the drain removed (the
            // trailing solve), so a trial is only progress if it is strictly
            // shorter -- otherwise ddmin would accept a same-length trial,
            // reset the granularity, and loop forever.
            if trial.len() >= actions.len() {
                continue;
            }
            let candidate = with_header(&header, trial.clone());
            if reproduces(&candidate, expected_kind, &config, &candidate_path) {
                actions = trial;
                granularity = granularity.saturating_sub(1).max(2);
                reduced = true;
                break;
            }
        }
        if !reduced {
            if granularity >= actions.len() {
                break;
            }
            granularity = (granularity * 2).min(actions.len());
        }
    }

    simplify_numbers(
        &header,
        &mut actions,
        expected_kind,
        &config,
        &candidate_path,
    );
    Ok(with_header(&header, actions))
}

fn simplify_numbers(
    header: &TraceRecord,
    actions: &mut Vec<TraceRecord>,
    expected_kind: &str,
    config: &ExecuteConfig,
    candidate_path: &Path,
) {
    let mut index = 0;
    while index < actions.len() {
        let candidates = simplified_records(&actions[index]);
        for replacement in candidates {
            let mut trial = actions.clone();
            trial[index] = replacement;
            let trial = repair_actions(&trial);
            let candidate = with_header(header, trial.clone());
            if reproduces(&candidate, expected_kind, config, candidate_path) {
                *actions = trial;
                break;
            }
        }
        index += 1;
    }
}

fn simplified_records(record: &TraceRecord) -> Vec<TraceRecord> {
    let mut candidates = Vec::new();
    match record {
        TraceRecord::AddVariable { objective, .. } => {
            for value in numeric_candidates(*objective) {
                let mut candidate = record.clone();
                if let TraceRecord::AddVariable { objective, .. } = &mut candidate {
                    *objective = value;
                }
                candidates.push(candidate);
            }
        }
        TraceRecord::AddConstraint { terms, rhs, .. }
        | TraceRecord::ModifyConstraint { terms, rhs, .. } => {
            if terms.len() > 1 {
                for remove in 0..terms.len() {
                    let mut candidate = record.clone();
                    match &mut candidate {
                        TraceRecord::AddConstraint { terms, .. }
                        | TraceRecord::ModifyConstraint { terms, .. } => {
                            terms.remove(remove);
                        }
                        _ => unreachable!(),
                    }
                    candidates.push(candidate);
                }
            }
            for term_index in 0..terms.len() {
                for value in numeric_candidates(terms[term_index].coefficient) {
                    let mut candidate = record.clone();
                    match &mut candidate {
                        TraceRecord::AddConstraint { terms, .. }
                        | TraceRecord::ModifyConstraint { terms, .. } => {
                            terms[term_index].coefficient = value;
                        }
                        _ => unreachable!(),
                    }
                    candidates.push(candidate);
                }
            }
            for value in numeric_candidates(*rhs) {
                let mut candidate = record.clone();
                match &mut candidate {
                    TraceRecord::AddConstraint { rhs, .. }
                    | TraceRecord::ModifyConstraint { rhs, .. } => *rhs = value,
                    _ => unreachable!(),
                }
                candidates.push(candidate);
            }
        }
        TraceRecord::DecomposeSlack { n, .. } if *n > 1 => {
            let mut candidate = record.clone();
            if let TraceRecord::DecomposeSlack { n, .. } = &mut candidate {
                *n = 1;
            }
            candidates.push(candidate);
        }
        _ => {}
    }
    candidates
}

fn numeric_candidates(value: i64) -> Vec<i64> {
    let sign = value.signum();
    [0, sign, value / 2]
        .into_iter()
        .filter(|candidate| *candidate != value)
        .collect()
}

fn reproduces(program: &ApiProgram, kind: &str, config: &ExecuteConfig, path: &Path) -> bool {
    execute(program, path, config).is_err_and(|failure| failure.kind == kind)
}

fn with_header(header: &TraceRecord, actions: Vec<TraceRecord>) -> ApiProgram {
    let mut records = Vec::with_capacity(actions.len() + 1);
    records.push(header.clone());
    records.extend(actions);
    ApiProgram::from_records(records).expect("the original header remains valid")
}

/// Cascade missing dependencies and renumber variable results after deletions.
pub(crate) fn repair_actions(actions: &[TraceRecord]) -> Vec<TraceRecord> {
    let mut repaired = Vec::new();
    let mut variables = HashMap::new();
    let mut constraints = HashSet::new();
    let mut next_var = 0u32;

    for action in actions {
        let repaired_action = match action {
            TraceRecord::AddVariable {
                objective,
                result,
                alias,
                incumbent,
            } => {
                variables.insert(*result, next_var);
                let action = TraceRecord::AddVariable {
                    objective: *objective,
                    result: next_var,
                    alias: alias.clone(),
                    incumbent: *incumbent,
                };
                next_var += 1;
                Some(action)
            }
            TraceRecord::AddConstraint {
                terms,
                rhs,
                equality,
                alias,
                ..
            } => remap_terms(terms, &variables).map(|terms| {
                if let Some(alias) = alias {
                    constraints.insert(alias.clone());
                }
                TraceRecord::AddConstraint {
                    terms,
                    rhs: *rhs,
                    equality: *equality,
                    result: None,
                    alias: alias.clone(),
                }
            }),
            TraceRecord::ModifyConstraint {
                constraint,
                terms,
                rhs,
                equality,
            } if constraint_exists(constraint, &constraints) => {
                remap_terms(terms, &variables).map(|terms| TraceRecord::ModifyConstraint {
                    constraint: constraint.clone(),
                    terms,
                    rhs: *rhs,
                    equality: *equality,
                })
            }
            TraceRecord::DecomposeSlack {
                constraint,
                n,
                order_vars,
                excess_vars,
                order_aliases,
                excess_aliases,
            } if constraint_exists(constraint, &constraints) => {
                let old_outputs: Vec<_> = order_vars.iter().chain(excess_vars).copied().collect();
                let order: Vec<_> = (next_var..next_var + *n).collect();
                let excess: Vec<_> = (next_var + *n..next_var + *n + n.saturating_sub(1)).collect();
                let new_outputs: Vec<_> = order.iter().chain(&excess).copied().collect();
                if old_outputs.len() != new_outputs.len() {
                    None
                } else {
                    variables.extend(old_outputs.into_iter().zip(new_outputs));
                    next_var += 2 * *n - 1;
                    Some(TraceRecord::DecomposeSlack {
                        constraint: constraint.clone(),
                        n: *n,
                        order_vars: order,
                        excess_vars: excess,
                        order_aliases: order_aliases.clone(),
                        excess_aliases: excess_aliases.clone(),
                    })
                }
            }
            TraceRecord::ModifyConstraint { .. } | TraceRecord::DecomposeSlack { .. } => None,
            TraceRecord::ObserveSolve { .. } | TraceRecord::Header { .. } => None,
            other => Some(other.clone()),
        };
        if let Some(action) = repaired_action {
            repaired.push(action);
        }
    }
    // A program must end on a solve, matching how `generate` emits one: the
    // proof describes the bound the program ends on, so a trailing model edit
    // would have us certify a bound reached on a different model. Both ddmin
    // and mutation can strip or displace the trailing solve, so restore it
    // here rather than in each caller.
    if !matches!(repaired.last(), Some(TraceRecord::Solve)) {
        repaired.push(TraceRecord::Solve);
    }
    repaired
}

fn remap_terms(terms: &[TraceTerm], variables: &HashMap<u32, u32>) -> Option<Vec<TraceTerm>> {
    terms
        .iter()
        .map(|term| match &term.var {
            IdRef::Id(id) => Some(TraceTerm {
                var: IdRef::Id(*variables.get(id)?),
                coefficient: term.coefficient,
            }),
            IdRef::Alias(_) => None,
        })
        .collect()
}

fn constraint_exists(reference: &IdRef, aliases: &HashSet<String>) -> bool {
    match reference {
        IdRef::Alias(alias) => aliases.contains(alias),
        IdRef::Id(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end shrink of a padded copy of the committed repeated-solve
    /// proof-emission fixture. Skipped when the proof checker is absent.
    #[test]
    fn minimizes_a_padded_failure_to_the_fixture() {
        let veripb = Path::new("veripb");
        if !crate::proof_checker_available(veripb) {
            eprintln!("skipping: veripb is not available");
            return;
        }
        let fixture = Path::new("../../instances/incremental-fixtures")
            .join("dual-residual-mismatch-equality-pair.ndjson");
        let program = ApiProgram::read(&fixture).unwrap();
        let mut actions = vec![
            TraceRecord::AddVariable {
                objective: 0,
                result: 0,
                alias: None,
                incumbent: false,
            },
            TraceRecord::AddConstraint {
                terms: vec![TraceTerm {
                    var: IdRef::Id(0),
                    coefficient: 3,
                }],
                rhs: 0,
                equality: false,
                result: None,
                alias: Some("pad".to_owned()),
            },
        ];
        actions.extend(program.actions().iter().cloned());
        let padded = with_header(&program.records()[0], repair_actions(&actions));

        let minimized = minimize_failure(&padded, "InvalidLpDual", veripb).unwrap();
        assert!(
            minimized.actions().len() <= program.actions().len(),
            "the padding is shrunk back out"
        );
        assert!(
            !minimized.actions().iter().any(|record| matches!(
                record,
                TraceRecord::AddConstraint { alias: Some(name), .. } if name == "pad"
            )),
            "the row that has nothing to do with the failure is removed"
        );
    }

    #[test]
    fn repair_cascades_removed_definitions_and_renumbers_variables() {
        let actions = [
            TraceRecord::AddVariable {
                objective: 1,
                result: 0,
                alias: None,
                incumbent: false,
            },
            TraceRecord::AddVariable {
                objective: 2,
                result: 1,
                alias: None,
                incumbent: false,
            },
            TraceRecord::AddConstraint {
                terms: vec![TraceTerm {
                    var: IdRef::Id(1),
                    coefficient: 1,
                }],
                rhs: 0,
                equality: false,
                result: None,
                alias: Some("c0".to_owned()),
            },
            TraceRecord::ModifyConstraint {
                constraint: IdRef::Alias("missing".to_owned()),
                terms: Vec::new(),
                rhs: 0,
                equality: false,
            },
        ];
        let repaired = repair_actions(&actions[1..]);
        assert!(matches!(
            repaired[0],
            TraceRecord::AddVariable { result: 0, .. }
        ));
        assert!(matches!(repaired[1], TraceRecord::AddConstraint { .. }));
        // The dangling modify is dropped and repair restores the trailing solve.
        assert!(matches!(repaired[2], TraceRecord::Solve));
        assert_eq!(repaired.len(), 3);
    }

    #[test]
    fn repair_ends_every_program_on_a_solve() {
        // The proof describes the bound the program ends on, so a program that
        // ends on a model edit would ask the emitter to certify a bound reached
        // on a different model. ddmin and mutation both drop actions freely, so
        // this is repair's job.
        let trailing_edit = vec![
            TraceRecord::AddVariable {
                objective: 1,
                result: 0,
                alias: None,
                incumbent: false,
            },
            TraceRecord::Solve,
            TraceRecord::AddConstraint {
                terms: vec![TraceTerm {
                    var: IdRef::Id(0),
                    coefficient: 1,
                }],
                rhs: 1,
                equality: false,
                result: None,
                alias: None,
            },
        ];
        let repaired = repair_actions(&trailing_edit);
        assert!(matches!(repaired.last(), Some(TraceRecord::Solve)));

        // Already ending on a solve, repair must not append a second one.
        let already_solved = repair_actions(&repaired);
        assert_eq!(already_solved.len(), repaired.len());
    }
}
