//! Constraint propagation (§2.3): three-step propagator for a single constraint.
//!
//! 1. Compute residual by substituting fixed variables.
//! 2. Feasibility check and bound-tightening.
//! 3. Knapsack LP propagation.

#[allow(unused_imports)]
use crate::charge_span;
use crate::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack_with_buffers};
use crate::model::{ConstraintId, Problem};
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{FIX_COLUMN_ALPHA, KNAPSACK_INERT_ALPHA, PROP_ALPHA, PROP_BETA},
};
use crate::trail::{PropagationKind, Trail};
use std::fmt::Write;

/// Outcome of propagating one constraint.
/// Why a constraint conflict was detected.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ConflictKind {
    /// LHS_max < residual: the constraint cannot be satisfied (σ = +1).
    Undershoot,
    /// LHS_min > residual, equality only: the constraint is over-satisfied (σ = −1).
    Overshoot,
    /// The row's knapsack LP gains from raising its multiplier (σ = +1).
    LpDual,
    /// A propagator family found its row violated in combination with other
    /// rows (σ = +1, or −1 with `le_side`: the row read on its `≤` side).
    /// Conflict analysis seeds the row and asks the family for the rest
    /// ([`crate::propagator::PropagatorKind::explain`]), handing back the
    /// family's tag and annotation as for
    /// [`PropagationKind::Family`](crate::trail::PropagationKind::Family).
    Family {
        family: u8,
        rule: u8,
        data: u32,
        le_side: bool,
    },
}

