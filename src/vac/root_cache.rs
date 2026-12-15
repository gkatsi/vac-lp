//! Per-solve state kept across passes: the root closure, the virtual seed
//! base, the folded working matrix and the rows known quiet.

use super::*;
use crate::sparse::build_csc_into;
use crate::ticks::costs::{
    LE_ALLOWANCE_LITERAL_ALPHA, RETRACT_KEEP_ALPHA, RETRACT_RECHECK_ALPHA, RETRACT_SWEEP_ALPHA,
    RETRACT_TAINT_ALPHA,
};

/// The root closure's slack, with each row's range taken from it when the
/// closure last moved. Fixing a variable only narrows a row's range, so
/// comparing ranges reads one cold array where comparing both sides reads two.
#[derive(Clone, Copy)]
pub(super) struct RootSlack<'a> {
    pub(super) slack: &'a ConstraintSlack,
    pub(super) range: &'a [i64],
}

impl RootSlack<'_> {
    /// Whether only root-closure literals are fixed in `c` under `slack`.
    #[inline]
    pub(super) fn matches(&self, slack: &ConstraintSlack, c: ConstraintId) -> bool {
        let matches = slack.lhs_range(c) == self.range[c.0 as usize];
        debug_assert_eq!(
            matches,
            slack.lhs_max(c) == self.slack.lhs_max(c) && slack.lhs_min(c) == self.slack.lhs_min(c)
        );
        matches
    }
}

/// Offer the rows the enqueue scan left for their knapsack alone, once the
/// pass has drained its queue without a conflict, and empty the list. A free
/// literal that alone covers a row proves its knapsack inert in O(1), without a
/// queue trip. The proof holds at any theta, but only for the state it was
/// read in: a row is marked quiet only while its slack is the root slack, as
/// propagation in this pass may have fixed some of its variables.
#[allow(clippy::too_many_arguments)]
pub(super) fn offer_knapsacks(
    offers: &mut Vec<ConstraintId>,
    fmatrix: &ConstraintMatrix,
    slack: &ConstraintSlack,
    root: RootSlack<'_>,
    rc: &ReducedCosts,
    trail: &Trail,
    buffers: &PropagationBuffers,
    quiet: &mut QuietRows,
    queue: &mut PropQueue,
    ticks: &mut TickCounter,
) {
    if offers.is_empty() {
        return;
    }
    crate::trace_scope!("knapsack_offers");
    let witnessed = offers.len() as u64;
    for c_id in offers.drain(..) {
        if knapsack_offer_is_pointless(c_id, fmatrix, slack, rc, trail, buffers) {
            if root.matches(slack, c_id) {
                quiet.mark_knapsack(c_id);
            }
        } else {
            enqueue_knapsack(queue, c_id);
        }
    }
    charge_span!(
        ticks,
        witnessed * ENQUEUE_WITNESS_ALPHA,
        "knapsack_offers",
        items = witnessed
    );
}

pub(super) const BLOCK_BITS: usize = fixedbitset::Block::BITS as usize;

/// Call `f` on every set bit of `word`, whose bit 0 is index `base`, in
/// ascending order.
#[inline]
pub(super) fn for_each_bit(mut word: fixedbitset::Block, base: usize, mut f: impl FnMut(usize)) {
    while word != 0 {
        f(base + word.trailing_zeros() as usize);
        word &= word - 1;
    }
}

/// Rows known to propagate nothing with only root-closure literals fixed in
/// them (indexed by `ConstraintId`). `knapsack` empties when the closure grows
/// or the seed base is invalidated, and loses a row when a projection changes
/// a reduced cost or the multiplier in it; `bc` empties only when the closure
/// grows, as bound consistency reads no reduced cost and no theta. Neither
/// is cleared by a theta change: a row enters `knapsack` only when its
/// knapsack is inert at every theta.
pub(super) struct QuietRows {
    /// Rows whose knapsack, with no virtual seed in the row, forces nothing
    /// and raises no conflict at any theta.
    pub(super) knapsack: StampSet<u32>,
    /// Rows whose bound consistency forces nothing. Bound consistency reads
    /// only bounds, so a projection does not wake these: a row in this set but
    /// not knapsack-quiet is scheduled for its knapsack alone.
    pub(super) bc: StampSet<u32>,
    /// Rows the enqueue scan must visit, apart from the seeded rows and
    /// `le_rows`: a superset of the rows not quiet in both senses. A row
    /// enters when it may have stopped being quiet (a wake, an emptied set, a
    /// new row) and leaves when the scan
    /// visits it and finds it quiet, so the scan's cost follows the rows that
    /// need work rather than the instance.
    pub(super) pending: FixedBitSet,
    /// Rows with a `≤` side inside the current theta level, scheduled every
    /// pass.
    pub(super) le_rows: FixedBitSet,
    /// Whether the enqueue scan skips the rows these sets call quiet
    /// ([`PropagationOptions::quiet_rows`]). The sets are kept either way, so
    /// with it off debug builds check that a row they call quiet deduces
    /// nothing when it runs.
    pub(super) enabled: bool,
    /// Whether the knapsack step runs ([`PropagationOptions::knapsack`]).
    /// With it off every row's knapsack is quiet, and a projection, which
    /// wakes only knapsacks, has nothing to wake.
    pub(super) knapsack_runs: bool,
}

impl QuietRows {
    pub(super) fn new(nc: usize) -> Self {
        Self {
            knapsack: StampSet::new(nc),
            bc: StampSet::new(nc),
            pending: {
                let mut all = FixedBitSet::with_capacity(nc);
                all.insert_range(..);
                all
            },
            le_rows: FixedBitSet::with_capacity(nc),
            enabled: true,
            knapsack_runs: true,
        }
    }

    pub(super) fn resize(&mut self, nc: usize) {
        self.knapsack.resize(nc);
        self.bc.resize(nc);
        let old = self.pending.len();
        self.pending.grow(nc);
        self.pending.insert_range(old..);
        self.le_rows.grow(nc);
    }

    pub(super) fn mark_knapsack(&mut self, c: ConstraintId) {
        self.knapsack.insert(c.0 as usize);
    }

    pub(super) fn wake_knapsack(&mut self, c: ConstraintId) {
        self.knapsack.remove(c.0 as usize);
        self.pending.insert(c.0 as usize);
    }

    pub(super) fn clear_knapsack(&mut self) {
        self.knapsack.clear();
        self.pending.insert_range(..);
    }

    pub(super) fn clear_bc(&mut self) {
        self.bc.clear();
        self.pending.insert_range(..);
    }

    /// Whether row `c`'s knapsack is known to do nothing.
    #[inline]
    pub(super) fn knapsack_quiet(&self, c: usize) -> bool {
        self.knapsack.contains(c)
    }
}

pub(super) struct RootClosureCache {
    pub(super) root_trail: Trail,
    pub(super) trail: Trail,
    /// Incremental slack snapshot for `root_trail` (rebuilt with the closure).
    pub(super) root_slack: ConstraintSlack,
    /// Working slack, kept in sync with `trail`. Propagated suffixes are rolled
    /// back incrementally on ordinary iterations; root/theta rebuilds restore a
    /// dense snapshot.
    pub(super) slack: ConstraintSlack,
    pub(super) queue: PropQueue,
    pub(super) propagation_buffers: PropagationBuffers,
    pub(super) valid: bool,
    pub(super) rc_fixed_len: usize,
    /// Counts the changes of the root closure: each build, and each extension
    /// that fixed something or took new reduced-cost fixings. The closure can
    /// grow without new fixings, when rows given back or unblocked propagate.
    closure_epoch: u64,
    pub(super) root_len: usize,
    /// End of the persistent `[root | virtual assignments]` trail prefix.
    pub(super) virtual_end: usize,
    /// Whether working slack was restored from the already-patched virtual
    /// snapshot on the current restart.
    pub(super) slack_matches_vbase: bool,
    /// The working slack's count of applied column entries
    /// ([`ConstraintSlack::entries`]) when the pass started, so that a
    /// restart knows what undoing the pass's fixings would cost.
    pass_entries: u64,

    // ── Retraction (*Experimental*, `PropagationOptions::retract`) ───────────
    /// The last pass ended with a step, and the next keeps its trail,
    /// retracting only what the step invalidated. Set by the main loop.
    pub(super) keep_suffix: bool,
    /// The working trail still holds the last pass's propagations when
    /// [`Self::apply_virtual_seeds`] runs.
    suffix_on_trail: bool,
    /// This pass starts from the last pass's trail.
    pub(super) kept: bool,
    /// Variables retracted or whose seed changed, and rows holding one (or
    /// whose allowance changed): an entry whose reason is such a row is
    /// retracted too.
    retract_vars: StampSet<u32>,
    retract_rows: StampSet<u32>,
    /// The literals the last retraction took off the trail.
    pub(super) retracted: Vec<VarId>,
    /// The columns whose seed the patch after a retraction changes; each may
    /// free a literal that a kept propagation forces.
    reseeded: Vec<VarId>,
    /// A moving average of the ticks a pass that did not keep the trail
    /// spent up to its conflict: what retracting is weighed against.
    replay_pass_ticks: u64,
    /// The suffix taken off the trail, `0` for a retracted entry, and the
    /// number kept.
    detached: Vec<i32>,
    kept_count: usize,
    /// Per family and rule: 0 unknown, 1 when the row on the trail is the
    /// whole reason, 2 when the family explains it.
    explained_cache: Vec<u8>,
    /// For each position of the old suffix, the kept entries before it.
    kept_before: Vec<u32>,
    pub(super) retract_stats: RetractStats,
    /// Whether a fallback records the kept suffix for guided replay (set by
    /// the main loop from `PropagationOptions::replay`), the record, and
    /// whether the last fallback made one.
    pub(super) replay_on_fallback: bool,
    pub(super) fallback_replay: Vec<ReplayEntry>,
    pub(super) fallback_replay_ready: bool,

