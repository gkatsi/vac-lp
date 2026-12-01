//! Directions from a feasibility LP solved at a theta level's fixpoint
//! (*Experimental*, `--oracle-directions`; needs the cargo feature `highs`).
//!
//! At the fixpoint, propagation finds no conflict in the problem restricted by
//! theta: columns with a reduced cost at or above theta fixed at their cheap
//! value, the crisp closure fixed, each inequality allowed to exceed its
//! right-hand side by its `≤`-side allowance. Propagation is incomplete, so the
//! restricted LP can still be infeasible. Its Farkas ray is a combination of
//! rows, which is exactly what conflict analysis builds, and the main loop
//! takes it through the usual step computation. The ray comes from a floating
//! point solver; it is rounded to integer weights and the direction is rebuilt
//! and checked exactly, so nothing about the bound depends on the LP solver.
//!
//! Two backends solve the restricted LP (`OracleBackend`): HiGHS's dual
//! simplex, whose Farkas ray is the certificate, and box least squares by
//! coordinate descent (`lsq.rs`), whose residual is. Both hand a ray, one
//! weight per LP row, to the same rounding, rebuild and margin check.

// Without HiGHS the oracle never runs, and most of this is unused.
#![cfg_attr(not(feature = "highs"), allow(dead_code))]

use super::lsq::{LeastSquares, LsqInput};
#[cfg(feature = "highs")]
use super::options::OracleCertificate;
use super::options::{OracleBackend, OracleOptions};
use crate::conflict::Direction;
use crate::feasibility_lp::FeasibilityLp;
use crate::model::{ConstraintId, VarId};
use crate::propagation::NO_LE_SIDE;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::ticks::TickCounter;

/// The oracle log samples the least-squares point every this many passes.
const LOG_SAMPLE_EVERY: u64 = 10;

/// Counters for the oracle, reported in the JSON output.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OracleStats {
    /// LPs solved, and how each ended.
    pub calls: u64,
    pub feasible: u64,
    pub infeasible: u64,
    pub unknown: u64,
    /// Rays that gave no direction after rounding (sign, margin, overflow).
    pub no_direction: u64,
    /// Directions handed to the step computation, and what became of them.
    pub directions: u64,
    pub steps: u64,
    pub discarded: u64,
    pub abandoned: u64,
    pub simplex_iterations: u64,
    /// The two quantities the ticks charge for HiGHS: matrix entries of the
    /// LPs handed to it, and simplex iterations × matrix entries.
    pub lp_entries: u64,
    pub simplex_work: u64,
    /// Second certificates computed (`--oracle-certificate l1|iis`), and how
    /// many failed, so that the simplex ray was used instead.
    pub refined: u64,
    pub refine_fallback: u64,
    /// Ticks charged for the oracle's work, LPs skipped because the budget
    /// could not pay for loading them, and LPs stopped by their iteration
    /// limit.
    pub ticks: u64,
    pub budget_skips: u64,
    pub budget_stops: u64,
    /// Rows in the directions handed on, by size: 1, 2, 3–4, 5–8, 9–32,
    /// 33–300, more.
    pub ray_rows: [u64; 7],
    /// Of those directions, how many lower some multiplier (a negative
    /// weight on an inequality), and how many use an equality.
    pub ray_lowers: u64,
    pub ray_equalities: u64,
    /// Least-squares backend: coordinate-descent passes, and passes ×
    /// matrix entries of the restricted LP.
    pub lsq_passes: u64,
    pub lsq_work: u64,
    /// Least-squares backend: calls continued because the residual was not
    /// yet a certificate.
    pub lsq_retries: u64,
    /// Ladder rungs skipped as identical to the last call's problem
    /// (`OracleOptions::skip_identical`).
    pub identical_skips: u64,
    /// Least-squares calls stopped early because q fell below
    /// `OracleOptions::lsq_stop`'s threshold, and batches added at the same
    /// threshold by `OracleOptions::lsq_extend`.
    pub lsq_stops: u64,
    pub lsq_extensions: u64,
    /// Stalls at which the threshold ladder was tried, the thresholds tried
    /// in all, and the stalls at which it gave a step.
    pub stall_ladders: u64,
    pub stall_rungs: u64,
    pub stall_steps: u64,
}

impl OracleStats {
    fn note_rows(&mut self, rows: usize) {
        let bucket = match rows {
            0..=1 => 0,
            2 => 1,
            3..=4 => 2,
            5..=8 => 3,
            9..=32 => 4,
            33..=300 => 5,
            _ => 6,
        };
        self.ray_rows[bucket] += 1;
    }
}

/// What a column is in the restricted LP.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Col {
    Free(i32),
    Fixed(bool),
}

