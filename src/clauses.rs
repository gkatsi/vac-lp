//! Clauses propagated with two watched literals (docs/ALGORITHM.md §7.1, "Clauses").
//!
//! A *clause* is an inequality row with unit coefficients whose degree is 1:
//! `Σ_{j∈P} x_j − Σ_{j∈N} x_j ≥ 1 − |N|`, the disjunction of the literals
//! `x_j` (`j ∈ P`) and `¬x_j` (`j ∈ N`). This family owns the clauses of the
//! model and propagates both its sides in place of the running sums of
//! [`crate::constraint_slack`]. An owned row is emptied in the working matrix,
//! so it has no running sum. A learned row's slack form reads the running sums
//! of its slacks' rows, so when one is adopted over an owned clause, the clause
//! is released ([`PropagatorKind::release`]) to the linear rows for the rest
//! of the solve. Its watchers are dropped when next met.
//!
//! ## The `≤` side
//!
//! Inside a θ level a clause may also have a `≤` side, at most `1 + u` of its
//! literals true ([`crate::propagation::PropagationContext::le_allowance`]).
//! It reacts to literals made true, which the watches ignore, so it is
//! propagated by counting: the clauses with a finite allowance are indexed by
//! literal, each is checked at the start of a pass, and each literal made true
//! re-checks the clauses that contain it. With `1 + u` literals true the others
//! are forced false; with more the row is violated. These forcings have kind
//! [`PropagationKind::Bound`], which conflict analysis reads on the side the
//! forced value implies.
//!
//! The index outlives the pass. It is rebuilt when every allowance may have
//! moved (θ changes) or the base is rebuilt. Otherwise it gains the clauses
//! a step gave an allowance, and keeps those that lost one, which the check
//! skips. The start check behaves as if it read every clause with an
//! allowance, in clause order, but reads only those that can deduce
//! anything there:
//!
//! - those that may hold `1 + u` true literals under the base (`le_pending`):
//!   those whose base did, those blocked, those whose allowance changed, and
//!   those a base patch gave a literal made true;
//! - those holding a literal made true since the base, and those holding
//!   one that a check earlier in the order made true.
//!
//! Every other clause holds as many true literals as under the base, and
//! fewer than `1 + u`.
//!
//! Each clause watches two of its literals, kept in its first two positions.
//! Only a watched literal made false wakes the clause: the watch moves to
//! another literal that is not false, or, when there is none, the other watch
//! is forced (or the clause is violated). Nothing is done when a literal is
//! made true or when the trail is rolled back, which is what the running sums
//! pay for.
//!
//! ## The invariant across passes
//!
//! Watches move only onto literals that are not false, and are never moved
//! back on a rollback. The trail of a pass is the *base* (the root closure and
//! the virtual seeds), then what the pass propagates; the pass is rolled back
//! to the base. Under the base, every clause is in one of three states:
//!
//! 1. both watches are not false;
//! 2. a watch is true;
//! 3. it is listed in `pending_base`, and visited at the start of every pass.
//!
//! A move made in a pass keeps a clause in its state. The base changes between
//! passes in three ways: the root closure grows (then the virtual base is
//! rebuilt and so is this family's, [`PropagatorKind::rebuild_base`]); θ moves
//! (the same); or a step changes some seeds ([`PropagatorKind::patch_base`]).
//! A patch walks the watch lists of the literals a seed made false and of the
//! literals a seed stopped making true: those are the only clauses whose state
//! can change.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::NO_LE_SIDE;
use crate::propagation::{BC_LEVEL, ConflictKind};
use crate::propagator::{Io, LeChanges, PropagatorKind, Registry, SEED_ONE, SEED_ZERO, Watch};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    CLAUSE_BASE_ALPHA, CLAUSE_LE_ALPHA, CLAUSE_LE_CANDIDATE_ALPHA, CLAUSE_LE_INDEX_ALPHA,
    CLAUSE_LE_QUEUED_ALPHA, CLAUSE_LE_SEED_ALPHA, CLAUSE_SEARCH_ALPHA, CLAUSE_WATCH_ALPHA,
};
use crate::trail::{PropagationKind, Trail};
use crate::vac::VacStats;

const NONE: u32 = u32::MAX;
/// [`WatchedClauses::fold_root`] runs once the occurrences of the variables
/// the root closure fixed since the last one reach `1 / FOLD_FRACTION` of the
/// literal array.
const FOLD_FRACTION: u64 = 8;
/// The rule of every propagation: bound consistency on the clause, which
/// conflict analysis resolves through the row.
const RULE_UNIT: u8 = 0;

/// A literal: `2j` is `x_j`, `2j + 1` is `¬x_j`.
type Lit = u32;

#[inline]
fn lit_var(l: Lit) -> VarId {
    VarId(l >> 1)
}

/// The literal fixing `j` to `value` makes false.
#[inline]
fn falsified(j: VarId, value: bool) -> Lit {
    2 * j.0 + value as u32
}

/// The value of literal `l` given its variable's value.
#[inline]
fn lit_value(l: Lit, var_value: Option<bool>) -> Option<bool> {
    var_value.map(|v| v != (l & 1 == 1))
}

/// Whether row `c` of `matrix` is a clause.
pub fn is_clause(matrix: &ConstraintMatrix, c: ConstraintId) -> bool {
    if matrix.is_equality(c) || matrix.row_len(c) == 0 {
        return false;
    }
    let mut negative = 0i64;
    for (_, a) in matrix.row(c) {
        match a {
            1 => {}
            -1 => negative += 1,
            _ => return false,
        }
    }
    matrix.rhs(c) + negative == 1
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClauseStats {
    pub clauses: u64,
    /// Watchers visited when their literal was made false.
    pub visits: u64,
    /// Watches moved to another literal above the root.
    pub moves: u64,
    pub forcings: u64,
    pub conflicts: u64,
    /// Clauses visited at the start of a pass because the base leaves them
    /// without two watches.
    pub base_visits: u64,
    /// Clauses given a `≤` side at the start of a pass, summed over passes.
    pub le_clauses: u64,
    /// `≤`-side checks (at the start of a pass and on a literal made true).
    pub le_checks: u64,
    pub le_forcings: u64,
    pub le_conflicts: u64,
    /// Clauses given back to the linear rows when a learned slack form read
    /// their slack.
    pub released: u64,
    /// Clauses satisfied at the root, left out of the watch lists, and the
    /// literals false at the root deleted from the clauses.
    pub root_satisfied: u64,
    pub root_false_lits: u64,
    /// Clauses satisfied at the root with multiplier 0, all of whose
    /// literals were deleted: neither side can propagate for the rest of
    /// the solve.
    pub root_inert: u64,
    /// Inert clauses that later got a `≤` side anyway (a dual put back by
    /// `--perturb-on-stall`); theirs is left unpropagated.
    pub inert_revived: u64,
}

impl ClauseStats {
    pub fn add(&mut self, o: &Self) {
        self.clauses += o.clauses;
        self.visits += o.visits;
        self.moves += o.moves;
        self.forcings += o.forcings;
        self.conflicts += o.conflicts;
        self.base_visits += o.base_visits;
        self.le_clauses += o.le_clauses;
        self.le_checks += o.le_checks;
        self.le_forcings += o.le_forcings;
        self.le_conflicts += o.le_conflicts;
        self.released += o.released;
        self.root_satisfied += o.root_satisfied;
        self.root_false_lits += o.root_false_lits;
        self.root_inert += o.root_inert;
        self.inert_revived += o.inert_revived;
    }
}

/// A clause in a watch list, with a literal of the clause whose truth lets
/// the visit stop without reading the clause.
#[derive(Debug, Clone, Copy)]
struct Watcher {
    clause: u32,
    blocker: Lit,
}

/// What a clause's watches say after [`WatchedClauses::rewatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Two watches not false, or a true one.
    Watched,
    /// Every literal but the first watch is false, and it is free.
    Unit(Lit),
    /// Every literal is false.
    Violated,
}

