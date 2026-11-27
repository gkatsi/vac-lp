//! Learned rows over literals and slacks (docs/ALGORITHM.md §9.6).
//!
//! The slack `s_i = a_i·x − b_i` of an inequality row `i` is an integer
//! variable of propagation, `0 ≤ s_i ≤ U_i`. Cutting-planes analysis derives a
//! row `R` over literals and slacks, `Σ c_j x_j + Σ g_i s_i ≥ r`, with
//! coefficients `g_i` of either sign. The LP holds it with each slack
//! substituted out, as `S` (a learned row of the matrix), up to a positive
//! factor: `R = k·S − Σ g_i·(a_i·x − s_i − b_i)`, where `k` is what the
//! substituted row was divided by. This family propagates `R` itself, one
//! instance per learned row with slack terms.
//!
//! Each run is bound consistency on `R`. A slack with `g_i > 0` is read at its
//! upper bound, the tightest of the bound row `i` implies through its literals,
//! its `≤`-side allowance inside the theta level, and an upper bound on the
//! trail; one with `g_i < 0` at its lower bound, the tighter of the implied one
//! and a lower bound on the trail. A run detects a conflict, forces literals,
//! and tightens a slack's bound on the trail (raises its lower bound when `g_i >
//! 0`, lowers its upper bound when `g_i < 0`) when the rest of `R` cannot reach
//! `r`; row `i`'s bound consistency then reads that bound.
//!
//! LP conflict analysis explains a propagation by the combination `k·S − Σ_i
//! g_i·row_i` over the slacks read at an explicit bound (the allowance, or a
//! bound on the trail): a slack read at the bound its row implies is the
//! substitution, already in `S`. A row subtracted (`g_i > 0`) is a negative
//! weight on an inequality, which in a direction is a positive slack
//! coefficient, the allowance's step cap. The slacks read at an explicit bound
//! are recorded as a mask in the propagation's `data`, so at most
//! [`MAX_SLACKS`] slack terms per row. Cutting-planes analysis reads `R`
//! itself ([`SlackFormRef`]).
//!
//! As for a row (`ConstraintSlack`), the literals' part of `R`'s maximum is
//! kept incrementally: at the base, patched for each seed that changes, and on
//! the trail, moved by each fixing. A run reads its slack terms, and its
//! literals only when the room `max − rhs` is below the largest `|c|`.

use crate::conflict::{ReasonRows, slack_multiplier};
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::{ConflictKind, LATE_LEARNED_LEVEL, LEARNED_LEVEL, NO_LE_SIDE};
use crate::propagator::{Io, PropagatorKind, Registry, SEED_ONE, SEED_ZERO, Watch};
use crate::queue::{PropId, PropQueue};
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;
use crate::ticks::costs::{SLACK_ROWS_BASE_ALPHA, SLACK_ROWS_EXPLAIN_ALPHA, SLACK_ROWS_SCAN_ALPHA};
use crate::trail::{NO_SLACK_BOUND, PropagationKind, Reason, SlackBound, Trail};
use crate::vac::VacStats;

/// Slack terms a row may have: the explicit-bound mask fits a `u32`.
pub const MAX_SLACKS: usize = 32;

/// The rule of a forced literal or a raised slack bound.
const RULE_BOUND: u8 = 0;

/// What the term `c·x` adds to `R`'s maximum with `x` at `value`.
fn term_max(c: i64, value: Option<bool>) -> i128 {
    i128::from(match value {
        Some(true) => c,
        Some(false) => 0,
        None => c.max(0),
    })
}

/// A variable's value at the base: on the root closure, else its seed.
fn base_value(root_trail: &Trail, seed: i8, j: VarId) -> Option<bool> {
    root_trail.value(j).or(match seed {
        SEED_ONE => Some(true),
        SEED_ZERO => Some(false),
        _ => None,
    })
}

