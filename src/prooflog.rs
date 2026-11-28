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
//! complement axiom for a negative `obj_k`, so VeriPB checks the bound
//! directly on the original objective.

use std::io::{self, Write};

use crate::model::ConstraintId;
use crate::rational::Rational;
use crate::sparse::ConstraintMatrix;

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

/// A `pol` linear combination `Σ q_t·T_t` with exact non-negative rational
/// multipliers `q_t`, written so that no number in the proof is wider than 64
/// bits.
///
/// A cutting-planes multiplier is an integer, so the sum is scaled by
/// `D = lcm(den q_t)`. `D` and the products `D·q_t` can be far wider than the
/// solver's own numbers (the lcm of many 64-bit denominators), but the checker
/// multiplies for us: a multiplier written as `T p * f1 * f2 *` is the product
/// of 64-bit factors, never formed here. Terms are grouped by denominator; each
/// group is summed with its numerators and multiplied once by `D/den`, factored
/// over a pairwise coprime basis of the denominators (for the dyadic backend
/// the basis is a single power of two, so a group is an exponent class). A
/// division by `D` is written the same way, as a chain of `d` steps, since
/// `⌈⌈x/a⌉/b⌉ = ⌈x/ab⌉`.
///
/// Nothing here tracks the resulting constraint: the checker computes it.
#[derive(Default)]
pub(crate) struct ScaledSum {
    terms: Vec<(Rational, String)>,
}

impl ScaledSum {
    /// Add `q >= 0` copies of the constraint or literal axiom named `token`.
    pub(crate) fn add(&mut self, token: String, q: Rational) {
        debug_assert!(*q.numer() >= 0, "pol multipliers must be non-negative");
        if *q.numer() != 0 {
            self.terms.push((q, token));
        }
    }

    /// Whether no terms have been added (an empty derivation).
    pub(crate) fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// The reverse-polish program `D·Σ q_t·T_t`, followed, when `divide`, by
    /// the division by `D` (VeriPB's ceiling division on the literal-normalized
    /// form). Sums are balanced trees (see [`render_sum`]).
    pub(crate) fn render(&mut self, divide: bool) -> String {
        assert!(!self.terms.is_empty(), "empty pol derivation");
        // Stable: within a group, terms keep the order they were added in.
        self.terms.sort_by_key(|(q, _)| *q.denom());
        let mut basis: Vec<u64> = Vec::new();
        let mut last = 0;
        for (q, _) in &self.terms {
            if *q.denom() != last {
                last = *q.denom();
                coprime_insert(&mut basis, last as u64);
            }
        }
        basis.sort_unstable();
        // Exponent of each basis element in each group's denominator, and the
        // largest (the exponent in `D`).
        let mut groups: Vec<(usize, usize, Vec<u32>)> = Vec::new();
        let mut start = 0;
        while start < self.terms.len() {
            let den = *self.terms[start].0.denom();
            let end = start
                + self.terms[start..]
                    .iter()
                    .take_while(|(q, _)| *q.denom() == den)
                    .count();
            let mut rest = den as u64;
            let exps = basis
                .iter()
                .map(|&b| {
                    let mut e = 0;
                    while rest.is_multiple_of(b) {
                        rest /= b;
                        e += 1;
                    }
                    e
                })
                .collect();
            debug_assert_eq!(rest, 1, "denominator outside the coprime basis");
            groups.push((start, end, exps));
            start = end;
        }
        let top: Vec<u32> = (0..basis.len())
            .map(|j| groups.iter().map(|g| g.2[j]).max().unwrap_or(0))
            .collect();
        let rendered: Vec<String> = groups
            .iter()
            .map(|(start, end, exps)| {
                let tokens: Vec<String> = self.terms[*start..*end]
                    .iter()
                    .map(|(q, token)| match *q.numer() {
                        1 => token.clone(),
                        p => format!("{token} {p} *"),
                    })
                    .collect();
                let mut prog = render_sum(&tokens);
                let shift = basis
                    .iter()
                    .zip(&top)
                    .zip(exps)
                    .map(|((&b, &t), &e)| (b, t - e));
                for f in pack_factors(shift) {
                    prog.push_str(&format!(" {f} *"));
                }
                prog
            })
            .collect();
        let mut prog = render_sum(&rendered);
        if divide {
            for f in pack_factors(basis.iter().copied().zip(top.iter().copied())) {
                prog.push_str(&format!(" {f} d"));
            }
        }
        prog
    }
}

