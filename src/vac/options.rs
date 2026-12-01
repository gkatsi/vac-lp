//! Option structs and defaults for the main loop.
//!
//! Every option that the default configuration does not use carries a label
//! in its documentation, so that the options can be pruned mechanically once
//! the publication artifact is tagged:
//!
//! - *Ablation*: turns off a default feature, for measurement. Keep the ones
//!   the paper's tables use.
//! - *Experimental*: an alternative that is off by default, with where
//!   docs/NOTEBOOK.md measured it and what it concluded.
//! - *Supported*: off by default, but a configuration CI checks as it checks
//!   the default (bounds pinned, proofs verified by VeriPB). Kept.
//! - *Tooling*: checks and diagnostics; no effect on the bound.

use super::*;

/// Default geometric-fold floor (see [`RootClosureCache::fold_min`]).
///
/// *Ablation*: 0 turns the fold off (`--fold-min 0`). docs/NOTEBOOK.md,
/// "Permanent working-matrix fold"; retained.
pub const DEFAULT_FOLD_MIN: usize = 64;

/// Default convergence tolerance, `2^-20`.
///
/// Two things are measured against it: the variable-fixing threshold theta,
/// which stops the loop once it falls this low, and the bound gained by a theta
/// level, which stops the loop once a level gains no more than this.
///
/// A power of two rather than a round decimal, so the value is exact in both
/// scalar backends. It is also far below the granularity that can matter: the
/// bound is consumed as `ceil(delta_zero)`, so refining it by `2^-20` cannot
/// change what a caller sees unless it crosses an integer, and a level gaining
/// that little is not about to cross one.
pub const DEFAULT_TOLERANCE: Rational = Rational::new_raw(1, 1 << 20);

/// Rerunning the theta schedule from its initial level once a run of it ends.
///
/// Lowering theta leaves the coarse levels behind, but the dual moves made at
/// the fine levels can open new progress at the coarse ones. A restart runs the
/// schedule again from the top, and repeats while each run raises the bound.
///
/// On by default. *Ablation*: `--no-restart`. The three fields are tuning
/// parameters, provisional (docs/NOTEBOOK.md, "Restarting the θ schedule after a
/// run").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartOptions {
    /// Restart only after a run that raised the bound by more than this.
    /// `None` uses the convergence tolerance.
    pub min_gain: Option<Rational>,
    /// A restarted run that has used this percentage of the ticks spent
    /// before it without raising the bound is abandoned, and the solve ends.
    pub budget_percent: u32,
    /// The solve ends once it has used this multiple of the ticks the first
    /// run took, however much the restarts are still gaining. `None` lets
    /// restarts continue while each run gains more than `min_gain`.
    pub max_ratio: Option<u32>,
}

/// Default for [`RestartOptions::budget_percent`].
pub const DEFAULT_RESTART_BUDGET_PERCENT: u32 = 30;

/// Default for [`RestartOptions::max_ratio`].
pub const DEFAULT_RESTART_MAX_RATIO: u32 = 5;

/// Default restart policy: on, with the gain measured against the
/// convergence tolerance, a 30% tick budget for each restarted run, and the
/// whole solve capped at 5 times the ticks of the first run.
pub const DEFAULT_RESTART: Option<RestartOptions> = Some(RestartOptions {
    min_gain: None,
    budget_percent: DEFAULT_RESTART_BUDGET_PERCENT,
    max_ratio: Some(DEFAULT_RESTART_MAX_RATIO),
});

/// Default for [`ScheduleOptions::theta_divisor`]: theta halves.
pub const DEFAULT_THETA_DIVISOR: i64 = 2;

