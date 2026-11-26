//! Incrementally-maintained per-constraint integer slack (§1.1).
//!
//! `prepare_constraint_propagation` historically recomputed three O(nnz) row
//! scans on every propagation: the residual, the `lhs_min`/`lhs_max` bounds, and
//! the forcing scan. Profiling showed that function dominating solve time. This
//! module keeps the integer scalars those scans produce up to date incrementally
//! as variables are fixed and unfixed, so the bound-consistency phase becomes
//! O(1) per constraint touched.
//!
//! For each constraint `i` with rows `a_{ij} x_j {≥,=} rhs_i`:
//!
//! ```text
//! residual[i] = rhs_i − Σ_{j fixed to 1} a_{ij}
//! lhs_max[i]  = Σ_{j unfixed, a_{ij} > 0} a_{ij}
//! lhs_min[i]  = Σ_{j unfixed, a_{ij} < 0} a_{ij}
//! ```
//!
//! from which the bound-consistency tests are:
//!
//! ```text
//! undershoot           ⟺ lhs_max[i] < residual[i]
//! overshoot (equality) ⟺ lhs_min[i] > residual[i]
//! force a_{ij} > 0 → 1 ⟺ lhs_max[i] − a_{ij} < residual[i]
//! force a_{ij} < 0 → 0 ⟺ lhs_max[i] + a_{ij} < residual[i]
//! ```
//!
//! Both the positive forcing test (`lhs_max − a_j < residual`) and the negative
//! one (`lhs_max + a_j < residual`) reduce to `|a_j| > lhs_max − residual`, so
//! `max_abs[i]` (the largest **absolute** coefficient in the row) gates the
//! whole inequality forcing scan: if `lhs_max[i] − max_abs[i] ≥ residual[i]` then
//! no unfixed variable can be forced and the scan can be skipped.
//!
//! Fixing `k` to value `v` changes the scalars of each constraint containing `k`
//! by a closed-form delta (`on_fix`); unfixing reverses it (`on_unfix`). Both are
//! O(degree of `k`) via the coefficient-carrying CSC index.

use crate::model::{ConstraintId, VarId};
use crate::sparse::{ConstraintMatrix, VariableIndex};
use crate::trail::Trail;

/// Per-constraint integer slack scalars, maintained incrementally.
///
/// A row that is empty with right-hand side 0 has every scalar 0, and no
/// column entry reaches it, so they stay 0. When such rows are at least half of
/// all rows (rows a dedicated propagator owns are emptied in the working
/// matrix), the scalars are stored by *slot*: `slot[i]` is row `i`'s position
/// in the arrays, and every such row shares slot 0, which holds zeros.
/// Otherwise the arrays are indexed by row.
pub struct ConstraintSlack {
    /// `rhs_i − Σ_{fixed to 1} a_{ij}`.
    residual: Vec<i64>,
    /// `Σ_{unfixed, a>0} a_{ij}`.
    lhs_max: Vec<i64>,
    /// `Σ_{unfixed, a<0} a_{ij}`.
    lhs_min: Vec<i64>,
    /// Static: largest absolute coefficient `max_j |a_{ij}|` in each row (0 if
    /// the row is empty). Gates the forcing scan.
    max_abs: Vec<i64>,
    /// Whether the three `base_*` arrays are kept. A state that is only ever
    /// restored from another ([`restore_from`](Self::restore_from)), never
    /// reset to empty, does without them ([`new_without_base`](Self::new_without_base)).
    keeps_base: bool,
    /// The empty-trail base state of `residual`, for O(num_constraints) reset.
    base_residual: Vec<i64>,
    /// The empty-trail base state of `lhs_max`.
    base_lhs_max: Vec<i64>,
    /// The empty-trail base state of `lhs_min`.
    base_lhs_min: Vec<i64>,
    /// Whether the arrays are indexed through `slot`.
    compact: bool,
    /// Per row, its slot, when `compact`; empty otherwise.
    slot: Vec<u32>,
    /// Number of rows.
    rows: usize,
    /// Column entries applied by `on_fix` less those reversed by `on_unfix`
    /// (wrapping), since the last reset. The difference between two readings
    /// prices undoing the fixings made in between; it informs a choice only,
    /// never a result.
    entries: u64,
}

/// `(rhs, Σ a⁺, Σ a⁻, max |a|)` of row `c`.
fn row_statics(matrix: &ConstraintMatrix, c: ConstraintId) -> (i64, i64, i64, i64) {
    let (mut lmax, mut lmin, mut mabs) = (0i64, 0i64, 0i64);
    for (_, a) in matrix.row(c) {
        if a > 0 {
            lmax += a;
        } else if a < 0 {
            lmin += a;
        }
        mabs = mabs.max(a.abs());
    }
    (matrix.rhs(c), lmax, lmin, mabs)
}

