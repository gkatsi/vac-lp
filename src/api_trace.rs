//! Recording and replay of incremental solver API calls.
//!
//! Live traces use newline-delimited JSON so every completed call is durable.
//! Replay also accepts a formatted JSON array or `{ "records": [...] }` document,
//! which is more convenient for checked-in regression fixtures.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::lp_parser::{detect_input_format, parse_cli_input, read_lp_file};
use crate::model::{ConstraintId, VarId};
use crate::rational::Rational;
use crate::solver::{FixingKind, SolveResult, Solver};
use crate::vac::RestartOptions;

pub const FORMAT_NAME: &str = "vac-lp-api-trace";
pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceSetup {
    Empty {
        budget: u64,
    },
    Load {
        budget: u64,
        path: String,
        clamp: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IdRef {
    Id(u32),
    Alias(String),
}

impl From<VarId> for IdRef {
    fn from(value: VarId) -> Self {
        Self::Id(value.0)
    }
}

impl From<ConstraintId> for IdRef {
    fn from(value: ConstraintId) -> Self {
        Self::Id(value.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceTerm {
    pub var: IdRef,
    pub coefficient: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceFixing {
    pub var: IdRef,
    pub value: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceFixingEvent {
    pub var: IdRef,
    pub value: bool,
    pub kind: TraceFixingKind,
    pub group: Option<u32>,
    pub unit_row: IdRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceFixingKind {
    BoundConsistency,
    ReducedCost,
}

impl From<FixingKind> for TraceFixingKind {
    fn from(value: FixingKind) -> Self {
        match value {
            FixingKind::BoundConsistency => Self::BoundConsistency,
            FixingKind::ReducedCost => Self::ReducedCost,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceSolveResult {
    VacConsistent,
    Infeasible,
    BudgetExhausted,
    InvalidModel,
}

impl From<SolveResult> for TraceSolveResult {
    fn from(value: SolveResult) -> Self {
        match value {
            SolveResult::VACConsistent => Self::VacConsistent,
            SolveResult::Infeasible => Self::Infeasible,
            SolveResult::BudgetExhausted => Self::BudgetExhausted,
            SolveResult::InvalidModel => Self::InvalidModel,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum TraceRecord {
    Header {
        format: String,
        version: u32,
        setup: TraceSetup,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        variable_aliases: BTreeMap<String, u32>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        constraint_aliases: BTreeMap<String, u32>,
    },
    AddVariable {
        objective: i64,
        result: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
        /// This variable's value in the assignment a *generated* trace plants to
        /// keep its model satisfiable and to check reported bounds against.
        /// Absent from any trace a `Solver` recorded, which is how a reader
        /// tells a trace that carries a witness from one that does not; replay
        /// ignores it either way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        witness: Option<bool>,
    },
    AddConstraint {
        terms: Vec<TraceTerm>,
        rhs: i64,
        equality: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
    },
    ModifyConstraint {
        constraint: IdRef,
        terms: Vec<TraceTerm>,
        rhs: i64,
        equality: bool,
    },
    DecomposeSlack {
        constraint: IdRef,
        n: u32,
        order_vars: Vec<u32>,
        excess_vars: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order_aliases: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        excess_aliases: Vec<String>,
    },
    /// A table declaration: the marginalization rows of each scope position.
    DeclareTableGroup {
        positions: Vec<Vec<IdRef>>,
    },
    SetUpperBound {
        value: String,
        /// The solution that justifies the bound: the variables it assigns 1,
        /// everything else 0. Absent when the caller supplied no solution, in
        /// which case the proof asserts the bound as an unchecked axiom rather
        /// than deriving it from a logged solution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incumbent: Option<Vec<u32>>,
    },
    SetVerifyDualEachIteration {
        enabled: bool,
    },
    SetPureLp {
        enabled: bool,
    },
    SetFoldMin {
        value: usize,
    },
    /// Convergence tolerance, as a rational string (`"1/1048576"`).
    SetTolerance {
        value: String,
    },
    /// Factor theta falls by between levels.
    SetThetaDivisor {
        value: i64,
    },
    /// Whether the knapsack step of propagation runs (off by default).
    SetKnapsackPropagation {
        enabled: bool,
    },
    /// Restart policy of the theta schedule. With `enabled` false the other
    /// fields are ignored; `min_gain` is a rational string, absent for the
    /// convergence tolerance; `max_ratio` is absent for no cap.
    SetRestart {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_gain: Option<String>,
        budget_percent: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_ratio: Option<u32>,
    },
    SetCollectCertificate {
        enabled: bool,
    },
    Solve,
    ObserveSolve {
        result: TraceSolveResult,
        lower_bound: String,
        fixed: Vec<TraceFixing>,
        events: Vec<TraceFixingEvent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticks: Option<u64>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct TraceDocument {
    records: Vec<TraceRecord>,
}

/// Incremental NDJSON writer owned by a solver while API tracing is enabled.
pub(crate) struct ApiTraceWriter {
    output: BufWriter<File>,
    error: Option<String>,
}

impl ApiTraceWriter {
    pub(crate) fn create(path: impl AsRef<Path>, setup: TraceSetup) -> io::Result<Self> {
        let mut writer = Self {
            output: BufWriter::new(File::create(path)?),
            error: None,
        };
        writer.record(&TraceRecord::Header {
            format: FORMAT_NAME.to_string(),
            version: FORMAT_VERSION,
            setup,
            variable_aliases: BTreeMap::new(),
            constraint_aliases: BTreeMap::new(),
        });
        writer.check_error()?;
        Ok(writer)
    }

    pub(crate) fn record(&mut self, record: &TraceRecord) {
        if self.error.is_some() {
            return;
        }
        let result = serde_json::to_writer(&mut self.output, record)
            .map_err(io::Error::other)
            .and_then(|()| self.output.write_all(b"\n"))
            .and_then(|()| self.output.flush());
        if let Err(error) = result {
            self.error = Some(error.to_string());
        }
    }

    pub(crate) fn finish(mut self) -> io::Result<()> {
        if self.error.is_none()
            && let Err(error) = self.output.flush()
        {
            self.error = Some(error.to_string());
        }
        self.check_error()
    }

    fn check_error(&self) -> io::Result<()> {
        match &self.error {
            Some(error) => Err(io::Error::other(error.clone())),
            None => Ok(()),
        }
    }
}

#[derive(Debug)]
pub struct ReplayError {
    message: String,
}

impl ReplayError {
    fn new(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReplayError {}

impl From<io::Error> for ReplayError {
    fn from(value: io::Error) -> Self {
        Self::new(value.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplaySummary {
    pub operations: usize,
    pub solves: usize,
}

/// Replay a live NDJSON trace or a formatted JSON trace document.
pub fn replay_file(path: impl AsRef<Path>) -> Result<ReplaySummary, ReplayError> {
    let path = path.as_ref();
    let input = std::fs::read_to_string(path)?;
    let records = parse_records(&input)?;
    replay_records(path, &records)
}

/// Parse a trace in any of the forms a trace is written in: a JSON array of
/// records, a JSON document `{"records": [...]}` (the formatted form), or NDJSON
/// with one record per line (the live form).
pub fn parse_records(input: &str) -> Result<Vec<TraceRecord>, ReplayError> {
    if let Ok(records) = serde_json::from_str::<Vec<TraceRecord>>(input) {
        return Ok(records);
    }
    if let Ok(document) = serde_json::from_str::<TraceDocument>(input) {
        return Ok(document.records);
    }
    input
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line_index, line)| {
            serde_json::from_str(line)
                .map_err(|error| ReplayError::new(format!("line {}: {error}", line_index + 1)))
        })
        .collect()
}

fn replay_records(
    trace_path: &Path,
    records: &[TraceRecord],
) -> Result<ReplaySummary, ReplayError> {
    let Some(TraceRecord::Header {
        format,
        version,
        setup,
        variable_aliases,
        constraint_aliases,
    }) = records.first()
    else {
        return Err(ReplayError::new("trace must begin with a header record"));
    };
    if format != FORMAT_NAME {
        return Err(ReplayError::new(format!(
            "unsupported trace format {format:?}"
        )));
    }
    if *version != FORMAT_VERSION {
        return Err(ReplayError::new(format!(
            "unsupported API trace version {version}; expected {FORMAT_VERSION}"
        )));
    }

    let mut solver = solver_from_setup(trace_path, setup)?;
    let mut vars: HashMap<_, _> = variable_aliases
        .iter()
        .map(|(alias, &id)| (alias.clone(), VarId(id)))
        .collect();
    let mut constraints: HashMap<_, _> = constraint_aliases
        .iter()
        .map(|(alias, &id)| (alias.clone(), ConstraintId(id)))
        .collect();
    let mut solves = 0;
    let mut last_solve = None;
    for (index, record) in records.iter().enumerate().skip(1) {
        let result = replay_record(
            record,
            &mut solver,
            &mut vars,
            &mut constraints,
            &mut last_solve,
        );
        if matches!(record, TraceRecord::Solve) {
            solves += 1;
        }
        result.map_err(|error| ReplayError::new(format!("record {index}: {error}")))?;
    }
    Ok(ReplaySummary {
        operations: records.len().saturating_sub(1),
        solves,
    })
}

fn solver_from_setup(trace_path: &Path, setup: &TraceSetup) -> Result<Solver, ReplayError> {
    match setup {
        TraceSetup::Empty { budget } => Ok(Solver::with_budget(*budget)),
        TraceSetup::Load {
            budget,
            path,
            clamp,
        } => {
            let source = PathBuf::from(path);
            let source = if source.is_absolute() {
                source
            } else {
                trace_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(source)
            };
            let content = read_lp_file(&source)?;
            let (model, _) = parse_cli_input(&content, detect_input_format(&source), *clamp)
                .map_err(|error| ReplayError::new(error.to_string()))?;
            Ok(Solver::from_model_with_budget(model, *budget))
        }
    }
}

fn replay_record(
    record: &TraceRecord,
    solver: &mut Solver,
    vars: &mut HashMap<String, VarId>,
    constraints: &mut HashMap<String, ConstraintId>,
    last_solve: &mut Option<SolveResult>,
) -> Result<(), ReplayError> {
    match record {
        TraceRecord::Header { .. } => return Err(ReplayError::new("unexpected second header")),
        TraceRecord::AddVariable {
            objective,
            result,
            alias,
            ..
        } => {
            let actual = solver.add_variable(*objective).map_err(ReplayError::new)?;
            expect_id("variable", actual.0, *result)?;
            insert_alias(vars, alias, actual)?;
        }
        TraceRecord::AddConstraint {
            terms,
            rhs,
            equality,
            result,
            alias,
        } => {
            let terms = resolve_terms(terms, vars)?;
            let actual = solver
                .add_constraint(&terms, *rhs, *equality)
                .map_err(ReplayError::new)?;
            if let Some(result) = result {
                expect_id("constraint", actual.0, *result)?;
            }
            insert_alias(constraints, alias, actual)?;
        }
        TraceRecord::ModifyConstraint {
            constraint,
            terms,
            rhs,
            equality,
        } => {
            let constraint = resolve_constraint(constraint, constraints)?;
            let terms = resolve_terms(terms, vars)?;
            solver
                .modify_constraint(constraint, &terms, *rhs, *equality)
                .map_err(ReplayError::new)?;
        }
        TraceRecord::DecomposeSlack {
            constraint,
            n,
            order_vars,
            excess_vars,
            order_aliases,
            excess_aliases,
        } => {
            let constraint = resolve_constraint(constraint, constraints)?;
            let (actual_order, actual_excess) = solver
                .decompose_slack(constraint, *n)
                .map_err(ReplayError::new)?;
            expect_ids("order variables", &actual_order, order_vars)?;
            expect_ids("excess variables", &actual_excess, excess_vars)?;
            insert_aliases(vars, order_aliases, &actual_order)?;
            insert_aliases(vars, excess_aliases, &actual_excess)?;
        }
        TraceRecord::DeclareTableGroup { positions } => {
            let positions = positions
                .iter()
                .map(|rows| {
                    rows.iter()
                        .map(|row| resolve_constraint(row, constraints))
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()?;
            solver
                .declare_table_group(&positions)
                .map_err(ReplayError::new)?;
        }
        TraceRecord::SetUpperBound { value, incumbent } => {
            let bound = parse_rational(value)?;
            match incumbent {
                None => solver
                    .try_set_upper_bound(bound)
                    .map_err(ReplayError::new)?,
                Some(incumbent) => {
                    let incumbent: Vec<VarId> = incumbent.iter().copied().map(VarId).collect();
                    solver
                        .try_set_upper_bound_with_incumbent(bound, &incumbent)
                        .map_err(ReplayError::new)?;
                }
            }
        }
        TraceRecord::SetVerifyDualEachIteration { enabled } => {
            solver.set_verify_dual_each_iteration(*enabled);
        }
        TraceRecord::SetPureLp { enabled } => solver.set_pure_lp(*enabled),
        TraceRecord::SetFoldMin { value } => solver.set_fold_min(*value),
        TraceRecord::SetTolerance { value } => solver.set_tolerance(parse_rational(value)?),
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
                min_gain: min_gain.as_deref().map(parse_rational).transpose()?,
                budget_percent: *budget_percent,
                max_ratio: *max_ratio,
            }),
            false => None,
        }),
        TraceRecord::SetCollectCertificate { enabled } => {
            solver.set_collect_certificate(*enabled);
        }
        TraceRecord::Solve => {
            *last_solve = Some(solver.solve());
        }
        TraceRecord::ObserveSolve {
            result,
            lower_bound,
            fixed,
            events,
            ticks,
        } => {
            let actual_result = last_solve
                .take()
                .ok_or_else(|| ReplayError::new("solve observation without a preceding solve"))?;
            if TraceSolveResult::from(actual_result) != *result {
                return Err(ReplayError::new(format!(
                    "solve result changed: got {:?}, expected {:?}",
                    TraceSolveResult::from(actual_result),
                    result
                )));
            }
            let expected_bound = parse_rational(lower_bound)?;
            if solver.lower_bound() != expected_bound {
                return Err(ReplayError::new(format!(
                    "lower bound changed: got {}, expected {expected_bound}",
                    solver.lower_bound()
                )));
            }
            let expected_fixed = fixed
                .iter()
                .map(|fixing| Ok((resolve_var(&fixing.var, vars)?, fixing.value)))
                .collect::<Result<Vec<_>, ReplayError>>()?;
            if solver.fixed_literals() != expected_fixed {
                return Err(ReplayError::new(format!(
                    "fixed literals changed: got {:?}, expected {:?}",
                    solver.fixed_literals(),
                    expected_fixed
                )));
            }
            let expected_events = events
                .iter()
                .map(|event| {
                    Ok((
                        resolve_var(&event.var, vars)?,
                        event.value,
                        event.kind,
                        event.group,
                        resolve_constraint(&event.unit_row, constraints)?,
                    ))
                })
                .collect::<Result<Vec<_>, ReplayError>>()?;
            let actual_events: Vec<_> = solver
                .fixing_events()
                .iter()
                .map(|event| {
                    (
                        event.var,
                        event.value,
                        event.kind.into(),
                        event.group,
                        event.unit_row,
                    )
                })
                .collect();
            if actual_events != expected_events {
                return Err(ReplayError::new(format!(
                    "fixing events changed: got {actual_events:?}, expected {expected_events:?}"
                )));
            }
            if let Some(expected_ticks) = ticks
                && solver.ticks_elapsed() != *expected_ticks
            {
                return Err(ReplayError::new(format!(
                    "tick count changed: got {}, expected {expected_ticks}",
                    solver.ticks_elapsed()
                )));
            }
        }
    }
    Ok(())
}

fn resolve_terms(
    terms: &[TraceTerm],
    aliases: &HashMap<String, VarId>,
) -> Result<Vec<(VarId, i64)>, ReplayError> {
    terms
        .iter()
        .map(|term| Ok((resolve_var(&term.var, aliases)?, term.coefficient)))
        .collect()
}

fn resolve_var(id: &IdRef, aliases: &HashMap<String, VarId>) -> Result<VarId, ReplayError> {
    resolve_id(id, aliases, "variable")
}

fn resolve_constraint(
    id: &IdRef,
    aliases: &HashMap<String, ConstraintId>,
) -> Result<ConstraintId, ReplayError> {
    resolve_id(id, aliases, "constraint")
}

fn resolve_id<T: Copy + FromU32>(
    id: &IdRef,
    aliases: &HashMap<String, T>,
    kind: &str,
) -> Result<T, ReplayError> {
    match id {
        IdRef::Id(id) => Ok(T::from_u32(*id)),
        IdRef::Alias(alias) => aliases
            .get(alias)
            .copied()
            .ok_or_else(|| ReplayError::new(format!("unknown {kind} alias {alias:?}"))),
    }
}

trait FromU32 {
    fn from_u32(value: u32) -> Self;
}

impl FromU32 for VarId {
    fn from_u32(value: u32) -> Self {
        Self(value)
    }
}

impl FromU32 for ConstraintId {
    fn from_u32(value: u32) -> Self {
        Self(value)
    }
}

fn insert_alias<T: Copy>(
    aliases: &mut HashMap<String, T>,
    alias: &Option<String>,
    value: T,
) -> Result<(), ReplayError> {
    if let Some(alias) = alias
        && aliases.insert(alias.clone(), value).is_some()
    {
        return Err(ReplayError::new(format!("duplicate alias {alias:?}")));
    }
    Ok(())
}

fn insert_aliases<T: Copy>(
    aliases: &mut HashMap<String, T>,
    names: &[String],
    values: &[T],
) -> Result<(), ReplayError> {
    if !names.is_empty() && names.len() != values.len() {
        return Err(ReplayError::new(format!(
            "{} aliases supplied for {} returned IDs",
            names.len(),
            values.len()
        )));
    }
    for (name, value) in names.iter().zip(values) {
        insert_alias(aliases, &Some(name.clone()), *value)?;
    }
    Ok(())
}

fn expect_id(kind: &str, actual: u32, expected: u32) -> Result<(), ReplayError> {
    if actual == expected {
        Ok(())
    } else {
        Err(ReplayError::new(format!(
            "{kind} ID changed: got {actual}, expected {expected}"
        )))
    }
}

fn expect_ids(kind: &str, actual: &[VarId], expected: &[u32]) -> Result<(), ReplayError> {
    let actual: Vec<_> = actual.iter().map(|id| id.0).collect();
    if actual == expected {
        Ok(())
    } else {
        Err(ReplayError::new(format!(
            "{kind} changed: got {actual:?}, expected {expected:?}"
        )))
    }
}

fn parse_rational(value: &str) -> Result<Rational, ReplayError> {
    let (numerator, denominator) = match value.split_once('/') {
        Some((numerator, denominator)) => (numerator, denominator),
        None => (value, "1"),
    };
    let numerator = numerator
        .parse::<i64>()
        .map_err(|error| ReplayError::new(format!("invalid rational {value:?}: {error}")))?;
    let denominator = denominator
        .parse::<i64>()
        .map_err(|error| ReplayError::new(format!("invalid rational {value:?}: {error}")))?;
    if denominator <= 0 {
        return Err(ReplayError::new(format!(
            "invalid rational {value:?}: denominator must be positive"
        )));
    }
    Ok(Rational::new(numerator, denominator))
}

pub(crate) fn terms(terms: &[(VarId, i64)]) -> Vec<TraceTerm> {
    terms
        .iter()
        .map(|&(var, coefficient)| TraceTerm {
            var: var.into(),
            coefficient,
        })
        .collect()
}

pub(crate) fn rational(value: &Rational) -> String {
    if *value.denom() == 1 {
        value.numer().to_string()
    } else {
        format!("{}/{}", value.numer(), value.denom())
    }
}
