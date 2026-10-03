//! Propagation of rows derived from pairs of rows with nested supports
//! (ALGORITHM.md §7.6).
//!
//! When the support of row `T` is contained in that of row `S`, the
//! combination `S − k·T` cancels `T`'s variables out of `S`, and bound
//! consistency on it can force what neither row forces alone. With `S`
//! a tight `x_1 + … + x_12 = 3` and `T` the row `x_1 + … + x_5 ≥ 3`,
//! `S − T` is `x_6 + … + x_12 ≤ 0`. The rows a head nests are subtracted one
//! after another, so a partition of `S` into several rows is covered too.
//!
//! A derived row reads one of its rows on its `≤` side: an equality's, or a
//! priced inequality's inside a theta level (§7.1). So it propagates only
//! above the root, where those sides exist, and its rows are found once the
//! root closure is known, over the variables the closure leaves free. They
//! are found again when the closure grows.
//!
//! The family owns no rows. Each head row is one instance, which runs bound
//! consistency on every derived row of the head; it is woken by any fixing of
//! a variable they contain, through an index of its own, since the derived
//! rows change with the closure. A fixing's reason, and a conflict, is the
//! combination itself, which conflict analysis receives as the rows `S` and
//! `T_i` with their weights.
//!
//! - [`detect`] finds the nesting pairs and builds the derived rows.
//! - [`rows`] stores them and runs bound consistency on one.

pub mod detect;
pub mod rows;

use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, VarId};
use crate::propagation::{ConflictKind, GROUP_LEVEL};
use crate::propagator::{Io, PropagatorKind, Registry, Watch};
use crate::queue::{PropId, PropQueue};
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;
use crate::ticks::costs::{NESTED_EXPLAIN_ALPHA, NESTED_PASS_ALPHA, NESTED_SCAN_ALPHA};
use crate::trail::{PropagationKind, Trail};
use crate::vac::VacStats;
pub use detect::DetectLimits;
use detect::Detector;
use rows::{DerivedRows, Side};

/// Rule tag: forced by the upper bound of a derived row (the head on its `≤`
/// side).
const RULE_UPPER: u8 = 0;
/// Rule tag: forced by the lower bound (the members on their `≤` sides).
const RULE_LOWER: u8 = 1;

/// Counters of the derived rows, reported with the solve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NestedStats {
    /// Times the derived rows were built: once per root closure.
    pub detections: u64,
    /// Nesting pairs found by the last detection.
    pub pairs: u64,
    /// Derived rows of the last detection, and the rows heading them.
    pub combinations: u64,
    pub heads: u64,
    /// Growths of the closure that did not rerun detection, for its tick
    /// share ([`DetectLimits::redetect_percent`]).
    pub skipped_detections: u64,
    /// Whether some detection stopped at its work limit, for the exact
    /// pairs and for the near pairs.
    pub budget_exhausted: bool,
    pub near_budget_exhausted: bool,
    /// Pairs one and two literals short of nesting, with most of the nested
    /// row inside the other, summed over detections (only with
    /// [`DetectLimits::count_near`]).
    pub near_one: u64,
    pub near_two: u64,
    /// Near pairs chained ([`DetectLimits::near_missing`]), summed over
    /// detections.
    pub near_pairs: u64,
    /// Variables the derived rows fixed, and conflicts they found.
    pub forcings: u64,
    pub conflicts: u64,
}

impl NestedStats {
    pub fn add(&mut self, other: &Self) {
        self.detections += other.detections;
        self.skipped_detections += other.skipped_detections;
        self.pairs = other.pairs;
        self.combinations = other.combinations;
        self.heads = other.heads;
        self.budget_exhausted |= other.budget_exhausted;
        self.near_budget_exhausted |= other.near_budget_exhausted;
        self.near_one += other.near_one;
        self.near_two += other.near_two;
        self.near_pairs += other.near_pairs;
        self.forcings += other.forcings;
        self.conflicts += other.conflicts;
    }
}

/// The propagator family of the derived rows.
pub struct NestedRows {
    limits: DetectLimits,
    num_rows: usize,
    first_prop: u32,
    /// In the root closure nothing runs: the `≤` sides do not exist there.
    root_mode: bool,
    detector: Detector,
    rows: DerivedRows,
    /// Heads whose derived rows contain each variable, `var_heads[var_start[j]..]`.
    var_start: Vec<u32>,
    var_heads: Vec<u32>,
    forced: Vec<(VarId, bool, Side)>,
    /// Wake-ups delivered since the last charge.
    notified: u64,
    /// Ticks spent in detection this solve.
    detect_ticks: u64,
    stats: NestedStats,
}

