//! F∅IC: the bound tightened row by row before and between VAC passes.

use super::*;

/// Run F∅IC preprocessing until convergence or budget exhausted.
///
/// For each constraint C, solve the knapsack LP over all variables with current
/// reduced costs. If the knapsack dual multiplier y_c exceeds rc_slack[C], apply
/// an EPT with step k = y_c - rc_slack[C]. Rows are scheduled on a queue: every
/// row once, in index order, and then each row that shares a column with a row
/// whose step raised the bound by more than the tolerance. Emits
/// [`VacEvent::Foic`] after each improving round.
#[allow(clippy::too_many_arguments)]
pub fn foic(
    matrix: &ConstraintMatrix,
    obj: &[i64],
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    nv: usize,
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
) {
    // Standalone FOIC has no BC closure; an all-`None` crisp context means the
    // rc-fixing scans behave exactly as before (one allocation, not a hot path).
    let crisp_set: Vec<Option<bool>> = vec![None; nv];
    // The column index spans every column the rows use, whatever `nv` says.
    let num_cols = (0..matrix.num_constraints())
        .flat_map(|i| matrix.row(ConstraintId(i as u32)))
        .map(|(j, _)| j.0 as usize + 1)
        .max()
        .unwrap_or(0)
        .max(nv);
    let var_index = build_csc(matrix, num_cols);
    let mut queue = row_queue(matrix.num_constraints());
    foic_with_stats(
        matrix,
        &var_index,
        obj,
        rc,
        ticks,
        on_event,
        upper_bound,
        nv,
        &crisp_set,
        rc_fixed_set,
        rc_fixed,
        verify_dual_each_iteration,
        objective_box(obj),
        &mut queue,
        true,
        DEFAULT_TOLERANCE,
        FoicOptions::default(),
        &mut VacStats::default(),
        &mut CertLog::new(false),
    );
}

