//! Certificates collected during a solve: the dual that justified each batch
//! of reduced-cost fixings, the bound-consistency literals between them, and
//! the Farkas ray of an infeasibility. Consumed by the proof emitter and the
//! certificate verifier.

use super::*;

/// Reduced-cost-fixing certificate group: the consistent dual that justified one
/// batch of rc-fixings.
///
/// The dual multipliers `slack` are the certificate's primary data — `δ_∅` and
/// every reduced cost are projections of *this one* dual (over the folded LP),
/// so a stored `rc`/`δ_∅` pair would be vacuous (it cannot prove either value is
/// correct), whereas the multipliers re-derive both consistently and are exactly
/// what a downstream proof (`veripb` `pol` line) consumes. Each `(j, v)` in
/// `fixed` is certified by `δ_∅(slack) + rc_{¬v}(j; slack) ≥ ub`.
pub struct RcFixGroup {
    /// `rc_slack[i]` for every constraint, snapshotted live at fixing time, while
    /// `rc` was the consistent dual that produced these fixings.
    pub(super) slack: Vec<ActiveScalar>,
    /// Multipliers of unit rows derived before this group. Entries for variables
    /// that were not fixed yet are `None`.
    pub(super) unit: Vec<Option<(bool, ActiveScalar)>>,
    /// `rc_fixed.len()` *before* this group's fixings: the rc-fixed prefix whose
    /// BC closure is the folded LP the group's bound is proven against.
    pub(super) prefix_len: usize,
    /// The rc-fixings this group's dual justifies.
    pub(super) fixed: Vec<(VarId, bool)>,
}

#[cfg(feature = "mem-profile")]
impl RcFixGroup {
    /// Heap bytes of the snapshotted multipliers.
    pub fn heap_bytes(&self) -> usize {
        crate::memprof::vec_bytes(&self.slack) + crate::memprof::vec_bytes(&self.unit)
    }
}

impl RcFixGroup {
    /// Length of the multiplier vector (one entry per constraint).
    pub fn num_multipliers(&self) -> usize {
        self.slack.len()
    }

    /// The dual multiplier `rc_slack[constraint]` of the dual that justified this
    /// group's fixings, as an exact rational. This is the linear-combination
    /// coefficient a downstream `veripb` `pol` line multiplies constraint
    /// `constraint` by.
    ///
    /// A group retained from an earlier solve has one entry per row of the model
    /// as it then stood, so a row added since is priced at zero: the group's
    /// derivation did not use it, and a dual feasible for a model stays feasible
    /// when a row enters at multiplier zero.
    pub fn multiplier(&self, constraint: usize) -> Rational {
        self.slack.get(constraint).copied().map_or_else(rzero, to_r)
    }

    pub fn unit_multiplier(&self, var: VarId) -> Option<Rational> {
        self.unit
            .get(var.0 as usize)
            .copied()
            .flatten()
            .map(|(_, multiplier)| to_r(multiplier))
    }

    pub fn unit_multiplier_for(&self, var: VarId, value: bool) -> Option<Rational> {
        self.unit
            .get(var.0 as usize)
            .copied()
            .flatten()
            .filter(|&(fixed, _)| fixed == value)
            .map(|(_, multiplier)| to_r(multiplier))
    }

    /// The rc-fixings this group certifies, `(VarId, forced value)`.
    pub fn fixings(&self) -> &[(VarId, bool)] {
        &self.fixed
    }

    /// `rc_fixed.len()` before this group's fixings: the rc-fixed prefix whose BC
    /// closure is the folded LP this group's bound is stated over.
    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }
}

/// The parts a [`CertLog`] yields when consumed: the reduced-cost-fixing groups,
/// the interleaved BC-forced closure literals, and the Farkas dual-ray of an
/// elementary-projection infeasibility (if the solve stopped on one).
pub type CertParts = (
    Vec<RcFixGroup>,
    Vec<(VarId, bool, usize)>,
    Option<Vec<Rational>>,
);

