//! Proof-log emission: write the LP as an OPB 0/1 ILP plus a VeriPB (`.pbp`)
//! cutting-planes proof of the lower bound that certifies every reduced-cost
//! fixing.
//!
//! ## Shape of the proof
//!
//! The `.opb` is the LP treated as a 0/1 ILP (`min: obj`, all constraints in
//! `>=` form). The `.pbp` mirrors the solver's own reasoning:
//!
//! 1. The upper bound, when supplied, is injected as the **unchecked** axiom
//!    `obj <= ub-1` (VeriPB rule `a`). It is taken as given, without proof — the
//!    `.pbp` therefore certifies only the *lower* bound, never the upper bound,
//!    and VeriPB reports `The proof used unchecked assumptions`.
//! 2. For each group of rc-fixings, a `pol` line reconstructs the folded-LP dual
//!    bound `δ_∅ = Σ slack·b' − Σ rc0` from that group's stored `rc_slack`
//!    multipliers and, combined with the `ub` axiom, derives each fixing literal
//!    `x_j >= 1` / `~x_j >= 1`. BC-forced facts are propagations, derived by
//!    `rup`. Both kinds of derived literal fold into the constraint database used
//!    by later groups (`as if x_j >= 1 exists`).
//! 3. A final `pol` derives `obj >= ceil(δ_∅)` from the converged dual.
//! 4. The conclusion asserts `ceil(δ_∅)` as a lower bound for the 0/1 ILP
//!    (`conclusion BOUNDS <lb> INF`) — no upper-bound claim.
//!
//! ## Equalities
//!
//! An equality `Σ a_ij x_j = b_i` is emitted in the OPB as **two** `>=` rows:
//! the `>=` side `Σ a_ij x_j >= b_i` and the `<=` side `Σ −a_ij x_j >= −b_i`.
//! Its dual multiplier `slack[i]` is free in sign; a `pol` selects the `>=` row
//! (multiplier `slack[i]`) when `slack[i] >= 0` and the `<=` row (multiplier
//! `−slack[i] >= 0`) otherwise, so the cutting-plane multiplier is always
//! non-negative while the contributed `slack[i]·a_ij` / `slack[i]·b_i` is the
//! same either way.
//!
//! ## v1 scope
//!
//! Non-negative objective (inequalities and equalities are both handled). A
//! negative objective coefficient is rejected with [`ProofUnsupported`] rather
//! than emitting an unsound proof.

use std::fmt;
use std::io::{self, Write};

use num_bigint::BigInt;
use num_integer::Integer;
use num_rational::Ratio as BigRatio;
use num_traits::{One, Signed, Zero};

use crate::model::ConstraintId;
use crate::rational::Rational;
use crate::sparse::ConstraintMatrix;

pub(crate) type BigRational = BigRatio<BigInt>;

/// Why a proof log cannot be produced for this instance (v1 limitations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofUnsupported {
    /// Variable `j` has a negative objective coefficient (complement encoding
    /// not yet handled in the proof).
    NegativeObjective(usize),
}

impl fmt::Display for ProofUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProofUnsupported::NegativeObjective(j) => write!(
                f,
                "proof log unsupported: variable x{} has a negative objective \
                 coefficient (only non-negative objectives are supported)",
                j + 1
            ),
        }
    }
}

impl std::error::Error for ProofUnsupported {}

/// Reject instances outside the v1 scope before any file is written. Equalities
/// are supported (split into two `>=` rows); only a negative objective
/// coefficient is rejected.
pub fn check_supported(obj: &[i64], _matrix: &ConstraintMatrix) -> Result<(), ProofUnsupported> {
    if let Some(j) = obj.iter().position(|&c| c < 0) {
        return Err(ProofUnsupported::NegativeObjective(j));
    }
    Ok(())
}

fn to_big(r: Rational) -> BigRational {
    BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
}