/// F∅IC to its fixpoint on `queue`. With `schedule_all`, every row is
/// scheduled first, in index order, and `queue` must hold no row F∅IC instance;
/// otherwise the rows already on `queue` are the first round.
///
/// A round is the rows scheduled when the previous one ended; with
/// `schedule_all` the first is one sweep over the matrix. A row's
/// step depends only on the reduced costs of its columns, its own multiplier
/// and the root closure, so a step can only enable steps on rows sharing a
/// column with it. The step is maximal — the row's own knapsack admits no
/// further step afterwards — so the row does not reschedule itself. A step that
/// raises the bound by no more than `tolerance` schedules nothing: what it
/// would enable is finer than the caller asked for.
///
/// After each improving round the reduced-cost fixing scan runs over every
/// column, since a higher bound can make a column fixable without its own
/// reduced cost changing; then the dual is verified and a [`VacEvent::Foic`]
/// is emitted. The budget is checked between rounds.
#[allow(clippy::too_many_arguments)]
pub fn foic_with_stats(
    matrix: &ConstraintMatrix,
    var_index: &VariableIndex,
    obj: &[i64],
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    on_event: &mut dyn FnMut(VacEvent),
    upper_bound: Option<Rational>,
    nv: usize,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    verify_dual_each_iteration: bool,
    objective_box: Option<ActiveScalar>,
    queue: &mut PropQueue,
    schedule_all: bool,
    tolerance: Rational,
    opts: FoicOptions,
    stats: &mut VacStats,
    cert: &mut CertLog,
) {
    crate::trace_scope!("foic_pass");
    if ticks.budget_exceeded() || opts.max_rounds == Some(0) {
        return;
    }
    if schedule_all {
        for idx in 0..matrix.num_constraints() {
            enqueue_foic(queue, ConstraintId(idx as u32));
        }
    }
    let mut round_left = queue.len();
    let mut round = 1u32;
    let mut improved = false;
    let mut vars = Vec::new();
    let mut knapsack_buffers = KnapsackBuffers::default();

    while let Some(p) = queue.dequeue() {
        let (c_id, part) = row_prop(p);
        debug_assert_eq!(part, RowPart::Foic, "only F∅IC is scheduled here");
        let entry = rc.delta_zero();
        if foic_row(
            c_id,
            matrix,
            rc,
            ticks,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            &mut vars,
            &mut knapsack_buffers,
            opts.skip_costless,
        ) {
            improved = true;
            // `rc` is a consistent dual here: this constraint's δ_∅/slacks are
            // committed and any fixings made inside used exactly these values.
            cert.record(rc, matrix.num_constraints(), rc_fixed);
            // The caller stops as infeasible (`InfeasibilitySource::ObjectiveBox`).
            if exceeds_box(rc, objective_box) {
                return;
            }
            on_event(VacEvent::FoicStep {
                bound: to_r(rc.delta_zero()),
                ticks: ticks.elapsed(),
                num_fixed: rc_fixed.len(),
            });
            // An unrepresentable gain counts as real progress, as in
            // `step_gain_is_negligible`.
            let moved = checked_add_wide(to_r(rc.delta_zero()), -to_r(entry))
                .is_none_or(|gain| gain > tolerance);
            if moved && opts.wakes_after(round) {
                let mut visited = 0u64;
                for (j, _) in matrix.row(c_id) {
                    if crisp_set.get(j.0 as usize).copied().flatten().is_some() {
                        continue;
                    }
                    for c2 in var_index.constraints_of(j) {
                        visited += 1;
                        if c2 != c_id {
                            enqueue_foic(queue, c2);
                        }
                    }
                }
                charge_span!(
                    ticks,
                    F0IC_WAKE_ALPHA * visited,
                    "f0ic_wake",
                    items = visited
                );
            }
        }

        round_left -= 1;
        if round_left > 0 {
            continue;
        }
        if improved {
            // Full scan catches variables made fixable by δ_∅ increases that
            // did not involve their own reduced cost changing.
            if let Some(ub) = upper_bound {
                rc_fix_scan(
                    nv,
                    rc,
                    ub,
                    crisp_set,
                    &mut RcFixSink {
                        set: rc_fixed_set,
                        list: rc_fixed,
                    },
                    ticks,
                );
                cert.record(rc, matrix.num_constraints(), rc_fixed);
            }
            // Per-round verification over the complete certificate ledger.
            if verify_dual_each_iteration {
                verify_dual(matrix, obj, rc, "FOIC pass");
            }
            on_event(VacEvent::Foic {
                bound: to_r(rc.delta_zero()),
                ticks: ticks.elapsed(),
                num_fixed: rc_fixed.len(),
            });
            stats.foic_passes += 1;
            improved = false;
        }
        if ticks.budget_exceeded() {
            return;
        }
        round_left = queue.len();
        round += 1;
    }
}

/// Single-row multiplier steps on the dual, offered to group propagators for
/// their DAC pass ([`crate::propagator::PropagatorKind::dac`]).
///
/// A step adds `k` to the multiplier of one row, with the same checks as a
/// row's F∅IC step: it is refused, leaving the dual unchanged, when an update
/// is not representable or when it would lower `δ_∅`. The reduced-cost fixing
/// and the certificate follow each step.
pub struct DualSteps<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) var_index: &'a VariableIndex,
    pub(crate) rc: &'a mut ReducedCosts,
    pub(crate) ticks: &'a mut TickCounter,
    pub(crate) upper_bound: Option<Rational>,
    pub(crate) crisp_set: &'a [Option<bool>],
    pub(crate) rc_fixed_set: &'a mut [Option<bool>],
    pub(crate) rc_fixed: &'a mut Vec<(VarId, bool)>,
    pub(crate) cert: &'a mut CertLog,
    /// Steps applied so far.
    pub(crate) applied: u64,
}

