//! Integer conflict analysis: a cutting plane from a conflict that has no LP
//! counterpart (ALGORITHM.md §9.5).
//!
//! When the LP analysis of a conflict yields no improving direction, the
//! conflict may still be an integer one: `3r + q ≥ 1` with `q = 0` forces
//! `r = 1` on its `≥` side and fails on its `≤` side, yet `r = ⅓` satisfies
//! both. Resolving it as cutting-planes conflict analysis does in
//! pseudo-Boolean solvers — each reason divided by the coefficient of the
//! literal it propagated, rounded up — gives a constraint every integer
//! solution satisfies and the current assignment violates. Learned as a row,
//! the next pass meets it as an ordinary LP conflict.
//!
//! Only bound propagations on rows of the model are resolved. Virtual seeds,
//! the root closure and every other reason stay in the derived constraint as
//! literals, so it follows from the rows alone. A `≤` side is a hypothesis,
//! not a constraint: the row exceeds its right-hand side by at most `u` only
//! because more would cost theta. So the row's surplus `s = a·x − b` stays a
//! variable (a non-negative integer), the hypothesis is its upper bound
//! `s ≤ u`, and it is substituted back at the end. Division by `d` keeps a
//! constraint valid over non-negative integer variables; weakening a literal
//! uses only its Boolean domain.
//!
//! With certificate collection on, each learned row carries its derivation
//! ([`CutDerivation`]) for the proof log. Every resolved reason becomes one
//! cutting-planes step over the model's rows: a `≥` side is the row with its
//! weakened literals cancelled by literal axioms, divided by the pivot's
//! coefficient. A `≤` side's surplus substituted back makes the same step
//! `(p − 1)` times the row's `≥` side plus literal axioms, divided by `p`; that
//! division mixes the reason's literals with the surplus's before rounding, so
//! it agrees with dividing the reason first only when every literal the reason
//! keeps has a coefficient divisible by `p`. A `≤`-side reason therefore
//! weakens a falsified literal it keeps down to a multiple of `p`.
//!
//! The analysis runs in one of two modes ([`CutMode`]). In the restart mode it
//! resolves the whole conflict, learns the result as a row and stops the solve
//! so that the next one prices it. In the modes inside the analysis it follows
//! RoundingSat's conflict analysis step by step: each reason is saturated,
//! weakened on its non-divisible literals that are not falsified (partially, by
//! the remainder), divided by the pivot's coefficient and saturated again; the
//! resolvent is saturated after each addition. Every resolvent is recorded as a
//! learned constraint for the proof by its derivation alone, citing the one
//! before it; only the last enters the model and is stated, and the analysis's
//! direction starts from it. Saturation
//! caps literal coefficients only and needs the constraint to be over literals:
//! once a surplus variable enters the resolvent, the resolvent is saturated
//! again only after the surplus is substituted back, at the end.

use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, VarId};
use crate::propagation::{ConflictKind, NO_LE_SIDE};
use crate::propagator::Propagators;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::stamp::StampSet;
use crate::ticks::TickCounter;
use crate::ticks::costs::CUT_ALPHA;
use crate::trail::{PropagationKind, Reason, Trail};

/// Coefficients and right-hand sides beyond this abandon the analysis.
const MAX_MAGNITUDE: i128 = 1 << 62;
/// A learned row must fit the model's coefficients.
const MAX_ROW_MAGNITUDE: i128 = 1 << 31;

/// A learned row `Σ a_j x_j ≥ rhs` over the model's variables.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LearnedRow {
    pub terms: Vec<(VarId, i64)>,
    pub rhs: i64,
}

/// When integer conflict analysis runs (ALGORITHM.md §9.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CutMode {
    /// Never.
    #[default]
    Off,
    /// After a conflict with no LP direction, learn a row from it and stop the
    /// solve; the solve is repeated with the row added.
    Restart,
    /// After a conflict with no LP direction, analyse the same conflict again
    /// by cutting planes; the direction starts from the cut.
    Retry,
    /// As `Retry`, and from then until theta changes every conflict is
    /// analysed by cutting planes first.
    Level,
    /// Every conflict is analysed by cutting planes first.
    Always,
}

impl CutMode {
    /// Whether the cut is learned inside the conflict analysis.
    pub fn in_analysis(self) -> bool {
        matches!(self, Self::Retry | Self::Level | Self::Always)
    }
}

impl std::str::FromStr for CutMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(Self::Off),
            "restart" => Ok(Self::Restart),
            "retry" => Ok(Self::Retry),
            "level" => Ok(Self::Level),
            "always" => Ok(Self::Always),
            _ => Err(format!(
                "unknown cut mode '{s}' (off, restart, retry, level, always)"
            )),
        }
    }
}

/// A row a derivation cites inside the solver: a row of the matrix, or a
/// learned constraint by its position in the solver's log of learned
/// constraints, which also holds those kept out of the matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CutRow {
    Row(ConstraintId),
    Learned(usize),
}

/// A row a derivation cites, as the caller knows it: a constraint (a model
/// row or a learned row), or one chain equality of a decomposed row's slack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowRef {
    Constraint(ConstraintId),
    DecompositionChain {
        constraint: ConstraintId,
        index: usize,
    },
}