impl ConflictKind {
    /// The sign σ used in conflict analysis: −1 for Overshoot and a family's
    /// row read on its `≤` side, +1 otherwise.
    pub fn overshoot(self) -> bool {
        matches!(
            self,
            ConflictKind::Overshoot | ConflictKind::Family { le_side: true, .. }
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PropResult {
    Ok,
    Conflict {
        constraint: ConstraintId,
        kind: ConflictKind,
    },
}

// ── PropIds of the linear rows ───────────────────────────────────────────────

/// Instances per linear row. Row `c`'s are adjacent: bound consistency on its
/// `≥` side at `ROW_PROPS · c`, on its `≤` side (equalities only) after it,
/// then its knapsack fixing, then its F∅IC.
pub const ROW_PROPS: usize = 4;
/// Queue level of bound consistency on the `≥` side of a learned row (§9.5),
/// ahead of the model's rows: a learned row is the reason for what it forces,
/// so that conflict analysis meets it.
pub const LEARNED_LEVEL: usize = 0;
/// Queue level of bound consistency: the cheapest after learned rows.
pub const BC_LEVEL: usize = 1;
/// Queue level of the group propagators.
pub const GROUP_LEVEL: usize = 2;
/// Queue level of bound consistency on a learned row when learned rows run
/// after the model's rows and the groups ([`PropQueue::set_learned_last`]).
pub const LATE_LEARNED_LEVEL: usize = 3;
/// Queue level of knapsack fixing, which runs once bound consistency and the
/// groups are at their fixpoint.
pub const KNAPSACK_LEVEL: usize = 4;
/// Queue level of F∅IC, the dual steps of the rows at the root.
pub const FOIC_LEVEL: usize = 5;
/// Queue level of the work that runs only at a fixpoint of everything else:
/// the dearest.
pub const FIXPOINT_LEVEL: usize = 6;
/// Levels of a propagation queue.
pub const NUM_LEVELS: usize = 7;

/// One side of a row `Σ a_j x_j ⋈ b`. An inequality has only its `≥` side; an
/// equality has both. Each side's bound consistency is one pass: a forcing sets
/// a variable to the value that attains the side's extreme, which leaves that
/// side's margin unchanged, so no other test of the same side moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// `Σ a_j x_j ≥ b`, tested against the largest left-hand side.
    Ge,
    /// `Σ a_j x_j ≤ b`, tested against the smallest left-hand side.
    Le,
}

/// What a linear-row instance runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowPart {
    Bound(Side),
    Knapsack,
    Foic,
}

/// The bound-consistency instance of side `side` of row `c`.
#[inline]
pub fn bc_prop(c: ConstraintId, side: Side) -> PropId {
    PropId(ROW_PROPS as u32 * c.0 + side as u32)
}

/// The knapsack-fixing instance of row `c`.
#[inline]
pub fn knapsack_prop(c: ConstraintId) -> PropId {
    PropId(ROW_PROPS as u32 * c.0 + 2)
}

/// The F∅IC instance of row `c`.
#[inline]
pub fn foic_prop(c: ConstraintId) -> PropId {
    PropId(ROW_PROPS as u32 * c.0 + 3)
}

/// The row of a linear-row instance, and which of its instances it is.
#[inline]
pub fn row_prop(p: PropId) -> (ConstraintId, RowPart) {
    let part = match p.0 % ROW_PROPS as u32 {
        0 => RowPart::Bound(Side::Ge),
        1 => RowPart::Bound(Side::Le),
        2 => RowPart::Knapsack,
        _ => RowPart::Foic,
    };
    (ConstraintId(p.0 / ROW_PROPS as u32), part)
}

/// Schedule bound consistency on row `c` after one of its variables is fixed.
/// Only the `≥` side is enqueued: on an equality it schedules its `≤` side when
/// it runs, which keeps this hot path free of a matrix lookup.
#[inline]
pub fn enqueue_bc(queue: &mut PropQueue, c: ConstraintId) {
    let level = if c.0 < queue.first_learned_row() {
        BC_LEVEL
    } else if queue.learned_late(c.0) {
        LATE_LEARNED_LEVEL
    } else {
        LEARNED_LEVEL
    };
    queue.enqueue(bc_prop(c, Side::Ge), level);
}

/// Schedule bound consistency on the `≤` side of row `c`: with the model's
/// rows, or with the learned rows when they run late.
#[inline]
pub fn enqueue_bc_le(queue: &mut PropQueue, c: ConstraintId) {
    let level = if c.0 >= queue.first_learned_row() && queue.learned_late(c.0) {
        LATE_LEARNED_LEVEL
    } else {
        BC_LEVEL
    };
    queue.enqueue(bc_prop(c, Side::Le), level);
}

/// Unschedule every bound-consistency instance of row `c`.
#[inline]
pub fn cancel_bc(queue: &mut PropQueue, c: ConstraintId) {
    queue.cancel(bc_prop(c, Side::Ge));
    queue.cancel(bc_prop(c, Side::Le));
}

/// Schedule knapsack fixing on row `c`.
#[inline]
pub fn enqueue_knapsack(queue: &mut PropQueue, c: ConstraintId) {
    queue.enqueue(knapsack_prop(c), KNAPSACK_LEVEL);
}

/// Schedule F∅IC on row `c`.
#[inline]
pub fn enqueue_foic(queue: &mut PropQueue, c: ConstraintId) {
    queue.enqueue(foic_prop(c), FOIC_LEVEL);
}

/// A queue over the instances of `num_rows` linear rows.
pub fn row_queue(num_rows: usize) -> PropQueue {
    PropQueue::new(ROW_PROPS * num_rows, NUM_LEVELS)
}

pub struct PropagationBuffers {
    knapsack_vars: Vec<KnapsackVar>,
    forcings: Vec<(crate::model::VarId, bool, bool)>,
    /// Variables forced in the current scan; `forcing_data` is valid for them.
    forcing_seen: StampSet<u32>,
    forcing_data: Vec<(bool, bool)>,
    ordered_forcings: Vec<(crate::model::VarId, bool, bool)>,
    constraint_str: String,
    debug_output: bool,
    knapsack: KnapsackBuffers,
    /// Per-constraint cached witness of knapsack inertness: the position within
    /// the row of a free zero-cost literal whose weight alone covers the
    /// requirement. `NO_WATCH` when none is known. Written only by the
    /// dequeue-time pre-pass, which walks the row anyway, and read only by the
    /// enqueue-time filter, which re-derives the witness's validity against
    /// current state in O(1) — so a stale entry costs one comparison and can
    /// never give a wrong answer.
    knapsack_watch: Vec<u32>,
    /// Whether the last bound-consistency or knapsack call on a row proved
    /// its knapsack inert: no forcing and no conflict at any theta.
    knapsack_inert: bool,
}

/// `knapsack_watch` entry meaning "no witness known for this row".
const NO_WATCH: u32 = u32::MAX;

impl Default for PropagationBuffers {
    fn default() -> Self {
        Self {
            knapsack_vars: Vec::new(),
            forcings: Vec::new(),
            forcing_seen: StampSet::default(),
            forcing_data: Vec::new(),
            ordered_forcings: Vec::new(),
            constraint_str: String::new(),
            debug_output: crate::debug::debug_output_enabled(),
            knapsack: KnapsackBuffers::default(),
            knapsack_watch: Vec::new(),
            knapsack_inert: false,
        }
    }
}

impl PropagationBuffers {
    /// Whether the last bound-consistency or knapsack call proved the row's
    /// knapsack inert at any theta, for the quiet set.
    pub fn knapsack_inert(&self) -> bool {
        self.knapsack_inert
    }

    fn begin_forcing_generation(&mut self) {
        self.forcing_seen.clear();
    }

    #[inline]
    fn forcing(&self, j: crate::model::VarId) -> Option<(bool, bool)> {
        let index = j.0 as usize;
        self.forcing_seen
            .contains_checked(index)
            .then(|| self.forcing_data[index])
    }

    #[inline]
    fn record_forcing(&mut self, j: crate::model::VarId, val: bool, is_lp: bool) {
        let index = j.0 as usize;
        if self.forcing_seen.len() <= index {
            self.forcing_seen.resize(index + 1);
            self.forcing_data.resize(index + 1, (false, false));
        }
        self.forcing_seen.insert(index);
        self.forcing_data[index] = (val, is_lp);
    }
}

pub struct PropagationContext<'a> {
    pub problem: &'a Problem<'a>,
    pub trail: &'a mut Trail,
    /// Incremental per-constraint slack, kept in sync with `trail` as
    /// propagation fixes variables (§1.1).
    pub slack: &'a mut crate::constraint_slack::ConstraintSlack,
    pub rc: &'a ReducedCosts,
    pub theta: Option<ActiveScalar>,
    /// Whether the knapsack step of §7.2 runs at all. Turning it off leaves
    /// bound consistency as the only propagator: no deduction is lost for good,
    /// because a row the knapsack would have conflicted on fails bound
    /// consistency once theta has fallen far enough to fix its cheap literals
    /// away — the conflict is deferred, not dropped.
    pub knapsack: bool,
    pub ticks: &'a mut TickCounter,
    /// Group propagators to notify of every fixing, when the model has any.
    pub groups: Option<&'a mut crate::propagator::Propagators>,
    /// How far each inequality row may exceed its right-hand side, indexed by
    /// `ConstraintId`: row `a x >= b` also propagates `a x <= b + u`, or has no
    /// `≤` side when `u` is [`NO_LE_SIDE`] or the row is past the end. Inside a
    /// theta level, `u + 1` units of slack cost at least theta at the row's
    /// multiplier, and are ruled out as a variable whose reduced cost reaches
    /// theta is. Empty outside one.
    pub le_allowance: &'a [i64],
}