/// The slack form `R` of a learned row: `Σ c_j x_j + Σ g_i s_i ≥ rhs`, which is
/// `scale` times the learned row minus `Σ g_i` times the defining equality of
/// each `s_i`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackForm {
    pub terms: Vec<(VarId, i64)>,
    /// `(i, g_i)`, `g_i ≠ 0`.
    pub slacks: Vec<(ConstraintId, i64)>,
    pub rhs: i64,
    pub scale: i64,
    /// Whether the form acts only on a slack bound that is explicit (the
    /// allowance, or a bound on the trail) or on its own literals once fixed,
    /// its learned row propagating what the literals of the slack's row imply
    /// while its own are open. It then does not wake on the slack's row.
    pub explicit_bounds_only: bool,
}

/// A slack form as the family holds it.
#[derive(Clone, Copy, Debug)]
pub struct SlackFormRef<'a> {
    pub terms: &'a [(VarId, i64)],
    pub slacks: &'a [(ConstraintId, i64)],
    pub rhs: i64,
    pub scale: i64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SlackRowStats {
    /// Instances added.
    pub rows: u64,
    pub conflicts: u64,
    pub forcings: u64,
    /// Slack bounds pushed.
    pub bounds: u64,
    /// Bounds their rows' literals imply, put on the trail for a reason.
    pub implied: u64,
    /// Rows whose slack form the trail that produced them violates.
    pub violated: u64,
}

impl SlackRowStats {
    pub fn add(&mut self, other: &Self) {
        self.rows += other.rows;
        self.conflicts += other.conflicts;
        self.forcings += other.forcings;
        self.bounds += other.bounds;
        self.implied += other.implied;
        self.violated += other.violated;
    }
}

struct Instance {
    row: ConstraintId,
    terms: std::ops::Range<usize>,
    slacks: std::ops::Range<usize>,
    rhs: i64,
    scale: i64,
    explicit_bounds_only: bool,
}

/// The family. See the module documentation.
#[derive(Default)]
pub struct SlackRows {
    instances: Vec<Instance>,
    terms: Vec<(VarId, i64)>,
    slacks: Vec<(ConstraintId, i64)>,
    /// The variables whose fixing wakes each instance: its literals and the
    /// literals of its slacks' rows.
    watched: Vec<VarId>,
    /// For each entry of `watched`, its instance and its coefficient as a
    /// term of it, 0 when it is only in a slack's row. A watch's `data` is
    /// the entry's index.
    watch_of: Vec<(u32, i64)>,
    /// For each variable, the entries of `watched` on it: the family keeps
    /// its own index, so that a new instance needs no new layout.
    by_var: Vec<Vec<u32>>,
    /// For each variable, the instances it is a term of, with its
    /// coefficient: the sums a change of its seed moves.
    occ: Vec<Vec<(u32, i64)>>,
    /// For each instance, its largest `|c|`: with `R`'s maximum at least this
    /// above `rhs`, no literal can be forced, as for a row
    /// (`ConstraintSlack`).
    max_abs: Vec<i64>,
    /// For each instance, the literal terms' part of `R`'s maximum at the
    /// base (the root closure and the seeds), valid when `base_ok`. Patched
    /// for each seed that changes, rebuilt with the base.
    base_sum: Vec<i128>,
    base_ok: Vec<bool>,
    /// For each instance, that part on the trail being propagated, moved by
    /// each fixing of one of its literals; valid when `sum_ok` (from the
    /// start of a pass).
    sum: Vec<i128>,
    sum_ok: Vec<bool>,
    /// The instance of each learned row, `u32::MAX` for none.
    instance_of_row: Vec<u32>,
    /// `(slack row, instance)`, sorted: the instances a bound on a slack wakes.
    by_slack: Vec<(ConstraintId, u32)>,
    first_prop: u32,
    root_mode: bool,
    /// The bound each slack term of the instance running is read at.
    bound: Vec<i64>,
    /// The bounds it read that the literals of their rows imply and the
    /// trail does not hold yet: put there before the run propagates.
    implied: Vec<SlackBound>,
    forced: Vec<(VarId, bool)>,
    raised: Vec<(usize, i64)>,
    stats: SlackRowStats,
}

