//! EPT (Edge-Point Transition) step-size computation and application (§2.5).
//!
//! Given a direction from conflict analysis, computes the optimal step size k
//! and applies the EPT update to reduced costs.

use num_traits::{CheckedAdd, Signed, Zero};

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::Direction;
use crate::model::{ConstraintId, VarId};
use crate::rational::{Rational, checked_add_wide, checked_div_wide};
use crate::reduced_costs::{BoundUpdate, ReducedCosts};
use crate::scalar::{ActiveScalar, Scalar};
use crate::ticks::{
    TickCounter,
    costs::{
        EPT_ALPHA, EPT_BREAKPOINT_ALPHA, EPT_FLAT_END_ALPHA, EPT_PRECHECK_ALPHA, EPT_SWEEP_ALPHA,
    },
};

/// Lift a stored `ActiveScalar` dual value into exact `Rational` for the
/// step-size arithmetic (measurement-first port: the structural step sweep and
/// the precheck run in exact rationals; results are converted back to the
/// backend representation at the storage boundary via [`Scalar::from_rational`],
/// blocking when not representable). For the `Rational` backend this is the
/// identity; for `Dyadic` it is the exact dyadic→rational widening.
#[inline]
fn to_r(x: ActiveScalar) -> Rational {
    x.to_rational()
        .expect("active scalar value fits in Ratio<i64>")
}

/// Exact `a + b`, or `None` when the exact sum does not fit in `Ratio<i64>`.
///
/// Addition takes the lcm of the denominators, so a sum of two representable
/// values need not be representable — and `Ratio`'s `Add` panics rather than
/// reports it. The running slope accumulates one such sum per direction term,
/// which makes it the one place where an overflow is reached by accumulation
/// rather than by a single extreme operand. Hence the i128 fallback, which the
/// breakpoint divisions do without: a breakpoint too fine to represent means no
/// representable step is feasible anyway, whereas a slope sum that overflows
/// only in i64 costs an otherwise usable direction.
#[inline]
fn checked_ratio_add(a: Rational, b: Rational) -> Option<Rational> {
    CheckedAdd::checked_add(&a, &b).or_else(|| checked_add_wide(a, b))
}

/// The breakpoint sweep's running slope: native while its sums fit the
/// backend, exact `Ratio<i64>` (with the i128 fallback of
/// [`checked_ratio_add`]) from the first sum that does not. Once widened it stays
/// wide, so a direction is given up only where the `Ratio` sum fails too.
#[derive(Clone, Copy, Debug)]
enum Slope {
    Native(ActiveScalar),
    Wide(Rational),
}

impl Slope {
    /// The slope as an `f64`, for decisions that are checked exactly later.
    #[inline]
    fn approx(self) -> f64 {
        match self {
            Slope::Native(s) => s.to_f64(),
            Slope::Wide(s) => Scalar::to_f64(s),
        }
    }

    #[inline]
    fn add(self, x: ActiveScalar) -> Option<Self> {
        match self {
            Slope::Native(s) => match s.checked_add(x) {
                Some(sum) => Some(Slope::Native(sum)),
                None => checked_ratio_add(to_r(s), to_r(x)).map(Slope::Wide),
            },
            Slope::Wide(s) => checked_ratio_add(s, to_r(x)).map(Slope::Wide),
        }
    }

    /// The sum of two slopes.
    #[inline]
    fn plus(self, other: Slope) -> Option<Self> {
        match other {
            Slope::Native(x) => self.add(x),
            Slope::Wide(x) => {
                let s = match self {
                    Slope::Native(s) => to_r(s),
                    Slope::Wide(s) => s,
                };
                checked_ratio_add(s, x).map(Slope::Wide)
            }
        }
    }

    #[inline]
    fn is_positive(self) -> bool {
        match self {
            Slope::Native(s) => s > azero(),
            Slope::Wide(s) => s > rzero(),
        }
    }

    #[inline]
    fn is_zero(self) -> bool {
        match self {
            Slope::Native(s) => s == azero(),
            Slope::Wide(s) => s == rzero(),
        }
    }
}

/// Distance, in units in the last place, beyond which two approximate steps
/// decide their order (see [`sweep_breakpoints`]).
pub(crate) const BREAKPOINT_APPROX_ULPS: u64 = 16;

/// An `f64` as a `u64` that orders as the `f64` does (negative values reversed
/// below the positive ones), so that consecutive values differ by one.
#[inline]
pub(crate) fn f64_order_key(x: f64) -> u64 {
    let bits = x.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | 1 << 63
    }
}

type Breakpoint = (<ActiveScalar as Scalar>::Quotient, ActiveScalar);

/// A breakpoint as the sweep orders it: its approximate step's key, its
/// approximate slope delta, and its index.
type SweepEntry = (u64, f32, u32);

/// Where the breakpoint sweep ends: at a step, or with no improving step, or
/// with the slope still positive and nothing to bound the step.
#[derive(Debug, PartialEq, Clone, Copy)]
pub(crate) enum SweepEnd {
    Step(<ActiveScalar as Scalar>::Quotient),
    /// A flat optimum: the gain is the same at every step from `lo` to `hi`,
    /// and under [`StepRule::Interior`] the step goes to the midpoint. The
    /// sweep finds only `lo`; [`structural_step`] finds `hi`, and leaves it
    /// `None` when nothing bounds the interval, which is a step to `lo`.
    Flat(
        <ActiveScalar as Scalar>::Quotient,
        Option<<ActiveScalar as Scalar>::Quotient>,
    ),
    Discard,
    Infeasible,
    /// A slack whose reduced cost is zero bounds the step at zero.
    ZeroCap,
    /// Under [`StepRule::Random`]: the optimum (nearest the current dual),
    /// and the interval `[lo, hi]` a step is drawn from, from the first
    /// breakpoint to the far end of the optimum. Every step in it improves
    /// the bound, since the gain is concave.
    Range(
        <ActiveScalar as Scalar>::Quotient,
        <ActiveScalar as Scalar>::Quotient,
        <ActiveScalar as Scalar>::Quotient,
    ),
}

/// Below this many breakpoints the sweep sorts them; above it, it selects.
const SWEEP_SELECT_MIN: usize = 32;

/// Find the optimal step along a direction: the breakpoint at which the slope,
/// falling from `slope` by each breakpoint's delta in order of step, first stops
/// being positive, unless the hard cap comes first.
///
/// Comparing two steps exactly is a cross-multiplication, too costly to order
/// `n` breakpoints with. Each step's approximation, though, lies within about
/// `3·2^-53` of it relatively (`Scalar::quotient_approx`), which is at most
/// three units in the last place (`ulp`) of the approximation. So two
/// approximations more than [`BREAKPOINT_APPROX_ULPS`] apart (a margin that
/// also covers a step whose approximation straddles a binade) order their exact
/// steps the same way. The breakpoints are keyed by their approximations, as
/// integers.
///
/// The sweep does not need the breakpoints in order, only the one where it
/// stops, and the slope before a breakpoint depends on which breakpoints come
/// earlier, not on their order. So it finds the stop by weighted selection, as
/// the linear-time algorithm for the continuous knapsack does: split the
/// breakpoints at the median key, sum the deltas of the lower half, and keep the
/// half the stop lies on — the lower one if the slope runs out there or the hard
/// cap falls below the upper one, else the upper one, with the lower half's
/// deltas folded into the slope. Expected time is linear. It stops once few
/// breakpoints remain (see [`sweep_window`]).
///
/// The selection sums approximate deltas: an exact sum per half would cost as
/// many exact additions as there are breakpoints, where the sorted sweep needs
/// only those before the stop. The slope before the window is then summed
/// exactly, and if an approximate decision proves wrong — the exact slope has
/// already run out, or the window ends with the slope still positive — the sweep
/// sorts everything instead.
fn sweep_breakpoints(
    breakpoints: &[Breakpoint],
    order: &mut Vec<SweepEntry>,
    hard_cap: Option<<ActiveScalar as Scalar>::Quotient>,
    slope: Slope,
) -> SweepEnd {
    order.clear();
    order.extend(breakpoints.iter().enumerate().map(|(i, &(k, delta))| {
        (
            f64_order_key(ActiveScalar::quotient_approx(k)),
            delta.to_f64() as f32,
            i as u32,
        )
    }));
    let initial = slope;
    let cap_key = hard_cap.map(|cap| f64_order_key(ActiveScalar::quotient_approx(cap)));

    let (mut lo, mut hi) = (0, order.len());
    let mut approx_slope = slope.approx();
    // Whether the selection has set aside breakpoints because the cap's key is
    // below theirs.
    let mut cap_below_rest = false;
    while hi - lo > SWEEP_SELECT_MIN {
        let part = &mut order[lo..hi];
        let m = part.len() / 2;
        let (_, &mut (pivot, _, _), _) = part.select_nth_unstable_by_key(m, |e| e.0);
        let after = approx_slope + part[..=m].iter().map(|e| e.1 as f64).sum::<f64>();
        if cap_key.is_some_and(|c| c < pivot) {
            cap_below_rest = true;
            hi = lo + m + 1;
        } else if after <= 0.0 {
            hi = lo + m + 1;
        } else {
            approx_slope = after;
            lo += m + 1;
        }
    }

    // Selection decided on approximate keys, so the exact order can differ
    // from it across the window's edges: widen the window by every breakpoint,
    // on either side, whose key lies within the margin of one inside it, or of
    // the cap's when the cap belongs to the window. Outside that, the exact
    // order agrees with the keys.
    let n = order.len();
    let window = &order[lo..hi];
    let mut range = window
        .iter()
        .map(|e| e.0)
        .min()
        .zip(window.iter().map(|e| e.0).max());
    let cap_in_window = cap_key.filter(|&c| {
        cap_below_rest
            || range.is_some_and(|(_, high)| c <= high.saturating_add(BREAKPOINT_APPROX_ULPS))
    });
    if let Some(c) = cap_in_window {
        range = Some(range.map_or((c, c), |(low, high)| (low.min(c), high.max(c))));
    }
    if let Some((mut low, mut high)) = range {
        loop {
            let mut grew = false;
            let mut p = 0;
            while p < lo {
                if order[p].0.saturating_add(BREAKPOINT_APPROX_ULPS) >= low {
                    lo -= 1;
                    order.swap(p, lo);
                    low = low.min(order[lo].0);
                    grew = true;
                } else {
                    p += 1;
                }
            }
            let mut p = hi;
            while p < n {
                if order[p].0 <= high.saturating_add(BREAKPOINT_APPROX_ULPS) {
                    order.swap(p, hi);
                    high = high.max(order[hi].0);
                    hi += 1;
                    grew = true;
                }
                p += 1;
            }
            if !grew {
                break;
            }
        }
    }

    // Every breakpoint below the window comes before the stop, and the slope
    // falls at each, so it is positive before the window if it is positive
    // after them all.
    let before = order[..lo]
        .iter()
        .try_fold(slope, |s, &(_, _, i)| s.add(breakpoints[i as usize].1));
    let Some(slope) = before.filter(|s| s.is_positive()) else {
        return sweep_sorted(breakpoints, order, hard_cap, initial);
    };
    let window = &mut order[lo..hi];
    window.sort_unstable_by_key(|e| e.0);
    match sweep_window(breakpoints, window, hard_cap, slope) {
        Ok(end) => end,
        // Breakpoints left above the window are there because the selection
        // placed the stop inside it, or the cap below them.
        Err(_) if hi < n => match hard_cap.filter(|_| cap_in_window.is_some()) {
            Some(cap) => {
                crate::flat_probe::count(crate::flat_probe::VAC_CAP);
                SweepEnd::Step(cap)
            }
            None => sweep_sorted(breakpoints, order, hard_cap, initial),
        },
        Err(_) => sweep_tail(hard_cap),
    }
}