/// Whether row `c` needs a slot of its own: it has an entry or a nonzero
/// right-hand side.
fn tracked(matrix: &ConstraintMatrix, c: ConstraintId) -> bool {
    matrix.row_len(c) > 0 || matrix.rhs(c) != 0
}

#[cfg(feature = "mem-profile")]
impl ConstraintSlack {
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.residual)
            + vec_bytes(&self.lhs_max)
            + vec_bytes(&self.lhs_min)
            + vec_bytes(&self.max_abs)
            + vec_bytes(&self.base_residual)
            + vec_bytes(&self.base_lhs_max)
            + vec_bytes(&self.base_lhs_min)
            + vec_bytes(&self.slot)
    }
}

impl ConstraintSlack {
    /// Build the slack state for an **empty trail** (no variables fixed).
    ///
    /// Computes the static `max_abs` and the base scalars by one pass over the
    /// matrix. Callers that start from a non-empty trail should follow with
    /// [`rebuild_from_trail`](Self::rebuild_from_trail) or replay `on_fix`.
    pub fn new(matrix: &ConstraintMatrix) -> Self {
        Self::build(matrix, true)
    }

    /// [`new`](Self::new) without the empty-trail base: such a state is set
    /// only by [`restore_from`](Self::restore_from), by `on_fix` / `on_unfix`
    /// and by [`recompute_static_from`](Self::recompute_static_from), and
    /// cannot [`reset_to_empty`](Self::reset_to_empty). Saves three `i64` per
    /// row.
    pub fn new_without_base(matrix: &ConstraintMatrix) -> Self {
        Self::build(matrix, false)
    }

    fn build(matrix: &ConstraintMatrix, keeps_base: bool) -> Self {
        let mut slack = Self {
            residual: Vec::new(),
            lhs_max: Vec::new(),
            lhs_min: Vec::new(),
            max_abs: Vec::new(),
            keeps_base,
            base_residual: Vec::new(),
            base_lhs_max: Vec::new(),
            base_lhs_min: Vec::new(),
            compact: false,
            slot: Vec::new(),
            rows: 0,
            entries: 0,
        };
        slack.recompute_static_from(matrix);
        slack
    }

    /// Recompute the static base (`base_residual`/`base_lhs_max`/`base_lhs_min`
    /// and `max_abs`) from `matrix` in place, and reset the live
    /// `residual`/`lhs_max`/`lhs_min` to that fresh base. O(nnz), reusing all
    /// buffers. Chooses the layout (by row or by slot) afresh.
    ///
    /// Used after a "fold behind the wall" rewrites the working matrix: the
    /// folded matrix's per-row RHS already absorbs the below-wall fixings, so
    /// `ConstraintSlack::new(folded)` — equivalently, this in-place variant —
    /// equals the closure slack. Note `restore_from` does **not** carry
    /// `max_abs`, so this must be called on every slack whose forcing-scan gate
    /// must reflect the folded rows (root and working alike).
    pub fn recompute_static_from(&mut self, matrix: &ConstraintMatrix) {
        let nc = matrix.num_constraints();
        let kept = (0..nc as u32)
            .filter(|&i| tracked(matrix, ConstraintId(i)))
            .count();
        self.rows = nc;
        self.compact = nc > 0 && 2 * kept <= nc;
        self.entries = 0;
        self.slot.clear();
        for v in [
            &mut self.residual,
            &mut self.lhs_max,
            &mut self.lhs_min,
            &mut self.max_abs,
        ] {
            v.clear();
        }
        if self.compact {
            self.slot.reserve(nc);
            self.push_values(0, 0, 0, 0);
        }
        for i in 0..nc {
            let c = ConstraintId(i as u32);
            if self.compact && !tracked(matrix, c) {
                self.slot.push(0);
                continue;
            }
            if self.compact {
                self.slot.push(self.residual.len() as u32);
            }
            let (rhs, lmax, lmin, mabs) = row_statics(matrix, c);
            self.push_values(rhs, lmax, lmin, mabs);
        }
        if self.compact {
            for v in [
                &mut self.residual,
                &mut self.lhs_max,
                &mut self.lhs_min,
                &mut self.max_abs,
            ] {
                if v.capacity() > 2 * v.len() {
                    v.shrink_to_fit();
                }
            }
        }
        if self.keeps_base {
            self.base_residual.clear();
            self.base_residual.extend_from_slice(&self.residual);
            self.base_lhs_max.clear();
            self.base_lhs_max.extend_from_slice(&self.lhs_max);
            self.base_lhs_min.clear();
            self.base_lhs_min.extend_from_slice(&self.lhs_min);
        }
    }