/// An inequality row with no `≤` side (see [`PropagationContext::le_allowance`]).
pub const NO_LE_SIDE: i64 = i64::MAX;

/// How far row `c`'s slack bounds shift its sides, from the bounds on the
/// trail: the `≥` side tests `a·x ≥ b + lb`, the `≤` side `a·x ≤ b + ub`.
/// `lb` is the slack's lower bound, `ub` the tighter of the `≤`-side allowance
/// and its upper bound (`None` when the row has no `≤` side). An equality has
/// no slack: `(0, Some(0))`.
#[inline]
pub fn side_bounds(
    matrix: &crate::sparse::ConstraintMatrix,
    allowance: &[i64],
    trail: &Trail,
    c: ConstraintId,
) -> (i64, Option<i64>) {
    let le = le_allowance(matrix, allowance, c);
    if matrix.is_equality(c) || !trail.has_slack_bounds() {
        return (0, le);
    }
    let ub = trail.slack_ub(c);
    let ub = match le {
        Some(u) => Some(u.min(ub)),
        None => (ub != crate::trail::NO_SLACK_BOUND).then_some(ub),
    };
    (trail.slack_lb(c), ub)
}

/// The allowance of row `c`'s `≤` side, or `None` when it has none: zero for an
/// equality, [`PropagationContext::le_allowance`] for an inequality.
#[inline]
pub fn le_allowance(
    matrix: &crate::sparse::ConstraintMatrix,
    allowance: &[i64],
    c: ConstraintId,
) -> Option<i64> {
    if matrix.is_equality(c) {
        return Some(0);
    }
    match allowance.get(c.0 as usize) {
        Some(&u) if u != NO_LE_SIDE => Some(u),
        _ => None,
    }
}

struct PreparedPropagation {
    residual: ActiveScalar,
    is_eq: bool,
    /// Whether the row has a `≤` side.
    two_sided: bool,
}

/// Whether an LP-dual conflict on a row is worth raising at threshold `theta`.
///
/// `step` is the change to the row's multiplier that its knapsack LP finds
/// optimal; only a raise is a conflict. It is a price *per unit of coverage*,
/// not a bound: raising the multiplier by `step` is an elementary projection on
/// a row whose reduced right-hand side is `residual`, and the bound it gains is
/// at most the product of the two. Testing the price alone hides every row
/// whose price is sub-threshold and whose right-hand side is large:
/// `x_1 + ... + x_10 >= 9` with each `rc1(x_i) = theta/2` gains `4.5*theta` at
/// a price of `theta/2`, and stays invisible until theta has halved past the
/// price — the more the row is worth, the longer it waits.
///
/// The price test survives as a disjunct so nothing that fires today stops
/// firing. Rows with a non-positive right-hand side are excluded from the new
/// one: they are already satisfied, and conflict analysis derives `R <= 0`
/// from them and aborts.
fn lp_dual_conflict_active(
    step: ActiveScalar,
    residual: ActiveScalar,
    theta: Option<ActiveScalar>,
) -> bool {
    if step <= ActiveScalar::zero() {
        return false;
    }
    let Some(th) = theta else {
        return true;
    };
    if step > th {
        return true;
    }
    if residual <= ActiveScalar::zero() {
        return false;
    }
    step.checked_mul(residual).is_some_and(|gain| gain >= th)
}

