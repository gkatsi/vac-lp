//! Reduced costs, slack dual multipliers, and node consistency (§4.3).
//!
//! Signed representation: one value per variable, `rc[j] = rc[j][0] - rc[j][1]`.
//! The node-consistency invariant `min(rc[0], rc[1]) = 0` always holds because:
//!   rc[j] > 0  ⟹  rc[j][0] = rc[j],  rc[j][1] = 0
//!   rc[j] < 0  ⟹  rc[j][0] = 0,      rc[j][1] = -rc[j]
//!   rc[j] = 0  ⟹  both zero
//!
//! EPT updates (`apply_ept_variable`) fold the node-consistency projection
//! into the update, computing the delta_zero shift from the raw intermediate
//! values before committing the new signed value.

use crate::model::{ConstraintId, VarId};
// `Scalar` supplies the trait methods on the `Rational` backend; on the dyadic
// backend the same calls resolve to inherent `Dyadic` methods, so the trait
// import looks unused there.
#[allow(unused_imports)]
use crate::scalar::{ActiveScalar, Scalar};
use num_bigint::BigInt;
use num_rational::BigRational;

#[derive(Clone)]
pub struct ReducedCosts {
    /// Signed reduced cost: rc[j] = rc[j][0] - rc[j][1].
    rc: Vec<ActiveScalar>,
    /// Dual multiplier for each constraint (inequality: ≥ 0; equality: any sign).
    rc_slack: Vec<ActiveScalar>,
    /// Value fixed for each variable, when a derived unit row has been
    /// materialized in the certificate ledger.
    fixed_value: Vec<Option<bool>>,
    /// Multiplier of the derived unit row of each fixed variable. The row is
    /// `-x_j >= 0` for `false` and `x_j >= 1` for `true`. Empty until the
    /// first non-zero multiplier, every entry 0 until then: on MaxSAT models
    /// none or a handful ever is, while WCSP models can give most fixed
    /// variables one (38 780 of 54 930 on an ObjectDetection model, where a
    /// map of them cost 2.6 % of the cycles).
    unit_multiplier: Vec<ActiveScalar>,
    /// Global lower bound δ_∅.
    delta_zero: ActiveScalar,
    /// Set when a variable should be ignored for the remainder of the current
    /// solve/theta phase because an attempted EPT would make its rc
    /// unrepresentable.
    rounding_zero: Vec<bool>,
    /// The variables set rounding-zero since the flags were last reset. One
    /// cleared since may still be listed, or listed twice if set again.
    rounding_zero_list: Vec<VarId>,
    /// Set when a constraint should be ignored for the remainder of the current
    /// theta phase during conflict analysis because it introduced a
    /// rounding-zero blocker into the direction.
    blocked_constraint: Vec<bool>,
    /// The constraints set blocked since the flags were last reset. One
    /// unblocked since may still be listed, or listed twice if blocked again.
    blocked_list: Vec<ConstraintId>,
    /// Optional objective ceiling used to clamp objective coefficients before
    /// they are converted into signed reduced costs.
    objective_ceiling: Option<ActiveScalar>,
    /// How far δ_∅ lies below the bound the dual proves, exactly: the sum of
    /// what the updates [`bound_plus`](Self::bound_plus) rounded down took off.
    /// Kept only while `track_bound_loss` is set (the dual is being verified);
    /// a rounding while it is not makes it unknown (`None`).
    bound_loss: Option<BigRational>,
    /// Whether a rounding updates `bound_loss` (arbitrary-precision arithmetic)
    /// rather than marking it unknown.
    track_bound_loss: bool,
    /// How many updates of δ_∅ were rounded down.
    bound_roundings: u64,
}

/// Bits of growth the bound keeps room for: a bound of magnitude `m` is kept
/// on a grid no finer than `2^-(61 − bitlen(m) − BOUND_GROWTH_BITS)`.
pub(crate) const BOUND_GROWTH_BITS: u32 = 4;

/// The finest grid, as a power-of-two exponent `p` (grid `2^-p`), on which a
/// value of magnitude `magnitude` keeps its significand within `i64::MAX / 4`
/// with [`BOUND_GROWTH_BITS`] to spare.
pub(crate) fn grid_bits(magnitude: f64) -> u32 {
    let bits = if magnitude >= 1.0 {
        magnitude.log2().floor() as u32 + 1
    } else {
        0
    };
    61u32.saturating_sub(bits + BOUND_GROWTH_BITS)
}

