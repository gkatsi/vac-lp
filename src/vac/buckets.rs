//! Columns bucketed by the magnitude of their reduced cost, `⌊log2 |rc|⌋`, so
//! that lowering θ reads only the columns whose magnitude lies between the new
//! threshold and the old one rather than every column (docs/ALGORITHM.md §6.3,
//! "Lowering θ").
//!
//! A column is listed in the bucket of its current key. When its reduced cost
//! moves to another key it is pushed to the new bucket and its old entry is
//! left where it was: a reader drops the entries whose column has another key
//! now, and the lists are rebuilt from the keys once the entries pushed since
//! the last rebuild outnumber the columns.

use crate::model::VarId;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, log2_floor};

/// Keys are clamped to this range, which keeps them monotone in the magnitude
/// and covers every value either backend represents.
const KEY_MIN: i32 = -160;
const KEY_MAX: i32 = 160;
/// The key of a zero reduced cost, which no bucket lists.
const NO_KEY: i32 = i32::MIN;

#[inline]
fn key_of(m: ActiveScalar) -> i32 {
    log2_floor(m).map_or(NO_KEY, |k| k.clamp(KEY_MIN, KEY_MAX))
}

#[inline]
fn slot(k: i32) -> usize {
    (k - KEY_MIN) as usize
}

#[derive(Default)]
pub(super) struct MagnitudeBuckets {
    /// Per column, the key it is listed under.
    key: Vec<i32>,
    lists: Vec<Vec<u32>>,
    /// Entries pushed since the lists were last built from the keys.
    pushed: usize,
}

#[cfg(feature = "mem-profile")]
impl MagnitudeBuckets {
    pub(super) fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.key)
            + vec_bytes(&self.lists)
            + self.lists.iter().map(vec_bytes).sum::<usize>()
    }
}

impl MagnitudeBuckets {
    /// Empty every bucket, for a build of `nv` columns through [`Self::insert`].
    pub(super) fn clear(&mut self, nv: usize) {
        self.key.clear();
        self.key.resize(nv, NO_KEY);
        self.lists.resize_with(slot(KEY_MAX) + 1, Vec::new);
        self.lists.iter_mut().for_each(Vec::clear);
        self.pushed = 0;
    }

    /// Make room for columns up to `nv` (columns added during a run), unlisted
    /// until their magnitude is next updated. Nothing to do before a build.
    pub(super) fn grow(&mut self, nv: usize) {
        if !self.lists.is_empty() && self.key.len() < nv {
            self.key.resize(nv, NO_KEY);
        }
    }

    /// List column `j`, of magnitude `m`, during a build.
    #[inline]
    pub(super) fn insert(&mut self, j: VarId, m: ActiveScalar) {
        let k = key_of(m);
        self.key[j.0 as usize] = k;
        if k != NO_KEY {
            self.lists[slot(k)].push(j.0);
        }
    }

    /// Column `j`'s magnitude is now `m`.
    #[inline]
    pub(super) fn update(&mut self, j: VarId, m: ActiveScalar) {
        let k = key_of(m);
        let old = &mut self.key[j.0 as usize];
        if k == *old {
            return;
        }
        *old = k;
        if k != NO_KEY {
            self.lists[slot(k)].push(j.0);
            self.pushed += 1;
        }
    }

    /// Whether the entries pushed since the lists were last built from the
    /// keys outnumber the columns, so that [`Self::compact`] should run.
    #[inline]
    pub(super) fn needs_compact(&self) -> bool {
        self.pushed > self.key.len()
    }

    /// Rebuild the lists from the keys. Returns the columns read.
    pub(super) fn compact(&mut self) -> u64 {
        self.lists.iter_mut().for_each(Vec::clear);
        for (j, &k) in self.key.iter().enumerate() {
            if k != NO_KEY {
                self.lists[slot(k)].push(j as u32);
            }
        }
        self.pushed = 0;
        self.key.len() as u64
    }

    /// Drop the entries of bucket `k` whose column has moved to another key,
    /// and return the remaining ones.
    fn live(&mut self, k: i32) -> &[u32] {
        let key = &self.key;
        let list = &mut self.lists[slot(k)];
        list.retain(|&j| key[j as usize] == k);
        list
    }

    /// The largest magnitude below `theta`, reading the buckets downward from
    /// `theta`'s. Adds the entries read to `visited`.
    pub(super) fn largest_below(
        &mut self,
        rc: &ReducedCosts,
        theta: ActiveScalar,
        visited: &mut u64,
    ) -> Option<ActiveScalar> {
        let top = key_of(theta);
        if top == NO_KEY {
            return None;
        }
        for k in (KEY_MIN..=top).rev() {
            if self.lists[slot(k)].is_empty() {
                continue;
            }
            *visited += self.lists[slot(k)].len() as u64;
            let mut best: Option<ActiveScalar> = None;
            for &j in self.live(k) {
                let m = rc.rc_magnitude(VarId(j));
                if m < theta && best.is_none_or(|b| m > b) {
                    best = Some(m);
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// Append to `out` the columns of magnitude in `[lo, hi)`, possibly some
    /// twice. Adds the entries read to `visited`.
    pub(super) fn collect_between(
        &mut self,
        rc: &ReducedCosts,
        lo: ActiveScalar,
        hi: ActiveScalar,
        out: &mut Vec<VarId>,
        visited: &mut u64,
    ) {
        let (klo, khi) = (key_of(lo), key_of(hi));
        if klo == NO_KEY || khi == NO_KEY {
            return;
        }
        for k in klo..=khi {
            if self.lists[slot(k)].is_empty() {
                continue;
            }
            *visited += self.lists[slot(k)].len() as u64;
            for &j in self.live(k) {
                let m = rc.rc_magnitude(VarId(j));
                if m >= lo && m < hi {
                    out.push(VarId(j));
                }
            }
        }
    }

    /// Debug-only: every column is listed under the key of its magnitude.
    #[cfg(debug_assertions)]
    pub(super) fn assert_consistent(&self, rc: &ReducedCosts) {
        let mut listed = vec![false; self.key.len()];
        for (s, list) in self.lists.iter().enumerate() {
            for &j in list {
                listed[j as usize] |= slot(self.key[j as usize]) == s;
            }
        }
        for (j, &k) in self.key.iter().enumerate() {
            let m = rc.rc_magnitude(VarId(j as u32));
            debug_assert_eq!(k, key_of(m), "bucket key drift at x{j} (|rc| = {m})");
            debug_assert!(k == NO_KEY || listed[j], "x{j} missing from bucket {k}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar::ar;

    #[test]
    fn log2_floor_matches_powers_of_two() {
        for (num, den, k) in [
            (1, 1, 0),
            (3, 1, 1),
            (4, 1, 2),
            (7, 4, 0),
            (1, 2, -1),
            (3, 4, -1),
            (1, 1024, -10),
            (1023, 1024, -1),
            (5, 8, -1),
        ] {
            assert_eq!(log2_floor(ar(num, den)), Some(k), "{num}/{den}");
            assert_eq!(key_of(ar(num, den)), k);
        }
        assert_eq!(log2_floor(ar(0, 1)), None);
        assert_eq!(log2_floor(ar(-3, 1)), None);
        assert_eq!(key_of(ar(0, 1)), NO_KEY);
    }
}
