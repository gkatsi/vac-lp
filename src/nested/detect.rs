//! Finding the rows whose supports nest, and building the derived rows.
//!
//! The model is read through the root closure: a row's *support* is the set
//! of literals it has on the variables the closure leaves free, `x_j` for a
//! positive coefficient and its complement for a negative one, so that every
//! row reads `Σ_ℓ a_ℓ ℓ ≥ B` with `a_ℓ > 0`. Row `T` nests in row `S` when
//! its support is a subset of `S`'s.
//!
//! **Search.** Each support gets a 128-bit signature, one hashed bit per
//! literal, so a superset's signature is a superset of the bits. A literal's
//! column lists the rows containing it with their support sizes and
//! signatures, sorted by both. For `T`, the column of its rarest literal is
//! scanned from the rows of `T`'s size and signature on: a row of the same
//! size contains `T` only if its support is the same. The signature test
//! discards most of the longer rows at once, and the survivors are checked
//! exactly.
//!
//! **Chains.** For a head `S` with nested rows `T_1, T_2, …`, the derived rows
//! are built greedily: the remainder `R = Q·S − Σ P_i·T_i` starts at `S`, and
//! each step subtracts the member `T` with the largest `k·B_T`, where `k` is
//! the largest multiple of `T` the remainder's coefficients allow
//! (`k·a_ℓ(T) ≤ R_ℓ` on `T`'s support). Every prefix is a derived row, so a
//! partition `S = T_1 ⊔ T_2 ⊔ T_3` yields `S − T_1`, `S − T_1 − T_2` and
//! `S − T_1 − T_2 − T_3`.

use super::NestedStats;
use super::rows::{DerivedRows, Weighted};
use crate::model::{ConstraintId, VarId};
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    NESTED_CHAIN_ALPHA, NESTED_CONTAIN_ALPHA, NESTED_INDEX_ALPHA, NESTED_LOOKUP_ALPHA,
    NESTED_NEAR_CHAIN_ALPHA, NESTED_NEAR_CONTAIN_ALPHA, NESTED_NEAR_LOOKUP_ALPHA,
    NESTED_NEAR_SEARCH_ALPHA, NESTED_RAREST_ALPHA, NESTED_SEARCH_ALPHA,
};
use crate::trail::Trail;
use std::ops::Range;

/// Limits of the search, so that a model with many rows over few literals
/// cannot make detection quadratic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetectLimits {
    /// Rows nesting in one head that the chain chooses from.
    pub max_candidates: usize,
    /// Members of one chain.
    pub max_members: usize,
    /// Supersets recorded for one nested row.
    pub max_supersets: usize,
    /// Work of the search, and separately of the chains, in row entries
    /// read per entry of the matrix.
    pub work_per_entry: u64,
    /// Also count the pairs one or two literals short of nesting.
    ///
    /// *Tooling* (`--count-near-nesting`): a statistic only.
    pub count_near: bool,
    /// Also chain rows at most this many literals short of nesting in a
    /// head; 0 builds exact nestings only. The literals left over stay in the
    /// derived row.
    ///
    /// *Experimental*, 0 by default (`--near-nesting`). docs/NOTEBOOK.md, "Rows
    /// derived from nested supports": near pairs stay off by default.
    pub near_missing: usize,
    /// Near supersets recorded for one row.
    pub max_near_supersets: usize,
    /// Also detect exact nestings at fixpoints above the root, on the rows
    /// read through the fixings of the pass, while detection at fixpoints has
    /// used at most this percentage of the solve's ticks plus
    /// [`fixpoint_free`](Self::fixpoint_free) times the cost of the first
    /// one; 0 never detects there. A detection has no limit on its work.
    ///
    /// *Experimental*, 0 by default (`--fixpoint-nesting`; the other
    /// `fixpoint_*` fields are its parameters, `--fixpoint-*`). docs/NOTEBOOK.md,
    /// "Rows derived from nested supports": detection at fixpoints stays off
    /// by default; `--fixpoint-nesting 100` turns it on with the chosen
    /// parameters.
    pub fixpoint_percent: u64,
    /// Detections at fixpoints allowed beyond the percentage, counted in
    /// the cost of the first, until one of them finds no new row.
    pub fixpoint_free: u64,
    /// Past those, detect at a fixpoint only while the bound's relative gain
    /// since the last detection is at least this many thousandths of the
    /// ticks' relative growth over the same span; 0 does not check.
    pub fixpoint_progress: u64,
    /// Rows found at fixpoints kept before a reduction to the most active
    /// half; 0 keeps them all. The cap grows by
    /// [`fixpoint_cap_growth`](Self::fixpoint_cap_growth) at each reduction.
    pub fixpoint_cap: u64,
    pub fixpoint_cap_growth: u64,
    /// A growth of the root closure reruns detection only while detection
    /// has used at most this percentage of the solve's ticks. The first
    /// detection always runs.
    pub redetect_percent: u64,
    /// Detect at the root only once the first run of the θ schedule ends,
    /// and only if another run may follow, instead of before F∅IC. The rows
    /// serve the runs that follow anyway; only when the solve would end
    /// there, after the stall oracle and the perturbations, do they earn a
    /// run of their own. The bound starts to move without paying for
    /// detection first, and a solve that ends within its first run never
    /// pays for it.
    ///
    /// *Experimental*, off by default (`--nested-defer`). docs/NOTEBOOK.md,
    /// "Nested-row detection at the root: its cost, and deferring it": root
    /// detection is a median 22–27 % of the ticks on PB25 and MSE24, and
    /// deferring it reaches a share of the gap in 0.31–0.46 of the time, but
    /// loses the bound where the rows force only in the first run. The
    /// default is to be settled by the final ablation runs.
    pub defer_root: bool,
    /// Also merge rows modulo the equivalences that exact two-literal rows
    /// state (docs/ALGORITHM.md §7.7).
    ///
    /// *Experimental*, off by default (`--merge-equivalent`). docs/NOTEBOOK.md,
    /// "Why the Farkas oracle is still infeasible": stays in, off, until
    /// conflict analysis reasons on integers.
    pub merge_equivalent: bool,
    /// At fixpoints, also detect nestings modulo the equivalences that the
    /// pass's two-literal rows state: each literal is read as its class's
    /// representative, and the derived row adds the two-literal rows that
    /// move it there (docs/ALGORITHM.md §7.6). Needs `fixpoint_percent`.
    ///
    /// *Experimental*, off by default (`--fixpoint-nesting-equivalent`).
    /// docs/NOTEBOOK.md, "Nesting modulo equivalences at fixpoints".
    pub fixpoint_equivalent: bool,
}

