use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use num_bigint::BigInt;
use num_rational::BigRational;
use vac_lp::api_trace::{
    IdRef, TraceFixing, TraceFixingEvent, TraceRecord, TraceSetup, TraceSolveResult,
};
use vac_lp::model::{ConstraintId, VarId};
use vac_lp::rational::{Rational, checked_add_wide};
#[cfg(feature = "checker")]
use vac_lp::solver::ProofLogError;
use vac_lp::solver::{SolveResult, Solver};
use vac_lp::vac::RestartOptions;

#[cfg(feature = "checker")]
use crate::oracle::verify_proof;
use crate::oracle::{ExpectedConclusion, ProofCheck, validate_pure_lp_dual};
use crate::state::{ModelError, RejectKind};
use crate::{ApiProgram, ModelState};

#[derive(Debug, Clone)]
pub struct SolveCheckpoint {
    pub result: TraceSolveResult,
    pub lower_bound: Rational,
    pub exact_lp_bound: Option<BigRational>,
    /// The checked proof of this solve's bound. `None` when the build has no
    /// linked checker, when the caller turned proofs off, or when emitting the
    /// proof failed with a classification the caller tolerates.
    pub proof: Option<ProofCheck>,
}

#[derive(Debug, Clone)]
pub struct ExecutionReport {
    pub completed_trace: ApiProgram,
    pub checkpoints: Vec<SolveCheckpoint>,
    /// Failures whose classification the caller asked to tolerate. Execution
    /// continued past them so later actions still reach the other oracles.
    pub tolerated: Vec<ExecutionFailure>,
    /// How many solves the checked streamed proof certified, 0 for none (see
    /// [`StreamRun`]).
    pub streamed_solves: usize,
}

impl ExecutionReport {
    /// How many of the program's solves had their bound certified.
    pub fn proofs(&self) -> usize {
        self.checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.proof.is_some())
            .count()
    }
}

/// Driver configuration. Tolerated classifications keep a campaign useful once
/// one known defect is common enough to mask every other failure.
#[derive(Debug, Clone)]
pub struct ExecuteConfig {
    pub tolerate: Vec<String>,
    /// Whether to emit and check the proof of the bound each solve reports.
    /// The determinism oracle runs the same program a second time and compares
    /// what the solver reported, which a proof neither adds to nor changes.
    pub proof: bool,
}

impl Default for ExecuteConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecuteConfig {
    pub fn new() -> Self {
        Self {
            tolerate: Vec::new(),
            // A build without the linked checker has nothing to check with.
            proof: cfg!(feature = "checker"),
        }
    }

    pub fn tolerating(mut self, kinds: impl IntoIterator<Item = String>) -> Self {
        self.tolerate = kinds.into_iter().collect();
        self
    }

    /// Drop proof emission and checking, for the oracles that re-run a program
    /// and compare it with itself rather than with its certificate.
    pub fn without_proof(&self) -> Self {
        Self {
            proof: false,
            ..self.clone()
        }
    }

    fn tolerates(&self, kind: &str) -> bool {
        self.tolerate.iter().any(|tolerated| tolerated == kind)
    }
}

#[derive(Debug, Clone)]
pub struct ExecutionFailure {
    pub action_index: usize,
    pub kind: &'static str,
    pub message: String,
}

impl ExecutionFailure {
    fn new(action_index: usize, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            action_index,
            kind,
            message: message.into(),
        }
    }

    /// Deduplication key: see [`fingerprint`].
    pub fn fingerprint(&self) -> String {
        fingerprint(self.kind, &self.message)
    }
}

/// Deduplication key: the classification plus the shape of its message, with
/// digits folded out so two occurrences of one defect on different variables
/// share a key.
///
/// A free function rather than a method, so that an outcome classified by a
/// child process — which arrives as strings, not as an `ExecutionFailure` —
/// keys into the same campaign vocabulary.
pub fn fingerprint(kind: &str, message: &str) -> String {
    let mut shape = String::with_capacity(message.len());
    let mut in_digits = false;
    for character in message.chars() {
        if character.is_ascii_digit() {
            if !in_digits {
                shape.push('#');
                in_digits = true;
            }
        } else {
            shape.push(character);
            in_digits = false;
        }
    }
    format!("{}:{}", kind, shape.trim())
}

impl fmt::Display for ExecutionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at action {}: {}",
            self.kind, self.action_index, self.message
        )
    }
}

impl std::error::Error for ExecutionFailure {}

/// Whether a failure classification is a real finding worth preserving and
/// shrinking, as opposed to a rejection of an off-contract or malformed input.
///
/// `MalformedTrace` (not an action-only program) and `OffContract` (a
/// precondition the solver and the mirror agree is violated, or a harness-only
/// guard) are properties of the *input*, not solver bugs. Minimizing them is
/// meaningless — almost any fragment reproduces "the input is invalid" — so the
/// minimizer must refuse them rather than shrink to unrelated garbage.
pub fn is_finding(kind: &str) -> bool {
    !matches!(kind, "MalformedTrace" | "OffContract")
}

/// Execute an action trace, checking every solve against the incumbent and, in
/// pure-LP mode, the exact rational dual validator, then checking the bound the
/// program ends on with VeriPB. The input trace is written before any solver
/// call so a panic or abort leaves a replayable artifact.
pub fn execute(
    program: &ApiProgram,
    trace_path: impl AsRef<Path>,
    config: &ExecuteConfig,
) -> Result<ExecutionReport, ExecutionFailure> {
    program
        .write_ndjson(&trace_path)
        .map_err(|error| ExecutionFailure::new(0, "TraceWrite", error.to_string()))?;
    let report = execute_in_memory(program, config)?;
    report
        .completed_trace
        .write_ndjson(trace_path)
        .map_err(|error| ExecutionFailure::new(0, "TraceWrite", error.to_string()))?;
    Ok(report)
}

/// Execute a program without writing a trace beside it.
///
/// This is what the coverage-guided frontend runs: there the reproducer is the
/// byte string libFuzzer already holds, so a file per execution would be pure
/// overhead on the hot path. Everything else — the oracles, the classification —
/// is the same as `execute`.
pub fn execute_in_memory(
    program: &ApiProgram,
    config: &ExecuteConfig,
) -> Result<ExecutionReport, ExecutionFailure> {
    let budget = program_budget(program)?;
    let mut completed = Vec::new();
    let RunOutput {
        checkpoints,
        tolerated,
        streamed_solves,
    } = catch_panics(|| run_actions(program, budget, config, &mut completed))??;

    Ok(ExecutionReport {
        completed_trace: ApiProgram::from_records(completed)
            .expect("executor preserves the trace header and record schema"),
        checkpoints,
        tolerated,
        streamed_solves,
    })
}