/// The family. See the module documentation.
#[cfg(feature = "mem-profile")]
impl WatchedClauses {
    /// Record the heap held by each part, and the watchers' count, with
    /// [`crate::memprof::note`].
    pub fn memprof_parts(&self) {
        use crate::memprof::{note, note_count, vec_bytes};
        fn lists<T>(v: &Vec<Vec<T>>) -> usize {
            vec_bytes(v) + v.iter().map(vec_bytes).sum::<usize>()
        }
        note("  clauses: watch lists", lists(&self.watches));
        note("  clauses: watch list headers", vec_bytes(&self.watches));
        let held: usize = self.watches.iter().map(|w| w.len()).sum();
        let cap: usize = self.watches.iter().map(|w| w.capacity()).sum();
        note_count("clauses: watchers held", held);
        note_count("clauses: watcher capacity", cap);
        note("  clauses: <= occurrence lists", self.le_occ.heap_bytes());
        note(
            "  clauses: literals",
            vec_bytes(&self.lits) + vec_bytes(&self.start),
        );
        note(
            "  clauses: per row and clause",
            vec_bytes(&self.owned)
                + vec_bytes(&self.row)
                + vec_bytes(&self.clause_of_row)
                + vec_bytes(&self.released)
                + vec_bytes(&self.root_sat)
                + vec_bytes(&self.occurrences)
                + vec_bytes(&self.in_pending_base)
                + vec_bytes(&self.le_indexed)
                + vec_bytes(&self.le_live),
        );
        note_count("clauses: clauses", self.row.len());
        note_count("clauses: literals", self.lits.len());
        let mut by_len = [0usize; 5];
        for k in 0..self.row.len() {
            let (s, e) = self.span(k);
            by_len[match e - s {
                0 | 1 => 0,
                2 => 1,
                3 => 2,
                4..=8 => 3,
                _ => 4,
            }] += 1;
        }
        note_count("clauses: of length 1", by_len[0]);
        note_count("clauses: of length 2", by_len[1]);
        note_count("clauses: of length 3", by_len[2]);
        note_count("clauses: of length 4-8", by_len[3]);
        note_count("clauses: of length > 8", by_len[4]);
        fn nonempty<T>(v: &[Vec<T>]) -> usize {
            v.iter().filter(|l| l.capacity() > 0).count()
        }
        note_count("clauses: watch lists allocated", nonempty(&self.watches));
        note_count(
            "clauses: <= entries held",
            self.le_occ
                .lit
                .iter()
                .map(|&l| self.le_occ.get(l).len())
                .sum(),
        );
        note_count(
            "clauses: <= entry capacity",
            self.le_occ.lists.iter().map(Vec::capacity).sum(),
        );
        note_count("clauses: <= lists allocated", nonempty(&self.le_occ.lists));
    }

    /// Heap bytes held (capacity) by the clause store and its watch lists.
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.owned)
            + vec_bytes(&self.row)
            + vec_bytes(&self.clause_of_row)
            + vec_bytes(&self.released)
            + vec_bytes(&self.start)
            + vec_bytes(&self.root_sat)
            + vec_bytes(&self.occurrences)
            + vec_bytes(&self.lits)
            + vec_bytes(&self.watches)
            + self.watches.iter().map(vec_bytes).sum::<usize>()
            + self.le_occ.heap_bytes()
    }
}

/// The `≤` index: per literal, the indexed clauses containing it, in clause
/// order. Few literals ever have a list, so each literal holds only a slot
/// (4 bytes) into the lists of those that do; a list emptied by
/// [`clear`](Self::clear) keeps its buffer for the next literal given that
/// slot.
#[derive(Default)]
struct LeIndex {
    /// The list of each literal in `lists`, `NONE` for none.
    slot: Vec<u32>,
    /// The lists in use are the first `lit.len()`; the rest are spare.
    lists: Vec<Vec<u32>>,
    /// The literal of each list in use.
    lit: Vec<Lit>,
}

impl LeIndex {
    fn new(num_lits: usize) -> Self {
        Self {
            slot: vec![NONE; num_lits],
            ..Self::default()
        }
    }

    fn grow(&mut self, num_lits: usize) {
        if self.slot.len() < num_lits {
            self.slot.resize(num_lits, NONE);
        }
    }

    #[inline]
    fn get(&self, l: Lit) -> &[u32] {
        match self.slot[l as usize] {
            NONE => &[],
            i => &self.lists[i as usize],
        }
    }

    /// The list of `l`, given one if it has none.
    fn get_mut(&mut self, l: Lit) -> &mut Vec<u32> {
        let mut i = self.slot[l as usize];
        if i == NONE {
            i = self.lit.len() as u32;
            self.slot[l as usize] = i;
            self.lit.push(l);
            if self.lists.len() < self.lit.len() {
                self.lists.push(Vec::new());
            }
        }
        &mut self.lists[i as usize]
    }

    /// Take the list of `l` out, to be given back by [`put`](Self::put).
    fn take(&mut self, l: Lit) -> Vec<u32> {
        match self.slot[l as usize] {
            NONE => Vec::new(),
            i => std::mem::take(&mut self.lists[i as usize]),
        }
    }

    fn put(&mut self, l: Lit, list: Vec<u32>) {
        let i = self.slot[l as usize];
        if i != NONE {
            self.lists[i as usize] = list;
        }
    }

    fn clear(&mut self) {
        for (i, &l) in self.lit.iter().enumerate() {
            self.slot[l as usize] = NONE;
            self.lists[i].clear();
        }
        self.lit.clear();
    }

    #[cfg(feature = "mem-profile")]
    fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.slot)
            + vec_bytes(&self.lit)
            + vec_bytes(&self.lists)
            + self.lists.iter().map(vec_bytes).sum::<usize>()
    }
}