impl Default for DetectLimits {
    fn default() -> Self {
        Self {
            max_candidates: 32,
            max_members: 8,
            max_supersets: 64,
            work_per_entry: 8,
            count_near: false,
            near_missing: 0,
            max_near_supersets: 8,
            fixpoint_percent: 0,
            fixpoint_free: 4,
            fixpoint_progress: 5,
            fixpoint_cap: 100,
            fixpoint_cap_growth: 15,
            redetect_percent: 1,
            defer_root: false,
            merge_equivalent: false,
            fixpoint_equivalent: false,
        }
    }
}

/// Coefficients and weights stay below this, so that sums and products in the
/// bounds and in conflict analysis do not overflow.
pub(super) const MAX_MAGNITUDE: i64 = 1 << 40;

/// Rows read through a closure, as literals with magnitudes: row `r` is
/// `lits[start[r]..start[r + 1]]` with right-hand side `rhs[r]`.
#[derive(Debug, Default)]
pub struct Supports {
    start: Vec<u32>,
    lits: Vec<u32>,
    mags: Vec<i64>,
    rhs: Vec<i64>,
    equality: Vec<bool>,
}

impl Supports {
    /// Entries over every row.
    pub fn num_entries(&self) -> usize {
        self.lits.len()
    }

    /// Row `r`'s entries `(j, a_j)`.
    pub fn row(&self, r: ConstraintId) -> impl Iterator<Item = (VarId, i64)> + '_ {
        let r = r.0 as usize;
        let range = self.start[r] as usize..self.start[r + 1] as usize;
        self.lits[range.clone()]
            .iter()
            .zip(&self.mags[range])
            .map(|(&l, &m)| (VarId(l / 2), if l & 1 == 1 { -m } else { m }))
    }

    /// Row `r`'s right-hand side, less the closure's contribution.
    pub fn rhs(&self, r: ConstraintId) -> i64 {
        self.rhs[r.0 as usize]
    }

    pub fn is_equality(&self, r: ConstraintId) -> bool {
        self.equality[r.0 as usize]
    }

    pub fn num_rows(&self) -> usize {
        self.rhs.len()
    }

    /// Row `r`'s number of entries.
    pub fn row_len(&self, r: ConstraintId) -> usize {
        let r = r.0 as usize;
        (self.start[r + 1] - self.start[r]) as usize
    }
}

/// Classes of equivalent variables: each variable's representative
/// (`u32::MAX` outside every class) and whether it is the representative's
/// complement.
#[derive(Clone, Copy)]
pub struct Substitution<'a> {
    pub root: &'a [u32],
    pub parity: &'a [bool],
}

/// The search over one model, with its reusable buffers.
#[derive(Default)]
pub struct Detector {
    num_vars: usize,
    /// Rows left out: those another propagator family owns.
    excluded: Vec<bool>,
    /// Supports, by row: `lits[start[r]..start[r + 1]]` with magnitudes.
    start: Vec<u32>,
    lits: Vec<u32>,
    mags: Vec<i64>,
    /// Per row: signature, `B` over the support, `b'` (the right-hand side
    /// less the closure's contribution), whether it is an equality.
    sig: Vec<u128>,
    degree: Vec<i64>,
    reduced_rhs: Vec<i64>,
    equality: Vec<bool>,
    /// Literal columns of `(support size, row, folded signature)`, sorted by
    /// support size, folded signature ([`fold`]) and row, all in the entry:
    /// 16 bytes instead of 32 with the full signature, which is read from
    /// `sig` only for a candidate the fold does not reject. The index has an
    /// entry per literal occurrence of the model.
    col_start: Vec<u32>,
    col: Vec<(u32, u32, u64)>,
    /// `T`'s literals, while it is the query.
    in_query: StampSet<u32>,
    seen: StampSet<u32>,
    /// Nesting pairs `(S, near, T)`, `near` for a pair short of nesting.
    pairs: Vec<(u32, bool, u32)>,
    /// The remainder of a chain, by position in the head's support, then
    /// the members' literals outside it (`extra`), in order of position.
    remainder: Vec<i64>,
    extra: Vec<u32>,
    pos_of_lit: Vec<u32>,
    members: Vec<Weighted>,
    used: Vec<bool>,
    /// The nested rows of the head being chained.
    candidates: Vec<u32>,
    /// The row that last read each variable, to find a row with two
    /// variables of one class.
    mark: Vec<u32>,
}

fn lit(j: VarId, a: i64) -> u32 {
    2 * j.0 + u32::from(a < 0)
}