    fn push_values(&mut self, residual: i64, lhs_max: i64, lhs_min: i64, max_abs: i64) {
        self.residual.push(residual);
        self.lhs_max.push(lhs_max);
        self.lhs_min.push(lhs_min);
        self.max_abs.push(max_abs);
    }

    /// Track row `c` of `matrix`, the next one, with `value` giving the
    /// variables fixed in this state. O(row length).
    pub fn push_row(
        &mut self,
        matrix: &ConstraintMatrix,
        c: ConstraintId,
        value: impl Fn(VarId) -> Option<bool>,
    ) {
        debug_assert_eq!(c.0 as usize, self.rows);
        self.rows += 1;
        if self.compact {
            if !tracked(matrix, c) {
                self.slot.push(0);
                return;
            }
            self.slot.push(self.residual.len() as u32);
        }
        let (rhs, lmax, lmin, mabs) = row_statics(matrix, c);
        let (mut residual, mut live_max, mut live_min) = (rhs, 0i64, 0i64);
        for (j, a) in matrix.row(c) {
            match value(j) {
                Some(true) => residual -= a,
                Some(false) => {}
                None if a > 0 => live_max += a,
                None => live_min += a,
            }
        }
        if self.keeps_base {
            self.base_residual.push(rhs);
            self.base_lhs_max.push(lmax);
            self.base_lhs_min.push(lmin);
        }
        self.max_abs.push(mabs);
        self.residual.push(residual);
        self.lhs_max.push(live_max);
        self.lhs_min.push(live_min);
    }

    /// Number of constraints tracked.
    pub fn num_constraints(&self) -> usize {
        self.rows
    }

    /// Length of the arrays: what a copy or a reset of this state touches.
    pub fn stored_rows(&self) -> usize {
        self.residual.len()
    }

    /// Position of row `c` in the arrays.
    #[inline]
    fn at(&self, c: ConstraintId) -> usize {
        if self.compact {
            self.slot[c.0 as usize] as usize
        } else {
            c.0 as usize
        }
    }

    /// `residual[c]`.
    #[inline]
    pub fn residual(&self, c: ConstraintId) -> i64 {
        self.residual[self.at(c)]
    }

    /// `lhs_max[c]`.
    #[inline]
    pub fn lhs_max(&self, c: ConstraintId) -> i64 {
        self.lhs_max[self.at(c)]
    }

    /// `lhs_min[c]`.
    #[inline]
    pub fn lhs_min(&self, c: ConstraintId) -> i64 {
        self.lhs_min[self.at(c)]
    }

    /// `lhs_max[c] − lhs_min[c]`, wrapping. Fixing a variable only lowers
    /// `lhs_max` or raises `lhs_min`, so a row's range equals an earlier
    /// state's exactly when both sides do: the true difference between the two
    /// ranges lies in `[0, 2^64)`, where wrapping is exact.
    #[inline]
    pub fn lhs_range(&self, c: ConstraintId) -> i64 {
        let i = self.at(c);
        self.lhs_max[i].wrapping_sub(self.lhs_min[i])
    }

    /// `true` if the scan of the `≥` side of `c`, its residual raised by `lb`,
    /// is provably redundant: no unfixed variable is forced by `Σ a_j x_j ≥
    /// residual + lb`. Every such test reduces to `|a_j| > lhs_max − residual −
    /// lb`, so none fires once `lhs_max − max_abs ≥ residual + lb`.
    #[inline]
    pub fn max_side_redundant(&self, c: ConstraintId, lb: i64) -> bool {
        let i = self.at(c);
        self.lhs_max[i] - self.max_abs[i] >= self.residual[i] + lb
    }

    /// `true` if the scan of the `≤` side of `c`, `Σ a_j x_j ≤ rhs + allowance`,
    /// is provably redundant: every test reduces to
    /// `|a_j| > residual + allowance − lhs_min`, so none fires once
    /// `lhs_min + max_abs ≤ residual + allowance`.
    #[inline]
    pub fn min_side_redundant(&self, c: ConstraintId, allowance: i64) -> bool {
        let i = self.at(c);
        self.lhs_min[i] + self.max_abs[i] <= self.residual[i].saturating_add(allowance)
    }

    /// Reset every constraint to the empty-trail base state, O(stored rows).
    pub fn reset_to_empty(&mut self) {
        assert!(self.keeps_base, "a slack without its base cannot reset");
        self.residual.copy_from_slice(&self.base_residual);
        self.lhs_max.copy_from_slice(&self.base_lhs_max);
        self.lhs_min.copy_from_slice(&self.base_lhs_min);
        self.entries = 0;
    }

