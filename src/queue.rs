//! The propagation queue: one FIFO per priority level.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::stamp::StampSet;

/// Hashes an instance index by one multiplication: the keys are dense
/// integers, and the map is read only for instances `has_stale` flags.
#[derive(Default)]
struct IndexHasher(u64);

impl Hasher for IndexHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("only u32 keys are hashed")
    }
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type StaleCounts = HashMap<u32, u32, BuildHasherDefault<IndexHasher>>;

/// A propagator instance: one filtering algorithm on one constraint. PropIds
/// are laid out afresh at every solve and never stored across one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PropId(pub u32);

/// The number of priority levels a queue can have.
pub const MAX_LEVELS: usize = 64;

/// One FIFO. The pending occurrences live in a reusable `Vec` consumed by a
/// monotonically advancing `head` cursor, so the backing capacity is kept
/// across the clear-fill-drain cycle of each pass.
#[derive(Default)]
struct Level {
    fifo: Vec<PropId>,
    head: usize,
}

/// Propagation queue with deduplication and priority levels.
///
/// Each instance is enqueued at a level its family chooses; `dequeue` takes
/// from the lowest non-empty level, found from a bitmask rather than by
/// scanning, and FIFO within it. So an instance enqueued at a cheaper level
/// runs before everything pending at a dearer one, and a dearer level runs
/// only once every cheaper one has reached its fixpoint. An instance must
/// always be enqueued at the same level.
pub struct PropQueue {
    levels: Vec<Level>,
    /// Bit `l` is set iff `levels[l]` may hold an entry.
    nonempty: u64,
    /// Queue membership. A generation-stamped set rather than a flag is what
    /// makes `clear` O(1); the array is the same byte per instance the flag
    /// was.
    member: StampSet<u8>,
    /// The stale occurrence count of each instance that has more than one.
    /// Few instances have one at a time, so a map holds them rather than
    /// four bytes per instance; it is read only where `multi_stale` says the
    /// count is above one, and emptied by [`clear`](Self::clear).
    stale: StaleCounts,
    /// One bit per instance, set while its stale count is nonzero: read at
    /// every pop.
    has_stale: Vec<u64>,
    /// One bit per instance, set while its stale count is above one. A count
    /// of one, by far the most common, is the `has_stale` bit alone: going
    /// through the map for it cost 2.7 % of the cycles on a WCSP model that
    /// cancels instances at every pass.
    multi_stale: Vec<u64>,
    /// The instances whose `has_stale` bit was set this generation, so that
    /// `clear` resets only theirs.
    stale_touched: Vec<u32>,
    queued: usize,
    /// The idempotent instance being run, or `NO_RUN`.
    running: u32,
    /// The first learned row (§9.5): rows from here on run their `≥` side at
    /// the learned-row level. `u32::MAX` when there is none.
    first_learned_row: u32,
    /// Whether learned rows run after the model's rows and the groups.
    learned_last: bool,
    /// A learned row that runs first all the same, or `u32::MAX`.
    promoted: u32,
}

const NO_RUN: u32 = u32::MAX;

#[cfg(feature = "mem-profile")]
impl PropQueue {
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.levels)
            + self
                .levels
                .iter()
                .map(|l| vec_bytes(&l.fifo))
                .sum::<usize>()
            + self.member.heap_bytes()
            + self.stale.capacity() * (std::mem::size_of::<(u32, u32)>() + 1)
            + vec_bytes(&self.has_stale)
            + vec_bytes(&self.multi_stale)
            + vec_bytes(&self.stale_touched)
    }
}

impl PropQueue {
    /// A queue over instances `0..num_props` with `num_levels` levels.
    pub fn new(num_props: usize, num_levels: usize) -> Self {
        assert!(
            (1..=MAX_LEVELS).contains(&num_levels),
            "a propagation queue has 1 to {MAX_LEVELS} levels"
        );
        Self {
            levels: (0..num_levels).map(|_| Level::default()).collect(),
            nonempty: 0,
            member: StampSet::new(num_props),
            stale: StaleCounts::default(),
            has_stale: vec![0; num_props.div_ceil(64)],
            multi_stale: vec![0; num_props.div_ceil(64)],
            stale_touched: Vec::new(),
            queued: 0,
            running: NO_RUN,
            first_learned_row: u32::MAX,
            learned_last: false,
            promoted: u32::MAX,
        }
    }

