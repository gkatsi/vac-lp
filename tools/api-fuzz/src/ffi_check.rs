//! Cross-checking the C++/FFI interface against the native Rust API (§3.2, §10.3).
//!
//! Stage 4's remaining oracle drives the same incremental history two ways — the
//! native `Solver` and the cxx bridge exposed to C++ — and requires the
//! caller-visible results to agree. Because the bridge calls the very same
//! solver underneath, an agreeing run says the *boundary* (the `ffi` wrapper,
//! the cxx marshalling, and the C++ driver's use of them) preserves the
//! contract; a disagreement is a boundary defect.
//!
//! The comparison is limited to "operations whose contract requires equivalent
//! caller-visible behavior under the same history": the bridge exposes the
//! model-building and solve calls but not the semantics-changing modes
//! (`set_pure_lp`, `set_fold_min`, `set_tolerance`, `set_restart`, per-iteration dual
//! verification), so a program that uses any of those is not FFI-comparable and
//! is skipped rather than compared under a different reasoning mode.
//!
//! The C++ driver is a separate process (§10.3 requires isolation for FFI), so
//! it reports a canonical per-solve signature on stdout and the comparison
//! happens here. To keep the C++ side free of a JSON parser, the program crosses
//! as a compact whitespace-tokenized command stream that mirrors the executor's
//! own action handling; see `cxx/src/api_driver.cc` for the grammar.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use vac_lp::api_trace::{IdRef, TraceRecord, TraceSetup, TraceTerm};
use vac_lp::model::{ConstraintId, VarId};
use vac_lp::rational::Rational;
use vac_lp::solver::{FixingKind, SolveResult, Solver};

use crate::ApiProgram;
use crate::isolate::capture;

/// What driving a program through the C++/FFI interface established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfiOutcome {
    /// The program uses an action the bridge does not expose with equivalent
    /// semantics, so there is nothing the two interfaces are required to agree
    /// on. Not a finding.
    NotApplicable,
    /// The FFI run reproduced the native run's caller-visible observations for
    /// every solve, and agreed on where (if anywhere) an action was rejected.
    Matched { solves: usize },
    /// The two interfaces disagreed on a caller-visible result — a boundary
    /// defect. `detail` names the solve or action and shows both sides.
    Mismatch { detail: String },
    /// The driver process itself failed: a signal, a timeout, or output that is
    /// not a verdict. Distinct from a mismatch because the process that would
    /// have reported a result is the one that failed.
    DriverFailure { kind: &'static str, detail: String },
}

impl FfiOutcome {
    /// The finding kind and message, or `None` when this outcome is not a
    /// finding a campaign preserves.
    pub fn finding(&self) -> Option<(&'static str, String)> {
        match self {
            FfiOutcome::NotApplicable | FfiOutcome::Matched { .. } => None,
            FfiOutcome::Mismatch { detail } => Some(("FfiContractMismatch", detail.clone())),
            FfiOutcome::DriverFailure { kind, detail } => Some((kind, detail.clone())),
        }
    }
}

/// Drive `program` through the C++ driver at `driver` and compare its per-solve
/// observations with a native reference run of the same history.
pub fn check_ffi_contract(
    program: &ApiProgram,
    driver: &Path,
    timeout: Duration,
) -> std::io::Result<FfiOutcome> {
    let Some(commands) = encode(program) else {
        return Ok(FfiOutcome::NotApplicable);
    };
    let reference = reference_run(program);

    let command_file = tempfile::NamedTempFile::new()?;
    std::fs::write(command_file.path(), commands.as_bytes())?;
    let mut command = Command::new(driver);
    command.arg(command_file.path());
    let captured = capture(command, timeout)?;

    if let Some(after) = captured.timed_out {
        return Ok(FfiOutcome::DriverFailure {
            kind: "FfiDriverTimeout",
            detail: format!(
                "the FFI driver ran past {:.1}s and was killed",
                after.as_secs_f64()
            ),
        });
    }
    if let Some(signal) = captured.signal {
        return Ok(FfiOutcome::DriverFailure {
            kind: "FfiDriverSignal",
            detail: format!("the FFI driver died on signal {signal}"),
        });
    }
    Ok(compare(&reference, &captured.stdout, captured.code))
}

