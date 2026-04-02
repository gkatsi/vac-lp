use std::collections::HashMap;
use std::fs;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use vac_lp::knapsack::{KnapsackVar, solve_knapsack, solve_knapsack_with_cached_split_pivot};
use vac_lp::model::VarId;
use vac_lp::rational::{Rational, r, rat};
use vac_lp::ticks::TickCounter;

fn var(id: u32, a_j: i64, c_j: impl Into<vac_lp::rational::Rational>) -> KnapsackVar {
    KnapsackVar {
        id: VarId(id),
        a_j,
        c_j: c_j.into(),
    }
}

fn ticks() -> TickCounter {
    TickCounter::unlimited()
}

fn brute_force_lp_optima(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
) -> Vec<Vec<Rational>> {
    let mut best_cost: Option<Rational> = None;
    let mut optima = Vec::new();
    let zero = r(0);
    let one = r(1);

    let mut record = |assign: Vec<Rational>, cost: Rational| match best_cost {
        None => {
            best_cost = Some(cost);
            optima.push(assign);
        }
        Some(best) if cost < best => {
            best_cost = Some(cost);
            optima.clear();
            optima.push(assign);
        }
        Some(best) if cost == best => optima.push(assign),
        Some(_) => {}
    };

    // Vertices with all x at bounds and slack basic.
    for mask in 0..(1usize << vars.len()) {
        let mut lhs = zero;
        let mut cost = zero;
        let mut assign = Vec::with_capacity(vars.len());
        for (idx, v) in vars.iter().enumerate() {
            let bit = ((mask >> idx) & 1) == 1;
            assign.push(if bit { one } else { zero });
            if bit {
                lhs += Rational::from(v.a_j);
                cost += v.c_j;
            }
        }
        let slack = lhs - residual;
        match rc_slack {
            Some(p) => {
                if slack < zero {
                    continue;
                }
                cost += p * slack;
            }
            None => {
                if slack != zero {
                    continue;
                }
            }
        }
        record(assign, cost);
    }

    // Vertices with one fractional x_t and slack = 0.
    for t in 0..vars.len() {
        let a_t = Rational::from(vars[t].a_j);
        if a_t == zero {
            continue;
        }
        for mask in 0..(1usize << (vars.len() - 1)) {
            let mut lhs = zero;
            let mut cost = zero;
            let mut assign = vec![zero; vars.len()];
            let mut bit_idx = 0usize;
            for j in 0..vars.len() {
                if j == t {
                    continue;
                }
                let bit = ((mask >> bit_idx) & 1) == 1;
                bit_idx += 1;
                assign[j] = if bit { one } else { zero };
                if bit {
                    lhs += Rational::from(vars[j].a_j);
                    cost += vars[j].c_j;
                }
            }
            let x_t = (residual - lhs) / a_t;
            if x_t <= zero || x_t >= one {
                continue;
            }
            assign[t] = x_t;
            cost += vars[t].c_j * x_t;
            record(assign, cost);
        }
    }

    optima
}

fn assert_forcings_match_all_optima(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
) {
    let res = solve_knapsack(vars, rc_slack, residual, &mut ticks());
    let optima = brute_force_lp_optima(vars, rc_slack, residual);
    assert!(!optima.is_empty(), "oracle found no feasible LP vertex");

    for &(id, forced_val) in &res.forced {
        let idx = id.0 as usize;
        assert!(
            optima
                .iter()
                .all(|sol| sol[idx] == if forced_val { r(1) } else { r(0) }),
            "solver forced x{}={} but oracle optimum set is {:?}",
            idx,
            forced_val as u8,
            optima
        );
    }
}

static SPLEX_TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn parse_rational_text(s: &str) -> Rational {
    if let Some((n, d)) = s.trim().split_once('/') {
        rat(n.trim().parse().unwrap(), d.trim().parse().unwrap())
    } else {
        r(s.trim().parse().unwrap())
    }
}

fn soplex_temp_path(ext: &str) -> PathBuf {
    let id = SPLEX_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "vac_lp_knapsack_{}_{}.{}",
        std::process::id(),
        id,
        ext
    ))
}

fn soplex_lp_for_knapsack(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    fixed: Option<(usize, bool)>,
) -> String {
    let mut out = String::new();
    out.push_str("Minimize\n obj:");
    let mut first = true;
    for (idx, v) in vars.iter().enumerate() {
        assert_eq!(
            *v.c_j.denom(),
            1,
            "soplex helper only supports integer objective coefficients"
        );
        let c = *v.c_j.numer();
        if c == 0 {
            continue;
        }
        if !first && c > 0 {
            out.push_str(" +");
        } else {
            out.push(' ');
        }
        out.push_str(&format!(" {} x{}", c, idx));
        first = false;
    }
    if let Some(p) = rc_slack {
        assert_eq!(
            *p.denom(),
            1,
            "soplex helper only supports integer slack coefficients"
        );
        let c = *p.numer();
        if c != 0 {
            if !first && c > 0 {
                out.push_str(" +");
            } else {
                out.push(' ');
            }
            out.push_str(&format!(" {} s", c));
            first = false;
        }
    }
    if first {
        out.push_str(" 0");
    }
    out.push_str("\nSubject To\n c0:");
    let mut first_term = true;
    for (idx, v) in vars.iter().enumerate() {
        let a = v.a_j;
        if a == 0 {
            continue;
        }
        if !first_term && a > 0 {
            out.push_str(" +");
        } else {
            out.push(' ');
        }
        out.push_str(&format!(" {} x{}", a, idx));
        first_term = false;
    }
    if rc_slack.is_some() {
        out.push_str(" - 1 s");
    }
    assert_eq!(
        *residual.denom(),
        1,
        "soplex helper only supports integer residuals"
    );
    out.push_str(&format!(" = {}\nBounds\n", *residual.numer()));
    for idx in 0..vars.len() {
        out.push_str(&format!(" 0 <= x{} <= 1\n", idx));
    }
    if rc_slack.is_some() {
        out.push_str(" 0 <= s\n");
    }
    if let Some((idx, val)) = fixed {
        out.push_str(&format!(" x{} = {}\n", idx, if val { 1 } else { 0 }));
    }
    out.push_str("End\n");
    out
}