fn bit(l: u32) -> u128 {
    1u128 << ((u64::from(l).wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 57)
}

/// A signature folded to 64 bits, the OR of its halves. A folded bit `T`
/// has and `S` lacks is at least one full bit `T` has and `S` lacks, so the
/// folded count of `T`'s bits missing from `S` never exceeds the full count.
fn fold(sig: u128) -> u64 {
    (sig as u64) | ((sig >> 64) as u64)
}

fn gcd(mut a: i64, mut b: i64) -> i64 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Detector {
    /// A search over `num_vars` variables that leaves out the rows marked in
    /// `excluded`.
    pub fn new(num_vars: usize, excluded: Vec<bool>) -> Self {
        Self {
            num_vars,
            excluded,
            ..Self::default()
        }
    }

    /// Free the index and the search's buffers, keeping the configuration.
    /// Each detection rebuilds them from scratch, and detection is rare, so
    /// holding them between detections only costs memory: on large models the
    /// index is as large as the matrix it was built from.
    pub fn release(&mut self) {
        *self = Self::new(self.num_vars, std::mem::take(&mut self.excluded));
    }

    /// Rebuild `out` for `matrix` read through the closure on `root_trail`.
    pub fn detect(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        limits: &DetectLimits,
        ticks: &mut TickCounter,
        out: &mut DerivedRows,
        stats: &mut NestedStats,
    ) {
        crate::trace_scope!("nested_detect");
        let nc = matrix.num_constraints();
        out.clear(nc);
        self.index(
            nc,
            |r| {
                let c = ConstraintId(r as u32);
                Some((matrix.row(c), matrix.rhs(c), matrix.is_equality(c)))
            },
            root_trail,
            None,
            ticks,
        );
        let budget = limits
            .work_per_entry
            .saturating_mul(matrix.nnz() as u64)
            .saturating_add(1 << 16);
        self.detect_indexed(limits, budget, ticks, out, stats);
    }

    /// Move the supports of the last [`detect`](Self::detect) into `base`:
    /// the rows read through the root closure. The detector keeps no copy;
    /// the next detection rebuilds them.
    pub fn save_supports(&mut self, base: &mut Supports) {
        std::mem::swap(&mut base.start, &mut self.start);
        std::mem::swap(&mut base.lits, &mut self.lits);
        std::mem::swap(&mut base.mags, &mut self.mags);
        std::mem::swap(&mut base.rhs, &mut self.reduced_rhs);
        std::mem::swap(&mut base.equality, &mut self.equality);
    }

    /// Rebuild `out` with the exact nestings of the rows in `base` read
    /// through the fixings on `trail`, with no limit on the work. With
    /// `subst`, each variable is read as its class's representative, and a
    /// row with two variables of one class is left out.
    #[allow(clippy::too_many_arguments)]
    pub fn detect_reduced(
        &mut self,
        base: &Supports,
        trail: &Trail,
        subst: Option<Substitution<'_>>,
        limits: &DetectLimits,
        ticks: &mut TickCounter,
        out: &mut DerivedRows,
        stats: &mut NestedStats,
    ) {
        crate::trace_scope!("nested_fixpoint_detect");
        let nc = base.rhs.len();
        out.clear(nc);
        self.index(
            nc,
            |r| {
                let c = ConstraintId(r as u32);
                Some((base.row(c), base.rhs(c), base.equality[r]))
            },
            trail,
            subst,
            ticks,
        );
        let limits = DetectLimits {
            count_near: false,
            near_missing: 0,
            ..*limits
        };
        self.detect_indexed(&limits, u64::MAX, ticks, out, stats);
    }

    /// Search the indexed supports and build the chains into `out`.
    fn detect_indexed(
        &mut self,
        limits: &DetectLimits,
        budget: u64,
        ticks: &mut TickCounter,
        out: &mut DerivedRows,
        stats: &mut NestedStats,
    ) {
        let nc = self.reduced_rhs.len();
        let nv = self.num_vars;
        // The search and the chains each get the budget, so that a long
        // search still leaves its pairs built. Near pairs are searched and
        // chained on budgets of their own, so they never cost an exact pair.
        self.pairs.clear();
        let searched = {
            crate::trace_scope!("nested_search");
            self.search(nc, nv, 0, limits, budget, ticks, stats)
        };
        let near_missing = if limits.count_near { 2 } else { 0 }.max(limits.near_missing);
        let near_searched = near_missing == 0 || {
            crate::trace_scope!("nested_near_search");
            self.search(nc, nv, near_missing, limits, budget, ticks, stats)
        };
        self.pairs.sort_unstable();
        let (chained, near_chained) = self.build_chains(limits, budget, ticks, out);
        stats.budget_exhausted |= !(searched && chained);
        stats.near_budget_exhausted |= !(near_searched && near_chained);
        out.finish();
        stats.detections += 1;
        stats.pairs = self.pairs.iter().filter(|&&(_, near, _)| !near).count() as u64;
        stats.combinations = out.len() as u64;
        stats.heads = out.heads().len() as u64;
    }

    /// The supports, their signatures and the literal columns.
    fn index<I: Iterator<Item = (VarId, i64)>>(
        &mut self,
        nc: usize,
        mut row: impl FnMut(usize) -> Option<(I, i64, bool)>,
        trail: &Trail,
        subst: Option<Substitution<'_>>,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("nested_index");
        let nv = self.num_vars;
        if subst.is_some() {
            self.mark.clear();
            self.mark.resize(nv, u32::MAX);
        }
        self.equality.clear();
        self.start.clear();
        self.lits.clear();
        self.mags.clear();
        self.sig.clear();
        self.degree.clear();
        self.reduced_rhs.clear();
        self.start.push(0);
        for r in 0..nc {
            let mut fixed = 0i64;
            let mut negative = 0i64;
            let mut sig = 0u128;
            let source = if self.excluded.get(r).copied().unwrap_or(false) {
                None
            } else {
                row(r)
            };
            let mut ok = source.is_some();
            let (mut rhs, mut equality) = (0, false);
            if let Some((entries, b, eq)) = source {
                (rhs, equality) = (b, eq);
                for (j, a) in entries {
                    match trail.value(j) {
                        Some(true) => fixed = fixed.saturating_add(a),
                        Some(false) => {}
                        None => {
                            // `a·x_j` over `x_j = 1 − x_r` is `a − a·x_r`.
                            let (j, a) = match subst {
                                Some(s) if s.root[j.0 as usize] != u32::MAX => {
                                    let r = VarId(s.root[j.0 as usize]);
                                    if s.parity[j.0 as usize] {
                                        fixed = fixed.saturating_add(a);
                                        (r, -a)
                                    } else {
                                        (r, a)
                                    }
                                }
                                _ => (j, a),
                            };
                            if subst.is_some() {
                                let m = &mut self.mark[j.0 as usize];
                                if *m == r as u32 {
                                    ok = false;
                                }
                                *m = r as u32;
                            }
                            let l = lit(j, a);
                            self.lits.push(l);
                            self.mags.push(a.abs());
                            sig |= bit(l);
                            if a < 0 {
                                negative = negative.saturating_add(-a);
                            }
                        }
                    }
                }
                ok &= fixed != i64::MAX && fixed != i64::MIN;
            }
            if !ok {
                self.lits.truncate(self.start[r] as usize);
                self.mags.truncate(self.start[r] as usize);
                sig = 0;
            }
            let reduced = rhs.saturating_sub(fixed);
            self.equality.push(equality);
            self.start.push(self.lits.len() as u32);
            self.sig.push(sig);
            self.reduced_rhs.push(reduced);
            self.degree.push(reduced.saturating_add(negative));
        }
        // Literal columns, sorted by support size.
        self.col_start.clear();
        self.col_start.resize(2 * nv + 1, 0);
        for &l in &self.lits {
            self.col_start[l as usize + 1] += 1;
        }
        for i in 0..2 * nv {
            self.col_start[i + 1] += self.col_start[i];
        }
        self.col.clear();
        self.col.resize(self.lits.len(), (0, 0, 0));
        let mut fill: Vec<u32> = self.col_start[..2 * nv].to_vec();
        for r in 0..nc {
            for &l in &self.lits[self.start[r] as usize..self.start[r + 1] as usize] {
                let size = self.start[r + 1] - self.start[r];
                self.col[fill[l as usize] as usize] = (size, r as u32, fold(self.sig[r]));
                fill[l as usize] += 1;
            }
        }
        for l in 0..2 * nv as u32 {
            let column = self.column(l);
            self.col[column].sort_unstable_by_key(|&(size, r, f)| (size, f, r));
        }
        let entries = self.lits.len() as u64;
        crate::charge_span!(
            ticks,
            NESTED_INDEX_ALPHA * (entries + nc as u64),
            "nested_index",
            items = entries + nc as u64
        );
    }

    fn column(&self, l: u32) -> std::ops::Range<usize> {
        self.col_start[l as usize] as usize..self.col_start[l as usize + 1] as usize
    }

    fn support(&self, r: usize) -> std::ops::Range<usize> {
        self.start[r] as usize..self.start[r + 1] as usize
    }

    /// Add the nesting pairs to `pairs`: the exact ones with `max_missing`
    /// 0, otherwise the pairs at most that many literals short. Returns
    /// whether the search finished within `budget`.
    #[allow(clippy::too_many_arguments)]
    fn search(
        &mut self,
        nc: usize,
        nv: usize,
        max_missing: usize,
        limits: &DetectLimits,
        budget: u64,
        ticks: &mut TickCounter,
        stats: &mut NestedStats,
    ) -> bool {
        self.in_query.resize(2 * nv);
        self.seen.resize(nc);
        // Literals of a queried row looked up in their columns, column entries
        // read, and support entries tested for containment in `T`.
        let mut lookups = 0u64;
        // Binary-search probes of those lookups: a lookup's cost follows the
        // length of the column it searches.
        let mut probes = 0u64;
        let mut work = 0u64;
        let mut tested = 0u64;
        let mut complete = true;
        let mut rarest: Vec<(usize, u32, Range<usize>, Range<usize>)> = Vec::new();
        // A pair `m` literals short of nesting has one of `T`'s `m + 1`
        // rarest literals, and misses at most `m` signature bits.
        for t in 0..nc {
            let len_t = self.support(t).len();
            // A row the closure satisfies requires nothing of a superset.
            if len_t < 2 || self.degree[t] <= 0 {
                continue;
            }
            if work + lookups + tested > budget {
                complete = false;
                break;
            }
            self.in_query.clear();
            for i in self.support(t) {
                self.in_query.insert(self.lits[i] as usize);
            }
            let sig_t = self.sig[t];
            let fold_t = fold(sig_t);
            // The candidates in each column: rows with `T`'s support size and
            // signature, then the longer rows. Counting near pairs, every row
            // that could miss up to `max_missing` of `T`'s literals and add one.
            let near = max_missing > 0;
            let len = len_t as u32;
            let min_size = len + 1 - max_missing.min(len_t) as u32;
            rarest.clear();
            // The candidates of a literal's column, as two ranges.
            let candidates = |column: Range<usize>, probes: &mut u64| {
                let base = column.start;
                let column = &self.col[column];
                *probes += u64::from(usize::BITS - column.len().leading_zeros());
                let longer = base + column.partition_point(|&(size, _, _)| size < min_size);
                let same = if near {
                    longer..longer
                } else {
                    // The rows of `T`'s size and fold: those of `T`'s
                    // signature and, rarely, others the search skips.
                    let from = column.partition_point(|&(size, _, f)| (size, f) < (len, fold_t));
                    let to = column.partition_point(|&(size, _, f)| (size, f) <= (len, fold_t));
                    base + from..base + to
                };
                let end = base + column.len();
                (same.len() + end - longer, same, longer..end)
            };
            if near {
                // Every one of the `m + 1` columns searched must be a rarest
                // by its candidates: the near pairs are taken from all of them.
                for &l in &self.lits[self.support(t)] {
                    let (count, same, longer) = candidates(self.column(l), &mut probes);
                    rarest.push((count, l, same, longer));
                }
                rarest.sort_unstable_by_key(|&(count, l, _, _)| (count, l));
                rarest.truncate(max_missing + 1);
            } else {
                // Every superset of `T` is in each of `T`'s columns, so any
                // one finds them all: take the column with the fewest rows
                // longer than `T`, and of those the smallest literal.
                // Choosing by column length alone can pick a column of many
                // longer rows and spend the budget on their containment tests
                // before any pair is found (PB15eval). The tie-break matters
                // for time: consecutive rows tend to share their smallest
                // literal, so its column stays in cache (protein_ins: 1.7 s
                // against 1.2 s with the shortest column among the tied). The
                // rows of `T`'s size and signature (identical supports) are
                // few and left out of the count; only the chosen column gets
                // the searches that find them.
                //
                // The smallest literal's count `b` is the bound to beat, and
                // only a smaller count beats it. The longer rows end a column,
                // so one probe at `len − b` rejects a column with `b` or more
                // of them, and only a column that passes is searched, over its
                // last `b` entries.
                let longer = |column: &[(u32, u32, u64)], probes: &mut u64| {
                    *probes += u64::from(usize::BITS - column.len().leading_zeros());
                    column.len() - column.partition_point(|&(size, _, _)| size < min_size)
                };
                let support = self.support(t);
                let first = self.lits[support.clone()]
                    .iter()
                    .copied()
                    .min()
                    .unwrap_or(0);
                let mut best = (longer(&self.col[self.column(first)], &mut probes), first);
                for &l in &self.lits[support] {
                    if best.0 == 0 {
                        break;
                    }
                    let column = &self.col[self.column(l)];
                    if l == first || column.len() < best.0 {
                        if l != first {
                            // Shorter than `b`: fewer longer rows for certain.
                            best = (longer(column, &mut probes), l);
                        }
                        continue;
                    }
                    probes += 1;
                    let tail = &column[column.len() - best.0..];
                    if tail[0].0 >= min_size {
                        continue;
                    }
                    best = (longer(tail, &mut probes), l);
                }
                let l = best.1;
                let (count, same, longer) = candidates(self.column(l), &mut probes);
                rarest.push((count, l, same, longer));
            }
            lookups += len_t as u64;
            self.seen.clear();
            let mut supersets = 0usize;
            let mut near_supersets = 0usize;
            for (rank, (_, _, same, longer)) in rarest.iter().enumerate() {
                let column = same.clone().chain(longer.clone());
                work += (same.len() + longer.len()) as u64;
                for k in column {
                    let (_, s, fold_s) = self.col[k];
                    let s = s as usize;
                    // A row of `T`'s size and fold but another signature is
                    // no candidate, and is not counted as one.
                    if same.contains(&k) && self.sig[s] != sig_t {
                        work -= 1;
                        continue;
                    }
                    // The folded test rejects only what the full one would,
                    // and needs no read outside the column.
                    if s == t
                        || (fold_t & !fold_s).count_ones() as usize > max_missing
                        || (sig_t & !self.sig[s]).count_ones() as usize > max_missing
                        || !self.seen.insert(s)
                    {
                        continue;
                    }
                    let mut matched = 0usize;
                    let support = self.support(s);
                    let mut read = 0usize;
                    for i in support.clone() {
                        if self.in_query.contains(self.lits[i] as usize) {
                            matched += 1;
                        }
                        read += 1;
                        // An exact search stops once every literal of `T` is
                        // found, or once too few entries remain to find them.
                        if !near && (matched == len_t || support.end - i - 1 < len_t - matched) {
                            break;
                        }
                    }
                    tested += read as u64;
                    let missing = len_t - matched;
                    match missing {
                        0 if !near && rank == 0 && supersets < limits.max_supersets => {
                            self.pairs.push((s as u32, false, t as u32));
                            supersets += 1;
                        }
                        0 => {}
                        // Near pairs where most of `T` is in `S`.
                        _ if near && len_t > 2 * missing => {
                            if limits.count_near {
                                match missing {
                                    1 => stats.near_one += 1,
                                    2 => stats.near_two += 1,
                                    _ => {}
                                }
                            }
                            if missing <= limits.near_missing
                                && near_supersets < limits.max_near_supersets
                            {
                                self.pairs.push((s as u32, true, t as u32));
                                near_supersets += 1;
                                stats.near_pairs += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if max_missing == 0 {
            crate::charge_span!(
                ticks,
                NESTED_RAREST_ALPHA * lookups,
                "nested_rarest",
                items = lookups
            );
            crate::charge_span!(
                ticks,
                NESTED_LOOKUP_ALPHA * probes,
                "nested_lookup",
                items = probes
            );
            crate::charge_span!(
                ticks,
                NESTED_SEARCH_ALPHA * work,
                "nested_search",
                items = work
            );
            crate::charge_span!(
                ticks,
                NESTED_CONTAIN_ALPHA * tested,
                "nested_contain",
                items = tested
            );
        } else {
            crate::charge_span!(
                ticks,
                NESTED_NEAR_LOOKUP_ALPHA * lookups,
                "nested_near_lookup",
                items = lookups
            );
            crate::charge_span!(
                ticks,
                NESTED_NEAR_SEARCH_ALPHA * work,
                "nested_near_search",
                items = work
            );
            crate::charge_span!(
                ticks,
                NESTED_NEAR_CONTAIN_ALPHA * tested,
                "nested_near_contain",
                items = tested
            );
        }
        complete
    }

    /// Build every head's chains into `out`. Returns whether every exact
    /// chain, and every near chain, was built within `budget`.
    fn build_chains(
        &mut self,
        limits: &DetectLimits,
        budget: u64,
        ticks: &mut TickCounter,
        out: &mut DerivedRows,
    ) -> (bool, bool) {
        crate::trace_scope!("nested_chains");
        let (mut work, mut near_work) = (0u64, 0u64);
        let pairs = std::mem::take(&mut self.pairs);
        let mut candidates = std::mem::take(&mut self.candidates);
        let mut i = 0;
        let (mut complete, mut near_complete) = (true, true);
        while i < pairs.len() {
            let s = pairs[i].0;
            let mut end = i;
            while end < pairs.len() && pairs[end].0 == s {
                end += 1;
            }
            // The exact pairs sort first. They are chained alone, then with the
            // near pairs, whose chain is emitted once it takes one: a near
            // member must not displace an exact one from the head's rows.
            candidates.clear();
            candidates.extend(
                pairs[i..end]
                    .iter()
                    .map(|&(_, _, t)| t)
                    .take(limits.max_candidates),
            );
            let exact = pairs[i..end]
                .iter()
                .take_while(|&&(_, near, _)| !near)
                .count();
            let exact = exact.min(candidates.len());
            // Each chain on its own budget, so that near pairs never cost an
            // exact one its rows.
            if exact > 0 {
                if work > budget {
                    complete = false;
                } else {
                    work += self.chain(s as usize, &candidates[..exact], None, limits, out);
                }
            }
            if exact < candidates.len() {
                if near_work > budget {
                    near_complete = false;
                } else {
                    near_work += self.chain(s as usize, &candidates, Some(exact), limits, out);
                }
            }
            i = end;
        }
        self.pairs = pairs;
        self.candidates = candidates;
        crate::charge_span!(
            ticks,
            NESTED_CHAIN_ALPHA * work,
            "nested_chains",
            items = work
        );
        if near_work > 0 {
            crate::charge_span!(
                ticks,
                NESTED_NEAR_CHAIN_ALPHA * near_work,
                "nested_near_chains",
                items = near_work
            );
        }
        (complete, near_complete)
    }

    /// The chain of head `s` over its nested rows `candidates`, emitting only
    /// the prefixes that take a candidate from `first_near` on, if given.
    /// Returns the entries read.
    fn chain(
        &mut self,
        s: usize,
        candidates: &[u32],
        first_near: Option<usize>,
        limits: &DetectLimits,
        out: &mut DerivedRows,
    ) -> u64 {
        let mut work = 0u64;
        let support = self.support(s);
        self.remainder.clear();
        self.remainder
            .extend_from_slice(&self.mags[support.clone()]);
        if self.pos_of_lit.len() < 2 * self.num_vars {
            self.pos_of_lit.resize(2 * self.num_vars, u32::MAX);
        }
        for (p, i) in support.clone().enumerate() {
            self.pos_of_lit[self.lits[i] as usize] = p as u32;
        }
        self.extra.clear();
        work += self.chain_members(s, candidates, first_near, limits, out);
        // Leave `pos_of_lit` empty for the next head, whose test for a literal
        // outside its support reads it.
        for i in support {
            self.pos_of_lit[self.lits[i] as usize] = u32::MAX;
        }
        for &l in &self.extra {
            self.pos_of_lit[l as usize] = u32::MAX;
        }
        work
    }

    /// The members of head `s`'s chain, emitting every prefix. Returns the
    /// entries read.
    fn chain_members(
        &mut self,
        s: usize,
        candidates: &[u32],
        first_near: Option<usize>,
        limits: &DetectLimits,
        out: &mut DerivedRows,
    ) -> u64 {
        let mut work = 0u64;
        let mut took_near = false;
        let len_s = self.support(s).len();
        let row = |r: usize| ConstraintId(r as u32);
        let mut q: i64 = 1;
        self.members.clear();
        self.used.clear();
        self.used.resize(candidates.len(), false);
        for _ in 0..limits.max_members {
            // The member with the largest k·B_T, k = min R_ℓ / a_ℓ(T).
            let mut best: Option<(usize, i64, i64, i64)> = None;
            for (ci, &t) in candidates.iter().enumerate() {
                if self.used[ci] {
                    continue;
                }
                let t = t as usize;
                // k is set by `T`'s literals in the head; those outside it
                // stay in the remainder, unless the head has their complement.
                let (mut num, mut den) = (i64::MAX, 1i64);
                let mut clash = false;
                for i in self.support(t) {
                    let l = self.lits[i] as usize;
                    let p = self.pos_of_lit[l] as usize;
                    if p >= len_s {
                        clash |= self.pos_of_lit[l ^ 1] != u32::MAX;
                        continue;
                    }
                    let (r, a) = (self.remainder[p], self.mags[i]);
                    if i128::from(r) * i128::from(den) < i128::from(num) * i128::from(a) {
                        (num, den) = (r, a);
                    }
                }
                work += self.support(t).len() as u64;
                if clash || num <= 0 || num == i64::MAX {
                    continue;
                }
                let b_t = self.degree[t];
                // num/den · B_T against the best's, in wide arithmetic; a
                // comparison that overflows keeps the best.
                let product = |a: i64, b: i64, c: i64| {
                    i128::from(a)
                        .checked_mul(i128::from(b))?
                        .checked_mul(i128::from(c))
                };
                let better = best.is_none_or(|(_, bn, bd, bb)| {
                    match (product(num, b_t, bd), product(bn, bb, den)) {
                        (Some(x), Some(y)) => x > y,
                        _ => false,
                    }
                });
                if better {
                    best = Some((ci, num, den, b_t));
                }
            }
            let Some((ci, num, den, _)) = best else { break };
            self.used[ci] = true;
            took_near |= first_near.is_some_and(|f| ci >= f);
            let t = candidates[ci] as usize;
            let g = gcd(num, den);
            let (p, d) = (num / g, den / g);
            // R ← d·R − p·T, every weight scaled by d.
            let Some(new_q) = q.checked_mul(d).filter(|&v| v < MAX_MAGNITUDE) else {
                break;
            };
            let mut overflow = false;
            for r in &mut self.remainder {
                match r.checked_mul(d) {
                    Some(v) if v < MAX_MAGNITUDE => *r = v,
                    _ => overflow = true,
                }
            }
            for m in &mut self.members {
                match m.weight.checked_mul(d) {
                    Some(v) if v < MAX_MAGNITUDE => m.weight = v,
                    _ => overflow = true,
                }
            }
            for i in self.support(t) {
                let l = self.lits[i];
                let mut pos = self.pos_of_lit[l as usize] as usize;
                if pos >= self.remainder.len() {
                    pos = self.remainder.len();
                    self.pos_of_lit[l as usize] = pos as u32;
                    self.remainder.push(0);
                    self.extra.push(l);
                }
                match p.checked_mul(self.mags[i]) {
                    Some(v) => self.remainder[pos] -= v,
                    None => overflow = true,
                }
            }
            if overflow {
                break;
            }
            q = new_q;
            self.members.push(Weighted {
                row: row(t),
                weight: p,
                equality: self.equality[t],
            });
            // Keep the weights coprime.
            let g = self
                .remainder
                .iter()
                .chain(self.members.iter().map(|m| &m.weight))
                .fold(q, |g, &v| gcd(g, v));
            if g > 1 {
                q /= g;
                self.remainder.iter_mut().for_each(|r| *r /= g);
                self.members.iter_mut().for_each(|m| m.weight /= g);
            }
            work += self.remainder.len() as u64;
            if first_near.is_none() || took_near {
                self.emit(s, q, out);
            }
        }
        work
    }

    /// Append the current prefix of head `s` to `out`, unless neither of its
    /// sides can ever propagate.
    fn emit(&self, s: usize, q: i64, out: &mut DerivedRows) {
        let mut constant = i128::from(q) * i128::from(self.reduced_rhs[s]);
        for m in &self.members {
            constant -= i128::from(m.weight) * i128::from(self.reduced_rhs[m.row.0 as usize]);
        }
        let Ok(constant) = i64::try_from(constant) else {
            return;
        };
        // The remainder's literals: the head's support, then the extras.
        let entries = self.lits[self.support(s)]
            .iter()
            .chain(&self.extra)
            .zip(&self.remainder)
            .filter(|&(_, &r)| r != 0)
            .map(|(&l, &r)| (VarId(l / 2), if l & 1 == 1 { -r } else { r }));
        let (mut max, mut min) = (0i128, 0i128);
        for (_, e) in entries.clone() {
            max += i128::from(e.max(0));
            min += i128::from(e.min(0));
        }
        // The `≤`-side allowances only widen the bounds: U ≥ K ≥ L.
        if max <= i128::from(constant) && min >= i128::from(constant) {
            return;
        }
        let head = ConstraintId(s as u32);
        out.push(
            Weighted {
                row: head,
                weight: q,
                equality: self.equality[s],
            },
            &self.members,
            entries,
            constant,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The derived rows of `rows` (terms, rhs, equality) with nothing fixed,
    /// each as `(head, members, entries, constant)`.
    #[allow(clippy::type_complexity)]
    fn derive(
        nv: usize,
        rows: &[(&[(u32, i64)], i64, bool)],
    ) -> Vec<(u32, Vec<(u32, i64)>, Vec<(u32, i64)>, i64)> {
        derive_with(nv, rows, &DetectLimits::default())
    }

    #[allow(clippy::type_complexity)]
    fn derive_with(
        nv: usize,
        rows: &[(&[(u32, i64)], i64, bool)],
        limits: &DetectLimits,
    ) -> Vec<(u32, Vec<(u32, i64)>, Vec<(u32, i64)>, i64)> {
        let mut matrix = ConstraintMatrix::empty();
        for &(terms, rhs, eq) in rows {
            let terms: Vec<_> = terms.iter().map(|&(j, a)| (VarId(j), a)).collect();
            matrix.push_row(&terms, rhs, eq);
        }
        let mut detector = Detector::new(nv, vec![false; rows.len()]);
        let mut out = DerivedRows::empty(rows.len());
        let mut stats = NestedStats::default();
        detector.detect(
            &matrix,
            &Trail::new(nv),
            limits,
            &mut TickCounter::new(u64::MAX),
            &mut out,
            &mut stats,
        );
        (0..out.len())
            .map(|k| {
                let comb = out.get(k);
                (
                    comb.head.row.0,
                    out.members(comb)
                        .iter()
                        .map(|m| (m.row.0, m.weight))
                        .collect(),
                    out.entries(comb).map(|(j, e)| (j.0, e)).collect(),
                    comb.constant,
                )
            })
            .collect()
    }

    #[test]
    fn a_nested_row_is_subtracted_from_its_head() {
        // Σ_0..6 x = 3 and x0 + x1 + x2 ≥ 3 give x3 + x4 + x5 + x6 against 0.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1), (6, 1)];
        let t: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1)];
        let rows = derive(7, &[(s, 3, true), (t, 3, false)]);
        assert_eq!(
            rows,
            vec![(0, vec![(1, 1)], vec![(3, 1), (4, 1), (5, 1), (6, 1)], 0)]
        );
    }

    #[test]
    fn a_partition_yields_every_prefix() {
        // Σ_0..6 x = 1 partitioned by two `≥ 1` rows: S − T1, then S − T1 − T2
        // with no entries and constant −1, which conflicts on its upper side.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1)];
        let t1: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1)];
        let t2: &[(u32, i64)] = &[(3, 1), (4, 1), (5, 1)];
        let rows = derive(6, &[(s, 1, true), (t1, 1, false), (t2, 1, false)]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].2.len(), 3);
        assert_eq!(rows[0].3, 0);
        assert_eq!(rows[1].1, vec![(1, 1), (2, 1)]);
        assert!(rows[1].2.is_empty());
        assert_eq!(rows[1].3, -1);
    }

    #[test]
    fn a_multiple_of_the_nested_row_is_subtracted() {
        // 2x0 + 2x1 + x2 − x3 ≥ 1 and x0 + x1 ≥ 1: S − 2T = x2 − x3 against −1.
        let s: &[(u32, i64)] = &[(0, 2), (1, 2), (2, 1), (3, -1)];
        let t: &[(u32, i64)] = &[(0, 1), (1, 1)];
        let rows = derive(4, &[(s, 1, false), (t, 1, false)]);
        assert_eq!(rows, vec![(0, vec![(1, 2)], vec![(2, 1), (3, -1)], -1)]);
    }

    #[test]
    fn a_fractional_multiple_scales_the_head() {
        // 3x0 + 3x1 + x2 ≥ 3 and 2x0 + 2x1 ≥ 2: k = 3/2, so 2S − 3T = 2x2
        // against 0.
        let s: &[(u32, i64)] = &[(0, 3), (1, 3), (2, 1)];
        let t: &[(u32, i64)] = &[(0, 2), (1, 2)];
        let rows = derive(3, &[(s, 3, true), (t, 2, false)]);
        assert_eq!(rows.len(), 1);
        let (_, members, entries, constant) = &rows[0];
        assert_eq!(members, &vec![(1, 3)]);
        assert_eq!(entries, &vec![(2, 2)]);
        assert_eq!(*constant, 0);
    }

    #[test]
    fn a_pair_nested_under_fixings_is_found_at_a_fixpoint() {
        // Σ_0..5 x = 3 and x0 + x1 + x6 ≥ 2 do not nest, but with x6 fixed to
        // 0 the second reads x0 + x1 ≥ 2: S − T = x2 + x3 + x4 + x5 against 1.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1)];
        let t: &[(u32, i64)] = &[(0, 1), (1, 1), (6, 1)];
        let mut matrix = ConstraintMatrix::empty();
        for (terms, rhs, eq) in [(s, 3, true), (t, 2, false)] {
            let terms: Vec<_> = terms.iter().map(|&(j, a)| (VarId(j), a)).collect();
            matrix.push_row(&terms, rhs, eq);
        }
        let mut detector = Detector::new(7, vec![false; 2]);
        let mut out = DerivedRows::empty(2);
        let mut stats = NestedStats::default();
        let mut ticks = TickCounter::new(u64::MAX);
        let limits = DetectLimits::default();
        let trail = Trail::new(7);
        detector.detect(&matrix, &trail, &limits, &mut ticks, &mut out, &mut stats);
        assert!(out.is_empty());
        let mut base = Supports::default();
        detector.save_supports(&mut base);
        let mut trail = Trail::new(7);
        trail.push_virtual(VarId(6), false);
        detector.detect_reduced(
            &base, &trail, None, &limits, &mut ticks, &mut out, &mut stats,
        );
        assert_eq!(out.len(), 1);
        let comb = out.get(0);
        assert_eq!(comb.head.row, ConstraintId(0));
        assert_eq!(out.members(comb)[0].row, ConstraintId(1));
        assert_eq!(
            out.entries(comb).map(|(j, e)| (j.0, e)).collect::<Vec<_>>(),
            vec![(2, 1), (3, 1), (4, 1), (5, 1)]
        );
        assert_eq!(comb.constant, 1);
    }

    #[test]
    fn a_pair_nested_modulo_an_equivalence_is_found() {
        // Σ_0..5 x = 3 and T over x0, x1, x6 nest once x6 is read as x2:
        // x0 + x1 + x6 ≥ 2 with x6 = x2, and x0 + x1 − x6 ≥ 1 with
        // x6 = 1 − x2, both x0 + x1 + x2 ≥ 2.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1)];
        for (t, rhs, odd) in [
            (&[(0, 1), (1, 1), (6, 1)][..], 2, false),
            (&[(0, 1), (1, 1), (6, -1)][..], 1, true),
        ] {
            let mut matrix = ConstraintMatrix::empty();
            for (terms, rhs, eq) in [(s, 3, true), (t, rhs, false)] {
                let terms: Vec<_> = terms.iter().map(|&(j, a)| (VarId(j), a)).collect();
                matrix.push_row(&terms, rhs, eq);
            }
            let mut detector = Detector::new(7, vec![false; 2]);
            let mut out = DerivedRows::empty(2);
            let mut stats = NestedStats::default();
            let mut ticks = TickCounter::new(u64::MAX);
            let limits = DetectLimits::default();
            let trail = Trail::new(7);
            detector.detect(&matrix, &trail, &limits, &mut ticks, &mut out, &mut stats);
            assert!(out.is_empty());
            let mut base = Supports::default();
            detector.save_supports(&mut base);
            let mut root = vec![u32::MAX; 7];
            let mut parity = vec![false; 7];
            (root[2], root[6], parity[6]) = (2, 2, odd);
            let subst = Substitution {
                root: &root,
                parity: &parity,
            };
            detector.detect_reduced(
                &base,
                &trail,
                Some(subst),
                &limits,
                &mut ticks,
                &mut out,
                &mut stats,
            );
            assert_eq!(out.len(), 1, "odd = {odd}");
            let comb = out.get(0);
            assert_eq!(comb.head.row, ConstraintId(0));
            assert_eq!(out.members(comb)[0].row, ConstraintId(1));
            // Over the representatives: S − T = x3 + x4 + x5 against 1.
            assert_eq!(
                out.entries(comb).map(|(j, e)| (j.0, e)).collect::<Vec<_>>(),
                vec![(3, 1), (4, 1), (5, 1)]
            );
            assert_eq!(comb.constant, 1);
        }
    }

    #[test]
    fn a_near_pair_keeps_its_extra_literal() {
        // Σ_0..5 x = 3 and x0 + x1 + x6 ≥ 3, one literal short of nesting:
        // S − T = x2 + x3 + x4 + x5 − x6 against 0.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 1)];
        let t: &[(u32, i64)] = &[(0, 1), (1, 1), (6, 1)];
        let rows = [(s, 3, true), (t, 3, false)];
        assert!(derive(7, &rows).is_empty());
        let near = DetectLimits {
            near_missing: 1,
            ..DetectLimits::default()
        };
        assert_eq!(
            derive_with(7, &rows, &near),
            vec![(
                0,
                vec![(1, 1)],
                vec![(2, 1), (3, 1), (4, 1), (5, 1), (6, -1)],
                0
            )]
        );
    }

    #[test]
    fn a_near_pair_with_a_complement_in_the_head_is_left_out() {
        // T's extra literal ¬x3 is the complement of the head's x3.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1), (3, 1)];
        let t: &[(u32, i64)] = &[(0, 1), (1, 1), (3, -1)];
        let near = DetectLimits {
            near_missing: 1,
            ..DetectLimits::default()
        };
        assert!(derive_with(4, &[(s, 2, true), (t, 1, false)], &near).is_empty());
    }

    #[test]
    fn opposite_signs_do_not_nest() {
        // x0 + x1 + x2 ≥ 1 does not contain the literal ¬x0 of −x0 − x1 ≥ −1.
        let s: &[(u32, i64)] = &[(0, 1), (1, 1), (2, 1)];
        let t: &[(u32, i64)] = &[(0, -1), (1, -1)];
        assert!(derive(3, &[(s, 1, false), (t, -1, false)]).is_empty());
    }
}
