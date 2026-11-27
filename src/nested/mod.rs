//! Propagation of rows derived from pairs of rows with nested supports
//! (docs/ALGORITHM.md §7.6).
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
pub mod equiv;
pub mod rows;

use crate::conflict::{Direction, ReasonRows};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{ConflictKind, FIXPOINT_LEVEL, GROUP_LEVEL};
use crate::propagator::{Io, PropagatorKind, Registry, Watch};
use crate::queue::{PropId, PropQueue};
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    NESTED_EXPLAIN_ALPHA, NESTED_FIXPOINT_ROW_ALPHA, NESTED_INDEX_PAIR_ALPHA,
    NESTED_INDEX_VAR_ALPHA, NESTED_MERGE_ALPHA, NESTED_PASS_ALPHA, NESTED_SCAN_ALPHA,
};
use crate::trail::{PropagationKind, Trail};
use crate::vac::VacStats;
pub use detect::DetectLimits;
use detect::{Detector, Supports};
use equiv::Equivalences;
use rows::{DerivedRows, Side};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// Rule tag: forced by the upper bound of a derived row (the head on its `≤`
/// side).
const RULE_UPPER: u8 = 0;
/// Rule tag: forced by the lower bound (the members on their `≤` sides).
const RULE_LOWER: u8 = 1;

/// `data` of a row found at a fixpoint: this bit, the generation (the
/// detection of the pass that found it, or [`KEPT_GEN`] for the rows kept from
/// earlier passes) and the index.
const FIXPOINT_BIT: u32 = 1 << 31;
const GEN_SHIFT: u32 = 24;
const MAX_GENS: usize = 127;
const KEPT_GEN: u32 = MAX_GENS as u32;
const INDEX_MASK: u32 = (1 << GEN_SHIFT) - 1;

/// `data` of a row merged modulo equivalences: this bit and the index.
const EQUIV_BIT: u32 = 1 << 30;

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
    /// Detections at fixpoints above the root
    /// ([`DetectLimits::fixpoint_percent`]),
    /// those that found a row not known already, the rows they added, the
    /// variables those rows fixed and the conflicts they found, the ticks
    /// the detections used, and the fixpoints left without a detection once
    /// a pass had [`MAX_GENS`] or the detections their share of the ticks.
    /// Of those, the fixpoints skipped because the bound gained too little
    /// since the last detection. Then the reductions of the kept rows, the
    /// rows they removed, those of them no applied direction ever used, and
    /// the rows kept at the end.
    pub fixpoint_detections: u64,
    pub fixpoint_productive: u64,
    pub fixpoint_rows: u64,
    pub fixpoint_forcings: u64,
    pub fixpoint_conflicts: u64,
    pub fixpoint_ticks: u64,
    /// Ticks used by the detections at the root (each time the root closure
    /// grows), the index of heads included.
    pub root_ticks: u64,
    pub fixpoint_capped: u64,
    pub fixpoint_skipped: u64,
    pub fixpoint_stalled: u64,
    pub fixpoint_reductions: u64,
    pub fixpoint_removed: u64,
    pub fixpoint_unused: u64,
    pub fixpoint_kept: u64,
    /// With [`DetectLimits::fixpoint_equivalent`]: rows found at fixpoints
    /// that add two-literal rows, and nestings dropped because a
    /// coefficient could not be moved onto its representative.
    pub fixpoint_equiv_rows: u64,
    pub fixpoint_equiv_failed: u64,
    /// Rows merged modulo equivalences ([`DetectLimits::merge_equivalent`]):
    /// the rows of the model short enough to state one, the rebuilds of the
    /// classes, the classes and merged rows of the last one,
    /// the cycles that made a literal its own complement, and the variables
    /// the merged rows fixed and the conflicts they found.
    pub equiv_short_rows: u64,
    pub equiv_rebuilds: u64,
    pub equiv_classes: u64,
    pub equiv_rows: u64,
    pub equiv_contradictions: u64,
    pub equiv_forcings: u64,
    pub equiv_conflicts: u64,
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
        self.fixpoint_detections += other.fixpoint_detections;
        self.fixpoint_productive += other.fixpoint_productive;
        self.fixpoint_rows += other.fixpoint_rows;
        self.fixpoint_forcings += other.fixpoint_forcings;
        self.fixpoint_conflicts += other.fixpoint_conflicts;
        self.fixpoint_ticks += other.fixpoint_ticks;
        self.root_ticks += other.root_ticks;
        self.fixpoint_capped += other.fixpoint_capped;
        self.fixpoint_skipped += other.fixpoint_skipped;
        self.fixpoint_stalled += other.fixpoint_stalled;
        self.fixpoint_reductions += other.fixpoint_reductions;
        self.fixpoint_removed += other.fixpoint_removed;
        self.fixpoint_unused += other.fixpoint_unused;
        self.fixpoint_kept = other.fixpoint_kept;
        self.fixpoint_equiv_rows += other.fixpoint_equiv_rows;
        self.fixpoint_equiv_failed += other.fixpoint_equiv_failed;
        self.equiv_short_rows = self.equiv_short_rows.max(other.equiv_short_rows);
        if other.equiv_rebuilds > 0 {
            self.equiv_classes = other.equiv_classes;
            self.equiv_rows = other.equiv_rows;
        }
        self.equiv_rebuilds += other.equiv_rebuilds;
        self.equiv_contradictions += other.equiv_contradictions;
        self.equiv_forcings += other.equiv_forcings;
        self.equiv_conflicts += other.equiv_conflicts;
    }
}