fn soplex_exact_solution(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
    fixed: Option<(usize, bool)>,
) -> Option<(Vec<Rational>, Rational)> {
    let lp_path = soplex_temp_path("lp");
    let sol_path = soplex_temp_path("sol");
    let lp = soplex_lp_for_knapsack(vars, rc_slack, residual, fixed);
    fs::write(&lp_path, lp).unwrap();

    let output = Command::new("soplex")
        .arg("--readmode=1")
        .arg("--solvemode=2")
        .arg(format!("-X={}", sol_path.display()))
        .arg(&lp_path)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    let _ = fs::remove_file(&lp_path);

    if stdout.contains("[infeasible]") || stderr.contains("[infeasible]") {
        let _ = fs::remove_file(&sol_path);
        return None;
    }
    assert!(
        output.status.success(),
        "soplex failed:\nstdout:\n{}\nstderr:\n{}",
        stdout,
        stderr
    );

    let mut vals: HashMap<String, Rational> = HashMap::new();
    if let Ok(sol) = fs::read_to_string(&sol_path) {
        for line in sol.lines() {
            let line = line.trim();
            if line.is_empty()
                || line.starts_with("Primal solution")
                || line.starts_with("All other")
            {
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(name), Some(val)) = (parts.next(), parts.next()) {
                vals.insert(name.to_string(), parse_rational_text(val));
            }
        }
    }
    let _ = fs::remove_file(&sol_path);

    let mut assign = vec![r(0); vars.len()];
    for (idx, slot) in assign.iter_mut().enumerate() {
        if let Some(v) = vals.get(&format!("x{}", idx)) {
            *slot = *v;
        }
    }
    let slack = vals.get("s").copied().unwrap_or_else(|| r(0));
    let mut obj = r(0);
    for (idx, v) in vars.iter().enumerate() {
        obj += v.c_j * assign[idx];
    }
    if let Some(p) = rc_slack {
        obj += p * slack;
    }
    Some((assign, obj))
}

fn soplex_exact_forced_values(
    vars: &[KnapsackVar],
    rc_slack: Option<Rational>,
    residual: Rational,
) -> Option<Vec<Option<bool>>> {
    let (_, best) = soplex_exact_solution(vars, rc_slack, residual, None)?;
    let mut forced = vec![None; vars.len()];
    for (idx, slot) in forced.iter_mut().enumerate().take(vars.len()) {
        let zero_obj =
            soplex_exact_solution(vars, rc_slack, residual, Some((idx, false))).map(|(_, obj)| obj);
        let one_obj =
            soplex_exact_solution(vars, rc_slack, residual, Some((idx, true))).map(|(_, obj)| obj);
        *slot = match (zero_obj, one_obj) {
            (Some(z), Some(o)) if z == best && o != best => Some(false),
            (Some(z), Some(o)) if o == best && z != best => Some(true),
            (Some(_), Some(_)) => None,
            (Some(z), None) if z == best => Some(false),
            (None, Some(o)) if o == best => Some(true),
            _ => None,
        };
    }
    Some(forced)
}

// ── Empty / trivial cases ─────────────────────────────────────────────────────

#[test]
fn empty_vars_residual_zero() {
    // No variables, residual=0. y_c=0, no forcings.
    let res = solve_knapsack(&[], Some(r(0)), r(0), &mut ticks());
    assert_eq!(res.y_c, r(0));
    assert!(res.forced.is_empty());
}

#[test]
fn single_var_is_split_not_forced() {
    // a=1, c=1, rc_slack=2, residual=1
    // ratio c/a = 1 < rc_slack=2 → x0 is the split variable.
    // y_c = ratio at split = 1.
    // rc_knapsack(x0) = 1 - 1*1 = 0 → at split, not forced.
    let res = solve_knapsack(&[var(0, 1, r(1))], Some(r(2)), r(1), &mut ticks());
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.is_empty());
}

#[test]
fn single_var_above_slack_forced_to_zero() {
    // a=1, c=3, rc_slack=2, residual=0.
    // remaining=0 → slack boundary. y_c=2.
    // rc_knapsack(x0) = 3 - 2*1 = 1 > 0 → forced to 0.
    let res = solve_knapsack(&[var(0, 1, r(3))], Some(r(2)), r(0), &mut ticks());
    assert_eq!(res.y_c, r(2));
    assert_eq!(res.forced, vec![(VarId(0), false)]);
}