impl DualSteps<'_> {
    pub fn matrix(&self) -> &ConstraintMatrix {
        self.matrix
    }

    pub fn var_index(&self) -> &VariableIndex {
        self.var_index
    }

    pub fn rc(&self) -> &ReducedCosts {
        self.rc
    }

    /// The value of `j` in the root closure, if it is fixed there. Such a
    /// variable is a constant of every row: a step leaves its reduced cost as it
    /// is.
    #[inline]
    pub fn crisp(&self, j: VarId) -> Option<bool> {
        self.crisp_set.get(j.0 as usize).copied().flatten()
    }

    pub fn ticks(&mut self) -> &mut TickCounter {
        self.ticks
    }

    /// Add `k` to the multiplier of row `c`. Returns whether the step was
    /// applied.
    pub fn step(&mut self, c: ConstraintId, k: ActiveScalar) -> bool {
        if self.rc.blocked_constraint(c) {
            return false;
        }
        let entries = self.matrix.row_len(c) as u64;
        charge_span!(
            self.ticks,
            DUAL_STEP_ALPHA * entries,
            "dual_step",
            items = entries
        );
        let applied = apply_constraint_ept(
            c,
            self.matrix,
            to_r(k),
            self.rc,
            self.upper_bound,
            self.crisp_set,
            self.rc_fixed_set,
            self.rc_fixed,
            false,
        );
        if applied {
            self.applied += 1;
            self.cert
                .record(self.rc, self.matrix.num_constraints(), self.rc_fixed);
        }
        applied
    }
}

/// F∅IC on row `c_id`: the maximal step on its multiplier. Returns whether a
/// step was applied.
#[allow(clippy::too_many_arguments)]
pub(super) fn foic_row(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    rc: &mut ReducedCosts,
    ticks: &mut TickCounter,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    vars: &mut Vec<KnapsackVar>,
    knapsack_buffers: &mut KnapsackBuffers,
    skip_costless: bool,
) -> bool {
    // A row whose step was rejected as not representable stays blocked
    // until the next theta decrease. Rebuilding its knapsack would only
    // reach the same rejection.
    if rc.blocked_constraint(c_id) {
        return false;
    }

    charge_span!(ticks, F0IC_CONSTRAINT_BETA, "f0ic_constraint");

    // Build knapsack variables from this constraint row, excluding RC-fixed
    // variables. Fixed variables contribute a_j·v_j to the LHS as a
    // constant, so we subtract that from the residual instead.
    let mut residual = ActiveScalar::from(matrix.rhs(c_id));
    vars.clear();
    let mut costless = true;
    for (j, a_j) in matrix.row(c_id) {
        if let Some(v) = crisp_set.get(j.0 as usize).copied().flatten() {
            residual -= ActiveScalar::from(a_j) * ActiveScalar::from(v as i64);
        } else {
            let c_j = rc.knapsack_cost(j);
            costless &= c_j == <ActiveScalar as Scalar>::zero();
            vars.push(KnapsackVar { id: j, a_j, c_j });
        }
    }

    // rc_slack for inequality (as a ceiling), None for equality.
    let rc_slack_opt = if matrix.is_equality(c_id) {
        None
    } else {
        Some(rc.rc_slack(c_id))
    };

    // With every cost zero the row's dual is `t·R − max(t, 0)·W` over the
    // free columns' weight `W` (after complementing), and a feasible row has
    // `0 ≤ R ≤ W`: no step `t ≥ 0` gains. Only lowering a positive
    // multiplier on a row with `R < 0` could, so such rows are kept.
    if skip_costless
        && costless
        && rc_slack_opt.is_none_or(|s| s == <ActiveScalar as Scalar>::zero())
    {
        let n = vars.len() as u64;
        charge_span!(ticks, KNAPSACK_INERT_ALPHA * n, "f0ic_costless", items = n);
        return false;
    }

    let step = solve_knapsack_with_buffers(vars, rc_slack_opt, residual, ticks, knapsack_buffers);
    crate::flat_probe::count(crate::flat_probe::last_knapsack());
    let exact = to_r(step);
    // Coarsen to a backend-representable step (identity for Rational), so the
    // constraint EPT keeps every updated reduced cost representable.
    let k = ActiveScalar::coarsen_step_toward_zero(exact);
    if k <= rzero() {
        return false;
    }

    // On the dyadic backend the coarsest step can lose most of a non-dyadic
    // multiplier (11/10 becomes 1). Try first the finest step the main loop
    // would take, with the same ceiling on its denominator, and fall back to
    // the coarse step if it does not fit.
    if let Some(fine) = crate::ept::finest_step_candidate(
        k,
        exact,
        crate::ept::exp_ceiling(rc),
        crate::ept::magnitude_ceiling(rc),
    ) {
        vars.clear();
        vars.extend(
            matrix
                .row(c_id)
                .filter(|&(j, _)| rc.rounding_zero(j))
                .map(|(j, a_j)| KnapsackVar {
                    id: j,
                    a_j,
                    c_j: <ActiveScalar as Scalar>::zero(),
                }),
        );
        if apply_constraint_ept(
            c_id,
            matrix,
            fine,
            rc,
            upper_bound,
            crisp_set,
            rc_fixed_set,
            rc_fixed,
            false,
        ) {
            return true;
        }
        // A failed step changes no costs, only these flags: put them back.
        rc.set_blocked_constraint(c_id, false);
        for (j, _) in matrix.row(c_id) {
            rc.set_rounding_zero(j, false);
        }
        for v in vars.iter() {
            rc.set_rounding_zero(v.id, true);
        }
    }

    // Apply EPT for this constraint (returns false and flags vars on overflow).
    // δ_∅ is updated before variables inside, so targeted per-variable
    // checks are valid immediately after each variable is committed.
    apply_constraint_ept(
        c_id,
        matrix,
        k,
        rc,
        upper_bound,
        crisp_set,
        rc_fixed_set,
        rc_fixed,
        false,
    )
}

