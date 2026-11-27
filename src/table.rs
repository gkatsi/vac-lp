//! Propagators for tables: cost functions in the local polytope encoding.
//!
//! A cost function `f` over scope `(v_1, ..., v_r)` is encoded with a *tuple
//! indicator* `y_t` per allowed tuple and one *marginalization row*
//!
//! ```text
//! R_{k,a}:  Σ_{t : t_k = a} y_t − x_{v_k,a} = 0
//! ```
//!
//! per scope position `k` and value `a`, where `x_{v_k,a}` is the value
//! indicator. A [`TableGroups`] owns the marginalization rows of the declared
//! cost functions (a *group* per cost function) and propagates them as a
//! table instead of row by row, as a [`PropagatorKind`].
//!
//! **Propagation.** One instance per group, with the same algorithm on the
//! root trail and above it. Every variable of a group is an ordinary trail
//! variable, and virtual seeds fix tuple indicators like any other variable
//! (`rc0 ≥ θ` → 1, `rc1 ≥ θ` → 0). A tuple is *removed* when its indicator is
//! fixed to 0. Each row keeps a residual support, an entry whose tuple is not
//! removed, found by a circular search from the previous one. A run of a
//! group takes its delta (the tuples fixed to 1 and the value indicators fixed
//! to 0 since it last ran, plus the seeded lists at the start of a pass, or the
//! whole trail in a full root closure) and
//!
//! 1. fixes the values of a tuple at 1 to 1 ([`RULE_TUPLE`]; reason: the row);
//! 2. fixes the tuples of a row to 0 when its value indicator is 0
//!    ([`RULE_REMOVE`]; reason: the row);
//! 3. sweeps every row, and fixes a value indicator to 0 when its row has no
//!    support left ([`RULE_SUPPORT`], explained; reason: the row plus, for each
//!    tuple removed above the root, the reason row of its removal, so that the
//!    tuples cancel), and fixes to 1 the only tuple left in a row whose value
//!    is 1 ([`RULE_TUPLE_FIXED`]; reason: that row, whose other tuples are 0),
//!    applying step 1 to it.
//!
//! Step 3 removes a value only when all its tuples are already removed, and a
//! tuple it fixes to 1 sets to 1 only values whose rows it then satisfies, so
//! one run is the group's fixpoint, and the group ignores its own fixings while
//! it runs. In the root closure every fixing is recorded as bound consistency on
//! its reason row. Together with the normalization rows `Σ_a x_{v,a} = 1`,
//! which the solver requires of a group, these rules deduce everything bound
//! consistency on the marginalization rows deduces; a debug build checks it
//! after every root closure.
//!
//! **Derived liveness.** Above the root, a group may instead skip step 2 and
//! read a tuple's liveness from its values at the other positions
//! ([`RULE_DERIVED_SUPPORT`]; see [`TableGroups::live`]), so it fixes no tuple
//! to 0 there, by default at every arity ([`TableOptions`]). The explanation
//! of a value removed for lack of support is then chosen among the removed
//! values of the other positions, the covering problem of docs/ALGORITHM.md §7.5,
//! which [`TableExplanation::Cover`] also applies to tuples on the trail.
//! Such a group still fixes to 1 a tuple that a learned row contains when
//! its values are all 1 and no other tuple of one of their rows is live
//! ([`RULE_TUPLE_FIXED`]), so that the learned row reads it.
//!
//! **Base.** The virtual seeds change only for the variables an EPT step
//! touches, so the group keeps, in step with them, each row's support over the
//! seeds alone, the rows with none, the tuples seeded to 1 and the rows whose
//! value indicator is seeded to 0 or to 1. A pass starts from these lists rather than
//! from the seeds.
//!
//! The member rows are removed from the working matrix that the row-by-row
//! propagators read, so they never enter the row queues, and tuple indicators
//! have no column there. Conflict analysis and EPT still read the original
//! matrix: every reason is a combination of original rows.

#[allow(unused_imports)]
use crate::charge_span;
use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, Problem, VarId};
use crate::propagation::ConflictKind;
use crate::propagation::GROUP_LEVEL;
use crate::propagator::{
    ImplicitZeros, Io, PropagatorKind, Registry, SEED_ONE, SEED_ZERO, Watch, WatchIndex,
};
use crate::queue::{PropId, PropQueue};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::{
    TickCounter,
    costs::{
        TABLE_BASE_ALPHA, TABLE_BASE_BITS_ALPHA, TABLE_BIN_EXPLAIN_ALPHA, TABLE_BLOCKED_SYNC_ALPHA,
        TABLE_BUILD_ALPHA, TABLE_COVER_ALPHA, TABLE_DAC_ALPHA, TABLE_DERIVED_SUPPORT_ALPHA,
        TABLE_DERIVED_SWEEP_ALPHA, TABLE_EXPLAIN_ALPHA, TABLE_MASK_BUILD_ALPHA,
        TABLE_MASK_TEST_ALPHA, TABLE_OBSERVE_ALPHA, TABLE_OBSERVED_ONE_ALPHA,
        TABLE_OBSERVED_REMOVE_ALPHA, TABLE_PASS_ALPHA, TABLE_PATCH_ALPHA, TABLE_RELIST_ALPHA,
        TABLE_REMOVE_ALPHA, TABLE_REPLAY_ALPHA, TABLE_SUPPORT_ALPHA, TABLE_SWEEP_ALPHA,
        TABLE_TUPLE_ALPHA,
    },
};
use crate::trail::{PropagationKind, Reason, Trail};
use crate::vac::{DualSteps, VacStats};
use std::sync::Arc;

const NONE: u32 = u32::MAX;
/// Payload of a table's watch on its group of tuple indicators, where a
/// value-indicator watch carries its member row.
const TUPLE_WATCH: u32 = u32::MAX;
/// Tags a tuple in a pending list, whose other entries are rows.
const TUPLE_BIT: u32 = 1 << 31;
/// Marks a pending row whose value indicator was fixed to 1, in a group that
/// derives liveness above the root.
const ONE_BIT: u32 = 1 << 30;

/// Rule tag: the tuples of a row whose value indicator is 0 are fixed to 0.
pub const RULE_REMOVE: u8 = 0;
/// Rule tag: a value with no support left is fixed to 0.
pub const RULE_SUPPORT: u8 = 1;
/// Rule tag: a value with a tuple fixed to 1 is fixed to 1.
pub const RULE_TUPLE: u8 = 2;
/// Rule tag: the one tuple left in a row whose value is 1 is fixed to 1.
pub const RULE_TUPLE_FIXED: u8 = 3;
/// Rule tag: above the root, a value with no live tuple left is fixed to 0,
/// its tuples being dead by a seed, the root closure or a removed value of
/// another position (see [`TableGroups::live`]).
pub const RULE_DERIVED_SUPPORT: u8 = 4;

// A table records no annotation: its explanations are recomputed from the row
// and the trail. The engine fills in the family index.
const REMOVE: PropagationKind = PropagationKind::Family {
    family: 0,
    rule: RULE_REMOVE,
    data: 0,
};
const SUPPORT: PropagationKind = PropagationKind::Family {
    family: 0,
    rule: RULE_SUPPORT,
    data: 0,
};
const TUPLE: PropagationKind = PropagationKind::Family {
    family: 0,
    rule: RULE_TUPLE,
    data: 0,
};
const TUPLE_FIXED: PropagationKind = PropagationKind::Family {
    family: 0,
    rule: RULE_TUPLE_FIXED,
    data: 0,
};
const NO_SUPPORT: ConflictKind = ConflictKind::Family {
    family: 0,
    rule: RULE_SUPPORT,
    data: 0,
    le_side: false,
};
const DERIVED_SUPPORT: PropagationKind = PropagationKind::Family {
    family: 0,
    rule: RULE_DERIVED_SUPPORT,
    data: 0,
};
const DERIVED_NO_SUPPORT: ConflictKind = ConflictKind::Family {
    family: 0,
    rule: RULE_DERIVED_SUPPORT,
    data: 0,
    le_side: false,
};

/// How a table explains a value it removed for lack of support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableExplanation {
    /// Each tuple still charged is cancelled through the row that removed it
    /// (for a tuple whose liveness is derived, the row of its value removed
    /// first), in row order against the direction as it stands.
    #[default]
    Removal,
    /// The tuples still charged are cancelled by a weighted cover chosen among
    /// all the removed values that kill them: rows forced by a tuple with one
    /// candidate first, then the rest greedily (docs/ALGORITHM.md §7.5).
    ///
    /// *Experimental* (`--table-cover`). docs/NOTEBOOK.md, "Covering explanations,
    /// derived liveness at every arity, reason payloads": kept as an option,
    /// not the default.
    Cover,
}

/// How declared tables are propagated above the root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableOptions {
    /// Tables of arity 2 derive the liveness of their tuples from their value
    /// indicators rather than fixing them to 0.
    ///
    /// *Ablation*: `--no-binary-tables`. docs/NOTEBOOK.md, "A binary propagator for
    /// arity-2 tables"; retained.
    pub binary: bool,
    /// So do tables of arity 3 and more.
    ///
    /// *Ablation*: `--no-derived-tables`. docs/NOTEBOOK.md, "Covering explanations,
    /// derived liveness at every arity, reason payloads"; made the default.
    pub derived: bool,
    /// Tables of arity 2 that derive liveness test a support as the AND of a
    /// bitset of the row's tuples with a mask of the other position's values
    /// (see [`TableGroups::bin_supported`]), rather than tuple by tuple.
    ///
    /// *Ablation*: `--no-table-bitsets`. docs/ALGORITHM.md §7.5, "Bitset supports".
    pub bitsets: bool,
    pub explanation: TableExplanation,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            binary: true,
            derived: true,
            bitsets: true,
            explanation: TableExplanation::default(),
        }
    }
}

/// The bitset of a member row of a binary group that derives liveness: a bit
/// per value of the other position, set when the tuple of the row with that
/// value exists and neither a seed nor the root closure removes it.
#[derive(Clone, Copy, Default)]
struct BinRow {
    /// First word in `row_bits`.
    bits: u32,
    /// Number of words, those of the other position's mask.
    words: u32,
    /// Mask slot (`2g + k`) of the row's own position and of the other.
    own_slot: u32,
    other_slot: u32,
    /// Bit of the row's value in its own position's mask.
    own_bit: u32,
}

const WORD_BITS: usize = u64::BITS as usize;

#[inline]
fn words_for(n: usize) -> usize {
    n.div_ceil(WORD_BITS)
}

/// The structure linking tuples to the member rows that hold them, and rows
/// to their value indicators. Rows, entries and tuples are numbered as in
/// [`TableGroups`].
#[derive(Default)]
struct TupleLinks {
    row_constraint: Vec<ConstraintId>,
    row_value_var: Vec<VarId>,
    entry_row: Vec<u32>,
    /// `tuple_entry_start[t]..tuple_entry_start[t+1]`: the entries of tuple `t`,
    /// one per scope position, in position order.
    tuple_entry_start: Vec<u32>,
    tuple_entries: Vec<u32>,
    /// Tuple of each variable, or `NONE`.
    tuple_of_var: Vec<u32>,
    /// One bit per tuple, set for the tuples of a group that does not derive
    /// liveness: a propagator keeps them on the trail, so they have no causes.
    on_trail: Vec<u64>,
}

/// A tuple is 0 once one of its values is: the row of that value, `Σ y − z
/// = 0`, then forces it.
impl ImplicitZeros for TupleLinks {
    fn num_causes(&self, j: VarId) -> usize {
        match self.tuple_of_var.get(j.0 as usize) {
            Some(&t) if t != NONE && self.on_trail[t as usize / 64] >> (t % 64) & 1 == 0 => {
                (self.tuple_entry_start[t as usize + 1] - self.tuple_entry_start[t as usize])
                    as usize
            }
            _ => 0,
        }
    }

    fn cause(&self, j: VarId, i: usize) -> (VarId, ConstraintId) {
        let t = self.tuple_of_var[j.0 as usize] as usize;
        let e = self.tuple_entries[self.tuple_entry_start[t] as usize + i];
        let r = self.entry_row[e as usize] as usize;
        (self.row_value_var[r], self.row_constraint[r])
    }
}

/// The declared tables of a model, their virtual base and their propagation
/// events. Rows, entries and tuples are numbered globally across groups.
#[derive(Default)]
pub struct TableGroups {
    // ── Structure ────────────────────────────────────────────────────────────
    /// `group_row_start[g]..group_row_start[g+1]`: the member rows of group `g`,
    /// in scope position order.
    group_row_start: Vec<u32>,
    /// `group_tuple_start[g]..group_tuple_start[g+1]`: the tuples of group `g`.
    group_tuple_start: Vec<u32>,
    /// The scope position whose value indicators have the largest variable
    /// index, per group: DAC moves the group's costs onto it.
    group_target: Vec<u32>,
    /// The groups in increasing order of their target's variable index.
    dac_order: Vec<u32>,
    /// Which rows hold each tuple and which value each row is of, shared
    /// with conflict analysis ([`ImplicitZeros`]).
    links: Arc<TupleLinks>,
    row_position: Vec<u32>,
    row_group: Vec<u32>,
    /// `row_entry_start[r]..row_entry_start[r+1]`: the entries of row `r`, one
    /// per tuple of the row.
    row_entry_start: Vec<u32>,
    entry_tuple: Vec<u32>,
    tuple_var: Vec<VarId>,
    tuple_group: Vec<u32>,
    /// Member row of each constraint, or `NONE`.
    row_of_constraint: Vec<u32>,
    /// Whether each constraint is a member row.
    owned: Vec<bool>,
    /// `value_row_start[j]..value_row_start[j+1]`: the member rows whose value
    /// indicator is `j`.
    value_row_start: Vec<u32>,
    value_rows: Vec<u32>,
    /// Whether each group derives the liveness of its tuples from its value
    /// indicators above the root rather than fixing them to 0 (see
    /// [`TableGroups::live`]).
    group_derived: Vec<bool>,
    /// Per entry: the tuple indicator, and, for a group of arity 2 that derives
    /// liveness, the row of the tuple's value at the other position (`NONE`
    /// otherwise).
    entry_var: Vec<VarId>,
    entry_other_row: Vec<u32>,

    // ── Observed tuples (groups that derive liveness) ────────────────────────
    /// Whether some learned row contains each tuple's indicator. Above the
    /// root a group that derives liveness leaves its dead tuples off the
    /// trail, except these: a learned row propagates on them only from the
    /// trail. Learned rows are never removed, so the set only grows.
    tuple_observed: Vec<bool>,
    /// Per member row, the head of its list of observed tuples (`NONE` when
    /// empty), linked through `observed_next` with the tuple in
    /// `observed_tuple`.
    observed_head: Vec<u32>,
    observed_next: Vec<u32>,
    observed_tuple: Vec<u32>,
    /// Tuples observed, and observed tuples fixed to 0 above the root.
    observed_count: u64,
    observed_fixed: u64,
    /// Observed tuples fixed to 1 above the root ([`RULE_TUPLE_FIXED`]).
    observed_ones: u64,
    /// Rows of the running group whose value is 1 with an observed tuple
    /// whose values are all 1 but another tuple still live, until the
    /// removals that kill it reach the group: kept pending for its next run.
    one_waiting: Vec<u32>,

