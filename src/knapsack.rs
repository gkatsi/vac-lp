//! Continuous knapsack LP solver (§2.8).
//!
//! Solves the LP:
//!   min  Σ c_j x_j  +  rc_slack · s
//!   s.t. Σ a_j x_j  -  s  =  residual,   0 ≤ x_j ≤ 1,   s ≥ 0
//!
//! For equality constraints, `rc_slack = None` (no slack variable).
//! The dual multiplier `y_c` equals the ratio at the split variable,
//! or `rc_slack` when the optimum sits on the active slack boundary.
//!
//! Mixed-sign rows are handled by a local change of variables. Every negative
//! coefficient `-a x` is rewritten as `a xbar - a` with `xbar = 1 - x`. This
//! yields an equivalent all-positive-weight LP; the core greedy solver works
//! only on that normalized form, and the final forcings are mapped back.

#[allow(unused_imports)]
use crate::charge_span;
use crate::ept::{BREAKPOINT_APPROX_ULPS, f64_order_key};
use crate::model::VarId;
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use crate::ticks::{
    TickCounter,
    costs::{
        KNAPSACK_FALLBACK_ALPHA, KNAPSACK_LINEAR_ALPHA, KNAPSACK_PARTITION_ALPHA,
        KNAPSACK_SCAN_ALPHA, KNAPSACK_SELECT_ALPHA, KNAPSACK_SORT_ALPHA,
    },
};

/// Rows longer than this are ordered by selection — a prefix at a time, or by
/// weighted selection — rather than sorted whole (see
/// [`solve_positive_knapsack`]).
const KNAPSACK_SELECT_MIN: usize = 64;
/// The prefix of smallest ratios a long row orders before the rest.
const KNAPSACK_PREFIX_MIN: usize = 8;
/// Weighted selection stops partitioning once this many variables remain, and
/// sorts them.
const KNAPSACK_WINDOW_MAX: usize = 32;

pub struct KnapsackVar {
    pub id: VarId,
    pub a_j: i64,
    pub c_j: ActiveScalar,
}

pub struct KnapsackResult {
    pub y_c: ActiveScalar,
    /// `true` = force to 1 (rc_knapsack < 0); `false` = force to 0 (rc_knapsack > 0).
    pub forced: Vec<(VarId, bool)>,
}

/// Reusable scratch buffers for [`solve_knapsack_with_buffers`].
///
/// Holds the transformed (complemented) variable working set and the forcing
/// output, both cleared and reused on each call so the knapsack hot path does
/// not allocate in the steady state.
#[derive(Default)]
pub struct KnapsackBuffers {
    transformed: Vec<TransformedVar>,
    /// `true` = force to 1; `false` = force to 0. Populated by the solver.
    forced: Vec<(VarId, bool)>,
}

impl KnapsackBuffers {
    /// Forcings produced by the most recent `solve_knapsack_with_buffers` call.
    pub fn forced(&self) -> &[(VarId, bool)] {
        &self.forced
    }
}

#[derive(Clone, Copy)]
struct TransformedVar {
    id: VarId,
    w_j: i64,
    c_j: ActiveScalar,
    complemented: bool,
    /// The dual ratio `c_j / w_j`, or `None` when it is not representable in the
    /// active backend (always `Some` on `Rational`; `None` on the dyadic backend
    /// for a non-dyadic quotient). It is the materialized dual value: ordering
    /// and slack comparisons of *blocked* ratios fall back to the division-free
    /// cross-multiplication helpers, so a `None` here no longer mis-sorts the
    /// variable as it did before.
    ratio: Option<ActiveScalar>,
    chosen: bool,
    /// The ratio's approximate order key, set only by [`select_split`].
    key: u64,
}