#[derive(Default)]
pub struct WatchedClauses {
    owned: Vec<bool>,
    /// Row of each clause.
    row: Vec<ConstraintId>,
    /// Clause of each row, `NONE` for none or a released one.
    clause_of_row: Vec<u32>,
    /// Clauses given back to the linear rows ([`PropagatorKind::release`]).
    /// Their watchers are dropped when met.
    released: Vec<bool>,
    /// Literals of clause `k` are `lits[start[k]..start[k + 1]]`, stored
    /// contiguously in clause order; its watches are the first two. Literals
    /// false at the root are deleted and the array compacted
    /// ([`fold_root`](Self::fold_root)).
    start: Vec<u32>,
    lits: Vec<Lit>,
    /// Clauses satisfied at the root: never watched, since the root closure
    /// only grows during the life of this family (it is built afresh for each
    /// solve). Their `≤` sides are still propagated.
    root_sat: Vec<bool>,
    /// The root closure grew since its new literals were last counted.
    root_dirty: bool,
    /// Occurrences of each variable in the clauses, as built.
    occurrences: Vec<u32>,
    /// The root closure's length when its literals were last counted.
    counted_root_len: usize,
    /// Occurrences of the variables the root closure fixed since the last
    /// [`fold_root`](Self::fold_root): a bound on the literals it would
    /// delete plus the clauses it would find satisfied.
    fold_pending: u64,
    /// Watchers of each literal. An entry whose clause no longer watches the
    /// literal is dropped when met.
    watches: Vec<Vec<Watcher>>,
    /// Literals made false that the running pass has yet to visit.
    queue: Vec<Lit>,
    head: usize,
    /// The entries of `queue` before this one had every clause with a `≤`
    /// side that contains the literal they make true checked by a start
    /// check: their visit need not check them again, nor a later start check
    /// of a pass that keeps the trail.
    le_done: usize,
    /// Clauses to check under the trail at the start of a pass that kept the
    /// previous trail ([`PropagatorKind::begin_kept_pass`]): those a base
    /// patch rewatched under the base, and those that watched a literal a
    /// retraction made free. Cleared by an ordinary pass, which starts
    /// from the base.
    recheck: Vec<u32>,
    recheck_head: usize,
    /// Watchers read by [`PropagatorKind::retracted`] since the last pass.
    retract_walked: u64,
    /// `≤` candidates read by `retracted` since the last pass began.
    retract_le_walked: u64,
    /// State 3 of the module documentation.
    pending_base: Vec<u32>,
    in_pending_base: Vec<bool>,
    /// The pass has yet to visit `pending_base`.
    visit_base: bool,
    /// The last pass visited every clause of `pending_base`, so that a pass
    /// keeping its trail need not: what changed since is in `recheck`.
    base_settled: bool,
    /// Watches are to be chosen afresh against the trail of the next run.
    init: bool,
    /// The watch lists have been sized once by `rewatch_all`.
    watches_sized: bool,
    /// The `≤` side; see "The `≤` side" in the module documentation.
    /// Clauses in the index (`le_indexed` as a set and as a list): a superset
    /// of those with a finite allowance.
    le_indexed: Vec<bool>,
    le_indexed_list: Vec<u32>,
    /// Clauses with a finite allowance, and their number.
    le_live: Vec<bool>,
    le_live_count: usize,
    /// The indexed clauses containing each literal, in clause order.
    le_occ: LeIndex,
    /// The index is to be rebuilt from the rows with an allowance, and every
    /// one of them checked, at the start of the next pass.
    le_rebuild: bool,
    /// Clauses to check at the start of the next pass (`le_pending_set` as a
    /// set); with the clauses holding a literal made true since the base,
    /// a superset of those whose check can deduce anything.
    le_pending: Vec<u32>,
    le_pending_set: StampSet<u32>,
    /// Outside the root closure: the `≤` sides are propagated.
    le_active: bool,
    /// The pass has yet to make its start check.
    le_visit_all: bool,
    /// The length of the base, the trail at the start of the pass.
    le_base: usize,
    /// The start check's candidates, in clause order, and the set of those
    /// queued or checked.
    le_heap: BinaryHeap<Reverse<u32>>,
    le_seen: StampSet<u32>,
    root_mode: bool,
    first_prop: u32,
    stats: ClauseStats,
}

impl WatchedClauses {
    /// The clauses of `matrix` among rows `0..rows_end` that `taken` (indexed
    /// by row, possibly shorter) leaves free.
    pub fn new(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        rows_end: usize,
        taken: &[bool],
    ) -> Self {
        let nc = matrix.num_constraints();
        let mut f = Self {
            owned: vec![false; nc],
            clause_of_row: vec![NONE; nc],
            watches: vec![Vec::new(); 2 * num_vars],
            le_occ: LeIndex::new(2 * num_vars),
            start: vec![0],
            init: true,
            ..Self::default()
        };
        for i in 0..rows_end.min(nc) {
            let c = ConstraintId(i as u32);
            if taken.get(i).copied().unwrap_or(false) || !is_clause(matrix, c) {
                continue;
            }
            f.owned[i] = true;
            f.clause_of_row[i] = f.row.len() as u32;
            f.row.push(c);
            for (j, a) in matrix.row(c) {
                f.lits.push(2 * j.0 + (a < 0) as u32);
            }
            f.start.push(f.lits.len() as u32);
        }
        f.occurrences = vec![0; num_vars];
        for &l in &f.lits {
            f.occurrences[lit_var(l).0 as usize] += 1;
        }
        f.root_sat = vec![false; f.row.len()];
        f.in_pending_base = vec![false; f.row.len()];
        f.released = vec![false; f.row.len()];
        f.le_indexed = vec![false; f.row.len()];
        f.le_live = vec![false; f.row.len()];
        f.le_pending_set = StampSet::new(f.row.len());
        f.le_seen = StampSet::new(f.row.len());
        f.le_rebuild = true;
        f.stats.clauses = f.row.len() as u64;
        f
    }

    pub fn is_empty(&self) -> bool {
        self.row.is_empty()
    }

    #[inline]
    fn span(&self, k: usize) -> (usize, usize) {
        (self.start[k] as usize, self.start[k + 1] as usize)
    }

    /// Delete from every clause its literals false at the root, unless
    /// fewer than two would remain in a clause not satisfied there (one the
    /// closure leaves short of two free literals, which is blocked), and mark
    /// the clauses satisfied at the root, which get no watches. The literal
    /// array is compacted in the same sweep. The root closure only grows
    /// while this family lives, so a deleted literal can never become
    /// non-false again.
    ///
    /// A clause satisfied at the root whose multiplier is 0 loses all its
    /// literals. Its `≥` side never propagates, so it never enters a
    /// conflict, and the Farkas oracle leaves out of its LP a row its fixed
    /// columns satisfy that has no `≤` side; only a direction raises a
    /// multiplier, so this one stays 0, and the `≤` side never opens.
    /// (Perturbation can put back a dual in which it was positive;
    /// `inert_revived` counts those, whose `≤` side then goes
    /// unpropagated, a loss of propagation only.)
    ///
    /// Run with the watch lists about to be rebuilt: it moves the literals
    /// they point into. Returns the literals read.
    fn fold_root(&mut self, root_trail: &Trail, rc: &ReducedCosts) -> u64 {
        let mut read = self.lits.len() as u64;
        let mut w = 0usize;
        let mut s = 0usize;
        for k in 0..self.row.len() {
            let e = self.start[k + 1] as usize;
            self.start[k] = w as u32;
            let mut sat = false;
            let mut false_count = 0;
            if !self.released[k] {
                for &l in &self.lits[s..e] {
                    match lit_value(l, root_trail.value(lit_var(l))) {
                        Some(true) => sat = true,
                        Some(false) => false_count += 1,
                        None => {}
                    }
                }
            }
            if sat && !self.root_sat[k] {
                self.root_sat[k] = true;
                self.stats.root_satisfied += 1;
            }
            // A multiplier read, priced as a literal's.
            read += self.root_sat[k] as u64;
            if self.root_sat[k]
                && rc.rc_slack(self.row[k]) <= <ActiveScalar as crate::scalar::Scalar>::zero()
            {
                if e > s {
                    self.stats.root_inert += 1;
                }
            } else if false_count > 0 && (sat || e - s - false_count >= 2) {
                for i in s..e {
                    let l = self.lits[i];
                    if lit_value(l, root_trail.value(lit_var(l))) != Some(false) {
                        self.lits[w] = l;
                        w += 1;
                    }
                }
                self.stats.root_false_lits += false_count as u64;
            } else {
                self.lits.copy_within(s..e, w);
                w += e - s;
            }
            s = e;
        }
        self.start[self.row.len()] = w as u32;
        self.lits.truncate(w);
        read
    }