/// OPB row layout for the constraint set. For constraint `i`, `ge_id[i]` is the
/// 1-based id of its `>=` row; `le_id[i]` is `Some(id)` of its `<=` row iff `i`
/// is an equality. `total` is the row count (= `#constraint=` in the OPB and the
/// `f` count in the `.pbp`). The order matches [`write_opb`]: each constraint's
/// `>=` row, then (for equalities) its `<=` row, so the loader numbers them
/// identically.
pub(crate) struct OpbRows {
    pub ge_id: Vec<usize>,
    pub le_id: Vec<Option<usize>>,
    pub total: usize,
}

pub(crate) fn opb_rows(matrix: &ConstraintMatrix) -> OpbRows {
    let nc = matrix.num_constraints();
    let mut ge_id = Vec::with_capacity(nc);
    let mut le_id = Vec::with_capacity(nc);
    let mut rid = 0usize;
    for i in 0..nc {
        rid += 1;
        ge_id.push(rid);
        if matrix.is_equality(ConstraintId(i as u32)) {
            rid += 1;
            le_id.push(Some(rid));
        } else {
            le_id.push(None);
        }
    }
    OpbRows {
        ge_id,
        le_id,
        total: rid,
    }
}

/// Write the LP as an OPB 0/1 ILP. Variables `VarId(j)` map to `x{j+1}`;
/// constraints are emitted in `ConstraintId` order. An inequality emits its
/// single `>=` row; an equality emits its `>=` row immediately followed by the
/// `<=` row written as `Σ −a_ij x_j >= −b_i`, matching [`opb_rows`].
pub fn write_opb(w: &mut dyn Write, obj: &[i64], matrix: &ConstraintMatrix) -> io::Result<()> {
    let nv = obj.len();
    let nc = matrix.num_constraints();
    let total = opb_rows(matrix).total;
    writeln!(w, "* #variable= {nv} #constraint= {total}")?;
    write!(w, "min:")?;
    for (j, &c) in obj.iter().enumerate() {
        if c != 0 {
            write!(w, " {:+} x{}", c, j + 1)?;
        }
    }
    writeln!(w, " ;")?;
    for i in 0..nc {
        let cid = ConstraintId(i as u32);
        for (j, a) in matrix.row(cid) {
            write!(w, "{:+} x{} ", a, j.0 + 1)?;
        }
        writeln!(w, ">= {} ;", matrix.rhs(cid))?;
        if matrix.is_equality(cid) {
            for (j, a) in matrix.row(cid) {
                write!(w, "{:+} x{} ", -a, j.0 + 1)?;
            }
            writeln!(w, ">= {} ;", -matrix.rhs(cid))?;
        }
    }
    Ok(())
}

/// One pushable term in a `pol` linear combination, identified by its
/// reverse-polish token (a constraint id, or a literal `x{k}` / `~x{k}`).
pub(crate) struct Term<'a> {
    /// Reverse-polish token naming the constraint/literal axiom.
    pub token: String,
    /// The term's `>=`-normalized coefficients `(var index, coeff)`.
    pub coeffs: &'a [(usize, BigInt)],
    /// The term's `>=`-normalized right-hand side.
    pub rhs: BigInt,
}

/// Accumulates one VeriPB `pol` derivation as a flat non-negative linear
/// combination of terms, tracking the exact resulting constraint
/// (`Σ coeffs[j] x_j >= rhs`) so the caller can assert it reduced to the
/// intended target *before* the matching reverse-polish program is emitted.
pub(crate) struct PolBuilder {
    coeffs: Vec<BigInt>,
    rhs: BigInt,
    tokens: Vec<String>,
}

impl PolBuilder {
    pub(crate) fn new(nv: usize) -> Self {
        PolBuilder {
            coeffs: vec![BigInt::zero(); nv],
            rhs: BigInt::zero(),
            tokens: Vec::new(),
        }
    }

    /// Add `mult >= 0` copies of `term` to the combination.
    pub(crate) fn add(&mut self, term: &Term<'_>, mult: &BigInt) {
        debug_assert!(!mult.is_negative(), "pol multipliers must be non-negative");
        if mult.is_zero() {
            return;
        }
        for (j, c) in term.coeffs {
            self.coeffs[*j] += mult * c;
        }
        self.rhs += mult * &term.rhs;
        if mult.is_one() {
            self.tokens.push(term.token.clone());
        } else {
            self.tokens.push(format!("{} {} *", term.token, mult));
        }
    }