/// The propagator family of the derived rows.
pub struct NestedRows {
    limits: DetectLimits,
    num_rows: usize,
    num_vars: usize,
    first_prop: u32,
    /// In the root closure nothing runs: the `≤` sides do not exist there.
    root_mode: bool,
    detector: Detector,
    rows: DerivedRows,
    /// Rows merged modulo equivalences (§7.7), rebuilt when the exact
    /// two-literal rows change; `None` when off.
    equiv: Option<Equivalences>,
    equiv_rows: DerivedRows,
    /// The classes read at fixpoints ([`DetectLimits::fixpoint_equivalent`]),
    /// and the members of one derived row with its two-literal rows.
    fixpoint_equiv: Option<Equivalences>,
    members_buf: Vec<rows::Weighted>,
    /// Heads whose derived rows contain each variable, `var_heads[var_start[j]..]`;
    /// `var_start` is empty while there are no derived rows.
    var_start: Vec<u32>,
    var_heads: Vec<u32>,
    forced: Vec<(VarId, bool, Side)>,
    /// Wake-ups delivered since the last charge.
    notified: u64,
    /// Ticks spent in detection this solve.
    detect_ticks: u64,
    /// With [`DetectLimits::defer_root`]: a root detection is waiting for the
    /// end of the first run, and whether it has come.
    root_pending: bool,
    root_released: bool,
    stats: NestedStats,
    /// Detection at fixpoints ([`DetectLimits::fixpoint_percent`]): the rows
    /// read through the root closure, the keys of the combinations found at
    /// the root and since. Each detection of a pass adds a generation of rows,
    /// over the variables the closure leaves free, so they stay valid after
    /// the pass; the next pass merges them into `kept`. Each store has its
    /// heads indexed by variable and its rows' activities: the multiplier
    /// mass the EPT steps moved through their explanations.
    /// Instances `num_rows..2·num_rows` run a head's rows found at fixpoints,
    /// and instance `2·num_rows` detects.
    base: Supports,
    root_keys: HashSet<u64>,
    found_keys: HashSet<u64>,
    gens: Vec<DerivedRows>,
    gen_activity: Vec<Vec<f64>>,
    num_gens: usize,
    gen_var_start: Vec<u32>,
    gen_var_heads: Vec<u32>,
    kept: DerivedRows,
    kept_activity: Vec<f64>,
    kept_var_start: Vec<u32>,
    kept_var_heads: Vec<u32>,
    /// Scratch for [`index_by_var`].
    index_pairs: Vec<(u32, u32)>,
    /// The rows of the last detection, read through the pass's fixings; the
    /// merge's buffers; the sum of a full row, by variable, and its support.
    found: DerivedRows,
    merged: DerivedRows,
    order: Vec<(u32, u32, u32)>,
    acc: Vec<i64>,
    touched: Vec<VarId>,
    /// The explanations by rows found at fixpoints in the pass's conflict
    /// analysis: the row's `data`, a row of its combination and that row's
    /// weight in the explanation.
    explained_rows: Vec<(u32, ConstraintId, f64)>,
    /// The size of `kept` that triggers a reduction.
    kept_cap: u64,
    /// Ticks of the first detection at a fixpoint.
    first_fixpoint_ticks: u64,
    /// The bound and the elapsed ticks at the end of the last detection at a
    /// fixpoint.
    last_detect_bound: f64,
    last_detect_ticks: u64,
    /// A detection at a fixpoint found no new row: the rest of the free
    /// detections are forfeit.
    free_forfeit: bool,
}

/// A combination's head and members with their weights, hashed. Two rows
/// with the same key are the same combination, whatever the closure.
fn key(rows: &DerivedRows, comb: &rows::Combination) -> u64 {
    key_of(comb.head, rows.members(comb))
}

fn key_of(head: rows::Weighted, members: &[rows::Weighted]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (head.row.0, head.weight).hash(&mut h);
    for m in members {
        (m.row.0, m.weight).hash(&mut h);
    }
    h.finish()
}

/// The row a conflict on `side` of `comb` names, and whether it is read on its
/// `≤` side: conflict analysis seeds it with weight ±1 and the family adds the
/// rest. The head for the lower side; for the upper side a subtracted member,
/// read on its `≥` side, or the head on its `≤` side when every member is
/// added.
fn named_row(rows: &DerivedRows, comb: &rows::Combination, side: Side) -> (ConstraintId, bool) {
    match side {
        Side::Lower => (comb.head.row, false),
        Side::Upper => match rows.members(comb).iter().find(|m| m.weight > 0) {
            Some(m) => (m.row, false),
            None => (comb.head.row, true),
        },
    }
}

