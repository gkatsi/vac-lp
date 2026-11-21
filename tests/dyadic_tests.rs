//! Differential tests for the dyadic scalar backend against the exact
//! `Ratio<i64>` oracle, plus a synthetic "blocking rate" measurement.
//!
//! The contract under test: whenever a dyadic op returns `Some`, the result is
//! *exactly* the rational result. `None` means "not representable in this
//! backend" — for `+`, `-`, `*` that is overflow (rare in range); for `/` it is
//! also the non-dyadic-quotient case, which is the cost the backend study cares
//! about. None of this rounds.

use num_bigint::BigInt;
use proptest::prelude::*;
use vac_lp::dyadic::{Dyadic, DyadicQuotient, cmp_products};
use vac_lp::rational::{
    Rational, checked_add_wide, checked_div_wide, checked_mul_wide, floor_toward_zero,
};
use vac_lp::scalar::Scalar;

/// Generated values stay in a range where both the operands and the results of
/// `+`/`-`/`*`/exact `/` convert back to `Ratio<i64>` without overflow, so the
/// oracle comparison is always well-defined.
fn dyadic_strategy() -> impl Strategy<Value = Dyadic> {
    (-2000i64..=2000, -12i16..=12).prop_map(|(base, exp)| Dyadic::new(base, exp).unwrap())
}

/// Values across the whole representable range: full-width significands and
/// the extremes of the exponent, where an aligned product no longer fits `i128`.
fn wide_dyadic_strategy() -> impl Strategy<Value = Dyadic> {
    (any::<i64>(), -62i16..=62)
        .prop_filter_map("fits Ratio<i64>", |(base, exp)| Dyadic::new(base, exp))
}

/// `a·b` as an exact big integer scaled by `2^-shift`.
fn big_product(a: Dyadic, b: Dyadic, shift: i32) -> BigInt {
    let m = BigInt::from(a.base()) * BigInt::from(b.base());
    m << (a.exp() as i32 + b.exp() as i32 - shift) as usize
}

fn is_canonical(d: Dyadic) -> bool {
    if d.base() == 0 {
        d.exp() == 0
    } else {
        d.base() % 2 != 0
    }
}

#[test]
fn add_normalizes_before_narrowing_intermediate_sum() {
    let a = Dyadic::new(4_611_686_018_427_387_903, -62).unwrap();
    let b = Dyadic::new(9_223_372_036_854_775_807, -62).unwrap();

    assert_eq!(
        a.checked_add(b),
        Dyadic::new(6_917_529_027_641_081_855, -61)
    );
}