fn program_budget(program: &ApiProgram) -> Result<u64, ExecutionFailure> {
    match program.records().first() {
        Some(TraceRecord::Header {
            setup: TraceSetup::Empty { budget },
            ..
        }) => Ok(*budget),
        _ => Err(ExecutionFailure::new(
            0,
            "UnsupportedSetup",
            "the initial runner supports empty-model traces only",
        )),
    }
}

/// Run a program twice with the same binary, budget, and configuration, and
/// require the two executions to agree on everything the caller can see: solve
/// status, reported bound, fixing and event order, and the ticks each solve
/// consumed. The comparison is strictly within one fixed binary; it says
/// nothing about ticks across source revisions.
///
/// A program that fails is not compared: whether the same failure reproduces is
/// the minimizer's question, and it asks it directly.
pub fn check_determinism(
    program: &ApiProgram,
    config: &ExecuteConfig,
) -> Result<(), ExecutionFailure> {
    let config = config.without_proof();
    let budget = program_budget(program)?;
    let (mut first, mut second) = (Vec::new(), Vec::new());
    catch_panics(|| run_actions(program, budget, &config, &mut first))??;
    catch_panics(|| run_actions(program, budget, &config, &mut second))??;
    for (index, (first, second)) in first.iter().zip(&second).enumerate() {
        let (first, second) = (record_json(first), record_json(second));
        if first != second {
            return Err(ExecutionFailure::new(
                index,
                "Nondeterministic",
                format!("replaying the program reported {second} where it first reported {first}"),
            ));
        }
    }
    if first.len() != second.len() {
        return Err(ExecutionFailure::new(
            0,
            "Nondeterministic",
            format!(
                "replaying the program reported {} record(s) where it first reported {}",
                second.len(),
                first.len()
            ),
        ));
    }
    Ok(())
}

/// Re-run `program` and return the trace it completed, observations included,
/// whether or not it ends in a failure.
///
/// A minimized program usually *does* fail, and the solves it completed before
/// failing are the most useful thing to read about it. `execute` reports the
/// failure and discards them; this keeps them. Proof emission is off — a proof
/// is checked, not observed, and a program preserved for a proof rejection
/// would fail here for the reason it was preserved.
pub fn completed_trace(program: &ApiProgram, config: &ExecuteConfig) -> ApiProgram {
    let config = config.without_proof();
    let mut completed = Vec::new();
    if let Ok(budget) = program_budget(program) {
        let _ = catch_panics(|| run_actions(program, budget, &config, &mut completed));
    }
    if completed.is_empty() {
        completed.push(program.records()[0].clone());
    }
    ApiProgram::from_records(completed).expect("the executor preserves the trace header")
}

fn record_json(record: &TraceRecord) -> String {
    serde_json::to_string(record).unwrap_or_else(|error| format!("unserializable record: {error}"))
}

struct RunOutput {
    checkpoints: Vec<SolveCheckpoint>,
    tolerated: Vec<ExecutionFailure>,
    streamed_solves: usize,
}

/// Drive the solver through the program, stopping at the first failure that
/// the caller does not tolerate.
///
/// `completed` is the caller's, so the records of everything that ran survive a
/// failure or a panic. `completed_trace` reads them back for exactly that.
fn run_actions(
    program: &ApiProgram,
    budget: u64,
    config: &ExecuteConfig,
    completed: &mut Vec<TraceRecord>,
) -> Result<RunOutput, ExecutionFailure> {
    let mut solver = Solver::with_budget(budget);
    let mut model = ModelState::default();
    let mut constraint_aliases = HashMap::new();
    let mut public_constraint_ids = Vec::new();
    completed.clear();
    completed.push(program.records()[0].clone());
    let mut checkpoints = Vec::new();
    let mut tolerated = Vec::new();
    // What the next solve must at least report: the bound of the last one,
    // carried over the actions since that keep the dual (see [`carry_bound`]).
    let mut retained_bound: Option<Rational> = None;
    // What this run saw at the solve just executed, kept so a recorded
    // observation can be checked against it. Any other action retires it: an
    // observation describes the solve immediately before it, not the last one.
    let mut observed = None;
    // The same program run again with its proof streamed, as the CLI writes
    // it; see [`StreamRun`].
    let mut streamed = config.proof.then(|| StreamRun::new(budget));
    let mut streamed_solves = 0;

    for (action_index, action) in program.actions().iter().enumerate() {
        let action_index = action_index + 1;
        // An observation is not an action but an expectation about the solve
        // just executed, which a captured trace carries and a generated program
        // does not. It is not copied into `completed`: that already holds this
        // run's own observation of the same solve.
        if matches!(action, TraceRecord::ObserveSolve { .. }) {
            let Some(observed) = observed.take() else {
                return Err(ExecutionFailure::new(
                    action_index,
                    "MalformedTrace",
                    "an observation without a preceding solve",
                ));
            };
            match check_observation(action, &observed, action_index) {
                Ok(()) => {}
                Err(failure) if config.tolerates(failure.kind) => tolerated.push(failure),
                Err(failure) => return Err(failure),
            }
            continue;
        }
        // Run the model mirror and the real solver, then reconcile. The mirror
        // is the oracle: if it and the solver disagree on whether an action is
        // legal, the two contracts have drifted. Both are evaluated (not the
        // mirror alone, short-circuiting the solver) so the cross-check sees the
        // solver's own accept/reject.
        let model_result = model.apply(action);
        let solver_result = apply_solver_action(
            &mut solver,
            action,
            action_index,
            &mut constraint_aliases,
            &mut public_constraint_ids,
        );
        let solve_result = match (model_result, solver_result) {
            (Ok(()), Ok(solve)) => solve,
            // Both rejected: a consistent off-contract action. Not a finding —
            // classify by the mirror's category so the minimizer never shrinks
            // it as if it were a solver bug.
            (Err(model_err), Err(_)) => return Err(reject_failure(action_index, &model_err)),
            // The mirror accepted but the solver rejected. An `ApiMisuse` here
            // is a precondition the mirror is missing (drift); any other solver
            // failure (an id mismatch, a malformed record) surfaces as-is.
            (Ok(()), Err(solver_fail)) => {
                if solver_fail.kind == "ApiMisuse" {
                    return Err(ExecutionFailure::new(
                        action_index,
                        "ContractMismatch",
                        format!(
                            "solver rejected an action the model mirror accepted: {}",
                            solver_fail.message
                        ),
                    ));
                }
                return Err(solver_fail);
            }
            // The mirror rejected but the solver accepted. For a mirrored
            // precondition that means the solver is too lax (drift); a
            // harness-only or malformed rejection is the harness being
            // intentionally stricter and is not a finding.
            (Err(model_err), Ok(_)) => {
                return match model_err.kind() {
                    RejectKind::Mirror => Err(ExecutionFailure::new(
                        action_index,
                        "ContractMismatch",
                        format!("model mirror rejected an action the solver accepted: {model_err}"),
                    )),
                    _ => Err(reject_failure(action_index, &model_err)),
                };
            }
        };
        completed.push(action.clone());

        if let Some(run) = streamed.as_mut() {
            match run.step(action, action_index, &solver, solve_result, &model) {
                Ok(None) => {}
                Ok(Some(solves)) => {
                    streamed_solves = solves;
                    streamed = None;
                }
                Err(failure) => {
                    streamed = None;
                    if config.tolerates(failure.kind) {
                        tolerated.push(failure);
                    } else {
                        return Err(failure);
                    }
                }
            }
        }

        if let Some(result) = solve_result {
            let observation = observation(&solver, result);
            match check_solve(
                &solver,
                &model,
                &public_constraint_ids,
                action_index,
                result,
            ) {
                Ok(mut checkpoint) => {
                    if let Some(previous) = retained_bound
                        && checkpoint.lower_bound < previous
                    {
                        let failure = ExecutionFailure::new(
                            action_index,
                            "BoundDecreased",
                            format!(
                                "the solve reported {}, where the dual kept since the last one has {}",
                                checkpoint.lower_bound, previous
                            ),
                        );
                        if config.tolerates(failure.kind) {
                            tolerated.push(failure);
                        } else {
                            return Err(failure);
                        }
                    }
                    retained_bound = Some(checkpoint.lower_bound);
                    // Certify this solve's bound now, while the solver still
                    // describes the state that produced it: a later edit would
                    // make the proof unemittable, and a later solve would
                    // replace the bound with its own.
                    if config.proof {
                        let expected = ExpectedConclusion::of(
                            result == SolveResult::Infeasible,
                            &solver.lower_bound(),
                            &model,
                        );
                        match check_proof(&solver, &expected, action_index) {
                            Ok(proof) => checkpoint.proof = proof,
                            Err(failure) if config.tolerates(failure.kind) => {
                                tolerated.push(failure);
                            }
                            Err(failure) => return Err(failure),
                        }
                    }
                    checkpoints.push(checkpoint);
                }
                Err(failure) if config.tolerates(failure.kind) => tolerated.push(failure),
                Err(failure) => return Err(failure),
            }
            observed = Some(observation.clone());
            completed.push(observation);
        } else {
            retained_bound = retained_bound.and_then(|bound| carry_bound(bound, action, &model));
            observed = None;
        }
    }

    if let Some(mut run) = streamed {
        let end = program.actions().len();
        match run.finish(end) {
            Ok(solves) => streamed_solves = solves,
            Err(failure) if config.tolerates(failure.kind) => tolerated.push(failure),
            Err(failure) => return Err(failure),
        }
    }

    Ok(RunOutput {
        checkpoints,
        tolerated,
        streamed_solves,
    })
}

