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
    pub lower_bound: i128,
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

/// The latest derived form of one orientation of a row (a `>=` row, the `<=`
/// side of an equality, or the cutoff), reduced by the crisp literals: the
/// proof id of that form and how many crisp literals, in fixing order, it has
/// folded. Its coefficients are the row's own less the folded columns, so they
/// are read from the matrix when needed and never stored here.
#[derive(Clone, Copy)]
pub(super) struct RowForm {
    id: usize,
    folded: u32,
}

impl RowForm {
    fn new(id: usize) -> Self {
        RowForm { id, folded: 0 }
    }
}

/// The crisp assignment the rows are reduced by: every variable fixed by an
/// earlier group or forced by bound consistency, with its value and the id of
/// its derived unit, and its position in fixing order.
pub(super) struct Crisp {
    value: Vec<Option<(bool, usize)>>,
    order: Vec<u32>,
    count: u32,
}

impl Crisp {
    const FREE: u32 = u32::MAX;

    fn new(nv: usize) -> Self {
        Crisp {
            value: vec![None; nv],
            order: vec![Self::FREE; nv],
            count: 0,
        }
    }

    /// Fix `k` to `value`, derived by unit `id`. A variable fixed again keeps
    /// its first position: a row reduced since has already folded its column.
    fn fix(&mut self, k: usize, value: bool, id: usize) {
        self.value[k] = Some((value, id));
        if self.order[k] == Self::FREE {
            self.order[k] = self.count;
            self.count += 1;
        }
    }

    fn is_free(&self, k: usize) -> bool {
        self.order[k] == Self::FREE
    }
}

/// Reduce `form` by the crisp literals fixed since it was last reduced: one
/// `pol` adding, for each such column of the row, the axiom that substitutes
/// its value (`~x_k >= 0` or the unit `x_k >= 1` for a variable fixed to 1,
/// the unit `~x_k >= 1` or `x_k >= 0` for one fixed to 0, whichever cancels the
/// coefficient's sign). `entries` are the row's `(column, coefficient)` pairs,
/// negated when `negate` (the `<=` side of an equality, the cutoff). Nothing is
/// written when no newly fixed column is in the row.
///
/// The group duals and the final dual are duals of the LP reduced by the fixed
/// variables, so their multipliers price these reduced rows, not the original
/// ones. The proof only logs each reduction; VeriPB checks it.
pub(super) fn reduce_form(
    w: &mut crate::prooflog::PbpWriter<'_>,
    form: &mut RowForm,
    entries: impl Iterator<Item = (usize, i64)>,
    negate: bool,
    crisp: &Crisp,
    tokens: &mut Vec<String>,
) -> std::io::Result<()> {
    if form.folded == crisp.count {
        return Ok(());
    }
    tokens.clear();
    tokens.push(form.id.to_string());
    for (k, a) in entries {
        let order = crisp.order[k];
        if a == 0 || order == Crisp::FREE || order < form.folded {
            continue;
        }
        let (value, uid) = crisp.value[k].expect("a variable in fixing order is fixed");
        let token = match (value, (a > 0) != negate) {
            (true, true) => format!("~x{}", k + 1),
            (true, false) | (false, true) => format!("{uid}"),
            (false, false) => format!("x{}", k + 1),
        };
        tokens.push(match a.unsigned_abs() {
            1 => token,
            m => format!("{token} {m} *"),
        });
    }
    if tokens.len() > 1 {
        form.id = w.pol(&crate::prooflog::render_sum(tokens))?;
    }
    form.folded = crisp.count;
    Ok(())
}

/// The reduced forms of every model row: the `>=` side, and the `<=` side of
/// an equality.
struct RowForms {
    ge: Vec<RowForm>,
    le: Vec<Option<RowForm>>,
    tokens: Vec<String>,
}