#[test]
fn single_var_required_is_split() {
    // a=1, c=3, rc_slack=2, residual=1.
    // lhs_max=1=residual: x0 is the only way to fill; it is the split variable.
    // y_c=3, rc_knapsack=0 → not forced.
    let res = solve_knapsack(&[var(0, 1, r(3))], Some(r(2)), r(1), &mut ticks());
    assert_eq!(res.y_c, r(3));
    assert!(res.forced.is_empty());
}

// ── Multi-variable examples ───────────────────────────────────────────────────

#[test]
fn two_vars_one_forced() {
    // a=[1,1], c=[1,3], rc_slack=2, residual=1
    // Sorted by ratio: x0 (ratio=1) < x1 (ratio=3).
    // x0 ratio 1 < rc_slack 2 → set x0=1. Residual satisfied.
    // y_c = ratio at split = 1.
    // rc_knapsack(x0) = 1 - 1*1 = 0  (not forced either way — at split)
    // rc_knapsack(x1) = 3 - 1*1 = 2 > 0 → forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(3))],
        Some(r(2)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
    // x1 forced to 0, x0 is split (rc_knapsack=0, not forced)
    assert!(res.forced.contains(&(VarId(1), false)));
    assert!(!res.forced.iter().any(|&(id, _)| id == VarId(0)));
}

#[test]
fn all_vars_below_slack_price_forced_to_one() {
    // a=[1,1,1], c=[1,1,1], rc_slack=2, residual=2
    // All ratios = 1 < rc_slack = 2. Greedily set all to 1: fills 3 > 2.
    // Split at some variable; y_c = 1.
    // After filling 2, split variable has rc_knapsack = 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(1)), var(2, 1, r(1))],
        Some(r(2)),
        r(2),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
}

#[test]
fn slack_absorbs_all() {
    // a=[1,1], c=[3,4], rc_slack=2, residual=0.
    // remaining=0 → slack boundary. y_c=2.
    // Both forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(3)), var(1, 1, r(4))],
        Some(r(2)),
        r(0),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(2));
    assert!(res.forced.contains(&(VarId(0), false)));
    assert!(res.forced.contains(&(VarId(1), false)));
}

// ── Equality constraint (rc_slack = None = +∞) ───────────────────────────────

#[test]
fn equality_y_c_positive() {
    // Equality: no slack. a=[1,1], c=[1,3], residual=1.
    // Sorted by ratio: x0(1), x1(3). No slack boundary.
    // Set x0=1 → fills 1 = residual. Split at x0, y_c = 1.
    // rc_knapsack(x1) = 3 - 1*1 = 2 > 0 → forced to 0.
    let res = solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(3))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.contains(&(VarId(1), false)));
}

