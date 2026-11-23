//! `Scalar`: the narrow numeric contract the solver requires of its arithmetic
//! backend (§3.1, scalar-backend exploration).
//!
//! The goal is to let the solver be swapped between the exact `Ratio<i64>`
//! backend (the reference / oracle) and a faster [`Dyadic`](crate::dyadic::Dyadic)
//! backend at compile time, *without* threading a numeric generic through every
//! module. This trait captures only the operations the algorithm actually needs,
//! and crucially uses **representability-aware** (`Option`-returning) arithmetic:
//! a `None` means "the exact result is not representable in this backend", which
//! the algorithm already knows how to handle (block / reduce the step). No
//! operation rounds silently, so every backend preserves the load-bearing
//! invariant `δ_∅ ≤ LP_opt` by the same reasoning.
//!
//! Both `Ratio<i64>` and `Dyadic` implement `Scalar`, so differential tests can
//! treat the rational backend as an exact oracle for the dyadic one.

use crate::dyadic::{Dyadic, DyadicQuotient};
use crate::rational::{
    Rational, checked_add, checked_add_int, checked_add_wide, checked_div, checked_div_int,
    checked_div_wide, checked_mul, checked_mul_int, checked_mul_wide, checked_sub_wide,
    floor_toward_zero, round_down,
};
use num_traits::{One, Signed, ToPrimitive, Zero};
use std::ops::{Add, AddAssign, Mul, Neg, Sub, SubAssign};

