//! Dyadic-rational scalar: `base · 2^exp` (§3.1, scalar-backend exploration).
//!
//! A [`Dyadic`] is an exact rational whose denominator is a power of two. It is
//! a candidate replacement for `Ratio<i64>`: the dominant `Ratio` cost is gcd
//! normalization (`__umodti3` in the profile), whereas a dyadic value
//! normalizes by factoring out powers of two — a single `trailing_zeros` plus a
//! shift, no Euclid, no i128 modulo.
//!
//! Exactness is preserved the same way the rest of the solver preserves it: an
//! operation that would leave a non-representable value (base overflow, exponent
//! out of `i16` range, or a *non-dyadic* quotient) returns `None` instead of
//! rounding, so the caller can block/reduce the step exactly as it already does
//! on `Ratio<i64>` overflow. There is **no silent rounding**.
//!
//! Canonical form: either `base == 0 && exp == 0`, or `base` is odd. This makes
//! structural equality coincide with value equality and keeps `base` minimal.

use crate::rational::Rational;
use num_traits::Zero;
use std::cmp::Ordering;

/// An exact dyadic rational `base · 2^exp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Dyadic {
    base: i64,
    exp: i16,
}

/// `base << s` as `i64`, or `None` if it would not fit. `s == 0` is identity.
/// A non-zero base shifted by `>= 64` can never fit.
#[inline]
fn shl_checked(base: i64, s: u32) -> Option<i64> {
    if s == 0 {
        return Some(base);
    }
    if base == 0 {
        return Some(0);
    }
    if s >= 64 {
        return None;
    }
    i64::try_from((base as i128) << s).ok()
}

impl Dyadic {
    /// Normalize `base · 2^exp` to canonical form, or `None` if the exponent
    /// escapes `i16`. Factors all powers of two out of `base` into `exp`.
    #[inline]
    fn from_parts(base: i64, exp: i32) -> Option<Self> {
        if base == 0 {
            return Some(Self { base: 0, exp: 0 });
        }
        let tz = base.trailing_zeros() as i32;
        // Arithmetic shift right by tz is exact division by 2^tz (tz <= 63).
        let base = base >> tz;
        let exp = i16::try_from(exp.checked_add(tz)?).ok()?;
        Some(Self { base, exp })
    }

    /// Construct `base · 2^exp`, normalizing. `None` if the exponent overflows.
    #[inline]
    pub fn new(base: i64, exp: i16) -> Option<Self> {
        Self::from_parts(base, exp as i32)
    }

    /// The exact integer `n`.
    #[inline]
    pub fn from_int(n: i64) -> Self {
        // Only the exponent can overflow in `from_parts`, and here it is 0.
        Self::from_parts(n, 0).expect("integer is always dyadic")
    }

    #[inline]
    pub fn zero() -> Self {
        Self { base: 0, exp: 0 }
    }

    #[inline]
    pub fn one() -> Self {
        Self { base: 1, exp: 0 }
    }

    /// Canonical odd (or zero) significand.
    #[inline]
    pub fn base(self) -> i64 {
        self.base
    }

    /// Canonical power-of-two exponent.
    #[inline]
    pub fn exp(self) -> i16 {
        self.exp
    }

    #[inline]
    pub fn is_zero(self) -> bool {
        self.base == 0
    }

    #[inline]
    pub fn signum(self) -> i64 {
        self.base.signum()
    }

    /// `-self`. Never fails for a canonical value (an odd or zero base is never
    /// `i64::MIN`), but returns `Option` for uniformity.
    #[inline]
    pub fn checked_neg(self) -> Option<Self> {
        Some(Self {
            base: self.base.checked_neg()?,
            exp: self.exp,
        })
    }

