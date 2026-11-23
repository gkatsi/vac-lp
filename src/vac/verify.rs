//! Exact checks of the dual state and of the reduced-cost-fixing certificate.
//! Debug and testing facilities; not on the default solve path.

use super::*;

pub(super) fn verify_dual(matrix: &ConstraintMatrix, obj: &[i64], rc: &ReducedCosts, label: &str) {
    crate::trace_scope!("verify_dual");
    use num_bigint::BigInt;
    use num_rational::Ratio as BigRatio;
    type BigRational = BigRatio<BigInt>;

    fn to_big(r: ActiveScalar) -> BigRational {
        let r = to_r(r);
        BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
    }

    let big_zero = BigRational::new(BigInt::from(0i64), BigInt::from(1i64));
    let zero = rzero();
    let nv = obj.len();
    let nc = matrix.num_constraints();

    // 1. Dual feasibility: accumulate Σ_i rc_slack[i] * a_{ij} per variable.
    let mut lhs = vec![big_zero.clone(); nv];
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        let y_i = to_big(rc.rc_slack(i));
        for (j, a_j) in matrix.row(i) {
            lhs[j.0 as usize] += &y_i * BigInt::from(a_j);
        }
    }
    for (j_raw, lhs_j) in lhs.iter_mut().enumerate() {
        let j = VarId(j_raw as u32);
        if let (Some(value), Some(multiplier)) = (rc.fixed_value(j), rc.unit_multiplier(j)) {
            let coeff = if value { 1 } else { -1 };
            *lhs_j += to_big(multiplier) * BigInt::from(coeff);
        }
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        let expected = to_big(rc.rc_signed(j)) + BigRational::from(BigInt::from(obj[j_raw]));
        if lhs[j_raw] != expected {
            crate::debug_eprintln!("[{label}] dual feasibility violated for var {j_raw}:");
            crate::debug_eprintln!(
                "  Σ rc_slack*a = {}, rc_signed + obj = {}",
                lhs[j_raw],
                expected
            );
            crate::debug_eprintln!("  rc_signed = {}, obj = {}", rc.rc_signed(j), obj[j_raw]);
            crate::debug_eprintln!("  diff = {}", &lhs[j_raw] - &expected);
            for ci in 0..nc {
                let ci_id = ConstraintId(ci as u32);
                let y = rc.rc_slack(ci_id);
                if to_r(y) == zero {
                    continue;
                }
                for (vj, a) in matrix.row(ci_id) {
                    if vj.0 as usize == j_raw {
                        let contrib = to_big(y) * BigInt::from(a);
                        crate::debug_eprintln!("  C{}: rc_slack={} * a={} = {}", ci, y, a, contrib);
                    }
                }
            }
            panic!("[{label}] dual feasibility violated for var {j_raw}");
        }
    }

    // 2. Bound correctness:
    //      delta_zero = Σ_i rc_slack[i] * b_i − Σ_j rc0(j) − Σ_j min(obj[j], 0).
    //
    //    The solver minimises a *shifted* objective: a negative coefficient
    //    obj[j] = −a is encoded as a non-negative unary cost a on the complement
    //    (−a·x_j = −a + a·x̄_j). rc0(j) carries that |a| shift but delta_zero does
    //    not (the constant Σ min(obj,0) is added back only when the bound is
    //    reported, see Solver::lower_bound). Subtract it here so the identity holds
    //    for instances with negative objective coefficients; it is 0 otherwise.
    let neg_obj_offset: BigRational = obj
        .iter()
        .filter(|&&o| o < 0)
        .map(|&o| BigRational::from(BigInt::from(o)))
        .sum();
    let mut bound = big_zero.clone();
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        bound += to_big(rc.rc_slack(i)) * BigRational::from(BigInt::from(matrix.rhs(i)));
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        if rc.fixed_value(j) == Some(true) {
            bound += to_big(
                rc.unit_multiplier(j)
                    .expect("materialized fixing has a unit multiplier"),
            );
        }
    }
    for j_raw in 0..nv {
        bound -= to_big(rc.rc0(VarId(j_raw as u32)));
    }
    bound -= neg_obj_offset;

    //    δ_∅ is rounded down where the exact sum does not fit, and the dual
    //    proves `δ_∅ + loss`. The loss is exact while tracked; a rounding
    //    while it was not leaves only `δ_∅ <= bound`.
    let dz = to_big(rc.delta_zero());
    match rc.bound_loss() {
        Some(loss) => assert!(
            &dz + loss == bound,
            "[{label}] bound mismatch: delta_zero={}, rounding loss={}, but dual bound={} (diff={})",
            dz,
            loss,
            bound,
            &dz + loss - &bound,
        ),
        None => assert!(
            dz <= bound,
            "[{label}] bound above the dual's: delta_zero={}, dual bound={} (diff={})",
            dz,
            bound,
            &dz - &bound,
        ),
    }

    // 3. Dual sign: rc_slack[i] >= 0 for inequality constraints.
    for i_raw in 0..nc {
        let i = ConstraintId(i_raw as u32);
        if !matrix.is_equality(i) {
            assert!(
                to_r(rc.rc_slack(i)) >= zero,
                "[{label}] rc_slack[{}] = {} < 0 for inequality constraint",
                i_raw,
                rc.rc_slack(i),
            );
        }
    }
    for j_raw in 0..nv {
        let j = VarId(j_raw as u32);
        if let Some(multiplier) = rc.unit_multiplier(j) {
            assert!(
                to_r(multiplier) >= zero,
                "[{label}] unit multiplier for x{} is {} < 0",
                j_raw,
                multiplier,
            );
        }
    }
}