/// The queue level of a learned row's propagators, as for its bound
/// consistency.
fn level(queue: &PropQueue, c: ConstraintId) -> usize {
    if queue.learned_late(c.0) {
        LATE_LEARNED_LEVEL
    } else {
        LEARNED_LEVEL
    }
}

impl SlackRows {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }

    /// Propagate `form`, the slack form of learned row `row` of `matrix`.
    /// Returns `false` (and adds nothing) when it has more than
    /// [`MAX_SLACKS`] slack terms or none.
    pub fn add(&mut self, row: ConstraintId, form: &SlackForm, matrix: &ConstraintMatrix) -> bool {
        if form.slacks.is_empty() || form.slacks.len() > MAX_SLACKS {
            return false;
        }
        debug_assert!(form.slacks.iter().all(|&(_, g)| g != 0));
        let k = u32::try_from(self.instances.len()).expect("instances fit in u32");
        for &(j, c) in &form.terms {
            let v = j.0 as usize;
            if self.occ.len() <= v {
                self.occ.resize_with(v + 1, Vec::new);
            }
            self.occ[v].push((k, c));
        }
        self.max_abs
            .push(form.terms.iter().map(|&(_, c)| c.abs()).max().unwrap_or(0));
        self.base_sum.push(0);
        self.base_ok.push(false);
        self.sum.push(0);
        self.sum_ok.push(false);
        let terms = self.terms.len()..self.terms.len() + form.terms.len();
        self.terms.extend_from_slice(&form.terms);
        let slacks = self.slacks.len()..self.slacks.len() + form.slacks.len();
        self.slacks.extend_from_slice(&form.slacks);
        let start = self.watched.len();
        self.watched.extend(form.terms.iter().map(|&(j, _)| j));
        for &(i, _) in &form.slacks {
            if !form.explicit_bounds_only {
                self.watched.extend(matrix.row(i).map(|(j, _)| j));
            }
            let at = self.by_slack.partition_point(|&e| e < (i, k));
            self.by_slack.insert(at, (i, k));
        }
        self.watched[start..].sort_unstable();
        let mut n = start;
        for m in start..self.watched.len() {
            if n == start || self.watched[n - 1] != self.watched[m] {
                self.watched[n] = self.watched[m];
                n += 1;
            }
        }
        self.watched.truncate(n);
        self.watch_of.resize(n, (k, 0));
        for m in start..n {
            let v = self.watched[m].0 as usize;
            if self.by_var.len() <= v {
                self.by_var.resize_with(v + 1, Vec::new);
            }
            self.by_var[v].push(m as u32);
        }
        for &(j, c) in &form.terms {
            let m = start + self.watched[start..n].binary_search(&j).expect("watched");
            self.watch_of[m].1 = c;
        }
        let r = row.0 as usize;
        if self.instance_of_row.len() <= r {
            self.instance_of_row.resize(r + 1, u32::MAX);
        }
        self.instance_of_row[r] = k;
        self.instances.push(Instance {
            row,
            terms,
            slacks,
            rhs: form.rhs,
            scale: form.scale,
            explicit_bounds_only: form.explicit_bounds_only,
        });
        self.stats.rows += 1;
        true
    }

    fn instance_of(&self, c: ConstraintId) -> Option<usize> {
        match self.instance_of_row.get(c.0 as usize) {
            Some(&k) if k != u32::MAX => Some(k as usize),
            _ => None,
        }
    }

    /// `j` was fixed to `value`: wake the instances watching it.
    fn wake_var(&mut self, j: VarId, value: bool, queue: &mut PropQueue) {
        let v = j.0 as usize;
        for i in 0..self.by_var.get(v).map_or(0, Vec::len) {
            let m = self.by_var[v][i];
            self.wake(m, value, queue);
        }
    }

    /// A literal of watch entry `m` was fixed to `value`: move its instance's
    /// sum and wake it.
    fn wake(&mut self, m: u32, value: bool, queue: &mut PropQueue) {
        let (k, c) = self.watch_of[m as usize];
        let k = k as usize;
        if c != 0 {
            self.sum[k] += term_max(c, Some(value)) - term_max(c, None);
        }
        self.enqueue(k, queue);
    }

    fn enqueue(&self, k: usize, queue: &mut PropQueue) {
        queue.enqueue(PropId(self.first_prop + k as u32), self.level_of(k, queue));
    }

    /// The queue level of instance `k`. A form that acts only on explicit
    /// bounds states what a slack literal means, and runs ahead of the model's
    /// rows even when learned rows run after them: otherwise a row goes on
    /// propagating under a virtual bound that a literal fixed true already
    /// contradicts, and integer analysis cannot resolve what it propagates.
    fn level_of(&self, k: usize, queue: &PropQueue) -> usize {
        let inst = &self.instances[k];
        if inst.explicit_bounds_only {
            LEARNED_LEVEL
        } else {
            level(queue, inst.row)
        }
    }

    /// Wake the instances with a term on the slack of row `i`.
    fn wake_slack(&self, i: ConstraintId, queue: &mut PropQueue) {
        let at = self.by_slack.partition_point(|&(r, _)| r < i);
        for &(r, k) in &self.by_slack[at..] {
            if r != i {
                break;
            }
            self.enqueue(k as usize, queue);
        }
    }

    /// Bound consistency on instance `k`. Its literals' part of the maximum
    /// is read from `sum` when `sum_ok`, else summed afresh.
    fn run(&mut self, k: usize, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        let inst = &self.instances[k];
        let row = inst.row;
        if io.rc.blocked_constraint(row) {
            return None;
        }
        let incremental = self.sum_ok[k];
        let read = if incremental {
            inst.slacks.len()
        } else {
            inst.terms.len() + inst.slacks.len()
        } as u64;
        crate::charge_span!(
            io.ticks,
            SLACK_ROWS_SCAN_ALPHA * read,
            "slack_rows_scan",
            items = read
        );
        let mut max: i128 = if incremental {
            self.sum[k]
        } else {
            self.terms[inst.terms.clone()]
                .iter()
                .map(|&(j, c)| term_max(c, io.trail.value(j)))
                .sum()
        };
        // The slack terms at the bounds that maximise them, and which are
        // explicit.
        let mut explicit = 0u32;
        self.bound.clear();
        self.implied.clear();
        for (t, &(i, g)) in self.slacks[inst.slacks.clone()].iter().enumerate() {
            // Row `i` violated by its own literals and slack bounds leaves its
            // slack an empty range, and any bound read from it is meaningless.
            // Its own propagation may not have run yet: report it here, as it
            // would.
            if !io.rc.blocked_constraint(i) {
                let residual = io.slack.residual(i);
                if io.slack.lhs_max(i) < residual + io.trail.slack_lb(i) {
                    self.stats.conflicts += 1;
                    return Some((i, ConflictKind::Undershoot));
                }
                let ub = match io.le_allowance.get(i.0 as usize) {
                    Some(&u) if u != NO_LE_SIDE => u.min(io.trail.slack_ub(i)),
                    _ => io.trail.slack_ub(i),
                };
                if ub != NO_SLACK_BOUND && io.slack.lhs_min(i) > residual.saturating_add(ub) {
                    self.stats.conflicts += 1;
                    return Some((i, ConflictKind::Overshoot));
                }
            }
            // A blocked row may not enter a direction, and an explicit bound
            // would put it in the explanation; read its slack at the bound
            // its literals imply, which the substituted row already carries.
            // No propagation checks such a row, so its literals may violate
            // it: the bound is then kept at 0, the slack's domain, as integer
            // analysis reads it. Below 0 the form would force what its
            // reason, read there, does not imply.
            let (bound, set) = if io.rc.blocked_constraint(i) {
                if g > 0 {
                    ((io.slack.lhs_max(i) - io.slack.residual(i)).max(0), false)
                } else {
                    // Below 0 it is weaker than the slack's domain, which the
                    // trail's lower bound already gives.
                    (io.slack.lhs_min(i) - io.slack.residual(i), false)
                }
            } else if g > 0 {
                let implied = io.slack.lhs_max(i) - io.slack.residual(i);
                let allowance = match io.le_allowance.get(i.0 as usize) {
                    Some(&u) if u != NO_LE_SIDE => u,
                    _ => NO_SLACK_BOUND,
                };
                let set = allowance.min(io.trail.slack_ub(i));
                (set.min(implied), set < implied)
            } else {
                // `s_i ≥ 0` is row `i` itself, so a lower bound of 0 above
                // what the literals imply is explicit too.
                let implied = io.slack.lhs_min(i) - io.slack.residual(i);
                let set = io.trail.slack_lb(i);
                (set.max(implied), set > implied)
            };
            if set {
                explicit |= 1 << t;
            } else if g > 0 && bound < io.trail.slack_ub(i) {
                self.implied.push(SlackBound {
                    row: i,
                    lower: false,
                    value: bound,
                });
            } else if g < 0 && bound > io.trail.slack_lb(i) {
                self.implied.push(SlackBound {
                    row: i,
                    lower: true,
                    value: bound,
                });
            }
            self.bound.push(bound);
            max += i128::from(g) * i128::from(bound);
        }
        // With every slack bound implied by its row's literals and the
        // literals open, the learned row over `x` propagates all this form
        // would. A fixed literal is different: the bound it puts on the slack
        // (`s ≥ t` from `ℓ = 1` through `s − t·ℓ ≥ 0`) is no consequence of
        // the row over `x` for unit propagation, and other forms read it.
        if inst.explicit_bounds_only
            && explicit == 0
            && self.terms[inst.terms.clone()]
                .iter()
                .all(|&(j, _)| !io.trail.is_fixed(j))
        {
            return None;
        }
        let rhs = i128::from(inst.rhs);
        if max < rhs {
            self.record_implied(io);
            self.stats.conflicts += 1;
            return Some((
                row,
                ConflictKind::Family {
                    family: 0,
                    rule: RULE_BOUND,
                    data: explicit,
                    le_side: false,
                },
            ));
        }
        let room = max - rhs;
        self.forced.clear();
        // No literal can be forced with room for the largest coefficient.
        if room < i128::from(self.max_abs[k]) {
            if incremental {
                let read = inst.terms.len() as u64;
                crate::charge_span!(
                    io.ticks,
                    SLACK_ROWS_SCAN_ALPHA * read,
                    "slack_rows_scan",
                    items = read
                );
            }
            for &(j, c) in &self.terms[inst.terms.clone()] {
                if i128::from(c.abs()) > room && !io.trail.is_fixed(j) {
                    self.forced.push((j, c > 0));
                }
            }
        }
        self.raised.clear();
        for (t, &(i, g)) in self.slacks[inst.slacks.clone()].iter().enumerate() {
            // `g·s ≥ rhs − (max − g·bound)`: `s ≥ ⌈need/g⌉` when `g > 0`,
            // `s ≤ ⌊need/g⌋` when `g < 0`.
            let need = rhs - (max - i128::from(g) * i128::from(self.bound[t]));
            if g > 0 {
                let lb = -((-need).div_euclid(i128::from(g)));
                let implied = io.slack.lhs_min(i) - io.slack.residual(i);
                let known = io.trail.slack_lb(i).max(implied).max(0);
                if lb > i128::from(known) {
                    // At most the upper bound, which fits.
                    self.raised.push((t, lb as i64));
                }
            } else {
                let ub = (-need).div_euclid(-i128::from(g));
                let implied = io.slack.lhs_max(i) - io.slack.residual(i);
                let allowance = match io.le_allowance.get(i.0 as usize) {
                    Some(&u) if u != NO_LE_SIDE => u,
                    _ => NO_SLACK_BOUND,
                };
                let known = io.trail.slack_ub(i).min(implied).min(allowance);
                if ub < i128::from(known) {
                    // At least the lower bound, which fits.
                    self.raised.push((t, ub as i64));
                }
            }
        }
        if self.forced.is_empty() && self.raised.is_empty() {
            return None;
        }
        self.record_implied(io);
        let end = io.trail_end();
        for f in 0..self.forced.len() {
            let (j, value) = self.forced[f];
            let kind = PropagationKind::Family {
                family: 0,
                rule: RULE_BOUND,
                data: explicit,
            };
            io.push(j, value, row, kind, end);
            self.stats.forcings += 1;
            self.wake_var(j, value, io.queue);
        }
        let slacks = self.instances[k].slacks.clone();
        for r in 0..self.raised.len() {
            let (t, value) = self.raised[r];
            let (i, g) = self.slacks[slacks.start + t];
            let kind = PropagationKind::Family {
                family: io.family,
                rule: RULE_BOUND,
                data: explicit & !(1 << t),
            };
            let reason = Reason::Propagated {
                constraint: row,
                kind,
                antecedent_end: end,
            };
            io.tighten_slack(
                SlackBound {
                    row: i,
                    lower: g > 0,
                    value,
                },
                reason,
            );
            self.stats.bounds += 1;
            self.wake_slack(i, io.queue);
        }
        None
    }

    /// Put on the trail the bounds the run read that the literals of their
    /// rows imply, ahead of what it propagates: every bound a slack form's
    /// reason reads is then a trail entry before its cutoff, which conflict
    /// analysis resolves through its reason.
    fn record_implied(&mut self, io: &mut Io<'_>) {
        for &bound in &self.implied {
            io.record_implied_slack(bound);
        }
        self.stats.implied += self.implied.len() as u64;
    }

    /// Add `λ` times the combination `k·S − Σ_{i ∈ explicit} g_i·row_i` of
    /// instance `k` (`k` its scale), and `extra` more of row `S` itself.
    fn add_combination(
        &self,
        k: usize,
        explicit: u32,
        lambda: ActiveScalar,
        extra: ActiveScalar,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let inst = &self.instances[k];
        let on_s = lambda
            .checked_mul_narrow(ActiveScalar::from(inst.scale))?
            .checked_add_narrow(extra)?;
        let mut rows = 1u64;
        if on_s != ActiveScalar::zero() {
            reason.add_row(inst.row, on_s, true)?;
        }
        let mut le_side = false;
        for (t, &(i, g)) in self.slacks[inst.slacks.clone()].iter().enumerate() {
            if explicit & (1 << t) != 0 {
                let w = lambda.checked_mul_narrow(ActiveScalar::from(-g))?;
                reason.add_row(i, w, true)?;
                rows += 1;
                le_side |= g > 0;
            }
        }
        if le_side {
            reason.note_le_side();
        }
        crate::charge_span!(
            reason.ticks(),
            SLACK_ROWS_EXPLAIN_ALPHA * rows,
            "slack_rows_explain",
            items = rows
        );
        Some(())
    }

    /// Explain the bound on the slack of row `slack_row`, whose coefficient in
    /// the direction is `sigma` (negative for a lower bound, positive for an
    /// upper bound), pushed by the instance of row `c` with the explicit bounds
    /// `data`.
    pub fn explain_slack(
        &mut self,
        c: ConstraintId,
        data: u32,
        slack_row: ConstraintId,
        sigma: ActiveScalar,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let k = self.instance_of(c)?;
        let inst = &self.instances[k];
        let g = self.slacks[inst.slacks.clone()]
            .iter()
            .find(|&&(i, _)| i == slack_row)
            .map(|&(_, g)| g)?;
        // Subtracting `λ·g` of the row adds `λ·g` to its slack coefficient,
        // and `g` has the sign opposite to `sigma`. On the dyadic backend `λ`
        // may be inexact.
        let lambda = slack_multiplier(sigma, g)?;
        self.add_combination(k, data, lambda, ActiveScalar::zero(), reason)?;
        let w = lambda.checked_mul_narrow(ActiveScalar::from(-g))?;
        reason.add_row(slack_row, w, true)
    }
}