    // ── Incremental virtual-phase base (§2.1) ─────────────────────────────────
    // The virtual seed set (root closure + variables fixed by the virtual phase)
    // is stable across inner-loop iterations except for the variables an EPT step
    // dirties. Rather than rescan all `nv` variables and re-`on_fix` every seed on
    // each iteration, we maintain the seeded slack snapshot and the per-variable
    // seed decisions, rebuilding once per theta level and patching only dirty
    // variables after each step.
    /// Per-variable virtual seed decision: 0 = none, 1 = fixed to 1, 2 = fixed to 0.
    pub(super) seed_value: Vec<i8>,
    /// Virtual decisions changed by the previous projection and awaiting a
    /// sparse update of the persistent working-trail segment.
    pub(super) virtual_changes: Vec<VarId>,
    /// Set when θ was lowered by a patch: the next installation of the seed
    /// segment puts it in variable order, as a rebuild would, so that
    /// lowering by a patch follows the rebuild's trajectory.
    pub(super) virtual_sort: bool,
    /// The decisions the last patch changed, with their previous value, for the
    /// group propagators' base.
    pub(super) group_changes: Vec<(VarId, i8)>,
    /// `root_slack` with every current virtual seed applied. Used for rebuilds
    /// and the large-suffix dense fallback instead of replaying every seed.
    pub(super) vbase_slack: ConstraintSlack,
    /// The folded rows holding a virtual seed. Kept with the seed base, so
    /// the enqueue scan reads the seeded rows instead of walking the seeds'
    /// columns every pass. Every seed narrows its rows' activity range, so a
    /// row is seeded exactly when its range in `vbase_slack` is narrower than
    /// in `root_slack`; that comparison, not a count, keeps the set.
    pub(super) seeded_rows: FixedBitSet,
    /// `root_slack.lhs_range` per folded row, taken when the root closure
    /// moves. After a call that forces nothing, the propagation loop compares
    /// the row's range with this one cold read, where both sides of the root
    /// slack would cost two.
    pub(super) root_range: Vec<i64>,
    /// Whether `seed_value` / `vbase_slack` are valid for the current theta/root.
    pub(super) vbase_valid: bool,
    /// Theta the seed base was built for; a change forces a full rebuild.
    pub(super) vbase_theta: Option<ActiveScalar>,
    /// The root closure (`closure_epoch`) the seed base was built for.
    vbase_closure_epoch: u64,
    /// The slack counterpart of `seed_value`: how far each inequality row may
    /// exceed its right-hand side at the current theta, or [`NO_LE_SIDE`]
    /// (see [`PropagationContext::le_allowance`]). Rebuilt with the seed base
    /// and patched for the rows whose multiplier a step changed.
    pub(super) le_allowance: Vec<i64>,
    /// The rows whose allowance may have changed since the families last saw
    /// the allowances (every row when `le_changed_all`); see
    /// [`crate::propagator::LeChanges`].
    pub(super) le_changed: Vec<ConstraintId>,
    pub(super) le_changed_all: bool,
    /// Static per row: the most an inequality row's left-hand side can exceed
    /// its right-hand side, `sum_j max(a_j, 0) - b`. An allowance this large
    /// leaves the `≤` side nothing to rule out. `i64::MIN` for rows that never
    /// get a `≤` side: equalities, and rows a group propagator owns.
    pub(super) le_span: Vec<i64>,
    /// Per row, the rows (A) of every literal `[s_i ≥ t]` on its slack, with
    /// their thresholds; and per row (A), the row of its slack. A row whose
    /// allowance is below the threshold of a literal with a blocked (A) has
    /// no virtual `≤` side ([`Self::allowance_of`]).
    literal_rows: Vec<Vec<(ConstraintId, i64)>>,
    slack_row_of_literal: Vec<Option<ConstraintId>>,
    /// Scratch: the slack rows of the rows (A) a step touched.
    literal_dirty: Vec<ConstraintId>,
    /// Rows whose `≤` side a group propagator owns (see
    /// [`Propagators::owns_le_side`]): the enqueue scan leaves them to it.
    pub(super) le_owned: FixedBitSet,
    /// Every `≤` side is switched off until theta next changes, because a
    /// conflict through one yielded no improving direction (see the abort
    /// handling in [`vac_with_stats`]).
    pub(super) le_suppressed: bool,
    /// Pure-LP mode: build no BC closure (see `rebuild_BC_closure`), so the solve
    /// runs on the raw LP relaxation with an empty crisp set and wall 0.
    pub(super) pure_lp: bool,
    /// Rows joined the matrix during the run (§9.5): the next pass refolds the
    /// working matrix and rebuilds every slack.
    pub(super) rows_added: bool,
    /// The rows of the working matrix the root closure was last built or
    /// extended over; rows past it are enqueued by the next extension.
    closure_rows: usize,
    /// Rows a group propagator gave back (see [`Self::release_row`]) since
    /// the last pass: the next pass refolds the whole working matrix and
    /// propagates them over the root closure.
    released_rows: Vec<ConstraintId>,
    /// Rows that were blocked while the root closure was valid, unblocked
    /// since (see [`Self::unblock_rows`]): a blocked row propagates nothing,
    /// so the next pass propagates them over the root closure.
    unblocked_rows: Vec<ConstraintId>,
    /// The layout `queue` was built over ([`Propagators::layout_generation`]).
    pub(super) queue_generation: u64,
    /// Rows whose `≤` allowance has been computed: those past it were added
    /// since the last full computation.
    pub(super) le_fresh: usize,
    /// Columns by reduced-cost magnitude, kept with the seed base when
    /// `theta_buckets` is set, so that lowering θ patches the base instead of
    /// rebuilding it (see [`Self::lower_theta`]).
    pub(super) buckets: MagnitudeBuckets,
    /// See [`ScheduleOptions::theta_buckets`].
    pub(super) theta_buckets: bool,
    /// The columns a lowering of θ may seed: scratch for [`Self::lower_theta`].
    pub(super) lowered: Vec<VarId>,

    // ── Permanent constraint fold behind the wall (§2.2) ──────────────────────
    // The below-wall crisp closure (rc-fixed ∪ BC-forced) is permanent, so we
    // fold its variables out of a *working* copy of the matrix once per geometric
    // epoch. The propagation gather (`fill_knapsack_vars`, the bound-consistency
    // forcing scans, the incremental slack) reads this folded matrix/CSC instead
    // of the original; conflict analysis / EPT / F∅IC / verify_dual keep reading
    // the original (they reconstruct directions/duals against the original rows).
    /// Working matrix with all below-wall-fixed vars folded out. ConstraintId
    /// indexing is **stable**: fully-fixed rows become empty, never renumbered
    /// (trail reasons store the original `ConstraintId`).
    pub(super) folded_matrix: ConstraintMatrix,
    /// CSC of `folded_matrix`. Folded-out (crisp) vars have empty columns; the
    /// still-unfixed vars keep the identical column they have in the original.
    pub(super) folded_csc: VariableIndex,
    /// Number of crisp members baked into `folded_matrix` (the fold epoch).
    /// Equal to `root_len` at the last refold; the geometric trigger refolds
    /// once `root_len` reaches `2×` this.
    pub(super) folded_len: usize,
    /// Rows known to propagate nothing at the root closure; see [`QuietRows`].
    pub(super) quiet: QuietRows,
    /// Geometric-fold floor: refold once the closure reaches `2×` the last-folded
    /// size, but never below this many members (avoids churning tiny early
    /// folds). `usize::MAX` disables folding entirely (the working matrix stays an
    /// identity copy of the original) — used by the fold-on/fold-off differential
    /// test and available as a tuning knob.
    pub(super) fold_min: usize,

    // ── Proof-log BC-forced literal log (proof/verify only) ───────────────────
    /// When set, every BC-forced (`Propagated`) closure literal is logged in
    /// discovery order, tagged with the rc-fixed *prefix length* at which it
    /// became forced (0 = forced by the rows alone). The prooflog emitter and the
    /// certificate verifier consume this to interleave `rup` BC units between
    /// rc-fixing groups **without re-running propagation** — the closure is a
    /// consumed solver fact, per docs/VERIPB.md. Off (empty, zero cost) on normal
    /// solves.
    pub(super) collect_bc: bool,
    pub(super) bc_log: Vec<(VarId, bool, usize)>,
    /// Dedup marker (indexed by `VarId`): whether a variable is already in
    /// `bc_log`, so the same forced literal is logged once at its earliest prefix.
    pub(super) bc_logged: Vec<bool>,
}

/// Column fan-outs of the seeds a patch changed: `patched` for the slack
/// updates, `counted` for the seeded-row updates.
#[derive(Default)]
struct PatchedColumns {
    patched: u64,
    counted: u64,
}

/// Log the BC-forced (`Propagated`) literals in `root_trail[from..]` into
/// `bc_log` at `prefix` (their forcing rc-fixed prefix length), skipping rc-fixed
/// (`Virtual`) entries and any variable already marked in `bc_logged`. A free
/// function (not a method) so it borrows only these three fields, leaving the
/// caller's `folded_matrix`/`folded_csc` borrow (`folded_problem`) intact.
/// Proof/verify only — call sites gate on `collect_bc`.
pub(super) fn log_bc_forced(
    root_trail: &Trail,
    bc_log: &mut Vec<(VarId, bool, usize)>,
    bc_logged: &mut [bool],
    from: usize,
    prefix: usize,
) {
    for (j, v) in root_trail.entries_from(from) {
        if matches!(root_trail.reason(j), Reason::Propagated { .. }) && !bc_logged[j.0 as usize] {
            bc_logged[j.0 as usize] = true;
            bc_log.push((j, v, prefix));
        }
    }
}

/// The most row `c`'s left-hand side can exceed its right-hand side, or
/// `i64::MIN` for a row that never gets a `≤` side (see
/// [`RootClosureCache::le_span`]).
pub(super) fn le_span(matrix: &ConstraintMatrix, c: ConstraintId, groups: &Propagators) -> i64 {
    if matrix.is_equality(c) || groups.is_owned(c) && !groups.owns_le_side(c) {
        return i64::MIN;
    }
    matrix
        .row(c)
        .try_fold(0i64, |sum, (_, a)| sum.checked_add(a.max(0)))
        .and_then(|max| max.checked_sub(matrix.rhs(c)))
        .unwrap_or(i64::MIN)
}

/// The rows whose `≤` side a group propagator owns.
fn le_owned_rows(nc: usize, groups: &Propagators) -> FixedBitSet {
    let mut set = FixedBitSet::with_capacity(nc);
    for i in 0..nc {
        if groups.owns_le_side(ConstraintId(i as u32)) {
            set.insert(i);
        }
    }
    set
}

#[cfg(feature = "mem-profile")]
impl RootClosureCache {
    /// Record the heap held by each part with [`crate::memprof::note`].
    pub(super) fn memprof_parts(&self) {
        use crate::memprof::{note, vec_bytes};
        let bits = |b: &FixedBitSet| b.len().div_ceil(8);
        note(
            "  root cache: trails",
            self.root_trail.heap_bytes() + self.trail.heap_bytes(),
        );
        note("  root cache: root slack", self.root_slack.heap_bytes());
        note("  root cache: working slack", self.slack.heap_bytes());
        note(
            "  root cache: seed-base slack",
            self.vbase_slack.heap_bytes(),
        );
        note("  root cache: queue", self.queue.heap_bytes());
        note(
            "  root cache: quiet rows",
            self.quiet.knapsack.heap_bytes()
                + self.quiet.bc.heap_bytes()
                + bits(&self.quiet.pending)
                + bits(&self.quiet.le_rows),
        );
        note(
            "  root cache: per-row arrays",
            vec_bytes(&self.root_range)
                + vec_bytes(&self.le_allowance)
                + vec_bytes(&self.le_span)
                + bits(&self.seeded_rows)
                + bits(&self.le_owned)
                + self.retract_rows.heap_bytes()
                + vec_bytes(&self.explained_cache),
        );
        note(
            "  root cache: per-variable arrays",
            vec_bytes(&self.seed_value)
                + self.retract_vars.heap_bytes()
                + vec_bytes(&self.detached)
                + vec_bytes(&self.kept_before)
                + vec_bytes(&self.bc_logged)
                + vec_bytes(&self.slack_row_of_literal)
                + vec_bytes(&self.literal_rows)
                + self.literal_rows.iter().map(vec_bytes).sum::<usize>(),
        );
        note("  root cache: theta buckets", self.buckets.heap_bytes());
        note(
            "  root cache: lists",
            vec_bytes(&self.retracted)
                + vec_bytes(&self.reseeded)
                + vec_bytes(&self.virtual_changes)
                + vec_bytes(&self.group_changes)
                + vec_bytes(&self.le_changed)
                + vec_bytes(&self.lowered)
                + vec_bytes(&self.released_rows)
                + vec_bytes(&self.unblocked_rows)
                + vec_bytes(&self.fallback_replay)
                + vec_bytes(&self.bc_log)
                + vec_bytes(&self.literal_dirty),
        );
    }
}

impl RootClosureCache {
    /// Take in the rows appended to `matrix` since the cache last saw it (rows
    /// learned during the run, §9.5): size the per-row state for them, and
    /// have the next pass fold them into the working matrix and its slacks.
    /// The root closure stays as it is; the rows join it when it next grows.
    pub(super) fn add_rows(&mut self, matrix: &ConstraintMatrix, groups: &Propagators) {
        let nc = matrix.num_constraints();
        let old = self.le_allowance.len();
        if nc == old {
            return;
        }
        self.le_span
            .extend((old..nc).map(|i| le_span(matrix, ConstraintId(i as u32), groups)));
        self.le_allowance.resize(nc, NO_LE_SIDE);
        // Families own rows only from their setup, and a release clears its
        // bit (`release_row`): only the new rows need testing.
        self.le_owned.grow(nc);
        for i in old..nc {
            if groups.owns_le_side(ConstraintId(i as u32)) {
                self.le_owned.insert(i);
            }
        }
        self.quiet.resize(nc);
        if self.queue_generation != groups.layout_generation() {
            self.queue = groups.new_queue();
            self.queue_generation = groups.layout_generation();
        }
        self.rows_added = true;
    }