/// Apply a direct EPT for step size `k` along constraint `c_id`.
///
/// **All arithmetic is pre-checked using i128 intermediates before any state
/// is modified.**  This covers every Ratio<i64> cross-multiplication that
/// would otherwise be unchecked:
///   - `k × a_j` for each variable
///   - the node-consistency update `s + k×a_j` and `rc1 - k×a_j`
///   - the per-variable δ_∅ shift and its accumulation
///   - `k × rhs` and the final `δ_∅ + total_increment`
///   - the new `rc_slack + k`
///
/// If updating some variable rc would become unrepresentable, the EPT is
/// skipped entirely: those variables are flagged `rounding_zero` and the
/// function returns `false`. No state is changed on failure.
///
/// Returns `true` when the EPT was successfully applied.
///
/// A step that would lower δ_∅ is refused unless `allow_loss`, which only
/// a perturbation ([`PerturbOptions`]) passes.
///
/// Maximum magnitude for rc_signed after an EPT update.
///
/// Keeps i64::MAX / 4 headroom so that downstream arithmetic (conflict
/// analysis, EPT step-size, knapsack) can cross-multiply without overflow.
/// When an update would push any variable's |rc_signed| past this limit the
/// entire constraint EPT is rejected, same as an arithmetic overflow.
pub(super) const RC_SAFE_MAX: i64 = i64::MAX / 4;

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_constraint_ept(
    c_id: ConstraintId,
    matrix: &ConstraintMatrix,
    k: Rational,
    rc: &mut ReducedCosts,
    upper_bound: Option<Rational>,
    crisp_set: &[Option<bool>],
    rc_fixed_set: &mut [Option<bool>],
    rc_fixed: &mut Vec<(VarId, bool)>,
    allow_loss: bool,
) -> bool {
    let zero = rzero();
    let rc_safe_max = Rational::from(RC_SAFE_MAX);

    // ── Helper: an intermediate that does not fit rejects the step ──────
    //
    // Every use is in the pre-check phase below, before the first mutation, so
    // returning here leaves this constraint exactly as it was — equivalent to
    // choosing step 0, the same decision the representability checks make.
    //
    // This is reachable, not a bug. `delta_zero` converges toward the optimum
    // through exactly representable increments, each consuming one more bit of
    // a bounded significand; once it nears a value the backend cannot refine
    // further, an intermediate here no longer fits. Blocking the constraint
    // keeps the next pass from rebuilding the same knapsack to fail the same
    // way, and the flag clears on the next theta decrease.
    macro_rules! overflow {
        () => {{
            rc.set_blocked_constraint(c_id, true);
            return false;
        }};
    }

    let mut rounding_offenders: Vec<VarId> = Vec::new();

    // ── Pre-check rc_slack update ─────────────────────────────────────────
    let new_slack = match checked_add_wide(to_r(rc.rc_slack(c_id)), k) {
        Some(v) => v,
        None => overflow!(),
    };
    // Representable in the active backend? (identity for Rational; the
    // power-of-two test for Dyadic). Not representable rejects the step, on the
    // same terms as `overflow!`: nothing has been mutated, so the row is left as
    // it was and blocked for this theta level.
    let Some(new_slack) = ActiveScalar::from_rational(new_slack) else {
        overflow!();
    };

    // ── Pre-check k × rhs (will be reduced by fixed-variable contributions) ─
    let mut rhs_product = match checked_mul_wide(k, Rational::from(matrix.rhs(c_id))) {
        Some(v) => v,
        None => overflow!(),
    };

    // ── Pre-check per-variable updates and accumulate δ_∅ increment ──────
    // RC-fixed variables are absent: their constant LHS contribution a_j·v_j
    // is subtracted from the rhs_product instead of updating their rc.
    let mut dz_increment = zero;
    let mut var_updates: Vec<(crate::model::VarId, ActiveScalar)> = Vec::new();
    let mut fixed_updates: Vec<(crate::model::VarId, ActiveScalar, ActiveScalar)> = Vec::new();

    for (j, a_j) in matrix.row(c_id) {
        // k × a_j
        let k_aj = match checked_mul_wide(k, Rational::from(a_j)) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };

        // Fixed by the root closure: fold k·a_j·v_j into the rhs
        // adjustment and leave its reduced cost unchanged.
        if let Some(v) = crisp_set.get(j.0 as usize).copied().flatten() {
            let fixed_contribution = match checked_mul_wide(k_aj, Rational::from(v as i64)) {
                Some(fv) => fv,
                None => overflow!(),
            };
            rhs_product = match checked_add_wide(rhs_product, -fixed_contribution) {
                Some(v) => v,
                None => overflow!(),
            };
            let raw_s = match checked_add_wide(to_r(rc.rc_signed(j)), k_aj) {
                Some(value) => value,
                None => {
                    rounding_offenders.push(j);
                    continue;
                }
            };
            let transfer = if v {
                if raw_s < zero { -raw_s } else { zero }
            } else if raw_s > zero {
                raw_s
            } else {
                zero
            };
            let new_s = if transfer == zero { raw_s } else { zero };
            let Some(new_s) = ActiveScalar::from_rational(new_s) else {
                rounding_offenders.push(j);
                continue;
            };
            let old_unit = to_r(
                rc.unit_multiplier(j)
                    .expect("crisp variable has a materialized unit row"),
            );
            let Some(new_unit) =
                checked_add_wide(old_unit, transfer).and_then(ActiveScalar::from_rational)
            else {
                rounding_offenders.push(j);
                continue;
            };
            fixed_updates.push((j, new_s, new_unit));
            continue;
        }

        let s = to_r(rc.rc_signed(j));
        let rc0 = if s > zero { s } else { zero };
        let rc1 = if s < zero { -s } else { zero };

        // rc1_after = rc1 − k_aj  (= rc1 + (−k_aj))
        let rc1_after = match checked_add_wide(rc1, -k_aj) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };
        let shift = rc0.min(rc1_after);

        // new signed value
        let new_s = match checked_add_wide(s, k_aj) {
            Some(v) => v,
            None => {
                rounding_offenders.push(j);
                continue;
            }
        };

        // Reject if new rc would leave insufficient headroom for downstream ops.
        if new_s > rc_safe_max || new_s < -rc_safe_max {
            rounding_offenders.push(j);
            continue;
        }

        // Representability in the active backend; non-representable → block.
        let Some(new_s) = ActiveScalar::from_rational(new_s) else {
            rounding_offenders.push(j);
            continue;
        };

        // accumulate δ_∅ shift
        dz_increment = match checked_add_wide(dz_increment, shift) {
            Some(v) => v,
            None => overflow!(),
        };

        var_updates.push((j, new_s));
    }

    if !rounding_offenders.is_empty() {
        rounding_offenders.sort_unstable();
        rounding_offenders.dedup();
        for j in rounding_offenders {
            rc.set_rounding_zero(j, true);
        }
        return false;
    }

    // ── Check total δ_∅ increment and final δ_∅ value ────────────────────
    let total_dz_increment = match checked_add_wide(dz_increment, rhs_product) {
        Some(v) => v,
        None => overflow!(),
    };
    // δ_∅ is monotone: a projection must never *lower* the bound. A positive
    // knapsack step `k` gives a node-consistent projection, but the net
    // increment `k·rhs + Σ shift` can still be negative — e.g. an equality with
    // negative rhs whose only priced variable has zero objective (nothing to
    // bank via `shift`), so the increment collapses to `k·rhs < 0`. Committing
    // such a step both violates monotonicity and parks the dual at a strictly
    // worse fixpoint that can block reaching the true optimum. Skip it (leaving
    // this constraint unchanged is equivalent to choosing step 0).
    if total_dz_increment < zero && !allow_loss {
        return false;
    }
    // The increment as a backend value, rounded down to the bound's grid
    // when it is not representable as it stands; `bound_plus` rounds the sum
    // the same way when it does not fit. Either only lowers δ_∅.
    let grid = crate::reduced_costs::grid_bits(
        rc.delta_zero().abs_upper_f64() + total_dz_increment.to_f64().abs(),
    );
    let Some(increment) = ActiveScalar::from_rational(total_dz_increment)
        .or_else(|| ActiveScalar::floor_rational_to_grid(total_dz_increment, grid))
    else {
        overflow!();
    };
    let Some(new_delta_zero) = rc.bound_plus(increment) else {
        overflow!();
    };

    // Reject if the new bound would exceed the headroom limit.
    let bound = to_r(new_delta_zero.value());
    if bound > rc_safe_max || bound < -rc_safe_max {
        overflow!();
    }

    // ── All checks passed — apply: δ_∅ first, then per-variable ─────────
    rc.set_bound(new_delta_zero);
    rc.set_rc_slack(c_id, new_slack);
    for (j, new_s, new_unit) in fixed_updates {
        rc.set_signed(j, new_s);
        rc.set_unit_multiplier(j, new_unit);
    }
    if let Some(ub) = upper_bound {
        for (j, new_s) in var_updates {
            let old_s = rc.rc_signed(j);
            rc.set_signed(j, new_s);
            watch_rc_step(c_id, j, old_s, new_s, &k);
            rc_fix_check_one(
                j,
                rc,
                ub,
                crisp_set,
                &mut RcFixSink {
                    set: rc_fixed_set,
                    list: rc_fixed,
                },
            );
        }
    } else {
        for (j, new_s) in var_updates {
            let old_s = rc.rc_signed(j);
            rc.set_signed(j, new_s);
            watch_rc_step(c_id, j, old_s, new_s, &k);
        }
    }
    true
}