    /// Current accumulated coefficient of variable `j`.
    pub(crate) fn coeff(&self, j: usize) -> &BigInt {
        &self.coeffs[j]
    }

    /// Current accumulated right-hand side.
    pub(crate) fn rhs(&self) -> &BigInt {
        &self.rhs
    }

    /// Whether no terms have been added yet (an empty derivation).
    pub(crate) fn tokens_is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Render the reverse-polish program for the accumulated sum, optionally
    /// followed by a final division (`d`) by `divide_by > 0` (VeriPB ceiling
    /// division). Mutates the in-memory constraint to match the emitted program
    /// so [`coeff`](Self::coeff)/[`rhs`](Self::rhs) stay in sync afterward.
    ///
    /// # Division precondition
    ///
    /// VeriPB's `d` (division) rule is defined on the *literal-normalized* form
    /// of a constraint: every coefficient is first made non-negative by
    /// rewriting `-c*x` as `c*~x` (with the rhs adjusted accordingly), the
    /// resulting non-negative coefficients and the rhs are divided with
    /// ceiling, and the result is de-normalized back to the original
    /// variables. Dividing a *variable*-indexed coefficient vector that still
    /// contains a negative entry with plain integer `ceil` — as this method
    /// does below — is not the same operation and can diverge from that
    /// semantics, even though [`ceil_div`] itself computes a true mathematical
    /// ceiling for either sign of numerator.
    ///
    /// Counterexample: the row `-3*x >= -2` divided by `d = 2`.
    /// Literal-normalizing first (`-3*x = 3*~x - 3`) gives `3*~x >= 1`;
    /// dividing that with ceiling gives `2*~x >= 1`; de-normalizing back to
    /// `x` gives `-2*x >= -1` (i.e. `x <= 0.5`, which forces `x = 0` for a
    /// 0/1 variable). Naively `ceil_div`-ing the raw coefficient and rhs
    /// instead gives `ceil(-3/2) = -1` and `ceil(-2/2) = -1`, i.e.
    /// `-1*x >= -1` (`x <= 1`) — vacuously true for a 0/1 variable, and a
    /// strictly weaker (different) constraint than the correct `-2*x >= -1`.
    ///
    /// So: **division is only valid here when every accumulated coefficient
    /// is already non-negative** (as is guaranteed today because every
    /// dividing caller accumulates non-negative multiples of `>=`-normalized
    /// rows against a non-negative objective — see `vac::emit_prooflog`). The
    /// `debug_assert!` below enforces that precondition; if it fires, the
    /// combination must be literal-normalized before this method is extended
    /// to divide it.
    pub(crate) fn finish(&mut self, divide_by: Option<&BigInt>) -> String {
        assert!(!self.tokens.is_empty(), "empty pol derivation");
        let mut prog = self.tokens.join(" ");
        for _ in 1..self.tokens.len() {
            prog.push_str(" +");
        }
        if let Some(d) = divide_by {
            assert!(d.is_positive(), "pol division by non-positive value");
            debug_assert!(
                self.coeffs.iter().all(|c| !c.is_negative()),
                "pol division requires all accumulated coefficients to be \
                 non-negative (VeriPB's `d` rule is defined on the \
                 literal-normalized form; see the `finish` doc comment)"
            );
            prog.push_str(&format!(" {d} d"));
            for c in &mut self.coeffs {
                *c = ceil_div(c, d);
            }
            self.rhs = ceil_div(&self.rhs, d);
        }
        prog
    }
}

/// Ceiling division matching VeriPB's `d` rule: `ceil(n / d)` for `d > 0`.
pub(crate) fn ceil_div(n: &BigInt, d: &BigInt) -> BigInt {
    let (q, r) = n.div_rem(d);
    if r.is_zero() || n.is_negative() {
        q
    } else {
        q + BigInt::one()
    }
}