    /// Whether `index` has a stale count, without a bounds check: `dequeue`
    /// tests it at every pop.
    #[inline]
    fn has_stale(&self, index: usize) -> bool {
        debug_assert!(index < 64 * self.has_stale.len());
        // SAFETY: `index` names an instance, which is below `num_props`: it was
        // inserted into `member`, whose bounds-checked array has `num_props`
        // entries, before any occurrence of it entered a FIFO. `has_stale`
        // holds `num_props.div_ceil(64)` words and is never resized.
        let word = unsafe { *self.has_stale.get_unchecked(index >> 6) };
        word >> (index & 63) & 1 != 0
    }

    /// Enqueue `p` at `level`. No-op if already in the queue.
    #[inline]
    pub fn enqueue(&mut self, p: PropId, level: usize) {
        if self.member.insert(p.0 as usize) {
            self.queued += 1;
            self.levels[level].fifo.push(p);
            self.nonempty |= 1 << level;
        }
    }

    /// Whether `p` is in the queue.
    #[inline]
    pub fn contains(&self, p: PropId) -> bool {
        self.member.contains(p.0 as usize)
    }

    /// Remove a scheduled instance in O(1). Its occurrence is left in its FIFO
    /// and counted as stale. Re-enqueues append after every stale occurrence,
    /// so dequeue can skip the stale count before accepting the newest
    /// occurrence without storing a generation in every queue entry.
    pub fn cancel(&mut self, p: PropId) {
        let index = p.0 as usize;
        if self.member.contains(index) {
            self.member.remove(index);
            let (word, bit) = (index >> 6, 1u64 << (index & 63));
            if !self.has_stale(index) {
                self.has_stale[word] |= bit;
                self.stale_touched.push(index as u32);
            } else if self.multi_stale[word] & bit == 0 {
                self.multi_stale[word] |= bit;
                self.stale.insert(index as u32, 2);
            } else {
                let count = self.stale.get_mut(&(index as u32)).expect("counted");
                *count = count
                    .checked_add(1)
                    .expect("propagation queue stale count overflow");
            }
            self.queued -= 1;
        }
    }

    /// Dequeue the next instance of the lowest non-empty level, or `None` if
    /// the queue is empty. Clears its membership so it can be re-enqueued.
    ///
    /// Inlined at its call site: it runs once per propagator call, and as an
    /// out-of-line call its prologue and spills cost more than the pop.
    #[inline(always)]
    pub fn dequeue(&mut self) -> Option<PropId> {
        while self.nonempty != 0 {
            let l = self.nonempty.trailing_zeros() as usize;
            if let Some(p) = self.pop_level(l) {
                return Some(p);
            }
            let level = &mut self.levels[l];
            level.fifo.clear();
            level.head = 0;
            self.nonempty &= !(1 << l);
        }
        None
    }

    /// The next live occurrence of level `l`, skipping stale ones.
    #[inline(always)]
    fn pop_level(&mut self, l: usize) -> Option<PropId> {
        while self.levels[l].head < self.levels[l].fifo.len() {
            let p = self.levels[l].fifo[self.levels[l].head];
            self.levels[l].head += 1;
            let index = p.0 as usize;
            if self.has_stale(index) {
                self.skip_stale(index);
                continue;
            }
            debug_assert!(self.member.contains(index));
            self.member.remove(index);
            self.queued -= 1;
            return Some(p);
        }
        None
    }