pub fn solve_knapsack(
    vars: &[KnapsackVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    ticks: &mut TickCounter,
) -> KnapsackResult {
    let mut buffers = KnapsackBuffers::default();
    let y_c = solve_knapsack_with_buffers(vars, rc_slack, residual, ticks, &mut buffers);
    KnapsackResult {
        y_c,
        forced: buffers.forced,
    }
}

/// Allocation-free knapsack solve for the propagation hot path.
///
/// Returns the dual multiplier `y_c`; forcings are written into
/// `buffers.forced` (cleared on entry), readable via [`KnapsackBuffers::forced`].
pub fn solve_knapsack_with_buffers(
    vars: &[KnapsackVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    ticks: &mut TickCounter,
    buffers: &mut KnapsackBuffers,
) -> ActiveScalar {
    solve_knapsack_ordered(vars, rc_slack, residual, ticks, buffers, true)
}

/// [`solve_knapsack_with_buffers`], with the ordering of long rows by selection
/// allowed or not (tests compare the two).
fn solve_knapsack_ordered(
    vars: &[KnapsackVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    ticks: &mut TickCounter,
    buffers: &mut KnapsackBuffers,
    allow_selection: bool,
) -> ActiveScalar {
    buffers.forced.clear();

    buffers.transformed.clear();
    buffers.transformed.reserve(vars.len());
    let mut transformed_residual = residual;
    for v in vars {
        if v.a_j < 0 {
            let Some(w_j) = v.a_j.checked_neg() else {
                return rc_slack.unwrap_or_else(ActiveScalar::zero);
            };
            let Some(next_residual) = transformed_residual.checked_add(ActiveScalar::from(w_j))
            else {
                return rc_slack.unwrap_or_else(ActiveScalar::zero);
            };
            transformed_residual = next_residual;
            buffers.transformed.push(TransformedVar {
                id: v.id,
                w_j,
                c_j: -v.c_j,
                complemented: true,
                ratio: ratio_parts(-v.c_j, w_j),
                chosen: false,
                key: 0,
            });
        } else {
            buffers.transformed.push(TransformedVar {
                id: v.id,
                w_j: v.a_j,
                c_j: v.c_j,
                complemented: false,
                ratio: ratio_parts(v.c_j, v.a_j),
                chosen: false,
                key: 0,
            });
        }
    }

    solve_positive_knapsack(
        &mut buffers.transformed,
        rc_slack,
        transformed_residual,
        &mut buffers.forced,
        ticks,
        allow_selection,
    )
}

fn solve_positive_knapsack(
    vars: &mut [TransformedVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    forced: &mut Vec<(VarId, bool)>,
    ticks: &mut TickCounter,
    allow_selection: bool,
) -> ActiveScalar {
    debug_assert!(vars.iter().all(|v| v.w_j >= 0));
    let has_complements = vars.iter().any(|v| v.complemented);

    // Four passes over the variables happen between here and the return, and
    // they do not share a shape: the ordering, two unconditionally linear
    // passes, the scan, which stops early, and the fallback, which runs only on
    // a branch. Charging them under a single name is what made the old
    // `knapsack_sort` constant fit no instance but the one it was fitted on.
    // The charges are placed where the work is known to have happened — the
    // linear passes are certain from here, the others are charged after they
    // run (the ordering, in `extend` below, as each step of it completes).
    let n = vars.len() as u64;
    charge_span!(
        ticks,
        KNAPSACK_LINEAR_ALPHA * n,
        "knapsack_linear",
        items = n
    );

    // The scan reads the variables in order of ratio, but only up to where it
    // stops, and everything after it depends on which variables lie below the
    // stop, not on their order. A short row is sorted whole. A long one first
    // has its few smallest ratios selected and sorted; only a scan that reads
    // past them sorts the rest. A set-covering row stops after a variable or
    // two, so it costs a selection rather than a sort. The weights are
    // integers, so the scan fills the requirement within `residual`
    // variables: a row whose requirement is not below the prefix's length is
    // likely to read past it. It is ordered by weighted selection instead
    // ([`select_split`]), which leaves unsorted the variables the fill takes
    // whole and those beyond the split. (A selection per doubling of the prefix
    // instead made one row the scan reads to its end half again slower.)
    let long = allow_selection && vars.len() > KNAPSACK_SELECT_MIN;
    let select_prefix = long && residual < ActiveScalar::from(KNAPSACK_PREFIX_MIN as i64);
    let select_weighted = long && !select_prefix;
    let mut sorted_upto = 0;
    // Each ordering step is charged as it completes.
    let mut extend = |vars: &mut [TransformedVar], from: usize| -> usize {
        let len = vars.len();
        if from == 0 && select_prefix {
            // One pass keeps the smallest ratios, sorted, at the front: each
            // variable is compared with the largest kept, and only a smaller
            // one is inserted.
            let k = KNAPSACK_PREFIX_MIN;
            vars[..k].sort_unstable_by(by_ratio);
            for j in k..len {
                if by_ratio(&vars[j], &vars[k - 1]).is_lt() {
                    vars.swap(j, k - 1);
                    let mut i = k - 1;
                    while i > 0 && by_ratio(&vars[i], &vars[i - 1]).is_lt() {
                        vars.swap(i, i - 1);
                        i -= 1;
                    }
                }
            }
            let selected = (len - k) as u64;
            charge_span!(
                ticks,
                KNAPSACK_SELECT_ALPHA * selected,
                "knapsack_select",
                items = selected
            );
            return k;
        }
        if from == 0
            && select_weighted
            && let Some(split) = select_split(vars, residual)
        {
            charge_span!(
                ticks,
                KNAPSACK_PARTITION_ALPHA * split.partitioned,
                "knapsack_partition",
                items = split.partitioned
            );
            let w = split.sorted as u64;
            let sort_items = w * (u64::BITS as u64 - w.leading_zeros() as u64);
            charge_span!(
                ticks,
                KNAPSACK_SORT_ALPHA * sort_items,
                "knapsack_sort",
                items = sort_items
            );
            return split.end;
        }
        let prefix = &mut vars[from..];
        let p = prefix.len() as u64;
        let sort_items = p * (u64::BITS as u64 - p.leading_zeros() as u64);
        prefix.sort_unstable_by(by_ratio);
        charge_span!(
            ticks,
            KNAPSACK_SORT_ALPHA * sort_items,
            "knapsack_sort",
            items = sort_items
        );
        len
    };
    let zero = ActiveScalar::zero();
    let mut remaining = residual;
    let mut y_c: Option<Price> = None;
    let mut split_idx: Option<usize> = None;
    let mut phase_b_used = false;
    let mut exact_fill_ratio: Option<Price> = None;
    let mut exact_fill_complemented = false;

    // ── Greedy scan ────────────────────────────────────────────────────────
    //
    // Phase A (remaining > 0): fill by increasing ratio until the knapsack
    // is full. The variable whose weight exceeds the remaining capacity is
    // the split variable.
    //
    // Phase B (remaining ≤ 0, inequality only): the constraint is satisfied
    // and slack absorbs the excess. A variable is still worth adding if its
    // cost savings exceed the additional slack penalty:
    //   c_j + rc_slack · w_j < 0   ⟺   ratio_j < −rc_slack.
    // At the boundary the dual equals −rc_slack.
    //
    // After exact fill (remaining = 0) with an inequality, the scan
    // continues into Phase B so that cheap-enough variables are not missed.
    let mut scanned: u64 = 0;
    'scan: for i in 0..vars.len() {
        if i == sorted_upto {
            sorted_upto = extend(vars, sorted_upto);
        }
        let v = &mut vars[i];
        scanned += 1;
        let contribution = ActiveScalar::from(v.w_j);

        if remaining > zero {
            // Phase A: fill the knapsack.
            if contribution > remaining {
                if let Some(sp) = rc_slack {
                    // Beneficial iff ratio + rc_slack ≤ 0, tested without
                    // materializing the division.
                    let beneficial_via_slack =
                        ratio_plus_slack_cmp_zero(v.c_j, v.w_j, sp).is_some_and(|ord| ord.is_le());
                    if beneficial_via_slack {
                        v.chosen = true;
                        remaining -= contribution;
                        phase_b_used = true;
                        continue 'scan;
                    }
                }
                // Split variable: the dual equals its ratio.
                y_c = Some(Price::of(v));
                split_idx = Some(i);
                break 'scan;
            }
            v.chosen = true;
            remaining -= contribution;
            if remaining == zero {
                match rc_slack {
                    None => {
                        // Equality: exact fill is the split.
                        y_c = Some(Price::of(v));
                        split_idx = Some(i);
                        break 'scan;
                    }
                    Some(_) => {
                        // Inequality: remember the exact-fill ratio and
                        // continue to Phase B — there may be variables
                        // cheap enough to include via slack.
                        exact_fill_ratio = Some(Price::of(v));
                        exact_fill_complemented = v.complemented;
                    }
                }
            }
        } else {
            // Phase B: remaining ≤ 0, slack absorbs excess.
            match rc_slack {
                None => break 'scan,
                Some(sp) => {
                    if v.complemented {
                        continue;
                    }
                    // Beneficial iff ratio + rc_slack < 0, tested without
                    // materializing the division.
                    let beneficial =
                        ratio_plus_slack_cmp_zero(v.c_j, v.w_j, sp).is_some_and(|ord| ord.is_lt());
                    if beneficial {
                        v.chosen = true;
                        remaining -= contribution;
                        phase_b_used = true;
                    } else {
                        // Phase B boundary: only set y_c = −rc_slack when
                        // Phase B actually changed the solution (added vars
                        // or remaining was already negative from the start).
                        // Otherwise the exact-fill solution from Phase A is
                        // optimal and y_c comes from its interval.
                        if phase_b_used || (remaining < zero && exact_fill_ratio.is_none()) {
                            y_c = Some(Price::value(-sp));
                        }
                        // When Phase A exact-filled but Phase B added nothing,
                        // the dual lies in an interval; fall through to the
                        // interval computation in the fallback.
                        break 'scan;
                    }
                }
            }
        }
    }

    charge_span!(
        ticks,
        KNAPSACK_SCAN_ALPHA * scanned,
        "knapsack_scan",
        items = scanned
    );

    // ── Determine y_c ──────────────────────────────────────────────────────
    let used_fallback = y_c.is_none();
    let mut exact_fill_force_split: Option<Price> = None;
    let y_c = y_c.unwrap_or_else(|| {
        // When Phase B added variables or remaining was negative from the
        // start (without exact fill), the slack is active and the dual is −rc_slack.
        if (phase_b_used || (remaining < zero && exact_fill_ratio.is_none()))
            && let Some(sp) = rc_slack
        {
            return Price::value(-sp);
        }

        // Reconstruct y_c from the dual-feasibility interval.
        //
        // Lower bounds on y: chosen variable ratios (y ≥ ratio for chosen),
        //   exact_fill_ratio if from a non-complemented variable.
        // Upper bounds on y: unchosen variable ratios, rc_slack.
        //   rc_slack caps y_c to avoid false LpDual conflicts.
        // Complemented variables are excluded — their chosen/unchosen status
        // was artificially restricted by the Phase B skip.
        let exact_fill_inactive_slack =
            exact_fill_ratio.is_some() && remaining == zero && !phase_b_used;
        let mut lower: Option<Price> = None;
        let mut upper: Option<Price> = if exact_fill_inactive_slack {
            None
        } else {
            rc_slack.map(Price::value)
        };

        // The exact-fill ratio (if from a non-complemented variable) is the
        // ratio of the last fully-included variable and provides a lower bound.
        if let Some(efr) = exact_fill_ratio
            && !exact_fill_complemented
        {
            lower = Some(efr);
        }

        for v in vars.iter() {
            if v.complemented {
                continue;
            }
            let r_i = Price::of(v);
            if v.chosen {
                lower = Some(match lower {
                    Some(prev) => prev.max(r_i),
                    None => r_i,
                });
            } else if exact_fill_inactive_slack {
                let phase_b_neutral_or_better = rc_slack
                    .and_then(|sp| ratio_plus_slack_cmp_zero(v.c_j, v.w_j, sp))
                    .is_some_and(|ord| ord.is_le());
                if phase_b_neutral_or_better {
                    upper = Some(match upper {
                        Some(prev) => prev.min(r_i),
                        None => r_i,
                    });
                }
            } else {
                upper = Some(match upper {
                    Some(prev) => prev.min(r_i),
                    None => r_i,
                });
            }
        }

        if exact_fill_inactive_slack {
            exact_fill_force_split = exact_fill_ratio.or(lower);
            return upper.or(lower).unwrap_or(Price::value(zero));
        }

        match (upper, lower) {
            (Some(u), Some(l)) if l.cmp(&u).is_gt() => {
                // Degenerate interval: the chosen variables' lower bound
                // exceeds the upper bound (e.g. from rc_slack). The true
                // dual is at least `lower`; report it so propagation can
                // detect the LpDual conflict.
                l
            }
            (Some(u), _) => u,
            (None, Some(l)) => l,
            (None, None) => Price::value(zero),
        }
    });

    if used_fallback {
        charge_span!(
            ticks,
            KNAPSACK_FALLBACK_ALPHA * n,
            "knapsack_fallback",
            items = n
        );
    }

    // Fallback / Phase-B / complemented-split prices do not in general pin the
    // reduced-cost sign of complemented literals. Keep the old conservative
    // rule there, but still allow the degenerate single-variable complemented
    // case, which has no ambiguity. Also suppress complemented forcing from a
    // non-complemented split when fully taking that split variable and paying
    // slack is equally good.
    let complemented_count = vars.iter().filter(|v| v.complemented).count();
    let single_complemented_var = vars.len() == 1 && complemented_count == 1;
    let non_complemented_split_has_slack_alternative = split_idx
        .filter(|&i| !vars[i].complemented)
        .zip(rc_slack)
        .and_then(|(i, sp)| ratio_plus_slack_cmp_zero(vars[i].c_j, vars[i].w_j, sp))
        .is_some_and(|ord| ord.is_le());
    let suppress_complement_forcing = has_complements
        && (non_complemented_split_has_slack_alternative
            || ((used_fallback
                || phase_b_used
                || split_idx.is_some_and(|i| vars[i].complemented))
                && !single_complemented_var));
    forced.clear();
    for v in vars.iter() {
        if suppress_complement_forcing && v.complemented {
            continue;
        }
        let y_forcing = if let Some(split) = exact_fill_force_split {
            let phase_b_neutral = rc_slack
                .and_then(|sp| ratio_plus_slack_cmp_zero(v.c_j, v.w_j, sp))
                .is_some_and(|ord| ord.is_eq());
            if Price::of(v).cmp(&split).is_eq() || phase_b_neutral {
                continue;
            }
            split
        } else if single_complemented_var && used_fallback && v.complemented {
            rc_slack.map_or_else(|| Price::of(v), |sp| Price::value(-sp))
        } else {
            y_c
        };
        match y_forcing.reduced_cost_sign(v.c_j, v.w_j) {
            Some(std::cmp::Ordering::Greater) => forced.push((v.id, v.complemented)),
            Some(std::cmp::Ordering::Less) => forced.push((v.id, !v.complemented)),
            _ => {}
        }
    }

    // The price is exact; the value returned may not be (a non-dyadic ratio
    // on the dyadic backend). It is rounded down: every caller reads `y_c`
    // conservatively from below — an LP-dual conflict needs `y_c` above the
    // row's multiplier, F∅IC steps the multiplier up to it, and a forcing
    // needs it above θ — so a smaller value can miss one of these but never
    // claims one that is not there. Only an overflow of the rounding itself
    // falls back to the multiplier, which claims nothing at all.
    y_c.floor_value()
        .unwrap_or_else(|| rc_slack.unwrap_or(zero))
}

/// A dual price held exactly as the fraction `num / den` (`den >= 0`), where
/// `den = 0` stands for `+∞` as in [`ratio_parts`], with its value when that
/// is representable. A variable's ratio `c/w` need not be on the dyadic
/// backend; prices without a value are compared by cross-multiplication, so a
/// non-dyadic price is still exact, and only the value returned is rounded.
#[derive(Clone, Copy, Debug)]
struct Price {
    num: ActiveScalar,
    den: i64,
    value: Option<ActiveScalar>,
}

impl Price {
    fn of(v: &TransformedVar) -> Self {
        Self {
            num: v.c_j,
            den: v.w_j,
            value: v.ratio,
        }
    }

    fn value(y: ActiveScalar) -> Self {
        Self {
            num: y,
            den: 1,
            value: Some(y),
        }
    }

    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.value, other.value) {
            (Some(a), Some(b)) => a.cmp(&b),
            _ => cmp_ratio(self.num, self.den, other.num, other.den),
        }
    }

    fn max(self, other: Self) -> Self {
        if other.cmp(&self).is_gt() {
            other
        } else {
            self
        }
    }

    fn min(self, other: Self) -> Self {
        if other.cmp(&self).is_lt() {
            other
        } else {
            self
        }
    }

    /// Sign of the reduced cost `c - price·w` of a variable of cost `c` and
    /// weight `w`, or `None` when it cannot be decided exactly (an infinite
    /// price, or an overflow).
    fn reduced_cost_sign(&self, c: ActiveScalar, w: i64) -> Option<std::cmp::Ordering> {
        if let Some(y) = self.value {
            let rc = c.checked_add(-y.checked_mul(ActiveScalar::from(w))?)?;
            return Some(rc.cmp(&ActiveScalar::zero()));
        }
        if self.den == 0 {
            return None;
        }
        // `c - (num/den)·w` has the sign of `c·den - num·w`, as `den > 0`.
        let lhs = c.checked_mul_int(self.den)?;
        let rhs = self.num.checked_mul_int(w)?;
        Some(lhs.cmp(&rhs))
    }

    /// The price, or the largest backend value below it when it is not
    /// representable. `None` only when neither fits.
    fn floor_value(&self) -> Option<ActiveScalar> {
        if let Some(exact) = self.value {
            return Some(exact);
        }
        let q = self.num.checked_ratio(ActiveScalar::from(self.den))?;
        let (n, d) = (i128::from(*q.numer()), i128::from(*q.denom()));
        // The finest power-of-two denominator whose floor fits.
        (0..=62u32).rev().find_map(|p| {
            let scaled = (n * (1i128 << p)).div_euclid(d);
            let base = i64::try_from(scaled).ok()?;
            ActiveScalar::try_from_ratio(base, 1i64 << p)
        })
    }
}

/// Where [`select_split`] leaves a row: the scan may read `vars[..end]` in
/// place, the rest must be sorted before it is read.
struct Split {
    end: usize,
    /// Variables the partitioning and the window's margin passed over.
    partitioned: u64,
    /// Variables sorted exactly.
    sorted: usize,
}

/// Order two variables by ratio exactly. When both ratios are representable
/// (always on `Rational`, and the dyadic-friendly case otherwise) compare the
/// precomputed values directly — gcd-free. Only when a ratio blocked (dyadic,
/// non-dyadic quotient) fall back to the division-free cross-multiplication,
/// which orders the blocked variable correctly instead of dumping it last.
fn by_ratio(a: &TransformedVar, b: &TransformedVar) -> std::cmp::Ordering {
    match (a.ratio, b.ratio) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        _ => cmp_ratio(a.c_j, a.w_j, b.c_j, b.w_j),
    }
}

