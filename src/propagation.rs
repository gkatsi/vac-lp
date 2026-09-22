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
    /// y_c > rc_slack: the LP dual multiplier needs updating (σ = +1).
    LpDual,
    /// A group propagator found its row violated in combination with other
    /// rows (σ = +1). Conflict analysis seeds the row and asks the propagator
    /// for the rest ([`crate::propagator::PropagatorKind::explain`]).
    GroupExplained { rule: u8 },
}

impl ConflictKind {
    /// The sign σ used in conflict analysis: +1 for Undershoot/LpDual, −1 for Overshoot.
    pub fn overshoot(self) -> bool {
        matches!(self, ConflictKind::Overshoot)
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

/// Instances per linear row. Row `c`'s are adjacent: its bound consistency at
/// `ROW_PROPS · c`, its knapsack fixing after it.
pub const ROW_PROPS: usize = 2;
/// Queue level of bound consistency: the cheapest.
pub const BC_LEVEL: usize = 0;
/// Queue level of the group propagators.
pub const GROUP_LEVEL: usize = 1;
/// Queue level of knapsack fixing, which runs once bound consistency and the
/// groups are at their fixpoint.
pub const KNAPSACK_LEVEL: usize = 2;
/// Levels of a propagation queue.
pub const NUM_LEVELS: usize = 3;

/// The bound-consistency instance of row `c`.
#[inline]
pub fn bc_prop(c: ConstraintId) -> PropId {
    PropId(ROW_PROPS as u32 * c.0)
}

/// The knapsack-fixing instance of row `c`.
#[inline]
pub fn knapsack_prop(c: ConstraintId) -> PropId {
    PropId(ROW_PROPS as u32 * c.0 + 1)
}

/// The row of a linear-row instance, and whether it is the knapsack one.
#[inline]
pub fn row_prop(p: PropId) -> (ConstraintId, bool) {
    (
        ConstraintId(p.0 / ROW_PROPS as u32),
        p.0 % ROW_PROPS as u32 == 1,
    )
}

/// Schedule bound consistency on row `c`.
#[inline]
pub fn enqueue_bc(queue: &mut PropQueue, c: ConstraintId) {
    queue.enqueue(bc_prop(c), BC_LEVEL);
}

/// Schedule knapsack fixing on row `c`.
#[inline]
pub fn enqueue_knapsack(queue: &mut PropQueue, c: ConstraintId) {
    queue.enqueue(knapsack_prop(c), KNAPSACK_LEVEL);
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
        }
    }
}

impl PropagationBuffers {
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
}

struct PreparedPropagation {
    residual: ActiveScalar,
    is_eq: bool,
}

/// Whether an LP-dual conflict on a row is worth raising at threshold `theta`.
///
/// `y_c` is a price *per unit of coverage*, not a bound. Raising the row's
/// multiplier from `rc_slack` to `y_c` is an elementary projection of step
/// `y_c - rc_slack` on a row whose reduced right-hand side is `residual`, so
/// the bound it banks is the product of the two. Testing the price alone hides
/// every row whose price is sub-threshold and whose right-hand side is large:
/// `x_1 + ... + x_10 >= 9` with each `rc1(x_i) = theta/2` banks `4.5*theta` at a
/// price of `theta/2`, and stays invisible until theta has halved past the
/// price — the more the row is worth, the longer it waits.
///
/// The price test survives as a disjunct so nothing that fires today stops
/// firing. Rows with a non-positive right-hand side are excluded from the new
/// one: they are already satisfied, and conflict analysis derives `R <= 0`
/// from them and aborts.
fn lp_dual_conflict_active(
    y_c: ActiveScalar,
    rc_slack: ActiveScalar,
    residual: ActiveScalar,
    theta: Option<ActiveScalar>,
) -> bool {
    let Some(th) = theta else {
        return true;
    };
    if y_c > th {
        return true;
    }
    if residual <= ActiveScalar::zero() {
        return false;
    }
    y_c.checked_sub(rc_slack)
        .and_then(|step| step.checked_mul(residual))
        .is_some_and(|gain| gain >= th)
}

