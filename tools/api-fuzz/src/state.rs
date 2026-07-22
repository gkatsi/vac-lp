use std::collections::{HashMap, HashSet};
use std::fmt;

use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

#[derive(Debug, Clone)]
pub struct Variable {
    pub objective: i64,
    pub witness_value: bool,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub terms: Vec<(u32, i64)>,
    pub rhs: i64,
    pub equality: bool,
    pub decomposition: Option<Decomposition>,
}

impl Row {
    /// Mirror of the solver's box-bound recognition: a single-variable
    /// inequality already implied by the Boolean domain never enters the
    /// matrix, so it cannot be decomposed.
    pub fn is_ignored_box(&self) -> bool {
        if self.equality {
            return false;
        }
        let mut nonzero = self
            .terms
            .iter()
            .filter(|(_, coefficient)| *coefficient != 0);
        let Some((_, coefficient)) = nonzero.next() else {
            return false;
        };
        nonzero.next().is_none() && self.rhs <= (*coefficient).min(0)
    }
}

#[derive(Debug, Clone)]
pub struct Decomposition {
    pub order_vars: Vec<u32>,
    pub excess_vars: Vec<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelState {
    pub variables: Vec<Variable>,
    pub rows: Vec<Row>,
    pub upper_bound: Option<i64>,
    pub pure_lp: bool,
    pub solves: usize,
    constraint_aliases: HashMap<String, usize>,
}

/// How a [`ModelError`] relates to the real `Solver` API contract. The oracle
/// in `execute` uses this to distinguish a mirror-drift bug from an intentional
/// harness-only rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectKind {
    /// The trace is not a well-formed action program (an observation in the
    /// action stream, a missing result ID, an unresolvable alias, a
    /// non-integral recorded bound). The `Solver` never sees these; they are a
    /// harness-format concern only.
    Malformed,
    /// A precondition the `Solver` API also enforces (an unknown variable or
    /// constraint, a non-decomposable row, a relaxed upper bound). The mirror
    /// and the solver must agree: if the solver rejects one of these while the
    /// mirror accepts, or vice versa, the two contracts have drifted.
    Mirror,
    /// A harness-only guard that keeps the generated program on-contract for
    /// the downstream oracles (proof-emission soundness, campaign separation,
    /// or a conservative superset of a solver rule). The `Solver` may accept
    /// these; they are not cross-checked.
    HarnessOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelError {
    kind: RejectKind,
    message: String,
}

impl ModelError {
    /// A malformed-trace rejection (see [`RejectKind::Malformed`]).
    fn new(message: impl Into<String>) -> Self {
        Self {
            kind: RejectKind::Malformed,
            message: message.into(),
        }
    }

    /// A rejection that mirrors a `Solver` precondition (see
    /// [`RejectKind::Mirror`]).
    fn mirror(message: impl Into<String>) -> Self {
        Self {
            kind: RejectKind::Mirror,
            message: message.into(),
        }
    }