/// Whether the weight `sum` reaches `residual`, or `None` if it does not fit
/// an `i64`.
fn fills(sum: i128, residual: ActiveScalar) -> Option<bool> {
    i64::try_from(sum)
        .ok()
        .map(|s| ActiveScalar::from(s) >= residual)
}

/// Order a long row for the greedy scan by weighted selection, the linear-time
/// continuous knapsack algorithm the breakpoint sweep also uses
/// (`ept::sweep_breakpoints`): split the variables at the median of their
/// approximate ratios, sum the lower half's weights, and keep the half the
/// fill ends in, until [`KNAPSACK_WINDOW_MAX`] or fewer remain. Needs
/// `residual > 0`.
///
/// Afterwards the variables before the window have ratios below every other's
/// and weights summing to less than `residual`, so the scan takes each of them
/// whole, in any order, and they need no sort. The window holds, in order, the
/// variable at which the weight taken in order of ratio first reaches
/// `residual`, when any does. Returns `None` when a weight sum does not fit an
/// `i64`; the caller then sorts the row.
///
/// The weights are integers, so every decision is exact but the order the
/// approximate ratios give. Two approximations more than
/// [`BREAKPOINT_APPROX_ULPS`] apart order their exact ratios the same way (each
/// is within a few units in the last place), so the window is widened by every
/// variable whose key lies within that margin of one inside it; outside it the
/// key order is the exact order.
///
/// Unlike the sweep's steps, a row's ratios are often equal: a row whose
/// ratios all are is in order as it stands, and is returned at once; and one
/// whose split falls in a long run of equal ratios widens its window over the
/// whole run, which [`select_split_exact`] then finishes rather than a sort.
fn select_split(vars: &mut [TransformedVar], residual: ActiveScalar) -> Option<Split> {
    let n = vars.len();
    let first = vars[0];
    if vars.iter().all(|v| by_ratio(v, &first).is_eq()) {
        return Some(Split {
            end: n,
            partitioned: n as u64,
            sorted: 0,
        });
    }
    for v in vars.iter_mut() {
        v.key = if v.w_j == 0 {
            u64::MAX
        } else {
            f64_order_key(v.c_j.to_f64() / v.w_j as f64)
        };
    }
    let (mut lo, mut hi) = (0, n);
    let mut below: i128 = 0;
    let mut partitioned = 0;
    while hi - lo > KNAPSACK_WINDOW_MAX {
        let part = &mut vars[lo..hi];
        partitioned += part.len() as u64;
        let m = part.len() / 2;
        part.select_nth_unstable_by_key(m, |v| v.key);
        let after = below + part[..=m].iter().map(|v| v.w_j as i128).sum::<i128>();
        if fills(after, residual)? {
            hi = lo + m + 1;
        } else {
            below = after;
            lo += m + 1;
        }
    }

    // Widen the window until no variable outside it lies within the margin of
    // one inside it. Moving a variable from below into the window only lowers
    // the weight below.
    let window = &vars[lo..hi];
    let mut low = window.iter().map(|v| v.key).min()?;
    let mut high = window.iter().map(|v| v.key).max()?;
    loop {
        let mut grew = false;
        let mut p = 0;
        while p < lo {
            if vars[p].key.saturating_add(BREAKPOINT_APPROX_ULPS) >= low {
                lo -= 1;
                vars.swap(p, lo);
                low = low.min(vars[lo].key);
                grew = true;
            } else {
                p += 1;
            }
        }
        let mut p = hi;
        while p < n {
            if vars[p].key <= high.saturating_add(BREAKPOINT_APPROX_ULPS) {
                vars.swap(p, hi);
                high = high.max(vars[hi].key);
                hi += 1;
                grew = true;
            }
            p += 1;
        }
        if !grew {
            break;
        }
    }
    partitioned += (n - (hi - lo)) as u64;
    if hi - lo > 2 * KNAPSACK_WINDOW_MAX {
        let below: i128 = vars[..lo].iter().map(|v| v.w_j as i128).sum();
        let rest = residual.checked_sub(ActiveScalar::from(i64::try_from(below).ok()?))?;
        let split = select_split_exact(&mut vars[lo..hi], rest)?;
        return Some(Split {
            end: lo + split.end,
            partitioned: partitioned + split.partitioned,
            sorted: split.sorted,
        });
    }
    vars[lo..hi].sort_unstable_by(by_ratio);
    Some(Split {
        end: hi,
        partitioned,
        sorted: hi - lo,
    })
}