/// How the theta schedule descends and when it ends: the factor theta falls
/// by, the convergence tolerance, and whether and how it is rerun from the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleOptions {
    /// A theta level that fixes nothing new is followed by one at
    /// `min(theta / theta_divisor, largest rc below theta)`. A larger divisor
    /// visits fewer levels. Values below 2 are read as 2. With the dyadic
    /// backend a divisor that is not a power of two leaves theta to the rc
    /// jump whenever the quotient is not representable.
    ///
    /// *Experimental* parameter (`--theta-divisor`); default 2. docs/NOTEBOOK.md,
    /// "The θ divisor and restarts on MaxSAT Evaluation 2018".
    pub theta_divisor: i64,
    /// Keep the columns bucketed by reduced-cost magnitude, so that lowering
    /// θ patches the seed base from the columns between the two thresholds
    /// instead of reading every column (docs/ALGORITHM.md §6.3, "Lowering θ").
    /// Same levels and the same steps either way.
    ///
    /// *Ablation*: `--no-theta-buckets`; default on.
    pub theta_buckets: bool,
    /// See [`DEFAULT_TOLERANCE`].
    pub tolerance: Rational,
    /// `None` runs the schedule once.
    pub restart: Option<RestartOptions>,
    /// `None` ends the solve where the restarts end it.
    pub perturb: Option<PerturbOptions>,
    /// End the solve, as the tick budget does, before the first pass after
    /// this many VAC iterations (conflict analyses); `None` sets no limit.
    /// For comparing configurations at an equal iteration count.
    ///
    /// *Tooling*: `--iteration-budget N`. It stops the solve, so it moves the
    /// bound as a tick budget does; it adds no reasoning.
    pub iteration_budget: Option<u64>,
}

impl Default for ScheduleOptions {
    fn default() -> Self {
        Self {
            theta_divisor: DEFAULT_THETA_DIVISOR,
            theta_buckets: true,
            tolerance: DEFAULT_TOLERANCE,
            restart: DEFAULT_RESTART,
            perturb: None,
            iteration_budget: None,
        }
    }
}

/// How a perturbation moves the dual solution off the fixpoint the restarts
/// ended at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerturbMode {
    /// Halve the multipliers of rows taken in random order, until the bound
    /// has fallen by [`PerturbOptions::loss_ppm`].
    Random,
    /// Round every row multiplier down to a multiple of
    /// `2^-`[`PerturbOptions::grid_bits`], which puts the reduced costs on
    /// the same grid and so shortens their significands.
    Round,
    /// `Round`, then `Random`.
    Both,
}

/// Perturbation on stall: where the restarts would end the solve, keep the
/// dual solution if it is the best so far, move off it by a step that may
/// lower the bound, and run the schedule again from there. The solve reports
/// the best dual solution it reached.
///
/// *Experimental*, off by default (`--perturb-on-stall`, `--perturb-mode`,
/// `--perturb-loss-ppm`, `--perturb-grid`). docs/NOTEBOOK.md, "Flat step optima
/// and perturbation on stall": retained as an option; the loss budget and
/// grid are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerturbOptions {
    /// Perturbations per solve.
    pub tries: u32,
    pub mode: PerturbMode,
    /// The random move stops once the bound has fallen by this many parts
    /// per million of `max(|bound|, 1)`.
    pub loss_ppm: u32,
    /// The grid of the rounding move.
    pub grid_bits: u32,
    /// Seed of the random move's row order.
    pub seed: u64,
    /// Perturbation at every theta level: where a level ends, the random move,
    /// each row's multiplier moved by at most theta and the move stopped
    /// once the bound has fallen by this percentage of theta. `None` leaves
    /// the levels alone. Independent of `tries`.
    ///
    /// *Experimental* (`--perturb-each-level`). docs/NOTEBOOK.md, "Perturbation at
    /// every theta level": retained as an option; perturbation on stall is
    /// the better form.
    pub level_loss_pct: Option<u32>,
    /// From the second stall on, move to the midpoint of the dual solution
    /// reached and the best other one instead of perturbing (the move falls
    /// back to perturbation where the two coincide).
    ///
    /// *Experimental* (`--perturb-average`). docs/NOTEBOOK.md, "Averaging two dual
    /// solutions on stall": retained as an option; not a replacement for
    /// perturbation.
    pub average: bool,
}