/// One resolved reason of a derivation: `(base · row + Σ amount · literal) /
/// pivot`, where `row` is the cited row's `≥` side, or its `≤` side (an
/// equality's) when `le_side`. With `saturate_row` the row is saturated before
/// the literal axioms are added (`base` is then 1), and with `saturate` the
/// quotient is saturated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivationStep<R = RowRef> {
    pub row: R,
    pub le_side: bool,
    pub base: i64,
    pub saturate_row: bool,
    /// Literal axioms `x ≥ 0` (`true`) or `~x ≥ 0` (`false`), with multipliers.
    pub axioms: Vec<(VarId, bool, i64)>,
    pub pivot: i64,
    pub saturate: bool,
    /// How many times the step enters the learned row.
    pub times: i64,
}

/// How a learned row follows from earlier rows by cutting planes: the
/// conflicting row's violated side (none when it cancels; saturated first
/// when `saturate_conflict`), plus each step `times` times, saturated when
/// `saturate`, then divided by `divisor`. No slack variable appears: a `≤`
/// side's surplus is substituted back before the derivation is recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derivation<R = RowRef> {
    /// The cited row, and whether its `≤` side (an equality's).
    pub conflict: Option<(R, bool)>,
    pub saturate_conflict: bool,
    pub steps: Vec<DerivationStep<R>>,
    pub saturate: bool,
    pub divisor: i64,
}

impl<R: Copy> Derivation<R> {
    /// The same derivation with every cited row mapped by `f`.
    pub fn map_rows<S>(&self, mut f: impl FnMut(R) -> S) -> Derivation<S> {
        Derivation {
            conflict: self.conflict.map(|(r, le)| (f(r), le)),
            saturate_conflict: self.saturate_conflict,
            steps: self
                .steps
                .iter()
                .map(|s| DerivationStep {
                    row: f(s.row),
                    le_side: s.le_side,
                    base: s.base,
                    saturate_row: s.saturate_row,
                    axioms: s.axioms.clone(),
                    pivot: s.pivot,
                    saturate: s.saturate,
                    times: s.times,
                })
                .collect(),
            saturate: self.saturate,
            divisor: self.divisor,
        }
    }

    /// The VeriPB `pol` programs that derive the row, in order, the last one
    /// deriving the learned row itself. `row_id(row, le_side)` names a cited
    /// row's constraint in the caller's proof; the programs refer to each other
    /// by relative ids (`-k`), so they are written consecutively. `None` when
    /// `row_id` has no id for a cited row; no program when the row is the sum
    /// of nothing, `0 ≥ 0`.
    pub fn veripb_pols(
        &self,
        mut row_id: impl FnMut(R, bool) -> Option<i64>,
    ) -> Option<Vec<String>> {
        fn scaled(token: String, times: i64) -> String {
            if times == 1 {
                token
            } else {
                format!("{token} {times} *")
            }
        }
        let mut pols = Vec::with_capacity(self.steps.len() + 1);
        // Steps written, and the multiplier of each in the sum.
        let mut written: Vec<i64> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let mut terms = Vec::new();
            if step.base > 0 {
                let mut row = row_id(step.row, step.le_side)?.to_string();
                if step.saturate_row {
                    row.push_str(" s");
                }
                terms.push(scaled(row, step.base));
            }
            for &(k, positive, amount) in &step.axioms {
                let negation = if positive { "" } else { "~" };
                terms.push(scaled(format!("{negation}x{}", k.0 + 1), amount));
            }
            if terms.is_empty() {
                continue;
            }
            let mut prog = crate::prooflog::render_sum(&terms);
            if step.pivot > 1 {
                prog.push_str(&format!(" {} d", step.pivot));
            }
            if step.saturate {
                prog.push_str(" s");
            }
            pols.push(prog);
            written.push(step.times);
        }
        let mut sum = Vec::with_capacity(written.len() + 1);
        if let Some((r, le)) = self.conflict {
            let mut row = row_id(r, le)?.to_string();
            if self.saturate_conflict {
                row.push_str(" s");
            }
            sum.push(row);
        }
        let n = written.len() as i64;
        for (k, &times) in written.iter().enumerate() {
            sum.push(scaled((k as i64 - n).to_string(), times));
        }
        if sum.is_empty() {
            return Some(pols);
        }
        let mut prog = crate::prooflog::render_sum(&sum);
        if self.saturate {
            prog.push_str(" s");
        }
        if self.divisor > 1 {
            prog.push_str(&format!(" {} d", self.divisor));
        }
        pols.push(prog);
        Some(pols)
    }
}

/// A learned constraint as the caller sees it, under a fresh public constraint
/// id, and how it follows from rows the caller knows. A row of the model is
/// `Σ a_j x_j ≥ rhs` (`stated`); a step of a later row's derivation is defined
/// by its derivation alone, and `terms` is then empty and `rhs` 0.
#[derive(Clone, Copy, Debug)]
pub struct LearnedConstraint<'a> {
    pub id: ConstraintId,
    pub stated: bool,
    pub terms: &'a [(VarId, i64)],
    pub rhs: i64,
    pub derivation: &'a Derivation,
}