/// The breakpoint sweep over every breakpoint, sorted: the fallback when the
/// selection cannot sum a side's deltas.
fn sweep_sorted(
    breakpoints: &[Breakpoint],
    order: &mut [SweepEntry],
    hard_cap: Option<<ActiveScalar as Scalar>::Quotient>,
    slope: Slope,
) -> SweepEnd {
    order.sort_unstable_by_key(|e| e.0);
    match sweep_window(breakpoints, order, hard_cap, slope) {
        Ok(end) => end,
        Err(_) => sweep_tail(hard_cap),
    }
}

/// The probe's class of a sweep that stops at a breakpoint with `slope` past
/// it (not positive): a point, or a flat part, bounded by `later` or not.
fn flat_class(slope: Slope, later: bool) -> usize {
    use crate::flat_probe::*;
    match (slope.is_zero(), later) {
        (false, _) => VAC_POINT,
        (true, true) => VAC_FLAT_BOUNDED,
        (true, false) => VAC_FLAT_UNBOUNDED,
    }
}

/// Where the sweep ends when the slope is still positive after every
/// breakpoint: at the hard cap, if there is one.
fn sweep_tail(hard_cap: Option<<ActiveScalar as Scalar>::Quotient>) -> SweepEnd {
    let zero_q = azero()
        .quotient(<ActiveScalar as Scalar>::one())
        .expect("zero over one is a quotient");
    match hard_cap {
        Some(cap) if cap > zero_q => {
            crate::flat_probe::count(crate::flat_probe::VAC_CAP);
            SweepEnd::Step(cap)
        }
        _ => SweepEnd::Infeasible,
    }
}

/// The sweep proper, over breakpoints sorted by key: `Ok` where it ends, or
/// `Err` with the slope if it is still positive after the last of them.
///
/// The key order can differ from the exact one only within a *run*: a maximal
/// sequence whose neighbouring keys lie within the margin. The slope after a
/// run does not depend on the order of its deltas, so a run that leaves the
/// slope positive, with the hard cap not below any of its steps, is taken
/// whole; only the run in which the sweep stops is sorted exactly and swept one
/// breakpoint at a time. The result is the one an exact sort would give.
fn sweep_window(
    breakpoints: &[Breakpoint],
    order: &mut [SweepEntry],
    hard_cap: Option<<ActiveScalar as Scalar>::Quotient>,
    mut slope: Slope,
) -> Result<SweepEnd, Slope> {
    let zero_q = azero()
        .quotient(<ActiveScalar as Scalar>::one())
        .expect("zero over one is a quotient");
    let n_order = order.len();
    let mut start = 0;
    while start < n_order {
        let mut end = start + 1;
        while end < order.len()
            && order[end].0 <= order[end - 1].0.saturating_add(BREAKPOINT_APPROX_ULPS)
        {
            end += 1;
        }
        let run = &mut order[start..end];
        if run.len() > 1 {
            let cap_inside = hard_cap
                .is_some_and(|cap| run.iter().any(|&(_, _, i)| cap < breakpoints[i as usize].0));
            let after = if cap_inside {
                None
            } else {
                run.iter()
                    .try_fold(slope, |s, &(_, _, i)| s.add(breakpoints[i as usize].1))
            };
            if let Some(after) = after.filter(|s| s.is_positive()) {
                slope = after;
                start = end;
                continue;
            }
            run.sort_unstable_by(|&(_, _, i), &(_, _, j)| {
                breakpoints[i as usize].0.cmp(&breakpoints[j as usize].0)
            });
        }
        for (pos, &(_, _, i)) in run.iter().enumerate() {
            let (k_t, delta) = breakpoints[i as usize];
            // Hard cap takes priority over the next breakpoint.
            if let Some(cap) = hard_cap
                && cap < k_t
            {
                crate::flat_probe::count(crate::flat_probe::VAC_CAP);
                return Ok(SweepEnd::Step(cap));
            }
            // A slope that is not representable cannot be tested against zero,
            // so the sweep cannot say where the optimum lies. The slope was
            // positive up to this breakpoint, so stepping to it would still be
            // feasible and improving, but rather than carry a second partial
            // exit for a case with no known instance, give the direction up.
            let Some(next_slope) = slope.add(delta) else {
                return Ok(SweepEnd::Discard);
            };
            slope = next_slope;
            if !slope.is_positive() {
                if k_t <= zero_q {
                    return Ok(SweepEnd::Discard);
                }
                let later = pos + 1 < run.len() || end < n_order || hard_cap.is_some();
                crate::flat_probe::count(flat_class(slope, later));
                // Flat past `k_t` only if no breakpoint tied with it is still
                // to come: its delta, negative, would leave the slope below
                // zero. Ties are adjacent in the run, which is sorted exactly
                // when it holds more than one breakpoint.
                let tie_after = run
                    .get(pos + 1)
                    .is_some_and(|&(_, _, j)| breakpoints[j as usize].0 == k_t);
                if step_rule().flat_directions() && slope.is_zero() && !tie_after {
                    return Ok(SweepEnd::Flat(k_t, None));
                }
                return Ok(SweepEnd::Step(k_t));
            }
        }
        start = end;
    }
    Err(slope)
}

/// `Rational` zero, disambiguated from `Scalar::zero` (both traits are in scope
/// because `Scalar` is implemented for `Rational`).
#[inline]
fn rzero() -> Rational {
    <Rational as Zero>::zero()
}

/// `ActiveScalar` zero, disambiguated from `num_traits::Zero::zero` (the
/// `Rational` backend implements both traits).
#[inline]
fn azero() -> ActiveScalar {
    <ActiveScalar as Scalar>::zero()
}

/// The breakpoints of one structural step, and the order the sweep puts them in.
#[derive(Default)]
pub(crate) struct SweepBuffers {
    breakpoints: Vec<Breakpoint>,
    /// The sweep order of `breakpoints`: each one's approximate-step key and index.
    order: Vec<SweepEntry>,
}

#[derive(Default)]
pub struct EptBuffers {
    /// The direction whose step is being computed, gathered. The prechecks
    /// read it rather than the direction.
    vars: DirectionVars,
    sweep: SweepBuffers,
    var_updates: Vec<(VarId, ActiveScalar)>,
    unit_updates: Vec<(VarId, ActiveScalar)>,
    rounding_offenders: Vec<VarId>,
    slack_updates: Vec<(ConstraintId, ActiveScalar)>,
    eq_updates: Vec<(ConstraintId, ActiveScalar)>,
    overflow_constraints: Vec<ConstraintId>,
    capped_vars: Vec<VarId>,
    capped_constraints: Vec<ConstraintId>,
    /// The step whose updates the buffers hold, with its new bound, when the
    /// last precheck passed. Any precheck clears it first, so it names the step
    /// of the updates actually in the buffers; `apply_ept_with_buffers` writes
    /// them without a second pass when it is asked for that step.
    armed: Option<(Rational, BoundUpdate)>,
    /// Direction entries prechecked since the counter was last taken, for the
    /// caller to charge (see [`EptBuffers::take_prechecked`]).
    prechecked: u64,
}

impl EptBuffers {
    /// Direction entries prechecked since the last call, which the caller
    /// charges once the prechecks it ran are done.
    fn take_prechecked(&mut self) -> u64 {
        std::mem::take(&mut self.prechecked)
    }

    /// The gathered direction, for conflict analysis to hand over the one it
    /// selected (see [`step_size_from_structural`]).
    pub(crate) fn direction_vars_mut(&mut self) -> &mut DirectionVars {
        &mut self.vars
    }
}

/// The finest step precision the current bound leaves room for.
///
/// A step with denominator `2^p` leaves the bound on that grid, where a dyadic
/// value keeps a significand of `|δ_∅| · 2^p`. To keep that within
/// `i64::MAX / 4`, `p` is held to `61 − bitlen(|δ_∅|)`, less
/// [`BOUND_GROWTH_BITS`](crate::reduced_costs::BOUND_GROWTH_BITS) for the bound to grow into. Without it a bound near
/// `2^36` filled its significand at `p = 27`, and one near `2^22` at `p = 41`,
/// and every later step was rejected.
pub(crate) fn magnitude_ceiling(rc: &ReducedCosts) -> u32 {
    crate::reduced_costs::grid_bits(rc.delta_zero().abs_upper_f64())
}

/// The absolute exponent ceiling of the finest-step rule at the current bound:
/// [`refine_max_exp`], which rounds a non-dyadic step, or the
/// [`magnitude_ceiling`] if it is lower.
pub(crate) fn exp_ceiling(rc: &ReducedCosts) -> u32 {
    refine_max_exp()
        .min(MAX_REFINE_MAX_EXP)
        .min(magnitude_ceiling(rc))
}

/// Outcome of step-size computation.
#[derive(Debug)]
pub enum EptStepResult {
    /// Proceed with this positive step size.
    Step(Rational),
    /// The structural step is larger, but arithmetic headroom only permits a
    /// smaller step. `headroom_cap` is the arithmetic cap before any
    /// representability backoff; the caller should apply `applied_k`, retire
    /// the breakpoints crossed before `target_k`, and block the row(s) that
    /// imposed `headroom_cap`.
    HeadroomCappedStep {
        applied_k: Rational,
        headroom_cap: Rational,
        target_k: Rational,
    },
    /// Optimal k is 0 — direction provides no progress; caller should discard it.
    Discard,
    /// Slope stays positive after all breakpoints and no hard constraint bounds k
    /// — the LP is (primal) infeasible.
    Infeasible,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EptPrecheckResult {
    Ok { new_delta_zero: BoundUpdate },
    VariableOverflow,
    NonVariableOverflow,
}

/// A variable with a non-zero coefficient in a direction, with what every pass
/// over the direction reads about it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DirectionVar {
    j: VarId,
    c: ActiveScalar,
    /// The signed reduced cost; filled by the structural step (or by
    /// [`DirectionVars::fill_costs`]), not by the gather.
    s: ActiveScalar,
    fixed: Option<bool>,
}