    // ── Bitsets (binary groups that derive liveness) ─────────────────────────
    /// Whether each group tests supports through bitsets.
    group_masked: Vec<bool>,
    /// Per row of such a group, its bitset (all zero for other rows).
    bin_row: Vec<BinRow>,
    /// Per entry of such a row: its bit, the index of the tuple's value at the
    /// other position.
    entry_bit: Vec<u32>,
    /// The row bitsets. Base state: kept with the support by `rebuild_base`
    /// and `patch_base`. A pass clears the bits of a tuple whose indicator
    /// another row fixes to 0 (a learned row, say) and lists it in
    /// `pass_removed`; the next pass, or a change to the base, sets them again.
    row_bits: Vec<u64>,
    /// Tuples of groups with bitsets whose bits this pass cleared.
    pass_removed: Vec<u32>,
    /// The domain of each value indicator of such a group (`NONE` for other
    /// variables) and its bit there. Positions over the same value indicators
    /// share one domain, so a removal clears one bit for every group.
    var_domain: Vec<u32>,
    var_bit: Vec<u32>,
    /// `domain_var_start[d]..domain_var_start[d+1]`: the value indicators of
    /// domain `d`, in bit order.
    domain_var_start: Vec<u32>,
    domain_vars: Vec<VarId>,
    /// First word of each domain's mask, and the pass it was built in.
    domain_word: Vec<u32>,
    domain_stamp: Vec<u32>,
    /// Pass state: a bit per value whose indicator is not 0. Built from the
    /// trail on first use in a pass, then cleared by `notify` as values are
    /// removed. A mask is valid only when its stamp equals `mask_epoch`, which
    /// every pass and root closure advances, so undoing a pass needs no work.
    domain_mask: Vec<u64>,
    mask_epoch: u32,
    /// Per mask slot `2g + k` (group `g`, position `k`): its domain, and the
    /// first word of its overlay.
    slot_domain: Vec<u32>,
    slot_word: Vec<u32>,
    /// Pass state: the values of the slot whose member row is blocked, which
    /// count as live (a blocked row removes no tuple). Valid when the slot's
    /// stamp equals `mask_epoch`, otherwise empty; read from the blocked
    /// constraints once per pass.
    overlay: Vec<u64>,
    slot_overlay_stamp: Vec<u32>,
    overlay_epoch: u32,

    // ── Base ─────────────────────────────────────────────────────────────────
    /// Residual support of each row: an entry whose tuple is not removed, or
    /// `NONE` when the root closure and the seeds remove every tuple of the row.
    support: Vec<u32>,
    /// Rows with no tuple left over the seeds, per group. Filtered lazily.
    zero_rows: GroupLists,
    in_zero: Vec<bool>,
    /// Tuples seeded to 1, per group. Filtered lazily.
    one_tuples: GroupLists,
    in_one: Vec<bool>,
    /// Rows whose value indicator is seeded to 0, per group. Filtered lazily.
    seed_rows: GroupLists,
    in_seed: Vec<bool>,
    /// Rows of groups that derive liveness whose value indicator is seeded
    /// to 1, per group: on a full pass, those that list observed tuples look
    /// for one whose values are all at 1. Filtered lazily.
    seed_one_rows: GroupLists,
    in_seed_one: Vec<bool>,
    /// Groups whose lists may be non-empty, so a pass visits these rather than
    /// every group.
    listed_groups: Vec<u32>,
    /// Scratch for [`Self::relist_base`]: per listed group, whether it lists
    /// a row, its first entry, and the group.
    relist_order: Vec<(bool, u32, u32)>,
    group_listed: Vec<bool>,

    // ── Events ───────────────────────────────────────────────────────────────
    /// Root closure rather than the working propagation.
    root_mode: bool,
    /// PropId of group 0; group `g` is instance `first_prop + g`.
    first_prop: u32,
    /// The delta of each group since it last ran: the rows whose value
    /// indicator was fixed to 0, and the tuples fixed to 1 (tagged with
    /// `TUPLE_BIT`). A list is valid only for the groups in `pending_valid`,
    /// and is emptied lazily when its group first gets work in a pass.
    pending: Vec<Vec<u32>>,
    pending_valid: StampSet<u32>,
    /// Per group, the tuples fixed to 1 that its pending list holds; valid
    /// with the list. See [`replay`](Propagator::replay).
    pending_ones: Vec<u32>,
    /// The groups whose next run starts from their virtual base (in the root
    /// closure, from the whole trail).
    pass_start: StampSet<u32>,

    // ── DAC scratch ──────────────────────────────────────────────────────────
    /// Per tuple: the cost left on its indicator, `−rc_signed(y_t)`.
    dac_tuple_cost: Vec<ActiveScalar>,
    /// Per tuple: the value-indicator costs of the positions not yet extended.
    dac_rest: Vec<ActiveScalar>,
    /// Per row of a target position: the cost to project onto its value
    /// indicator.
    dac_project: Vec<Option<ActiveScalar>>,

    // ── Explanation ──────────────────────────────────────────────────────────
    explanation: TableExplanation,
    /// Per row: its weight in the cover being built (zero when not chosen).
    cover_weight: Vec<ActiveScalar>,
    /// Per row: how many tuples to cancel it is a candidate for.
    cover_count: Vec<u32>,
    /// The rows with a nonzero count, to reset.
    cover_touched: Vec<u32>,
    /// The rows chosen, in the order chosen.
    cover_rows: Vec<u32>,
    /// The tuples to cancel: coefficient, and the end of their candidate rows
    /// in `cover_candidates`.
    cover_tuples: Vec<(ActiveScalar, u32)>,
    cover_candidates: Vec<u32>,
}

/// A binary cost function gets bitset supports when the values of one of its
/// two variables have at least this many tuples each, on average. Below it a
/// row's few tuples are tested directly in less time than its mask is built
/// and kept: on domains of one or two values the bitsets cost about 10% of a
/// run (docs/NOTEBOOK.md, "Bitsets and θ buckets on the corpora").
const BITSET_MIN_TUPLES_PER_ROW: usize = 3;

/// One list of rows (or tuples) per group, stored side by side in one array.
///
/// A group's list holds each of its rows at most once, so it fits in a slice
/// as long as the group's range of rows, and the slices lie in group order
/// however the lists are filled. Separately allocated lists end up wherever
/// the allocator puts them: filled in an order unrelated to the groups (as
/// when θ is lowered by a patch), a scan over the groups then misses the
/// cache on every list.
#[derive(Default)]
struct GroupLists {
    /// `start[g]..start[g + 1]` is the slice reserved for group `g`.
    start: Vec<u32>,
    len: Vec<u32>,
    data: Vec<u32>,
}

impl GroupLists {
    /// Empty lists, group `g` with room for `start[g + 1] - start[g]` items.
    fn new(start: &[u32]) -> Self {
        Self {
            start: start.to_vec(),
            len: vec![0; start.len().saturating_sub(1)],
            data: vec![0; start.last().copied().unwrap_or(0) as usize],
        }
    }

    #[inline]
    fn push(&mut self, g: usize, item: u32) {
        let at = (self.start[g] + self.len[g]) as usize;
        debug_assert!(at < self.start[g + 1] as usize, "an item listed twice");
        self.data[at] = item;
        self.len[g] += 1;
    }

    #[inline]
    fn clear(&mut self, g: usize) {
        self.len[g] = 0;
    }

    #[inline]
    fn slice_mut(&mut self, g: usize) -> &mut [u32] {
        let s = self.start[g] as usize;
        &mut self.data[s..s + self.len[g] as usize]
    }

    /// Keep the items `keep` accepts, in order; it is called once per item.
    #[inline]
    fn retain(&mut self, g: usize, mut keep: impl FnMut(&u32) -> bool) {
        let list = self.slice_mut(g);
        let mut kept = 0;
        for i in 0..list.len() {
            let item = list[i];
            if keep(&item) {
                list[kept] = item;
                kept += 1;
            }
        }
        self.len[g] = kept as u32;
    }

    #[inline]
    fn sort(&mut self, g: usize) {
        self.slice_mut(g).sort_unstable();
    }
}

impl std::ops::Index<usize> for GroupLists {
    type Output = [u32];
    #[inline]
    fn index(&self, g: usize) -> &[u32] {
        let s = self.start[g] as usize;
        &self.data[s..s + self.len[g] as usize]
    }
}

impl TableGroups {
    /// A model with no declared tables.
    pub fn empty() -> Self {
        Self {
            group_row_start: vec![0],
            group_tuple_start: vec![0],
            row_entry_start: vec![0],
            links: Arc::new(TupleLinks {
                tuple_entry_start: vec![0],
                ..TupleLinks::default()
            }),
            ..Self::default()
        }
    }

    /// Index the declared tables of `matrix`. `groups[g][k]` lists the
    /// marginalization rows of scope position `k` of cost function `g`.
    ///
    /// The caller has validated the declaration: each row is an equality with
    /// right-hand side 0, one value indicator with coefficient −1 and tuple
    /// indicators with coefficient +1; every position partitions the same
    /// tuple set; value indicators are distinct within a group; tuple
    /// indicators occur in no other row; no row belongs to two groups.
    ///
    /// A row with no tuple (`−x = 0`) is left to the row-by-row propagators, and
    /// a cost function with no tuple declares no group. `options` says which
    /// groups derive the liveness of their tuples above the root; this relies
    /// on no other constraint reading their tuple indicators, which the
    /// declaration guarantees.
    pub fn build(
        matrix: &ConstraintMatrix,
        num_vars: usize,
        groups: &[Vec<Vec<ConstraintId>>],
        options: TableOptions,
        ticks: &mut TickCounter,
    ) -> Self {
        crate::trace_scope!("table_build");
        let nc = matrix.num_constraints();
        let mut s = Self::empty();
        if groups.is_empty() {
            return s;
        }
        s.row_of_constraint = vec![NONE; nc];
        s.owned = vec![false; nc];
        let mut links = TupleLinks {
            tuple_of_var: vec![NONE; num_vars],
            tuple_entry_start: vec![0],
            ..TupleLinks::default()
        };
        let mut scanned: u64 = 0;

        for positions in groups {
            let Some(first) = positions.first() else {
                continue;
            };
            let g = (s.group_row_start.len() - 1) as u32;
            let arity = positions.len() as u32;
            let tuples_before = s.tuple_var.len();
            for &c in first {
                for (j, a) in matrix.row(c) {
                    if a == 1 {
                        links.tuple_of_var[j.0 as usize] = s.tuple_var.len() as u32;
                        s.tuple_var.push(j);
                        s.tuple_group.push(g);
                    }
                }
            }
            if s.tuple_var.len() == tuples_before {
                continue;
            }
            let mut slots = *links
                .tuple_entry_start
                .last()
                .expect("non-empty start array");
            for _ in tuples_before..s.tuple_var.len() {
                slots += arity;
                links.tuple_entry_start.push(slots);
            }
            links.tuple_entries.resize(slots as usize, NONE);

            for (k, rows) in positions.iter().enumerate() {
                for &c in rows {
                    let len = matrix.row_len(c);
                    scanned += len as u64;
                    if len < 2 {
                        continue;
                    }
                    let r = links.row_constraint.len() as u32;
                    debug_assert!(matrix.is_equality(c) && matrix.rhs(c) == 0);
                    debug_assert!(!s.owned[c.0 as usize], "row declared twice");
                    let mut value_var = None;
                    for (j, a) in matrix.row(c) {
                        if a == 1 {
                            let t = links.tuple_of_var[j.0 as usize];
                            debug_assert_ne!(t, NONE, "tuple missing from the first position");
                            let e = s.entry_tuple.len() as u32;
                            s.entry_tuple.push(t);
                            links.entry_row.push(r);
                            let slot = links.tuple_entry_start[t as usize] as usize + k;
                            debug_assert_eq!(links.tuple_entries[slot], NONE);
                            links.tuple_entries[slot] = e;
                        } else {
                            debug_assert_eq!(a, -1);
                            value_var = Some(j);
                        }
                    }
                    links.row_constraint.push(c);
                    s.row_position.push(k as u32);
                    links
                        .row_value_var
                        .push(value_var.expect("marginalization row has a value indicator"));
                    s.row_group.push(g);
                    s.row_entry_start.push(s.entry_tuple.len() as u32);
                    s.row_of_constraint[c.0 as usize] = r;
                    s.owned[c.0 as usize] = true;
                }
            }
            debug_assert!(
                links.tuple_entries[links.tuple_entry_start[tuples_before] as usize..]
                    .iter()
                    .all(|&e| e != NONE),
                "a position does not partition the tuples"
            );
            s.group_row_start.push(links.row_constraint.len() as u32);
            s.group_tuple_start.push(s.tuple_var.len() as u32);
            let rows = s.group_row_start[g as usize] as usize..links.row_constraint.len();
            let target = rows
                .max_by_key(|&r| links.row_value_var[r])
                .map_or(0, |r| s.row_position[r]);
            s.group_target.push(target);
            let derived = if arity == 2 {
                options.binary
            } else {
                options.derived
            };
            s.group_derived.push(derived);
            links.on_trail.resize(s.tuple_var.len().div_ceil(64), 0);
            if !derived {
                for t in tuples_before..s.tuple_var.len() {
                    links.on_trail[t / 64] |= 1 << (t % 64);
                }
            }
        }
        s.links = Arc::new(links);
        s.dac_order = (0..s.num_groups() as u32).collect();
        s.dac_order.sort_by_key(|&g| {
            let rows =
                s.group_row_start[g as usize] as usize..s.group_row_start[g as usize + 1] as usize;
            rows.map(|r| s.links.row_value_var[r]).max()
        });

        let num_rows = s.links.row_constraint.len();
        s.value_row_start = vec![0; num_vars + 1];
        for &x in &s.links.row_value_var {
            s.value_row_start[x.0 as usize + 1] += 1;
        }
        for j in 0..num_vars {
            s.value_row_start[j + 1] += s.value_row_start[j];
        }
        s.value_rows = vec![0; num_rows];
        let mut fill = s.value_row_start[..num_vars].to_vec();
        for (r, &x) in s.links.row_value_var.iter().enumerate() {
            let slot = &mut fill[x.0 as usize];
            s.value_rows[*slot as usize] = r as u32;
            *slot += 1;
        }

        s.entry_var = s
            .entry_tuple
            .iter()
            .map(|&t| s.tuple_var[t as usize])
            .collect();
        s.entry_other_row = vec![NONE; s.entry_tuple.len()];
        for g in 0..s.num_groups() as u32 {
            if !s.group_derived[g as usize] || s.group_arity(g) != 2 {
                continue;
            }
            for t in s.group_tuples(g) {
                let slots = s.tuple_entry_range(t as u32);
                let (e0, e1) = (
                    s.links.tuple_entries[slots.start] as usize,
                    s.links.tuple_entries[slots.start + 1] as usize,
                );
                s.entry_other_row[e0] = s.links.entry_row[e1];
                s.entry_other_row[e1] = s.links.entry_row[e0];
            }
        }
        s.build_bitsets(num_vars, options.bitsets);

        let num_groups = s.num_groups();
        let num_tuples = s.tuple_var.len();
        assert!(num_tuples < TUPLE_BIT as usize, "too many tuples");
        s.support = vec![NONE; num_rows];
        s.zero_rows = GroupLists::new(&s.group_row_start);
        s.in_zero = vec![false; num_rows];
        s.one_tuples = GroupLists::new(&s.group_tuple_start);
        s.in_one = vec![false; num_tuples];
        s.seed_rows = GroupLists::new(&s.group_row_start);
        s.in_seed = vec![false; num_rows];
        s.seed_one_rows = GroupLists::new(&s.group_row_start);
        s.in_seed_one = vec![false; num_rows];
        s.group_listed = vec![false; num_groups];
        s.pending = vec![Vec::new(); num_groups];
        s.pending_valid = StampSet::new(num_groups);
        s.pending_ones = vec![0; num_groups];
        s.pass_start = StampSet::new(num_groups);
        s.dac_tuple_cost = vec![<ActiveScalar as Scalar>::zero(); num_tuples];
        s.dac_rest = vec![<ActiveScalar as Scalar>::zero(); num_tuples];
        s.dac_project = vec![None; num_rows];
        s.explanation = options.explanation;
        s.cover_weight = vec![<ActiveScalar as Scalar>::zero(); num_rows];
        s.cover_count = vec![0; num_rows];

        charge_span!(
            ticks,
            TABLE_BUILD_ALPHA * scanned,
            "table_build",
            items = scanned
        );
        s
    }

