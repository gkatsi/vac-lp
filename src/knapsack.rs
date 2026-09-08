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
use crate::model::VarId;
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use crate::ticks::{
    TickCounter,
    costs::{
        KNAPSACK_FALLBACK_ALPHA, KNAPSACK_LINEAR_ALPHA, KNAPSACK_SCAN_ALPHA, KNAPSACK_SORT_ALPHA,
    },
};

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
            });
        } else {
            buffers.transformed.push(TransformedVar {
                id: v.id,
                w_j: v.a_j,
                c_j: v.c_j,
                complemented: false,
                ratio: ratio_parts(v.c_j, v.a_j),
                chosen: false,
            });
        }
    }

    solve_positive_knapsack(
        &mut buffers.transformed,
        rc_slack,
        transformed_residual,
        &mut buffers.forced,
        ticks,
    )
}

fn solve_positive_knapsack(
    vars: &mut [TransformedVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    forced: &mut Vec<(VarId, bool)>,
    ticks: &mut TickCounter,
) -> ActiveScalar {
    debug_assert!(vars.iter().all(|v| v.w_j >= 0));
    let has_complements = vars.iter().any(|v| v.complemented);

    // Four passes over the variables happen between here and the return, and
    // they do not share a shape: the sort is n·log n, two are unconditionally
    // linear, one stops early, and one runs only on a branch. Charging them
    // under a single name is what made the old `knapsack_sort` constant fit no
    // instance but the one it was fitted on. The charges are placed where the
    // work is known to have happened — the sort and the linear passes are
    // certain from here, the other two are charged after they run.
    let n = vars.len() as u64;
    let sort_items = n * (u64::BITS as u64 - n.leading_zeros() as u64);
    charge_span!(
        ticks,
        KNAPSACK_SORT_ALPHA * sort_items,
        "knapsack_sort",
        items = sort_items
    );
    charge_span!(
        ticks,
        KNAPSACK_LINEAR_ALPHA * n,
        "knapsack_linear",
        items = n
    );

    // Order by ratio. When both ratios are representable (always on `Rational`,
    // and the dyadic-friendly case otherwise) compare the precomputed values
    // directly — gcd-free, identical to the pre-refactor sort. Only when a ratio
    // blocked (dyadic, non-dyadic quotient) fall back to the division-free
    // cross-multiplication, which orders the blocked variable correctly instead
    // of dumping it last.
    vars.sort_unstable_by(|a, b| match (a.ratio, b.ratio) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        _ => cmp_ratio(a.c_j, a.w_j, b.c_j, b.w_j),
    });

    let zero = ActiveScalar::zero();
    let mut remaining = residual;
    let mut y_c: Option<ActiveScalar> = None;
    let mut split_idx: Option<usize> = None;
    let mut phase_b_used = false;
    let mut exact_fill_ratio: Option<ActiveScalar> = None;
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
    'scan: for (i, v) in vars.iter_mut().enumerate() {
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
                // Split variable: the dual equals its ratio — materialize here.
                y_c = v.ratio;
                split_idx = Some(i);
                break 'scan;
            }
            v.chosen = true;
            remaining -= contribution;
            if remaining == zero {
                match rc_slack {
                    None => {
                        // Equality: exact fill is the split.
                        y_c = v.ratio;
                        split_idx = Some(i);
                        break 'scan;
                    }
                    Some(_) => {
                        // Inequality: remember the exact-fill ratio and
                        // continue to Phase B — there may be variables
                        // cheap enough to include via slack.
                        exact_fill_ratio = v.ratio;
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
                            y_c = Some(-sp);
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
    let mut exact_fill_force_split: Option<ActiveScalar> = None;
    let y_c = y_c.unwrap_or_else(|| {
        // When Phase B added variables or remaining was negative from the
        // start (without exact fill), the slack is active and the dual is −rc_slack.
        if (phase_b_used || (remaining < zero && exact_fill_ratio.is_none()))
            && let Some(sp) = rc_slack
        {
            return -sp;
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
        let mut lower: Option<ActiveScalar> = None;
        let mut upper: Option<ActiveScalar> = if exact_fill_inactive_slack {
            None
        } else {
            rc_slack
        };

        // The exact-fill ratio (if from a non-complemented variable) is the
        // ratio of the last fully-included variable and provides a lower bound.
        if let Some(efr) = exact_fill_ratio
            && !exact_fill_complemented
        {
            lower = Some(efr);
        }

        for v in vars.iter() {
            let Some(r_i) = v.ratio else {
                continue;
            };
            if v.complemented {
                continue;
            }
            if v.chosen {
                lower = Some(match lower {
                    Some(prev) => prev.max(r_i),
                    None => r_i,
                });
            } else if exact_fill_inactive_slack {
                let phase_b_neutral_or_better = rc_slack
                    .and_then(|sp| r_i.checked_add(sp))
                    .is_some_and(|sum| sum <= zero);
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
            return upper.or(lower).unwrap_or(zero);
        }

        match (upper, lower) {
            (Some(u), Some(l)) if l > u => {
                // Degenerate interval: the chosen variables' lower bound
                // exceeds the upper bound (e.g. from rc_slack). The true
                // dual is at least `lower`; report it so propagation can
                // detect the LpDual conflict.
                l
            }
            (Some(u), _) => u,
            (None, Some(l)) => l,
            (None, None) => zero,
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
            let Some(r_i) = v.ratio else {
                continue;
            };
            let phase_b_neutral = rc_slack
                .and_then(|sp| r_i.checked_add(sp))
                .is_some_and(|sum| sum == zero);
            if r_i == split || phase_b_neutral {
                continue;
            }
            split
        } else if single_complemented_var && used_fallback && v.complemented {
            rc_slack.map_or_else(|| v.ratio.unwrap_or(y_c), |sp| -sp)
        } else {
            y_c
        };
        let y_a = match y_forcing.checked_mul(ActiveScalar::from(v.w_j)) {
            Some(v) => v,
            None => continue,
        };
        let rc_k = match v.c_j.checked_add(-y_a) {
            Some(v) => v,
            None => continue,
        };
        if rc_k > zero {
            forced.push((v.id, v.complemented));
        } else if rc_k < zero {
            forced.push((v.id, !v.complemented));
        }
    }

    y_c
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
/// weight denotes `+∞` (a zero-coefficient variable), ordered last. The i64
/// cross-product can overflow the backend; that case (never reached on the
/// `Rational` instances, which widen through i128) falls back to comparing the
/// materialized ratios with non-representable values ordered last — exactly the
/// pre-refactor `ratio == None` behaviour.
fn cmp_ratio(c_a: ActiveScalar, w_a: i64, c_b: ActiveScalar, w_b: i64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (w_a == 0, w_b == 0) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => match (c_a.checked_mul_int(w_b), c_b.checked_mul_int(w_a)) {
            (Some(l), Some(r)) => l.cmp(&r),
            _ => match (ratio_parts(c_a, w_a), ratio_parts(c_b, w_b)) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            },
        },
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
