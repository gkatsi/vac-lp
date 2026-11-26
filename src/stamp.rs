//! A dense index set with O(1) clear.

/// An unsigned integer usable as a generation stamp.
pub trait Stamp: Copy + Eq {
    const ZERO: Self;
    const ONE: Self;
    const MAX: Self;
    fn succ(self) -> Self;
}

macro_rules! impl_stamp {
    ($($t:ty),*) => {$(
        impl Stamp for $t {
            const ZERO: Self = 0;
            const ONE: Self = 1;
            const MAX: Self = <$t>::MAX;
            #[inline]
            fn succ(self) -> Self {
                self + 1
            }
        }
    )*};
}
impl_stamp!(u8, u16, u32);

/// A set over `0..n` with O(1) clear: a `Vec` of generation stamps, where `i`
/// is a member iff `stamp[i] == current`. Stamp 0 means "not a member" under
/// every generation, so `clear` abandons the array rather than walking it; the
/// array is zeroed only when `current` wraps, once per `T::MAX` clears.
///
/// A set guarding a parallel payload is this type plus the owner's `Vec`: the
/// payload at `i` is valid iff `contains(i)`.
///
/// The width `T` trades memory against how often the wrap refills the array:
/// a `u8` costs one byte per index and a fill every 255 clears.
#[derive(Debug, Clone)]
pub struct StampSet<T: Stamp> {
    stamp: Vec<T>,
    current: T,
}

impl<T: Stamp> Default for StampSet<T> {
    fn default() -> Self {
        Self::new(0)
    }
}

#[cfg(feature = "mem-profile")]
impl<T: Stamp> StampSet<T> {
    pub fn heap_bytes(&self) -> usize {
        crate::memprof::vec_bytes(&self.stamp)
    }
}

impl<T: Stamp> StampSet<T> {
    pub fn new(n: usize) -> Self {
        Self {
            stamp: vec![T::ZERO; n],
            current: T::ONE,
        }
    }

    /// Size of the universe `0..n`.
    #[inline]
    pub fn len(&self) -> usize {
        self.stamp.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.stamp.is_empty()
    }

    /// Insert `i`; true if it was not a member.
    #[inline]
    pub fn insert(&mut self, i: usize) -> bool {
        let fresh = self.stamp[i] != self.current;
        self.stamp[i] = self.current;
        fresh
    }

    #[inline]
    pub fn contains(&self, i: usize) -> bool {
        self.stamp[i] == self.current
    }

    /// `contains`, false for `i` outside the universe.
    #[inline]
    pub fn contains_checked(&self, i: usize) -> bool {
        self.stamp.get(i) == Some(&self.current)
    }

    #[inline]
    pub fn remove(&mut self, i: usize) {
        self.stamp[i] = T::ZERO;
    }

    /// Empty the set. Returns true when the generation wrapped and the array
    /// was zeroed, for an owner that tags other state with [`Self::current`].
    #[inline]
    pub fn clear(&mut self) -> bool {
        if self.current == T::MAX {
            self.stamp.fill(T::ZERO);
            self.current = T::ONE;
            true
        } else {
            self.current = self.current.succ();
            false
        }
    }

    /// Resize the universe to `0..n`. New indices are not members.
    pub fn resize(&mut self, n: usize) {
        self.stamp.resize(n, T::ZERO);
    }

    /// The current generation, never 0.
    #[inline]
    pub fn current(&self) -> T {
        self.current
    }

    /// Members in index order. O(n); for diagnostics.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.stamp
            .iter()
            .enumerate()
            .filter(|&(_, &s)| s == self.current)
            .map(|(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_empties_and_wrap_refills() {
        let mut s = StampSet::<u8>::new(4);
        assert!(s.insert(2));
        assert!(!s.insert(2));
        assert!(s.contains(2));
        s.remove(2);
        assert!(!s.contains(2));
        s.insert(1);
        let mut wrapped = 0;
        for _ in 0..600 {
            wrapped += s.clear() as u32;
            assert!(!s.contains(1));
            assert!(s.current() != 0);
        }
        assert_eq!(wrapped, 600 / 255);
        s.insert(3);
        assert_eq!(s.iter().collect::<Vec<_>>(), vec![3]);
        s.resize(6);
        assert!(!s.contains(5));
        assert!(!s.contains_checked(9));
    }
}
