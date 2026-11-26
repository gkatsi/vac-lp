//! Problem representation and model builder (§2.1, §4.2).
//!
//! `ModelBuilder` accepts 0/1 variables and constraints (with integer
//! coefficients), converts inequalities to equalities with implicit slack
//! variables, and produces a `Model` containing the CSR/CSC indices.

use crate::solver::MisuseError;
use crate::sparse::{self, ConstraintMatrix, VariableIndex};

/// Identifier for a 0/1 variable. Indices are contiguous starting at 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct VarId(pub u32);

/// Identifier for a constraint. Indices are contiguous starting at 0.
///
/// For inequality constraints, the slack variable is identified by the same
/// `ConstraintId` (not a `VarId`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ConstraintId(pub u32);

/// Variable names stored end to end: one buffer, and the end of each name in
/// it. A `String` per name costs 24 bytes and an allocation besides the
/// name; this costs 4 bytes. An empty name, or one that would take the
/// buffer past `u32::MAX` bytes, is stored empty and read as missing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VarNames {
    bytes: String,
    ends: Vec<u32>,
}

static NO_NAMES: VarNames = VarNames {
    bytes: String::new(),
    ends: Vec::new(),
};

impl VarNames {
    pub fn new() -> Self {
        Self::default()
    }

    /// A list with no names, for a [`Problem`] that has none.
    pub fn empty() -> &'static VarNames {
        &NO_NAMES
    }

    /// The number of names, missing ones included.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Append the name of the next variable.
    pub fn push(&mut self, name: &str) {
        if (self.bytes.len() + name.len()) as u64 <= u64::from(u32::MAX) {
            self.bytes.push_str(name);
        }
        self.ends.push(self.bytes.len() as u32);
    }

    /// The name of variable `j`, if it has one.
    pub fn get(&self, j: usize) -> Option<&str> {
        let end = *self.ends.get(j)? as usize;
        let start = if j == 0 { 0 } else { self.ends[j - 1] as usize };
        (end > start).then(|| &self.bytes[start..end])
    }

    /// The names in variable order, `""` for a missing one.
    pub fn iter(&self) -> impl Iterator<Item = &str> + '_ {
        (0..self.len()).map(|j| self.get(j).unwrap_or(""))
    }

    pub fn shrink_to_fit(&mut self) {
        self.bytes.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    /// Heap bytes held (capacity).
    pub fn heap_bytes(&self) -> usize {
        self.bytes.capacity() + self.ends.capacity() * std::mem::size_of::<u32>()
    }
}

impl<S: AsRef<str>> FromIterator<S> for VarNames {
    fn from_iter<I: IntoIterator<Item = S>>(names: I) -> Self {
        let mut out = Self::new();
        for name in names {
            out.push(name.as_ref());
        }
        out
    }
}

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
    pub var_names: &'a VarNames,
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
    pub var_names: VarNames,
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
pub struct ModelBuilder {
    obj: Vec<i64>,
    rows: ConstraintMatrix,
}

impl Default for ModelBuilder {
    fn default() -> Self {
        Self {
            obj: Vec::new(),
            rows: ConstraintMatrix::empty(),
        }
    }
}

fn has_explicit_domain_row(rows: &ConstraintMatrix, c: ConstraintId) -> Option<(VarId, bool)> {
    if rows.is_equality(c) || rows.row_len(c) != 1 {
        return None;
    }
    let (var, coeff) = rows.row_entry(c, 0)?;
    match (coeff, rows.rhs(c)) {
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
        let id = ConstraintId(self.rows.num_constraints() as u32);
        self.rows.push_row(terms, rhs, is_equality);
        Ok(id)
    }

    /// Finalise and build the model. Consumes the builder.
    ///
    /// Every Boolean variable is guaranteed to have explicit domain rows
    /// `x >= 0` and `-x >= -1`. Missing rows are appended automatically so
    /// they are available to propagation and dual reasoning.
    pub fn build(self) -> Model {
        self.build_inner(true)
    }

    /// Build the model without appending the domain rows `x >= 0` and
    /// `-x >= -1`, for a caller that gives the model to a
    /// [`Solver`](crate::solver::Solver): the solver keeps the implicit
    /// `[0, 1]` box itself, and a row implied by it never enters its matrix,
    /// so such rows would only take memory and public IDs.
    pub fn build_without_domain_rows(self) -> Model {
        self.build_inner(false)
    }

    fn build_inner(self, domain_rows: bool) -> Model {
        let num_vars = self.obj.len();
        let mut rows = self.rows;
        if !domain_rows {
            rows.shrink_to_fit();
            let num_constraints = rows.num_constraints();
            let var_index = sparse::build_csc(&rows, num_vars);
            return Model {
                matrix: rows,
                var_index,
                obj: self.obj,
                num_vars,
                num_constraints,
                var_names: VarNames::new(),
            };
        }
        let mut has_lower = vec![false; num_vars];
        let mut has_upper = vec![false; num_vars];
        for c in 0..rows.num_constraints() {
            if let Some((var, lower)) = has_explicit_domain_row(&rows, ConstraintId(c as u32)) {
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
                rows.push_row(&[(var, 1)], 0, false);
            }
            if !has_upper[idx] {
                rows.push_row(&[(var, -1)], -1, false);
            }
        }
        drop((has_lower, has_upper));
        rows.shrink_to_fit();
        let num_constraints = rows.num_constraints();
        let var_index = sparse::build_csc(&rows, num_vars);
        let matrix = rows;
        Model {
            matrix,
            var_index,
            obj: self.obj,
            num_vars,
            num_constraints,
            var_names: VarNames::new(),
        }
    }
}
