//! Rows merged modulo literal equivalences (docs/ALGORITHM.md §7.7).
//!
//! A row that the fixings leave with two free literals of equal magnitude,
//! `a·ℓ_1 + a·ℓ_2 ≥ a`, reads on its `≤` side `a·ℓ_1 + a·ℓ_2 ≤ a`. While that
//! side is exact the row states the equivalence `ℓ_1 = 1 − ℓ_2`, and it fixes
//! equivalent literals together. So a row with at most one literal of each
//! class propagates as before. A row with two literals of one class does not:
//! `x + y + z ≤ 1` with `x = y` is `2x + z ≤ 1`, which forces `x = 0`. Adding
//! the right multiples of the two-literal rows collapses each class onto one
//! literal. The result is a derived row like those of nested supports: a
//! combination of model rows, which conflict analysis receives row by row.
//! The rows are added whole, so a literal they lose to the fixings stays in
//! the combination, where the scan reads its value from the trail.
//!
//! At the start of each pass the short rows are read through the pass's
//! fixings. When the equivalences they state change, the classes are rebuilt
//! as a spanning forest, the rows with two variables in one class are found
//! through the columns of the classes' variables, and each is merged along
//! the forest.

use super::NestedStats;
use super::detect::{MAX_MAGNITUDE, Substitution, Supports};
use super::rows::{DerivedRows, Weighted};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::NO_LE_SIDE;
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    EQUIV_BUILD_ALPHA, EQUIV_CHECK_ALPHA, EQUIV_FIXPOINT_SCAN_ALPHA, EQUIV_PREPARE_ALPHA,
};
use crate::trail::Trail;

const NONE: u32 = u32::MAX;
/// The root of a variable listed in the forest and not reached yet.
const UNSEEN: u32 = u32::MAX - 1;

/// Rows of the model at most this long are read for equivalences.
const MAX_EDGE_LEN: usize = 4;

/// The least common multiple of the magnitudes one merge may scale its row
/// by.
const MAX_SCALE: i64 = 1 << 20;

/// A row that the pass's fixings leave as `a_u·x_u + a_v·x_v` against `b`,
/// with `|a_u| = |a_v|`, whose exact `≤` side makes it the equivalence
/// `x_u = x_v` or `x_u = 1 − x_v`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    row: ConstraintId,
    u: VarId,
    v: VarId,
    a_u: i64,
    a_v: i64,
    equality: bool,
}

impl Edge {
    fn magnitude(&self) -> i64 {
        self.a_u.abs()
    }

    /// `x_u = 1 − x_v` rather than `x_u = x_v`.
    fn odd(&self) -> bool {
        self.a_u == self.a_v
    }

    fn other(&self, j: VarId) -> VarId {
        if j == self.u { self.v } else { self.u }
    }
}

/// The equivalences of a pass and the rows merged along them.
pub struct Equivalences {
    excluded: Vec<bool>,
    /// The rows of the model short enough to state an equivalence.
    short: Vec<ConstraintId>,
    prepared: bool,
    /// The equivalences of the last check, and a buffer for the next.
    edges: Vec<Edge>,
    scratch_edges: Vec<Edge>,
    /// The spanning forest of the edges: each variable's root ([`NONE`]
    /// outside every class), depth, parity against the root, and the edge to
    /// its parent.
    root: Vec<u32>,
    depth: Vec<u32>,
    parity: Vec<bool>,
    parent_edge: Vec<u32>,
    /// The edges as `(variable, edge)` pairs sorted by variable, and each
    /// listed variable's run of them.
    pairs: Vec<(u32, u32)>,
    run_start: Vec<u32>,
    run_end: Vec<u32>,
    bfs: Vec<VarId>,
    in_forest: Vec<VarId>,
    /// The rows to merge, found as `(row, root)` pairs that occur twice.
    occurrences: Vec<(u32, u32)>,
    candidates: Vec<ConstraintId>,
    /// Scratch of one merge: the combination's coefficients by variable, its
    /// edges, deepest first, and their weights.
    shared: Vec<u32>,
    acc: Vec<i64>,
    touched: Vec<VarId>,
    in_path: Vec<bool>,
    path: Vec<u32>,
    edge_weight: Vec<i64>,
    members: Vec<Weighted>,
}