impl LearnedConstraint<'_> {
    /// VeriPB lines that derive the constraint, to be written consecutively:
    /// the `pol` steps of [`Derivation::veripb_pols`], then, for a stated row,
    /// an `ia` line stating it, checked against the last of them (a `rup` line
    /// for a row derived from nothing, which every point satisfies). The
    /// constraint's id in the proof is that last line's. Variable `VarId(j)` is
    /// `x{j+1}`.
    pub fn veripb_lines(
        &self,
        row_id: impl FnMut(RowRef, bool) -> Option<i64>,
    ) -> Option<Vec<String>> {
        let mut lines: Vec<String> = self
            .derivation
            .veripb_pols(row_id)?
            .into_iter()
            .map(|prog| format!("pol {prog};"))
            .collect();
        if !self.stated && !lines.is_empty() {
            return Some(lines);
        }
        let statement = veripb_row(self.terms, self.rhs);
        if lines.is_empty() {
            lines.push(format!("rup {statement} ;"));
        } else {
            lines.push(format!("ia {statement} : -1 ;"));
        }
        Some(lines)
    }
}

/// `Σ a_j x_j >= rhs` in VeriPB's syntax, `VarId(j)` as `x{j+1}`.
pub fn veripb_row(terms: &[(VarId, i64)], rhs: i64) -> String {
    let mut row = String::new();
    for &(j, a) in terms {
        row.push_str(&format!("{a:+} x{} ", j.0 + 1));
    }
    row.push_str(&format!(">= {rhs}"));
    row
}

/// Receives what a solve derives, as it derives it, so that a caller can
/// write its own proof (VERIPB.md, "Proof tracing").
pub trait ProofTracer {
    /// A row was learned and added to the model under `row.id`.
    fn learned(&mut self, row: &LearnedConstraint<'_>);
    /// A learned row was removed from the model; it is never cited again.
    fn deleted(&mut self, _id: ConstraintId) {}
}

/// A learned constraint as the proof log reads it.
pub struct LoggedRow<'a> {
    /// The matrix row it is, if any.
    pub row: Option<ConstraintId>,
    pub terms: &'a [(VarId, i64)],
    pub rhs: i64,
    /// `None` once removed: it is then `0 ≥ 0`.
    pub derivation: Option<&'a Derivation<CutRow>>,
}

/// Where a learned constraint lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Not yet in the model: the solver adds it after the solve, then solves
    /// again.
    Restart,
    /// Added to the matrix as this row during the solve, with its multiplier.
    Row(ConstraintId),
    /// Kept out of the model: a step of a later row's derivation, recorded for
    /// the proof by its derivation alone.
    ProofOnly,
}

/// A constraint a solve learned.
pub struct PendingRow {
    /// `None` for a step of a later row's derivation: the analysis holds it
    /// with its slacks, never as a row over the variables.
    pub row: Option<LearnedRow>,
    pub derivation: Option<Derivation<CutRow>>,
    pub placement: Placement,
}

/// The constraints a solve learned, which the solver logs once it returns, and
/// every row learned before, so that the same row is not learned twice.
#[derive(Default)]
pub struct LearnedRows {
    pub pending: Vec<PendingRow>,
    seen: std::collections::HashSet<LearnedRow>,
    /// Whether to record each row's derivation for the proof log.
    pub record: bool,
    /// The position in the solver's log of the first pending constraint.
    pub first_index: usize,
}

impl LearnedRows {
    /// Forget every row learned, so that it may be learned again.
    pub fn forget(&mut self) {
        self.pending.clear();
        self.seen.clear();
    }

    /// The position in the solver's log the next constraint will take.
    pub fn next_index(&self) -> usize {
        self.first_index + self.pending.len()
    }

    /// Whether `row` was learned before.
    pub fn is_known(&self, row: &LearnedRow) -> bool {
        self.seen.contains(row)
    }

    /// Record `row` for the solver to add after the solve. Returns whether it
    /// is new.
    pub fn offer(&mut self, row: LearnedRow, derivation: Option<Derivation<CutRow>>) -> bool {
        if self.seen.contains(&row) {
            return false;
        }
        self.seen.insert(row.clone());
        self.pending.push(PendingRow {
            row: Some(row),
            derivation,
            placement: Placement::Restart,
        });
        true
    }

    /// Record the resolvents of one analysis, in order; the last was added to
    /// the matrix as row `c`, the others are kept for the proof.
    pub fn add_chain(
        &mut self,
        chain: impl IntoIterator<Item = (Option<LearnedRow>, Option<Derivation<CutRow>>)>,
        c: ConstraintId,
    ) {
        for (row, derivation) in chain {
            self.pending.push(PendingRow {
                row,
                derivation,
                placement: Placement::ProofOnly,
            });
        }
        let last = self.pending.last_mut().expect("a chain has a resolvent");
        last.placement = Placement::Row(c);
        self.seen
            .insert(last.row.clone().expect("the last resolvent is a row"));
    }
}

/// What the analysis reads.
pub(crate) struct CutContext<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) trail: &'a Trail,
    /// The dual state, which a propagator's explanation reads.
    pub(crate) rc: &'a ReducedCosts,
    /// Values fixed below the wall and folded out of the working matrix.
    pub(crate) crisp: &'a [Option<bool>],
    /// The `≤`-side allowance of each row at this theta.
    pub(crate) le_allowance: &'a [i64],
    /// The walk resolves literals above this trail position only.
    pub(crate) walk_from: usize,
    /// Rows from this one on are learned rows.
    pub(crate) first_learned_row: u32,
    /// Whether to learn a row whose derivation rounds nothing.
    pub(crate) linear: bool,
    /// Whether to record the derivation.
    pub(crate) record: bool,
}