/// The bound the solver's dual still has after `action`, given the one it had
/// before. A solve starts from the dual the last one ended with and its bound
/// only accumulates, so this is a floor for what the next solve reports.
///
/// Two actions may lose some of it. A modified row can be weaker than it was.
/// A cutoff below a column's cost clamps that cost, so the same dual prices a
/// smaller objective; the solver fixes the column to make up for it, except in
/// pure-LP mode, which fixes nothing. A decomposition keeps the dual only
/// while no row is learned, which no program asks for. A column of negative
/// cost moves the bound by that cost. `model` is the one after `action`.
fn carry_bound(bound: Rational, action: &TraceRecord, model: &ModelState) -> Option<Rational> {
    match action {
        TraceRecord::ModifyConstraint { .. } => None,
        TraceRecord::SetUpperBound { .. }
            if model.pure_lp && model.cutoff_clamps_the_objective() =>
        {
            None
        }
        TraceRecord::AddVariable { objective, .. } if *objective < 0 => {
            checked_add_wide(bound, Rational::from(*objective))
        }
        _ => Some(bound),
    }
}

/// A shared buffer the solver writes the streamed proof into, read back after
/// the solver has let go of it.
#[derive(Clone, Default)]
struct SharedBuffer(std::rc::Rc<RefCell<Vec<u8>>>);

impl std::io::Write for SharedBuffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The program run a second time with its proof streamed
/// ([`Solver::stream_proof`]), the way the CLI writes proofs, beside the main
/// run that stores its certificate and writes a proof after every solve.
///
/// A stream is one proof, of the formula as it stood when it started, so it
/// starts at the first solve and ends before the first model edit after it (or
/// at the end of the program); solves and setting changes in between, upper
/// bounds included, are in it. The streamed run must observe at every solve
/// exactly what the main run observed, ticks included: neither way of logging
/// may change the solve. Its proof is then checked like the main run's.
struct StreamRun {
    solver: Solver,
    constraint_aliases: HashMap<String, ConstraintId>,
    public_constraint_ids: Vec<ConstraintId>,
    opb: Vec<u8>,
    pbp: SharedBuffer,
    started: bool,
    /// The solves streamed so far.
    solves: usize,
    /// What the last streamed solve must conclude, and its action index.
    last_solve: Option<(ExpectedConclusion, usize)>,
}

impl StreamRun {
    fn new(budget: u64) -> Self {
        Self {
            solver: Solver::with_budget(budget),
            constraint_aliases: HashMap::new(),
            public_constraint_ids: Vec::new(),
            opb: Vec::new(),
            pbp: SharedBuffer::default(),
            started: false,
            solves: 0,
            last_solve: None,
        }
    }

    /// Whether `action` changes the model, which ends a stream.
    fn edits_model(action: &TraceRecord) -> bool {
        matches!(
            action,
            TraceRecord::AddVariable { .. }
                | TraceRecord::AddConstraint { .. }
                | TraceRecord::ModifyConstraint { .. }
                | TraceRecord::DecomposeSlack { .. }
                | TraceRecord::DeclareTableGroup { .. }
        )
    }

