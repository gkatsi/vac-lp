//! Dyadic-rational scalar: `base · 2^exp` (§3.1, scalar-backend exploration).
//!
//! A [`Dyadic`] is an exact rational whose denominator is a power of two. It is
//! a candidate replacement for `Ratio<i64>`: the dominant `Ratio` cost is gcd
//! normalization (`__umodti3` in the profile), whereas a dyadic value
//! normalizes by factoring out powers of two — a single `trailing_zeros` plus a
//! shift, no Euclid, no i128 modulo.
//!
//! Exactness is preserved the same way the rest of the solver preserves it: an
//! operation that would leave a non-representable value (base overflow, a value
//! outside the solver's `Ratio<i64>` interface, or a *non-dyadic* quotient)
//! returns `None` instead of rounding, so the caller can block/reduce the step
//! exactly as it already does on `Ratio<i64>` overflow. There is **no silent
//! rounding**.
//!
//! Canonical form: either `base == 0 && exp == 0`, or `base` is odd. This makes
//! structural equality coincide with value equality and keeps `base` minimal.

use crate::rational::Rational;
use num_traits::Zero;
use std::cmp::Ordering;
use std::fmt;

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

/// `gcd(a, b)` for two `u64`s. Plain Euclid; the callers pass odd significands,
/// so the first step is a single modulo and the loop is short.
#[inline]
fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// The left shift of the dividend `num` (widened to `i128`) after which the
/// integer quotient by `den` has about `bits` significant bits:
/// `|num| / |den|` has about `len(num) − len(den)` of them. The dividend is
/// widened, so a long divisor keeps `bits`. `bits` is capped at 61, so the
/// quotient (at most one bit longer, and one unit more when rounded away
/// from zero) fits the `i64` base.
fn quotient_shift(num: i64, den: i64, bits: u32) -> i32 {
    let len = |b: i64| i64::from(64 - b.unsigned_abs().leading_zeros());
    let bits = i64::from(bits.min(61));
    let shift = (bits + len(den) - len(num)).clamp(0, 126 - len(num));
    shift as i32
}

impl Dyadic {
    /// Normalize `base · 2^exp` to canonical form, or `None` if the exact value
    /// cannot cross the solver's `Ratio<i64>` interface. Factors all powers of
    /// two out of `base` into `exp`.
    #[inline]
    fn from_parts(base: i64, exp: i32) -> Option<Self> {
        if base == 0 {
            return Some(Self { base: 0, exp: 0 });
        }
        let tz = base.trailing_zeros() as i32;
        // Arithmetic shift right by tz is exact division by 2^tz (tz <= 63).
        let base = base >> tz;
        let exp = exp.checked_add(tz)?;
        if exp < 0 {
            // A positive Ratio<i64> denominator cannot represent 2^63.
            if exp < -62 {
                return None;
            }
        } else if shl_checked(base, exp as u32).is_none() {
            // Ratio<i64> stores an integer as numerator/1, so the expanded
            // numerator must fit even when the compact dyadic pair would.
            return None;
        }
        let exp = i16::try_from(exp).ok()?;
        Some(Self { base, exp })
    }

    /// Construct `base · 2^exp`, normalizing. `None` if the exact value does not
    /// fit in `Ratio<i64>`.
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

