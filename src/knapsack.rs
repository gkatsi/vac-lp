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

use num_traits::Zero;
use std::cmp::Ordering;
use std::ops::Range;

#[allow(unused_imports)]
use crate::charge_span;
use crate::model::VarId;
use crate::rational::{
    Rational, checked_add_wide, checked_div_wide, checked_mul_wide, compare as compare_rational,
};
use crate::ticks::{
    TickCounter,
    costs::{KNAPSACK_SORT_ALPHA, KNAPSACK_SORT_BETA},
};

pub struct KnapsackVar {
    pub id: VarId,
    pub a_j: i64,
    pub c_j: Rational,
}

pub struct KnapsackResult {
    pub y_c: Rational,
    /// `true` = force to 1 (rc_knapsack < 0); `false` = force to 0 (rc_knapsack > 0).
    pub forced: Vec<(VarId, bool)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SplitPivotCacheMetrics {
    pub attempts: u64,
    pub hits: u64,
    pub fallbacks: u64,
}

#[derive(Default)]
pub struct KnapsackScratch {
    transformed: Vec<TransformedVar>,
    equal: Vec<usize>,
    complemented_count: usize,
}

pub struct KnapsackOptions<'a> {
    pub cached_split_pivot: &'a mut Option<Rational>,
    pub metrics: &'a mut SplitPivotCacheMetrics,
    pub scratch: &'a mut KnapsackScratch,
}

struct TransformedVar {
    id: VarId,
    w_j: i64,
    c_j: Rational,
    complemented: bool,
    ratio: Option<Rational>,
    chosen: bool,
}

pub fn solve_knapsack(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    ticks: &mut TickCounter,
) -> KnapsackResult {
    let mut cached_split_pivot = None;
    let mut metrics = SplitPivotCacheMetrics::default();
    let mut scratch = KnapsackScratch::default();
    solve_knapsack_with_options(
        vars,
        rc_slack,
        residual,
        ticks,
        KnapsackOptions {
            cached_split_pivot: &mut cached_split_pivot,
            metrics: &mut metrics,
            scratch: &mut scratch,
        },
    )
}

pub fn solve_knapsack_with_cached_split_pivot(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    ticks: &mut TickCounter,
    cached_split_pivot: &mut Option<Rational>,
) -> KnapsackResult {
    let mut metrics = SplitPivotCacheMetrics::default();
    let mut scratch = KnapsackScratch::default();
    solve_knapsack_with_options(
        vars,
        rc_slack,
        residual,
        ticks,
        KnapsackOptions {
            cached_split_pivot,
            metrics: &mut metrics,
            scratch: &mut scratch,
        },
    )
}

pub fn solve_knapsack_with_options(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    ticks: &mut TickCounter,
    options: KnapsackOptions<'_>,
) -> KnapsackResult {
    let KnapsackOptions {
        cached_split_pivot,
        metrics,
        scratch,
    } = options;
    let transformed = &mut scratch.transformed;
    transformed.clear();
    transformed.reserve(vars.len());
    scratch.complemented_count = 0;
    let mut transformed_residual = residual;
    for v in vars {
        if v.a_j < 0 {
            let Some(w_j) = v.a_j.checked_neg() else {
                return KnapsackResult {
                    y_c: rc_slack.unwrap_or_else(Rational::zero),
                    forced: Vec::new(),
                };
            };
            let Some(next_residual) = checked_add_wide(transformed_residual, Rational::from(w_j))
            else {
                return KnapsackResult {
                    y_c: rc_slack.unwrap_or_else(Rational::zero),
                    forced: Vec::new(),
                };
            };
            transformed_residual = next_residual;
            scratch.complemented_count += 1;
            transformed.push(TransformedVar {
                id: v.id,
                w_j,
                c_j: -v.c_j,
                complemented: true,
                ratio: ratio_parts(-v.c_j, w_j),
                chosen: false,
            });
        } else {
            transformed.push(TransformedVar {
                id: v.id,
                w_j: v.a_j,
                c_j: v.c_j,
                complemented: false,
                ratio: ratio_parts(v.c_j, v.a_j),
                chosen: false,
            });
        }
    }

    if let Some(pivot) = *cached_split_pivot {
        metrics.attempts += 1;
        if let Some(result) = try_solve_positive_knapsack_with_cached_split(
            transformed,
            rc_slack,
            transformed_residual,
            pivot,
            &mut scratch.equal,
            scratch.complemented_count,
        ) {
            metrics.hits += 1;
            return result;
        }
        metrics.fallbacks += 1;
    }

    charge_knapsack_sort(ticks, vars.len());
    let (result, split_pivot) = solve_positive_knapsack(
        transformed,
        rc_slack,
        transformed_residual,
        scratch.complemented_count,
    );
    *cached_split_pivot = split_pivot;
    result
}

