//! Reduced-cost fixing: the test that fixes a column once the bound and its
//! reduced cost reach the upper bound, and the scans that apply it.

use super::*;

#[inline]
pub(super) fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

#[inline]
pub(super) fn sum_ge_rational(a: Rational, b: Rational, ub: Rational) -> bool {
    match checked_add_wide(a, b) {
        Some(sum) => sum >= ub,
        None => {
            let an = i128::from(*a.numer());
            let ad = i128::from(*a.denom());
            let bn = i128::from(*b.numer());
            let bd = i128::from(*b.denom());

            let g = gcd_u128(ad.unsigned_abs(), bd.unsigned_abs()) as i128;
            let den = (ad / g) * bd;
            let num = an * (bd / g) + bn * (ad / g);
            let g2 = gcd_u128(num.unsigned_abs(), den.unsigned_abs()) as i128;
            let (num, den) = if g2 > 1 {
                (num / g2, den / g2)
            } else {
                (num, den)
            };

            let sum = num_rational::Ratio::<i128>::new_raw(num, den);
            let ub128 = num_rational::Ratio::<i128>::new_raw(
                i128::from(*ub.numer()),
                i128::from(*ub.denom()),
            );
            sum >= ub128
        }
    }
}

/// Reduced-cost-fixing threshold `ub − delta_zero`, used to test the fixing
/// condition `delta_zero + rc(j) ≥ ub` as the algebraically-equivalent
/// `rc(j) ≥ ub − delta_zero` (§ ub-path 4-variant profile, 2026-06-22).
///
/// Computing the threshold *once* and comparing each `rc(j)` against it replaces
/// the per-variable wide **addition** `delta_zero + rc(j)` — whose `Ratio`
/// reduction (`gcd`) is the dominant ub-path cost (~36% `__umodti3`) — with a
/// per-variable **comparison**, which num_rational evaluates overflow-safely on
/// `Ratio<i64>` without any reduction. `None` means `ub − delta_zero` does not
/// fit `Ratio<i64>` (only at extreme denominators); callers then fall back to the
/// exact wide sum, so the fixing decision is identical either way.
#[inline]
pub(super) fn fix_threshold(delta_zero: Rational, ub: Rational) -> Option<Rational> {
    checked_sub_wide(ub, delta_zero)
}

/// True iff `delta_zero + rc_val ≥ ub`. Uses the precomputed `threshold`
/// (`ub − delta_zero`) when representable — a single gcd-free `Ratio` compare —
/// and falls back to the exact wide sum otherwise. Exactly equivalent to
/// `sum_ge_rational(delta_zero, rc_val, ub)`.
#[inline]
pub(super) fn fixable_ge(
    rc_val: Rational,
    threshold: &Option<Rational>,
    delta_zero: Rational,
    ub: Rational,
) -> bool {
    match threshold {
        Some(t) => rc_val >= *t,
        None => sum_ge_rational(delta_zero, rc_val, ub),
    }
}

/// Precomputed reduced-cost-fixing test for one dual state (`δ_∅`, `ub`).
///
/// The condition `δ_∅ + rc(j) ≥ ub` is tested for every unfixed variable each
/// scan. Rewriting it as `rc(j) ≥ ub − δ_∅` lets the threshold `ub − δ_∅` be
/// computed **once** in the active backend, turning the per-variable test into a
/// single native `ActiveScalar` compare — no `Dyadic → Ratio<i64>` widening,
/// which the 2026-07-05 dyadic profile put at ~18% of the ub path (`Ratio::cmp`
/// plus `to_r` under `rc_fix_scan`/`max_unfixed_rc`). Whenever `ub` and `δ_∅`
/// are both backend-representable (always, for the common integer `ub`) this is
/// the `Native` arm and no variable's reduced cost is ever lifted to
/// `Rational`; `Exact` carries the fallback for a non-dyadic `ub` or a backend
/// overflow. The decision is identical either way, so fixings stay
/// bit-identical.
pub(super) enum FixTest {
    /// The threshold in the active backend, plus an `f64` at or below it for
    /// [`FixTest::rejects`].
    Native {
        threshold: ActiveScalar,
        approx: f64,
    },
    /// Exact context for a threshold the backend cannot hold: `δ_∅`, `ub`, and
    /// the rational threshold (`None` at extreme denominators, where the
    /// gcd-free compare is unavailable and the wide sum decides instead).
    Exact {
        dz: Rational,
        ub: Rational,
        threshold: Option<Rational>,
    },
}