    /// Like [`dequeue`](Self::dequeue), but take a uniformly random pending
    /// occurrence of the lowest non-empty level rather than its oldest. A
    /// stale occurrence drawn is retired and the draw repeated; an instance
    /// with a stale count has that many more occurrences than it is live, so
    /// which of them is retired does not matter. Returns the instance and the
    /// number of draws.
    pub fn dequeue_random(&mut self, rng: &mut QueueRng) -> (Option<PropId>, usize) {
        let mut draws = 0;
        while self.nonempty != 0 {
            let l = self.nonempty.trailing_zeros() as usize;
            while self.levels[l].head < self.levels[l].fifo.len() {
                let level = &mut self.levels[l];
                let i = level.head + rng.below(level.fifo.len() - level.head);
                level.fifo.swap(level.head, i);
                let p = level.fifo[level.head];
                level.head += 1;
                draws += 1;
                let index = p.0 as usize;
                if self.has_stale(index) {
                    self.skip_stale(index);
                    continue;
                }
                debug_assert!(self.member.contains(index));
                self.member.remove(index);
                self.queued -= 1;
                return (Some(p), draws);
            }
            let level = &mut self.levels[l];
            level.fifo.clear();
            level.head = 0;
            self.nonempty &= !(1 << l);
        }
        (None, draws)
    }

    /// Retire one stale occurrence of `index`. Out of line: few pops meet one.
    #[cold]
    #[inline(never)]
    fn skip_stale(&mut self, index: usize) {
        let (word, bit) = (index >> 6, 1u64 << (index & 63));
        if self.multi_stale[word] & bit == 0 {
            self.has_stale[word] &= !bit;
            return;
        }
        let key = index as u32;
        let count = self.stale.get_mut(&key).expect("counted");
        *count -= 1;
        if *count == 1 {
            self.stale.remove(&key);
            self.multi_stale[word] &= !bit;
        }
    }

    /// Start running idempotent instance `p`, which has just been dequeued:
    /// until [`end_run`](Self::end_run), enqueuing it is a no-op, since its
    /// own inferences create no work for it. Its family asks
    /// [`is_running`](Self::is_running) to drop the events it would store for
    /// it too.
    ///
    /// Membership is what `enqueue` tests, so marking `p` a member costs the
    /// suppression nothing on the enqueue path; `queued` is not counted.
    #[inline]
    pub fn begin_run(&mut self, p: PropId) {
        debug_assert_eq!(self.running, NO_RUN, "one instance runs at a time");
        let fresh = self.member.insert(p.0 as usize);
        debug_assert!(fresh, "a running instance is not in the queue");
        self.running = p.0;
    }

    /// Stop running `p`: it can be enqueued again.
    #[inline]
    pub fn end_run(&mut self, p: PropId) {
        debug_assert_eq!(self.running, p.0);
        self.member.remove(p.0 as usize);
        self.running = NO_RUN;
    }

    /// Whether `p` is the idempotent instance being run.
    #[inline]
    pub fn is_running(&self, p: PropId) -> bool {
        self.running == p.0
    }

    pub fn is_empty(&self) -> bool {
        self.queued == 0
    }

    /// The number of instances in the queue.
    pub fn len(&self) -> usize {
        self.queued
    }

    /// Rows from `c` on are learned rows.
    pub fn set_first_learned_row(&mut self, c: u32) {
        self.first_learned_row = c;
    }

    /// The first learned row, or `u32::MAX`.
    #[inline]
    pub fn first_learned_row(&self) -> u32 {
        self.first_learned_row
    }

    /// Run learned rows after the model's rows and the groups, except the
    /// row `promoted` (`u32::MAX` for none).
    pub fn set_learned_last(&mut self, last: bool, promoted: u32) {
        self.learned_last = last;
        self.promoted = promoted;
    }

    /// Whether learned row `c` runs after the model's rows.
    #[inline]
    pub fn learned_late(&self, c: u32) -> bool {
        self.learned_last && c != self.promoted
    }

    /// Shuffle the pending occurrences of every level, each within its level,
    /// and return how many were shuffled. Levels keep their order: only the
    /// FIFO order inside a level changes.
    ///
    /// A cancelled instance re-enqueued at the same level then may have its
    /// live occurrence ahead of a stale one. `dequeue` still runs it once: it
    /// skips as many occurrences as the stale count says and accepts the
    /// next, which is the same instance at a different position.
    pub fn shuffle(&mut self, rng: &mut QueueRng) -> usize {
        let mut n = 0;
        for level in &mut self.levels {
            let pending = &mut level.fifo[level.head..];
            rng.shuffle(pending);
            n += pending.len();
        }
        n
    }

