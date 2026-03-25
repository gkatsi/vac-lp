//! Problem representation and model builder (§2.1, §4.2).
//!
//! `ModelBuilder` accepts 0/1 variables and constraints (with integer
//! coefficients), converts inequalities to equalities with implicit slack
//! variables, and produces a `Model` containing the CSR/CSC indices.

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
    /// Complement equality row for each 0/1 variable, when available.
    pub complement_rows: &'a [Option<ConstraintId>],
    /// Complement variable for each 0/1 variable, when available.
    pub complement_vars: &'a [Option<VarId>],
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
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintEntry {
            vars: terms.to_vec(),
            rhs,
            is_equality,
        });
        id
    }

    /// Finalise and build the model. Consumes the builder.
    pub fn build(self) -> Model {
        let num_vars = self.obj.len();
        let num_constraints = self.constraints.len();
        let (matrix, var_index) = sparse::build(&self.constraints, num_vars);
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