/// Which optional propagation steps the main loop runs. The knapsack step is
/// off by default; the others are on, and turning one off is a measurement
/// switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropagationOptions {
    /// The knapsack step of propagation (§7.2).
    ///
    /// *Experimental*, off by default (`--knapsack`). docs/NOTEBOOK.md, "Default
    /// against `--pure-lp` on MSE18": its earlier gains came from a misread
    /// dual, and with the `≤` side the bounds measured there are the same
    /// with and without it.
    pub knapsack: bool,
    /// Guided replay of the previous iteration's productive propagator calls.
    ///
    /// *Ablation*: `--no-replay`. docs/NOTEBOOK.md, "Guided propagation replay";
    /// retained.
    pub replay: bool,
    /// Keep the trail across a step and retract only the propagations that
    /// depend on a changed seed or `≤` allowance, instead of rolling back to
    /// the seeds and replaying. Falls back to the rollback whenever a family
    /// that cannot retract is present or the base is rebuilt.
    ///
    /// *Ablation*: `--no-retract`. docs/NOTEBOOK.md, "Retracting instead of
    /// replaying"; retained.
    pub retract: bool,
    /// When integer conflict analysis learns cutting planes (§9.5).
    ///
    /// *Supported*, off by default (`--cut-mode`, `--learn-cuts`,
    /// `--learn-lsq`). docs/NOTEBOOK.md, "Integer conflict analysis on the
    /// corpora".
    pub cuts: CutMode,
    /// Whether it also learns a row whose derivation rounds nothing, a
    /// non-negative combination of the model's rows that the LP implies.
    ///
    /// *Ablation* of a cut mode: `--no-linear-cuts`. docs/NOTEBOOK.md, "Integer
    /// conflict analysis on the corpora", "Not learning plain rows".
    pub linear_cuts: bool,
    /// When integer conflict analysis minimizes a resolvent that is a
    /// clause: removes each literal whose clausal reason (a greedy smallest
    /// set of its reason row's false literals that propagates it) lies in the
    /// clause or is itself removable, as MiniSat minimizes learned clauses
    /// (§9.5), and each literal some row implies false from literals at the
    /// degree. Never, on the last resolvent, or after each resolution step,
    /// with or without the pass through rows (`step-reasons` reads only the
    /// recorded reasons).
    ///
    /// *Supported*: `step` by default (docs/NOTEBOOK.md, "The defaults: slack
    /// literals, minimization and restarts"); `--cut-minimize off` is the
    /// *Ablation*, the other values *Experimental*.
    pub cut_minimize: ClauseMinimization,
    /// Whether learned rows propagate after the model's rows and the groups,
    /// except the row just learned, which propagates first in the pass that
    /// follows it.
    ///
    /// *Ablation* of a cut mode: `--learned-rows-first`. docs/NOTEBOOK.md,
    /// "Learned rows last is the default (2026-10-07)".
    pub learned_last: bool,
    /// Whether the enqueue scan skips rows known quiet (§7.2). Off, every row
    /// is scheduled every pass; a quiet row deduces nothing, but rows queued
    /// at the scan run earlier than a fixing would have queued them, so the
    /// trajectory can differ. A measurement and checking switch.
    ///
    /// *Ablation*: `--no-quiet-rows`. docs/NOTEBOOK.md, "Default against
    /// `--pure-lp` on MSE18"; retained.
    pub quiet_rows: bool,
    /// A seed for the varied order of the queue, or `None` to keep the scan's
    /// order throughout. In the varied order the instances a pass starts with
    /// are shuffled within each queue level, and so are the knapsack offers;
    /// the levels keep their order. It moves the trajectory, not what a pass
    /// can deduce. Which passes use it is `queue_vary_on_stall`'s choice.
    ///
    /// *Ablation*: `--no-queue-seed`. docs/NOTEBOOK.md, "Queue order: seeds, random
    /// picks, and a switch on stall"; retained.
    pub queue_seed: Option<u64>,
    /// With a seed, pop a random pending instance of the lowest level at
    /// every step rather than shuffling the pass's queue once.
    ///
    /// *Experimental* (`--queue-random-pick`). docs/NOTEBOOK.md, "Queue order:
    /// seeds, random picks, and a switch on stall": kept as a switch, not
    /// adopted.
    pub queue_random_pick: bool,
    /// With a seed, choose pass by pass between the default order and the
    /// varied one (shuffled, or random picks), greedily by the bound each
    /// gained per tick (`queue::OrderChoice`).
    ///
    /// *Experimental* (`--queue-adaptive`). docs/NOTEBOOK.md, "Queue order: seeds,
    /// random picks, and a switch on stall": kept as a switch, not adopted.
    pub queue_adaptive: bool,
    /// With a seed, keep the default order until the restarts would end the
    /// solve, then restart once more and run every later pass in the varied
    /// order. On by default; off, every pass is varied.
    ///
    /// *Ablation*: `--no-queue-vary-on-stall`. docs/NOTEBOOK.md, "Queue order:
    /// seeds, random picks, and a switch on stall"; retained.
    pub queue_vary_on_stall: bool,
    /// After each row cutting-planes analysis learns, while the run has added
    /// fewer columns than this, add a 0/1 column `ℓ = [s ≥ t]` for the slack
    /// `s` of the conflicting row, if it is an inequality of the model with
    /// `U ≥ 1`, at `t = ⌈U/2⌉`, with its two defining rows `s ≥ t·ℓ` and
    /// `s ≤ (t−1) + (U−t+1)·ℓ`. They leave the LP optimum unchanged but move
    /// the trajectory. Exercises columns added during a run
    /// (NOTEBOOK.md, "The slack-variables plan, closed", stage V0).
    ///
    /// *Tooling*: `--test-columns`.
    pub test_columns: u32,
    /// In cutting-planes analysis during a run, replace a reason's term on a
    /// slack bounded by its `≤` side's allowance, when dividing the reason
    /// would lose it, by the literal `ℓ = [s ≥ u+1]` (`u` the bound), a 0/1
    /// column the run adds with its two defining rows `s ≥ (u+1)·ℓ` and
    /// `s ≤ u + (U−u)·ℓ` (ALGORITHM.md §9.5). The run keeps the literals it added and
    /// reuses each at the same bound.
    ///
    /// *Supported*, on by default: it ends analyses that would otherwise
    /// learn without end (docs/NOTEBOOK.md, "The defaults: slack literals,
    /// minimization and restarts"). *Ablation*: `--no-slack-literals`.
    pub slack_literals: bool,
    /// A blocked chain of literals stays blocked for the rest of the solve:
    /// re-blocked after each theta change, restart and perturbation, which
    /// clear every block. Off, it is blocked until theta changes, like a row
    /// rounding blocked.
    ///
    /// *Experimental*: `--persistent-chain-blocks`. docs/OPEN_THREADS.md,
    /// "Slack terms in cutting-planes analysis: fewer special cases".
    pub persistent_chain_blocks: bool,
}