#[test]
fn equality_y_c_negative() {
    // Equality: no slack. a=[1,1], c=[-1,-1], residual=1.
    // c/a ratio = -1 for both. No slack boundary.
    // Both have negative cost → always prefer to set to 1.
    // Setting both to 1 gives LHS=2 > residual=1. Need fractional.
    // y_c = -1 (split variable ratio). Both rc_knapsack = -1 - (-1)*1 = 0.
    // Actually with residual=1, we need exactly 1 unit.
    // After filling residual with one variable (x0=1), remaining = 0.
    // y_c = c_j/a_j at split = -1. x1: rc_knapsack = -1 - (-1)*1 = 0 → not forced.
    let res = solve_knapsack(
        &[var(0, 1, r(-1)), var(1, 1, r(-1))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(-1));
}

#[test]
fn equality_y_c_negative_forces_one() {
    // Equality: a=[1,1], c=[-2, 1], residual=1.
    // Ratios: x0=-2, x1=1. Sorted: x0(-2) < x1(1).
    // No slack. Set x0=1 → fills 1 = residual. y_c = -2.
    // rc_knapsack(x1) = 1 - (-2)*1 = 3 > 0 → forced to 0.
    // rc_knapsack(x0) = -2 - (-2)*1 = 0 → split, not forced.
    let res = solve_knapsack(
        &[var(0, 1, r(-2)), var(1, 1, r(1))],
        None,
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(-2));
    assert!(res.forced.contains(&(VarId(1), false)));
    assert!(!res.forced.iter().any(|&(id, _)| id == VarId(0)));
}

// ── Fractional rational costs ─────────────────────────────────────────────────

#[test]
fn fractional_rc_slack() {
    // a=[1,1], c=[rat(1,2), rat(3,2)], rc_slack=1, residual=1
    // Ratios: x0=1/2, x1=3/2. rc_slack=1.
    // x0 ratio 1/2 < 1 → set x0=1, fills 1. y_c = 1/2.
    // x1 ratio 3/2 > 1 → rc_knapsack = 3/2 - 1/2 = 1 > 0 → forced 0.
    let res = solve_knapsack(
        &[var(0, 1, rat(1, 2)), var(1, 1, rat(3, 2))],
        Some(r(1)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, rat(1, 2));
    assert!(res.forced.contains(&(VarId(1), false)));
}

// ── Negative coefficient a_j ─────────────────────────────────────────────────

#[test]
fn negative_coeff_forced_to_one() {
    // a=[-1], c=[1], rc_slack=2, residual=-1
    // Ratio c/a = 1/(-1) = -1. Slack ratio = -rc_slack = -2.
    // ratio(-1) > slack_ratio(-2) → var is better to set to 0 than use slack?
    // Hmm. Let me think again. residual=-1 means Σ a_j x_j = -1.
    // x0: a=-1, setting x0=1 gives LHS=-1 = residual.
    // rc_knapsack(x0) = c - y_c*a = 1 - y_c*(-1) = 1 + y_c.
    // y_c is the ratio at split = c/a = -1.
    // rc_knapsack = 1 + (-1) = 0 → split, not forced.
    // Actually: let me think about what the right answer is.
    // The LP: min x0 s.t. -x0 - s = -1, s>=0, 0<=x0<=1.
    // -x0 - s = -1 → x0 + s = 1.
    // Cost = x0 + 2*s (rc_slack=2). Min at x0=1, s=0. Cost=1.
    // x0 is the split variable, so it is not forced.
    assert_forcings_match_all_optima(&[var(0, -1, r(1))], Some(r(2)), r(-1));
}

#[test]
fn negative_coeff_forced_to_zero() {
    // a=[-1], c=[3], rc_slack=2, residual=0
    // LP: min 3*x0 s.t. -x0 - s = 0, s>=0.
    // x0 + s = 0 → both = 0. Cost = 0.
    // x0 forced to 0 (only feasible). Slack s=0.
    // Ratio c/a = 3/(-1) = -3. Slack ratio = -2.
    // -3 < -2 → var is cheaper than slack in terms of ratio...
    // Setting x0=1: LHS=-1, need s=-1 < 0. Infeasible.
    // Actually residual=0, a=-1: setting x0=1 gives LHS=-1, needs s=1 to satisfy -1-s=0? No, -x0-s=residual=0 → s=-x0. s≥0 forces x0≤0, so x0=0.
    // So x0=0 is the only feasible. rc_knapsack(x0)=? y_c=?
    // x0=0 is the only feasible 0/1 value, so it must be forced to 0.
    assert_forcings_match_all_optima(&[var(0, -1, r(3))], Some(r(2)), r(0));
}

#[test]
fn mixed_sign_zero_balance_uses_zero_dual_price() {
    // a=[-1,+1], c=[0,0], rc_slack=1616, residual=0.
    // The feasible zero-cost corner is x0=x1=s=0, so the dual price must lie in
    // [0, 0]. In particular y_c must be 0, not rc_slack, and no variable is forced.
    let res = solve_knapsack(
        &[var(0, -1, r(0)), var(1, 1, r(0))],
        Some(r(1616)),
        r(0),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(0));
    assert!(res.forced.is_empty());
}

#[test]
fn mixed_sign_active_slack_keeps_slack_dual_price() {
    // a=[-2,+1], c=[0,-2], rc_slack=0, residual=-2.
    // The optimum has x1=1, x0=0, s=1. Since slack is active, complementary
    // slackness pins y_c to rc_slack = 0.
    let res = solve_knapsack(
        &[var(0, -2, r(0)), var(1, 1, r(-2))],
        Some(r(0)),
        r(-2),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(0));
    assert_eq!(res.forced, vec![(VarId(1), true)]);
}

#[test]
fn mixed_sign_equality_zero_balance_uses_shared_ratio() {
    // Equality: a=[-1,+1], c=[1,1], residual=0.
    // The positive variable is forced to 0.
    assert_forcings_match_all_optima(&[var(0, -1, r(1)), var(1, 1, r(1))], None, r(0));
}

#[test]
fn mixed_sign_fractional_split_uses_fractional_ratio() {
    // a=[-1,+2], c=[0,1], rc_slack=3, residual=1.
    // The optimum uses the +2 variable fractionally, so y must be the split
    // ratio c/a = 1/2.
    let res = solve_knapsack(
        &[var(0, -1, r(0)), var(1, 2, r(1))],
        Some(r(3)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, rat(1, 2));
    assert_eq!(res.forced, vec![(VarId(0), false)]);
}

#[test]
fn mixed_sign_positive_then_negative_does_not_force_wrong_way() {
    // a=[+1,-1], c=[-1,0], rc_slack=5, residual=1.
    // The optimum is x0=1, x1=0, s=0. In particular x1 must not be forced to 1.
    assert_forcings_match_all_optima(&[var(0, 1, r(-1)), var(1, -1, r(0))], Some(r(5)), r(1));
}

#[test]
fn mixed_sign_exact_fill_after_complement_does_not_force_x0_to_one() {
    // Reviewer witness:
    //   a=[-2,+1], c=[0,-3], rc_slack=0, residual=-1
    //
    // In the original LP, the optimum forces only x1=1. x0 is not forced to 1.
    // The transformed all-positive row reaches exact fill after complementing x0,
    // which should not be treated as a true split at ratio -3.
    assert_forcings_match_all_optima(&[var(0, -2, r(0)), var(1, 1, r(-3))], Some(r(0)), r(-1));
}

#[test]
fn complemented_fractional_equality_returns_split_without_forcing() {
    // Reviewer witness:
    //   -3*x = -2, c=-3
    //
    // The unique feasible point is x=2/3, so the transformed complemented
    // variable is fractional. solve_knapsack must return the split price and
    // must not force the variable.
    let res = solve_knapsack(&[var(0, -3, r(-3))], None, r(-2), &mut ticks());
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.is_empty());
}

#[test]
fn complemented_fractional_inequality_returns_split_without_forcing() {
    // Reviewer witness:
    //   -3*x - s = -2, c=-3, rc_slack=0
    //
    // The unique LP optimum is x=2/3, s=0. The complemented variable is the
    // split variable and must not be forced to a bound.
    let res = solve_knapsack(&[var(0, -3, r(-3))], Some(r(0)), r(-2), &mut ticks());
    assert_eq!(res.y_c, r(1));
    assert!(res.forced.is_empty());
}

#[test]
fn complemented_interval_reconstruction_does_not_force_x1_to_zero() {
    // Reviewer witness:
    //   a=[-2,-2], c=[-2,0], rc_slack=0, residual=-2
    //
    // The unique optimum is x0=1, x1=0. Reconstructing y_c from the transformed
    // row must not collapse the admissible interval to the wrong endpoint.
    assert_forcings_match_all_optima(&[var(0, -2, r(-2)), var(1, -2, r(0))], Some(r(0)), r(-2));
}

#[test]
fn complemented_active_slack_does_not_force_x_to_zero() {
    // Reviewer witness:
    //   -2*x - s = -3, c=-3, rc_slack=2
    //
    // The unique optimum is x=1, s=1. The mixed-sign reconstruction must not
    // snap y_c to rc_slack and force x=0.
    assert_forcings_match_all_optima(&[var(0, -2, r(-3))], Some(r(2)), r(-3));
}

#[test]
fn complemented_exact_fill_does_not_force_optional_var() {
    // Reviewer witness:
    //   a=[-3,-3], c=[0,1], rc_slack=0, residual=-3
    //
    // Both (x0,x1)=(0,0) and (1,0) are optimal, so x0 is not forced. Picking
    // the wrong endpoint after exact complemented fill incorrectly forces x0=1.
    assert_forcings_match_all_optima(&[var(0, -3, r(0)), var(1, -3, r(1))], Some(r(0)), r(-3));
}

#[test]
fn complemented_zero_balance_does_not_force_all_vars_to_one() {
    // Search-derived witness:
    //   a=[-3,-3], c=[-3,-3], rc_slack=0, residual=0
    //
    // The unique optimum is x0=0, x1=0. The current complemented-row interval
    // reconstruction incorrectly returns y_c=0 and forces both variables to 1.
    assert_forcings_match_all_optima(&[var(0, -3, r(-3)), var(1, -3, r(-3))], Some(r(0)), r(0));
}

#[test]
fn complemented_interval_reconstruction_does_not_force_second_var_to_one() {
    // Search-derived current counterexample:
    //   a=[-3,-2], c=[1,0], rc_slack=0, residual=-3
    //
    // The LP optimum set is {(x0,x1)=(0,0), (0,1)}. The current mixed-sign
    // reconstruction returns y_c=-1/3 and incorrectly forces x1=1.
    assert_forcings_match_all_optima(&[var(0, -3, r(1)), var(1, -2, r(0))], Some(r(0)), r(-3));
}

#[test]
fn complemented_exact_fill_equality_keeps_exact_bound() {
    // Reviewer witness:
    //   -3*x = -3, c=1
    //
    // The only feasible/optimal point is x=1.
    assert_forcings_match_all_optima(&[var(0, -3, r(1))], None, r(-3));
}

#[test]
fn complemented_split_price_does_not_force_other_literal() {
    // Reviewer witness:
    //   -3*x0 + x1 - s = -2, c=[1,0], rc_slack=0
    //
    // The transformed row splits on xbar0, but x1 is not fixed:
    // both x1=0 and x1=1 are optimal.
    assert_forcings_match_all_optima(&[var(0, -3, r(1)), var(1, 1, r(0))], Some(r(0)), r(-2));
}

#[test]
fn normalization_handles_i64_min_without_panicking() {
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = solve_knapsack(&[var(0, i64::MIN, r(0))], Some(r(0)), r(0), &mut ticks());
    }));
    assert!(res.is_ok(), "mixed-sign normalization panicked on i64::MIN");
}

