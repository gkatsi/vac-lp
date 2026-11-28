//! What the main loop does between runs of the theta schedule: the queue
//! order of each pass, the restarts of the schedule, and the moves of the dual
//! solution when the restarts stall (perturbation, averaging).
//!
//! Every option of these families is read here, so the loop asks one question
//! per decision and does not test the options itself.

use super::*;

/// The order in which a pass takes rows from the queue (docs/BOUND_QUALITY.md
/// §8.5): the default order, a shuffle of each queue level, or random picks;
/// chosen for every pass, adaptively, or switched to once the solve stalls.
pub(super) struct QueueOrder {
    rng: Option<crate::queue::QueueRng>,
    choice: Option<crate::queue::OrderChoice>,
    /// Whether to run the default order until the solve stalls, then the
    /// varied one. The adaptive choice decides every pass itself, so it
    /// overrides the switch.
    vary_on_stall: bool,
    /// Whether the solve has stalled in the default order and switched.
    stalled: bool,
    random_pick: bool,
}

impl QueueOrder {
    pub(super) fn new(propagation: &PropagationOptions) -> Self {
        let rng = propagation.queue_seed.map(crate::queue::QueueRng::new);
        let choice =
            (propagation.queue_adaptive && rng.is_some()).then(crate::queue::OrderChoice::default);
        let vary_on_stall = propagation.queue_vary_on_stall && choice.is_none() && rng.is_some();
        Self {
            rng,
            choice,
            vary_on_stall,
            stalled: false,
            random_pick: propagation.queue_random_pick,
        }
    }

    /// Choose this pass's order and, for a varied one, shuffle the queue and
    /// the knapsack offers. Returns the generator to draw each pick from when
    /// picks are random.
    pub(super) fn begin_pass(
        &mut self,
        rc: &ReducedCosts,
        queue: &mut PropQueue,
        knapsack_offers: &mut [ConstraintId],
        ticks: &mut TickCounter,
        stats: &mut VacStats,
    ) -> Option<&mut crate::queue::QueueRng> {
        let vary = match (self.choice.as_mut(), self.rng.as_mut()) {
            (Some(choice), Some(rng)) => {
                let vary = choice.choose(rng, rc.delta_zero().to_f64(), ticks.elapsed());
                if vary {
                    stats.queue_varied_passes += 1;
                } else {
                    stats.queue_default_passes += 1;
                }
                vary
            }
            _ => self.rng.is_some() && (self.stalled || !self.vary_on_stall),
        };
        if let Some(rng) = self.rng.as_mut().filter(|_| vary) {
            crate::trace_scope!("queue_shuffle");
            // Under random picks the queue order is drawn at each pop.
            let n = if self.random_pick {
                0
            } else {
                queue.shuffle(rng)
            } + knapsack_offers.len();
            rng.shuffle(knapsack_offers);
            charge_span!(
                ticks,
                n as u64 * QUEUE_SHUFFLE_ALPHA,
                "queue_shuffle",
                items = n as u64
            );
        }
        let random_pick = self.random_pick;
        self.rng.as_mut().filter(|_| vary && random_pick)
    }

    /// The pass reached a fixpoint without a conflict.
    pub(super) fn no_conflict(&mut self) {
        if let Some(choice) = self.choice.as_mut() {
            choice.no_conflict();
        }
    }

    /// Switch to the varied order if the solve stalls in the default one for
    /// the first time. Not after a run that applied no step: the dual state is
    /// then the one the run started from, and whether a theta level has a
    /// conflict does not depend on the order, so the varied run would find
    /// none either.
    fn switch_on_stall(&mut self, applied_steps: bool, stats: &mut VacStats) -> bool {
        if self.vary_on_stall && !self.stalled && applied_steps {
            self.stalled = true;
            stats.queue_stall_switches += 1;
            true
        } else {
            false
        }
    }
}

/// The reduced-cost fixings a move of the dual solution may extend.
pub(super) struct Fixings<'a> {
    pub(super) upper_bound: Option<Rational>,
    pub(super) crisp_set: &'a [Option<bool>],
    pub(super) set: &'a mut [Option<bool>],
    pub(super) list: &'a mut Vec<(VarId, bool)>,
    /// Takes the certificate of each fixing as the move makes it: a later
    /// row of the same move may lower the bound below what justified it.
    pub(super) cert: &'a mut CertLog,
}

/// Restarts of the theta schedule ([`RestartOptions`]) and the moves of the
/// dual solution between runs ([`PerturbOptions`]).
pub(super) struct RunControl {
    restart: Option<RestartOptions>,
    perturb: Option<PerturbOptions>,
    tolerance: Rational,
    nv: usize,
    perturbations_left: u32,
    rng: crate::queue::QueueRng,
    rows: Vec<ConstraintId>,
    /// The best dual solution a perturbed solve has left behind; the solve
    /// reports it if nothing later beats it.
    pub(super) best: Option<BestDual>,
    /// The bound the current run started from, and the steps applied by then.
    entry: Rational,
    entry_steps: u64,
    /// While a restarted run has not raised the bound, the tick count at
    /// which it is abandoned.
    abandon_at: Option<u64>,
    /// The tick count at which the restarts end regardless.
    cap: Option<u64>,
    first_run_ticks: u64,
    /// See [`ScheduleOptions::iteration_budget`].
    iteration_budget: Option<u64>,
}