/// The outcome of the native reference run: the per-solve signature list and,
/// if a build/solve call was rejected, the 1-based action index and message.
struct Reference {
    signatures: Vec<String>,
    rejected: Option<(usize, String)>,
}

/// Replay the FFI-comparable subset of `program` through the native `Solver`,
/// collecting the same per-solve signature the C++ driver prints. Certificate
/// collection is turned on up front to mirror `new_solver`, so both interfaces
/// start from identical state and produce the same fixing-event stream.
///
/// Only called on programs `encode` accepted, so every action here is one of the
/// bridged calls; anything else is a bug in `encode` and trips the `unreachable`.
fn reference_run(program: &ApiProgram) -> Reference {
    let budget = program_budget(program).expect("encode rejects a non-empty-model setup");
    let mut solver = Solver::with_budget(budget);
    solver.set_collect_certificate(true);
    let mut public_ids: Vec<ConstraintId> = Vec::new();
    let mut aliases: HashMap<String, usize> = HashMap::new();
    let mut signatures = Vec::new();
    // Counts only the actions that become driver commands, so a rejection here
    // reports the same 1-based index the C++ driver counts. Stripped mode
    // actions produce no command and do not advance it.
    let mut command_index = 0usize;

    for action in program.actions() {
        // Neither a mode the bridge hides nor an observation becomes a driver
        // command, so neither advances the index the two runs count in
        // lock-step. An observation is checked in-process by the executor.
        if is_stripped_mode(action) || matches!(action, TraceRecord::ObserveSolve { .. }) {
            continue;
        }
        command_index += 1;
        let rejected =
            |error: vac_lp::solver::MisuseError| Some((command_index, error.to_string()));
        match action {
            TraceRecord::AddVariable { objective, .. } => {
                if let Err(error) = solver.add_variable(*objective) {
                    return Reference {
                        signatures,
                        rejected: rejected(error),
                    };
                }
            }
            TraceRecord::AddConstraint {
                terms,
                rhs,
                equality,
                alias,
                ..
            } => {
                let terms = numeric_terms(terms).expect("encode rejects aliased terms");
                match solver.add_constraint(&terms, *rhs, *equality) {
                    Ok(id) => {
                        if let Some(alias) = alias {
                            aliases.insert(alias.clone(), public_ids.len());
                        }
                        public_ids.push(id);
                    }
                    Err(error) => {
                        return Reference {
                            signatures,
                            rejected: rejected(error),
                        };
                    }
                }
            }
            TraceRecord::ModifyConstraint {
                constraint,
                terms,
                rhs,
                equality,
            } => {
                let id = public_ids[resolve(constraint, &aliases).expect("encode resolved it")];
                let terms = numeric_terms(terms).expect("encode rejects aliased terms");
                if let Err(error) = solver.modify_constraint(id, &terms, *rhs, *equality) {
                    return Reference {
                        signatures,
                        rejected: rejected(error),
                    };
                }
            }
            TraceRecord::DeclareTableGroup { positions } => {
                let positions: Vec<Vec<ConstraintId>> = positions
                    .iter()
                    .map(|position| {
                        position
                            .iter()
                            .map(|row| {
                                public_ids[resolve(row, &aliases).expect("encode resolved it")]
                            })
                            .collect()
                    })
                    .collect();
                if let Err(error) = solver.declare_table_group(&positions) {
                    return Reference {
                        signatures,
                        rejected: rejected(error),
                    };
                }
            }
            TraceRecord::DecomposeSlack { constraint, n, .. } => {
                let id = public_ids[resolve(constraint, &aliases).expect("encode resolved it")];
                if let Err(error) = solver.decompose_slack(id, *n) {
                    return Reference {
                        signatures,
                        rejected: rejected(error),
                    };
                }
            }
            TraceRecord::SetUpperBound { value, incumbent } => {
                let bound = parse_rational(value).expect("encode rejects an unparseable bound");
                let outcome = match incumbent {
                    None => solver.try_set_upper_bound(bound),
                    Some(incumbent) => {
                        let incumbent: Vec<VarId> = incumbent.iter().copied().map(VarId).collect();
                        solver.try_set_upper_bound_with_incumbent(bound, &incumbent)
                    }
                };
                if let Err(error) = outcome {
                    return Reference {
                        signatures,
                        rejected: rejected(error),
                    };
                }
            }
            TraceRecord::SetCollectCertificate { enabled } => {
                solver.set_collect_certificate(*enabled);
            }
            TraceRecord::Solve => {
                let result = solver.solve();
                signatures.push(signature(&solver, result));
            }
            other => unreachable!("encode accepted a non-comparable action: {other:?}"),
        }
    }
    Reference {
        signatures,
        rejected: None,
    }
}

