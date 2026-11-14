//! Clauses propagated with two watched literals (docs/WATCHED_PROPAGATION_PLAN.md).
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
//! propagated by counting: at the start of each pass the clauses with a finite
//! allowance are indexed by literal, all of them are checked once, and each
//! literal made true re-checks the clauses that contain it. With `1 + u`
//! literals true the others are forced false; with more the row is violated.
//! These forcings have kind [`PropagationKind::Bound`], which conflict
//! analysis reads on the side the forced value implies.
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

use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::NO_LE_SIDE;
use crate::propagation::{BC_LEVEL, ConflictKind};
use crate::propagator::{Io, PropagatorKind, Registry, SEED_ONE, SEED_ZERO, Watch};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::ActiveScalar;
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    CLAUSE_BASE_ALPHA, CLAUSE_LE_ALPHA, CLAUSE_LE_INDEX_ALPHA, CLAUSE_SEARCH_ALPHA,
    CLAUSE_WATCH_ALPHA,
};
use crate::trail::{PropagationKind, Trail};
use crate::vac::VacStats;

const NONE: u32 = u32::MAX;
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
    /// Literals of clause `k` are `lits[start[k]..start[k + 1]]`; its watches
    /// are the first two.
    start: Vec<u32>,
    lits: Vec<Lit>,
    /// Watchers of each literal. An entry whose clause no longer watches the
    /// literal is dropped when met.
    watches: Vec<Vec<Watcher>>,
    /// Literals made false that the running pass has yet to visit.
    queue: Vec<Lit>,
    head: usize,
    /// State 3 of the module documentation.
    pending_base: Vec<u32>,
    in_pending_base: Vec<bool>,
    /// The pass has yet to visit `pending_base`.
    visit_base: bool,
    /// Watches are to be chosen afresh against the trail of the next run.
    init: bool,
    /// Clauses with a `≤` side in this pass.
    le_list: Vec<u32>,
    le_u: Vec<i64>,
    /// The clauses of `le_list` containing each literal; the literals with a
    /// non-empty list are in `le_touched`.
    le_occ: Vec<Vec<u32>>,
    le_touched: Vec<Lit>,
    /// The pass has yet to check every clause of `le_list`.
    le_visit_all: bool,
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
            le_occ: vec![Vec::new(); 2 * num_vars],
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
        f.in_pending_base = vec![false; f.row.len()];
        f.released = vec![false; f.row.len()];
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
    fn rewatch_all(&mut self, value: impl Fn(VarId) -> Option<bool> + Copy) -> u64 {
        for list in &mut self.watches {
            list.clear();
        }
        self.clear_pending_base();
        let mut searched = 0u64;
        for k in 0..self.row.len() {
            if self.released[k] {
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
            let a = self.lits[s];
            if e - s == 1 {
                self.watches[a as usize].push(Watcher {
                    clause: k as u32,
                    blocker: a,
                });
            } else {
                let b = self.lits[s + 1];
                self.watches[a as usize].push(Watcher {
                    clause: k as u32,
                    blocker: b,
                });
                self.watches[b as usize].push(Watcher {
                    clause: k as u32,
                    blocker: a,
                });
            }
            let true_watch = (0..placed.min(e - s)).any(|w| {
                lit_value(self.lits[s + w], value(lit_var(self.lits[s + w]))) == Some(true)
            });
            // A clause of one literal is unit until it is true.
            if !true_watch && (placed < 2 || e - s == 1) {
                self.add_pending_base(k);
            }
        }
        searched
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
    /// `read` counts the literals read.
    fn le_check(
        &mut self,
        k: usize,
        io: &mut Io<'_>,
        read: &mut u64,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let c = self.row[k];
        let u = match io.le_allowance.get(c.0 as usize) {
            Some(&u) if u != NO_LE_SIDE => u,
            _ => return None,
        };
        if io.rc.blocked_constraint(c) {
            return None;
        }
        self.stats.le_checks += 1;
        let (s, e) = self.span(k);
        *read += (e - s) as u64;
        let mut true_count = 0i64;
        let mut free = 0usize;
        for &l in &self.lits[s..e] {
            match lit_value(l, io.trail.value(lit_var(l))) {
                Some(true) => true_count += 1,
                None => free += 1,
                Some(false) => {}
            }
        }
        if true_count > 1 + u {
            self.stats.le_conflicts += 1;
            return Some((c, ConflictKind::Overshoot));
        }
        if true_count < 1 + u || free == 0 {
            return None;
        }
        let end = io.trail_end();
        for i in s..e {
            let l = self.lits[i];
            if lit_value(l, io.trail.value(lit_var(l))).is_none() {
                self.push_lit(k, l ^ 1, PropagationKind::Bound, end, io);
                self.stats.le_forcings += 1;
            }
        }
        None
    }

    /// Check the `≤` side of every clause containing `l`, just made true.
    fn le_visit(&mut self, l: Lit, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        if self.le_occ[l as usize].is_empty() {
            return None;
        }
        let list = std::mem::take(&mut self.le_occ[l as usize]);
        let mut read = 0u64;
        let mut conflict = None;
        for &k in &list {
            conflict = self.le_check(k as usize, io, &mut read);
            if conflict.is_some() {
                break;
            }
        }
        self.le_occ[l as usize] = list;
        crate::charge_span!(io.ticks, CLAUSE_LE_ALPHA * read, "clause_le", items = read);
        conflict
    }

    fn clear_le(&mut self) {
        for &l in &self.le_touched {
            self.le_occ[l as usize].clear();
        }
        self.le_touched.clear();
        self.le_list.clear();
        self.le_u.clear();
        self.le_visit_all = false;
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
            let searched = self.rewatch_all(|j| trail.value(j));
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
        }
        if self.le_visit_all {
            crate::trace_scope!("clause_le");
            self.le_visit_all = false;
            let mut read = 0u64;
            let mut conflict = None;
            for b in 0..self.le_list.len() {
                let k = self.le_list[b] as usize;
                conflict = self.le_check(k, io, &mut read);
                if conflict.is_some() {
                    break;
                }
            }
            crate::charge_span!(io.ticks, CLAUSE_LE_ALPHA * read, "clause_le", items = read);
            if conflict.is_some() {
                return conflict;
            }
        }
        while self.head < self.queue.len() {
            let l = self.queue[self.head];
            self.head += 1;
            if let Some(conflict) = self.visit(l, io) {
                return Some(conflict);
            }
            if let Some(conflict) = self.le_visit(l ^ 1, io) {
                return Some(conflict);
            }
        }
        self.queue.clear();
        self.head = 0;
        None
    }

    fn enqueue(&self, queue: &mut PropQueue) {
        queue.enqueue(PropId(self.first_prop), BC_LEVEL);
    }

    fn reset_events(&mut self) {
        self.queue.clear();
        self.head = 0;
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

    fn num_props(&self) -> usize {
        1
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn register(&self, _reg: &mut Registry) {}

    fn notified_of_every_fixing(&self) -> bool {
        true
    }

    fn report(&self, stats: &mut VacStats) {
        stats.clauses.add(&self.stats);
    }

    #[inline]
    fn notify(&mut self, j: VarId, value: bool, _watches: &[Watch], queue: &mut PropQueue) {
        self.queue.push(falsified(j, value));
        self.enqueue(queue);
    }

    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        self.reset_events();
        self.clear_le();
        self.root_mode = true;
        self.visit_base = false;
        if all {
            self.init = true;
            self.enqueue(queue);
        }
    }

    fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        crate::trace_scope!("clause_base");
        let searched = self.rewatch_all(|j| base_value(root_trail, seeds, j));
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
                searched += self.rewatch_list_at_base(falsified(j, new == SEED_ONE), value);
            }
        }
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
        if !self.pending_base.is_empty() {
            self.visit_base = true;
            self.enqueue(queue);
        }
    }

    fn le_side(&self) -> bool {
        true
    }

    fn begin_le_pass(
        &mut self,
        le_rows: &fixedbitset::FixedBitSet,
        le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        crate::trace_scope!("clause_le_index");
        self.clear_le();
        let mut indexed = 0u64;
        for c in le_rows.ones() {
            let k = match self.clause_of_row.get(c) {
                Some(&k) if k != NONE => k,
                _ => continue,
            };
            let u = match le_allowance.get(c) {
                Some(&u) if u != NO_LE_SIDE => u,
                _ => continue,
            };
            self.le_list.push(k);
            self.le_u.push(u);
            let (s, e) = self.span(k as usize);
            for i in s..e {
                let l = self.lits[i];
                if self.le_occ[l as usize].is_empty() {
                    self.le_touched.push(l);
                }
                self.le_occ[l as usize].push(k);
            }
            indexed += (e - s) as u64;
        }
        self.stats.le_clauses += self.le_list.len() as u64;
        crate::charge_span!(
            ticks,
            CLAUSE_LE_INDEX_ALPHA * indexed,
            "clause_le_index",
            items = indexed
        );
        if !self.le_list.is_empty() {
            self.le_visit_all = true;
            self.enqueue(queue);
        }
    }

    fn propagate(&mut self, _p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        self.run(io)
    }

    fn idempotent(&self, _p: PropId) -> bool {
        true
    }

    fn check_root_closure(&self, trail: &Trail, rc: &ReducedCosts) {
        for k in 0..self.row.len() {
            if self.released[k] || rc.blocked_constraint(self.row[k]) {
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
        for (b, &k) in self.le_list.iter().enumerate() {
            let k = k as usize;
            if rc.blocked_constraint(self.row[k]) {
                continue;
            }
            let (s, e) = self.span(k);
            let (mut t, mut free) = (0i64, 0);
            for &l in &self.lits[s..e] {
                match lit_value(l, trail.value(lit_var(l))) {
                    Some(true) => t += 1,
                    None => free += 1,
                    Some(false) => {}
                }
            }
            let u = self.le_u[b];
            assert!(
                t < 1 + u || t == 1 + u && free == 0,
                "clause on row {} not closed on its ≤ side: {t} true, {free} free, u = {u}",
                self.row[k].0
            );
        }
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
        let state = self.rewatch(k, |j| trail.value(j), &mut searched);
        let start = self.queue.len();
        let mut conflict = self.settle(k, state, io);
        if conflict.is_none() {
            let mut read = 0u64;
            conflict = self.le_check(k, io, &mut read);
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
