//! Problem representation and model builder (§2.1, §4.2).
//!
//! `ModelBuilder` accepts 0/1 variables and constraints (with integer
//! coefficients), converts inequalities to equalities with implicit slack
//! variables, and produces a `Model` containing the CSR/CSC indices.

use crate::solver::MisuseError;
use crate::sparse::{self, ConstraintEntry, ConstraintMatrix, VariableIndex};

/// Identifier for a 0/1 variable. Indices are contiguous starting at 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct VarId(pub u32);

/// Identifier for a constraint. Indices are contiguous starting at 0.
///
/// For inequality constraints, the slack variable is identified by the same
/// `ConstraintId` (not a `VarId`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ConstraintId(pub u32);

/// Read-only view of a problem instance, bundling the three non-mutable
/// inputs that travel together through the VAC algorithm.
pub struct Problem<'a> {
    /// Constraint matrix (CSR).
    pub matrix: &'a ConstraintMatrix,
    /// Variable index (CSC, derived from matrix).
    pub var_index: &'a VariableIndex,
    /// Objective coefficients (indexed by VarId).
    pub obj: &'a [i64],
    /// Original variable names from the LP file (empty when not available).
    pub var_names: &'a [String],
}

/// The built model: constraint matrix plus associated metadata.
pub struct Model {
    pub matrix: ConstraintMatrix,
    pub var_index: VariableIndex,
    /// Objective coefficient for each 0/1 variable.
    pub obj: Vec<i64>,
    /// Number of 0/1 variables.
    pub num_vars: usize,
    /// Number of constraints.
    pub num_constraints: usize,
    /// Original variable names in declaration order (empty when built from ModelBuilder directly).
    pub var_names: Vec<String>,
}

/// Builder for constructing a `Model` incrementally.
///
/// Usage:
/// ```
/// use vac_lp::model::ModelBuilder;
/// let mut b = ModelBuilder::new();
/// let x = b.add_variable(1);
/// let y = b.add_variable(2);
/// b.add_constraint(&[(x, 1), (y, 1)], 1, false); // x + y >= 1
/// let model = b.build();
/// ```
#[derive(Default)]
pub struct ModelBuilder {
    obj: Vec<i64>,
    constraints: Vec<ConstraintEntry>,
}

fn has_explicit_domain_row(entry: &ConstraintEntry) -> Option<(VarId, bool)> {
    if entry.is_equality {
        return None;
    }
    let mut nonzero = entry.vars.iter().filter(|(_, c)| *c != 0);
    let &(var, coeff) = nonzero.next()?;
    if nonzero.next().is_some() {
        return None;
    }
    match (coeff, entry.rhs) {
        (1, 0) => Some((var, true)),
        (-1, -1) => Some((var, false)),
        _ => None,
    }
}

impl ModelBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a 0/1 variable with the given objective coefficient.
    /// Returns the `VarId` for the new variable.
    pub fn add_variable(&mut self, obj_coeff: i64) -> VarId {
        let id = VarId(self.obj.len() as u32);
        self.obj.push(obj_coeff);
        id
    }

    /// Add a constraint `Σ coeff_j * x_j ≥ rhs` (if `is_equality = false`)
    /// or `Σ coeff_j * x_j = rhs` (if `is_equality = true`).
    ///
    /// Internally, inequalities are stored as equalities with an implicit
    /// slack variable `s_i ≥ 0` (coefficient -1, identified by the returned
    /// `ConstraintId`). Zero-coefficient entries are accepted but ignored
    /// during matrix construction.
    ///
    /// Returns the `ConstraintId` for the new constraint.
    ///
    /// # Errors
    /// [`MisuseError::UnknownVariable`] if a term names a variable that has not
    /// been added, or [`MisuseError::RepeatedTerm`] if one variable appears in
    /// more than one term (a row is stored as sparse distinct columns, so a
    /// repeat would corrupt the row).
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> Result<ConstraintId, MisuseError> {
        crate::solver::validate_row_terms(terms, self.obj.len() as u32)?;
        let id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintEntry {
            vars: terms.to_vec(),
            rhs,
            is_equality,
        });
        Ok(id)
    }

    /// Finalise and build the model. Consumes the builder.
    ///
    /// Every Boolean variable is guaranteed to have explicit domain rows
    /// `x >= 0` and `-x >= -1`. Missing rows are appended automatically so
    /// they are available to propagation and dual reasoning.
    pub fn build(self) -> Model {
        let num_vars = self.obj.len();
        let mut constraints = self.constraints;
        let mut has_lower = vec![false; num_vars];
        let mut has_upper = vec![false; num_vars];
        for entry in &constraints {
            if let Some((var, lower)) = has_explicit_domain_row(entry) {
                if lower {
                    has_lower[var.0 as usize] = true;
                } else {
                    has_upper[var.0 as usize] = true;
                }
            }
        }
        for idx in 0..num_vars {
            let var = VarId(idx as u32);
            if !has_lower[idx] {
                constraints.push(ConstraintEntry {
                    vars: vec![(var, 1)],
                    rhs: 0,
                    is_equality: false,
                });
            }
            if !has_upper[idx] {
                constraints.push(ConstraintEntry {
                    vars: vec![(var, -1)],
                    rhs: -1,
                    is_equality: false,
                });
            }
        }
        let num_constraints = constraints.len();
        let (matrix, var_index) = sparse::build(&constraints, num_vars);
        Model {
            matrix,
            var_index,
            obj: self.obj,
            num_vars,
            num_constraints,
            var_names: Vec::new(),
        }
    }
}
