//! Rational arithmetic (§3.1).
//!
//! `Rational = Ratio<i64>` is the primary type. All algorithm state uses
//! this type. Arithmetic that may overflow uses the `checked_*` helpers
//! which return `Err(Overflow)` instead of panicking.

use num_rational::Ratio;
use num_traits::{CheckedAdd, CheckedMul, CheckedSub, Zero};

/// Exact rational number with i64 numerator and denominator.
/// Always in lowest terms, denominator always positive.
pub type Rational = Ratio<i64>;

/// Overflow sentinel returned by checked arithmetic helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overflow;

/// Construct a `Rational` from an integer.
#[inline]
pub fn r(n: i64) -> Rational {
    Rational::from_integer(n)
}

/// Construct a `Rational` from a numerator/denominator pair.
/// Panics if `den == 0`. Normalizes sign and reduces.
#[inline]
pub fn rat(num: i64, den: i64) -> Rational {
    Rational::new(num, den)
}

// ── Checked arithmetic ──────────────────────────────────────────────────────

/// `a + b`, returning `Err(Overflow)` if either intermediate i64 overflows.
pub fn checked_add(a: Rational, b: Rational) -> Result<Rational, Overflow> {
    // Ratio<i64>::checked_add uses num_traits::CheckedAdd on the components.
    a.checked_add(&b).ok_or(Overflow)
}

/// `a - b`, returning `Err(Overflow)` on overflow.
pub fn checked_sub(a: Rational, b: Rational) -> Result<Rational, Overflow> {
    a.checked_sub(&b).ok_or(Overflow)
}

/// `a * b`, returning `Err(Overflow)` on overflow.
pub fn checked_mul(a: Rational, b: Rational) -> Result<Rational, Overflow> {
    a.checked_mul(&b).ok_or(Overflow)
}

/// `a / b`, returning `Err(Overflow)` on overflow or division by zero.
pub fn checked_div(a: Rational, b: Rational) -> Result<Rational, Overflow> {
    if b.is_zero() {
        return Err(Overflow);
    }
    // Division is multiplication by the reciprocal.
    let recip = Rational::new(*b.denom(), *b.numer());
    a.checked_mul(&recip).ok_or(Overflow)
}

#[inline]
fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// `a + k` for integer `k`, using the existing denominator unchanged.
///
/// Because `a` is already reduced, adding an integer preserves the denominator
/// and cannot introduce a new common factor with it.
pub fn checked_add_int(a: Rational, k: i64) -> Option<Rational> {
    let num = i128::from(*a.numer()) + i128::from(k) * i128::from(*a.denom());
    Some(Rational::new_raw(i64::try_from(num).ok()?, *a.denom()))
}

/// `a * k` for integer `k`, with cross-cancellation before multiplication.
pub fn checked_mul_int(a: Rational, k: i64) -> Option<Rational> {
    if k == 0 {
        return Some(Rational::zero());
    }

    let an = i128::from(*a.numer());
    let ad = i128::from(*a.denom());
    let kk = i128::from(k);
    let g = gcd_u128(ad.unsigned_abs(), kk.unsigned_abs()) as i128;

    Some(Rational::new_raw(
        i64::try_from(an * (kk / g)).ok()?,
        i64::try_from(ad / g).ok()?,
    ))
}

/// Exact order of `a·k` and `b·l`, which never overflows.
///
/// Each side is `p/q` with `p = numer·k` exact in `i128` and `q > 0`. Their
/// floors decide unless equal; then the remainders, both below their `i64`
/// denominators, are ordered by an `i128` cross-product.
pub fn cmp_scaled(a: Rational, k: i64, b: Rational, l: i64) -> std::cmp::Ordering {
    let (p1, q1) = (
        i128::from(*a.numer()) * i128::from(k),
        i128::from(*a.denom()),
    );
    let (p2, q2) = (
        i128::from(*b.numer()) * i128::from(l),
        i128::from(*b.denom()),
    );
    p1.div_euclid(q1)
        .cmp(&p2.div_euclid(q2))
        .then_with(|| (p1.rem_euclid(q1) * q2).cmp(&(p2.rem_euclid(q2) * q1)))
}

/// `a / k` for non-zero integer `k`, with cross-cancellation before widening
/// the denominator.
pub fn checked_div_int(a: Rational, k: i64) -> Option<Rational> {
    if k == 0 {
        return None;
    }

    let an = i128::from(*a.numer());
    let ad = i128::from(*a.denom());
    let kk = i128::from(k);
    let g = gcd_u128(an.unsigned_abs(), kk.unsigned_abs()) as i128;
    let mut num = an / g;
    let mut den = ad * (kk / g);
    if den < 0 {
        num = -num;
        den = -den;
    }

    Some(Rational::new_raw(
        i64::try_from(num).ok()?,
        i64::try_from(den).ok()?,
    ))
}