impl PropagatorKind for SlackRows {
    fn owned_rows(&self) -> &[bool] {
        &[]
    }

    fn num_props(&self) -> usize {
        self.instances.len()
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    /// Nothing: the family keeps its own index ([`Self::notified_of_every_fixing`]).
    fn register(&self, _reg: &mut Registry) {}

    /// Its instances are added during the solve, each into a free PropId.
    fn notified_of_every_fixing(&self) -> bool {
        true
    }

    /// An eighth of the instances, at least 64.
    fn spare_props(&self) -> usize {
        (self.instances.len() / 8).max(64)
    }

    fn notify(&mut self, j: VarId, value: bool, _watches: &[Watch], queue: &mut PropQueue) {
        if self.root_mode {
            return;
        }
        self.wake_var(j, value, queue);
    }

    /// The closure the base holds grew.
    fn root_closure_changed(
        &mut self,
        _matrix: &ConstraintMatrix,
        _root_trail: &Trail,
        _ticks: &mut TickCounter,
    ) {
        self.base_ok.fill(false);
    }

    fn report(&self, stats: &mut VacStats) {
        stats.slack_rows.add(&self.stats);
    }

    /// Not at the root: there is no allowance there and no slack bound, and
    /// with the implied bounds `R` deduces nothing its learned row does not.
    fn begin_root(&mut self, _all: bool, _queue: &mut PropQueue) {
        self.root_mode = true;
        self.sum_ok.fill(false);
    }

    /// The sums at the base are taken from the trail at the next pass.
    fn rebuild_base(
        &mut self,
        _root_trail: &Trail,
        _seeds: &[i8],
        _rc: &crate::reduced_costs::ReducedCosts,
        _ticks: &mut TickCounter,
    ) {
        self.base_ok.fill(false);
    }

    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        let mut walked = 0u64;
        for &(j, old) in changes {
            let new = seeds[j.0 as usize];
            let Some(occ) = self.occ.get(j.0 as usize) else {
                continue;
            };
            if new == old || occ.is_empty() {
                continue;
            }
            let (was, now) = (
                base_value(root_trail, old, j),
                base_value(root_trail, new, j),
            );
            if was == now {
                continue;
            }
            walked += occ.len() as u64;
            for &(k, c) in occ {
                self.base_sum[k as usize] += term_max(c, now) - term_max(c, was);
            }
        }
        crate::charge_span!(
            ticks,
            SLACK_ROWS_BASE_ALPHA * walked,
            "slack_rows_base_patch",
            items = walked
        );
    }

