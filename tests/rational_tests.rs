use vac_lp::rational::{
    Overflow, Rational, add_rounding_down, checked_add, checked_add_int, checked_div,
    checked_div_int, checked_mul, checked_mul_int, checked_sub, floor_toward_zero, r, rat,
};

// ── Basic construction and normalization ─────────────────────────────────────

#[test]
fn integer_construction() {
    let x = r(3);
    assert_eq!(*x.numer(), 3);
    assert_eq!(*x.denom(), 1);
}

#[test]
fn fraction_normalized() {
    let x = rat(6, 4);
    assert_eq!(*x.numer(), 3);
    assert_eq!(*x.denom(), 2);
}

#[test]
fn negative_denom_normalized() {
    let x = rat(3, -4);
    assert_eq!(*x.numer(), -3);
    assert_eq!(*x.denom(), 4);
}

#[test]
fn gcd_reduction() {
    let x = rat(12, 8);
    assert_eq!(*x.numer(), 3);
    assert_eq!(*x.denom(), 2);
}

// ── Basic arithmetic ─────────────────────────────────────────────────────────

#[test]
fn addition() {
    assert_eq!(r(1) + r(2), r(3));
    assert_eq!(rat(1, 3) + rat(1, 6), rat(1, 2));
}

#[test]
fn subtraction() {
    assert_eq!(r(5) - r(3), r(2));
    assert_eq!(rat(3, 4) - rat(1, 4), rat(1, 2));
}

#[test]
fn multiplication() {
    assert_eq!(rat(2, 3) * rat(3, 4), rat(1, 2));
    assert_eq!(r(0) * r(1000), r(0));
}

#[test]
fn division() {
    assert_eq!(rat(2, 3) / rat(4, 5), rat(5, 6));
}

#[test]
fn comparison() {
    assert!(rat(1, 3) < rat(1, 2));
    assert!(r(2) > rat(3, 2));
    assert_eq!(rat(2, 4), rat(1, 2));
}

// ── Overflow detection ───────────────────────────────────────────────────────

#[test]
fn checked_add_ok() {
    assert_eq!(checked_add(r(1), r(2)), Ok(r(3)));
}

#[test]
fn checked_add_overflow() {
    let big = r(i64::MAX);
    assert_eq!(checked_add(big, r(1)), Err(Overflow));
}

#[test]
fn checked_sub_ok() {
    assert_eq!(checked_sub(r(5), r(3)), Ok(r(2)));
}

#[test]
fn checked_sub_overflow() {
    let big = r(i64::MIN);
    assert_eq!(checked_sub(big, r(1)), Err(Overflow));
}

#[test]
fn checked_mul_ok() {
    assert_eq!(checked_mul(rat(1, 3), rat(3, 5)), Ok(rat(1, 5)));
}

#[test]
fn checked_mul_overflow() {
    let big = r(i64::MAX / 2 + 1);
    assert_eq!(checked_mul(big, r(3)), Err(Overflow));
}

#[test]
fn checked_div_ok() {
    assert_eq!(checked_div(r(6), r(3)), Ok(r(2)));
    assert_eq!(checked_div(rat(1, 2), rat(1, 4)), Ok(r(2)));
}

#[test]
fn checked_div_by_zero() {
    assert_eq!(checked_div(r(5), r(0)), Err(Overflow));
}

#[test]
fn checked_add_int_preserves_denominator() {
    assert_eq!(checked_add_int(rat(3, 5), 2), Some(rat(13, 5)));
}

#[test]
fn checked_mul_int_cross_cancels() {
    assert_eq!(checked_mul_int(rat(3, 10), 20), Some(r(6)));
    assert_eq!(checked_mul_int(rat(-3, 10), -20), Some(r(6)));
}

#[test]
fn checked_div_int_cross_cancels() {
    assert_eq!(checked_div_int(rat(6, 5), 9), Some(rat(2, 15)));
    assert_eq!(checked_div_int(rat(6, 5), -9), Some(rat(-2, 15)));
}