    /// Drain the queue and reset all flags, in O(1) per level.
    ///
    /// Retiring the generation invalidates every stamp at once, so nothing
    /// per instance is touched; the stale counts are as many as there are
    /// instances with one. Only the stamps' wrap needs the array zeroed, and
    /// it arrives once per 255 clears: an amortised 1/255 of a byte per
    /// instance per clear, far below what any cost constant could express,
    /// which is why this carries no charge point (`docs/TICKS.md`, "Charge for
    /// work actually performed").
    pub fn clear(&mut self) {
        for level in &mut self.levels {
            level.fifo.clear();
            level.head = 0;
        }
        self.nonempty = 0;
        self.queued = 0;
        debug_assert_eq!(self.running, NO_RUN, "cleared while an instance runs");
        for &i in &self.stale_touched {
            self.has_stale[i as usize >> 6] = 0;
            self.multi_stale[i as usize >> 6] = 0;
        }
        self.stale_touched.clear();
        if !self.stale.is_empty() {
            self.stale.clear();
        }
        self.member.clear();
    }
}

/// One pass in this many takes the order that is not leading
/// (`--queue-adaptive`).
const ORDER_EXPLORE: usize = 8;
/// Weight of a pass's rate in its order's moving average.
const ORDER_DECAY: f64 = 0.25;

/// Greedy choice, pass by pass, between the default queue order and a varied
/// one (`--queue-adaptive`, docs/BOUND_QUALITY.md §8.5). Each order is scored by a
/// moving average of the bound a pass gained per tick under it, counted from
/// the start of the pass to the start of the next, so it includes the
/// pass's analysis and step. A pass that finds no conflict is not credited:
/// whether there is a conflict does not depend on the order, only which one
/// is found. Each order is tried once, then the leader is taken except for
/// one pass in [`ORDER_EXPLORE`], drawn from the queue's generator.
///
/// The scores are `f64`, and the choice depends only on them and the seed,
/// so a run is reproducible on one platform.
#[derive(Default)]
pub struct OrderChoice {
    score: [Option<f64>; 2],
    /// The order of the pass in progress, the bound and the tick count it
    /// started from.
    pending: Option<(usize, f64, u64)>,
}

impl OrderChoice {
    /// Credit the pass just ended, if it found a conflict, and choose the
    /// order of the next: `true` for the varied one.
    pub fn choose(&mut self, rng: &mut QueueRng, bound: f64, ticks: u64) -> bool {
        if let Some((order, start_bound, start_ticks)) = self.pending.take() {
            let rate = (bound - start_bound) / ticks.saturating_sub(start_ticks).max(1) as f64;
            let score = &mut self.score[order];
            *score = Some(score.map_or(rate, |s| s + ORDER_DECAY * (rate - s)));
        }
        let order = match self.score {
            [None, _] => 0,
            [_, None] => 1,
            [Some(default), Some(varied)] => {
                let leader = usize::from(varied > default);
                if rng.below(ORDER_EXPLORE) == 0 {
                    1 - leader
                } else {
                    leader
                }
            }
        };
        self.pending = Some((order, bound, ticks));
        order == 1
    }

    /// The pass in progress found no conflict, so it is not credited.
    pub fn no_conflict(&mut self) {
        self.pending = None;
    }
}

/// The generator behind a seeded queue order (`--queue-seed`): SplitMix64, so
/// a seed gives the same order on every platform and run.
pub struct QueueRng {
    state: u64,
}