    /// Lay out the row bitsets, domains and overlays of the binary groups
    /// that derive liveness, all zero; `rebuild_base` fills the bitsets. A
    /// domain is a class of value indicators that share a position somewhere
    /// (the values of one variable), so a position may cover part of its
    /// domain: a value with no tuple has no member row.
    fn build_bitsets(&mut self, num_vars: usize, enabled: bool) {
        let num_groups = self.num_groups();
        self.group_masked = (0..num_groups as u32)
            .map(|g| {
                if !(enabled && self.group_derived[g as usize] && self.group_arity(g) == 2) {
                    return false;
                }
                let rows = self.group_rows(g);
                let first = rows.clone().filter(|&r| self.row_position[r] == 0).count();
                let fewer = first.min(rows.len() - first);
                self.group_tuples(g).len() >= BITSET_MIN_TUPLES_PER_ROW * fewer
            })
            .collect();
        self.bin_row = vec![BinRow::default(); self.num_rows()];
        self.entry_bit = vec![0; self.entry_tuple.len()];
        self.var_domain = vec![NONE; num_vars];
        self.var_bit = vec![0; num_vars];
        self.slot_domain = vec![NONE; 2 * num_groups];
        self.slot_word = vec![0; 2 * num_groups];
        self.slot_overlay_stamp = vec![0; 2 * num_groups];
        self.mask_epoch = 1;

        // Classes of value indicators that share a position.
        let mut parent: Vec<u32> = (0..num_vars as u32).collect();
        fn find(parent: &mut [u32], mut x: u32) -> u32 {
            while parent[x as usize] != x {
                parent[x as usize] = parent[parent[x as usize] as usize];
                x = parent[x as usize];
            }
            x
        }
        let masked_rows = |s: &Self| -> Vec<usize> {
            (0..num_groups as u32)
                .filter(|&g| s.group_masked[g as usize])
                .flat_map(|g| s.group_rows(g))
                .collect()
        };
        let rows = masked_rows(self);
        for w in rows.windows(2) {
            let (a, b) = (w[0], w[1]);
            if self.row_group[a] == self.row_group[b]
                && self.row_position[a] == self.row_position[b]
            {
                let ra = find(&mut parent, self.links.row_value_var[a].0);
                let rb = find(&mut parent, self.links.row_value_var[b].0);
                parent[ra as usize] = rb;
            }
        }
        // Number the classes in order of first appearance, and each value
        // indicator within its class.
        let mut class_domain = vec![NONE; num_vars];
        let mut sizes: Vec<u32> = Vec::new();
        for &r in &rows {
            let x = self.links.row_value_var[r].0 as usize;
            if self.var_domain[x] != NONE {
                continue;
            }
            let root = find(&mut parent, x as u32) as usize;
            if class_domain[root] == NONE {
                class_domain[root] = sizes.len() as u32;
                sizes.push(0);
            }
            let d = class_domain[root];
            self.var_domain[x] = d;
            self.var_bit[x] = sizes[d as usize];
            sizes[d as usize] += 1;
        }
        self.domain_var_start = Vec::with_capacity(sizes.len() + 1);
        self.domain_var_start.push(0);
        for &n in &sizes {
            let last = *self.domain_var_start.last().expect("non-empty");
            self.domain_var_start.push(last + n);
        }
        self.domain_vars =
            vec![VarId(0); *self.domain_var_start.last().expect("non-empty") as usize];
        for x in 0..num_vars {
            let d = self.var_domain[x];
            if d != NONE {
                let slot = self.domain_var_start[d as usize] + self.var_bit[x];
                self.domain_vars[slot as usize] = VarId(x as u32);
            }
        }

        for g in 0..num_groups as u32 {
            if !self.group_masked[g as usize] {
                continue;
            }
            let rows = self.group_rows(g);
            let split = rows
                .clone()
                .find(|&r| self.row_position[r] == 1)
                .unwrap_or(rows.end);
            let bounds = [(rows.start, split), (split, rows.end)];
            let domains =
                bounds.map(|(lo, _)| self.var_domain[self.links.row_value_var[lo].0 as usize]);
            let words = domains.map(|d| words_for(self.domain_len(d)));
            for k in 0..2 {
                let slot = 2 * g as usize + k;
                self.slot_domain[slot] = domains[k];
                self.slot_word[slot] = self.overlay.len() as u32;
                self.overlay.resize(self.overlay.len() + words[k], 0);
            }
            for (k, &(lo, hi)) in bounds.iter().enumerate() {
                let other = 1 - k;
                for r in lo..hi {
                    self.bin_row[r] = BinRow {
                        bits: self.row_bits.len() as u32,
                        words: words[other] as u32,
                        own_slot: 2 * g + k as u32,
                        other_slot: 2 * g + other as u32,
                        own_bit: self.var_bit[self.links.row_value_var[r].0 as usize],
                    };
                    self.row_bits.resize(self.row_bits.len() + words[other], 0);
                    for e in self.row_entries(r as u32) {
                        let x = self.links.row_value_var[self.entry_other_row[e] as usize];
                        self.entry_bit[e] = self.var_bit[x.0 as usize];
                    }
                }
            }
        }
        let num_domains = sizes.len();
        self.domain_word = Vec::with_capacity(num_domains);
        let mut words = 0;
        for d in 0..num_domains as u32 {
            self.domain_word.push(words as u32);
            words += words_for(self.domain_len(d));
        }
        self.domain_mask = vec![0; words];
        self.domain_stamp = vec![0; num_domains];
    }

    #[inline]
    fn domain_len(&self, d: u32) -> usize {
        (self.domain_var_start[d as usize + 1] - self.domain_var_start[d as usize]) as usize
    }

    /// Set or clear the bits of tuple `t` in the bitsets of its two rows.
    #[inline]
    fn set_tuple_bits(&mut self, t: u32, present: bool) {
        for i in self.tuple_entry_range(t) {
            let e = self.links.tuple_entries[i] as usize;
            let row = self.bin_row[self.links.entry_row[e] as usize];
            let bit = self.entry_bit[e] as usize;
            let word = &mut self.row_bits[row.bits as usize + bit / WORD_BITS];
            let mask = 1u64 << (bit % WORD_BITS);
            if present {
                *word |= mask;
            } else {
                *word &= !mask;
            }
        }
    }

    /// Advance the mask epoch: every domain mask and overlay built so far
    /// becomes stale.
    fn retire_masks(&mut self) {
        if self.mask_epoch == u32::MAX {
            self.domain_stamp.fill(0);
            self.slot_overlay_stamp.fill(0);
            self.overlay_epoch = 0;
            self.mask_epoch = 1;
        } else {
            self.mask_epoch += 1;
        }
    }

    /// Build the mask of domain `d` from the trail, unless it is already
    /// valid in this pass.
    fn ensure_domain(&mut self, d: u32, trail: &Trail, ticks: &mut TickCounter) {
        let di = d as usize;
        if self.domain_stamp[di] == self.mask_epoch {
            return;
        }
        self.domain_stamp[di] = self.mask_epoch;
        crate::trace_scope!("table_mask_build");
        let base = self.domain_word[di] as usize;
        let vars = self.domain_var_start[di] as usize..self.domain_var_start[di + 1] as usize;
        let items = vars.len() as u64;
        for (w, chunk) in self.domain_vars[vars].chunks(WORD_BITS).enumerate() {
            let mut word = 0u64;
            for (bit, &x) in chunk.iter().enumerate() {
                word |= u64::from(trail.value(x) != Some(false)) << bit;
            }
            self.domain_mask[base + w] = word;
        }
        charge_span!(
            ticks,
            TABLE_MASK_BUILD_ALPHA * items,
            "table_mask_build",
            items = items
        );
    }

    /// Record the blocked member rows of the groups with bitsets in their
    /// slots' overlays, once per pass. The flags change only between passes.
    fn sync_blocked(&mut self, rc: &ReducedCosts, ticks: &mut TickCounter) {
        if self.overlay_epoch == self.mask_epoch {
            return;
        }
        self.overlay_epoch = self.mask_epoch;
        crate::trace_scope!("table_blocked_sync");
        let candidates = rc.blocked_candidates();
        for &c in candidates {
            let Some(&r) = self.row_of_constraint.get(c.0 as usize) else {
                continue;
            };
            if r == NONE || self.bin_row[r as usize].words == 0 || !rc.blocked_constraint(c) {
                continue;
            }
            let row = self.bin_row[r as usize];
            let slot = row.own_slot as usize;
            let base = self.slot_word[slot] as usize;
            if self.slot_overlay_stamp[slot] != self.mask_epoch {
                self.slot_overlay_stamp[slot] = self.mask_epoch;
                let words = words_for(self.domain_len(self.slot_domain[slot]));
                self.overlay[base..base + words].fill(0);
            }
            let bit = row.own_bit as usize;
            self.overlay[base + bit / WORD_BITS] |= 1u64 << (bit % WORD_BITS);
        }
        let items = candidates.len() as u64;
        charge_span!(
            ticks,
            TABLE_BLOCKED_SYNC_ALPHA * items,
            "table_blocked_sync",
            items = items
        );
    }

    /// Make the masks member row `r` reads valid: the domain of its other
    /// position (and of its own with `own`) and the overlays.
    #[inline]
    fn ensure_row_masks(&mut self, r: u32, own: bool, io: &mut Io<'_>) {
        let row = self.bin_row[r as usize];
        self.sync_blocked(io.rc, io.ticks);
        self.ensure_domain(
            self.slot_domain[row.other_slot as usize],
            io.trail,
            io.ticks,
        );
        if own {
            self.ensure_domain(self.slot_domain[row.own_slot as usize], io.trail, io.ticks);
        }
    }

    /// Word `w` of the overlay of `slot`, zero when it has none this pass.
    #[inline]
    fn overlay_word(&self, slot: u32, w: usize) -> u64 {
        if self.slot_overlay_stamp[slot as usize] == self.mask_epoch {
            self.overlay[self.slot_word[slot as usize] as usize + w]
        } else {
            0
        }
    }

    /// Clear value indicator `j`, just fixed to 0, from its domain's mask when
    /// that mask is valid in this pass.
    #[inline]
    fn clear_value_bit(&mut self, j: VarId) {
        let Some(&d) = self.var_domain.get(j.0 as usize) else {
            return;
        };
        if d == NONE || self.domain_stamp[d as usize] != self.mask_epoch {
            return;
        }
        let bit = self.var_bit[j.0 as usize] as usize;
        let w = self.domain_word[d as usize] as usize + bit / WORD_BITS;
        self.domain_mask[w] &= !(1u64 << (bit % WORD_BITS));
    }

    /// Clear the bits of tuple indicator `j`, just fixed to 0 above the root,
    /// from the row bitsets for the rest of the pass. The group fixes no tuple
    /// to 0 there, but another row over the indicator can: a learned row, or a
    /// row combination. At the root the base takes the fixing in.
    #[inline]
    fn clear_tuple_bits(&mut self, j: VarId) {
        if self.root_mode {
            return;
        }
        let Some(&t) = self.links.tuple_of_var.get(j.0 as usize) else {
            return;
        };
        if t == NONE || !self.group_masked[self.tuple_group[t as usize] as usize] {
            return;
        }
        self.set_tuple_bits(t, false);
        self.pass_removed.push(t);
    }

    /// Set again the bits a pass cleared, before the base changes or the next
    /// pass starts. The tuples were live in the base, which has not changed
    /// since.
    fn restore_tuple_bits(&mut self) {
        while let Some(t) = self.pass_removed.pop() {
            self.set_tuple_bits(t, true);
        }
    }

    /// Whether the value of member row `r` is removed: at 0 through a row
    /// that is not blocked. Its own domain's mask must be valid.
    #[inline]
    fn bin_removed(&self, r: u32) -> bool {
        let row = self.bin_row[r as usize];
        let bit = row.own_bit as usize;
        let (w, mask) = (bit / WORD_BITS, 1u64 << (bit % WORD_BITS));
        let d = self.slot_domain[row.own_slot as usize] as usize;
        debug_assert_eq!(self.domain_stamp[d], self.mask_epoch);
        let live =
            self.domain_mask[self.domain_word[d] as usize + w] | self.overlay_word(row.own_slot, w);
        live & mask == 0
    }

    /// Whether member row `r` of a group with bitsets has a live tuple: the
    /// AND of its bitset with the other position's domain mask and overlay,
    /// which must be valid. Adds to `tested` the words examined.
    #[inline]
    fn bin_supported(&self, r: u32, tested: &mut u64) -> bool {
        let row = self.bin_row[r as usize];
        let d = self.slot_domain[row.other_slot as usize] as usize;
        debug_assert_eq!(self.domain_stamp[d], self.mask_epoch);
        debug_assert_eq!(self.overlay_epoch, self.mask_epoch);
        let bits = &self.row_bits[row.bits as usize..(row.bits + row.words) as usize];
        let base = self.domain_word[d] as usize;
        let mask = &self.domain_mask[base..base + row.words as usize];
        let mut examined = 0;
        let found = if self.slot_overlay_stamp[row.other_slot as usize] == self.mask_epoch {
            let over = self.slot_word[row.other_slot as usize] as usize;
            let over = &self.overlay[over..over + row.words as usize];
            (0..bits.len()).any(|i| {
                examined += 1;
                bits[i] & (mask[i] | over[i]) != 0
            })
        } else {
            bits.iter().zip(mask).any(|(&b, &m)| {
                examined += 1;
                b & m != 0
            })
        };
        *tested += examined;
        found
    }

    /// Debug check of [`bin_supported`](Self::bin_supported) against the
    /// tuple-by-tuple liveness test.
    #[cfg(debug_assertions)]
    fn check_bin_supported(&self, r: u32, found: bool, trail: &Trail, rc: &ReducedCosts) {
        let expected = self.find_live_support(r, NONE, trail, rc, &mut 0) != NONE;
        debug_assert_eq!(
            found, expected,
            "bitset support of C{} disagrees with the trail",
            self.links.row_constraint[r as usize].0
        );
    }

    pub fn num_groups(&self) -> usize {
        self.group_row_start.len().saturating_sub(1)
    }

    pub fn num_rows(&self) -> usize {
        self.links.row_constraint.len()
    }

    pub fn num_tuples(&self) -> usize {
        self.tuple_var.len()
    }

    pub fn is_empty(&self) -> bool {
        self.num_groups() == 0
    }

    /// Per-constraint membership mask (empty when no table is declared).
    fn owned_rows(&self) -> &[bool] {
        &self.owned
    }

    #[inline]
    pub fn is_owned(&self, c: ConstraintId) -> bool {
        self.owned.get(c.0 as usize).copied().unwrap_or(false)
    }

    #[inline]
    pub fn is_tuple(&self, j: VarId) -> bool {
        self.links
            .tuple_of_var
            .get(j.0 as usize)
            .is_some_and(|&t| t != NONE)
    }

    #[inline]
    fn group_rows(&self, g: u32) -> std::ops::Range<usize> {
        self.group_row_start[g as usize] as usize..self.group_row_start[g as usize + 1] as usize
    }

    #[inline]
    fn group_tuples(&self, g: u32) -> std::ops::Range<usize> {
        self.group_tuple_start[g as usize] as usize..self.group_tuple_start[g as usize + 1] as usize
    }

    #[inline]
    fn row_entries(&self, r: u32) -> std::ops::Range<usize> {
        self.row_entry_start[r as usize] as usize..self.row_entry_start[r as usize + 1] as usize
    }

    /// The arity of group `g`.
    #[inline]
    fn group_arity(&self, g: u32) -> usize {
        self.tuple_entry_range(self.group_tuple_start[g as usize])
            .len()
    }

    #[inline]
    fn tuple_entry_range(&self, t: u32) -> std::ops::Range<usize> {
        self.links.tuple_entry_start[t as usize] as usize
            ..self.links.tuple_entry_start[t as usize + 1] as usize
    }

    #[inline]
    fn blocked(&self, rc: &ReducedCosts, r: u32) -> bool {
        rc.blocked_constraint(self.links.row_constraint[r as usize])
    }

    // ── Events ───────────────────────────────────────────────────────────────

    #[inline]
    fn list_group(&mut self, g: u32) {
        if !self.group_listed[g as usize] {
            self.group_listed[g as usize] = true;
            self.listed_groups.push(g);
        }
    }

    /// Schedule group `g` and make its pending list valid for this pass.
    #[inline]
    fn enqueue_group(&mut self, g: u32, queue: &mut PropQueue) {
        if self.pending_valid.insert(g as usize) {
            self.pending[g as usize].clear();
            self.pending_ones[g as usize] = 0;
        }
        queue.enqueue(PropId(self.first_prop + g), GROUP_LEVEL);
    }