/// The numeric contract required of a solver scalar backend.
///
/// Infix operators (`+ - *`, unary `-`, `+= -=`) are the "guaranteed
/// representable" path: like `Ratio<i64>` arithmetic, they panic if the exact
/// result does not fit. The `checked_*` methods are the disciplined path: they
/// return `None` exactly when the mathematically exact result is not
/// representable in the backend (overflow, or — for `Dyadic` — a non-dyadic
/// quotient), and never round. The algorithm's exactness guarantee lives in
/// using `checked_*` (and blocking on `None`) everywhere a non-representable
/// value could otherwise arise.
///
/// Division is deliberately **not** among the infix operators. It is the one
/// operation whose result routinely escapes a backend — every non-dyadic
/// quotient does, and so does any quotient at the bottom of the exponent range
/// — so there is no "guaranteed representable" division to offer. Callers use
/// [`Scalar::checked_div`] / [`Scalar::checked_div_int`] and handle `None`.
pub trait Scalar:
    Copy
    + Ord
    + std::fmt::Debug
    + std::fmt::Display
    + From<i64>
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Neg<Output = Self>
    + AddAssign
    + SubAssign
{
    fn zero() -> Self;
    fn one() -> Self;
    fn from_int(n: i64) -> Self;
    fn is_zero(self) -> bool;

    /// `-1`, `0`, or `+1` according to sign.
    fn signum(self) -> i32;
    /// Truncate toward zero to an integer (may panic if it does not fit `i64`).
    fn floor_toward_zero(self) -> i64;
    /// Approximate value as `f64` (display / diagnostics only).
    fn to_f64(self) -> f64;

    /// An `f64` guaranteed to be **≥ `|self|`**.
    ///
    /// Unlike [`to_f64`](Scalar::to_f64), whose rounding direction is
    /// unspecified, this rounds outward, which makes it sound as a filter:
    /// `a.abs_upper_f64() < b.lower_f64()` *proves* `|a| < b`, so a caller may
    /// skip the exact comparison whenever it holds. The converse is not claimed
    /// — a filter that does not fire says nothing and the exact test must run.
    fn abs_upper_f64(self) -> f64;

    /// An `f64` guaranteed to be **≤ `self`**. The other half of the filter
    /// described on [`abs_upper_f64`](Scalar::abs_upper_f64).
    fn lower_f64(self) -> f64;

    /// Exact value as `Ratio<i64>`, or `None` if it does not fit.
    fn to_rational(self) -> Option<Rational>;
    /// Exact value of `num/den`, or `None` if not representable in this backend.
    fn try_from_ratio(num: i64, den: i64) -> Option<Self>;
    /// Exact value of `r`, or `None` if `r` is not representable in this backend.
    /// For `Rational` this is the identity (always `Some`); for `Dyadic` it
    /// fails when `r`'s reduced denominator is not a power of two. This is the
    /// single representability test the EPT precheck uses to decide whether a
    /// computed reduced cost can be stored or the variable must be blocked.
    fn from_rational(r: Rational) -> Option<Self>;
    /// Round an exact (rational) target step **down toward zero** to the
    /// coarsest step this backend can represent. For `Rational` this is the
    /// identity (every rational is representable); for `Dyadic` it returns the
    /// largest power-of-two-denominator value `≤ target_k`, i.e. the coarsest
    /// dyadic step, which keeps the applied reduced-cost updates dyadic.
    /// `target_k` is assumed positive.
    fn coarsen_step_toward_zero(target_k: Rational) -> Rational;
    /// The largest multiple of `2^-p` that is `<= self` (`p` capped at 62);
    /// `self` when it already lies on that grid. It only lowers a value, so it
    /// is how a lower bound is rounded (`ReducedCosts::bound_plus`).
    fn floor_to_grid(self, p: u32) -> Option<Self>;
    /// The largest multiple of `2^-p` that is `<= r`, as a backend value.
    fn floor_rational_to_grid(r: Rational, p: u32) -> Option<Self>;

    fn checked_add(self, rhs: Self) -> Option<Self>;
    fn checked_sub(self, rhs: Self) -> Option<Self>;
    fn checked_mul(self, rhs: Self) -> Option<Self>;
    fn checked_div(self, rhs: Self) -> Option<Self>;

    /// Exact `self / denom` as a `Ratio<i64>`, or `None` when the reduced
    /// quotient does not fit. Distinct from [`checked_div`](Scalar::checked_div),
    /// which yields a backend value and so fails on every non-dyadic quotient:
    /// this always yields a rational, as the breakpoint sweep requires. The
    /// `Dyadic` implementation reduces via an i64 gcd of the two significands
    /// rather than `Ratio<i64>`'s i128 gcd.
    fn checked_ratio(self, denom: Self) -> Option<Rational>;

    /// An exact quotient of two backend values, ordered by value: what the
    /// breakpoint sweep sorts and compares, and divides only for the step it
    /// chooses.
    type Quotient: Copy + Ord + std::fmt::Debug;
    /// `self / denom` for `denom > 0`, or `None` when it cannot be formed. The
    /// `Rational` implementation divides (the narrow `checked_ratio`); the
    /// `Dyadic` one keeps the pair, so it fails only on a non-positive `denom`.
    fn quotient(self, denom: Self) -> Option<Self::Quotient>;
    /// The quotient's value, or `None` when it does not fit `Ratio<i64>`.
    fn quotient_to_rational(q: Self::Quotient) -> Option<Rational>;
    /// Sign of the quotient: -1, 0 or 1.
    fn quotient_signum(q: Self::Quotient) -> i32;
    /// An `f64` within `3·2^-53` of the quotient, relatively (see
    /// `ept::cmp_breakpoints` for the order it filters).
    fn quotient_approx(q: Self::Quotient) -> f64;

    fn checked_add_int(self, k: i64) -> Option<Self>;
    fn checked_mul_int(self, k: i64) -> Option<Self>;
    /// Exact order of the products `self·k` and `other·l`, which never
    /// overflows.
    fn cmp_scaled(self, k: i64, other: Self, l: i64) -> std::cmp::Ordering;
    fn checked_div_int(self, k: i64) -> Option<Self>;

    /// Narrow checked arithmetic: for `Rational` these use the component-wise
    /// `Ratio` checked ops, which may report overflow on a large-but-reducible
    /// result (the historical behaviour of conflict analysis). For `Dyadic`,
    /// which has only one representability notion, they are identical to the
    /// `checked_*` methods above. Returns `None` on overflow / non-representable.
    fn checked_add_narrow(self, rhs: Self) -> Option<Self>;
    fn checked_mul_narrow(self, rhs: Self) -> Option<Self>;
    fn checked_div_narrow(self, rhs: Self) -> Option<Self>;
    /// `self / rhs`, exact when the backend can hold the quotient, and
    /// otherwise rounded toward zero to `bits` significant bits. `Rational`
    /// is exact or `None`, like `checked_div_narrow`.
    fn checked_div_toward_zero(self, rhs: Self, bits: u32) -> Option<Self>;
    /// As [`Self::checked_div_toward_zero`], rounded away from zero.
    fn checked_div_away_from_zero(self, rhs: Self, bits: u32) -> Option<Self>;
}

/// The largest multiple of `2^-p` that is `<= r` (`p` capped at 62), or
/// `None` when its numerator does not fit `i64`.
fn floor_rational_to_grid(r: Rational, p: u32) -> Option<Rational> {
    let p = p.min(62);
    let scaled = i128::from(*r.numer()) << p;
    let q = scaled.div_euclid(i128::from(*r.denom()));
    Some(Rational::new(i64::try_from(q).ok()?, 1i64 << p))
}