proptest! {
    #[test]
    fn new_is_canonical(base in -100_000i64..=100_000, exp in -50i16..=50) {
        if let Some(d) = Dyadic::new(base, exp) {
            prop_assert!(is_canonical(d));
        }
    }

    #[test]
    fn from_int_roundtrips(n in -1_000_000i64..=1_000_000) {
        let d = Dyadic::from_int(n);
        prop_assert!(is_canonical(d));
        prop_assert_eq!(d.to_rational().unwrap(), Rational::from_integer(n));
    }

    #[test]
    fn to_from_rational_roundtrips(d in dyadic_strategy()) {
        let r = d.to_rational().unwrap();
        prop_assert_eq!(Dyadic::from_rational_exact(r).unwrap(), d);
    }

    #[test]
    fn add_matches_oracle(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        if let Some(c) = a.checked_add(b) {
            prop_assert!(is_canonical(c));
            prop_assert_eq!(c.to_rational().unwrap(), checked_add_wide(ar, br).unwrap());
        }
    }

    #[test]
    fn sub_matches_oracle(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        if let Some(c) = a.checked_sub(b) {
            prop_assert!(is_canonical(c));
            // a - b == a + (-b)
            let neg_br = Rational::new(-*br.numer(), *br.denom());
            prop_assert_eq!(c.to_rational().unwrap(), checked_add_wide(ar, neg_br).unwrap());
        }
    }

    #[test]
    fn mul_matches_oracle(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        if let Some(c) = a.checked_mul(b) {
            prop_assert!(is_canonical(c));
            prop_assert_eq!(c.to_rational().unwrap(), checked_mul_wide(ar, br).unwrap());
        }
    }

    #[test]
    fn div_matches_oracle_when_representable(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        match a.checked_div(b) {
            Some(c) => {
                prop_assert!(is_canonical(c));
                prop_assert_eq!(c.to_rational().unwrap(), checked_div_wide(ar, br).unwrap());
            }
            None => {
                // None is allowed only for div-by-zero or a genuinely non-dyadic
                // quotient — never a silently-wrong answer.
                prop_assert!(b.is_zero() || !is_dyadic(checked_div_wide(ar, br)));
            }
        }
    }

    #[test]
    fn checked_ratio_matches_oracle(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        // Unlike `checked_div`, `checked_ratio` yields the exact rational
        // quotient (never non-dyadic-`None`), so its oracle is the exact wide
        // division: `Some` exactly when the reduced quotient fits `Ratio<i64>`.
        match a.checked_ratio(b) {
            Some(q) => {
                prop_assert_eq!(q, checked_div_wide(ar, br).unwrap());
            }
            None => {
                prop_assert!(b.is_zero() || checked_div_wide(ar, br).is_none());
            }
        }
    }

    #[test]
    fn cmp_products_matches_big_integers(
        a in wide_dyadic_strategy(),
        b in wide_dyadic_strategy(),
        c in wide_dyadic_strategy(),
        d in wide_dyadic_strategy(),
    ) {
        let shift = (a.exp() as i32 + b.exp() as i32).min(c.exp() as i32 + d.exp() as i32);
        prop_assert_eq!(
            cmp_products(a, b, c, d),
            big_product(a, b, shift).cmp(&big_product(c, d, shift))
        );
    }

    #[test]
    fn quotient_order_matches_oracle(
        a in dyadic_strategy(),
        b in dyadic_strategy(),
        c in dyadic_strategy(),
        d in dyadic_strategy(),
    ) {
        let (Some(p), Some(q)) = (DyadicQuotient::new(a, b), DyadicQuotient::new(c, d)) else {
            return Ok(());
        };
        let pr = checked_div_wide(a.to_rational().unwrap(), b.to_rational().unwrap()).unwrap();
        let qr = checked_div_wide(c.to_rational().unwrap(), d.to_rational().unwrap()).unwrap();
        prop_assert_eq!(p.cmp(&q), pr.cmp(&qr));
        prop_assert_eq!(p.to_rational(), Some(pr));
    }

    #[test]
    fn ordering_matches_oracle(a in dyadic_strategy(), b in dyadic_strategy()) {
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());
        prop_assert_eq!(a.cmp(&b), ar.cmp(&br));
    }

    // ── Scalar-trait surface differential checks ──────────────────────────────

    #[test]
    fn scalar_signum_matches_oracle(a in dyadic_strategy()) {
        let ar = a.to_rational().unwrap();
        prop_assert_eq!(Scalar::signum(a), Scalar::signum(ar));
    }

    #[test]
    fn scalar_floor_matches_oracle(a in dyadic_strategy()) {
        let ar = a.to_rational().unwrap();
        prop_assert_eq!(Scalar::floor_toward_zero(a), floor_toward_zero(ar));
    }

    #[test]
    fn scalar_checked_int_ops_match_oracle(a in dyadic_strategy(), k in -2000i64..=2000) {
        let ar = a.to_rational().unwrap();
        // add_int / mul_int are closed over dyadics; when dyadic says Some it
        // must equal the rational oracle.
        if let Some(c) = Scalar::checked_add_int(a, k) {
            prop_assert_eq!(c.to_rational().unwrap(), ar + Rational::from_integer(k));
        }
        if let Some(c) = Scalar::checked_mul_int(a, k) {
            prop_assert_eq!(c.to_rational().unwrap(), ar * Rational::from_integer(k));
        }
        if k != 0 {
            match Scalar::checked_div_int(a, k) {
                Some(c) => prop_assert_eq!(
                    c.to_rational().unwrap(),
                    ar / Rational::from_integer(k)
                ),
                None => prop_assert!(!is_dyadic(Some(ar / Rational::from_integer(k)))),
            }
        }
    }

    #[test]
    fn scalar_infix_matches_checked(a in dyadic_strategy(), b in dyadic_strategy()) {
        // The infix operators are the "guaranteed representable" path: whenever
        // checked_* is Some, the operator must produce the same value.
        if let Some(c) = a.checked_add(b) {
            prop_assert_eq!(a + b, c);
        }
        if let Some(c) = a.checked_sub(b) {
            prop_assert_eq!(a - b, c);
        }
        if let Some(c) = a.checked_mul(b) {
            prop_assert_eq!(a * b, c);
        }
        // Division has no infix counterpart: it is the one operation whose exact
        // result routinely escapes the backend, so `checked_div` is the only way
        // to spell it.
        prop_assert_eq!(-a, a.checked_neg().unwrap());
    }

    /// The soundness contract of the reduced-cost fixing filter: the scan skips
    /// the exact comparison whenever the two `f64` bounds separate, so a
    /// separation must imply the exact inequality. Only this direction matters
    /// — a filter that fails to separate merely costs the exact test.
    #[test]
    fn f64_bounds_never_separate_a_pair_that_is_not_ordered(
        a in dyadic_strategy(),
        b in dyadic_strategy(),
    ) {
        if a.abs_upper_f64() < b.lower_f64() {
            let abs_a = if a.signum() < 0 { -a } else { a };
            prop_assert!(abs_a < b);
        }
    }

    #[test]
    fn rational_f64_bounds_never_separate_a_pair_that_is_not_ordered(
        an in -100_000i64..=100_000, ad in 1i64..=1_000,
        bn in -100_000i64..=100_000, bd in 1i64..=1_000,
    ) {
        let (a, b) = (Rational::new(an, ad), Rational::new(bn, bd));
        if Scalar::abs_upper_f64(a) < Scalar::lower_f64(b) {
            let abs_a = if an < 0 { -a } else { a };
            prop_assert!(abs_a < b);
        }
    }
}