/// A direction's variables with non-zero coefficients, gathered once into one
/// contiguous list, with its effective right-hand side.
///
/// The direction keeps its coefficients in dense arrays indexed by variable,
/// and so do the reduced costs and the crisp set: a pass over a direction of a
/// few thousand variables is a few thousand scattered loads per array. The
/// breakpoint build, and every precheck of a candidate step, used to make that
/// pass again. They read this list instead.
#[derive(Default)]
pub(crate) struct DirectionVars {
    vars: Vec<DirectionVar>,
    /// `R = dir.rhs − Σ_{j fixed} c_j·v_j`, or `None` if it overflows (the
    /// list is then incomplete, and nothing reads it).
    rhs: Option<ActiveScalar>,
    /// `R + Σ_{j free, c_j < 0} |c_j|`: how far the aggregation `Σ c_j x_j ≥ R`
    /// is from holding at every point of the box, and the slope of the gain
    /// just past `k = 0` before the breakpoints at zero. `None` if it overflows.
    margin: Option<ActiveScalar>,
    /// Whether `s` holds the reduced costs.
    costs: bool,
}

impl DirectionVars {
    /// Gather `dir`'s variables with non-zero coefficients, returning its
    /// effective right-hand side. Computed natively in the active backend (pure
    /// `+,−` — closed in `Dyadic`; on `Rational` these are the i128 `_wide`
    /// ops).
    pub(crate) fn gather(
        &mut self,
        dir: &Direction,
        rc_fixed_set: &[Option<bool>],
    ) -> Option<ActiveScalar> {
        self.vars.clear();
        self.costs = false;
        self.rhs = self.gather_inner(dir, rc_fixed_set);
        self.margin = self.rhs.and_then(|rhs| {
            self.vars
                .iter()
                .filter(|v| v.fixed.is_none() && v.c < azero())
                .try_fold(rhs, |m, v| m.checked_sub(v.c))
        });
        self.rhs
    }

    fn gather_inner(
        &mut self,
        dir: &Direction,
        rc_fixed_set: &[Option<bool>],
    ) -> Option<ActiveScalar> {
        let mut rhs = dir.rhs;
        for &j in dir.dirty_vars() {
            let c = dir.coeff(j);
            if c.is_zero() {
                continue;
            }
            let fixed = rc_fixed_set.get(j.0 as usize).copied().flatten();
            if fixed == Some(true) {
                rhs = rhs.checked_sub(c)?;
            }
            self.vars.push(DirectionVar {
                j,
                c,
                s: azero(),
                fixed,
            });
        }
        Some(rhs)
    }

    /// The gathered direction's box margin (see the field).
    pub(crate) fn margin(&self) -> Option<ActiveScalar> {
        self.margin
    }

    /// Read the reduced costs of the gathered variables.
    fn fill_costs(&mut self, rc: &ReducedCosts) {
        for v in &mut self.vars {
            v.s = rc.rc_signed(v.j);
        }
        self.costs = true;
    }

    /// Gather `dir` and read its reduced costs.
    fn gather_with_costs(
        &mut self,
        dir: &Direction,
        rc: &ReducedCosts,
        rc_fixed_set: &[Option<bool>],
    ) {
        self.gather(dir, rc_fixed_set);
        self.fill_costs(rc);
    }

    /// Whether the list is what a fresh gather of `dir` against `rc` gives.
    #[cfg(debug_assertions)]
    fn is_current(
        &self,
        dir: &Direction,
        rc: &ReducedCosts,
        rc_fixed_set: &[Option<bool>],
    ) -> bool {
        let mut fresh = DirectionVars::default();
        fresh.gather_with_costs(dir, rc, rc_fixed_set);
        fresh.rhs == self.rhs && fresh.vars == self.vars
    }
}

fn headroom_cap_for_linear(a: Rational, b: Rational, limit: Rational) -> Option<Rational> {
    if b == rzero() {
        return None;
    }
    let numer = if b > rzero() {
        checked_add_wide(limit, -a)?
    } else {
        checked_add_wide(limit, a)?
    };
    if numer <= rzero() {
        return Some(rzero());
    }
    checked_div_wide(numer, b.abs())
}

fn slack_eq_headroom_cap(dir: &Direction, rc: &ReducedCosts, limit: Rational) -> Option<Rational> {
    let mut cap: Option<Rational> = None;
    for &i in dir.dirty_slacks() {
        let d_i = to_r(dir.slack_coeff(i));
        if d_i == rzero() {
            continue;
        }
        if let Some(this_cap) = headroom_cap_for_linear(to_r(rc.rc_slack(i)), -d_i, limit) {
            cap = Some(match cap {
                None => this_cap,
                Some(prev) => prev.min(this_cap),
            });
        }
    }
    for &i in dir.dirty_eq_weights() {
        let w_i = to_r(dir.eq_weight(i));
        if w_i == rzero() {
            continue;
        }
        if let Some(this_cap) = headroom_cap_for_linear(to_r(rc.rc_slack(i)), w_i, limit) {
            cap = Some(match cap {
                None => this_cap,
                Some(prev) => prev.min(this_cap),
            });
        }
    }
    cap
}

/// Check a step along `dir`, whose variables `buffers.vars` holds gathered with
/// their reduced costs, leaving its updates in `buffers`.
fn precheck_ept_with_buffers(
    dir: &Direction,
    k: Rational,
    rc: &ReducedCosts,
    buffers: &mut EptBuffers,
) -> EptPrecheckResult {
    let zero = azero();
    let rc_limit = ActiveScalar::from(i64::MAX / 4);
    let neg_rc_limit = -rc_limit;

    debug_assert!(
        buffers.vars.costs,
        "precheck of a direction gathered without its reduced costs"
    );
    buffers.armed = None;
    buffers.prechecked += (buffers.vars.vars.len() + dir.dirty_slacks().len()) as u64;
    buffers.rounding_offenders.clear();
    buffers.overflow_constraints.clear();
    buffers.var_updates.clear();
    buffers.unit_updates.clear();
    buffers.slack_updates.clear();
    buffers.eq_updates.clear();

    // The step is computed in exact `Rational` by the sweep, then coarsened to a
    // value the backend can represent. Lift it into the backend once; from here
    // the whole precheck is native `ActiveScalar` arithmetic (no per-element
    // `Ratio` gcd, no `from_rational` round-trips). For the `Rational` backend
    // `from_rational` is the identity and `checked_*` are the `_wide` i128 ops,
    // so this is bit-identical to the previous lifted form. For `Dyadic` a
    // non-representable `k` (only a non-dyadic search probe could be one, and the
    // coarsened step and all search probes have power-of-two denominators, so it
    // does not arise in practice) is reported as a non-variable overflow,
    // prompting the caller to reduce the step.
    let step = k;
    let Some(k) = ActiveScalar::from_rational(k) else {
        return EptPrecheckResult::NonVariableOverflow;
    };

    let mut dz_increment = zero;

    for &DirectionVar {
        j,
        c: c_j,
        s,
        fixed,
    } in &buffers.vars.vars
    {
        let Some(k_cj) = k.checked_mul(c_j) else {
            buffers.rounding_offenders.push(j);
            continue;
        };

        if let Some(value) = fixed {
            let Some(raw_s) = s.checked_add(k_cj) else {
                buffers.rounding_offenders.push(j);
                continue;
            };
            let transfer = if value {
                if raw_s < zero { -raw_s } else { zero }
            } else if raw_s > zero {
                raw_s
            } else {
                zero
            };
            let new_s = if transfer == zero { raw_s } else { zero };
            // Public EPT tests and low-level callers may supply the crisp set
            // before explicitly materializing its rows. Such a row starts at
            // multiplier zero; `apply_ept_with_buffers` materializes it before
            // committing the prechecked update.
            let old_unit = rc.unit_multiplier(j).unwrap_or(zero);
            let Some(new_unit) = old_unit.checked_add(transfer) else {
                return EptPrecheckResult::NonVariableOverflow;
            };
            if new_s > rc_limit || new_s < neg_rc_limit || new_unit > rc_limit || new_unit < zero {
                buffers.rounding_offenders.push(j);
                continue;
            }
            buffers.var_updates.push((j, new_s));
            buffers.unit_updates.push((j, new_unit));
            continue;
        }

        let rc0 = if s > zero { s } else { zero };
        let rc1 = if s < zero { -s } else { zero };

        let Some(rc1_after) = rc1.checked_sub(k_cj) else {
            buffers.rounding_offenders.push(j);
            continue;
        };
        let shift = rc0.min(rc1_after);

        let Some(new_s) = s.checked_add(k_cj) else {
            buffers.rounding_offenders.push(j);
            continue;
        };

        if new_s > rc_limit || new_s < neg_rc_limit {
            buffers.rounding_offenders.push(j);
            continue;
        }

        let Some(new_dz) = dz_increment.checked_add(shift) else {
            return EptPrecheckResult::NonVariableOverflow;
        };
        dz_increment = new_dz;

        buffers.var_updates.push((j, new_s));
    }

    if !buffers.rounding_offenders.is_empty() {
        buffers.rounding_offenders.sort_unstable();
        buffers.rounding_offenders.dedup();
        return EptPrecheckResult::VariableOverflow;
    }

    let mut nonvariable_overflow = false;

    for &i in dir.dirty_slacks() {
        let d_i = dir.slack_coeff(i);
        if d_i == zero {
            continue;
        }
        let Some(k_di) = k.checked_mul(d_i) else {
            buffers.overflow_constraints.push(i);
            nonvariable_overflow = true;
            continue;
        };
        let Some(new_slack) = rc.rc_slack(i).checked_sub(k_di) else {
            buffers.overflow_constraints.push(i);
            nonvariable_overflow = true;
            continue;
        };
        buffers.slack_updates.push((i, new_slack));
    }

    for &i in dir.dirty_eq_weights() {
        let w_i = dir.eq_weight(i);
        if w_i == zero {
            continue;
        }
        let Some(k_wi) = k.checked_mul(w_i) else {
            buffers.overflow_constraints.push(i);
            nonvariable_overflow = true;
            continue;
        };
        let Some(new_eq) = rc.rc_slack(i).checked_add(k_wi) else {
            buffers.overflow_constraints.push(i);
            nonvariable_overflow = true;
            continue;
        };
        buffers.eq_updates.push((i, new_eq));
    }

    if nonvariable_overflow {
        buffers.overflow_constraints.sort_unstable();
        buffers.overflow_constraints.dedup();
        return EptPrecheckResult::NonVariableOverflow;
    }

    let Some(rhs) = buffers.vars.rhs else {
        return EptPrecheckResult::NonVariableOverflow;
    };

    if rhs != zero {
        let Some(k_rhs) = k.checked_mul(rhs) else {
            return EptPrecheckResult::NonVariableOverflow;
        };
        let Some(new_dz) = dz_increment.checked_add(k_rhs) else {
            return EptPrecheckResult::NonVariableOverflow;
        };
        dz_increment = new_dz;
    }

    let Some(new_delta_zero) = rc.bound_plus(dz_increment) else {
        return EptPrecheckResult::NonVariableOverflow;
    };
    if new_delta_zero.value() > rc_limit || new_delta_zero.value() < neg_rc_limit {
        return EptPrecheckResult::NonVariableOverflow;
    }

    buffers.armed = Some((step, new_delta_zero));
    EptPrecheckResult::Ok { new_delta_zero }
}