/// A new value for δ_∅ from [`ReducedCosts::bound_plus`], committed with
/// [`ReducedCosts::set_bound`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundUpdate {
    value: ActiveScalar,
    /// The exact terms `(δ_∅, increment)` when `value` is their sum rounded
    /// down; `None` when it is the exact sum.
    rounded_from: Option<(ActiveScalar, ActiveScalar)>,
}

impl BoundUpdate {
    pub fn value(self) -> ActiveScalar {
        self.value
    }
    pub fn rounded(self) -> bool {
        self.rounded_from.is_some()
    }
}

fn to_big(x: ActiveScalar) -> BigRational {
    let r = x
        .to_rational()
        .expect("a stored dual value converts to Ratio<i64>");
    BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
}

#[cfg(feature = "mem-profile")]
impl ReducedCosts {
    pub fn heap_bytes(&self) -> usize {
        use crate::memprof::vec_bytes;
        vec_bytes(&self.rc)
            + vec_bytes(&self.rc_slack)
            + vec_bytes(&self.fixed_value)
            + vec_bytes(&self.unit_multiplier)
            + vec_bytes(&self.rounding_zero)
            + vec_bytes(&self.rounding_zero_list)
            + vec_bytes(&self.blocked_constraint)
            + vec_bytes(&self.blocked_list)
    }

    /// How many variables are fixed, and how many carry a non-zero unit
    /// multiplier.
    pub fn memprof_parts(&self) {
        use crate::memprof::note_count;
        note_count("rc: variables", self.rc.len());
        note_count(
            "rc: fixed",
            self.fixed_value.iter().filter(|v| v.is_some()).count(),
        );
        note_count(
            "rc: unit multiplier non-zero",
            self.unit_multiplier
                .iter()
                .filter(|&&m| m != ActiveScalar::zero())
                .count(),
        );
    }
}

impl ReducedCosts {
    /// Initialise from objective coefficients and constraint count.
    ///
    /// For variable j with `obj[j] = c`:
    ///   rc[j][0] = 0, rc[j][1] = c → signed = -c
    pub fn new(obj: &[i64], num_constraints: usize) -> Self {
        Self::new_with_ceiling(obj, num_constraints, None)
    }