/// The oracle's buffers, reused from call to call.
#[derive(Default)]
pub struct Oracle {
    calls: u32,
    /// Stalls at which the threshold ladder has been tried.
    stalls: u32,
    /// Ticks charged for the oracle so far.
    spent: u64,
    cols: Vec<Col>,
    /// Matrix row of each LP row.
    rows: Vec<ConstraintId>,
    /// Model column of each free column.
    free_vars: Vec<VarId>,
    lp: FeasibilityLp,
    /// The least-L1 certificate LP, and its solution.
    #[cfg(feature = "highs")]
    l1: FeasibilityLp,
    l1_solution: Vec<f64>,
    /// Rows of an irreducible infeasible subset, as LP row indices.
    iis: Vec<i32>,
    ray: Vec<f64>,
    weights: Vec<(ConstraintId, i64)>,
    lsq: LeastSquares,
    /// The oracle log's view of the previous call: each row's bounds in the
    /// restricted problem (NaN: left out). Filled only while logging.
    logged_bounds: Vec<(f64, f64)>,
    /// The least-squares objective at the start of the call's first batch
    /// and at the end of its last. Filled only while logging.
    logged_objective: Option<(f64, f64)>,
    /// The least-squares point sampled every `LOG_SAMPLE_EVERY` passes in
    /// the call ([`super::lsq::LeastSquares::sample`]). Filled only
    /// while logging.
    logged_samples: Vec<crate::oracle_log::LsqSample>,
    /// q at the middle and the end of the last least-squares batch (NaN
    /// unless `OracleOptions::lsq_extend`).
    last_trend: (f64, f64),
    /// The restricted problem the last call in the current ladder solved
    /// (`OracleOptions::skip_identical`).
    previous: Previous,
    /// The threshold at which the last ladder found a direction
    /// (`OracleOptions::ladder_resume`); `None` after a ladder that found none.
    last_success: Option<ActiveScalar>,
    /// Whether any stall ladder of this solve has found a direction
    /// (`OracleOptions::lsq_stop_first`).
    any_success: bool,
}

/// A restricted problem, as [`Oracle::identical`] compares it.
#[derive(Default)]
struct Previous {
    /// The ladder (`Oracle::stalls`) of the call; 0: none recorded.
    ladder: u32,
    cols: Vec<Col>,
    /// Each model row's bounds; NaN: left out.
    bounds: Vec<(f64, f64)>,
    /// The current problem's bounds, in the same form; scratch.
    scratch: Vec<(f64, f64)>,
}

/// Fractional bits kept when the ray is rounded to integer weights.
const RAY_BITS: i32 = 20;

/// Everything the oracle reads at a fixpoint.
pub struct OracleSite<'a> {
    pub matrix: &'a ConstraintMatrix,
    pub rc: &'a ReducedCosts,
    pub theta: ActiveScalar,
    pub crisp: &'a [Option<bool>],
    pub le_allowance: &'a [i64],
    /// The rung of the stall ladder this call is on, from 1; 0 at a level's
    /// fixpoint. Read only by the call log.
    pub rung: u32,
}

impl Oracle {
    /// Whether the oracle runs at a fixpoint at `theta`.
    pub fn applies(&self, opts: &OracleOptions, theta: ActiveScalar, ticks: &TickCounter) -> bool {
        opts.enabled
            && self.calls < opts.max_calls
            && super::to_r(theta) >= opts.min_theta
            && self.budget_left(opts, ticks) != Some(0)
    }

    /// Whether to call the oracle at a level's fixpoint.
    pub fn at_fixpoint(
        &self,
        opts: &OracleOptions,
        theta: ActiveScalar,
        ticks: &TickCounter,
    ) -> bool {
        opts.at_fixpoints && self.applies(opts, theta, ticks)
    }

    /// Whether to try the threshold ladder at this stall
    /// (`OracleOptions::stall_tries`); counts it.
    pub fn stall_due(&mut self, opts: &OracleOptions) -> bool {
        if !opts.enabled || self.stalls >= opts.stall_tries {
            return false;
        }
        self.stalls += 1;
        true
    }

    /// The threshold to start a stall ladder at, given the largest reduced
    /// cost `top` (`OracleOptions::ladder_resume`).
    pub fn ladder_top(&self, opts: &OracleOptions, top: ActiveScalar) -> ActiveScalar {
        match self.last_success.and_then(|t| t.checked_mul_int(2)) {
            Some(t) if opts.ladder_resume && t < top => t,
            _ => top,
        }
    }

    /// Record how a stall ladder ended: the threshold of its direction, if any.
    pub fn ladder_done(&mut self, success: Option<ActiveScalar>) {
        self.last_success = success;
        self.any_success |= success.is_some();
    }