/// The ticks the solver has spent, less the oracle's: restarts are budgeted
/// on the solver's own work, and the oracle has its own budget
/// (`OracleOptions::budget`).
fn solver_ticks(ticks: &TickCounter, stats: &VacStats) -> u64 {
    ticks.elapsed().saturating_sub(stats.oracle.ticks)
}

impl RunControl {
    /// Columns were added during the run, up to `nv`.
    pub(super) fn columns_added(&mut self, nv: usize) {
        self.nv = nv;
    }

    pub(super) fn new(schedule: &ScheduleOptions, tolerance: Rational, nv: usize) -> Self {
        let perturb = schedule.perturb;
        Self {
            restart: schedule.restart,
            perturb,
            tolerance,
            nv,
            perturbations_left: perturb.map_or(0, |p| p.tries),
            rng: crate::queue::QueueRng::new(perturb.map_or(0, |p| p.seed)),
            rows: Vec::new(),
            best: None,
            entry: rzero(),
            entry_steps: 0,
            abandon_at: None,
            cap: None,
            first_run_ticks: 0,
            iteration_budget: schedule.iteration_budget,
        }
    }

    /// Whether the solve has run the VAC iterations
    /// [`ScheduleOptions::iteration_budget`] allows.
    pub(super) fn iterations_exhausted(&self, stats: &VacStats) -> bool {
        self.iteration_budget
            .is_some_and(|n| stats.conflict_analyses >= n)
    }

    /// Whether the schedule is rerun after a run that converged.
    pub(super) fn restarts(&self) -> bool {
        self.restart.is_some()
    }

    /// Whether [`restart`](Self::restart) may start another run after the
    /// one that just ended: restarts are on and the run was neither abandoned
    /// nor stopped by the cap.
    pub(super) fn may_restart(&self, stats: &VacStats) -> bool {
        self.restart.is_some() && !matches!(stats.last_run_end, RunEnd::Abandoned | RunEnd::Capped)
    }

    /// The first run starts here.
    pub(super) fn begin(&mut self, rc: &ReducedCosts, stats: &VacStats) {
        self.entry = to_r(rc.delta_zero());
        self.entry_steps = stats.ept_steps;
    }

    /// The share of the ticks spent so far that a restarted run gets before
    /// it is abandoned, as a tick count.
    fn abandon_after(&self, spent: u64) -> Option<u64> {
        let percent = self.restart.map_or(0, |r| u64::from(r.budget_percent));
        Some(spent.saturating_add(spent.saturating_mul(percent) / 100))
    }

    /// Whether the current run ends before this pass: a restarted run that
    /// has used its budget without raising the bound (unless the queue order
    /// can switch once more), or the restarts' overall cap.
    pub(super) fn ends_before_pass(
        &mut self,
        pass_entry: Rational,
        ticks: &TickCounter,
        stats: &mut VacStats,
        order: &mut QueueOrder,
    ) -> bool {
        let spent = solver_ticks(ticks, stats);
        if let Some(t) = self.abandon_at
            && spent > t
        {
            if pass_entry > self.entry {
                self.abandon_at = None;
            } else if order.switch_on_stall(stats.ept_steps > self.entry_steps, stats) {
                // A stall too: carry on in the varied order, with a fresh
                // budget from here.
                self.abandon_at = self.abandon_after(spent);
            } else {
                stats.abandoned_restarts += 1;
                stats.last_run_end = RunEnd::Abandoned;
                // Not a restart; a perturbation may follow.
                return true;
            }
        }
        if self.cap.is_some_and(|c| spent > c) {
            stats.restart_capped = true;
            stats.last_run_end = RunEnd::Capped;
            // Not a restart; a perturbation may follow.
            return true;
        }
        false
    }

    /// Perturbation at the end of a theta level that gained nothing: keep the
    /// dual solution if it is the best yet, then move off it by a step of the
    /// order of theta. The next level starts from the moved dual. Returns the
    /// number of rows moved (0 when the option is off).
    pub(super) fn perturb_level(
        &mut self,
        matrix: &ConstraintMatrix,
        rc: &mut ReducedCosts,
        theta: ActiveScalar,
        mut fix: Fixings<'_>,
        ticks: &mut TickCounter,
        stats: &mut VacStats,
    ) -> u64 {
        let Some(pct) = self.perturb.and_then(|p| p.level_loss_pct) else {
            return 0;
        };
        let nk = (self.nv + matrix.num_constraints()) as u64;
        charge_span!(ticks, PERTURB_KEEP_ALPHA * nk, "perturb_keep", items = nk);
        if keep_best(&mut self.best, rc) && stats.level_perturbations > 0 {
            stats.perturb_new_best += 1;
        }
        let t = to_r(theta);
        let budget = checked_mul_wide(t, Rational::new(i64::from(pct), 100)).unwrap_or(t);
        let nc_scan = matrix.num_constraints() as u64;
        charge_span!(
            ticks,
            PERTURB_SCAN_ALPHA * nc_scan,
            "perturb_scan",
            items = nc_scan
        );
        self.rows.clear();
        self.rows.extend(
            (0..nc_scan as u32)
                .map(ConstraintId)
                .filter(|&c| !rc.rc_slack(c).is_zero()),
        );
        let moved = perturb_random(
            &mut self.rng,
            matrix,
            rc,
            &mut fix,
            &mut self.rows,
            ticks,
            budget,
            Some(t),
        );
        stats.level_perturbations += 1;
        stats.perturb_rows += moved;
        moved
    }