impl RowForms {
    /// Reduce the side of row `i` that a multiplier of sign `positive` prices,
    /// and return the id of its reduced form.
    fn reduce(
        &mut self,
        w: &mut crate::prooflog::PbpWriter<'_>,
        matrix: &ConstraintMatrix,
        i: usize,
        positive: bool,
        crisp: &Crisp,
    ) -> std::io::Result<usize> {
        let entries = matrix
            .row(ConstraintId(i as u32))
            .map(|(j, a)| (j.0 as usize, a));
        let form = if positive {
            &mut self.ge[i]
        } else {
            self.le[i]
                .as_mut()
                .expect("negative multiplier needs a `<=` row")
        };
        reduce_form(w, form, entries, !positive, crisp, &mut self.tokens)?;
        Ok(form.id)
    }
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
    w.raw("output NONE;")?;
    let lb = match ub {
        Some(u) => {
            let lb = i128::from(*u.numer()) + i128::from(objective_offset);
            w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
            lb
        }
        None => {
            w.raw("conclusion BOUNDS INF INF;")?;
            0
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
    use crate::prooflog::{PbpWriter, ScaledSum, opb_rows, write_opb};
    use num_traits::Signed;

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

    // Reduced-constraint map: the latest reduced form of each row's `>=`
    // side and (for an equality) its `<=` side, seeded to the original rows.
    // Every reduction (a group's or the final bound's) folds the crisp literals
    // fixed since the row was last reduced and moves the entry to the new proof
    // id, so a later `pol` references the row already reduced by the crisp
    // closure.
    let mut forms = RowForms {
        ge: rows.ge_id.iter().map(|&id| RowForm::new(id)).collect(),
        le: rows.le_id.iter().map(|id| id.map(RowForm::new)).collect(),
        tokens: Vec::new(),
    };
    let int = Rational::from_integer;
    let x = |k: usize| format!("x{}", k + 1);
    let not_x = |k: usize| format!("~x{}", k + 1);
    // Bridge effective-objective coefficients up to the real objective: a
    // positive gap `obj_k − eff_obj_k` by `x_k >= 0`, a negative one (a negative
    // coefficient clamped toward 0) by `~x_k >= 0`, i.e. `−x_k >= −1`, so every
    // multiplier is non-negative. A column in `fixed` is skipped: the reduced
    // rows substitute it out, and the final bound lifts it from 0 to `obj_k`
    // in one step, so bridging it as well would price its gap twice.
    let add_bridge = |sum: &mut ScaledSum, fixed: &[Option<bool>]| {
        for k in 0..nv {
            if fixed.get(k).copied().flatten().is_some() {
                continue;
            }
            let gap = obj[k] - eff_obj[k];
            if gap > 0 {
                sum.add(x(k), int(gap));
            } else if gap < 0 {
                sum.add(not_x(k), int(-gap));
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
            forms.ge[c.0 as usize].id = id;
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
    let mut red_ub: Option<RowForm> = None;
    if let Some(ubv) = ub {
        if *ubv.denom() != 1 {
            return Err(ProofEmitError::FractionalUpperBound(ubv));
        }
        let id = match incumbent {
            Some(assignment) => {
                logged_solution = true;
                let bits = slack_bits_at(learned, assignment);
                w.solution_improving(assignment, &bits, *ubv.numer())?
            }
            None => {
                let mut body = String::new();
                for (j, &o) in obj.iter().enumerate().filter(|&(_, &o)| o != 0) {
                    body.push_str(&format!(" {} x{}", -i128::from(o), j + 1));
                }
                body.push_str(&format!(" >= {}", 1 - i128::from(*ubv.numer())));
                used_axiom = true;
                w.axiom(&body)?
            }
        };
        red_ub = Some(RowForm::new(id));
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
    // `reduce_form` substitutes these into the rows the group dual prices.
    let mut crisp = Crisp::new(nv);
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
                crisp.fix(ji, vv, id);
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
        // Group dual. Reduce each participating row and the cutoff by the
        // literals fixed since they were last reduced, updating the
        // reduced-constraint map (earlier groups' substitutions already zeroed
        // their columns, so only this prefix's new fixings are folded now). The
        // stored group dual is a dual of that reduced LP, so its multipliers
        // price these reduced rows; the group's own fixings stay free.
        let slacks: Vec<Rational> = (0..nc).map(|i| group.multiplier(i)).collect();
        let mut sum = ScaledSum::default();
        for (i, s) in slacks.iter().enumerate() {
            if *s.numer() != 0 {
                let id = forms.reduce(&mut w, matrix, i, s.is_positive(), &crisp)?;
                sum.add(id.to_string(), s.abs());
            }
        }
        let ub_form = red_ub.as_mut().unwrap();
        let ub_entries = obj.iter().copied().enumerate();
        reduce_form(&mut w, ub_form, ub_entries, true, &crisp, &mut forms.tokens)?;
        sum.add(ub_form.id.to_string(), int(1));

        // Already derived as a BC `rup` unit with the same value (the variable
        // is both BC-forced and rc-fixed): the literal is in the database and
        // needs nothing more. A BC unit with the *opposite* value is a conflict
        // between the two (a later solve's row forcing the literal an earlier
        // rc-fixing ruled out), and the fixing's derivation is what the
        // refutation needs, so it is still derived.
        let pending = |crisp: &Crisp, ji: usize, v: bool| {
            !(bc_unit_id[ji].is_some() && crisp.value[ji].map(|(value, _)| value) == Some(v))
        };
        if !group
            .fixings()
            .iter()
            .any(|&(j, v)| pending(&crisp, j.0 as usize, v))
        {
            continue;
        }
        // One `pol` per group: `Σ slack_i · reduced_row_i + reduced_ub`, scaled
        // to integers, the group dual's bound against the cutoff. Every variable
        // the group fixes has a reduced cost above the gap it leaves, so this
        // one constraint propagates each fixing, and each is then a `rup` unit.
        // VeriPB checks that it does; the emitter does not.
        w.pol(&sum.render(false))?;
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
            crisp.fix(ji, v, id);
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
                    let mut sum = ScaledSum::default();
                    let mut support = vec![false; nv];
                    for (i, r) in ray.iter().enumerate() {
                        if *r.numer() == 0 {
                            continue;
                        }
                        let id = forms.reduce(&mut w, matrix, i, r.is_positive(), &crisp)?;
                        sum.add(id.to_string(), r.abs());
                        for (j, _) in matrix.row(ConstraintId(i as u32)) {
                            support[j.0 as usize] = true;
                        }
                    }
                    if sum.is_empty() {
                        // A ray with no surviving rows cannot witness a
                        // contradiction; fall back to the `rup` refutation.
                        w.rup(">= 1")?;
                    } else {
                        // Weaken every free column of the priced rows, leaving
                        // a term-free `0 >= B` with `B > 0`. Weakening a
                        // column is adding its box bound with the coefficient
                        // it has, which the checker knows and we need not.
                        let mut prog = sum.render(false);
                        for k in (0..nv).filter(|&k| support[k] && crisp.is_free(k)) {
                            prog.push_str(&format!(" {} w", x(k)));
                        }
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
    // the fixed columns gone, a forced-to-1 variable banks the *full* `obj_k`
    // directly, so `δ_∅` lands exactly. The emitter only logs; VeriPB verifies.
    let slacks: Vec<Rational> = (0..nc)
        .map(|i| to_r(rc.rc_slack(ConstraintId(i as u32))))
        .collect();
    // `ceil(δ_∅)`, from the solver's bound.
    let reported: i128 = {
        let (n, d) = (
            i128::from(*final_bound.numer()),
            i128::from(*final_bound.denom()),
        );
        -((-n).div_euclid(d))
    };
    // Complete the map: reduce every priced row by whatever crisp literal it has
    // not yet folded (a row no group touched is reduced here for the first time).
    let mut sum = ScaledSum::default();
    for (i, s) in slacks.iter().enumerate() {
        if *s.numer() != 0 {
            let id = forms.reduce(&mut w, matrix, i, s.is_positive(), &crisp)?;
            sum.add(id.to_string(), s.abs());
        }
    }
    add_bridge(&mut sum, bc_closure);
    // Lift each variable's coefficient to `obj_k`. A forced-to-1 variable banks
    // `obj_k` on its derived unit `x_k >= 1`; a forced-to-0 one lifts off the
    // trivial `x_k >= 0` (banking nothing, since its column is already reduced
    // out); a free one is floored by its reduced cost. A variable the solver
    // reports as forced but for which no derived unit was logged is missing
    // provenance — a hard error, never floored over.
    //
    // A negative objective column needs the complement axiom: a `pol`
    // multiplier is non-negative, so the derived unit / box axiom whose
    // coefficient shares the sign of `obj_k` is priced by `|obj_k|`. The banked
    // bound is identical — for a negative column the objective term is
    // minimized at `x_k = 1`, so a forced-to-1 variable's box upper bound banks
    // the same `obj_k` the (positive-only) derived unit would.
    for (k, &ok) in obj.iter().enumerate() {
        match bc_closure.get(k).copied().flatten() {
            Some(value) => {
                // `uid` is required as the forcing's provenance even when the
                // branch taken banks off a box axiom instead.
                let uid = crisp.value[k].map(|(_, id)| id).ok_or_else(|| {
                    ProofEmitError::self_check(format!(
                        "converged crisp var x{} lacks a derived unit",
                        k + 1
                    ))
                })?;
                let token = match (value, ok > 0) {
                    _ if ok == 0 => continue,
                    // `x_k >= 1` banks `obj_k`.
                    (true, true) => uid.to_string(),
                    // `~x_k >= 0` (`-x_k >= -1`) banks `obj_k < 0`.
                    (true, false) => not_x(k),
                    // `x_k >= 0` banks nothing, matching `x_k = 0`.
                    (false, true) => x(k),
                    // `~x_k >= 1` (`-x_k >= 0`) banks nothing.
                    (false, false) => uid.to_string(),
                };
                sum.add(token, int(ok.abs()));
            }
            None => {
                // The column's coefficient so far is `obj_k + rc_k`: the dual's
                // `Σ slack_i·a_ik = eff_obj_k + rc_k` (`rc_k = rc0 − rc1`, the
                // signed reduced cost) plus the bridge. A column the reduced
                // rows folded out (crisp, outside the closure) has only the
                // bridge, as if `rc_k = −eff_obj_k`. The box axiom against
                // `rc_k`'s sign takes the excess off.
                let rc_k = if crisp.is_free(k) {
                    to_r(rc.rc_signed(VarId(k as u32)))
                } else {
                    -int(eff_obj[k])
                };
                if rc_k.is_positive() {
                    sum.add(not_x(k), rc_k);
                } else if rc_k.is_negative() {
                    sum.add(x(k), -rc_k);
                }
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
        Some(u) if reported > i128::from(*u.numer()) => i128::from(*u.numer()),
        _ => reported,
    } + i128::from(objective_offset);
    // `δ_∅` may collapse to 0 (all multipliers zero), leaving nothing to combine.
    // The claim `obj >= 0` is still vacuously true, but the conclusion is checked
    // against the constraint database, which for a model with no rows is empty, so
    // derive the trivially-true empty constraint to carry it. Otherwise emit the
    // reconstructed `pol` and let VeriPB check it.
    if sum.is_empty() {
        w.rup(">= 0")?;
    } else {
        w.pol(&sum.render(true))?;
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
