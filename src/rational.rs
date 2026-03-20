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