/// A sort-free test for a knapsack solve that cannot deduce anything.
///
/// The greedy fill takes items in ratio order, so if the free literals that
/// cost nothing already cover the row's reduced right-hand side it never
/// reaches a positively priced item: the split ratio is at most zero, and so
/// is the step the solver returns. The LP-dual conflict test `step > 0` fails,
/// and so does the forcing gate `step > theta`: the gather, the sort and the
/// scan are pure overhead.
///
/// Costs are read in the solver's transformed frame — a negative coefficient
/// becomes a positive weight carrying the complemented literal's cost and
/// raises the requirement by that weight. The argument holds for equality rows
/// too: their step is unbounded below, but a step at most zero deduces nothing.
///
/// Returns `false` on any overflow; a skipped row must be provably inert.
///
/// Sets `witness` to the position of a single free literal that covers the
/// requirement on its own, or to `NO_WATCH` when the row has none — a row inert
/// only through several literals together does not, and neither does a row that
/// is not inert at all. This is the O(1) test the enqueue-time filter re-checks,
/// and the scan is walking the row regardless, so it costs an out-parameter
/// rather than a pass of its own.
fn knapsack_is_inert(
    matrix: &crate::sparse::ConstraintMatrix,
    c_id: ConstraintId,
    rc: &ReducedCosts,
    trail: &Trail,
    residual: i64,
    witness: &mut u32,
    ticks: &mut TickCounter,
) -> bool {
    crate::trace_scope!("knapsack_inert");
    let entries = matrix.row_len(c_id) as u64;
    charge_span!(
        ticks,
        KNAPSACK_INERT_ALPHA * entries,
        "knapsack_inert",
        items = entries
    );

    *witness = NO_WATCH;
    let zero = ActiveScalar::zero();
    let mut need = residual;
    let mut free_capacity: i64 = 0;
    // Widest free literal seen so far. The requirement is only final once the
    // row has been walked, so whether one literal covers it alone is decided
    // afterwards.
    let mut widest_k = NO_WATCH;
    let mut widest_w = i64::MIN;
    for (k, (j, a_j)) in (0_u32..).zip(matrix.row(c_id)) {
        if trail.is_fixed(j) {
            continue;
        }
        let cost = rc.knapsack_cost(j);
        let (w_j, is_free) = if a_j < 0 {
            let Some(w_j) = a_j.checked_neg() else {
                return false;
            };
            let Some(next) = need.checked_add(w_j) else {
                return false;
            };
            need = next;
            // The complemented literal carries `-cost`.
            (w_j, cost >= zero)
        } else {
            (a_j, cost <= zero)
        };
        if is_free {
            let Some(next) = free_capacity.checked_add(w_j) else {
                return false;
            };
            free_capacity = next;
            if w_j > widest_w {
                widest_w = w_j;
                widest_k = k;
            }
        }
    }
    if widest_w >= need {
        *witness = widest_k;
    }
    free_capacity >= need
}

/// Whether the knapsack step of §7.2 can be skipped outright for `c_id`.
///
/// Only inside a theta level: with no threshold the forcing gate is open and a
/// zero step still pins literals, so the solve has to run. Inside one, a row
/// whose step is at most zero deduces nothing whatever its multiplier.
fn knapsack_solve_is_skippable(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    watch: &mut Vec<u32>,
) -> bool {
    if !ctx.knapsack {
        return true;
    }
    if ctx.theta.is_none() {
        return false;
    }
    let mut witness = NO_WATCH;
    let inert = knapsack_is_inert(
        ctx.problem.matrix,
        c_id,
        ctx.rc,
        ctx.trail,
        ctx.slack.residual(c_id),
        &mut witness,
        ctx.ticks,
    );
    // This scan is the only place a witness is ever found: it walks the row for
    // the inertness test regardless, so remembering what it saw is free, and it
    // is what lets the enqueue-time filter stay O(1). A row with no witness
    // keeps whatever it had — the enqueue side re-validates before trusting it,
    // and an entry that has gone stale may become valid again on backtrack.
    if witness != NO_WATCH {
        let index = c_id.0 as usize;
        if watch.len() <= index {
            watch.resize(index + 1, NO_WATCH);
        }
        watch[index] = witness;
    }
    inert
}

/// Whether the free literal at row position `k` alone covers `need`.
///
/// Reads the costs in the knapsack solver's transformed frame: a negative
/// coefficient becomes a positive weight carrying the complemented literal's
/// cost, so it is free when that cost is non-negative.
#[inline]
fn watch_covers(
    matrix: &crate::sparse::ConstraintMatrix,
    c_id: ConstraintId,
    k: usize,
    rc: &ReducedCosts,
    trail: &Trail,
    need: i64,
) -> bool {
    let Some((j, a_j)) = matrix.row_entry(c_id, k) else {
        return false;
    };
    if trail.is_fixed(j) {
        return false;
    }
    let zero = ActiveScalar::zero();
    let cost = rc.knapsack_cost(j);
    let (w_j, is_free) = if a_j < 0 {
        match a_j.checked_neg() {
            Some(w) => (w, cost >= zero),
            None => return false,
        }
    } else {
        (a_j, cost <= zero)
    };
    is_free && w_j >= need
}

/// Decide at *enqueue* time that a row cannot deduce anything at dequeue.
///
/// The driver drains the BC level to a fixpoint before touching the
/// knapsack level, so a row's state when it is enqueued is not its state when
/// it is dequeued and the two tests are not interchangeable in general. They are
/// here, for one reason: within a propagation pass `ReducedCosts` is immutable
/// (the context holds it by shared reference) and `theta` is fixed, so the only
/// state that moves is the trail — and `apply_forcings` enqueues every *other*
/// row containing a variable it fixes, while this row is enqueued after its own
/// forcings have landed. A row that becomes able to deduce is therefore always
/// re-offered, and declining it now costs no deduction.
///
/// Constant time, and deliberately so: it never walks the row. A first cut that
/// rescanned the row when the cached witness did not hold paid for that scan on
/// exactly the rows it then admitted, and the dequeue pre-pass walked them a
/// second time — a wash on MaxSAT 2024 overall, and 1.21x slower on the worst
/// instance. The witness now comes from the dequeue pre-pass, which walks the
/// row anyway, so a row is filtered from its second offer onwards and an
/// unfiltered row costs a handful of comparisons.
///
/// Conservative throughout: every path that cannot prove inertness admits the
/// row, including arithmetic that does not fit.
fn knapsack_enqueue_is_pointless(
    c_id: ConstraintId,
    ctx: &PropagationContext<'_>,
    watch: &[u32],
) -> bool {
    // A fully-fixed row has no variable left to force and its feasibility is
    // settled by the bound pass; the dequeue side skips it too.
    if ctx.slack.lhs_max(c_id) == 0 && ctx.slack.lhs_min(c_id) == 0 {
        return true;
    }
    if ctx.theta.is_none() {
        return false;
    }
    knapsack_witness_holds(
        c_id,
        ctx.problem.matrix,
        ctx.slack,
        ctx.rc,
        ctx.trail,
        watch,
    )
}