    /// A harness-only rejection (see [`RejectKind::HarnessOnly`]).
    fn harness_only(message: impl Into<String>) -> Self {
        Self {
            kind: RejectKind::HarnessOnly,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> RejectKind {
        self.kind
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {}

/// Whether a sequence of actions is a program the harness can execute: every
/// precondition the mirror encodes holds, and the incumbent the program carries
/// to justify its cutoffs stays feasible.
pub fn program_is_valid(actions: &[TraceRecord]) -> bool {
    let mut model = ModelState::default();
    actions.iter().all(|action| model.apply(action).is_ok()) && model.witness_is_feasible()
}

impl ModelState {
    pub fn apply(&mut self, action: &TraceRecord) -> Result<(), ModelError> {
        match action {
            TraceRecord::Header { .. } => return Err(ModelError::new("unexpected header")),
            TraceRecord::AddVariable {
                objective,
                result,
                incumbent,
                ..
            } => {
                if *result != self.variables.len() as u32 {
                    return Err(ModelError::new("non-sequential variable result ID"));
                }
                // Growing the model after a solve has reduced-cost-fixed is
                // supported for a non-negative objective coefficient, which
                // leaves the retained fixings valid.
                if *objective < 0 && self.upper_bound.is_some() && self.solves != 0 {
                    return Err(ModelError::new(
                        "negative-objective variable addition after an upper-bound solve is unsupported",
                    ));
                }
                // A variable that takes the incumbent's objective to or past an
                // installed cutoff destroys the justification for the unchecked
                // `obj <= ub - 1` axiom, and makes an Infeasible result correct
                // rather than a soundness failure.
                if let Some(cutoff) = self.upper_bound {
                    let extended =
                        self.witness_objective() + if *incumbent { *objective } else { 0 };
                    if extended >= cutoff {
                        return Err(ModelError::harness_only(format!(
                            "extended witness objective {extended} does not satisfy cutoff {cutoff}"
                        )));
                    }
                }
                self.variables.push(Variable {
                    objective: *objective,
                    witness_value: *incumbent,
                });
            }
            TraceRecord::AddConstraint {
                terms,
                rhs,
                equality,
                result,
                alias,
            } => {
                let row_index = self.rows.len();
                let terms = self.resolve_terms(terms)?;
                self.rows.push(Row {
                    terms,
                    rhs: *rhs,
                    equality: *equality,
                    decomposition: None,
                });
                if let Some(alias) = alias {
                    if self
                        .constraint_aliases
                        .insert(alias.clone(), row_index)
                        .is_some()
                    {
                        return Err(ModelError::new("duplicate constraint alias"));
                    }
                } else if result.is_none() {
                    return Err(ModelError::new(
                        "constraint needs either a result ID or an alias",
                    ));
                }
            }
            TraceRecord::ModifyConstraint {
                constraint,
                terms,
                rhs,
                equality,
            } => {
                let id = self.resolve_constraint(constraint)?;
                if self
                    .rows
                    .get(id)
                    .is_some_and(|row| row.decomposition.is_some())
                {
                    return Err(ModelError::new(
                        "the initial generator does not modify decomposed rows",
                    ));
                }
                let terms = self.resolve_terms(terms)?;
                let row = self
                    .rows
                    .get_mut(id)
                    .ok_or_else(|| ModelError::mirror("unknown constraint ID"))?;
                row.terms = terms;
                row.rhs = *rhs;
                row.equality = *equality;
            }
            TraceRecord::DecomposeSlack {
                constraint,
                n,
                order_vars,
                excess_vars,
                ..
            } => {
                let id = self.resolve_constraint(constraint)?;
                let row = self
                    .rows
                    .get_mut(id)
                    .ok_or_else(|| ModelError::mirror("unknown constraint ID"))?;
                if row.equality || row.decomposition.is_some() || row.is_ignored_box() {
                    return Err(ModelError::mirror("row cannot be decomposed"));
                }
                let max_slack = (row
                    .terms
                    .iter()
                    .map(|(_, coefficient)| (*coefficient).max(0))
                    .sum::<i64>()
                    - row.rhs)
                    .max(0) as u32;
                if *n < max_slack {
                    return Err(ModelError::mirror("decomposition is too small"));
                }
                let first = self.variables.len() as u32;
                let expected_order: Vec<_> = (first..first + *n).collect();
                let expected_excess: Vec<_> =
                    (first + *n..first + *n + n.saturating_sub(1)).collect();
                if *order_vars != expected_order || *excess_vars != expected_excess {
                    return Err(ModelError::new("incorrect decomposition result IDs"));
                }

                let slack = row
                    .terms
                    .iter()
                    .filter(|(var, _)| self.variables[*var as usize].witness_value)
                    .map(|(_, coefficient)| *coefficient)
                    .sum::<i64>()
                    - row.rhs;
                if !(0..=i64::from(*n)).contains(&slack) {
                    return Err(ModelError::new(
                        "incumbent witness cannot be extended through decomposition",
                    ));
                }
                row.equality = true;
                row.terms
                    .extend(order_vars.iter().copied().map(|var| (var, -1)));
                row.decomposition = Some(Decomposition {
                    order_vars: order_vars.clone(),
                    excess_vars: excess_vars.clone(),
                });
                for index in 0..*n {
                    self.variables.push(Variable {
                        objective: 0,
                        witness_value: i64::from(index) < slack,
                    });
                }
                for index in 0..n.saturating_sub(1) {
                    self.variables.push(Variable {
                        objective: 0,
                        witness_value: i64::from(index) + 1 == slack,
                    });
                }
            }
            TraceRecord::SetUpperBound { value } => {
                let value = value
                    .parse::<i64>()
                    .map_err(|_| ModelError::new("generated upper bound is not integral"))?;
                if self.upper_bound.is_some_and(|old| value > old) {
                    return Err(ModelError::mirror("upper bound was relaxed"));
                }
                let witness_objective = self.witness_objective();
                if witness_objective >= value {
                    return Err(ModelError::harness_only(format!(
                        "witness objective {witness_objective} does not satisfy cutoff {value}"
                    )));
                }
                if !self.witness_is_feasible() {
                    return Err(ModelError::harness_only(
                        "upper-bound witness is infeasible",
                    ));
                }
                self.upper_bound = Some(value);
            }
            TraceRecord::SetPureLp { enabled } => {
                if *enabled && self.upper_bound.is_some() {
                    return Err(ModelError::new(
                        "the initial generator keeps pure-LP and incumbent campaigns separate",
                    ));
                }
                // Dual state retained from an earlier VAC solve can carry
                // integer reasoning, so the bound of a later pure-LP solve is
                // no longer required to be an LP-dual value. The exact dual
                // lane therefore needs a history that is pure-LP throughout.
                if *enabled && self.solves != 0 {
                    return Err(ModelError::new(
                        "pure-LP mode cannot be entered after a solve",
                    ));
                }
                if *enabled && !self.can_enter_pure_lp() {
                    return Err(ModelError::new(
                        "a public row over a decomposition excess variable is outside \
                         the exact LP-dual lane",
                    ));
                }
                self.pure_lp = *enabled;
            }
            TraceRecord::Solve => self.solves += 1,
            TraceRecord::SetFoldMin { .. }
            | TraceRecord::SetTolerance { .. }
            | TraceRecord::SetVerifyDualEachIteration { .. }
            | TraceRecord::SetCollectCertificate { .. } => {}
            TraceRecord::ObserveSolve { .. } => {
                return Err(ModelError::new(
                    "input programs do not contain observations",
                ));
            }
        }
        Ok(())
    }

    /// Variables introduced as the excess of a slack decomposition. The exact
    /// LP-dual validator recovers each hidden chain multiplier from its excess
    /// variable's residual price, which is only possible while that variable
    /// occurs nowhere else.
    pub fn excess_variables(&self) -> HashSet<u32> {
        self.rows
            .iter()
            .filter_map(|row| row.decomposition.as_ref())
            .flat_map(|decomposition| decomposition.excess_vars.iter().copied())
            .collect()
    }

    /// Whether the exact LP-dual lane can still validate this model.
    pub fn can_enter_pure_lp(&self) -> bool {
        let excess = self.excess_variables();
        self.upper_bound.is_none()
            && self.solves == 0
            && !self.rows.iter().any(|row| {
                row.decomposition.is_none() && row.terms.iter().any(|(var, _)| excess.contains(var))
            })
    }

    pub fn witness_objective(&self) -> i64 {
        self.variables
            .iter()
            .filter(|variable| variable.witness_value)
            .map(|variable| variable.objective)
            .sum()
    }

    pub fn witness_is_feasible(&self) -> bool {
        self.rows.iter().all(|row| {
            let lhs: i64 = row
                .terms
                .iter()
                .filter(|(var, _)| self.variables[*var as usize].witness_value)
                .map(|(_, coefficient)| *coefficient)
                .sum();
            let public_row_holds = if row.equality {
                lhs == row.rhs
            } else {
                lhs >= row.rhs
            };
            let chains_hold = row.decomposition.as_ref().is_none_or(|decomposition| {
                decomposition
                    .order_vars
                    .windows(2)
                    .zip(&decomposition.excess_vars)
                    .all(|(order, &excess)| {
                        let left = i64::from(self.variables[order[0] as usize].witness_value)
                            - i64::from(self.variables[excess as usize].witness_value);
                        let right = i64::from(self.variables[order[1] as usize].witness_value);
                        left == right
                    })
            });
            public_row_holds && chains_hold
        })
    }

    fn resolve_terms(&self, terms: &[TraceTerm]) -> Result<Vec<(u32, i64)>, ModelError> {
        let mut resolved = Vec::with_capacity(terms.len());
        let mut seen = HashSet::with_capacity(terms.len());
        for term in terms {
            let var = numeric_id(&term.var, "variable")?;
            if var as usize >= self.variables.len() {
                return Err(ModelError::mirror("unknown variable ID"));
            }
            // Mirror the solver's `RepeatedTerm`: a variable may name each row
            // at most once.
            if !seen.insert(var) {
                return Err(ModelError::mirror("repeated variable in terms"));
            }
            resolved.push((var, term.coefficient));
        }
        Ok(resolved)
    }

    fn resolve_constraint(&self, reference: &IdRef) -> Result<usize, ModelError> {
        match reference {
            IdRef::Id(id) => Ok(*id as usize),
            IdRef::Alias(alias) => self
                .constraint_aliases
                .get(alias)
                .copied()
                .ok_or_else(|| ModelError::new("unknown constraint alias")),
        }
    }
}

fn numeric_id(reference: &IdRef, kind: &str) -> Result<u32, ModelError> {
    match reference {
        IdRef::Id(id) => Ok(*id),
        IdRef::Alias(_) => Err(ModelError::new(format!(
            "generated programs use numeric {kind} IDs"
        ))),
    }
}