fn gcd(mut a: i64, mut b: i64) -> i64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.abs()
}

impl Equivalences {
    /// Over `num_vars` variables, leaving out the rows in `excluded`.
    pub fn new(num_vars: usize, excluded: Vec<bool>) -> Self {
        Self {
            excluded,
            short: Vec::new(),
            prepared: false,
            edges: Vec::new(),
            scratch_edges: Vec::new(),
            root: vec![NONE; num_vars],
            depth: vec![0; num_vars],
            parity: vec![false; num_vars],
            parent_edge: vec![NONE; num_vars],
            pairs: Vec::new(),
            run_start: vec![0; num_vars],
            run_end: vec![0; num_vars],
            bfs: Vec::new(),
            in_forest: Vec::new(),
            occurrences: Vec::new(),
            candidates: Vec::new(),
            shared: Vec::new(),
            acc: vec![0; num_vars],
            touched: Vec::new(),
            in_path: Vec::new(),
            path: Vec::new(),
            edge_weight: Vec::new(),
            members: Vec::new(),
        }
    }

    /// Cover columns up to `num_vars` (columns added during a run), each in
    /// no equivalence.
    pub fn grow_vars(&mut self, num_vars: usize) {
        if self.root.len() >= num_vars {
            return;
        }
        self.root.resize(num_vars, NONE);
        self.depth.resize(num_vars, 0);
        self.parity.resize(num_vars, false);
        self.parent_edge.resize(num_vars, NONE);
        self.run_start.resize(num_vars, 0);
        self.run_end.resize(num_vars, 0);
        self.acc.resize(num_vars, 0);
    }

    fn excluded(&self, c: usize) -> bool {
        self.excluded.get(c).copied().unwrap_or(false)
    }

