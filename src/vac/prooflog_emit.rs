//! VeriPB proof emission from a finished solve (see `docs/VERIPB.md`).

use super::*;
use crate::cuts::SlackDefinition;
use crate::prooflog::PbpWriter;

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
///
/// Packed, since a streamed proof holds it through the solve: a variable's
/// unit is `id << 1 | value`, 0 for a free variable (ids start at 1).
///
/// Its tables are allocated at the first fixing: a solve that fixes nothing
/// (no upper bound, no forcing) pays nothing per column.
pub(super) struct Crisp {
    /// The number of columns.
    nv: usize,
    /// Each column's position in fixing order, [`Self::FREE`] for a free one.
    order: Vec<u32>,
    /// The unit of each fixed column, by position: `id << 1 | value`.
    units: Vec<u64>,
}

impl Crisp {
    const FREE: u32 = u32::MAX;

    fn new(nv: usize) -> Self {
        Crisp {
            nv,
            order: Vec::new(),
            units: Vec::new(),
        }
    }

    /// How many columns are fixed.
    fn count(&self) -> u32 {
        self.units.len() as u32
    }

    /// The position of `k` in fixing order, [`Self::FREE`] for a free column.
    fn order(&self, k: usize) -> u32 {
        self.order.get(k).copied().unwrap_or(Self::FREE)
    }

    /// The value `k` is fixed to and the id of its unit.
    fn get(&self, k: usize) -> Option<(bool, usize)> {
        let unit = *self.units.get(self.order(k) as usize)?;
        Some((unit & 1 == 1, (unit >> 1) as usize))
    }

    /// Fix `k` to `value`, derived by unit `id`. A variable fixed again keeps
    /// its first position: a row reduced since has already folded its column.
    fn fix(&mut self, k: usize, value: bool, id: usize) {
        if self.order.len() <= k {
            self.order.resize(self.nv.max(k + 1), Self::FREE);
        }
        let unit = (id as u64) << 1 | u64::from(value);
        match self.order[k] {
            Self::FREE => {
                self.order[k] = self.count();
                self.units.push(unit);
            }
            at => self.units[at as usize] = unit,
        }
    }

    /// Make room for the columns up to `nv`, free.
    fn grow(&mut self, nv: usize) {
        self.nv = self.nv.max(nv);
        if !self.order.is_empty() {
            self.order.resize(self.nv, Self::FREE);
        }
    }

    fn is_free(&self, k: usize) -> bool {
        self.order(k) == Self::FREE
    }
}

/// The proof id of each row as the formula or the proof first states it,
/// without a table of them: a formula row's id follows from how many formula
/// rows, and `<=` sides of equalities, precede it ([`crate::prooflog::write_opb`]
/// writes them in that order), and a learned row's is its derivation's.
struct RowIds {
    /// The rows the formula has, and which of them are equalities or derived
    /// (a learned row: the proof derives it, the formula leaves it out).
    formula_rows: usize,
    equality: FixedBitSet,
    derived: FixedBitSet,
    /// The ids the formula rows before each block of 64 rows take.
    block: Vec<usize>,
    /// The id of each derived row, once derived.
    learned: std::collections::HashMap<u32, usize>,
}

impl RowIds {
    fn new(matrix: &ConstraintMatrix, derived: &[bool]) -> Self {
        let nc = matrix.num_constraints();
        let mut equality = FixedBitSet::with_capacity(nc);
        let mut derived_rows = FixedBitSet::with_capacity(nc);
        let mut block = Vec::with_capacity(nc.div_ceil(64));
        let mut id = 0usize;
        for i in 0..nc {
            if i % 64 == 0 {
                block.push(id);
            }
            if derived.get(i).copied().unwrap_or(false) {
                derived_rows.insert(i);
                continue;
            }
            id += 1;
            if matrix.is_equality(ConstraintId(i as u32)) {
                equality.insert(i);
                id += 1;
            }
        }
        RowIds {
            formula_rows: nc,
            equality,
            derived: derived_rows,
            block,
            learned: std::collections::HashMap::new(),
        }
    }