impl Scalar for Rational {
    #[inline]
    fn zero() -> Self {
        <Rational as Zero>::zero()
    }
    #[inline]
    fn one() -> Self {
        <Rational as One>::one()
    }
    #[inline]
    fn from_int(n: i64) -> Self {
        Rational::from_integer(n)
    }
    #[inline]
    fn is_zero(self) -> bool {
        <Rational as Zero>::is_zero(&self)
    }
    #[inline]
    fn signum(self) -> i32 {
        if self.is_positive() {
            1
        } else if self.is_negative() {
            -1
        } else {
            0
        }
    }
    #[inline]
    fn floor_toward_zero(self) -> i64 {
        floor_toward_zero(self)
    }
    #[inline]
    fn to_f64(self) -> f64 {
        ToPrimitive::to_f64(&self).expect("rational fits in f64")
    }
    #[inline]
    fn abs_upper_f64(self) -> f64 {
        // Three roundings (numerator, denominator, quotient), each at most half
        // an ulp, so two outward steps dominate the error.
        let q = (self.numer().unsigned_abs() as f64) / (self.denom().unsigned_abs() as f64);
        q.next_up().next_up()
    }
    #[inline]
    fn lower_f64(self) -> f64 {
        let q = (*self.numer() as f64) / (*self.denom() as f64);
        q.next_down().next_down()
    }
    #[inline]
    fn to_rational(self) -> Option<Rational> {
        Some(self)
    }
    #[inline]
    fn try_from_ratio(num: i64, den: i64) -> Option<Self> {
        if den == 0 {
            None
        } else {
            Some(Rational::new(num, den))
        }
    }
    #[inline]
    fn from_rational(r: Rational) -> Option<Self> {
        Some(r)
    }
    #[inline]
    fn coarsen_step_toward_zero(target_k: Rational) -> Rational {
        target_k
    }
    fn floor_to_grid(self, p: u32) -> Option<Self> {
        floor_rational_to_grid(self, p)
    }
    fn floor_rational_to_grid(r: Rational, p: u32) -> Option<Self> {
        floor_rational_to_grid(r, p)
    }
    #[inline]
    fn checked_add(self, rhs: Self) -> Option<Self> {
        checked_add_wide(self, rhs)
    }
    #[inline]
    fn checked_sub(self, rhs: Self) -> Option<Self> {
        checked_sub_wide(self, rhs)
    }
    #[inline]
    fn checked_mul(self, rhs: Self) -> Option<Self> {
        checked_mul_wide(self, rhs)
    }
    #[inline]
    fn checked_div(self, rhs: Self) -> Option<Self> {
        checked_div_wide(self, rhs)
    }
    #[inline]
    fn checked_ratio(self, denom: Self) -> Option<Rational> {
        // The narrow `Ratio<i64>` checked division — identical to the sweep's
        // historical breakpoint division on this backend.
        num_traits::CheckedDiv::checked_div(&self, &denom)
    }
    type Quotient = RationalQuotient;
    #[inline]
    fn quotient(self, denom: Self) -> Option<RationalQuotient> {
        self.checked_ratio(denom).map(RationalQuotient)
    }
    #[inline]
    fn quotient_to_rational(q: RationalQuotient) -> Option<Rational> {
        Some(q.0)
    }
    #[inline]
    fn quotient_signum(q: RationalQuotient) -> i32 {
        Scalar::signum(q.0)
    }
    #[inline]
    fn quotient_approx(q: RationalQuotient) -> f64 {
        // Each part rounds once on conversion and the division once more.
        *q.0.numer() as f64 / *q.0.denom() as f64
    }
    #[inline]
    fn checked_add_int(self, k: i64) -> Option<Self> {
        checked_add_int(self, k)
    }
    #[inline]
    fn checked_mul_int(self, k: i64) -> Option<Self> {
        checked_mul_int(self, k)
    }
    #[inline]
    fn cmp_scaled(self, k: i64, other: Self, l: i64) -> std::cmp::Ordering {
        crate::rational::cmp_scaled(self, k, other, l)
    }
    #[inline]
    fn checked_div_int(self, k: i64) -> Option<Self> {
        checked_div_int(self, k)
    }
    #[inline]
    fn checked_add_narrow(self, rhs: Self) -> Option<Self> {
        checked_add(self, rhs).ok()
    }
    #[inline]
    fn checked_mul_narrow(self, rhs: Self) -> Option<Self> {
        checked_mul(self, rhs).ok()
    }
    #[inline]
    fn checked_div_narrow(self, rhs: Self) -> Option<Self> {
        checked_div(self, rhs).ok()
    }
    #[inline]
    fn checked_div_toward_zero(self, rhs: Self, _bits: u32) -> Option<Self> {
        checked_div(self, rhs).ok()
    }
    #[inline]
    fn checked_div_away_from_zero(self, rhs: Self, _bits: u32) -> Option<Self> {
        checked_div(self, rhs).ok()
    }
}