    /// Take in columns added during the run, up to `num_vars`. They are in no
    /// row the cache has folded, off both trails and unseeded: a new column's
    /// reduced cost is zero until a step moves it, so the seed base stays
    /// valid. Call before [`add_rows`](Self::add_rows) for rows over them.
    pub(super) fn add_columns(&mut self, num_vars: usize) {
        let old = self.seed_value.len();
        if num_vars <= old {
            return;
        }
        self.root_trail.grow_vars(num_vars);
        self.trail.grow_vars(num_vars);
        self.seed_value.resize(num_vars, 0);
        self.bc_logged.resize(num_vars, false);
        self.retract_vars.resize(num_vars);
        self.buckets.grow(num_vars);
        for _ in old..num_vars {
            self.folded_csc.push_column();
        }
    }

    /// Take back row `c`, which a group propagator has just released
    /// ([`Propagators::release`]): the next pass refolds it into the working
    /// matrix and rebuilds every slack, schedules it like a new row, and
    /// propagates it over the root closure. The family kept it closed at the
    /// root up to the release, but no longer propagates it, so the literals
    /// the closure gains afterwards reach the row only through the working
    /// matrix.
    pub(super) fn release_row(
        &mut self,
        matrix: &ConstraintMatrix,
        c: ConstraintId,
        groups: &Propagators,
    ) {
        let i = c.0 as usize;
        self.le_span[i] = le_span(matrix, c, groups);
        self.le_owned.set(i, false);
        self.quiet.bc.remove(i);
        self.quiet.knapsack.remove(i);
        self.quiet.pending.insert(i);
        // Its range, read from the emptied row, is stale.
        self.root_range.truncate(self.root_range.len().min(i));
        self.released_rows.push(c);
    }

    /// The working trail when the root closure has not changed: keep the
    /// suffix the step left when asked to, else roll it back.
    fn keep_or_roll_back_suffix(&mut self, keep_suffix: bool, ticks: &mut TickCounter) {
        if keep_suffix && !self.rows_added {
            // Keep the suffix: `apply_virtual_seeds` retracts what the step
            // invalidated, or rolls it back if the base is rebuilt.
            self.suffix_on_trail = true;
            self.slack_matches_vbase = false;
        } else {
            if keep_suffix {
                self.retract_stats.fallbacks += 1;
                self.retract_stats.fallback_closure += 1;
                self.record_fallback_replay(ticks);
            }
            self.roll_back_suffix(ticks);
        }
    }

    /// Clear every row's blocked flag, keeping the rows that held one for the
    /// next pass to propagate over the root closure. The closure was built or
    /// extended while they propagated nothing, so without them it can stop
    /// short of the fixpoint a rebuild would reach.
    pub(super) fn unblock_rows(&mut self, rc: &mut ReducedCosts) {
        // Pure-LP mode fixes nothing at the root, as with released rows.
        if self.valid && !self.pure_lp {
            self.unblocked_rows.extend(
                rc.blocked_candidates()
                    .iter()
                    .copied()
                    .filter(|&c| rc.blocked_constraint(c)),
            );
        }
        rc.reset_blocked_constraint_flags();
    }

    pub(super) fn new(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        pure_lp: bool,
        fold_min: usize,
        collect_bc: bool,
        groups: &Propagators,
    ) -> Self {
        // Start with an identity fold (no crisp members): the folded matrix is a
        // structural copy of the original, so every slack built from it equals a
        // slack built from the original. The first refold happens once the
        // closure lands (see `prepare_pass`). Rows a group propagator owns are
        // emptied in every fold: their propagator handles them.
        let mut folded_matrix = ConstraintMatrix::empty();
        folded_matrix.fold_below_wall_masked_into(matrix, &[], groups.owned_rows());
        let folded_csc = build_csc(&folded_matrix, num_vars);
        #[cfg(feature = "mem-profile")]
        {
            crate::memprof::note("folded matrix (CSR)", folded_matrix.heap_bytes());
            crate::memprof::note("folded column index (CSC)", folded_csc.heap_bytes());
        }
        Self {
            root_trail: Trail::new(num_vars),
            trail: Trail::new(num_vars),
            root_slack: ConstraintSlack::new(&folded_matrix),
            slack: ConstraintSlack::new_without_base(&folded_matrix),
            queue: groups.new_queue(),
            queue_generation: groups.layout_generation(),
            propagation_buffers: PropagationBuffers::default(),
            valid: false,
            rc_fixed_len: 0,
            closure_epoch: 0,
            root_len: 0,
            virtual_end: 0,
            slack_matches_vbase: false,
            pass_entries: 0,
            keep_suffix: false,
            suffix_on_trail: false,
            kept: false,
            retract_vars: StampSet::new(num_vars),
            retract_rows: StampSet::new(matrix.num_constraints()),
            retracted: Vec::new(),
            reseeded: Vec::new(),
            replay_pass_ticks: 0,
            detached: Vec::new(),
            kept_count: 0,
            explained_cache: Vec::new(),
            kept_before: Vec::new(),
            retract_stats: RetractStats::default(),
            replay_on_fallback: false,
            fallback_replay: Vec::new(),
            fallback_replay_ready: false,
            seed_value: vec![0i8; num_vars],
            virtual_changes: Vec::new(),
            virtual_sort: false,
            group_changes: Vec::new(),
            vbase_slack: ConstraintSlack::new_without_base(&folded_matrix),
            seeded_rows: FixedBitSet::new(),
            root_range: Vec::new(),
            vbase_valid: false,
            vbase_theta: None,
            vbase_closure_epoch: u64::MAX,
            le_allowance: vec![NO_LE_SIDE; matrix.num_constraints()],
            literal_rows: Vec::new(),
            slack_row_of_literal: Vec::new(),
            literal_dirty: Vec::new(),
            le_changed: Vec::new(),
            le_changed_all: true,
            le_span: (0..matrix.num_constraints())
                .map(|i| le_span(matrix, ConstraintId(i as u32), groups))
                .collect(),
            le_owned: le_owned_rows(matrix.num_constraints(), groups),
            le_suppressed: false,
            pure_lp,
            rows_added: false,
            closure_rows: 0,
            released_rows: Vec::new(),
            unblocked_rows: Vec::new(),
            le_fresh: 0,
            buckets: MagnitudeBuckets::default(),
            theta_buckets: false,
            lowered: Vec::new(),
            folded_matrix,
            folded_csc,
            folded_len: 0,
            quiet: QuietRows::new(matrix.num_constraints()),
            fold_min,
            collect_bc,
            bc_log: Vec::new(),
            bc_logged: vec![false; num_vars],
        }
    }

    /// Rebuild the root closure if stale, then reset the working trail/slack to
    /// the root. Returns `root_len`. Virtual seeds are applied separately by
    /// [`apply_virtual_seeds`](Self::apply_virtual_seeds).
    ///
    /// `crisp_set` (indexed by `VarId`) is maintained in lock-step with the
    /// closure: every literal in the closure — rc-fixed (`Virtual`) *and*
    /// BC-forced (`Propagated`) — is recorded with its value. It is the full set
    /// of crisp facts conflict analysis treats as a fixed context (folded into
    /// the effective RHS rather than resolved), so the CA `wall` sits at
    /// `root_len` (the top of the closure). Since the closure only grows
    /// monotonically, `crisp_set` is only ever extended: a full rebuild
    /// repopulates it from scratch, an incremental extend appends just the new
    /// literals.
    pub(super) fn prepare_pass(
        &mut self,
        problem: &Problem<'_>,
        rc: &mut ReducedCosts,
        ticks: &mut TickCounter,
        rc_fixed: &[(VarId, bool)],
        crisp_set: &mut [Option<bool>],
        groups: &mut Propagators,
    ) -> Result<usize, StopReason> {
        crate::trace_scope!("prepare_pass");
        let keep_suffix = std::mem::take(&mut self.keep_suffix);
        self.suffix_on_trail = false;
        // Only the restart branch below keeps the suffix; the others reset
        // the trail.
        // Released rows are propagated over the root closure below, by a
        // rebuild or an extension: refold them into the working matrix first.
        // A first build propagates every row and refolds after.
        let refolded = self.valid && !self.released_rows.is_empty();
        let release_due = refolded && !self.pure_lp;
        // Rows unblocked since the closure was last extended propagate over it.
        let unblock_due = self.valid && !self.unblocked_rows.is_empty();
        if refolded {
            self.refold(problem, crisp_set, groups, ticks);
        }
        if keep_suffix && (!self.valid || rc_fixed.len() != self.rc_fixed_len || release_due) {
            self.retract_stats.fallbacks += 1;
            self.retract_stats.fallback_closure += 1;
            self.record_fallback_replay(ticks);
        }
        // BC-closure propagation runs on the *folded* working matrix (of the
        // current epoch): the crisp members discovered here are not yet folded
        // (they still have live rows/columns), and the folded rows carry the
        // identical closure residual/lhs bounds and survivor order, so the
        // closure produced is bit-identical to one built on the original matrix.
        // CA/EPT/F∅IC/verify_dual keep `problem` (the original matrix).
        let folded_problem = Problem {
            matrix: &self.folded_matrix,
            var_index: &self.folded_csc,
            obj: problem.obj,
            var_names: problem.var_names,
        };
        if !self.valid {
            // The closure is built afresh: every row's range is taken again.
            self.root_range.clear();
            self.unblocked_rows.clear();
            // Build in two phases: the rows alone first, then the fixings over
            // that closure. The first phase's literals are the root closure
            // C(0), forced independently of any reduced-cost fixing; the proof
            // log attributes them to the first fixing group (prefix 0), the
            // rest to the current prefix. Both runs, logged or not, build the
            // same way, so logging cannot change what propagation sees.
            let seeded_at_once = self.pure_lp || rc_fixed.is_empty();
            let mut conflict = rebuild_BC_closure(
                &folded_problem,
                rc,
                ticks,
                if seeded_at_once { rc_fixed } else { &[] },
                &mut self.root_trail,
                &mut self.root_slack,
                &mut self.queue,
                &mut self.propagation_buffers,
                self.pure_lp,
                groups,
            )
            .is_some();
            if !seeded_at_once && !conflict {
                if self.collect_bc {
                    log_bc_forced(
                        &self.root_trail,
                        &mut self.bc_log,
                        &mut self.bc_logged,
                        0,
                        0,
                    );
                }
                conflict = extend_BC_closure(
                    &folded_problem,
                    rc,
                    ticks,
                    rc_fixed,
                    self.folded_matrix.num_constraints(),
                    std::iter::empty(),
                    &mut self.root_trail,
                    &mut self.root_slack,
                    &mut self.queue,
                    &mut self.propagation_buffers,
                    groups,
                )
                .is_some();
            }
            // Log BC facts forced by the seed prefix (dedup skips C(0), logged
            // above at prefix 0); attributed to the current rc-fixed prefix. Logged
            // even on conflict: the pre-conflict forced literals are valid units the
            // Infeasible proof's group `pol`s still fold.
            if self.collect_bc {
                log_bc_forced(
                    &self.root_trail,
                    &mut self.bc_log,
                    &mut self.bc_logged,
                    0,
                    rc_fixed.len(),
                );
            }
            // Record the closure before the conflict check, as the incremental
            // branch below does: the literals propagated ahead of the conflict
            // are the stopping state, and `bc_log` already carries them. Exiting
            // first would export an all-`None` closure that reports nothing was
            // forced. Nothing between here and the old position touches
            // `crisp_set` or `root_trail`, so the converging path is unchanged.
            crisp_set.fill(None);
            for (j, v) in self.root_trail.entries_from(0) {
                crisp_set[j.0 as usize] = Some(v);
            }
            if conflict {
                return Err(StopReason::Infeasible(
                    InfeasibilitySource::BoundConsistency,
                ));
            }
            self.valid = true;
            self.rc_fixed_len = rc_fixed.len();
            self.closure_epoch += 1;
            self.closure_rows = self.folded_matrix.num_constraints();
            self.trail.reset_from(&self.root_trail);
            self.root_len = self.trail.len();
            self.virtual_end = self.root_len;
            // The initial closure is deliberately NOT banked here: this branch
            // runs pre-F∅IC, and banking mutates `rc`, which would break the
            // unfolded dual identity F∅IC's accounting (and verification)
            // relies on. `vac_with_stats` banks it right after F∅IC instead.
        } else if rc_fixed.len() != self.rc_fixed_len || release_due || unblock_due {
            // `rc_fixed` grew (it only ever grows), rows were given back, or
            // rows were unblocked. Extend the existing closure
            // incrementally instead of rebuilding from scratch: seed only the
            // new fixings, propagate only their cascade. The new literals land at
            // the top of the trail (above `root_len`); record them in `crisp_set`
            // and advance `root_len` so the CA wall covers them too.
            let prev_root_len = self.root_len;
            let fixings_grew = rc_fixed.len() != self.rc_fixed_len;
            // A row learned since the last pass is folded in only at the end
            // of this one, so an unblocked row may not be in the working
            // matrix yet. It joins the closure with the other new rows when
            // the closure next grows (from `closure_rows`), so it is skipped
            // here.
            let folded_rows = self.folded_matrix.num_constraints();
            let conflict = extend_BC_closure(
                &folded_problem,
                rc,
                ticks,
                &rc_fixed[self.rc_fixed_len..],
                self.closure_rows,
                self.released_rows
                    .iter()
                    .chain(&self.unblocked_rows)
                    .copied()
                    .filter(|c| (c.0 as usize) < folded_rows),
                &mut self.root_trail,
                &mut self.root_slack,
                &mut self.queue,
                &mut self.propagation_buffers,
                groups,
            )
            .is_some();
            let grew = fixings_grew || self.root_trail.len() != prev_root_len;
            if grew {
                self.closure_epoch += 1;
            }
            self.rc_fixed_len = rc_fixed.len();
            self.closure_rows = self.folded_matrix.num_constraints();
            self.unblocked_rows.clear();
            let mut patched: u64 = 0;
            for (j, v) in self.root_trail.entries_from(prev_root_len) {
                crisp_set[j.0 as usize] = Some(v);
                // Only the rows of a newly fixed column change range.
                for c in self.folded_csc.constraints_of(j) {
                    if let Some(r) = self.root_range.get_mut(c.0 as usize) {
                        *r = self.root_slack.lhs_range(c);
                        patched += 1;
                    }
                }
            }
            charge_span!(
                ticks,
                patched * ROOT_RANGE_PATCH_ALPHA,
                "root_range_patch",
                items = patched
            );
            // Log BC facts newly forced by this batch of rc-fixings, attributed to
            // the grown rc-fixed prefix so the emitter emits them after the group.
            // Logged even on conflict: the pre-conflict forced literals are valid
            // units the Infeasible proof's group `pol`s still fold.
            if self.collect_bc {
                log_bc_forced(
                    &self.root_trail,
                    &mut self.bc_log,
                    &mut self.bc_logged,
                    prev_root_len,
                    self.rc_fixed_len,
                );
            }
            if conflict {
                return Err(StopReason::Infeasible(
                    InfeasibilitySource::BoundConsistency,
                ));
            }
            if grew || release_due {
                if keep_suffix && !fixings_grew && !release_due {
                    // Counted above for the other causes.
                    self.retract_stats.fallbacks += 1;
                    self.retract_stats.fallback_closure += 1;
                    self.record_fallback_replay(ticks);
                }
                bank_closure_forcings(&self.root_trail, prev_root_len, rc);
                self.trail.reset_from(&self.root_trail);
                self.root_len = self.trail.len();
                self.virtual_end = self.root_len;
            } else {
                // The unblocked rows forced nothing: the closure, and so the
                // seed base over it, stand.
                self.keep_or_roll_back_suffix(keep_suffix, ticks);
            }
        } else {
            self.keep_or_roll_back_suffix(keep_suffix, ticks);
        }
        // The working trail now contains the root closure and, when the root did
        // not change, the persistent virtual segment. Working slack now matches
        // either the old virtual prefix (incremental path) or the already-patched
        // virtual snapshot (dense path). Root/theta rebuilds restore the seeded
        // snapshot in `apply_virtual_seeds`. The standalone pre-loop call does
        // not use the working slack.

        // Permanent constraint fold (§2.2). `root_len` counts the crisp closure
        // literals exactly (one trail entry per member). Refold geometrically:
        // once the closure has grown to ≥2× the last-folded size (with a small
        // floor to avoid churning tiny early folds), rewrite the working matrix
        // against the full current `crisp_set`, fold its variables out of every
        // row (RHS absorbing the fixed-to-1 contribution), rebuild the CSC, and
        // re-derive the folded static slack base. In pure-LP mode `root_len`
        // stays 0, so the fold never fires.
        let folding = self.fold_min != usize::MAX;
        let fold_due = folding
            && ((self.folded_len == 0 && self.root_len > 0)
                || self.root_len >= 2 * self.folded_len.max(self.fold_min));
        if fold_due || !refolded && !self.released_rows.is_empty() {
            self.refold(problem, crisp_set, groups, ticks);
        } else if self.rows_added {
            self.fold_new_rows(
                problem.matrix,
                if folding { crisp_set } else { &[] },
                groups,
                ticks,
            );
            self.rows_added = false;
        }

        if ticks.budget_exceeded() {
            return Err(StopReason::BudgetExhausted);
        }

        self.released_rows.clear();
        self.queue.clear();
        Ok(self.root_len)
    }