/// Owns the `.pbp` output stream and the sequential VeriPB constraint-id
/// counter. Every pol/rup/a line in a VeriPB proof extends the constraint
/// database with the next sequential id; comment and structural lines
/// (`output`, `conclusion`, `end`, the header) do not. Hand-maintained id
/// bookkeeping around emitted lines is exactly the class of bug fixed by Gap 3
/// (commit 72bb5205): a `pol` line silently not counted. Routing every
/// id-consuming write through [`pol`](Self::pol), [`rup`](Self::rup), and
/// [`axiom`](Self::axiom) makes the id correct by construction — a future new
/// line type simply cannot forget to bump the counter, because there is no
/// other way to write an id-consuming line.
pub(crate) struct PbpWriter<'a> {
    w: &'a mut dyn Write,
    next_id: usize,
}

impl<'a> PbpWriter<'a> {
    pub(crate) fn new(w: &'a mut dyn Write) -> Self {
        PbpWriter { w, next_id: 0 }
    }

    /// Write the `.pbp` header (`pseudo-Boolean proof version 3.0` and `f
    /// {num_formula_rows};`) and seed the id counter at the formula row count
    /// (ids `1..=num_formula_rows` are the OPB rows themselves).
    pub(crate) fn header(&mut self, num_formula_rows: usize) -> io::Result<()> {
        writeln!(self.w, "pseudo-Boolean proof version 3.0")?;
        writeln!(self.w, "f {num_formula_rows};")?;
        self.next_id = num_formula_rows;
        Ok(())
    }

    /// Write an unchecked axiom line `a{body} ;` (VeriPB rule `a`), returning
    /// its assigned constraint id. `body` is everything between `a` and the
    /// trailing ` ;`, e.g. `" -3 x1 -5 x2 >= -7"`.
    pub(crate) fn axiom(&mut self, body: &str) -> io::Result<usize> {
        writeln!(self.w, "a{body} ;")?;
        self.next_id += 1;
        Ok(self.next_id)
    }

    /// Write a `pol {prog};` line (a reverse-polish cutting-planes
    /// derivation), returning its assigned constraint id.
    pub(crate) fn pol(&mut self, prog: &str) -> io::Result<usize> {
        writeln!(self.w, "pol {prog};")?;
        self.next_id += 1;
        Ok(self.next_id)
    }

    /// Write a `rup {constraint} ;` line, returning its assigned constraint
    /// id. `constraint` is everything between `rup` and the trailing ` ;`,
    /// e.g. `"+1 x3 >= 1"` or `">= 1"` for the empty-clause contradiction.
    pub(crate) fn rup(&mut self, constraint: &str) -> io::Result<usize> {
        writeln!(self.w, "rup {constraint} ;")?;
        self.next_id += 1;
        Ok(self.next_id)
    }

    /// Write a line that does not consume an id (`output`, `conclusion`,
    /// `end`, ...) verbatim, followed by a newline.
    pub(crate) fn raw(&mut self, line: &str) -> io::Result<()> {
        writeln!(self.w, "{line}")
    }
}

/// Least common multiple of the denominators of the given rationals — the
/// scale `D` that clears all `slack` denominators so a `pol` uses integer
/// multipliers.
pub(crate) fn denom_lcm<I: IntoIterator<Item = Rational>>(slacks: I) -> BigInt {
    slacks
        .into_iter()
        .fold(BigInt::one(), |acc, r| acc.lcm(&BigInt::from(*r.denom())))
}

/// `to_big` re-export for the emitter in `vac.rs`.
pub(crate) fn rat_to_big(r: Rational) -> BigRational {
    to_big(r)
}

/// D-scaled dual column sums: `d` clears every `slack[i]` denominator, `m[i] =
/// d·slack[i]`, `lhs[k] = Σ_i m[i]·a_{ik}`, `rhs = Σ_i m[i]·b_i`. Shared
/// scaffolding for the final-bound reconstruction (see [`compute_fold_plan`]).
pub(crate) struct ScaledDual {
    pub d: BigInt,
    pub m: Vec<BigInt>,
    pub lhs: Vec<BigInt>,
    pub rhs: BigInt,
}