fn search_representable_step_with_same_denominator(
    dir: &Direction,
    upper_k: Rational,
    rc: &ReducedCosts,
    buffers: &mut EptBuffers,
) -> Option<Rational> {
    let numer = *upper_k.numer();
    let denom = *upper_k.denom();
    if numer <= 1 {
        return None;
    }

    let mut low = 0_i64;
    let mut high = numer;

    while low + 1 < high {
        // The upper midpoint, written so that `high = i64::MAX` cannot overflow.
        let mid = high - (high - low) / 2;
        let probe = Rational::new(mid, denom);
        match precheck_ept_with_buffers(dir, probe, rc, buffers) {
            EptPrecheckResult::Ok { .. } => low = mid,
            EptPrecheckResult::VariableOverflow | EptPrecheckResult::NonVariableOverflow => {
                high = mid - 1;
            }
        }
    }

    if high > low {
        let probe = Rational::new(high, denom);
        if matches!(
            precheck_ept_with_buffers(dir, probe, rc, buffers),
            EptPrecheckResult::Ok { .. }
        ) {
            low = high;
        }
    }

    if low > 0 {
        Some(Rational::new(low, denom))
    } else {
        None
    }
}

fn bump_magnitude(c: Rational, max_num: &mut i128, max_den: &mut i128) {
    if c != rzero() {
        *max_num = (*max_num).max(i128::from((*c.numer()).unsigned_abs()));
        *max_den = (*max_den).max(i128::from(*c.denom()));
    }
}

/// Analytic candidate for [`search_representable_step`]: round `upper_k` down to
/// the **coarsest** representable step — the largest `k ≤ upper_k` with the
/// smallest power-of-two denominator (an integer when `upper_k ≥ 1`).
///
/// `search_representable_step` runs only when applying the exact optimal step
/// overflows i64. The overflow is driven by the accumulated reduced costs already
/// carrying huge denominators, so the killing operation is the `dz_increment`
/// summation, not the coefficient products. Choosing a *small*-denominator step
/// keeps that arithmetic representable **and** lets us take a much larger step
/// than the old binary search, which fixated on denominators near `upper_k`'s
/// (already huge) one and kept settling for tiny steps. Small steps there are
/// what compounded the denominator explosion on the ub path; coarse steps break
/// the cycle (≈5× faster, tighter bound on problem.lp ub).
///
/// `max_den` bounds the loop so the chosen denominator can never make a
/// coefficient product non-representable; the caller still verifies the candidate
/// with `precheck` and falls back to the search if it fails.
fn analytic_representable_candidate(
    dir: &Direction,
    upper_k: Rational,
    rc_fixed_set: &[Option<bool>],
) -> Option<Rational> {
    let limit = i128::from(i64::MAX);
    let mut max_num: i128 = 1;
    let mut max_den: i128 = 1;
    for &j in dir.dirty_vars() {
        if rc_fixed_set.get(j.0 as usize).copied().flatten().is_some() {
            continue;
        }
        bump_magnitude(to_r(dir.coeff(j)), &mut max_num, &mut max_den);
    }
    for &i in dir.dirty_slacks() {
        bump_magnitude(to_r(dir.slack_coeff(i)), &mut max_num, &mut max_den);
    }
    for &i in dir.dirty_eq_weights() {
        bump_magnitude(to_r(dir.eq_weight(i)), &mut max_num, &mut max_den);
    }
    bump_magnitude(to_r(dir.rhs), &mut max_num, &mut max_den);

    // upper_k > 0 here, so its numerator is positive.
    let unum = i128::from(*upper_k.numer());
    let uden = i128::from(*upper_k.denom());

    // Largest denominator d = 2^b still allowed by representability: both
    // d·max_den ≤ LIMIT (k·coeff denoms fit) and (upper_k·d)·max_num ≤ LIMIT
    // (k·coeff numerators fit; upper_k·d ≤ unum·d/uden ⇒ d ≤ LIMIT·uden/(unum·max_num)).
    let d_cap = (limit / max_den).min(limit.saturating_mul(uden) / (unum.max(1) * max_num));
    if d_cap < 1 {
        return None;
    }
    // Smallest power-of-two denominator that yields a positive step (coarsest k).
    let mut d: i128 = 1;
    while d <= d_cap {
        let n = (unum * d) / uden; // = floor(upper_k · d)
        if n > 0 {
            return Some(Rational::new(
                i64::try_from(n).ok()?,
                i64::try_from(d).ok()?,
            ));
        }
        d <<= 1;
    }
    None
}

fn search_representable_step(
    dir: &Direction,
    upper_k: Rational,
    rc: &ReducedCosts,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) -> Option<Rational> {
    if upper_k <= rzero() {
        return None;
    }

    // Analytic coarse-step fast path: a single precheck instead of the
    // O(shifts · log) binary search, and a far larger step that avoids
    // compounding the denominator growth. Falls through to the search below when
    // it doesn't apply or the candidate fails the magnitude prechecks.
    if let Some(cand) = analytic_representable_candidate(dir, upper_k, rc_fixed_set)
        && matches!(
            precheck_ept_with_buffers(dir, cand, rc, buffers),
            EptPrecheckResult::Ok { .. }
        )
    {
        return Some(cand);
    }

    if let Some(k) = search_representable_step_with_same_denominator(dir, upper_k, rc, buffers) {
        return Some(k);
    }

    let base_num = i128::from(*upper_k.numer());
    let base_den = i128::from(*upper_k.denom());

    for shift in 1..=20 {
        let scale = 1_i128 << shift;
        let scaled_den = base_den * scale;
        let Ok(scaled_den_i64) = i64::try_from(scaled_den) else {
            break;
        };
        let scaled_num = base_num * scale;
        let high = scaled_num.min(i128::from(i64::MAX));
        if high <= 0 {
            continue;
        }

        let mut low = 0_i64;
        let mut high = i64::try_from(high).unwrap_or(i64::MAX);

        while low + 1 < high {
            // The upper midpoint, written so that `high = i64::MAX` cannot overflow.
            let mid = high - (high - low) / 2;
            let probe = Rational::new(mid, scaled_den_i64);
            match precheck_ept_with_buffers(dir, probe, rc, buffers) {
                EptPrecheckResult::Ok { .. } => low = mid,
                EptPrecheckResult::VariableOverflow | EptPrecheckResult::NonVariableOverflow => {
                    high = mid - 1;
                }
            }
        }

        if high > low {
            let probe = Rational::new(high, scaled_den_i64);
            if matches!(
                precheck_ept_with_buffers(dir, probe, rc, buffers),
                EptPrecheckResult::Ok { .. }
            ) {
                low = high;
            }
        }

        if low > 0 {
            return Some(Rational::new(low, scaled_den_i64));
        }
    }

    None
}

/// Default absolute exponent ceiling for the dyadic finest-step rule.
///
/// Aligned with the `rc_limit = i64::MAX/4` headroom convention: for a bound
/// value up to ~2^31, `value · 2^30 ≤ i64::MAX/4`, so dyadic accumulation can
/// never exhaust the i64 mantissa. af reaches the exact `Rational` bound and
/// trajectory at any E ≥ 25; problem.lp is naturally dyadic and E-insensitive.
pub const DEFAULT_REFINE_MAX_EXP: u32 = 30;

/// Hard upper limit on the exponent cap (a step denominator is `2^p` with
/// `p ≤ 62` to stay inside `i64`/`i128` shifts). Values above this are clamped.
pub const MAX_REFINE_MAX_EXP: u32 = 62;

/// Absolute exponent ceiling E for the dyadic finest-step rule. Process-global
/// tuning constant — `refine_step_toward` is a per-EPT-step hot path, so this is
/// a single relaxed atomic load with no per-call indirection. Change it through
/// [`set_refine_max_exp`] (native) or the `set_refine_max_exp` FFI free function.
static REFINE_MAX_EXP: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(DEFAULT_REFINE_MAX_EXP);