/// [`knapsack_enqueue_is_pointless`] for a row offered by the enqueue scan,
/// before a propagation pass: the same O(1) test against the witness the
/// dequeue pre-pass left, with the pass state passed piecewise.
pub fn knapsack_offer_is_pointless(
    c_id: ConstraintId,
    matrix: &crate::sparse::ConstraintMatrix,
    slack: &crate::constraint_slack::ConstraintSlack,
    rc: &ReducedCosts,
    trail: &Trail,
    buffers: &PropagationBuffers,
) -> bool {
    knapsack_witness_holds(c_id, matrix, slack, rc, trail, &buffers.knapsack_watch)
}

/// Whether the row's cached witness, a free literal, alone covers what the row
/// still requires, which leaves its knapsack nothing to force.
fn knapsack_witness_holds(
    c_id: ConstraintId,
    matrix: &crate::sparse::ConstraintMatrix,
    slack: &crate::constraint_slack::ConstraintSlack,
    rc: &ReducedCosts,
    trail: &Trail,
    watch: &[u32],
) -> bool {
    // The requirement in the solver's transformed frame, in O(1):
    // `need = residual + Σ_{unfixed, a<0} |a_j| = residual − lhs_min`.
    let Some(need) = slack.residual(c_id).checked_sub(slack.lhs_min(c_id)) else {
        return false;
    };
    if need <= 0 {
        return true;
    }

    match watch.get(c_id.0 as usize) {
        Some(&cached) if cached != NO_WATCH => {
            watch_covers(matrix, c_id, cached as usize, rc, trail, need)
        }
        // No witness recorded yet: the row has not reached the dequeue pre-pass
        // since the buffers were last grown, so admit it and let that pre-pass
        // both answer the question and leave the witness behind.
        _ => false,
    }
}

