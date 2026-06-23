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
    pub(crate) fn finish(&mut self, divide_by: Option<&BigInt>) -> String {
        assert!(!self.tokens.is_empty(), "empty pol derivation");
        let mut prog = self.tokens.join(" ");
        for _ in 1..self.tokens.len() {
            prog.push_str(" +");
        }
        if let Some(d) = divide_by {
            assert!(d.is_positive(), "pol division by non-positive value");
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
fn ceil_div(n: &BigInt, d: &BigInt) -> BigInt {
    let (q, r) = n.div_rem(d);
    if r.is_zero() || n.is_negative() {
        q
    } else {
        q + BigInt::one()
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
}