    /// Rewrite the working matrix against `crisp_set` (§2.2), with the rows
    /// the families own emptied, and rebuild what reads it: the CSC, the
    /// slacks' static bases, and the root slack when rows joined or were
    /// given back.
    fn refold(
        &mut self,
        problem: &Problem<'_>,
        crisp_set: &[Option<bool>],
        groups: &Propagators,
        ticks: &mut TickCounter,
    ) {
        let folding = self.fold_min != usize::MAX;
        let nv = crisp_set.len();
        let nnz = problem.matrix.nnz() as u64;
        charge_span!(
            ticks,
            nnz * FOLD_ALPHA + FOLD_BETA,
            "matrix_fold",
            items = nnz
        );
        self.folded_matrix.fold_below_wall_masked_into(
            problem.matrix,
            if folding { crisp_set } else { &[] },
            groups.owned_rows(),
        );
        build_csc_into(&mut self.folded_csc, &self.folded_matrix, nv);
        #[cfg(feature = "mem-profile")]
        {
            crate::memprof::note("folded matrix (CSR)", self.folded_matrix.heap_bytes());
            crate::memprof::note("folded column index (CSC)", self.folded_csc.heap_bytes());
        }
        // `restore_from` does not carry `max_abs`, so refresh the static base
        // (incl. `max_abs`) on every slack whose forcing-scan gate reads the
        // folded rows. The residual/lhs are reset to the folded base = full
        // closure state; the working slack is re-seeded next iteration.
        self.root_slack.recompute_static_from(&self.folded_matrix);
        self.slack.recompute_static_from(&self.folded_matrix);
        self.vbase_slack.recompute_static_from(&self.folded_matrix);
        if self.rows_added || !self.released_rows.is_empty() {
            // A fold to rebuild the slack for new rows covers the closure
            // only when folding is on; replaying it is right either way.
            self.root_slack
                .rebuild_from_trail(&self.folded_csc, &self.root_trail);
            self.rows_added = false;
        }
        if folding {
            self.folded_len = self.root_len;
        }
        self.invalidate_virtual_base();
    }

    /// Roll the working trail back to the seeds: undo the suffix column by
    /// column, or copy the seeded snapshot, whichever costs less.
    fn roll_back_suffix(&mut self, ticks: &mut TickCounter) {
        crate::trace_scope!("restart");
        let propagated_len = self.trail.len() - self.virtual_end;
        // Undo the suffix column by column, or copy the three dense slack
        // arrays of the seeded snapshot, whichever touches fewer entries:
        // a few dense columns can cost more than every row. The slack
        // counts the column entries the pass applied; the count is a
        // price, and either branch is exact.
        let nc = self.slack.stored_rows() as u64;
        let copy_cost = nc * SLACK_RESTORE_ALPHA;
        let undo_cost = self
            .slack
            .entries()
            .wrapping_sub(self.pass_entries)
            .saturating_mul(FIX_COLUMN_ALPHA);
        if undo_cost <= copy_cost {
            // Pop and undo the suffix in one pass. Working slack then
            // describes the old persistent virtual prefix.
            let mut popped_columns: u64 = 0;
            while self.trail.len() > self.virtual_end {
                let entry = self.trail.pop().expect("propagated suffix is non-empty");
                if let Entry::Lit(j, value) = entry {
                    popped_columns += self.folded_csc.degree(j);
                    self.slack.on_unfix(&self.folded_csc, j, value);
                }
            }
            self.slack_matches_vbase = false;
            // The two restart branches are separate charge points: one is
            // column fan-out over the popped suffix, the other a dense copy
            // over constraints, and which runs depends on the columns to undo.
            charge_span!(
                ticks,
                propagated_len as u64 * TRAIL_POP_ALPHA + popped_columns * FIX_COLUMN_ALPHA,
                "restart_pop",
                items = propagated_len as u64
            );
        } else {
            // Copy: the seeded snapshot already contains virtual changes
            // recorded after the preceding EPT. The truncation unassigns
            // each literal as the pop does.
            self.slack.restore_from(&self.vbase_slack);
            self.trail.truncate(self.virtual_end);
            self.slack_matches_vbase = true;
            charge_span!(ticks, copy_cost, "restart_restore", items = nc);
            charge_span!(
                ticks,
                propagated_len as u64 * TRAIL_POP_ALPHA,
                "restart_truncate",
                items = propagated_len as u64
            );
        }
    }

    /// The suffix is about to be rolled back after all: record it for guided
    /// replay, as the step would have without retraction.
    fn record_fallback_replay(&mut self, ticks: &mut TickCounter) {
        if self.replay_on_fallback {
            collect_replay(
                &self.trail,
                self.virtual_end,
                &mut self.fallback_replay,
                ticks,
            );
            self.fallback_replay_ready = true;
        }
    }

    /// Whether the kept trail can be retracted rather than rolled back: every
    /// family keeps its state across a retraction, no knapsack runs, every
    /// allowance did not move at once, and no slack bound is on the trail.
    fn can_retract(&self, groups: &Propagators) -> bool {
        groups.supports_retract()
            && !self.quiet.knapsack_runs
            && !self.le_changed_all
            && !self.trail.has_slack_bounds()
    }