fn solve_positive_knapsack(
    vars: &mut [TransformedVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    complemented_count: usize,
) -> (KnapsackResult, Option<Rational>) {
    debug_assert!(vars.iter().all(|v| v.w_j >= 0));
    vars.sort_by(compare_transformed_by_ratio);
    finish_positive_knapsack(
        vars,
        rc_slack,
        complemented_count,
        0..vars.len(),
        residual,
        false,
        None,
        false,
        0,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_positive_knapsack(
    vars: &mut [TransformedVar],
    rc_slack: Option<Rational>,
    complemented_count: usize,
    active_range: Range<usize>,
    mut remaining: Rational,
    mut phase_b_used: bool,
    mut exact_fill_ratio: Option<Rational>,
    mut exact_fill_complemented: bool,
    preserve_prefix_len: usize,
) -> (KnapsackResult, Option<Rational>) {
    for v in vars.iter_mut().skip(preserve_prefix_len) {
        v.chosen = false;
    }

    let zero = Rational::zero();
    let mut y_c: Option<Rational> = None;
    let mut split_idx: Option<usize> = None;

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
    'scan: for i in active_range.clone() {
        let v = &mut vars[i];
        let Some(r_i) = v.ratio else {
            break 'scan;
        };
        let contribution = Rational::from(v.w_j);

        if remaining > zero {
            // Phase A: fill the knapsack.
            if contribution > remaining {
                if let Some(sp) = rc_slack {
                    let beneficial_via_slack =
                        checked_add_wide(r_i, sp).is_some_and(|sum| sum <= zero);
                    if beneficial_via_slack {
                        v.chosen = true;
                        remaining -= contribution;
                        phase_b_used = true;
                        continue 'scan;
                    }
                }
                y_c = Some(r_i);
                split_idx = Some(i);
                break 'scan;
            }
            v.chosen = true;
            remaining -= contribution;
            if remaining == zero {
                match rc_slack {
                    None => {
                        // Equality: exact fill is the split.
                        y_c = Some(r_i);
                        split_idx = Some(i);
                        break 'scan;
                    }
                    Some(_) => {
                        // Inequality: remember the exact-fill ratio and
                        // continue to Phase B — there may be variables
                        // cheap enough to include via slack.
                        exact_fill_ratio = Some(r_i);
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
                    // Beneficial iff ratio + rc_slack < 0.
                    let beneficial = checked_add_wide(r_i, sp).is_some_and(|sum| sum < zero);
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

    // ── Determine y_c ──────────────────────────────────────────────────────
    let used_fallback = y_c.is_none();
    let mut exact_fill_force_split: Option<Rational> = None;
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
        let mut lower: Option<Rational> = None;
        let mut upper: Option<Rational> = if exact_fill_inactive_slack {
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
                    Some(prev) => {
                        if compare_rational(prev, r_i) == Ordering::Greater {
                            prev
                        } else {
                            r_i
                        }
                    }
                    None => r_i,
                });
            } else if exact_fill_inactive_slack {
                let phase_b_neutral_or_better = rc_slack
                    .and_then(|sp| checked_add_wide(r_i, sp))
                    .is_some_and(|sum| sum <= zero);
                if phase_b_neutral_or_better {
                    upper = Some(match upper {
                        Some(prev) => {
                            if compare_rational(prev, r_i) == Ordering::Less {
                                prev
                            } else {
                                r_i
                            }
                        }
                        None => r_i,
                    });
                }
            } else {
                upper = Some(match upper {
                    Some(prev) => {
                        if compare_rational(prev, r_i) == Ordering::Less {
                            prev
                        } else {
                            r_i
                        }
                    }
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

    // Fallback / Phase-B / complemented-split prices do not in general pin the
    // reduced-cost sign of complemented literals. Keep the old conservative
    // rule there, but still allow the degenerate single-variable complemented
    // case, which has no ambiguity. Also suppress complemented forcing from a
    // non-complemented split when fully taking that split variable and paying
    // slack is equally good.
    let forced = build_forced(
        vars,
        rc_slack,
        y_c,
        used_fallback,
        phase_b_used,
        split_idx,
        exact_fill_force_split,
        complemented_count,
    );

    let split_pivot = if split_idx.is_some() && !phase_b_used && !used_fallback {
        Some(y_c)
    } else {
        None
    };

    (KnapsackResult { y_c, forced }, split_pivot)
}

#[inline]
fn ratio_parts(c_j: Rational, w_j: i64) -> Option<Rational> {
    if w_j == 0 {
        Some(Rational::from(i64::MAX))
    } else {
        checked_div_wide(c_j, Rational::from(w_j))
    }
}

fn try_solve_positive_knapsack_with_cached_split(
    vars: &mut [TransformedVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    pivot: Rational,
    equal: &mut Vec<usize>,
    complemented_count: usize,
) -> Option<KnapsackResult> {
    let zero = Rational::zero();
    equal.clear();
    equal.reserve(vars.len());
    let mut remaining = residual;

    for (idx, v) in vars.iter_mut().enumerate() {
        v.chosen = false;
        if let Some(r) = v.ratio {
            match compare_rational(r, pivot) {
                Ordering::Less => {
                    v.chosen = true;
                    remaining -= Rational::from(v.w_j);
                }
                Ordering::Equal => equal.push(idx),
                Ordering::Greater => {}
            }
        }
    }

    // A cached split pivot is only valid if every cheaper ratio is still taken
    // fully before the split is reached.
    if remaining <= zero {
        return None;
    }

    let tied_to_slack = rc_slack
        .and_then(|sp| checked_add_wide(pivot, sp))
        .is_some_and(|sum| sum <= zero);

    for &idx in equal.iter() {
        let contribution = Rational::from(vars[idx].w_j);
        if contribution > remaining {
            if tied_to_slack {
                return None;
            }
            let forced = build_forced(
                vars,
                rc_slack,
                pivot,
                false,
                false,
                Some(idx),
                None,
                complemented_count,
            );
            return Some(KnapsackResult { y_c: pivot, forced });
        }

        vars[idx].chosen = true;
        remaining -= contribution;
        if remaining == zero {
            if rc_slack.is_none() {
                let forced = build_forced(
                    vars,
                    rc_slack,
                    pivot,
                    false,
                    false,
                    Some(idx),
                    None,
                    complemented_count,
                );
                return Some(KnapsackResult { y_c: pivot, forced });
            }
            return None;
        }
    }

    None
}

fn charge_knapsack_sort(ticks: &mut TickCounter, len: usize) {
    let n = len as u64;
    if n == 0 {
        return;
    }
    let log2n = u64::BITS as u64 - n.leading_zeros() as u64;
    charge_span!(
        ticks,
        KNAPSACK_SORT_ALPHA * n * log2n + KNAPSACK_SORT_BETA * n,
        "knapsack_sort"
    );
}

fn compare_transformed_by_ratio(a: &TransformedVar, b: &TransformedVar) -> Ordering {
    match (a.ratio, b.ratio) {
        (Some(a), Some(b)) => compare_rational(a, b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_forced(
    vars: &[TransformedVar],
    rc_slack: Option<Rational>,
    y_c: Rational,
    used_fallback: bool,
    phase_b_used: bool,
    split_idx: Option<usize>,
    exact_fill_force_split: Option<Rational>,
    complemented_count: usize,
) -> Vec<(VarId, bool)> {
    let zero = Rational::zero();
    let has_complements = complemented_count > 0;
    let single_complemented_var = vars.len() == 1 && complemented_count == 1;
    let non_complemented_split_has_slack_alternative = split_idx
        .filter(|&i| !vars[i].complemented)
        .and_then(|i| vars[i].ratio)
        .zip(rc_slack)
        .is_some_and(|(r_i, sp)| checked_add_wide(r_i, sp).is_some_and(|sum| sum <= zero));
    let suppress_complement_forcing = has_complements
        && (non_complemented_split_has_slack_alternative
            || ((used_fallback
                || phase_b_used
                || split_idx.is_some_and(|i| vars[i].complemented))
                && !single_complemented_var));

    let mut forced = Vec::new();
    for v in vars {
        if suppress_complement_forcing && v.complemented {
            continue;
        }
        let y_forcing = if let Some(split) = exact_fill_force_split {
            let Some(r_i) = v.ratio else {
                continue;
            };
            let phase_b_neutral = rc_slack
                .and_then(|sp| checked_add_wide(r_i, sp))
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
        let y_a = match checked_mul_wide(y_forcing, Rational::from(v.w_j)) {
            Some(v) => v,
            None => continue,
        };
        let rc_k = match checked_add_wide(v.c_j, -y_a) {
            Some(v) => v,
            None => continue,
        };
        if rc_k > zero {
            forced.push((v.id, v.complemented));
        } else if rc_k < zero {
            forced.push((v.id, !v.complemented));
        }
    }
    forced
}