/// A sort-free test for a knapsack solve that cannot deduce anything.
///
/// The greedy fill takes items in ratio order, so if the free literals that
/// cost nothing already cover the row's reduced right-hand side it never
/// reaches a positively priced item, and every path out of the solver then
/// leaves `y_c <= rc_slack`.
/// The LP-dual conflict test `y_c > rc_slack` fails, and when `rc_slack` is
/// itself no larger than the threshold so does the forcing gate `y_c > theta`:
/// the gather, the sort and the scan are pure overhead.
///
/// Costs are read in the solver's transformed frame — a negative coefficient
/// becomes a positive weight carrying the complemented literal's cost and
/// raises the requirement by that weight. Equality rows are excluded by the
/// caller: they price slack as infinite, so `rc_slack` does not cap their dual.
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
/// zero price still pins literals, so the solve has to run. Equality rows are
/// excluded because `rc_slack` does not cap their dual.
fn knapsack_solve_is_skippable(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    is_eq: bool,
    watch: &mut Vec<u32>,
) -> bool {
    if !ctx.knapsack {
        return true;
    }
    if is_eq {
        return false;
    }
    let Some(th) = ctx.theta else {
        return false;
    };
    let rc_slack = ctx.rc.rc_slack(c_id);
    if rc_slack < ActiveScalar::zero() || rc_slack > th {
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
    // Equality rows price slack as infinite, so nothing caps their dual and the
    // dequeue side always solves them.
    if ctx.problem.matrix.is_equality(c_id) {
        return false;
    }
    let Some(th) = ctx.theta else {
        return false;
    };
    let rc_slack = ctx.rc.rc_slack(c_id);
    if rc_slack < ActiveScalar::zero() || rc_slack > th {
        return false;
    }
    // The requirement in the solver's transformed frame, in O(1):
    // `need = residual + Σ_{unfixed, a<0} |a_j| = residual − lhs_min`.
    let Some(need) = ctx
        .slack
        .residual(c_id)
        .checked_sub(ctx.slack.lhs_min(c_id))
    else {
        return false;
    };
    if need <= 0 {
        return true;
    }

    match watch.get(c_id.0 as usize) {
        Some(&cached) if cached != NO_WATCH => watch_covers(
            ctx.problem.matrix,
            c_id,
            cached as usize,
            ctx.rc,
            ctx.trail,
            need,
        ),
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
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    let prepared = match bound_consistency::<false>(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        buffers,
    ) {
        Ok(prepared) => prepared,
        Err(result) => return result,
    };

    if !knapsack_solve_is_skippable(c_id, ctx, prepared.is_eq, &mut buffers.knapsack_watch) {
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
        let y_c = solve_knapsack_with_buffers(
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
        let rc_slack_c = ctx.rc.rc_slack(c_id);
        let lp_active = ctx.theta.is_none_or(|th| y_c > th);
        if y_c > rc_slack_c
            && lp_dual_conflict_active(y_c, rc_slack_c, prepared.residual, ctx.theta)
        {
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

/// Propagate only the bound-consistency part of a constraint.
///
/// This runs steps 1 and 2 of propagation, but skips the LP reduced-cost
/// deductions and LP-dual conflict checks from step 3. The forcing scan runs
/// to the row's own fixpoint (`forcing_scan_fixpoint`), so one call yields
/// every bound-consistency inference the row supports — this is the complete
/// propagator the root BC closure is built with.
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
    };
    propagate_bounds_only_with_buffers(c_id, &mut ctx, &mut buffers, queue)
}

pub fn propagate_bounds_only_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    propagate_bounds_only_inner::<true>(c_id, ctx, buffers, queue)
}

fn propagate_bounds_only_inner<const WITHIN_ROW_FIXPOINT: bool>(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    if ctx.rc.blocked_constraint(c_id) {
        buffers.forcings.clear();
        return PropResult::Ok;
    }

    match bound_consistency::<WITHIN_ROW_FIXPOINT>(
        c_id,
        ctx.problem,
        ctx.trail,
        ctx.slack,
        ctx.ticks,
        buffers,
    ) {
        Ok(_) => {}
        Err(result) => return result,
    };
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

pub fn propagate_bounds_split_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
    // Entry-state scan (not the fixpoint): these forcings land on the working
    // trail as conflict-analysis reasons — see `forcing_scan_fixpoint`.
    let result = propagate_bounds_only_inner::<false>(c_id, ctx, buffers, queue);
    if ctx.knapsack
        && matches!(result, PropResult::Ok)
        && !knapsack_enqueue_is_pointless(c_id, ctx, &buffers.knapsack_watch)
    {
        enqueue_knapsack(queue, c_id);
    }
    result
}

pub fn propagate_knapsack_split_with_buffers(
    c_id: ConstraintId,
    ctx: &mut PropagationContext<'_>,
    buffers: &mut PropagationBuffers,
    queue: &mut PropQueue,
) -> PropResult {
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
        return PropResult::Ok;
    }

    // The driver (vac.rs) drains the BC level to empty before dequeuing any
    // knapsack item, so the whole problem is at a bound-consistency fixpoint
    // whenever this runs: `c_id` is already bound-consistent and its feasibility
    // test cannot fail here. We therefore skip the bound pass entirely and read
    // the incrementally-maintained residual directly (O(1)); only the knapsack
    // LP step (step 3) remains.
    let is_eq = ctx.problem.matrix.is_equality(c_id);
    if knapsack_solve_is_skippable(c_id, ctx, is_eq, &mut buffers.knapsack_watch) {
        buffers.forcings.clear();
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
    let y_c = solve_knapsack_with_buffers(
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
    let rc_slack_c = ctx.rc.rc_slack(c_id);
    let lp_active = ctx.theta.is_none_or(|th| y_c > th);
    if y_c > rc_slack_c && lp_dual_conflict_active(y_c, rc_slack_c, residual, ctx.theta) {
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
    matrix: &crate::sparse::ConstraintMatrix,
    slack: &crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
) -> Result<(), PropResult> {
    charge_span!(ticks, PROP_BETA, "constraint_prop");

    let residual = slack.residual(c_id);
    if slack.lhs_max(c_id) < residual {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Undershoot,
        });
    }
    if matrix.is_equality(c_id) && slack.lhs_min(c_id) > residual {
        return Err(PropResult::Conflict {
            constraint: c_id,
            kind: ConflictKind::Overshoot,
        });
    }
    Ok(())
}

/// Steps 1-2: feasibility test followed by the bound-consistency forcing scan.
///
/// Checks feasibility (`check_bound_feasibility`), then collects the variables
/// the row forces into `buffers.forcings` (tagged `false` = bound consistency,
/// as opposed to `true` = LP reduced cost from the knapsack step). The forcing
/// scan is skipped entirely when the slack proves no variable can be forced
/// (`lhs_max − max_abs ≥ residual` for inequalities), and only charged when it
/// actually runs. Returns the residual and `is_eq` for the caller's subsequent
/// knapsack step.
///
/// `WITHIN_ROW_FIXPOINT` selects the scan (see `forcing_scan_fixpoint` for why
/// both exist): `true` runs the row to its own forcing fixpoint and detects
/// cascade infeasibility — required for the root BC closure to be complete;
/// `false` runs the historical single entry-state pass — used wherever the
/// forcings become conflict-analysis reasons, since a cascade forcing has no
/// reason on the trail before the call. A const generic (not a runtime
/// flag) so the dominant `false` instantiation compiles to exactly the
/// pre-fixpoint hot path.
fn bound_consistency<const WITHIN_ROW_FIXPOINT: bool>(
    c_id: ConstraintId,
    problem: &Problem<'_>,
    trail: &Trail,
    slack: &crate::constraint_slack::ConstraintSlack,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
) -> Result<PreparedPropagation, PropResult> {
    let matrix = problem.matrix;
    let is_eq = matrix.is_equality(c_id);

    if buffers.debug_output {
        build_constraint_debug_str(c_id, problem, trail, buffers);
    }

    check_bound_feasibility(c_id, matrix, slack, ticks)?;

    let residual = slack.residual(c_id);
    let lhs_max = slack.lhs_max(c_id);
    let lhs_min = slack.lhs_min(c_id);

    // Collect forcings before applying (avoids borrow split on trail).
    buffers.forcings.clear();

    if !slack.forcing_scan_redundant(c_id, is_eq) {
        if WITHIN_ROW_FIXPOINT {
            forcing_scan_fixpoint(
                c_id,
                matrix,
                trail,
                ticks,
                buffers,
                is_eq,
                (residual, lhs_max, lhs_min),
            )?;
        } else {
            // Entry-state scan: every test reads the margins as they were when
            // the call started. On an equality this can miss a within-row
            // cascade (a min-side forcing enables a max-side one and vice
            // versa); the driver's knapsack step picks those up, and — unlike
            // the fixpoint scan — every forcing it makes follows from
            // literals fixed before the call, which is the reason that
            // conflict analysis resolves through.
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
                if a_j > 0 && lhs_max - a_j < residual {
                    buffers.forcings.push((j, true, false));
                } else if a_j < 0 && lhs_max + a_j < residual {
                    buffers.forcings.push((j, false, false));
                }
                if is_eq {
                    if a_j > 0 && lhs_min + a_j > residual {
                        buffers.forcings.push((j, false, false));
                    } else if a_j < 0 && lhs_min - a_j > residual {
                        buffers.forcings.push((j, true, false));
                    }
                }
            }
        }
    }

    Ok(PreparedPropagation {
        residual: ActiveScalar::from(residual),
        is_eq,
    })
}

/// The within-row forcing fixpoint: scan against local copies of the row
/// scalars, updated as each forcing is collected, so a single call produces
/// *all* of the row's bound-consistency inferences.
///
/// A max-side forcing leaves `lhs_max − residual` unchanged, so an inequality
/// cannot cascade and one pass is complete. On an equality each side's forcing
/// shrinks the *other* side's margin, so a variable examined earlier in the
/// pass may become forced by a later one: rescan until a pass collects nothing
/// new. Because the margins move, the cascade can also expose infeasibility
/// (or force one variable from both sides) mid-scan; both are detected here —
/// with the entry-state scan those conflicts were silently applied to the
/// trail and had to be rediscovered elsewhere (elementary projection), which
/// `--prooflog` cannot replay as a `rup` refutation.
///
/// Used for the root BC closure, whose literals conflict analysis folds as
/// crisp facts rather than resolving. It is not used where forcings become
/// conflict-analysis reasons. Every forcing of one call shares that call's
/// reason cutoff (the trail length when it started), and a cascade forcing
/// depends on a literal forced later in the same call. Resolution never
/// marks literals fixed after the cutoff, so it cannot use that premise, and
/// the reason no longer implies the forcing. Before conflict analysis was made
/// chronological, the same shape made it loop: fixture
/// `ca-alternating-reason-loop.lp`. Running each side of an equality as a
/// separate call would give each forcing its own cutoff.
#[allow(clippy::too_many_arguments)]
fn forcing_scan_fixpoint(
    c_id: ConstraintId,
    matrix: &crate::sparse::ConstraintMatrix,
    trail: &Trail,
    ticks: &mut TickCounter,
    buffers: &mut PropagationBuffers,
    is_eq: bool,
    (mut residual, mut lhs_max, mut lhs_min): (i64, i64, i64),
) -> Result<(), PropResult> {
    buffers.begin_forcing_generation();
    let nnz = matrix.row_len(c_id) as u64;
    loop {
        charge_span!(
            ticks,
            PROP_ALPHA * nnz,
            "constraint_prop_forcing",
            items = nnz
        );
        let pass_start = buffers.forcings.len();
        for (j, a_j) in matrix.row(c_id) {
            // The seen-set is consulted only once something was collected, so
            // the (dominant) no-forcing scan does not pay for hashing.
            if trail.is_fixed(j) || (!buffers.forcings.is_empty() && buffers.forcing(j).is_some()) {
                continue;
            }
            let force_max = if a_j > 0 {
                lhs_max - a_j < residual
            } else {
                lhs_max + a_j < residual
            };
            let force_min = is_eq
                && if a_j > 0 {
                    lhs_min + a_j > residual
                } else {
                    lhs_min - a_j > residual
                };
            let val = match (force_max, force_min) {
                (false, false) => continue,
                // Both sides force j, to opposite values: infeasible.
                (true, true) => {
                    return Err(PropResult::Conflict {
                        constraint: c_id,
                        kind: ConflictKind::Undershoot,
                    });
                }
                (true, false) => a_j > 0,
                (false, true) => a_j < 0,
            };
            buffers.forcings.push((j, val, false));
            buffers.record_forcing(j, val, false);
            if a_j > 0 {
                lhs_max -= a_j;
            } else {
                lhs_min -= a_j;
            }
            if val {
                residual -= a_j;
            }
            // A min-side forcing shrinks the max-side margin (and vice versa),
            // so the cascade itself can expose infeasibility.
            if lhs_max < residual {
                return Err(PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Undershoot,
                });
            }
            if is_eq && lhs_min > residual {
                return Err(PropResult::Conflict {
                    constraint: c_id,
                    kind: ConflictKind::Overshoot,
                });
            }
        }
        if !is_eq || buffers.forcings.len() == pass_start {
            return Ok(());
        }
    }
}