/// Weighted selection on exact ratios, for a window of many equal or
/// near-equal ones: a three-way partition around a pivot's ratio, keeping the
/// part the fill ends in. When the fill ends among the variables equal to the
/// pivot, their order is a tie order and they need no sort. Needs
/// `residual > 0`; returns as [`select_split`] does.
fn select_split_exact(vars: &mut [TransformedVar], residual: ActiveScalar) -> Option<Split> {
    let (mut lo, mut hi) = (0, vars.len());
    let mut below: i128 = 0;
    let mut partitioned = 0;
    while hi - lo > KNAPSACK_WINDOW_MAX {
        partitioned += (hi - lo) as u64;
        // The median of three as the pivot.
        let (a, b, c) = (lo, lo + (hi - lo) / 2, hi - 1);
        let pivot = vars[if by_ratio(&vars[a], &vars[b]).is_lt() {
            if by_ratio(&vars[b], &vars[c]).is_lt() {
                b
            } else if by_ratio(&vars[a], &vars[c]).is_lt() {
                c
            } else {
                a
            }
        } else if by_ratio(&vars[a], &vars[c]).is_lt() {
            a
        } else if by_ratio(&vars[b], &vars[c]).is_lt() {
            c
        } else {
            b
        }];
        // [lo, lt) below the pivot, [lt, i) equal to it, [gt, hi) above it.
        let (mut lt, mut i, mut gt) = (lo, lo, hi);
        let (mut sum_lt, mut sum_eq): (i128, i128) = (0, 0);
        while i < gt {
            match by_ratio(&vars[i], &pivot) {
                std::cmp::Ordering::Less => {
                    sum_lt += vars[i].w_j as i128;
                    vars.swap(lt, i);
                    lt += 1;
                    i += 1;
                }
                std::cmp::Ordering::Equal => {
                    sum_eq += vars[i].w_j as i128;
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    gt -= 1;
                    vars.swap(i, gt);
                }
            }
        }
        if fills(below + sum_lt, residual)? {
            hi = lt;
        } else if fills(below + sum_lt + sum_eq, residual)? {
            return Some(Split {
                end: gt,
                partitioned,
                sorted: 0,
            });
        } else {
            below += sum_lt + sum_eq;
            lo = gt;
        }
    }
    vars[lo..hi].sort_unstable_by(by_ratio);
    Some(Split {
        end: hi,
        partitioned,
        sorted: hi - lo,
    })
}