    /// `self + rhs`, or `None` if the exact result is not representable.
    #[inline]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        if self.base == 0 {
            return Some(rhs);
        }
        if rhs.base == 0 {
            return Some(self);
        }
        // Align both to the smaller exponent; exactly one side actually shifts.
        let e = self.exp.min(rhs.exp);
        let a = shl_checked(self.base, (self.exp - e) as u32)?;
        let b = shl_checked(rhs.base, (rhs.exp - e) as u32)?;
        Self::from_parts(a.checked_add(b)?, e as i32)
    }

    /// `self - rhs`, or `None` if the exact result is not representable.
    #[inline]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        self.checked_add(rhs.checked_neg()?)
    }

    /// `self * rhs`, or `None` if the exact result is not representable.
    #[inline]
    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        let base = self.base.checked_mul(rhs.base)?;
        Self::from_parts(base, self.exp as i32 + rhs.exp as i32)
    }

    /// `self / rhs`. `None` on division by zero **or** when the exact quotient
    /// is not dyadic (the odd part of `rhs` does not divide the odd part of
    /// `self`) — the latter is the dyadic "blocking" case the backend study
    /// wants to measure.
    #[inline]
    pub fn checked_div(self, rhs: Self) -> Option<Self> {
        if rhs.base == 0 {
            return None;
        }
        if self.base == 0 {
            return Some(Self::zero());
        }
        // Both bases are odd; the quotient is an integer iff rhs.base | self.base.
        if self.base % rhs.base != 0 {
            return None;
        }
        let base = self.base / rhs.base;
        Self::from_parts(base, self.exp as i32 - rhs.exp as i32)
    }

    /// Exact conversion to `Ratio<i64>`, or `None` if it does not fit (the
    /// integer numerator or the power-of-two denominator exceeds `i64`).
    pub fn to_rational(self) -> Option<Rational> {
        if self.base == 0 {
            return Some(Rational::zero());
        }
        if self.exp >= 0 {
            Some(Rational::from_integer(shl_checked(
                self.base,
                self.exp as u32,
            )?))
        } else {
            let den = shl_checked(1, (-(self.exp as i32)) as u32)?;
            Some(Rational::new(self.base, den))
        }
    }

    /// Exact conversion from `Ratio<i64>`, or `None` if the (reduced)
    /// denominator is not a power of two — i.e. the rational is not dyadic.
    pub fn from_rational_exact(r: Rational) -> Option<Self> {
        let den = *r.denom(); // reduced, positive
        if den <= 0 || (den & (den - 1)) != 0 {
            return None;
        }
        Self::from_parts(*r.numer(), -(den.trailing_zeros() as i32))
    }
}

/// True iff `r` is exactly representable as a [`Dyadic`] (its reduced
/// denominator is a power of two and it fits in `{i64, i16}`).
#[inline]
pub fn is_dyadic(r: Rational) -> bool {
    Dyadic::from_rational_exact(r).is_some()
}

/// Compare magnitudes of two non-zero dyadics. Aligns to the smaller exponent;
/// exactly one side shifts, so at most one side can overflow `u128`, and an
/// overflow unambiguously means the larger magnitude.
fn cmp_abs(a: Dyadic, b: Dyadic) -> Ordering {
    let e = a.exp.min(b.exp);
    let am = (a.base as i128).unsigned_abs();
    let bm = (b.base as i128).unsigned_abs();
    let av = checked_shl_u128(am, (a.exp - e) as u32);
    let bv = checked_shl_u128(bm, (b.exp - e) as u32);
    match (av, bv) {
        (Some(x), Some(y)) => x.cmp(&y),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (None, None) => unreachable!("only the larger-exponent side shifts"),
    }
}

#[inline]
fn checked_shl_u128(m: u128, s: u32) -> Option<u128> {
    if s == 0 || m == 0 {
        return Some(m);
    }
    if s >= 128 || s > m.leading_zeros() {
        return None;
    }
    Some(m << s)
}

impl Ord for Dyadic {
    fn cmp(&self, other: &Self) -> Ordering {
        let sa = self.base.signum();
        let sb = other.base.signum();
        if sa != sb {
            return sa.cmp(&sb);
        }
        if sa == 0 {
            return Ordering::Equal;
        }
        let mag = cmp_abs(*self, *other);
        if sa > 0 { mag } else { mag.reverse() }
    }
}

impl PartialOrd for Dyadic {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