    /// Overwrite this state with a snapshot of `other`, O(num_constraints) and
    /// allocation-free. Used to restore the working slack from the root-closure
    /// snapshot when the trail is reset or truncated back to the root.
    ///
    /// `other` must describe the same matrix (same constraint count); the static
    /// `max_pos` is shared and left untouched.
    pub fn restore_from(&mut self, other: &ConstraintSlack) {
        debug_assert_eq!(self.residual.len(), other.residual.len());
        debug_assert!(self.compact == other.compact && self.slot == other.slot);
        self.residual.copy_from_slice(&other.residual);
        self.lhs_max.copy_from_slice(&other.lhs_max);
        self.lhs_min.copy_from_slice(&other.lhs_min);
        self.entries = other.entries;
    }

    /// The running count of applied column entries; see the field.
    #[inline]
    pub fn entries(&self) -> u64 {
        self.entries
    }

    /// Apply the effect of fixing variable `j` to `value`, updating every
    /// constraint that contains `j`. O(degree of `j`).
    #[inline]
    pub fn on_fix(&mut self, csc: &VariableIndex, j: VarId, value: bool) {
        self.entries = self.entries.wrapping_add(csc.degree(j));
        if self.compact {
            for (c, a) in csc.constraints_of_with_coeff(j) {
                let i = self.slot[c.0 as usize] as usize;
                debug_assert_ne!(i, 0, "a column entry in a row without a slot");
                self.apply(i, a, value, 1);
            }
        } else {
            for (c, a) in csc.constraints_of_with_coeff(j) {
                self.apply(c.0 as usize, a, value, 1);
            }
        }
    }

    /// Reverse the effect of fixing `j` to `value` (i.e. unfix it). O(degree).
    #[inline]
    pub fn on_unfix(&mut self, csc: &VariableIndex, j: VarId, value: bool) {
        self.entries = self.entries.wrapping_sub(csc.degree(j));
        if self.compact {
            for (c, a) in csc.constraints_of_with_coeff(j) {
                let i = self.slot[c.0 as usize] as usize;
                debug_assert_ne!(i, 0, "a column entry in a row without a slot");
                self.apply(i, a, value, -1);
            }
        } else {
            for (c, a) in csc.constraints_of_with_coeff(j) {
                self.apply(c.0 as usize, a, value, -1);
            }
        }
    }

    /// Subtract (`sign` 1) or add back (`sign` −1) entry `a` of a variable set
    /// to `value`, at position `i`.
    #[inline(always)]
    fn apply(&mut self, i: usize, a: i64, value: bool, sign: i64) {
        let d = sign * a;
        if value {
            self.residual[i] -= d;
        }
        if a > 0 {
            self.lhs_max[i] -= d;
        } else {
            self.lhs_min[i] -= d;
        }
    }

    /// Recompute the scalars to match the given trail exactly: reset to base and
    /// replay every fixed literal. O(fixed-variable degree sum).
    pub fn rebuild_from_trail(&mut self, csc: &VariableIndex, trail: &Trail) {
        self.reset_to_empty();
        for j in trail.iter() {
            if let Some(v) = trail.value(j) {
                self.on_fix(csc, j, v);
            }
        }
    }

    /// Recompute `(residual, lhs_max, lhs_min)` for one constraint directly from
    /// the matrix and trail. Used only by debug assertions and tests to verify
    /// the incremental state has not drifted.
    pub fn recompute_one(
        matrix: &ConstraintMatrix,
        trail: &Trail,
        c: ConstraintId,
    ) -> (i64, i64, i64) {
        let mut residual = matrix.rhs(c);
        let mut lhs_max = 0i64;
        let mut lhs_min = 0i64;
        for (j, a) in matrix.row(c) {
            if trail.is_fixed(j) {
                if trail.value(j) == Some(true) {
                    residual -= a;
                }
            } else if a > 0 {
                lhs_max += a;
            } else if a < 0 {
                lhs_min += a;
            }
        }
        (residual, lhs_max, lhs_min)
    }

    /// Debug-only consistency check: assert every constraint's incremental
    /// scalars equal a fresh recomputation from `trail`.
    #[cfg(debug_assertions)]
    pub fn assert_consistent(&self, matrix: &ConstraintMatrix, trail: &Trail) {
        for i in 0..self.num_constraints() {
            let c = ConstraintId(i as u32);
            let (r, lmax, lmin) = Self::recompute_one(matrix, trail, c);
            debug_assert_eq!(self.residual(c), r, "residual drift at {c:?}");
            debug_assert_eq!(self.lhs_max(c), lmax, "lhs_max drift at {c:?}");
            debug_assert_eq!(self.lhs_min(c), lmin, "lhs_min drift at {c:?}");
        }
    }
}