    /// Move each false watch of clause `k` to a literal that is not false
    /// under `value`, pushing a watcher for it, and say what the watches give.
    /// The old watcher is left in its list, which drops it when met.
    /// `searched` counts the literals read.
    fn rewatch(
        &mut self,
        k: usize,
        value: impl Fn(VarId) -> Option<bool>,
        searched: &mut u64,
    ) -> State {
        let (s, e) = self.span(k);
        let val = |l: Lit| lit_value(l, value(lit_var(l)));
        if e - s == 1 {
            *searched += 1;
            return match val(self.lits[s]) {
                Some(false) => State::Violated,
                Some(true) => State::Watched,
                None => State::Unit(self.lits[s]),
            };
        }
        for w in 0..2 {
            *searched += 1;
            if val(self.lits[s + w]) != Some(false) {
                continue;
            }
            for i in s + 2..e {
                *searched += 1;
                if val(self.lits[i]) != Some(false) {
                    self.lits.swap(s + w, i);
                    let other = self.lits[s + 1 - w];
                    self.watches[self.lits[s + w] as usize].push(Watcher {
                        clause: k as u32,
                        blocker: other,
                    });
                    break;
                }
            }
        }
        let (a, b) = (val(self.lits[s]), val(self.lits[s + 1]));
        match (a, b) {
            (Some(true), _) | (_, Some(true)) => State::Watched,
            (None, None) => State::Watched,
            (None, Some(false)) => State::Unit(self.lits[s]),
            (Some(false), None) => {
                self.lits.swap(s, s + 1);
                State::Unit(self.lits[s])
            }
            (Some(false), Some(false)) => State::Violated,
        }
    }

    /// Choose every clause's watches afresh under `value` and rebuild the
    /// watch lists. Returns the clauses left in state `Unit` or `Violated`
    /// in `pending_base`.
    ///
    /// `root` is the root closure. A clause of one literal true there gets no
    /// watcher: the root closure only grows until the watches are next chosen
    /// afresh, so the literal is never made false, and its watcher would
    /// never be visited.
    ///
    /// The first time, the lists are sized exactly before they are filled: a
    /// list grown from empty gets room for four watchers, and most hold one
    /// or two. The watchers are pushed in the same order either way.
    fn rewatch_all(
        &mut self,
        value: impl Fn(VarId) -> Option<bool> + Copy,
        root: impl Fn(VarId) -> Option<bool> + Copy,
    ) -> u64 {
        for list in &mut self.watches {
            list.clear();
        }
        self.clear_pending_base();
        let size = !self.watches_sized;
        self.watches_sized = true;
        let mut count: Vec<u32> = if size {
            vec![0; self.watches.len()]
        } else {
            Vec::new()
        };
        let mut searched = 0u64;
        for k in 0..self.row.len() {
            if self.released[k] || self.root_sat[k] {
                continue;
            }
            let (s, e) = self.span(k);
            // Stable order: watches first among the literals not false.
            let mut placed = 0;
            for i in s..e {
                searched += 1;
                let l = self.lits[i];
                if lit_value(l, value(lit_var(l))) != Some(false) {
                    self.lits.swap(s + placed, i);
                    placed += 1;
                    if placed == 2 {
                        break;
                    }
                }
            }
            if size {
                if let Some(a) = self.watch_lits(k, root) {
                    count[a.0 as usize] += 1;
                    if let Some(b) = a.1 {
                        count[b as usize] += 1;
                    }
                }
            } else {
                self.push_watchers(k, root);
            }
            let true_watch = (0..placed.min(e - s)).any(|w| {
                lit_value(self.lits[s + w], value(lit_var(self.lits[s + w]))) == Some(true)
            });
            // A clause of one literal is unit until it is true.
            if !true_watch && (placed < 2 || e - s == 1) {
                self.add_pending_base(k);
            }
        }
        if size {
            for (list, &n) in self.watches.iter_mut().zip(&count) {
                list.reserve_exact(n as usize);
            }
            drop(count);
            for k in 0..self.row.len() {
                if !self.released[k] && !self.root_sat[k] {
                    self.push_watchers(k, root);
                }
            }
        }
        searched
    }

    /// The literals clause `k` watches, as placed by
    /// [`rewatch_all`](Self::rewatch_all): none for a clause of one literal
    /// true under `root`, one for another clause of one literal.
    #[inline]
    fn watch_lits(
        &self,
        k: usize,
        root: impl Fn(VarId) -> Option<bool>,
    ) -> Option<(Lit, Option<Lit>)> {
        let (s, e) = self.span(k);
        let a = self.lits[s];
        if e - s == 1 {
            (lit_value(a, root(lit_var(a))) != Some(true)).then_some((a, None))
        } else {
            Some((a, Some(self.lits[s + 1])))
        }
    }

    fn push_watchers(&mut self, k: usize, root: impl Fn(VarId) -> Option<bool>) {
        let clause = k as u32;
        match self.watch_lits(k, root) {
            None => {}
            Some((a, None)) => self.watches[a as usize].push(Watcher { clause, blocker: a }),
            Some((a, Some(b))) => {
                self.watches[a as usize].push(Watcher { clause, blocker: b });
                self.watches[b as usize].push(Watcher { clause, blocker: a });
            }
        }
    }

    fn clear_pending_base(&mut self) {
        for &k in &self.pending_base {
            self.in_pending_base[k as usize] = false;
        }
        self.pending_base.clear();
    }

    fn add_pending_base(&mut self, k: usize) {
        if !self.in_pending_base[k] {
            self.in_pending_base[k] = true;
            self.pending_base.push(k as u32);
        }
    }

    /// Whether clause `k` watches `l`.
    #[inline]
    fn watches_lit(&self, k: usize, l: Lit) -> bool {
        let (s, e) = self.span(k);
        self.lits[s] == l || (e - s > 1 && self.lits[s + 1] == l)
    }

    /// Re-examine under the base every clause watching `l`, after a seed made
    /// `l` false or stopped making it true.
    fn rewatch_list_at_base(
        &mut self,
        l: Lit,
        value: impl Fn(VarId) -> Option<bool> + Copy,
    ) -> u64 {
        let mut list = std::mem::take(&mut self.watches[l as usize]);
        let mut searched = 0u64;
        let mut kept = 0;
        for i in 0..list.len() {
            let w = list[i];
            let k = w.clause as usize;
            if self.released[k] || !self.watches_lit(k, l) {
                continue;
            }
            self.recheck.push(k as u32);
            if self.rewatch(k, value, &mut searched) != State::Watched {
                self.add_pending_base(k);
            }
            if self.watches_lit(k, l) {
                list[kept] = w;
                kept += 1;
            }
        }
        list.truncate(kept);
        // Watchers pushed onto `l` while it was taken out: none, since a watch
        // moves only onto a literal that is not false, and `l` keeps watchers
        // only when it is not false, in which case nothing moved off it.
        debug_assert!(self.watches[l as usize].is_empty());
        self.watches[l as usize] = list;
        searched + kept as u64
    }