#[test]
fn normalization_handles_residual_shift_overflow_without_panicking() {
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = solve_knapsack(&[var(0, -i64::MAX, r(0))], Some(r(0)), r(1), &mut ticks());
    }));
    assert!(
        res.is_ok(),
        "mixed-sign normalization panicked on residual + |a^-| overflow"
    );
}

#[test]
fn complemented_var_not_forced_from_unrelated_non_complemented_split() {
    // Reviewer witness:
    //   -x0 + 2x1 >= 0, c=[0,-4], rc_slack=0
    //
    // Both (x0,x1)=(0,1) and (1,1) are optimal, so x0 is not forced.
    assert_forcings_match_all_optima(&[var(0, -1, r(0)), var(1, 2, r(-4))], Some(r(0)), r(0));
}

#[test]
fn fallback_retains_valid_complemented_forcing() {
    // Reviewer witness:
    //   -3*x >= -4, c=4, rc_slack=1
    //
    // The unique LP optimum is x=0, so the complemented variable must still
    // be forceable even though the row goes through the fallback/Phase-B path.
    let res = solve_knapsack(&[var(0, -3, r(4))], Some(r(1)), r(-4), &mut ticks());
    assert_eq!(res.forced, vec![(VarId(0), false)]);
}

#[test]
fn overshooting_beneficial_var_is_taken_fully_with_slack() {
    // Search-derived SoPlex witness:
    //   x0 + 2*x1 - s = 1, c=[-1,-4], rc_slack=0
    //
    // The unique optimum is x0=1, x1=1, s=2. Splitting on x1 at ratio -2 is
    // wrong here because taking x1 fully and paying slack is strictly better.
    assert_forcings_match_all_optima(&[var(0, 1, r(-1)), var(1, 2, r(-4))], Some(r(0)), r(1));
}