pub(crate) fn scaled_dual(nv: usize, matrix: &ConstraintMatrix, slacks: &[Rational]) -> ScaledDual {
    let nc = matrix.num_constraints();
    let d = denom_lcm(slacks.iter().copied());
    let m: Vec<BigInt> = slacks
        .iter()
        .map(|&s| (rat_to_big(s) * BigRational::from(d.clone())).to_integer())
        .collect();
    let mut lhs = vec![BigInt::zero(); nv];
    let mut rhs = BigInt::zero();
    for (i, m_i) in m.iter().enumerate().take(nc) {
        let cid = ConstraintId(i as u32);
        rhs += m_i * BigInt::from(matrix.rhs(cid));
        for (j, a) in matrix.row(cid) {
            lhs[j.0 as usize] += m_i * BigInt::from(a);
        }
    }
    ScaledDual { d, m, lhs, rhs }
}

/// The final-bound fold/floor reconstruction, shared by `Solver::write_prooflog`'s
/// certifiability precheck and `emit_prooflog`'s final `pol`. Both derive `D ·
/// δ_∅` from the converged dual (`slacks = rc_slack[i]`) two ways — every free
/// variable floored by its reduced cost, or the BC-forced closure (`bc_closure`)
/// folded via the `b'_i = b_i − a_{ik}` substitution — and, when an *integer*
/// bound `δ_∅ > LP_opt` (banked by BC-forcing) exceeds what either
/// non-negative LP-dual reconstruction alone supplies, distributes the residual
/// shortfall over the forced-to-1 units' spare integer capacity. See
/// `VERIPB.md`'s "Integer Bounds and Folding".
///
/// `signed_obj` is the objective the per-variable residual `d_s_k = D·lhs_k −
/// D·signed_obj_k` is measured against: the real objective for the precheck
/// (no bridging), or the solver's internal `eff_obj` for the emitter (which
/// bridges `eff_obj -> obj` separately when rendering the `pol`). `bank_obj`
/// is always the real objective — it is what a forced-to-1 variable's spare
/// integer capacity (`d·bank_obj_k`) and the `T_r = −d_s_k − d·bank_obj_k`
/// term are measured against, matching what the emitter's
/// [`prooflog_fold_to_one`](crate::vac::emit_prooflog) actually renders.
pub(crate) struct FoldPlan {
    /// The scale `D` that clears every slack's denominator.
    pub d: BigInt,
    /// `D · slack[i]` for each constraint, ready for a `PolBuilder`.
    pub m: Vec<BigInt>,
    /// Per-variable D-scaled residual `d_s_k = D·lhs_k − D·signed_obj_k`.
    pub d_s: Vec<BigInt>,
    /// Extra D-scaled bank amount per forced-to-1 variable (zero elsewhere).
    pub extra: Vec<BigInt>,
    /// The fully reconstructed rhs (floored/folded plus distributed `extra`),
    /// before the final ceiling division by `d`.
    pub rhs: BigInt,
}

impl FoldPlan {
    /// Whether this reconstruction reaches the reported bound, i.e. whether
    /// `ceil(rhs / d) == reported`.
    pub(crate) fn reaches(&self, reported: &BigInt) -> bool {
        ceil_div(&self.rhs, &self.d) == *reported
    }

    /// `ceil(rhs / d)`: the bound this reconstruction alone certifies.
    pub(crate) fn ceil_bound(&self) -> BigInt {
        ceil_div(&self.rhs, &self.d)
    }
}

