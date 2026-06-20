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
    costs::{KNAPSACK_SORT_ALPHA, KNAPSACK_SORT_BETA},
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

    let n = vars.len() as u64;
    if n > 0 {
        let log2n = u64::BITS as u64 - n.leading_zeros() as u64;
        charge_span!(
            ticks,
            KNAPSACK_SORT_ALPHA * n * log2n + KNAPSACK_SORT_BETA * n,
            "knapsack_sort"
        );
    }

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
    )
}

fn solve_positive_knapsack(
    vars: &mut [TransformedVar],
    rc_slack: Option<ActiveScalar>,
    residual: ActiveScalar,
    forced: &mut Vec<(VarId, bool)>,
) -> ActiveScalar {
    debug_assert!(vars.iter().all(|v| v.w_j >= 0));
    let has_complements = vars.iter().any(|v| v.complemented);

    vars.sort_unstable_by(|a, b| match (a.ratio, b.ratio) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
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
    'scan: for (i, v) in vars.iter_mut().enumerate() {
        let Some(r_i) = v.ratio else {
            break 'scan;
        };
        let contribution = ActiveScalar::from(v.w_j);

        if remaining > zero {
            // Phase A: fill the knapsack.
            if contribution > remaining {
                if let Some(sp) = rc_slack {
                    let beneficial_via_slack = r_i.checked_add(sp).is_some_and(|sum| sum <= zero);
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
                    let beneficial = r_i.checked_add(sp).is_some_and(|sum| sum < zero);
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
        .and_then(|i| vars[i].ratio)
        .zip(rc_slack)
        .is_some_and(|(r_i, sp)| r_i.checked_add(sp).is_some_and(|sum| sum <= zero));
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
