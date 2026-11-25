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
///
/// Each column lists its rows in increasing order. A built index stores its
/// columns back to back with no spare room; [`append_row`](Self::append_row)
/// adds a row after the existing ones by moving a full column to the end of
/// the arrays with room to grow, and compacts once moved-out space exceeds
/// the live entries.
#[cfg(feature = "mem-profile")]
impl ConstraintMatrix {
    /// Heap bytes held (capacity).
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.row_start)
            + vec_bytes(&self.col_idx)
            + vec_bytes(&self.coeff)
            + vec_bytes(&self.rhs)
            + vec_bytes(&self.is_equality)
    }
}

#[cfg(feature = "mem-profile")]
impl VariableIndex {
    /// Heap bytes held (capacity).
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.col)
            + vec_bytes(&self.cap_end)
            + vec_bytes(&self.row_idx)
            + vec_bytes(&self.coeff)
    }
}

#[derive(Clone)]
pub struct VariableIndex {
    /// `col[j] = [start, end]`: the range in `row_idx` for variable `j`.
    col: Vec<[u32; 2]>,
    /// The end of the room reserved for each column, `≥ col[j][1]`. Empty
    /// until the first [`append_row`](Self::append_row): a built index has
    /// no spare room.
    cap_end: Vec<u32>,
    /// Constraint indices for each entry.
    row_idx: Vec<u32>,
    /// Coefficient `a_{i,j}` for each entry, parallel to `row_idx`. Lets a
    /// consumer recover the coefficient of variable `j` in each of its
    /// constraints without re-scanning the CSR row (needed for incremental
    /// per-constraint slack maintenance, §1.1).
    coeff: Vec<i64>,
    /// Entries left behind by moved columns.
    garbage: usize,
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
        col: Vec::new(),
        cap_end: Vec::new(),
        row_idx: Vec::new(),
        coeff: Vec::new(),
        garbage: 0,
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

    // Prefix sum to get each column's range (reusing dst's buffer).
    dst.col.clear();
    dst.col.reserve(nv);
    let mut next = 0u32;
    for &c in &col_count {
        dst.col.push([next, next + c]);
        next += c;
    }
    dst.cap_end.clear();
    dst.garbage = 0;

    // Fill row_idx and the parallel coefficient array (reusing dst's buffers).
    let nnz = matrix.col_idx.len();
    dst.row_idx.clear();
    dst.row_idx.resize(nnz, 0u32);
    dst.coeff.clear();
    dst.coeff.resize(nnz, 0i64);
    let mut fill_pos: Vec<u32> = dst.col.iter().map(|c| c[0]).collect();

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

    /// Replace row `i` with `terms` (zero coefficients dropped), `rhs` and
    /// `is_equality`, keeping every row's index. Costs the entries after the
    /// row: the entries are moved, and the later rows' offsets shifted.
    pub fn replace_row(
        &mut self,
        i: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) {
        let r = i.0 as usize;
        let start = self.row_start[r] as usize;
        let end = self.row_start[r + 1] as usize;
        let kept = terms.iter().filter(|&&(_, c)| c != 0);
        self.col_idx
            .splice(start..end, kept.clone().map(|&(v, _)| v.0));
        self.coeff.splice(start..end, kept.map(|&(_, c)| c));
        let new_end =
            self.col_idx.len() - (self.row_start[self.row_start.len() - 1] as usize - end);
        if new_end != end {
            for k in &mut self.row_start[r + 1..] {
                *k = (*k as usize + new_end - end) as u32;
            }
        }
        self.rhs[r] = rhs;
        self.is_equality[r] = is_equality;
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
        for i in 0..original.num_constraints() {
            let removed = removed.get(i).copied().unwrap_or(false);
            self.push_folded_row(original, ConstraintId(i as u32), crisp, removed);
        }
    }