/// Accumulates [`RcFixGroup`]s during a solve, one per fixing event.
///
/// Disabled by default: when `enabled` is false `record` is a no-op with no
/// allocation, so the perf-measured solve path is untouched. Enabled only when
/// certificate collection / dual verification is requested.
pub struct CertLog {
    pub(super) enabled: bool,
    pub(super) groups: Vec<RcFixGroup>,
    /// Highwater mark of `rc_fixed.len()` already attributed to a group.
    recorded_len: usize,
    pub(super) initial_prefix: usize,
    /// BC-forced closure literals in discovery order, each tagged with the
    /// rc-fixed prefix length at which it became forced (0 = forced by the rows
    /// alone). Transferred from [`RootClosureCache`] at the end of the solve.
    /// The prooflog emitter and [`verify_rc_fix_certificate`] consume this to
    /// interleave `rup` BC units between the rc-fixing groups without re-running
    /// bound-consistency propagation.
    pub(super) bc_forced: Vec<(VarId, bool, usize)>,
    /// A Farkas dual-ray captured when a solve stops on an elementary-projection
    /// (LP) conflict: the signed per-row multiplier for every constraint, in the
    /// convention the emitter prices with (a positive multiplier selects the
    /// `>=` row, a negative one the `<=` row). `None` for a bound-consistency
    /// conflict (which terminates with a `rup` refutation) or a feasible solve.
    /// Populated only when `enabled`.
    farkas_ray: Option<Vec<Rational>>,
}

impl CertLog {
    pub fn new(enabled: bool) -> Self {
        Self::with_recorded_prefix(enabled, 0)
    }

    pub fn with_recorded_prefix(enabled: bool, recorded_len: usize) -> Self {
        Self {
            enabled,
            groups: Vec::new(),
            recorded_len,
            initial_prefix: recorded_len,
            bc_forced: Vec::new(),
            farkas_ray: None,
        }
    }

    /// The collected certificate groups, in solve order.
    pub fn groups(&self) -> &[RcFixGroup] {
        &self.groups
    }

    /// The BC-forced closure literals interleaved with the groups (see the field
    /// doc). Each `(var, value, prefix)` is emitted as a `rup` unit before the
    /// first group whose `prefix_len() >= prefix`.
    pub fn bc_forced(&self) -> &[(VarId, bool, usize)] {
        &self.bc_forced
    }

    /// Consume the log, yielding its certificate groups, interleaved BC-forced
    /// literals, and the Farkas dual-ray (present only for an elementary-projection
    /// infeasibility).
    pub fn into_parts(self) -> CertParts {
        (self.groups, self.bc_forced, self.farkas_ray)
    }

    /// Record the Farkas dual-ray of an elementary-projection (LP) conflict from
    /// the transient conflict direction that `compute_step_size` reported
    /// infeasible. The emitter prices each constraint's `>=`/`<=` row by the
    /// signed multiplier `eq_weight(i) − slack_coeff(i)`: at infeasibility no
    /// hard cap bounds the step, so every inequality's `slack_coeff` is `≤ 0`,
    /// making `−slack_coeff(i) ≥ 0` a valid Farkas multiplier on the `>=` row;
    /// an equality's signed `eq_weight` selects the row matching its sign. No-op
    /// when disabled.
    pub(super) fn record_farkas_ray(&mut self, dir: &Direction, nc: usize) {
        if !self.enabled {
            return;
        }
        let ray = (0..nc)
            .map(|i| {
                let c = ConstraintId(i as u32);
                to_r(dir.eq_weight(c)) - to_r(dir.slack_coeff(c))
            })
            .collect();
        self.farkas_ray = Some(ray);
    }

    /// Snapshot the live dual `rc` as the certificate for the fixings appended to
    /// `rc_fixed` since the last call. No-op when disabled or when no new fixings
    /// were made.
    ///
    /// **Must be called while `rc` is a consistent dual** — `δ_∅`, the slacks, and
    /// the just-fixed variables' reduced costs all in sync — i.e. immediately at
    /// the fixing site, before any further EPT mutates the dual.
    pub(super) fn record(&mut self, rc: &mut ReducedCosts, nc: usize, rc_fixed: &[(VarId, bool)]) {
        if rc_fixed.len() <= self.recorded_len {
            return;
        }
        for &(j, value) in &rc_fixed[self.recorded_len..] {
            rc.materialize_fixing(j, value);
        }
        if !self.enabled {
            self.recorded_len = rc_fixed.len();
            return;
        }
        let slack = (0..nc)
            .map(|i| rc.rc_slack(ConstraintId(i as u32)))
            .collect();
        let unit = (0..rc.num_vars())
            .map(|j| {
                let var = VarId(j as u32);
                rc.fixed_value(var).zip(rc.unit_multiplier(var))
            })
            .collect();
        self.groups.push(RcFixGroup {
            slack,
            unit,
            prefix_len: self.recorded_len,
            fixed: rc_fixed[self.recorded_len..].to_vec(),
        });
        self.recorded_len = rc_fixed.len();
    }
}
