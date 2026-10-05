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
#[derive(Clone)]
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
#[derive(Clone)]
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
    let mut csc = VariableIndex {
        col_start: Vec::new(),
        row_idx: Vec::new(),
        coeff: Vec::new(),
    };
    build_csc_into(&mut csc, matrix, num_vars);
    csc
}

/// Rebuild `dst` as the CSC index of `matrix`, reusing `dst`'s allocations.
///
/// Same algorithm as [`build_csc`]; used after a fold rewrites the working
/// matrix (the fold is geometric, so the per-refold `col_count`/`fill_pos`
/// scratch allocation is amortized over `O(log)` rebuilds per solve).
pub fn build_csc_into(dst: &mut VariableIndex, matrix: &ConstraintMatrix, num_vars: usize) {
    crate::trace_scope!("build_csc");
    let nv = num_vars;
    let nc = matrix.num_constraints();

    // Count entries per variable column.
    let mut col_count = vec![0u32; nv];
    for &j in &matrix.col_idx {
        col_count[j as usize] += 1;
    }

    // Prefix sum to get col_start (reusing dst's buffer).
    dst.col_start.clear();
    dst.col_start.reserve(nv + 1);
    dst.col_start.push(0u32);
    for &c in &col_count {
        dst.col_start.push(dst.col_start.last().unwrap() + c);
    }

    // Fill row_idx and the parallel coefficient array (reusing dst's buffers).
    let nnz = matrix.col_idx.len();
    dst.row_idx.clear();
    dst.row_idx.resize(nnz, 0u32);
    dst.coeff.clear();
    dst.coeff.resize(nnz, 0i64);
    let mut fill_pos = dst.col_start[..nv].to_vec();

    for i in 0..nc {
        let start = matrix.row_start[i] as usize;
        let end = matrix.row_start[i + 1] as usize;
        for k in start..end {
            let j = matrix.col_idx[k] as usize;
            let pos = fill_pos[j] as usize;
            dst.row_idx[pos] = i as u32;
            dst.coeff[pos] = matrix.coeff[k];
            fill_pos[j] += 1;
        }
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

    /// Rebuild `self` as `original` with every variable `j` for which
    /// `crisp[j].is_some()` removed from each row — the "permanent constraint
    /// fold behind the wall". A `Some(true)` (fixed-to-1) variable folds its
    /// coefficient into the row's RHS (`rhs -= a_{ij}`); a `Some(false)`
    /// (fixed-to-0) variable simply vanishes (`a·0 = 0`). Unfixed variables
    /// (`None`, or index past `crisp`'s end) are kept.
    ///
    /// **ConstraintId indexing is stable:** every original row keeps its index;
    /// a row all of whose variables are folded becomes empty. Rows are scanned
    /// in storage order and survivors kept in order, so the folded row iterates
    /// its remaining entries in exactly their original relative order (this is
    /// what lets the propagation forcing scans stay bit-identical). Reuses
    /// `self`'s allocations.
    ///
    /// The folded RHS equals `rhs_i − Σ_{j∈crisp, v=1} a_{ij}`, i.e. the
    /// per-constraint residual after the below-wall fixings — so a
    /// `ConstraintSlack` built from the folded matrix is numerically identical
    /// to the closure slack.
    pub fn fold_below_wall_into(&mut self, original: &ConstraintMatrix, crisp: &[Option<bool>]) {
        self.fold_below_wall_masked_into(original, crisp, &[]);
    }

    /// [`fold_below_wall_into`](Self::fold_below_wall_into), additionally
    /// emptying every row `i` with `removed[i]` (rows a dedicated propagator
    /// owns): the row keeps its `ConstraintId` but has no entries and RHS 0, so
    /// the row-by-row propagators and the slack ignore it. `removed` may be
    /// shorter than the number of rows; missing entries read `false`.
    pub fn fold_below_wall_masked_into(
        &mut self,
        original: &ConstraintMatrix,
        crisp: &[Option<bool>],
        removed: &[bool],
    ) {
        self.row_start.clear();
        self.col_idx.clear();
        self.coeff.clear();
        self.rhs.clear();
        self.is_equality.clear();
        self.row_start.push(0);
        let nc = original.num_constraints();
        for i in 0..nc {
            let c = ConstraintId(i as u32);
            if removed.get(i).copied().unwrap_or(false) {
                self.row_start.push(self.col_idx.len() as u32);
                self.rhs.push(0);
                self.is_equality.push(original.is_equality(c));
                continue;
            }
            let mut rhs = original.rhs(c);
            for (j, a) in original.row(c) {
                match crisp.get(j.0 as usize).copied().flatten() {
                    Some(true) => rhs -= a, // fold a·1 into the RHS
                    Some(false) => {}       // a·0 = 0: drop the entry
                    None => {
                        self.col_idx.push(j.0);
                        self.coeff.push(a);
                    }
                }
            }
            self.row_start.push(self.col_idx.len() as u32);
            self.rhs.push(rhs);
            self.is_equality.push(original.is_equality(c));
        }
    }

    /// Number of constraints.
    pub fn num_constraints(&self) -> usize {
        self.is_equality.len()
    }

    /// Total number of stored non-zero entries across all rows.
    pub fn nnz(&self) -> usize {
        self.col_idx.len()
    }

    /// Iterate over `(VarId, coeff)` pairs for constraint `i`.
    pub fn row(&self, i: ConstraintId) -> impl Iterator<Item = (VarId, i64)> + '_ {
        let start = self.row_start[i.0 as usize] as usize;
        let end = self.row_start[i.0 as usize + 1] as usize;
        (start..end).map(|k| (VarId(self.col_idx[k]), self.coeff[k]))
    }

    /// The `k`-th `(VarId, coeff)` entry of constraint `i`, or `None` when `k`
    /// is past the end of the row. Lets a caller remember a position in a row
    /// and re-read it later without walking the row again.
    #[inline]
    pub fn row_entry(&self, i: ConstraintId, k: usize) -> Option<(VarId, i64)> {
        let start = self.row_start[i.0 as usize] as usize;
        let end = self.row_start[i.0 as usize + 1] as usize;
        let at = start.checked_add(k)?;
        (at < end).then(|| (VarId(self.col_idx[at]), self.coeff[at]))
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
    /// Number of constraints containing variable `j` (its column degree), in
    /// O(1). Fixing `j` costs O(degree) twice over — once to patch the slack of
    /// every affected row, once to re-enqueue them — so this is the item count
    /// for the column-indexed charge points.
    pub fn degree(&self, j: VarId) -> u64 {
        let start = self.col_start[j.0 as usize];
        let end = self.col_start[j.0 as usize + 1];
        (end - start) as u64
    }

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