    /// Replay one action the main run accepted. `Ok(Some(n))` ends the
    /// stream: its proof of `n` solves has been checked, and the rest of the
    /// program is not in it.
    fn step(
        &mut self,
        action: &TraceRecord,
        action_index: usize,
        main: &Solver,
        main_result: Option<SolveResult>,
        model: &ModelState,
    ) -> Result<Option<usize>, ExecutionFailure> {
        if self.started && Self::edits_model(action) {
            return self.finish(action_index).map(Some);
        }
        // The streamed run is configured as the CLI is: no stored certificate.
        if matches!(action, TraceRecord::SetCollectCertificate { .. }) {
            return Ok(None);
        }
        let diverged =
            |message: String| ExecutionFailure::new(action_index, "StreamDiverged", message);
        if matches!(action, TraceRecord::Solve) && !self.started {
            self.solver
                .stream_proof(&mut self.opb, Box::new(self.pbp.clone()))
                .map_err(|error| diverged(format!("the stream did not start: {error}")))?;
            self.started = true;
        }
        let result = apply_solver_action(
            &mut self.solver,
            action,
            action_index,
            &mut self.constraint_aliases,
            &mut self.public_constraint_ids,
        )
        .map_err(|failure| {
            diverged(format!(
                "the streamed run refused an action the main run accepted: {failure}"
            ))
        })?;
        if let (Some(result), Some(main_result)) = (result, main_result) {
            // The fixing events and their unit rows are an export of the
            // stored certificate, which this run does not collect; the rest
            // must agree.
            let without_events = |mut record: TraceRecord| {
                if let TraceRecord::ObserveSolve { events, .. } = &mut record {
                    events.clear();
                }
                record_json(&record)
            };
            let (got, want) = (
                without_events(observation(&self.solver, result)),
                without_events(observation(main, main_result)),
            );
            if got != want {
                return Err(diverged(format!(
                    "streaming the proof changed the solve: {got} where the main run saw {want}"
                )));
            }
            let expected = ExpectedConclusion::of(
                result == SolveResult::Infeasible,
                &self.solver.lower_bound(),
                model,
            );
            self.last_solve = Some((expected, action_index));
            self.solves += 1;
        }
        Ok(None)
    }

    /// End the stream and check its proof of the last solve; returns how
    /// many solves it covers.
    #[cfg(feature = "checker")]
    fn finish(&mut self, action_index: usize) -> Result<usize, ExecutionFailure> {
        let Some((expected, solve_index)) = self.last_solve.take() else {
            return Ok(0);
        };
        let summary = self.solver.finish_proof().map_err(|error| {
            ExecutionFailure::new(
                action_index,
                proof_error_kind(&error),
                format!("streamed proof of the solve at action {solve_index}: {error}"),
            )
        })?;
        let pbp = self.pbp.0.borrow();
        match verify_proof(&self.opb, &pbp, &summary, &expected) {
            ProofCheck::Verified { .. } => Ok(self.solves),
            ProofCheck::Rejected { output } => Err(ExecutionFailure::new(
                action_index,
                "StreamedProofRejected",
                format!("streamed proof of the solve at action {solve_index}: {output}"),
            )),
        }
    }

    /// Without the linked checker no stream is run ([`ExecuteConfig::proof`]
    /// is false).
    #[cfg(not(feature = "checker"))]
    fn finish(&mut self, _action_index: usize) -> Result<usize, ExecutionFailure> {
        Ok(0)
    }
}

/// Run the solver with panics captured, so an assertion failure or arithmetic
/// overflow is classified and shrunk like any other failure instead of ending
/// the campaign. The panic location is part of the message, and therefore of
/// the deduplication fingerprint.
pub(crate) fn catch_panics<T>(body: impl FnOnce() -> T) -> Result<T, ExecutionFailure> {
    thread_local! {
        static LAST_PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    LAST_PANIC.with(|last| last.borrow_mut().take());
    let previous = panic::take_hook();
    panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map_or_else(|| "unknown location".to_owned(), ToString::to_string);
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| (*text).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".to_owned());
        LAST_PANIC.with(|last| *last.borrow_mut() = Some(format!("{message} at {location}")));
    }));
    let outcome = panic::catch_unwind(AssertUnwindSafe(body));
    panic::set_hook(previous);

    outcome.map_err(|_| {
        let message = LAST_PANIC
            .with(|last| last.borrow_mut().take())
            .unwrap_or_else(|| "panic".to_owned());
        ExecutionFailure::new(0, "Crash", message)
    })
}

/// Run the oracles that apply to one completed solve, other than the proof of
/// the bound: the caller adds that, from [`check_proof`], to the checkpoint
/// this returns.
fn check_solve(
    solver: &Solver,
    model: &ModelState,
    public_constraint_ids: &[ConstraintId],
    action_index: usize,
    result: SolveResult,
) -> Result<SolveCheckpoint, ExecutionFailure> {
    // The oracles below stand or fall on the program having planted a point the
    // search is still allowed to reach: a witness that satisfies the model and
    // beats the cutoff. A trace recorded from a real client plants none, and a
    // cutoff a program *justifies* excludes the witness that justified it — in
    // both cases the proof is the oracle instead, and for the justified cutoff
    // it is one that rests on nothing.
    if let Some(objective) = model.witness_objective() {
        // Under a cutoff the witness is also the program's claim that the
        // cutoff leaves something to find, so losing it is a finding of its own
        // rather than an oracle quietly switching off.
        if model.upper_bound.is_some() && !model.witness_is_feasible() {
            return Err(ExecutionFailure::new(
                action_index,
                "InvalidWitness",
                "the planted witness no longer satisfies the model",
            ));
        }
        if model.witness_is_feasible() && model.upper_bound.is_none_or(|cutoff| objective < cutoff)
        {
            if result == SolveResult::Infeasible {
                return Err(ExecutionFailure::new(
                    action_index,
                    "FalseInfeasible",
                    "solver rejected the planted feasible assignment",
                ));
            }
            let claimed = ceil_rational(&solver.lower_bound());
            let witness = BigInt::from(objective);
            if claimed > witness {
                return Err(ExecutionFailure::new(
                    action_index,
                    "BoundExceedsWitness",
                    format!("ceil(lower bound)={claimed}, witness objective={witness}"),
                ));
            }
        }
    }

    let exact_lp_bound = if model.pure_lp && result != SolveResult::Infeasible {
        Some(
            validate_pure_lp_dual(solver, model, public_constraint_ids).map_err(|error| {
                ExecutionFailure::new(action_index, "InvalidLpDual", error.to_string())
            })?,
        )
    } else {
        None
    };
    Ok(SolveCheckpoint {
        result: result.into(),
        lower_bound: solver.lower_bound(),
        exact_lp_bound,
        proof: None,
    })
}

/// Emit and check the proof of the bound a solve reported. `action_index` is
/// that solve, the state the proof describes.
#[cfg(feature = "checker")]
fn check_proof(
    solver: &Solver,
    expected: &ExpectedConclusion,
    action_index: usize,
) -> Result<Option<ProofCheck>, ExecutionFailure> {
    let mut opb = Vec::new();
    let mut pbp = Vec::new();
    let summary = solver.write_prooflog(&mut opb, &mut pbp).map_err(|error| {
        ExecutionFailure::new(action_index, proof_error_kind(&error), error.to_string())
    })?;
    let proof = verify_proof(&opb, &pbp, &summary, expected);
    match &proof {
        ProofCheck::Verified { .. } => Ok(Some(proof)),
        ProofCheck::Rejected { output } => Err(ExecutionFailure::new(
            action_index,
            "ProofRejected",
            output.clone(),
        )),
    }
}