    /// Deliver the fixing of `j` to `value` to this family's `watches` on `j`
    /// or on its group. A group ignores its own fixings while it runs, since
    /// one run reaches its fixpoint. Otherwise
    ///
    /// - a tuple fixed to 1 is recorded, and a tuple fixed to 0 wakes the group
    ///   for its support sweep;
    /// - a value indicator fixed to 0 is recorded (above the root, a group that
    ///   derives liveness only wakes, since its sweep reads the value, unless
    ///   the row lists observed tuples to fix to 0);
    /// - a value indicator fixed to 1 wakes the group, since its row may have
    ///   a single tuple left to fix to 1; above the root, a group that derives
    ///   liveness only when its row lists observed tuples.
    #[inline]
    fn notify(&mut self, j: VarId, value: bool, watches: &[Watch], queue: &mut PropQueue) {
        // A domain mask follows every removal, the running group's own
        // included, and so do the row bitsets.
        if !value {
            self.clear_value_bit(j);
            self.clear_tuple_bits(j);
        }
        // One loop per value, with the mode read once: written as a single
        // loop, the compiler may test `value` at every watch and reload the
        // mode after every `enqueue_group`, which cost 3 % more instructions
        // on an ObjectDetection model when an unrelated change made it stop
        // doing this itself.
        let root_mode = self.root_mode;
        if value {
            for w in watches {
                if queue.is_running(w.prop) {
                    continue;
                }
                let g = w.prop.0 - self.first_prop;
                if w.data == TUPLE_WATCH {
                    self.enqueue_group(g, queue);
                    let t = self.links.tuple_of_var[j.0 as usize];
                    self.pending[g as usize].push(t | TUPLE_BIT);
                    self.pending_ones[g as usize] += 1;
                } else if root_mode || !self.group_derived[g as usize] {
                    self.enqueue_group(g, queue);
                } else if self.has_observed(w.data) {
                    self.enqueue_group(g, queue);
                    self.pending[g as usize].push(w.data | ONE_BIT);
                }
            }
        } else {
            for w in watches {
                if queue.is_running(w.prop) {
                    continue;
                }
                let g = w.prop.0 - self.first_prop;
                self.enqueue_group(g, queue);
                if w.data != TUPLE_WATCH
                    && (root_mode || !self.group_derived[g as usize] || self.has_observed(w.data))
                {
                    self.pending[g as usize].push(w.data);
                }
            }
        }
    }

    /// Deliver a fixing this family made to its own watches.
    #[inline]
    fn notify_own(&mut self, j: VarId, value: bool, watches: &WatchIndex, queue: &mut PropQueue) {
        let own = self.first_prop..self.first_prop + self.num_groups() as u32;
        self.notify(
            j,
            value,
            WatchIndex::run(watches.on_var(j), own.clone()),
            queue,
        );
        self.notify(
            j,
            value,
            WatchIndex::run(watches.on_group_of(j), own),
            queue,
        );
    }

    /// A watch on each member row's value indicator, with the row as payload,
    /// in row order; one group per cost function over its tuple indicators.
    fn register(&self, reg: &mut Registry) {
        for (r, &x) in self.links.row_value_var.iter().enumerate() {
            let prop = PropId(self.first_prop + self.row_group[r]);
            reg.watch(
                x,
                Watch {
                    prop,
                    data: r as u32,
                },
            );
        }
        for g in 0..self.num_groups() {
            let group = reg.group(self.group_tuples(g as u32).map(|t| self.tuple_var[t]));
            let prop = PropId(self.first_prop + g as u32);
            reg.watch_group(
                group,
                Watch {
                    prop,
                    data: TUPLE_WATCH,
                },
            );
        }
    }

    /// Forget the work scheduled in the previous pass, in O(1). Its queue
    /// entries were discarded with the queue.
    fn reset_events(&mut self) {
        self.restore_tuple_bits();
        self.pending_valid.clear();
        self.pass_start.clear();
        self.retire_masks();
    }

