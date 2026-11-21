//! VeriPB proof emission from a finished solve (see `docs/VERIPB.md`).

use super::*;

/// Summary of an emitted proof log.
#[derive(Debug)]
pub struct ProofSummary {
    /// Whether an unchecked upper-bound axiom (`obj <= ub-1`) was written; when
    /// true, the `.pbp` certifies only the lower bound and VeriPB reports an
    /// unchecked assumption.
    pub used_unchecked_axiom: bool,
    /// Whether the same cutoff was instead derived from a solution logged in the
    /// proof (`soli`), which VeriPB checks. Exclusive with
    /// `used_unchecked_axiom`; both are false when no cutoff was set.
    pub logged_solution: bool,
    /// The lower bound asserted in the conclusion, `ceil(δ_∅)` plus the
    /// objective offset. For an
    /// infeasibility refutation this is the ub the closure conflict rests on (the
    /// conclusion is `BOUNDS ub INF`), or `0` when the conclusion is `INF INF`
    /// (unconditional infeasibility, no ub axiom).
    pub lower_bound: num_bigint::BigInt,
    /// True when the proof is an infeasibility refutation (a `rup` contradiction)
    /// rather than a lower-bound certificate. A ub-dependent conflict concludes a
    /// lower bound `obj >= ub`; a ub-independent one concludes `INF INF`.
    pub infeasible: bool,
}

/// What [`emit_prooflog`] should certify.
pub enum ProofGoal<'a> {
    /// Certify `obj >= ceil(final_bound)` from the converged dual. The emitter
    /// picks the floored reconstruction, or folds `bc_closure` for an integer
    /// bound δ_∅ > LP_opt.
    Bound {
        /// The accumulated lower bound `δ_∅` to certify.
        final_bound: Rational,
        /// The full converged BC-forced closure (the emitter decides whether to
        /// fold it or floor every variable).
        bc_closure: &'a [Option<bool>],
        /// The bound exceeds the objective's range over the box
        /// ([`InfeasibilitySource::ObjectiveBox`]): follow the derived bound
        /// with a `rup` contradiction and conclude infeasibility.
        refute: bool,
    },
    /// Certify infeasibility. With `farkas_ray` `None` (a bound-consistency
    /// conflict), terminate with a `rup` contradiction — VeriPB replays the same
    /// integer unit propagation over the derived fixings and rows. With a ray
    /// present (an elementary-projection / LP conflict), emit a single `pol` that
    /// prices the reduced rows by the ray and floors every residual variable to
    /// its box bound, deriving a `0 >= positive` contradiction.
    Infeasible {
        /// The signed per-row Farkas multipliers, or `None` for a
        /// bound-consistency conflict. See [`CertLog::record_farkas_ray`].
        farkas_ray: Option<&'a [Rational]>,
    },
}

/// Floor variable `k`'s reduced-cost term out of a `pol` accumulator, leaving
/// its objective coefficient: add the literal axiom that cancels `d_s_k = D·s_k`
/// (`~x_k >= 0` when positive, `x_k >= 0` when negative).
pub(super) fn prooflog_floor_var(
    b: &mut crate::prooflog::PolBuilder,
    k: usize,
    d_s_k: &num_bigint::BigInt,
) {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    if d_s_k.is_zero() {
        return;
    }
    if d_s_k.is_positive() {
        let co = [(k, BigInt::from(-1))];
        let t = Term {
            token: format!("~x{}", k + 1),
            coeffs: &co,
            rhs: BigInt::from(-1),
        };
        b.add(&t, d_s_k);
    } else {
        let co = [(k, BigInt::from(1))];
        let t = Term {
            token: format!("x{}", k + 1),
            coeffs: &co,
            rhs: BigInt::zero(),
        };
        b.add(&t, &(-d_s_k));
    }
}

/// Fold a BC-forced variable `k` (`forced_to_one`: `true` = forced to 1,
/// `false` = forced to 0; derived unit constraint id `uid`) out of a `pol`
/// accumulator, substituting `x_k` by its forced value exactly. Like
/// [`prooflog_floor_var`] but uses the derived unit (rather than the trivial
/// axiom) when that yields the tighter `b'`-folded bound.
///
/// This drives a coefficient to whatever the caller's accumulator needs (e.g.
/// the per-group propagation certificate zeroes it); for the *final objective
/// bound*, where `coeff(k)` must land on `d·obj_k`, a variable forced to 1 also
/// needs the `b'_i = b_i − a_{ik}` substitution — use [`prooflog_fold_to_one`].
pub(super) fn prooflog_fold_var(
    b: &mut crate::prooflog::PolBuilder,
    k: usize,
    forced_to_one: bool,
    uid: usize,
    d_s_k: &num_bigint::BigInt,
) {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    use num_traits::One;
    if d_s_k.is_zero() {
        return;
    }
    let (token, coeff, rhs, mult) = match (forced_to_one, d_s_k.is_negative()) {
        // x_k = 1, d_s_k >= 0: `~x_k >= 0` × d_s_k.
        (true, false) => (
            format!("~x{}", k + 1),
            BigInt::from(-1),
            BigInt::from(-1),
            d_s_k.clone(),
        ),
        // x_k = 1, d_s_k < 0: derived unit `x_k >= 1` × (-d_s_k).
        (true, true) => (format!("{uid}"), BigInt::from(1), BigInt::one(), -d_s_k),
        // x_k = 0, d_s_k >= 0: derived unit `~x_k >= 1` × d_s_k.
        (false, false) => (
            format!("{uid}"),
            BigInt::from(-1),
            BigInt::zero(),
            d_s_k.clone(),
        ),
        // x_k = 0, d_s_k < 0: `x_k >= 0` × (-d_s_k).
        (false, true) => (
            format!("x{}", k + 1),
            BigInt::from(1),
            BigInt::zero(),
            -d_s_k,
        ),
    };
    let co = [(k, coeff)];
    let t = Term {
        token,
        coeffs: &co,
        rhs,
    };
    b.add(&t, &mult);
}