/// `a + b` using i128 intermediates.
///
/// Returns `None` when the fully-reduced result does not fit in `Ratio<i64>`.
pub fn checked_add_wide(a: Rational, b: Rational) -> Option<Rational> {
    let an = *a.numer() as i128;
    let ad = *a.denom() as i128; // positive
    let bn = *b.numer() as i128;
    let bd = *b.denom() as i128; // positive

    // Reduce across denominators first to keep the common denominator small.
    let g = gcd_u128(ad.unsigned_abs(), bd.unsigned_abs()) as i128;
    let lcm = (ad / g) * bd; // positive; fits in i128 for i64 inputs

    let num = an * (bd / g) + bn * (ad / g);

    let g2 = gcd_u128(num.unsigned_abs(), lcm.unsigned_abs()) as i128;
    let (num_f, den_f) = if g2 > 1 {
        (num / g2, lcm / g2)
    } else {
        (num, lcm)
    };

    Some(Rational::new_raw(
        i64::try_from(num_f).ok()?,
        i64::try_from(den_f).ok()?,
    ))
}

/// `a + b`, rounded down to the finest power-of-two denominator that fits
/// `Ratio<i64>` when the exact sum does not. For reporting a lower bound: the
/// rounded value is still one.
///
/// # Panics
///
/// If even the floor of the sum does not fit in `i64`.
pub fn add_rounding_down(a: Rational, b: Rational) -> Rational {
    if let Some(sum) = checked_add_wide(a, b) {
        return sum;
    }
    let floor_at =
        |x: Rational, den: i128| (i128::from(*x.numer()) * den).div_euclid(i128::from(*x.denom()));
    (0..=62)
        .rev()
        .find_map(|k| {
            let den = 1i128 << k;
            let num = i64::try_from(floor_at(a, den) + floor_at(b, den)).ok()?;
            Some(Rational::new(num, den as i64))
        })
        .expect("the floor of the sum fits in i64")
}

/// `a - b` using i128 intermediates (via [`checked_add_wide`] of the negation).
///
/// Returns `None` when the fully-reduced result does not fit in `Ratio<i64>`.
pub fn checked_sub_wide(a: Rational, b: Rational) -> Option<Rational> {
    let neg_b = Rational::new_raw(b.numer().checked_neg()?, *b.denom());
    checked_add_wide(a, neg_b)
}

/// `a * b` using i128 intermediates for cross-cancellation and multiplication.
///
/// Unlike [`checked_mul`], which relies on `num_traits::CheckedMul` and can
/// still overflow on large-but-valid inputs, this function promotes all
/// components to i128 before multiplying and only fails if the **fully
/// reduced** result's numerator or denominator does not fit back in i64.
///
/// Returns `None` when the result is unrepresentable as `Ratio<i64>`.
pub fn checked_mul_wide(a: Rational, b: Rational) -> Option<Rational> {
    let an = *a.numer() as i128;
    let ad = *a.denom() as i128; // always positive
    let bn = *b.numer() as i128;
    let bd = *b.denom() as i128; // always positive

    // Cross-cancel before multiplying to keep values small.
    let g1 = gcd_u128(an.unsigned_abs(), bd.unsigned_abs()) as i128;
    let g2 = gcd_u128(bn.unsigned_abs(), ad.unsigned_abs()) as i128;

    let num = (an / g1) * (bn / g2);
    let den = (ad / g2) * (bd / g1); // positive

    // Reduce the product.
    let g = gcd_u128(num.unsigned_abs(), den.unsigned_abs()) as i128;
    let (num_f, den_f) = if g > 1 {
        (num / g, den / g)
    } else {
        (num, den)
    };

    // Only fail if the reduced result truly does not fit in i64.
    Some(Rational::new_raw(
        i64::try_from(num_f).ok()?,
        i64::try_from(den_f).ok()?,
    ))
}

/// `a / b` using i128 intermediates, same approach as [`checked_mul_wide`].
///
/// Returns `None` when `b` is zero or the reduced result exceeds i64.
pub fn checked_div_wide(a: Rational, b: Rational) -> Option<Rational> {
    if b.is_zero() {
        return None;
    }
    // a / b  =  a * (b_denom / b_numer)
    // Normalize the reciprocal so the denominator is positive
    // (Ratio<i64> invariant required for correct Ord).
    let (bn, bd) = (*b.numer(), *b.denom());
    let recip = if bn < 0 {
        Rational::new_raw(-bd, -bn)
    } else {
        Rational::new_raw(bd, bn)
    };
    checked_mul_wide(a, recip)
}

// ── Rounding helpers ─────────────────────────────────────────────────────────

/// Round `r` toward zero (truncate), returning an integer.
///
/// Used when computing the step size `k`: if exact `k` overflows we round
/// down to keep the result conservative (§3.1 overflow policy 1).
pub fn floor_toward_zero(r: Rational) -> i64 {
    // Ratio::trunc() rounds toward zero for both positive and negative.
    r.trunc().to_integer()
}

/// Round `r` down to the nearest rational with denominator `max_den`,
/// toward zero. Returns the best conservative approximation.
///
/// In practice we never need denominators other than 1 for the `k` rounding
/// policy, but this is provided for completeness.
pub fn round_down(r: Rational, max_den: i64) -> Rational {
    assert!(max_den > 0);
    let num = *r.numer();
    let den = *r.denom();
    // Compute floor(num * max_den / den) / max_den, toward zero.
    // Use i128 to avoid intermediate overflow.
    let scaled_num = (num as i128) * (max_den as i128);
    let scaled_den = den as i128;
    // Truncate toward zero.
    let q = scaled_num / scaled_den;
    Rational::new(q as i64, max_den)
}