    /// Append row `c` of `original` folded as by
    /// [`fold_below_wall_masked_into`](Self::fold_below_wall_masked_into):
    /// empty with RHS 0 when `removed`, otherwise without the variables
    /// `crisp` fixes, the ones at 1 moved into the RHS.
    pub fn push_folded_row(
        &mut self,
        original: &ConstraintMatrix,
        c: ConstraintId,
        crisp: &[Option<bool>],
        removed: bool,
    ) {
        if removed {
            self.row_start.push(self.col_idx.len() as u32);
            self.rhs.push(0);
            self.is_equality.push(original.is_equality(c));
            return;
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

    /// The column of every stored entry, row after row.
    pub fn col_indices(&self) -> &[u32] {
        &self.col_idx
    }

    /// Release the spare capacity of every buffer.
    pub fn shrink_to_fit(&mut self) {
        self.row_start.shrink_to_fit();
        self.col_idx.shrink_to_fit();
        self.coeff.shrink_to_fit();
        self.rhs.shrink_to_fit();
        self.is_equality.shrink_to_fit();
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
        self.col.len()
    }

    /// Add an empty column, the variable `num_vars()` (a column added during
    /// a run). It has no room reserved: the first row that mentions it moves
    /// it to the end, as [`append_row`](Self::append_row) moves a full column.
    pub fn push_column(&mut self) {
        let at = u32::try_from(self.row_idx.len()).expect("CSC entries must fit in u32");
        self.col.push([at, at]);
        if !self.cap_end.is_empty() {
            self.cap_end.push(at);
        }
    }

    /// Add row `c`, which must come after every row already indexed, with
    /// its `(VarId, coeff)` entries. Each entry goes after the rows its
    /// column already lists, so every column stays in increasing row order,
    /// as [`build_csc`] would leave it. Returns the number of entries
    /// written, counting those of the columns moved to make room.
    pub fn append_row(
        &mut self,
        c: ConstraintId,
        entries: impl Iterator<Item = (VarId, i64)>,
    ) -> u64 {
        if self.cap_end.is_empty() {
            self.cap_end.extend(self.col.iter().map(|c| c[1]));
        }
        let mut written = 0u64;
        for (j, a) in entries {
            let j = j.0 as usize;
            let [start, end] = self.col[j];
            if end == self.cap_end[j] {
                // Move the column to the end with room for as many again.
                let len = (end - start) as usize;
                let room = (2 * len).max(4);
                let at = self.row_idx.len();
                self.row_idx
                    .extend_from_within(start as usize..end as usize);
                self.coeff.extend_from_within(start as usize..end as usize);
                self.row_idx.resize(at + room, 0);
                self.coeff.resize(at + room, 0);
                self.garbage += (self.cap_end[j] - start) as usize;
                let at = u32::try_from(at).expect("CSC entries must fit in u32");
                let cap = u32::try_from(at as usize + room).expect("CSC entries must fit in u32");
                self.col[j] = [at, at + len as u32];
                self.cap_end[j] = cap;
                written += len as u64;
            }
            let e = self.col[j][1] as usize;
            self.row_idx[e] = c.0;
            self.coeff[e] = a;
            self.col[j][1] += 1;
            written += 1;
        }
        if self.garbage > self.row_idx.len() / 2 {
            written += self.compact();
        }
        written
    }

    /// Store the columns back to back again, keeping the room each moved
    /// column has. Returns the number of entries copied.
    fn compact(&mut self) -> u64 {
        let mut row_idx = Vec::with_capacity(self.row_idx.len() - self.garbage);
        let mut coeff = Vec::with_capacity(row_idx.capacity());
        for (j, span) in self.col.iter_mut().enumerate() {
            let [start, end] = *span;
            let at = row_idx.len();
            row_idx.extend_from_slice(&self.row_idx[start as usize..end as usize]);
            coeff.extend_from_slice(&self.coeff[start as usize..end as usize]);
            let room = (self.cap_end[j] - end) as usize;
            row_idx.resize(row_idx.len() + room, 0);
            coeff.resize(coeff.len() + room, 0);
            *span = [at as u32, (at + (end - start) as usize) as u32];
            self.cap_end[j] = row_idx.len() as u32;
        }
        self.row_idx = row_idx;
        self.coeff = coeff;
        self.garbage = 0;
        self.row_idx.len() as u64
    }

    /// Number of constraints containing variable `j` (its column degree), in
    /// O(1). Fixing `j` costs O(degree) twice over — once to patch the slack of
    /// every affected row, once to re-enqueue them — so this is the item count
    /// for the column-indexed charge points.
    #[inline]
    pub fn degree(&self, j: VarId) -> u64 {
        let [start, end] = self.col[j.0 as usize];
        (end - start) as u64
    }

    /// Iterate over `ConstraintId`s that contain variable `j`.
    #[inline]
    pub fn constraints_of(&self, j: VarId) -> impl Iterator<Item = ConstraintId> + '_ {
        let [start, end] = self.col[j.0 as usize];
        self.row_idx[start as usize..end as usize]
            .iter()
            .map(|&i| ConstraintId(i))
    }

    /// Iterate over `(ConstraintId, coeff)` pairs for the constraints that
    /// contain variable `j`, where `coeff` is `a_{i,j}`. Used to apply the
    /// incremental slack delta to each affected constraint when `j` is
    /// fixed or unfixed (§1.1).
    #[inline]
    pub fn constraints_of_with_coeff(
        &self,
        j: VarId,
    ) -> impl Iterator<Item = (ConstraintId, i64)> + '_ {
        let [start, end] = self.col[j.0 as usize];
        let (start, end) = (start as usize, end as usize);
        self.row_idx[start..end]
            .iter()
            .zip(&self.coeff[start..end])
            .map(|(&i, &a)| (ConstraintId(i), a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Appending rows one at a time gives the same columns as building the
    /// index from the whole matrix, through moves and compactions.
    #[test]
    fn append_row_matches_build() {
        let nv = 7;
        let mut matrix = ConstraintMatrix::empty();
        matrix.push_row(&[(VarId(0), 1), (VarId(3), 2)], 1, false);
        matrix.push_row(&[(VarId(3), -1), (VarId(5), 4)], 0, true);
        let mut csc = build_csc(&matrix, nv);
        for k in 0..60u32 {
            let terms: Vec<(VarId, i64)> = (0..nv as u32)
                .filter(|j| (k * 7 + j * 3) % 5 < 2 || *j == 3)
                .map(|j| (VarId(j), i64::from(k) - i64::from(j)))
                .collect();
            matrix.push_row(&terms, 0, false);
            let c = ConstraintId(matrix.num_constraints() as u32 - 1);
            csc.append_row(c, matrix.row(c));
            let fresh = build_csc(&matrix, nv);
            for j in 0..nv as u32 {
                let got: Vec<_> = csc.constraints_of_with_coeff(VarId(j)).collect();
                let want: Vec<_> = fresh.constraints_of_with_coeff(VarId(j)).collect();
                assert_eq!(got, want, "column {j} after row {k}");
                assert_eq!(csc.degree(VarId(j)), fresh.degree(VarId(j)));
            }
        }
    }
}