    /// The largest multiple of `2^exp` that is `<= self` (rounding toward
    /// negative infinity); `self` when it already lies on that grid. `None`
    /// when the result is not representable.
    pub fn floor_to_exp(self, exp: i16) -> Option<Self> {
        if self.base == 0 || self.exp >= exp {
            return Some(self);
        }
        let shift = (i32::from(exp) - i32::from(self.exp)) as u32;
        // An arithmetic shift right is a floor division by `2^shift`.
        let base = if shift >= 64 {
            if self.base < 0 { -1 } else { 0 }
        } else {
            self.base >> shift
        };
        Self::from_parts(base, i32::from(exp))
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
        // Align to the smaller exponent. If the i64 sum overflows, normalization
        // can rescue it only when the exponents match: canonical bases are odd,
        // so their sum is even. With unequal exponents, alignment makes one
        // summand even and the other odd, leaving an unnormalizable odd sum.
        let e = self.exp.min(rhs.exp);
        let a = shl_checked(self.base, (self.exp - e) as u32)?;
        let b = shl_checked(rhs.base, (rhs.exp - e) as u32)?;
        if let Some(sum) = a.checked_add(b) {
            return Self::from_parts(sum, e as i32);
        }
        if self.exp != rhs.exp {
            return None;
        }

        // For odd two's-complement integers, a = 2*(a >> 1) + 1, including
        // negative a. Add the already-halved values without overflowing, then
        // let from_parts remove any further common powers of two.
        let half_sum = (a >> 1).checked_add(b >> 1)?.checked_add(1)?;
        Self::from_parts(half_sum, e as i32 + 1)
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

    /// `self / rhs` rounded toward zero to `bits` significant bits, or the
    /// exact quotient when it is dyadic. `None` on division by zero or when the
    /// result is not representable.
    pub fn checked_div_toward_zero(self, rhs: Self, bits: u32) -> Option<Self> {
        if let Some(q) = self.checked_div(rhs) {
            return Some(q);
        }
        if rhs.base == 0 {
            return None;
        }
        let shift = quotient_shift(self.base, rhs.base, bits);
        let num = (self.base as i128) << shift;
        // Integer division truncates toward zero.
        let q = i64::try_from(num / rhs.base as i128).ok()?;
        Self::from_parts(q, self.exp as i32 - rhs.exp as i32 - shift)
    }

    /// `self / rhs` rounded away from zero to `bits` significant bits (on the
    /// grid of [`Self::checked_div_toward_zero`]), or the exact quotient when
    /// it is dyadic. `None` on division by zero or when the result is not
    /// representable.
    pub fn checked_div_away_from_zero(self, rhs: Self, bits: u32) -> Option<Self> {
        if let Some(q) = self.checked_div(rhs) {
            return Some(q);
        }
        if rhs.base == 0 {
            return None;
        }
        let shift = quotient_shift(self.base, rhs.base, bits);
        let num = (self.base as i128) << shift;
        let den = rhs.base as i128;
        let mut q = num / den;
        if num % den != 0 {
            q += if (num < 0) == (den < 0) { 1 } else { -1 };
        }
        Self::from_parts(
            i64::try_from(q).ok()?,
            self.exp as i32 - rhs.exp as i32 - shift,
        )
    }

    /// Exact conversion to `Ratio<i64>`. Values constructed through the public
    /// API always fit; the `Option` is retained for the scalar-backend contract.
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
            // Canonical form guarantees `base` is odd and `den` is a power of
            // two, so they are coprime and `den > 0`: the `Ratio` is already in
            // lowest terms with a positive denominator. Skip the gcd `Ratio::new`
            // would otherwise run on every dual-state read.
            Some(Rational::new_raw(self.base, den))
        }
    }

    /// Exact `self / rhs` as a reduced `Ratio<i64>`, or `None` when the exact
    /// quotient does not fit `Ratio<i64>`.
    ///
    /// The quotient of two dyadic values routinely escapes the dyadic backend
    /// (odd / odd is not dyadic), so the sweep computes step ratios as rationals.
    /// Lifting both operands and dividing with `Ratio<i64>`'s own checked
    /// division reduces through an i128 gcd (`__umodti3`). Computing from the
    /// dyadic parts avoids it: canonical significands are odd, so the reduction
    /// is a single i64 gcd of the two significands, after which the power-of-two
    /// exponent is folded onto the odd numerator or denominator (they stay
    /// coprime, so `new_raw` may skip the gcd `Ratio::new` would run).
    pub fn checked_ratio(self, rhs: Self) -> Option<Rational> {
        if rhs.base == 0 {
            return None; // division by zero
        }
        if self.base == 0 {
            return Some(Rational::zero());
        }
        // Canonical significands are odd; reduce them with an i64 gcd.
        let g = gcd_u64(self.base.unsigned_abs(), rhs.base.unsigned_abs()) as i64;
        let mut numer = self.base / g; // odd magnitude, sign of self.base
        let mut denom = rhs.base / g; // odd magnitude, sign of rhs.base
        if denom < 0 {
            // An odd significand is never `i64::MIN`, so negation cannot overflow.
            numer = -numer;
            denom = -denom;
        }
        // Fold `2^(exp_self - exp_rhs)` onto whichever side keeps it an integer.
        // The landing side is odd and the other stays odd, so the fraction is
        // still in lowest terms with a positive denominator.
        let e = self.exp as i32 - rhs.exp as i32;
        if e >= 0 {
            numer = shl_checked(numer, e as u32)?;
        } else {
            denom = shl_checked(denom, (-e) as u32)?;
        }
        Some(Rational::new_raw(numer, denom))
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

    /// Exact conversion from a numerator/denominator pair, or `None` if the
    /// fraction is not dyadic (or `den == 0`).
    pub fn try_from_ratio(num: i64, den: i64) -> Option<Self> {
        if den == 0 {
            return None;
        }
        Self::from_rational_exact(Rational::new(num, den))
    }

    /// Truncate toward zero to an integer. Panics if the integer part does not
    /// fit in `i64` (mirrors `Rational`'s `floor_toward_zero`, which can also
    /// fail to fit).
    pub fn floor_toward_zero(self) -> i64 {
        if self.base == 0 {
            return 0;
        }
        if self.exp >= 0 {
            let v = (self.base as i128) << (self.exp as u32);
            i64::try_from(v).expect("dyadic integer part does not fit in i64")
        } else {
            // Arithmetic division truncates toward zero for both signs.
            self.base / (1i64 << ((-self.exp) as u32))
        }
    }

    /// The value as an `f64`, rounded once (see [`Self::scaled`]).
    #[inline]
    pub fn to_f64(self) -> f64 {
        self.scaled(self.base as f64)
    }

    /// `base · 2^exp` with `base` and the scaling handled separately, so the
    /// only rounding is the `i64 → f64` conversion of the significand.
    ///
    /// A canonical value satisfies `-62 ≤ exp < 63`: `from_parts` rejects
    /// `exp < -62` (no `Ratio<i64>` denominator) and requires `base · 2^exp` to
    /// fit an `i64`, so `2^exp` is always a normal `f64` and the product neither
    /// overflows nor underflows. That makes the scaling exact and lets the power
    /// of two be built from its exponent field, rather than by calling `exp2`.
    #[inline]
    fn scaled(self, significand: f64) -> f64 {
        debug_assert!(self.base == 0 || (-62..63).contains(&self.exp));
        significand * f64::from_bits(((self.exp as i64 + 1023) as u64) << 52)
    }

    /// An `f64` that is **≥ `|self|`**. See [`Scalar::abs_upper_f64`].
    ///
    /// [`Scalar::abs_upper_f64`]: crate::scalar::Scalar::abs_upper_f64
    #[inline]
    pub fn abs_upper_f64(self) -> f64 {
        self.scaled(self.base.unsigned_abs() as f64).next_up()
    }

    /// An `f64` that is **≤ `self`**. See [`Scalar::lower_f64`].
    ///
    /// [`Scalar::lower_f64`]: crate::scalar::Scalar::lower_f64
    #[inline]
    pub fn lower_f64(self) -> f64 {
        self.scaled(self.base as f64).next_down()
    }

    /// `self + k` for integer `k`, or `None` if not representable.
    #[inline]
    pub fn checked_add_int(self, k: i64) -> Option<Self> {
        self.checked_add(Self::from_int(k))
    }

    /// `self * k` for integer `k`, or `None` if not representable.
    #[inline]
    pub fn checked_mul_int(self, k: i64) -> Option<Self> {
        self.checked_mul(Self::from_int(k))
    }

    /// `self / k` for integer `k`, or `None` on division by zero or a
    /// non-dyadic quotient.
    #[inline]
    pub fn checked_div_int(self, k: i64) -> Option<Self> {
        if k == 0 {
            return None;
        }
        self.checked_div(Self::from_int(k))
    }
}