/// Rebuild `start`/`heads` as an index of the heads of `rows` by their
/// variables.
fn index_by_var<'a>(
    rows: impl Iterator<Item = &'a DerivedRows>,
    start: &mut [u32],
    heads: &mut Vec<u32>,
    pairs: &mut Vec<(u32, u32)>,
) -> u64 {
    let nv = start.len() - 1;
    start.iter_mut().for_each(|s| *s = 0);
    pairs.clear();
    for rows in rows {
        for &c in rows.heads() {
            for k in rows.of_head(c) {
                pairs.extend(rows.entries(rows.get(k)).map(|(j, _)| (j.0, c.0)));
            }
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    for &(j, _) in pairs.iter() {
        start[j as usize + 1] += 1;
    }
    for j in 0..nv {
        start[j + 1] += start[j];
    }
    heads.clear();
    heads.extend(pairs.iter().map(|&(_, c)| c));
    pairs.len() as u64
}

impl NestedRows {
    /// The family over a model of `num_rows` rows and `num_vars` variables,
    /// leaving out the rows in `owned` that another family propagates.
    ///
    /// Nothing sized by the model is allocated here that a run without
    /// derived rows would not use: the head indexes are built by the first
    /// detection that finds a row, and the fixpoint stores only when
    /// detection at fixpoints is on.
    pub fn new(num_rows: usize, num_vars: usize, owned: &[bool], limits: DetectLimits) -> Self {
        let fixpoint_index = |nv: usize| {
            if limits.fixpoint_percent > 0 {
                vec![0; nv + 1]
            } else {
                Vec::new()
            }
        };
        Self {
            limits,
            num_rows,
            num_vars,
            first_prop: 0,
            root_mode: true,
            detector: Detector::new(num_vars, owned.to_vec()),
            rows: DerivedRows::default(),
            equiv: limits
                .merge_equivalent
                .then(|| Equivalences::new(num_vars, owned.to_vec())),
            equiv_rows: DerivedRows::default(),
            fixpoint_equiv: (limits.fixpoint_equivalent && limits.fixpoint_percent > 0)
                .then(|| Equivalences::new(num_vars, owned.to_vec())),
            members_buf: Vec::new(),
            var_start: Vec::new(),
            var_heads: Vec::new(),
            forced: Vec::new(),
            notified: 0,
            detect_ticks: 0,
            root_pending: false,
            root_released: false,
            stats: NestedStats::default(),
            base: Supports::default(),
            root_keys: HashSet::new(),
            found_keys: HashSet::new(),
            gens: Vec::new(),
            gen_activity: Vec::new(),
            num_gens: 0,
            gen_var_start: fixpoint_index(num_vars),
            gen_var_heads: Vec::new(),
            kept: DerivedRows::default(),
            kept_activity: Vec::new(),
            kept_var_start: fixpoint_index(num_vars),
            kept_var_heads: Vec::new(),
            index_pairs: Vec::new(),
            found: DerivedRows::default(),
            merged: DerivedRows::default(),
            order: Vec::new(),
            acc: if limits.fixpoint_percent > 0 {
                vec![0; num_vars]
            } else {
                Vec::new()
            },
            touched: Vec::new(),
            explained_rows: Vec::new(),
            kept_cap: limits.fixpoint_cap,
            first_fixpoint_ticks: 0,
            last_detect_bound: 0.0,
            last_detect_ticks: 0,
            free_forfeit: false,
        }
    }

    /// The generation and index that a fixpoint row's `data` names.
    fn split_data(data: u32) -> (u32, usize) {
        (
            (data & !FIXPOINT_BIT) >> GEN_SHIFT,
            (data & INDEX_MASK) as usize,
        )
    }

    /// The derived rows that `data` names, and the index among them.
    fn locate(&self, data: u32) -> Option<(&DerivedRows, usize)> {
        if data & (FIXPOINT_BIT | EQUIV_BIT) == EQUIV_BIT {
            let k = (data & !EQUIV_BIT) as usize;
            return (k < self.equiv_rows.len()).then_some((&self.equiv_rows, k));
        }
        if data & FIXPOINT_BIT == 0 {
            let k = data as usize;
            return (k < self.rows.len()).then_some((&self.rows, k));
        }
        let (g, k) = Self::split_data(data);
        let rows = if g == KEPT_GEN {
            &self.kept
        } else {
            self.gens[..self.num_gens].get(g as usize)?
        };
        (k < rows.len()).then_some((rows, k))
    }

    /// The activity of the fixpoint row `data` names.
    fn activity_mut(&mut self, data: u32) -> Option<&mut f64> {
        let (g, k) = Self::split_data(data);
        if g == KEPT_GEN {
            self.kept_activity.get_mut(k)
        } else {
            self.gen_activity
                .get_mut(g as usize)
                .and_then(|a| a.get_mut(k))
        }
    }

    /// The full row of the combination of `head` and `members`, over the
    /// variables the closure leaves free, pushed to `rows`; `false` if it
    /// overflows.
    fn push_full_row(
        base: &Supports,
        head: rows::Weighted,
        members: &[rows::Weighted],
        acc: &mut [i64],
        touched: &mut Vec<VarId>,
        rows: &mut DerivedRows,
    ) -> (bool, u64) {
        touched.clear();
        let mut constant = i128::from(head.weight) * i128::from(base.rhs(head.row));
        let mut ok = true;
        let mut read = 0u64;
        let terms = std::iter::once((head.row, head.weight, true))
            .chain(members.iter().map(|m| (m.row, -m.weight, false)));
        for (row, weight, is_head) in terms {
            if !is_head {
                constant -= i128::from(-weight) * i128::from(base.rhs(row));
            }
            for (j, a) in base.row(row) {
                read += 1;
                let slot = &mut acc[j.0 as usize];
                if *slot == 0 {
                    touched.push(j);
                }
                match a.checked_mul(weight).and_then(|v| slot.checked_add(v)) {
                    Some(v) if v.abs() < detect::MAX_MAGNITUDE => *slot = v,
                    _ => ok = false,
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        let constant = i64::try_from(constant)
            .ok()
            .filter(|c| c.abs() < detect::MAX_MAGNITUDE);
        if ok && let Some(constant) = constant {
            rows.push(
                head,
                members,
                touched
                    .iter()
                    .map(|&j| (j, acc[j.0 as usize]))
                    .filter(|&(_, e)| e != 0),
                constant,
            );
        } else {
            ok = false;
        }
        for &j in touched.iter() {
            acc[j.0 as usize] = 0;
        }
        (ok, read)
    }

    /// Merge the rows found at fixpoints into `kept`. When that takes `kept`
    /// past its cap, reduce it first, as a SAT solver reduces its learnt
    /// clauses: keep the new rows and the most active of the others, down to
    /// half the cap, halve the activities, and raise the cap. Only between
    /// passes: it renumbers the rows.
    fn merge_found(&mut self, ticks: &mut TickCounter) {
        if self.num_gens == 0 {
            return;
        }
        crate::trace_scope!("nested_fixpoint_merge");
        let new: usize = self.gens[..self.num_gens].iter().map(|r| r.len()).sum();
        let total = (self.kept.len() + new) as u64;
        let reduce = self.limits.fixpoint_cap > 0 && total > self.kept_cap;
        self.order.clear();
        if reduce {
            let keep_old = ((self.kept_cap / 2) as usize).saturating_sub(new);
            let mut ranked: Vec<u32> = (0..self.kept.len() as u32).collect();
            let activity = &self.kept_activity;
            ranked.sort_by(|&a, &b| {
                activity[b as usize]
                    .total_cmp(&activity[a as usize])
                    .then(a.cmp(&b))
            });
            self.stats.fixpoint_unused += ranked[keep_old.min(ranked.len())..]
                .iter()
                .filter(|&&k| activity[k as usize] == 0.0)
                .count() as u64;
            ranked.truncate(keep_old);
            ranked.sort_unstable();
            self.stats.fixpoint_reductions += 1;
            self.stats.fixpoint_removed += (self.kept.len() - ranked.len()) as u64;
            self.kept_cap = self
                .kept_cap
                .saturating_add(self.limits.fixpoint_cap_growth);
            crate::charge_span!(
                ticks,
                NESTED_PASS_ALPHA * self.kept.len() as u64,
                "nested_fixpoint_reduce",
                items = self.kept.len() as u64
            );
            for k in ranked {
                self.order
                    .push((self.kept.get(k as usize).head.row.0, KEPT_GEN, k));
            }
        } else {
            for k in 0..self.kept.len() {
                self.order
                    .push((self.kept.get(k).head.row.0, KEPT_GEN, k as u32));
            }
        }
        for g in 0..self.num_gens {
            for k in 0..self.gens[g].len() {
                self.order
                    .push((self.gens[g].get(k).head.row.0, g as u32, k as u32));
            }
        }
        // By head, stably: the kept rows first, then the generations in order.
        self.order.sort_by_key(|&(c, _, _)| c);
        self.merged.clear(self.num_rows);
        let mut activity = Vec::with_capacity(self.order.len());
        let decay = if reduce { 0.5 } else { 1.0 };
        for &(_, g, k) in &self.order {
            let (rows, a) = if g == KEPT_GEN {
                (&self.kept, self.kept_activity[k as usize])
            } else {
                (
                    &self.gens[g as usize],
                    self.gen_activity[g as usize][k as usize],
                )
            };
            let comb = rows.get(k as usize);
            self.merged.push(
                comb.head,
                rows.members(comb),
                rows.entries(comb),
                comb.constant,
            );
            activity.push(a * decay);
        }
        self.merged.finish();
        std::mem::swap(&mut self.kept, &mut self.merged);
        self.kept_activity = activity;
        if reduce {
            self.found_keys.clear();
            for k in 0..self.kept.len() {
                self.found_keys.insert(key(&self.kept, self.kept.get(k)));
            }
        }
        self.num_gens = 0;
        self.gen_var_start.iter_mut().for_each(|s| *s = 0);
        self.gen_var_heads.clear();
        let indexed = index_by_var(
            std::iter::once(&self.kept),
            &mut self.kept_var_start,
            &mut self.kept_var_heads,
            &mut self.index_pairs,
        );
        self.stats.fixpoint_kept = self.kept.len() as u64;
        let copied = self.kept.total_entries() as u64;
        crate::charge_span!(
            ticks,
            NESTED_MERGE_ALPHA * copied,
            "nested_fixpoint_merge",
            items = copied
        );
        Self::charge_index(ticks, indexed, 2 * self.kept_var_start.len() as u64);
    }

    /// Detect at a fixpoint: the exact nestings of the rows read through the
    /// fixings on the trail, kept if not known already.
    fn detect_at_fixpoint(&mut self, io: &mut Io<'_>) {
        if self.num_gens >= MAX_GENS {
            self.stats.fixpoint_capped += 1;
            return;
        }
        let start = io.ticks.elapsed();
        let allowance = self
            .limits
            .fixpoint_percent
            .saturating_mul(start)
            .saturating_add(
                self.limits
                    .fixpoint_free
                    .saturating_mul(self.first_fixpoint_ticks)
                    .saturating_mul(100),
            );
        let free = !self.free_forfeit
            && self.stats.fixpoint_ticks
                <= self
                    .limits
                    .fixpoint_free
                    .saturating_mul(self.first_fixpoint_ticks);
        if !free && self.stats.fixpoint_ticks.saturating_mul(100) > allowance {
            self.stats.fixpoint_skipped += 1;
            return;
        }
        // Past the free detections, detect only while the bound has gained
        // since the last detection at least `fixpoint_progress`/1000 of its
        // average rate over the solve: the bound's relative gain against the
        // ticks' relative growth. The rows found drive VAC work that the
        // share of the ticks would otherwise count in their own favour.
        let bound = io.rc.delta_zero().to_f64();
        if !free && self.limits.fixpoint_progress > 0 {
            let gained = bound - self.last_detect_bound;
            let spent = start.saturating_sub(self.last_detect_ticks) as f64;
            let rate = self.limits.fixpoint_progress as f64 / 1000.0;
            if gained * (start as f64) < rate * bound.abs().max(1.0) * spent {
                self.stats.fixpoint_skipped += 1;
                self.stats.fixpoint_stalled += 1;
                return;
            }
        }
        let mut stats = NestedStats::default();
        let subst = self
            .fixpoint_equiv
            .as_mut()
            .is_some_and(|fe| fe.classes_at(&self.base, io.trail, io.le_allowance, io.ticks));
        self.detector.detect_reduced(
            &self.base,
            io.trail,
            self.fixpoint_equiv
                .as_ref()
                .filter(|_| subst)
                .map(|fe| fe.substitution()),
            &self.limits,
            io.ticks,
            &mut self.found,
            &mut stats,
        );
        self.detector.release();
        self.stats.fixpoint_detections += 1;
        let g = self.num_gens;
        if self.gens.len() <= g {
            self.gens.push(DerivedRows::default());
            self.gen_activity.push(Vec::new());
        }
        let rows = &mut self.gens[g];
        rows.clear(self.num_rows);
        let mut read = 0u64;
        let rows_scope = crate::trace::SpanGuard::new("nested_fixpoint_rows");
        for k in 0..self.found.len() {
            let comb = self.found.get(k);
            self.members_buf.clear();
            self.members_buf.extend_from_slice(self.found.members(comb));
            let mut adds_edges = false;
            if subst && let Some(fe) = &mut self.fixpoint_equiv {
                // The combination over the free variables, then the
                // two-literal rows that move it onto the representatives.
                let n0 = self.members_buf.len();
                let terms = std::iter::once((comb.head.row, comb.head.weight))
                    .chain(self.members_buf.iter().map(|m| (m.row, -m.weight)));
                for (row, weight) in terms {
                    for (j, a) in self.base.row(row) {
                        read += 1;
                        if io.trail.value(j).is_some() {
                            continue;
                        }
                        let slot = &mut self.acc[j.0 as usize];
                        if *slot == 0 {
                            self.touched.push(j);
                        }
                        *slot = slot.saturating_add(a.saturating_mul(weight));
                    }
                }
                let closed = fe.close(&mut self.acc, &mut self.touched, &mut self.members_buf);
                for &j in &self.touched {
                    self.acc[j.0 as usize] = 0;
                }
                self.touched.clear();
                match closed {
                    Some(n) => read += n,
                    None => {
                        self.stats.fixpoint_equiv_failed += 1;
                        continue;
                    }
                }
                adds_edges = self.members_buf.len() > n0;
            }
            let h = key_of(comb.head, &self.members_buf);
            if self.root_keys.contains(&h) || self.found_keys.contains(&h) {
                continue;
            }
            if rows.len() > INDEX_MASK as usize {
                break;
            }
            let (pushed, n) = Self::push_full_row(
                &self.base,
                comb.head,
                &self.members_buf,
                &mut self.acc,
                &mut self.touched,
                rows,
            );
            read += n;
            if pushed {
                self.found_keys.insert(h);
                self.stats.fixpoint_equiv_rows += u64::from(adds_edges);
            }
        }
        rows.finish();
        crate::charge_span!(
            io.ticks,
            NESTED_FIXPOINT_ROW_ALPHA * read,
            "nested_fixpoint_rows",
            items = read
        );
        drop(rows_scope);
        self.gen_activity[g].clear();
        self.gen_activity[g].resize(rows.len(), 0.0);
        if !rows.is_empty() {
            crate::trace_scope!("nested_fixpoint_index");
            self.stats.fixpoint_productive += 1;
            self.stats.fixpoint_rows += rows.len() as u64;
            self.num_gens += 1;
            let indexed = index_by_var(
                self.gens[..self.num_gens].iter(),
                &mut self.gen_var_start,
                &mut self.gen_var_heads,
                &mut self.index_pairs,
            );
            Self::charge_index(io.ticks, indexed, self.gen_var_start.len() as u64);
            let added = self.gens[g].heads();
            let enqueued = added.len() as u64;
            crate::charge_span!(
                io.ticks,
                NESTED_PASS_ALPHA * enqueued,
                "nested_fixpoint_enqueue",
                items = enqueued
            );
            for &c in added {
                io.queue.enqueue(
                    PropId(self.first_prop + self.num_rows as u32 + c.0),
                    GROUP_LEVEL,
                );
            }
        }
        // A detection that finds nothing new gives no reason to expect the
        // next free one to; from here on, the progress test decides.
        if self.gens[g].is_empty() {
            self.free_forfeit = true;
        }
        let spent = io.ticks.elapsed() - start;
        if self.stats.fixpoint_detections == 1 {
            self.first_fixpoint_ticks = spent;
        }
        self.stats.fixpoint_ticks += spent;
        self.last_detect_bound = bound;
        self.last_detect_ticks = io.ticks.elapsed();
    }

    /// Index the heads by the variables of their derived rows.
    fn index_heads(&mut self) {
        self.rows.release_if_empty();
        self.equiv_rows.release_if_empty();
        if self.rows.is_empty() && self.equiv_rows.is_empty() {
            self.var_start = Vec::new();
            self.var_heads = Vec::new();
            return;
        }
        self.var_start.resize(self.num_vars + 1, 0);
        index_by_var(
            [&self.rows, &self.equiv_rows].into_iter(),
            &mut self.var_start,
            &mut self.var_heads,
            &mut self.index_pairs,
        );
    }

    /// Charge an [`index_by_var`] over the rows found at fixpoints: its
    /// sorted (variable, head) pairs and its passes over `vars` offsets.
    fn charge_index(ticks: &mut TickCounter, pairs: u64, vars: u64) {
        crate::charge_span!(
            ticks,
            NESTED_INDEX_PAIR_ALPHA * pairs,
            "nested_fixpoint_index_pairs",
            items = pairs
        );
        crate::charge_span!(
            ticks,
            NESTED_INDEX_VAR_ALPHA * vars,
            "nested_fixpoint_index_vars",
            items = vars
        );
    }

    fn enqueue_heads_of(&mut self, j: VarId, queue: &mut PropQueue) {
        let i = j.0 as usize;
        if let Some(&end) = self.var_start.get(i + 1) {
            let heads = &self.var_heads[self.var_start[i] as usize..end as usize];
            self.notified += heads.len() as u64;
            for &c in heads {
                queue.enqueue(PropId(self.first_prop + c), GROUP_LEVEL);
            }
        }
        if self.limits.fixpoint_percent > 0 {
            let nr = self.num_rows as u32;
            for (start, heads) in [
                (&self.kept_var_start, &self.kept_var_heads),
                (&self.gen_var_start, &self.gen_var_heads),
            ] {
                let heads = &heads[start[i] as usize..start[i + 1] as usize];
                self.notified += heads.len() as u64;
                for &c in heads {
                    queue.enqueue(PropId(self.first_prop + nr + c), GROUP_LEVEL);
                }
            }
            self.notified += 1;
            queue.enqueue(PropId(self.first_prop + 2 * nr), FIXPOINT_LEVEL);
        }
    }

    /// Bound consistency on the derived row named by `data` (see
    /// [`locate`](Self::locate)).
    fn run(&mut self, data: u32, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let fixpoint = data & FIXPOINT_BIT != 0;
        let merged = !fixpoint && data & EQUIV_BIT != 0;
        let (g, k) = Self::split_data(data);
        let (rows, k) = if merged {
            (&self.equiv_rows, (data & !EQUIV_BIT) as usize)
        } else if !fixpoint {
            (&self.rows, data as usize)
        } else if g == KEPT_GEN {
            (&self.kept, k)
        } else {
            (&self.gens[g as usize], k)
        };
        let comb = rows.get(k);
        let bounds = rows.bounds(comb, io.le_allowance, io.rc);
        if bounds == (None, None) {
            return None;
        }
        let entries = rows.num_entries(comb) as u64;
        crate::charge_span!(
            io.ticks,
            NESTED_SCAN_ALPHA * entries,
            "nested_scan",
            items = entries
        );
        let violated = rows::scan(rows, comb, bounds, io.trail, &mut self.forced);
        if let Some(side) = violated {
            self.stats.conflicts += 1;
            self.stats.fixpoint_conflicts += u64::from(fixpoint);
            self.stats.equiv_conflicts += u64::from(merged);
            let (named, le_side) = named_row(rows, comb, side);
            let rule = match side {
                Side::Upper => RULE_UPPER,
                Side::Lower => RULE_LOWER,
            };
            return Some((
                named,
                ConflictKind::Family {
                    family: 0,
                    rule,
                    data,
                    le_side,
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
            self.stats.fixpoint_forcings += u64::from(fixpoint);
            self.stats.equiv_forcings += u64::from(merged);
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

    /// The new columns are in no derived row and no equivalence.
    fn columns_added(&mut self, num_vars: usize) {
        self.num_vars = self.num_vars.max(num_vars);
        for start in [
            &mut self.var_start,
            &mut self.gen_var_start,
            &mut self.kept_var_start,
        ] {
            if let Some(&end) = start.last()
                && start.len() < num_vars + 1
            {
                start.resize(num_vars + 1, end);
            }
        }
        if !self.acc.is_empty() && self.acc.len() < num_vars {
            self.acc.resize(num_vars, 0);
        }
        for equiv in [&mut self.equiv, &mut self.fixpoint_equiv]
            .into_iter()
            .flatten()
        {
            equiv.grow_vars(num_vars);
        }
    }

    /// One instance per row, as a head; with detection at fixpoints, one
    /// more per row for its rows of the pass, and the detection.
    fn num_props(&self) -> usize {
        if self.limits.fixpoint_percent > 0 {
            2 * self.num_rows + 1
        } else {
            self.num_rows
        }
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn register(&self, _reg: &mut Registry) {}

    fn notified_of_every_fixing(&self) -> bool {
        true
    }

    /// Without equivalence classes or detection at fixpoints it keeps no
    /// state between passes. Its propagations are explained by several rows,
    /// so a retraction always takes them off.
    fn supports_retract(&self) -> bool {
        self.equiv.is_none() && self.fixpoint_equiv.is_none() && self.limits.fixpoint_percent == 0
    }

    fn wake_retracted(&mut self, j: VarId, queue: &mut PropQueue) {
        self.enqueue_heads_of(j, queue);
    }

    fn notify(&mut self, j: VarId, _value: bool, _watches: &[Watch], queue: &mut PropQueue) {
        if !self.root_mode {
            self.enqueue_heads_of(j, queue);
        }
    }

    fn run_ended(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        ticks: &mut TickCounter,
    ) -> bool {
        if !std::mem::take(&mut self.root_pending) {
            return false;
        }
        self.root_released = true;
        self.root_closure_changed(matrix, root_trail, ticks);
        !self.rows.is_empty()
    }

    fn root_closure_changed(
        &mut self,
        matrix: &ConstraintMatrix,
        root_trail: &Trail,
        ticks: &mut TickCounter,
    ) {
        if self.limits.defer_root && !self.root_released {
            self.root_pending = true;
            return;
        }
        if let Some(equiv) = &mut self.equiv {
            equiv.prepare(matrix, ticks, &mut self.stats);
        }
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
        if self.limits.fixpoint_percent > 0 {
            self.detector.save_supports(&mut self.base);
        }
        // Free the detector's index before the head index is built.
        self.detector.release();
        self.index_heads();
        if self.limits.fixpoint_percent > 0 {
            if let Some(fe) = &mut self.fixpoint_equiv {
                fe.prepare_from(&self.base);
            }
            self.root_keys.clear();
            for k in 0..self.rows.len() {
                self.root_keys.insert(key(&self.rows, self.rows.get(k)));
            }
            let saved = self.base.num_entries() as u64;
            crate::charge_span!(
                ticks,
                NESTED_PASS_ALPHA * saved,
                "nested_save_supports",
                items = saved
            );
        }
        let entries = self.rows.total_entries() as u64;
        crate::charge_span!(
            ticks,
            NESTED_PASS_ALPHA * entries,
            "nested_index_heads",
            items = entries
        );
        stats.root_ticks = ticks.elapsed() - start;
        self.stats.add(&stats);
        self.detect_ticks += stats.root_ticks;
    }

    fn report(&self, stats: &mut VacStats) {
        stats.nested.add(&self.stats);
    }

    fn begin_root(&mut self, _all: bool, _queue: &mut PropQueue) {
        self.root_mode = true;
    }

    fn rebuild_base(
        &mut self,
        _root_trail: &Trail,
        _seeds: &[i8],
        _rc: &crate::reduced_costs::ReducedCosts,
        _ticks: &mut TickCounter,
    ) {
    }

    /// Credit each row found at a fixpoint that explained part of `dir` with
    /// the multiplier mass the step moved through its rows: per row, the
    /// smaller of its weight in the explanation and its coefficient in `dir`.
    fn direction_applied(&mut self, dir: &Direction, step: f64) {
        let rows = std::mem::take(&mut self.explained_rows);
        for &(data, row, weight) in &rows {
            let d = dir.slack_coeff(row).to_f64().abs() + dir.eq_weight(row).to_f64().abs();
            if let Some(a) = self.activity_mut(data) {
                *a += step * weight.min(d);
            }
        }
        self.explained_rows = rows;
        self.explained_rows.clear();
    }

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
    fn begin_pass(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        self.root_mode = false;
        self.charge_notified(ticks);
        if let Some(equiv) = &mut self.equiv
            && equiv.refresh(
                problem,
                trail,
                le_allowance,
                ticks,
                &mut self.equiv_rows,
                &mut self.stats,
            )
        {
            self.index_heads();
            let entries = self.rows.total_entries() + self.equiv_rows.total_entries();
            crate::charge_span!(
                ticks,
                NESTED_PASS_ALPHA * entries as u64,
                "nested_index_heads",
                items = entries as u64
            );
        }
        for &c in self.equiv_rows.heads() {
            queue.enqueue(PropId(self.first_prop + c.0), GROUP_LEVEL);
        }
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
        if self.limits.fixpoint_percent > 0 {
            self.explained_rows.clear();
            self.merge_found(ticks);
            for &c in self.kept.heads() {
                queue.enqueue(
                    PropId(self.first_prop + self.num_rows as u32 + c.0),
                    GROUP_LEVEL,
                );
            }
            let kept = self.kept.heads().len() as u64;
            crate::charge_span!(
                ticks,
                NESTED_PASS_ALPHA * kept,
                "nested_begin_pass_kept",
                items = kept
            );
            queue.enqueue(
                PropId(self.first_prop + 2 * self.num_rows as u32),
                FIXPOINT_LEVEL,
            );
        }
    }

    /// A forcing on one derived row of a head moves the others.
    fn idempotent(&self, _p: PropId) -> bool {
        false
    }

    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        self.charge_notified(io.ticks);
        let i = (p.0 - self.first_prop) as usize;
        let nr = self.num_rows;
        if i < nr {
            let head = ConstraintId(i as u32);
            for k in self.rows.of_head(head) {
                let data = u32::try_from(k).expect("derived rows fit in u32");
                debug_assert!(data & EQUIV_BIT == 0);
                if let Some(conflict) = self.run(data, io) {
                    return Some(conflict);
                }
            }
            for k in self.equiv_rows.of_head(head) {
                let data = EQUIV_BIT | u32::try_from(k).expect("merged rows fit in u32");
                if let Some(conflict) = self.run(data, io) {
                    return Some(conflict);
                }
            }
        } else if i < 2 * nr {
            let head = ConstraintId((i - nr) as u32);
            for k in self.kept.of_head(head) {
                let data = FIXPOINT_BIT | KEPT_GEN << GEN_SHIFT | k as u32;
                if let Some(conflict) = self.run(data, io) {
                    return Some(conflict);
                }
            }
            for g in 0..self.num_gens {
                for k in self.gens[g].of_head(head) {
                    let data = FIXPOINT_BIT | (g as u32) << GEN_SHIFT | k as u32;
                    if let Some(conflict) = self.run(data, io) {
                        return Some(conflict);
                    }
                }
            }
        } else {
            self.detect_at_fixpoint(io);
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
        let (rows, k) = self.locate(data)?;
        if rows.get(k).head.row != c {
            return None;
        }
        self.run(data, io)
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
        // Taken while the rows are borrowed; an explanation that fails aborts
        // the analysis, and with it the step its rows would be credited for.
        let mut noted = std::mem::take(&mut self.explained_rows);
        let (rows, k) = self.locate(data)?;
        let comb = rows.get(k);
        let members = rows.members(comb);
        let upper = rule == RULE_UPPER;
        // Weights of the combination read as a `≥` row.
        let sign: i64 = if upper { -1 } else { 1 };
        let scale = match pivot {
            Some((j, c_j)) => {
                let e_j = rows.entries(comb).find(|&(k, _)| k == j).map(|(_, e)| e)?;
                let lambda = (-c_j).checked_div_narrow(ActiveScalar::from(sign * e_j))?;
                if lambda <= ActiveScalar::zero() {
                    return None;
                }
                lambda
            }
            None => ActiveScalar::from(1i64),
        };
        // A member subtracted is read on the side opposite the head's.
        let reads_le_side = if upper {
            !comb.head.equality || members.iter().any(|m| m.weight < 0 && !m.equality)
        } else {
            members.iter().any(|m| m.weight > 0 && !m.equality)
        };
        if reads_le_side {
            reason.note_le_side();
        }
        // A conflict's named row is in already, with weight ±1.
        let named = pivot.is_none().then(|| {
            let side = if upper { Side::Upper } else { Side::Lower };
            let (row, le_side) = named_row(rows, comb, side);
            (row, if le_side { -1 } else { 1 })
        });
        let mut entries = 0u64;
        let rows = std::iter::once((comb.head.row, sign * comb.head.weight))
            .chain(members.iter().map(|m| (m.row, -sign * m.weight)));
        for (row, weight) in rows {
            let seeded = match named {
                Some((named, seed)) if named == row => seed,
                _ => 0,
            };
            debug_assert!(named.is_none_or(|(named, _)| named == c));
            let full = weight;
            let weight = weight - seeded;
            if weight == 0 {
                continue;
            }
            if data & FIXPOINT_BIT != 0 {
                // The full weight: a conflict's named row is in with the rest.
                let mass = scale.to_f64() * full as f64;
                noted.push((data, row, mass.abs()));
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
        self.explained_rows = noted;
        Some(())
    }
}
