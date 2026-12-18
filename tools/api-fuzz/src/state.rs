use std::collections::{HashMap, HashSet};
use std::fmt;

use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

#[derive(Debug, Clone)]
pub struct Variable {
    pub objective: i64,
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

#[derive(Debug, Clone)]
pub struct ModelState {
    pub variables: Vec<Variable>,
    pub rows: Vec<Row>,
    pub upper_bound: Option<i64>,
    pub pure_lp: bool,
    pub solves: usize,
    /// The assignment a generated program plants to keep its model satisfiable,
    /// read off the `witness` field its `add_variable` records carry. A trace a
    /// `Solver` recorded carries none, and then every check that reads it is
    /// skipped rather than run against a reconstruction that is not the
    /// program's own.
    pub witness: Option<Vec<bool>>,
    /// The solution the program handed to `set_upper_bound` to justify its
    /// cutoff, which the proof logs. Mirrors `Solver::incumbent`, including the
    /// way the solver extends it over columns introduced after the call.
    pub incumbent: Option<Vec<bool>>,
    constraint_aliases: HashMap<String, usize>,
    /// Rows named by an accepted table declaration.
    table_rows: HashSet<usize>,
}

impl Default for ModelState {
    fn default() -> Self {
        Self {
            variables: Vec::new(),
            rows: Vec::new(),
            upper_bound: None,
            pure_lp: false,
            solves: 0,
            // A program with no variables carries a witness vacuously; the
            // first `add_variable` that does not name one retires it.
            witness: Some(Vec::new()),
            incumbent: None,
            constraint_aliases: HashMap::new(),
            table_rows: HashSet::new(),
        }
    }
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
/// precondition the mirror encodes holds, and the witness the program plants
/// stays feasible.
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
                witness,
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
                let witness_value = self.extend_witness(*witness)?;
                // A variable that takes the witness's objective to or past an
                // installed cutoff destroys what makes an `Infeasible` result a
                // soundness failure rather than a correct answer, so the
                // oracles in `execute` would have nothing left to say.
                if let (Some(cutoff), Some(true)) = (self.upper_bound, witness_value) {
                    let extended = self.witness_objective().unwrap_or_default() + *objective;
                    if extended >= cutoff {
                        return Err(ModelError::harness_only(format!(
                            "extended witness objective {extended} does not satisfy cutoff {cutoff}"
                        )));
                    }
                }
                if let Some(witness) = &mut self.witness {
                    witness.push(witness_value.expect("a present witness assigns every variable"));
                }
                // The solver extends its incumbent over a new column with the
                // value that leaves the assignment feasible and its objective
                // unchanged.
                if let Some(incumbent) = &mut self.incumbent {
                    incumbent.push(false);
                }
                self.variables.push(Variable {
                    objective: *objective,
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

                let terms = row.terms.clone();
                let rhs = row.rhs;
                row.equality = true;
                row.terms
                    .extend(order_vars.iter().copied().map(|var| (var, -1)));
                row.decomposition = Some(Decomposition {
                    order_vars: order_vars.clone(),
                    excess_vars: excess_vars.clone(),
                });
                for _ in 0..*n + n.saturating_sub(1) {
                    self.variables.push(Variable { objective: 0 });
                }
                // Both assignments run through the solver's own extension: the
                // row's slack under the assignment decides how far the order
                // chain is switched on and which excess variable closes it.
                for assignment in [self.witness.as_mut(), self.incumbent.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    let slack = terms
                        .iter()
                        .filter(|(var, _)| assignment[*var as usize])
                        .map(|(_, coefficient)| *coefficient)
                        .sum::<i64>()
                        - rhs;
                    if !(0..=i64::from(*n)).contains(&slack) {
                        return Err(ModelError::new(
                            "planted assignment cannot be extended through decomposition",
                        ));
                    }
                    assignment.extend((0..*n).map(|index| i64::from(index) < slack));
                    assignment.extend(
                        (0..n.saturating_sub(1)).map(|index| i64::from(index) + 1 == slack),
                    );
                }
            }
            TraceRecord::DeclareTableGroup { positions } => {
                let positions = positions
                    .iter()
                    .map(|rows| {
                        rows.iter()
                            .map(|row| self.resolve_constraint(row))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                self.check_table_group(&positions)?;
                self.table_rows.extend(positions.into_iter().flatten());
            }
            TraceRecord::SetUpperBound { value, incumbent } => {
                let value = value
                    .parse::<i64>()
                    .map_err(|_| ModelError::new("generated upper bound is not integral"))?;
                if self.upper_bound.is_some_and(|old| value > old) {
                    return Err(ModelError::mirror("upper bound was relaxed"));
                }
                match incumbent {
                    // A cutoff with no solution behind it rests on an
                    // assumption, and the oracles that stand in for the missing
                    // proof need a planted point that still beats it.
                    None => {
                        if let Some(objective) = self.witness_objective()
                            && objective >= value
                        {
                            return Err(ModelError::harness_only(format!(
                                "witness objective {objective} does not satisfy cutoff {value}"
                            )));
                        }
                        self.incumbent = None;
                    }
                    // A cutoff the program justifies: the solver checks that the
                    // solution satisfies the model and is worth exactly the
                    // bound, so the mirror must agree on both.
                    Some(incumbent) => {
                        let mut assignment = vec![false; self.variables.len()];
                        for &var in incumbent {
                            let slot = assignment.get_mut(var as usize).ok_or_else(|| {
                                ModelError::mirror("incumbent names an unknown variable")
                            })?;
                            *slot = true;
                        }
                        if !self.is_feasible(&assignment) {
                            return Err(ModelError::mirror("incumbent does not satisfy the model"));
                        }
                        let objective = self.objective_of(&assignment);
                        if objective != value {
                            return Err(ModelError::mirror(format!(
                                "incumbent is worth {objective}, not the cutoff {value}"
                            )));
                        }
                        self.incumbent = Some(assignment);
                    }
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
            | TraceRecord::SetThetaDivisor { .. }
            | TraceRecord::SetKnapsackPropagation { .. }
            | TraceRecord::SetRestart { .. }
            | TraceRecord::SetVerifyDualEachIteration { .. }
            | TraceRecord::SetCollectCertificate { .. } => {}
            // An observation is not an action: it records what the run that
            // captured the trace saw at the solve just executed, and it changes
            // no model state. The executor checks it against what this run saw.
            TraceRecord::ObserveSolve { .. } => {}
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
    /// Whether the cutoff lies below the cost of some column, which the solver
    /// then clamps to it (`Solver::effective_objective`).
    pub fn cutoff_clamps_the_objective(&self) -> bool {
        let Some(ub) = self.upper_bound else {
            return false;
        };
        let costs = || self.variables.iter().map(|v| i128::from(v.objective));
        let ceiling = i128::from(ub) - costs().filter(|&c| c < 0).sum::<i128>();
        costs().any(|c| c.abs() > ceiling.max(0))
    }

    pub fn can_enter_pure_lp(&self) -> bool {
        let excess = self.excess_variables();
        self.upper_bound.is_none()
            && self.solves == 0
            && !self.rows.iter().any(|row| {
                row.decomposition.is_none() && row.terms.iter().any(|(var, _)| excess.contains(var))
            })
    }

    /// The witness value the next `add_variable` record establishes, or `None`
    /// once the program has shown it carries no witness at all. A program that
    /// names one for some variables and not others is malformed: the assignment
    /// would have a hole exactly where a bound check would read it.
    fn extend_witness(&mut self, recorded: Option<bool>) -> Result<Option<bool>, ModelError> {
        match (self.witness.is_some(), recorded) {
            (true, Some(value)) => Ok(Some(value)),
            (false, None) => Ok(None),
            (true, None) if self.variables.is_empty() => {
                self.witness = None;
                Ok(None)
            }
            (true, None) => Err(ModelError::new(
                "the program stops naming witness values part-way through",
            )),
            (false, Some(_)) => Err(ModelError::new(
                "the program starts naming witness values part-way through",
            )),
        }
    }

    /// What the planted witness costs, or `None` for a program that plants none.
    pub fn witness_objective(&self) -> Option<i64> {
        self.witness
            .as_ref()
            .map(|witness| self.objective_of(witness))
    }

    /// Whether the planted witness still satisfies the model. Vacuously true
    /// for a program that plants none.
    pub fn witness_is_feasible(&self) -> bool {
        self.witness
            .as_ref()
            .is_none_or(|witness| self.is_feasible(witness))
    }

    fn objective_of(&self, assignment: &[bool]) -> i64 {
        self.variables
            .iter()
            .zip(assignment)
            .filter(|&(_, value)| *value)
            .map(|(variable, _)| variable.objective)
            .sum()
    }

    /// Whether `assignment` satisfies every public row and every decomposition
    /// chain equality the solver keeps behind it.
    pub fn is_feasible(&self, assignment: &[bool]) -> bool {
        self.rows.iter().all(|row| {
            let lhs: i64 = row
                .terms
                .iter()
                .filter(|(var, _)| assignment[*var as usize])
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
                        let left = i64::from(assignment[order[0] as usize])
                            - i64::from(assignment[excess as usize]);
                        let right = i64::from(assignment[order[1] as usize]);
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

    /// Mirror of `Solver::declare_table_group`: every position is a list of
    /// marginalization rows `Σ y_t − x = 0` over one shared set of tuple
    /// indicators, each of which occurs in exactly one row per position and in
    /// no row outside the group.
    fn check_table_group(&self, positions: &[Vec<usize>]) -> Result<(), ModelError> {
        let invalid =
            |reason: &str| Err(ModelError::mirror(format!("invalid table group: {reason}")));
        for &id in positions.iter().flatten() {
            if id >= self.rows.len() {
                return Err(ModelError::mirror("unknown constraint ID"));
            }
            if self.table_rows.contains(&id) {
                return invalid("the row already belongs to a table group");
            }
        }
        if positions.is_empty() {
            return invalid("no scope position");
        }
        let arity = positions.len();
        let degree = self.variable_degrees();
        let mut in_group = HashSet::new();
        let mut value_vars = HashSet::new();
        let mut tuples: HashMap<u32, usize> = HashMap::new();
        for (k, rows) in positions.iter().enumerate() {
            let mut seen_here = 0;
            for &id in rows {
                let row = &self.rows[id];
                if row.is_ignored_box() {
                    return invalid("not a model row");
                }
                if row.decomposition.is_some() {
                    return invalid("the row is decomposed");
                }
                if !in_group.insert(id) {
                    return invalid("the row is listed twice");
                }
                if !row.equality || row.rhs != 0 {
                    return invalid("not an equality with right-hand side 0");
                }
                let mut value_var = None;
                for &(var, coefficient) in &row.terms {
                    match coefficient {
                        0 => {}
                        -1 if value_var.is_none() => value_var = Some(var),
                        1 => {
                            if degree[var as usize] != arity {
                                return invalid("a tuple indicator occurs outside the table");
                            }
                            match tuples.get_mut(&var) {
                                None if k == 0 => {
                                    tuples.insert(var, 0);
                                }
                                Some(last) if k > 0 && *last + 1 == k => *last = k,
                                None => return invalid("the positions do not share one tuple set"),
                                Some(_) => return invalid("a tuple occurs twice in a position"),
                            }
                            seen_here += 1;
                        }
                        _ => return invalid("not a marginalization row"),
                    }
                }
                let Some(value_var) = value_var else {
                    return invalid("the row has no value indicator");
                };
                if !value_vars.insert(value_var) {
                    return invalid("a value indicator occurs twice in the group");
                }
            }
            if seen_here != tuples.len() {
                return invalid("the positions do not share one tuple set");
            }
        }
        Ok(())
    }

    /// Number of solver matrix rows each variable occurs in: the public rows
    /// that enter the matrix, and the chain equalities behind each decomposition.
    fn variable_degrees(&self) -> Vec<usize> {
        let mut degree = vec![0; self.variables.len()];
        for row in self.rows.iter().filter(|row| !row.is_ignored_box()) {
            for &(var, coefficient) in &row.terms {
                if coefficient != 0 {
                    degree[var as usize] += 1;
                }
            }
            if let Some(decomposition) = &row.decomposition {
                for (order, &excess) in decomposition
                    .order_vars
                    .windows(2)
                    .zip(&decomposition.excess_vars)
                {
                    degree[order[0] as usize] += 1;
                    degree[order[1] as usize] += 1;
                    degree[excess as usize] += 1;
                }
            }
        }
        degree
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