/// A row after reduction by a crisp assignment: `(pbp constraint id, nonzero
/// `(var, coeff)` pairs, rhs)`.
pub(super) type ReducedRow = (usize, Vec<(usize, num_bigint::BigInt)>, num_bigint::BigInt);

/// Emit the VeriPB `pol` that reduces one `>=`-normalized row (`token`,
/// `coeffs`, `rhs`) by the crisp `assign`ment — each `Some((value, unit_id))`
/// entry substitutes that variable's fixed value into the row via
/// [`prooflog_fold_var`], leaving a constraint over only the still-free
/// variables. Returns the reduced row's id, coefficients, and rhs. When no
/// assigned variable appears in the row nothing is emitted and `orig_id` (with
/// the row unchanged) is returned.
///
/// This is the mechanism behind "use the reduced constraint in the `pol`": the
/// stored group dual is a dual of the LP reduced by the fixed variables, so its
/// multipliers must be applied to these reduced rows, not to the original ones.
/// The proof only *logs* each reduction; VeriPB checks it.
pub(super) fn reduce_row(
    w: &mut crate::prooflog::PbpWriter<'_>,
    pb: &mut crate::prooflog::PolBuilder,
    orig_id: usize,
    token: &str,
    coeffs: &[(usize, num_bigint::BigInt)],
    rhs: &num_bigint::BigInt,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<ReducedRow> {
    use crate::prooflog::Term;
    use num_bigint::BigInt;
    use num_traits::{One, Zero};
    // Work on the row's own columns only: the fold touches no other column,
    // and a pass over every column per row is quadratic on a large model.
    if !coeffs
        .iter()
        .any(|(k, c)| !c.is_zero() && assign[*k].is_some())
    {
        return Ok((orig_id, coeffs.to_vec(), rhs.clone()));
    }
    pb.add(
        &Term {
            token: token.to_string(),
            coeffs,
            rhs: rhs.clone(),
        },
        &BigInt::one(),
    );
    // In increasing column order, with each column once, as a pass over all
    // columns would visit them.
    let mut columns: Vec<usize> = coeffs.iter().map(|&(k, _)| k).collect();
    columns.sort_unstable();
    columns.dedup();
    for &k in &columns {
        if let Some((v, uid)) = assign[k] {
            let a = pb.coeff(k).clone();
            if !a.is_zero() {
                prooflog_fold_var(pb, k, v, uid, &a);
            }
        }
    }
    let prog = pb.finish(None);
    let id = w.pol(&prog)?;
    let rc: Vec<(usize, BigInt)> = columns
        .iter()
        .filter_map(|&k| {
            let c = pb.coeff(k);
            if c.is_zero() {
                None
            } else {
                Some((k, c.clone()))
            }
        })
        .collect();
    let reduced_rhs = pb.rhs().clone();
    pb.reset(columns);
    Ok((id, rc, reduced_rhs))
}

/// Reduce a cached row *further* by any newly-fixed literal, in place. The row
/// `rr` is the latest reduced form `(id, coeffs, rhs)` (initially the original
/// row); [`reduce_row`] folds only the crisp variables still present (earlier
/// substitutions already zeroed their coefficients), so this substitutes exactly
/// the literals fixed since the last call and updates `rr` to the new id/row.
/// When nothing new is present the row (and its id) are unchanged and nothing is
/// emitted. This is the reduced-constraint map: each row carries the proof id of
/// its most-reduced form, so a `pol` — a group's or the final bound's — references
/// the row already reduced by the crisp closure, with no reconstruction.
pub(super) fn reduce_cached(
    w: &mut crate::prooflog::PbpWriter<'_>,
    pb: &mut crate::prooflog::PolBuilder,
    rr: &mut ReducedRow,
    assign: &[Option<(bool, usize)>],
) -> std::io::Result<()> {
    let token = format!("{}", rr.0);
    *rr = reduce_row(w, pb, rr.0, &token, &rr.1, &rr.2, assign)?;
    Ok(())
}

/// Why [`emit_prooflog`] could not finish writing a proof.
///
/// `FractionalUpperBound` is input-dependent: a caller can set a non-integer
/// upper bound via [`crate::solver::Solver::set_upper_bound`], and the `.pbp`
/// upper-bound axiom `obj <= ub - 1` only makes sense for an integer `ub`.
///
/// `SelfCheckFailed` covers the emitter's provenance invariants — facts a
/// complete certificate log must supply but is missing: an rc-fixing group
/// without the upper-bound axiom its dual prices, or a converged crisp variable
/// with no derived unit to fold into the final bound. Per `docs/VERIPB.md`'s "emit
/// faithful claims and let VeriPB check them": these are should-never-fire
/// invariants — if one does, the log is incomplete, an emitter/solver bug to
/// fix (never floored over), never a user-input error.
#[derive(Debug)]
pub enum ProofEmitError {
    /// Writing the `.opb` or `.pbp` failed.
    Io(io::Error),
    /// The upper bound is set but not an integer.
    FractionalUpperBound(Rational),
    /// A provenance invariant failed while assembling a `pol` or `rup` step;
    /// `detail` is the missing fact.
    SelfCheckFailed { detail: String },
}

impl ProofEmitError {
    fn self_check(detail: impl Into<String>) -> Self {
        ProofEmitError::SelfCheckFailed {
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for ProofEmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofEmitError::Io(e) => write!(f, "proof log I/O error: {e}"),
            ProofEmitError::FractionalUpperBound(ubv) => write!(
                f,
                "proof log unsupported: the upper bound axiom requires an \
                 integer upper bound, got {ubv}"
            ),
            ProofEmitError::SelfCheckFailed { detail } => write!(
                f,
                "proof log emitter is missing a required fact ({detail}); the \
                 certificate log is incomplete — an emitter/solver bug, not a \
                 user-input error — please report it"
            ),
        }
    }
}

impl std::error::Error for ProofEmitError {}

impl From<io::Error> for ProofEmitError {
    fn from(e: io::Error) -> Self {
        ProofEmitError::Io(e)
    }
}

/// Close an infeasibility refutation whose contradiction has been derived.
///
/// A ub-dependent refutation (rc-fixings rest on the unchecked `obj <= ub-1`
/// axiom) refutes `obj <= ub-1`, i.e. certifies the lower bound `obj >= ub`. A
/// ub-independent one (no axiom) is unconditional infeasibility, optimum +∞.
/// `used_axiom ⇔ ub.is_some()`.
pub(super) fn conclude_infeasible(
    w: &mut crate::prooflog::PbpWriter<'_>,
    ub: Option<Rational>,
    objective_offset: i64,
    used_axiom: bool,
    logged_solution: bool,
) -> Result<ProofSummary, ProofEmitError> {
    use num_bigint::BigInt;
    use num_traits::Zero;
    w.raw("output NONE;")?;
    let lb = match ub {
        Some(u) => {
            let lb = BigInt::from(*u.numer()) + objective_offset;
            w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
            lb
        }
        None => {
            w.raw("conclusion BOUNDS INF INF;")?;
            BigInt::zero()
        }
    };
    w.raw("end pseudo-Boolean proof;")?;
    Ok(ProofSummary {
        used_unchecked_axiom: used_axiom,
        logged_solution,
        lower_bound: lb,
        infeasible: true,
    })
}

/// Emit an OPB 0/1 ILP and a VeriPB (`.pbp`) cutting-planes proof of the lower
/// bound that certifies every reduced-cost fixing. See [`crate::prooflog`] for
/// the proof shape and scope (non-negative objective; inequalities and
/// equalities, the latter split into `>=`/`<=` rows); callers must validate the
/// scope first, and must ensure the converged dual reconstructs the bound (no
/// rounding-zero loss).
///
/// `obj` is the original objective (for the OPB and the conclusion), and
/// `objective_offset` a constant added to it: it is written as the OPB
/// objective's constant term and added to every bound the conclusion states,
/// and nothing else sees it. `eff_obj`
/// is the solver's internal objective the dual is consistent with — they differ
/// when the upper-bound ceiling clamps a coefficient toward 0, which lowers the
/// cost of the literal that carries it (`x_k` for a positive coefficient,
/// `~x_k` for a negative one). The gap is bridged with `(obj_k − eff_obj_k)·
/// (x_k >= 0)` axioms for a positive coefficient and `(eff_obj_k − obj_k)·
/// (~x_k >= 0)` for a negative one, so the bound, derived in `eff_obj` space,
/// lifts to the real objective. The second costs `eff_obj_k − obj_k` on the
/// right-hand side: the two objectives' constants (the sums of their negative
/// coefficients) differ by that much.
///
/// On error, `opb` and `pbp` may already hold a partially written stream (the
/// `.opb` is written in full up front, but the `.pbp` can fail midway through
/// a group's `pol` or the final bound); callers must discard both outputs
/// rather than treat them as a usable partial proof.
#[allow(clippy::too_many_arguments)]
pub fn emit_prooflog(
    problem: &Problem<'_>,
    obj: &[i64],
    objective_offset: i64,
    eff_obj: &[i64],
    ub: Option<Rational>,
    incumbent: Option<&[bool]>,
    rc: &ReducedCosts,
    groups: &[RcFixGroup],
    bc_forced: &[(VarId, bool, usize)],
    learned: &[LoggedRow<'_>],
    goal: ProofGoal<'_>,
    opb: &mut dyn Write,
    pbp: &mut dyn Write,
) -> Result<ProofSummary, ProofEmitError> {
    use crate::prooflog::{
        BigRational, PbpWriter, PolBuilder, Term, denom_lcm, opb_rows, rat_to_big, write_opb,
    };
    use num_bigint::BigInt;
    use num_traits::{One, Signed, Zero};

    let matrix = problem.matrix;
    let nv = obj.len();
    let nc = matrix.num_constraints();
    debug_assert!(
        obj.iter().zip(eff_obj).all(|(&o, &e)| if o >= 0 {
            (0..=o).contains(&e)
        } else {
            (o..=0).contains(&e)
        }),
        "bridge requires eff_obj between 0 and obj componentwise"
    );

    // ---- OPB: the LP as a 0/1 ILP ----
    // A learned row is not part of the model: the proof derives it.
    let mut derived = vec![false; nc];
    for c in learned.iter().filter_map(|entry| entry.row) {
        derived[c.0 as usize] = true;
    }
    write_opb(opb, obj, objective_offset, matrix, &derived)?;

    // Row layout: each inequality is one `>=` row; each equality is a `>=` row
    // plus a `<=` row (`Σ −a x >= −b`). A `pol` selects the row whose
    // non-negative multiplier matches the sign of the (signed) dual.
    let mut rows = opb_rows(matrix, &derived);

    // One constraint's pol forms: the `>=` row (`coeffs`/`rhs`) and, for an
    // equality, the `<=` row (`neg_coeffs`/`neg_rhs` = the `>=` form negated).
    // Row proof ids live in `rows` (`ge_id`/`le_id`); the reduced-constraint map
    // below seeds its entries from these.
    struct CConstr {
        coeffs: Vec<(usize, BigInt)>,
        neg_coeffs: Vec<(usize, BigInt)>,
        rhs: BigInt,
        neg_rhs: BigInt,
    }
    let cterms: Vec<CConstr> = (0..nc)
        .map(|i| {
            let cid = ConstraintId(i as u32);
            let coeffs: Vec<(usize, BigInt)> = matrix
                .row(cid)
                .map(|(j, a)| (j.0 as usize, BigInt::from(a)))
                .collect();
            let rhs = BigInt::from(matrix.rhs(cid));
            let (neg_coeffs, neg_rhs) = match rows.le_id[i] {
                Some(_) => {
                    let neg: Vec<(usize, BigInt)> = coeffs.iter().map(|(j, a)| (*j, -a)).collect();
                    (neg, -&rhs)
                }
                None => (Vec::new(), BigInt::zero()),
            };
            CConstr {
                coeffs,
                neg_coeffs,
                rhs,
                neg_rhs,
            }
        })
        .collect();
    // Reduced-constraint map: the latest reduced form of each row's `>=`
    // orientation and (for an equality) its `<=` orientation, seeded to the
    // original rows. Every reduction (a group's or the final bound's) folds the
    // crisp literals fixed since the row was last reduced and rewrites the entry
    // to the new proof id, so a later `pol` references the row already reduced by
    // the crisp closure — no reconstruction, no fold accounting.
    let mut red_ge: Vec<ReducedRow> = (0..nc)
        .map(|i| {
            (
                rows.ge_id[i],
                cterms[i].coeffs.clone(),
                cterms[i].rhs.clone(),
            )
        })
        .collect();
    let mut red_le: Vec<Option<ReducedRow>> = (0..nc)
        .map(|i| {
            rows.le_id[i].map(|le| (le, cterms[i].neg_coeffs.clone(), cterms[i].neg_rhs.clone()))
        })
        .collect();
    // Bridge effective-objective coefficients up to the real objective: a
    // positive gap `obj_k − eff_obj_k` by `x_k >= 0`, a negative one (a negative
    // coefficient clamped toward 0) by `~x_k >= 0`, i.e. `−x_k >= −1`, so every
    // multiplier is non-negative. A column in `fixed` is skipped: the reduced
    // rows substitute it out, and the final bound lifts it from 0 to `d·obj_k`
    // in one step, so bridging it as well would price its gap twice.
    let add_bridge = |b: &mut PolBuilder, d: &BigInt, fixed: &[Option<bool>]| {
        for k in 0..nv {
            if fixed.get(k).copied().flatten().is_some() {
                continue;
            }
            let gap = obj[k] - eff_obj[k];
            if gap > 0 {
                let co = [(k, BigInt::from(1))];
                let t = Term {
                    token: format!("x{}", k + 1),
                    coeffs: &co,
                    rhs: BigInt::zero(),
                };
                b.add(&t, &(d * BigInt::from(gap)));
            } else if gap < 0 {
                let co = [(k, BigInt::from(-1))];
                let t = Term {
                    token: format!("~x{}", k + 1),
                    coeffs: &co,
                    rhs: BigInt::from(-1),
                };
                b.add(&t, &(d * BigInt::from(-gap)));
            }
        }
    };

    // ---- PBP header ----
    let mut w = PbpWriter::new(pbp);
    w.header(rows.total)?;

    // ---- learned rows (§9.5), in the order they were learned ----
    // Each is derived by the `pol` of its derivation, which cites model rows
    // and earlier learned constraints; a row in the matrix is then stated by
    // `ia` as the solver holds it. A removed one is `0 ≥ 0`. A learned row in
    // the matrix then stands for its `≥` row.
    //
    // A step of a later row's derivation (an intermediate resolvent of
    // conflict analysis) that the rest of the chain cites once is not written:
    // its expression goes inside the `pol` that cites it, so an analysis
    // leaves the checker one constraint, not one per resolution step. One
    // cited more often is written and cited by id; one never cited is not
    // needed.
    let mut cites = vec![0u32; learned.len()];
    for entry in learned {
        if let Some(derivation) = entry.derivation {
            derivation.for_each_cited(|r| {
                if let CutRow::Learned(k) = r {
                    cites[k] += 1;
                }
            });
        }
    }
    // Not written: an intermediate whose expression is inlined, or unused.
    const NOT_WRITTEN: usize = usize::MAX;
    let mut inlined: Vec<Option<String>> = vec![None; learned.len()];
    let mut learned_ids: Vec<usize> = Vec::with_capacity(learned.len());
    for (index, entry) in learned.iter().enumerate() {
        let id = match entry.derivation {
            None => w.rup(">= 0")?,
            // A column's definition: the `red` line states the row.
            Some(derivation) if derivation.introduction.is_some() => {
                let introduction = derivation.introduction.expect("matched");
                w.line(&introduction.veripb_line(entry.terms, entry.rhs))?
            }
            Some(derivation) => {
                let lines = derivation
                    .veripb_lines(|e, le| match e {
                        CutRow::Row(e) => {
                            let i = e.0 as usize;
                            if le {
                                rows.le_id[i]
                            } else {
                                Some(rows.ge_id[i])
                            }
                            .map(|id| id.to_string())
                        }
                        CutRow::Learned(k) => inlined[k].take().or_else(|| {
                            learned_ids
                                .get(k)
                                .filter(|&&id| id != NOT_WRITTEN)
                                .map(|id| id.to_string())
                        }),
                    })
                    .ok_or_else(|| ProofEmitError::SelfCheckFailed {
                        detail: format!("learned constraint {index} cites a row with no proof id"),
                    })?;
                if entry.row.is_none() && derivation.definition.is_none() && cites[index] <= 1 {
                    if cites[index] == 1
                        && let [line] = lines.as_slice()
                    {
                        let expr = line.strip_prefix("pol ").and_then(|l| l.strip_suffix(';'));
                        inlined[index] = expr.map(str::to_owned);
                    }
                    if cites[index] == 0 || inlined[index].is_some() {
                        learned_ids.push(NOT_WRITTEN);
                        continue;
                    }
                }
                let mut from = None;
                for line in &lines {
                    from = Some(w.line(line)?);
                }
                match (from, entry.row) {
                    // A step of a later row's derivation, or a slack's
                    // definition, is what its lines derive; the analysis never
                    // holds it as a row.
                    (Some(from), None) => from,
                    (Some(from), Some(_)) => {
                        w.implied(&veripb_row(entry.terms, entry.rhs), from)?
                    }
                    (None, _) => w.rup(&veripb_row(entry.terms, entry.rhs))?,
                }
            }
        };
        learned_ids.push(id);
        if let Some(c) = entry.row {
            rows.ge_id[c.0 as usize] = id;
            red_ge[c.0 as usize].0 = id;
        }
    }

    // ---- the cutoff: obj <= ub-1  <=>  Σ -obj_j x_j >= 1-ub ----
    // Derived from a logged solution worth `ub` when the caller supplied one
    // (VeriPB rule `soli`), and asserted as an unchecked axiom (rule `a`)
    // otherwise. Either way the constraint that enters the database is the
    // same, so everything downstream reduces and prices it identically.
    let mut used_axiom = false;
    let mut logged_solution = false;
    // The cutoff constraint's reduced form (map entry): its pbp id, coeffs, rhs,
    // reduced by the crisp prefix as the group `pol`s consume it.
    let mut red_ub: Option<ReducedRow> = None;
    // Scratch for `reduce_cached`, emptied after each row it reduces.
    let mut reduce_scratch = crate::prooflog::PolBuilder::new(nv);
    if let Some(ubv) = ub {
        if *ubv.denom() != 1 {
            return Err(ProofEmitError::FractionalUpperBound(ubv));
        }
        let rhs = BigInt::one() - BigInt::from(*ubv.numer());
        let coeffs: Vec<(usize, BigInt)> = obj
            .iter()
            .enumerate()
            .filter(|&(_, &o)| o != 0)
            .map(|(j, &o)| (j, BigInt::from(-o)))
            .collect();
        let id = match incumbent {
            Some(assignment) => {
                logged_solution = true;
                let bits = slack_bits_at(learned, assignment);
                w.solution_improving(assignment, &bits, &BigInt::from(*ubv.numer()))?
            }
            None => {
                let mut body = String::new();
                for (j, c) in &coeffs {
                    body.push_str(&format!(" {} x{}", c, j + 1));
                }
                body.push_str(&format!(" >= {rhs}"));
                used_axiom = true;
                w.axiom(&body)?
            }
        };
        red_ub = Some((id, coeffs, rhs));
    }

    // ---- per-group rc-fixing certificates ----
    // BC-forced facts are `rup` units, rc-fixings are reduced-cost `pol`
    // derivations. The BC-forced closure is a *consumed solver fact*
    // (`bc_forced`: each literal tagged with the rc-fixed prefix length at which
    // it became forced) — no propagation is re-run here. Each BC literal is
    // emitted just before the first group whose `prefix_len() ≥` its tag, so it
    // sits in VeriPB's database (and folds into that group's `pol`s) exactly when
    // it is RUP-derivable from the rows plus the earlier groups' fixings. VeriPB
    // re-derives the propagation itself; the tag only fixes the interleave.
    // Current crisp assignment for row reduction: `Some((value, derived-unit id))`
    // for every variable fixed by an earlier group or forced by bound consistency.
    // `reduce_row` substitutes these into the rows the group dual prices.
    let mut crisp: Vec<Option<(bool, usize)>> = vec![None; nv];
    let mut bc_unit_id: Vec<Option<usize>> = vec![None; nv];
    // Constraint id of each rc-fixing's derived `rup` unit. Kept separate from
    // `bc_unit_id`: group `pol`s floor rc-fixed co-variables (matching the
    // group-dual identity `verify_rc_fix_certificate` checks), while the *final*
    // bound `pol` folds the whole crisp closure — rc-fixed units included.
    let mut rc_unit_id: Vec<Option<usize>> = vec![None; nv];
    // Cursor into `bc_forced`; `emit_bc_up_to(prefix)` emits every not-yet-emitted
    // literal with `tag <= prefix` as a `rup` unit and seeds `crisp` /
    // `bc_unit_id` so the group's reduced rows and the final `pol` fold it.
    let mut bc_cursor = 0usize;
    macro_rules! emit_bc_up_to {
        ($prefix:expr) => {{
            let prefix: usize = $prefix;
            while bc_cursor < bc_forced.len() && bc_forced[bc_cursor].2 <= prefix {
                let (j, vv, _) = bc_forced[bc_cursor];
                bc_cursor += 1;
                let ji = j.0 as usize;
                // Emit every BC-forced literal (dedup only). A variable that is
                // *also* rc-fixed is still derived here via its BC `rup` unit; the
                // group loop then skips its redundant reduced-cost `pol`.
                if bc_unit_id[ji].is_some() {
                    continue;
                }
                let lit = if vv {
                    format!("+1 x{}", ji + 1)
                } else {
                    format!("+1 ~x{}", ji + 1)
                };
                let id = w.rup(&format!("{lit} >= 1"))?;
                bc_unit_id[ji] = Some(id);
                crisp[ji] = Some((vv, id));
            }
        }};
    }

    for group in groups.iter() {
        // rc-fixing groups rest on the upper-bound axiom (the group dual prices
        // the ub row). Without it the group `pol`s would reference a row that was
        // never emitted.
        if red_ub.is_none() {
            return Err(ProofEmitError::self_check(
                "rc-fixing groups require an upper-bound axiom",
            ));
        }
        // Emit every BC fact forced before this group as a `rup` unit; they enter
        // `crisp` so the reduced rows below substitute them.
        emit_bc_up_to!(group.prefix_len());
        // Group dual: clear denominators and form D·slack.
        let slacks: Vec<Rational> = (0..nc).map(|i| group.multiplier(i)).collect();
        let d = denom_lcm(slacks.iter().copied());
        let m: Vec<BigInt> = slacks
            .iter()
            .map(|&s| (rat_to_big(s) * BigRational::from(d.clone())).to_integer())
            .collect();
        // Reduce each participating row and the ub axiom by the literals fixed
        // since they were last reduced, updating the reduced-constraint map
        // (reduce-from-previous: earlier groups' substitutions already zeroed
        // their columns, so only this prefix's new fixings are folded now). The
        // stored group dual is a dual of that reduced LP, so its multipliers price
        // these reduced rows; the group's own fixings stay free.
        for i in 0..nc {
            if m[i].is_zero() {
                continue;
            }
            if m[i].is_positive() {
                reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
            } else {
                let le = red_le[i]
                    .as_mut()
                    .expect("negative multiplier needs a `<=` row");
                reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
            }
        }
        reduce_cached(
            &mut w,
            &mut reduce_scratch,
            red_ub.as_mut().unwrap(),
            &crisp,
        )?;

        // Already derived as a BC `rup` unit with the same value (the variable
        // is both BC-forced and rc-fixed): the literal is in the database and
        // needs nothing more. A BC unit with the *opposite* value is a conflict
        // between the two (a later solve's row forcing the literal an earlier
        // rc-fixing ruled out), and the fixing's derivation is what the
        // refutation needs, so it is still derived.
        let pending = |crisp: &[Option<(bool, usize)>], ji: usize, v: bool| {
            !(bc_unit_id[ji].is_some() && crisp[ji].map(|(value, _)| value) == Some(v))
        };
        if !group
            .fixings()
            .iter()
            .any(|&(j, v)| pending(&crisp, j.0 as usize, v))
        {
            continue;
        }
        // One `pol` per group: `Σ m_i · reduced_row_i + D · reduced_ub`, the
        // group dual's bound against the cutoff. Every variable the group fixes
        // has a reduced cost above the gap it leaves, so this one constraint
        // propagates each fixing, and each is then a `rup` unit. VeriPB checks
        // that it does; the emitter does not.
        let mut b = PolBuilder::new(nv);
        for i in 0..nc {
            if m[i].is_zero() {
                continue;
            }
            let (id, coeffs, rhs) = if m[i].is_positive() {
                &red_ge[i]
            } else {
                red_le[i]
                    .as_ref()
                    .expect("negative multiplier needs a `<=` row")
            };
            let t = Term {
                token: format!("{id}"),
                coeffs,
                rhs: rhs.clone(),
            };
            b.add(&t, &m[i].abs());
        }
        let (uid, ucoeffs, urhs) = red_ub.as_ref().unwrap();
        let t = Term {
            token: format!("{uid}"),
            coeffs: ucoeffs,
            rhs: urhs.clone(),
        };
        b.add(&t, &d);
        let prog = b.finish(None);
        w.pol(&prog)?;
        for &(j, v) in group.fixings() {
            let ji = j.0 as usize;
            if !pending(&crisp, ji, v) {
                continue;
            }
            let lit = if v {
                format!("+1 x{}", ji + 1)
            } else {
                format!("+1 ~x{}", ji + 1)
            };
            let id = w.rup(&format!("{lit} >= 1"))?;
            rc_unit_id[ji] = Some(id); // the `rup` unit, for the final fold
            crisp[ji] = Some((v, id));
        }
    }
    // Flush any BC facts forced only by the last group's fixings (tag beyond every
    // group's prefix), so the final bound `pol` can fold the full closure.
    emit_bc_up_to!(usize::MAX);

    // The shared prefix above derived every rc-fixing literal into VeriPB's
    // constraint database. The Bound goal now reconstructs `obj >= ceil(δ_∅)`
    // from the converged dual; the Infeasible goal instead closes with a `rup`
    // contradiction — VeriPB replays the same integer unit propagation (RUP ⊇ our
    // BC) over those fixings and the rows to reach the empty clause.
    let (final_bound, bc_closure, refute): (Rational, &[Option<bool>], bool) = match goal {
        ProofGoal::Bound {
            final_bound,
            bc_closure,
            refute,
        } => (final_bound, bc_closure, refute),
        ProofGoal::Infeasible { farkas_ray } => {
            match farkas_ray {
                // Elementary-projection (LP) conflict: the ray is a non-negative
                // combination of the (reduced) rows that derives `0 >= positive`.
                // Price each row reduced by the full crisp closure, then floor
                // every residual variable to its box bound — the reduction has
                // already substituted the crisp columns, so a crisp variable
                // contributes no residual and a free one is cancelled against
                // `x_k >= 0` / `~x_k >= 0`. One `pol`, checked by VeriPB.
                Some(ray) => {
                    let dscale = denom_lcm(ray.iter().copied());
                    let m: Vec<BigInt> = ray
                        .iter()
                        .map(|&r| (rat_to_big(r) * BigRational::from(dscale.clone())).to_integer())
                        .collect();
                    for i in 0..nc {
                        if m[i].is_zero() {
                            continue;
                        }
                        if m[i].is_positive() {
                            reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
                        } else {
                            let le = red_le[i]
                                .as_mut()
                                .expect("negative Farkas multiplier needs a `<=` row");
                            reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
                        }
                    }
                    let mut b = PolBuilder::new(nv);
                    for i in 0..nc {
                        if m[i].is_zero() {
                            continue;
                        }
                        let (id, coeffs, rhs) = if m[i].is_positive() {
                            &red_ge[i]
                        } else {
                            red_le[i]
                                .as_ref()
                                .expect("negative Farkas multiplier needs a `<=` row")
                        };
                        b.add(
                            &Term {
                                token: format!("{id}"),
                                coeffs,
                                rhs: rhs.clone(),
                            },
                            &m[i].abs(),
                        );
                    }
                    // Drive every residual variable coefficient to zero against its
                    // box bound, leaving a term-free `0 >= B` with `B > 0`.
                    for k in 0..nv {
                        let residual = b.coeff(k).clone();
                        prooflog_floor_var(&mut b, k, &residual);
                    }
                    if b.tokens_is_empty() {
                        // A ray with no surviving rows cannot witness a
                        // contradiction; fall back to the `rup` refutation.
                        w.rup(">= 1")?;
                    } else {
                        let prog = b.finish(None);
                        w.pol(&prog)?;
                    }
                }
                // Bound-consistency conflict: a `rup` contradiction VeriPB replays
                // by integer unit propagation over the derived fixings and rows.
                None => {
                    w.rup(">= 1")?;
                }
            }
            return conclude_infeasible(&mut w, ub, objective_offset, used_axiom, logged_solution);
        }
    };

    // ---- final dual: obj >= ceil(δ_∅) ----
    // Price the converged dual over the rows reduced by the full crisp closure
    // (the reduced-constraint map, filled by the groups and completed here).
    // Because the reduced rows already substitute every fixed variable, the bound
    // is the plain dual sum, plus each forced-to-1 variable's objective banked on
    // its derived unit `x_k >= 1`, plus a trivial `x_k >= 0` lift for forced-to-0
    // and each free variable floored by its reduced cost — the `verify_dual`
    // identity over the reduced LP. No reconstruction and no fold accounting: with
    // the fixed columns gone, a forced-to-1 variable banks the *full* `d·obj_k`
    // directly, so `δ_∅` lands exactly. The emitter only logs; VeriPB verifies.
    let slacks: Vec<Rational> = (0..nc)
        .map(|i| to_r(rc.rc_slack(ConstraintId(i as u32))))
        .collect();
    let reported = rat_to_big(final_bound).ceil().to_integer();
    let d = denom_lcm(slacks.iter().copied());
    let m: Vec<BigInt> = slacks
        .iter()
        .map(|&s| (rat_to_big(s) * BigRational::from(d.clone())).to_integer())
        .collect();
    // Complete the map: reduce every priced row by whatever crisp literal it has
    // not yet folded (a row no group touched is reduced here for the first time).
    for i in 0..nc {
        if m[i].is_zero() {
            continue;
        }
        if m[i].is_positive() {
            reduce_cached(&mut w, &mut reduce_scratch, &mut red_ge[i], &crisp)?;
        } else {
            let le = red_le[i]
                .as_mut()
                .expect("negative multiplier needs a `<=` row");
            reduce_cached(&mut w, &mut reduce_scratch, le, &crisp)?;
        }
    }
    let mut b = PolBuilder::new(nv);
    for i in 0..nc {
        if m[i].is_zero() {
            continue;
        }
        let (id, coeffs, rhs) = if m[i].is_positive() {
            &red_ge[i]
        } else {
            red_le[i]
                .as_ref()
                .expect("negative multiplier needs a `<=` row")
        };
        b.add(
            &Term {
                token: format!("{id}"),
                coeffs,
                rhs: rhs.clone(),
            },
            &m[i].abs(),
        );
    }
    add_bridge(&mut b, &d, bc_closure);
    // Lift each variable's coefficient to `d·obj_k`. A forced-to-1 variable banks
    // `d·obj_k` on its derived unit `x_k >= 1`; a forced-to-0 one lifts off the
    // trivial `x_k >= 0` (banking nothing, since its column is already reduced
    // out); a free one is floored by its reduced cost. A variable the solver
    // reports as forced but for which no derived unit was logged is missing
    // provenance — a hard error, never floored over.
    //
    // A negative objective column (`d·obj_k < 0`) needs the complement axiom: a
    // `pol` multiplier is non-negative, so the derived unit / box axiom whose
    // coefficient shares the sign of `d·obj_k` is priced by `|d·obj_k|`. The
    // banked bound is identical — for a negative column the objective term is
    // minimized at `x_k = 1`, so a forced-to-1 variable's box upper bound banks
    // the same `d·obj_k` the (positive-only) derived unit would.
    for (k, &ok) in obj.iter().enumerate() {
        let d_obj_k = &d * BigInt::from(ok);
        match bc_closure.get(k).copied().flatten() {
            Some(true) => {
                // `uid` is required as the forcing's provenance even when the
                // negative-column branch banks off the box instead.
                let uid = crisp[k].map(|(_, id)| id).ok_or_else(|| {
                    ProofEmitError::self_check(format!(
                        "converged crisp var x{} lacks a derived unit",
                        k + 1
                    ))
                })?;
                if d_obj_k.is_positive() {
                    let co = [(k, BigInt::from(1))];
                    b.add(
                        &Term {
                            token: format!("{uid}"),
                            coeffs: &co,
                            rhs: BigInt::one(),
                        },
                        &d_obj_k,
                    );
                } else if d_obj_k.is_negative() {
                    // Box upper bound `x_k <= 1` as `~x_k >= 0` (`-x_k >= -1`),
                    // priced by `|d·obj_k|`: banks `d·obj_k` on both coeff and rhs.
                    let co = [(k, BigInt::from(-1))];
                    b.add(
                        &Term {
                            token: format!("~x{}", k + 1),
                            coeffs: &co,
                            rhs: BigInt::from(-1),
                        },
                        &(-&d_obj_k),
                    );
                }
            }
            Some(false) => {
                let uid = crisp[k].map(|(_, id)| id).ok_or_else(|| {
                    ProofEmitError::self_check(format!(
                        "converged crisp var x{} lacks a derived unit",
                        k + 1
                    ))
                })?;
                if d_obj_k.is_positive() {
                    let co = [(k, BigInt::from(1))];
                    b.add(
                        &Term {
                            token: format!("x{}", k + 1),
                            coeffs: &co,
                            rhs: BigInt::zero(),
                        },
                        &d_obj_k,
                    );
                } else if d_obj_k.is_negative() {
                    // Derived unit `~x_k >= 1` (`-x_k >= 0`), priced by
                    // `|d·obj_k|`: banks nothing (rhs 0), matching x_k = 0.
                    let co = [(k, BigInt::from(-1))];
                    b.add(
                        &Term {
                            token: format!("{uid}"),
                            coeffs: &co,
                            rhs: BigInt::zero(),
                        },
                        &(-&d_obj_k),
                    );
                }
            }
            None => {
                let residual = b.coeff(k) - &d_obj_k;
                prooflog_floor_var(&mut b, k, &residual);
            }
        }
    }
    // A logged solution makes `obj <= ub - 1` a checked constraint rather than an
    // assumption, so the bound derived under it is a claim about the problem
    // itself. A `δ_∅` past the cutoff says that restricted system is
    // contradictory — nothing beats the logged solution — and the strongest
    // thing then true of the problem is `obj >= ub`. Claiming the derived value
    // instead would be claiming the logged solution does not exist, and VeriPB
    // rejects it on exactly those grounds.
    let lb = match ub.filter(|_| logged_solution) {
        Some(u) if reported > BigInt::from(*u.numer()) => BigInt::from(*u.numer()),
        _ => reported,
    } + objective_offset;
    // `δ_∅` may collapse to 0 (all multipliers zero), leaving nothing to combine.
    // The claim `obj >= 0` is still vacuously true, but the conclusion is checked
    // against the constraint database, which for a model with no rows is empty, so
    // derive the trivially-true empty constraint to carry it. Otherwise emit the
    // reconstructed `pol` and let VeriPB check it.
    if b.tokens_is_empty() {
        w.rup(">= 0")?;
    } else {
        let prog = b.finish(Some(&d));
        w.pol(&prog)?;
    }
    // A bound past the objective's range over the box: the derived constraint
    // has a right-hand side above its coefficient sum, so it propagates to a
    // contradiction on its own.
    if refute {
        w.rup(">= 1")?;
        return conclude_infeasible(&mut w, ub, objective_offset, used_axiom, logged_solution);
    }

    w.raw("output NONE;")?;
    w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
    w.raw("end pseudo-Boolean proof;")?;

    Ok(ProofSummary {
        used_unchecked_axiom: used_axiom,
        logged_solution,
        lower_bound: lb,
        infeasible: false,
    })
}

/// The value of each slack bit the learned constraints introduce, at
/// `assignment`: the binary encoding of the slack `s = a·x − b` there, with
/// the weights of [`crate::cuts::slack_bit_weights`] (powers of two below a
/// top weight `T = U − (2^(m−1) − 1)`). The top bit is set when `s` exceeds
/// what the bits below can hold, and the rest is `s − T` in binary.
fn slack_bits_at(learned: &[LoggedRow<'_>], assignment: &[bool]) -> Vec<(String, bool)> {
    use crate::cuts::BitName;
    let mut bits = Vec::new();
    for definition in learned
        .iter()
        .filter_map(|entry| entry.derivation?.definition.as_ref())
        .filter(|definition| !definition.le_side)
    {
        let weights = crate::cuts::slack_bit_weights(definition.slack.bound);
        let Some(&top) = weights.last() else {
            continue;
        };
        let activity: i128 = definition
            .terms
            .iter()
            .filter(|&&(j, _)| assignment[j.0 as usize])
            .map(|&(_, a)| i128::from(a))
            .sum();
        let mut s = activity - i128::from(definition.rhs);
        let m = weights.len();
        let top_set = s > (1i128 << (m - 1)) - 1;
        if top_set {
            s -= top;
        }
        for k in 0..m - 1 {
            bits.push((definition.slack.bits.bit_name(k), s >> k & 1 == 1));
        }
        bits.push((definition.slack.bits.bit_name(m - 1), top_set));
    }
    bits
}