impl Scalar for Dyadic {
    #[inline]
    fn zero() -> Self {
        Dyadic::zero()
    }
    #[inline]
    fn one() -> Self {
        Dyadic::one()
    }
    #[inline]
    fn from_int(n: i64) -> Self {
        Dyadic::from_int(n)
    }
    #[inline]
    fn is_zero(self) -> bool {
        Dyadic::is_zero(self)
    }
    #[inline]
    fn signum(self) -> i32 {
        Dyadic::signum(self) as i32
    }
    #[inline]
    fn floor_toward_zero(self) -> i64 {
        Dyadic::floor_toward_zero(self)
    }
    #[inline]
    fn to_f64(self) -> f64 {
        Dyadic::to_f64(self)
    }
    #[inline]
    fn abs_upper_f64(self) -> f64 {
        Dyadic::abs_upper_f64(self)
    }
    #[inline]
    fn lower_f64(self) -> f64 {
        Dyadic::lower_f64(self)
    }
    #[inline]
    fn to_rational(self) -> Option<Rational> {
        Dyadic::to_rational(self)
    }
    #[inline]
    fn try_from_ratio(num: i64, den: i64) -> Option<Self> {
        Dyadic::try_from_ratio(num, den)
    }
    #[inline]
    fn from_rational(r: Rational) -> Option<Self> {
        Dyadic::from_rational_exact(r)
    }
    fn floor_to_grid(self, p: u32) -> Option<Self> {
        self.floor_to_exp(-(p.min(62) as i16))
    }
    fn floor_rational_to_grid(r: Rational, p: u32) -> Option<Self> {
        Dyadic::from_rational_exact(floor_rational_to_grid(r, p)?)
    }
    fn coarsen_step_toward_zero(target_k: Rational) -> Rational {
        let zero = <Rational as Zero>::zero();
        if target_k <= zero {
            return target_k;
        }
        // Coarsest = smallest power-of-two denominator that still yields a
        // positive floor. Scanning from p = 0 picks the largest such step.
        for p in 0..=62u32 {
            let cand = round_down(target_k, 1i64 << p);
            if cand > zero {
                return cand;
            }
        }
        target_k
    }
    #[inline]
    fn checked_add(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_add(self, rhs)
    }
    #[inline]
    fn checked_sub(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_sub(self, rhs)
    }
    #[inline]
    fn checked_mul(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_mul(self, rhs)
    }
    #[inline]
    fn checked_div(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_div(self, rhs)
    }
    #[inline]
    fn checked_ratio(self, denom: Self) -> Option<Rational> {
        Dyadic::checked_ratio(self, denom)
    }
    type Quotient = DyadicQuotient;
    #[inline]
    fn quotient(self, denom: Self) -> Option<DyadicQuotient> {
        DyadicQuotient::new(self, denom)
    }
    #[inline]
    fn quotient_to_rational(q: DyadicQuotient) -> Option<Rational> {
        q.to_rational()
    }
    #[inline]
    fn quotient_signum(q: DyadicQuotient) -> i32 {
        q.signum()
    }
    #[inline]
    fn quotient_approx(q: DyadicQuotient) -> f64 {
        q.approx()
    }
    #[inline]
    fn checked_add_int(self, k: i64) -> Option<Self> {
        Dyadic::checked_add_int(self, k)
    }
    #[inline]
    fn checked_mul_int(self, k: i64) -> Option<Self> {
        Dyadic::checked_mul_int(self, k)
    }
    #[inline]
    fn cmp_scaled(self, k: i64, other: Self, l: i64) -> std::cmp::Ordering {
        crate::dyadic::cmp_products(self, Dyadic::from_int(k), other, Dyadic::from_int(l))
    }
    #[inline]
    fn checked_div_int(self, k: i64) -> Option<Self> {
        Dyadic::checked_div_int(self, k)
    }
    #[inline]
    fn checked_add_narrow(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_add(self, rhs)
    }
    #[inline]
    fn checked_mul_narrow(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_mul(self, rhs)
    }
    #[inline]
    fn checked_div_narrow(self, rhs: Self) -> Option<Self> {
        Dyadic::checked_div(self, rhs)
    }
    #[inline]
    fn checked_div_toward_zero(self, rhs: Self, bits: u32) -> Option<Self> {
        Dyadic::checked_div_toward_zero(self, rhs, bits)
    }
    #[inline]
    fn checked_div_away_from_zero(self, rhs: Self, bits: u32) -> Option<Self> {
        Dyadic::checked_div_away_from_zero(self, rhs, bits)
    }
}

