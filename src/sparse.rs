//! Sparse matrix formats for the constraint matrix (§4.1).
//!
//! `ConstraintMatrix` is CSR (rows = constraints, cols = 0/1 variables).
//! `VariableIndex` is CSC (cols = 0/1 variables, rows = constraints).
//!
//! `ConstraintMatrix` is built incrementally via `empty` + `push_row`.
//! `VariableIndex` is built from a `ConstraintMatrix` via `build_csc`.
//! `build` constructs both atomically from a slice of `ConstraintEntry`s.
//! Slack variables (one per inequality constraint, coefficient -1) are
//! implicit — they are identified by `ConstraintId`, not stored here.

use crate::model::{ConstraintId, VarId};

/// CSR representation of the constraint matrix.
///
/// Only stores coefficients for 0/1 variables. The slack variable for
/// inequality constraint `i` (coefficient -1) is implicit and identified
/// by `ConstraintId(i)`. Use `is_equality[i]` to check whether constraint
/// `i` has a slack.
pub struct ConstraintMatrix {
    /// `row_start[i]..row_start[i+1]` is the range in `col_idx`/`coeff`
    /// for constraint `i`. Length = num_constraints + 1.
    row_start: Vec<u32>,
    /// Column (variable) indices for each non-zero entry.
    col_idx: Vec<u32>,
    /// Coefficients for each non-zero entry.
    coeff: Vec<i64>,
    /// RHS value for each constraint (after slack introduction).
    rhs: Vec<i64>,
    /// `true` if the constraint is an equality (no slack variable).
    /// `false` if it is an inequality (has implicit slack `s_i ≥ 0`).
    is_equality: Vec<bool>,
}

/// CSC index: for each 0/1 variable, which constraints contain it.
pub struct VariableIndex {
    /// `col_start[j]..col_start[j+1]` is the range in `row_idx` for
    /// variable `j`. Length = num_vars + 1.
    col_start: Vec<u32>,
    /// Constraint indices for each entry.
    row_idx: Vec<u32>,
    /// Coefficient `a_{i,j}` for each entry, parallel to `row_idx`. Lets a
    /// consumer recover the coefficient of variable `j` in each of its
    /// constraints without re-scanning the CSR row (needed for incremental
    /// per-constraint slack maintenance, §1.1).
    coeff: Vec<i64>,
}

/// A single constraint entry used as input to `build`.
pub struct ConstraintEntry {
    /// Variable indices and their coefficients. May be unsorted.
    pub vars: Vec<(VarId, i64)>,
    pub rhs: i64,
    pub is_equality: bool,
}

/// Build both CSR and CSC atomically from a list of constraints.
///
/// `num_vars` is the total number of 0/1 variables (VarId range 0..num_vars).
/// Entries with coefficient 0 are silently dropped.
pub fn build(
    constraints: &[ConstraintEntry],
    num_vars: usize,
) -> (ConstraintMatrix, VariableIndex) {
    let mut csr = ConstraintMatrix::empty();
    for entry in constraints {
        csr.push_row(&entry.vars, entry.rhs, entry.is_equality);
    }
    let csc = build_csc(&csr, num_vars);
    (csr, csc)
}