    /// Take off the kept suffix every propagation the step may have
    /// invalidated, keeping the rest in `detached` with the working slack
    /// still counting it. A propagation is invalidated when its variable's
    /// seed changed, or when its reason row holds a changed seed or a
    /// retracted variable, or had its allowance changed: otherwise every
    /// entry of the row fixed before it is still fixed to the same value,
    /// under the same allowance, and the row still forces it. `csc` is the
    /// column index of the whole model, the rows the families own included.
    ///
    /// The suffix is classified before anything changes. When retracting
    /// would cost more ticks than a pass propagating from the base has
    /// lately cost (a literal made true with many more watchers than the
    /// literals such a pass makes false, say), the trail is left as it was
    /// and `false` returned, for the caller to roll the suffix back.
    fn retract_suffix(
        &mut self,
        csc: &VariableIndex,
        num_rows: usize,
        groups: &mut Propagators,
        ticks: &mut TickCounter,
    ) -> bool {
        crate::trace_scope!("retract");
        let ve = self.virtual_end;
        if self.retract_vars.len() < self.seed_value.len() {
            self.retract_vars.resize(self.seed_value.len());
        }
        if self.retract_rows.len() < num_rows {
            self.retract_rows.resize(num_rows);
        }
        self.retract_vars.clear();
        self.retract_rows.clear();
        self.retracted.clear();
        self.reseeded.clear();
        self.kept_before.clear();
        let families = 256 * groups.num_families();
        self.explained_cache.clear();
        self.explained_cache.resize(families, 0);
        let mut walked: u64 = 0;
        // What retracting reads beyond the sweep: the families' entries for
        // each literal taken off or reseeded, and two fan-outs of its column
        // (the slack and the rows woken).
        let mut retract_cost: u64 = 0;
        for &j in &self.virtual_changes {
            if let Some(value) = self.trail.value(j) {
                retract_cost += groups.retract_cost(j, value);
            }
            self.retract_vars.insert(j.0 as usize);
            for c in csc.constraints_of(j) {
                self.retract_rows.insert(c.0 as usize);
            }
            walked += csc.degree(j);
        }
        for &c in &self.le_changed {
            self.retract_rows.insert(c.0 as usize);
        }
        self.detached.clear();
        self.detached.extend_from_slice(self.trail.suffix(ve));
        // A family entry is priced as a recheck of a short clause, a column
        // entry as a fixing's; the classification stops once the estimate
        // passes what a pass from the base has lately cost.
        let budget = self.replay_pass_ticks;
        let estimate = |swept: u64, walked: u64, cost: u64| {
            swept * RETRACT_SWEEP_ALPHA
                + walked * RETRACT_TAINT_ALPHA
                + cost * RETRACT_RECHECK_ALPHA
        };
        let mut kept: u32 = 0;
        let mut swept: u64 = 0;
        let mut over = false;
        for p in 0..self.detached.len() {
            swept += 1;
            self.kept_before.push(kept);
            let code = self.detached[p];
            let (j, value) = Trail::decode(code);
            let Reason::Propagated {
                constraint, kind, ..
            } = *self.trail.reason_ref(j)
            else {
                unreachable!("only propagated entries occur above virtual_end")
            };
            let row_reason = match kind {
                PropagationKind::Bound => true,
                PropagationKind::Knapsack => false,
                PropagationKind::Family { family, rule, .. } => {
                    let slot = &mut self.explained_cache[family as usize * 256 + rule as usize];
                    if *slot == 0 {
                        *slot = 1 + groups.explained(family, rule) as u8;
                    }
                    *slot == 1
                }
            };
            if row_reason
                && !self.retract_vars.contains(j.0 as usize)
                && !self.retract_rows.contains(constraint.0 as usize)
            {
                kept += 1;
                continue;
            }
            self.detached[p] = 0;
            self.retracted.push(j);
            self.retract_vars.insert(j.0 as usize);
            for c in csc.constraints_of(j) {
                self.retract_rows.insert(c.0 as usize);
            }
            walked += csc.degree(j);
            retract_cost += groups.retract_cost(j, value) + 2 * self.folded_csc.degree(j);
            if budget > 0 && estimate(swept, walked, retract_cost) > budget {
                over = true;
                break;
            }
        }
        self.kept_before.push(kept);
        charge_span!(
            ticks,
            swept * RETRACT_SWEEP_ALPHA,
            "retract_sweep",
            items = swept
        );
        charge_span!(
            ticks,
            walked * RETRACT_TAINT_ALPHA,
            "retract_taint",
            items = walked
        );
        if over || budget > 0 && estimate(swept, walked, retract_cost) > budget {
            self.retracted.clear();
            return false;
        }
        // Commit: take the suffix off and the retracted entries with it.
        self.trail.truncate_detached(ve);
        for &j in &self.virtual_changes {
            if let Some(value) = self.trail.value(j) {
                groups.retracted(j, value);
            }
        }
        self.reseeded.extend_from_slice(&self.virtual_changes);
        let mut unfixed_columns: u64 = 0;
        for &j in &self.retracted {
            let value = self.trail.value(j).expect("a retracted entry is assigned");
            self.trail.unassign_detached(j);
            unfixed_columns += self.folded_csc.degree(j);
            self.slack.on_unfix(&self.folded_csc, j, value);
            groups.retracted(j, value);
        }
        groups.charge_retracted(ticks);
        self.kept_count = kept as usize;
        self.retract_stats.passes += 1;
        self.retract_stats.kept += kept as u64;
        self.retract_stats.retracted += self.retracted.len() as u64;
        charge_span!(
            ticks,
            unfixed_columns * FIX_COLUMN_ALPHA,
            "retract_unfix",
            items = unfixed_columns
        );
        true
    }

    /// Push the kept propagations back above the patched seeds, each reason
    /// cutoff moved to the same entries. `old_ve` is where the suffix
    /// started before the patch.
    fn repush_kept(&mut self, old_ve: usize, ticks: &mut TickCounter) {
        let ve = self.virtual_end;
        for p in 0..self.detached.len() {
            let code = self.detached[p];
            if code == 0 {
                continue;
            }
            let (j, _) = Trail::decode(code);
            let Reason::Propagated { antecedent_end, .. } = *self.trail.reason_ref(j) else {
                unreachable!("only propagated entries occur above virtual_end")
            };
            let end = antecedent_end as usize;
            debug_assert!(end >= old_ve, "a propagation's cutoff is above the seeds");
            let end = ve + self.kept_before[end - old_ve] as usize;
            self.trail.reattach(code, end as u32);
        }
        let kept = self.kept_count as u64;
        charge_span!(
            ticks,
            kept * RETRACT_KEEP_ALPHA,
            "retract_keep",
            items = kept
        );
    }

    /// Fold the ticks of a pass that propagated from the base into the
    /// average retraction is weighed against (weight 1/4 for the newest).
    pub(super) fn note_replay_pass(&mut self, spent: u64) {
        self.replay_pass_ticks = if self.replay_pass_ticks == 0 {
            spent
        } else {
            (3 * self.replay_pass_ticks + spent) / 4
        };
    }

    /// Whether row `c` is called quiet and holds only closure literals on the
    /// working trail, so that its `≥` side deduces nothing.
    pub(super) fn bc_quiet_now(&self, c: ConstraintId) -> bool {
        let i = c.0 as usize;
        !self.pure_lp
            && self.quiet.enabled
            && self.quiet.bc.contains(i)
            && !self.seeded_rows.contains(i)
            && self.root_range.get(i) == Some(&self.slack.lhs_range(c))
    }

    /// Schedule the rows holding a retracted variable, and what the
    /// families wake for it: one may now force it for another reason. A row
    /// called quiet that is left with only closure literals fixed deduces
    /// nothing by its `≥` side, as in the enqueue scan.
    pub(super) fn enqueue_retracted(
        &self,
        queue: &mut PropQueue,
        groups: &mut Propagators,
        ticks: &mut TickCounter,
    ) {
        let mut walked: u64 = 0;
        for &j in self.retracted.iter().chain(&self.reseeded) {
            groups.wake_retracted(j, queue);
            for c in self.folded_csc.constraints_of(j) {
                let i = c.0 as usize;
                if !self.bc_quiet_now(c) {
                    enqueue_bc(queue, c);
                }
                if self.le_allowance.get(i).is_some_and(|&u| u != NO_LE_SIDE)
                    && !self.le_owned.contains(i)
                {
                    enqueue_bc_le(queue, c);
                }
            }
            walked += self.folded_csc.degree(j);
        }
        charge_span!(
            ticks,
            walked * FIX_COLUMN_ALPHA,
            "retract_enqueue",
            items = walked
        );
    }

    /// Fold the rows of `original` past the working matrix into it, its
    /// column index and the three slacks, each row taking the state of the
    /// trail its slack follows: the root trail, the root trail with the
    /// virtual seeds, and the working trail. The rest of the working matrix
    /// stays folded as it was, so the seed base remains valid.
    fn fold_new_rows(
        &mut self,
        original: &ConstraintMatrix,
        crisp: &[Option<bool>],
        groups: &Propagators,
        ticks: &mut TickCounter,
    ) {
        let first = self.folded_matrix.num_constraints();
        let nc = original.num_constraints();
        let (mut read, mut written) = (0u64, 0u64);
        self.seeded_rows.grow(nc);
        for i in first..nc {
            let c = ConstraintId(i as u32);
            let removed = groups.owned_rows().get(i).copied().unwrap_or(false);
            self.folded_matrix
                .push_folded_row(original, c, crisp, removed);
            read += original.row_len(c) as u64;
            let row = &self.folded_matrix;
            written += self.folded_csc.append_row(c, row.row(c));
            let (root, trail, seeds) = (&self.root_trail, &self.trail, &self.seed_value);
            let seed = |j: VarId| match seeds[j.0 as usize] {
                SEED_ONE => Some(true),
                SEED_ZERO => Some(false),
                _ => None,
            };
            self.root_slack.push_row(row, c, |j| root.value(j));
            self.vbase_slack
                .push_row(row, c, |j| root.value(j).or_else(|| seed(j)));
            // A working slack restored from the seed base already holds the
            // seed changes the trail is still to receive.
            if self.slack_matches_vbase {
                self.slack
                    .push_row(row, c, |j| root.value(j).or_else(|| seed(j)));
            } else {
                self.slack.push_row(row, c, |j| trail.value(j));
            }
            if row.row(c).any(|(j, _)| seeds[j.0 as usize] != 0) {
                self.seeded_rows.insert(i);
            }
        }
        charge_span!(
            ticks,
            read * FOLD_ALPHA + written * CUT_ADD_ROW_ALPHA,
            "fold_new_rows",
            items = read
        );
    }

