//! Certificates collected during a solve: the dual that justified each batch
//! of reduced-cost fixings, the bound-consistency literals between them, and
//! the Farkas ray of an infeasibility. Consumed by the proof emitter and the
//! certificate verifier.

use super::*;
use crate::cuts::Placement;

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
    /// The proof being written as the solve goes, when the solver streams it
    /// ([`crate::solver::Solver::stream_proof`]): each group is written at
    /// its fixing site instead of (or, under verification, as well as) being
    /// stored.
    pub(super) stream: Option<Box<ProofStream<'static>>>,
    /// How much of the solve's bound-consistency log and of its learned
    /// constraints the stream has been given.
    bc_streamed: usize,
    learned_streamed: usize,
    /// Whether the solver needs the learned constraints' derivations after
    /// the stream has them (a proof tracer, or a stored certificate).
    keep_derivations: bool,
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
            stream: None,
            bc_streamed: 0,
            learned_streamed: 0,
            keep_derivations: true,
        }
    }

    /// Write the solve's facts to `stream` as they happen.
    /// With `keep_derivations` false the learned constraints' derivations,
    /// and the terms of those that are no rows, are dropped once streamed.
    pub fn with_stream(
        mut self,
        stream: Option<Box<ProofStream<'static>>>,
        keep_derivations: bool,
    ) -> Self {
        self.stream = stream;
        self.keep_derivations = keep_derivations;
        self
    }

    /// Give back the stream, after the solve.
    pub fn take_stream(&mut self) -> Option<Box<ProofStream<'static>>> {
        self.stream.take()
    }

    /// Whether the solve must record the facts a proof is made of: the
    /// bound-consistency literals and the learned rows' derivations.
    pub fn collecting(&self) -> bool {
        self.enabled || self.stream.is_some()
    }

    /// Write to the stream the bound-consistency literals logged since the
    /// last call; `log` is the solve's log. They are written at once: each
    /// was forced by the rows and the fixings made so far, every one of which
    /// the stream already holds. Unless the certificate is stored as well,
    /// the log is then emptied.
    pub(super) fn stream_bc(&mut self, log: &mut Vec<(VarId, bool, usize)>) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        stream.bound_consistency(log[self.bc_streamed..].iter().copied());
        stream.flush_bound_consistency();
        if self.enabled {
            self.bc_streamed = log.len();
        } else {
            // Freed, not cleared: the first closure logs most of its literals.
            *log = Vec::new();
        }
    }

    /// Derive in the stream the constraints learned since the last call, which
    /// must be whole analyses. `matrix` holds the rows added so far.
    pub(super) fn stream_learned(&mut self, learned: &mut LearnedRows, matrix: &ConstraintMatrix) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        let pending = &learned.pending[self.learned_streamed..];
        if pending.is_empty() {
            return;
        }
        // The terms of the rows in the matrix, which the matrix holds.
        let in_matrix: Vec<Vec<(VarId, i64)>> = pending
            .iter()
            .map(|p| match p.placement {
                Placement::Row(c) => matrix.row(c).collect(),
                _ => Vec::new(),
            })
            .collect();
        let rows: Vec<(LoggedRow<'_>, bool)> = pending
            .iter()
            .zip(&in_matrix)
            .map(|(p, terms)| {
                let (row, terms, rhs, stated): (_, &[(VarId, i64)], _, _) = match p.placement {
                    Placement::Row(c) => (Some(c), terms, matrix.rhs(c), true),
                    Placement::Restart => {
                        let row = p
                            .row
                            .as_ref()
                            .expect("a row added after the solve has terms");
                        (None, &row.terms, row.rhs, true)
                    }
                    Placement::ProofOnly => (None, &[], 0, false),
                };
                let logged = LoggedRow {
                    row,
                    terms,
                    rhs,
                    derivation: p.derivation.as_ref(),
                };
                (logged, stated)
            })
            .collect();
        stream.learned(learned.first_index + self.learned_streamed, &rows);
        drop(rows);
        if !self.keep_derivations {
            for p in &mut learned.pending[self.learned_streamed..] {
                p.derivation = None;
                if p.placement == Placement::ProofOnly {
                    p.row = None;
                }
            }
        }
        self.learned_streamed = learned.pending.len();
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
        if !self.collecting() {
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
    ///
    /// When the solve streams its proof, the group is written to it here, from
    /// the live dual over `matrix` (the solve's rows, learned ones included).
    pub(crate) fn record(
        &mut self,
        rc: &mut ReducedCosts,
        matrix: &ConstraintMatrix,
        rc_fixed: &[(VarId, bool)],
    ) {
        if rc_fixed.len() <= self.recorded_len {
            return;
        }
        for &(j, value) in &rc_fixed[self.recorded_len..] {
            rc.materialize_fixing(j, value);
        }
        let nc = matrix.num_constraints();
        if let Some(stream) = self.stream.as_mut() {
            let rc_ref: &ReducedCosts = rc;
            stream.group(
                matrix,
                rc_ref.num_vars(),
                self.recorded_len,
                &rc_fixed[self.recorded_len..],
                (0..nc).filter_map(|i| {
                    let s = rc_ref.rc_slack(ConstraintId(i as u32));
                    (!s.is_zero()).then(|| (i, to_r(s)))
                }),
            );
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