/// Set the absolute exponent ceiling E for the dyadic finest-step rule, clamped
/// to `[0, MAX_REFINE_MAX_EXP]`. Process-global; affects subsequent EPT steps on
/// every solver. No effect on the exact (`Rational`) backend, which always takes
/// the structural step. See [`DEFAULT_REFINE_MAX_EXP`] for the rationale behind
/// the default.
pub fn set_refine_max_exp(max_exp: u32) {
    REFINE_MAX_EXP.store(
        max_exp.min(MAX_REFINE_MAX_EXP),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Current absolute exponent ceiling E for the dyadic finest-step rule.
pub fn refine_max_exp() -> u32 {
    REFINE_MAX_EXP.load(std::sync::atomic::Ordering::Relaxed)
}

/// Where a step stops along a direction, or in a row's dual (F∅IC), when the
/// optimum is not the only candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StepRule {
    /// The optimum nearest the current dual: the near end of a flat optimum.
    /// The default (again, after `Interior` from c26a015c): docs/NOTEBOOK.md,
    /// "Near and watched clauses as the default".
    #[default]
    Near,
    /// The midpoint of a bounded flat optimum (the relative-interior rule of
    /// block-coordinate descent), else as `Near`.
    ///
    /// *Experimental*: `--step-rule interior`. Gains bound under
    /// `--cut-mode always` on some families at several times the ticks, and
    /// lets F∅IC creep on cluster-expansion MaxSAT instances: docs/NOTEBOOK.md,
    /// "Near and watched clauses as the default".
    Interior,
    /// `Interior` along directions only; rows in F∅IC take the `Near` step.
    ///
    /// *Experimental*. docs/NOTEBOOK.md, "Step rules: interior of a flat optimum,
    /// first breakpoint"; not adopted.
    InteriorDirections,
    /// `Interior` for rows in F∅IC only; directions take the `Near` step.
    ///
    /// *Experimental*, as `InteriorDirections`.
    InteriorRows,
    /// The first breakpoint along a direction, an improving step that need
    /// not be optimal. Rows in F∅IC take the `Near` step.
    ///
    /// *Experimental*. docs/NOTEBOOK.md, "Step rules: interior of a flat optimum,
    /// first breakpoint": worse; the cheaper step, not the better one.
    First,
    /// A random step between the first breakpoint along a direction and the
    /// far end of its optimum, weighted toward the far end (the largest of
    /// [`set_step_random`]'s `power` uniform draws). Rows in F∅IC take the
    /// `Interior` step.
    ///
    /// *Experimental* (`--step-random-power`). docs/NOTEBOOK.md, "Random step rule;
    /// step rules and perturbation on WCSP": retained as an option, off by
    /// default.
    Random,
    /// The far end of a bounded flat optimum, along a direction and for a
    /// row in F∅IC, else as `Near`: the largest step that attains the best
    /// gain.
    ///
    /// *Experimental*: `--step-rule far`, for the step-rule ablation.
    Far,
}

static STEP_RULE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Set the [`StepRule`]. Process-global, like [`set_refine_max_exp`]: it
/// affects subsequent steps on every solver.
pub fn set_step_rule(rule: StepRule) {
    let v = match rule {
        StepRule::Near => 0,
        StepRule::Interior => 1,
        StepRule::First => 2,
        StepRule::InteriorDirections => 3,
        StepRule::InteriorRows => 4,
        StepRule::Random => 5,
        StepRule::Far => 6,
    };
    STEP_RULE.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// The current [`StepRule`].
pub fn step_rule() -> StepRule {
    match STEP_RULE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => StepRule::Interior,
        2 => StepRule::First,
        3 => StepRule::InteriorDirections,
        4 => StepRule::InteriorRows,
        5 => StepRule::Random,
        6 => StepRule::Far,
        _ => StepRule::Near,
    }
}

impl StepRule {
    /// Whether a flat optimum along a direction is stepped to its midpoint.
    pub fn interior_directions(self) -> bool {
        matches!(self, StepRule::Interior | StepRule::InteriorDirections)
    }

    /// Whether the sweep along a direction looks for the far end of a flat
    /// optimum: to step to its midpoint or to the far end itself.
    pub fn flat_directions(self) -> bool {
        self.interior_directions() || self == StepRule::Far
    }

    /// Whether a flat optimum of a row's dual is stepped to its far end.
    pub fn far_rows(self) -> bool {
        self == StepRule::Far
    }

    /// Whether a flat optimum of a row's dual is stepped to its midpoint.
    pub fn interior_rows(self) -> bool {
        matches!(
            self,
            StepRule::Interior | StepRule::InteriorRows | StepRule::Random
        )
    }
}

static STEP_RNG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static STEP_RANDOM_POWER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

/// Seed the draws of [`StepRule::Random`], and set how strongly they lean
/// toward the far end: a draw is the largest of `power` uniform ones, with
/// density proportional to `t^(power-1)` on `[0, 1]`. Process-global, like
/// [`set_step_rule`]; a run is deterministic for a given seed.
pub fn set_step_random(seed: u64, power: u32) {
    use std::sync::atomic::Ordering::Relaxed;
    STEP_RNG.store(seed, Relaxed);
    STEP_RANDOM_POWER.store(power.max(1), Relaxed);
}

/// The denominator of a [`step_draw`].
const STEP_DRAW_DEN: i64 = 256;

/// A draw `t` in `0..=STEP_DRAW_DEN` for [`StepRule::Random`] (splitmix64).
fn step_draw() -> i64 {
    use std::sync::atomic::Ordering::Relaxed;
    let power = STEP_RANDOM_POWER.load(Relaxed);
    (0..power)
        .map(|_| {
            let mut z = STEP_RNG
                .fetch_add(0x9e37_79b9_7f4a_7c15, Relaxed)
                .wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            (z % (STEP_DRAW_DEN as u64 + 1)) as i64
        })
        .max()
        .unwrap_or(STEP_DRAW_DEN)
}

/// Grow a known-good coarse step `lo` toward the exact structural optimum
/// `exact_upper`, returning the *finest* backend-representable step that still
/// prechecks `Ok` (the dyadic finest-step rule).
///
/// `lo` must precheck `Ok` and satisfy `0 < lo ≤ exact_upper`. On the exact
/// (`Rational`) backend `exact_upper` is itself representable and, in the
/// non-headroom case this is called from, equals `lo`, so this returns it with
/// no extra precheck — bit-identical to the previous coarsest-only rule (which
/// on `Rational` already took the exact step).
///
/// On the dyadic backend, where `exact_upper` may have an odd-factor
/// denominator, the previous rule applied the *coarsest* dyadic step
/// (`coarsen_step_toward_zero`), discarding most of the step size and forcing
/// many extra EPT iterations on non-dyadic instances. Here we instead take the
/// exact step when it happens to be representable, otherwise binary-search
/// power-of-two-denominator candidates `floor(exact_upper·2^p)/2^p` for the
/// largest precision `p` whose precheck still succeeds. Representation cost grows
/// monotonically with `p` (the candidate's odd base widens by ~1 bit per `p`),
/// so the precheck flips `Ok → overflow` at a single threshold and the binary
/// search is sound. Any step `≤ exact_upper` is valid (`δ_∅ ≤ LP_opt` holds — we
/// move no further than the structural optimum), so a finer step only tightens
/// the per-iteration progress.
/// `floor(exact · 2^p) / 2^p`, or `None` if the numerator escapes i64.
fn round_pow2(exact: Rational, p: u32) -> Option<Rational> {
    let d = 1i128 << p;
    let q = (i128::from(*exact.numer()) * d) / i128::from(*exact.denom());
    Some(Rational::new(
        i64::try_from(q).ok()?,
        i64::try_from(d).ok()?,
    ))
}

/// The coarsest precision at which [`round_pow2`] gives a positive step.
fn coarsest_positive_precision(exact: Rational) -> u32 {
    let zero = rzero();
    let mut p = 0u32;
    while p < 62 && round_pow2(exact, p).is_none_or(|c| c <= zero) {
        p += 1;
    }
    p
}

/// The first candidate [`refine_step_toward`] prechecks: the exact step when
/// the backend represents it, else the step at the exponent ceiling. `None`
/// when nothing finer than `lo` would be tried. Almost every step takes this
/// candidate, so the step-size computation prechecks it before `lo`, which
/// saves a pass when it fits: a finer step that fits implies the coarser one
/// does (precheck success is monotone in the step).
pub(crate) fn finest_step_candidate(
    lo: Rational,
    exact_upper: Rational,
    max_exp: u32,
    magnitude: u32,
) -> Option<Rational> {
    if exact_step_allowed(lo, exact_upper, magnitude) {
        return (exact_upper != lo).then_some(exact_upper);
    }
    let p_lo = coarsest_positive_precision(exact_upper);
    let high_p = p_lo.max(max_exp);
    if p_lo < high_p {
        round_pow2(exact_upper, high_p).filter(|c| *c > rzero())
    } else {
        None
    }
}

/// Whether the exact step is taken as it is: the backend represents it, and
/// its denominator is within the [`magnitude_ceiling`] `max_exp`, unless it is
/// the coarse step `lo` itself (always so on `Rational`). A dyadic exact step
/// finer than that is rounded like a non-dyadic one, or it would fill the
/// bound's significand. It is not held to [`refine_max_exp`]: an exact step is
/// often the one that closes the bound onto an integer.
fn exact_step_allowed(lo: Rational, exact_upper: Rational, max_exp: u32) -> bool {
    ActiveScalar::from_rational(exact_upper).is_some()
        && (exact_upper == lo || *exact_upper.denom() <= 1i64 << max_exp.min(62))
}

/// `first_failed` says the caller already prechecked
/// [`finest_step_candidate`] and it failed, so it is not tried again.
fn refine_step_toward(
    dir: &Direction,
    lo: Rational,
    exact_upper: Rational,
    first_failed: bool,
    rc: &ReducedCosts,
    buffers: &mut EptBuffers,
) -> Rational {
    let zero = rzero();
    // Whether the first candidate of the search below is still to be tried.
    let mut try_ceiling = true;
    let max_exp: u32 = exp_ceiling(rc);

    // Exact step already representable in the active backend.
    if exact_step_allowed(lo, exact_upper, magnitude_ceiling(rc)) {
        if exact_upper == lo {
            // `Rational` backend (and the dyadic case where the coarsest step
            // already equals the exact one): nothing finer exists. Returning
            // here keeps `Rational` bit-identical and adds no extra precheck.
            return exact_upper;
        }
        // Dyadic-representable optimum coarser than `exact_upper`: take it
        // outright if it still prechecks, else fall back to the search below.
        if !first_failed
            && matches!(
                precheck_ept_with_buffers(dir, exact_upper, rc, buffers),
                EptPrecheckResult::Ok { .. }
            )
        {
            return exact_upper;
        }
    } else if first_failed {
        try_ceiling = false;
    }

    let round_pow2 = |p: u32| round_pow2(exact_upper, p);

    // Coarsest precision yielding a positive step (the precision of `lo`).
    let p_lo = coarsest_positive_precision(exact_upper);

    // Finest-then-back-off: take the finest step, but never below an *absolute*
    // exponent ceiling. Because dyadic denominators don't compound (sum has
    // denominator 2^max, not 2^sum), capping every step's denominator at 2^E
    // bounds *all* dyadic state (delta_zero, rc, rc_slack) at base ≤ value·2^E,
    // keeping it inside the i64 mantissa. Without the cap, fine steps run the
    // exponent up to ~60 and exhaust the mantissa (af → 8.0). The cap is the
    // back-off; the value E trades step fineness against headroom. The ceiling
    // is `set_refine_max_exp` (default `DEFAULT_REFINE_MAX_EXP`); see there for
    // why 30. One relaxed atomic load per call (this is a per-EPT-step hot path).
    // A large bound lowers it further (`exp_ceiling`).

    // Largest precision in `[p_lo, ceiling]` whose candidate still prechecks
    // `Ok`. The ceiling is the absolute cap, but never below `p_lo` (a tiny
    // target may need denominator > 2^E just to be positive — then the coarsest
    // step is the only option and the cap cannot be honoured).
    let mut fits = |p: u32| {
        round_pow2(p).is_some_and(|cand| {
            cand > zero
                && matches!(
                    precheck_ept_with_buffers(dir, cand, rc, buffers),
                    EptPrecheckResult::Ok { .. }
                )
        })
    };
    let mut low_p = p_lo; // known good (≈ `lo`)
    let mut high_p = p_lo.max(max_exp);
    // The ceiling almost always fits (every step on the CELAR instances did), and
    // by monotonicity the search would then return it anyway: try it first, so
    // the common case costs one precheck rather than one per halving.
    if low_p < high_p {
        if try_ceiling && fits(high_p) {
            low_p = high_p;
        } else {
            high_p -= 1;
        }
    }
    while low_p < high_p {
        let mid = low_p + (high_p - low_p).div_ceil(2);
        if fits(mid) {
            low_p = mid;
        } else {
            high_p = mid - 1;
        }
    }
    round_pow2(low_p).filter(|c| *c > zero).unwrap_or(lo)
}

/// Compute the optimal EPT step size along `dir`.
///
/// Performs the piecewise-linear sweep:
/// 1. Hard constraints from `d_i > 0` inequality slacks (k ≤ rc_slack[i] / d_i).
/// 2. Breakpoints from direction variables (positive-coeff breakpoints at rc1/c_j,
///    negative-coeff breakpoints at rc0/|c_j|).
pub fn compute_step_size(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
) -> EptStepResult {
    let mut buffers = EptBuffers::default();
    compute_step_size_with_buffers(dir, rc, ticks, rc_fixed_set, &mut buffers)
}

/// A positive step as a `Ratio<i64>`: the quotient itself when it fits, and
/// otherwise a dyadic just below it. The gain along a direction is concave and
/// rises up to the step the sweep chose, and every cap bounds the step from
/// above, so a smaller positive step still gains and stays feasible (the step
/// is rounded down to a dyadic later in any case). `None` when the quotient is
/// not positive or nothing below it can be formed.
fn step_below(k: <ActiveScalar as Scalar>::Quotient) -> Option<Rational> {
    if let Some(r) = ActiveScalar::quotient_to_rational(k) {
        return Some(r);
    }
    // `quotient_approx` is within 3·2^-53 of the quotient, relatively: one
    // part in 10^15 below it is below the quotient.
    let x = ActiveScalar::quotient_approx(k) * (1.0 - 1e-15);
    if x.is_nan() || x <= 0.0 || x >= (1u64 << 62) as f64 {
        return None;
    }
    // The finest power-of-two grid on which the numerator fits in 62 bits.
    let p = (62 - x.log2().ceil().max(0.0) as i32).clamp(0, 62);
    let num = (x * (1u64 << p) as f64).floor() as i64;
    (num > 0).then(|| Rational::new(num, 1i64 << p))
}

pub fn compute_step_size_with_buffers(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) -> EptStepResult {
    buffers.vars.gather(dir, rc_fixed_set);
    let end = structural_step(dir, rc, ticks, &mut buffers.vars, &mut buffers.sweep);
    step_size_from_structural(dir, rc, ticks, rc_fixed_set, buffers, end)
}

/// The structural step along a direction: the step that maximizes the gain
/// with every reduced cost kept non-negative, before it is made representable
/// and checked against the arithmetic (see [`step_size_from_structural`]).
///
/// Conflict analysis computes it for each candidate direction it scores, and
/// hands the winner's to the step computation rather than have it computed
/// twice.
///
/// `vars` is `dir` gathered; the build reads each variable's reduced cost into
/// it, for the prechecks to come.
pub(crate) fn structural_step(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    vars: &mut DirectionVars,
    sweep: &mut SweepBuffers,
) -> SweepEnd {
    crate::trace_scope!("ept_structural_step");

    // ── Step 1: Compute hard_cap from d_i > 0 slacks ──────────────────────

    // Steps are exact quotients of backend values, compared by value and
    // divided only for the step the sweep chooses (`Scalar::Quotient`).
    let mut hard_cap: Option<<ActiveScalar as Scalar>::Quotient> = None;
    for &i in dir.dirty_slacks() {
        let d_i = dir.slack_coeff(i);
        if d_i > azero() {
            // A cap that cannot be formed cannot bound `k`, and a step taken
            // past an unknown cap would drive the slack negative. Give the
            // direction up instead.
            let Some(cap) = rc.rc_slack(i).quotient(d_i) else {
                return SweepEnd::Discard;
            };
            hard_cap = Some(match hard_cap {
                None => cap,
                Some(prev) => prev.min(cap),
            });
        }
    }

    // ── Step 2: Zero hard_cap is a solver bug ────────────────────────────

    if hard_cap.is_some_and(|cap| ActiveScalar::quotient_signum(cap) == 0) {
        return SweepEnd::ZeroCap;
    }

    // ── Step 3: Collect breakpoints and compute initial slope ─────────────

    let n_nonzero = vars.vars.len() as u64;
    debug_assert_eq!(vars.vars.len(), dir.nonzero_vars());

    let Some(rhs) = vars.rhs else {
        return SweepEnd::Discard;
    };

    // Charged past the discard arm, which returns before a single breakpoint
    // is collected. The sweep, which runs only past the first breakpoint, is
    // charged apart.
    charge_span!(
        ticks,
        EPT_BREAKPOINT_ALPHA * n_nonzero,
        "ept_breakpoints",
        items = n_nonzero
    );
    sweep.breakpoints.clear();
    // The slope just past k = 0: effective R, plus |c_j| for every c_j < 0,
    // less the deltas of the breakpoints at zero.
    let mut slope = Slope::Native(rhs);
    // The first positive breakpoint, and the sum of the deltas of every
    // breakpoint at the same step.
    let mut first: Option<(<ActiveScalar as Scalar>::Quotient, Slope)> = None;

    for v in &mut vars.vars {
        let s = rc.rc_signed(v.j);
        v.s = s;
        // RC-fixed: infinite reduced cost in the forbidden direction → no breakpoint.
        if v.fixed.is_some() {
            continue;
        }
        let c_j = v.c;
        // Every breakpoint carries a slope delta, so one that cannot be formed
        // cannot simply be left out: the sweep would then believe the slope
        // stays favourable past the point where this variable's reduced cost
        // runs out, and overshoot into negative reduced costs. Give the
        // direction up instead. (Only the `Rational` backend, which divides
        // here, can fail.)
        // Negation is checked: on the `Rational` backend a numerator of
        // `i64::MIN` has no negative (a dyadic's odd base always does).
        let (budget, abs_c) = if c_j > azero() {
            // Breakpoint where rc1(j) is exhausted.
            let budget = if s < azero() {
                let Some(b) = azero().checked_sub(s) else {
                    return SweepEnd::Discard;
                };
                b
            } else {
                azero()
            };
            (budget, c_j)
        } else {
            // c_j < 0: gain |c_j| per unit of k until rc0(j) is exhausted.
            let Some(abs_c) = azero().checked_sub(c_j) else {
                return SweepEnd::Discard;
            };
            let Some(next_slope) = slope.add(abs_c) else {
                return SweepEnd::Discard;
            };
            slope = next_slope;
            (if s > azero() { s } else { azero() }, abs_c)
        };
        let delta = -abs_c;
        if budget == azero() {
            let Some(next_slope) = slope.add(delta) else {
                return SweepEnd::Discard;
            };
            slope = next_slope;
            continue;
        }
        let Some(k_val) = budget.quotient(abs_c) else {
            return SweepEnd::Discard;
        };
        sweep.breakpoints.push((k_val, delta));
        first = match first {
            Some((k, _)) if k_val > k => first,
            Some((k, tie)) if k_val == k => match tie.add(delta) {
                Some(tie) => Some((k, tie)),
                None => return SweepEnd::Discard,
            },
            _ => Some((k_val, Slope::Native(delta))),
        };
    }
    vars.costs = true;

    // Every breakpoint delta is negative, so the gain function is concave and
    // its slope only ever falls: the optimum is the last breakpoint at which
    // the slope is still positive. A direction whose slope is not positive
    // just past k = 0 has its optimum *at* k = 0: every positive step lowers
    // δ_∅, which an aggregate rhs below zero is enough to cause on its own.
    // Give the direction up, the same answer `apply_constraint_ept` gives a
    // projection whose net increment comes out negative.
    if !slope.is_positive() {
        return SweepEnd::Discard;
    }

    crate::debug_eprintln!(
        "[STEP] rhs={} slope_past_zero={:?} breakpoints={}",
        rhs,
        slope,
        sweep.breakpoints.len(),
    );

    // ── Step 4: Sweep ─────────────────────────────────────────────────────

    // The slope stays positive up to the first breakpoint, so the step is at
    // least there, unless the hard cap comes first. It is often exactly there
    // (always, for a direction whose right-hand side is a single unit of a
    // coefficient that divides the others), and then no sweep is needed.
    // Otherwise only the breakpoints past the first can decide it.
    let Some((first, tie)) = first else {
        return sweep_tail(hard_cap);
    };
    if let Some(cap) = hard_cap
        && cap < first
    {
        crate::flat_probe::count(crate::flat_probe::VAC_CAP);
        return SweepEnd::Step(cap);
    }
    let rule = step_rule();
    // The first breakpoint is where some reduced cost first reaches zero: an
    // improving step, not in general the best one along the direction.
    if rule == StepRule::First {
        return SweepEnd::Step(first);
    }
    let Some(slope) = slope.plus(tie) else {
        return SweepEnd::Discard;
    };
    if !slope.is_positive() {
        let later = hard_cap.is_some() || sweep.breakpoints.iter().any(|&(k, _)| k > first);
        crate::flat_probe::count(flat_class(slope, later));
        if (rule.flat_directions() || rule == StepRule::Random) && slope.is_zero() {
            let end = flat_end(first, &sweep.breakpoints, hard_cap, ticks);
            return if rule == StepRule::Random {
                random_range(first, end)
            } else {
                end
            };
        }
        return SweepEnd::Step(first);
    }
    sweep.breakpoints.retain(|&(k, _)| k > first);
    crate::trace_scope!("ept_sweep");
    let n_sweep = sweep.breakpoints.len() as u64;
    charge_span!(
        ticks,
        EPT_SWEEP_ALPHA * n_sweep,
        "ept_sweep",
        items = n_sweep
    );
    let end = match sweep_breakpoints(&sweep.breakpoints, &mut sweep.order, hard_cap, slope) {
        SweepEnd::Flat(lo, None) => flat_end(lo, &sweep.breakpoints, hard_cap, ticks),
        end => end,
    };
    if rule == StepRule::Random {
        random_range(first, end)
    } else {
        end
    }
}

/// The interval [`StepRule::Random`] draws from: from the first breakpoint
/// `first` to the far end of the optimum `end`.
fn random_range(first: <ActiveScalar as Scalar>::Quotient, end: SweepEnd) -> SweepEnd {
    let (opt, hi) = match end {
        SweepEnd::Step(k) | SweepEnd::Flat(k, None) => (k, k),
        SweepEnd::Flat(lo, Some(hi)) => (lo, hi),
        end => return end,
    };
    if hi > first {
        SweepEnd::Range(opt, first, hi)
    } else {
        SweepEnd::Step(opt)
    }
}

/// The flat optimum that starts at `lo`: it ends at the next breakpoint past
/// `lo`, or at the hard cap if that comes first, and is unbounded (a step to
/// `lo`) if neither exists. The sweep stops at `lo` without reading what lies
/// beyond it, so this is one more pass over the breakpoints.
fn flat_end(
    lo: <ActiveScalar as Scalar>::Quotient,
    breakpoints: &[Breakpoint],
    hard_cap: Option<<ActiveScalar as Scalar>::Quotient>,
    ticks: &mut TickCounter,
) -> SweepEnd {
    crate::trace_scope!("ept_flat_end");
    let n = breakpoints.len() as u64;
    charge_span!(ticks, EPT_FLAT_END_ALPHA * n, "ept_flat_end", items = n);
    let next = breakpoints
        .iter()
        .map(|&(k, _)| k)
        .filter(|&k| k > lo)
        .min();
    let hi = match (next, hard_cap) {
        (Some(k), Some(cap)) => Some(k.min(cap)),
        (k, cap) => k.or(cap),
    };
    match hi {
        Some(hi) if hi > lo => SweepEnd::Flat(lo, Some(hi)),
        _ => SweepEnd::Step(lo),
    }
}

/// The step to apply along a direction whose structural step is `end`: made
/// representable, bounded by arithmetic headroom, and prechecked.
pub(crate) fn step_size_from_structural(
    dir: &Direction,
    rc: &ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
    end: SweepEnd,
) -> EptStepResult {
    crate::trace_scope!("ept_step_size");
    // The prechecks read the gathered direction, which the structural step
    // completed if it reached a step.
    #[cfg(debug_assertions)]
    if matches!(end, SweepEnd::Step(_)) {
        debug_assert!(buffers.vars.is_current(dir, rc, rc_fixed_set));
    }
    buffers.prechecked = 0;
    let result = representable_step(dir, rc, rc_fixed_set, buffers, end);
    // Charged after the fact: how many prechecks run (one, or a search of
    // several) is known only once they have.
    let prechecked = buffers.take_prechecked();
    charge_span!(
        ticks,
        EPT_PRECHECK_ALPHA * prechecked,
        "ept_precheck",
        items = prechecked
    );
    result
}

fn representable_step(
    dir: &Direction,
    rc: &ReducedCosts,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
    end: SweepEnd,
) -> EptStepResult {
    let zero = rzero();
    let rc_limit = Rational::from(i64::MAX / 4);
    let structural_result = match end {
        // A zero hard cap is a solver bug on the direction the analysis chose.
        SweepEnd::ZeroCap => {
            let offenders: Vec<_> = dir
                .dirty_slacks()
                .iter()
                .filter(|&&i| dir.slack_coeff(i) > azero() && rc.rc_slack(i).is_zero())
                .map(|&i| format!("C{}:d={}", i.0, dir.slack_coeff(i)))
                .collect();
            panic!(
                "compute_step_size: slack bottleneck forces k=0 (bug): {}",
                offenders.join(", ")
            );
        }
        SweepEnd::Step(k) | SweepEnd::Flat(k, None) => match step_below(k) {
            Some(k) => EptStepResult::Step(k),
            None => EptStepResult::Discard,
        },
        // Under `Far`, the far end, or the low end when it cannot be formed.
        SweepEnd::Flat(lo, Some(hi)) if step_rule() == StepRule::Far => {
            match step_below(hi).or_else(|| step_below(lo)) {
                Some(k) => EptStepResult::Step(k),
                None => EptStepResult::Discard,
            }
        }
        // The midpoint, or the low end when it cannot be formed: every point
        // of the interval attains the same gain.
        SweepEnd::Flat(lo, Some(hi)) => match step_below(lo) {
            Some(lo) => {
                let mid = ActiveScalar::quotient_to_rational(hi)
                    .and_then(|hi| num_traits::CheckedAdd::checked_add(&lo, &hi))
                    .and_then(|sum| num_traits::CheckedDiv::checked_div(&sum, &Rational::from(2)));
                EptStepResult::Step(mid.unwrap_or(lo))
            }
            None => EptStepResult::Discard,
        },
        // A drawn point of the interval, or the optimum when it cannot be
        // formed.
        SweepEnd::Range(opt, lo, hi) => {
            let t = Rational::new(step_draw(), STEP_DRAW_DEN);
            let point = ActiveScalar::quotient_to_rational(lo).and_then(|lo| {
                let hi = ActiveScalar::quotient_to_rational(hi)?;
                let span = num_traits::CheckedSub::checked_sub(&hi, &lo)?;
                let off = num_traits::CheckedMul::checked_mul(&span, &t)?;
                num_traits::CheckedAdd::checked_add(&lo, &off)
            });
            match point.or_else(|| step_below(opt)) {
                Some(k) => EptStepResult::Step(k),
                None => EptStepResult::Discard,
            }
        }
        SweepEnd::Discard => EptStepResult::Discard,
        SweepEnd::Infeasible => EptStepResult::Infeasible,
    };

    match structural_result {
        EptStepResult::Step(target_k) => {
            // The exact structural optimum (kept so the finest-step refinement
            // below can grow back toward it on the dyadic backend).
            let exact_target_k = target_k;
            // Coarsen the exact structural step to one the active backend can
            // represent (identity for `Rational`; coarsest dyadic for `Dyadic`).
            // Because the backend is closed under +,−,× and the stored state is
            // already representable, applying a representable step keeps every
            // updated reduced cost representable — the precheck's `from_rational`
            // conversions then never block on the dyadic backend. The coarsest
            // step is the safe lower bound; `refine_step_toward` grows it back up.
            let coarse_target_k = ActiveScalar::coarsen_step_toward_zero(target_k);
            if coarse_target_k <= zero {
                return EptStepResult::Discard;
            }
            let mut applied_upper = coarse_target_k;
            if let Some(headroom_cap) = slack_eq_headroom_cap(dir, rc, rc_limit) {
                if headroom_cap == zero {
                    return EptStepResult::Discard;
                }
                if headroom_cap < applied_upper {
                    applied_upper = ActiveScalar::coarsen_step_toward_zero(headroom_cap);
                }
            }
            if applied_upper <= zero {
                return EptStepResult::Discard;
            }

            // Not headroom-bound: try the finest step first. When it fits, the
            // coarse step needs no precheck of its own.
            let mut first_failed = false;
            if applied_upper == coarse_target_k
                && let Some(fine) = finest_step_candidate(
                    applied_upper,
                    exact_target_k,
                    exp_ceiling(rc),
                    magnitude_ceiling(rc),
                )
            {
                if matches!(
                    precheck_ept_with_buffers(dir, fine, rc, buffers),
                    EptPrecheckResult::Ok { .. }
                ) {
                    return EptStepResult::Step(fine);
                }
                first_failed = true;
            }

            match precheck_ept_with_buffers(dir, applied_upper, rc, buffers) {
                EptPrecheckResult::Ok { .. } => {
                    if applied_upper < coarse_target_k {
                        // Headroom-bound: keep the coarse step (unchanged).
                        EptStepResult::HeadroomCappedStep {
                            applied_k: applied_upper,
                            headroom_cap: applied_upper,
                            target_k: coarse_target_k,
                        }
                    } else {
                        // Not headroom-bound: take the finest representable step
                        // up to the exact optimum that still prechecks. Identity
                        // (== `coarse_target_k`) on the `Rational` backend.
                        let applied_k = refine_step_toward(
                            dir,
                            applied_upper,
                            exact_target_k,
                            first_failed,
                            rc,
                            buffers,
                        );
                        EptStepResult::Step(applied_k)
                    }
                }
                EptPrecheckResult::VariableOverflow => EptStepResult::Step(coarse_target_k),
                EptPrecheckResult::NonVariableOverflow => {
                    match search_representable_step(dir, applied_upper, rc, rc_fixed_set, buffers) {
                        Some(applied_k) if applied_k < coarse_target_k => {
                            EptStepResult::HeadroomCappedStep {
                                applied_k,
                                headroom_cap: applied_upper,
                                target_k: coarse_target_k,
                            }
                        }
                        _ => EptStepResult::Discard,
                    }
                }
            }
        }
        other => other,
    }
}

/// Apply the EPT update for step size `k` along `dir`.
///
/// Updates:
/// - Each dirty variable j: `apply_ept_variable(j, k × c_j)` (updates rc and δ_∅ projection).
/// - Each dirty inequality slack i: `rc_slack[i] -= k × d_i`.
/// - Each dirty equality weight i: `rc_slack[i] += k × eq_weight[i]`.
/// - `δ_∅ += k × R`.
///
/// Returns `true` on success, `false` if any intermediate value overflows i64.
/// On overflow, dirty variables are flagged `rounding_zero` and no updates are
/// applied, so the caller should treat this as a discard.
pub fn apply_ept(
    dir: &Direction,
    k: Rational,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
) -> bool {
    let mut buffers = EptBuffers::default();
    apply_ept_with_buffers(dir, k, rc, ticks, rc_fixed_set, &mut buffers)
}

pub fn apply_ept_with_buffers(
    dir: &Direction,
    k: Rational,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) -> bool {
    crate::trace_scope!("ept_apply_step");

    for &j in dir.dirty_vars() {
        if let Some(value) = rc_fixed_set.get(j.0 as usize).copied().flatten() {
            rc.materialize_fixing(j, value);
        }
    }

    // ── Helper: non-variable overflow in apply_ept is a bug ──────────────
    macro_rules! overflow {
        () => {{
            panic!(
                "apply_ept: overflow with k={} rhs={} — step size too large (bug in compute_step_size or conflict analysis)",
                k, dir.rhs
            );
        }};
    }

    // Charge for every variable with a non-zero coefficient; fixed variables
    // update their unit-row ledger instead of being skipped. A passed precheck
    // has left exactly one update per such variable.
    let charge = |ticks: &mut TickCounter, n_dirty: u64| {
        charge_span!(ticks, EPT_ALPHA * n_dirty, "ept_apply", items = n_dirty);
    };

    // The step-size computation usually prechecked this very step last, from
    // the same reduced costs, and left its updates in the buffers.
    if let Some((armed_k, new_delta_zero)) = buffers.armed.take()
        && armed_k == k
    {
        charge(ticks, buffers.var_updates.len() as u64);
        #[cfg(debug_assertions)]
        {
            let mut fresh = EptBuffers::default();
            fresh.vars.gather_with_costs(dir, rc, rc_fixed_set);
            let again = precheck_ept_with_buffers(dir, k, rc, &mut fresh);
            debug_assert_eq!(again, EptPrecheckResult::Ok { new_delta_zero });
            debug_assert_eq!(fresh.var_updates, buffers.var_updates);
            debug_assert_eq!(fresh.unit_updates, buffers.unit_updates);
            debug_assert_eq!(fresh.slack_updates, buffers.slack_updates);
            debug_assert_eq!(fresh.eq_updates, buffers.eq_updates);
        }
        write_prechecked(rc, buffers, new_delta_zero);
        return true;
    }

    buffers.vars.gather_with_costs(dir, rc, rc_fixed_set);
    let n_dirty = buffers.vars.vars.len() as u64;
    charge(ticks, n_dirty);

    buffers.prechecked = 0;
    let precheck = precheck_ept_with_buffers(dir, k, rc, buffers);
    let prechecked = buffers.take_prechecked();
    charge_span!(
        ticks,
        EPT_PRECHECK_ALPHA * prechecked,
        "ept_precheck",
        items = prechecked
    );
    let new_delta_zero = match precheck {
        EptPrecheckResult::Ok { new_delta_zero } => new_delta_zero,
        EptPrecheckResult::VariableOverflow => {
            for &j in &buffers.rounding_offenders {
                rc.set_rounding_zero(j, true);
            }
            return false;
        }
        EptPrecheckResult::NonVariableOverflow => overflow!(),
    };

    buffers.armed = None;
    write_prechecked(rc, buffers, new_delta_zero);
    true
}

/// Write the updates a passed precheck left in `buffers`. Values are set
/// directly rather than with `+=` / `add_delta_zero` because `Ratio<i64>`
/// arithmetic can overflow internally even when the reduced result fits in i64.
fn write_prechecked(rc: &mut ReducedCosts, buffers: &EptBuffers, new_delta_zero: BoundUpdate) {
    for &(j, new_s) in &buffers.var_updates {
        rc.set_signed(j, new_s);
    }
    for &(j, new_unit) in &buffers.unit_updates {
        rc.set_unit_multiplier(j, new_unit);
    }
    rc.set_bound(new_delta_zero);
    for &(i, new_slack) in &buffers.slack_updates {
        rc.set_rc_slack(i, new_slack);
    }
    for &(i, new_eq) in &buffers.eq_updates {
        rc.set_rc_slack(i, new_eq);
    }
}

pub fn prepare_headroom_capped_effects(
    dir: &Direction,
    applied_k: Rational,
    headroom_cap: Rational,
    target_k: Rational,
    rc: &ReducedCosts,
    rc_fixed_set: &[Option<bool>],
    buffers: &mut EptBuffers,
) {
    let zero = rzero();
    let rc_limit = Rational::from(i64::MAX / 4);

    buffers.capped_vars.clear();
    for &j in dir.dirty_vars() {
        let c_j = to_r(dir.coeff(j));
        if c_j == zero || rc_fixed_set.get(j.0 as usize).copied().flatten().is_some() {
            continue;
        }
        let breakpoint = if c_j > zero {
            rc.rc1(j).checked_ratio(dir.coeff(j))
        } else {
            rc.rc0(j).checked_ratio(-dir.coeff(j))
        };
        // These are the breakpoints the sweep already ordered, from the same
        // reduced costs — this runs before the step is applied. The sweep
        // divides only the step it chooses, so on the dyadic backend another
        // breakpoint's quotient may not fit `Ratio<i64>`: suppress such a
        // variable, the established response to a representability failure
        // (§5.2).
        let crossed = match breakpoint {
            Some(breakpoint) => applied_k < breakpoint && breakpoint <= target_k,
            None => true,
        };
        if crossed {
            buffers.capped_vars.push(j);
        }
    }
    buffers.capped_vars.sort_unstable();
    buffers.capped_vars.dedup();

    buffers.capped_constraints.clear();
    for &i in dir.dirty_slacks() {
        let d_i = to_r(dir.slack_coeff(i));
        if d_i == zero {
            continue;
        }
        if headroom_cap_for_linear(to_r(rc.rc_slack(i)), -d_i, rc_limit) == Some(headroom_cap) {
            buffers.capped_constraints.push(i);
        }
    }
    for &i in dir.dirty_eq_weights() {
        let w_i = to_r(dir.eq_weight(i));
        if w_i == zero {
            continue;
        }
        if headroom_cap_for_linear(to_r(rc.rc_slack(i)), w_i, rc_limit) == Some(headroom_cap) {
            buffers.capped_constraints.push(i);
        }
    }
    buffers.vars.gather_with_costs(dir, rc, rc_fixed_set);
    if matches!(
        precheck_ept_with_buffers(dir, target_k, rc, buffers),
        EptPrecheckResult::NonVariableOverflow
    ) {
        buffers
            .capped_constraints
            .extend(buffers.overflow_constraints.iter().copied());
    }
    buffers.capped_constraints.sort_unstable();
    buffers.capped_constraints.dedup();
}

pub fn apply_prepared_headroom_capped_effects(rc: &mut ReducedCosts, buffers: &EptBuffers) {
    for &j in &buffers.capped_vars {
        rc.set_rounding_zero(j, true);
    }
    for &i in &buffers.capped_constraints {
        rc.set_blocked_constraint(i, true);
    }
}

pub(crate) fn rounding_offenders(buffers: &EptBuffers) -> &[VarId] {
    &buffers.rounding_offenders
}

// ── Unit tests (require Direction internals) ──────────────────────────────────

#[cfg(all(test, not(feature = "dyadic")))]
mod tests {
    use super::*;
    use crate::rational::r;
    use crate::ticks::TickCounter;

    fn ticks() -> TickCounter {
        TickCounter::unlimited()
    }

    /// Discard when k=0 due to slope = 0 after the sole zero-breakpoint.
    /// z has c=1, rc1(z)=0: breakpoint at 0. After zero-breakpoint: slope = R - c.
    /// We craft R=1, c=2 so slope drops to -1 at k=0 → Discard.
    /// But analyze_conflict gives c_j = a_j, and for undershoot R = rhs.
    /// Use C: 2*z >= 3 (a=2, rhs=3). With z=0 fixed, lhs_max=2<3 → undershoot.
    /// Direction: c_z=2, d_C=-1, R=3. rc1(z)=0 (obj=0). Breakpoint at 0: slope=3-2=1>0. NOT discard.
    ///
    /// Actually: initial slope = R = 3. At zero-breakpoint: slope = 3-2 = 1 > 0.
    /// That doesn't give Discard. For Discard: need initial slope - sum(c at k=0) ≤ 0.
    /// i.e., R ≤ sum(c_j for j with rc1(j)=0 and c_j>0).
    /// R = rhs (for undershoot). sum = a_z. Need rhs ≤ a_z.
    ///   But for undershoot: rhs > lhs_max ≥ a_z (for single variable). Contradiction!
    ///   (undershoot: lhs_max < rhs, so a_z < rhs → a_z < R, never slope ≤ 0).
    ///
    /// So variable-bottleneck-discard (k=0 via slope) can't happen with a single conflict
    /// constraint and no resolution. Would need resolved c_j > R. Skip this case in unit tests.
    ///
    /// Instead: test the zero-hard-cap assertion directly.
    #[test]
    #[should_panic(expected = "slack bottleneck forces k=0")]
    fn zero_hard_cap_slack_is_a_bug() {
        let mut dir = crate::conflict::Direction::new(0, 1);
        dir.set_slack_coeff_for_test(crate::model::ConstraintId(0), r(1));
        dir.rhs = r(1);

        let rc = crate::reduced_costs::ReducedCosts::new(&[], 1);
        let _ = compute_step_size(&dir, &rc, &mut ticks(), &[]);
    }
}

#[cfg(test)]
mod sweep_breakpoints_tests {
    use super::*;
    use proptest::prelude::*;

    fn quotient(num: i64, den: i64) -> <ActiveScalar as Scalar>::Quotient {
        ActiveScalar::from_int(num)
            .quotient(ActiveScalar::from_int(den))
            .unwrap()
    }

    /// The sweep over breakpoints sorted by the exact comparison alone.
    fn exact_sweep(
        breakpoints: &[Breakpoint],
        hard_cap: Option<(i64, i64)>,
        slope: i64,
    ) -> SweepEnd {
        let mut sorted = breakpoints.to_vec();
        sorted.sort_by_key(|&(k, _)| k);
        let hard_cap = hard_cap.map(|(n, d)| quotient(n, d));
        let zero_q = quotient(0, 1);
        let mut slope = ActiveScalar::from_int(slope);
        for (k_t, delta) in sorted {
            if let Some(cap) = hard_cap
                && cap < k_t
            {
                return SweepEnd::Step(cap);
            }
            slope += delta;
            if slope <= azero() {
                return if k_t > zero_q {
                    SweepEnd::Step(k_t)
                } else {
                    SweepEnd::Discard
                };
            }
        }
        match hard_cap {
            Some(cap) if cap > zero_q => SweepEnd::Step(cap),
            _ => SweepEnd::Infeasible,
        }
    }

    /// Breakpoints `(num, den)` with delta `-den`, as the sweep builds them.
    fn check(steps: &[(i64, i64)], hard_cap: Option<(i64, i64)>, slope: i64) {
        let breakpoints: Vec<Breakpoint> = steps
            .iter()
            .map(|&(n, d)| (quotient(n, d), -ActiveScalar::from_int(d)))
            .collect();
        let mut order = Vec::new();
        let got = sweep_breakpoints(
            &breakpoints,
            &mut order,
            hard_cap.map(|(n, d)| quotient(n, d)),
            Slope::Native(ActiveScalar::from_int(slope)),
        );
        // The sweep marks a flat optimum it stops at; its near end is the
        // exact sweep's step.
        let got = match got {
            SweepEnd::Flat(k, None) => SweepEnd::Step(k),
            end => end,
        };
        assert_eq!(got, exact_sweep(&breakpoints, hard_cap, slope));
    }

    /// 1/3 and (2^50 ± 1)/(3·2^50) differ by one part in 2^50: their
    /// approximations fall within a few ulps of each other, so only the exact
    /// comparison can order them.
    const NEAR: i64 = 1 << 50;
    const THREE_SCALED: i64 = 3 << 50;

    #[test]
    fn the_sweep_stops_exactly_inside_a_run_of_near_equal_steps() {
        // Listed in descending exact order; the slope runs out at the second
        // smallest step, (2^50 - 1)/(3·2^50) < 1/3 < (2^50 + 1)/(3·2^50).
        let steps = [
            (NEAR + 1, THREE_SCALED),
            (1, 3),
            (NEAR - 1, THREE_SCALED),
            (0, 1),
        ];
        check(&steps, None, THREE_SCALED + 3);
        // The same run taken whole, and a hard cap landing inside it.
        check(&steps, None, 10 * THREE_SCALED);
        check(&steps, Some((1, 3)), 10 * THREE_SCALED);
    }

    #[test]
    fn a_flat_optimum_ends_at_the_next_breakpoint_or_the_cap() {
        let mut ticks = TickCounter::unlimited();
        let breakpoints: Vec<Breakpoint> = [(1, 1), (1, 1), (3, 1), (5, 2)]
            .iter()
            .map(|&(n, d)| (quotient(n, d), -ActiveScalar::from_int(1)))
            .collect();
        let lo = quotient(1, 1);
        assert_eq!(
            flat_end(lo, &breakpoints, None, &mut ticks),
            SweepEnd::Flat(lo, Some(quotient(5, 2)))
        );
        assert_eq!(
            flat_end(lo, &breakpoints, Some(quotient(2, 1)), &mut ticks),
            SweepEnd::Flat(lo, Some(quotient(2, 1)))
        );
        // Nothing past the low end: unbounded, a step to it.
        assert_eq!(
            flat_end(quotient(3, 1), &breakpoints, None, &mut ticks),
            SweepEnd::Step(quotient(3, 1))
        );
    }

    proptest! {
        #[test]
        fn the_sweep_matches_an_exact_sort(
            steps in prop::collection::vec((0i64..=40, 1i64..=40), 0..60),
            cap in prop::option::of((0i64..=40, 1i64..=40)),
            slope in 1i64..=400,
        ) {
            check(&steps, cap, slope);
        }

        /// Enough breakpoints for the sweep to select rather than sort, with
        /// many equal keys and runs of near-equal ones straddling the pivots.
        #[test]
        fn the_selecting_sweep_matches_an_exact_sort(
            coarse in prop::collection::vec((0i64..=12, 1i64..=6), 0..400),
            near in prop::collection::vec((0i64..=4, -2i64..=2), 0..40),
            cap in prop::option::of((0i64..=12, 1i64..=6)),
            cap_near in prop::option::of((0i64..=4, -2i64..=2)),
            slope in 1i64..=2000,
        ) {
            // A near step is (2^50·a + e)/(3·2^50): within a few ulps of a/3.
            let near_step = |(a, e): (i64, i64)| (NEAR * a + e, THREE_SCALED);
            let mut steps = coarse;
            steps.extend(near.into_iter().map(near_step));
            let cap = cap_near.map(near_step).or(cap);
            check(&steps, cap, slope * (1 << 20));
        }
    }
}