/// Reusable buffers: the derived constraint `Σ c_j x_j + Σ g_i s_i ≥ rhs`.
#[derive(Default)]
pub(crate) struct CutBuffers {
    coeff: Vec<i128>,
    dirty: Vec<VarId>,
    in_dirty: StampSet<u32>,
    slacks: Vec<(ConstraintId, i128)>,
    rhs: i128,
    /// One reason in literal form: variable, negated, coefficient.
    lits: Vec<(VarId, bool, i128)>,
    /// The derivation, when recorded.
    derivation: Option<Derivation<CutRow>>,
    /// Whether rows added by a propagator's explanation are recorded, in
    /// `explained`.
    record: bool,
    /// The rows an explanation added since it was last taken, as steps.
    explained: Vec<DerivationStep<CutRow>>,
    /// Whether the derivation so far rounds: a division with a remainder on
    /// the degree, a saturation that lowers a coefficient, or a learned row.
    /// Without any, the constraint is a non-negative combination of the
    /// model's rows and bounds, which the LP implies.
    rounded: bool,
    /// What the last learned row is, as bits of [`LearnedKind`].
    pub(crate) kind: u8,
    /// Learned rows read as reasons, over all analyses.
    pub(crate) learned_reasons: u64,
}

/// Bits classifying a learned row, for the solve's statistics.
pub(crate) struct LearnedKind;

impl LearnedKind {
    /// Its derivation rounds (not a non-negative combination).
    pub(crate) const ROUNDED: u8 = 1;
    /// Its derivation read a `≤` side's hypothesis on the surplus.
    pub(crate) const HYPOTHESIS: u8 = 2;
    /// The trail that produced it violates it.
    pub(crate) const VIOLATED: u8 = 4;
}

fn ceil_div(a: i128, d: i128) -> i128 {
    -((-a).div_euclid(d))
}

fn gcd(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.abs()
}

impl CutBuffers {
    fn reset(&mut self, num_vars: usize) {
        if self.coeff.len() < num_vars {
            self.coeff.resize(num_vars, 0);
            self.in_dirty.resize(num_vars);
        }
        for &j in &self.dirty {
            self.coeff[j.0 as usize] = 0;
        }
        self.dirty.clear();
        self.in_dirty.clear();
        self.slacks.clear();
        self.rhs = 0;
        self.derivation = None;
        self.explained.clear();
        self.rounded = false;
    }

    /// The coefficient of `j`, for a propagator's explanation.
    pub(crate) fn coeff_scalar(&self, j: VarId) -> ActiveScalar {
        // Every coefficient is below `MAX_MAGNITUDE`, so fits an `i64`.
        ActiveScalar::from(self.coeff.get(j.0 as usize).copied().unwrap_or(0) as i64)
    }

    /// Add `weight` times row `c`, for a propagator's explanation. `None` when
    /// the weight is not an integer, would read an inequality's `≤` side (a
    /// hypothesis the explanation does not account for), or overflows.
    pub(crate) fn add_reason_row(
        &mut self,
        matrix: &ConstraintMatrix,
        c: ConstraintId,
        weight: ActiveScalar,
    ) -> Option<()> {
        let w = Scalar::floor_toward_zero(weight);
        if ActiveScalar::from(w) != weight || (w < 0 && !matrix.is_equality(c)) {
            return None;
        }
        let w = i128::from(w);
        for (k, a) in matrix.row(c) {
            self.add(k, w.checked_mul(i128::from(a))?)?;
        }
        self.add_rhs(w.checked_mul(i128::from(matrix.rhs(c)))?)?;
        if self.record {
            self.explained.push(DerivationStep {
                row: CutRow::Row(c),
                le_side: w < 0,
                base: 1,
                saturate_row: false,
                axioms: Vec::new(),
                pivot: 1,
                saturate: false,
                times: w.abs() as i64,
            });
        }
        Some(())
    }

    fn add(&mut self, j: VarId, c: i128) -> Option<()> {
        if self.in_dirty.insert(j.0 as usize) {
            self.dirty.push(j);
        }
        let slot = &mut self.coeff[j.0 as usize];
        *slot = slot.checked_add(c).filter(|v| v.abs() < MAX_MAGNITUDE)?;
        Some(())
    }

    fn add_slack(&mut self, e: ConstraintId, g: i128) -> Option<()> {
        match self.slacks.iter_mut().find(|(c, _)| *c == e) {
            Some((_, slot)) => *slot = slot.checked_add(g).filter(|v| v.abs() < MAX_MAGNITUDE)?,
            None => self.slacks.push((e, g)),
        }
        Some(())
    }

    fn add_rhs(&mut self, r: i128) -> Option<()> {
        self.rhs = self
            .rhs
            .checked_add(r)
            .filter(|v| v.abs() < MAX_MAGNITUDE)?;
        Some(())
    }