fn fill_knapsack_vars(
    out: &mut Vec<KnapsackVar>,
    matrix: &crate::sparse::ConstraintMatrix,
    c_id: ConstraintId,
    rc: &ReducedCosts,
    trail: &Trail,
) {
    out.clear();
    out.reserve(matrix.row_len(c_id));
    for (j, a_j) in matrix.row(c_id) {
        if !trail.is_fixed(j) {
            out.push(KnapsackVar {
                id: j,
                a_j,
                c_j: rc.knapsack_cost(j),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_forcings(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    slack: &mut crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
    queue: &mut PropQueue,
    buffers: &mut PropagationBuffers,
    vname: &impl Fn(crate::model::VarId) -> String,
    mut groups: Option<&mut crate::propagator::Propagators>,
) -> PropResult {
    let antecedent_end = trail
        .len()
        .try_into()
        .expect("trail length must fit in the reason representation");
    buffers.begin_forcing_generation();
    buffers.ordered_forcings.clear();

    for index in 0..buffers.forcings.len() {
        let (j, val, is_lp) = buffers.forcings[index];
        if let Some((prev, _)) = buffers.forcing(j) {
            if prev != val {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
        } else {
            buffers.record_forcing(j, val, is_lp);
            buffers.ordered_forcings.push((j, val, is_lp));
        }
    }

    for &(j, val, is_lp) in &buffers.ordered_forcings {
        if trail.is_fixed(j) {
            if trail.value(j) != Some(val) {
                return PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                };
            }
            continue;
        }

        let reason = if is_lp { "LP-rc" } else { "bound" };
        if buffers.debug_output {
            eprintln!(
                "[PROP] C{} ({}) → {}={} [{}]",
                c_id.0,
                buffers.constraint_str,
                vname(j),
                val as u8,
                reason,
            );
        }
        let kind = if is_lp {
            PropagationKind::Knapsack
        } else {
            PropagationKind::Bound
        };
        trail.push_propagated(j, val, c_id, kind, antecedent_end);

        // Both loops below walk `j`'s column: the slack patch touches every row
        // containing `j`, then the re-enqueue visits the same rows again — two
        // passes, hence `2 · degree`.
        let degree = problem.var_index.degree(j);
        charge_span!(
            ticks,
            2 * FIX_COLUMN_ALPHA * degree,
            "fix_column_update",
            items = 2 * degree
        );

        slack.on_fix(problem.var_index, j, val);

        for other_c in problem.var_index.constraints_of(j) {
            if other_c != c_id {
                enqueue_bc(queue, other_c);
            }
        }
        if let Some(groups) = groups.as_deref_mut() {
            groups.notify_fix(j, val, queue);
        }
    }

    buffers.forcings.clear();
    PropResult::Ok
}

/// Propagate constraint `c_id`.
///
/// Reads the trail to determine which variables are fixed, computes the
/// residual, enforces bound-tightening, then runs the knapsack LP propagator.
/// Any forced assignments are pushed onto `trail` (with reason `c_id`) and
/// their other constraints are added to `queue` (excluding `c_id` itself).
pub fn propagate_constraint(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    theta: Option<ActiveScalar>,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let mut buffers = PropagationBuffers::default();
    let mut slack = crate::constraint_slack::ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, trail);
    let mut ctx = PropagationContext {
        problem,
        trail,
        slack: &mut slack,
        rc,
        theta,
        knapsack: true,
        ticks,
        groups: None,
        le_allowance: &[],
    };
    propagate_constraint_with_buffers(c_id, &mut ctx, &mut buffers, queue)
}

pub fn propagate_constraint_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    propagate_constraint_inner(c_id, ctx, buffers, queue)
}

fn propagate_constraint_inner(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    buffers.knapsack_inert = false;
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    let prepared = match bound_consistency::<SCAN_BOTH>(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.le_allowance,
        ctx.ticks,
        buffers,
    ) {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };

    if !knapsack_solve_is_skippable(c_id, ctx, &mut buffers.knapsack_watch) {
        fill_knapsack_vars(
            &mut buffers.knapsack_vars,
            ctx.problem.matrix,
            c_id,
            ctx.rc,
            ctx.trail,
        );

        let slack_price = if prepared.is_eq {
            None
        } else {
            Some(ctx.rc.rc_slack(c_id))
        };
        let step = solve_knapsack_with_buffers(
            &buffers.knapsack_vars,
            slack_price,
            prepared.residual,
            ctx.ticks,
            &mut buffers.knapsack,
        );

        // The conflict and the forcings are gated separately. Raising a
        // multiplier is dual ascent and stays within `delta_zero <= LP_opt`, so
        // the conflict may fire on any row that banks a threshold's worth of
        // bound. A forcing is integer reasoning that lands on the trail as a
        // conflict-analysis reason, and its justification is the price
        // exceeding the threshold; it keeps the narrower gate.
        let lp_active = ctx.theta.is_none_or(|th| step > th);
        if lp_dual_conflict_active(step, prepared.residual, ctx.theta) {
            return PropResult::Conflict {
                constraint: c_id,
                kind: ConflictKind::LpDual,
            };
        }

        if lp_active {
            for &(j, val) in buffers.knapsack.forced() {
                buffers.forcings.push((j, val, true));
            }
        }
    }

    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        queue,
        buffers,
        &vname,
        ctx.groups.as_deref_mut(),
    )
}

/// Propagate only the bound-consistency part of a constraint, to the row's
/// fixpoint: its sides alternate until neither forces anything, each as its
/// own call (and reason cutoff). The LP reduced-cost deductions and LP-dual
/// conflict check of step 3 are skipped.
pub fn propagate_bounds_only(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &mut Trail,
    rc: &ReducedCosts,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) -> PropResult {
    let mut buffers = PropagationBuffers::default();
    let mut slack = crate::constraint_slack::ConstraintSlack::new(problem.matrix);
    slack.rebuild_from_trail(problem.var_index, trail);
    let mut ctx = PropagationContext {
        problem,
        trail,
        slack: &mut slack,
        rc,
        theta: None,
        knapsack: true,
        ticks,
        groups: None,
        le_allowance: &[],
    };
    let is_eq = problem.matrix.is_equality(c_id);
    let mut side = Side::Ge;
    let mut quiet = 0;
    while quiet < if is_eq { 2 } else { 1 } {
        let before = ctx.trail.len();
        let result = propagate_bounds_side(c_id, side, &mut ctx, &mut buffers, queue);
        if result != PropResult::Ok {
            return result;
        }
        quiet = if ctx.trail.len() == before {
            quiet + 1
        } else {
            1
        };
        if is_eq {
            side = match side {
                Side::Ge => Side::Le,
                Side::Le => Side::Ge,
            };
        }
    }
    cancel_bc(queue, c_id);
    PropResult::Ok
}

/// Bound consistency on side `side` of row `c_id`: one pass, whose forcings
/// all follow from the literals fixed before the call. The `≥` side of an
/// equality schedules its `≤` side, and a forcing by the `≤` side schedules
/// the `≥` side: each side's forcings move the other's margin.
pub fn propagate_bounds_side(
    c_id: ConstraintId,
    side: Side,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    let result = match side {
        Side::Ge => bound_consistency::<SCAN_GE>(
            c_id,
            ctx.problem,
            ctx.trail,
            ctx.slack,
            ctx.le_allowance,
            ctx.ticks,
            buffers,
        ),
        Side::Le => bound_consistency::<SCAN_LE>(
            c_id,
            ctx.problem,
            ctx.trail,
            ctx.slack,
            ctx.le_allowance,
            ctx.ticks,
            buffers,
        ),
    };
    let prepared = match result {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };
    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let before = ctx.trail.len();
    let result = apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        queue,
        buffers,
        &vname,
        ctx.groups.as_deref_mut(),
    );
    if result == PropResult::Ok && prepared.two_sided {
        match side {
            Side::Ge => enqueue_bc_le(queue, c_id),
            Side::Le if ctx.trail.len() > before => enqueue_bc(queue, c_id),
            Side::Le => {}
        }
    }
    result
}

/// Bound consistency on one side of row `c_id`, then an offer of the row to
/// the knapsack level.
pub fn propagate_bounds_split_with_buffers(
    c_id: ConstraintId,
    side: Side,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    let result = propagate_bounds_side(c_id, side, ctx, buffers, queue);
    buffers.knapsack_inert = false;
    if matches!(result, PropResult::Ok) {
        if !ctx.knapsack || knapsack_enqueue_is_pointless(c_id, ctx, &buffers.knapsack_watch) {
            buffers.knapsack_inert = true;
        } else {
            enqueue_knapsack(queue, c_id);
        }
    }
    result
}

pub fn propagate_knapsack_split_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    buffers.knapsack_inert = false;
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    // A row with no unfixed variables has a degenerate knapsack LP: there is no
    // variable left to force, and the bound pass (drained before any knapsack
    // item) has already settled feasibility. Skip the gather and solve entirely
    // (§2.1) — 80–99% of knapsack calls on problem/judgment. Every unfixed var
    // has a nonzero coefficient, so it contributes to lhs_max (a>0) or lhs_min
    // (a<0); both zero ⟺ the row is fully fixed. Uses existing state, so the
    // check adds no per-fix maintenance.
    if ctx.slack.lhs_max(c_id) == 0 && ctx.slack.lhs_min(c_id) == 0 {
        buffers.forcings.clear();
        buffers.knapsack_inert = true;
        return PropResult::Ok;
    }

    // The driver (vac.rs) drains the BC level to empty before dequeuing any
    // knapsack item, so the whole problem is at a bound-consistency fixpoint
    // whenever this runs: `c_id` is already bound-consistent and its feasibility
    // test cannot fail here. We therefore skip the bound pass entirely and read
    // the incrementally-maintained residual directly (O(1)); only the knapsack
    // LP step (step 3) remains.
    let is_eq = ctx.problem.matrix.is_equality(c_id);
    if knapsack_solve_is_skippable(c_id, ctx, &mut buffers.knapsack_watch) {
        buffers.forcings.clear();
        buffers.knapsack_inert = true;
        return PropResult::Ok;
    }
    let residual = ActiveScalar::from(ctx.slack.residual(c_id));
    if buffers.debug_output {
        build_constraint_debug_str(c_id, ctx.problem, ctx.trail, buffers);
    }

    fill_knapsack_vars(
        &mut buffers.knapsack_vars,
        ctx.problem.matrix,
        c_id,
        ctx.rc,
        ctx.trail,
    );

    let slack_price = if is_eq {
        None
    } else {
        Some(ctx.rc.rc_slack(c_id))
    };
    let step = solve_knapsack_with_buffers(
        &buffers.knapsack_vars,
        slack_price,
        residual,
        ctx.ticks,
        &mut buffers.knapsack,
    );

    // The conflict and the forcings are gated separately. Raising a multiplier
    // is dual ascent and stays within `delta_zero <= LP_opt`, so the conflict
    // may fire on any row that banks a threshold's worth of bound. A forcing is
    // integer reasoning that lands on the trail as a conflict-analysis reason,
    // and its justification is the price exceeding the threshold; it keeps the
    // narrower gate.
    let lp_active = ctx.theta.is_none_or(|th| step > th);
    if lp_dual_conflict_active(step, residual, ctx.theta) {
        return PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::LpDual,
        };
    }

    buffers.forcings.clear();
    if lp_active {
        for &(j, val) in buffers.knapsack.forced() {
            buffers.forcings.push((j, val, true));
        }
    }
    // A step of zero passes neither gate at any theta.
    if ctx.theta.is_some() && !lp_active && step <= ActiveScalar::zero() {
        buffers.knapsack_inert = true;
    }

    let vname = |j: crate::model::VarId| -> String {
        ctx.problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    apply_forcings(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        queue,
        buffers,
        &vname,
        ctx.groups.as_deref_mut(),
    )
}