impl QueueRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A uniform index below `n`, by multiply-shift; the bias is below
    /// `n / 2^64`.
    pub fn below(&mut self, n: usize) -> usize {
        ((self.next() as u128 * n as u128) >> 64) as usize
    }

    /// Shuffle `items` in place.
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(i: u32) -> PropId {
        PropId(i)
    }

    #[test]
    fn order_choice_tries_both_orders_then_follows_the_leader() {
        let mut c = OrderChoice::default();
        let mut rng = QueueRng::new(3);
        assert!(!c.choose(&mut rng, 0.0, 0), "the default order first");
        // A pass without a conflict is not credited: the default is retried.
        c.no_conflict();
        assert!(!c.choose(&mut rng, 0.0, 10));
        assert!(c.choose(&mut rng, 1.0, 20), "then the varied order");
        // The varied order gains 9 per tick against the default's 0.1.
        let mut varied = 0;
        let (mut bound, mut ticks) = (10.0, 21);
        for _ in 0..64 {
            varied += usize::from(c.choose(&mut rng, bound, ticks));
            bound += 1.0;
            ticks += 1;
        }
        assert!((48..64).contains(&varied), "mostly the leader: {varied}");
    }

    #[test]
    fn random_pick_keeps_levels_and_runs_each_instance_once() {
        let mut q = PropQueue::new(64, 2);
        for i in 0..20 {
            q.enqueue(p(i), (i % 2) as usize);
        }
        q.cancel(p(4));
        q.enqueue(p(4), 0);
        q.cancel(p(6));
        let mut rng = QueueRng::new(7);
        let mut order = Vec::new();
        let mut draws = 0;
        loop {
            let (next, d) = q.dequeue_random(&mut rng);
            draws += d;
            let Some(x) = next else { break };
            order.push(x.0);
            // An instance enqueued while the level drains joins the draw.
            if x.0 == 8 {
                q.enqueue(p(6), 0);
            }
        }
        assert_eq!(draws, 22, "two stale occurrences retired");
        let (even, odd) = order.split_at(10);
        assert!(even.iter().all(|i| i % 2 == 0) && odd.iter().all(|i| i % 2 == 1));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..20).collect::<Vec<_>>());
        assert!(q.is_empty());
    }

    #[test]
    fn shuffle_keeps_levels_and_runs_each_instance_once() {
        let mut q = PropQueue::new(64, 2);
        for i in 0..20 {
            q.enqueue(p(i), (i % 2) as usize);
        }
        // A cancelled and re-enqueued instance leaves a stale occurrence
        // that the shuffle may move behind the live one.
        q.cancel(p(4));
        q.enqueue(p(4), 0);
        assert_eq!(q.shuffle(&mut QueueRng::new(7)), 21);
        let order: Vec<u32> = std::iter::from_fn(|| q.dequeue()).map(|x| x.0).collect();
        let (even, odd) = order.split_at(10);
        assert!(even.iter().all(|i| i % 2 == 0) && odd.iter().all(|i| i % 2 == 1));
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..20).collect::<Vec<_>>());
        assert_ne!(
            order,
            (0..20)
                .step_by(2)
                .chain((1..20).step_by(2))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn prop_queue_dequeues_in_fifo_order_and_deduplicates() {
        let mut q = PropQueue::new(4, 1);
        q.enqueue(p(2), 0);
        q.enqueue(p(0), 0);
        q.enqueue(p(2), 0); // duplicate: no second occurrence
        q.enqueue(p(3), 0);

        assert_eq!(q.dequeue(), Some(p(2)));
        assert_eq!(q.dequeue(), Some(p(0)));
        assert_eq!(q.dequeue(), Some(p(3)));
        assert_eq!(q.dequeue(), None);
        assert!(q.is_empty());

        // Dequeue cleared the flags, so the same ids may be scheduled again.
        q.enqueue(p(0), 0);
        assert_eq!(q.dequeue(), Some(p(0)));
    }

    #[test]
    fn a_cheaper_level_preempts_a_dearer_one() {
        let mut q = PropQueue::new(6, 3);
        q.enqueue(p(0), 2);
        q.enqueue(p(1), 0);
        q.enqueue(p(2), 1);
        q.enqueue(p(3), 0);
        assert_eq!(q.dequeue(), Some(p(1)));
        // Enqueued at a cheaper level while level 0 still has work: it waits
        // only for level 0.
        q.enqueue(p(4), 1);
        assert_eq!(q.dequeue(), Some(p(3)));
        assert_eq!(q.dequeue(), Some(p(2)));
        q.enqueue(p(5), 0);
        assert_eq!(q.dequeue(), Some(p(5)));
        assert_eq!(q.dequeue(), Some(p(4)));
        assert_eq!(q.dequeue(), Some(p(0)));
        assert_eq!(q.dequeue(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn a_running_instance_is_not_enqueued_again() {
        let mut q = PropQueue::new(3, 1);
        q.enqueue(p(1), 0);
        assert_eq!(q.dequeue(), Some(p(1)));
        q.begin_run(p(1));
        assert!(q.is_running(p(1)) && !q.is_running(p(2)));
        q.enqueue(p(1), 0); // its own event: dropped
        q.enqueue(p(2), 0);
        q.end_run(p(1));
        assert_eq!(q.dequeue(), Some(p(2)));
        assert_eq!(q.dequeue(), None);
        assert!(q.is_empty());
        q.enqueue(p(1), 0); // after the run, as usual
        assert_eq!(q.dequeue(), Some(p(1)));
    }

    #[test]
    fn prop_queue_cancel_skips_stale_occurrence_and_keeps_reenqueue() {
        let mut q = PropQueue::new(4, 1);
        q.enqueue(p(1), 0);
        q.enqueue(p(2), 0);
        // Cancel 1: its occurrence stays in the vector, counted as stale.
        q.cancel(p(1));
        assert!(!q.is_empty()); // 2 is still pending
        // Re-enqueue 1: appended after the stale occurrence.
        q.enqueue(p(1), 0);

        // 2 comes first; the stale occurrence of 1 is skipped, then its live one.
        assert_eq!(q.dequeue(), Some(p(2)));
        assert_eq!(q.dequeue(), Some(p(1)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn prop_queue_clear_after_partial_drain_resets_pending_suffix() {
        let mut q = PropQueue::new(4, 2);
        q.enqueue(p(0), 0);
        q.enqueue(p(1), 0);
        q.cancel(p(2)); // no-op: never enqueued
        q.enqueue(p(2), 1);
        q.enqueue(p(3), 0);

        // Drain part of the queue, advancing the cursor past 0 and 1.
        assert_eq!(q.dequeue(), Some(p(0)));
        assert_eq!(q.dequeue(), Some(p(1)));

        // Clear must reset the surviving suffix (2, 3) so they can be re-scheduled.
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.dequeue(), None);

        q.enqueue(p(3), 0);
        q.enqueue(p(2), 1);
        assert_eq!(q.dequeue(), Some(p(3)));
        assert_eq!(q.dequeue(), Some(p(2)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn clear_retires_a_stale_count_rather_than_leaving_it_to_skip_a_later_entry() {
        // A generation that retired only membership would leave this count
        // behind, and the re-enqueued 1 below would be skipped as a stale
        // occurrence and silently never propagated.
        let mut q = PropQueue::new(4, 1);
        q.enqueue(p(1), 0);
        q.cancel(p(1));

        q.clear();

        q.enqueue(p(1), 0);
        assert_eq!(q.dequeue(), Some(p(1)));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn the_generation_wrap_resets_both_arrays() {
        // The generation is a `u8` and cycles, so the wrap has to zero what it
        // has been abandoning. What survives a clear is precisely the state the
        // clear does *not* walk: a stamp still set because its instance was
        // never dequeued, and a stale count still tagged with that generation.
        // Both are left behind here deliberately — a round that drains the queue
        // leaves nothing for the wrap to mishandle and tests nothing.
        let mut q = PropQueue::new(4, 1);
        q.enqueue(p(2), 0);
        q.enqueue(p(3), 0);
        q.cancel(p(3));
        q.clear();

        // Cycle the generation the whole way back to the value those two were
        // written under, so a missing reset makes them read as current again.
        for _ in 0..(u8::MAX as usize - 1) {
            q.clear();
        }

        // Without the wrap's reset, 2's stamp reads as membership and its
        // enqueue is dropped, and 3's stale count reads as one occurrence to
        // skip — so both instances go silently unscheduled.
        q.enqueue(p(2), 0);
        q.enqueue(p(3), 0);
        assert_eq!(q.dequeue(), Some(p(2)));
        assert_eq!(q.dequeue(), Some(p(3)));
        assert_eq!(q.dequeue(), None);
    }
}