    /// Whether no completion of the assignment satisfies the constraint, the
    /// surpluses bounded by their hypotheses.
    fn conflicting(&self, ctx: &CutContext<'_>) -> bool {
        let mut max: i128 = 0;
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize];
            match value(ctx, j) {
                Some(true) => max += c,
                Some(false) => {}
                None => max += c.max(0),
            }
        }
        for &(e, g) in &self.slacks {
            if g > 0 {
                max += g * i128::from(surplus_bound(ctx, e));
            }
        }
        max < self.rhs
    }

    /// Saturate the constraint, which has no surplus: cap the coefficient of
    /// every literal at the degree, the right-hand side once every negative
    /// coefficient is read as its complement's. Returns whether anything
    /// changed, or `None` when the degree is not positive.
    fn saturate(&mut self) -> Option<bool> {
        debug_assert!(self.slacks.is_empty(), "a surplus cannot be saturated");
        let mut degree = self.rhs;
        for &j in &self.dirty {
            degree -= self.coeff[j.0 as usize].min(0);
        }
        if degree <= 0 {
            return None;
        }
        let mut changed = false;
        for &j in &self.dirty {
            let slot = &mut self.coeff[j.0 as usize];
            if *slot > degree {
                *slot = degree;
                changed = true;
            } else if *slot < -degree {
                self.rhs -= *slot + degree;
                *slot = -degree;
                changed = true;
            }
        }
        self.rounded |= changed;
        Some(changed)
    }

    /// Add `sign` times each surplus's row, `g·s = g·(a·x − b)`.
    fn add_slack_rows(&mut self, ctx: &CutContext<'_>, sign: i128, read: &mut u64) -> Option<()> {
        for i in 0..self.slacks.len() {
            let (e, g) = self.slacks[i];
            let g = sign * g;
            *read += ctx.matrix.row_len(e) as u64;
            for (k, a) in ctx.matrix.row(e) {
                self.add(k, g.checked_mul(i128::from(a))?)?;
            }
            self.add_rhs(g.checked_mul(i128::from(ctx.matrix.rhs(e)))?)?;
        }
        Some(())
    }

    /// The constraint divided by `g`, rounding the right-hand side up, as a
    /// row; `None` when it does not fit one. Every coefficient must be a
    /// multiple of `g`.
    fn row(&self, g: i128) -> Option<LearnedRow> {
        let rhs = ceil_div(self.rhs, g);
        if rhs.abs() >= MAX_ROW_MAGNITUDE {
            return None;
        }
        let mut terms = Vec::new();
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize] / g;
            if c != 0 {
                if c.abs() >= MAX_ROW_MAGNITUDE {
                    return None;
                }
                terms.push((j, c as i64));
            }
        }
        terms.sort_unstable_by_key(|&(j, _)| j);
        Some(LearnedRow {
            terms,
            rhs: rhs as i64,
        })
    }

    /// Start from the violated side of the conflicting row. Returns whether
    /// that side carries the row's surplus, or `None` when the conflict is not
    /// one the analysis reads. A propagator's conflict also needs the rows its
    /// explanation adds, which the caller adds.
    fn seed(
        &mut self,
        conflict_c: ConstraintId,
        kind: ConflictKind,
        ctx: &CutContext<'_>,
    ) -> Option<bool> {
        let matrix = ctx.matrix;
        self.reset(ctx.crisp.len());
        let sign: i128 = match kind {
            ConflictKind::LpDual => return None,
            _ if kind.overshoot() => -1,
            _ => 1,
        };
        self.rounded = conflict_c.0 >= ctx.first_learned_row;
        for (j, a) in matrix.row(conflict_c) {
            self.add(j, sign * i128::from(a))?;
        }
        self.add_rhs(sign * i128::from(matrix.rhs(conflict_c)))?;
        let surplus = sign < 0 && !matrix.is_equality(conflict_c);
        if surplus {
            self.add_slack(conflict_c, 1)?;
        }
        Some(surplus)
    }

    /// Add `m` times the reason prepared in `lits`, of degree `b`, and its
    /// row's surplus when it carries it.
    fn add_reason(&mut self, m: i128, b: i128, surplus: Option<ConstraintId>) -> Option<()> {
        self.add_rhs(m.checked_mul(b)?)?;
        for i in 0..self.lits.len() {
            let (k, neg, w) = self.lits[i];
            let w = m.checked_mul(w)?;
            if neg {
                self.add(k, -w)?;
                self.add_rhs(-w)?;
            } else {
                self.add(k, w)?;
            }
        }
        if let Some(e) = surplus {
            self.add_slack(e, m)?;
        }
        Some(())
    }
}

fn value(ctx: &CutContext<'_>, j: VarId) -> Option<bool> {
    ctx.trail.value(j).or(ctx.crisp[j.0 as usize])
}

/// The bound on row `e`'s surplus: its `≤`-side allowance, or what the box
/// allows when it has none.
fn surplus_bound(ctx: &CutContext<'_>, e: ConstraintId) -> i64 {
    match ctx.le_allowance.get(e.0 as usize) {
        Some(&u) if u != NO_LE_SIDE => u,
        _ => ctx.matrix.row(e).map(|(_, a)| a.max(0)).sum::<i64>() - ctx.matrix.rhs(e),
    }
}

/// How a reason is prepared before it is added.
#[derive(Clone, Copy)]
struct Rules {
    /// Weaken a non-divisible literal that is not falsified away entirely,
    /// rather than down to a multiple of the pivot's coefficient.
    full_weakening: bool,
    /// Saturate the reason before weakening it and after dividing it.
    saturate: bool,
}

/// A reason prepared in `buf.lits`: its degree, the row whose surplus it
/// carries, and the step that derives it.
struct Prepared {
    degree: i128,
    surplus: Option<ConstraintId>,
    step: Option<DerivationStep<CutRow>>,
}

/// A trail literal the analysis resolves: its value, its coefficient in the
/// resolvent, the row that forced it and the trail position its reason reads
/// up to, and the propagation when a propagator must explain it (its row alone
/// does not imply it).
struct Resolvable {
    value: bool,
    coeff: i128,
    row: ConstraintId,
    antecedent_end: u32,
    explained: Option<(u8, u8, u32)>,
}