    pub fn new_with_ceiling(
        obj: &[i64],
        num_constraints: usize,
        objective_ceiling: Option<ActiveScalar>,
    ) -> Self {
        Self {
            rc: obj
                .iter()
                .map(|&c| ActiveScalar::from_int(-clamp_objective_coeff(c, objective_ceiling)))
                .collect(),
            rc_slack: vec![ActiveScalar::zero(); num_constraints],
            fixed_value: vec![None; obj.len()],
            unit_multiplier: Vec::new(),
            delta_zero: ActiveScalar::zero(),
            rounding_zero: vec![false; obj.len()],
            rounding_zero_list: Vec::new(),
            blocked_constraint: vec![false; num_constraints],
            blocked_list: Vec::new(),
            objective_ceiling,
            bound_loss: Some(<BigRational as num_traits::Zero>::zero()),
            track_bound_loss: false,
            bound_roundings: 0,
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Cost of setting x_j = 0:  max(rc_signed, 0).
    #[inline]
    pub fn rc0(&self, j: VarId) -> ActiveScalar {
        let s = self.rc[j.0 as usize];
        if s > ActiveScalar::zero() {
            s
        } else {
            ActiveScalar::zero()
        }
    }

    /// Cost of setting x_j = 1:  max(-rc_signed, 0).
    #[inline]
    pub fn rc1(&self, j: VarId) -> ActiveScalar {
        let s = self.rc[j.0 as usize];
        if s < ActiveScalar::zero() {
            -s
        } else {
            ActiveScalar::zero()
        }
    }

    /// The more expensive of the two sides: `max(rc0(j), rc1(j))`.
    ///
    /// Equal to `|rc_signed(j)|`, because `rc0 = max(s, 0)` and `rc1 = max(-s, 0)`
    /// are never both non-zero. Taking it as an absolute value rather than a
    /// `max` of the two sides costs a sign test instead of a comparison of two
    /// scalars — which for the dyadic backend is a `u128` exponent alignment,
    /// and this is evaluated per variable in the reduced-cost fixing scan.
    #[inline]
    pub fn rc_magnitude(&self, j: VarId) -> ActiveScalar {
        let s = self.rc[j.0 as usize];
        if s < ActiveScalar::zero() { -s } else { s }
    }

    /// Raw signed value `rc[j][0] - rc[j][1]`.
    #[inline]
    pub fn rc_signed(&self, j: VarId) -> ActiveScalar {
        self.rc[j.0 as usize]
    }

    /// Knapsack cost `c_j = rc[j][1] - rc[j][0] = -rc_signed`.
    #[inline]
    pub fn knapsack_cost(&self, j: VarId) -> ActiveScalar {
        -self.rc[j.0 as usize]
    }

    pub fn rc_slack(&self, i: ConstraintId) -> ActiveScalar {
        self.rc_slack[i.0 as usize]
    }

    pub fn delta_zero(&self) -> ActiveScalar {
        self.delta_zero
    }

    /// How far δ_∅ lies below the bound the dual proves, exactly (zero unless
    /// an update was rounded down), or `None` when an update was rounded while
    /// it was not tracked. `verify_dual` checks `δ_∅ + bound_loss` against the
    /// dual's value.
    pub fn bound_loss(&self) -> Option<&BigRational> {
        self.bound_loss.as_ref()
    }

    /// Track [`bound_loss`](Self::bound_loss) through roundings, for a solve
    /// that verifies the dual.
    pub fn set_track_bound_loss(&mut self, track: bool) {
        self.track_bound_loss = track;
    }

    /// How many updates of δ_∅ were rounded down.
    pub fn bound_roundings(&self) -> u64 {
        self.bound_roundings
    }

    /// δ_∅ plus `inc`, to commit with [`set_bound`](Self::set_bound).
    ///
    /// Exact whenever the sum is representable. When it is not, both terms are
    /// rounded down to the grid a bound of this size leaves room for
    /// ([`grid_bits`]), then added. Rounding down only lowers δ_∅: the dual
    /// still proves the exact value (the final proof is rebuilt from the
    /// multipliers), and δ_∅ stays below it by exactly [`bound_loss`]. Without
    /// it, a δ_∅ whose significand is full — reduced costs and learned rows
    /// carry exponents finer than any step, so δ_∅ drifts to the bottom of its
    /// range — rejects every later step whose gain has a finer exponent, at any
    /// step size. `None` when even the rounded sum does not fit.
    ///
    /// Flooring δ_∅ can take off more than a small `inc` adds. A non-negative
    /// `inc` then keeps δ_∅ as it was: the dual after the update proves its
    /// value before it plus `inc`, which is at least δ_∅. A negative `inc`
    /// lowers the bound the dual proves, and the rounded sum stands.
    ///
    /// [`bound_loss`]: Self::bound_loss
    pub fn bound_plus(&self, inc: ActiveScalar) -> Option<BoundUpdate> {
        if let Some(value) = self.delta_zero.checked_add(inc) {
            return Some(BoundUpdate {
                value,
                rounded_from: None,
            });
        }
        let p = grid_bits(self.delta_zero.abs_upper_f64() + inc.abs_upper_f64());
        let mut value = self
            .delta_zero
            .floor_to_grid(p)?
            .checked_add(inc.floor_to_grid(p)?)?;
        if inc >= ActiveScalar::zero() && value < self.delta_zero {
            value = self.delta_zero;
        }
        Some(BoundUpdate {
            value,
            rounded_from: Some((self.delta_zero, inc)),
        })
    }

    /// Commit a value from [`bound_plus`](Self::bound_plus). While the loss
    /// is tracked, a rounded one adds what it took off to
    /// [`bound_loss`](Self::bound_loss), exactly (arbitrary precision, on a
    /// rounding only); otherwise the loss becomes unknown.
    pub fn set_bound(&mut self, update: BoundUpdate) {
        self.delta_zero = update.value;
        if let Some((old, inc)) = update.rounded_from {
            self.bound_roundings += 1;
            self.bound_loss = match self.bound_loss.take() {
                Some(loss) if self.track_bound_loss => {
                    Some(loss + to_big(old) + to_big(inc) - to_big(update.value))
                }
                _ => None,
            };
        }
    }

    /// Set the rounding loss outright, for a state built from others (a
    /// perturbation's midpoint) or recomputed from the dual (a warm start).
    pub fn set_bound_loss(&mut self, loss: Option<BigRational>) {
        self.bound_loss = loss;
    }

    pub fn rounding_zero(&self, j: VarId) -> bool {
        self.rounding_zero[j.0 as usize]
    }

    pub fn blocked_constraint(&self, i: ConstraintId) -> bool {
        self.blocked_constraint[i.0 as usize]
    }

    /// The variables set rounding-zero since the flags were last reset, with
    /// possibly some since cleared or repeated: a superset of them.
    pub fn rounding_zero_candidates(&self) -> &[VarId] {
        &self.rounding_zero_list
    }

    pub fn num_rounding_zero_vars(&self) -> usize {
        self.rounding_zero.iter().filter(|&&flag| flag).count()
    }

    pub fn num_vars(&self) -> usize {
        self.rc.len()
    }

    /// The constraints set blocked since the flags were last reset, with
    /// possibly some since unblocked or repeated: a superset of the blocked
    /// constraints.
    pub fn blocked_candidates(&self) -> &[ConstraintId] {
        &self.blocked_list
    }

    pub fn num_blocked_constraints(&self) -> usize {
        self.blocked_constraint.iter().filter(|&&flag| flag).count()
    }

    pub fn objective_ceiling(&self) -> Option<ActiveScalar> {
        self.objective_ceiling
    }

    pub fn fixed_value(&self, j: VarId) -> Option<bool> {
        self.fixed_value[j.0 as usize]
    }

    pub fn unit_multiplier(&self, j: VarId) -> Option<ActiveScalar> {
        self.fixed_value(j).map(|_| self.multiplier_of(j))
    }

    // ── Incremental growth ────────────────────────────────────────────────────

    /// Append a new variable with objective coefficient `obj_coeff`.
    /// Initial state: rc1 = obj_coeff, rc0 = 0 (signed = -obj_coeff).
    pub fn push_variable(&mut self, obj_coeff: i64) {
        self.rc.push(ActiveScalar::from_int(-clamp_objective_coeff(
            obj_coeff,
            self.objective_ceiling,
        )));
        self.rounding_zero.push(false);
        self.fixed_value.push(None);
        if !self.unit_multiplier.is_empty() {
            self.unit_multiplier.push(ActiveScalar::zero());
        }
    }

    pub fn num_constraints(&self) -> usize {
        self.rc_slack.len()
    }

    /// Append a new constraint (slack dual multiplier = 0).
    pub fn push_constraint(&mut self) {
        self.rc_slack.push(ActiveScalar::zero());
        self.blocked_constraint.push(false);
    }

    // ── Mutators ──────────────────────────────────────────────────────────────

    pub fn set_signed(&mut self, j: VarId, value: ActiveScalar) {
        self.rc[j.0 as usize] = value;
    }

    pub fn set_rc_slack(&mut self, i: ConstraintId, value: ActiveScalar) {
        self.rc_slack[i.0 as usize] = value;
    }

    pub fn set_unit_multiplier(&mut self, j: VarId, value: ActiveScalar) {
        debug_assert!(self.fixed_value(j).is_some());
        self.store_multiplier(j, value);
    }

    /// The unit multiplier of `j`, fixed or not: 0 unless stored.
    fn multiplier_of(&self, j: VarId) -> ActiveScalar {
        self.unit_multiplier
            .get(j.0 as usize)
            .copied()
            .unwrap_or_else(ActiveScalar::zero)
    }

    fn store_multiplier(&mut self, j: VarId, value: ActiveScalar) {
        if self.unit_multiplier.is_empty() {
            if value == ActiveScalar::zero() {
                return;
            }
            self.unit_multiplier
                .resize(self.rc.len(), ActiveScalar::zero());
        }
        self.unit_multiplier[j.0 as usize] = value;
    }

    /// Materialize the derived unit row for `x_j = value` without changing the
    /// current dual value. Reduced-cost fixings use this path: node consistency
    /// already makes the retained value free.
    pub fn materialize_fixing(&mut self, j: VarId, value: bool) {
        // A disagreeing reduced-cost fixing is the explicit signal that the
        // incumbent-improving region is infeasible. Its opposite unit row is an
        // event/proof conclusion, not part of the live bound dual.
        if self.fixed_value(j).is_none() {
            self.fixed_value[j.0 as usize] = Some(value);
        }
    }

    pub fn add_delta_zero(&mut self, delta: ActiveScalar) {
        self.delta_zero += delta;
    }

    /// Bank the reduced cost of a *forced* assignment `x_j = v` into
    /// `delta_zero`, returning the banked amount.
    ///
    /// When bound consistency proves every remaining solution has `x_j = v`,
    /// every such solution pays the cost of that value — `rc1(j)` if `v`, else
    /// `rc0(j)` — so it moves from the variable's reduced cost into the bound
    /// (the elementary projection on the variable's own bound row). Idempotent:
    /// the forced value's reduced cost is zero afterwards, so re-banking the
    /// same fact (e.g. on a closure rebuild) banks nothing.
    pub fn bank_forced_value(&mut self, j: VarId, v: bool) -> ActiveScalar {
        if self.fixed_value(j).is_some_and(|old| old != v) {
            return ActiveScalar::zero();
        }
        self.materialize_fixing(j, v);
        let banked = if v { self.rc1(j) } else { self.rc0(j) };
        if banked <= ActiveScalar::zero() {
            return banked;
        }
        // The three updates are one move: the cost leaves the reduced cost,
        // appears on the unit multiplier, and lands in the bound. Only the
        // whole move keeps the dual feasible, so unless every part of it is
        // representable, none of it happens and nothing is banked. Declining
        // costs bound and nothing else — the fixing itself stands, its unit
        // multiplier simply stays where it was, and a later call can bank it
        // once `delta_zero` has room again.
        let s = self.rc[j.0 as usize];
        let moved = if v {
            s.checked_add(banked)
        } else {
            s.checked_sub(banked)
        };
        let (Some(new_rc), Some(new_multiplier), Some(bound)) = (
            moved,
            self.multiplier_of(j).checked_add(banked),
            self.bound_plus(banked),
        ) else {
            return ActiveScalar::zero();
        };
        self.rc[j.0 as usize] = new_rc;
        self.store_multiplier(j, new_multiplier);
        self.set_bound(bound);
        banked
    }

    pub fn set_delta_zero(&mut self, value: ActiveScalar) {
        self.delta_zero = value;
    }

    pub fn set_rounding_zero(&mut self, j: VarId, flag: bool) {
        let slot = &mut self.rounding_zero[j.0 as usize];
        if flag && !*slot {
            self.rounding_zero_list.push(j);
        }
        *slot = flag;
    }

    pub fn set_blocked_constraint(&mut self, i: ConstraintId, flag: bool) {
        let slot = &mut self.blocked_constraint[i.0 as usize];
        if flag && !*slot {
            self.blocked_list.push(i);
        }
        *slot = flag;
    }

    pub fn set_objective_ceiling(&mut self, objective_ceiling: Option<ActiveScalar>) {
        self.objective_ceiling = objective_ceiling;
    }

    pub fn clear_fixing_rows(&mut self) {
        self.fixed_value.fill(None);
        self.unit_multiplier.fill(ActiveScalar::zero());
    }

    /// Reset all rounding-zero flags (called on θ decrease).
    pub fn reset_rounding_zero_flags(&mut self) {
        for &j in &self.rounding_zero_list {
            self.rounding_zero[j.0 as usize] = false;
        }
        self.rounding_zero_list.clear();
    }

    /// Reset all blocked-constraint flags (called on theta decrease).
    pub fn reset_blocked_constraint_flags(&mut self) {
        self.blocked_constraint.iter_mut().for_each(|f| *f = false);
        self.blocked_list.clear();
    }

    // ── EPT update with folded node-consistency projection ────────────────────

    /// Apply `rc[j][1] -= k_times_c_j` and fold node-consistency projection
    /// into `delta_zero`. This is the only correct way to update a variable's
    /// reduced cost during an EPT.
    ///
    /// Derivation:
    ///   rc0_before  = max(signed, 0)          (EPT doesn't change rc0 directly)
    ///   rc1_after   = max(-signed, 0) - k_times_c_j   (raw, may be negative)
    ///   shift       = min(rc0_before, rc1_after)
    ///   signed_new  = rc0_before - rc1_after = signed + k_times_c_j
    ///   delta_zero += shift
    ///
    /// When c_j > 0 (k_times_c_j > 0) and the EPT overshoots rc1:
    ///   rc1_after < 0 → shift < 0 → delta_zero decreases (cost).
    /// When c_j < 0 (k_times_c_j < 0) and rc0 > 0:
    ///   rc1_after > 0, both sides positive → shift > 0 → delta_zero increases (gain).
    pub fn apply_ept_variable(&mut self, j: VarId, k_times_c_j: ActiveScalar) {
        let s = self.rc[j.0 as usize];
        let rc0 = if s > ActiveScalar::zero() {
            s
        } else {
            ActiveScalar::zero()
        };
        let rc1 = if s < ActiveScalar::zero() {
            -s
        } else {
            ActiveScalar::zero()
        };
        let rc1_after = rc1 - k_times_c_j;
        let shift = rc0.min(rc1_after);
        self.rc[j.0 as usize] = s + k_times_c_j;
        self.delta_zero += shift;
    }
}

fn clamp_objective_coeff(coeff: i64, objective_ceiling: Option<ActiveScalar>) -> i64 {
    let Some(ceiling) = objective_ceiling else {
        return coeff;
    };
    let cap = ceiling.max(ActiveScalar::zero()).floor_toward_zero();
    coeff.clamp(-cap, cap)
}
