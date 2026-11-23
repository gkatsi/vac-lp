//! Moves of the dual solution when the theta schedule stalls: keeping and
//! restoring the best dual, averaging, and perturbation.

use super::*;

/// The best dual solution a perturbed solve has reached.
pub(super) struct BestDual {
    pub(super) rc: ReducedCosts,
}

/// Keep `rc` as the best dual solution if it is better than `best`.
pub(super) fn keep_best(best: &mut Option<BestDual>, rc: &ReducedCosts) -> bool {
    if best
        .as_ref()
        .is_some_and(|b| b.rc.delta_zero() >= rc.delta_zero())
    {
        return false;
    }
    *best = Some(BestDual { rc: rc.clone() });
    true
}

/// Put the best dual solution back into `rc` if it is better. Variables
/// fixed since it was kept are fixed in it too, each by the unit row that
/// projects the cost of its other value into the bound: a fixing holds
/// whichever dual solution derived it, so the kept one stays valid and only
/// gains. Rows learned since keep multiplier 0.
pub(super) fn restore_best(
    best: &Option<BestDual>,
    rc: &mut ReducedCosts,
    rc_fixed: &[(VarId, bool)],
    crisp_set: &[Option<bool>],
) -> bool {
    let Some(b) = best else { return false };
    let mut kept = b.rc.clone();
    pad_columns(&mut kept, rc);
    let fixed = rc_fixed.iter().copied().chain(
        crisp_set
            .iter()
            .enumerate()
            .filter_map(|(j, v)| v.map(|v| (VarId(j as u32), v))),
    );
    for (j, v) in fixed {
        if kept.fixed_value(j).is_none() {
            kept.bank_forced_value(j, v);
        }
    }
    if kept.delta_zero() <= rc.delta_zero() {
        return false;
    }
    while kept.num_constraints() < rc.num_constraints() {
        kept.push_constraint();
    }
    *rc = kept;
    true
}

/// Give an earlier dual `old` the columns the solve has added since: each
/// has objective 0 and appears only in rows learned after `old` was taken
/// (its defining rows and any later row over it), whose multipliers `old`
/// has as 0, so its reduced cost there is 0.
fn pad_columns(old: &mut ReducedCosts, now: &ReducedCosts) {
    while old.num_vars() < now.num_vars() {
        old.push_variable(0);
    }
}

/// Replace `rc` by the midpoint of `other` and `rc`. Both are first given
/// every fixing the solve now holds (as in [`restore_best`]), so they are
/// dual solutions of the same problem, and so is their midpoint: the row and
/// unit-row multipliers and the reduced costs are linear in the dual, and an
/// inequality's multiplier stays non-negative. Its bound is at least the mean
/// of the two, and more where a free column's reduced cost has opposite signs
/// in the two: the dual objective counts `-max(s_j, 0)` for a reduced cost
/// `s_j`, which is convex, so the midpoint gains `min(|s_a|, |s_b|) / 2`
/// there. Returns how many columns and rows moved, `None` (and `rc`
/// unchanged) when a value does not fit or the fixings disagree.
pub(super) fn average_duals(
    other: &ReducedCosts,
    rc: &mut ReducedCosts,
    rc_fixed: &[(VarId, bool)],
    crisp_set: &[Option<bool>],
    ticks: &mut TickCounter,
) -> Option<u64> {
    let fixed = || {
        rc_fixed.iter().copied().chain(
            crisp_set
                .iter()
                .enumerate()
                .filter_map(|(j, v)| v.map(|v| (VarId(j as u32), v))),
        )
    };
    let mut a = other.clone();
    let mut b = rc.clone();
    pad_columns(&mut a, &b);
    for (j, v) in fixed() {
        for d in [&mut a, &mut b] {
            if d.fixed_value(j).is_none() {
                d.bank_forced_value(j, v);
            }
        }
    }
    while a.num_constraints() < b.num_constraints() {
        a.push_constraint();
    }
    let (nv, nc) = (b.num_vars(), b.num_constraints());
    let n = (nv + nc) as u64;
    charge_span!(
        ticks,
        PERTURB_AVERAGE_ALPHA * n,
        "perturb_average",
        items = n
    );
    let zero = azero();
    let mid =
        |x: ActiveScalar, y: ActiveScalar| x.checked_div_int(2)?.checked_add(y.checked_div_int(2)?);
    let mut out = b.clone();
    let mut moved = 0u64;
    let mut gap = zero;
    for j in (0..nv).map(|j| VarId(j as u32)) {
        let (fa, fb) = (a.fixed_value(j), b.fixed_value(j));
        if fa.is_some() && fb.is_some() && fa != fb {
            return None;
        }
        let (sa, sb) = (a.rc_signed(j), b.rc_signed(j));
        if sa != sb {
            moved += 1;
        }
        out.set_signed(j, mid(sa, sb)?);
        match fa.or(fb) {
            Some(v) => {
                out.materialize_fixing(j, v);
                let ua = a.unit_multiplier(j).unwrap_or(zero);
                let ub = b.unit_multiplier(j).unwrap_or(zero);
                out.set_unit_multiplier(j, mid(ua, ub)?);
            }
            None if (sa > zero && sb < zero) || (sa < zero && sb > zero) => {
                let (ma, mb) = (a.rc_magnitude(j), b.rc_magnitude(j));
                gap = gap.checked_add(ma.min(mb).checked_div_int(2)?)?;
            }
            None => {}
        }
    }
    for i in (0..nc).map(|i| ConstraintId(i as u32)) {
        let (ya, yb) = (a.rc_slack(i), b.rc_slack(i));
        if ya != yb {
            moved += 1;
        }
        out.set_rc_slack(i, mid(ya, yb)?);
    }
    // Each endpoint lies below the bound its dual proves by its loss, so the
    // midpoint lies below the midpoint's by the mean of the two.
    out.set_bound_loss(match (a.bound_loss(), b.bound_loss()) {
        (Some(la), Some(lb)) => Some((la + lb) / num_rational::BigRational::from_integer(2.into())),
        _ => None,
    });
    out.set_delta_zero(mid(a.delta_zero(), b.delta_zero())?);
    out.set_bound(out.bound_plus(gap)?);
    if moved > 0 {
        *rc = out;
    }
    Some(moved)
}