/// The trail literals the analysis resolves, newest first: those above the
/// walk's start that falsify the constraint. Restart mode resolves rows only
/// (`groups` is `None`).
fn resolvable(
    j: VarId,
    buf: &CutBuffers,
    ctx: &CutContext<'_>,
    groups: Option<&Propagators>,
) -> Option<Resolvable> {
    let c = buf.coeff[j.0 as usize];
    let v = ctx.trail.value(j)?;
    if c == 0 || (v && c > 0) || (!v && c < 0) {
        return None;
    }
    let Reason::Propagated {
        constraint: e,
        kind,
        antecedent_end,
    } = ctx.trail.reason(j)
    else {
        return None;
    };
    let explained = match (kind, groups) {
        (PropagationKind::Bound, _) => None,
        (PropagationKind::Family { family, rule, data }, Some(groups)) => groups
            .explained(family, rule)
            .then_some((family, rule, data)),
        _ => return None,
    };
    Some(Resolvable {
        value: v,
        coeff: c,
        row: e,
        antecedent_end,
        explained,
    })
}

/// Read the side of row `e` that forced `j` to `v` into `buf.lits` in literal
/// form `Σ w ℓ (+ s) ≥ B`, weakened and divided by the pivot's coefficient.
/// `None` when the side is a `≤` side with no hypothesis at this theta, or the
/// pivot is not in the row.
#[allow(clippy::too_many_arguments)]
fn prepare_reason(
    j: VarId,
    v: bool,
    e: ConstraintId,
    antecedent_end: u32,
    times: i128,
    rules: Rules,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    read: &mut u64,
) -> Option<Prepared> {
    let matrix = ctx.matrix;
    *read += matrix.row_len(e) as u64;
    buf.rounded |= e.0 >= ctx.first_learned_row;
    buf.learned_reasons += u64::from(e.0 >= ctx.first_learned_row);
    let a_ej = matrix.row(e).find(|&(k, _)| k == j).map(|(_, a)| a)?;
    let side: i128 = if (a_ej > 0) == v { 1 } else { -1 };
    let surplus = side < 0 && !matrix.is_equality(e);
    // A `≤` side propagates only under its hypothesis.
    if surplus
        && ctx
            .le_allowance
            .get(e.0 as usize)
            .is_none_or(|&u| u == NO_LE_SIDE)
    {
        return None;
    }
    let mut b = side * i128::from(matrix.rhs(e));
    buf.lits.clear();
    for (k, a) in matrix.row(e) {
        let d = side * i128::from(a);
        if d < 0 {
            b += -d;
        }
        if d != 0 {
            buf.lits.push((k, d < 0, d.abs()));
        }
    }
    // A surplus cannot be saturated, so neither can a reason that carries one.
    let saturate = rules.saturate && !surplus;
    let mut saturate_row = false;
    if saturate {
        if b <= 0 {
            return None;
        }
        for lit in &mut buf.lits {
            if lit.2 > b {
                lit.2 = b;
                saturate_row = true;
            }
        }
    }
    let p = buf
        .lits
        .iter()
        .find(|&&(k, neg, _)| k == j && neg != v)
        .map(|&(_, _, w)| w)?;
    // Weaken the literals the division would round up and that were not
    // false when `e` propagated: dividing then keeps the reason propagating.
    // A `≤` side weakens a falsified one only down to a multiple of `p`.
    let before = |k: VarId| match ctx.trail.position(k) {
        Some(pos) => pos < antecedent_end as usize,
        None => ctx.crisp[k.0 as usize].is_some(),
    };
    // Every value below `MAX_MAGNITUDE` fits an `i64`.
    let mut step = ctx.record.then(|| DerivationStep {
        row: CutRow::Row(e),
        le_side: side < 0 && !surplus,
        base: if surplus { p as i64 - 1 } else { 1 },
        saturate_row,
        axioms: Vec::new(),
        pivot: p as i64,
        saturate: false,
        times: times as i64,
    });
    let mut i = 0;
    while i < buf.lits.len() {
        let (k, neg, w) = buf.lits[i];
        let falsified = before(k) && value(ctx, k) == Some(neg);
        // Cancelling `r` of literal `ℓ` adds `r` times the axiom `~ℓ ≥ 0`.
        let removed = if k == j || w % p == 0 {
            0
        } else if !falsified {
            if rules.full_weakening { w } else { w % p }
        } else if surplus {
            w % p
        } else {
            0
        };
        if removed > 0 {
            b -= removed;
            if let Some(step) = &mut step {
                step.axioms.push((k, neg, removed as i64));
            }
        }
        if removed == w {
            buf.lits.swap_remove(i);
        } else {
            buf.lits[i].2 = ceil_div(w - removed, p);
            i += 1;
        }
    }
    let degree = ceil_div(b, p);
    buf.rounded |= saturate_row || b.rem_euclid(p) != 0;
    if saturate {
        if degree <= 0 {
            return None;
        }
        for lit in &mut buf.lits {
            if lit.2 > degree {
                lit.2 = degree;
                buf.rounded = true;
                if let Some(step) = &mut step {
                    step.saturate = true;
                }
            }
        }
    }
    Some(Prepared {
        degree,
        surplus: surplus.then_some(e),
        step,
    })
}