    /// Fix the literal `l` true as the propagation of clause `k`, and queue
    /// the literal it makes false.
    fn force(&mut self, k: usize, l: Lit, io: &mut Io<'_>) {
        let kind = if self.root_mode {
            PropagationKind::Bound
        } else {
            PropagationKind::Family {
                family: 0,
                rule: RULE_UNIT,
                data: 0,
            }
        };
        let end = io.trail_end();
        self.push_lit(k, l, kind, end, io);
        self.stats.forcings += 1;
    }

    fn push_lit(&mut self, k: usize, l: Lit, kind: PropagationKind, end: u32, io: &mut Io<'_>) {
        let j = lit_var(l);
        let value = l & 1 == 0;
        io.push(j, value, self.row[k], kind, end);
        self.queue.push(falsified(j, value));
    }

    /// Check the `≤` side of clause `k`, at most `1 + u` literals true.
    /// `read` counts the literals read. Returns, with any conflict, whether
    /// the clause must be checked at the start of the next pass if neither
    /// its allowance nor the base changes: it is blocked, or the first `base`
    /// entries of the trail (the base, at the start check) make `1 + u` of
    /// its literals true. With `base` 0 the answer is meaningless.
    fn le_check(
        &mut self,
        k: usize,
        io: &mut Io<'_>,
        read: &mut u64,
        base: usize,
    ) -> (Option<(ConstraintId, ConflictKind)>, bool) {
        if self.released[k] {
            return (None, false);
        }
        let c = self.row[k];
        let u = match io.le_allowance.get(c.0 as usize) {
            Some(&u) if u != NO_LE_SIDE => u,
            _ => return (None, false),
        };
        if io.rc.blocked_constraint(c) {
            return (None, true);
        }
        self.stats.le_checks += 1;
        let (s, e) = self.span(k);
        *read += (e - s) as u64;
        let mut true_count = 0i64;
        let mut base_true = 0i64;
        let mut free = 0usize;
        for &l in &self.lits[s..e] {
            match lit_value(l, io.trail.value(lit_var(l))) {
                Some(true) => {
                    true_count += 1;
                    if base > 0 && io.trail.position(lit_var(l)).is_some_and(|p| p < base) {
                        base_true += 1;
                    }
                }
                None => free += 1,
                Some(false) => {}
            }
        }
        let hit = base_true > u;
        if true_count > 1 + u {
            self.stats.le_conflicts += 1;
            return (Some((c, ConflictKind::Overshoot)), hit);
        }
        if true_count < 1 + u || free == 0 {
            return (None, hit);
        }
        let end = io.trail_end();
        for i in s..e {
            let l = self.lits[i];
            if lit_value(l, io.trail.value(lit_var(l))).is_none() {
                self.push_lit(k, l ^ 1, PropagationKind::Bound, end, io);
                self.stats.le_forcings += 1;
            }
        }
        (None, hit)
    }

    /// Check the `≤` side of every clause containing `l`, just made true.
    fn le_visit(&mut self, l: Lit, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        if !self.le_active || self.le_occ.get(l).is_empty() {
            return None;
        }
        let list = self.le_occ.take(l);
        let mut read = 0u64;
        let mut conflict = None;
        for &k in &list {
            conflict = self.le_check(k as usize, io, &mut read, 0).0;
            if conflict.is_some() {
                break;
            }
        }
        self.le_occ.put(l, list);
        crate::charge_span!(io.ticks, CLAUSE_LE_ALPHA * read, "clause_le", items = read);
        conflict
    }

    /// The start check of a pass: the `≤` side of every clause that can
    /// deduce anything, in clause order, as if every clause with a finite
    /// allowance were checked in that order. A clause neither pending nor
    /// holding a literal made true since the base, nor one made true by a
    /// check earlier in this order, holds as many true literals as under the
    /// base, where (by `le_pending`) it holds fewer than `1 + u`.
    fn le_start_check(&mut self, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        crate::trace_scope!("clause_le");
        self.le_seen.clear();
        self.le_heap.clear();
        let mut walked = 0u64;
        let pending = std::mem::take(&mut self.le_pending);
        for &k in &pending {
            if self.le_seen.insert(k as usize) {
                self.le_heap.push(Reverse(k));
            }
        }
        self.le_pending = pending;
        self.le_pending.clear();
        self.le_pending_set.clear();
        // The literals made true since the base, by the replay or another
        // family, before this family ran.
        let seeded = self.queue.len();
        let from = self.head.max(self.le_done);
        for q in from..seeded {
            walked += self.le_seed_heap(self.queue[q] ^ 1, 0);
        }
        let seeds = seeded.saturating_sub(from) as u64;
        crate::charge_span!(
            io.ticks,
            CLAUSE_LE_SEED_ALPHA * seeds,
            "clause_le_seeds",
            items = seeds
        );
        let mut read = 0u64;
        let mut queued = 0u64;
        let mut conflict = None;
        while let Some(Reverse(k)) = self.le_heap.pop() {
            queued += 1;
            self.stats.le_clauses += 1;
            let before = self.queue.len();
            let (c, hit) = self.le_check(k as usize, io, &mut read, self.le_base);
            if hit {
                self.le_pend(k);
            }
            if c.is_some() {
                conflict = c;
                break;
            }
            // A clause later in the order that a forcing gives a literal
            // made true is checked in its place.
            for q in before..self.queue.len() {
                walked += self.le_seed_heap(self.queue[q] ^ 1, k + 1);
            }
        }
        // Cut short by a conflict: the candidates left wait for the next pass.
        while let Some(Reverse(k)) = self.le_heap.pop() {
            queued += 1;
            self.le_pend(k);
        }
        // A literal a forcing above made true had only the clauses after the
        // forcing's checked: its visit checks the rest.
        self.le_done = seeded;
        crate::charge_span!(io.ticks, CLAUSE_LE_ALPHA * read, "clause_le", items = read);
        crate::charge_span!(
            io.ticks,
            CLAUSE_LE_QUEUED_ALPHA * queued,
            "clause_le_queued",
            items = queued
        );
        crate::charge_span!(
            io.ticks,
            CLAUSE_LE_CANDIDATE_ALPHA * walked,
            "clause_le_candidates",
            items = walked
        );
        conflict
    }

    /// Queue for the start check the indexed clauses from `min` on that
    /// contain `l`. Returns the entries read.
    fn le_seed_heap(&mut self, l: Lit, min: u32) -> u64 {
        let list = self.le_occ.get(l);
        let from = list.partition_point(|&k| k < min);
        for &k in &list[from..] {
            if self.le_seen.insert(k as usize) {
                self.le_heap.push(Reverse(k));
            }
        }
        list.len() as u64
    }

    fn le_pend(&mut self, k: u32) {
        if self.le_pending_set.insert(k as usize) {
            self.le_pending.push(k);
        }
    }

    /// Put clause `k` in the index, keeping each literal's list in clause
    /// order. Returns the literals indexed.
    fn le_index(&mut self, k: u32) -> u64 {
        if self.le_indexed[k as usize] {
            return 0;
        }
        self.le_indexed[k as usize] = true;
        self.le_indexed_list.push(k);
        let (s, e) = self.span(k as usize);
        for i in s..e {
            let l = self.lits[i];
            let list = self.le_occ.get_mut(l);
            match list.last() {
                Some(&last) if last > k => {
                    let at = list.partition_point(|&x| x < k);
                    list.insert(at, k);
                }
                _ => list.push(k),
            }
        }
        (e - s) as u64
    }