    /// Start a root closure pass. With `all`, every group is scheduled for a
    /// full pass over the trail (the closure is rebuilt from scratch);
    /// otherwise only groups woken by later fixings are, with those fixings.
    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        self.reset_events();
        self.root_mode = true;
        if all {
            for g in 0..self.num_groups() as u32 {
                self.pass_start.insert(g as usize);
                self.enqueue_group(g, queue);
            }
        }
    }

    /// Start a working propagation pass on `trail`, which holds the root
    /// closure and the virtual seeds. Schedules the groups whose base lists a
    /// row without tuples, a tuple seeded to 1 or a value indicator seeded to 0,
    /// and those with a value indicator seeded to 1, which may leave its row a
    /// single tuple (in a group that derives liveness, only a row listing
    /// observed tuples).
    fn begin_pass(&mut self, trail: &Trail, ticks: &mut TickCounter, queue: &mut PropQueue) {
        crate::trace_scope!("table_begin_pass");
        self.reset_events();
        self.root_mode = false;
        let mut listed: u64 = 0;
        let mut i = 0;
        while i < self.listed_groups.len() {
            let g = self.listed_groups[i] as usize;
            listed += (self.zero_rows[g].len() + self.one_tuples[g].len() + self.seed_rows[g].len())
                as u64;
            let support = &self.support;
            let in_zero = &mut self.in_zero;
            self.zero_rows.retain(g, |&r| {
                let keep = support[r as usize] == NONE;
                in_zero[r as usize] = keep;
                keep
            });
            let tuple_var = &self.tuple_var;
            let in_one = &mut self.in_one;
            self.one_tuples.retain(g, |&t| {
                let keep = trail.value(tuple_var[t as usize]) == Some(true);
                in_one[t as usize] = keep;
                keep
            });
            let row_value_var = &self.links.row_value_var;
            let in_seed = &mut self.in_seed;
            self.seed_rows.retain(g, |&r| {
                let keep = trail.value(row_value_var[r as usize]) == Some(false);
                in_seed[r as usize] = keep;
                keep
            });
            // Rows at 1 call for a pass, in a group that derives liveness only
            // when they list observed tuples.
            listed += self.seed_one_rows[g].len() as u64;
            let (in_seed_one, observed_head) = (&mut self.in_seed_one, &self.observed_head);
            let mut observed = false;
            let any_row = !self.group_derived[g];
            self.seed_one_rows.retain(g, |&r| {
                let keep = trail.value(row_value_var[r as usize]) == Some(true);
                in_seed_one[r as usize] = keep;
                observed |=
                    keep && (any_row || observed_head.get(r as usize).is_some_and(|&h| h != NONE));
                keep
            });
            if !self.zero_rows[g].is_empty()
                || !self.one_tuples[g].is_empty()
                || !self.seed_rows[g].is_empty()
                || observed
            {
                self.pass_start.insert(g);
                self.enqueue_group(g as u32, queue);
                i += 1;
            } else if !self.seed_one_rows[g].is_empty() {
                i += 1;
            } else {
                self.group_listed[g] = false;
                self.listed_groups.swap_remove(i);
            }
        }
        charge_span!(
            ticks,
            TABLE_PASS_ALPHA * listed,
            "table_begin_pass",
            items = listed
        );
    }

    /// Run group instance `p` once, which reaches the group's fixpoint (see the
    /// module documentation). Returns the first conflict found.
    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        crate::trace_scope!("table_propagate");
        let g = p.0 - self.first_prop;
        debug_assert!(self.pending_valid.contains(g as usize));
        let result = self.run_group(g, io);
        self.pending[g as usize].clear();
        self.pending_ones[g as usize] = 0;
        let waiting = std::mem::take(&mut self.one_waiting);
        self.pending[g as usize].extend_from_slice(&waiting);
        self.one_waiting = waiting;
        self.one_waiting.clear();
        result.err()
    }

    /// The kind of a fixing made under `rule`: in the root closure every
    /// fixing is bound consistency on its reason row.
    #[inline]
    fn kind(&self, kind: PropagationKind) -> PropagationKind {
        if self.root_mode {
            PropagationKind::Bound
        } else {
            kind
        }
    }

    fn force(
        &mut self,
        io: &mut Io<'_>,
        j: VarId,
        value: bool,
        r: u32,
        kind: PropagationKind,
        antecedent_end: u32,
    ) {
        let c = self.links.row_constraint[r as usize];
        let kind = self.kind(kind);
        crate::debug_eprintln!("[TABLE] C{} ({:?}) → x{}={}", c.0, kind, j.0, value as u8);
        io.push(j, value, c, kind, antecedent_end);
        // A value indicator is shared by every group over its variable.
        self.notify_own(j, value, io.watches, io.queue);
    }

    fn run_group(&mut self, g: u32, io: &mut Io<'_>) -> Result<(), (ConstraintId, ConflictKind)> {
        let gi = g as usize;
        if self.group_derived[gi] && !self.root_mode {
            return self.run_derived(g, io);
        }
        let full = self.pass_start.contains(gi);
        if full {
            self.pass_start.remove(gi);
            let scanned = if self.root_mode {
                (self.group_tuples(g).len() + self.group_rows(g).len()) as u64
            } else {
                (self.zero_rows[gi].len() + self.one_tuples[gi].len() + self.seed_rows[gi].len())
                    as u64
            };
            charge_span!(
                io.ticks,
                TABLE_PASS_ALPHA * scanned,
                "table_pass_start",
                items = scanned
            );
        }

        // 1. Tuples at 1 fix their values to 1: on a full pass the tuples
        //    seeded to 1 (in the root closure, every tuple at 1), then those
        //    fixed since the group last ran. First, because a tuple at 1 can
        //    meet a value at 0 at pass start.
        if full {
            if self.root_mode {
                for t in self.group_tuples(g) {
                    if io.trail.value(self.tuple_var[t]) == Some(true) {
                        self.fix_tuple_values(t as u32, io)?;
                    }
                }
            } else {
                for i in 0..self.one_tuples[gi].len() {
                    self.fix_tuple_values(self.one_tuples[gi][i], io)?;
                }
            }
        }
        for i in 0..self.pending[gi].len() {
            let entry = self.pending[gi][i];
            if entry & TUPLE_BIT != 0 {
                self.fix_tuple_values(entry & !TUPLE_BIT, io)?;
            }
        }

        // 2. Values at 0 remove their tuples: on a full pass the values seeded
        //    to 0 (in the root closure, every value at 0), then those fixed
        //    since the group last ran.
        if full {
            if self.root_mode {
                for r in self.group_rows(g) {
                    if io.trail.value(self.links.row_value_var[r]) == Some(false) {
                        self.remove_tuples(r as u32, io)?;
                    }
                }
            } else {
                for i in 0..self.seed_rows[gi].len() {
                    self.remove_tuples(self.seed_rows[gi][i], io)?;
                }
            }
        }
        for i in 0..self.pending[gi].len() {
            let entry = self.pending[gi][i];
            if entry & TUPLE_BIT == 0 {
                self.remove_tuples(entry, io)?;
            }
        }

        // 3. One sweep over the rows: a value with no tuple left is fixed to 0,
        //    and the only tuple left in a row whose value is 1 is fixed to 1,
        //    then its values. Those values' rows then hold a tuple at 1, so
        //    the rows already swept need no second look.
        let rows = self.group_rows(g);
        let visited = rows.len() as u64;
        let mut tested: u64 = 0;
        let mut result = Ok(());
        for r in rows.map(|r| r as u32) {
            if self.blocked(io.rc, r) {
                continue;
            }
            let ri = r as usize;
            let x = self.links.row_value_var[ri];
            let v = io.trail.value(x);
            if v == Some(false) {
                continue;
            }
            let mut s = self.support[ri];
            if s == NONE
                || io
                    .trail
                    .value(self.tuple_var[self.entry_tuple[s as usize] as usize])
                    == Some(false)
            {
                s = self.find_support(r, s, io.trail, &mut tested);
                if s == NONE {
                    if v.is_none() {
                        let end = io.trail_end();
                        self.force(io, x, false, r, SUPPORT, end);
                        continue;
                    }
                    let kind = if self.root_mode {
                        ConflictKind::Undershoot
                    } else {
                        NO_SUPPORT
                    };
                    result = Err((self.links.row_constraint[ri], kind));
                    break;
                }
                self.support[ri] = s;
            }
            let t = self.entry_tuple[s as usize];
            if v == Some(true)
                && io.trail.value(self.tuple_var[t as usize]).is_none()
                && self.find_support(r, s, io.trail, &mut tested) == NONE
            {
                let end = io.trail_end();
                self.force(io, self.tuple_var[t as usize], true, r, TUPLE_FIXED, end);
                if let Err(conflict) = self.fix_tuple_values(t, io) {
                    result = Err(conflict);
                    break;
                }
            }
        }
        charge_span!(
            io.ticks,
            TABLE_SWEEP_ALPHA * visited,
            "table_sweep",
            items = visited
        );
        charge_span!(
            io.ticks,
            TABLE_SUPPORT_ALPHA * tested,
            "table_support_search",
            items = tested
        );
        result?;

        Ok(())
    }

    /// Tuple `t` is fixed to 1: fix each of its values to 1.
    fn fix_tuple_values(
        &mut self,
        t: u32,
        io: &mut Io<'_>,
    ) -> Result<(), (ConstraintId, ConflictKind)> {
        let entries = self.tuple_entry_range(t);
        let n = entries.len() as u64;
        charge_span!(
            io.ticks,
            TABLE_TUPLE_ALPHA * n,
            "table_tuple_values",
            items = n
        );
        let end = io.trail_end();
        for i in entries {
            let r = self.links.entry_row[self.links.tuple_entries[i] as usize];
            if self.blocked(io.rc, r) {
                continue;
            }
            let x = self.links.row_value_var[r as usize];
            match io.trail.value(x) {
                None => self.force(io, x, true, r, TUPLE, end),
                Some(false) => {
                    return Err((
                        self.links.row_constraint[r as usize],
                        ConflictKind::Overshoot,
                    ));
                }
                Some(true) => {}
            }
        }
        Ok(())
    }

    /// Row `r`'s value indicator is fixed to 0: fix its free tuples to 0. A
    /// blocked row removes nothing.
    fn remove_tuples(
        &mut self,
        r: u32,
        io: &mut Io<'_>,
    ) -> Result<(), (ConstraintId, ConflictKind)> {
        if self.blocked(io.rc, r) {
            return Ok(());
        }
        debug_assert_eq!(
            io.trail.value(self.links.row_value_var[r as usize]),
            Some(false)
        );
        let entries = self.row_entries(r);
        let n = entries.len() as u64;
        charge_span!(
            io.ticks,
            TABLE_REMOVE_ALPHA * n,
            "table_remove_tuples",
            items = n
        );
        let end = io.trail_end();
        for e in entries {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            match io.trail.value(y) {
                Some(false) => {}
                Some(true) => {
                    return Err((
                        self.links.row_constraint[r as usize],
                        ConflictKind::Overshoot,
                    ));
                }
                None => {
                    let kind = self.kind(REMOVE);
                    let c = self.links.row_constraint[r as usize];
                    io.push(y, false, c, kind, end);
                }
            }
        }
        Ok(())
    }

    /// Row `r`'s value indicator is fixed to 0 above the root, in a group
    /// that derives liveness: fix to 0 the free tuples of the row that a
    /// learned row contains. The others stay off the trail. A blocked row
    /// removes nothing.
    fn remove_observed(
        &mut self,
        r: u32,
        io: &mut Io<'_>,
    ) -> Result<(), (ConstraintId, ConflictKind)> {
        let Some(&head) = self.observed_head.get(r as usize) else {
            return Ok(());
        };
        if head == NONE || self.blocked(io.rc, r) {
            return Ok(());
        }
        debug_assert_eq!(
            io.trail.value(self.links.row_value_var[r as usize]),
            Some(false)
        );
        let end = io.trail_end();
        let mut walked: u64 = 0;
        let mut node = head;
        let mut result = Ok(());
        while node != NONE {
            walked += 1;
            let y = self.tuple_var[self.observed_tuple[node as usize] as usize];
            match io.trail.value(y) {
                Some(false) => {}
                Some(true) => {
                    result = Err((
                        self.links.row_constraint[r as usize],
                        ConflictKind::Overshoot,
                    ));
                    break;
                }
                None => {
                    self.force(io, y, false, r, REMOVE, end);
                    self.observed_fixed += 1;
                }
            }
            node = self.observed_next[node as usize];
        }
        charge_span!(
            io.ticks,
            TABLE_OBSERVED_REMOVE_ALPHA * walked,
            "table_remove_observed",
            items = walked
        );
        result
    }

    /// Learned row `terms` joins the matrix: list each tuple of a group that
    /// derives liveness it contains, not yet observed, under the member rows
    /// of the tuple's values.
    fn observe_learned(&mut self, terms: &[(VarId, i64)], ticks: &mut TickCounter) {
        crate::trace_scope!("table_observe");
        let mut listed: u64 = 0;
        for &(j, _) in terms {
            let Some(&t) = self.links.tuple_of_var.get(j.0 as usize) else {
                continue;
            };
            if t == NONE || !self.group_derived[self.tuple_group[t as usize] as usize] {
                continue;
            }
            if self.tuple_observed.is_empty() {
                self.tuple_observed = vec![false; self.num_tuples()];
                self.observed_head = vec![NONE; self.num_rows()];
            }
            if std::mem::replace(&mut self.tuple_observed[t as usize], true) {
                continue;
            }
            self.observed_count += 1;
            for i in self.tuple_entry_range(t) {
                let r = self.links.entry_row[self.links.tuple_entries[i] as usize] as usize;
                let node = u32::try_from(self.observed_tuple.len())
                    .expect("observed tuple entries must fit in u32");
                self.observed_tuple.push(t);
                self.observed_next.push(self.observed_head[r]);
                self.observed_head[r] = node;
                listed += 1;
            }
        }
        let items = terms.len() as u64 + listed;
        charge_span!(
            ticks,
            TABLE_OBSERVE_ALPHA * items,
            "table_observe",
            items = items
        );
    }

    /// Whether member row `r` lists an observed tuple.
    #[inline]
    fn has_observed(&self, r: u32) -> bool {
        self.observed_head
            .get(r as usize)
            .is_some_and(|&h| h != NONE)
    }

    /// A group sends each deduction through one row: a tuple's removal
    /// through the row of its removed value, the last value of a position
    /// through its normalization row. When that row is blocked, the
    /// deduction is lost, although bound consistency on another, unblocked,
    /// row of the group still makes it (ALGORITHM.md §7.5). So every row of a
    /// group with a blocked member row, or a blocked normalization row (an
    /// equality `Σ x = 1` the group does not own) over one of its values, is
    /// left open: the groups returned, by index. For the debug checks only.
    fn groups_open_under_blocking(
        &self,
        matrix: &ConstraintMatrix,
        rc: &ReducedCosts,
    ) -> Vec<bool> {
        let mut open = vec![false; self.num_groups()];
        for &c in rc.blocked_candidates() {
            if !rc.blocked_constraint(c) {
                continue;
            }
            if let Some(&r) = self.row_of_constraint.get(c.0 as usize)
                && r != NONE
            {
                open[self.row_group[r as usize] as usize] = true;
                continue;
            }
            if c.0 as usize >= matrix.num_constraints()
                || !matrix.is_equality(c)
                || matrix.rhs(c) != 1
                || matrix.row(c).any(|(_, a)| a != 1)
            {
                continue;
            }
            for (j, _) in matrix.row(c) {
                let idx = j.0 as usize;
                if idx + 1 >= self.value_row_start.len() {
                    continue;
                }
                let rows =
                    self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize;
                for &r in &self.value_rows[rows] {
                    open[self.row_group[r as usize] as usize] = true;
                }
            }
        }
        open
    }

    /// Debug check after a root closure without conflict: bound consistency on
    /// any unblocked member row deduces nothing more, except in a group a
    /// blocked row leaves open ([`Self::groups_open_under_blocking`]).
    fn check_root_closure(&self, matrix: &ConstraintMatrix, trail: &Trail, rc: &ReducedCosts) {
        let open = self.groups_open_under_blocking(matrix, rc);
        for r in 0..self.num_rows() as u32 {
            if self.blocked(rc, r) || open[self.row_group[r as usize] as usize] {
                continue;
            }
            if !self.root_mode && self.group_derived[self.row_group[r as usize] as usize] {
                self.check_observed(r, trail, rc);
                continue;
            }
            let (mut ones, mut free) = (0, 0);
            for e in self.row_entries(r) {
                match trail.value(self.tuple_var[self.entry_tuple[e] as usize]) {
                    Some(true) => ones += 1,
                    Some(false) => {}
                    None => free += 1,
                }
            }
            let x = trail.value(self.links.row_value_var[r as usize]);
            let closed = ones <= 1
                && match x {
                    Some(true) => ones == 1 && free == 0 || ones == 0 && free >= 2,
                    Some(false) => ones == 0 && free == 0,
                    None => ones == 0 && free > 0,
                };
            assert!(
                closed,
                "the root closure leaves a deduction on C{}: value {x:?}, {ones} tuples at 1, \
                 {free} free",
                self.links.row_constraint[r as usize].0
            );
        }
    }

    /// Debug check after a working pass without conflict, for member row `r`
    /// of a group that derives liveness: only its observed tuples are on the
    /// trail, and none is left free that a value at 0 removes, or that is
    /// the only live entry of a value at 1 whose other values are all at 1.
    fn check_observed(&self, r: u32, trail: &Trail, rc: &ReducedCosts) {
        let x = trail.value(self.links.row_value_var[r as usize]);
        let mut node = self.observed_head.get(r as usize).copied().unwrap_or(NONE);
        while node != NONE {
            let t = self.observed_tuple[node as usize];
            node = self.observed_next[node as usize];
            if trail.value(self.tuple_var[t as usize]).is_some() {
                continue;
            }
            let row = self.links.row_constraint[r as usize].0;
            assert!(
                x != Some(false),
                "observed tuple {t} free under a value at 0 (C{row})"
            );
            if x != Some(true) {
                continue;
            }
            let all_one = self.tuple_entry_range(t).into_iter().all(|k| {
                let v = self.links.row_value_var
                    [self.links.entry_row[self.links.tuple_entries[k] as usize] as usize];
                trail.value(v) == Some(true)
            });
            let mut looked = 0;
            let alone = self
                .row_entries(r)
                .filter(|&e| self.entry_tuple[e] != t)
                .all(|e| !self.live(e, trail, rc, &mut looked));
            assert!(
                !(all_one && alone),
                "observed tuple {t} free with every value at 1 and no other live tuple (C{row})"
            );
        }
    }

    // ── Base ─────────────────────────────────────────────────────────────────

    /// Whether tuple `t` is removed by the root closure or the seeds.
    #[inline]
    fn base_removed(&self, t: u32, root_trail: &Trail, seeds: &[i8]) -> bool {
        let y = self.tuple_var[t as usize];
        seeds[y.0 as usize] == SEED_ZERO || root_trail.value(y) == Some(false)
    }

    /// A support of row `r` over the root closure and the seeds, searched
    /// circularly from entry `from` (from the first entry when `from` is `NONE`).
    fn find_base_support(
        &self,
        r: u32,
        from: u32,
        root_trail: &Trail,
        seeds: &[i8],
        visited: &mut u64,
    ) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let offset = if from == NONE {
            n - 1
        } else {
            from as usize - start
        };
        for step in 1..=n {
            *visited += 1;
            let e = start + (offset + step) % n;
            if !self.base_removed(self.entry_tuple[e], root_trail, seeds) {
                return e as u32;
            }
        }
        NONE
    }

    fn list_zero_row(&mut self, r: u32, root_trail: &Trail) {
        let ri = r as usize;
        if !self.in_zero[ri] && root_trail.value(self.links.row_value_var[ri]) != Some(false) {
            self.in_zero[ri] = true;
            self.zero_rows.push(self.row_group[ri] as usize, r);
            self.list_group(self.row_group[ri]);
        }
    }

    /// Rebuild the base over the root closure and the virtual seeds `seeds`
    /// (indexed by variable, [`SEED_ONE`]/[`SEED_ZERO`]/0).
    fn rebuild_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        crate::trace_scope!("table_base_rebuild");
        self.restore_tuple_bits();
        for &g in &self.listed_groups {
            let g = g as usize;
            self.group_listed[g] = false;
            for &r in &self.zero_rows[g] {
                self.in_zero[r as usize] = false;
            }
            self.zero_rows.clear(g);
            for &t in &self.one_tuples[g] {
                self.in_one[t as usize] = false;
            }
            self.one_tuples.clear(g);
            for &r in &self.seed_rows[g] {
                self.in_seed[r as usize] = false;
            }
            self.seed_rows.clear(g);
            for &r in &self.seed_one_rows[g] {
                self.in_seed_one[r as usize] = false;
            }
            self.seed_one_rows.clear(g);
        }
        self.listed_groups.clear();
        let mut visited: u64 = 0;
        for r in 0..self.num_rows() as u32 {
            let ri = r as usize;
            let current = self.support[ri];
            if current != NONE
                && !self.base_removed(self.entry_tuple[current as usize], root_trail, seeds)
            {
                visited += 1;
            } else {
                // The search tests `current` last.
                let found = self.find_base_support(r, current, root_trail, seeds, &mut visited);
                self.support[ri] = found;
                if found == NONE {
                    self.list_zero_row(r, root_trail);
                }
            }
            let seed = seeds[self.links.row_value_var[ri].0 as usize];
            if seed == SEED_ZERO {
                self.in_seed[ri] = true;
                self.seed_rows.push(self.row_group[ri] as usize, r);
                self.list_group(self.row_group[ri]);
            } else if seed == SEED_ONE {
                self.in_seed_one[ri] = true;
                self.seed_one_rows.push(self.row_group[ri] as usize, r);
                self.list_group(self.row_group[ri]);
            }
        }
        let mut bit_tuples: u64 = 0;
        for t in 0..self.num_tuples() {
            if seeds[self.tuple_var[t].0 as usize] == SEED_ONE {
                self.in_one[t] = true;
                self.one_tuples.push(self.tuple_group[t] as usize, t as u32);
                self.list_group(self.tuple_group[t]);
            }
            if self.group_masked[self.tuple_group[t] as usize] {
                bit_tuples += 1;
                let present = !self.base_removed(t as u32, root_trail, seeds);
                self.set_tuple_bits(t as u32, present);
            }
        }
        let items = visited + self.num_tuples() as u64;
        charge_span!(
            ticks,
            TABLE_BASE_ALPHA * items,
            "table_base_rebuild",
            items = items
        );
        charge_span!(
            ticks,
            TABLE_BASE_BITS_ALPHA * bit_tuples,
            "table_base_bits",
            items = bit_tuples
        );
    }

    /// Patch the base for variables whose seed changed, given as
    /// `(variable, previous seed)`; `seeds` holds the new seeds.
    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        if self.is_empty() || changes.is_empty() {
            return;
        }
        crate::trace_scope!("table_base_patch");
        self.restore_tuple_bits();
        let mut touched: u64 = 0;
        for &(j, old) in changes {
            let idx = j.0 as usize;
            let new = seeds[idx];
            // A column added during the run is past the end: it is no tuple.
            let t = self.links.tuple_of_var.get(idx).copied().unwrap_or(NONE);
            if t != NONE {
                if new == SEED_ZERO {
                    for i in self.tuple_entry_range(t) {
                        touched += 1;
                        let e = self.links.tuple_entries[i];
                        let r = self.links.entry_row[e as usize];
                        if self.support[r as usize] != e {
                            continue;
                        }
                        let found = self.find_base_support(r, e, root_trail, seeds, &mut touched);
                        self.support[r as usize] = found;
                        if found == NONE {
                            self.list_zero_row(r, root_trail);
                        }
                    }
                } else if old == SEED_ZERO {
                    for i in self.tuple_entry_range(t) {
                        touched += 1;
                        let e = self.links.tuple_entries[i];
                        let r = self.links.entry_row[e as usize] as usize;
                        if self.support[r] == NONE {
                            self.support[r] = e;
                        }
                    }
                }
                if self.group_masked[self.tuple_group[t as usize] as usize]
                    && (new == SEED_ZERO || old == SEED_ZERO)
                {
                    touched += 2;
                    let present = !self.base_removed(t, root_trail, seeds);
                    self.set_tuple_bits(t, present);
                }
                if new == SEED_ONE && !self.in_one[t as usize] {
                    self.in_one[t as usize] = true;
                    self.one_tuples
                        .push(self.tuple_group[t as usize] as usize, t);
                    self.list_group(self.tuple_group[t as usize]);
                }
            } else if new == SEED_ZERO && idx + 1 < self.value_row_start.len() {
                let rows =
                    self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize;
                for i in rows {
                    touched += 1;
                    let r = self.value_rows[i];
                    if !self.in_seed[r as usize] {
                        self.in_seed[r as usize] = true;
                        self.seed_rows.push(self.row_group[r as usize] as usize, r);
                        self.list_group(self.row_group[r as usize]);
                    }
                }
            } else if new == SEED_ONE && idx + 1 < self.value_row_start.len() {
                let rows =
                    self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize;
                for i in rows {
                    let r = self.value_rows[i];
                    let g = self.row_group[r as usize];
                    touched += 1;
                    if !self.in_seed_one[r as usize] {
                        self.in_seed_one[r as usize] = true;
                        self.seed_one_rows.push(g as usize, r);
                        self.list_group(g);
                    }
                }
            }
        }
        charge_span!(
            ticks,
            TABLE_PATCH_ALPHA * touched,
            "table_base_patch",
            items = touched
        );
    }

    /// Leave the base lists as [`Self::rebuild_base`] would: only the entries
    /// it lists, in index order, and the groups in the order it lists them
    /// (those with a row listed, by first row, then those with only tuples,
    /// by first tuple; rows and tuples are numbered group by group). A patch
    /// appends instead, and the order of the lists is the order in which a
    /// pass fixes and removes; after a patch that seeds many columns at once
    /// (a lower θ) this keeps the passes on the rebuild's trajectory.
    fn relist_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        if self.listed_groups.is_empty() {
            return;
        }
        crate::trace_scope!("table_base_relist");
        let mut read: u64 = 0;
        self.relist_order.clear();
        for &g in &self.listed_groups {
            let gi = g as usize;
            self.group_listed[gi] = false;
            read += (self.zero_rows[gi].len()
                + self.one_tuples[gi].len()
                + self.seed_rows[gi].len()
                + self.seed_one_rows[gi].len()) as u64;
            let (support, row_value_var) = (&self.support, &self.links.row_value_var);
            let in_zero = &mut self.in_zero;
            self.zero_rows.retain(gi, |&r| {
                let keep = support[r as usize] == NONE
                    && root_trail.value(row_value_var[r as usize]) != Some(false);
                in_zero[r as usize] = keep;
                keep
            });
            self.zero_rows.sort(gi);
            let (tuple_var, in_one) = (&self.tuple_var, &mut self.in_one);
            self.one_tuples.retain(gi, |&t| {
                let keep = seeds[tuple_var[t as usize].0 as usize] == SEED_ONE;
                in_one[t as usize] = keep;
                keep
            });
            self.one_tuples.sort(gi);
            let in_seed = &mut self.in_seed;
            self.seed_rows.retain(gi, |&r| {
                let keep = seeds[row_value_var[r as usize].0 as usize] == SEED_ZERO;
                in_seed[r as usize] = keep;
                keep
            });
            self.seed_rows.sort(gi);
            let in_seed_one = &mut self.in_seed_one;
            self.seed_one_rows.retain(gi, |&r| {
                let keep = seeds[row_value_var[r as usize].0 as usize] == SEED_ONE;
                in_seed_one[r as usize] = keep;
                keep
            });
            self.seed_one_rows.sort(gi);
            let first_row = [
                &self.zero_rows[gi],
                &self.seed_rows[gi],
                &self.seed_one_rows[gi],
            ]
            .into_iter()
            .filter_map(|list| list.first().copied())
            .min();
            if let Some(r) = first_row {
                self.relist_order.push((false, r, g));
            } else if let Some(&t) = self.one_tuples[gi].first() {
                self.relist_order.push((true, t, g));
            }
        }
        self.relist_order.sort_unstable();
        self.listed_groups.clear();
        for &(_, _, g) in &self.relist_order {
            self.group_listed[g as usize] = true;
            self.listed_groups.push(g);
        }
        charge_span!(
            ticks,
            TABLE_RELIST_ALPHA * read,
            "table_base_relist",
            items = read
        );
    }

    // ── Supports ─────────────────────────────────────────────────────────────

    /// A support of row `r`: an entry whose tuple indicator is not fixed to 0,
    /// searched circularly from entry `from`, which is known removed, or from
    /// the first entry when `from` is `NONE`.
    fn find_support(&self, r: u32, from: u32, trail: &Trail, tested: &mut u64) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let (offset, steps) = if from == NONE {
            (n - 1, n)
        } else {
            (from as usize - start, n - 1)
        };
        for step in 1..=steps {
            *tested += 1;
            let e = start + (offset + step) % n;
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            if trail.value(y) != Some(false) {
                return e as u32;
            }
        }
        NONE
    }

    // ── Derived liveness ─────────────────────────────────────────────────────
    //
    // Above the root, a group that derives liveness fixes no tuple indicator to
    // 0. A tuple removed only because a value of another position is 0 is a
    // function of those values, so the group reads the values instead of a
    // trail literal it would have had to write first. Tuple indicators fixed
    // to 0 on the trail are then those of the seeds and the root closure, and
    // those another row fixes: a learned row, or a row combination, can read
    // a tuple indicator.

    /// Whether the tuple of entry `e` is live as seen from the entry's row: its
    /// indicator is not 0 (by a seed or the root closure), and the value at
    /// every other position is not 0, or is 0 through a blocked row, which
    /// removes no tuple. Adds to `looked` the positions examined, at least 1.
    #[inline]
    fn live(&self, e: usize, trail: &Trail, rc: &ReducedCosts, looked: &mut u64) -> bool {
        if trail.value(self.entry_var[e]) == Some(false) {
            *looked += 1;
            return false;
        }
        let other = self.entry_other_row[e];
        if other != NONE {
            *looked += 1;
            return trail.value(self.links.row_value_var[other as usize]) != Some(false)
                || self.blocked(rc, other);
        }
        let own = self.links.entry_row[e];
        let mut examined = 0;
        let live = self
            .tuple_entry_range(self.entry_tuple[e])
            .map(|i| self.links.entry_row[self.links.tuple_entries[i] as usize])
            .filter(|&r| r != own)
            .all(|r| {
                examined += 1;
                trail.value(self.links.row_value_var[r as usize]) != Some(false)
                    || self.blocked(rc, r)
            });
        *looked += examined.max(1);
        live
    }

    /// A live entry of row `r`, searched circularly from entry `from`, which is
    /// known dead, or from the first entry when `from` is `NONE`. Adds to
    /// `tested` the positions examined.
    fn find_live_support(
        &self,
        r: u32,
        from: u32,
        trail: &Trail,
        rc: &ReducedCosts,
        tested: &mut u64,
    ) -> u32 {
        let range = self.row_entries(r);
        let (start, n) = (range.start, range.len());
        let (offset, steps) = if from == NONE {
            (n - 1, n)
        } else {
            (from as usize - start, n - 1)
        };
        for step in 1..=steps {
            let e = start + (offset + step) % n;
            if self.live(e, trail, rc, tested) {
                return e as u32;
            }
        }
        NONE
    }

    /// Run group `g`, which derives liveness, above the root: the tuples at 1
    /// fix their values, then one sweep fixes to 0 every value with no live
    /// tuple left. A value is removed only when every tuple of it is already
    /// dead, so no value of another position loses a live tuple, and one run is
    /// the fixpoint. Unlike [`run_group`](Self::run_group), no tuple is fixed
    /// to 1 when it is the only one left: its values are then the only ones
    /// left at their positions, and the normalization rows fix them.
    fn run_derived(&mut self, g: u32, io: &mut Io<'_>) -> Result<(), (ConstraintId, ConflictKind)> {
        let gi = g as usize;
        let full = self.pass_start.contains(gi);
        if full {
            self.pass_start.remove(gi);
            let scanned = (self.zero_rows[gi].len()
                + self.one_tuples[gi].len()
                + self.seed_rows[gi].len()
                + self.seed_one_rows[gi].len()) as u64;
            charge_span!(
                io.ticks,
                TABLE_PASS_ALPHA * scanned,
                "table_pass_start",
                items = scanned
            );
            for i in 0..self.one_tuples[gi].len() {
                self.fix_tuple_values(self.one_tuples[gi][i], io)?;
            }
        }
        for i in 0..self.pending[gi].len() {
            let entry = self.pending[gi][i];
            if entry & TUPLE_BIT != 0 {
                self.fix_tuple_values(entry & !TUPLE_BIT, io)?;
            }
        }
        // Observed tuples of the values at 0: on a full pass those seeded to
        // 0, then those fixed since the group last ran (only rows that list
        // observed tuples are recorded).
        if full && !self.observed_head.is_empty() {
            for i in 0..self.seed_rows[gi].len() {
                self.remove_observed(self.seed_rows[gi][i], io)?;
            }
            // The values seeded to 1 are looked at with those fixed to 1
            // since, by `fix_observed_ones`.
            for i in 0..self.seed_one_rows[gi].len() {
                let r = self.seed_one_rows[gi][i];
                if self.has_observed(r) {
                    self.pending[gi].push(r | ONE_BIT);
                }
            }
        }
        for i in 0..self.pending[gi].len() {
            let entry = self.pending[gi][i];
            if entry & (TUPLE_BIT | ONE_BIT) == 0 {
                self.remove_observed(entry, io)?;
            }
        }

        if self.group_masked[gi] {
            self.sweep_masked(g, io)?;
            return self.fix_observed_ones(g, io);
        }
        let rows = self.group_rows(g);
        let visited = rows.len() as u64;
        let mut tested: u64 = 0;
        let mut result = Ok(());
        for r in rows.map(|r| r as u32) {
            let ri = r as usize;
            let x = self.links.row_value_var[ri];
            let v = io.trail.value(x);
            if v == Some(false) || self.blocked(io.rc, r) {
                continue;
            }
            let s = self.support[ri];
            if s != NONE {
                // The sweep's price covers the first position; later ones are
                // priced as a search.
                let mut looked = 0;
                let live = self.live(s as usize, io.trail, io.rc, &mut looked);
                tested += looked - 1;
                if live {
                    continue;
                }
            }
            let s = self.find_live_support(r, s, io.trail, io.rc, &mut tested);
            if s != NONE {
                self.support[ri] = s;
            } else if v.is_none() {
                let end = io.trail_end();
                self.force(io, x, false, r, DERIVED_SUPPORT, end);
                if let Err(conflict) = self.remove_observed(r, io) {
                    result = Err(conflict);
                    break;
                }
            } else {
                result = Err((self.links.row_constraint[ri], DERIVED_NO_SUPPORT));
                break;
            }
        }
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SWEEP_ALPHA * visited,
            "table_derived_sweep",
            items = visited
        );
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SUPPORT_ALPHA * tested,
            "table_derived_support_search",
            items = tested
        );
        result?;
        self.fix_observed_ones(g, io)
    }

    /// For each row of group `g` whose value indicator was fixed to 1 since
    /// the group last ran: fix to 1 an observed tuple of the row whose values
    /// are all 1, when no other tuple of the row is live. The row then
    /// implies it ([`RULE_TUPLE_FIXED`]). Another tuple of the row is still
    /// live when the normalization rows have not yet removed the other values
    /// of the scope's variables, or when one of those values has a blocked
    /// row; the row then waits for the group's next run.
    fn fix_observed_ones(
        &mut self,
        g: u32,
        io: &mut Io<'_>,
    ) -> Result<(), (ConstraintId, ConflictKind)> {
        let gi = g as usize;
        let mut walked: u64 = 0;
        let mut tested: u64 = 0;
        for i in 0..self.pending[gi].len() {
            let entry = self.pending[gi][i];
            if entry & TUPLE_BIT != 0 || entry & ONE_BIT == 0 {
                continue;
            }
            let r = entry & !ONE_BIT;
            if self.blocked(io.rc, r)
                || io.trail.value(self.links.row_value_var[r as usize]) != Some(true)
            {
                continue;
            }
            let mut node = self.observed_head[r as usize];
            let mut found = NONE;
            while node != NONE {
                let t = self.observed_tuple[node as usize];
                node = self.observed_next[node as usize];
                walked += 1;
                if io.trail.value(self.tuple_var[t as usize]).is_some() {
                    continue;
                }
                let entries = self.tuple_entry_range(t);
                walked += entries.len() as u64;
                if entries.into_iter().all(|k| {
                    let x = self.links.row_value_var
                        [self.links.entry_row[self.links.tuple_entries[k] as usize] as usize];
                    io.trail.value(x) == Some(true)
                }) {
                    found = t;
                    break;
                }
            }
            if found == NONE {
                continue;
            }
            let alone = self
                .row_entries(r)
                .filter(|&e| self.entry_tuple[e] != found)
                .all(|e| !self.live(e, io.trail, io.rc, &mut tested));
            if alone {
                let end = io.trail_end();
                self.force(
                    io,
                    self.tuple_var[found as usize],
                    true,
                    r,
                    TUPLE_FIXED,
                    end,
                );
                self.observed_ones += 1;
            } else {
                self.one_waiting.push(entry);
            }
        }
        charge_span!(
            io.ticks,
            TABLE_OBSERVED_ONE_ALPHA * walked,
            "table_observed_ones",
            items = walked
        );
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SUPPORT_ALPHA * tested,
            "table_derived_support_search",
            items = tested
        );
        Ok(())
    }

    /// The support sweep of [`run_derived`](Self::run_derived) for a binary
    /// group with bitsets: a row whose value is neither 0 nor blocked is
    /// supported when its bitset meets the other position's mask.
    fn sweep_masked(
        &mut self,
        g: u32,
        io: &mut Io<'_>,
    ) -> Result<(), (ConstraintId, ConflictKind)> {
        crate::trace_scope!("table_masked_sweep");
        self.sync_blocked(io.rc, io.ticks);
        for slot in [2 * g, 2 * g + 1] {
            self.ensure_domain(self.slot_domain[slot as usize], io.trail, io.ticks);
        }
        let rows = self.group_rows(g);
        let visited = rows.len() as u64;
        let mut tested: u64 = 0;
        let mut result = Ok(());
        for r in rows.map(|r| r as u32) {
            // At 0, or blocked: nothing to remove. A blocked value counts as
            // live in the overlay whatever its indicator.
            let removed = self.bin_removed(r);
            let blocked = self.blocked(io.rc, r);
            debug_assert_eq!(
                removed,
                io.trail.value(self.links.row_value_var[r as usize]) == Some(false) && !blocked,
                "mask of the value of C{} disagrees with the trail",
                self.links.row_constraint[r as usize].0
            );
            if removed || blocked {
                continue;
            }
            let found = self.bin_supported(r, &mut tested);
            #[cfg(debug_assertions)]
            self.check_bin_supported(r, found, io.trail, io.rc);
            if found {
                continue;
            }
            let x = self.links.row_value_var[r as usize];
            if io.trail.value(x).is_none() {
                let end = io.trail_end();
                self.force(io, x, false, r, DERIVED_SUPPORT, end);
                if let Err(conflict) = self.remove_observed(r, io) {
                    result = Err(conflict);
                    break;
                }
            } else {
                result = Err((self.links.row_constraint[r as usize], DERIVED_NO_SUPPORT));
                break;
            }
        }
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SWEEP_ALPHA * visited,
            "table_derived_sweep",
            items = visited
        );
        charge_span!(
            io.ticks,
            TABLE_MASK_TEST_ALPHA * tested,
            "table_mask_test",
            items = tested
        );
        result
    }

    /// Re-run a [`DERIVED_SUPPORT`] propagation on row `c`.
    fn replay_derived_support(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r) {
            return None;
        }
        let x = self.links.row_value_var[r as usize];
        let v = io.trail.value(x);
        if v == Some(false) {
            return None;
        }
        if self.group_masked[self.row_group[r as usize] as usize] {
            self.ensure_row_masks(r, false, io);
            let mut tested = 0;
            let found = self.bin_supported(r, &mut tested);
            #[cfg(debug_assertions)]
            self.check_bin_supported(r, found, io.trail, io.rc);
            charge_span!(
                io.ticks,
                TABLE_MASK_TEST_ALPHA * tested,
                "table_mask_test",
                items = tested
            );
            if found {
                return None;
            }
            return match v {
                None => {
                    let end = io.trail_end();
                    self.force(io, x, false, r, DERIVED_SUPPORT, end);
                    None
                }
                _ => Some((c, DERIVED_NO_SUPPORT)),
            };
        }
        let mut s = self.support[r as usize];
        let mut tested = u64::from(s == NONE);
        if s == NONE || !self.live(s as usize, io.trail, io.rc, &mut tested) {
            s = self.find_live_support(r, s, io.trail, io.rc, &mut tested);
            if s != NONE {
                self.support[r as usize] = s;
            }
        }
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SUPPORT_ALPHA * tested,
            "table_derived_support_search",
            items = tested
        );
        if s != NONE {
            return None;
        }
        match v {
            None => {
                let end = io.trail_end();
                self.force(io, x, false, r, DERIVED_SUPPORT, end);
                None
            }
            _ => Some((c, DERIVED_NO_SUPPORT)),
        }
    }

    /// Cancel the tuples of member row `c` of a group of arity 2 that the direction
    /// still charges for, as [`explain_support`](Self::explain_support) does.
    /// A tuple dead by a seed or the root closure stays. Any other has its value
    /// at the other position fixed to 0 before the cutoff through an unblocked
    /// row (else the value of `c` had a support); that row, with weight `−d`,
    /// moves the charge onto the removed value. A value fixed below the wall
    /// contributes no row, as a tuple removed there would not.
    fn explain_bin_support(
        &self,
        c: ConstraintId,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        let zero = <ActiveScalar as Scalar>::zero();
        let entries = self.row_entries(r);
        let examined = entries.len() as u64;
        charge_span!(
            reason.ticks(),
            TABLE_BIN_EXPLAIN_ALPHA * examined,
            "table_bin_explain",
            items = examined
        );
        for e in entries {
            let y = self.entry_var[e];
            let d = reason.coeff(y);
            if d <= zero {
                continue;
            }
            let trail = reason.trail();
            // Kept when removed before the cutoff; one fixed after it, or set
            // to 1 by another row, is dead by its value at the other position
            // (see `explain_cover`).
            if trail.value(y) == Some(false) && trail.position(y).is_some_and(|p| p < end as usize)
            {
                continue;
            }
            let other = self.entry_other_row[e];
            let x = self.links.row_value_var[other as usize];
            let position = trail.position(x);
            debug_assert!(
                trail.value(x) == Some(false) && position.is_some_and(|p| p < end as usize),
                "the value of tuple {} of C{} at the other position is not removed before \
                 the cutoff",
                y.0,
                c.0
            );
            let position = position?;
            if position < reason.wall() || position >= end as usize {
                continue;
            }
            reason.add_row(self.links.row_constraint[other as usize], -d, true)?;
        }
        Some(())
    }

    // ── Guided replay ────────────────────────────────────────────────────────
    //
    // A replayed fixing is not made by a running group, so it wakes the group
    // like any other event: the group's next run takes it from there.

    /// Re-run a [`REMOVE`] propagation on row `c`.
    fn replay_remove(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if io.trail.value(self.links.row_value_var[r as usize]) != Some(false) {
            return None;
        }
        if self.group_derived[self.row_group[r as usize] as usize] && !self.root_mode {
            // Only the observed tuples are on the trail.
            return self.remove_observed(r, io).err();
        }
        // The removed tuples wake the group for its sweep.
        self.enqueue_group(self.row_group[r as usize], io.queue);
        self.remove_tuples(r, io).err()
    }

    /// Re-run a [`SUPPORT`] propagation on row `c`.
    fn replay_support(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r) {
            return None;
        }
        let x = self.links.row_value_var[r as usize];
        let v = io.trail.value(x);
        if v == Some(false) {
            return None;
        }
        let mut tested: u64 = 1;
        let mut s = self.support[r as usize];
        if s == NONE
            || io
                .trail
                .value(self.tuple_var[self.entry_tuple[s as usize] as usize])
                == Some(false)
        {
            s = self.find_support(r, s, io.trail, &mut tested);
            if s != NONE {
                self.support[r as usize] = s;
            }
        }
        charge_span!(
            io.ticks,
            TABLE_SUPPORT_ALPHA * tested,
            "table_support_search",
            items = tested
        );
        if s != NONE {
            return None;
        }
        match v {
            None => {
                let end = io.trail_end();
                self.force(io, x, false, r, SUPPORT, end);
                None
            }
            _ => Some((c, NO_SUPPORT)),
        }
    }

    /// Re-run a [`TUPLE`] propagation on row `c`.
    fn replay_tuple(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r) {
            return None;
        }
        let x = self.links.row_value_var[r as usize];
        let v = io.trail.value(x);
        if v == Some(true) {
            return None;
        }
        let entries = self.row_entries(r);
        let n = entries.len() as u64;
        charge_span!(
            io.ticks,
            TABLE_REPLAY_ALPHA * n,
            "table_replay_tuple",
            items = n
        );
        let has_one = entries
            .into_iter()
            .any(|e| io.trail.value(self.tuple_var[self.entry_tuple[e] as usize]) == Some(true));
        if !has_one {
            return None;
        }
        match v {
            None => {
                let end = io.trail_end();
                self.force(io, x, true, r, TUPLE, end);
                None
            }
            _ => Some((c, ConflictKind::Overshoot)),
        }
    }

    /// Re-run a [`TUPLE_FIXED`] propagation on row `c`: its value is 1 and one
    /// tuple is left.
    fn replay_tuple_fixed(
        &mut self,
        c: ConstraintId,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        if self.blocked(io.rc, r)
            || io.trail.value(self.links.row_value_var[r as usize]) != Some(true)
        {
            return None;
        }
        let entries = self.row_entries(r);
        let n = entries.len() as u64;
        charge_span!(
            io.ticks,
            TABLE_REPLAY_ALPHA * n,
            "table_replay_tuple",
            items = n
        );
        // Above the root, a group that derives liveness leaves dead tuples
        // off the trail.
        let derived = !self.root_mode && self.group_derived[self.row_group[r as usize] as usize];
        let mut looked = 0;
        let mut left = None;
        for e in entries {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            match io.trail.value(y) {
                Some(false) => {}
                Some(true) => return None,
                None if derived && !self.live(e, io.trail, io.rc, &mut looked) => {}
                None if left.is_none() => left = Some(y),
                None => return None,
            }
        }
        charge_span!(
            io.ticks,
            TABLE_DERIVED_SUPPORT_ALPHA * looked,
            "table_derived_support_search",
            items = looked
        );
        match left {
            Some(y) => {
                let end = io.trail_end();
                self.force(io, y, true, r, TUPLE_FIXED, end);
                None
            }
            None => Some((c, ConflictKind::Undershoot)),
        }
    }

    // ── Explanations ─────────────────────────────────────────────────────────

    /// Cancel the tuples of member row `c` that the direction still charges
    /// for. Each tuple indicator with a positive coefficient `d` that the table
    /// fixed to 0 gets `−d` times the reason row of that fixing, which moves the
    /// charge onto that row's value indicator. Tuple indicators fixed by a
    /// virtual seed or below the wall are kept.
    ///
    /// Tuples are cancelled one at a time against the direction as it stands, as
    /// row-by-row resolution does: a tuple that an earlier reason row already
    /// cancelled needs no row of its own. Taking one reason row per tuple
    /// regardless would subtract a shared row once for every value it explains,
    /// and the surplus weight on its other tuples cuts the step.
    fn explain_support(
        &self,
        c: ConstraintId,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        let zero = <ActiveScalar as Scalar>::zero();
        let entries = self.row_entries(r);
        let examined = entries.len() as u64;
        charge_span!(
            reason.ticks(),
            TABLE_EXPLAIN_ALPHA * examined,
            "table_explain",
            items = examined
        );
        for e in entries {
            let y = self.tuple_var[self.entry_tuple[e] as usize];
            let d = reason.coeff(y);
            if d <= zero {
                continue;
            }
            let trail = reason.trail();
            let position = trail.position(y);
            debug_assert!(
                trail.value(y) == Some(false) && position.is_some_and(|p| p < end as usize),
                "tuple {} of C{} is not removed before the cutoff",
                y.0,
                c.0
            );
            let position = position?;
            if position < reason.wall() || position >= end as usize {
                continue;
            }
            let row = match trail.reason(y) {
                Reason::Virtual => continue,
                Reason::Propagated {
                    constraint,
                    kind: REMOVE,
                    ..
                } => constraint,
                // Kept as a false literal; see `explain_cover`.
                Reason::Propagated { .. } => continue,
            };
            reason.add_row(row, -d, true)?;
        }
        Some(())
    }

    /// Cancel the tuples of member row `c` that the direction still charges
    /// for with a weighted cover (docs/ALGORITHM.md §7.5). The candidates of
    /// a tuple removed above the wall, or dead by its values when its liveness
    /// is derived, are the rows of its values at the other positions that are
    /// 0 before the cutoff, above the wall and through an unblocked row:
    /// subtracting `w` times such a row moves `w` of the charge of each of its
    /// tuples onto its value indicator. Tuples dead by a seed or below the wall
    /// are kept, as in [`explain_support`](Self::explain_support). With
    /// [`TableExplanation::Removal`] a tuple's only candidate is its value
    /// removed first.
    ///
    /// A row that is some tuple's only candidate is chosen first, with the
    /// largest charge it must cancel. The other tuples are then walked in row
    /// order: one still charged after the rows chosen so far adds what is left
    /// to a candidate already chosen, or else to the candidate shared by the
    /// most tuples to cancel (the earliest removed on a tie). Every tuple ends
    /// at or below zero; those below zero are the cover's surplus.
    fn explain_cover(
        &mut self,
        c: ConstraintId,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        let r = self.row_of_constraint[c.0 as usize];
        debug_assert_ne!(r, NONE);
        let zero = <ActiveScalar as Scalar>::zero();
        for &row in &self.cover_rows {
            self.cover_weight[row as usize] = zero;
        }
        for &row in &self.cover_touched {
            self.cover_count[row as usize] = 0;
        }
        self.cover_rows.clear();
        self.cover_touched.clear();
        self.cover_tuples.clear();
        self.cover_candidates.clear();

        let (wall, cutoff) = (reason.wall(), end as usize);
        let earliest = self.explanation == TableExplanation::Removal;
        let entries = self.row_entries(r);
        let examined = entries.len() as u64;
        let mut looked_up: u64 = 0;
        for e in entries {
            let t = self.entry_tuple[e];
            let y = self.tuple_var[t as usize];
            let d = reason.coeff(y);
            if d <= zero {
                continue;
            }
            let trail = reason.trail();
            // The row that fixed the tuple to 0, or `NONE` when its liveness
            // is derived and it is dead by its values alone. Such a tuple may
            // be fixed after the cutoff, or set to 1 by another row (a learned
            // one) while a value of it is 0, on the way to a conflict the
            // group has not reported yet; the rows of its values cancel its
            // charge all the same.
            let removed = trail.value(y) == Some(false);
            let fixed = trail.position(y).filter(|&p| removed && p < cutoff);
            let removed_by = if let Some(position) = fixed {
                if position < wall {
                    continue;
                }
                match trail.reason(y) {
                    Reason::Virtual => continue,
                    Reason::Propagated {
                        constraint,
                        kind: REMOVE,
                        ..
                    } => self.row_of_constraint[constraint.0 as usize],
                    // A tuple fixed by another row (a learned row, or a row
                    // at the root when there is no wall) stays charged as a
                    // false literal. It is earlier on the trail than the
                    // pivot, so the analysis resolves it through that row in
                    // turn.
                    Reason::Propagated { .. } => continue,
                }
            } else {
                NONE
            };
            let first = self.cover_candidates.len();
            for slot in self.tuple_entry_range(t) {
                let other = self.links.entry_row[self.links.tuple_entries[slot] as usize];
                if other == r {
                    continue;
                }
                looked_up += 1;
                let x = self.links.row_value_var[other as usize];
                let killed = trail.value(x) == Some(false)
                    && trail.position(x).is_some_and(|p| p >= wall && p < cutoff)
                    && !self.blocked(reason.rc(), other);
                if killed {
                    self.cover_candidates.push(other);
                }
            }
            if earliest && self.cover_candidates.len() > first + 1 {
                let row = self.cover_candidates[first..]
                    .iter()
                    .copied()
                    .min_by_key(|&row| trail.position(self.links.row_value_var[row as usize]))
                    .expect("more than one candidate");
                self.cover_candidates.truncate(first);
                self.cover_candidates.push(row);
            }
            if self.cover_candidates.len() == first {
                // The row that removed the tuple is always a valid combination,
                // even when its value no longer qualifies as a candidate.
                debug_assert_ne!(removed_by, NONE, "tuple {} of C{} is live", y.0, c.0);
                if removed_by == NONE {
                    return None;
                }
                self.cover_candidates.push(removed_by);
            }
            for i in first..self.cover_candidates.len() {
                let row = self.cover_candidates[i] as usize;
                if self.cover_count[row] == 0 {
                    self.cover_touched.push(row as u32);
                }
                self.cover_count[row] += 1;
            }
            self.cover_tuples
                .push((d, self.cover_candidates.len() as u32));
        }

        // Rows that are some tuple's only candidate.
        let mut start = 0;
        for i in 0..self.cover_tuples.len() {
            let (d, stop) = self.cover_tuples[i];
            if stop - start == 1 {
                let row = self.cover_candidates[start as usize];
                let w = &mut self.cover_weight[row as usize];
                if w.is_zero() {
                    self.cover_rows.push(row);
                }
                if d > *w {
                    *w = d;
                }
            }
            start = stop;
        }

        // The rest, against the cover so far.
        let trail = reason.trail();
        let mut start = 0;
        for i in 0..self.cover_tuples.len() {
            let (d, stop) = self.cover_tuples[i];
            let candidates = start as usize..stop as usize;
            start = stop;
            if candidates.len() == 1 {
                continue;
            }
            let mut left = d;
            for &row in &self.cover_candidates[candidates.clone()] {
                left = left.checked_sub(self.cover_weight[row as usize])?;
            }
            if left <= zero {
                continue;
            }
            let chosen = self.cover_candidates[candidates.clone()]
                .iter()
                .copied()
                .find(|&row| !self.cover_weight[row as usize].is_zero());
            let row = chosen.unwrap_or_else(|| {
                let removal = |row: u32| trail.position(self.links.row_value_var[row as usize]);
                self.cover_candidates[candidates]
                    .iter()
                    .copied()
                    .min_by_key(|&row| {
                        (
                            std::cmp::Reverse(self.cover_count[row as usize]),
                            removal(row),
                        )
                    })
                    .expect("a tuple to cancel has a candidate")
            });
            let w = &mut self.cover_weight[row as usize];
            if w.is_zero() {
                self.cover_rows.push(row);
            }
            *w = w.checked_add(left)?;
        }

        charge_span!(
            reason.ticks(),
            TABLE_EXPLAIN_ALPHA * examined,
            "table_explain",
            items = examined
        );
        charge_span!(
            reason.ticks(),
            TABLE_COVER_ALPHA * looked_up,
            "table_cover",
            items = looked_up
        );
        for i in 0..self.cover_rows.len() {
            let row = self.cover_rows[i];
            let w = self.cover_weight[row as usize];
            reason.add_row(self.links.row_constraint[row as usize], -w, true)?;
        }
        Some(())
    }
}