/// Add the rows a propagator explains `propagation` on row `c` with (the
/// conflict there when `pivot` is `None`) to the resolvent, as LP conflict
/// analysis adds them to a direction. `None` when it cannot.
#[allow(clippy::too_many_arguments)]
fn explain(
    c: ConstraintId,
    (family, rule, data): (u8, u8, u32),
    pivot: Option<(VarId, ActiveScalar)>,
    end: u32,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    groups: &mut Propagators,
    ticks: &mut TickCounter,
    read: &mut u64,
) -> Option<()> {
    let mut reason = ReasonRows::cut(ctx.matrix, ctx.trail, ctx.rc, ticks, buf);
    let explained = groups.explain(c, family, rule, data, pivot, end, &mut reason);
    *read += reason.entries();
    explained
}

/// Derive a learned row from the conflict on `conflict_c`, with its derivation
/// when `ctx.record`, or `None` when the conflict is not one the analysis
/// reads, an intermediate value overflows, or the result is not violated.
/// This is the restart mode: the whole conflict resolved at once, unsaturated.
pub(crate) fn learn_cut(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    ticks: &mut TickCounter,
) -> Option<(LearnedRow, Option<Derivation<CutRow>>)> {
    crate::trace_scope!("integer_analysis");
    let mut read = ctx.matrix.row_len(conflict_c) as u64;
    let result = derive(conflict_c, kind, ctx, buf, &mut read);
    crate::debug_eprintln!(
        "[CUT] conflict C{} {:?}: learned {:?}",
        conflict_c.0,
        kind,
        result
    );
    crate::charge_span!(ticks, CUT_ALPHA * read, "integer_analysis", items = read);
    result.map(|row| (row, buf.derivation.take()))
}

fn derive(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    read: &mut u64,
) -> Option<LearnedRow> {
    if matches!(kind, ConflictKind::Family { .. }) {
        return None;
    }
    let conflict_surplus = buf.seed(conflict_c, kind, ctx)?;
    if ctx.record {
        buf.derivation = Some(Derivation {
            conflict: (!conflict_surplus)
                .then_some((CutRow::Row(conflict_c), kind == ConflictKind::Overshoot)),
            saturate_conflict: false,
            steps: Vec::new(),
            saturate: false,
            divisor: 1,
        });
    }
    if !buf.conflicting(ctx) {
        return None;
    }
    let rules = Rules {
        full_weakening: true,
        saturate: false,
    };
    for j in ctx.trail.iter_rev_above(ctx.walk_from) {
        let Some(Resolvable {
            value: v,
            coeff: c,
            row: e,
            antecedent_end,
            ..
        }) = resolvable(j, buf, ctx, None)
        else {
            continue;
        };
        let m = c.abs();
        let reason = prepare_reason(j, v, e, antecedent_end, m, rules, ctx, buf, read)?;
        if let (Some(step), Some(derivation)) = (reason.step, &mut buf.derivation) {
            derivation.steps.push(step);
        }
        // Add `|c|` times the divided reason; `j` cancels.
        buf.add_reason(m, reason.degree, reason.surplus)?;
        debug_assert_eq!(buf.coeff[j.0 as usize], 0, "pivot must cancel");
    }
    if !buf.conflicting(ctx) {
        return None;
    }
    buf.add_slack_rows(ctx, 1, read)?;
    buf.slacks.clear();
    let (row, divisor, _) = finish_row(buf, false)?;
    if !buf.rounded && !ctx.linear {
        crate::debug_eprintln!("[CUT] the row is a linear combination: {row:?}");
        return None;
    }
    if let Some(derivation) = &mut buf.derivation {
        derivation.divisor = divisor;
    }
    Some(row)
}

/// The derived constraint, its surpluses already substituted back, saturated
/// when `saturate`, then divided by the gcd of its coefficients, with that
/// divisor and whether saturation changed it; `None` when every point of the
/// box satisfies it or it does not fit a row.
fn finish_row(buf: &mut CutBuffers, saturate: bool) -> Option<(LearnedRow, i64, bool)> {
    let saturated = saturate && buf.saturate()?;
    let mut g = 0;
    for &j in &buf.dirty {
        g = gcd(g, buf.coeff[j.0 as usize]);
    }
    if g == 0 {
        return None;
    }
    buf.rounded |= buf.rhs.rem_euclid(g) != 0;
    let row = buf.row(g)?;
    let min: i64 = row.terms.iter().map(|&(_, c)| c.min(0)).sum();
    // A row every point of the box satisfies teaches nothing.
    if min >= row.rhs {
        return None;
    }
    Some((row, g as i64, saturated))
}

/// Analyse the conflict on `conflict_c` by cutting planes, as RoundingSat does
/// (see the module documentation), and return the last resolvent. When
/// `ctx.record`, `chain` receives every resolvent in order, each with its
/// derivation from the one before; the first constraint of the chain takes
/// position `first` in the solver's log, and the last is the row returned.
/// `None` when the conflict is not one the analysis reads, an intermediate
/// value overflows, nothing is resolved, or the result is not violated.
#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_integer(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    groups: &mut Propagators,
    ticks: &mut TickCounter,
    first: usize,
    chain: &mut Vec<(Option<LearnedRow>, Option<Derivation<CutRow>>)>,
) -> Option<LearnedRow> {
    crate::trace_scope!("integer_analysis");
    let mut read = ctx.matrix.row_len(conflict_c) as u64;
    chain.clear();
    let result = resolve(
        conflict_c, kind, ctx, buf, groups, ticks, first, chain, &mut read,
    );
    if result.is_none() {
        chain.clear();
    }
    crate::debug_eprintln!(
        "[CUT] conflict C{} {:?}: {} resolvents, learned {:?}",
        conflict_c.0,
        kind,
        chain.len(),
        result
    );
    crate::charge_span!(ticks, CUT_ALPHA * read, "integer_analysis", items = read);
    result
}