/// A semantics-changing mode the bridge does not expose. Such an action is
/// dropped from the comparison, and both the reference run and the driver run
/// the remaining bridged operations, which they execute identically.
fn is_stripped_mode(action: &TraceRecord) -> bool {
    matches!(
        action,
        TraceRecord::SetPureLp { .. }
            | TraceRecord::SetFoldMin { .. }
            | TraceRecord::SetTolerance { .. }
            | TraceRecord::SetThetaDivisor { .. }
            | TraceRecord::SetKnapsackPropagation { .. }
            | TraceRecord::SetRestart { .. }
            | TraceRecord::SetVerifyDualEachIteration { .. }
    )
}

/// The canonical caller-visible observation of one solve, formatted exactly as
/// `cxx/src/api_driver.cc` formats it so the two are compared as plain strings.
fn signature(solver: &Solver, result: SolveResult) -> String {
    let lower_bound = solver.lower_bound();
    let mut out = format!(
        "status={};lb={}/{};ticks={};vars={};cons={};fixed=",
        status_code(result),
        lower_bound.numer(),
        lower_bound.denom(),
        solver.ticks_elapsed(),
        solver.num_variables(),
        solver.num_constraints(),
    );
    for (i, (var, value)) in solver.fixed_literals().iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        let _ = write!(out, "{}:{}", var.0, u8::from(*value));
    }
    out.push_str(";events=");
    for (i, event) in solver.fixing_events().iter().enumerate() {
        if i != 0 {
            out.push(',');
        }
        let kind = match event.kind {
            FixingKind::BoundConsistency => 0,
            FixingKind::ReducedCost => 1,
        };
        let _ = write!(
            out,
            "{}:{}:{}:{}:{}",
            event.var.0,
            u8::from(event.value),
            kind,
            event.group.unwrap_or(u32::MAX),
            event.unit_row.0,
        );
    }
    out
}

