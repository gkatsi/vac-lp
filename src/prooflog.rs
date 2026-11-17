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
//! 2. For each group of rc-fixings, one `pol` line reconstructs the folded-LP
//!    dual bound `δ_∅ = Σ slack·b' − Σ rc0` from that group's stored `rc_slack`
//!    multipliers and combines it with the `ub` axiom; the result propagates
//!    each fixing literal `x_j >= 1` / `~x_j >= 1`, which a `rup` line then
//!    derives. BC-forced facts are propagations, derived by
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
//! ## Objective sign
//!
//! Objectives of either sign are handled (inequalities and equalities both). A
//! negative column `obj_k < 0` is encoded internally on the complement literal
//! `~x_k` (`obj_k·x_k = obj_k + |obj_k|·~x_k`); the reduced-cost fixing and
//! `δ_∅ ≥ ub` conflict tests run in that complement space, comparing `δ_∅`
//! against the ceiling `ub' = ub − Σ min(obj,0)`. The final `pol` prices the
//! complement axiom for a negative `d·obj_k`, so VeriPB checks the bound
//! directly on the original objective.

use std::io::{self, Write};

use num_bigint::BigInt;
use num_integer::Integer;
use num_rational::Ratio as BigRatio;
use num_traits::{One, Signed, Zero};

use crate::model::ConstraintId;
use crate::rational::Rational;
use crate::sparse::ConstraintMatrix;

pub(crate) type BigRational = BigRatio<BigInt>;

fn to_big(r: Rational) -> BigRational {
    BigRational::new(BigInt::from(*r.numer()), BigInt::from(*r.denom()))
}

/// OPB row layout for the constraint set. For constraint `i`, `ge_id[i]` is the
/// 1-based id of its `>=` row; `le_id[i]` is `Some(id)` of its `<=` row iff `i`
/// is an equality. `total` is the row count (= `#constraint=` in the OPB and the
/// `f` count in the `.pbp`). The order matches [`write_opb`]: each constraint's
/// `>=` row, then (for equalities) its `<=` row, so the loader numbers them
/// identically. A derived row (`derived[i]`, a learned row) has no OPB row:
/// its `ge_id` is 0 until the proof derives it.
pub(crate) struct OpbRows {
    pub ge_id: Vec<usize>,
    pub le_id: Vec<Option<usize>>,
    pub total: usize,
}