// ── DAC ──────────────────────────────────────────────────────────────────────

impl TableGroups {
    /// The cost a value indicator can give up: its `rc1`, or nothing when the
    /// root closure fixed it.
    fn dac_value_cost(steps: &DualSteps<'_>, x: VarId) -> ActiveScalar {
        if steps.crisp(x).is_some() {
            <ActiveScalar as Scalar>::zero()
        } else {
            steps.rc().rc1(x)
        }
    }

    /// The normalization row `Σ_a x_{v,a} = 1` of the variable at position `k`
    /// of group `g`: an equality with right-hand side 1 and unit coefficients
    /// over every value indicator of the position (and possibly values with no
    /// member row).
    fn normalization_row(&self, steps: &DualSteps<'_>, g: u32, k: u32) -> Option<ConstraintId> {
        let rows = self.group_row_start[g as usize] as usize
            ..self.group_row_start[g as usize + 1] as usize;
        let mut position_rows = rows.filter(|&r| self.row_position[r] == k);
        let first = position_rows.next()?;
        let values = 1 + position_rows.count();
        let matrix = steps.matrix();
        let in_position = |j: VarId| {
            let idx = j.0 as usize;
            idx + 1 < self.value_row_start.len()
                && self.value_rows
                    [self.value_row_start[idx] as usize..self.value_row_start[idx + 1] as usize]
                    .iter()
                    .any(|&r| self.row_group[r as usize] == g && self.row_position[r as usize] == k)
        };
        steps
            .var_index()
            .constraints_of(self.links.row_value_var[first])
            .find(|&c| {
                matrix.is_equality(c)
                    && matrix.rhs(c) == 1
                    && !self.is_owned(c)
                    && matrix.row(c).all(|(_, a)| a == 1)
                    && matrix.row(c).filter(|&(j, _)| in_position(j)).count() == values
            })
    }