    /// List the rows of `matrix` short enough to state an equivalence. Once:
    /// the rows of the model do not change in a solve.
    pub fn prepare(
        &mut self,
        matrix: &ConstraintMatrix,
        ticks: &mut TickCounter,
        stats: &mut NestedStats,
    ) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let nc = matrix.num_constraints();
        for c in 0..nc {
            let row = ConstraintId(c as u32);
            let len = matrix.row_len(row);
            if !self.excluded(c) && (2..=MAX_EDGE_LEN).contains(&len) {
                self.short.push(row);
            }
        }
        stats.equiv_short_rows = self.short.len() as u64;
        crate::charge_span!(
            ticks,
            EQUIV_PREPARE_ALPHA * nc as u64,
            "equiv_prepare",
            items = nc as u64
        );
    }

    /// The equivalence row `c` states on `trail` under `allowance`, if any.
    fn edge(
        matrix: &ConstraintMatrix,
        trail: &Trail,
        allowance: &[i64],
        c: ConstraintId,
    ) -> Option<Edge> {
        Self::edge_of(
            matrix.row(c),
            matrix.rhs(c),
            matrix.is_equality(c),
            trail,
            allowance,
            c,
        )
    }

    /// The equivalence that row `c`, `entries ≥ rhs` (or `=`), states.
    fn edge_of(
        entries: impl Iterator<Item = (VarId, i64)>,
        rhs: i64,
        equality: bool,
        trail: &Trail,
        allowance: &[i64],
        c: ConstraintId,
    ) -> Option<Edge> {
        let u_c = allowance.get(c.0 as usize).copied().unwrap_or(NO_LE_SIDE);
        if !equality && u_c == NO_LE_SIDE {
            return None;
        }
        let mut rhs = rhs;
        let mut free = [(VarId(0), 0i64); 2];
        let mut n = 0;
        for (j, a) in entries {
            match trail.value(j) {
                Some(true) => rhs -= a,
                Some(false) => {}
                None if a == 0 => {}
                None => {
                    if n == 2 {
                        return None;
                    }
                    free[n] = (j, a);
                    n += 1;
                }
            }
        }
        let [(u, a_u), (v, a_v)] = free;
        if n != 2 || u == v || (!equality && u_c >= a_u.abs()) {
            return None;
        }
        // `a·ℓ_u + a·ℓ_v = a` over literals: `b = a_u` with equal signs, `b = 0`
        // with opposite ones.
        let states = if a_u == a_v {
            rhs == a_u
        } else {
            a_u == -a_v && rhs == 0
        };
        states.then_some(Edge {
            row: c,
            u,
            v,
            a_u,
            a_v,
            equality,
        })
    }

    /// Read the short rows through the pass's fixings on `trail`, and when the
    /// equivalences they state changed, rebuild the classes and the merged
    /// rows into `out`. Returns whether `out` was rebuilt.
    pub fn refresh(
        &mut self,
        problem: &Problem<'_>,
        trail: &Trail,
        allowance: &[i64],
        ticks: &mut TickCounter,
        out: &mut DerivedRows,
        stats: &mut NestedStats,
    ) -> bool {
        let matrix = problem.matrix;
        let mut edges = std::mem::take(&mut self.scratch_edges);
        edges.clear();
        for &c in &self.short {
            if let Some(edge) = Self::edge(matrix, trail, allowance, c) {
                edges.push(edge);
            }
        }
        let checked = self.short.len() as u64;
        crate::charge_span!(
            ticks,
            EQUIV_CHECK_ALPHA * checked,
            "equiv_check",
            items = checked
        );
        if edges == self.edges {
            self.scratch_edges = edges;
            return false;
        }
        self.scratch_edges = std::mem::replace(&mut self.edges, edges);
        let mut read = self.build_forest(stats);
        read += self.find_candidates(problem);
        out.clear(matrix.num_constraints());
        stats.equiv_rows = 0;
        if self.edge_weight.len() < self.edges.len() {
            self.edge_weight.resize(self.edges.len(), 0);
            self.in_path.resize(self.edges.len(), false);
        }
        for i in 0..self.candidates.len() {
            read += self.merge(matrix, self.candidates[i], out, stats);
        }
        out.finish();
        stats.equiv_rebuilds += 1;
        crate::charge_span!(ticks, EQUIV_BUILD_ALPHA * read, "equiv_build", items = read);
        true
    }

    /// List the rows of `base`, the rows read through the root closure, that
    /// can state an equivalence: any with two entries or more, since the
    /// fixings at a fixpoint can leave a long row with two free variables.
    /// Again whenever the closure grows.
    pub fn prepare_from(&mut self, base: &Supports) {
        self.prepared = true;
        self.short.clear();
        self.edges.clear();
        for c in 0..base.num_rows() {
            let row = ConstraintId(c as u32);
            if !self.excluded(c) && base.row_len(row) >= 2 {
                self.short.push(row);
            }
        }
    }

    /// Read the rows listed by [`prepare_from`](Self::prepare_from) through
    /// the fixings on `trail`, and rebuild the classes if the equivalences
    /// changed. Returns whether there is any class.
    pub fn classes_at(
        &mut self,
        base: &Supports,
        trail: &Trail,
        allowance: &[i64],
        ticks: &mut TickCounter,
    ) -> bool {
        let mut edges = std::mem::take(&mut self.scratch_edges);
        edges.clear();
        let mut read = 0u64;
        for &c in &self.short {
            let entries = base.row(c).inspect(|_| read += 1);
            if let Some(edge) = Self::edge_of(
                entries,
                base.rhs(c),
                base.is_equality(c),
                trail,
                allowance,
                c,
            ) {
                edges.push(edge);
            }
        }
        crate::charge_span!(
            ticks,
            EQUIV_FIXPOINT_SCAN_ALPHA * read,
            "equiv_fixpoint_scan",
            items = read
        );
        if edges != self.edges {
            self.scratch_edges = std::mem::replace(&mut self.edges, edges);
            let read = self.build_forest(&mut NestedStats::default());
            if self.in_path.len() < self.edges.len() {
                self.in_path.resize(self.edges.len(), false);
            }
            crate::charge_span!(
                ticks,
                EQUIV_BUILD_ALPHA * read,
                "equiv_fixpoint_forest",
                items = read
            );
        } else {
            self.scratch_edges = edges;
        }
        !self.edges.is_empty()
    }

    /// The classes of the last [`classes_at`](Self::classes_at).
    pub fn substitution(&self) -> Substitution<'_> {
        Substitution {
            root: &self.root,
            parity: &self.parity,
        }
    }

    /// Move the coefficients `acc` of the variables in `touched` (the free
    /// ones) onto their classes' representatives by adding multiples of the
    /// two-literal rows along the forest, appended to `members` as
    /// subtracted rows. `None` if a coefficient is not a multiple of the row's,
    /// or a value grows too large; `acc` is then partly moved.
    pub fn close(
        &mut self,
        acc: &mut [i64],
        touched: &mut Vec<VarId>,
        members: &mut Vec<Weighted>,
    ) -> Option<u64> {
        self.path.clear();
        let mut read = 0u64;
        for &j in touched.iter() {
            let r = self.root[j.0 as usize];
            if acc[j.0 as usize] == 0 || r == NONE || r == j.0 {
                continue;
            }
            let mut k = j;
            while k.0 != r {
                let e = self.parent_edge[k.0 as usize];
                if self.in_path[e as usize] {
                    break;
                }
                self.in_path[e as usize] = true;
                self.path.push(e);
                k = self.edges[e as usize].other(k);
                read += 1;
            }
        }
        for &e in &self.path {
            self.in_path[e as usize] = false;
        }
        let (edges, depth, parent_edge) = (&self.edges, &self.depth, &self.parent_edge);
        let child = |e: u32| {
            let edge = &edges[e as usize];
            if parent_edge[edge.u.0 as usize] == e {
                (edge.u, edge.a_u, edge.v, edge.a_v)
            } else {
                (edge.v, edge.a_v, edge.u, edge.a_u)
            }
        };
        self.path
            .sort_unstable_by_key(|&e| (std::cmp::Reverse(depth[child(e).0.0 as usize]), e));
        for &e in &self.path {
            let (c, a_c, p, a_p) = child(e);
            let coeff = acc[c.0 as usize];
            if coeff == 0 {
                continue;
            }
            if coeff % a_c != 0 {
                return None;
            }
            let lambda = -coeff / a_c;
            acc[c.0 as usize] = 0;
            let slot = &mut acc[p.0 as usize];
            if *slot == 0 {
                touched.push(p);
            }
            *slot = slot
                .checked_add(lambda.checked_mul(a_p)?)
                .filter(|v| v.abs() < MAX_MAGNITUDE)?;
            let edge = &self.edges[e as usize];
            members.push(Weighted {
                row: edge.row,
                weight: -lambda,
                equality: edge.equality,
            });
            read += 1;
        }
        Some(read)
    }

    /// The spanning forest of the edges. Returns the entries read.
    fn build_forest(&mut self, stats: &mut NestedStats) -> u64 {
        for &j in &self.in_forest {
            self.root[j.0 as usize] = NONE;
            self.parent_edge[j.0 as usize] = NONE;
        }
        self.in_forest.clear();
        self.pairs.clear();
        for (e, edge) in self.edges.iter().enumerate() {
            self.pairs.push((edge.u.0, e as u32));
            self.pairs.push((edge.v.0, e as u32));
        }
        self.pairs.sort_unstable();
        let mut k = 0;
        while k < self.pairs.len() {
            let j = self.pairs[k].0;
            self.run_start[j as usize] = k as u32;
            while k < self.pairs.len() && self.pairs[k].0 == j {
                k += 1;
            }
            self.run_end[j as usize] = k as u32;
            self.root[j as usize] = UNSEEN;
            self.in_forest.push(VarId(j));
        }
        // Breadth-first from each variable not reached yet.
        let mut classes = 0u64;
        let mut contradictions = 0u64;
        for n in 0..self.in_forest.len() {
            let s = self.in_forest[n];
            if self.root[s.0 as usize] != UNSEEN {
                continue;
            }
            classes += 1;
            self.root[s.0 as usize] = s.0;
            self.depth[s.0 as usize] = 0;
            self.parity[s.0 as usize] = false;
            self.bfs.clear();
            self.bfs.push(s);
            let mut head = 0;
            while head < self.bfs.len() {
                let j = self.bfs[head];
                head += 1;
                let i = j.0 as usize;
                for a in self.run_start[i]..self.run_end[i] {
                    let e = self.pairs[a as usize].1;
                    let edge = self.edges[e as usize];
                    let k = edge.other(j);
                    let parity = self.parity[i] ^ edge.odd();
                    if self.root[k.0 as usize] == UNSEEN {
                        self.root[k.0 as usize] = s.0;
                        self.depth[k.0 as usize] = self.depth[i] + 1;
                        self.parity[k.0 as usize] = parity;
                        self.parent_edge[k.0 as usize] = e;
                        self.bfs.push(k);
                    } else if self.parity[k.0 as usize] != parity {
                        // `x = 1 − x`: the rows of the cycle are infeasible
                        // together. Left to the propagation of those rows.
                        contradictions += 1;
                    }
                }
            }
        }
        stats.equiv_classes = classes;
        stats.equiv_contradictions += contradictions / 2;
        self.pairs.len() as u64
    }

    /// The rows with two variables in one class, through the columns of the
    /// classes' variables. Returns the entries read.
    fn find_candidates(&mut self, problem: &Problem<'_>) -> u64 {
        self.occurrences.clear();
        for &j in &self.in_forest {
            let r = self.root[j.0 as usize];
            for c in problem.var_index.constraints_of(j) {
                if !self.excluded(c.0 as usize) {
                    self.occurrences.push((c.0, r));
                }
            }
        }
        let read = self.occurrences.len() as u64;
        self.occurrences.sort_unstable();
        self.candidates.clear();
        for w in self.occurrences.windows(2) {
            if w[0] == w[1] && self.candidates.last() != Some(&ConstraintId(w[0].0)) {
                self.candidates.push(ConstraintId(w[0].0));
            }
        }
        read
    }

    /// Merge row `row` along the forest into `out`. Returns the entries read.
    fn merge(
        &mut self,
        matrix: &ConstraintMatrix,
        row: ConstraintId,
        out: &mut DerivedRows,
        stats: &mut NestedStats,
    ) -> u64 {
        let mut read = matrix.row_len(row) as u64;
        // The classes with two variables in the row.
        self.shared.clear();
        self.shared.extend(
            matrix
                .row(row)
                .map(|(j, _)| self.root[j.0 as usize])
                .filter(|&r| r != NONE),
        );
        self.shared.sort_unstable();
        let mut kept = 0;
        for i in 1..self.shared.len() {
            if self.shared[i] == self.shared[i - 1]
                && (kept == 0 || self.shared[kept - 1] != self.shared[i])
            {
                self.shared[kept] = self.shared[i];
                kept += 1;
            }
        }
        self.shared.truncate(kept);
        // The edges from each of their variables up to the root, once each.
        self.path.clear();
        let mut scale = 1i64;
        let mut ok = true;
        for (j, _) in matrix.row(row) {
            let r = self.root[j.0 as usize];
            if r == NONE || self.shared.binary_search(&r).is_err() {
                continue;
            }
            let mut k = j;
            while k.0 != r {
                let e = self.parent_edge[k.0 as usize];
                if self.in_path[e as usize] {
                    break;
                }
                self.in_path[e as usize] = true;
                self.path.push(e);
                let edge = &self.edges[e as usize];
                let m = edge.magnitude();
                scale = scale / gcd(scale, m) * m;
                ok &= scale <= MAX_SCALE && edge.row != row;
                k = edge.other(k);
                read += 1;
            }
        }
        for &e in &self.path {
            self.in_path[e as usize] = false;
        }
        if !ok {
            return read;
        }
        // Deepest first, so that each edge moves all that reaches it once.
        let (edges, depth, parent_edge) = (&self.edges, &self.depth, &self.parent_edge);
        let child = |e: u32| {
            let edge = &edges[e as usize];
            if parent_edge[edge.u.0 as usize] == e {
                edge.u
            } else {
                edge.v
            }
        };
        self.path
            .sort_unstable_by_key(|&e| (std::cmp::Reverse(depth[child(e).0 as usize]), e));
        // The combination `scale·row + Σ λ_e·row_e`.
        self.touched.clear();
        let add = |acc: &mut [i64], touched: &mut Vec<VarId>, j: VarId, v: Option<i64>| {
            let slot = &mut acc[j.0 as usize];
            if *slot == 0 {
                touched.push(j);
            }
            match v.and_then(|v| slot.checked_add(v)) {
                Some(v) => {
                    *slot = v;
                    true
                }
                None => false,
            }
        };
        for (j, a) in matrix.row(row) {
            ok &= add(&mut self.acc, &mut self.touched, j, a.checked_mul(scale));
        }
        let mut constant = i128::from(scale) * i128::from(matrix.rhs(row));
        for &e in &self.path {
            let c = child(e);
            let edge = self.edges[e as usize];
            let a_c = if c == edge.u { edge.a_u } else { edge.a_v };
            let coeff = self.acc[c.0 as usize];
            if coeff == 0 {
                continue;
            }
            if coeff % a_c != 0 {
                ok = false;
                break;
            }
            let lambda = -coeff / a_c;
            for (j, a) in matrix.row(edge.row) {
                ok &= add(&mut self.acc, &mut self.touched, j, a.checked_mul(lambda));
                read += 1;
            }
            constant += i128::from(lambda) * i128::from(matrix.rhs(edge.row));
            self.edge_weight[e as usize] += lambda;
        }
        self.touched.sort_unstable();
        self.touched.dedup();
        // Members are subtracted in a derived row: `P = −λ`.
        self.members.clear();
        for &e in &self.path {
            let lambda = std::mem::take(&mut self.edge_weight[e as usize]);
            if lambda != 0 {
                let edge = &self.edges[e as usize];
                self.members.push(Weighted {
                    row: edge.row,
                    weight: -lambda,
                    equality: edge.equality,
                });
            }
        }
        let (mut max, mut min) = (0i128, 0i128);
        for &j in &self.touched {
            let e = self.acc[j.0 as usize];
            ok &= e.abs() < MAX_MAGNITUDE;
            max += i128::from(e.max(0));
            min += i128::from(e.min(0));
        }
        ok &=
            !self.members.is_empty() && self.members.iter().all(|m| m.weight.abs() < MAX_MAGNITUDE);
        let constant = i64::try_from(constant)
            .ok()
            .filter(|c| c.abs() < MAX_MAGNITUDE);
        // The `≤`-side allowances only widen the bounds: U ≥ K ≥ L.
        if let Some(constant) = constant
            && ok
            && !(max <= i128::from(constant) && min >= i128::from(constant))
        {
            out.push(
                Weighted {
                    row,
                    weight: scale,
                    equality: matrix.is_equality(row),
                },
                &self.members,
                self.touched
                    .iter()
                    .map(|&j| (j, self.acc[j.0 as usize]))
                    .filter(|&(_, e)| e != 0),
                constant,
            );
            stats.equiv_rows += 1;
        }
        for &j in &self.touched {
            self.acc[j.0 as usize] = 0;
        }
        read
    }
}