    /// Empty the index.
    fn le_clear_index(&mut self) {
        // The index is largest just before it is emptied.
        #[cfg(feature = "mem-profile")]
        self.memprof_parts();
        self.le_occ.clear();
        for &k in &self.le_indexed_list {
            self.le_indexed[k as usize] = false;
            self.le_live[k as usize] = false;
        }
        self.le_indexed_list.clear();
        self.le_live_count = 0;
    }

    fn le_set_live(&mut self, k: u32, live: bool) {
        if live && self.root_sat[k as usize] {
            let (s, e) = self.span(k as usize);
            if s == e {
                self.stats.inert_revived += 1;
            }
        }
        if self.le_live[k as usize] != live {
            self.le_live[k as usize] = live;
            if live {
                self.le_live_count += 1;
            } else {
                self.le_live_count -= 1;
            }
        }
    }

    /// Act on what [`Self::rewatch`] found for clause `k` under the trail.
    fn settle(
        &mut self,
        k: usize,
        state: State,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        match state {
            State::Watched => None,
            _ if io.rc.blocked_constraint(self.row[k]) => None,
            State::Unit(l) => {
                self.force(k, l, io);
                None
            }
            State::Violated => {
                self.stats.conflicts += 1;
                Some((self.row[k], ConflictKind::Undershoot))
            }
        }
    }

    /// Visit the watchers of `l`, just made false.
    fn visit(&mut self, l: Lit, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let mut list = std::mem::take(&mut self.watches[l as usize]);
        let mut searched = 0u64;
        let mut kept = 0;
        let mut i = 0;
        let mut conflict = None;
        while i < list.len() {
            let w = list[i];
            i += 1;
            if lit_value(w.blocker, io.trail.value(lit_var(w.blocker))) == Some(true) {
                list[kept] = w;
                kept += 1;
                continue;
            }
            let k = w.clause as usize;
            if self.released[k] {
                continue;
            }
            let (s, e) = self.span(k);
            if e - s == 1 {
                if self.lits[s] != l {
                    continue;
                }
                list[kept] = w;
                kept += 1;
                if !io.rc.blocked_constraint(self.row[k]) {
                    self.stats.conflicts += 1;
                    conflict = Some((self.row[k], ConflictKind::Undershoot));
                    break;
                }
                continue;
            }
            // The false watch goes second.
            if self.lits[s] == l {
                self.lits.swap(s, s + 1);
            } else if self.lits[s + 1] != l {
                // Stale: the clause moved off `l`.
                continue;
            }
            let other = self.lits[s];
            let other_value = lit_value(other, io.trail.value(lit_var(other)));
            if other != w.blocker && other_value == Some(true) {
                list[kept] = Watcher {
                    clause: w.clause,
                    blocker: other,
                };
                kept += 1;
                continue;
            }
            let mut moved = false;
            for p in s + 2..e {
                searched += 1;
                let q = self.lits[p];
                if lit_value(q, io.trail.value(lit_var(q))) != Some(false) {
                    self.lits.swap(s + 1, p);
                    self.watches[q as usize].push(Watcher {
                        clause: w.clause,
                        blocker: other,
                    });
                    moved = true;
                    break;
                }
            }
            if moved {
                self.stats.moves += 1;
                continue;
            }
            list[kept] = Watcher {
                clause: w.clause,
                blocker: other,
            };
            kept += 1;
            if io.rc.blocked_constraint(self.row[k]) {
                continue;
            }
            match other_value {
                Some(true) => {}
                None => self.force(k, other, io),
                Some(false) => {
                    self.stats.conflicts += 1;
                    conflict = Some((self.row[k], ConflictKind::Undershoot));
                    break;
                }
            }
        }
        // Keep the watchers not reached.
        while i < list.len() {
            list[kept] = list[i];
            kept += 1;
            i += 1;
        }
        let visited = i as u64;
        self.stats.visits += visited;
        list.truncate(kept);
        debug_assert!(self.watches[l as usize].is_empty());
        self.watches[l as usize] = list;
        crate::charge_span!(
            io.ticks,
            CLAUSE_WATCH_ALPHA * visited,
            "clause_watch",
            items = visited
        );
        if searched > 0 {
            crate::charge_span!(
                io.ticks,
                CLAUSE_SEARCH_ALPHA * searched,
                "clause_search",
                items = searched
            );
        }
        conflict
    }

    fn run(&mut self, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        crate::trace_scope!("clause_run");
        if self.init {
            crate::trace_scope!("clause_init");
            self.init = false;
            let trail: &Trail = io.trail;
            // In root mode the trail is the root closure; a first run outside
            // it (pure LP, no closure) is a working pass.
            let root_mode = self.root_mode;
            let searched = self.rewatch_all(
                |j| trail.value(j),
                |j| if root_mode { trail.value(j) } else { None },
            );
            crate::charge_span!(
                io.ticks,
                CLAUSE_BASE_ALPHA * searched,
                "clause_base",
                items = searched
            );
            self.visit_base = true;
        }
        if self.visit_base {
            self.visit_base = false;
            self.base_settled = false;
            let mut searched = 0u64;
            for b in 0..self.pending_base.len() {
                let k = self.pending_base[b] as usize;
                self.stats.base_visits += 1;
                let trail: &Trail = io.trail;
                let state = self.rewatch(k, |j| trail.value(j), &mut searched);
                if let Some(conflict) = self.settle(k, state, io) {
                    return Some(conflict);
                }
            }
            crate::charge_span!(
                io.ticks,
                CLAUSE_SEARCH_ALPHA * searched,
                "clause_search",
                items = searched
            );
            self.base_settled = true;
        }
        if self.le_visit_all {
            self.le_visit_all = false;
            if let Some(conflict) = self.le_start_check(io) {
                return Some(conflict);
            }
        }
        if self.recheck_head < self.recheck.len() {
            let mut searched = 0u64;
            let mut conflict = None;
            while self.recheck_head < self.recheck.len() {
                let k = self.recheck[self.recheck_head] as usize;
                self.recheck_head += 1;
                if self.released[k] {
                    continue;
                }
                let trail: &Trail = io.trail;
                let state = self.rewatch(k, |j| trail.value(j), &mut searched);
                conflict = self.settle(k, state, io);
                if conflict.is_some() {
                    break;
                }
            }
            crate::charge_span!(
                io.ticks,
                CLAUSE_SEARCH_ALPHA * searched,
                "clause_recheck",
                items = searched
            );
            if conflict.is_some() {
                return conflict;
            }
            self.recheck.clear();
            self.recheck_head = 0;
        }
        while self.head < self.queue.len() {
            let l = self.queue[self.head];
            self.head += 1;
            // A pass that kept the trail carries over the literals the last
            // one had yet to visit; a retraction may have freed some.
            if lit_value(l, io.trail.value(lit_var(l))) != Some(false) {
                continue;
            }
            if let Some(conflict) = self.visit(l, io) {
                return Some(conflict);
            }
            if self.head > self.le_done
                && let Some(conflict) = self.le_visit(l ^ 1, io)
            {
                return Some(conflict);
            }
        }
        self.queue.clear();
        self.head = 0;
        self.le_done = 0;
        None
    }