    /// Apply the virtual phase to the working trail/slack (§2.1). Equivalent to
    /// the former inline scan that, for every unfixed variable with `rc ≥ θ`,
    /// pushed a virtual literal and `on_fix`'d the slack — but the seeded slack is
    /// maintained incrementally (`vbase_slack`) and the working trail retains its
    /// virtual segment. Ordinary projection iterations therefore restore the
    /// seeded slack snapshot and patch only changed virtual assignments.
    ///
    /// Must be called after [`prepare_pass`](Self::prepare_pass), which removes
    /// the propagated suffix but retains a valid virtual segment when the root
    /// and theta epoch are unchanged. Ordinary iterations either arrive with a
    /// dense restore already installed or patch slack alongside the trail.
    pub(super) fn apply_virtual_seeds(
        &mut self,
        model: &Problem<'_>,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_seeds");
        let suffix_on_trail = std::mem::take(&mut self.suffix_on_trail);
        self.kept = false;
        // Bound consistency with only closure literals fixed reads no reduced
        // cost and no theta, and a knapsack mark holds at every theta for a
        // row whose range is still the root's. So only a grown closure clears
        // the quiet sets: a theta change, a refold (which leaves every range
        // alone), an added row (which starts outside the sets) or an
        // invalidated base keeps them.
        let closure_moved = self.vbase_closure_epoch != self.closure_epoch;
        let rebuild =
            closure_moved || !self.vbase_valid || self.vbase_theta.as_ref() != Some(&theta);
        if rebuild {
            self.rebuild_virtual_base(rc, theta, ticks, groups);
            if closure_moved {
                self.quiet.clear_knapsack();
                self.quiet.clear_bc();
            }
        }
        // The `≤` allowances of rows added since they were last computed.
        let nc = self.le_allowance.len();
        if self.le_fresh < nc {
            let mut literal_reads = 0;
            for i in self.le_fresh..nc {
                let c = ConstraintId(i as u32);
                self.le_allowance[i] = self.allowance_of(rc, theta, c, &mut literal_reads);
                self.quiet
                    .le_rows
                    .set(i, self.le_allowance[i] != NO_LE_SIDE);
                self.le_changed.push(c);
            }
            Self::charge_literal_reads(ticks, literal_reads);
            let rows = (nc - self.le_fresh) as u64;
            charge_span!(
                ticks,
                rows * LE_ALLOWANCE_PATCH_ALPHA,
                "le_allowance_new_rows",
                items = rows
            );
            self.le_fresh = nc;
        }

        // Take the range of rows the closure has not seen: all of them after a
        // fresh build, the added ones otherwise. A closure extension patches
        // the rows it touches, and folding out a fixed variable leaves a
        // range alone.
        let nc = self.root_slack.num_constraints();
        if self.root_range.len() > nc {
            self.root_range.clear();
        }
        let old = self.root_range.len();
        if old < nc {
            self.root_range
                .extend((old..nc).map(|i| self.root_slack.lhs_range(ConstraintId(i as u32))));
            charge_span!(
                ticks,
                (nc - old) as u64 * ROOT_RANGE_ALPHA,
                "root_range",
                items = (nc - old) as u64
            );
        }

        #[cfg(debug_assertions)]
        self.assert_seeds_match_scan(rc, &theta);
        debug_assert!(
            self.root_range.len() == self.root_slack.num_constraints()
                && self
                    .root_range
                    .iter()
                    .enumerate()
                    .all(|(i, &r)| { r == self.root_slack.lhs_range(ConstraintId(i as u32)) }),
            "root range drift"
        );

        if rebuild {
            if suffix_on_trail {
                self.retract_stats.fallbacks += 1;
                self.retract_stats.fallback_rebuild += 1;
                self.record_fallback_replay(ticks);
            }
            // Root/theta/fold changes invalidate the relationship between the
            // working state and the old seed base, so install the rebuilt dense
            // snapshot. The truncation below drops a kept suffix.
            self.slack.restore_from(&self.vbase_slack);
            self.slack_matches_vbase = true;
            // Theta/root changes rebuild the complete segment. Sparse projection
            // updates below retain it across ordinary inner iterations.
            self.trail.truncate(self.root_len);
            for (j_idx, &seed) in self.seed_value.iter().enumerate() {
                match seed {
                    1 => self.trail.push_virtual(VarId(j_idx as u32), true),
                    2 => self.trail.push_virtual(VarId(j_idx as u32), false),
                    _ => {}
                }
            }
            self.virtual_end = self.trail.len();
            // The dense snapshot copy plus one pass over the seed array; the
            // entries pushed are counted by the array scan that finds them.
            let scanned = self.seed_value.len() as u64;
            charge_span!(
                ticks,
                self.slack.stored_rows() as u64 * SLACK_RESTORE_ALPHA + scanned * VSEED_APPLY_ALPHA,
                "virtual_seeds_rebuild",
                items = scanned
            );
        } else {
            let old_ve = self.virtual_end;
            let retract = suffix_on_trail
                && self.can_retract(groups)
                && self.retract_suffix(
                    model.var_index,
                    model.matrix.num_constraints(),
                    groups,
                    ticks,
                );
            if !retract && suffix_on_trail {
                let costly = self.can_retract(groups);
                let s = &mut self.retract_stats;
                s.fallbacks += 1;
                if costly {
                    s.fallback_cost += 1;
                } else if !groups.supports_retract() {
                    s.fallback_family += 1;
                } else if self.le_changed_all {
                    s.fallback_le_all += 1;
                } else {
                    s.fallback_other += 1;
                }
                self.record_fallback_replay(ticks);
                self.roll_back_suffix(ticks);
            }
            // Each change patches the trail and, when working slack has drifted
            // from the base, one or two column fan-outs.
            let applied = self.virtual_changes.len() as u64;
            let mut patched_columns: u64 = 0;
            for &j in &self.virtual_changes {
                let seed = self.seed_value[j.0 as usize];
                if seed == 0 {
                    if !self.slack_matches_vbase {
                        let old_value = self
                            .trail
                            .value(j)
                            .expect("removed virtual assignment is on trail");
                        patched_columns += self.folded_csc.degree(j);
                        self.slack.on_unfix(&self.folded_csc, j, old_value);
                    }
                    self.trail
                        .swap_remove_virtual(j, self.root_len, self.virtual_end);
                    self.virtual_end -= 1;
                } else if self.trail.is_fixed(j) {
                    let new_value = seed == 1;
                    let old_value = self
                        .trail
                        .value(j)
                        .expect("updated virtual assignment is on trail");
                    if new_value != old_value {
                        if !self.slack_matches_vbase {
                            patched_columns += 2 * self.folded_csc.degree(j);
                            self.slack.on_unfix(&self.folded_csc, j, old_value);
                            self.slack.on_fix(&self.folded_csc, j, new_value);
                        }
                        self.trail.update_virtual(j, new_value);
                    }
                } else {
                    let new_value = seed == 1;
                    if !self.slack_matches_vbase {
                        patched_columns += self.folded_csc.degree(j);
                        self.slack.on_fix(&self.folded_csc, j, new_value);
                    }
                    self.trail.push_virtual(j, new_value);
                    self.virtual_end += 1;
                }
            }
            self.virtual_changes.clear();
            charge_span!(
                ticks,
                applied * VSEED_APPLY_ALPHA + patched_columns * FIX_COLUMN_ALPHA,
                "virtual_seeds_apply",
                items = applied
            );
            if self.virtual_sort {
                crate::trace_scope!("virtual_seeds_sort");
                self.trail.sort_virtual(self.root_len, self.virtual_end);
                let sorted = (self.virtual_end - self.root_len) as u64;
                charge_span!(
                    ticks,
                    sorted * VSEED_SORT_ALPHA,
                    "virtual_seeds_sort",
                    items = sorted
                );
            }
            if retract {
                self.repush_kept(old_ve, ticks);
                self.kept = true;
            }
        }
        self.virtual_sort = false;

        #[cfg(debug_assertions)]
        self.assert_virtual_trail_matches_seeds();
        #[cfg(debug_assertions)]
        self.assert_seeded_rows();

        // The working slack (root + seeds) must match the working trail exactly.
        // Checked against the *folded* matrix: the crisp members remain on the
        // working trail but are absent from the folded rows / folded RHS, so a
        // fresh recompute from the folded matrix matches the folded slack.
        #[cfg(debug_assertions)]
        self.slack
            .assert_consistent(&self.folded_matrix, &self.trail);
        self.pass_entries = self.slack.entries();
    }

    /// Full rebuild of the seed base from a fresh `nv` scan.
    pub(super) fn rebuild_virtual_base(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_base_rebuild");
        self.virtual_changes.clear();
        self.vbase_slack.restore_from(&self.root_slack);
        self.seed_value.iter_mut().for_each(|s| *s = 0);
        let nv = self.seed_value.len();
        // Four shapes here, priced separately because their ratio moves with
        // the instance: a dense snapshot copy over constraints, a scan over
        // every variable, the column fan-out of the seeds that land, and a
        // dense range comparison over constraints for the seeded rows.
        let nc = self.vbase_slack.num_constraints() as u64;
        self.seeded_rows.clear();
        self.seeded_rows.grow(nc as usize);
        let mut seeded_columns: u64 = 0;
        if self.theta_buckets {
            self.buckets.clear(nv);
        }
        for j_idx in 0..nv {
            let j = VarId(j_idx as u32);
            if self.theta_buckets {
                self.buckets.insert(j, rc.rc_magnitude(j));
            }
            if let Some(v) = virtual_seed_value(&self.root_trail, rc, theta, j) {
                self.seed_value[j_idx] = if v { SEED_ONE } else { SEED_ZERO };
                seeded_columns += self.folded_csc.degree(j);
                self.vbase_slack.on_fix(&self.folded_csc, j, v);
            }
        }
        // A sequential pass over the ranges instead of a second walk of every
        // seeded column, whose per-row writes land at random.
        let compared = if seeded_columns > 0 { nc } else { 0 };
        if compared > 0 {
            let (vbase, root) = (&self.vbase_slack, &self.root_slack);
            for (w, word) in self.seeded_rows.as_mut_slice().iter_mut().enumerate() {
                let lo = w * BLOCK_BITS;
                let hi = (lo + BLOCK_BITS).min(nc as usize);
                let mut bits: fixedbitset::Block = 0;
                for i in lo..hi {
                    let c = ConstraintId(i as u32);
                    bits |= fixedbitset::Block::from(vbase.lhs_range(c) != root.lhs_range(c))
                        << (i - lo);
                }
                *word = bits;
            }
        }
        charge_span!(
            ticks,
            self.vbase_slack.stored_rows() as u64 * SLACK_RESTORE_ALPHA
                + nv as u64 * VSEED_EVAL_ALPHA
                + seeded_columns * FIX_COLUMN_ALPHA
                + compared * SEEDED_ROW_SCAN_ALPHA,
            "virtual_base_rebuild",
            items = nv as u64
        );
        if !groups.is_empty() {
            groups.rebuild_base(&self.root_trail, &self.seed_value, rc, ticks);
        }
        self.rebuild_le_allowance(rc, theta, ticks);
        self.vbase_valid = true;
        self.vbase_theta = Some(theta);
        self.vbase_closure_epoch = self.closure_epoch;
    }

    /// Recompute every row's `≤` allowance at `theta`.
    /// The `≤`-side allowance of every row at `theta`, into `out`, leaving
    /// the working allowances alone: for a restricted problem at a threshold
    /// other than the solve's.
    pub(super) fn allowances_at(
        &self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        out: &mut Vec<i64>,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("le_allowance_at");
        let rows = self.le_span.len() as u64;
        let mut priced = 0u64;
        let mut literal_reads = 0;
        out.clear();
        for i in 0..self.le_span.len() {
            let c = ConstraintId(i as u32);
            if !self.le_suppressed
                && !rc.blocked_constraint(c)
                && self.le_span[i] > 0
                && rc.rc_slack(c) > azero()
            {
                priced += 1;
            }
            out.push(self.allowance_of(rc, theta, c, &mut literal_reads));
        }
        Self::charge_literal_reads(ticks, literal_reads);
        charge_span!(
            ticks,
            rows * LE_ALLOWANCE_SCAN_ALPHA,
            "le_allowance_scan",
            items = rows
        );
        charge_span!(
            ticks,
            priced * LE_ALLOWANCE_EVAL_ALPHA,
            "le_allowance_eval",
            items = priced
        );
    }

    fn rebuild_le_allowance(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("le_allowance_rebuild");
        let rows = self.le_span.len() as u64;
        self.le_fresh = self.le_allowance.len();
        self.le_changed_all = true;
        let mut priced = 0u64;
        let mut literal_reads = 0;
        for i in 0..self.le_allowance.len() {
            let c = ConstraintId(i as u32);
            // The rows `allowance_of` evaluates: a blocked row returns first.
            if !self.le_suppressed
                && !rc.blocked_constraint(c)
                && self.le_span[i] > 0
                && rc.rc_slack(c) > azero()
            {
                priced += 1;
            }
            self.le_allowance[i] = self.allowance_of(rc, theta, c, &mut literal_reads);
            self.quiet
                .le_rows
                .set(i, self.le_allowance[i] != NO_LE_SIDE);
        }
        Self::charge_literal_reads(ticks, literal_reads);
        charge_span!(
            ticks,
            rows * LE_ALLOWANCE_SCAN_ALPHA,
            "le_allowance_scan",
            items = rows
        );
        charge_span!(
            ticks,
            priced * LE_ALLOWANCE_EVAL_ALPHA,
            "le_allowance_eval",
            items = priced
        );
    }

    /// Re-evaluate the seed of `j` at `theta` and, if it changed, patch the
    /// seeded slack, the seeded rows and the lists of changes.
    #[inline]
    fn patch_seed(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        j: VarId,
        n: &mut PatchedColumns,
    ) {
        let new = match virtual_seed_value(&self.root_trail, rc, theta, j) {
            Some(true) => SEED_ONE,
            Some(false) => SEED_ZERO,
            None => 0,
        };
        let old = self.seed_value[j.0 as usize];
        if new == old {
            return;
        }
        if old != 0 {
            n.patched += self.folded_csc.degree(j);
            self.vbase_slack.on_unfix(&self.folded_csc, j, old == 1);
        }
        if new != 0 {
            n.patched += self.folded_csc.degree(j);
            self.vbase_slack.on_fix(&self.folded_csc, j, new == 1);
        }
        // A seed that only changes value stays in its rows.
        if (old == 0) != (new == 0) {
            n.counted += self.folded_csc.degree(j);
            for c in self.folded_csc.constraints_of(j) {
                let seeded =
                    new != 0 || self.vbase_slack.lhs_range(c) != self.root_slack.lhs_range(c);
                self.seeded_rows.set(c.0 as usize, seeded);
            }
        }
        self.seed_value[j.0 as usize] = new;
        self.virtual_changes.push(j);
        self.group_changes.push((j, old));
    }

    /// Whether the seed base can follow θ down from `theta` by a patch: it is
    /// valid for `theta` and the current root closure, and the buckets were
    /// kept with it.
    pub(super) fn lowering_ready(&self, theta: ActiveScalar, rc_fixed_len: usize) -> bool {
        self.theta_buckets
            && self.vbase_valid
            && self.vbase_theta == Some(theta)
            && self.vbase_closure_epoch == self.closure_epoch
            && rc_fixed_len == self.rc_fixed_len
    }