/// The default seed of the varied queue order (`PropagationOptions::queue_seed`).
/// The default order runs until the restarts stall, and the varied order
/// after that: on PB25 and MaxSAT 2024 this raised the bound on 78 of 460
/// instances whose bound depends on the order and lowered none, at 12% more
/// ticks (geometric mean; docs/NOTEBOOK.md).
pub const DEFAULT_QUEUE_SEED: u64 = 1;

impl Default for PropagationOptions {
    fn default() -> Self {
        Self {
            knapsack: false,
            replay: true,
            retract: true,
            cuts: CutMode::Off,
            linear_cuts: true,
            cut_minimize: ClauseMinimization::Step,
            learned_last: true,
            quiet_rows: true,
            queue_seed: Some(DEFAULT_QUEUE_SEED),
            queue_random_pick: false,
            queue_adaptive: false,
            queue_vary_on_stall: true,
            test_columns: 0,
            slack_literals: true,
            persistent_chain_blocks: false,
        }
    }
}

/// Every option of the main loop ([`vac_with_stats`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopOptions {
    /// Check the dual identity after every step and the reduced-cost-fixing
    /// certificate at the end. Slow.
    ///
    /// *Tooling*: `--verify-dual`.
    pub verify_dual_each_iteration: bool,
    /// Bound the LP relaxation alone: no reduced-cost fixing and no
    /// bound-consistency forcing, so that the bound is an LP dual bound the
    /// terminal check can reconstruct exactly.
    ///
    /// *Ablation* and *tooling*: `--pure-lp`.
    pub pure_lp: bool,
    pub propagation: PropagationOptions,
    /// See [`DEFAULT_FOLD_MIN`]; 0 turns the fold off.
    pub fold_min: usize,
    pub schedule: ScheduleOptions,
    pub oracle: OracleOptions,
    pub foic: FoicOptions,
}