    fn enqueue(&self, queue: &mut PropQueue) {
        queue.enqueue(PropId(self.first_prop), BC_LEVEL);
    }

    fn reset_events(&mut self) {
        self.queue.clear();
        self.head = 0;
        self.le_done = 0;
    }
}

/// The value of `j` under the base: the root closure, then the seeds.
#[inline]
fn base_value(root_trail: &Trail, seeds: &[i8], j: VarId) -> Option<bool> {
    root_trail.value(j).or(match seeds.get(j.0 as usize) {
        Some(&SEED_ONE) => Some(true),
        Some(&SEED_ZERO) => Some(false),
        _ => None,
    })
}

impl PropagatorKind for WatchedClauses {
    fn owned_rows(&self) -> &[bool] {
        &self.owned
    }

    /// The new columns' literals watch no clause.
    fn columns_added(&mut self, num_vars: usize) {
        if self.watches.len() < 2 * num_vars {
            self.watches.resize_with(2 * num_vars, Vec::new);
            self.le_occ.grow(2 * num_vars);
        }
        // The root fold counts the occurrences of every variable the root
        // closure fixes, new columns included.
        if self.occurrences.len() < num_vars {
            self.occurrences.resize(num_vars, 0);
        }
    }

    fn num_props(&self) -> usize {
        1
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn root_closure_changed(
        &mut self,
        _matrix: &ConstraintMatrix,
        _root_trail: &Trail,
        _ticks: &mut TickCounter,
    ) {
        self.root_dirty = true;
    }

    fn register(&self, _reg: &mut Registry) {}

    fn notified_of_every_fixing(&self) -> bool {
        true
    }

    fn report(&self, stats: &mut VacStats) {
        stats.clauses.add(&self.stats);
        // The watch lists fill during the solve: record them again here.
        #[cfg(feature = "mem-profile")]
        self.memprof_parts();
    }

    #[inline]
    fn notify(&mut self, j: VarId, value: bool, _watches: &[Watch], queue: &mut PropQueue) {
        self.queue.push(falsified(j, value));
        self.enqueue(queue);
    }

    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        self.reset_events();
        self.recheck.clear();
        self.recheck_head = 0;
        self.le_active = false;
        self.le_visit_all = false;
        self.root_mode = true;
        self.visit_base = false;
        if all {
            self.init = true;
            self.enqueue(queue);
        }
    }

