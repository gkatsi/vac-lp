use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

use crate::isolate::{replay_command, run_isolated};
use crate::{ApiProgram, ExecuteConfig, execute};

/// How the minimizer asks whether a shrunk candidate still fails.
pub enum Reproducer {
    /// In the minimizer's own process. Fastest by an order of magnitude, and
    /// enough for any failure `catch_unwind` can see.
    InProcess,
    /// In a child process under a wall clock. Required to shrink a failure that
    /// kills or hangs the process running it: in-process, the first trial that
    /// still reproduces would take the minimizer down with it.
    Isolated { binary: PathBuf, timeout: Duration },
    /// By re-running the C++/FFI cross-check. Required to shrink an
    /// `FfiContractMismatch` or driver failure, which surfaces only from
    /// comparing the two interfaces and not from any single in-process run.
    Ffi { driver: PathBuf, timeout: Duration },
}

/// Everything a trial needs, kept together so the shrinking passes take one
/// argument rather than five.
struct Trials<'a> {
    expected: &'a str,
    config: ExecuteConfig,
    /// Where a candidate is written for the child to read, and where the
    /// in-process executor writes its trace.
    candidate: PathBuf,
    reproducer: &'a Reproducer,
}

impl Trials<'_> {
    /// Whether `program` still fails the way the input did.
    fn reproduces(&self, program: &ApiProgram) -> bool {
        match self.reproducer {
            Reproducer::InProcess => execute(program, &self.candidate, &self.config)
                .is_err_and(|failure| failure.kind == self.expected),
            Reproducer::Isolated { binary, timeout } => {
                if program.write_ndjson(&self.candidate).is_err() {
                    return false;
                }
                let artifacts = self.candidate.parent().unwrap_or(Path::new("."));
                let command =
                    replay_command(binary, &self.candidate, artifacts, &self.config.tolerate);
                // A child that cannot be spawned at all says nothing about the
                // candidate, so the trial is not taken as a reproduction.
                run_isolated(command, *timeout).is_ok_and(|outcome| outcome.kind() == self.expected)
            }
            Reproducer::Ffi { driver, timeout } => {
                // A trial reproduces only if the FFI cross-check still reports a
                // finding of the same kind. A shrink that renders the program
                // not FFI-comparable produces no finding and is not a
                // reproduction, so ddmin will not accept it.
                crate::ffi_check::check_ffi_contract(program, driver, *timeout).is_ok_and(
                    |outcome| {
                        outcome
                            .finding()
                            .is_some_and(|(kind, _)| kind == self.expected)
                    },
                )
            }
        }
    }
}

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
) -> Result<ApiProgram, MinimizeError> {
    minimize_failure_with(program, expected_kind, &Reproducer::InProcess)
}