    /// The largest reduced-cost magnitude below `theta`, read from the
    /// buckets. Requires [`Self::lowering_ready`].
    pub(super) fn largest_rc_below(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
    ) -> Option<ActiveScalar> {
        crate::trace_scope!("theta_buckets_scan");
        let mut visited = 0u64;
        let best = self.buckets.largest_below(rc, theta, &mut visited);
        charge_span!(
            ticks,
            visited * BUCKET_READ_ALPHA,
            "theta_buckets_scan",
            items = visited
        );
        #[cfg(debug_assertions)]
        {
            self.buckets.assert_consistent(rc);
            let scan = (0..self.seed_value.len())
                .map(|j| rc.rc_magnitude(VarId(j as u32)))
                .filter(|&m| m > azero() && m < theta)
                .max();
            debug_assert_eq!(
                best, scan,
                "bucketed theta scan disagrees with the full scan"
            );
        }
        best
    }

    /// First half of lowering θ from `old` to `new`, before the rounding-zero
    /// flags are reset: list the columns the lower threshold may seed. Those
    /// are the columns of magnitude in `[new, old)` and the ones the flags kept
    /// out. Every seed at `old` stays one at `new`.
    pub(super) fn begin_lowering(
        &mut self,
        rc: &ReducedCosts,
        old: ActiveScalar,
        new: ActiveScalar,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("theta_buckets_collect");
        self.lowered.clear();
        self.lowered
            .extend_from_slice(rc.rounding_zero_candidates());
        let mut visited = 0u64;
        self.buckets
            .collect_between(rc, new, old, &mut self.lowered, &mut visited);
        charge_span!(
            ticks,
            visited * BUCKET_READ_ALPHA,
            "theta_buckets_collect",
            items = visited
        );
    }

    /// Second half of lowering θ, after the flags are reset: seed the listed
    /// columns at `theta` and patch the base, the group propagators' bases and
    /// the `≤` allowances, so that the next pass finds the base current.
    pub(super) fn lower_theta(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_base_lower");
        let mut n = PatchedColumns::default();
        self.group_changes.clear();
        let lowered = std::mem::take(&mut self.lowered);
        for &j in &lowered {
            self.patch_seed(rc, theta, j, &mut n);
        }
        let evaluated = lowered.len() as u64;
        self.lowered = lowered;
        charge_span!(
            ticks,
            evaluated * VSEED_PATCH_ALPHA
                + n.patched * FIX_COLUMN_ALPHA
                + n.counted * SEED_ROW_COUNT_ALPHA,
            "virtual_base_lower",
            items = evaluated
        );
        groups.patch_base(
            &self.group_changes,
            &self.root_trail,
            &self.seed_value,
            ticks,
        );
        groups.relist_base(&self.root_trail, &self.seed_value, ticks);
        self.rebuild_le_allowance(rc, theta, ticks);
        self.vbase_theta = Some(theta);
        self.virtual_sort = true;
    }

    /// Patch the seed base for the variables an EPT step dirtied. An EPT changes
    /// `rc` only for `dir.dirty_vars()`, so only those can change virtual status
    /// (validated by `assert_seeds_match_scan` in debug builds).
    pub(super) fn update_virtual_base_dirty(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        dirty: &[VarId],
        dirty_rows: &[ConstraintId],
        ticks: &mut TickCounter,
        groups: &mut Propagators,
    ) {
        crate::trace_scope!("virtual_base_update");
        // Only a grown closure empties `quiet.knapsack`; a stale base or a
        // theta change keeps it. So the rows this projection touched leave it
        // whatever happens to the base.
        self.wake_projected_rows(dirty, dirty_rows, ticks);
        // If the base is stale for any other reason, skip — the next
        // `apply_virtual_seeds` will rebuild it from scratch. Charged after the
        // gate: an early return here evaluates no seed at all.
        if !self.vbase_valid || self.vbase_closure_epoch != self.closure_epoch {
            return;
        }
        if self.vbase_theta.as_ref() != Some(&theta) {
            return;
        }
        let mut patched = PatchedColumns::default();
        self.group_changes.clear();
        for &j in dirty {
            if self.theta_buckets {
                self.buckets.update(j, rc.rc_magnitude(j));
            }
            self.patch_seed(rc, theta, j, &mut patched);
        }
        if self.theta_buckets && self.buckets.needs_compact() {
            crate::trace_scope!("theta_buckets_relist");
            let relisted = self.buckets.compact();
            charge_span!(
                ticks,
                relisted * BUCKET_RELIST_ALPHA,
                "theta_buckets_relist",
                items = relisted
            );
        }
        let PatchedColumns {
            patched: patched_columns,
            counted: counted_columns,
        } = patched;
        let evaluated = dirty.len() as u64;
        charge_span!(
            ticks,
            evaluated * VSEED_PATCH_ALPHA
                + patched_columns * FIX_COLUMN_ALPHA
                + counted_columns * SEED_ROW_COUNT_ALPHA,
            "virtual_base_update",
            items = evaluated
        );
        groups.patch_base(
            &self.group_changes,
            &self.root_trail,
            &self.seed_value,
            ticks,
        );
        {
            crate::trace_scope!("le_allowance_patch");
            let mut literal_rows = std::mem::take(&mut self.literal_dirty);
            literal_rows.clear();
            // A row (A) blocked by the step can take its slack's virtual
            // bound away.
            if !self.slack_row_of_literal.is_empty() {
                literal_rows.extend(dirty_rows.iter().filter_map(|a| {
                    self.slack_row_of_literal
                        .get(a.0 as usize)
                        .copied()
                        .flatten()
                }));
            }
            let mut literal_reads = 0;
            for &c in dirty_rows.iter().chain(&literal_rows) {
                // A row learned in this pass joins the per-row state at the
                // next one, which rebuilds the base.
                if c.0 as usize >= self.le_span.len() {
                    continue;
                }
                self.le_allowance[c.0 as usize] =
                    self.allowance_of(rc, theta, c, &mut literal_reads);
                self.quiet
                    .le_rows
                    .set(c.0 as usize, self.le_allowance[c.0 as usize] != NO_LE_SIDE);
                self.le_changed.push(c);
            }
            Self::charge_literal_reads(ticks, literal_reads);
            let rows = (dirty_rows.len() + literal_rows.len()) as u64;
            self.literal_dirty = literal_rows;
            charge_span!(
                ticks,
                rows * LE_ALLOWANCE_PATCH_ALPHA + LE_ALLOWANCE_PATCH_BETA,
                "le_allowance_patch",
                items = rows
            );
        }
    }

    /// The `≤`-side allowance of row `c` at `theta`, or [`NO_LE_SIDE`] while
    /// the `≤` sides are suppressed.
    pub(super) fn allowance_of(
        &self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        c: ConstraintId,
        literal_reads: &mut u64,
    ) -> i64 {
        // A blocked row is out of every direction; its slack's virtual bound
        // would only keep analysis on a chain it was blocked to stop.
        if self.le_suppressed || rc.blocked_constraint(c) {
            return NO_LE_SIDE;
        }
        let u = le_allowance_at(rc.rc_slack(c), theta, self.le_span[c.0 as usize]);
        if self.virtual_read_unexplained(rc, c, u, literal_reads) {
            return NO_LE_SIDE;
        }
        u
    }

    /// Whether row `c`'s virtual bound `s_c ≤ u` may contradict a literal
    /// `ℓ = [s_c ≥ t]`, `t > u`, whose row (A) is blocked. Analysis explains
    /// the bound by `ℓ` false, and nothing reports `ℓ` true against it while
    /// (A) is blocked: the row then reads only its slack's explicit upper
    /// bound, which has a reason.
    fn virtual_read_unexplained(
        &self,
        rc: &ReducedCosts,
        c: ConstraintId,
        u: i64,
        literal_reads: &mut u64,
    ) -> bool {
        if u == NO_LE_SIDE {
            return false;
        }
        let Some(rows) = self.literal_rows.get(c.0 as usize) else {
            return false;
        };
        for &(a, t) in rows {
            *literal_reads += 1;
            if u < t && rc.blocked_constraint(a) {
                return true;
            }
        }
        false
    }

    /// Charge the literals [`Self::allowance_of`] read.
    fn charge_literal_reads(ticks: &mut TickCounter, literal_reads: u64) {
        if literal_reads > 0 {
            charge_span!(
                ticks,
                literal_reads * LE_ALLOWANCE_LITERAL_ALPHA,
                "le_allowance_literals",
                items = literal_reads
            );
        }
    }

    /// Record the literal `[s_c ≥ t]` with row (A) `a`.
    pub(super) fn add_literal(&mut self, c: ConstraintId, a: ConstraintId, t: i64) {
        let (i, k) = (c.0 as usize, a.0 as usize);
        if self.literal_rows.len() <= i {
            self.literal_rows.resize(i + 1, Vec::new());
        }
        self.literal_rows[i].push((a, t));
        if self.slack_row_of_literal.len() <= k {
            self.slack_row_of_literal.resize(k + 1, None);
        }
        self.slack_row_of_literal[k] = Some(c);
    }

    /// Record every literal of `registry`, in place of those recorded before.
    pub(super) fn set_literals(&mut self, registry: &crate::slack_literals::SlackLiterals) {
        self.literal_rows.iter_mut().for_each(Vec::clear);
        self.slack_row_of_literal.iter_mut().for_each(|r| *r = None);
        for &c in registry.slacks() {
            for &(t, l) in registry.literals_of(c) {
                self.add_literal(c, l.rows[0], t);
            }
        }
    }

    /// Switch off every `≤` side until [`Self::clear_le_suppression`]. Returns
    /// whether any side was still on.
    pub(super) fn suppress_le_sides(&mut self) -> bool {
        self.le_suppressed = true;
        self.le_changed_all = true;
        let mut any = false;
        for allowance in &mut self.le_allowance {
            any |= *allowance != NO_LE_SIDE;
            *allowance = NO_LE_SIDE;
        }
        any
    }

    /// Switch the `≤` sides back on. The allowances are recomputed by the
    /// seed-base rebuild that the next theta triggers.
    pub(super) fn clear_le_suppression(&mut self) {
        self.le_suppressed = false;
    }

    /// Take the rows a projection touched out of `quiet.knapsack`. The
    /// projection moved the reduced costs of `dirty` and the multipliers of
    /// `dirty_rows`, so every row they touch may now force through its
    /// knapsack. Every applied projection must pass through here, including
    /// one that ends the run: the quiet set outlives a restart.
    pub(super) fn wake_projected_rows(
        &mut self,
        dirty: &[VarId],
        dirty_rows: &[ConstraintId],
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("quiet_wake");
        if !self.quiet.knapsack_runs {
            return;
        }
        let mut entries: u64 = 0;
        for &j in dirty {
            for c in self.folded_csc.constraints_of(j) {
                self.quiet.wake_knapsack(c);
            }
            entries += self.folded_csc.degree(j);
        }
        for &c in dirty_rows {
            if (c.0 as usize) < self.quiet.knapsack.len() {
                self.quiet.wake_knapsack(c);
            }
        }
        charge_span!(
            ticks,
            entries * QUIET_WAKE_ALPHA,
            "quiet_wake",
            items = entries
        );
    }

    /// Wake every row: a perturbation moved reduced costs throughout.
    pub(super) fn wake_all_rows(&mut self) {
        self.quiet.clear_knapsack();
    }

    /// Force a full seed-base rebuild on the next pass (used after an EPT abandon,
    /// which can change `rc`/rounding-zero state outside the step's dirty set).
    pub(super) fn invalidate_virtual_base(&mut self) {
        self.vbase_valid = false;
    }