    /// Move the `rc0` of the value indicators at position `k` of group `g` onto
    /// the `rc1` of the other values: `−q` on the normalization row, with `q`
    /// the largest such `rc0`. This loses no bound (every value with `rc0 > 0`
    /// gives it up in full, and at most one value is 1), and it lets the table
    /// extend those costs.
    fn move_zero_costs(&self, steps: &mut DualSteps<'_>, g: u32, k: u32) {
        let rows = self.group_row_start[g as usize] as usize
            ..self.group_row_start[g as usize + 1] as usize;
        let zero = <ActiveScalar as Scalar>::zero();
        let mut q = zero;
        for r in rows.filter(|&r| self.row_position[r] == k) {
            let x = self.links.row_value_var[r];
            if steps.crisp(x).is_none() {
                q = q.max(steps.rc().rc0(x));
            }
        }
        if q <= zero {
            return;
        }
        let Some(c) = self.normalization_row(steps, g, k) else {
            return;
        };
        // Values without a member row are on the row too.
        for (j, _) in steps.matrix().row(c) {
            if steps.crisp(j).is_none() {
                q = q.max(steps.rc().rc0(j));
            }
        }
        steps.step(c, -q);
    }

    /// One pass of directional arc consistency (DAC) over group `g`. Its cost
    /// is moved onto the value indicators of the target position `τ`: for each
    /// value `a`, the least cost of a tuple with `t_τ = a`, counting its
    /// indicator's cost and the `rc1` of its other value indicators. Each other
    /// position in turn extends from its value indicators into the tuples just
    /// what they need to reach that least cost, given what the later positions
    /// can still supply; then the cost is projected onto `x_{τ,a}`. The unary
    /// projection into the bound is left to the rows' F∅IC.
    ///
    /// Returns `None` when a step is refused or the arithmetic does not fit;
    /// the steps already applied leave the bound where it was.
    fn dac_group(&mut self, steps: &mut DualSteps<'_>, g: u32) -> Option<()> {
        let zero = <ActiveScalar as Scalar>::zero();
        let gi = g as usize;
        let target = self.group_target[gi];
        let rows = self.group_row_start[gi] as usize..self.group_row_start[gi + 1] as usize;
        let tuples = self.group_tuple_start[gi] as usize..self.group_tuple_start[gi + 1] as usize;
        let Some(first_tuple) = tuples.clone().next() else {
            return Some(());
        };
        let arity = self.tuple_entry_range(first_tuple as u32).len() as u32;
        let entries = (tuples.len() as u64) * arity as u64;
        charge_span!(
            steps.ticks(),
            TABLE_DAC_ALPHA * entries,
            "table_dac",
            items = entries
        );

        for k in (0..arity).filter(|&k| k != target) {
            self.move_zero_costs(steps, g, k);
        }

        let live = |steps: &DualSteps<'_>, t: usize| steps.crisp(self.tuple_var[t]) != Some(false);
        for r in rows.clone() {
            self.dac_project[r] = None;
        }
        for t in tuples.clone() {
            if !live(steps, t) {
                continue;
            }
            let y = self.tuple_var[t];
            let cost = if steps.crisp(y).is_some() {
                zero
            } else {
                -steps.rc().rc_signed(y)
            };
            let mut rest = zero;
            let slots = self.tuple_entry_range(t as u32);
            for (k, slot) in slots.clone().enumerate() {
                if k as u32 == target {
                    continue;
                }
                let r = self.links.entry_row[self.links.tuple_entries[slot] as usize];
                let x = self.links.row_value_var[r as usize];
                rest = rest.checked_add_narrow(Self::dac_value_cost(steps, x))?;
            }
            self.dac_tuple_cost[t] = cost;
            self.dac_rest[t] = rest;
            let r = self.links.entry_row
                [self.links.tuple_entries[slots.start + target as usize] as usize]
                as usize;
            let total = cost.checked_add_narrow(rest)?;
            self.dac_project[r] = Some(self.dac_project[r].map_or(total, |p| p.min(total)));
        }
        let mut any = false;
        for r in rows.clone() {
            if self.row_position[r] == target {
                let p = self.dac_project[r].unwrap_or(zero).max(zero);
                self.dac_project[r] = Some(p);
                any |= p > zero;
            }
        }
        if !any {
            return Some(());
        }

        // Extend, one position at a time. Invariant, for every live tuple:
        // cost + (rc1 of this position's value) + rest ≥ project.
        for k in (0..arity).filter(|&k| k != target) {
            for t in tuples.clone() {
                if !live(steps, t) {
                    continue;
                }
                let slot = self.links.tuple_entry_start[t] as usize + k as usize;
                let x = self.links.row_value_var
                    [self.links.entry_row[self.links.tuple_entries[slot] as usize] as usize];
                self.dac_rest[t] =
                    self.dac_rest[t].checked_add_narrow(-Self::dac_value_cost(steps, x))?;
            }
            for r in rows.clone().filter(|&r| self.row_position[r] == k) {
                let mut need = zero;
                for e in self.row_entries(r as u32) {
                    let t = self.entry_tuple[e] as usize;
                    if !live(steps, t) {
                        continue;
                    }
                    let slot = self.links.tuple_entry_start[t] as usize + target as usize;
                    let project = self.dac_project
                        [self.links.entry_row[self.links.tuple_entries[slot] as usize] as usize]
                        .expect("target rows are priced");
                    let gap = project
                        .checked_add_narrow(-self.dac_tuple_cost[t])?
                        .checked_add_narrow(-self.dac_rest[t])?;
                    need = need.max(gap);
                }
                let extend = need.min(Self::dac_value_cost(steps, self.links.row_value_var[r]));
                if extend <= zero {
                    continue;
                }
                if !steps.step(self.links.row_constraint[r], -extend) {
                    return None;
                }
                for e in self.row_entries(r as u32) {
                    let t = self.entry_tuple[e] as usize;
                    self.dac_tuple_cost[t] = self.dac_tuple_cost[t].checked_add_narrow(extend)?;
                }
            }
        }

        for r in rows.filter(|&r| self.row_position[r] == target) {
            let project = self.dac_project[r].expect("target rows are priced");
            if project > zero && !steps.step(self.links.row_constraint[r], project) {
                return None;
            }
        }
        Some(())
    }
}