    /// Whether the restricted problem just built is identical to the one the
    /// last call in this ladder solved (`OracleOptions::skip_identical`).
    /// Otherwise it becomes the one to compare with.
    fn identical(
        &mut self,
        site: &OracleSite<'_>,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> bool {
        use crate::charge_span;
        use crate::ticks::costs::ORACLE_COMPARE_ALPHA;
        let pr = &mut self.previous;
        if site.rung == 0 {
            pr.ladder = 0;
            return false;
        }
        crate::trace_scope!("oracle_compare");
        let nc = site.matrix.num_constraints();
        pr.scratch.clear();
        pr.scratch.resize(nc, (f64::NAN, f64::NAN));
        for (i, c) in self.rows.iter().enumerate() {
            pr.scratch[c.0 as usize] = (self.lp.row_lower[i], self.lp.row_upper[i]);
        }
        let same = |a: &(f64, f64), b: &(f64, f64)| {
            a.0.to_bits() == b.0.to_bits() && a.1.to_bits() == b.1.to_bits()
        };
        let identical = pr.ladder == self.stalls
            && pr.cols == self.cols
            && pr.bounds.len() == nc
            && pr.scratch.iter().zip(&pr.bounds).all(|(a, b)| same(a, b));
        let items = (self.cols.len() + nc) as u64;
        let cost = ORACLE_COMPARE_ALPHA * items;
        charge_span!(ticks, cost, "oracle_compare", items = items);
        self.spent += cost;
        stats.ticks += cost;
        if !identical {
            pr.ladder = self.stalls;
            pr.cols.clone_from(&self.cols);
            std::mem::swap(&mut pr.bounds, &mut pr.scratch);
        }
        identical
    }

    /// Count `t` ticks of work done for the oracle outside [`Self::direction`]
    /// (the allowances at a stall's threshold) as the oracle's own, so that
    /// they do not raise its allowance.
    pub fn charge_own(&mut self, t: u64, stats: &mut OracleStats) {
        self.spent += t;
        stats.ticks += t;
    }

    /// Ticks the oracle may still spend under `opts.budget`: that multiple of
    /// the ticks spent outside it, less what it has spent.
    fn budget_left(&self, opts: &OracleOptions, ticks: &TickCounter) -> Option<u64> {
        let q = opts.budget?;
        let outside = u128::from(ticks.elapsed().saturating_sub(self.spent));
        let (num, den) = (*q.numer(), *q.denom());
        let allowed = (outside * num.max(0) as u128 / den.max(1) as u128).min(u64::MAX as u128);
        Some((allowed as u64).saturating_sub(self.spent))
    }