    fn rebuild_base(
        &mut self,
        root_trail: &Trail,
        seeds: &[i8],
        rc: &ReducedCosts,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("clause_base");
        if self.root_dirty {
            self.root_dirty = false;
            crate::trace_scope!("clause_fold_count");
            let mut counted = 0u64;
            for (j, _) in root_trail.entries_from(self.counted_root_len) {
                counted += 1;
                self.fold_pending += u64::from(self.occurrences[j.0 as usize]);
            }
            self.counted_root_len = root_trail.len();
            crate::charge_span!(
                ticks,
                CLAUSE_BASE_ALPHA * counted,
                "clause_fold_count",
                items = counted
            );
            // Compact once the root closure may have made an eighth of the
            // literal array deletable; a smaller fold costs a full sweep for
            // little.
            if self.fold_pending * FOLD_FRACTION >= self.lits.len() as u64 {
                self.fold_pending = 0;
                crate::trace_scope!("clause_fold_root");
                let read = self.fold_root(root_trail, rc);
                crate::charge_span!(
                    ticks,
                    CLAUSE_BASE_ALPHA * read,
                    "clause_fold_root",
                    items = read
                );
            }
        }
        let searched = self.rewatch_all(
            |j| base_value(root_trail, seeds, j),
            |j| root_trail.value(j),
        );
        self.le_rebuild = true;
        self.base_settled = false;
        // The watches are chosen afresh against the base. Without a root
        // closure (pure LP) the first run is a working pass, whose trail
        // holds propagated literals: choosing them again there would leave
        // out of `pending_base` a clause those literals satisfy.
        self.init = false;
        crate::charge_span!(
            ticks,
            CLAUSE_BASE_ALPHA * searched,
            "clause_base",
            items = searched
        );
    }

    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("clause_base_patch");
        let value = |j: VarId| base_value(root_trail, seeds, j);
        let mut searched = 0u64;
        let mut walked = 0u64;
        for &(j, old) in changes {
            let new = seeds[j.0 as usize];
            if new == old {
                continue;
            }
            // The literal the old seed made true: its clauses may lose a true
            // watch.
            if old == SEED_ONE || old == SEED_ZERO {
                searched += self.rewatch_list_at_base(falsified(j, old != SEED_ONE), value);
            }
            // The literal the new seed makes false.
            if new == SEED_ONE || new == SEED_ZERO {
                let l = falsified(j, new == SEED_ONE);
                searched += self.rewatch_list_at_base(l, value);
                // The clauses of the literal it makes true may now hold
                // `1 + u` true under the base.
                if !self.le_rebuild {
                    let n = self.le_occ.get(l ^ 1).len();
                    for b in 0..n {
                        let k = self.le_occ.get(l ^ 1)[b];
                        self.le_pend(k);
                    }
                    walked += n as u64;
                }
            }
        }
        crate::charge_span!(
            ticks,
            CLAUSE_LE_CANDIDATE_ALPHA * walked,
            "clause_le_candidates",
            items = walked
        );
        crate::charge_span!(
            ticks,
            CLAUSE_BASE_ALPHA * searched,
            "clause_base_patch",
            items = searched
        );
    }

    fn begin_pass(
        &mut self,
        _problem: &Problem<'_>,
        trail: &Trail,
        _le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        crate::trace_scope!("clause_begin_pass");
        self.reset_events();
        self.recheck.clear();
        self.recheck_head = 0;
        self.retract_walked = 0;
        self.retract_le_walked = 0;
        self.le_base = trail.len();
        self.root_mode = false;
        // Settle what the base allows: drop the clauses it now leaves with two
        // watches or a true one.
        let mut searched = 0u64;
        let mut b = 0;
        while b < self.pending_base.len() {
            let k = self.pending_base[b] as usize;
            if self.rewatch(k, |j| trail.value(j), &mut searched) == State::Watched {
                self.in_pending_base[k] = false;
                self.pending_base.swap_remove(b);
            } else {
                b += 1;
            }
        }
        crate::charge_span!(
            ticks,
            CLAUSE_BASE_ALPHA * searched,
            "clause_begin_pass",
            items = searched
        );
        self.base_settled = self.pending_base.is_empty();
        if !self.pending_base.is_empty() {
            self.visit_base = true;
            self.enqueue(queue);
        }
    }

    fn le_side(&self) -> bool {
        true
    }

    fn supports_retract(&self) -> bool {
        true
    }

    /// A clause whose true watch was the literal `j = value` made true may
    /// now hold a false watch and a free one. A clause containing the literal
    /// it made false, which is now free, may hold `1 + u` true literals and
    /// so force it false again by its `≤` side.
    fn retracted(&mut self, j: VarId, value: bool) {
        let f = falsified(j, value);
        let list = &self.watches[(f ^ 1) as usize];
        self.retract_walked += list.len() as u64;
        for w in list {
            self.recheck.push(w.clause);
        }
        if self.le_active && !self.le_rebuild {
            let n = self.le_occ.get(f).len();
            self.retract_le_walked += n as u64;
            for b in 0..n {
                let k = self.le_occ.get(f)[b];
                self.le_pend(k);
            }
        }
    }

    fn charge_retracted(&mut self, ticks: &mut TickCounter) {
        crate::charge_span!(
            ticks,
            CLAUSE_WATCH_ALPHA * self.retract_walked,
            "clause_retracted",
            items = self.retract_walked
        );
        self.retract_walked = 0;
        crate::charge_span!(
            ticks,
            CLAUSE_LE_CANDIDATE_ALPHA * self.retract_le_walked,
            "clause_retracted_le",
            items = self.retract_le_walked
        );
        self.retract_le_walked = 0;
    }

    fn retract_cost(&self, j: VarId, value: bool) -> u64 {
        let f = falsified(j, value);
        let le = if self.le_active && !self.le_rebuild {
            self.le_occ.get(f).len()
        } else {
            0
        };
        (self.watches[(f ^ 1) as usize].len() + le) as u64
    }

    /// A literal made false visits its watchers.
    fn replay_cost(&self, j: VarId, value: bool) -> u64 {
        self.watches[falsified(j, value) as usize].len() as u64
    }

    fn recheck_row(&mut self, c: ConstraintId, queue: &mut PropQueue) {
        if let Some(&k) = self.clause_of_row.get(c.0 as usize)
            && k != NONE
        {
            self.recheck.push(k);
            self.le_pend(k);
            self.enqueue(queue);
        }
    }

    /// The trail is the last pass's, with the retracted literals taken off
    /// and the changed seeds patched. What the last pass left undone carries
    /// over: the literals it had yet to visit (with the one whose visit a
    /// conflict cut short), the clauses left in `pending_base` and the
    /// candidates of the `≤` start check. `pending_base` is not settled
    /// against this trail, which holds more than the base.
    fn begin_kept_pass(
        &mut self,
        _problem: &Problem<'_>,
        _trail: &Trail,
        base_len: usize,
        _le_allowance: &[i64],
        _ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        crate::trace_scope!("clause_begin_kept_pass");
        let from = self.head.saturating_sub(1);
        self.queue.drain(..from);
        self.head = 0;
        self.le_done = self.le_done.saturating_sub(from);
        self.le_base = base_len;
        self.root_mode = false;
        // A clause of `pending_base` that the last pass settled stays settled
        // unless a retraction or a base patch put it in `recheck`.
        self.visit_base = !self.base_settled && !self.pending_base.is_empty();
        if self.visit_base || !self.queue.is_empty() || self.recheck_head < self.recheck.len() {
            self.enqueue(queue);
        }
    }

    fn begin_le_pass(
        &mut self,
        le_rows: &fixedbitset::FixedBitSet,
        le_allowance: &[i64],
        changed: LeChanges<'_>,
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        crate::trace_scope!("clause_le_index");
        self.le_active = true;
        let mut indexed = 0u64;
        let clause = |c: usize, clause_of_row: &[u32]| match clause_of_row.get(c) {
            Some(&k) if k != NONE => {
                Some((k, le_allowance.get(c).is_some_and(|&u| u != NO_LE_SIDE)))
            }
            _ => None,
        };
        if self.le_rebuild || changed.all {
            // Every allowance may have moved, or the base: index the rows with
            // one afresh and check them all.
            self.le_rebuild = false;
            self.le_clear_index();
            self.le_pending.clear();
            self.le_pending_set.clear();
            for c in le_rows.ones() {
                if let Some((k, true)) = clause(c, &self.clause_of_row) {
                    indexed += self.le_index(k);
                    self.le_set_live(k, true);
                    self.le_pend(k);
                }
            }
        } else {
            // A clause whose allowance a step changed: index it if it now has
            // one, and check it. An allowance that grew or went makes the
            // check deduce nothing, which costs only the check.
            for &c in changed.rows {
                match clause(c.0 as usize, &self.clause_of_row) {
                    Some((k, true)) => {
                        indexed += self.le_index(k);
                        self.le_set_live(k, true);
                        self.le_pend(k);
                    }
                    Some((k, false)) => self.le_set_live(k, false),
                    None => {}
                }
            }
        }
        crate::charge_span!(
            ticks,
            CLAUSE_LE_INDEX_ALPHA * indexed,
            "clause_le_index",
            items = indexed
        );
        // With no clause to check the family is not queued, so that it runs
        // where its first fixing queues it.
        self.le_visit_all = self.le_live_count > 0;
        if self.le_visit_all {
            self.enqueue(queue);
        }
    }

    fn propagate(&mut self, _p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        self.run(io)
    }

    fn idempotent(&self, _p: PropId) -> bool {
        true
    }

    fn check_root_closure(&self, _matrix: &ConstraintMatrix, trail: &Trail, rc: &ReducedCosts) {
        for k in 0..self.row.len() {
            if self.released[k] || self.root_sat[k] || rc.blocked_constraint(self.row[k]) {
                continue;
            }
            let (s, e) = self.span(k);
            let mut free = 0;
            let mut satisfied = false;
            for &l in &self.lits[s..e] {
                match lit_value(l, trail.value(lit_var(l))) {
                    Some(true) => satisfied = true,
                    None => free += 1,
                    Some(false) => {}
                }
            }
            assert!(
                satisfied || free >= 2,
                "clause on row {} not closed at the root: {free} free",
                self.row[k].0
            );
        }
        // The `≤` sides are checked with every row by the pass closure check.
    }

    fn replay(
        &mut self,
        c: ConstraintId,
        _rule: u8,
        _data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        // A released clause's propagations are the rows' to replay; this
        // hint is dropped.
        let k = match self.clause_of_row.get(c.0 as usize) {
            Some(&k) if k != NONE => k as usize,
            _ => return None,
        };
        let mut searched = 0u64;
        let trail: &Trail = io.trail;
        // A clause satisfied at the root has no watches, and only its `≤`
        // side can propagate.
        let state = if self.root_sat[k] {
            State::Watched
        } else {
            self.rewatch(k, |j| trail.value(j), &mut searched)
        };
        let start = self.queue.len();
        let mut conflict = self.settle(k, state, io);
        if conflict.is_none() {
            let mut read = 0u64;
            conflict = self.le_check(k, io, &mut read, 0).0;
            crate::charge_span!(io.ticks, CLAUSE_LE_ALPHA * read, "clause_le", items = read);
        }
        if self.queue.len() > start {
            self.enqueue(io.queue);
        }
        conflict
    }

    fn explained(&self, _rule: u8) -> bool {
        false
    }

    fn releasable(&self) -> bool {
        true
    }

    fn release(&mut self, c: ConstraintId) -> bool {
        let i = c.0 as usize;
        let k = match self.clause_of_row.get(i) {
            Some(&k) if k != NONE => k as usize,
            _ => return false,
        };
        self.owned[i] = false;
        self.clause_of_row[i] = NONE;
        self.released[k] = true;
        self.le_set_live(k as u32, false);
        if self.in_pending_base[k] {
            self.in_pending_base[k] = false;
            let b = self
                .pending_base
                .iter()
                .position(|&x| x as usize == k)
                .expect("listed");
            self.pending_base.swap_remove(b);
        }
        self.stats.released += 1;
        true
    }

    fn explain(
        &mut self,
        _c: ConstraintId,
        _rule: u8,
        _data: u32,
        _pivot: Option<(VarId, ActiveScalar)>,
        _end: u32,
        _reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        unreachable!("a clause's propagations are resolved through its row")
    }
}