#[test]
fn f64_bounds_round_outward_past_the_significand() {
    // 2^53 + 1 is the smallest odd integer no `f64` holds, and round-to-nearest
    // takes it *down* to 2^53. An upper bound that inherited that rounding
    // would understate the magnitude, which is exactly the direction the fixing
    // filter cannot tolerate.
    let n = (1i64 << 53) + 1;
    let d = Dyadic::from_int(n);
    assert!(d.abs_upper_f64() > (1u64 << 53) as f64);
    assert!(Dyadic::from_int(-n).abs_upper_f64() > (1u64 << 53) as f64);
    assert!(d.lower_f64() <= (1u64 << 53) as f64);
    // Both ends of the exponent range a canonical value can reach: `exp` is at
    // least -62 (no larger `Ratio<i64>` denominator) and `base · 2^exp` must
    // fit an `i64`, so `2^exp` is always a normal `f64` — no infinity, no
    // underflow to zero, and the scaling itself is exact.
    for v in [
        Dyadic::new(1, -62).unwrap(),
        Dyadic::new(3, -1).unwrap(),
        Dyadic::new(3, 61).unwrap(),
        Dyadic::new(1, 62).unwrap(),
    ] {
        assert!(v.abs_upper_f64() >= v.to_f64(), "{v}");
        assert!(v.lower_f64() <= v.to_f64(), "{v}");
        assert!(v.abs_upper_f64().is_finite(), "{v}");
        assert!(v.lower_f64() > 0.0, "{v}");
    }
    // Non-vacuity: well-separated values must actually separate, or the filter
    // would be sound but useless.
    assert!(Dyadic::from_int(1).abs_upper_f64() < Dyadic::from_int(1_000_000).lower_f64());
}

/// True iff `r` is `Some` and dyadic-representable.
fn is_dyadic(r: Option<Rational>) -> bool {
    r.and_then(Dyadic::from_rational_exact).is_some()
}

#[test]
fn div_by_power_of_two_never_blocks() {
    // Dividing by ±2^k is always exact (a pure exponent shift).
    for base in [-9i64, -3, -1, 1, 3, 5, 7, 21] {
        let a = Dyadic::from_int(base);
        for k in 0..=10i16 {
            let two_k = Dyadic::new(1, k).unwrap();
            let q = a.checked_div(two_k).expect("divide by 2^k is exact");
            assert_eq!(q.to_rational().unwrap(), Rational::new(base, 1i64 << k));
        }
    }
}

#[test]
fn div_by_odd_nondivisor_blocks() {
    // 1 / 3 is not dyadic -> must block (None), not round.
    assert_eq!(Dyadic::from_int(1).checked_div(Dyadic::from_int(3)), None);
    // 9 / 3 = 3 is exact.
    assert_eq!(
        Dyadic::from_int(9).checked_div(Dyadic::from_int(3)),
        Some(Dyadic::from_int(3))
    );
}

#[test]
fn construction_rejects_values_outside_rational_interface() {
    // 2^62 is the largest power-of-two denominator accepted by Ratio<i64>.
    let smallest_fraction = Dyadic::new(1, -62).unwrap();
    assert_eq!(
        smallest_fraction.to_rational().unwrap(),
        Rational::new(1, 1i64 << 62)
    );
    assert_eq!(Dyadic::new(1, -63), None);

    // Compact positive-exponent pairs are rejected when their expanded integer
    // numerator would not fit in Ratio<i64>.
    assert_eq!(Dyadic::new(i64::MAX, 1), None);
    assert_eq!(
        Dyadic::new(-1, 63).unwrap().to_rational().unwrap(),
        Rational::from(i64::MIN)
    );
}

#[test]
fn arithmetic_preserves_rational_interface_representability() {
    let half = Dyadic::new(1, -1).unwrap();
    let smallest_fraction = Dyadic::new(1, -62).unwrap();
    assert_eq!(smallest_fraction.checked_mul(half), None);

    let largest_positive = Dyadic::from_int(i64::MAX);
    assert_eq!(largest_positive.checked_add(Dyadic::one()), None);
}