    /// The id of row `i`'s `>=` side, or of its `<=` side when `le` (an
    /// equality's), if the proof has it.
    fn get(&self, i: usize, le: bool) -> Option<usize> {
        if i >= self.formula_rows || self.derived.contains(i) {
            return if le {
                None
            } else {
                self.learned.get(&(i as u32)).copied()
            };
        }
        let mut id = self.block[i / 64];
        for j in (i / 64 * 64)..i {
            if !self.derived.contains(j) {
                id += 1 + usize::from(self.equality.contains(j));
            }
        }
        match (le, self.equality.contains(i)) {
            (false, _) => Some(id + 1),
            (true, true) => Some(id + 2),
            (true, false) => None,
        }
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
    if form.folded == crisp.count() {
        return Ok(());
    }
    tokens.clear();
    tokens.push(form.id.to_string());
    for (k, a) in entries {
        let order = crisp.order(k);
        if a == 0 || order == Crisp::FREE || order < form.folded {
            continue;
        }
        let (value, uid) = crisp.get(k).expect("a variable in fixing order is fixed");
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
    form.folded = crisp.count();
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

/// A VeriPB proof written as the solve goes: learned rows when they are
/// learned, each reduced-cost-fixing group at the step that made it, each
/// bound-consistency literal before the first group it may serve, and the
/// final bound when the solver is done. It keeps only what later lines cite:
/// the proof id of every row's latest reduced form, the crisp assignment with
/// the id of each literal's unit, and the ids of the learned constraints.
///
/// [`emit_prooflog`] feeds it from a finished solve's stored certificate; a
/// solver streaming its proof ([`crate::solver::Solver::stream_proof`]) feeds
/// it during the solve, so the per-group duals are written instead of kept.
/// Both write the same kinds of lines in the same way, and VeriPB checks
/// either.
///
/// The `f` line of the header counts the formula's rows, so the model's rows
/// must be known when the stream starts and must not change while it runs:
/// a row added to the formula would take an id the derived lines already
/// hold. A failure (I/O, a missing fact) is kept and returned by
/// [`finish`](Self::finish); every call after it does nothing.
pub struct ProofStream<'a> {
    w: PbpWriter<'a>,
    /// The `f` count: the formula's rows when the stream started.
    formula_rows: usize,
    /// The objective's nonzero terms when a cutoff was written, which the
    /// groups reduce with it.
    cutoff_terms: Vec<(usize, i64)>,
    /// The id each row was first stated under, which learned rows cite.
    ids: RowIds,
    /// The latest reduced form of each side of a row that has been reduced,
    /// keyed by `row << 1 | le`; a row with none is its first statement.
    forms: std::collections::HashMap<u64, RowForm>,
    tokens: Vec<String>,
    crisp: Crisp,
    /// The variables with a bound-consistency unit.
    bc_unit: FixedBitSet,
    /// Proof id of each learned constraint, by its position in the solver's
    /// log ([`NOT_WRITTEN`] for one inlined or unused).
    learned_ids: Vec<usize>,
    /// The expression of an intermediate cited once, until it is cited.
    inlined: std::collections::HashMap<usize, String>,
    /// The `>=` sides of the slack definitions derived so far, for the bits a
    /// logged solution assigns.
    definitions: Vec<SlackDefinition<CutRow>>,
    /// The upper bound of the cutoff `obj <= ub - 1` and its reduced form.
    cutoff: Option<(Rational, RowForm)>,
    used_axiom: bool,
    logged_solution: bool,
    /// Bound-consistency literals not yet written, in discovery order, each
    /// with the rc-fixed prefix it was forced at.
    bc_queue: std::collections::VecDeque<(VarId, bool, usize)>,
    error: Option<ProofEmitError>,
}

/// A learned constraint's position with no proof line: an intermediate whose
/// expression went inside the line citing it, or one never cited.
const NOT_WRITTEN: usize = usize::MAX;

impl<'a> ProofStream<'a> {
    /// Start a proof of the model `matrix` over `nv` columns: write the
    /// header. `derived[i]` marks a learned row, which the formula leaves out.
    pub fn new(
        pbp: Box<dyn Write + 'a>,
        nv: usize,
        matrix: &ConstraintMatrix,
        derived: &[bool],
    ) -> io::Result<Self> {
        let total = crate::prooflog::opb_row_count(matrix, derived);
        let mut w = PbpWriter::new(pbp);
        w.header(total)?;
        Ok(ProofStream {
            w,
            formula_rows: total,
            cutoff_terms: Vec::new(),
            ids: RowIds::new(matrix, derived),
            forms: std::collections::HashMap::new(),
            tokens: Vec::new(),
            crisp: Crisp::new(nv),
            bc_unit: FixedBitSet::with_capacity(nv),
            learned_ids: Vec::new(),
            inlined: std::collections::HashMap::new(),
            definitions: Vec::new(),
            cutoff: None,
            used_axiom: false,
            logged_solution: false,
            bc_queue: std::collections::VecDeque::new(),
            error: None,
        })
    }

    /// The number of formula rows the header announced.
    pub fn formula_rows(&self) -> usize {
        self.formula_rows
    }

    /// Run `f` unless an earlier call failed; keep its failure.
    fn guard(&mut self, f: impl FnOnce(&mut Self) -> Result<(), ProofEmitError>) {
        if self.error.is_none()
            && let Err(e) = f(self)
        {
            self.error = Some(e);
        }
    }

    fn ensure_vars(&mut self, nv: usize) {
        if self.bc_unit.len() < nv {
            self.bc_unit.grow(nv);
            self.crisp.grow(nv);
        }
    }

    /// Derive the learned constraints at positions `first..` of the solver's
    /// log, in order. The rows a constraint cites must be derived already.
    /// An intermediate of an analysis that the rest of `rows` cites once is
    /// not written: its expression goes inside the `pol` that cites it, so an
    /// analysis leaves the checker one constraint, not one per resolution
    /// step. One cited more often is written and cited by id; one never cited
    /// is not needed. `rows` must therefore hold whole analyses.
    ///
    /// Each row comes with whether the solver holds it as a row (`stated`): in
    /// the matrix, or to be added to it after the solve. A stated row is
    /// stated in its own variables (`ia`); the others are what their lines
    /// derive.
    pub fn learned(&mut self, first: usize, rows: &[(LoggedRow<'_>, bool)]) {
        self.guard(|s| s.learned_inner(first, rows));
    }

    fn learned_inner(
        &mut self,
        first: usize,
        rows: &[(LoggedRow<'_>, bool)],
    ) -> Result<(), ProofEmitError> {
        if self.learned_ids.len() != first {
            return Err(ProofEmitError::self_check(format!(
                "learned constraint {first} streamed after {} others",
                self.learned_ids.len()
            )));
        }
        let mut cites = vec![0u32; rows.len()];
        for (entry, _) in rows {
            if let Some(derivation) = entry.derivation {
                derivation.for_each_cited(|r| {
                    if let CutRow::Learned(k) = r
                        && k >= first
                        && k - first < rows.len()
                    {
                        cites[k - first] += 1;
                    }
                });
            }
        }
        for (offset, (entry, stated)) in rows.iter().enumerate() {
            let (index, stated) = (first + offset, *stated);
            let id = match entry.derivation {
                None => self.w.rup(">= 0")?,
                // A column's definition: the `red` line states the row.
                Some(derivation) if derivation.introduction.is_some() => {
                    let introduction = derivation.introduction.as_ref().expect("matched");
                    self.w
                        .line(&introduction.veripb_line(entry.terms, entry.rhs))?
                }
                Some(derivation) => {
                    let ids = &self.ids;
                    let (inlined, learned_ids) = (&mut self.inlined, &self.learned_ids);
                    let lines = derivation
                        .veripb_lines(|e, le| match e {
                            CutRow::Row(e) => ids.get(e.0 as usize, le).map(|id| id.to_string()),
                            CutRow::Learned(k) => inlined.remove(&k).or_else(|| {
                                learned_ids
                                    .get(k)
                                    .filter(|&&id| id != NOT_WRITTEN)
                                    .map(|id| id.to_string())
                            }),
                        })
                        .ok_or_else(|| {
                            ProofEmitError::self_check(format!(
                                "learned constraint {index} cites a row with no proof id"
                            ))
                        })?;
                    if let Some(definition) = &derivation.definition
                        && !definition.le_side
                    {
                        self.definitions.push(definition.clone());
                    }
                    if !stated && derivation.definition.is_none() && cites[offset] <= 1 {
                        if cites[offset] == 1
                            && let [line] = lines.as_slice()
                            && let Some(expr) =
                                line.strip_prefix("pol ").and_then(|l| l.strip_suffix(';'))
                        {
                            self.inlined.insert(index, expr.to_owned());
                        }
                        if cites[offset] == 0 || self.inlined.contains_key(&index) {
                            self.learned_ids.push(NOT_WRITTEN);
                            continue;
                        }
                    }
                    let mut from = None;
                    for line in &lines {
                        from = Some(self.w.line(line)?);
                    }
                    match (from, stated) {
                        // A step of a later row's derivation, or a slack's
                        // definition, is what its lines derive; the analysis
                        // never holds it as a row.
                        (Some(from), false) => from,
                        (Some(from), true) => {
                            self.w.implied(&veripb_row(entry.terms, entry.rhs), from)?
                        }
                        (None, _) => self.w.rup(&veripb_row(entry.terms, entry.rhs))?,
                    }
                }
            };
            self.learned_ids.push(id);
            if let Some(c) = entry.row {
                self.bind(c, id);
            }
        }
        Ok(())
    }

    fn bind(&mut self, c: ConstraintId, id: usize) {
        self.ids.learned.insert(c.0, id);
        self.forms.remove(&(u64::from(c.0) << 1));
    }

    /// The learned constraint at position `index` became matrix row `c` (a
    /// row learned to restart with, added after its solve): a later line
    /// prices it by the id of its derivation.
    pub fn bind_row(&mut self, index: usize, c: ConstraintId) {
        self.guard(|s| match s.learned_ids.get(index) {
            Some(&id) if id != NOT_WRITTEN => {
                s.bind(c, id);
                Ok(())
            }
            _ => Err(ProofEmitError::self_check(format!(
                "learned row {index} is bound to row {} before it is derived",
                c.0
            ))),
        });
    }

    /// Write the cutoff `obj <= ub - 1` for the upper bound `ub`, unless it is
    /// the one already written: derived from a logged solution worth `ub`
    /// when the caller supplied one (VeriPB rule `soli`), and asserted as an
    /// unchecked axiom (rule `a`) otherwise. Either way the constraint that
    /// enters the database is the same, so everything downstream reduces and
    /// prices it identically. A tighter bound later writes a new cutoff,
    /// which the groups after it price; those before it rest on the old one.
    pub fn cutoff(&mut self, ub: Option<Rational>, incumbent: Option<&[bool]>, obj: &[i64]) {
        self.guard(|s| {
            let Some(ubv) = ub else { return Ok(()) };
            if s.cutoff.as_ref().is_some_and(|(u, _)| *u == ubv) {
                return Ok(());
            }
            if *ubv.denom() != 1 {
                return Err(ProofEmitError::FractionalUpperBound(ubv));
            }
            let id = match incumbent {
                Some(assignment) => {
                    s.logged_solution = true;
                    let bits = slack_bits_at(&s.definitions, assignment);
                    s.w.solution_improving(assignment, &bits, *ubv.numer())?
                }
                None => {
                    let mut body = String::new();
                    for (j, &o) in obj.iter().enumerate().filter(|&(_, &o)| o != 0) {
                        body.push_str(&format!(" {} x{}", -i128::from(o), j + 1));
                    }
                    body.push_str(&format!(" >= {}", 1 - i128::from(*ubv.numer())));
                    s.used_axiom = true;
                    s.w.axiom(&body)?
                }
            };
            s.cutoff = Some((ubv, RowForm::new(id)));
            s.cutoff_terms = obj
                .iter()
                .enumerate()
                .filter(|&(_, &o)| o != 0)
                .map(|(j, &o)| (j, o))
                .collect();
            Ok(())
        });
    }

    /// Queue bound-consistency literals, each tagged with the rc-fixed prefix
    /// length at which it became forced. Each is written as a `rup` unit just
    /// before the first group whose prefix is at least its tag, so it is in
    /// VeriPB's database (and folds into that group's `pol`s) exactly when it
    /// is RUP-derivable from the rows plus the earlier groups' fixings. The
    /// emitter re-runs no propagation: VeriPB re-derives it.
    pub fn bound_consistency(&mut self, literals: impl IntoIterator<Item = (VarId, bool, usize)>) {
        if self.error.is_none() {
            self.bc_queue.extend(literals);
        }
    }

    /// Write every queued bound-consistency literal now.
    pub fn flush_bound_consistency(&mut self) {
        self.guard(|s| s.emit_bc_up_to(usize::MAX));
    }

    fn emit_bc_up_to(&mut self, prefix: usize) -> Result<(), ProofEmitError> {
        while let Some(&(j, value, tag)) = self.bc_queue.front() {
            if tag > prefix {
                break;
            }
            self.bc_queue.pop_front();
            let ji = j.0 as usize;
            self.ensure_vars(ji + 1);
            // Emit every BC-forced literal (dedup only). A variable that is
            // *also* rc-fixed is still derived here via its BC `rup` unit; the
            // group then skips its redundant reduced-cost `pol`.
            if self.bc_unit.contains(ji) {
                continue;
            }
            let id = self.w.rup(&format!("{} >= 1", unit_literal(ji, value)))?;
            self.bc_unit.insert(ji);
            self.crisp.fix(ji, value, id);
        }
        Ok(())
    }

    /// Reduce the side of row `i` that a multiplier of sign `positive`
    /// prices, and return the id of its reduced form. A row none of whose
    /// columns is fixed is its own reduced form and gets no entry.
    fn reduce(
        &mut self,
        matrix: &ConstraintMatrix,
        i: usize,
        positive: bool,
    ) -> Result<usize, ProofEmitError> {
        let c = ConstraintId(i as u32);
        let key = (i as u64) << 1 | u64::from(!positive);
        if !self.forms.contains_key(&key) {
            let id = self.ids.get(i, !positive).ok_or_else(|| {
                ProofEmitError::self_check(format!(
                    "row {i} is priced on a side the proof has not derived"
                ))
            })?;
            let crisp = &self.crisp;
            if crisp.count() == 0
                || matrix
                    .row(c)
                    .all(|(j, a)| a == 0 || crisp.is_free(j.0 as usize))
            {
                return Ok(id);
            }
            self.forms.insert(key, RowForm::new(id));
        }
        let form = self.forms.get_mut(&key).expect("inserted above");
        let entries = matrix.row(c).map(|(j, a)| (j.0 as usize, a));
        reduce_form(
            &mut self.w,
            form,
            entries,
            !positive,
            &self.crisp,
            &mut self.tokens,
        )?;
        Ok(form.id)
    }

    /// One reduced-cost-fixing group: the dual `slacks` (nonzero row
    /// multipliers over `matrix`, the solve's rows) justified `fixings`, made
    /// after the first `prefix_len` rc-fixings. Writes the bound-consistency
    /// literals the group may fold, one `pol` (the group dual's bound against
    /// the cutoff, over the rows reduced by the crisp literals fixed before),
    /// and each fixing as a `rup` unit: every variable the group fixes has a
    /// reduced cost above the gap the combination leaves, so this one
    /// constraint propagates each. VeriPB checks that it does; the emitter
    /// does not.
    pub fn group(
        &mut self,
        matrix: &ConstraintMatrix,
        nv: usize,
        prefix_len: usize,
        fixings: &[(VarId, bool)],
        slacks: impl Iterator<Item = (usize, Rational)>,
    ) {
        self.guard(|s| s.group_inner(matrix, nv, prefix_len, fixings, slacks));
    }

    fn group_inner(
        &mut self,
        matrix: &ConstraintMatrix,
        nv: usize,
        prefix_len: usize,
        fixings: &[(VarId, bool)],
        slacks: impl Iterator<Item = (usize, Rational)>,
    ) -> Result<(), ProofEmitError> {
        use crate::prooflog::ScaledSum;
        use num_traits::Signed;
        // rc-fixing groups rest on the cutoff (the group dual prices it).
        if self.cutoff.is_none() {
            return Err(ProofEmitError::self_check(
                "rc-fixing groups require an upper-bound axiom",
            ));
        }
        self.ensure_vars(nv);
        // Every BC fact forced before this group enters `crisp`, so the
        // reduced rows below substitute it.
        self.emit_bc_up_to(prefix_len)?;
        // Reduce each participating row and the cutoff by the literals fixed
        // since they were last reduced. The group dual is a dual of that
        // reduced LP, so its multipliers price these reduced rows; the
        // group's own fixings stay free.
        let mut sum = ScaledSum::default();
        for (i, s) in slacks {
            if *s.numer() != 0 {
                let id = self.reduce(matrix, i, s.is_positive())?;
                sum.add(id.to_string(), s.abs());
            }
        }
        let (_, ub_form) = self.cutoff.as_mut().expect("checked above");
        let ub_entries = self.cutoff_terms.iter().copied();
        reduce_form(
            &mut self.w,
            ub_form,
            ub_entries,
            true,
            &self.crisp,
            &mut self.tokens,
        )?;
        sum.add(ub_form.id.to_string(), Rational::from_integer(1));

        // Already derived as a BC `rup` unit with the same value (the variable
        // is both BC-forced and rc-fixed): the literal is in the database and
        // needs nothing more. A BC unit with the *opposite* value is a conflict
        // between the two (a later solve's row forcing the literal an earlier
        // rc-fixing ruled out), and the fixing's derivation is what the
        // refutation needs, so it is still derived.
        let pending = |s: &Self, ji: usize, v: bool| {
            !(s.bc_unit.contains(ji) && s.crisp.get(ji).map(|(value, _)| value) == Some(v))
        };
        if !fixings.iter().any(|&(j, v)| pending(self, j.0 as usize, v)) {
            return Ok(());
        }
        self.w.pol(&sum.render(false))?;
        for &(j, v) in fixings {
            let ji = j.0 as usize;
            if !pending(self, ji, v) {
                continue;
            }
            let id = self.w.rup(&format!("{} >= 1", unit_literal(ji, v)))?;
            self.crisp.fix(ji, v, id);
        }
        Ok(())
    }

    /// Finish the proof: the bound-consistency literals still queued, then
    /// the goal (the final bound from the converged dual `rc`, or a
    /// refutation), the conclusion, and a flush. `matrix` is the model's
    /// matrix as the solve left it, `eff_obj` the objective the dual is
    /// consistent with (see [`emit_prooflog`]), and `ub` the upper bound the
    /// last cutoff states.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        mut self,
        matrix: &ConstraintMatrix,
        objective_offset: i64,
        obj: &[i64],
        eff_obj: &[i64],
        ub: Option<Rational>,
        rc: &ReducedCosts,
        goal: ProofGoal<'_>,
    ) -> Result<ProofSummary, ProofEmitError> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let summary = self.finish_inner(matrix, objective_offset, obj, eff_obj, ub, rc, goal)?;
        self.w.flush()?;
        Ok(summary)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_inner(
        &mut self,
        matrix: &ConstraintMatrix,
        objective_offset: i64,
        obj: &[i64],
        eff_obj: &[i64],
        ub: Option<Rational>,
        rc: &ReducedCosts,
        goal: ProofGoal<'_>,
    ) -> Result<ProofSummary, ProofEmitError> {
        use crate::prooflog::ScaledSum;
        use num_traits::Signed;
        let nv = eff_obj.len();
        let nc = matrix.num_constraints();
        self.ensure_vars(nv);
        let int = Rational::from_integer;
        let x = |k: usize| format!("x{}", k + 1);
        let not_x = |k: usize| format!("~x{}", k + 1);
        // Flush any BC facts forced only by the last group's fixings (tag
        // beyond every group's prefix), so the final `pol` can fold the full
        // closure.
        self.emit_bc_up_to(usize::MAX)?;
        let (used_axiom, logged_solution) = (self.used_axiom, self.logged_solution);

        // Every rc-fixing literal is now in VeriPB's database. The Bound goal
        // reconstructs `obj >= ceil(δ_∅)` from the converged dual; the
        // Infeasible goal instead closes with a contradiction — VeriPB replays
        // the same integer unit propagation (RUP ⊇ our BC) over those fixings
        // and the rows to reach the empty clause.
        let (final_bound, bc_closure, refute): (Rational, &[Option<bool>], bool) = match goal {
            ProofGoal::Bound {
                final_bound,
                bc_closure,
                refute,
            } => (final_bound, bc_closure, refute),
            ProofGoal::Infeasible { farkas_ray } => {
                match farkas_ray {
                    // Elementary-projection (LP) conflict: the ray is a
                    // non-negative combination of the (reduced) rows that
                    // derives `0 >= positive`. Price each row reduced by the
                    // full crisp closure, then floor every residual variable
                    // to its box bound — the reduction has already substituted
                    // the crisp columns, so a crisp variable contributes no
                    // residual and a free one is cancelled against `x_k >= 0`
                    // / `~x_k >= 0`. One `pol`, checked by VeriPB.
                    Some(ray) => {
                        let mut sum = ScaledSum::default();
                        let mut support = vec![false; nv];
                        for (i, r) in ray.iter().enumerate() {
                            if *r.numer() == 0 {
                                continue;
                            }
                            let id = self.reduce(matrix, i, r.is_positive())?;
                            sum.add(id.to_string(), r.abs());
                            for (j, _) in matrix.row(ConstraintId(i as u32)) {
                                support[j.0 as usize] = true;
                            }
                        }
                        if sum.is_empty() {
                            // A ray with no surviving rows cannot witness a
                            // contradiction; fall back to the `rup` refutation.
                            self.w.rup(">= 1")?;
                        } else {
                            // Weaken every free column of the priced rows,
                            // leaving a term-free `0 >= B` with `B > 0`.
                            // Weakening a column is adding its box bound with
                            // the coefficient it has, which the checker knows
                            // and we need not.
                            let mut prog = sum.render(false);
                            for k in (0..nv).filter(|&k| support[k] && self.crisp.is_free(k)) {
                                prog.push_str(&format!(" {} w", x(k)));
                            }
                            self.w.pol(&prog)?;
                        }
                    }
                    // Bound-consistency conflict: a `rup` contradiction VeriPB
                    // replays by integer unit propagation over the derived
                    // fixings and rows.
                    None => {
                        self.w.rup(">= 1")?;
                    }
                }
                return conclude_infeasible(
                    &mut self.w,
                    ub,
                    objective_offset,
                    used_axiom,
                    logged_solution,
                );
            }
        };

        // ---- final dual: obj >= ceil(δ_∅) ----
        // Price the converged dual over the rows reduced by the full crisp
        // closure (the reduced-constraint map, filled by the groups and
        // completed here). Because the reduced rows already substitute every
        // fixed variable, the bound is the plain dual sum, plus each
        // forced-to-1 variable's objective banked on its derived unit
        // `x_k >= 1`, plus a trivial `x_k >= 0` lift for forced-to-0 and each
        // free variable floored by its reduced cost — the `verify_dual`
        // identity over the reduced LP. The emitter only logs; VeriPB verifies.
        let reported: i128 = {
            let (n, d) = (
                i128::from(*final_bound.numer()),
                i128::from(*final_bound.denom()),
            );
            -((-n).div_euclid(d))
        };
        // Complete the map: reduce every priced row by whatever crisp literal
        // it has not yet folded (a row no group touched is reduced here for
        // the first time).
        let mut sum = ScaledSum::default();
        for i in 0..nc {
            let s = to_r(rc.rc_slack(ConstraintId(i as u32)));
            if *s.numer() != 0 {
                let id = self.reduce(matrix, i, s.is_positive())?;
                sum.add(id.to_string(), s.abs());
            }
        }
        // Bridge effective-objective coefficients up to the real objective: a
        // positive gap `obj_k − eff_obj_k` by `x_k >= 0`, a negative one (a
        // negative coefficient clamped toward 0) by `~x_k >= 0`, i.e.
        // `−x_k >= −1`, so every multiplier is non-negative. A column in the
        // closure is skipped: the reduced rows substitute it out, and the
        // final bound lifts it from 0 to `obj_k` in one step, so bridging it as
        // well would price its gap twice.
        for k in 0..nv {
            if bc_closure.get(k).copied().flatten().is_some() {
                continue;
            }
            let gap = obj[k] - eff_obj[k];
            if gap > 0 {
                sum.add(x(k), int(gap));
            } else if gap < 0 {
                sum.add(not_x(k), int(-gap));
            }
        }
        // Lift each variable's coefficient to `obj_k`. A forced-to-1 variable
        // banks `obj_k` on its derived unit `x_k >= 1`; a forced-to-0 one lifts
        // off the trivial `x_k >= 0` (banking nothing, since its column is
        // already reduced out); a free one is floored by its reduced cost. A
        // variable the solver reports as forced but for which no derived unit
        // was logged is missing provenance — a hard error, never floored over.
        //
        // A negative objective column needs the complement axiom: a `pol`
        // multiplier is non-negative, so the derived unit / box axiom whose
        // coefficient shares the sign of `obj_k` is priced by `|obj_k|`. The
        // banked bound is identical — for a negative column the objective term
        // is minimized at `x_k = 1`, so a forced-to-1 variable's box upper
        // bound banks the same `obj_k` the (positive-only) derived unit would.
        for (k, &ok) in obj.iter().enumerate() {
            match bc_closure.get(k).copied().flatten() {
                Some(value) => {
                    // `uid` is required as the forcing's provenance even when
                    // the branch taken banks off a box axiom instead.
                    let uid = self.crisp.get(k).map(|(_, id)| id).ok_or_else(|| {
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
                    // The column's coefficient so far is `obj_k + rc_k`: the
                    // dual's `Σ slack_i·a_ik = eff_obj_k + rc_k` (`rc_k = rc0 −
                    // rc1`, the signed reduced cost) plus the bridge. A column
                    // the reduced rows folded out (crisp, outside the closure)
                    // has only the bridge, as if `rc_k = −eff_obj_k`. The box
                    // axiom against `rc_k`'s sign takes the excess off.
                    let rc_k = if self.crisp.is_free(k) {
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
        // A logged solution makes `obj <= ub - 1` a checked constraint rather
        // than an assumption, so the bound derived under it is a claim about
        // the problem itself. A `δ_∅` past the cutoff says that restricted
        // system is contradictory — nothing beats the logged solution — and
        // the strongest thing then true of the problem is `obj >= ub`.
        // Claiming the derived value instead would be claiming the logged
        // solution does not exist, and VeriPB rejects it on exactly those
        // grounds.
        let lb = match ub.filter(|_| logged_solution) {
            Some(u) if reported > i128::from(*u.numer()) => i128::from(*u.numer()),
            _ => reported,
        } + i128::from(objective_offset);
        // `δ_∅` may collapse to 0 (all multipliers zero), leaving nothing to
        // combine. The claim `obj >= 0` is still vacuously true, but the
        // conclusion is checked against the constraint database, which for a
        // model with no rows is empty, so derive the trivially-true empty
        // constraint to carry it. Otherwise emit the reconstructed `pol` and
        // let VeriPB check it.
        if sum.is_empty() {
            self.w.rup(">= 0")?;
        } else {
            self.w.pol(&sum.render(true))?;
        }
        // A bound past the objective's range over the box: the derived
        // constraint has a right-hand side above its coefficient sum, so it
        // propagates to a contradiction on its own.
        if refute {
            self.w.rup(">= 1")?;
            return conclude_infeasible(
                &mut self.w,
                ub,
                objective_offset,
                used_axiom,
                logged_solution,
            );
        }

        self.w.raw("output NONE;")?;
        self.w.raw(&format!("conclusion BOUNDS {lb} INF;"))?;
        self.w.raw("end pseudo-Boolean proof;")?;

        Ok(ProofSummary {
            used_unchecked_axiom: used_axiom,
            logged_solution,
            lower_bound: lb,
            infeasible: false,
        })
    }
}

/// `+1 x{k+1}` for `value`, `+1 ~x{k+1}` otherwise.
fn unit_literal(k: usize, value: bool) -> String {
    if value {
        format!("+1 x{}", k + 1)
    } else {
        format!("+1 ~x{}", k + 1)
    }
}

/// Emit an OPB 0/1 ILP and a VeriPB (`.pbp`) cutting-planes proof of the lower
/// bound that certifies every reduced-cost fixing, from a finished solve's
/// stored certificate, through a [`ProofStream`]. See [`crate::prooflog`] for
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
/// The learned rows come first, in the order they were learned, then the
/// cutoff, then the groups with their bound-consistency literals.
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
    crate::prooflog::write_opb(opb, obj, objective_offset, matrix, &derived)?;

    let mut stream = ProofStream::new(Box::new(pbp), nv, matrix, &derived)?;
    let learned: Vec<_> = learned
        .iter()
        .map(|entry| {
            let stated = entry.row.is_some();
            (
                LoggedRow {
                    row: entry.row,
                    terms: entry.terms,
                    rhs: entry.rhs,
                    derivation: entry.derivation,
                },
                stated,
            )
        })
        .collect();
    stream.learned(0, &learned);
    stream.cutoff(ub, incumbent, obj);
    stream.bound_consistency(bc_forced.iter().copied());
    for group in groups {
        stream.group(
            matrix,
            nv,
            group.prefix_len(),
            group.fixings(),
            (0..nc).map(|i| (i, group.multiplier(i))),
        );
    }
    stream.finish(matrix, objective_offset, obj, eff_obj, ub, rc, goal)
}

/// The value of each slack bit the learned constraints introduce, at
/// `assignment`: the binary encoding of the slack `s = a·x − b` there, with
/// the weights of [`crate::cuts::slack_bit_weights`] (powers of two below a
/// top weight `T = U − (2^(m−1) − 1)`). The top bit is set when `s` exceeds
/// what the bits below can hold, and the rest is `s − T` in binary.
fn slack_bits_at(
    definitions: &[SlackDefinition<CutRow>],
    assignment: &[bool],
) -> Vec<(String, bool)> {
    use crate::cuts::BitName;
    let mut bits = Vec::new();
    for definition in definitions {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The ids `RowIds` computes are those the formula numbers its rows by:
    /// each kept row's `>=` side, then an equality's `<=` side.
    #[test]
    fn row_ids_follow_the_formula_order() {
        let mut matrix = ConstraintMatrix::empty();
        let mut derived = Vec::new();
        for i in 0..300u32 {
            matrix.push_row(&[(VarId(0), 1)], 0, i % 3 == 0);
            derived.push(i % 7 == 5);
        }
        let ids = RowIds::new(&matrix, &derived);
        let mut next = 0;
        for (i, &derived_row) in derived.iter().enumerate() {
            if derived_row {
                assert_eq!(ids.get(i, false), None);
                assert_eq!(ids.get(i, true), None);
                continue;
            }
            next += 1;
            assert_eq!(ids.get(i, false), Some(next));
            if i % 3 == 0 {
                next += 1;
                assert_eq!(ids.get(i, true), Some(next));
            } else {
                assert_eq!(ids.get(i, true), None);
            }
        }
        assert_eq!(next, crate::prooflog::opb_row_count(&matrix, &derived));
    }
}