pub fn minimize_failure_with(
    program: &ApiProgram,
    expected_kind: &str,
    reproducer: &Reproducer,
) -> Result<ApiProgram, MinimizeError> {
    let temporary = tempfile::tempdir().map_err(|error| MinimizeError(error.to_string()))?;
    let trials = Trials {
        expected: expected_kind,
        config: ExecuteConfig::new(),
        candidate: temporary.path().join("candidate.ndjson"),
        reproducer,
    };
    if !trials.reproduces(program) {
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
            if trials.reproduces(&candidate) {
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

    simplify_numbers(&header, &mut actions, &trials);
    Ok(with_header(&header, actions))
}

fn simplify_numbers(header: &TraceRecord, actions: &mut Vec<TraceRecord>, trials: &Trials) {
    let mut index = 0;
    while index < actions.len() {
        let candidates = simplified_records(&actions[index]);
        for replacement in candidates {
            let mut trial = actions.clone();
            trial[index] = replacement;
            let trial = repair_actions(&trial);
            let candidate = with_header(header, trial.clone());
            if trials.reproduces(&candidate) {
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

fn with_header(header: &TraceRecord, actions: Vec<TraceRecord>) -> ApiProgram {
    let mut records = Vec::with_capacity(actions.len() + 1);
    records.push(header.clone());
    records.extend(actions);
    ApiProgram::from_records(records).expect("the original header remains valid")
}

/// Cascade missing dependencies and renumber variable results after deletions.
///
/// Rows are addressed by alias afterwards, never by id. Deleting an action
/// shifts every later constraint id, and a solve allocates ids of its own for
/// the unit rows its fixings derive, so an id a trace recorded is not an id the
/// repaired program can predict. A row that arrives without an alias — which is
/// how a client records one — is given one, and the references to it are
/// rewritten to use it.
pub(crate) fn repair_actions(actions: &[TraceRecord]) -> Vec<TraceRecord> {
    let mut repaired = Vec::new();
    let mut variables = HashMap::new();
    let mut constraints = HashSet::new();
    let mut row_aliases: HashMap<u32, String> = HashMap::new();
    let mut next_var = 0u32;

    for action in actions {
        let repaired_action = match action {
            TraceRecord::AddVariable {
                objective,
                result,
                alias,
                witness,
            } => {
                variables.insert(*result, next_var);
                let action = TraceRecord::AddVariable {
                    objective: *objective,
                    result: next_var,
                    alias: alias.clone(),
                    witness: *witness,
                };
                next_var += 1;
                Some(action)
            }
            TraceRecord::AddConstraint {
                terms,
                rhs,
                equality,
                alias,
                result,
            } => remap_terms(terms, &variables).map(|terms| {
                let alias = alias
                    .clone()
                    .unwrap_or_else(|| mint_alias(&constraints, repaired.len()));
                constraints.insert(alias.clone());
                if let Some(result) = result {
                    row_aliases.insert(*result, alias.clone());
                }
                TraceRecord::AddConstraint {
                    terms,
                    rhs: *rhs,
                    equality: *equality,
                    result: None,
                    alias: Some(alias),
                }
            }),
            TraceRecord::ModifyConstraint {
                constraint,
                terms,
                rhs,
                equality,
            } => repaired_row(constraint, &constraints, &row_aliases).and_then(|constraint| {
                remap_terms(terms, &variables).map(|terms| TraceRecord::ModifyConstraint {
                    constraint,
                    terms,
                    rhs: *rhs,
                    equality: *equality,
                })
            }),
            TraceRecord::DecomposeSlack {
                constraint,
                n,
                order_vars,
                excess_vars,
                order_aliases,
                excess_aliases,
            } => repaired_row(constraint, &constraints, &row_aliases).and_then(|constraint| {
                let old_outputs: Vec<_> = order_vars.iter().chain(excess_vars).copied().collect();
                let order: Vec<_> = (next_var..next_var + *n).collect();
                let excess: Vec<_> = (next_var + *n..next_var + *n + n.saturating_sub(1)).collect();
                let new_outputs: Vec<_> = order.iter().chain(&excess).copied().collect();
                if old_outputs.len() != new_outputs.len() {
                    return None;
                }
                variables.extend(old_outputs.into_iter().zip(new_outputs));
                next_var += 2 * *n - 1;
                Some(TraceRecord::DecomposeSlack {
                    constraint,
                    n: *n,
                    order_vars: order,
                    excess_vars: excess,
                    order_aliases: order_aliases.clone(),
                    excess_aliases: excess_aliases.clone(),
                })
            }),
            TraceRecord::SetUpperBound {
                value,
                incumbent: Some(incumbent),
            } => {
                // The incumbent names variables by ID, so it is renumbered with
                // them. A shrink that dropped one of them leaves a solution the
                // program no longer has: the cutoff keeps its value and reverts
                // to an assumption. The witness, cheaper by the dropped
                // variable's objective, beats that cutoff only when the
                // objective was positive. When it was zero the witness sits at
                // the cutoff, the mirror refuses the bare cutoff as harness-only,
                // and the candidate is discarded. That costs a shrink, not a
                // false finding. The dropped record is gone by now, so its
                // objective cannot be read here to keep the cutoff justified.
                let remapped: Option<Vec<u32>> = incumbent
                    .iter()
                    .map(|var| variables.get(var).copied())
                    .collect();
                Some(TraceRecord::SetUpperBound {
                    value: value.clone(),
                    incumbent: remapped,
                })
            }
            // A declaration that lost one of its rows no longer names a table.
            TraceRecord::DeclareTableGroup { positions } => positions
                .iter()
                .map(|rows| {
                    rows.iter()
                        .map(|row| repaired_row(row, &constraints, &row_aliases))
                        .collect::<Option<Vec<_>>>()
                })
                .collect::<Option<Vec<_>>>()
                .map(|positions| TraceRecord::DeclareTableGroup { positions }),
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

/// The alias the repaired program addresses a referenced row by, or `None` when
/// the row it names is not in the program any more — which is how a deletion
/// cascades to the actions that depended on it.
fn repaired_row(
    reference: &IdRef,
    aliases: &HashSet<String>,
    rows: &HashMap<u32, String>,
) -> Option<IdRef> {
    let alias = match reference {
        IdRef::Alias(alias) => aliases.contains(alias).then(|| alias.clone())?,
        IdRef::Id(id) => rows.get(id).cloned()?,
    };
    Some(IdRef::Alias(alias))
}

/// A name for a row the trace left unnamed, distinct from every name the
/// program already uses.
fn mint_alias(taken: &HashSet<String>, position: usize) -> String {
    let mut candidate = format!("r{position}");
    while taken.contains(&candidate) {
        candidate.push('_');
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end shrink of a padded failing trace. A solve without certificate
    /// collection cannot be certified by construction, so it anchors the shrink
    /// without depending on a solver defect: the emitter rejects it before the
    /// checker sees a byte. The anchor is still the proof path, which only the
    /// `checker` feature turns on.
    #[cfg(feature = "checker")]
    #[test]
    fn minimizes_a_padded_failure_to_the_fixture() {
        // Toggles that leave collection off, so the failure persists while ddmin
        // strips them. Enabling dual verification would *turn collection on*, so
        // that toggle is only useful here in its disabled form.
        let mut padded = ApiProgram::empty(500);
        padded.push(TraceRecord::SetVerifyDualEachIteration { enabled: false });
        padded.push(TraceRecord::SetFoldMin { value: 5 });
        padded.push(TraceRecord::Solve);

        let minimized = minimize_failure(&padded, "CertificateNotCollected").unwrap();
        assert!(
            !minimized.actions().iter().any(|record| matches!(
                record,
                TraceRecord::SetFoldMin { .. } | TraceRecord::SetVerifyDualEachIteration { .. }
            )),
            "the toggles that have nothing to do with the rejection are removed"
        );
    }

    #[test]
    fn repair_cascades_removed_definitions_and_renumbers_variables() {
        let actions = [
            TraceRecord::AddVariable {
                objective: 1,
                result: 0,
                alias: None,
                witness: Some(false),
            },
            TraceRecord::AddVariable {
                objective: 2,
                result: 1,
                alias: None,
                witness: Some(false),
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
                witness: Some(false),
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