pub(crate) fn compute_fold_plan(
    signed_obj: &[i64],
    bank_obj: &[i64],
    matrix: &ConstraintMatrix,
    slacks: &[Rational],
    bc_closure: &[Option<bool>],
    final_bound: Rational,
) -> FoldPlan {
    let nv = signed_obj.len();
    let sd = scaled_dual(nv, matrix, slacks);
    let d_s: Vec<BigInt> = (0..nv)
        .map(|k| &sd.lhs[k] - &sd.d * BigInt::from(signed_obj[k]))
        .collect();
    let is_forced_one = |k: usize| matches!(bc_closure.get(k).copied().flatten(), Some(true));
    let is_forced_zero = |k: usize| matches!(bc_closure.get(k).copied().flatten(), Some(false));

    // The LP-fold / floor reconstruction banks `base_rhs`. An *integer* bound
    // `δ_∅ > LP_opt` banks more than any non-negative LP dual can supply; the
    // residual is furnished by the integrality of the forced-to-1 literals.
    // Compute the base (each forced-to-1 var banked at its LP minimum `T_r =
    // −d_s_k − d·bank_obj_k`), then the shortfall to `d·δ_∅`, and distribute it
    // over the forced-to-1 units. Each such var can bank anywhere in `[T_r,
    // −d_s_k]` — a range of width exactly `d·bank_obj_k` — by shifting up to
    // `d·bank_obj_k` of coefficient weight onto its derived unit `x_k ≥ 1` (see
    // `prooflog_fold_to_one`). This holds regardless of the sign of `T_r`: an
    // off-branch var (`T_r < 0`) still absorbs `extra ∈ [0, d·bank_obj_k]`,
    // raising its bank from `T_r` toward `−d_s_k`. So the distribution is over
    // *all* forced-to-1 vars, not a "unit branch" subset.
    let mut base_rhs = sd.rhs.clone();
    for k in 0..nv {
        if is_forced_one(k) {
            base_rhs += -&d_s[k] - &sd.d * BigInt::from(bank_obj[k]); // T_r
        } else if !is_forced_zero(k) {
            base_rhs -= d_s[k].clone().max(BigInt::zero()); // floor: −max(d_s, 0)
        }
        // forced-to-0 banks nothing.
    }
    let target = rat_to_big(final_bound) * BigRational::from(sd.d.clone());
    let shortfall_r = &target - &BigRational::from(base_rhs.clone());
    let mut shortfall = if shortfall_r.is_integer() && !shortfall_r.numer().is_negative() {
        shortfall_r.numer().clone()
    } else {
        // A negative or non-integer residual means the base already
        // reconstructs the bound (the caller's own checks are the backstop);
        // bank nothing extra.
        BigInt::zero()
    };
    let mut extra: Vec<BigInt> = vec![BigInt::zero(); nv];
    for k in 0..nv {
        if shortfall.is_zero() {
            break;
        }
        if !is_forced_one(k) {
            continue;
        }
        let cap = &sd.d * BigInt::from(bank_obj[k]);
        let take = shortfall.clone().min(cap);
        extra[k] = take.clone();
        shortfall -= take;
    }
    let mut rhs = base_rhs;
    for e in &extra {
        rhs += e;
    }
    FoldPlan {
        d: sd.d,
        m: sd.m,
        d_s,
        extra,
        rhs,
    }
}

/// Multipliers for explicit unit rows that unfold the final crisp closure.
/// A `false` fixing uses `-x >= 0`; a `true` fixing uses `x >= 1`.
pub(crate) fn fold_unit_multipliers(
    signed_obj: &[i64],
    bank_obj: &[i64],
    matrix: &ConstraintMatrix,
    slacks: &[Rational],
    closure: &[Option<bool>],
    final_bound: Rational,
) -> Vec<Option<Rational>> {
    use num_traits::ToPrimitive;

    let plan = compute_fold_plan(signed_obj, bank_obj, matrix, slacks, closure, final_bound);
    closure
        .iter()
        .enumerate()
        .map(|(k, value)| {
            let numerator = match value {
                Some(false) => plan.d_s[k].clone().max(BigInt::zero()),
                Some(true) => (-&plan.d_s[k] - &plan.d * BigInt::from(bank_obj[k])
                    + &plan.extra[k])
                    .max(BigInt::zero()),
                None => return None,
            };
            if numerator.is_zero() {
                return Some(Rational::from_integer(0));
            }
            let value = BigRational::new(numerator, plan.d.clone());
            Some(Rational::new(
                value
                    .numer()
                    .to_i64()
                    .expect("fold multiplier numerator fits i64"),
                value
                    .denom()
                    .to_i64()
                    .expect("fold multiplier denominator fits i64"),
            ))
        })
        .collect()
}