impl PropagatorKind for TableGroups {
    fn owned_rows(&self) -> &[bool] {
        TableGroups::owned_rows(self)
    }

    /// One instance per group.
    fn num_props(&self) -> usize {
        self.num_groups()
    }

    fn set_first_prop(&mut self, first: u32) {
        self.first_prop = first;
    }

    fn row_learned(&mut self, _c: ConstraintId, terms: &[(VarId, i64)], ticks: &mut TickCounter) {
        self.observe_learned(terms, ticks);
    }

    fn report(&self, stats: &mut VacStats) {
        stats.table_observed_tuples += self.observed_count;
        stats.table_observed_fixed += self.observed_fixed;
        stats.table_observed_ones += self.observed_ones;
    }

    fn register(&self, reg: &mut Registry) {
        TableGroups::register(self, reg)
    }

    fn notify(&mut self, j: VarId, value: bool, watches: &[Watch], queue: &mut PropQueue) {
        TableGroups::notify(self, j, value, watches, queue)
    }

    fn begin_root(&mut self, all: bool, queue: &mut PropQueue) {
        TableGroups::begin_root(self, all, queue)
    }

    fn rebuild_base(
        &mut self,
        root_trail: &Trail,
        seeds: &[i8],
        _rc: &ReducedCosts,
        ticks: &mut TickCounter,
    ) {
        TableGroups::rebuild_base(self, root_trail, seeds, ticks)
    }

    fn patch_base(
        &mut self,
        changes: &[(VarId, i8)],
        root_trail: &Trail,
        seeds: &[i8],
        ticks: &mut TickCounter,
    ) {
        TableGroups::patch_base(self, changes, root_trail, seeds, ticks)
    }

    fn relist_base(&mut self, root_trail: &Trail, seeds: &[i8], ticks: &mut TickCounter) {
        TableGroups::relist_base(self, root_trail, seeds, ticks)
    }

    fn begin_pass(
        &mut self,
        _problem: &Problem<'_>,
        trail: &Trail,
        _le_allowance: &[i64],
        ticks: &mut TickCounter,
        queue: &mut PropQueue,
    ) {
        TableGroups::begin_pass(self, trail, ticks, queue)
    }

    /// One run of a group reaches its fixpoint.
    fn idempotent(&self, _p: PropId) -> bool {
        true
    }

    fn propagate(&mut self, p: PropId, io: &mut Io<'_>) -> Option<(ConstraintId, ConflictKind)> {
        TableGroups::propagate(self, p, io)
    }

    fn check_root_closure(&self, matrix: &ConstraintMatrix, trail: &Trail, rc: &ReducedCosts) {
        TableGroups::check_root_closure(self, matrix, trail, rc)
    }

    fn replay(
        &mut self,
        c: ConstraintId,
        rule: u8,
        _data: u32,
        io: &mut Io<'_>,
    ) -> Option<(ConstraintId, ConflictKind)> {
        // A group that derives liveness tests a tuple through its values, so
        // it first fixes to 1 the values of its tuples at 1. Until it has run
        // for those fixed since its last run (or seeded to 1, at the start of
        // a pass), a tuple at 1 whose value another group removed reads as
        // dead, and a replayed rule would act on a trail that is already in
        // conflict without reporting it. The group is queued; its run finds
        // the conflict.
        let r = self
            .row_of_constraint
            .get(c.0 as usize)
            .copied()
            .unwrap_or(NONE);
        if r != NONE && !self.root_mode {
            let g = self.row_group[r as usize] as usize;
            if self.group_derived[g]
                && (self.pass_start.contains(g) && !self.one_tuples[g].is_empty()
                    || self.pending_valid.contains(g) && self.pending_ones[g] > 0)
            {
                return None;
            }
        }
        match rule {
            RULE_REMOVE => self.replay_remove(c, io),
            RULE_SUPPORT => self.replay_support(c, io),
            RULE_TUPLE => self.replay_tuple(c, io),
            RULE_DERIVED_SUPPORT => self.replay_derived_support(c, io),
            _ => self.replay_tuple_fixed(c, io),
        }
    }

    /// DAC, one pass over the groups in increasing order of their target
    /// variable, so each group moves its cost toward a later variable.
    fn dac(&mut self, steps: &mut DualSteps<'_>) {
        crate::trace_scope!("table_dac");
        for i in 0..self.dac_order.len() {
            if steps.ticks().budget_exceeded() {
                return;
            }
            let g = self.dac_order[i];
            let _ = self.dac_group(steps, g);
        }
    }

    /// The row, weighted to cancel the pivot, then the rows that removed its
    /// tuples ([`explain_support`](TableGroups::explain_support),
    /// [`explain_bin_support`](TableGroups::explain_bin_support),
    /// [`explain_cover`](TableGroups::explain_cover)).
    /// A value removed for lack of support: its row alone does not imply it.
    fn explained(&self, rule: u8) -> bool {
        rule == RULE_SUPPORT || rule == RULE_DERIVED_SUPPORT
    }

    /// Above the root, a group that derives liveness removes a value whose
    /// tuples are all 0 through another of their values, on the trail or
    /// implicitly: its row alone then implies the removal.
    fn implied_by_row(&self, rule: u8) -> bool {
        rule == RULE_DERIVED_SUPPORT
    }

    /// A group leaves to the normalization rows what follows from them: two
    /// tuples at 1 in one row put two values of a variable at 1, a conflict
    /// the normalization row finds; and with derived liveness, the values of
    /// the only tuple left in a row.
    fn closed_with_outside_rows(&self) -> bool {
        true
    }

    /// The rows of the groups a blocked row leaves open
    /// ([`TableGroups::groups_open_under_blocking`]).
    #[cfg(debug_assertions)]
    fn rows_open_under_blocking(
        &self,
        matrix: &ConstraintMatrix,
        rc: &ReducedCosts,
        out: &mut Vec<ConstraintId>,
    ) {
        let open = self.groups_open_under_blocking(matrix, rc);
        for g in (0..self.num_groups() as u32).filter(|&g| open[g as usize]) {
            out.extend(self.group_rows(g).map(|r| self.links.row_constraint[r]));
        }
    }

    /// The explanation sums value rows, equalities; a value row of a value
    /// that is 0 is tight whatever its tuples, so the explanation's slack is
    /// on the unassigned tuples of the pivot's row alone.
    fn explains_against_resolvent(&self) -> bool {
        true
    }

    /// The tuples of the groups that derive liveness, through the row of each
    /// of their values: above the root such a group leaves its dead tuples
    /// off the trail.
    fn implicit_zeros(&self) -> Option<Arc<dyn ImplicitZeros>> {
        // Without such a group, analysis has no lookup to make.
        self.group_derived
            .iter()
            .any(|&d| d)
            .then(|| self.links.clone() as Arc<dyn ImplicitZeros>)
    }

    fn explain(
        &mut self,
        c: ConstraintId,
        rule: u8,
        _data: u32,
        pivot: Option<(VarId, ActiveScalar)>,
        end: u32,
        reason: &mut ReasonRows<'_>,
    ) -> Option<()> {
        debug_assert!(rule == RULE_SUPPORT || rule == RULE_DERIVED_SUPPORT);
        if let Some((_, c_j)) = pivot {
            // The value indicator has coefficient −1 in its row, so the row's
            // weight is c_j.
            reason.add_row(c, c_j, false)?;
        }
        let r = self.row_of_constraint[c.0 as usize];
        let arity = self.group_arity(self.row_group[r as usize]);
        match (rule, self.explanation) {
            (RULE_DERIVED_SUPPORT, _) if arity == 2 => self.explain_bin_support(c, end, reason),
            (RULE_SUPPORT, TableExplanation::Removal) => self.explain_support(c, end, reason),
            _ => self.explain_cover(c, end, reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModelBuilder;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    /// Two binary cost functions over (X, Y) and (Y, Z) with |X| = 3,
    /// |Y| = 70 (a mask of two words, shared by both) and |Z| = 4, each with a
    /// random subset of the tuples. Returns the model, the groups and the
    /// tuple indicators.
    fn two_tables(rng: &mut Rng) -> (crate::model::Model, Vec<Vec<Vec<ConstraintId>>>, Vec<VarId>) {
        let sizes = [3usize, 70, 4];
        let mut b = ModelBuilder::new();
        let values: Vec<Vec<VarId>> = sizes
            .iter()
            .map(|&d| (0..d).map(|_| b.add_variable(0)).collect())
            .collect();
        let mut groups = Vec::new();
        let mut tuples = Vec::new();
        for (p, q) in [(0usize, 1usize), (1, 2)] {
            let mut by_first = vec![Vec::new(); sizes[p]];
            let mut by_second = vec![Vec::new(); sizes[q]];
            for row in by_first.iter_mut() {
                for col in by_second.iter_mut() {
                    if rng.chance(30) {
                        let y = b.add_variable(1);
                        tuples.push(y);
                        row.push((y, 1));
                        col.push((y, 1));
                    }
                }
            }
            let mut positions = Vec::new();
            for (k, lists) in [(p, by_first), (q, by_second)] {
                let mut rows = Vec::new();
                for (a, mut terms) in lists.into_iter().enumerate() {
                    // A value with no tuple has no member row.
                    if terms.is_empty() {
                        continue;
                    }
                    terms.push((values[k][a], -1));
                    rows.push(b.add_constraint(&terms, 0, true).expect("valid row"));
                }
                positions.push(rows);
            }
            groups.push(positions);
        }
        (b.build(), groups, tuples)
    }

    /// The bitset support test and the mask of removed values agree with the
    /// tuple-by-tuple test when member rows are blocked: a value removed
    /// through a blocked row counts as live, in its own position and as the
    /// other end of a tuple. They also agree when another row fixes a tuple
    /// indicator to 0 in a pass, and again in the next pass, without it.
    #[test]
    fn bitset_supports_count_blocked_rows_values_as_live() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut ticks = TickCounter::unlimited();
        // Rows a block kept supported, and rows unsupported despite blocks.
        let (mut rescued, mut unsupported) = (0u32, 0u32);
        for _ in 0..20 {
            let (model, groups, tuples) = two_tables(&mut rng);
            let nv = model.num_vars;
            let mut s = TableGroups::build(
                &model.matrix,
                nv,
                &groups,
                TableOptions::default(),
                &mut ticks,
            );
            assert!(s.group_masked.iter().all(|&m| m));
            let members: Vec<ConstraintId> = groups.iter().flatten().flatten().copied().collect();

            for _ in 0..50 {
                // Base: no root fixing, a few tuples seeded to 0.
                let mut seeds = vec![0i8; nv];
                let mut trail = Trail::new(nv);
                for &y in &tuples {
                    if rng.chance(10) {
                        seeds[y.0 as usize] = SEED_ZERO;
                        trail.push_virtual(y, false);
                    }
                }
                let root = Trail::new(nv);
                s.rebuild_base(&root, &seeds, &mut ticks);

                // Pass: values removed before the masks are built.
                let mut later = Vec::new();
                for r in 0..s.num_rows() {
                    let x = s.links.row_value_var[r];
                    if trail.value(x).is_none() && rng.chance(50) {
                        if rng.chance(80) {
                            trail.push_virtual(x, false);
                        } else {
                            later.push(x);
                        }
                    }
                }
                // Blocked rows, some listed twice and some unblocked again.
                let mut rc = ReducedCosts::new(&model.obj, model.num_constraints);
                for &c in &members {
                    if rng.chance(15) {
                        rc.set_blocked_constraint(c, true);
                        if rng.chance(20) {
                            rc.set_blocked_constraint(c, false);
                            if rng.chance(50) {
                                rc.set_blocked_constraint(c, true);
                            }
                        }
                    }
                }
                let unblocked = ReducedCosts::new(&model.obj, model.num_constraints);

                s.reset_events();
                let mut check = |s: &mut TableGroups, trail: &Trail| {
                    s.sync_blocked(&rc, &mut ticks);
                    for slot in 0..2 * s.num_groups() {
                        s.ensure_domain(s.slot_domain[slot], trail, &mut ticks);
                    }
                    for r in 0..s.num_rows() as u32 {
                        let x = s.links.row_value_var[r as usize];
                        let blocked = s.blocked(&rc, r);
                        assert_eq!(s.bin_removed(r), trail.value(x) == Some(false) && !blocked);
                        let expected = s.find_live_support(r, NONE, trail, &rc, &mut 0) != NONE;
                        assert_eq!(s.bin_supported(r, &mut 0), expected);
                        let without =
                            s.find_live_support(r, NONE, trail, &unblocked, &mut 0) != NONE;
                        rescued += u32::from(expected && !without);
                        unsupported += u32::from(!expected);
                    }
                };
                check(&mut s, &trail);
                // Values removed once the masks are valid clear their bits.
                for x in later {
                    trail.push_virtual(x, false);
                    s.clear_value_bit(x);
                }
                check(&mut s, &trail);
                // Tuples another row fixes to 0 in the pass clear their bits.
                for &y in &tuples {
                    if trail.value(y).is_none() && rng.chance(20) {
                        trail.push_virtual(y, false);
                        s.notify(y, false, &[], &mut PropQueue::new(0, 1));
                    }
                }
                check(&mut s, &trail);
                // The next pass starts from the base again.
                s.reset_events();
                let mut base = Trail::new(nv);
                for &y in &tuples {
                    if seeds[y.0 as usize] == SEED_ZERO {
                        base.push_virtual(y, false);
                    }
                }
                check(&mut s, &base);
            }
        }
        assert!(rescued > 100, "only {rescued} rows kept by a blocked row");
        assert!(unsupported > 100, "only {unsupported} rows without support");
    }
}