/// Build the CSC index from an existing CSR constraint matrix.
///
/// `num_vars` must cover every variable index stored in `matrix`.
pub fn build_csc(matrix: &ConstraintMatrix, num_vars: usize) -> VariableIndex {
    let nv = num_vars;
    let nc = matrix.num_constraints();

    // Count entries per variable column.
    let mut col_count = vec![0u32; nv];
    for &j in &matrix.col_idx {
        col_count[j as usize] += 1;
    }

    // Prefix sum to get col_start.
    let mut col_start = Vec::with_capacity(nv + 1);
    col_start.push(0u32);
    for &c in &col_count {
        col_start.push(col_start.last().unwrap() + c);
    }

    // Fill row_idx and the parallel coefficient array.
    let nnz = matrix.col_idx.len();
    let mut row_idx_csc = vec![0u32; nnz];
    let mut coeff_csc = vec![0i64; nnz];
    let mut fill_pos = col_start[..nv].to_vec();

    for i in 0..nc {
        let start = matrix.row_start[i] as usize;
        let end = matrix.row_start[i + 1] as usize;
        for k in start..end {
            let j = matrix.col_idx[k] as usize;
            let dst = fill_pos[j] as usize;
            row_idx_csc[dst] = i as u32;
            coeff_csc[dst] = matrix.coeff[k];
            fill_pos[j] += 1;
        }
    }

    VariableIndex {
        col_start,
        row_idx: row_idx_csc,
        coeff: coeff_csc,
    }
}

// ── Accessors ────────────────────────────────────────────────────────────────

impl ConstraintMatrix {
    /// Create an empty constraint matrix with no rows.
    pub fn empty() -> Self {
        Self {
            row_start: vec![0u32],
            col_idx: Vec::new(),
            coeff: Vec::new(),
            rhs: Vec::new(),
            is_equality: Vec::new(),
        }
    }

    /// Append a new constraint row. Entries with coefficient 0 are dropped.
    pub fn push_row(&mut self, terms: &[(VarId, i64)], rhs: i64, is_equality: bool) {
        for &(var, c) in terms {
            if c != 0 {
                self.col_idx.push(var.0);
                self.coeff.push(c);
            }
        }
        self.row_start.push(self.col_idx.len() as u32);
        self.rhs.push(rhs);
        self.is_equality.push(is_equality);
    }

    /// Number of constraints.
    pub fn num_constraints(&self) -> usize {
        self.is_equality.len()
    }

    /// Iterate over `(VarId, coeff)` pairs for constraint `i`.
    pub fn row(&self, i: ConstraintId) -> impl Iterator<Item = (VarId, i64)> + '_ {
        let start = self.row_start[i.0 as usize] as usize;
        let end = self.row_start[i.0 as usize + 1] as usize;
        (start..end).map(|k| (VarId(self.col_idx[k]), self.coeff[k]))
    }

    /// Number of nonzeros (entries) in constraint `i`.
    pub fn row_len(&self, i: ConstraintId) -> usize {
        let start = self.row_start[i.0 as usize] as usize;
        let end = self.row_start[i.0 as usize + 1] as usize;
        end - start
    }

    pub fn rhs(&self, i: ConstraintId) -> i64 {
        self.rhs[i.0 as usize]
    }

    pub fn is_equality(&self, i: ConstraintId) -> bool {
        self.is_equality[i.0 as usize]
    }
}

impl VariableIndex {
    /// Number of variables indexed.
    pub fn num_vars(&self) -> usize {
        self.col_start.len().saturating_sub(1)
    }

    /// Iterate over `ConstraintId`s that contain variable `j`.
    pub fn constraints_of(&self, j: VarId) -> impl Iterator<Item = ConstraintId> + '_ {
        let start = self.col_start[j.0 as usize] as usize;
        let end = self.col_start[j.0 as usize + 1] as usize;
        (start..end).map(|k| ConstraintId(self.row_idx[k]))
    }

    /// Iterate over `(ConstraintId, coeff)` pairs for the constraints that
    /// contain variable `j`, where `coeff` is `a_{i,j}`. Used to apply the
    /// incremental slack delta to each affected constraint when `j` is
    /// fixed or unfixed (§1.1).
    pub fn constraints_of_with_coeff(
        &self,
        j: VarId,
    ) -> impl Iterator<Item = (ConstraintId, i64)> + '_ {
        let start = self.col_start[j.0 as usize] as usize;
        let end = self.col_start[j.0 as usize + 1] as usize;
        (start..end).map(|k| (ConstraintId(self.row_idx[k]), self.coeff[k]))
    }
}