impl From<i64> for Dyadic {
    #[inline]
    fn from(n: i64) -> Self {
        Self::from_int(n)
    }
}

impl fmt::Display for Dyadic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.exp.cmp(&0) {
            Ordering::Equal => write!(f, "{}", self.base),
            Ordering::Greater => write!(f, "{}*2^{}", self.base, self.exp),
            Ordering::Less => write!(f, "{}/2^{}", self.base, -self.exp),
        }
    }
}

impl std::ops::Neg for Dyadic {
    type Output = Self;
    #[inline]
    fn neg(self) -> Self {
        self.checked_neg().expect("dyadic negation overflow")
    }
}

impl std::ops::Add for Dyadic {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Self) -> Self {
        self.checked_add(rhs)
            .expect("dyadic addition not representable")
    }
}

impl std::ops::Sub for Dyadic {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        self.checked_sub(rhs)
            .expect("dyadic subtraction not representable")
    }
}

impl std::ops::Mul for Dyadic {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        self.checked_mul(rhs)
            .expect("dyadic multiplication not representable")
    }
}

impl std::ops::AddAssign for Dyadic {
    #[inline]
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

impl std::ops::SubAssign for Dyadic {
    #[inline]
    fn sub_assign(&mut self, rhs: Self) {
        *self = *self - rhs;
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

/// Exact comparison of the products `a·b` and `c·d`, which never overflows.
///
/// Each product of two `i64` significands is exact in `i128` (at most 126
/// magnitude bits), with its exponent the sum of the two. Two such values whose
/// leading bits sit at different positions are ordered by those positions; when
/// the positions agree, aligning the exponents shifts the one with the larger
/// exponent left by the difference of the bit lengths, and it lands at the other
/// value's bit length, so the shift fits `u128`.
pub fn cmp_products(a: Dyadic, b: Dyadic, c: Dyadic, d: Dyadic) -> Ordering {
    let l = a.base as i128 * b.base as i128;
    let r = c.base as i128 * d.base as i128;
    let (sl, sr) = (l.signum(), r.signum());
    if sl != sr {
        return sl.cmp(&sr);
    }
    if sl == 0 {
        return Ordering::Equal;
    }
    let le = a.exp as i32 + b.exp as i32;
    let re = c.exp as i32 + d.exp as i32;
    let (lm, rm) = (l.unsigned_abs(), r.unsigned_abs());
    let lpos = (u128::BITS - lm.leading_zeros()) as i32 + le;
    let rpos = (u128::BITS - rm.leading_zeros()) as i32 + re;
    let mag = if lpos != rpos {
        lpos.cmp(&rpos)
    } else if le >= re {
        (lm << (le - re) as u32).cmp(&rm)
    } else {
        lm.cmp(&(rm << (re - le) as u32))
    };
    if sl > 0 { mag } else { mag.reverse() }
}

/// The exact quotient `num/den` of two dyadic values, kept undivided (`den > 0`).
///
/// A quotient of dyadic values is rarely dyadic, and reducing it to a
/// `Ratio<i64>` costs a gcd and can fail. Kept as a pair, it is ordered exactly
/// by cross-multiplication ([`cmp_products`]) and divided only where its value
/// is needed.
#[derive(Clone, Copy, Debug)]
pub struct DyadicQuotient {
    num: Dyadic,
    den: Dyadic,
}

impl DyadicQuotient {
    /// `num/den`, or `None` unless `den > 0`.
    #[inline]
    pub fn new(num: Dyadic, den: Dyadic) -> Option<Self> {
        (den.base > 0).then_some(Self { num, den })
    }

    #[inline]
    pub fn signum(self) -> i32 {
        self.num.base.signum() as i32
    }

    /// The quotient as a reduced `Ratio<i64>`, or `None` when it does not fit.
    #[inline]
    pub fn to_rational(self) -> Option<Rational> {
        self.num.checked_ratio(self.den)
    }

    /// An approximation within `3·2^-53` of the quotient, relatively: `to_f64`
    /// rounds once (the significand; the power of two is exact for a canonical
    /// exponent) and the division once more.
    #[inline]
    pub fn approx(self) -> f64 {
        self.num.to_f64() / self.den.to_f64()
    }
}

impl Ord for DyadicQuotient {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_products(self.num, other.den, other.num, self.den)
    }
}

impl PartialOrd for DyadicQuotient {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for DyadicQuotient {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for DyadicQuotient {}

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

#[cfg(test)]
mod rounded_division_tests {
    use super::Dyadic;

    #[test]
    fn a_long_divisor_keeps_the_bits_asked_for() {
        let one_eighth = Dyadic::from_parts(1, -3).unwrap();
        // Just above 1/4, in 51 significant bits.
        let divisor = Dyadic::from_parts((1 << 50) + 3, -52).unwrap();
        let below = one_eighth.checked_div_toward_zero(divisor, 30).unwrap();
        let above = one_eighth.checked_div_away_from_zero(divisor, 30).unwrap();
        assert!(below.to_f64() < 0.5 && 0.5 - below.to_f64() < 1e-8);
        assert_eq!(above.to_f64(), 0.5);
    }
}