/// `floor(y · 2^bits) / 2^bits`, or `None` if it does not fit.
pub(super) fn floor_to_grid(y: Rational, bits: u32) -> Option<Rational> {
    let scale = 1i128.checked_shl(bits)?;
    let n = i128::from(*y.numer()).checked_mul(scale)?;
    let q = n.div_euclid(i128::from(*y.denom()));
    Some(Rational::new(
        i64::try_from(q).ok()?,
        i64::try_from(scale).ok()?,
    ))
}

/// Move the dual solution off its fixpoint (see [`PerturbOptions`]). Every
/// row step is an exact projection that may lower the bound, so the result
/// is a dual solution like any other. Returns the rows moved.
#[allow(clippy::too_many_arguments)]
pub(super) fn perturb_dual(
    opts: &PerturbOptions,
    rng: &mut crate::queue::QueueRng,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    fix: &mut Fixings<'_>,
    rows: &mut Vec<ConstraintId>,
    ticks: &mut TickCounter,
) -> u64 {
    crate::trace_scope!("perturb");
    let mut moved = 0u64;
    let nc = matrix.num_constraints() as u64;
    charge_span!(ticks, PERTURB_SCAN_ALPHA * nc, "perturb_scan", items = nc);
    rows.clear();
    rows.extend(
        (0..matrix.num_constraints() as u32)
            .map(ConstraintId)
            .filter(|&c| !rc.rc_slack(c).is_zero()),
    );
    if matches!(opts.mode, PerturbMode::Round | PerturbMode::Both) {
        for &c in rows.iter() {
            let y = to_r(rc.rc_slack(c));
            let Some(target) = floor_to_grid(y, opts.grid_bits) else {
                continue;
            };
            let Some(k) = checked_add_wide(target, -y) else {
                continue;
            };
            if k.is_zero() {
                continue;
            }
            let n = matrix.row_len(c) as u64;
            charge_span!(ticks, PERTURB_ROW_ALPHA * n, "perturb_row", items = n);
            if apply_constraint_ept(
                c,
                matrix,
                k,
                rc,
                fix.upper_bound,
                fix.crisp_set,
                fix.set,
                fix.list,
                true,
            ) {
                moved += 1;
                fix.cert.record(rc, matrix.num_constraints(), fix.list);
            }
        }
    }
    if matches!(opts.mode, PerturbMode::Random | PerturbMode::Both) {
        let start = to_r(rc.delta_zero());
        let scale = if start.abs() > Rational::from(1) {
            start.abs()
        } else {
            Rational::from(1)
        };
        let budget = checked_mul_wide(scale, Rational::new(i64::from(opts.loss_ppm), 1_000_000))
            .unwrap_or(scale);
        moved += perturb_random(rng, matrix, rc, fix, rows, ticks, budget, None);
    }
    moved
}

/// The random move of a perturbation: take the rows of `rows` in random
/// order and halve each multiplier, moving it by at most `max_step` when
/// given, until the bound has fallen by `budget`. Returns the rows moved.
#[allow(clippy::too_many_arguments)]
pub(super) fn perturb_random(
    rng: &mut crate::queue::QueueRng,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    fix: &mut Fixings<'_>,
    rows: &mut [ConstraintId],
    ticks: &mut TickCounter,
    budget: Rational,
    max_step: Option<Rational>,
) -> u64 {
    let start = to_r(rc.delta_zero());
    let mut moved = 0u64;
    rng.shuffle(rows);
    for &c in rows.iter() {
        let y = to_r(rc.rc_slack(c));
        if y.is_zero() {
            continue;
        }
        // Half a multiplier need not fit `Ratio<i64>` (an odd numerator over
        // a denominator near the limit); such a row is left where it is.
        let Some(half) = checked_mul_wide(-y, Rational::new(1, 2)) else {
            continue;
        };
        let mut k = ActiveScalar::coarsen_step_toward_zero(half);
        if let Some(m) = max_step
            && k.abs() > m
        {
            k = if k < rzero() { -m } else { m };
        }
        if k.is_zero() {
            continue;
        }
        let n = matrix.row_len(c) as u64;
        charge_span!(ticks, PERTURB_ROW_ALPHA * n, "perturb_row", items = n);
        if apply_constraint_ept(
            c,
            matrix,
            k,
            rc,
            fix.upper_bound,
            fix.crisp_set,
            fix.set,
            fix.list,
            true,
        ) {
            moved += 1;
            // Before the next row moves the dual: see `CertLog::record`.
            fix.cert.record(rc, matrix.num_constraints(), fix.list);
        }
        if checked_add_wide(start, -to_r(rc.delta_zero())).is_none_or(|loss| loss >= budget) {
            break;
        }
    }
    moved
}