impl NestedRows {
    /// The family over a model of `num_rows` rows and `num_vars` variables,
    /// leaving out the rows in `owned` that another family propagates.
    pub fn new(num_rows: usize, num_vars: usize, owned: &[bool], limits: DetectLimits) -> Self {
        Self {
            limits,
            num_rows,
            first_prop: 0,
            root_mode: true,
            detector: Detector::new(num_vars, owned.to_vec()),
            rows: DerivedRows::empty(num_rows),
            var_start: vec![0; num_vars + 1],
            var_heads: Vec::new(),
            forced: Vec::new(),
            notified: 0,
            detect_ticks: 0,
            stats: NestedStats::default(),
        }
    }

    /// Index the heads by the variables of their derived rows.
    fn index_heads(&mut self) {
        let nv = self.var_start.len() - 1;
        self.var_start.iter_mut().for_each(|s| *s = 0);
        let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(self.rows.total_entries());
        for &c in self.rows.heads() {
            for k in self.rows.of_head(c) {
                pairs.extend(self.rows.entries(self.rows.get(k)).map(|(j, _)| (j.0, c.0)));
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        for &(j, _) in &pairs {
            self.var_start[j as usize + 1] += 1;
        }
        for j in 0..nv {
            self.var_start[j + 1] += self.var_start[j];
        }
        self.var_heads.clear();
        self.var_heads.extend(pairs.iter().map(|&(_, c)| c));
    }

    fn enqueue_heads_of(&mut self, j: VarId, queue: &mut PropQueue) {
        let i = j.0 as usize;
        let Some(&end) = self.var_start.get(i + 1) else {
            return;
        };
        let heads = &self.var_heads[self.var_start[i] as usize..end as usize];
        self.notified += heads.len() as u64;
        for &c in heads {
            queue.enqueue(PropId(self.first_prop + c), GROUP_LEVEL);
        }
    }

    /// Bound consistency on derived row `k`.
    fn run(&mut self, k: usize, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let comb = self.rows.get(k);
        let bounds = self.rows.bounds(comb, io.le_allowance, io.rc);
        if bounds == (None, None) {
            return None;
        }
        let entries = self.rows.num_entries(comb) as u64;
        crate::charge_span!(
            io.ticks,
            NESTED_SCAN_ALPHA * entries,
            "nested_scan",
            items = entries
        );
        let violated = rows::scan(&self.rows, comb, bounds, io.trail, &mut self.forced);
        let data = u32::try_from(k).expect("derived rows fit in u32");
        if let Some(side) = violated {
            self.stats.conflicts += 1;
            // Conflict analysis seeds the named row with weight +1: a member
            // for the upper side, where the members are added, and the head
            // for the lower side.
            let (named, rule) = match side {
                Side::Upper => (self.rows.members(comb)[0].row, RULE_UPPER),
                Side::Lower => (comb.head.row, RULE_LOWER),
            };
            return Some((
                named,
                ConflictKind::Family {
                    family: 0,
                    rule,
                    data,
                },
            ));
        }
        let end = io.trail_end();
        let head = comb.head.row;
        for i in 0..self.forced.len() {
            let (j, value, side) = self.forced[i];
            let rule = match side {
                Side::Upper => RULE_UPPER,
                Side::Lower => RULE_LOWER,
            };
            let kind = PropagationKind::Family {
                family: 0,
                rule,
                data,
            };
            io.push(j, value, head, kind, end);
            self.stats.forcings += 1;
            self.enqueue_heads_of(j, io.queue);
        }
        None
    }

    fn charge_notified(&mut self, ticks: &mut TickCounter) {
        crate::charge_span!(
            ticks,
            NESTED_PASS_ALPHA * self.notified,
            "nested_wake",
            items = self.notified
        );
        self.notified = 0;
    }
}

impl PropagatorKind for NestedRows {
    fn owned_rows(&self) -> &[bool] {
        &[]
    }

    /// One instance per row, as a head.
    fn num_props(&self) -> usize {
        self.num_rows
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn register(&self, _reg: &mut Registry) {}

    fn notified_of_every_fixing(&self) -> bool {
        true
    }

    fn notify(&mut self, j: VarId, _value: bool, _watches: &[Watch], queue: &mut PropQueue) {
        if !self.root_mode {
            self.enqueue_heads_of(j, queue);
        }
    }

    fn root_closure_changed(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        ticks: &mut TickCounter,
    ) {
        // Derived rows built over a smaller closure stay valid: the scan reads
        // the closure's fixings from the trail.
        let start = ticks.elapsed();
        if self.stats.detections > 0
            && self.detect_ticks.saturating_mul(100)
                > self.limits.redetect_percent.saturating_mul(start)
        {
            self.stats.skipped_detections += 1;
            return;
        }
        let mut stats = NestedStats::default();
        self.detector.detect(
            matrix,
            root_trail,
            &self.limits,
            ticks,
            &mut self.rows,
            &mut stats,
        );
        self.index_heads();
        let entries = self.rows.total_entries() as u64;
        crate::charge_span!(
            ticks,
            NESTED_PASS_ALPHA * entries,
            "nested_index_heads",
            items = entries
        );
        self.stats.add(&stats);
        self.detect_ticks += ticks.elapsed() - start;
    }

    fn report(&self, stats: &mut VacStats) {
        stats.nested.add(&self.stats);
    }

    fn begin_root(&mut self, _all: bool, _queue: &mut PropQueue) {
        self.root_mode = true;
    }

    fn rebuild_base(&mut self, _root_trail: &Trail, _seeds: &[i8], _ticks: &mut TickCounter) {}

    fn patch_base(
        &mut self,
        _changes: &[(VarId, i8)],
        _root_trail: &Trail,
        _seeds: &[i8],
        _ticks: &mut TickCounter,
    ) {
    }

    /// Every head runs once per pass: the seeds are laid down without events,
    /// and a derived row can propagate with nothing fixed.
    fn begin_pass(&mut self, _trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue) {
        self.root_mode = false;
        self.charge_notified(ticks);
        let heads = self.rows.heads();
        crate::charge_span!(
            ticks,
            NESTED_PASS_ALPHA * heads.len() as u64,
            "nested_begin_pass",
            items = heads.len() as u64
        );
        for &c in heads {
            queue.enqueue(PropId(self.first_prop + c.0), GROUP_LEVEL);
        }
    }

    /// A forcing on one derived row of a head moves the others.
    fn idempotent(&self, _p: PropId) -> bool {
        false
    }

    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        self.charge_notified(io.ticks);
        let head = ConstraintId(p.0 - self.first_prop);
        for k in self.rows.of_head(head) {
            if let Some(conflict) = self.run(k, io) {
                return Some(conflict);
            }
        }
        None
    }

    /// Replays the derived row recorded in `data`, if the rows have not been
    /// rebuilt under it.
    fn replay(
        &mut self,
        c: ConstraintId,
        _rule: u8,
        data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let k = data as usize;
        if k >= self.rows.len() || self.rows.get(k).head.row != c {
            return None;
        }
        self.run(k, io)
    }

    fn explained(&self, _rule: u8) -> bool {
        true
    }

    /// The head and members with their weights: for the upper side the head
    /// on its `≤` side (negative weight) and the members on their `≥` sides,
    /// for the lower side the reverse. A propagation scales them to cancel the
    /// pivot. A conflict's named row is already in with weight 1.
    fn explain(
        &mut self,
        c: ConstraintId,
        rule: u8,
        data: u32,
        pivot: Option<(VarId, ActiveScalar)>,
        _end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let comb = self.rows.get(data as usize);
        let members = self.rows.members(comb);
        let upper = rule == RULE_UPPER;
        // Weights of the combination read as a `≥` row.
        let sign: i64 = if upper { -1 } else { 1 };
        let scale = match pivot {
            Some((j, c_j)) => {
                let e_j = self
                    .rows
                    .entries(comb)
                    .find(|&(k, _)| k == j)
                    .map(|(_, e)| e)?;
                let lambda = (-c_j).checked_div_narrow(ActiveScalar::from(sign * e_j))?;
                if lambda <= ActiveScalar::zero() {
                    return None;
                }
                lambda
            }
            None => ActiveScalar::from(1i64),
        };
        let reads_le_side = if upper {
            !comb.head.equality
        } else {
            members.iter().any(|m| !m.equality)
        };
        if reads_le_side {
            reason.note_le_side();
        }
        let mut entries = 0u64;
        let rows = std::iter::once((comb.head.row, sign * comb.head.weight))
            .chain(members.iter().map(|m| (m.row, -sign * m.weight)));
        for (row, weight) in rows {
            // The named row of a conflict is in already, with weight 1.
            let weight = if pivot.is_none() && row == c {
                weight - 1
            } else {
                weight
            };
            if weight == 0 {
                continue;
            }
            let w = scale.checked_mul_narrow(ActiveScalar::from(weight))?;
            reason.add_row(row, w, true)?;
            entries += 1;
        }
        crate::charge_span!(
            reason.ticks(),
            NESTED_EXPLAIN_ALPHA * entries,
            "nested_explain",
            items = entries
        );
        Some(())
    }
}