#[inline]
fn ratio_parts(c_j: ActiveScalar, w_j: i64) -> Option<ActiveScalar> {
    if w_j == 0 {
        Some(ActiveScalar::from(i64::MAX))
    } else {
        c_j.checked_div(ActiveScalar::from(w_j))
    }
}

/// Order two ratios `c_a/w_a` and `c_b/w_b` (weights `≥ 0`) **without dividing**.
///
/// Since the weights are non-negative, `c_a/w_a ⋚ c_b/w_b ⟺ c_a·w_b ⋚ c_b·w_a`,
/// and cross-multiplication is multiply-only — closed on the dyadic backend,
/// whereas the division `c/w` blocks there for non-dyadic quotients. A zero
/// weight denotes `+∞` (a zero-coefficient variable), ordered last. The
/// products are compared exactly however large the weights, so the order stays
/// total: a comparison that gave up on overflow would call some pairs equal
/// that others order, which is not transitive.
fn cmp_ratio(c_a: ActiveScalar, w_a: i64, c_b: ActiveScalar, w_b: i64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (w_a == 0, w_b == 0) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => c_a.cmp_scaled(w_b, c_b, w_a),
    }
}

/// Sign of `c/w + sp` (the "ratio plus slack" test) **without dividing**.
///
/// For `w > 0`, `c/w + sp ⋚ 0 ⟺ c + sp·w ⋚ 0`. A zero weight denotes `+∞`, so
/// the sum is positive (`Greater`). Returns `None` on overflow, which the
/// callers treat as "not beneficial" — matching the old
/// `ratio.checked_add(sp).is_some_and(..)`.
fn ratio_plus_slack_cmp_zero(
    c: ActiveScalar,
    w: i64,
    sp: ActiveScalar,
) -> Option<std::cmp::Ordering> {
    if w == 0 {
        return Some(std::cmp::Ordering::Greater);
    }
    let sum = c.checked_add(sp.checked_mul_int(w)?)?;
    Some(sum.cmp(&ActiveScalar::zero()))
}