/// Insert `n` into a pairwise coprime `basis` so that every number inserted so
/// far is a product of powers of its elements. A shared factor `g` of `n` and
/// an element `b` splits them into `b/g`, `g` and `n/g`; the product of the
/// pieces still to place falls by `g` each time, so this terminates.
fn coprime_insert(basis: &mut Vec<u64>, n: u64) {
    let mut pending = vec![n];
    while let Some(x) = pending.pop() {
        if x == 1 {
            continue;
        }
        match basis.iter().position(|&b| gcd(b, x) > 1) {
            None => basis.push(x),
            Some(i) => {
                let b = basis.swap_remove(i);
                let g = gcd(b, x);
                pending.extend([b / g, g, x / g]);
            }
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// `Π b^e` over `(b, e)`, as factors that each fit in an `i64`: each basis
/// element is a divisor of a 64-bit denominator, and consecutive ones are
/// multiplied together while the product fits.
fn pack_factors(powers: impl Iterator<Item = (u64, u32)>) -> Vec<u64> {
    let mut factors = Vec::new();
    let mut current: u64 = 1;
    for (b, e) in powers {
        for _ in 0..e {
            match current.checked_mul(b).filter(|&p| p <= i64::MAX as u64) {
                Some(p) => current = p,
                None => {
                    factors.push(current);
                    current = b;
                }
            }
        }
    }
    if current > 1 {
        factors.push(current);
    }
    factors
}

/// The reverse-polish program summing `tokens`, as a balanced tree.
///
/// VeriPB adds two constraints in time linear in their size, so a chain
/// `t1 … tn + … +` builds one growing sum and costs quadratic time in the
/// number of terms. As a chain, the final bound of a CELAR instance had not
/// been checked after 40 minutes; one of 415k rows checks in 1.3 s as a
/// balanced sum.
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
        value: i64,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rational::rat;

    #[test]
    fn coprime_basis_factors_every_input() {
        let mut basis = Vec::new();
        for n in [12u64, 18, 35, 1 << 40, 1 << 20] {
            coprime_insert(&mut basis, n);
        }
        for (i, &a) in basis.iter().enumerate() {
            for &b in &basis[i + 1..] {
                assert_eq!(gcd(a, b), 1, "{basis:?} not pairwise coprime");
            }
        }
        for n in [12u64, 18, 35, 1 << 40, 1 << 20] {
            let mut rest = n;
            for &b in &basis {
                while rest.is_multiple_of(b) {
                    rest /= b;
                }
            }
            assert_eq!(rest, 1, "{n} not a product over {basis:?}");
        }
    }

    #[test]
    fn packed_factors_fit_and_multiply_out() {
        let factors = pack_factors([(2u64, 70), (3, 2)].into_iter());
        assert!(factors.iter().all(|&f| f <= i64::MAX as u64));
        let product = factors.iter().fold(1u128, |p, &f| p * u128::from(f));
        assert_eq!(product, (1u128 << 70) * 9);
    }

    /// `1/2·T1 + 1/3·T2 + T3` scales by `D = 6`: `3·T1 + 2·T2 + 6·T3`, each
    /// group multiplied once by `D/den`, then divided by 6.
    #[test]
    fn scaled_sum_groups_by_denominator() {
        let mut sum = ScaledSum::default();
        sum.add("1".into(), rat(1, 2));
        sum.add("2".into(), rat(1, 3));
        sum.add("3".into(), rat(1, 1));
        sum.add("4".into(), rat(0, 1));
        assert_eq!(sum.render(true), "3 6 * 1 3 * 2 2 * + + 6 d");
    }

    /// A single integer term renders as itself, with no scaling or division.
    #[test]
    fn scaled_sum_integer_terms() {
        let mut sum = ScaledSum::default();
        sum.add("7".into(), rat(5, 1));
        assert_eq!(sum.render(true), "7 5 *");
    }
}