/// Without the linked checker there is nothing to certify with, and
/// [`ExecuteConfig::proof`] is false, so this is never reached.
#[cfg(not(feature = "checker"))]
fn check_proof(
    _solver: &Solver,
    _expected: &ExpectedConclusion,
    _action_index: usize,
) -> Result<Option<ProofCheck>, ExecutionFailure> {
    Ok(None)
}

/// Classify a consistent (mirror-and-solver-agree) or intentionally-stricter
/// mirror rejection. These are never solver bugs, so they get a non-finding
/// kind the minimizer will not shrink: a `MalformedTrace` for a format problem,
/// an `OffContract` for anything else (a mirrored precondition both sides
/// rejected, or a harness-only guard).
fn reject_failure(action_index: usize, error: &ModelError) -> ExecutionFailure {
    let kind = match error.kind() {
        RejectKind::Malformed => "MalformedTrace",
        RejectKind::Mirror | RejectKind::HarnessOnly => "OffContract",
    };
    ExecutionFailure::new(action_index, kind, error.to_string())
}

fn apply_solver_action(
    solver: &mut Solver,
    action: &TraceRecord,
    action_index: usize,
    constraint_aliases: &mut HashMap<String, ConstraintId>,
    public_constraint_ids: &mut Vec<ConstraintId>,
) -> Result<Option<SolveResult>, ExecutionFailure> {
    // A `MisuseError` from the solver is an API-misuse rejection, distinct from a
    // malformed trace: it means the solver reported a violated precondition. The
    // oracle in `run_actions` cross-checks it against the `ModelState` mirror.
    let misuse = |error: vac_lp::solver::MisuseError| {
        ExecutionFailure::new(action_index, "ApiMisuse", error.to_string())
    };
    match action {
        TraceRecord::AddVariable {
            objective, result, ..
        } => {
            let actual = solver.add_variable(*objective).map_err(misuse)?.0;
            expect_id(action_index, "variable", actual, *result)?;
        }
        TraceRecord::AddConstraint {
            terms,
            rhs,
            equality,
            result,
            alias,
        } => {
            let terms = numeric_terms(terms, action_index)?;
            let actual = solver
                .add_constraint(&terms, *rhs, *equality)
                .map_err(misuse)?;
            if let Some(result) = result {
                expect_id(action_index, "constraint", actual.0, *result)?;
            }
            if let Some(alias) = alias
                && constraint_aliases.insert(alias.clone(), actual).is_some()
            {
                return Err(ExecutionFailure::new(
                    action_index,
                    "MalformedTrace",
                    "duplicate constraint alias",
                ));
            }
            public_constraint_ids.push(actual);
        }
        TraceRecord::ModifyConstraint {
            constraint,
            terms,
            rhs,
            equality,
        } => {
            let constraint = resolve_constraint(constraint, action_index, constraint_aliases)?;
            let terms = numeric_terms(terms, action_index)?;
            solver
                .modify_constraint(constraint, &terms, *rhs, *equality)
                .map_err(misuse)?;
        }
        TraceRecord::DecomposeSlack {
            constraint,
            n,
            order_vars,
            excess_vars,
            ..
        } => {
            let constraint = resolve_constraint(constraint, action_index, constraint_aliases)?;
            let (order, excess) = solver.decompose_slack(constraint, *n).map_err(misuse)?;
            let order: Vec<_> = order.into_iter().map(|var| var.0).collect();
            let excess: Vec<_> = excess.into_iter().map(|var| var.0).collect();
            if &order != order_vars || &excess != excess_vars {
                return Err(ExecutionFailure::new(
                    action_index,
                    "IdMismatch",
                    "decomposition returned unexpected variable IDs",
                ));
            }
        }
        TraceRecord::DeclareTableGroup { positions } => {
            let positions = positions
                .iter()
                .map(|rows| {
                    rows.iter()
                        .map(|row| resolve_constraint(row, action_index, constraint_aliases))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            solver.declare_table_group(&positions).map_err(misuse)?;
        }
        TraceRecord::SetUpperBound { value, incumbent } => {
            let bound = parse_rational(value, action_index)?;
            match incumbent {
                None => solver.try_set_upper_bound(bound).map_err(misuse)?,
                Some(incumbent) => {
                    let incumbent: Vec<VarId> = incumbent.iter().copied().map(VarId).collect();
                    solver
                        .try_set_upper_bound_with_incumbent(bound, &incumbent)
                        .map_err(misuse)?;
                }
            }
        }
        TraceRecord::SetVerifyDualEachIteration { enabled } => {
            solver.set_verify_dual_each_iteration(*enabled);
        }
        TraceRecord::SetPureLp { enabled } => solver.set_pure_lp(*enabled),
        TraceRecord::SetFoldMin { value } => solver.set_fold_min(*value),
        TraceRecord::SetTolerance { value } => {
            solver.set_tolerance(parse_rational(value, action_index)?);
        }
        TraceRecord::SetThetaDivisor { value } => solver.set_theta_divisor(*value),
        TraceRecord::SetKnapsackPropagation { enabled } => {
            solver.set_knapsack_propagation(*enabled);
        }
        TraceRecord::SetRestart {
            enabled,
            min_gain,
            budget_percent,
            max_ratio,
        } => solver.set_restart(match enabled {
            true => Some(RestartOptions {
                min_gain: min_gain
                    .as_deref()
                    .map(|g| parse_rational(g, action_index))
                    .transpose()?,
                budget_percent: *budget_percent,
                max_ratio: *max_ratio,
            }),
            false => None,
        }),
        TraceRecord::SetCollectCertificate { enabled } => {
            solver.set_collect_certificate(*enabled);
        }
        TraceRecord::Solve => {
            return Ok(Some(solver.solve()));
        }
        TraceRecord::Header { .. } | TraceRecord::ObserveSolve { .. } => {
            return Err(ExecutionFailure::new(
                action_index,
                "MalformedTrace",
                "unexpected record in action stream",
            ));
        }
    }
    Ok(None)
}

/// Check what a captured trace recorded at a solve against what this run saw.
///
/// This is the `ReplayMismatch` oracle: the same actions, under the same
/// binary, must reach the same place. It is the strongest oracle a client
/// capture carries, since the harness has no witness for a trace it did not
/// generate — but it is an oracle about *this* binary. VAC's fixpoint is not
/// unique, so a solver change moves the trajectory and lands on a different
/// fixpoint; a trace recorded by another build reports a mismatch here that
/// says only that, and is settled by re-capturing.
///
/// Ticks are deliberately not compared. They are a work proxy stable only
/// within one binary, which is exactly where `check_determinism` compares
/// them; requiring them of a capture would make every recompile a finding.
fn check_observation(
    expected: &TraceRecord,
    observed: &TraceRecord,
    action_index: usize,
) -> Result<(), ExecutionFailure> {
    let (
        TraceRecord::ObserveSolve {
            result: want_result,
            lower_bound: want_bound,
            fixed: want_fixed,
            events: want_events,
            ..
        },
        TraceRecord::ObserveSolve {
            result,
            lower_bound,
            fixed,
            events,
            ..
        },
    ) = (expected, observed)
    else {
        return Err(ExecutionFailure::new(
            action_index,
            "MalformedTrace",
            "not an observation record",
        ));
    };
    let mismatch = |what: &str, want: String, got: String| {
        Err(ExecutionFailure::new(
            action_index,
            "ReplayMismatch",
            format!("{what} changed: got {got}, the trace recorded {want}"),
        ))
    };
    if result != want_result {
        return mismatch(
            "solve result",
            format!("{want_result:?}"),
            format!("{result:?}"),
        );
    }
    if lower_bound != want_bound {
        return mismatch("lower bound", want_bound.clone(), lower_bound.clone());
    }
    if fixed != want_fixed {
        return mismatch(
            "the fixings",
            format!("{} ({want_fixed:?})", want_fixed.len()),
            format!("{} ({fixed:?})", fixed.len()),
        );
    }
    if events != want_events {
        return mismatch(
            "the fixing events",
            format!("{} ({want_events:?})", want_events.len()),
            format!("{} ({events:?})", events.len()),
        );
    }
    Ok(())
}

fn observation(solver: &Solver, result: SolveResult) -> TraceRecord {
    TraceRecord::ObserveSolve {
        result: result.into(),
        lower_bound: rational_string(&solver.lower_bound()),
        fixed: solver
            .fixed_literals()
            .iter()
            .map(|&(var, value)| TraceFixing {
                var: IdRef::Id(var.0),
                value,
            })
            .collect(),
        events: solver
            .fixing_events()
            .iter()
            .map(|event| TraceFixingEvent {
                var: IdRef::Id(event.var.0),
                value: event.value,
                kind: event.kind.into(),
                group: event.group,
                unit_row: IdRef::Id(event.unit_row.0),
            })
            .collect(),
        // Ticks are a deterministic proxy for the work a solve did, so two runs
        // of one binary must agree on them. They are recorded for that
        // comparison, and are not expected to be stable across source changes.
        ticks: Some(solver.ticks_elapsed()),
    }
}

#[cfg(feature = "checker")]
fn proof_error_kind(error: &ProofLogError) -> &'static str {
    match error {
        ProofLogError::Emit(_) => "ProofEmissionFailed",
        ProofLogError::Infeasible => "InfeasibilityUncertified",
        ProofLogError::CertificateNotCollected => "CertificateNotCollected",
        ProofLogError::InvalidModel => "InvalidModel",
        ProofLogError::ModelEditedSinceSolve => "ModelEditedSinceSolve",
        ProofLogError::StreamAfterSolve => "StreamAfterSolve",
        ProofLogError::NoStream => "NoStream",
        ProofLogError::ModelEditedWhileStreaming => "ModelEditedWhileStreaming",
    }
}

fn numeric_terms(
    terms: &[vac_lp::api_trace::TraceTerm],
    action_index: usize,
) -> Result<Vec<(VarId, i64)>, ExecutionFailure> {
    terms
        .iter()
        .map(|term| {
            Ok((
                VarId(numeric_id(&term.var, action_index)?),
                term.coefficient,
            ))
        })
        .collect()
}

fn numeric_id(reference: &IdRef, action_index: usize) -> Result<u32, ExecutionFailure> {
    match reference {
        IdRef::Id(id) => Ok(*id),
        IdRef::Alias(_) => Err(ExecutionFailure::new(
            action_index,
            "MalformedTrace",
            "the initial executor accepts numeric IDs only",
        )),
    }
}

fn resolve_constraint(
    reference: &IdRef,
    action_index: usize,
    aliases: &HashMap<String, ConstraintId>,
) -> Result<ConstraintId, ExecutionFailure> {
    match reference {
        IdRef::Id(id) => Ok(ConstraintId(*id)),
        IdRef::Alias(alias) => aliases.get(alias).copied().ok_or_else(|| {
            ExecutionFailure::new(
                action_index,
                "MalformedTrace",
                format!("unknown constraint alias {alias:?}"),
            )
        }),
    }
}

fn expect_id(
    action_index: usize,
    kind: &str,
    actual: u32,
    expected: u32,
) -> Result<(), ExecutionFailure> {
    if actual == expected {
        Ok(())
    } else {
        Err(ExecutionFailure::new(
            action_index,
            "IdMismatch",
            format!("{kind}: got {actual}, expected {expected}"),
        ))
    }
}

fn parse_rational(value: &str, action_index: usize) -> Result<Rational, ExecutionFailure> {
    let (numerator, denominator) = value.split_once('/').unwrap_or((value, "1"));
    let numerator = numerator.parse::<i64>().map_err(|error| {
        ExecutionFailure::new(action_index, "MalformedTrace", error.to_string())
    })?;
    let denominator = denominator.parse::<i64>().map_err(|error| {
        ExecutionFailure::new(action_index, "MalformedTrace", error.to_string())
    })?;
    if denominator == 0 {
        return Err(ExecutionFailure::new(
            action_index,
            "MalformedTrace",
            "zero rational denominator",
        ));
    }
    Ok(Rational::new(numerator, denominator))
}

fn rational_string(value: &Rational) -> String {
    if *value.denom() == 1 {
        value.numer().to_string()
    } else {
        format!("{}/{}", value.numer(), value.denom())
    }
}

pub(crate) fn ceil_rational(value: &Rational) -> BigInt {
    let numerator = BigInt::from(*value.numer());
    let denominator = BigInt::from(*value.denom());
    let quotient = &numerator / &denominator;
    let remainder = &numerator % &denominator;
    if remainder > BigInt::from(0) {
        quotient + 1
    } else {
        quotient
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vac_lp::api_trace::{TraceRecord, TraceTerm};

    fn term(var: u32, coefficient: i64) -> TraceTerm {
        TraceTerm {
            var: IdRef::Id(var),
            coefficient,
        }
    }

    #[test]
    #[cfg(feature = "checker")]
    fn pure_lp_fractional_bound_is_validated_and_replayable() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::SetCollectCertificate { enabled: true });
        for result in 0..2 {
            program.push(TraceRecord::AddVariable {
                objective: 1,
                result,
                alias: None,
                witness: Some(false),
            });
        }
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 2), term(1, 2)],
            rhs: 1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        program.push(TraceRecord::SetPureLp { enabled: true });
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let report = execute(&program, trace.path(), &ExecuteConfig::new()).unwrap();
        assert_eq!(
            report.checkpoints[0].exact_lp_bound,
            Some(BigRational::new(BigInt::from(1), BigInt::from(2)))
        );
        vac_lp::api_trace::replay_file(trace.path()).unwrap();
    }

    #[test]
    #[cfg(feature = "checker")]
    fn pure_lp_decomposition_chain_is_reconstructed() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::SetCollectCertificate { enabled: true });
        for result in 0..2 {
            program.push(TraceRecord::AddVariable {
                objective: 1,
                result,
                alias: None,
                witness: Some(false),
            });
        }
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1), term(1, 1)],
            rhs: -1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        program.push(TraceRecord::DecomposeSlack {
            constraint: IdRef::Id(0),
            n: 3,
            order_vars: vec![2, 3, 4],
            excess_vars: vec![5, 6],
            order_aliases: Vec::new(),
            excess_aliases: Vec::new(),
        });
        program.push(TraceRecord::SetPureLp { enabled: true });
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let report = execute(&program, trace.path(), &ExecuteConfig::new()).unwrap();
        assert_eq!(
            report.checkpoints[0].exact_lp_bound,
            Some(BigRational::from_integer(BigInt::from(0)))
        );
        vac_lp::api_trace::replay_file(trace.path()).unwrap();
    }

    #[test]
    #[cfg(feature = "checker")]
    fn pure_lp_box_pinned_excess_dual_is_reconstructed() {
        // A slack decomposition whose excess variable is pinned at a box bound.
        // That variable's dual price sits on an internal box row, so its exported
        // reduced cost reads zero; the oracle must take the chain multiplier from
        // `decomposition_chain_multipliers` instead, or the reconstructed dual
        // falls short of the reported bound and reports a spurious mismatch.
        let fixture = Path::new("../../instances/incremental-fixtures")
            .join("pure-lp-decomposition-box-pinned-excess.ndjson");
        let program = ApiProgram::read(&fixture).unwrap();
        let trace = tempfile::NamedTempFile::new().unwrap();
        let report = execute(&program, trace.path(), &ExecuteConfig::new()).unwrap();
        assert!(
            report.checkpoints[0].exact_lp_bound.is_some(),
            "the pure-LP dual validated"
        );
        assert!(
            report.checkpoints[0].proof.is_some(),
            "the reconstructed bound is certified"
        );
        vac_lp::api_trace::replay_file(trace.path()).unwrap();
    }

    #[test]
    #[cfg(feature = "checker")]
    fn a_tolerated_failure_is_recorded_and_the_run_completes() {
        // A solve that never turned certificate collection on cannot have its
        // bound certified, so the proof check fails by construction rather than
        // through a defect. Tolerating that classification records the failure
        // and lets `execute` return `Ok` instead of aborting the run at the first
        // failing oracle. No checker process runs: emission fails before it.
        let mut program = ApiProgram::empty(500);
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let config = ExecuteConfig::new().tolerating(["CertificateNotCollected".to_owned()]);
        let report = execute(&program, trace.path(), &config).unwrap();
        assert_eq!(report.tolerated.len(), 1, "the failed check was recorded");
        assert_eq!(report.tolerated[0].kind, "CertificateNotCollected");
        assert_eq!(report.proofs(), 0, "no verified proof survives the failure");
        vac_lp::api_trace::replay_file(trace.path()).unwrap();
    }

    /// The determinism oracle compares what the solver reported, including the
    /// ticks each solve consumed, so it needs a program that actually solves.
    #[test]
    fn a_generated_program_replays_identically() {
        let config = ExecuteConfig::new();
        for seed in [2, 3, 4, 5, 6] {
            let program = crate::generate(seed, crate::GenerateConfig::default());
            check_determinism(&program, &config)
                .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        }
    }

    /// The oracle has to be able to see a difference, or it proves nothing. A
    /// hand-built pair of observations stands in for a solver that reported
    /// different ticks for the same work.
    #[test]
    fn differing_ticks_are_nondeterminism() {
        let observation = |ticks| TraceRecord::ObserveSolve {
            result: TraceSolveResult::VacConsistent,
            lower_bound: "0".to_owned(),
            fixed: Vec::new(),
            events: Vec::new(),
            ticks: Some(ticks),
        };
        assert_ne!(record_json(&observation(17)), record_json(&observation(18)));
    }

    /// Two solves with nothing in between see the same model from the same
    /// retained state, so the bound cannot fall between them.
    #[test]
    fn a_repeated_solve_may_not_lose_bound() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(false),
        });
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: None,
            alias: Some("c0".to_owned()),
        });
        program.push(TraceRecord::Solve);
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let config = ExecuteConfig::new().tolerating(["CertificateNotCollected".to_owned()]);
        let report = execute(&program, trace.path(), &config).unwrap();
        assert_eq!(report.checkpoints.len(), 2);
        assert!(report.checkpoints[1].lower_bound >= report.checkpoints[0].lower_bound);
    }

    #[test]
    fn fingerprint_folds_variable_specific_detail() {
        let first = ExecutionFailure::new(3, "ProofEmissionFailed", "crisp var x1 lacks a unit");
        let second = ExecutionFailure::new(9, "ProofEmissionFailed", "crisp var x27 lacks a unit");
        assert_eq!(first.fingerprint(), second.fingerprint());
        let other = ExecutionFailure::new(3, "ProofRejected", "crisp var x1 lacks a unit");
        assert_ne!(first.fingerprint(), other.fingerprint());
    }

    /// The solves a failing program *did* complete are the readable part of it,
    /// so they have to survive the failure that discarded the report.
    #[test]
    fn completed_trace_keeps_what_a_failing_program_observed() {
        let mut program = ApiProgram::empty(500);
        program.push(TraceRecord::AddVariable {
            objective: 1,
            result: 0,
            alias: None,
            witness: Some(false),
        });
        program.push(TraceRecord::Solve);
        // A modify of a constraint that was never added: both the mirror and the
        // solver reject it, so execution stops here, one solve in.
        program.push(TraceRecord::ModifyConstraint {
            constraint: IdRef::Id(7),
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
        });
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let config = ExecuteConfig::new();
        assert!(execute(&program, trace.path(), &config).is_err());

        let completed = completed_trace(&program, &config);
        let observations = completed
            .records()
            .iter()
            .filter(|record| matches!(record, TraceRecord::ObserveSolve { .. }))
            .count();
        assert_eq!(observations, 1, "the solve before the rejection is kept");
        assert!(
            !completed
                .records()
                .iter()
                .any(|record| matches!(record, TraceRecord::ModifyConstraint { .. })),
            "the action that failed is not reported as having run"
        );
    }

    /// A trace that carries observations is an input program: the observations
    /// are checked against what this run sees rather than refused. This is what
    /// makes a client-recorded capture runnable, observations and all.
    #[test]
    fn a_trace_with_observations_replays_and_is_checked() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(true),
        });
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        program.push(TraceRecord::Solve);

        let config = ExecuteConfig::new().without_proof();
        let observed = completed_trace(&program, &config);
        assert!(
            observed
                .records()
                .iter()
                .any(|record| matches!(record, TraceRecord::ObserveSolve { .. })),
            "the run recorded what it saw"
        );

        let trace = tempfile::NamedTempFile::new().unwrap();
        let report = execute(&observed, trace.path(), &config).expect("its own observation holds");
        assert_eq!(report.checkpoints.len(), 1);

        // And the completed trace of that run is the same program again: this
        // run's observation replaces the input's rather than being appended.
        assert_eq!(
            completed_trace(&observed, &config).records().len(),
            observed.records().len()
        );
    }

    /// An observation the run does not reproduce is the `ReplayMismatch` oracle,
    /// the one a capture brings that the harness cannot supply for itself.
    #[test]
    fn a_wrong_observation_is_a_replay_mismatch() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(true),
        });
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        program.push(TraceRecord::Solve);

        let config = ExecuteConfig::new().without_proof();
        let observed = completed_trace(&program, &config);
        let mut records = observed.records().to_vec();
        let Some(TraceRecord::ObserveSolve { lower_bound, .. }) = records
            .iter_mut()
            .find(|record| matches!(record, TraceRecord::ObserveSolve { .. }))
        else {
            panic!("the run recorded what it saw");
        };
        *lower_bound = "7".to_owned();
        let doctored = ApiProgram::from_records(records).unwrap();

        let trace = tempfile::NamedTempFile::new().unwrap();
        let failure = execute(&doctored, trace.path(), &config).expect_err("the bound is not 7");
        assert_eq!(failure.kind, "ReplayMismatch");
        assert!(
            failure.message.contains("lower bound changed"),
            "{}",
            failure.message
        );
    }

    /// An observation with no solve to describe is a malformed input, not a
    /// finding: nothing about the solver is in question.
    #[test]
    fn an_observation_without_a_solve_is_malformed() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(true),
        });
        program.push(TraceRecord::ObserveSolve {
            result: vac_lp::api_trace::TraceSolveResult::VacConsistent,
            lower_bound: "0".to_owned(),
            fixed: Vec::new(),
            events: Vec::new(),
            ticks: None,
        });
        program.push(TraceRecord::Solve);

        let trace = tempfile::NamedTempFile::new().unwrap();
        let failure = execute(
            &program,
            trace.path(),
            &ExecuteConfig::new().without_proof(),
        )
        .expect_err("the observation describes nothing");
        assert_eq!(failure.kind, "MalformedTrace");
        assert!(!is_finding(failure.kind), "a bad input is not a finding");
    }

    /// An observation describes the solve immediately before it. Separated from
    /// that solve by another action it describes nothing, even when what it
    /// records happens to match the earlier solve.
    #[test]
    fn an_observation_after_another_action_is_malformed() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(true),
        });
        program.push(TraceRecord::Solve);

        let config = ExecuteConfig::new().without_proof();
        let mut records = completed_trace(&program, &config).records().to_vec();
        let at = records
            .iter()
            .position(|record| matches!(record, TraceRecord::ObserveSolve { .. }))
            .expect("the run recorded what it saw");
        records.insert(
            at,
            TraceRecord::AddVariable {
                objective: 1,
                result: 1,
                alias: None,
                witness: Some(false),
            },
        );
        let displaced = ApiProgram::from_records(records).unwrap();

        let trace = tempfile::NamedTempFile::new().unwrap();
        let failure = execute(&displaced, trace.path(), &config)
            .expect_err("the observation no longer follows its solve");
        assert_eq!(failure.kind, "MalformedTrace");
    }

    /// The observations sibling is written as an indented document, which is the
    /// other form `api_trace` loads. If it did not replay, it would be a file
    /// nothing could read back.
    #[test]
    fn a_written_json_document_replays() {
        let mut program = ApiProgram::empty(u64::MAX);
        program.push(TraceRecord::AddVariable {
            objective: 3,
            result: 0,
            alias: None,
            witness: Some(false),
        });
        program.push(TraceRecord::AddConstraint {
            terms: vec![term(0, 1)],
            rhs: 1,
            equality: false,
            result: Some(0),
            alias: None,
        });
        program.push(TraceRecord::Solve);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observed.json");
        let completed = completed_trace(&program, &ExecuteConfig::new());
        assert!(
            completed
                .records()
                .iter()
                .any(|record| matches!(record, TraceRecord::ObserveSolve { .. }))
        );
        completed.write_json(&path).unwrap();
        vac_lp::api_trace::replay_file(&path).unwrap();

        // The harness reads it back too, so `--replay`, `--seed-trace` and
        // `--minimize` accept the document form, and it runs as the same program.
        let read = ApiProgram::read(&path).expect("the harness reads its own document");
        assert_eq!(
            format!("{:?}", read.records()),
            format!("{:?}", completed.records())
        );
        let trace = tempfile::NamedTempFile::new().unwrap();
        execute(&read, trace.path(), &ExecuteConfig::new().without_proof())
            .expect("its observations hold");
    }

    #[test]
    #[cfg(feature = "checker")]
    fn deterministic_campaign_smoke() {
        for seed in [2, 3, 4] {
            let program = crate::generate(
                seed,
                crate::GenerateConfig {
                    max_actions: 16,
                    ..crate::GenerateConfig::default()
                },
            );
            let trace = tempfile::NamedTempFile::new().unwrap();
            let report = execute(&program, trace.path(), &ExecuteConfig::new()).unwrap();
            assert!(!report.checkpoints.is_empty());
            assert_eq!(
                report.proofs(),
                report.checkpoints.len(),
                "every solve the program ran is certified"
            );
            assert!(
                report.streamed_solves > 0,
                "the streamed proof certified the first solve"
            );
            vac_lp::api_trace::replay_file(trace.path()).unwrap();
        }
    }

    /// The body of `fuzz/fuzz_targets/api_program.rs`, on inputs a fuzzer would
    /// reach in its first seconds. The target itself is built by cargo-fuzz on
    /// nightly and never runs in ordinary CI, so what it does is exercised here
    /// instead: decode arbitrary bytes, run them in memory, and report only what
    /// `is_finding` calls a finding.
    #[test]
    fn the_coverage_guided_target_runs_what_it_decodes() {
        let config = ExecuteConfig::new().without_proof();
        let generate = crate::GenerateConfig {
            max_actions: 16,
            ..crate::GenerateConfig::default()
        };
        let mut solved = 0;
        for length in [0usize, 1, 3, 9, 27, 81, 243] {
            let bytes: Vec<u8> = (0..length).map(|index| (index * 89 % 256) as u8).collect();
            let program = crate::generate_from_bytes(&bytes, generate);
            match execute_in_memory(&program, &config) {
                Ok(report) => solved += report.checkpoints.len(),
                Err(failure) => assert!(!is_finding(failure.kind), "{failure}"),
            }
        }
        assert!(solved > 0, "no decoded program reached a solve");
    }
}