impl FixTest {
    #[inline]
    pub(super) fn new(dz_scalar: ActiveScalar, ub: Rational) -> Self {
        // The native threshold exists when `ub − δ_∅` is exact in the backend:
        // for `Dyadic` that holds for any integer `ub` (integer − dyadic is
        // closed), barring base overflow; `checked_sub` reports the rest as
        // `None`. Only then is the exact context skipped — building it costs a
        // `Ratio<i64>` subtraction (an i128 gcd) that the common case never
        // reads, and this runs once per EPT step.
        match ActiveScalar::from_rational(ub).and_then(|u| u.checked_sub(dz_scalar)) {
            Some(threshold) => Self::Native {
                threshold,
                approx: threshold.lower_f64(),
            },
            None => {
                let dz = to_r(dz_scalar);
                Self::Exact {
                    dz,
                    ub,
                    threshold: fix_threshold(dz, ub),
                }
            }
        }
    }

    /// True iff `δ_∅ + rc_val ≥ ub`. A single native compare on the fast path;
    /// the exact rational test (identical result) when the threshold is not
    /// backend-representable.
    #[inline]
    pub(super) fn fixable(&self, rc_val: ActiveScalar) -> bool {
        match self {
            Self::Native { threshold, .. } => rc_val >= *threshold,
            Self::Exact { dz, ub, threshold } => fixable_ge(to_r(rc_val), threshold, *dz, *ub),
        }
    }

    /// Conservative pre-filter: `true` proves no reduced cost of magnitude at
    /// most `magnitude_ub` is fixable, so [`FixTest::fixable`] need not run.
    ///
    /// `magnitude_ub` must be an upper bound of the exact magnitude
    /// ([`Scalar::abs_upper_f64`]) and `approx` a lower bound of the exact
    /// threshold, so the two roundings both point away from firing: the filter
    /// can only ever *miss* a rejection, never claim one wrongly. Fixings —
    /// which ones, and in which order — are therefore exactly those of the
    /// unfiltered scan.
    ///
    /// This is what makes the per-column scan cheap. The exact test is a
    /// `Dyadic` comparison, which aligns both significands in `u128` behind a
    /// `leading_zeros` guard; the overwhelmingly common answer is "not
    /// fixable", and that answer is available from one `f64` compare. The
    /// fallback arm never rejects, so it simply keeps the exact behaviour.
    #[inline]
    pub(super) fn rejects(&self, magnitude_ub: f64) -> bool {
        match self {
            Self::Native { approx, .. } => magnitude_ub < *approx,
            Self::Exact { .. } => false,
        }
    }
}

/// The rc-fixing candidate for a not-yet-rc-fixed variable `j`, honoring the
/// crisp closure: a literal already BC-forced to `v` is never re-fixed to `v`
/// (the closure already accounts for it; re-fixing would give it a second
/// provenance — an rc-fixing group *and* the BC log — which downstream
/// consumers like the proof-fold classification then can't untangle). The
/// *disagreeing* fixing is still produced: `δ_∅ + rc_v(j) ≥ ub` on a
/// BC-forced `x_j = v` means no solution below `ub` exists, and recording
/// `(j, ¬v)` lets the next closure extension surface that as a conflict.
///
/// `crisp` is the rc-fixed ∪ BC-forced closure assignment; callers exclude
/// rc-fixed variables first (via `set`), so only BC-forced literals reach the
/// crisp branch here.
#[inline]
pub(super) fn rc_fix_candidate(
    j: VarId,
    rc: &ReducedCosts,
    test: &FixTest,
    crisp: &[Option<bool>],
) -> Option<bool> {
    if let Some(v_bc) = crisp[j.0 as usize] {
        let rc_bc = if v_bc { rc.rc1(j) } else { rc.rc0(j) };
        return test.fixable(rc_bc).then_some(!v_bc);
    }
    if test.fixable(rc.rc0(j)) {
        Some(true) // setting x_j=0 costs >= ub → fix x_j=1
    } else if test.fixable(rc.rc1(j)) {
        Some(false) // setting x_j=1 costs >= ub → fix x_j=0
    } else {
        None
    }
}

/// Where reduced-cost fixings are recorded. `set` answers "is `j` already
/// fixed" — every scan consults it to skip settled columns — and `list` keeps
/// them in discovery order, which is what the certificate groups replay. The
/// two are only ever written together, so they travel together.
pub(super) struct RcFixSink<'a> {
    pub(super) set: &'a mut [Option<bool>],
    pub(super) list: &'a mut Vec<(VarId, bool)>,
}