/// How far F∅IC, the row-by-row ascent before the main loop, is run
/// (docs/OPEN_THREADS.md, "F∅IC: a cheap start, not a solver").
///
/// The default runs it to its fixpoint and skips the rows that cannot gain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FoicOptions {
    /// Rounds per F∅IC call; `None` runs to the fixpoint. The first round
    /// visits every row once, each later one the rows a step of the round
    /// before woke; in the last round a step wakes nothing. 0 skips F∅IC.
    /// The calls after the root closure (rows woken by new fixings) get the
    /// same number of rounds each.
    ///
    /// *Experimental*: `--foic-rounds N`.
    pub max_rounds: Option<u32>,
    /// Skip, without a knapsack, a row on which every column has zero
    /// reduced cost and whose multiplier cannot be lowered (an equality, or
    /// a zero slack reduced cost): its best step gains nothing. F∅IC's result
    /// is unchanged; it saves the knapsack (9–13 % sooner to a share of the
    /// gap on PB25, MSE24 and GeomSurf-7: docs/NOTEBOOK.md, "F∅IC rounds and
    /// rows that cannot gain").
    ///
    /// On by default. *Ablation*: `--no-foic-skip-costless`.
    pub skip_costless: bool,
}

impl Default for FoicOptions {
    fn default() -> Self {
        Self {
            max_rounds: None,
            skip_costless: true,
        }
    }
}

impl FoicOptions {
    /// Whether a step in round `round` (from 1) may wake rows for the next.
    pub fn wakes_after(&self, round: u32) -> bool {
        self.max_rounds.is_none_or(|m| round < m)
    }
}