#[allow(clippy::too_many_arguments)]
fn resolve(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    groups: &mut Propagators,
    ticks: &mut TickCounter,
    first: usize,
    chain: &mut Vec<(Option<LearnedRow>, Option<Derivation<CutRow>>)>,
    read: &mut u64,
) -> Option<LearnedRow> {
    let conflict_surplus = buf.seed(conflict_c, kind, ctx)?;
    buf.record = ctx.record;
    // A propagator's conflict: its named row alone need not be violated, and
    // the propagator adds the rest of the violated combination. Those rows
    // enter the first resolvent's derivation.
    let family = match kind {
        ConflictKind::Family {
            family, rule, data, ..
        } => {
            let end = ctx.trail.len() as u32;
            let explained = explain(
                conflict_c,
                (family, rule, data),
                None,
                end,
                ctx,
                buf,
                groups,
                ticks,
                read,
            );
            if explained.is_none() {
                crate::debug_eprintln!("[CUT] the conflict's explanation is not integral");
                return None;
            }
            true
        }
        _ => false,
    };
    let mut seed_steps = std::mem::take(&mut buf.explained);
    if !buf.conflicting(ctx) {
        crate::debug_eprintln!("[CUT] the conflict is not violated");
        return None;
    }
    // Saturating before the explanation's rows are summed would misstate the
    // derivation, which adds them to the named row.
    let saturate_conflict = !family && !conflict_surplus && buf.saturate()?;
    let mut previous = (!conflict_surplus).then_some((CutRow::Row(conflict_c), kind.overshoot()));
    let rules = Rules {
        full_weakening: false,
        saturate: true,
    };
    let mut resolved = 0usize;
    for j in ctx.trail.iter_rev_above(ctx.walk_from) {
        let Some(Resolvable {
            value: v,
            coeff: c,
            row: e,
            antecedent_end,
            explained,
        }) = resolvable(j, buf, ctx, Some(groups))
        else {
            continue;
        };
        let mut steps = std::mem::take(&mut seed_steps);
        match explained {
            // The propagator's rows, chosen against the resolvent as it
            // stands, cancel `j`; a value indicator's coefficient in its row is
            // −1, so there is nothing to divide.
            Some(propagation) => {
                let pivot = Some((j, ActiveScalar::from(c as i64)));
                let explained = explain(
                    e,
                    propagation,
                    pivot,
                    antecedent_end,
                    ctx,
                    buf,
                    groups,
                    ticks,
                    read,
                );
                if explained.is_none() {
                    crate::debug_eprintln!("[CUT] the explanation of x{} is not integral", j.0);
                    return None;
                }
                if buf.coeff[j.0 as usize] != 0 {
                    debug_assert!(false, "the explanation must cancel the pivot");
                    return None;
                }
                steps.append(&mut buf.explained);
            }
            None => {
                let m = c.abs();
                let reason = prepare_reason(j, v, e, antecedent_end, m, rules, ctx, buf, read)?;
                buf.add_reason(m, reason.degree, reason.surplus)?;
                debug_assert_eq!(buf.coeff[j.0 as usize], 0, "pivot must cancel");
                steps.extend(reason.step);
            }
        }
        let saturated = buf.slacks.is_empty() && buf.saturate()?;
        if ctx.record {
            let derivation = Derivation {
                conflict: previous,
                saturate_conflict: resolved == 0 && saturate_conflict,
                steps,
                saturate: saturated,
                divisor: 1,
            };
            previous = Some((CutRow::Learned(first + chain.len()), false));
            chain.push((None, Some(derivation)));
        }
        resolved += 1;
    }
    if resolved == 0 || !buf.conflicting(ctx) {
        crate::debug_eprintln!(
            "[CUT] {resolved} resolved, violated: {}",
            buf.conflicting(ctx)
        );
        return None;
    }
    let hypothesis = buf.slacks.iter().any(|&(e, _)| {
        ctx.le_allowance
            .get(e.0 as usize)
            .is_some_and(|&u| u != NO_LE_SIDE)
    });
    // The last resolvent with its surpluses substituted back, saturated, and
    // divided by the gcd of its coefficients.
    buf.add_slack_rows(ctx, 1, read)?;
    buf.slacks.clear();
    let (row, divisor, saturated) = finish_row(buf, true)?;
    // The LP implies a non-negative combination of its rows; its analysis
    // finds the same conflict without the row.
    if !buf.rounded && !ctx.linear {
        crate::debug_eprintln!("[CUT] the row is a linear combination: {row:?}");
        return None;
    }
    let max: i64 = row
        .terms
        .iter()
        .map(|&(j, c)| match value(ctx, j) {
            Some(true) => c,
            Some(false) => 0,
            None => c.max(0),
        })
        .sum();
    buf.kind = u8::from(buf.rounded) * LearnedKind::ROUNDED
        + u8::from(hypothesis) * LearnedKind::HYPOTHESIS
        + u8::from(max < row.rhs) * LearnedKind::VIOLATED;
    match chain.last_mut() {
        Some((last, derivation)) => {
            *last = Some(row.clone());
            if let Some(derivation) = derivation {
                derivation.saturate |= saturated;
                derivation.divisor = divisor;
            }
        }
        None => chain.push((Some(row.clone()), None)),
    }
    Some(row)
}