impl RcFixSink<'_> {
    #[inline]
    pub(super) fn is_fixed(&self, j_idx: usize) -> bool {
        self.set[j_idx].is_some()
    }

    #[inline]
    pub(super) fn record(&mut self, j: VarId, v: bool) {
        self.set[j.0 as usize] = Some(v);
        self.list.push((j, v));
    }
}

#[inline]
pub(super) fn rc_fix_check_one(
    j: VarId,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    sink: &mut RcFixSink<'_>,
) {
    if sink.is_fixed(j.0 as usize) {
        return;
    }
    let test = FixTest::new(rc.delta_zero(), ub);
    if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
        sink.record(j, v);
    }
}

/// Scan all variables for reduced-cost fixing opportunities.
/// If `delta_zero + rc[j][v] >= ub`, variable `j` is fixed to `1-v`
/// (BC-forced literals per [`rc_fix_candidate`]). New fixings are appended to
/// `list` and recorded in `set`. O(nv).
pub(super) fn rc_fix_scan(
    nv: usize,
    rc: &ReducedCosts,
    ub: Rational,
    crisp: &[Option<bool>],
    sink: &mut RcFixSink<'_>,
    ticks: &mut TickCounter,
) {
    crate::trace_scope!("rc_fix_scan");
    charge_span!(
        ticks,
        nv as u64 * RC_FIX_FULL_ALPHA,
        "rc_fix_scan",
        items = nv as u64
    );
    let test = FixTest::new(rc.delta_zero(), ub);
    for j_idx in 0..nv {
        if sink.is_fixed(j_idx) {
            continue;
        }
        let j = VarId(j_idx as u32);
        if let Some(v) = rc_fix_candidate(j, rc, &test, crisp) {
            sink.record(j, v);
        }
    }
}

/// The reduced cost that decides both whether `j` can be rc-fixed and how much
/// `j` contributes to the §3.4 gate bound. A free `j` is rc-fixable iff
/// `delta_zero + max(rc0(j), rc1(j)) >= ub`; a BC-forced `x_j = v` only via its
/// disagreeing side `rc_v(j)` (see [`rc_fix_candidate`]).
#[inline]
pub(super) fn rc_fix_magnitude(
    j: VarId,
    rc: &ReducedCosts,
    crisp: &[Option<bool>],
) -> ActiveScalar {
    match crisp[j.0 as usize] {
        Some(true) => rc.rc1(j),
        Some(false) => rc.rc0(j),
        None => rc.rc_magnitude(j),
    }
}

/// An `f64` upper bound of [`rc_fix_magnitude`], for [`FixTest::rejects`].
///
/// It bounds `|rc(j)|`, which dominates all three branches above — `rc0` and
/// `rc1` are `max(±rc, 0)` — so it needs neither the crisp assignment nor a
/// branch, and stays valid as the closure forces further literals.
#[inline]
pub(super) fn magnitude_ub(j: VarId, rc: &ReducedCosts) -> f64 {
    rc.rc_signed(j).abs_upper_f64()
}

/// Per-solve state for the post-EPT-step reduced-cost fixing scan (§3.4).
///
/// Holds the two things the scan needs across steps: which columns are still
/// candidates, and an over-estimate of the largest reduced cost among them.
pub(super) struct RcFixScan {
    /// Column indices not yet rc-fixed, ascending. The scan walks this rather
    /// than `0..nv`, so a column fixed once is never revisited — on a MaxSAT
    /// instance a large fraction is already fixed before the VAC loop starts,
    /// and under a plain index scan every pass pays for them. Retaining in
    /// place keeps the order ascending, so fixings are produced in exactly the
    /// order a full index scan would produce them.
    pub(super) unfixed: Vec<u32>,
    /// Over-estimate of `max(rc_fix_magnitude(j))` over `unfixed`, as an `f64`
    /// upper bound: re-derived by each scan, then bumped up by every EPT step's
    /// dirty variables (whose reduced costs just changed), so it stays `>=` the
    /// true max in between.
    ///
    /// While `delta_zero + bound_ub < ub`, no unfixed variable can be rc-fixed
    /// (`rc0, rc1 <= max(rc0, rc1) <= bound_ub`), so the scan is provably a
    /// no-op and is skipped. Holding it as a rounded-up `f64` rather than an
    /// exact scalar makes the gate very slightly weaker — it can let through a
    /// scan that an exact bound would have skipped — but that scan then fixes
    /// nothing, and in exchange the per-column maximum costs an `f64` compare
    /// rather than a `Dyadic` one.
    pub(super) bound_ub: f64,
}