/// Compare the driver's stdout with the reference run.
fn compare(reference: &Reference, stdout: &str, code: Option<i32>) -> FfiOutcome {
    let mut signatures = Vec::new();
    let mut rejected: Option<(usize, String)> = None;
    let mut verdict = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("S ") {
            signatures.push(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix("E ") {
            let (index, message) = rest.split_once(' ').unwrap_or((rest, ""));
            rejected = Some((index.parse().unwrap_or(0), message.to_owned()));
        } else if line.starts_with("ffi: ") {
            verdict = Some(line.to_owned());
        }
    }

    match verdict {
        Some(line) if line.starts_with("ffi: fail ") => {
            let body = line["ffi: fail ".len()..].to_owned();
            return FfiOutcome::DriverFailure {
                kind: "FfiDriverError",
                detail: body,
            };
        }
        Some(_) => {}
        None => {
            return FfiOutcome::DriverFailure {
                kind: "FfiDriverUnreadable",
                detail: format!(
                    "the driver printed no verdict (exit {})",
                    code.map_or_else(|| "abnormal".to_owned(), |code| code.to_string())
                ),
            };
        }
    }

    // Compare the per-solve observations first: a divergence there is the
    // interesting boundary defect.
    for (index, (want, got)) in reference.signatures.iter().zip(&signatures).enumerate() {
        if want != got {
            return FfiOutcome::Mismatch {
                detail: format!(
                    "solve {} differs\n  native: {want}\n  ffi:    {got}",
                    index + 1
                ),
            };
        }
    }
    if reference.signatures.len() != signatures.len() {
        return FfiOutcome::Mismatch {
            detail: format!(
                "native ran {} solve(s), ffi ran {}",
                reference.signatures.len(),
                signatures.len()
            ),
        };
    }

    // Then agree on whether — and where — an action was rejected as misuse.
    match (&reference.rejected, &rejected) {
        (None, None) => FfiOutcome::Matched {
            solves: signatures.len(),
        },
        (Some((native_index, _)), Some((ffi_index, _))) if native_index == ffi_index => {
            FfiOutcome::Matched {
                solves: signatures.len(),
            }
        }
        (native, ffi) => FfiOutcome::Mismatch {
            detail: format!(
                "rejection disagreement\n  native: {}\n  ffi:    {}",
                describe_rejection(native),
                describe_rejection(ffi),
            ),
        },
    }
}

fn describe_rejection(rejection: &Option<(usize, String)>) -> String {
    match rejection {
        None => "accepted every action".to_owned(),
        Some((index, message)) => format!("rejected action {index}: {message}"),
    }
}

/// Serialize the FFI-comparable subset of `program` to the driver's command
/// stream, or `None` when the program is not comparable: it uses a
/// semantics-changing mode the bridge does not expose, refers to a constraint by
/// raw id (unmappable to the driver's public-index scheme), refers to a variable
/// by alias, carries recorded observations, or is not an empty-model program.
fn encode(program: &ApiProgram) -> Option<String> {
    let budget = program_budget(program)?;
    let mut out = format!("budget {budget}\n");
    let mut aliases: HashMap<String, usize> = HashMap::new();
    let mut public_count = 0usize;

    for action in program.actions() {
        match action {
            TraceRecord::AddVariable { objective, .. } => {
                let _ = writeln!(out, "var {objective}");
            }
            TraceRecord::AddConstraint {
                terms,
                rhs,
                equality,
                alias,
                ..
            } => {
                write_row(&mut out, "con", None, terms, *rhs, *equality)?;
                if let Some(alias) = alias {
                    aliases.insert(alias.clone(), public_count);
                }
                public_count += 1;
            }
            TraceRecord::ModifyConstraint {
                constraint,
                terms,
                rhs,
                equality,
            } => {
                let pubidx = resolve(constraint, &aliases)?;
                write_row(&mut out, "mod", Some(pubidx), terms, *rhs, *equality)?;
            }
            TraceRecord::DecomposeSlack { constraint, n, .. } => {
                let pubidx = resolve(constraint, &aliases)?;
                let _ = writeln!(out, "dec {pubidx} {n}");
            }
            TraceRecord::SetUpperBound { value, incumbent } => {
                let bound = parse_rational(value)?;
                match incumbent {
                    None => {
                        let _ = writeln!(out, "ub {} {}", bound.numer(), bound.denom());
                    }
                    Some(incumbent) => {
                        let _ = write!(
                            out,
                            "ubi {} {} {}",
                            bound.numer(),
                            bound.denom(),
                            incumbent.len()
                        );
                        for var in incumbent {
                            let _ = write!(out, " {var}");
                        }
                        let _ = writeln!(out);
                    }
                }
            }
            TraceRecord::SetCollectCertificate { enabled } => {
                let _ = writeln!(out, "cert {}", u8::from(*enabled));
            }
            TraceRecord::Solve => out.push_str("solve\n"),
            // Semantics-changing modes the bridge does not expose: drop them and
            // compare the remaining bridged operations under the reduced
            // history. The reference run drops the identical actions, so the two
            // stay in lock-step.
            _ if is_stripped_mode(action) => {}
            // Not an operation: no driver command, and no advance of the
            // command index the reference run counts in lock-step.
            TraceRecord::ObserveSolve { .. } => {}
            // Records with no place in an action-only comparable program.
            TraceRecord::Header { .. } => return None,
            TraceRecord::DeclareTableGroup { positions } => {
                let _ = write!(out, "tab {}", positions.len());
                for position in positions {
                    let _ = write!(out, " {}", position.len());
                }
                for row in positions.iter().flatten() {
                    let _ = write!(out, " {}", resolve(row, &aliases)?);
                }
                let _ = writeln!(out);
            }
            TraceRecord::SetPureLp { .. }
            | TraceRecord::SetFoldMin { .. }
            | TraceRecord::SetTolerance { .. }
            | TraceRecord::SetThetaDivisor { .. }
            | TraceRecord::SetKnapsackPropagation { .. }
            | TraceRecord::SetRestart { .. }
            | TraceRecord::SetVerifyDualEachIteration { .. } => unreachable!("stripped above"),
        }
    }
    Some(out)
}

/// Append a `con`/`mod` command, or `None` if any term is aliased (the driver
/// takes numeric variable ids only). A `mod` prefixes its public constraint
/// index.
fn write_row(
    out: &mut String,
    keyword: &str,
    pubidx: Option<usize>,
    terms: &[TraceTerm],
    rhs: i64,
    equality: bool,
) -> Option<()> {
    let numeric = numeric_terms(terms)?;
    out.push_str(keyword);
    if let Some(pubidx) = pubidx {
        let _ = write!(out, " {pubidx}");
    }
    let _ = write!(out, " {rhs} {} {}", u8::from(equality), numeric.len());
    for (var, coefficient) in &numeric {
        let _ = write!(out, " {} {coefficient}", var.0);
    }
    out.push('\n');
    Some(())
}

fn numeric_terms(terms: &[TraceTerm]) -> Option<Vec<(VarId, i64)>> {
    terms
        .iter()
        .map(|term| match term.var {
            IdRef::Id(id) => Some((VarId(id), term.coefficient)),
            IdRef::Alias(_) => None,
        })
        .collect()
}

/// The driver references constraints by public insertion index. A trace's alias
/// carries that index; a raw id cannot be mapped to one, so it is not comparable.
fn resolve(constraint: &IdRef, aliases: &HashMap<String, usize>) -> Option<usize> {
    match constraint {
        IdRef::Alias(alias) => aliases.get(alias).copied(),
        IdRef::Id(_) => None,
    }
}

fn program_budget(program: &ApiProgram) -> Option<u64> {
    match program.records().first() {
        Some(TraceRecord::Header {
            setup: TraceSetup::Empty { budget },
            ..
        }) => Some(*budget),
        _ => None,
    }
}

fn parse_rational(value: &str) -> Option<Rational> {
    let (numerator, denominator) = value.split_once('/').unwrap_or((value, "1"));
    let numerator = numerator.parse::<i64>().ok()?;
    let denominator = denominator.parse::<i64>().ok()?;
    if denominator == 0 {
        return None;
    }
    Some(Rational::new(numerator, denominator))
}

fn status_code(result: SolveResult) -> u8 {
    match result {
        SolveResult::VACConsistent => 0,
        SolveResult::BudgetExhausted => 1,
        SolveResult::Infeasible => 4,
        SolveResult::InvalidModel => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vac_lp::api_trace::TraceRecord;

    fn term(var: u32, coefficient: i64) -> TraceTerm {
        TraceTerm {
            var: IdRef::Id(var),
            coefficient,
        }
    }

    fn base() -> ApiProgram {
        let mut program = ApiProgram::empty(500);
        program.push(TraceRecord::SetCollectCertificate { enabled: true });
        for result in 0..2 {
            program.push(TraceRecord::AddVariable {
                objective: 1,
                result,
                alias: None,
                witness: None,
            });
        }
        program
    }

    #[test]
    fn a_bridged_program_encodes_to_the_command_stream() {
        let mut program = base();
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 2), term(1, 3)],
            rhs: 1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        program.push(TraceRecord::ModifyConstraint {
            constraint: IdRef::Alias("c0".to_owned()),
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: true,
        });
        program.push(TraceRecord::SetUpperBound {
            value: "3/2".to_owned(),
            incumbent: None,
        });
        program.push(TraceRecord::Solve);

        let encoded = encode(&program).expect("a bridged program is comparable");
        assert_eq!(
            encoded,
            "budget 500\n\
             cert 1\n\
             var 1\n\
             var 1\n\
             con 1 0 2 0 2 1 3\n\
             mod 0 1 1 1 0 1\n\
             ub 3 2\n\
             solve\n"
        );
    }

    #[test]
    fn mode_changing_actions_are_stripped_not_rejected() {
        // The bridge has no pure-LP mode, tolerance or restart control, so those actions
        // are dropped and the remaining bridged operations are still compared.
        // The encoding contains no line for them, and the reference run drops
        // the identical actions, so the two stay aligned.
        let mut program = base();
        program.push(TraceRecord::SetPureLp { enabled: true });
        program.push(TraceRecord::SetTolerance {
            value: "1/16".to_owned(),
        });
        program.push(TraceRecord::Solve);
        let encoded = encode(&program).expect("the bridged remainder is comparable");
        assert!(
            !encoded.contains("pure") && !encoded.contains('/') && encoded.ends_with("solve\n"),
            "stripped modes leave no command: {encoded:?}"
        );
        assert_eq!(reference_run(&program).signatures.len(), 1);
    }

    #[test]
    fn a_raw_constraint_reference_is_not_comparable() {
        let mut program = base();
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        // A modify by raw id cannot be mapped to the driver's public index.
        program.push(TraceRecord::ModifyConstraint {
            constraint: IdRef::Id(0),
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
        });
        program.push(TraceRecord::Solve);
        assert!(encode(&program).is_none());
    }

    /// The reference signature and the compare step agree on a run that matches
    /// itself: feeding the reference's own output back in must read as `Matched`.
    #[test]
    fn a_reference_run_matches_its_own_signatures() {
        let mut program = base();
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1), term(1, 1)],
            rhs: 1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        program.push(TraceRecord::Solve);
        program.push(TraceRecord::Solve);

        let reference = reference_run(&program);
        assert_eq!(reference.signatures.len(), 2);
        assert!(reference.rejected.is_none());

        let mut stdout = String::new();
        for signature in &reference.signatures {
            let _ = writeln!(stdout, "S {signature}");
        }
        stdout.push_str("ffi: pass solves=2\n");
        assert_eq!(
            compare(&reference, &stdout, Some(0)),
            FfiOutcome::Matched { solves: 2 }
        );
    }

    #[test]
    fn a_differing_signature_is_a_mismatch() {
        let reference = Reference {
            signatures: vec!["status=0;lb=1/1;ticks=5;vars=1;cons=1;fixed=;events=".to_owned()],
            rejected: None,
        };
        let stdout = "S status=0;lb=2/1;ticks=5;vars=1;cons=1;fixed=;events=\nffi: pass solves=1\n";
        assert!(matches!(
            compare(&reference, stdout, Some(0)),
            FfiOutcome::Mismatch { .. }
        ));
    }

    #[test]
    fn a_driver_with_no_verdict_is_a_driver_failure() {
        let reference = Reference {
            signatures: Vec::new(),
            rejected: None,
        };
        assert!(matches!(
            compare(&reference, "", Some(139)),
            FfiOutcome::DriverFailure {
                kind: "FfiDriverUnreadable",
                ..
            }
        ));
    }

    #[test]
    fn a_rejection_at_the_same_action_matches() {
        let reference = Reference {
            signatures: Vec::new(),
            rejected: Some((3, "unknown variable".to_owned())),
        };
        let stdout = "E 3 unknown variable\nffi: pass solves=0\n";
        assert_eq!(
            compare(&reference, stdout, Some(0)),
            FfiOutcome::Matched { solves: 0 }
        );
    }

    #[test]
    fn a_rejection_disagreement_is_a_mismatch() {
        let reference = Reference {
            signatures: Vec::new(),
            rejected: None,
        };
        let stdout = "E 2 unknown variable\nffi: pass solves=0\n";
        assert!(matches!(
            compare(&reference, stdout, Some(0)),
            FfiOutcome::Mismatch { .. }
        ));
    }

    /// The compiled C++ driver, rebuilt from the current source. The test
    /// compares tick counts, so a driver left over from before a change to the
    /// solver reports a mismatch that is only a stale build; rebuilding with
    /// `build_ffi_api_driver.sh` costs about a second when nothing changed.
    /// Without a C++ compiler the test reports a skip rather than a failure —
    /// the way the certified tests treat a missing VeriPB. A path in
    /// `VAC_LP_FFI_API_DRIVER` is used as given, without rebuilding.
    fn api_ffi_driver() -> Option<std::path::PathBuf> {
        if let Some(path) = std::env::var_os("VAC_LP_FFI_API_DRIVER") {
            let path = std::path::PathBuf::from(path);
            return path.exists().then_some(path);
        }
        if Command::new("g++").arg("--version").output().is_err() {
            return None;
        }
        // Each backend has its own driver, because a dyadic driver against a
        // Rational native run also reports a mismatch that is only a build
        // mix-up; with CARGO_FEATURE_ARGS set, the script builds from and
        // writes to target/rational.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut build = Command::new("bash");
        build.arg(root.join("scripts/build_ffi_api_driver.sh"));
        if !cfg!(feature = "dyadic") {
            build.env("CARGO_FEATURE_ARGS", "--no-default-features");
        }
        let output = build.output().expect("run build_ffi_api_driver.sh");
        assert!(
            output.status.success(),
            "build_ffi_api_driver.sh failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let path = String::from_utf8(output.stdout).expect("driver path is UTF-8");
        Some(path.trim().into())
    }

    /// Drive several bridged histories through the real C++ driver and require
    /// each to reproduce the native run. This is the end-to-end Stage 4 oracle;
    /// the pure-Rust tests above check the encoder and comparator in isolation.
    #[test]
    fn the_driver_reproduces_native_runs() {
        let Some(driver) = api_ffi_driver() else {
            eprintln!("skipping: the C++/FFI api driver is not built");
            return;
        };
        let timeout = Duration::from_secs(30);

        // A plain optimize, forcing a bound-consistency fixing and a non-empty
        // event stream.
        let mut forced = base();
        forced.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        forced.push(TraceRecord::Solve);

        // A slack decomposition followed by a solve.
        let mut decomposed = base();
        decomposed.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1), term(1, 1)],
            rhs: -1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        decomposed.push(TraceRecord::DecomposeSlack {
            constraint: IdRef::Alias("c0".to_owned()),
            n: 3,
            order_vars: vec![2, 3, 4],
            excess_vars: vec![5, 6],
            order_aliases: Vec::new(),
            excess_aliases: Vec::new(),
        });
        decomposed.push(TraceRecord::Solve);

        // A stripped mode interleaved with bridged actions: the driver never
        // sees it, and the alignment must still hold across the two solves.
        let mut with_mode = base();
        with_mode.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 2), term(1, 2)],
            rhs: 1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        with_mode.push(TraceRecord::Solve);
        with_mode.push(TraceRecord::SetTolerance {
            value: "1/16".to_owned(),
        });
        with_mode.push(TraceRecord::Solve);

        for (label, program) in [
            ("forced", &forced),
            ("decomposed", &decomposed),
            ("with-mode", &with_mode),
        ] {
            let solves = program
                .actions()
                .iter()
                .filter(|action| matches!(action, TraceRecord::Solve))
                .count();
            let outcome = check_ffi_contract(program, &driver, timeout).unwrap();
            assert_eq!(
                outcome,
                FfiOutcome::Matched { solves },
                "{label} did not match: {outcome:?}"
            );
        }
    }
}