    /// A run of the schedule has ended at its finest level. Rerun it from the
    /// top if it raised the bound by more than the restart's minimum gain, or
    /// if the queue order switches on this stall. As with the tolerance, an
    /// unrepresentable difference counts as progress.
    pub(super) fn restart(
        &mut self,
        rc: &ReducedCosts,
        ticks: &TickCounter,
        stats: &mut VacStats,
        order: &mut QueueOrder,
    ) -> bool {
        if !self.may_restart(stats) {
            return false;
        }
        let Some(r) = self.restart else {
            return false;
        };
        let min_gain = r.min_gain.unwrap_or(self.tolerance);
        let gained =
            checked_add_wide(to_r(rc.delta_zero()), -self.entry).is_none_or(|g| g > min_gain);
        // A stall in the default order earns one more run, in the varied one.
        let switch = !gained && order.switch_on_stall(stats.ept_steps > self.entry_steps, stats);
        if !(gained || switch) {
            return false;
        }
        stats.restarts += 1;
        self.entry = to_r(rc.delta_zero());
        self.entry_steps = stats.ept_steps;
        let spent = solver_ticks(ticks, stats);
        if stats.restarts == 1 {
            self.first_run_ticks = spent;
            self.cap = r.max_ratio.map(|k| spent.saturating_mul(u64::from(k)));
        }
        self.abandon_at =
            Some(spent.saturating_add(spent.saturating_mul(u64::from(r.budget_percent)) / 100));
        true
    }

    /// The restarts would end the solve. Keep the dual solution if it is the
    /// best yet, then move to the average with the best other one, or perturb
    /// the best one. `None` when no perturbation is left to make; otherwise
    /// the number of rows moved, after which a new run starts if any moved.
    pub(super) fn perturb_run(
        &mut self,
        matrix: &ConstraintMatrix,
        rc: &mut ReducedCosts,
        mut fix: Fixings<'_>,
        ticks: &mut TickCounter,
        stats: &mut VacStats,
    ) -> Option<u64> {
        let p = self.perturb?;
        if self.perturbations_left == 0 || self.restart.is_none() {
            return None;
        }
        self.perturbations_left -= 1;
        // Averaging: the best dual solution other than the one just reached,
        // kept before `keep_best` may replace it.
        let partner = if p.average && stats.perturbations > 0 {
            let nk = (self.nv + matrix.num_constraints()) as u64;
            charge_span!(ticks, PERTURB_KEEP_ALPHA * nk, "perturb_keep", items = nk);
            self.best.as_ref().map(|b| b.rc.clone())
        } else {
            None
        };
        let new_best = keep_best(&mut self.best, rc);
        if new_best && stats.perturbations > 0 {
            stats.perturb_new_best += 1;
        }
        let averaged = partner
            .and_then(|other| average_duals(&other, rc, fix.list, fix.crisp_set, ticks))
            .unwrap_or(0);
        if averaged == 0 && !new_best {
            restore_best(&self.best, rc, fix.list, fix.crisp_set);
        }
        stats.perturbations += 1;
        let before = rc.delta_zero().to_f64();
        let moved = if averaged > 0 {
            stats.perturb_averages += 1;
            averaged
        } else {
            perturb_dual(
                &p,
                &mut self.rng,
                matrix,
                rc,
                &mut fix,
                &mut self.rows,
                ticks,
            )
        };
        crate::debug_eprintln!(
            "[perturb] {} rows moved, bound {} -> {}",
            moved,
            before,
            rc.delta_zero().to_f64()
        );
        if averaged == 0 {
            stats.perturb_rows += moved;
        }
        Some(moved)
    }

    /// A run starts from a moved dual solution; the restarts after it get
    /// their budget and cap afresh.
    pub(super) fn begin_after_move(
        &mut self,
        rc: &ReducedCosts,
        ticks: &TickCounter,
        stats: &VacStats,
    ) {
        self.entry = to_r(rc.delta_zero());
        self.entry_steps = stats.ept_steps;
        let spent = solver_ticks(ticks, stats);
        self.abandon_at = self.abandon_after(spent);
        let first = if self.first_run_ticks > 0 {
            self.first_run_ticks
        } else {
            spent
        };
        self.cap = self
            .restart
            .and_then(|r| r.max_ratio)
            .map(|k| spent.saturating_add(first.saturating_mul(u64::from(k))));
    }
}