/// How large a reduced-cost step the watchpoint below reports.
pub(super) const RC_STEP_WATCH: i64 = 100_000;

/// Report a reduced cost that moves by a large step during F∅IC.
///
/// Only a reader ever sees this, so nothing is computed unless debug output is
/// installed: the comparison widens two dual values to `Rational` and subtracts
/// them, which is real work on a path that runs once per updated variable.
///
/// The difference is taken through checked arithmetic. Two values that each fit
/// in `Ratio<i64>` can have a difference that does not — dual values acquire
/// large denominators, and subtracting them multiplies those denominators out —
/// and a step too large to represent is exactly the event this watchpoint is
/// looking for, so it is reported rather than computed.
#[inline]
pub(super) fn watch_rc_step(
    c_id: ConstraintId,
    j: VarId,
    old_s: ActiveScalar,
    new_s: ActiveScalar,
    k: &Rational,
) {
    if !crate::debug::debug_output_enabled() {
        return;
    }
    let large = match (old_s.to_rational(), new_s.to_rational()) {
        (Some(old), Some(new)) => {
            checked_sub_wide(new, old).is_none_or(|step| step.abs() > Rational::from(RC_STEP_WATCH))
        }
        _ => true,
    };
    if large {
        crate::debug_eprintln!(
            "[FOIC-WATCH] C{} var={} rc_signed: {} -> {} (k={})",
            c_id.0,
            j.0,
            old_s,
            new_s,
            k
        );
    }
}