#[test]
fn complemented_split_still_forces_non_complemented_var_when_sound() {
    // Reviewer witness:
    //   -3*x0 + x1 - s = -2, c=[-5,2], rc_slack=0
    //
    // The optimum is x0=2/3, x1=0. Even though the transformed row splits on
    // the complemented variable xbar0, the non-complemented variable x1 is
    // still provably forced to 0.
    let res = solve_knapsack(
        &[var(0, -3, r(-5)), var(1, 1, r(2))],
        Some(r(0)),
        r(-2),
        &mut ticks(),
    );
    assert!(
        res.forced.contains(&(VarId(1), false)),
        "expected x1=0 forcing, got {:?} with y_c={:?}",
        res.forced,
        res.y_c
    );
    assert_forcings_match_all_optima(&[var(0, -3, r(-5)), var(1, 1, r(2))], Some(r(0)), r(-2));
}

#[test]
fn complemented_exact_fill_still_forces_non_complemented_var_when_sound() {
    // Reviewer witness:
    //   -3*x0 + x1 - s = 0, c=[-5,2], rc_slack=0
    //
    // The transformed row exact-fills on xbar0, but x1 remains provably fixed
    // to 0 and should still be forced.
    let res = solve_knapsack(
        &[var(0, -3, r(-5)), var(1, 1, r(2))],
        Some(r(0)),
        r(0),
        &mut ticks(),
    );
    assert!(
        res.forced.contains(&(VarId(1), false)),
        "expected x1=0 forcing, got {:?} with y_c={:?}",
        res.forced,
        res.y_c
    );
    assert_forcings_match_all_optima(&[var(0, -3, r(-5)), var(1, 1, r(2))], Some(r(0)), r(0));
}

#[test]
fn brute_force_oracle_matches_small_mixed_sign_rows() {
    let cases: Vec<(Vec<KnapsackVar>, Rational, Rational)> = vec![
        (vec![var(0, -1, r(0)), var(1, 1, r(0))], r(5), r(0)),
        (vec![var(0, -2, r(0)), var(1, 1, r(-2))], r(0), r(-2)),
        (vec![var(0, -1, r(0)), var(1, 2, r(1))], r(3), r(1)),
        (vec![var(0, -1, r(1)), var(1, 1, r(-1))], r(2), r(0)),
        (vec![var(0, 1, r(-1)), var(1, -1, r(0))], r(5), r(1)),
        (vec![var(0, -2, r(0)), var(1, 1, r(-3))], r(0), r(-1)),
        (vec![var(0, -2, r(-2)), var(1, -2, r(0))], r(0), r(-2)),
        (vec![var(0, -3, r(-3)), var(1, -3, r(-3))], r(0), r(0)),
        (vec![var(0, -3, r(1)), var(1, -2, r(0))], r(0), r(-3)),
    ];

    for (vars, rc_slack, residual) in cases {
        assert_forcings_match_all_optima(&vars, Some(rc_slack), residual);
    }
}

// ── Phase B (remaining ≤ 0, slack active) ───────────────────────────────────

#[test]
fn phase_b_does_not_force_unchosen_var_to_one() {
    // a=[1], c=[1], rc_slack=2, residual=0.
    //
    // LP: min x + 2s, s.t. x - s = 0 → s = x. Cost = 3x.
    // Optimal: x=0. The variable's effective cost including slack is
    // c + rc_slack·w = 1 + 2 = 3 > 0, so it should NOT be added.
    assert_forcings_match_all_optima(&[var(0, 1, r(1))], Some(r(2)), r(0));
}

#[test]
fn phase_b_multi_var_does_not_force_cheap_var_to_one() {
    // a=[1,1], c=[0,2], rc_slack=1, residual=0.
    //
    // LP: min 0·x0 + 2·x1 + s, s.t. x0 + x1 - s = 0. Cost = x0 + 3x1.
    // Optimal: x0=x1=0.
    assert_forcings_match_all_optima(&[var(0, 1, r(0)), var(1, 1, r(2))], Some(r(1)), r(0));
}

#[test]
fn exact_fill_continues_to_phase_b_when_beneficial() {
    // a=[1,1], c=[-5,-4], rc_slack=2, residual=1.
    //
    // Phase A fills with var0 (ratio -5, exact fill). But var1 (ratio -4)
    // has effective slack cost c + P·w = -4 + 2 = -2 < 0, so it should
    // also be included. Optimal: x0=x1=1, s=1, cost=-7.
    assert_forcings_match_all_optima(&[var(0, 1, r(-5)), var(1, 1, r(-4))], Some(r(2)), r(1));
}