    /// Every instance runs once per pass: the seeds are laid down without
    /// events, and the allowances change between passes.
    fn begin_pass(
        &mut self,
        _problem: &Problem<'_>,
        trail: &Trail,
        _le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        self.root_mode = false;
        let mut summed = 0u64;
        for k in 0..self.instances.len() {
            let terms = &self.terms[self.instances[k].terms.clone()];
            if !self.base_ok[k] {
                self.base_sum[k] = terms
                    .iter()
                    .map(|&(j, c)| term_max(c, trail.value(j)))
                    .sum();
                self.base_ok[k] = true;
                summed += terms.len() as u64;
            }
            self.sum[k] = self.base_sum[k];
            self.sum_ok[k] = true;
            self.enqueue(k, queue);
        }
        crate::charge_span!(
            ticks,
            SLACK_ROWS_BASE_ALPHA * summed,
            "slack_rows_base",
            items = summed
        );
    }

    /// A forcing moves the implied bound of a slack the row reads.
    fn idempotent(&self, _p: PropId) -> bool {
        false
    }

    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        self.run((p.0 - self.first_prop) as usize, io)
    }

    fn replay(
        &mut self,
        c: ConstraintId,
        _rule: u8,
        _data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let k = self.instance_of(c)?;
        // The trail replayed may not be the one the sum follows.
        let ok = std::mem::replace(&mut self.sum_ok[k], false);
        let result = self.run(k, io);
        self.sum_ok[k] = ok;
        result
    }

    fn explained(&self, _rule: u8) -> bool {
        true
    }

    /// A propagation of `pivot`: the combination scaled to cancel it. Its
    /// coefficient there is `k·a_Sj − Σ_{i ∈ explicit} g_i·a_ij`. A conflict:
    /// the combination at `λ = 1`, less the weight 1 row `S` is already in
    /// with.
    fn explain(
        &mut self,
        c: ConstraintId,
        _rule: u8,
        data: u32,
        pivot: Option<(VarId, ActiveScalar)>,
        _end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let k = self.instance_of(c)?;
        let one = ActiveScalar::from(1i64);
        match pivot {
            None => {
                let extra = ActiveScalar::from(-1i64);
                self.add_combination(k, data, one, extra, reason)
            }
            Some((j, c_j)) => {
                let inst = &self.instances[k];
                let mut coeff = i128::from(inst.scale) * i128::from(reason.row_coeff(inst.row, j));
                for (t, &(i, g)) in self.slacks[inst.slacks.clone()].iter().enumerate() {
                    if data & (1 << t) != 0 {
                        coeff -= i128::from(g) * i128::from(reason.row_coeff(i, j));
                    }
                }
                let coeff = i64::try_from(coeff).ok().filter(|&a| a != 0)?;
                let lambda = reason.pivot_multiplier(c_j, coeff)?;
                self.add_combination(k, data, lambda, ActiveScalar::zero(), reason)
            }
        }
    }

    fn explain_slack(
        &mut self,
        c: ConstraintId,
        _rule: u8,
        data: u32,
        slack_row: ConstraintId,
        sigma: ActiveScalar,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        SlackRows::explain_slack(self, c, data, slack_row, sigma, reason)
    }

    fn slack_form(&self, c: ConstraintId) -> Option<SlackFormRef<'_>> {
        let inst = &self.instances[self.instance_of(c)?];
        Some(SlackFormRef {
            terms: &self.terms[inst.terms.clone()],
            slacks: &self.slacks[inst.slacks.clone()],
            rhs: inst.rhs,
            scale: inst.scale,
        })
    }

    fn add_slack_form(
        &mut self,
        row: ConstraintId,
        form: &SlackForm,
        matrix: &ConstraintMatrix,
    ) -> bool {
        self.add(row, form, matrix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With learned rows run last, a learned row's form waits with them, and
    /// a form stating a literal's meaning does not.
    #[test]
    fn literal_forms_run_ahead_of_late_learned_rows() {
        let mut matrix = ConstraintMatrix::empty();
        matrix.push_row(&[(VarId(0), 1)], 0, false);
        let form = |explicit_bounds_only| SlackForm {
            terms: vec![(VarId(1), 1)],
            slacks: vec![(ConstraintId(0), 1)],
            rhs: 0,
            scale: 1,
            explicit_bounds_only,
        };
        let mut rows = SlackRows::new();
        assert!(rows.add(ConstraintId(1), &form(false), &matrix));
        assert!(rows.add(ConstraintId(2), &form(true), &matrix));
        let mut queue = PropQueue::new(2, crate::propagation::NUM_LEVELS);
        queue.set_learned_last(true, u32::MAX);
        assert_eq!(rows.level_of(0, &queue), LATE_LEARNED_LEVEL);
        assert_eq!(rows.level_of(1, &queue), LEARNED_LEVEL);
    }
}