/// Synthetic blocking-rate measurement: over many random operand pairs, how
/// often does the dyadic backend return `None` while the rational oracle
/// returns a representable (i64-fitting) value? This is the op-level proxy for
/// the convergence risk flagged in PERF_FINDINGS; the *solver-realistic* rate
/// requires the full type-swap port and is not measured here.
#[test]
fn report_synthetic_blocking_rates() {
    let mut rng: u64 = 0x9E3779B97F4A7C15;
    let mut next = || {
        // SplitMix64
        rng = rng.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    };
    let mut sample = || {
        let base = (next() % 4001) as i64 - 2000;
        let exp = (next() % 25) as i16 - 12;
        Dyadic::new(base, exp).unwrap()
    };

    const N: usize = 200_000;
    let (mut add_block, mut mul_block, mut div_block) = (0usize, 0usize, 0usize);
    let (mut add_n, mut mul_n, mut div_n) = (0usize, 0usize, 0usize);

    for _ in 0..N {
        let a = sample();
        let b = sample();
        let (ar, br) = (a.to_rational().unwrap(), b.to_rational().unwrap());

        if is_dyadic(checked_add_wide(ar, br)) {
            add_n += 1;
            if a.checked_add(b).is_none() {
                add_block += 1;
            }
        }
        if is_dyadic(checked_mul_wide(ar, br)) {
            mul_n += 1;
            if a.checked_mul(b).is_none() {
                mul_block += 1;
            }
        }
        if !b.is_zero() && is_dyadic(checked_div_wide(ar, br)) {
            div_n += 1;
            if a.checked_div(b).is_none() {
                div_block += 1;
            }
        }
    }

    let pct = |b: usize, n: usize| {
        if n == 0 {
            0.0
        } else {
            100.0 * b as f64 / n as f64
        }
    };
    eprintln!(
        "synthetic dyadic blocking rates (N={N}): add {:.4}% ({}/{}), mul {:.4}% ({}/{}), div {:.4}% ({}/{})",
        pct(add_block, add_n),
        add_block,
        add_n,
        pct(mul_block, mul_n),
        mul_block,
        mul_n,
        pct(div_block, div_n),
        div_block,
        div_n,
    );

    // Structural facts (not solver-realistic magnitudes):
    // +/* are closed over dyadics, so in-range they never block.
    assert_eq!(
        add_block, 0,
        "addition must never block when the result is dyadic"
    );
    assert_eq!(
        mul_block, 0,
        "multiplication must never block when the result is dyadic"
    );
    // Division is the lossy op: it must sometimes block (non-dyadic quotients
    // were excluded from div_n, so div_block here is pure overflow — assert the
    // *raw* non-dyadic rate is high instead).
    let mut nondyadic_quotients = 0usize;
    for _ in 0..N {
        let a = sample();
        let b = sample();
        if b.is_zero() {
            continue;
        }
        if a.checked_div(b).is_none() {
            nondyadic_quotients += 1;
        }
    }
    assert!(
        nondyadic_quotients > N / 10,
        "division should frequently produce non-dyadic (blocked) results; got {nondyadic_quotients}/{N}"
    );
}

#[test]
fn cmp_products_orders_values_that_align_outside_i128() {
    // Equal leading-bit positions with a 120-bit exponent gap: aligning these
    // naively would shift a 126-bit product past `u128`.
    let big = Dyadic::new(i64::MAX, 0).unwrap();
    let one = Dyadic::from_int(1);
    let tiny = Dyadic::new(1, -60).unwrap();
    assert_eq!(
        cmp_products(big, big, tiny, one),
        std::cmp::Ordering::Greater
    );
    assert_eq!(cmp_products(tiny, tiny, big, one), std::cmp::Ordering::Less);
    assert_eq!(cmp_products(-big, big, tiny, one), std::cmp::Ordering::Less);
    let three = Dyadic::from_int(3);
    let half = Dyadic::new(1, -1).unwrap();
    let six = Dyadic::from_int(6);
    assert_eq!(
        cmp_products(three, one, six, half),
        std::cmp::Ordering::Equal
    );
}

/// A precision beyond what the `i64` base holds is capped, not overflowed:
/// the quotient is as precise as the base allows, and on the right side of
/// the exact one.
#[test]
fn rounded_division_takes_any_precision() {
    let (one, three) = (Dyadic::from_int(1), Dyadic::from_int(3));
    let third = Rational::new(1, 3);
    for bits in [
        61,
        62,
        63,
        200,
        i32::MAX as u32,
        i32::MAX as u32 + 1,
        u32::MAX,
    ] {
        let down = one.checked_div_toward_zero(three, bits).unwrap();
        let up = one.checked_div_away_from_zero(three, bits).unwrap();
        assert!(down.to_rational().unwrap() < third, "{bits}");
        assert!(up.to_rational().unwrap() > third, "{bits}");
    }
}