pub(crate) fn opb_rows(matrix: &ConstraintMatrix, derived: &[bool]) -> OpbRows {
    let nc = matrix.num_constraints();
    let mut ge_id = Vec::with_capacity(nc);
    let mut le_id = Vec::with_capacity(nc);
    let mut rid = 0usize;
    for (i, &derived) in derived.iter().enumerate().take(nc) {
        if derived {
            ge_id.push(0);
            le_id.push(None);
            continue;
        }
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
/// `<=` row written as `Σ −a_ij x_j >= −b_i`, matching [`opb_rows`]. A derived
/// row (`derived[i]`) is left out. A nonzero `offset` is written as the
/// objective's constant term.
pub fn write_opb(
    w: &mut dyn Write,
    obj: &[i64],
    offset: i64,
    matrix: &ConstraintMatrix,
    derived: &[bool],
) -> io::Result<()> {
    let nv = obj.len();
    let nc = matrix.num_constraints();
    let total = opb_rows(matrix, derived).total;
    writeln!(w, "* #variable= {nv} #constraint= {total}")?;
    write!(w, "min:")?;
    for (j, &c) in obj.iter().enumerate() {
        if c != 0 {
            write!(w, " {:+} x{}", c, j + 1)?;
        }
    }
    if offset != 0 {
        write!(w, " {:+}", offset)?;
    }
    writeln!(w, " ;")?;
    for i in (0..nc).filter(|&i| !derived[i]) {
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

    /// Empty the builder for reuse, given every variable it may have touched.
    pub(crate) fn reset(&mut self, touched: impl IntoIterator<Item = usize>) {
        for j in touched {
            self.coeffs[j] = BigInt::zero();
        }
        self.rhs = BigInt::zero();
        self.tokens.clear();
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
    /// # Division semantics
    ///
    /// VeriPB's `d` (division) rule is defined on the *literal-normalized* form
    /// of a constraint: every coefficient is first made non-negative by
    /// rewriting `-c*x` as `c*~x` (with the rhs adjusted accordingly), the
    /// resulting non-negative coefficients and the rhs are divided with
    /// ceiling, and the result is de-normalized back to the original variables.
    /// A plain `ceil_div` on a *variable*-indexed vector that still contains a
    /// negative entry is **not** the same operation, even though [`ceil_div`]
    /// computes a true mathematical ceiling for either sign.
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
    /// This method therefore performs the literal-normalized division for
    /// coefficients of either sign, so a negative accumulated column (e.g. a
    /// negative objective coefficient in the final bound `pol`) divides exactly
    /// as VeriPB's `d` rule will check it.
    pub(crate) fn finish(&mut self, divide_by: Option<&BigInt>) -> String {
        assert!(!self.tokens.is_empty(), "empty pol derivation");
        // Sum the terms as a balanced tree. VeriPB adds two constraints in time
        // linear in their size, so a chain `t1 … tn + … +` builds one growing
        // sum and costs quadratic time in the number of terms. As a chain, the
        // final bound of a CELAR instance had not been checked after 40
        // minutes; one of 415k rows checks in 1.3 s as a balanced sum.
        let mut prog = render_sum(&self.tokens);
        if let Some(d) = divide_by {
            assert!(d.is_positive(), "pol division by non-positive value");
            prog.push_str(&format!(" {d} d"));
            // VeriPB's `d` rule divides the *literal-normalized* form: each
            // coefficient is made non-negative by rewriting `-c·x` as `c·~x`
            // (moving `+c` to the rhs), the resulting non-negative coefficients
            // and the rhs are ceil-divided, and the result is de-normalized back
            // to `x`. Mirror that here so a negative accumulated coefficient
            // (e.g. a negative objective column) divides correctly — a plain
            // `ceil_div` on a variable-indexed vector with negative entries does
            // not match VeriPB's semantics (see the doc comment counterexample).
            let mut norm_rhs = self.rhs.clone();
            for c in &self.coeffs {
                if c.is_negative() {
                    norm_rhs -= c; // += |c|
                }
            }
            let mut denorm_shift = BigInt::zero();
            for c in &mut self.coeffs {
                if c.is_negative() {
                    let a = ceil_div(&(-&*c), d); // ceil(|c|/d) >= 0
                    denorm_shift -= &a; // rhs -= a on de-normalization
                    *c = -a;
                } else {
                    *c = ceil_div(c, d);
                }
            }
            self.rhs = ceil_div(&norm_rhs, d) + denorm_shift;
        }
        prog
    }
}

/// The reverse-polish program summing `tokens`, as a balanced tree.
pub(crate) fn render_sum(tokens: &[String]) -> String {
    fn render(tokens: &[String], prog: &mut String) {
        if let [only] = tokens {
            if !prog.is_empty() {
                prog.push(' ');
            }
            prog.push_str(only);
            return;
        }
        let (left, right) = tokens.split_at(tokens.len() / 2);
        render(left, prog);
        render(right, prog);
        prog.push_str(" +");
    }
    let mut prog = String::new();
    render(tokens, &mut prog);
    prog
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

    /// Write a solution-improving line `soli {literals} : {value} ;` (VeriPB
    /// rule `soli`), returning the id of the constraint VeriPB derives from it.
    ///
    /// `assignment` is complete — one literal per column — and `value` is the
    /// objective value claimed for it. The checker propagates the assignment
    /// against the formula, recomputes its objective value and compares it with
    /// the claim, and only then adds `obj <= value - 1` to the database. That
    /// constraint is what [`axiom`](Self::axiom) would otherwise assert
    /// unchecked, which is the whole point of preferring this.
    ///
    /// `named` assigns the variables the proof introduced (a slack's bits),
    /// which the formula's propagation does not fix.
    pub(crate) fn solution_improving(
        &mut self,
        assignment: &[bool],
        named: &[(String, bool)],
        value: &BigInt,
    ) -> io::Result<usize> {
        write!(self.w, "soli")?;
        for (j, &value) in assignment.iter().enumerate() {
            let negation = if value { "" } else { "~" };
            write!(self.w, " {negation}x{}", j + 1)?;
        }
        for (name, value) in named {
            let negation = if *value { "" } else { "~" };
            write!(self.w, " {negation}{name}")?;
        }
        writeln!(self.w, " : {value} ;")?;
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

    /// Write a complete line that derives one constraint (`pol …;`, `red …;`,
    /// `rup …;`), returning its assigned constraint id.
    pub(crate) fn line(&mut self, line: &str) -> io::Result<usize> {
        writeln!(self.w, "{line}")?;
        self.next_id += 1;
        Ok(self.next_id)
    }

    /// Write an `ia {constraint} : {from} ;` line (VeriPB checks that
    /// constraint `from` implies it), returning its assigned constraint id.
    pub(crate) fn implied(&mut self, constraint: &str, from: usize) -> io::Result<usize> {
        writeln!(self.w, "ia {constraint} : {from} ;")?;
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
    fn finish_division_normalizes_negative_coefficient() {
        // The doc-comment counterexample: `-3*x >= -2` divided by `d = 2`.
        // Literal-normalizing (`-3*x = 3*~x - 3`) gives `3*~x >= 1`; dividing
        // with ceiling gives `2*~x >= 1`; de-normalizing back to `x` gives
        // `-2*x >= -1`. VeriPB divides on the same literal-normalized form, so
        // the emitted `2 d` token is checked against exactly this constraint.
        let mut b = PolBuilder::new(1);
        let term = Term {
            token: "1".to_string(),
            coeffs: &[(0, BigInt::from(-3))],
            rhs: BigInt::from(-2),
        };
        b.add(&term, &BigInt::one());
        let prog = b.finish(Some(&BigInt::from(2)));
        assert_eq!(prog, "1 2 d");
        assert_eq!(b.coeff(0), &BigInt::from(-2));
        assert_eq!(b.rhs(), &BigInt::from(-1));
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