    /// Schedule the rows that may force something this pass.
    ///
    /// Runs on the FOLDED matrix, in ascending
    /// `ConstraintId` order. A row is scheduled when it can force
    /// something this pass:
    ///   • it holds a virtual seed (a fixed entry that is not a closure
    ///     literal), or
    ///   • its bound consistency is not known quiet, or
    ///   • it is not known quiet: its knapsack may force with nothing
    ///     but the closure fixed, because reduced costs in it or theta
    ///     have moved since it was last found inert. Bound consistency
    ///     reads no reduced cost, so such a row whose bound
    ///     consistency is quiet is offered to its knapsack alone,
    ///     and only once the queue drains without a conflict: most
    ///     passes end in one at bound consistency, and the offer
    ///     would be paid for and never run.
    /// Closure literals are not seeds: the closure is at a bound
    /// consistency fixpoint, so they wake a row only through the
    /// last case, exactly as if they had been substituted out of the
    /// instance. Empty folded rows can force nothing.
    ///
    /// Pure-LP mode builds no closure, so a row that propagates with
    /// nothing fixed (a unit row, say) has no seed and no crisp entry to
    /// wake it. Such a row is scheduled every pass: its `≥` side is not
    /// redundant on the empty trail, which `root_slack` holds in this
    /// mode. Its propagations stay in this pass: a conflict they reach
    /// becomes a direction whose EPT keeps the dual feasible, so δ_∅
    /// remains an LP-dual bound. That test replaces the quiet set for
    /// bound consistency: on the empty trail it is exact, while the
    /// quiet set would never admit the rows that hold a literal such
    /// a row forces again every pass, and would schedule them all.
    #[inline(always)]
    pub(super) fn enqueue_scan(
        &mut self,
        rc: &ReducedCosts,
        queue: &mut PropQueue,
        knapsack_offers: &mut Vec<ConstraintId>,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("enqueue_scan");
        // Visit, in ascending order, the rows that may need work:
        // pending, seeded or with a `≤` side. The seeds are the
        // trail above the closure; the seed base keeps the rows
        // they reach.
        // Split `self` into separate borrows: through `&mut self`, each
        // `pending.remove` would make the compiler reload the other fields.
        let Self {
            quiet,
            folded_matrix,
            root_slack,
            seeded_rows,
            le_allowance,
            le_owned,
            pure_lp,
            ..
        } = self;
        let le_allowance: &[i64] = le_allowance;
        let pure_lp = *pure_lp;
        let knapsack_propagation = quiet.knapsack_runs;
        let mut scanned: u64 = 0;
        knapsack_offers.clear();
        let seeded_words = seeded_rows.as_slice();
        let words = quiet.pending.as_slice().len();
        for w in 0..words {
            let word = quiet.pending.as_slice()[w]
                | quiet.le_rows.as_slice()[w]
                | seeded_words.get(w).copied().unwrap_or(0);
            for_each_bit(word, w * BLOCK_BITS, |c_idx| {
                scanned += 1;
                let c_id = ConstraintId(c_idx as u32);
                if rc.blocked_constraint(c_id) {
                    return;
                }
                if folded_matrix.row_len(c_id) > 0 {
                    let bc_unseeded = if pure_lp {
                        !root_slack.max_side_redundant(c_id, 0)
                    } else {
                        !quiet.enabled || !quiet.bc.contains(c_idx)
                    };
                    let knapsack_quiet =
                        !knapsack_propagation || quiet.enabled && quiet.knapsack_quiet(c_idx);
                    if bc_unseeded || seeded_rows.contains(c_idx) {
                        enqueue_bc(queue, c_id);
                    } else if !knapsack_quiet {
                        knapsack_offers.push(c_id);
                    }
                    // Pure-LP rows that propagate on the empty
                    // trail stay pending: they are scheduled
                    // every pass.
                    if !bc_unseeded && knapsack_quiet {
                        quiet.pending.remove(c_idx);
                    }
                } else {
                    // A row the fold emptied is a constant: one the closure
                    // violates (a learned row over closure literals) is a
                    // conflict that no fixing will wake.
                    let residual = root_slack.residual(c_id);
                    if residual > 0 || residual < 0 && folded_matrix.is_equality(c_id) {
                        enqueue_bc(queue, c_id);
                    }
                    quiet.pending.remove(c_idx);
                }
                // A `≤` side can be violated by the closure alone,
                // which no seed wakes, so every row that has one
                // is scheduled.
                if le_allowance[c_idx] != NO_LE_SIDE && !le_owned.contains(c_idx) {
                    enqueue_bc_le(queue, c_id);
                }
            });
        }
        charge_span!(
            ticks,
            scanned * ENQUEUE_SCAN_ALPHA + words as u64 * ENQUEUE_WORD_ALPHA,
            "enqueue_scan",
            items = scanned
        );
    }

    /// Borrow the working trail/slack and the folded matrix/CSC for propagation.
    /// The propagation gather reads the folded matrix; conflict analysis / EPT
    /// keep the original (`problem.matrix`) — see the VAC loop body.
    pub(super) fn working(
        &mut self,
    ) -> (
        &mut Trail,
        &mut ConstraintSlack,
        &ConstraintMatrix,
        &VariableIndex,
        &mut QuietRows,
        &[i64],
        RootSlack<'_>,
        &FixedBitSet,
    ) {
        (
            &mut self.trail,
            &mut self.slack,
            &self.folded_matrix,
            &self.folded_csc,
            &mut self.quiet,
            &self.le_allowance,
            RootSlack {
                slack: &self.root_slack,
                range: &self.root_range,
            },
            &self.seeded_rows,
        )
    }

    /// Debug-only: assert the incrementally-maintained seed set equals a fresh
    /// scan, catching any drift in `update_virtual_base_dirty`.
    #[cfg(debug_assertions)]
    pub(super) fn assert_seeds_match_scan(&self, rc: &ReducedCosts, theta: &ActiveScalar) {
        let nv = self.seed_value.len();
        for j_idx in 0..nv {
            let j = VarId(j_idx as u32);
            let expect = match virtual_seed_value(&self.root_trail, rc, *theta, j) {
                Some(true) => SEED_ONE,
                Some(false) => SEED_ZERO,
                None => 0,
            };
            debug_assert_eq!(
                self.seed_value[j_idx], expect,
                "virtual seed drift at {j:?} (theta={theta})"
            );
        }
        for (i, &allowance) in self.le_allowance.iter().enumerate() {
            let c = ConstraintId(i as u32);
            debug_assert_eq!(
                allowance,
                self.allowance_of(rc, *theta, c, &mut 0),
                "le allowance drift at {c:?} (theta={theta})"
            );
        }
    }

    /// Debug-only: assert the seeded rows are those a fresh count finds.
    #[cfg(debug_assertions)]
    pub(super) fn assert_seeded_rows(&self) {
        let mut count = vec![0u32; self.vbase_slack.num_constraints()];
        for (j_idx, &seed) in self.seed_value.iter().enumerate() {
            if seed != 0 {
                for c in self.folded_csc.constraints_of(VarId(j_idx as u32)) {
                    count[c.0 as usize] += 1;
                }
            }
        }
        for (i, &n) in count.iter().enumerate() {
            assert_eq!(
                self.seeded_rows.contains(i),
                n > 0,
                "seeded-row set drift at {i}"
            );
        }
    }

    /// Validate the sparse trail patch against the dense seed representation.
    #[cfg(debug_assertions)]
    pub(super) fn assert_virtual_trail_matches_seeds(&self) {
        // A kept trail holds propagations above the seeds.
        assert!(self.kept || self.trail.len() == self.virtual_end);
        for (j_idx, &seed) in self.seed_value.iter().enumerate() {
            let j = VarId(j_idx as u32);
            if self.root_trail.is_fixed(j) {
                continue;
            }
            match seed {
                0 => assert!(
                    self.trail
                        .position(j)
                        .is_none_or(|pos| pos >= self.virtual_end),
                    "stale virtual assignment at {j:?}"
                ),
                1 | 2 => {
                    let pos = self
                        .trail
                        .position(j)
                        .unwrap_or_else(|| panic!("missing virtual assignment at {j:?}"));
                    assert!((self.root_len..self.virtual_end).contains(&pos));
                    assert_eq!(self.trail.value(j), Some(seed == 1));
                    assert!(matches!(self.trail.reason(j), Reason::Virtual));
                }
                _ => unreachable!("invalid virtual seed encoding"),
            }
        }
    }
}

/// The virtual-phase decision for variable `j`: `Some(true)`/`Some(false)` to fix
/// it to 1/0, or `None` to leave it unfixed. Mirrors the former inline scan:
/// variables already fixed by the root closure are skipped, rounding-zero
/// variables are skipped, otherwise `rc0 ≥ θ → 1`, else `rc1 ≥ θ → 0`.
#[inline]
pub(super) fn virtual_seed_value(
    root_trail: &Trail,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    j: VarId,
) -> Option<bool> {
    if root_trail.is_fixed(j) || rc.rounding_zero(j) {
        return None;
    }
    if rc.rc0(j) >= theta {
        Some(true)
    } else if rc.rc1(j) >= theta {
        Some(false)
    } else {
        None
    }
}

/// Verify the dual invariants of the current reduced-cost state; panics on any
/// violation. The identity is checked after every EPT step and F∅IC pass (and
/// once more at convergence), not just at termination.
///
/// Derived fixing rows are included explicitly, so the identity holds with
/// reduced-cost fixing and bound-consistency forcing enabled as well as in the
/// raw LP mode.
///
/// Checks:
/// 1. **Dual feasibility**: `Σ_i rc_slack[i] * a_{ij} = rc_signed[j] + obj[j]`
///    for every variable j.
/// 2. **Bound correctness**: `delta_zero = Σ_i rc_slack[i] * b_i − Σ_j rc0(j)
///    − Σ_j min(obj[j], 0)`.
/// 3. **Dual sign**: `rc_slack[i] ≥ 0` for every inequality constraint.
///
/// Uses `BigRational` for accumulation to avoid i64 overflow in the sums.
/// Whether the bound moved since `entry`, but by no more than `tolerance`.
///
/// This is the convergence test. A step that gains nothing is not convergence —
/// the schedule has other reasons to take a zero-gain step, and lowering theta
/// is its answer to them. A step that gains a little is the tail of a bound
/// approaching a value it will never quite reach, which is both the point at
/// which further work stops being worth its cost and the point at which an
/// exact backend starts running out of significand to express the next
/// increment in.
///
/// A difference the comparison arithmetic cannot express counts as real
/// progress: this is a stopping rule for a converging bound, not another way
/// for arithmetic to end a solve.
/// The `≤`-side allowance of an inequality row with multiplier `p` at threshold
/// `theta`: the largest `u` with `u * p < theta`. Each unit by which the row's
/// left-hand side exceeds its right-hand side costs `p`, so `u + 1` units cost
/// at least theta and are ruled out, as a value whose reduced cost reaches
/// theta is. [`NO_LE_SIDE`] when nothing is ruled out: a zero multiplier, or an
/// allowance of at least `span`, the most the row can be exceeded by. Also when
/// the quotient cannot be formed, which only forgoes deductions.
/// The allowance of a row with multiplier `p` whose slack has a literal
/// `[s ≥ t]` of counted cost `literal` (`RootCache::allowance_of`): the value
/// `v ≥ t` costs `v·p + literal`, a value below `t` costs `v·p`. Falls back to
/// the allowance without the literal when a cost cannot be formed.
pub(super) fn le_allowance_at(p: ActiveScalar, theta: ActiveScalar, span: i64) -> i64 {
    use std::cmp::Ordering::Less;
    if span <= 0 || p <= azero() {
        return NO_LE_SIDE;
    }
    // `n = ceil(theta / p)`, the fewest units that cost at least theta.
    let mut n: i64 = if p.cmp_scaled(1, theta, 1) != Less {
        1
    } else {
        let Some(q) = theta.quotient(p) else {
            return NO_LE_SIDE;
        };
        let approx = ActiveScalar::quotient_approx(q);
        if approx.partial_cmp(&(span as f64 + 2.0)) != Some(Less) {
            return NO_LE_SIDE;
        }
        // Within a few ulps; the exact comparisons below settle the rest.
        (approx.ceil() as i64).max(1)
    };
    while n > 1 && p.cmp_scaled(n - 1, theta, 1) != Less {
        n -= 1;
    }
    while p.cmp_scaled(n, theta, 1) == Less {
        n += 1;
    }
    let u = n - 1;
    if u >= span { NO_LE_SIDE } else { u }
}
