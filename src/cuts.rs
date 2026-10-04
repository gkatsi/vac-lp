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

use crate::model::{ConstraintId, VarId};
use crate::propagation::{ConflictKind, NO_LE_SIDE};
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

/// One resolved reason of a derivation: `(base · row + Σ amount · literal) / pivot`,
/// where `row` is `constraint`'s `≥` side, or its `≤` side when `le_side`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutStep {
    pub constraint: ConstraintId,
    pub le_side: bool,
    pub base: i128,
    /// Literal axioms `x ≥ 0` (`true`) or `~x ≥ 0` (`false`), with multipliers.
    pub axioms: Vec<(VarId, bool, i128)>,
    pub pivot: i128,
    /// How many times the step enters the learned row.
    pub times: i128,
}

/// How a learned row follows from the model: the conflicting row's violated
/// side (none when it is a `≤` side whose surplus cancels), plus each step
/// `times` times, divided by `divisor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutDerivation {
    pub conflict: Option<(ConstraintId, bool)>,
    pub steps: Vec<CutStep>,
    pub divisor: i128,
}

/// The rows a solve learned and has not yet added to the model, and every row
/// learned before, so that the same row does not stop a solve twice.
#[derive(Default)]
pub struct LearnedRows {
    pub pending: Vec<(LearnedRow, Option<CutDerivation>)>,
    seen: std::collections::HashSet<LearnedRow>,
    /// Whether to record each row's derivation for the proof log.
    pub record: bool,
}

impl LearnedRows {
    /// Record `row`. Returns whether it is new.
    pub fn offer(&mut self, row: LearnedRow, derivation: Option<CutDerivation>) -> bool {
        if self.seen.contains(&row) {
            return false;
        }
        self.seen.insert(row.clone());
        self.pending.push((row, derivation));
        true
    }
}

/// What the analysis reads.
pub(crate) struct CutContext<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) trail: &'a Trail,
    /// Values fixed below the wall and folded out of the working matrix.
    pub(crate) crisp: &'a [Option<bool>],
    /// The `≤`-side allowance of each row at this theta.
    pub(crate) le_allowance: &'a [i64],
    /// The walk resolves literals above this trail position only.
    pub(crate) walk_from: usize,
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
    derivation: Option<CutDerivation>,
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

/// Derive a learned row from the conflict on `conflict_c`, with its derivation
/// when `ctx.record`, or `None` when the conflict is not one the analysis
/// reads, an intermediate value overflows, or the result is not violated.
pub(crate) fn learn_cut(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    ticks: &mut TickCounter,
) -> Option<(LearnedRow, Option<CutDerivation>)> {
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
    let matrix = ctx.matrix;
    buf.reset(ctx.crisp.len());
    // The violated side of the conflicting row.
    let sign: i128 = match kind {
        ConflictKind::Undershoot => 1,
        ConflictKind::Overshoot => -1,
        ConflictKind::LpDual | ConflictKind::Family { .. } => return None,
    };
    for (j, a) in matrix.row(conflict_c) {
        buf.add(j, sign * i128::from(a))?;
    }
    buf.add_rhs(sign * i128::from(matrix.rhs(conflict_c)))?;
    let conflict_surplus = sign < 0 && !matrix.is_equality(conflict_c);
    if conflict_surplus {
        buf.add_slack(conflict_c, 1)?;
    }
    if ctx.record {
        buf.derivation = Some(CutDerivation {
            conflict: (!conflict_surplus).then_some((conflict_c, sign < 0)),
            steps: Vec::new(),
            divisor: 1,
        });
    }
    if !buf.conflicting(ctx) {
        return None;
    }

    for j in ctx.trail.iter_rev_above(ctx.walk_from) {
        let c = buf.coeff[j.0 as usize];
        let Some(v) = ctx.trail.value(j) else {
            continue;
        };
        if c == 0 || (v && c > 0) || (!v && c < 0) {
            continue;
        }
        let Reason::Propagated {
            constraint: e,
            kind: PropagationKind::Bound,
            antecedent_end,
        } = ctx.trail.reason(j)
        else {
            continue;
        };
        *read += matrix.row_len(e) as u64;
        // The side of `e` that forced `j`, in literal form `Σ w ℓ (+ s) ≥ B`.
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
        let mut step = ctx.record.then(|| CutStep {
            constraint: e,
            le_side: side < 0 && !surplus,
            base: if surplus { p - 1 } else { 1 },
            axioms: Vec::new(),
            pivot: p,
            times: c.abs(),
        });
        let mut i = 0;
        while i < buf.lits.len() {
            let (k, neg, w) = buf.lits[i];
            let falsified = before(k) && value(ctx, k) == Some(neg);
            // Cancelling `r` of literal `ℓ` adds `r` times the axiom `~ℓ ≥ 0`.
            let removed = if k == j || w % p == 0 {
                0
            } else if !falsified {
                w
            } else if surplus {
                w % p
            } else {
                0
            };
            if removed > 0 {
                b -= removed;
                if let Some(step) = &mut step {
                    step.axioms.push((k, neg, removed));
                }
            }
            if removed == w {
                buf.lits.swap_remove(i);
            } else {
                buf.lits[i].2 = w - removed;
                i += 1;
            }
        }
        if let (Some(step), Some(derivation)) = (step, &mut buf.derivation) {
            derivation.steps.push(step);
        }
        let b = ceil_div(b, p);
        // Add `|c|` times the divided reason; `j` cancels.
        let m = c.abs();
        buf.add_rhs(m.checked_mul(b)?)?;
        for i in 0..buf.lits.len() {
            let (k, neg, w) = buf.lits[i];
            let w = m.checked_mul(ceil_div(w, p))?;
            if neg {
                buf.add(k, -w)?;
                buf.add_rhs(-w)?;
            } else {
                buf.add(k, w)?;
            }
        }
        if surplus {
            buf.add_slack(e, m)?;
        }
        debug_assert_eq!(buf.coeff[j.0 as usize], 0, "pivot must cancel");
    }
    if !buf.conflicting(ctx) {
        return None;
    }

    // Substitute each surplus back: `g·s = g·(a·x − b)`.
    for i in 0..buf.slacks.len() {
        let (e, g) = buf.slacks[i];
        *read += matrix.row_len(e) as u64;
        for (k, a) in matrix.row(e) {
            buf.add(k, g.checked_mul(i128::from(a))?)?;
        }
        buf.add_rhs(g.checked_mul(i128::from(matrix.rhs(e)))?)?;
    }
    let mut g = 0;
    for &j in &buf.dirty {
        g = gcd(g, buf.coeff[j.0 as usize]);
    }
    if g == 0 {
        return None;
    }
    let rhs = ceil_div(buf.rhs, g);
    if let Some(derivation) = &mut buf.derivation {
        derivation.divisor = g;
    }
    let mut terms = Vec::new();
    let mut min = 0i128;
    for &j in &buf.dirty {
        let c = buf.coeff[j.0 as usize] / g;
        if c != 0 {
            if c.abs() >= MAX_ROW_MAGNITUDE {
                return None;
            }
            min += c.min(0);
            terms.push((j, c as i64));
        }
    }
    // A row every point of the box satisfies teaches nothing.
    if min >= rhs || rhs.abs() >= MAX_ROW_MAGNITUDE {
        return None;
    }
    terms.sort_unstable_by_key(|&(j, _)| j);
    Some(LearnedRow {
        terms,
        rhs: rhs as i64,
    })
}