/// Directions from a feasibility LP at a theta level's fixpoint
/// (`src/vac/oracle.rs`).
///
/// *Supported*: `--oracle-directions` (with `--oracle-backend highs`, the
/// default, it needs the cargo feature `highs`), `--oracle-backend`,
/// `--oracle-min-theta`, `--oracle-max-calls`, `--oracle-budget`,
/// `--oracle-at-stall`, `--oracle-no-fixpoints`, `--oracle-lsq-passes`,
/// `--oracle-lsq-max-passes`, and `--learn-lsq` (learning with the
/// least-squares direction at stalls). *Experimental*: `--oracle-certificate`.
/// *Ablation*: `--oracle-lsq-unscaled`, `--oracle-lsq-cold`. *Experimental*:
/// `--oracle-skip-identical`, `--oracle-ladder-resume`, `--oracle-lsq-stop`,
/// `--oracle-lsq-stop-first`, `--oracle-lsq-extend`.
///
/// The LP solver's work is charged at a guessed rate per simplex iteration,
/// so with the oracle on, ticks stay deterministic but are not a realistic
/// proxy for CPU time (`docs/TICKS.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OracleOptions {
    pub enabled: bool,
    /// The oracle runs only at levels with theta at or above this: at a small
    /// theta a direction can gain little more than theta.
    pub min_theta: Rational,
    /// LPs solved per solve, at most.
    pub max_calls: u32,
    /// Which certificate of infeasibility becomes the direction.
    /// *Experimental* beyond the default ray.
    pub certificate: OracleCertificate,
    /// The oracle may spend at most this multiple of the ticks the rest of
    /// the solver has spent; each LP gets the iteration limit that keeps it
    /// inside. The certificate's rounding, rebuild and margin test are not
    /// reserved, so one call may overrun it by their cost. `None`: no limit.
    pub budget: Option<Rational>,
    /// What solves the restricted LP.
    pub backend: OracleBackend,
    /// Where the restarts would end the solve, before any perturbation, try
    /// the oracle at a ladder of thresholds, from the largest reduced cost
    /// down, halving, to `min_theta`; the first direction that gives a step
    /// is taken and the schedule runs again from there. At most this many
    /// stalls. 0: off. *Supported*.
    pub stall_tries: u32,
    /// Call the oracle at each level's fixpoint (off: only at stalls, as
    /// configured). *Supported*.
    pub at_fixpoints: bool,
    /// Least-squares backend: coordinate-descent passes before the residual
    /// is first tried as a certificate.
    pub lsq_passes: u32,
    /// Least-squares backend: passes per call in all, at most (the passes
    /// double after each residual that is not a certificate).
    pub lsq_max_passes: u32,
    /// Least-squares backend: weight row i by 1/‖a_i‖ (off: *Ablation*).
    pub lsq_row_scale: bool,
    /// Least-squares backend: start each call from the previous call's
    /// values (off: *Ablation*, every call starts at ½ and slack 0).
    pub lsq_warm: bool,
    /// Stall ladder: skip a rung whose restricted problem is identical to the
    /// one the last call in this ladder solved (same fixed columns, same row
    /// bounds). *Experimental*.
    pub skip_identical: bool,
    /// Stall ladder: after a ladder found a direction at threshold t, start
    /// the next one at 2t (or lower, at the largest reduced cost) rather than
    /// at the largest reduced cost. The restricted LP only shrinks as the
    /// threshold falls, so a direction above 2t is not lost: a lower rung
    /// finds one, with a smaller threshold. *Experimental*.
    pub ladder_resume: bool,
    /// Least-squares backend: at pass p of a call, stop it with no direction
    /// when q (the lower bound on the distance from the rows' lower sides to
    /// the image of the box over the upper bound, `LsqSample::q`) is below
    /// tau: the call is heading for a feasible point. `(p, tau)`; `None`: off.
    /// *Supported* under `--learn-lsq`, which sets `(30, -10)`; off otherwise
    /// (*Ablation*: `--no-oracle-lsq-stop`).
    pub lsq_stop: Option<(u32, Rational)>,
    /// `lsq_stop`'s threshold until a stall ladder of the solve has found a
    /// direction (`None`: `lsq_stop`'s own): the ladders before it build the
    /// warm start their success needs, so a lower one spares them.
    /// *Supported* under `--learn-lsq`, which sets -100.
    pub lsq_stop_first: Option<Rational>,
    /// Least-squares backend: when a call ends without a direction but with
    /// q above tau and higher than at the call's middle (on the way to a
    /// certificate), run another `lsq_passes` passes at the same threshold,
    /// up to k times, before the ladder halves it. `(tau, k)`; `None`: off.
    /// *Experimental*.
    pub lsq_extend: Option<(Rational, u32)>,
}

/// What solves the oracle's restricted LP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OracleBackend {
    /// HiGHS's dual simplex, whose Farkas ray is the direction (feature `highs`).
    #[default]
    Highs,
    /// Box least squares by projected coordinate descent, whose residual is
    /// the direction (`src/vac/lsq.rs`). No LP solver; floating point, the
    /// direction checked exactly as the ray is.
    LeastSquares,
}

/// The certificate the oracle takes from an infeasible restricted LP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OracleCertificate {
    /// The dual simplex's ray, as it comes.
    #[default]
    Ray,
    /// A certificate of least L1 norm, from a second LP. Not least support:
    /// it tends to use more rows than the ray.
    LeastL1,
    /// The certificate of an irreducible infeasible subset of the rows, which
    /// HiGHS finds from the ray by a deletion filter: no row can be dropped.
    Irreducible,
}

impl Default for OracleOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            min_theta: Rational::new_raw(1, 1 << 10),
            max_calls: 1000,
            certificate: OracleCertificate::Ray,
            budget: Some(Rational::from(100)),
            backend: OracleBackend::Highs,
            stall_tries: 0,
            at_fixpoints: true,
            lsq_passes: 100,
            lsq_max_passes: 100,
            lsq_row_scale: true,
            lsq_warm: true,
            skip_identical: false,
            ladder_resume: false,
            lsq_stop: None,
            lsq_stop_first: None,
            lsq_extend: None,
        }
    }
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            verify_dual_each_iteration: false,
            pure_lp: false,
            propagation: PropagationOptions::default(),
            fold_min: DEFAULT_FOLD_MIN,
            schedule: ScheduleOptions::default(),
            oracle: OracleOptions::default(),
            foic: FoicOptions::default(),
        }
    }
}