/// Render constraint `c_id` into `buffers.constraint_str` for debug output, e.g.
/// `2x[1]+y[U]-z[0]≥3` (value tags: 1/0/U for fixed-true/fixed-false/unfixed).
///
/// Called only when propagation debug output is enabled.
fn build_constraint_debug_str(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    buffers: &mut PropagationBuffers,
) {
    buffers.constraint_str.clear();
    let matrix = problem.matrix;
    let vname = |j: crate::model::VarId| -> String {
        problem
            .var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    for (idx, (k, a)) in matrix.row(c_id).enumerate() {
        let val = match trail.value(k) {
            Some(true) => "1",
            Some(false) => "0",
            None => "U",
        };
        if idx > 0 && a > 0 {
            buffers.constraint_str.push('+');
        }
        if a == 1 {
            let _ = write!(buffers.constraint_str, "{}[{}]", vname(k), val);
        } else if a == -1 {
            let _ = write!(buffers.constraint_str, "-{}[{}]", vname(k), val);
        } else {
            let _ = write!(buffers.constraint_str, "{}{}[{}]", a, vname(k), val);
        }
    }
    let op = if matrix.is_equality(c_id) { '=' } else { '≥' };
    let _ = write!(buffers.constraint_str, "{}{}", op, matrix.rhs(c_id));
}

/// Step 1: the constant-time bound-consistency feasibility test.
///
/// `residual = rhs − Σ_{fixed to 1} a_ij`, `lhs_max = Σ_{unfixed,a>0} a_ij` and
/// `lhs_min = Σ_{unfixed,a<0} a_ij` are maintained incrementally (§1.1), so this
/// is an O(1) read rather than a row scan. Returns a conflict if the row cannot
/// be satisfied under the current partial assignment.
///
/// `#[inline(always)]`: O(1) on the hottest propagation path; once
/// `bound_consistency` gained its second (fixpoint) instantiation the inliner
/// started outlining this even under a plain `#[inline]` hint, costing ~4% of
/// executed instructions on `problem.lp` in call overhead.
#[inline(always)]
fn check_bound_feasibility(
    c_id: ConstraintId,
    slack: &crate::constraint_slack::ConstraintSlack,
    lb: i64,
    le_allowance: Option<i64>,
    ticks: &mut TickCounter,
) -> Result<(), PropResult> {
    charge_span!(ticks, PROP_BETA, "constraint_prop");

    let residual = slack.residual(c_id);
    if slack.lhs_max(c_id) < residual + lb {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Undershoot,
        });
    }
    // The `≤` side is `a·x ≤ b + ub`: the lower bound does not shift it.
    if le_allowance.is_some_and(|u| slack.lhs_min(c_id) > residual.saturating_add(u)) {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Overshoot,
        });
    }
    Ok(())
}