impl RcFixScan {
    /// Seed from the current `set`. Must be built *after* F∅IC, which has
    /// already fixed columns of its own.
    #[allow(clippy::needless_range_loop)] // index is the payload, not just a lookup
    pub(super) fn new(nv: usize, rc: &ReducedCosts, set: &[Option<bool>]) -> Self {
        let mut unfixed = Vec::with_capacity(nv);
        let mut bound_ub = 0.0;
        for j_idx in 0..nv {
            if set[j_idx].is_some() {
                continue;
            }
            let j = VarId(j_idx as u32);
            let m = magnitude_ub(j, rc);
            if m > bound_ub {
                bound_ub = m;
            }
            unfixed.push(j_idx as u32);
        }
        Self { unfixed, bound_ub }
    }

    /// Take in column `j`, added during the run after every column the scan
    /// holds, so `unfixed` stays ascending.
    pub(super) fn push_column(&mut self, j: VarId, rc: &ReducedCosts) {
        debug_assert!(self.unfixed.last().is_none_or(|&k| k < j.0));
        self.bound_ub = self.bound_ub.max(magnitude_ub(j, rc));
        self.unfixed.push(j.0);
    }

    /// Column `j`'s reduced cost changed outside a step: keep `bound_ub` an
    /// over-estimate.
    pub(super) fn changed(&mut self, j: VarId, rc: &ReducedCosts) {
        self.bound_ub = self.bound_ub.max(magnitude_ub(j, rc));
    }

    /// Fix what the step made fixable, and re-tighten `bound_ub`.
    ///
    /// The scan and the re-tightening are one pass: a column that survives the
    /// fixing test is exactly a column the gate bound must cover, and both read
    /// the same magnitude. Fixings are identical, and in identical order, to
    /// scanning every column every step.
    pub(super) fn after_step(
        &mut self,
        rc: &ReducedCosts,
        ub: Rational,
        dirty: &[VarId],
        crisp: &[Option<bool>],
        sink: &mut RcFixSink<'_>,
        ticks: &mut TickCounter,
    ) {
        crate::trace_scope!("rc_fix_after_step");
        let test = {
            crate::trace_scope!("rc_fix_gate");
            charge_span!(
                ticks,
                dirty.len() as u64 * RC_FIX_GATE_ALPHA + RC_FIX_GATE_BETA,
                "rc_fix_gate",
                items = dirty.len() as u64
            );
            // The step raised rc only for `dirty`; keep `bound_ub` a valid over-estimate.
            for &j in dirty {
                let m = magnitude_ub(j, rc);
                if m > self.bound_ub {
                    self.bound_ub = m;
                }
            }
            FixTest::new(rc.delta_zero(), ub)
        };
        if test.rejects(self.bound_ub) {
            return;
        }

        crate::trace_scope!("rc_fix_columns");
        charge_span!(
            ticks,
            self.unfixed.len() as u64 * RC_FIX_COLUMN_ALPHA,
            "rc_fix_columns",
            items = self.unfixed.len() as u64
        );
        let mut bound_ub = 0.0;
        self.unfixed.retain(|&j_idx| {
            let j = VarId(j_idx);
            debug_assert!(
                !sink.is_fixed(j_idx as usize),
                "unfixed list holds a fixed column"
            );
            let m_ub = magnitude_ub(j, rc);
            // `m_ub` bounds every reduced cost of `j` from above, so a filter
            // rejection settles the column outright. Only the survivors pay for
            // the exact scalar comparison — and `rc_fix_magnitude` is itself one
            // of `rc0`/`rc1` (or their max), so `!fixable(m)` then proves neither
            // side fixes in one comparison instead of `rc_fix_candidate`'s two.
            if !test.rejects(m_ub) {
                let m = rc_fix_magnitude(j, rc, crisp);
                if test.fixable(m)
                    && let Some(v) = rc_fix_candidate(j, rc, &test, crisp)
                {
                    sink.record(j, v);
                    return false;
                }
            }
            if m_ub > bound_ub {
                bound_ub = m_ub;
            }
            true
        });
        self.bound_ub = bound_ub;
    }
}