#[test]
fn mixed_sign_phase_b_does_not_force_non_comp_var_wrong() {
    // a=[-1,+1], c=[1,-2], rc_slack=3, residual=-5.
    //
    // The non-complemented variable (x1, ratio=-2) has effective cost
    // c + P·w = -2 + 3 = 1 > 0 and must NOT be included via Phase B.
    // Optimal: x0=1, x1=0, s=4, cost=13.
    assert_forcings_match_all_optima(&[var(0, -1, r(1)), var(1, 1, r(-2))], Some(r(3)), r(-5));
}

#[test]
fn brute_force_oracle_phase_b_sweep() {
    // Systematic sweep of small instances that exercise Phase B
    // (residual ≤ 0 or exact fill with rc_slack > 0).
    for &rc_slack in &[0i64, 1, 2, 3] {
        for &residual in &[-2i64, -1, 0, 1] {
            for &a0 in &[-2i64, -1, 1, 2] {
                for &c0 in &[-3i64, -1, 0, 1, 3] {
                    let vars = vec![var(0, a0, r(c0))];
                    if !brute_force_lp_optima(&vars, Some(r(rc_slack)), r(residual)).is_empty() {
                        assert_forcings_match_all_optima(&vars, Some(r(rc_slack)), r(residual));
                    }
                }
            }
            for &a0 in &[-1i64, 1] {
                for &c0 in &[-3i64, 0, 1] {
                    for &a1 in &[-1i64, 1] {
                        for &c1 in &[-3i64, 0, 1] {
                            let vars = vec![var(0, a0, r(c0)), var(1, a1, r(c1))];
                            if !brute_force_lp_optima(&vars, Some(r(rc_slack)), r(residual))
                                .is_empty()
                            {
                                assert_forcings_match_all_optima(
                                    &vars,
                                    Some(r(rc_slack)),
                                    r(residual),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn debug_sweep_isolate() {
    // Find which 2-var case in the sweep fails.
    for &rc_slack in &[0i64, 1, 2, 3] {
        for &residual in &[-2i64, -1, 0, 1] {
            for &a0 in &[-1i64, 1] {
                for &c0 in &[-3i64, 0, 1] {
                    for &a1 in &[-1i64, 1] {
                        for &c1 in &[-3i64, 0, 1] {
                            let vars = vec![var(0, a0, r(c0)), var(1, a1, r(c1))];
                            let res =
                                solve_knapsack(&vars, Some(r(rc_slack)), r(residual), &mut ticks());
                            let optima =
                                brute_force_lp_optima(&vars, Some(r(rc_slack)), r(residual));
                            if optima.is_empty() {
                                continue;
                            }
                            for &(id, forced_val) in &res.forced {
                                let idx = id.0 as usize;
                                let ok = optima
                                    .iter()
                                    .all(|sol| sol[idx] == if forced_val { r(1) } else { r(0) });
                                if !ok {
                                    panic!(
                                        "FAIL: rc_slack={} residual={} a=[{},{}] c=[{},{}] forced x{}={} optima={:?} y_c={:?}",
                                        rc_slack,
                                        residual,
                                        a0,
                                        a1,
                                        c0,
                                        c1,
                                        idx,
                                        forced_val as u8,
                                        optima,
                                        res.y_c
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "expensive; compares forced values against SoPlex exact solves"]
fn search_small_mixed_sign_rows_against_soplex_exact() {
    if Command::new("soplex").arg("-v0").output().is_err() {
        return;
    }
    for &rc_slack in &[0i64, 1, 2] {
        for &residual in &[-3i64, -2, -1, 0, 1] {
            for &a0 in &[-3i64, -2, -1, 1, 2, 3] {
                for &c0 in &[-4i64, -1, 0, 1, 4] {
                    let vars1 = vec![var(0, a0, r(c0))];
                    if let Some(exact) =
                        soplex_exact_forced_values(&vars1, Some(r(rc_slack)), r(residual))
                    {
                        let got =
                            solve_knapsack(&vars1, Some(r(rc_slack)), r(residual), &mut ticks());
                        for &(id, val) in &got.forced {
                            assert_eq!(
                                exact[id.0 as usize],
                                Some(val),
                                "soplex mismatch: rc_slack={} residual={} vars={:?} forced={:?} exact={:?}",
                                rc_slack,
                                residual,
                                vars1.iter().map(|v| (v.a_j, v.c_j)).collect::<Vec<_>>(),
                                got.forced,
                                exact
                            );
                        }
                    }
                    for &a1 in &[-2i64, -1, 1, 2] {
                        for &c1 in &[-4i64, -1, 0, 1, 4] {
                            let vars2 = vec![var(0, a0, r(c0)), var(1, a1, r(c1))];
                            if let Some(exact) =
                                soplex_exact_forced_values(&vars2, Some(r(rc_slack)), r(residual))
                            {
                                let got = solve_knapsack(
                                    &vars2,
                                    Some(r(rc_slack)),
                                    r(residual),
                                    &mut ticks(),
                                );
                                for &(id, val) in &got.forced {
                                    assert_eq!(
                                        exact[id.0 as usize],
                                        Some(val),
                                        "soplex mismatch: rc_slack={} residual={} vars={:?} forced={:?} exact={:?}",
                                        rc_slack,
                                        residual,
                                        vars2.iter().map(|v| (v.a_j, v.c_j)).collect::<Vec<_>>(),
                                        got.forced,
                                        exact
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
#[ignore = "expensive; compares equality-row forcing against SoPlex exact solves"]
fn search_small_mixed_sign_equalities_against_soplex_exact() {
    if Command::new("soplex").arg("-v0").output().is_err() {
        return;
    }
    for &residual in &[-3i64, -2, -1, 0, 1, 2, 3] {
        for &a0 in &[-3i64, -2, -1, 1, 2, 3] {
            for &c0 in &[-4i64, -1, 0, 1, 4] {
                let vars1 = vec![var(0, a0, r(c0))];
                if let Some(exact) = soplex_exact_forced_values(&vars1, None, r(residual)) {
                    let got = solve_knapsack(&vars1, None, r(residual), &mut ticks());
                    for &(id, val) in &got.forced {
                        assert_eq!(
                            exact[id.0 as usize],
                            Some(val),
                            "soplex mismatch: residual={} vars={:?} forced={:?} exact={:?}",
                            residual,
                            vars1.iter().map(|v| (v.a_j, v.c_j)).collect::<Vec<_>>(),
                            got.forced,
                            exact
                        );
                    }
                }
            }
        }
    }
}

// ── Tick counter is charged ───────────────────────────────────────────────────

#[test]
fn ticks_charged() {
    let mut t = TickCounter::new(u64::MAX);
    solve_knapsack(
        &[var(0, 1, r(1)), var(1, 1, r(2))],
        Some(r(3)),
        r(1),
        &mut t,
    );
    assert!(t.elapsed() > 0);
}

// ── Ordering invariant: input order should not matter ────────────────────────

#[test]
fn result_independent_of_input_order() {
    // Same vars in different order → same y_c and same forced set.
    let v1 = vec![var(0, 1, r(1)), var(1, 1, r(3)), var(2, 1, r(2))];
    let v2 = vec![var(2, 1, r(2)), var(0, 1, r(1)), var(1, 1, r(3))];
    let r1 = solve_knapsack(&v1, Some(r(4)), r(1), &mut ticks());
    let r2 = solve_knapsack(&v2, Some(r(4)), r(1), &mut ticks());
    assert_eq!(r1.y_c, r2.y_c);
    let mut f1: Vec<_> = r1.forced.clone();
    let mut f2: Vec<_> = r2.forced.clone();
    f1.sort();
    f2.sort();
    assert_eq!(f1, f2);
}

// ── Worked example from §2.9 ─────────────────────────────────────────────────

#[test]
fn worked_example_initial_propagation() {
    // From §2.9: F0IC propagation at start.
    // C1: x1+x2+x3 - s1 = 1. All free, c_j=0 for x_j, rc_slack[C1]=0.
    // Knapsack: a=[1,1,1], c=[0,0,0], rc_slack=0, residual=1.
    // All ratios = 0 = rc_slack. Slack boundary = ratio 0.
    // All vars at boundary → y_c = 0, no forcings.
    let res = solve_knapsack(
        &[var(0, 1, r(0)), var(1, 1, r(0)), var(2, 1, r(0))],
        Some(r(0)),
        r(1),
        &mut ticks(),
    );
    assert_eq!(res.y_c, r(0));
    assert!(res.forced.is_empty());
}

#[test]
fn cached_split_pivot_matches_full_solver() {
    let vars = [var(0, 2, r(1)), var(1, 3, r(5)), var(2, 5, r(20))];
    let baseline = solve_knapsack(&vars, None, r(4), &mut ticks());
    let mut cached = None;
    let first =
        solve_knapsack_with_cached_split_pivot(&vars, None, r(4), &mut ticks(), &mut cached);
    let second =
        solve_knapsack_with_cached_split_pivot(&vars, None, r(4), &mut ticks(), &mut cached);

    assert_eq!(baseline.y_c, r(5) / r(3));
    assert_eq!(first.y_c, baseline.y_c);
    assert_eq!(first.forced, baseline.forced);
    assert_eq!(second.y_c, baseline.y_c);
    assert_eq!(second.forced, baseline.forced);
    assert_eq!(cached, Some(baseline.y_c));
}

#[test]
fn invalid_cached_split_pivot_falls_back_to_exact_result() {
    let vars_a = [var(0, 2, r(1)), var(1, 3, r(5)), var(2, 5, r(20))];
    let vars_b = [var(0, 2, r(1)), var(1, 3, r(9)), var(2, 5, r(20))];

    let mut cached = None;
    let _ = solve_knapsack_with_cached_split_pivot(&vars_a, None, r(4), &mut ticks(), &mut cached);
    let got =
        solve_knapsack_with_cached_split_pivot(&vars_b, None, r(4), &mut ticks(), &mut cached);
    let want = solve_knapsack(&vars_b, None, r(4), &mut ticks());

    assert_eq!(got.y_c, want.y_c);
    assert_eq!(got.forced, want.forced);
}