/// A `Ratio<i64>` quotient ordered by an `i128` cross-product. `Ratio`'s own
/// `Ord` avoids overflow with a continued-fraction recursion, which is costly
/// and dominated the breakpoint sort; the ratio is normalized with a positive
/// denominator, so the cross-product (an `i64 × i64` product never overflows
/// `i128`) gives the same order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RationalQuotient(Rational);

impl Ord for RationalQuotient {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let lhs = *self.0.numer() as i128 * *other.0.denom() as i128;
        let rhs = *other.0.numer() as i128 * *self.0.denom() as i128;
        lhs.cmp(&rhs)
    }
}

impl PartialOrd for RationalQuotient {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The scalar backend the solver is compiled against. Selected at compile time:
/// the `dyadic` cargo feature switches it from the exact `Ratio<i64>` reference
/// to the experimental [`Dyadic`] backend. Not yet wired through the solver —
/// this is the switch point for the upcoming port.
#[cfg(not(feature = "dyadic"))]
pub type ActiveScalar = Rational;
#[cfg(feature = "dyadic")]
pub type ActiveScalar = Dyadic;

/// `⌊log2 x⌋` for `x > 0`, `None` otherwise. Monotone in `x`, which is all
/// the θ schedule's buckets need of it.
#[cfg(feature = "dyadic")]
pub fn log2_floor(x: ActiveScalar) -> Option<i32> {
    let base = x.base();
    (base > 0).then(|| i32::from(x.exp()) + 63 - base.leading_zeros() as i32)
}

/// `⌊log2 x⌋` for `x > 0`, `None` otherwise. Monotone in `x`, which is all
/// the θ schedule's buckets need of it.
#[cfg(not(feature = "dyadic"))]
pub fn log2_floor(x: ActiveScalar) -> Option<i32> {
    let (n, d) = (*x.numer(), *x.denom());
    if n <= 0 || d <= 0 {
        return None;
    }
    // The difference of the bit lengths is ⌊log2⌋ or one more.
    let bits = |v: i64| 64 - v.leading_zeros() as i32;
    let k = bits(n) - bits(d);
    let (n, d) = (i128::from(n), i128::from(d));
    let reaches = if k >= 0 { n >= d << k } else { n << -k >= d };
    Some(if reaches { k } else { k - 1 })
}

/// Name of the backend this build selected, for anything that reports which
/// binary it is looking at.
///
/// The two backends produce different bounds, different trajectories and
/// different tick counts from the same source, and nothing about a binary's
/// path says which one it is. A measurement taken against the wrong one is
/// wrong in ways that read as a real result — a changed trajectory, a shifted
/// rate — so every tool that is handed a binary should say what it found.
#[cfg(feature = "dyadic")]
pub const BACKEND_NAME: &str = "dyadic";
#[cfg(not(feature = "dyadic"))]
pub const BACKEND_NAME: &str = "rational";

/// Construct the active backend's value for integer `n`. The `ActiveScalar`
/// analogue of [`crate::rational::r`], for backend-agnostic tests: on the
/// default (`Rational`) backend it is identical to `r(n)`; under `--features
/// dyadic` it yields the dyadic integer.
pub fn a(n: i64) -> ActiveScalar {
    ActiveScalar::from_int(n)
}

/// Construct the active backend's value for `num/den`. The `ActiveScalar`
/// analogue of [`crate::rational::rat`]: identical to `rat(num, den)` on the
/// `Rational` backend; under `--features dyadic` it **panics** if `num/den` is
/// not dyadic (a non-power-of-two reduced denominator), which flags a test whose
/// expected value the dyadic backend cannot represent.
pub fn ar(num: i64, den: i64) -> ActiveScalar {
    ActiveScalar::try_from_ratio(num, den).expect("ratio representable in active backend")
}