/// Verify the reduced-cost-fixing certificate at termination (panics on any
/// violation).
///
/// Each [`RcFixGroup`] stores the consistent dual multipliers `slack` that
/// justified one batch of rc-fixings. Consuming the prefix's BC closure from
/// `cert.bc_forced` (a solver fact — no re-propagation, matching the emitter),
/// for each group we, **using only the stored multipliers** (never a stored
/// `rc`/`δ_∅`, which would be vacuous):
///   1. re-derive every signed reduced cost `s[j] = Σ_i slack[i]·a_{ij} − obj[j]`
///      and the folded-LP bound `δ_∅ = Σ_i slack[i]·b'_i − Σ rc0(j) − Σ min(obj,0)`
///      (`b'_i` folds the prefix's BC-forced facts into the RHS, exactly as the
///      live [`verify_dual`] does);
///   2. check dual sign (`slack[i] ≥ 0` for inequalities);
///   3. certify each fixing `(j, v)` by `δ_∅ + rc_{¬v}(j) ≥ ub`, where the
///      forbidden-value cost is `rc0(j) = max(s[j], 0)` if `v=1` else
///      `rc1(j) = max(−s[j], 0)`.
///
/// Like the emitter, this reconstructs only the LP-certifiable part of `δ_∅` from
/// the stored slack; a fixing justified by an integer-banked `δ_∅ > LP_opt` (the
/// Gap-2 residual) is not reconstructible here and still trips the step-3 assert.
pub(super) fn verify_rc_fix_certificate(
    problem: &Problem<'_>,
    obj: &[i64],
    ub: Rational,
    cert: &CertLog,
) {
    use num_bigint::BigInt;
    use num_rational::Ratio as BigRatio;
    type BigRational = BigRatio<BigInt>;

    let to_big = |r: ActiveScalar| -> BigRational {
        let r = to_r(r);
        BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
    };
    let int = |n: i64| BigRational::from(BigInt::from(n));

    let matrix = problem.matrix;
    let nv = obj.len();
    let zero = rzero();
    let big_zero = int(0);
    let ub_big = BigRational::new(BigInt::from(*ub.numer()), BigInt::from(*ub.denom()));

    let mut rc_fixed_count = cert.initial_prefix;

    for (g_idx, group) in cert.groups.iter().enumerate() {
        let label = format!("rc-fix cert group {g_idx}");
        let slack = &group.slack;

        // The groups partition `rc_fixed` in order, so each group's stored prefix
        // marker must equal the rc-fixed count folded by earlier groups.
        assert_eq!(
            group.prefix_len, rc_fixed_count,
            "[{label}] prefix_len {} != folded rc-fixed count {rc_fixed_count}",
            group.prefix_len,
        );

        // 2. Dual sign.
        for (i_raw, &y) in slack.iter().enumerate() {
            let i = ConstraintId(i_raw as u32);
            if !matrix.is_equality(i) {
                assert!(
                    to_r(y) >= zero,
                    "[{label}] slack[{i_raw}] = {y} < 0 for inequality constraint",
                );
            }
        }

        // 1a. Derived signed reduced costs s[j] = Σ_i slack[i]·a_{ij} − obj[j].
        let mut s = vec![big_zero.clone(); nv];
        for (i_raw, &y_s) in slack.iter().enumerate() {
            let y = to_big(y_s);
            for (j, a_j) in matrix.row(ConstraintId(i_raw as u32)) {
                s[j.0 as usize] += &y * BigInt::from(a_j);
            }
        }
        for (j_raw, unit) in group.unit.iter().enumerate() {
            let Some((value, multiplier)) = *unit else {
                continue;
            };
            assert!(
                to_r(multiplier) >= zero,
                "[{label}] unit multiplier for x{j_raw} is negative",
            );
            let coeff = if value { 1 } else { -1 };
            s[j_raw] += to_big(multiplier) * BigInt::from(coeff);
        }
        for (sj, &o) in s.iter_mut().zip(obj.iter()) {
            *sj -= int(o);
        }

        // 1b. Complete certificate value over original and derived unit rows.
        let mut dz = big_zero.clone();
        for (i_raw, &y_s) in slack.iter().enumerate() {
            let i = ConstraintId(i_raw as u32);
            dz += to_big(y_s) * int(matrix.rhs(i));
        }
        for unit in &group.unit {
            if let Some((true, multiplier)) = *unit {
                dz += to_big(multiplier);
            }
        }
        for (j, &o) in obj.iter().enumerate() {
            if s[j] > big_zero {
                dz -= &s[j]; // rc0(j) = max(s[j], 0)
            }
            if o < 0 {
                dz -= int(o);
            }
        }

        // 3. Certify each fixing: δ_∅ + cost-of-forbidden-value ≥ ub.
        for &(j, v) in &group.fixed {
            let sj = &s[j.0 as usize];
            // v=1 ⇒ forbidden value 0 costs rc0 = max(s,0);
            // v=0 ⇒ forbidden value 1 costs rc1 = max(−s,0).
            let cost = if v {
                if *sj > big_zero {
                    sj.clone()
                } else {
                    big_zero.clone()
                }
            } else if *sj < big_zero {
                -sj.clone()
            } else {
                big_zero.clone()
            };
            assert!(
                &dz + &cost >= ub_big,
                "[{label}] fixing x{}={} uncertified: δ_∅={} + rc={} = {} < ub={}",
                j.0,
                v as i32,
                dz,
                cost,
                &dz + &cost,
                ub_big,
            );
        }

        rc_fixed_count += group.fixed.len();
    }
}
