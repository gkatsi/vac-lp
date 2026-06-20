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

use crate::dyadic::Dyadic;
use crate::rational::{
    Rational, checked_add_wide, checked_div_wide, checked_mul_wide, checked_sub_wide,
};
use num_traits::{One, Zero};

/// The numeric contract required of a solver scalar backend.
///
/// The `checked_*` methods return `None` exactly when the mathematically exact
/// result is not representable in the backend (overflow, or — for `Dyadic` —
/// a non-dyadic quotient). They never round.
pub trait Scalar: Copy + PartialOrd + std::fmt::Debug {
    fn zero() -> Self;
    fn one() -> Self;
    fn from_int(n: i64) -> Self;
    fn is_zero(self) -> bool;

    fn checked_add(self, rhs: Self) -> Option<Self>;
    fn checked_sub(self, rhs: Self) -> Option<Self>;
    fn checked_mul(self, rhs: Self) -> Option<Self>;
    fn checked_div(self, rhs: Self) -> Option<Self>;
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
}

/// The scalar backend the solver is compiled against. Selected at compile time:
/// the `dyadic` cargo feature switches it from the exact `Ratio<i64>` reference
/// to the experimental [`Dyadic`] backend. Not yet wired through the solver —
/// this is the switch point for the upcoming port.
#[cfg(not(feature = "dyadic"))]
pub type ActiveScalar = Rational;
#[cfg(feature = "dyadic")]
pub type ActiveScalar = Dyadic;