    /// Solve the restricted LP at `site`; on infeasibility, write the direction
    /// its certificate gives into `dir` and return true.
    pub fn direction(
        &mut self,
        opts: &OracleOptions,
        site: &OracleSite<'_>,
        dir: &mut Direction,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> bool {
        crate::trace_scope!("oracle");
        self.calls += 1;
        stats.calls += 1;
        let (start, passes_before) = (ticks.elapsed(), stats.lsq_passes);
        self.logged_objective = None;
        self.logged_samples.clear();
        self.restrict(site, ticks, stats);
        if opts.skip_identical && self.identical(site, ticks, stats) {
            stats.identical_skips += 1;
            if crate::oracle_log::enabled() {
                self.log_call(site, false, start, 0, ticks);
            }
            return false;
        }
        let found = self.solve_restricted(opts, site, dir, ticks, stats);
        if crate::oracle_log::enabled() {
            self.log_call(site, found, start, stats.lsq_passes - passes_before, ticks);
        }
        found
    }

    /// One line of the oracle log ([`crate::oracle_log`]) for the call just
    /// made.
    fn log_call(
        &mut self,
        site: &OracleSite<'_>,
        found: bool,
        start: u64,
        passes: u64,
        ticks: &TickCounter,
    ) {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut fixed_by_theta = 0usize;
        for (j, col) in self.cols.iter().enumerate() {
            match col {
                Col::Fixed(b) => {
                    if site.crisp.get(j).copied().flatten().is_none() {
                        fixed_by_theta += 1;
                    }
                    (j, *b).hash(&mut h);
                }
                Col::Free(_) => {}
            }
        }
        let nc = site.matrix.num_constraints();
        let first = self.logged_bounds.len() != nc;
        let mut bounds = vec![(f64::NAN, f64::NAN); nc];
        for (i, c) in self.rows.iter().enumerate() {
            (
                c.0,
                self.lp.row_lower[i].to_bits(),
                self.lp.row_upper[i].to_bits(),
            )
                .hash(&mut h);
            bounds[c.0 as usize] = (self.lp.row_lower[i], self.lp.row_upper[i]);
        }
        let same = |a: (f64, f64), b: (f64, f64)| {
            a.0.to_bits() == b.0.to_bits() && a.1.to_bits() == b.1.to_bits()
        };
        let rows_changed = if first {
            self.rows.len()
        } else {
            bounds
                .iter()
                .zip(&self.logged_bounds)
                .filter(|&(&a, &b)| !same(a, b))
                .count()
        };
        self.logged_bounds = bounds;
        crate::oracle_log::record(&crate::oracle_log::OracleCall {
            ticks: ticks.elapsed(),
            ladder: if site.rung > 0 { self.stalls } else { 0 },
            rung: site.rung,
            theta: super::to_r(site.theta).to_f64(),
            bound: site.rc.delta_zero().to_f64(),
            fixed_by_theta,
            free: self.free_vars.len(),
            rows: self.rows.len(),
            entries: self.lp.index.len(),
            rows_changed,
            objective: self.logged_objective.unwrap_or((f64::NAN, f64::NAN)),
            samples: &self.logged_samples,
            fingerprint: h.finish(),
            passes: u32::try_from(passes).unwrap_or(u32::MAX),
            direction: found,
            call_ticks: ticks.elapsed() - start,
        });
    }

    /// Solve the restricted problem built by [`Self::restrict`]; on
    /// infeasibility, write the direction into `dir` and return true.
    fn solve_restricted(
        &mut self,
        opts: &OracleOptions,
        site: &OracleSite<'_>,
        dir: &mut Direction,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> bool {
        let found = match opts.backend {
            OracleBackend::Highs => {
                if !self.highs_ray(opts, ticks, stats) {
                    return false;
                }
                // HiGHS's sign convention for the ray is not ours to rely on:
                // try both and keep the one that is a valid certificate.
                self.build(site, 1.0, dir, ticks, stats)
                    || self.build(site, -1.0, dir, ticks, stats)
            }
            OracleBackend::LeastSquares => {
                // The residual's signs are ours: a positive weight raises a
                // multiplier. A residual that is not yet a certificate gets
                // more passes from where it stopped, twice as many each time,
                // up to `lsq_max_passes` in all.
                // Every batch runs at least one pass and the first is within
                // the cap too, so the loop ends (the library API, unlike the
                // CLI, accepts a pass count of 0).
                let max = opts.lsq_max_passes.max(1);
                let (mut passes, mut used, mut warm) =
                    (opts.lsq_passes.clamp(1, max), 0u32, opts.lsq_warm);
                let mut extended = 0u32;
                let found = loop {
                    match self.lsq_ray(opts, site, passes, warm, ticks, stats) {
                        None => return false,
                        Some(0) => break false,
                        Some(done) => used = used.saturating_add(done),
                    }
                    if self.build(site, 1.0, dir, ticks, stats) {
                        break true;
                    }
                    if used >= max {
                        // On the way to a certificate: q above the threshold
                        // and rising over the batch. Another batch at this
                        // threshold rather than the next rung.
                        let (q_mid, q_end) = self.last_trend;
                        match opts.lsq_extend {
                            Some((tau, k))
                                if extended < k && q_end > tau.to_f64() && q_end > q_mid =>
                            {
                                extended += 1;
                                stats.lsq_extensions += 1;
                                passes = opts.lsq_passes.clamp(1, max);
                                warm = true;
                                continue;
                            }
                            _ => break false,
                        }
                    }
                    stats.lsq_retries += 1;
                    passes = passes.saturating_mul(2).min(max - used);
                    warm = true;
                };
                // Infeasible once a certificate is confirmed: a residual that
                // is not one may be an unfinished solve of a feasible system.
                if found {
                    stats.infeasible += 1;
                }
                found
            }
        };
        if !found {
            stats.no_direction += 1;
            return false;
        }
        stats.directions += 1;
        stats.note_rows(self.weights.len());
        let matrix = site.matrix;
        if self
            .weights
            .iter()
            .any(|&(c, w)| w < 0 && !matrix.is_equality(c))
        {
            stats.ray_lowers += 1;
        }
        if self.weights.iter().any(|&(c, _)| matrix.is_equality(c)) {
            stats.ray_equalities += 1;
        }
        true
    }

    /// Build the restricted LP at `site` into `self.lp`: the closure and
    /// theta's fixings substituted out, rows the box satisfies left out.
    fn restrict(
        &mut self,
        site: &OracleSite<'_>,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) {
        use crate::charge_span;
        use crate::ticks::costs::ORACLE_BUILD_ALPHA;
        crate::trace_scope!("oracle_restrict");
        let OracleSite {
            matrix,
            rc,
            theta,
            crisp,
            le_allowance,
            ..
        } = *site;
        let nv = rc.num_vars();
        self.free_vars.clear();

        // Columns: the closure and theta's fixings are substituted out.
        self.cols.clear();
        let mut num_free = 0i32;
        for j in 0..nv {
            let v = VarId(j as u32);
            let col = match crisp.get(j).copied().flatten() {
                Some(b) => Col::Fixed(b),
                None if rc.rounding_zero(v) => Col::Free(-1),
                None if rc.rc0(v) >= theta => Col::Fixed(true),
                None if rc.rc1(v) >= theta => Col::Fixed(false),
                None => Col::Free(-1),
            };
            let col = match col {
                Col::Free(_) => {
                    self.free_vars.push(v);
                    num_free += 1;
                    Col::Free(num_free - 1)
                }
                fixed => fixed,
            };
            self.cols.push(col);
        }
        let lp = &mut self.lp;
        lp.clear();
        lp.col_lower.resize(num_free as usize, 0.0);
        lp.col_upper.resize(num_free as usize, 1.0);

        // Rows over the free columns. A row the box satisfies whatever the free
        // columns do constrains nothing and is left out.
        self.rows.clear();
        let mut entries: u64 = 0;
        for i in 0..matrix.num_constraints() {
            let c = ConstraintId(i as u32);
            let start = lp.index.len();
            let mut residual = matrix.rhs(c) as f64;
            let (mut lo, mut hi) = (0.0f64, 0.0f64);
            for (j, a) in matrix.row(c) {
                entries += 1;
                match self.cols[j.0 as usize] {
                    Col::Fixed(true) => residual -= a as f64,
                    Col::Fixed(false) => {}
                    Col::Free(k) => {
                        lp.index.push(k);
                        lp.value.push(a as f64);
                        if a > 0 {
                            hi += a as f64;
                        } else {
                            lo += a as f64;
                        }
                    }
                }
            }
            let upper = if matrix.is_equality(c) {
                residual
            } else {
                match le_allowance.get(i).copied().unwrap_or(NO_LE_SIDE) {
                    NO_LE_SIDE => f64::INFINITY,
                    u => residual + u as f64,
                }
            };
            if lo >= residual && hi <= upper {
                lp.index.truncate(start);
                lp.value.truncate(start);
                continue;
            }
            lp.row_start.push(start as i32);
            lp.row_lower.push(residual);
            lp.row_upper.push(upper);
            self.rows.push(c);
        }
        let build = ORACLE_BUILD_ALPHA * (entries + nv as u64);
        charge_span!(ticks, build, "oracle_build", items = entries + nv as u64);
        self.spent += build;
        stats.ticks += build;
    }

    /// Solve `self.lp` with HiGHS; on infeasibility, its certificate is in
    /// `self.ray` and the result is true.
    #[cfg(feature = "highs")]
    fn highs_ray(
        &mut self,
        opts: &OracleOptions,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> bool {
        use crate::highs::Outcome;
        let want_iis = opts.certificate == OracleCertificate::Irreducible;
        let left = self.budget_left(opts, ticks);
        let Some(outcome) = run_lp(
            &mut self.lp,
            &mut self.ray,
            want_iis.then_some(&mut self.iis),
            left,
            ticks,
            &mut self.spent,
            stats,
        ) else {
            return false;
        };
        match outcome {
            Outcome::Feasible => {
                stats.feasible += 1;
                return false;
            }
            Outcome::IterationLimit => return false,
            Outcome::Unknown => {
                stats.unknown += 1;
                return false;
            }
            Outcome::Infeasible => stats.infeasible += 1,
        }
        match opts.certificate {
            OracleCertificate::Ray => {}
            OracleCertificate::LeastL1 => self.sparse_certificate(opts, ticks, stats),
            OracleCertificate::Irreducible => self.irreducible_certificate(opts, ticks, stats),
        }
        true
    }

    #[cfg(not(feature = "highs"))]
    fn highs_ray(&mut self, _: &OracleOptions, _: &mut TickCounter, _: &mut OracleStats) -> bool {
        false
    }

    /// Run at most `passes` least-squares passes on `self.lp` under the
    /// budget, from the last call's point if `warm`. When the residual is not
    /// zero, it is in `self.ray` and the result is the passes run; `None`
    /// when the budget cannot pay for a pass or the residual is zero.
    fn lsq_ray(
        &mut self,
        opts: &OracleOptions,
        site: &OracleSite<'_>,
        passes: u32,
        warm: bool,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> Option<u32> {
        use super::lsq::RunPlan;
        use crate::charge_span;
        use crate::ticks::costs::{
            LSQ_FINISH_ALPHA, LSQ_PASS_ALPHA, LSQ_SAMPLE_ALPHA, LSQ_SETUP_ALPHA,
        };
        crate::trace_scope!("oracle_lsq");
        let entries = self.lp.index.len() as u64;
        let rows = self.lp.row_lower.len() as u64;
        let free = self.free_vars.len() as u64;
        // Setup and every pass also walk each free column, empty or not.
        let size = entries + rows + free;
        let setup = LSQ_SETUP_ALPHA * size;
        let per_pass = (LSQ_PASS_ALPHA * size).max(1);
        let finish = LSQ_FINISH_ALPHA * (free + rows);
        let passes = match self.budget_left(opts, ticks) {
            None => u64::from(passes),
            Some(l) if l < setup + finish + per_pass => {
                stats.budget_skips += 1;
                return None;
            }
            Some(l) => u64::from(passes).min((l - setup - finish) / per_pass),
        };
        let input = LsqInput {
            lp: &self.lp,
            free_vars: &self.free_vars,
            rows: &self.rows,
            num_vars: site.rc.num_vars(),
            num_rows: site.matrix.num_constraints(),
            row_scale: opts.lsq_row_scale,
            warm,
        };
        {
            crate::trace_scope!("oracle_lsq_setup");
            self.lsq.prepare(&input);
            charge_span!(ticks, setup, "oracle_lsq_setup", items = size);
        }
        let logging = crate::oracle_log::enabled();
        if logging && self.logged_objective.is_none() {
            self.logged_objective = Some((self.lsq.objective(), f64::NAN));
        }
        let plan = RunPlan {
            passes,
            log_every: if logging { LOG_SAMPLE_EVERY } else { 0 },
            stop: opts.lsq_stop.map(|(p, tau)| {
                let tau = match opts.lsq_stop_first {
                    Some(first) if !self.any_success => first,
                    _ => tau,
                };
                (u64::from(p), tau.to_f64())
            }),
            trend: opts.lsq_extend.is_some(),
        };
        let run = {
            crate::trace_scope!("oracle_lsq_passes");
            let offset = self.logged_samples.last().map_or(0, |s| s.pass);
            let log = if logging {
                Some(&mut self.logged_samples)
            } else {
                None
            };
            let run = self.lsq.run_planned(input.lp, &plan, offset, log);
            let work = run.done * size;
            charge_span!(
                ticks,
                LSQ_PASS_ALPHA * work,
                "oracle_lsq_pass",
                items = work
            );
            run
        };
        let sampled = run.samples * size;
        if sampled > 0 {
            crate::trace_scope!("oracle_lsq_sample");
            charge_span!(
                ticks,
                LSQ_SAMPLE_ALPHA * sampled,
                "oracle_lsq_sample",
                items = sampled
            );
        }
        let done = run.done;
        self.last_trend = (run.q_mid, run.q_end);
        if logging && let Some(o) = self.logged_objective.as_mut() {
            o.1 = self.lsq.objective();
        }
        let feasible = {
            crate::trace_scope!("oracle_lsq_finish");
            let feasible = self.lsq.finish(&input, &mut self.ray);
            charge_span!(ticks, finish, "oracle_lsq_finish", items = free + rows);
            feasible
        };
        let work = done * size;
        let cost = setup + LSQ_PASS_ALPHA * work + LSQ_SAMPLE_ALPHA * sampled + finish;
        self.spent += cost;
        stats.ticks += cost;
        stats.lsq_passes += done;
        stats.lsq_work += work;
        if feasible {
            stats.feasible += 1;
            return None;
        }
        if run.stopped {
            stats.lsq_stops += 1;
            return None;
        }
        Some(done as u32)
    }

    /// Replace the simplex ray with a certificate of least L1 norm, which
    /// spreads the weight over as few rows as it can. With `y = u − v`, `u`
    /// on the rows' lower sides and `v` on their upper sides:
    ///
    /// ```text
    /// min Σ u + Σ v
    /// Σ_r u_r lo_r − Σ_r v_r up_r − Σ_k s_k ≥ 1      (the margin)
    /// s_k − Σ_r (u_r − v_r) a_rk ≥ 0                  (each free column k)
    /// u, v, s ≥ 0, v_r = 0 where row r has no upper side
    /// ```
    ///
    /// `s_k` is the most free column `k` can contribute, so the margin row says
    /// the combination is violated over the whole box. It is feasible exactly
    /// when the restricted LP is not. The matrix is the restricted LP's,
    /// transposed: its rows become columns here.
    #[cfg(feature = "highs")]
    fn sparse_certificate(
        &mut self,
        opts: &OracleOptions,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) {
        use crate::charge_span;
        use crate::highs::Outcome;
        use crate::ticks::costs::ORACLE_BUILD_ALPHA;
        let left = self.budget_left(opts, ticks);
        let lp = &self.lp;
        let rows = lp.row_lower.len();
        let free = lp.col_lower.len();
        let l1 = &mut self.l1;
        l1.clear();
        l1.colwise = true;
        // Row 0 is the margin, row 1 + k the free column k.
        l1.row_lower.push(1.0);
        l1.row_upper.push(f64::INFINITY);
        l1.row_lower.resize(1 + free, 0.0);
        l1.row_upper.resize(1 + free, f64::INFINITY);
        for r in 0..rows {
            let (start, end) = (
                lp.row_start[r] as usize,
                lp.row_start
                    .get(r + 1)
                    .map_or(lp.index.len(), |&e| e as usize),
            );
            for side in [1.0f64, -1.0] {
                let rhs = if side > 0.0 {
                    lp.row_lower[r]
                } else {
                    lp.row_upper[r]
                };
                l1.row_start.push(l1.index.len() as i32);
                l1.cost.push(1.0);
                l1.col_lower.push(0.0);
                if rhs.is_finite() {
                    l1.col_upper.push(f64::INFINITY);
                    if rhs != 0.0 {
                        l1.index.push(0);
                        l1.value.push(side * rhs);
                    }
                } else {
                    l1.col_upper.push(0.0);
                }
                for e in start..end {
                    l1.index.push(1 + lp.index[e]);
                    l1.value.push(-side * lp.value[e]);
                }
            }
        }
        for k in 0..free {
            l1.row_start.push(l1.index.len() as i32);
            l1.cost.push(0.0);
            l1.col_lower.push(0.0);
            l1.col_upper.push(f64::INFINITY);
            l1.index.push(0);
            l1.value.push(-1.0);
            l1.index.push(1 + k as i32);
            l1.value.push(1.0);
        }
        let entries = l1.value.len() as u64;
        let build = ORACLE_BUILD_ALPHA * entries;
        charge_span!(ticks, build, "oracle_sparse_build", items = entries);
        self.spent += build;
        stats.ticks += build;
        stats.refined += 1;
        let left = left.map(|l| l.saturating_sub(build));
        let outcome = run_lp(
            l1,
            &mut self.l1_solution,
            None,
            left,
            ticks,
            &mut self.spent,
            stats,
        );
        if outcome != Some(Outcome::Feasible) {
            stats.refine_fallback += 1;
            return;
        }
        self.ray.clear();
        self.ray
            .extend((0..rows).map(|r| self.l1_solution[2 * r] - self.l1_solution[2 * r + 1]));
    }

    /// Replace the simplex ray with the certificate of the irreducible
    /// infeasible subset HiGHS found (`self.iis`): the restricted LP on those
    /// rows alone, solved again. An irreducible subset has one certificate up
    /// to scale, so this ray is it.
    ///
    /// HiGHS's deletion filter solves an LP per row it tries to drop, and
    /// reports no iteration count; it is priced as one simplex iteration per
    /// row of the ray it starts from and matrix entry of the LP, a guess.
    #[cfg(feature = "highs")]
    fn irreducible_certificate(
        &mut self,
        opts: &OracleOptions,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) {
        use crate::charge_span;
        use crate::highs::Outcome;
        use crate::ticks::costs::oracle_simplex_ticks;
        let lp = &self.lp;
        // Already done inside HiGHS, so not limited by the budget, only charged.
        let support = self.ray.iter().filter(|y| **y != 0.0).count() as u64;
        let work = support * lp.value.len() as u64;
        charge_span!(
            ticks,
            oracle_simplex_ticks(work),
            "oracle_iis",
            items = work
        );
        self.spent += oracle_simplex_ticks(work);
        stats.ticks += oracle_simplex_ticks(work);
        let left = self.budget_left(opts, ticks);
        stats.refined += 1;
        if self.iis.is_empty() {
            stats.refine_fallback += 1;
            return;
        }
        let sub = &mut self.l1;
        sub.clear();
        sub.col_lower.extend_from_slice(&lp.col_lower);
        sub.col_upper.extend_from_slice(&lp.col_upper);
        for &r in &self.iis {
            let r = r as usize;
            let (start, end) = (
                lp.row_start[r] as usize,
                lp.row_start
                    .get(r + 1)
                    .map_or(lp.index.len(), |&e| e as usize),
            );
            sub.row_start.push(sub.index.len() as i32);
            sub.row_lower.push(lp.row_lower[r]);
            sub.row_upper.push(lp.row_upper[r]);
            sub.index.extend_from_slice(&lp.index[start..end]);
            sub.value.extend_from_slice(&lp.value[start..end]);
        }
        let outcome = run_lp(
            sub,
            &mut self.l1_solution,
            None,
            left,
            ticks,
            &mut self.spent,
            stats,
        );
        if outcome != Some(Outcome::Infeasible) {
            stats.refine_fallback += 1;
            return;
        }
        self.ray.iter_mut().for_each(|y| *y = 0.0);
        for (k, &r) in self.iis.iter().enumerate() {
            self.ray[r as usize] = self.l1_solution[k];
        }
    }

    /// Round `sign` times the ray to integer weights, drop the ones an
    /// inequality cannot take, and build the direction. True if the result
    /// is a certificate for the restricted problem: some multiple of it gains
    /// bound before any column at its cheap value starts to cost.
    ///
    /// Three phases, each in its own region and charged for what it did:
    /// the rounding per LP row, the exact rebuild per matrix entry of the
    /// weighted rows, the margin test per column of the direction and weight.
    fn build(
        &mut self,
        site: &OracleSite<'_>,
        sign: f64,
        dir: &mut Direction,
        ticks: &mut TickCounter,
        stats: &mut OracleStats,
    ) -> bool {
        use crate::charge_span;
        use crate::ticks::costs::{ORACLE_MARGIN_ALPHA, ORACLE_REBUILD_ALPHA, ORACLE_ROUND_ALPHA};
        let matrix = site.matrix;

        let rounded = {
            crate::trace_scope!("oracle_round");
            let rows = self.ray.len() as u64;
            let max = self.ray.iter().fold(0.0f64, |m, y| m.max(y.abs()));
            self.weights.clear();
            if max > 0.0 && max.is_finite() {
                let scale = f64::from(1u32 << RAY_BITS) / max;
                for (r, &y) in self.ray.iter().enumerate() {
                    let w = (sign * y * scale).round();
                    if w == 0.0 {
                        continue;
                    }
                    let c = self.rows[r];
                    let lowers = w < 0.0 && !matrix.is_equality(c);
                    // A negative weight on an inequality uses its `≤` side.
                    if lowers
                        && site
                            .le_allowance
                            .get(c.0 as usize)
                            .copied()
                            .unwrap_or(NO_LE_SIDE)
                            == NO_LE_SIDE
                    {
                        continue;
                    }
                    self.weights.push((c, w as i64));
                }
            }
            let cost = ORACLE_ROUND_ALPHA * rows;
            charge_span!(ticks, cost, "oracle_round", items = rows);
            self.spent += cost;
            stats.ticks += cost;
            !self.weights.is_empty()
        };
        if !rounded {
            return false;
        }

        let built = {
            crate::trace_scope!("oracle_rebuild");
            dir.reset();
            let mut entries = 0u64;
            let mut ok = true;
            'rows: for &(c, w) in &self.weights {
                let w = ActiveScalar::from(w);
                for (j, a) in matrix.row(c) {
                    entries += 1;
                    let Some(v) = w
                        .checked_mul_narrow(ActiveScalar::from(a))
                        .and_then(|t| dir.coeff(j).checked_add_narrow(t))
                    else {
                        ok = false;
                        break 'rows;
                    };
                    dir.set_coeff(j, v);
                }
                let side = if matrix.is_equality(c) {
                    dir.add_eq_weight(c, w).is_ok()
                } else {
                    dir.add_slack_coeff(c, -w).is_ok()
                };
                let Some(rhs) = w
                    .checked_mul_narrow(ActiveScalar::from(matrix.rhs(c)))
                    .and_then(|t| dir.rhs.checked_add_narrow(t))
                else {
                    ok = false;
                    break;
                };
                if !side {
                    ok = false;
                    break;
                }
                dir.rhs = rhs;
            }
            let cost = ORACLE_REBUILD_ALPHA * entries;
            charge_span!(ticks, cost, "oracle_rebuild", items = entries);
            self.spent += cost;
            stats.ticks += cost;
            ok
        };
        if !built {
            return false;
        }

        // The margin over the restricted box, in floating point: the best the
        // free columns and the `≤`-side excesses can do must fall short of the
        // right-hand side. The step computation decides exactly.
        crate::trace_scope!("oracle_margin");
        let mut best = 0.0f64;
        let support = dir.dirty_vars().len() as u64;
        for &j in dir.dirty_vars() {
            let c = Scalar::to_f64(dir.coeff(j));
            match self.cols[j.0 as usize] {
                Col::Fixed(true) => best += c,
                Col::Fixed(false) => {}
                Col::Free(_) => best += c.max(0.0),
            }
        }
        for &(c, w) in &self.weights {
            if w < 0 && !matrix.is_equality(c) {
                let u = site.le_allowance[c.0 as usize];
                best += (-w) as f64 * u as f64;
            }
        }
        let items = support + self.weights.len() as u64;
        let cost = ORACLE_MARGIN_ALPHA * items;
        charge_span!(ticks, cost, "oracle_margin", items = items);
        self.spent += cost;
        stats.ticks += cost;
        best < Scalar::to_f64(dir.rhs)
    }
}

/// Hand `lp` to HiGHS under the budget `left` (ticks; `None`: no limit) and
/// charge for it: loading per matrix entry, then per simplex iteration and
/// matrix entry. The iteration limit is what the budget leaves after
/// loading. `None` if the budget cannot pay for loading the LP.
#[cfg(feature = "highs")]
fn run_lp(
    lp: &mut crate::highs::FeasibilityLp,
    out: &mut Vec<f64>,
    iis: Option<&mut Vec<i32>>,
    left: Option<u64>,
    ticks: &mut TickCounter,
    spent: &mut u64,
    stats: &mut OracleStats,
) -> Option<crate::highs::Outcome> {
    use crate::charge_span;
    use crate::highs::{Outcome, solve};
    use crate::ticks::costs::{
        ORACLE_SETUP_ALPHA, ORACLE_SIMPLEX_ITEMS_PER_TICK, oracle_simplex_ticks,
    };
    let entries = lp.value.len() as u64;
    let size = entries.max(1);
    let setup = ORACLE_SETUP_ALPHA * entries;
    lp.iteration_limit = match left {
        None => None,
        Some(l) if l <= setup => {
            stats.budget_skips += 1;
            return None;
        }
        Some(l) => Some(((l - setup).saturating_mul(ORACLE_SIMPLEX_ITEMS_PER_TICK) / size).max(1)),
    };
    let (outcome, iterations) = solve(lp, out, iis);
    crate::highs::log_call(
        lp,
        ticks.elapsed().saturating_sub(*spent),
        iterations,
        outcome,
    );
    let work = iterations * size;
    charge_span!(ticks, setup, "oracle_setup", items = entries);
    charge_span!(
        ticks,
        oracle_simplex_ticks(work),
        "oracle_simplex",
        items = work
    );
    let cost = setup + oracle_simplex_ticks(work);
    *spent += cost;
    stats.ticks += cost;
    stats.simplex_iterations += iterations;
    stats.lp_entries += entries;
    stats.simplex_work += work;
    if outcome == Outcome::IterationLimit {
        stats.budget_stops += 1;
    }
    Some(outcome)
}