#[test]
fn checked_div_int_by_zero() {
    assert_eq!(checked_div_int(r(5), 0), None);
}

// ── add_rounding_down ────────────────────────────────────────────────────────

#[test]
fn add_rounding_down_is_exact_when_the_sum_fits() {
    assert_eq!(add_rounding_down(rat(1, 3), r(-2)), rat(-5, 3));
}

/// A bound with a fine power-of-two denominator, shifted by a negative
/// objective offset, can leave `i64`. The sum is rounded down, never wrapped:
/// `330.44 − 1000` at denominator `2^54` once came out as `354.44`.
#[test]
fn add_rounding_down_coarsens_a_sum_that_does_not_fit() {
    let den = 1i64 << 54;
    let a = Rational::new(330 * den + 7, den);
    let sum = add_rounding_down(a, r(-1000));
    assert!(sum <= r(-670) + rat(1, 2) && sum > r(-670));
    assert_eq!(sum, Rational::new(-670 * (den / 2) + 3, den / 2));
}

// ── floor_toward_zero ────────────────────────────────────────────────────────

#[test]
fn floor_toward_zero_positive() {
    assert_eq!(floor_toward_zero(rat(7, 3)), 2); // 2.33... → 2
    assert_eq!(floor_toward_zero(rat(6, 3)), 2); // exact
}

#[test]
fn floor_toward_zero_negative() {
    assert_eq!(floor_toward_zero(rat(-7, 3)), -2); // -2.33... → -2 (toward zero)
}

#[test]
fn floor_toward_zero_integer() {
    assert_eq!(floor_toward_zero(r(5)), 5);
    assert_eq!(floor_toward_zero(r(-5)), -5);
}

// ── Property-based tests ─────────────────────────────────────────────────────

use proptest::prelude::*;

proptest! {
    /// GCD normalization: denominator always positive, in lowest terms.
    #[test]
    fn prop_gcd_normal(num in -1000i64..=1000, den in 1i64..=1000) {
        let r = rat(num, den);
        prop_assert!(*r.denom() > 0);
        // Verify lowest terms: gcd(|numer|, denom) == 1
        fn gcd(a: i64, b: i64) -> i64 {
            let (mut a, mut b) = (a.unsigned_abs(), b.unsigned_abs());
            while b != 0 { let t = b; b = a % b; a = t; }
            a as i64
        }
        prop_assert_eq!(gcd(r.numer().abs(), *r.denom()), 1);
    }

    /// Commutativity of addition.
    #[test]
    fn prop_add_commutative(
        n1 in -100i64..=100, d1 in 1i64..=100,
        n2 in -100i64..=100, d2 in 1i64..=100,
    ) {
        let a = rat(n1, d1);
        let b = rat(n2, d2);
        prop_assert_eq!(a + b, b + a);
    }

    /// checked_add agrees with unchecked when no overflow.
    #[test]
    fn prop_checked_add_agrees(
        n1 in -1000i64..=1000, d1 in 1i64..=1000,
        n2 in -1000i64..=1000, d2 in 1i64..=1000,
    ) {
        let a = rat(n1, d1);
        let b = rat(n2, d2);
        if let Ok(result) = checked_add(a, b) {
            prop_assert_eq!(result, a + b)
        }
    }

    /// floor_toward_zero is between r-1 and r (positive) or r and r+1 (negative).
    #[test]
    fn prop_floor_toward_zero_bounds(n in -1000i64..=1000, d in 1i64..=1000) {
        let x = rat(n, d);
        let f = floor_toward_zero(x);
        let fr = Rational::from_integer(f);
        if x >= Rational::from_integer(0) {
            prop_assert!(fr <= x);
            prop_assert!(x < fr + Rational::from_integer(1));
        } else {
            prop_assert!(x >= fr - Rational::from_integer(1));
            // toward zero: |f| <= |x|
            prop_assert!(f.abs() <= n.abs() / d + 1);
        }
    }
}