/// Which sides of a row [`bound_consistency`] scans.
const SCAN_GE: u8 = 1;
const SCAN_LE: u8 = 2;
/// Both sides from the entry state, in one pass: the knapsack propagator's
/// bound-consistency step.
const SCAN_BOTH: u8 = SCAN_GE | SCAN_LE;

/// Steps 1-2: feasibility test followed by the bound-consistency forcing scan.
///
/// Checks feasibility (`check_bound_feasibility`), then collects the variables
/// the scanned sides of the row force into `buffers.forcings` (tagged `false`
/// = bound consistency, as opposed to `true` = LP reduced cost from the
/// knapsack step). A side's scan is skipped when the slack proves it forces
/// nothing, and only charged when it runs. The `≤` side is scanned on
/// equalities, and on inequalities that `le_allowance` gives one. Returns the
/// residual and `is_eq` for the caller's subsequent knapsack step.
///
/// Every test reads the row's margins as they were when the call started, so
/// every forcing follows from literals fixed before the call, which is the
/// reason conflict analysis resolves through. One side is complete in one
/// pass (see [`Side`]); the cascade between the sides of an equality is left
/// to the queue, which runs each side as its own call with its own cutoff.
/// `SIDES` is a const generic so each instantiation compiles to its own
/// straight-line scan.
fn bound_consistency<const SIDES: u8>(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    slack: &crate::constraint_slack::ConstraintSlack,
    allowance: &[i64],
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
) -> Result<PreparedPropagation, PropResult> {
    let matrix = problem.matrix;
    let is_eq = matrix.is_equality(c_id);
    // The `≥` side reads the slack's lower bound, the `≤` side its upper bound
    // (`le_allow`), both relative to `b`.
    let (lb, le_allow) = side_bounds(matrix, allowance, trail, c_id);

    if buffers.debug_output {
        build_constraint_debug_str(c_id, problem, trail, buffers);
    }

    check_bound_feasibility(c_id, slack, lb, le_allow, ticks)?;

    let base_residual = slack.residual(c_id);
    let residual = base_residual + lb;
    let lhs_max = slack.lhs_max(c_id);
    let lhs_min = slack.lhs_min(c_id);

    // Collect forcings before applying (avoids borrow split on trail).
    buffers.forcings.clear();

    let ge = SIDES & SCAN_GE != 0 && !slack.max_side_redundant(c_id, lb);
    let le_residual = le_allow.map_or(base_residual, |u| base_residual.saturating_add(u));
    let le = SIDES & SCAN_LE != 0 && le_allow.is_some_and(|u| !slack.min_side_redundant(c_id, u));
    if ge || le {
        let nnz = matrix.row_len(c_id) as u64;
        charge_span!(
            ticks,
            PROP_ALPHA * nnz,
            "constraint_prop_forcing",
            items = nnz
        );
        for (j, a_j) in matrix.row(c_id) {
            if trail.is_fixed(j) {
                continue;
            }
            if ge {
                if a_j > 0 && lhs_max - a_j < residual {
                    buffers.forcings.push((j, true, false));
                } else if a_j < 0 && lhs_max + a_j < residual {
                    buffers.forcings.push((j, false, false));
                }
            }
            if le {
                if a_j > 0 && lhs_min + a_j > le_residual {
                    buffers.forcings.push((j, false, false));
                } else if a_j < 0 && lhs_min - a_j > le_residual {
                    buffers.forcings.push((j, true, false));
                }
            }
        }
    }

    // The knapsack step that follows reads the row without its slack's
    // bounds.
    Ok(PreparedPropagation {
        residual: ActiveScalar::from(base_residual),
        is_eq,
        two_sided: le_allow.is_some(),
    })
}