pub(crate) fn base_fold_unit_multipliers(
    signed_obj: &[i64],
    _bank_obj: &[i64],
    matrix: &ConstraintMatrix,
    slacks: &[Rational],
    closure: &[Option<bool>],
) -> Vec<Option<Rational>> {
    use num_traits::ToPrimitive;

    let scaled = scaled_dual(signed_obj.len(), matrix, slacks);
    let residuals = (0..signed_obj.len())
        .map(|k| &scaled.lhs[k] - &scaled.d * BigInt::from(signed_obj[k]))
        .collect::<Vec<_>>();
    closure
        .iter()
        .enumerate()
        .map(|(k, value)| {
            let numerator = match value {
                Some(false) => residuals[k].clone().max(BigInt::zero()),
                // The embedding exports a conditional dual certificate with an
                // explicit `x_k >= 1` row. Absorb the full negative residual in
                // that row so the fixed variable has zero reduced cost and its
                // objective contribution is included in the certificate bound.
                // The standalone proof emitter can leave that contribution as a
                // column term because it folds the derived unit separately.
                Some(true) => (-&residuals[k]).max(BigInt::zero()),
                None => return None,
            };
            let value = BigRational::new(numerator, scaled.d.clone());
            Some(Rational::new(
                value
                    .numer()
                    .to_i64()
                    .expect("group unit numerator fits i64"),
                value
                    .denom()
                    .to_i64()
                    .expect("group unit denominator fits i64"),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceil_div_rounds_up_nonnegative() {
        assert_eq!(
            ceil_div(&BigInt::from(7), &BigInt::from(2)),
            BigInt::from(4)
        );
        assert_eq!(
            ceil_div(&BigInt::from(6), &BigInt::from(2)),
            BigInt::from(3)
        );
        assert_eq!(
            ceil_div(&BigInt::from(0), &BigInt::from(2)),
            BigInt::from(0)
        );
    }

    #[test]
    fn denom_lcm_clears_denominators() {
        use crate::rational::rat;
        let d = denom_lcm([rat(1, 2), rat(1, 3), rat(5, 6)]);
        assert_eq!(d, BigInt::from(6));
    }

    /// The counterexample from the `finish` doc comment: `-3*x >= -2` has a
    /// negative accumulated coefficient, so dividing it by `d = 2` would
    /// diverge from VeriPB's literal-normalize/divide/de-normalize semantics.
    /// The `debug_assert!` in `finish` must catch this before it can silently
    /// render a wrong (weaker) `pol` line.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "pol division requires all accumulated coefficients")]
    fn finish_division_rejects_negative_coefficient() {
        let mut b = PolBuilder::new(1);
        let term = Term {
            token: "1".to_string(),
            coeffs: &[(0, BigInt::from(-3))],
            rhs: BigInt::from(-2),
        };
        b.add(&term, &BigInt::one());
        b.finish(Some(&BigInt::from(2)));
    }

    /// A division whose accumulated coefficients are all non-negative must
    /// still render exactly as before this hardening: `6*x >= 7` divided by
    /// `d = 2` yields `3*x >= 4` (`ceil(7/2) = 4`) and the `pol` token `1 2 d`.
    #[test]
    fn finish_division_preserves_valid_result() {
        let mut b = PolBuilder::new(1);
        let term = Term {
            token: "1".to_string(),
            coeffs: &[(0, BigInt::from(6))],
            rhs: BigInt::from(7),
        };
        b.add(&term, &BigInt::one());
        let prog = b.finish(Some(&BigInt::from(2)));
        assert_eq!(prog, "1 2 d");
        assert_eq!(b.coeff(0), &BigInt::from(3));
        assert_eq!(b.rhs(), &BigInt::from(4));
    }
}