#[cfg(all(test, not(feature = "dyadic")))]
mod tests {
    //! Equivalence of the division-free helpers with the materialized ratio.
    //!
    //! On the `Rational` backend `ratio_parts` never blocks, so it is an exact
    //! oracle for the cross-multiplication used by `cmp_ratio` /
    //! `ratio_plus_slack_cmp_zero`. These assert the two agree, locking in the
    //! property the dyadic backend relies on (where the oracle would block).
    use super::*;
    use crate::rational::rat;
    use std::cmp::Ordering;

    fn oracle_cmp(c_a: ActiveScalar, w_a: i64, c_b: ActiveScalar, w_b: i64) -> Ordering {
        ratio_parts(c_a, w_a)
            .unwrap()
            .cmp(&ratio_parts(c_b, w_b).unwrap())
    }

    #[test]
    fn cmp_ratio_matches_materialized_ratio() {
        // Mix of signs, magnitudes, and non-unit weights (the case unit-coeff
        // instances never exercise) — including pairs with equal ratios.
        let cs = [rat(2, 1), rat(-3, 1), rat(5, 2), rat(0, 1), rat(7, 3)];
        let ws = [1_i64, 2, 3, 5, 7];
        for &c_a in &cs {
            for &w_a in &ws {
                for &c_b in &cs {
                    for &w_b in &ws {
                        assert_eq!(
                            cmp_ratio(c_a, w_a, c_b, w_b),
                            oracle_cmp(c_a, w_a, c_b, w_b),
                            "cmp_ratio({c_a}/{w_a}, {c_b}/{w_b})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cmp_scaled_is_exact_past_i64() {
        use crate::rational::cmp_scaled;
        let big = rat(i64::MAX - 1, 3);
        let below = rat(i64::MAX - 2, 3);
        assert_eq!(cmp_scaled(big, 5, big, 5), Ordering::Equal);
        assert_eq!(cmp_scaled(below, 5, big, 5), Ordering::Less);
        assert_eq!(
            cmp_scaled(big, i64::MAX, big, i64::MAX - 1),
            Ordering::Greater
        );
        assert_eq!(cmp_scaled(-big, i64::MAX, big, 1), Ordering::Less);
        assert_eq!(cmp_scaled(rat(-1, 3), 3, rat(-1, 1), 1), Ordering::Equal);
        assert_eq!(cmp_scaled(rat(-2, 7), 7, rat(-5, 3), 1), Ordering::Less);
    }

    #[test]
    fn cmp_ratio_orders_zero_weight_last() {
        // Zero weight denotes +∞: greater than any finite ratio, equal to itself.
        assert_eq!(cmp_ratio(rat(1, 1), 0, rat(999, 1), 1), Ordering::Greater);
        assert_eq!(cmp_ratio(rat(999, 1), 1, rat(1, 1), 0), Ordering::Less);
        assert_eq!(cmp_ratio(rat(1, 1), 0, rat(5, 1), 0), Ordering::Equal);
    }

    #[test]
    fn ratio_plus_slack_sign_matches_materialized() {
        let cs = [rat(2, 1), rat(-3, 1), rat(5, 2), rat(-1, 4)];
        let ws = [1_i64, 2, 3];
        let sps = [rat(0, 1), rat(1, 2), rat(-1, 1), rat(2, 3)];
        for &c in &cs {
            for &w in &ws {
                for &sp in &sps {
                    let got = ratio_plus_slack_cmp_zero(c, w, sp).unwrap();
                    // Oracle: (c/w + sp) compared to 0.
                    let materialized = ratio_parts(c, w).unwrap() + sp;
                    let want = materialized.cmp(&ActiveScalar::zero());
                    assert_eq!(got, want, "ratio_plus_slack({c}/{w} + {sp})");
                }
            }
        }
    }

    #[test]
    fn ratio_plus_slack_zero_weight_is_positive() {
        // +∞ + sp > 0 for any finite sp.
        assert_eq!(
            ratio_plus_slack_cmp_zero(rat(-5, 1), 0, rat(-100, 1)),
            Some(Ordering::Greater)
        );
    }
}

#[cfg(test)]
mod selection_tests {
    //! A long row ordered by selection — a prefix at a time for a small
    //! right-hand side, by weighted selection otherwise — against the row
    //! sorted whole:
    //! the same dual price, and forcings that an exact oracle confirms. The
    //! forcings themselves need not agree — which variables are forced can
    //! depend on the order of ties at the split, as it already did with the
    //! input order under a whole sort.
    use super::*;
    use crate::rational::{Rational, r, rat};

    /// A deterministic pseudo-random sequence (a 64-bit LCG).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % bound
        }
    }

    /// The optimum of `min Σ c_j x_j + p·s` subject to `Σ a_j x_j − s = R`,
    /// `0 ≤ x ≤ 1`, `s ≥ 0` (no `s` when `p` is `None`), with `x_fix` fixed
    /// at `t`; `None` when infeasible. Exact, by the greedy over the
    /// complemented row.
    fn lp_opt(
        row: &[(i64, i64)],
        p: Option<i64>,
        residual: i64,
        fix: Option<(usize, Rational)>,
    ) -> Option<Rational> {
        let mut need = r(residual);
        let mut cost = r(0);
        let mut items: Vec<(Rational, Rational)> = Vec::new();
        for (j, &(a, c)) in row.iter().enumerate() {
            if let Some((k, t)) = fix
                && k == j
            {
                need -= r(a) * t;
                cost += r(c) * t;
                continue;
            }
            if a < 0 {
                // x = 1 − x', so a·x = |a|·x' − |a| and c·x = c − c·x'.
                need += r(-a);
                cost += r(c);
                items.push((r(-a), r(-c)));
            } else {
                items.push((r(a), r(c)));
            }
        }
        items.sort_by_key(|x| x.1 / x.0);
        let mut filled = r(0);
        for &(w, c) in &items {
            let take = if filled < need {
                let t = ((need - filled) / w).min(r(1));
                match p {
                    // Past the requirement, a unit more costs c + p·w.
                    Some(p) if t < r(1) && c + r(p) * w < r(0) => r(1),
                    _ => t,
                }
            } else {
                match p {
                    Some(p) if c + r(p) * w < r(0) => r(1),
                    _ => r(0),
                }
            };
            cost += c * take;
            filled += w * take;
        }
        match p {
            None if filled != need => None,
            None => Some(cost),
            Some(_) if filled < need => None,
            Some(p) => Some(cost + r(p) * (filled - need)),
        }
    }

    /// Whether every optimum has `x_j = value`: the optimum with `x_j` fixed
    /// there is the optimum, and fixing it a little inside its bounds costs
    /// more. The weights and requirement are integers, so the optimum is linear
    /// in `x_j` between multiples of `1/|a_j|`, and `1/1000` lies inside the
    /// first piece. (A tie at the split leaves `x_j` free along an edge of
    /// optima, which the step inside detects.)
    fn forcing_holds(
        row: &[(i64, i64)],
        p: Option<i64>,
        residual: i64,
        j: usize,
        value: bool,
    ) -> bool {
        let Some(opt) = lp_opt(row, p, residual, None) else {
            return true;
        };
        let (at, inside) = if value {
            (r(1), r(1) - rat(1, 1000))
        } else {
            (r(0), rat(1, 1000))
        };
        let at_bound = lp_opt(row, p, residual, Some((j, at)));
        let off_bound = lp_opt(row, p, residual, Some((j, inside)));
        at_bound == Some(opt) && off_bound.is_none_or(|v| v > opt)
    }

    fn solve(
        vars: &[KnapsackVar],
        rc_slack: Option<ActiveScalar>,
        residual: i64,
        allow_selection: bool,
    ) -> (ActiveScalar, Vec<(VarId, bool)>) {
        let mut buffers = KnapsackBuffers::default();
        let y_c = solve_knapsack_ordered(
            vars,
            rc_slack,
            ActiveScalar::from(residual),
            &mut TickCounter::unlimited(),
            &mut buffers,
            allow_selection,
        );
        (y_c, buffers.forced().to_vec())
    }

    /// Weights near 2^42, as in a learned constraint: some cross-products of
    /// these three overflow `i64`. A comparison that called those pairs equal
    /// ordered the other pair strictly, so the sort panicked on the
    /// intransitive order.
    #[test]
    fn ratios_of_large_weights_are_ordered_totally() {
        let frac = |n: i64, d: i64| {
            ActiveScalar::from(n)
                .checked_div(ActiveScalar::from(d))
                .unwrap()
        };
        let var = |w_j: i64, c_j: ActiveScalar| TransformedVar {
            id: VarId(0),
            w_j,
            c_j,
            complemented: false,
            ratio: ratio_parts(c_j, w_j),
            chosen: false,
            key: 0,
        };
        let a = var(2_095_583_348_287, frac(59, 64));
        let b = var(5_190_847_796_931, frac(-1_050_056_169, 1 << 32));
        let c = var(3_566_837_045_587, frac(237, 256));
        assert!(by_ratio(&b, &c).is_lt());
        assert!(by_ratio(&c, &a).is_lt());
        assert!(by_ratio(&b, &a).is_lt());
        let mut row = vec![
            a, b, c, a, c, b, a, b, c, c, a, b, b, a, c, a, c, b, a, b, c,
        ];
        row.sort_unstable_by(by_ratio);
        assert!(row.windows(2).all(|p| by_ratio(&p[0], &p[1]).is_le()));
    }

    #[test]
    fn selection_prices_as_a_whole_sort_and_forces_soundly() {
        let mut rng = Lcg(0x5eed);
        for case in 0..240 {
            let n = 65 + rng.next(120) as usize;
            // Few distinct costs, so ties at the split are common.
            let cost_range = 1 + rng.next(20);
            let unit = rng.next(2) == 0;
            let with_negatives = rng.next(4) == 0;
            let row: Vec<(i64, i64)> = (0..n)
                .map(|_| {
                    // Weights up to 5, so a split ratio is often not dyadic.
                    let mut a = if unit { 1 } else { 1 + rng.next(5) as i64 };
                    if with_negatives && rng.next(8) == 0 {
                        a = -a;
                    }
                    (a, rng.next(cost_range) as i64 - 2)
                })
                .collect();
            let vars: Vec<KnapsackVar> = row
                .iter()
                .enumerate()
                .map(|(j, &(a_j, c))| KnapsackVar {
                    id: VarId(j as u32),
                    a_j,
                    c_j: ActiveScalar::from(c),
                })
                .collect();
            // Below 8 the prefix orders the row; above it, weighted selection,
            // with the fill anywhere in the row or past its end.
            let residual = if rng.next(2) == 0 {
                rng.next(8) as i64
            } else {
                rng.next(3 * n as u64) as i64
            };
            let p = match rng.next(3) {
                0 => None,
                _ => Some(rng.next(4) as i64),
            };
            let rc_slack = p.map(ActiveScalar::from);
            let (y_whole, forced_whole) = solve(&vars, rc_slack, residual, false);
            let (y_selected, forced_selected) = solve(&vars, rc_slack, residual, true);
            assert_eq!(y_selected, y_whole, "case {case}: dual price");
            for (label, forced) in [("whole", &forced_whole), ("selected", &forced_selected)] {
                for &(j, value) in forced {
                    assert!(
                        forcing_holds(&row, p, residual, j.0 as usize, value),
                        "case {case}: {label} forces x{}={} unsoundly (n={n} residual={residual} p={p:?})",
                        j.0,
                        value as u8,
                    );
                }
            }
        }
    }
}
