//! Integer conflict analysis: a cutting plane from a conflict that has no LP
//! counterpart (docs/ALGORITHM.md §9.5).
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
//! Bound propagations on rows of the model, propagations a family explains,
//! and slack bounds are resolved. Virtual seeds, the root closure and every
//! other reason stay in the derived constraint as literals, so it follows from
//! the rows alone.
//!
//! The slack `s = a·x − b` of an inequality row is an integer variable in
//! `[0, U]`, `U = Σ max(a, 0) − b`. A `≤` side is a bound on it: the
//! allowance inside a theta level (the row exceeds its right-hand side by at
//! most `u` only because more would cost theta) or an upper bound on the trail;
//! a `≥` side that read a raised lower bound reads `s ≥ l`. Such a reason
//! enters with its slack, `s − a·x ≥ −b` or `a·x − s ≥ b`, and so does a
//! learned row's slack form (see [`crate::slack_rows`]). The resolvent carries
//! the slacks as variables under every rule: a slack term the pivot's
//! coefficient does not divide is weakened with `U` or rounded up by the
//! division, and saturation reads `U − s` for a negative slack coefficient. At
//! the end the resolvent is divided by the gcd of its coefficients, its slack
//! form kept for propagation, and each slack substituted out; the row is then
//! saturated and divided again.
//!
//! With certificate collection on, each learned row carries its derivation
//! ([`Derivation`]) for the proof log. VeriPB has 0/1 variables only, so the
//! proof writes each slack in binary over fresh variables, introduced by the
//! two sides of its definition (`red`, [`SlackDefinition`]), which are learned
//! constraints of their own. Every resolved reason becomes one cutting-planes
//! step: the reason with its weakened terms cancelled by literal axioms (for a
//! slack, axioms on its bits), divided by the pivot's coefficient. VeriPB
//! rounds each bit's coefficient on its own, to at most the slack's rounded
//! coefficient times the bit's weight; literal axioms on the bits raise each to
//! exactly that, so the proof derives the constraint the analysis holds.
//!
//! The analysis runs in one of two modes ([`CutMode`]). In the restart mode it
//! resolves the whole conflict, learns the result as a row and stops the solve
//! so that the next one prices it. In the modes inside the analysis it follows
//! RoundingSat's conflict analysis step by step: each reason is saturated,
//! weakened on its non-divisible terms that are not falsified (partially, by
//! the remainder), divided by the pivot's coefficient and saturated again; the
//! resolvent is saturated after each addition. Every resolvent is recorded as a
//! learned constraint for the proof by its derivation alone, citing the one
//! before it; only the last enters the model and is stated, and the analysis's
//! direction starts from it.

use crate::conflict::ReasonRows;
use crate::model::{ConstraintId, VarId};
use crate::propagation::{ConflictKind, NO_LE_SIDE};
use crate::propagator::{ImplicitZeros, Propagators};
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::slack_literals::{DefiningRow, SlackLiterals, defining_rows};
use crate::slack_rows::{SlackForm, SlackFormRef};
use crate::sparse::{ConstraintMatrix, VariableIndex};
use crate::stamp::StampSet;
use crate::ticks::TickCounter;
use crate::ticks::costs::{
    CUT_ALPHA, CUT_MINIMIZE_REASONS_ALPHA, CUT_MINIMIZE_ROWS_ALPHA, CUT_SATURATE_ALPHA,
    CUT_TRAIL_ALPHA,
};
use crate::trail::{Entry, NO_SLACK_BOUND, PropagationKind, Reason, Trail};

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

/// Rows a run learns by integer analysis without raising the bound, after
/// which it learns none until the bound rises. A perturbation that moves the
/// dual solution starts the count again from the bound it leaves, since it
/// can lower the bound. Without it a run can go on
/// until the budget: the analysis learns, conflict after conflict, the
/// previous row plus one fixed row, new each time and never stronger, the
/// shape the restart mode had across runs
/// ([`RESTART_STALL_ROUNDS`](crate::solver::RESTART_STALL_ROUNDS)). In 200000
/// generated models (`slack_literals_across_solves`, with and without
/// `--slack-literals`), one gained after 95 rows learned without a gain,
/// none after more.
///
/// With `--slack-literals` no run is known to reach it, and debug builds
/// assert that none does. Without them the progression is not understood
/// (docs/OPEN_THREADS.md, "Endless learning in `--cut-mode always` on table
/// models"), and the guard stays.
pub const LEARN_STALL_ROWS: u32 = 200;

/// When integer conflict analysis runs (docs/ALGORITHM.md §9.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CutMode {
    /// Never.
    #[default]
    Off,
    /// After a conflict with no LP direction, learn a row from it and stop the
    /// solve; the solve is repeated with the row added, until
    /// [`RESTART_STALL_ROUNDS`](crate::solver::RESTART_STALL_ROUNDS) repeats
    /// in a row leave the bound where it was.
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

    /// Whether a conflict is analysed by cutting planes before the LP
    /// analysis. `integer_level` says whether the current theta level has
    /// already fallen back to cutting planes (it matters to `Level` only).
    pub fn integer_first(self, integer_level: bool) -> bool {
        self == Self::Always || (self == Self::Level && integer_level)
    }

    /// Whether a fallback to cutting planes keeps cutting planes first for
    /// the rest of the theta level.
    pub fn fallback_holds_for_level(self) -> bool {
        self == Self::Level
    }

    /// Whether a conflict with no LP direction ends the solve with a learned
    /// row, for the caller to solve again.
    pub fn learns_and_stops(self) -> bool {
        self == Self::Restart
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

/// When integer conflict analysis minimizes a resolvent that is a clause
/// (`--cut-minimize`, §9.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClauseMinimization {
    #[default]
    Off,
    /// The last resolvent, once the walk ends.
    Final,
    /// Every resolvent, after each resolution step.
    Step,
    /// Every resolvent, after each resolution step, along recorded reasons
    /// only: without the pass through the rows of the literals at the degree.
    StepReasons,
}

impl ClauseMinimization {
    /// Whether every resolvent is minimized, after each resolution step.
    pub fn each_step(self) -> bool {
        matches!(self, Self::Step | Self::StepReasons)
    }
}

impl std::str::FromStr for ClauseMinimization {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(Self::Off),
            "final" => Ok(Self::Final),
            "step" => Ok(Self::Step),
            "step-reasons" => Ok(Self::StepReasons),
            _ => Err(format!(
                "unknown clause minimization '{s}' (off, final, step, step-reasons)"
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

/// Names the bits of a slack in the proof. VeriPB has 0/1 variables only, so a
/// slack `0 ≤ s ≤ U` is written in binary over fresh variables, introduced by
/// the definition of its `≥` side ([`SlackDefinition`]) and named after that
/// constraint.
pub trait BitName {
    /// The name of bit `k` of the slack the constraint `self` defines.
    fn bit_name(&self, k: usize) -> String;
}

impl BitName for CutRow {
    fn bit_name(&self, k: usize) -> String {
        match self {
            CutRow::Learned(i) => format!("s{i}b{k}"),
            CutRow::Row(c) => format!("r{}b{k}", c.0),
        }
    }
}

impl BitName for RowRef {
    fn bit_name(&self, k: usize) -> String {
        match self {
            RowRef::Constraint(c) => format!("s{}b{k}", c.0),
            RowRef::DecompositionChain { constraint, index } => {
                format!("s{}c{index}b{k}", constraint.0)
            }
        }
    }
}

/// The weights of the bits of a slack with upper bound `bound`: `1, 2, …,
/// 2^(m−2)` and, for the top bit, `bound − (2^(m−1) − 1)`, so that all bits set
/// is `bound` and every value between 0 and `bound` is a sum of weights.
pub fn slack_bit_weights(bound: i64) -> Vec<i128> {
    let u = i128::from(bound.max(0));
    let m = (128 - u.leading_zeros()) as usize;
    let mut weights: Vec<i128> = (0..m).map(|k| 1i128 << k).collect();
    if let Some(top) = weights.last_mut() {
        *top = u - ((1i128 << (m - 1)) - 1);
    }
    weights
}

/// A slack in a derivation: the bits introduced by the definition `bits`,
/// and the slack's upper bound `bound`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlackRef<R = RowRef> {
    pub bits: R,
    pub bound: i64,
}

/// `amount` times `s ≥ 0`, or `U − s ≥ 0` when `complement`: weakening a
/// slack term on `U − s` (on `s`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlackAxiom<R = RowRef> {
    pub slack: SlackRef<R>,
    pub complement: bool,
    pub amount: i64,
}

/// A slack term across a division or a saturation: `before` times `s` (or
/// `U − s` when `complement`) became `after` times it. The proof writes the
/// slack in binary, and VeriPB rounds each bit's coefficient on its own, to at
/// most `after` times the bit's weight; literal axioms raise each to that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlackRounding<R = RowRef> {
    pub slack: SlackRef<R>,
    pub complement: bool,
    pub before: i64,
    pub after: i64,
}

/// The slack terms of a constraint that was saturated at `degree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saturation<R = RowRef> {
    pub degree: i64,
    pub slacks: Vec<SlackRounding<R>>,
}

impl<R> Default for Saturation<R> {
    fn default() -> Self {
        Self {
            degree: 0,
            slacks: Vec::new(),
        }
    }
}

/// How a row that defines a column added during a run is derived: by
/// redundance with the witness `var = value`, under which the row holds,
/// given the rows that defined `var` before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Introduction {
    pub var: VarId,
    pub value: bool,
}

impl Introduction {
    /// The line that introduces the row `Σ terms ≥ rhs`; it states the row.
    pub fn veripb_line(&self, terms: &[(VarId, i64)], rhs: i64) -> String {
        format!(
            "red {} : x{} -> {} ;",
            veripb_row(terms, rhs),
            self.var.0 + 1,
            u8::from(self.value)
        )
    }
}

/// One side of the definition of the slack `s = a·x − b` of row `row`
/// (`terms`, `rhs`), in binary: `a·x − s ≥ b`, or `s − a·x ≥ −b` when
/// `le_side`. The `≥` side introduces the bits, and `slack.bits` is it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlackDefinition<R = RowRef> {
    pub row: R,
    pub terms: Vec<(VarId, i64)>,
    pub rhs: i64,
    pub le_side: bool,
    pub slack: SlackRef<R>,
}

/// One resolved reason of a derivation: `(base · row + Σ times · extra + Σ
/// amount · literal + Σ amount · slack bound) / pivot`, where `row` is the cited
/// row's `≥` side, or its `≤` side (an equality's) when `le_side`, and so is
/// each row of `extra`, with its own side. With
/// `saturate_row` the rows are saturated before the axioms are added, and with
/// `saturate` the quotient is saturated. The slack records say how each
/// saturation and the division treated the slack terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivationStep<R = RowRef> {
    pub row: R,
    pub le_side: bool,
    pub base: i64,
    /// Rows added to `row`, with their sides and multipliers.
    pub extra: Vec<(R, bool, i64)>,
    pub saturate_row: bool,
    pub row_saturation: Saturation<R>,
    /// Literal axioms `x ≥ 0` (`true`) or `~x ≥ 0` (`false`), with multipliers.
    pub axioms: Vec<(VarId, bool, i64)>,
    pub slack_axioms: Vec<SlackAxiom<R>>,
    pub pivot: i64,
    pub division: Vec<SlackRounding<R>>,
    pub saturate: bool,
    pub saturation: Saturation<R>,
    /// How many times the step enters the learned row.
    pub times: i64,
}

impl<R> DerivationStep<R> {
    /// The step `row` alone, once, before anything is added to it.
    pub fn of_row(row: R, le_side: bool, times: i64) -> Self {
        DerivationStep {
            row,
            le_side,
            base: 1,
            extra: Vec::new(),
            saturate_row: false,
            row_saturation: Saturation::default(),
            axioms: Vec::new(),
            slack_axioms: Vec::new(),
            pivot: 1,
            division: Vec::new(),
            saturate: false,
            saturation: Saturation::default(),
            times,
        }
    }
}

/// How a learned constraint follows from earlier rows by cutting planes: the
/// conflicting row's violated side, if any, plus `conflict_extra` (saturated first when
/// `saturate_conflict`), plus each step `times` times, saturated when
/// `saturate`, divided by `divisor`, plus the rows of `substitution`, which
/// substitute out each slack, then saturated when `row_saturate` and divided
/// by `row_divisor`. Or, when `definition` is set, one side of a
/// slack's definition, which the proof introduces rather than derives, and
/// when `introduction` is set, a row defining a column added during a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derivation<R = RowRef> {
    /// The cited row, and whether its `≤` side (an equality's).
    pub conflict: Option<(R, bool)>,
    pub conflict_extra: Vec<(R, i64)>,
    pub saturate_conflict: bool,
    pub conflict_saturation: Saturation<R>,
    pub steps: Vec<DerivationStep<R>>,
    pub saturate: bool,
    pub saturation: Saturation<R>,
    pub divisor: i64,
    pub substitution: Vec<(R, i64)>,
    pub row_saturate: bool,
    pub row_divisor: i64,
    pub definition: Option<SlackDefinition<R>>,
    pub introduction: Option<Introduction>,
}

impl<R> Default for Derivation<R> {
    fn default() -> Self {
        Derivation {
            conflict: None,
            conflict_extra: Vec::new(),
            saturate_conflict: false,
            conflict_saturation: Saturation::default(),
            steps: Vec::new(),
            saturate: false,
            saturation: Saturation::default(),
            divisor: 1,
            substitution: Vec::new(),
            row_saturate: false,
            row_divisor: 1,
            definition: None,
            introduction: None,
        }
    }
}

/// `x{j+1}`, or `~x{j+1}` when `negated`.
fn literal(j: VarId, negated: bool) -> String {
    let negation = if negated { "~" } else { "" };
    format!("{negation}x{}", j.0 + 1)
}

/// `token`, times `times` when that is not 1.
fn scaled(token: String, times: impl Into<i128>) -> String {
    let times = times.into();
    if times == 1 {
        token
    } else {
        format!("{token} {times} *")
    }
}

/// A reverse-Polish sum built term by term.
struct Rpn(String);

impl Rpn {
    fn new() -> Self {
        Rpn(String::new())
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Add `term` to the sum.
    fn add(&mut self, term: &str) {
        if self.0.is_empty() {
            self.0.push_str(term);
        } else {
            self.0.push(' ');
            self.0.push_str(term);
            self.0.push_str(" +");
        }
    }

    /// Apply a postfix operator (`s`, `2 d`) to the sum.
    fn apply(&mut self, op: &str) {
        self.0.push(' ');
        self.0.push_str(op);
    }
}

/// Add each of `rows`, cited by `row_id` (its `≥` side), times its multiplier.
fn add_rows<R: Copy, D: std::fmt::Display>(
    rpn: &mut Rpn,
    rows: &[(R, i64)],
    row_id: &mut impl FnMut(R, bool) -> Option<D>,
) -> Option<()> {
    for &(r, times) in rows {
        rpn.add(&scaled(row_id(r, false)?.to_string(), times));
    }
    Some(())
}

/// How VeriPB rounded a slack's bit coefficients.
#[derive(Clone, Copy)]
enum Round {
    Divide(i128),
    Saturate(i128),
}

impl<R: Copy + BitName> SlackRef<R> {
    /// Add `coeff · w_k` of each bit `k`, complemented when `complement`.
    fn add_bits(&self, rpn: &mut Rpn, complement: bool, coeff: impl Fn(i128) -> i128) {
        for (k, w) in slack_bit_weights(self.bound).into_iter().enumerate() {
            let amount = coeff(w);
            if amount > 0 {
                let name = self.bits.bit_name(k);
                let bit = if complement { format!("~{name}") } else { name };
                rpn.add(&scaled(bit, amount));
            }
        }
    }
}

impl<R: Copy + BitName> SlackRounding<R> {
    /// Raise each bit's coefficient from what VeriPB's `round` left to
    /// `after` times its weight.
    fn raise(&self, rpn: &mut Rpn, round: Round) {
        let (before, after) = (i128::from(self.before), i128::from(self.after));
        self.slack.add_bits(rpn, self.complement, |w| {
            let left = match round {
                Round::Divide(p) => -((-(before * w)).div_euclid(p)),
                Round::Saturate(degree) => (before * w).min(degree),
            };
            debug_assert!(after * w >= left, "VeriPB rounds a bit above the analysis");
            after * w - left
        });
    }
}

impl<R: Copy + BitName> Saturation<R> {
    /// `s`, and the raise of each slack's bits.
    fn apply(&self, rpn: &mut Rpn) {
        rpn.apply("s");
        for slack in &self.slacks {
            slack.raise(rpn, Round::Saturate(i128::from(self.degree)));
        }
    }
}

impl<R: Copy + BitName> SlackDefinition<R> {
    /// The VeriPB lines that introduce this side. The bits are defined from
    /// the top: `y_k` is set when `s − Σ_{i>k} w_i y_i ≥ w_k`. With `r_k = s −
    /// Σ_{i≥k} w_i y_i`, the line for `0 ≤ r_k` is introduced by redundance
    /// with `y_k = 0` (which leaves `0 ≤ r_{k+1}`), and the line for `r_k ≤
    /// 2^k − 1` with `y_k = 1` (which leaves `r_{k+1} ≤ 2^(k+1) − 1`); the
    /// first is the row itself at the top. `0 ≤ r_0` is the `≥` side and
    /// `r_0 ≤ 0` the `≤` side: the `≥` side's lines run down to it, and the `≤`
    /// side is the one line after them.
    fn veripb_lines(&self) -> Vec<String> {
        let weights = slack_bit_weights(self.slack.bound);
        let side = |negate: bool, through: usize| {
            let sign = if negate { -1 } else { 1 };
            let mut row = String::new();
            for &(j, a) in &self.terms {
                row.push_str(&format!("{:+} x{} ", sign * a, j.0 + 1));
            }
            for (k, w) in weights.iter().enumerate().skip(through) {
                row.push_str(&format!(
                    "{:+} {} ",
                    -i128::from(sign) * w,
                    self.slack.bits.bit_name(k)
                ));
            }
            row
        };
        let rhs = i128::from(self.rhs);
        if weights.is_empty() {
            // `s = 0`: the row, and `a·x ≤ b`, which every point satisfies.
            let negate = self.le_side;
            let rhs = if negate { -rhs } else { rhs };
            return vec![format!("rup {}>= {rhs} ;", side(negate, 0))];
        }
        let low = |k: usize| {
            format!(
                "red {}>= {rhs} : {} -> 0 ;",
                side(false, k),
                self.slack.bits.bit_name(k)
            )
        };
        let high = |k: usize| {
            format!(
                "red {}>= {} : {} -> 1 ;",
                side(true, k),
                -rhs - ((1i128 << k) - 1),
                self.slack.bits.bit_name(k)
            )
        };
        if self.le_side {
            return vec![high(0)];
        }
        let mut lines = Vec::with_capacity(2 * weights.len());
        for k in (0..weights.len()).rev() {
            lines.push(low(k));
            if k > 0 {
                lines.push(high(k));
            }
        }
        lines
    }
}

impl<R: Copy> Derivation<R> {
    /// The derivation of a row that defines a column added during a run.
    pub fn of_introduction(introduction: Introduction) -> Self {
        Derivation {
            introduction: Some(introduction),
            ..Derivation::default()
        }
    }

    /// The derivation of one side of a slack's definition.
    pub fn of_definition(definition: SlackDefinition<R>) -> Self {
        Derivation {
            definition: Some(definition),
            ..Derivation::default()
        }
    }

    /// The same derivation with every cited row mapped by `f`.
    pub fn map_rows<S>(&self, mut f: impl FnMut(R) -> S) -> Derivation<S> {
        let f = &mut f;
        Derivation {
            conflict: self.conflict.map(|(r, le)| (f(r), le)),
            conflict_extra: map_list(&self.conflict_extra, f),
            saturate_conflict: self.saturate_conflict,
            conflict_saturation: map_saturation(&self.conflict_saturation, f),
            steps: self
                .steps
                .iter()
                .map(|s| DerivationStep {
                    row: f(s.row),
                    le_side: s.le_side,
                    base: s.base,
                    extra: s.extra.iter().map(|&(r, le, t)| (f(r), le, t)).collect(),
                    saturate_row: s.saturate_row,
                    row_saturation: map_saturation(&s.row_saturation, f),
                    axioms: s.axioms.clone(),
                    slack_axioms: s
                        .slack_axioms
                        .iter()
                        .map(|a| SlackAxiom {
                            slack: map_slack(&a.slack, f),
                            complement: a.complement,
                            amount: a.amount,
                        })
                        .collect(),
                    pivot: s.pivot,
                    division: map_roundings(&s.division, f),
                    saturate: s.saturate,
                    saturation: map_saturation(&s.saturation, f),
                    times: s.times,
                })
                .collect(),
            saturate: self.saturate,
            saturation: map_saturation(&self.saturation, f),
            divisor: self.divisor,
            substitution: map_list(&self.substitution, f),
            row_saturate: self.row_saturate,
            row_divisor: self.row_divisor,
            definition: self.definition.as_ref().map(|d| SlackDefinition {
                row: f(d.row),
                terms: d.terms.clone(),
                rhs: d.rhs,
                le_side: d.le_side,
                slack: map_slack(&d.slack, f),
            }),
            introduction: self.introduction,
        }
    }
}

fn map_slack<R: Copy, S>(s: &SlackRef<R>, f: &mut impl FnMut(R) -> S) -> SlackRef<S> {
    SlackRef {
        bits: f(s.bits),
        bound: s.bound,
    }
}

fn map_roundings<R: Copy, S>(
    r: &[SlackRounding<R>],
    f: &mut impl FnMut(R) -> S,
) -> Vec<SlackRounding<S>> {
    r.iter()
        .map(|r| SlackRounding {
            slack: map_slack(&r.slack, f),
            complement: r.complement,
            before: r.before,
            after: r.after,
        })
        .collect()
}

fn map_saturation<R: Copy, S>(s: &Saturation<R>, f: &mut impl FnMut(R) -> S) -> Saturation<S> {
    Saturation {
        degree: s.degree,
        slacks: map_roundings(&s.slacks, f),
    }
}

fn map_list<R: Copy, S>(rows: &[(R, i64)], f: &mut impl FnMut(R) -> S) -> Vec<(S, i64)> {
    rows.iter().map(|&(r, t)| (f(r), t)).collect()
}

impl<R> Derivation<R> {
    /// Whether the derivation is more than a combination of rows and literal
    /// axioms, so that only [`Derivation::veripb_lines`] describes it: it reads
    /// a slack (defines one, or cites, rounds or substitutes out a slack term,
    /// in the binary encoding), or introduces a column by redundance.
    pub fn has_slacks(&self) -> bool {
        self.definition.is_some()
            || self.introduction.is_some()
            || !self.conflict_extra.is_empty()
            || !self.conflict_saturation.slacks.is_empty()
            || !self.saturation.slacks.is_empty()
            || !self.substitution.is_empty()
            || self.steps.iter().any(|step| {
                !step.extra.is_empty()
                    || !step.slack_axioms.is_empty()
                    || !step.division.is_empty()
                    || !step.row_saturation.slacks.is_empty()
                    || !step.saturation.slacks.is_empty()
            })
    }
}

impl<R: Copy> Derivation<R> {
    /// Call `f` for each row [`Derivation::veripb_lines`] cites by id, as often
    /// as it cites it. A slack's definition cites none: its lines introduce
    /// the slack.
    pub fn for_each_cited(&self, mut f: impl FnMut(R)) {
        if self.definition.is_some() || self.introduction.is_some() {
            return;
        }
        for step in &self.steps {
            if step.base > 0 {
                f(step.row);
            }
            step.extra.iter().for_each(|&(r, _, _)| f(r));
        }
        if let Some((r, _)) = self.conflict {
            f(r);
        }
        self.conflict_extra.iter().for_each(|&(r, _)| f(r));
        self.substitution.iter().for_each(|&(r, _)| f(r));
    }
}

impl<R: Copy + BitName> Derivation<R> {
    /// The VeriPB lines that derive the constraint, the last one deriving the
    /// constraint itself: a single `pol`, or the lines that introduce a
    /// slack's definition. Each resolved reason is a subexpression of the one
    /// `pol` rather than a line of its own, so the checker stores one
    /// constraint per derivation, not one per reason as well.
    /// `row_id(row, le_side)` names a cited row's constraint in the caller's
    /// proof. `None` when `row_id` has no id for a cited row, and for a
    /// column's definition, whose line restates the row
    /// ([`Introduction::veripb_line`]); no line when the constraint is the sum
    /// of nothing, `0 ≥ 0`.
    pub fn veripb_lines<D: std::fmt::Display>(
        &self,
        mut row_id: impl FnMut(R, bool) -> Option<D>,
    ) -> Option<Vec<String>> {
        if let Some(definition) = &self.definition {
            return Some(definition.veripb_lines());
        }
        if self.introduction.is_some() {
            // Its line restates the row: see [`Introduction::veripb_line`].
            return None;
        }
        let row_id = &mut row_id;
        // Each step's expression, and its multiplier in the sum.
        let mut written: Vec<(Rpn, i64)> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let mut rpn = Rpn::new();
            if step.base > 0 {
                rpn.add(&scaled(
                    row_id(step.row, step.le_side)?.to_string(),
                    step.base,
                ));
            }
            for &(r, le, times) in &step.extra {
                rpn.add(&scaled(row_id(r, le)?.to_string(), times));
            }
            if step.saturate_row {
                step.row_saturation.apply(&mut rpn);
            }
            for &(k, positive, amount) in &step.axioms {
                rpn.add(&scaled(literal(k, !positive), amount));
            }
            for axiom in &step.slack_axioms {
                axiom
                    .slack
                    .add_bits(&mut rpn, axiom.complement, |w| i128::from(axiom.amount) * w);
            }
            if rpn.is_empty() {
                continue;
            }
            if step.pivot > 1 {
                rpn.apply(&format!("{} d", step.pivot));
                for slack in &step.division {
                    slack.raise(&mut rpn, Round::Divide(i128::from(step.pivot)));
                }
            }
            if step.saturate {
                step.saturation.apply(&mut rpn);
            }
            written.push((rpn, step.times));
        }
        let mut rpn = Rpn::new();
        if self.conflict.is_some() || !self.conflict_extra.is_empty() {
            if let Some((r, le)) = self.conflict {
                rpn.add(&row_id(r, le)?.to_string());
            }
            add_rows(&mut rpn, &self.conflict_extra, row_id)?;
            if self.saturate_conflict {
                self.conflict_saturation.apply(&mut rpn);
            }
        }
        for (step, times) in written {
            rpn.add(&scaled(step.0, times));
        }
        if rpn.is_empty() {
            return Some(Vec::new());
        }
        if self.saturate {
            self.saturation.apply(&mut rpn);
        }
        // The divisor divides every slack coefficient, so each bit's exactly.
        if self.divisor > 1 {
            rpn.apply(&format!("{} d", self.divisor));
        }
        add_rows(&mut rpn, &self.substitution, row_id)?;
        if self.row_saturate {
            rpn.apply("s");
        }
        if self.row_divisor > 1 {
            rpn.apply(&format!("{} d", self.row_divisor));
        }
        Some(vec![format!("pol {};", rpn.0)])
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
    /// the lines of [`Derivation::veripb_lines`], then, for a stated row, an
    /// `ia` line stating it, checked against the last of them (a `rup` line
    /// for a row derived from nothing, which every point satisfies). The
    /// constraint's id in the proof is that last line's. Variable `VarId(j)` is
    /// `x{j+1}`; a slack's bits are named by [`BitName`].
    pub fn veripb_lines<D: std::fmt::Display>(
        &self,
        row_id: impl FnMut(RowRef, bool) -> Option<D>,
    ) -> Option<Vec<String>> {
        if let Some(introduction) = &self.derivation.introduction {
            return Some(vec![introduction.veripb_line(self.terms, self.rhs)]);
        }
        let mut lines = self.derivation.veripb_lines(row_id)?;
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
/// write its own proof (docs/VERIPB.md, "Proof tracing").
pub trait ProofTracer {
    /// A row was learned and added to the model under `row.id`.
    fn learned(&mut self, row: &LearnedConstraint<'_>);
    /// A learned row was removed from the model; it is never cited again.
    fn deleted(&mut self, _id: ConstraintId) {}
    /// The solve added column `j`, a 0/1 variable with objective 0, before
    /// any row that mentions it. Rows learned later may contain it, and the
    /// first rows that do define it: their derivations introduce it by
    /// redundance (`red`), so a proof must not have used the name before.
    fn variable_added(&mut self, _j: VarId) {}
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
    /// The row, for one the solver adds after the solve
    /// ([`Placement::Restart`]). `None` for a row already in the solve's
    /// matrix ([`Placement::Row`]), which the solver reads there, and for a
    /// step of a later row's derivation: the analysis holds it with its
    /// slacks, never as a row over the variables.
    pub row: Option<LearnedRow>,
    pub derivation: Option<Derivation<CutRow>>,
    pub placement: Placement,
    /// For a row that defines a column added during the solve, the column
    /// and the model row whose slack it reads: the row stays while that row
    /// is unchanged.
    pub defines: Option<(VarId, ConstraintId)>,
}

/// A chain of constraints one analysis recorded, in order: slack definitions,
/// resolvents kept for the proof, and the learned row last.
pub type Chain = Vec<ChainEntry>;

/// One constraint of a [`Chain`]: the row, when it is one over the
/// variables, and its derivation when recorded.
pub type ChainEntry = (Option<LearnedRow>, Option<Derivation<CutRow>>);

/// A literal on a slack that an analysis created, for the loop to add to
/// the model with the row learned: `var = [s_e ≥ t]`, its rows (A) and (B),
/// their position in the log, and the index in the chain of (A), which (B)
/// follows.
/// The lengths and counts of [`CutBuffers`] before a reason's preparation.
struct PreparationMark {
    new_defs: usize,
    defs: usize,
    new_literals: usize,
    log_len: usize,
    literal_substitutions: u64,
    slack_expansions: u64,
    slack_reductions: u64,
    rounded: bool,
    learned_reasons: u64,
}

pub(crate) struct NewLiteral {
    pub(crate) e: ConstraintId,
    pub(crate) t: i64,
    pub(crate) var: VarId,
    pub(crate) rows: [DefiningRow; 2],
    position: usize,
    pub(crate) chain_at: usize,
}

/// A 128-bit fingerprint of a row, its terms in order and its right-hand
/// side, from two independent 64-bit hashes: the set of rows learned keeps
/// these in place of copies of the rows, which on long rows cost megabytes
/// each. Two distinct rows share one with probability about 2^-128; the
/// second would then be taken as known and not learned, which loses a row
/// but proves nothing wrong.
fn fingerprint(row: &LearnedRow) -> u128 {
    const K1: u64 = 0x9e37_79b9_7f4a_7c15;
    const K2: u64 = 0xff51_afd7_ed55_8ccd;
    // The finalizer of splitmix64.
    fn mix(mut z: u64) -> u64 {
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    let (mut a, mut b) = (row.rhs as u64, mix(row.rhs as u64 ^ K2));
    for &(j, c) in &row.terms {
        let v = u64::from(j.0);
        let c = c as u64;
        a = (a.rotate_left(5) ^ v).wrapping_mul(K1);
        a = (a.rotate_left(5) ^ c).wrapping_mul(K1);
        b = mix(b ^ v.wrapping_mul(K2) ^ c.rotate_left(32));
    }
    (u128::from(mix(a ^ row.terms.len() as u64)) << 64) | u128::from(b)
}

/// A hasher for keys that are already hashes: it keeps their low bits.
#[derive(Default)]
struct PrehashedHasher(u64);

impl std::hash::Hasher for PrehashedHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("only fingerprints are hashed")
    }
    fn write_u128(&mut self, i: u128) {
        self.0 = i as u64;
    }
}

/// The constraints a solve learned, which the solver logs once it returns, and
/// every row learned before, so that the same row is not learned twice.
#[derive(Default)]
pub struct LearnedRows {
    pub pending: Vec<PendingRow>,
    /// The solve's matrix, when it added rows to it: the model's rows, then
    /// those of the entries placed [`Placement::Row`]. The solver takes it as
    /// its own.
    pub matrix: Option<ConstraintMatrix>,
    /// The fingerprints of the rows learned ([`fingerprint`]).
    seen: std::collections::HashSet<u128, std::hash::BuildHasherDefault<PrehashedHasher>>,
    /// Whether to record each row's derivation for the proof log.
    pub record: bool,
    /// The position in the solver's log of the first pending constraint.
    pub first_index: usize,
    /// The position in the solver's log of the definition of each slack the
    /// proof has defined (its `≥` side; the `≤` side follows it).
    pub(crate) slack_defs: std::collections::HashMap<ConstraintId, usize>,
    /// The columns the solve added, in order, each with the number of
    /// pending constraints before it: a constraint that mentions it comes
    /// after it.
    pub columns: Vec<(usize, VarId)>,
    /// The literals on slacks the solves added (`--slack-literals`), kept
    /// across solves with their defining rows; [`Self::forget`] keeps them.
    pub(crate) literals: crate::slack_literals::SlackLiterals,
}

impl LearnedRows {
    /// Forget every row learned, so that it may be learned again.
    pub fn forget(&mut self) {
        self.pending.clear();
        self.seen.clear();
        self.slack_defs.clear();
        self.columns.clear();
    }

    /// Record column `j`, added to the model during the solve.
    pub fn add_column(&mut self, j: VarId) {
        self.columns.push((self.pending.len(), j));
    }

    /// Record `row`, added to the model as row `c` during the solve, which
    /// defines a column from the slack of model row `slack_of`: the proof
    /// introduces it by redundance.
    pub fn add_introduced(
        &mut self,
        row: LearnedRow,
        introduction: Introduction,
        slack_of: ConstraintId,
        c: ConstraintId,
    ) {
        let defines = Some((introduction.var, slack_of));
        let derivation = self
            .record
            .then(|| Derivation::of_introduction(introduction));
        self.seen.insert(fingerprint(&row));
        self.pending.push(PendingRow {
            row: None,
            derivation,
            placement: Placement::Row(c),
            defines,
        });
    }

    /// Record `row`, derived by `derivation` from rows that define columns
    /// and added to the model as row `c` during the solve. Like those rows it
    /// stays while model row `defines.1` is unchanged; `defines.0` is a
    /// column it mentions.
    pub(crate) fn add_derived(
        &mut self,
        row: LearnedRow,
        derivation: Derivation<CutRow>,
        c: ConstraintId,
        defines: (VarId, ConstraintId),
    ) {
        self.seen.insert(fingerprint(&row));
        self.pending.push(PendingRow {
            row: None,
            derivation: self.record.then_some(derivation),
            placement: Placement::Row(c),
            defines: Some(defines),
        });
    }

    /// The position in the solver's log the next constraint will take.
    pub fn next_index(&self) -> usize {
        self.first_index + self.pending.len()
    }

    /// Whether `row` was learned before.
    pub fn is_known(&self, row: &LearnedRow) -> bool {
        self.seen.contains(&fingerprint(row))
    }

    /// Record `chain`, whose last entry is the row learned, for the solver to
    /// add after the solve; the others are kept for the proof. Returns whether
    /// the row is new (and records nothing when it is not).
    pub fn offer(
        &mut self,
        chain: impl IntoIterator<Item = (Option<LearnedRow>, Option<Derivation<CutRow>>)>,
    ) -> bool {
        let start = self.pending.len();
        self.push_chain(chain);
        let row = self.pending.last().and_then(|p| p.row.clone());
        match row {
            Some(row) if self.pending.len() > start && self.seen.insert(fingerprint(&row)) => {
                self.pending.last_mut().expect("just pushed").placement = Placement::Restart;
                self.register(start);
                true
            }
            _ => {
                self.pending.truncate(start);
                false
            }
        }
    }

    /// Record the chain of one analysis, in order; the last was added to the
    /// matrix as row `c`, the others are kept for the proof, except the rows
    /// in `defining`: `(index in the chain, row of the matrix, the column it
    /// defines, the model row whose slack that column reads)`.
    pub(crate) fn add_chain(
        &mut self,
        chain: impl IntoIterator<Item = (Option<LearnedRow>, Option<Derivation<CutRow>>)>,
        c: ConstraintId,
        defining: &[(usize, ConstraintId, VarId, ConstraintId)],
    ) {
        let start = self.pending.len();
        self.push_chain(chain);
        for &(at, row, var, slack_of) in defining {
            let entry = &mut self.pending[start + at];
            entry.placement = Placement::Row(row);
            entry.defines = Some((var, slack_of));
            let row = entry.row.take().expect("a defining row is a row");
            self.seen.insert(fingerprint(&row));
        }
        let last = self.pending.last_mut().expect("a chain has a resolvent");
        last.placement = Placement::Row(c);
        let row = last.row.take().expect("the last resolvent is a row");
        self.seen.insert(fingerprint(&row));
        self.register(start);
    }

    fn push_chain(
        &mut self,
        chain: impl IntoIterator<Item = (Option<LearnedRow>, Option<Derivation<CutRow>>)>,
    ) {
        for (row, derivation) in chain {
            self.pending.push(PendingRow {
                row,
                derivation,
                placement: Placement::ProofOnly,
                defines: None,
            });
        }
    }

    /// Note the slack definitions among the pending constraints from `start`.
    fn register(&mut self, start: usize) {
        for k in start..self.pending.len() {
            if let Some(Derivation {
                definition:
                    Some(SlackDefinition {
                        row: CutRow::Row(e),
                        le_side: false,
                        ..
                    }),
                ..
            }) = &self.pending[k].derivation
            {
                self.slack_defs.insert(*e, self.first_index + k);
            }
        }
    }
}

/// What the analysis reads.
pub(crate) struct CutContext<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    /// The columns of `matrix`.
    pub(crate) var_index: &'a VariableIndex,
    pub(crate) trail: &'a Trail,
    /// The dual state, which a propagator's explanation reads.
    pub(crate) rc: &'a ReducedCosts,
    /// Values fixed below the wall and folded out of the working matrix.
    pub(crate) crisp: &'a [Option<bool>],
    /// Variables off the trail that are 0 through a cause on it, read as
    /// fixed where their first cause is (see [`placed`]).
    pub(crate) implicit: Option<&'a dyn ImplicitZeros>,
    /// The `≤`-side allowance of each row at this theta.
    pub(crate) le_allowance: &'a [i64],
    /// The walk resolves entries above this trail position only.
    pub(crate) walk_from: usize,
    /// Rows from this one on are learned rows.
    pub(crate) first_learned_row: u32,
    /// Whether to learn a row whose derivation rounds nothing.
    pub(crate) linear: bool,
    /// When to minimize a clausal resolvent
    /// ([`PropagationOptions::cut_minimize`](crate::vac::options::PropagationOptions::cut_minimize)).
    pub(crate) minimize: ClauseMinimization,
    /// Whether to record the derivation.
    pub(crate) record: bool,
    /// The slacks the proof has defined ([`LearnedRows::slack_defs`]).
    pub(crate) slack_defs: &'a std::collections::HashMap<ConstraintId, usize>,
    /// The literals on slacks the run has added, when the analysis may add
    /// them ([`PropagationOptions::slack_literals`](crate::vac::options::PropagationOptions::slack_literals)).
    pub(crate) literals: Option<&'a SlackLiterals>,
    /// The memo of [`placed`], begun for this context.
    pub(crate) placements: &'a Placements,
}

impl CutContext<'_> {
    /// Whether `j` is a column this analysis created, which the trail and
    /// the column index do not hold yet.
    #[inline]
    fn is_new(&self, j: VarId) -> bool {
        j.0 as usize >= self.crisp.len()
    }

    /// The `≤`-side allowance of row `e`, when it has one.
    fn allowance(&self, e: ConstraintId) -> Option<i64> {
        self.le_allowance
            .get(e.0 as usize)
            .copied()
            .filter(|&u| u != NO_LE_SIDE)
    }

    /// Whether `j` is a literal `[s_e ≥ t]` of the run that the virtual
    /// bound `s_e ≤ u < t` makes false.
    fn virtually_false(&self, j: VarId) -> bool {
        self.literals
            .and_then(|l| l.threshold_of(j))
            .is_some_and(|(e, t)| self.allowance(e).is_some_and(|u| u < t))
    }
}

/// A slack term of the derived constraint: `coeff` times the slack of row
/// `row`, `0 ≤ s ≤ bound`; `bits` is the log position of its definition when
/// recording.
#[derive(Clone, Copy, Debug)]
struct SlackTerm {
    row: ConstraintId,
    coeff: i128,
    bound: i128,
    bits: usize,
}

/// A slack term of a reason in normal form: `coeff > 0` times `s`, or times
/// `U − s` when `complement`; `max` is the most that variable could be when
/// the reason propagated, as far as the analysis knows, and `virtual_max`
/// whether that is the row's `≤`-side allowance, a bound with no reason.
#[derive(Clone, Copy, Debug)]
struct ReasonSlack {
    row: ConstraintId,
    complement: bool,
    coeff: i128,
    bound: i128,
    max: i128,
    virtual_max: bool,
    bits: usize,
}

/// A propagator's explanation of a propagation, summed apart from the
/// resolvent: like a row that propagated, it is weakened and divided by the
/// pivot's coefficient before it is added (see [`resolve_entry`]). Added
/// as it stands, scaled to cancel the pivot, it can leave the resolvent no
/// longer in conflict.
#[derive(Default)]
struct ReasonSum {
    /// Whether [`CutBuffers::add_reason_row`] adds to the sum rather than
    /// to the resolvent.
    active: bool,
    coeff: Vec<i128>,
    dirty: Vec<VarId>,
    in_dirty: StampSet<u32>,
    /// Its slack terms `g·s`, as `(row, g)`.
    slacks: Vec<(ConstraintId, i128)>,
    rhs: i128,
    /// The rows summed, with their sides and multipliers, when recording.
    rows: Vec<(CutRow, bool, i64)>,
    /// Whether the propagator reads the resolvent plus the sum, leaving in
    /// the sum what the resolvent offsets (see
    /// [`PropagatorKind::explains_against_resolvent`](crate::propagator::PropagatorKind::explains_against_resolvent)).
    against_resolvent: bool,
}

impl ReasonSum {
    /// Empty the sum and direct the explanation's rows to it.
    fn start(&mut self, num_vars: usize) {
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
        self.rows.clear();
        self.active = true;
    }

    fn add(&mut self, j: VarId, c: i128) -> Option<()> {
        if self.in_dirty.insert(j.0 as usize) {
            self.dirty.push(j);
        }
        let slot = &mut self.coeff[j.0 as usize];
        *slot = bounded(slot.checked_add(c)?)?;
        Some(())
    }

    fn add_slack(&mut self, e: ConstraintId, g: i128) -> Option<()> {
        match self.slacks.iter_mut().find(|t| t.0 == e) {
            Some(t) => t.1 = bounded(t.1.checked_add(g)?)?,
            None => self.slacks.push((e, g)),
        }
        Some(())
    }

    /// The coefficient of `j`, 0 when no explanation is being summed.
    fn coeff(&self, j: VarId) -> i128 {
        if self.active {
            self.coeff.get(j.0 as usize).copied().unwrap_or(0)
        } else {
            0
        }
    }
}

/// Reusable buffers: the derived constraint `Σ c_j x_j + Σ g_i s_i ≥ rhs`.
#[derive(Default)]
pub(crate) struct CutBuffers {
    coeff: Vec<i128>,
    dirty: Vec<VarId>,
    in_dirty: StampSet<u32>,
    /// The position of each variable of `dirty` in it.
    dirty_at: Vec<u32>,
    /// While each resolution step is minimized (`track`), the variables
    /// whose coefficient changed, or which the walk kept, since each pass of
    /// minimization last read them ([`CHANGED_REASONS`], [`CHANGED_ROWS`]).
    /// Nothing else changes what a pass reads of a literal of the
    /// resolvent, except the degree, which each pass compares itself.
    changed: [Vec<VarId>; 2],
    in_changed: [StampSet<u32>; 2],
    track: bool,
    slacks: Vec<SlackTerm>,
    rhs: i128,
    /// One reason in normal form: its literals (variable, negated,
    /// coefficient) and its slack terms.
    lits: Vec<(VarId, bool, i128)>,
    rslacks: Vec<ReasonSlack>,
    /// The derivation, when recorded.
    derivation: Option<Derivation<CutRow>>,
    /// Whether the derivation is recorded.
    record: bool,
    /// The rows an explanation added since it was last taken, as steps.
    explained: Vec<DerivationStep<CutRow>>,
    /// The last saturation that changed the constraint, when recorded.
    saturation: Saturation<CutRow>,
    /// The position in the solver's log the next constraint recorded takes.
    log_len: usize,
    /// The slacks this analysis defined: row, position of its definition.
    defs: Vec<(ConstraintId, usize)>,
    /// Their definitions, and the rows defining the literals it created
    /// (with the literal's index in `new_literals` on its first row), not
    /// yet in the chain.
    new_defs: Vec<(ChainEntry, Option<usize>)>,
    /// The literals on slacks this analysis created
    /// ([`crate::slack_literals`]), in the order of their columns.
    pub(crate) new_literals: Vec<NewLiteral>,
    /// The rows at the top of the chains on which analysis wanted a literal
    /// at depth 2 ([`SlackLiterals::depth`]); the loop takes them.
    pub(crate) family_blocks: Vec<ConstraintId>,
    /// Whether the reason last prepared kept a term on a slack whose bound
    /// is virtual, other than its pivot's.
    virtual_left: bool,
    /// Entries left unresolved because the reason, divided, no longer forces
    /// its pivot, over all analyses; and those of them whose reason read a
    /// virtual bound that no literal replaced.
    pub(crate) unresolved: u64,
    pub(crate) unresolved_virtual: u64,
    /// Why the rewriting of the reason's slack terms gave up, for the reason
    /// being prepared (bits of [`unresolved_cause`]), and, over all analyses,
    /// the entries left unresolved with each cause (an entry can have several).
    cause: u16,
    pub(crate) unresolved_causes: [u64; unresolved_cause::COUNT],
    /// Reason terms on a slack replaced by a literal, over all analyses.
    pub(crate) literal_substitutions: u64,
    /// Whether the last row learned left the trail satisfying it and no step
    /// has been taken since. The next analysis then states through literals
    /// the slack bounds its conflict rests on (`literals_for_slack_bounds`):
    /// kept as slack terms, they are substituted out and the conflict with
    /// them, and the row learned again is satisfied again.
    pub(crate) slack_bound_literals: bool,
    /// Reason terms on a slack replaced by the slack's definition, over all
    /// analyses.
    pub(crate) slack_expansions: u64,
    /// Reason terms on a slack cancelled with the reason of the slack's
    /// bound, over all analyses.
    pub(crate) slack_reductions: u64,
    /// The reasons set aside while the reason of a slack bound is prepared.
    reduction_pool: Vec<SetAsideReason>,
    /// The literals weakened out of a slack bound's reason before it is
    /// added, as literal axioms (`reduce_slack_terms`).
    weakened: Vec<(VarId, bool, i64)>,
    /// Where each literal of the reason being merged is in `lits`; `u32::MAX`
    /// outside a merge (`add_bound_reason`).
    reason_at: Vec<u32>,
    /// Whether the derivation so far rounds: a division with a remainder on
    /// the degree, a saturation that lowers a coefficient, or a learned row.
    /// Without any, the constraint is a non-negative combination of the
    /// model's rows and bounds, which the LP implies.
    rounded: bool,
    /// What the last learned row is, as bits of [`LearnedKind`].
    pub(crate) kind: u8,
    /// The last learned row's shape (a [`RowShape`]) and its number of literals.
    pub(crate) shape: (RowShape, u64),
    /// Learned rows read as reasons, over all analyses.
    pub(crate) learned_reasons: u64,
    /// Analyses whose resolvent stopped being in conflict, so that they
    /// learned nothing: each resolution step should keep the conflict, so
    /// this counts a fault in a reason's preparation.
    pub(crate) lost_conflicts: u64,
    /// Explanations read against the resolvent, over all analyses: prepared
    /// as a reason, and added unchanged because the prepared one would have
    /// lost the conflict.
    pub(crate) explained_prepared: u64,
    pub(crate) explained_unchanged: u64,
    /// Implicit zeros resolved through their cause's row, over all analyses.
    pub(crate) implicit_resolved: u64,
    /// The implicit zeros of the resolvent ([`ImplicitZeros`]) as `(position
    /// of the first cause, its row, the cause, the variable)`, latest first:
    /// the walk resolves each at that position. The first `filed` entries of
    /// `dirty` have been looked at.
    implicit: std::collections::BinaryHeap<(usize, u32, u32, u32)>,
    filed: usize,
    /// Trail entries the walk has passed in this analysis, resolved or kept:
    /// priced apart from the rows read (`CUT_TRAIL_ALPHA`).
    walked: u64,
    /// Entries of the resolvent and of its slacks saturation has read in this
    /// analysis: priced apart from the rows read (`CUT_SATURATE_ALPHA`).
    saturated: u64,
    /// The sum of the resolvent's negative literal coefficients, and a bound
    /// on the largest magnitude among them, kept as coefficients change:
    /// saturation reads the degree from the first and passes over the
    /// literals only when the second exceeds it.
    neg_sum: i128,
    max_abs: i128,
    /// Clause minimization's state.
    pub(crate) minimizer: Minimizer,
    /// A propagator's explanation of the entry being resolved.
    sum: ReasonSum,
    /// The slack form of the last learned row, when it has slack terms
    /// (see [`crate::slack_rows`]).
    pub(crate) slack_form: Option<SlackForm>,
    /// Whether the trail that produced the last learned row violates its
    /// slack form.
    pub(crate) slack_violated: bool,
    /// The past the resolvent is read on: the trail before position
    /// `cursor`, with the entries the walk left unresolved. `usize::MAX`
    /// outside the walk, which reads the whole trail.
    cursor: usize,
    /// Literals the walk passed while the resolvent held them false, and
    /// which it did not resolve: they stay in the resolvent, so in its past.
    kept: StampSet<u32>,
    /// Slack bounds the walk passed while the resolvent read them, and which
    /// it did not resolve: row, whether a lower bound, the bound.
    kept_bounds: Vec<(ConstraintId, bool, i64)>,
}

/// Bits classifying a learned row, for the solve's statistics.
pub(crate) struct LearnedKind;

impl LearnedKind {
    /// Its derivation rounds (not a non-negative combination).
    pub(crate) const ROUNDED: u8 = 1;
    /// Its derivation keeps a slack bounded by a `≤` side's allowance.
    pub(crate) const HYPOTHESIS: u8 = 2;
    /// The trail that produced it violates it, its slacks substituted out.
    pub(crate) const VIOLATED: u8 = 4;
}

/// The shape of a learned row, read on its literals: a clause (every
/// coefficient at the degree), a cardinality row (equal coefficients below
/// the degree), or a general pseudo-Boolean row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RowShape {
    #[default]
    Clause = 0,
    Cardinality = 1,
    General = 2,
}

impl RowShape {
    fn of(row: &LearnedRow) -> RowShape {
        let degree = i128::from(row.rhs)
            + row
                .terms
                .iter()
                .map(|&(_, c)| i128::from(c.min(0)).abs())
                .sum::<i128>();
        let mut first = None;
        let mut equal = true;
        let mut clause = true;
        for &(_, c) in &row.terms {
            let a = i128::from(c).abs();
            if a == 0 {
                continue;
            }
            clause &= a >= degree;
            equal &= *first.get_or_insert(a) == a;
        }
        if clause {
            RowShape::Clause
        } else if equal {
            RowShape::Cardinality
        } else {
            RowShape::General
        }
    }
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

/// `v`, if it is below [`MAX_MAGNITUDE`].
fn bounded(v: i128) -> Option<i128> {
    (v.abs() < MAX_MAGNITUDE).then_some(v)
}

/// The upper bound `U = Σ max(a, 0) − b` of row `e`'s slack, which the box
/// allows. `None` when it does not fit, or the row cannot hold.
fn slack_bound(matrix: &ConstraintMatrix, e: ConstraintId, read: &mut u64) -> Option<i128> {
    *read += matrix.row_len(e) as u64;
    let top: i128 = matrix.row(e).map(|(_, a)| i128::from(a.max(0))).sum();
    bounded(top - i128::from(matrix.rhs(e))).filter(|&u| u >= 0)
}

/// The bounds of row `e`'s slack, from the bounds pushed for it on the trail
/// `(lower, upper)` and its `≤`-side allowance, each kept inside the slack's
/// domain `[0, U]` (`bound` is `U`). Also whether the upper bound is the
/// allowance alone (a virtual bound), below every other. Each bound a reason
/// reads is on the trail before its cutoff, those the literals of the slack's
/// own row imply included: a slack form puts those there before it propagates
/// ([`crate::slack_rows`]).
fn slack_range_with(
    ctx: &CutContext<'_>,
    e: ConstraintId,
    bound: i128,
    (pushed_lb, pushed_ub): (i64, i64),
) -> (i128, i128, bool) {
    let others = bound.min(i128::from(pushed_ub));
    let allowance = ctx.allowance(e).map(i128::from);
    let virtual_ub = allowance.is_some_and(|u| u >= 0 && u < others);
    let ub = allowance.map_or(others, |u| others.min(u)).max(0);
    let lb = i128::from(pushed_lb).max(0).min(bound);
    (lb, ub, virtual_ub)
}

/// The bounds of row `e`'s slack as they stood before trail position `end`:
/// a reason is read on what was known when it propagated, not on what the
/// trail learned since.
fn slack_range_before(
    ctx: &CutContext<'_>,
    e: ConstraintId,
    bound: i128,
    end: usize,
) -> (i128, i128, bool) {
    let pushed = (
        ctx.trail.slack_bound_before(e, true, end),
        ctx.trail.slack_bound_before(e, false, end),
    );
    slack_range_with(ctx, e, bound, pushed)
}

impl CutBuffers {
    fn reset(&mut self, num_vars: usize, first: usize) {
        if self.coeff.len() < num_vars {
            self.coeff.resize(num_vars, 0);
            self.in_dirty.resize(num_vars);
            self.dirty_at.resize(num_vars, 0);
            for c in &mut self.in_changed {
                c.resize(num_vars);
            }
        }
        for &j in &self.dirty {
            self.coeff[j.0 as usize] = 0;
        }
        self.dirty.clear();
        self.in_dirty.clear();
        for c in 0..2 {
            self.changed[c].clear();
            self.in_changed[c].clear();
        }
        self.track = false;
        self.slacks.clear();
        self.rhs = 0;
        self.neg_sum = 0;
        self.max_abs = 0;
        self.derivation = None;
        self.explained.clear();
        self.saturation = Saturation::default();
        self.log_len = first;
        self.defs.clear();
        self.new_defs.clear();
        self.new_literals.clear();
        self.rounded = false;
        self.slack_form = None;
        self.slack_violated = false;
        self.cursor = usize::MAX;
        if self.kept.len() < num_vars {
            self.kept.resize(num_vars);
        }
        self.kept.clear();
        self.kept_bounds.clear();
        self.implicit.clear();
        self.filed = 0;
        self.walked = 0;
        self.saturated = 0;
        self.minimizer.begin_analysis();
    }

    /// File the implicit zeros among the variables the resolvent gained
    /// since the last call, by the position of their first cause; one whose
    /// cause is below the wall at position 0, which no entry follows. A
    /// zero a propagator also pushed on the trail is filed when its cause
    /// comes first: [`placed`] places it there, so the walk must resolve it
    /// there, before the entry that makes it false is passed. A tuple at 1 on
    /// the trail is filed whatever the order ([`Self::known`]).
    fn file_implicit(&mut self, ctx: &CutContext<'_>, read: &mut u64) {
        while self.filed < self.dirty.len() {
            let j = self.dirty[self.filed];
            self.filed += 1;
            if ctx.is_new(j) {
                continue;
            }
            let causes = ctx.implicit.map_or(0, |implicit| implicit.num_causes(j));
            if causes == 0 || ctx.crisp[j.0 as usize].is_some() {
                continue;
            }
            let on_trail = ctx.trail.position(j);
            let at_one = on_trail.is_some() && ctx.trail.value(j) == Some(true);
            *read += causes as u64;
            if let Some((pos, z, c)) = implicit_cause(ctx, j)
                && (at_one || !on_trail.is_some_and(|p| pos.is_some_and(|q| q >= p)))
            {
                self.implicit.push((pos.unwrap_or(0), c.0, z.0, j.0));
            }
        }
    }

    /// Resolve the implicit zeros filed at trail position `at`, whose cause
    /// is the literal there, or with `below` those filed before it, each
    /// still a false literal of the resolvent. One filed after the walk
    /// passed its position was not false there, and is dropped.
    /// For the tuples `y` of row `c`, `Σ y − z = 0`, with coefficients `k_y`,
    /// and `M` the largest, it adds `M·(z − Σ y ≥ 0)`: every false `y`
    /// cancels, the row's other tuples get `−M`, and since `z` is 0 they are
    /// all 0, so the resolvent stays in conflict.
    /// Appends the steps to `steps`; returns whether it resolved any, or
    /// `None` when a value overflows.
    fn resolve_implicit_at(
        &mut self,
        at: usize,
        below: bool,
        ctx: &CutContext<'_>,
        steps: &mut Vec<DerivationStep<CutRow>>,
        read: &mut u64,
    ) -> Option<bool> {
        let mut any = false;
        while let Some(&(pos, c, z, _)) = self.implicit.peek() {
            if pos < at && !below {
                break;
            }
            if (pos > at && !below) || (pos >= at && below) {
                self.implicit.pop();
                continue;
            }
            self.lits.clear();
            while let Some(&(p, c2, _, y)) = self.implicit.peek() {
                if p != pos || c2 != c {
                    break;
                }
                self.implicit.pop();
                let k = self.coeff[y as usize];
                if k > 0 {
                    self.lits.push((VarId(y), false, k));
                }
            }
            if self.lits.is_empty() {
                continue;
            }
            let (c, z) = (ConstraintId(c), VarId(z));
            let big = self.lits.iter().map(|l| l.2).max()?;
            if self.record {
                let mut step = DerivationStep::of_row(CutRow::Row(c), true, 1);
                step.base = i64::try_from(big).ok()?;
                steps.push(step);
            }
            // The whole row: `−M` on the value's other tuples as well, as
            // when each tuple is on the trail and resolved through its row.
            *read += self.lits.len() as u64 + ctx.matrix.row_len(c) as u64;
            for (t, a) in ctx.matrix.row(c) {
                debug_assert!(t != z || a == -1, "a value has coefficient −1 in its row");
                self.add(t, -big * i128::from(a))?;
            }
            debug_assert!(self.lits.iter().all(|l| self.coeff[l.0.0 as usize] <= 0));
            self.implicit_resolved += self.lits.len() as u64;
            any = true;
        }
        Some(any)
    }

    /// The value of `j` in the resolvent's past: assigned before the cursor,
    /// or kept by the walk.
    ///
    /// A tuple a row propagated to 1 on the trail may also be an implicit
    /// zero, since rows do not see those: the past holds whichever of the
    /// two came before the cursor. Where it holds both, it is contradictory,
    /// and each reason in it read one of them; the term reads as the one
    /// that falsifies it. The walk resolves the later of the two where it
    /// passes it, the trail entry as any other and the zero at its cause
    /// ([`Self::file_implicit`]).
    fn known(&self, ctx: &CutContext<'_>, j: VarId) -> Option<bool> {
        let (pos, v) = placed(ctx, j)?;
        let on_trail = pos.is_none_or(|pos| pos < self.cursor) || self.kept.contains(j.0 as usize);
        if !v || pos.is_none() || ctx.implicit.is_none() {
            return on_trail.then_some(v);
        }
        let zero = implicit_at(ctx, j).is_some_and(|at| at.is_none_or(|at| at < self.cursor));
        match (on_trail, zero) {
            (true, true) => Some(self.coeff[j.0 as usize] < 0),
            (true, false) => Some(true),
            (false, true) => Some(false),
            (false, false) => None,
        }
    }

    /// The bounds of row `e`'s slack in the resolvent's past (see
    /// [`slack_range_with`]).
    fn slack_range(&self, ctx: &CutContext<'_>, e: ConstraintId, bound: i128) -> (i128, i128) {
        let trail = ctx.trail;
        let (mut lb, mut ub) = if self.cursor == usize::MAX {
            (trail.slack_lb(e), trail.slack_ub(e))
        } else {
            (
                trail.slack_bound_before(e, true, self.cursor),
                trail.slack_bound_before(e, false, self.cursor),
            )
        };
        for &(row, lower, v) in &self.kept_bounds {
            if row == e {
                if lower {
                    lb = lb.max(v);
                } else {
                    ub = ub.min(v);
                }
            }
        }
        let (lb, ub, _) = slack_range_with(ctx, e, bound, (lb, ub));
        (lb, ub)
    }

    /// The most the resolvent's left-hand side can be on the trail, each
    /// slack at its upper bound there.
    fn max_on_trail(&self, ctx: &CutContext<'_>) -> i128 {
        let mut max: i128 = 0;
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize];
            match self.known(ctx, j) {
                Some(true) => max += c,
                Some(false) => {}
                None => max += c.max(0),
            }
        }
        for t in &self.slacks {
            if t.coeff != 0 {
                let (lb, ub) = self.slack_range(ctx, t.row, t.bound);
                max += t.coeff * if t.coeff > 0 { ub } else { lb };
            }
        }
        max
    }

    /// Replace each slack term `c·s` of the resolvent, `c > 0`, whose slack
    /// has an upper bound below its range, by what a literal's row (B) gives,
    /// `c·(t−1) + c·(U−t+1)·ℓ` with `ℓ = [s ≥ t]`: `c` times the slack's
    /// definition `a·x − s ≥ b` and `c` times (B). The conflict rests on the
    /// bound, whether the row's `≤`-side allowance (a bound with no reason)
    /// or one on the trail (pushed onto the slack, implied by no assignment);
    /// substituting the definition would drop it and leave a row the trail
    /// does not violate, while the literal keeps it. `t` is the least value of `s` with which the rest of the
    /// resolvent, at its most, would satisfy it: the row then states how far
    /// the slack must rise, not only that it rises. A term without a usable
    /// literal (depth 2, or the run's not false), or that no value of `s`
    /// would satisfy, is kept. Returns the rows added, with their multipliers.
    fn literals_for_slack_bounds(
        &mut self,
        ctx: &CutContext<'_>,
        read: &mut u64,
    ) -> Option<Vec<(CutRow, i64)>> {
        let mut added = Vec::new();
        let end = ctx.trail.len();
        let mut max = self.max_on_trail(ctx);
        let mut i = 0;
        while i < self.slacks.len() {
            let t = self.slacks[i];
            let (_, u) = self.slack_range(ctx, t.row, t.bound);
            if t.coeff <= 0 || u >= t.bound {
                i += 1;
                continue;
            }
            // `s` must reach `need` for the rest, at its most, to satisfy
            // the resolvent; the resolvent is violated, so `need > u`.
            let rest = max - t.coeff * u;
            let need = ceil_div(self.rhs - rest, t.coeff);
            debug_assert!(
                need > u,
                "the resolvent is violated with the term at its bound"
            );
            if need > t.bound {
                i += 1;
                continue;
            }
            let Some((l, link)) = self.slack_literal(ctx, t.row, need, t.bound, end, None, read)
            else {
                i += 1;
                continue;
            };
            let c = i64::try_from(t.coeff).ok()?;
            self.add(l, t.coeff.checked_mul(t.bound - need + 1)?)?;
            self.add_rhs(-t.coeff.checked_mul(need - 1)?)?;
            // The term is gone, its constant moved to the right-hand side.
            max = rest;
            added.push((Self::definition_row(t.bits, false), c));
            added.push((link, c));
            self.literal_substitutions += 1;
            self.slacks.swap_remove(i);
        }
        Some(added)
    }

    /// The coefficient of `j`, for a propagator's explanation. In the
    /// explanation of a propagation, what the explanation has added so far,
    /// so that the reason is the propagation's alone, as a row's is; or,
    /// for a family that explains against the resolvent, the resolvent's
    /// plus that, so that what the resolvent already offsets is left to it.
    /// In the explanation of a conflict, the resolvent's, which is the
    /// conflict's row.
    pub(crate) fn coeff_scalar(&self, j: VarId) -> ActiveScalar {
        let resolvent = || self.coeff.get(j.0 as usize).copied().unwrap_or(0);
        let c = if !self.sum.active {
            resolvent()
        } else if self.sum.against_resolvent {
            resolvent() + self.sum.coeff(j)
        } else {
            self.sum.coeff(j)
        };
        // Every coefficient is below `MAX_MAGNITUDE`, so fits an `i64`.
        ActiveScalar::from(c as i64)
    }

    /// The log position of the definition of row `e`'s slack (its `≥` side;
    /// its `≤` side is the next), defining it when the proof has not yet.
    /// Only while recording.
    fn define(
        &mut self,
        e: ConstraintId,
        bound: i128,
        matrix: &ConstraintMatrix,
        known: &std::collections::HashMap<ConstraintId, usize>,
    ) -> usize {
        if let Some(&k) = known.get(&e) {
            return k;
        }
        if let Some(&(_, k)) = self.defs.iter().find(|&&(r, _)| r == e) {
            return k;
        }
        let k = self.log_len;
        let terms: Vec<(VarId, i64)> = matrix.row(e).collect();
        let slack = SlackRef {
            bits: CutRow::Learned(k),
            // Below `MAX_MAGNITUDE`.
            bound: bound as i64,
        };
        for le_side in [false, true] {
            let definition = Derivation::of_definition(SlackDefinition {
                row: CutRow::Row(e),
                terms: terms.clone(),
                rhs: matrix.rhs(e),
                le_side,
                slack,
            });
            self.new_defs.push(((None, Some(definition)), None));
        }
        self.log_len += 2;
        self.defs.push((e, k));
        k
    }

    /// What a reason's preparation appends to, to undo it with
    /// [`Self::undo_preparation`] when the reason is not used.
    fn preparation_mark(&self) -> PreparationMark {
        PreparationMark {
            new_defs: self.new_defs.len(),
            defs: self.defs.len(),
            new_literals: self.new_literals.len(),
            log_len: self.log_len,
            literal_substitutions: self.literal_substitutions,
            slack_expansions: self.slack_expansions,
            slack_reductions: self.slack_reductions,
            rounded: self.rounded,
            learned_reasons: self.learned_reasons,
        }
    }

    /// Undo what was prepared since `mark`: the slack definitions and
    /// literals, which are only ever appended, their log positions, and the
    /// counts.
    fn undo_preparation(&mut self, mark: &PreparationMark) {
        self.new_defs.truncate(mark.new_defs);
        self.defs.truncate(mark.defs);
        self.new_literals.truncate(mark.new_literals);
        self.log_len = mark.log_len;
        self.literal_substitutions = mark.literal_substitutions;
        self.slack_expansions = mark.slack_expansions;
        self.slack_reductions = mark.slack_reductions;
        self.rounded = mark.rounded;
        self.learned_reasons = mark.learned_reasons;
    }

    /// Add `w` of literal `k` (`~k` when `neg`) to the indexed reason.
    /// `u·ℓ + w·~ℓ = min(u, w) + (u − min)·ℓ + (w − min)·~ℓ`.
    fn merge_reason_literal(&mut self, k: VarId, neg: bool, w: i128, b: &mut i128) -> Option<()> {
        let at = self
            .reason_at
            .get(k.0 as usize)
            .copied()
            .unwrap_or(u32::MAX);
        if at == u32::MAX {
            self.index_reason_literal(k, self.lits.len() as u32);
            self.lits.push((k, neg, w));
            return Some(());
        }
        let lit = &mut self.lits[at as usize];
        if lit.1 == neg {
            lit.2 = bounded(lit.2 + w)?;
        } else {
            *b = bounded(*b - lit.2.min(w))?;
            if w > lit.2 {
                lit.1 = neg;
            }
            lit.2 = (lit.2 - w).abs();
        }
        Some(())
    }

    /// Record that literal `j` of the reason is at `at` in `lits`.
    fn index_reason_literal(&mut self, j: VarId, at: u32) {
        let i = j.0 as usize;
        if self.reason_at.len() <= i {
            self.reason_at.resize(i + 1, u32::MAX);
        }
        self.reason_at[i] = at;
    }

    /// Move the definitions made since the last call into `chain`.
    fn flush_defs(&mut self, chain: &mut Chain) {
        for (entry, literal) in self.new_defs.drain(..) {
            if let Some(k) = literal {
                self.new_literals[k].chain_at = chain.len();
            }
            chain.push(entry);
        }
    }

    /// The literal `ℓ = [s_e ≥ t]` (`U` the slack's upper bound) that
    /// replaces a reason's term on `s_e` under the virtual bound `t − 1`,
    /// and its row (B) `s_e ≤ (t−1) + (U−t+1)·ℓ` as a derivation cites it.
    /// The run's literal if it has one and it was false before trail
    /// position `end`, or is `pivot`; otherwise one this analysis created,
    /// with its two rows defined in the proof here. `None` when the run's is
    /// neither, a number does not fit, or the literal would be at depth 2
    /// ([`SlackLiterals::depth`]), which also names `e`'s chain in
    /// `family_blocks`.
    #[allow(clippy::too_many_arguments)]
    fn slack_literal(
        &mut self,
        ctx: &CutContext<'_>,
        e: ConstraintId,
        t: i128,
        upper: i128,
        end: usize,
        pivot: Option<VarId>,
        read: &mut u64,
    ) -> Option<(VarId, CutRow)> {
        let (t, upper) = (i64::try_from(t).ok()?, i64::try_from(upper).ok()?);
        if let Some(l) = ctx.literals
            && l.depth(e) >= 2
        {
            self.family_blocks.push(l.root(e));
            self.cause |= unresolved_cause::DEPTH;
            return None;
        }
        if let Some(l) = ctx.literals.and_then(|l| l.get(e, t)) {
            let false_before = fixed_before(ctx, l.var, end) && value(ctx, l.var) == Some(false);
            let usable = false_before || pivot == Some(l.var);
            if !usable {
                self.cause |= unresolved_cause::NOT_FALSE;
            }
            return usable.then_some((l.var, CutRow::Row(l.rows[1])));
        }
        if let Some(n) = self.new_literals.iter().find(|n| n.e == e && n.t == t) {
            return Some((n.var, CutRow::Learned(n.position + 1)));
        }
        let var = VarId(u32::try_from(ctx.crisp.len() + self.new_literals.len()).ok()?);
        *read += 2 * ctx.matrix.row_len(e) as u64;
        let rows = defining_rows(ctx.matrix, e, var, t, upper)?;
        let n = var.0 as usize + 1;
        if self.coeff.len() < n {
            self.coeff.resize(n, 0);
            self.in_dirty.resize(n);
            self.dirty_at.resize(n, 0);
            for c in &mut self.in_changed {
                c.resize(n);
            }
        }
        if self.kept.len() < n {
            self.kept.resize(n);
        }
        let position = self.log_len;
        self.log_len += 2;
        let k = self.new_literals.len();
        for (side, defining) in rows.iter().enumerate() {
            let derivation = self.record.then(|| {
                Derivation::of_introduction(Introduction {
                    var,
                    value: defining.value,
                })
            });
            self.new_defs.push((
                (Some(defining.row.clone()), derivation),
                (side == 0).then_some(k),
            ));
        }
        self.new_literals.push(NewLiteral {
            e,
            t,
            var,
            rows,
            position,
            chain_at: usize::MAX,
        });
        Some((var, CutRow::Learned(position + 1)))
    }

    /// The slack row `e` as a derivation cites it, of the slack term whose
    /// definition is at `bits`: `a·x − s ≥ b` (`le_side` false) or `s − a·x ≥
    /// −b`. Without recording `bits` is `usize::MAX`, and the row unused.
    fn definition_row(bits: usize, le_side: bool) -> CutRow {
        CutRow::Learned(bits.wrapping_add(usize::from(le_side)))
    }

    fn slack_ref(bits: usize, bound: i128) -> SlackRef<CutRow> {
        SlackRef {
            bits: CutRow::Learned(bits),
            bound: bound as i64,
        }
    }

    /// Add `weight` times row `c`, for a propagator's explanation: to the
    /// resolvent, or to the reason being summed. `None` when
    /// the weight is not an integer or overflows. A negative weight on an
    /// inequality adds `|weight|` times its slack's `≤` side `s − a·x ≥ −b`, so
    /// its slack enters with coefficient `−weight`.
    pub(crate) fn add_reason_row(
        &mut self,
        matrix: &ConstraintMatrix,
        known: &std::collections::HashMap<ConstraintId, usize>,
        c: ConstraintId,
        weight: ActiveScalar,
    ) -> Option<()> {
        let w = Scalar::floor_toward_zero(weight);
        if ActiveScalar::from(w) != weight {
            return None;
        }
        let w = i128::from(w);
        let summing = self.sum.active;
        let mut top = 0i128;
        for (k, a) in matrix.row(c) {
            let term = w.checked_mul(i128::from(a))?;
            if summing {
                self.sum.add(k, term)?;
            } else {
                self.add(k, term)?;
            }
            top += i128::from(a.max(0));
        }
        let rhs = w.checked_mul(i128::from(matrix.rhs(c)))?;
        if summing {
            self.sum.rhs = bounded(self.sum.rhs.checked_add(rhs)?)?;
        } else {
            self.add_rhs(rhs)?;
        }
        let mut row = (CutRow::Row(c), w < 0);
        if w < 0 && !matrix.is_equality(c) {
            let bound = bounded(top - i128::from(matrix.rhs(c))).filter(|&u| u >= 0)?;
            let bits = self.slack_bits(c, bound, matrix, known);
            if summing {
                self.sum.add_slack(c, -w)?;
            } else {
                self.add_slack(c, -w, bound, bits)?;
            }
            row = (Self::definition_row(bits, true), false);
        }
        if self.record {
            if summing {
                self.sum.rows.push((row.0, row.1, w.abs() as i64));
            } else {
                self.explained
                    .push(DerivationStep::of_row(row.0, row.1, w.abs() as i64));
            }
        }
        Some(())
    }

    /// The log position of the definition of row `e`'s slack while
    /// recording, `usize::MAX` otherwise.
    fn slack_bits(
        &mut self,
        e: ConstraintId,
        bound: i128,
        matrix: &ConstraintMatrix,
        known: &std::collections::HashMap<ConstraintId, usize>,
    ) -> usize {
        if !self.record {
            return usize::MAX;
        }
        if let Some(t) = self.slacks.iter().find(|t| t.row == e) {
            return t.bits;
        }
        self.define(e, bound, matrix, known)
    }

    fn add(&mut self, j: VarId, c: i128) -> Option<()> {
        if self.in_dirty.insert(j.0 as usize) {
            self.dirty_at[j.0 as usize] = self.dirty.len() as u32;
            self.dirty.push(j);
        }
        let slot = &mut self.coeff[j.0 as usize];
        let before = *slot;
        let after = bounded(before.checked_add(c)?)?;
        *slot = after;
        self.neg_sum += after.min(0) - before.min(0);
        self.max_abs = self.max_abs.max(after.abs());
        if self.track {
            self.note_changed(j);
        }
        Some(())
    }

    /// Record that what minimization reads of `j` may have changed.
    fn note_changed(&mut self, j: VarId) {
        for c in 0..2 {
            if self.in_changed[c].insert(j.0 as usize) {
                self.changed[c].push(j);
            }
        }
    }

    /// The ticks of this analysis not yet charged, `read` rows entries read.
    fn pending_ticks(&self, read: u64) -> u64 {
        CUT_ALPHA * read + CUT_TRAIL_ALPHA * self.walked + CUT_SATURATE_ALPHA * self.saturated
    }

    /// The degree, the right-hand side once every negative coefficient is
    /// read as its complement's (`U − s` for a slack): from `neg_sum`, and a
    /// pass over the slack terms.
    fn degree(&self) -> i128 {
        let mut degree = self.rhs - self.neg_sum;
        for t in &self.slacks {
            degree -= t.coeff.min(0) * t.bound;
        }
        degree
    }

    /// Recompute `neg_sum` and `max_abs` after the literal coefficients were
    /// changed in bulk.
    fn resync(&mut self) {
        let (mut neg, mut max) = (0, 0);
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize];
            neg += c.min(0);
            max = max.max(c.abs());
        }
        (self.neg_sum, self.max_abs) = (neg, max);
    }

    fn add_slack(&mut self, e: ConstraintId, g: i128, bound: i128, bits: usize) -> Option<()> {
        match self.slacks.iter_mut().find(|t| t.row == e) {
            Some(t) => t.coeff = bounded(t.coeff.checked_add(g)?)?,
            None => self.slacks.push(SlackTerm {
                row: e,
                coeff: g,
                bound,
                bits,
            }),
        }
        Some(())
    }

    fn add_rhs(&mut self, r: i128) -> Option<()> {
        self.rhs = bounded(self.rhs.checked_add(r)?)?;
        Some(())
    }

    /// Whether no completion of the assignment in the resolvent's past
    /// satisfies the constraint, each slack within its bounds there.
    fn conflicting(&self, ctx: &CutContext<'_>, read: &mut u64) -> bool {
        let mut max: i128 = 0;
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize];
            match self.known(ctx, j) {
                Some(true) => max += c,
                Some(false) => {}
                None => max += c.max(0),
            }
        }
        *read += self.slacks.len() as u64;
        for t in &self.slacks {
            if t.coeff != 0 {
                let (lb, ub) = self.slack_range(ctx, t.row, t.bound);
                max += t.coeff * if t.coeff > 0 { ub } else { lb };
            }
        }
        max < self.rhs
    }

    /// Saturate the constraint: cap the coefficient of every literal and every
    /// slack at the degree, the right-hand side once every negative
    /// coefficient is read as its complement's (`U − s` for a slack). Returns
    /// whether anything changed, or `None` when the degree is not positive or
    /// a value overflows. A change is recorded in `self.saturation`.
    fn saturate(&mut self) -> Option<bool> {
        self.saturated += self.slacks.len() as u64;
        let degree = bounded(self.degree())?;
        if degree <= 0 {
            return None;
        }
        let mut changed = false;
        // Capping at the degree leaves it unchanged: a literal capped from
        // below moves as much onto the right-hand side as off the negative sum.
        if self.max_abs > degree {
            self.saturated += self.dirty.len() as u64;
            let mut max = 0;
            for &j in &self.dirty {
                let slot = &mut self.coeff[j.0 as usize];
                if *slot > degree {
                    *slot = degree;
                    changed = true;
                } else if *slot < -degree {
                    self.rhs -= *slot + degree;
                    self.neg_sum -= *slot + degree;
                    *slot = -degree;
                    changed = true;
                }
                max = max.max(slot.abs());
            }
            self.max_abs = max;
        }
        let mut slacks = Vec::new();
        for t in &mut self.slacks {
            let before = t.coeff;
            if t.coeff > degree {
                t.coeff = degree;
                changed = true;
            } else if t.coeff < -degree {
                self.rhs = bounded(self.rhs - (t.coeff + degree) * t.bound)?;
                t.coeff = -degree;
                changed = true;
            }
            if self.record && before != 0 {
                slacks.push(SlackRounding {
                    slack: Self::slack_ref(t.bits, t.bound),
                    complement: before < 0,
                    before: before.abs() as i64,
                    after: t.coeff.abs() as i64,
                });
            }
        }
        if changed && self.record {
            self.saturation = Saturation {
                degree: degree as i64,
                slacks,
            };
        }
        self.rounded |= changed;
        Some(changed)
    }

    /// Add `sign` times each slack's row, `g·s = g·(a·x − b)`.
    fn add_slack_rows(&mut self, ctx: &CutContext<'_>, sign: i128, read: &mut u64) -> Option<()> {
        for i in 0..self.slacks.len() {
            let SlackTerm { row: e, coeff, .. } = self.slacks[i];
            let g = sign * coeff;
            *read += ctx.matrix.row_len(e) as u64;
            for (k, a) in ctx.matrix.row(e) {
                self.add(k, g.checked_mul(i128::from(a))?)?;
            }
            self.add_rhs(g.checked_mul(i128::from(ctx.matrix.rhs(e)))?)?;
        }
        Some(())
    }

    /// The constraint as a row; `None` when it does not fit one.
    fn row(&self) -> Option<LearnedRow> {
        if self.rhs.abs() >= MAX_ROW_MAGNITUDE {
            return None;
        }
        let mut terms = Vec::new();
        for &j in &self.dirty {
            let c = self.coeff[j.0 as usize];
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
            rhs: self.rhs as i64,
        })
    }

    /// Start from the conflict on `conflict_c`: the violated side of its row,
    /// or a slack form a propagator holds for it. Returns whether a
    /// propagator must add the rest of the violated combination, or `None`
    /// when the conflict is not one the analysis reads.
    fn seed(
        &mut self,
        conflict_c: ConstraintId,
        kind: ConflictKind,
        ctx: &CutContext<'_>,
        groups: Option<&Propagators>,
        read: &mut u64,
    ) -> Option<bool> {
        let matrix = ctx.matrix;
        let mut derivation = Derivation::default();
        let explain = match kind {
            ConflictKind::LpDual => return None,
            ConflictKind::Family { family, rule, .. } => {
                if let Some(form) = groups?.slack_form(family, conflict_c) {
                    self.rounded = true;
                    *read += (form.terms.len() + form.slacks.len()) as u64;
                    for &(j, c) in form.terms {
                        self.add(j, i128::from(c))?;
                    }
                    self.add_rhs(i128::from(form.rhs))?;
                    for &(e, g) in form.slacks {
                        let bound = slack_bound(matrix, e, read)?;
                        let bits = self.slack_bits(e, bound, matrix, ctx.slack_defs);
                        self.add_slack(e, i128::from(g), bound, bits)?;
                        derivation
                            .conflict_extra
                            .push((Self::definition_row(bits, g > 0), g.abs()));
                    }
                    // The form is `scale` times the row, less its slacks' rows.
                    derivation
                        .conflict_extra
                        .insert(0, (CutRow::Row(conflict_c), form.scale));
                    self.derivation = self.record.then_some(derivation);
                    return Some(false);
                }
                !groups?.implied_by_row(family, rule)
            }
            _ => false,
        };
        let sign: i128 = if kind.overshoot() { -1 } else { 1 };
        self.rounded = conflict_c.0 >= ctx.first_learned_row;
        let mut top = 0i128;
        for (j, a) in matrix.row(conflict_c) {
            self.add(j, sign * i128::from(a))?;
            top += i128::from(a.max(0));
        }
        self.add_rhs(sign * i128::from(matrix.rhs(conflict_c)))?;
        let inequality = !matrix.is_equality(conflict_c);
        // The `≤` side reads the slack's upper bound; the `≥` side of a row
        // conflict, a lower bound pushed for it.
        let slack = if inequality && sign < 0 {
            Some(1)
        } else if inequality && !explain && ctx.trail.slack_lb(conflict_c) > 0 {
            Some(-1)
        } else {
            None
        };
        derivation.conflict = Some((CutRow::Row(conflict_c), sign < 0));
        if let Some(g) = slack {
            let bound = bounded(top - i128::from(matrix.rhs(conflict_c))).filter(|&u| u >= 0)?;
            let bits = self.slack_bits(conflict_c, bound, matrix, ctx.slack_defs);
            self.add_slack(conflict_c, g, bound, bits)?;
            derivation.conflict = Some((Self::definition_row(bits, g > 0), false));
        }
        self.derivation = self.record.then_some(derivation);
        Some(explain)
    }

    /// Append the slack term `g·s` of row `i` to the reason in `rslacks`, as
    /// `|g|·(U − s)` when `g < 0`, which adds `|g|·U` to its degree `b`. Its
    /// most is read on the trail before `end`. Returns the slack's definition
    /// position, or `None` on overflow or when the row cannot hold.
    fn push_reason_slack(
        &mut self,
        ctx: &CutContext<'_>,
        i: ConstraintId,
        g: i128,
        end: usize,
        b: &mut i128,
        read: &mut u64,
    ) -> Option<usize> {
        let bound = slack_bound(ctx.matrix, i, read)?;
        let (lb, ub, virtual_ub) = slack_range_before(ctx, i, bound, end);
        let bits = self.slack_bits(i, bound, ctx.matrix, ctx.slack_defs);
        if g < 0 {
            *b = bounded(*b + g.abs().checked_mul(bound)?)?;
        }
        self.rslacks.push(ReasonSlack {
            row: i,
            complement: g < 0,
            coeff: g.abs(),
            bound,
            max: if g > 0 { ub } else { bound - lb },
            virtual_max: g > 0 && virtual_ub,
            bits,
        });
        Some(bits)
    }

    /// Add `m` times the reason prepared in `lits` and `rslacks`, of degree
    /// `b`.
    fn add_reason(&mut self, m: i128, b: i128) -> Option<()> {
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
        for i in 0..self.rslacks.len() {
            let r = self.rslacks[i];
            let g = m.checked_mul(r.coeff)?;
            if r.complement {
                // `g·(U − s)`.
                self.add_slack(r.row, -g, r.bound, r.bits)?;
                self.add_rhs(-g.checked_mul(r.bound)?)?;
            } else {
                self.add_slack(r.row, g, r.bound, r.bits)?;
            }
        }
        Some(())
    }

    /// Add `sign` (±1) times the explanation summed in `self.sum` as it
    /// stands, as LP conflict analysis adds it to a direction. `None` when it
    /// has slack terms or a value overflows.
    fn add_sum(&mut self, sign: i128) -> Option<()> {
        if self.sum.slacks.iter().any(|&(_, g)| g != 0) {
            return None;
        }
        let sum = std::mem::take(&mut self.sum);
        let mut added = Some(());
        for &k in &sum.dirty {
            let c = sum.coeff[k.0 as usize];
            if c != 0 && added.is_some() {
                added = self.add(k, sign * c);
            }
        }
        if added.is_some() {
            added = self.add_rhs(sign * sum.rhs);
        }
        self.sum = sum;
        added
    }

    /// The walk passes trail position `pos` without resolving it: a literal
    /// the resolvent holds false, or a slack bound it reads, stays in its
    /// past.
    fn keep_at(&mut self, pos: usize, ctx: &CutContext<'_>) {
        match ctx.trail.entry_at(pos) {
            Entry::Lit(j, v) => {
                let c = self.coeff[j.0 as usize];
                if (v && c < 0) || (!v && c > 0) {
                    self.kept.insert(j.0 as usize);
                    if self.track {
                        self.note_changed(j);
                    }
                }
            }
            Entry::Bound(b) => {
                if self
                    .slacks
                    .iter()
                    .any(|t| t.row == b.row && t.coeff != 0 && (t.coeff < 0) == b.lower)
                {
                    self.kept_bounds.push((b.row, b.lower, b.value));
                }
            }
        }
    }
}

fn value(ctx: &CutContext<'_>, j: VarId) -> Option<bool> {
    placed(ctx, j).map(|(_, v)| v)
}

/// One variable's [`placed`] and [`implicit_cause`] position, as an analysis
/// read them ([`CutBuffers::placed`]); trail positions packed in 32 bits,
/// `u32::MAX` for none.
#[derive(Clone, Copy, Default)]
struct PlacedMemo {
    stamp: u32,
    pos: u32,
    cause: u32,
    bits: u8,
}

impl PlacedMemo {
    const PLACED: u8 = 1;
    const SOME: u8 = 2;
    const TRUE: u8 = 4;
    const CAUSE: u8 = 8;
    const CAUSE_SOME: u8 = 16;

    fn pack(pos: Option<usize>) -> u32 {
        pos.map_or(u32::MAX, |p| {
            u32::try_from(p)
                .ok()
                .filter(|&p| p != u32::MAX)
                .expect("a trail position fits 32 bits")
        })
    }

    fn unpack(pos: u32) -> Option<usize> {
        (pos != u32::MAX).then_some(pos as usize)
    }
}

/// Where each variable is fixed ([`placed`]) and its implicit zero's first
/// cause ([`implicit_cause`]), as an analysis first read them. Both read
/// only the trail, which a [`CutContext`] holds fixed, and on table models
/// each searches a tuple's causes; so each context begins a new memo
/// ([`Placements::begin`]). A slot is valid when its stamp is `stamp`.
#[derive(Default)]
pub(crate) struct Placements {
    slots: Vec<std::cell::Cell<PlacedMemo>>,
    stamp: std::cell::Cell<u32>,
}

impl Placements {
    /// Makes room for `num_vars` columns.
    pub(crate) fn reserve(&mut self, num_vars: usize) {
        if self.slots.len() < num_vars {
            self.slots.resize(num_vars, Default::default());
        }
    }

    /// Forgets every memo, for a new context.
    pub(crate) fn begin(&self) {
        let stamp = self.stamp.get().wrapping_add(1);
        if stamp == 0 {
            self.slots.iter().for_each(|m| m.set(PlacedMemo::default()));
        }
        self.stamp.set(stamp.max(1));
    }

    #[inline]
    fn slot(&self, j: VarId) -> Option<&std::cell::Cell<PlacedMemo>> {
        self.slots.get(j.0 as usize)
    }

    /// The memo in `slot`, empty when an earlier context wrote it.
    #[inline]
    fn read(&self, slot: &std::cell::Cell<PlacedMemo>) -> PlacedMemo {
        let m = slot.get();
        if m.stamp == self.stamp.get() {
            m
        } else {
            PlacedMemo {
                stamp: self.stamp.get(),
                ..PlacedMemo::default()
            }
        }
    }
}

/// Where `j` is fixed, and to what: its trail position, `None` below the
/// wall. An implicit zero ([`ImplicitZeros`]) is placed with its first cause
/// at 0, right after it, or on the trail if a propagator pushed it there
/// first; `None` when `j` is not fixed. A literal on a slack that the slack's
/// virtual bound makes false, unless the trail has it true, or created by
/// this analysis, is 0 below the wall, as a seed is: the bound holds for the
/// whole level.
#[inline]
fn placed(ctx: &CutContext<'_>, j: VarId) -> Option<(Option<usize>, bool)> {
    // Without implicit zeros the lookup is cheaper than the memo.
    if ctx.implicit.is_none() {
        return placed_on_trail(ctx, j);
    }
    placed_memoized(ctx, j)
}

/// [`placed`] on a model with implicit zeros, read once per analysis.
#[inline(never)]
fn placed_memoized(ctx: &CutContext<'_>, j: VarId) -> Option<(Option<usize>, bool)> {
    let Some(slot) = ctx.placements.slot(j) else {
        return placed_on_trail(ctx, j);
    };
    let mut m = ctx.placements.read(slot);
    if m.bits & PlacedMemo::PLACED == 0 {
        let p = placed_on_trail(ctx, j);
        m.bits |= PlacedMemo::PLACED;
        if let Some((pos, v)) = p {
            m.bits |= PlacedMemo::SOME | if v { PlacedMemo::TRUE } else { 0 };
            m.pos = PlacedMemo::pack(pos);
        }
        slot.set(m);
    }
    (m.bits & PlacedMemo::SOME != 0)
        .then(|| (PlacedMemo::unpack(m.pos), m.bits & PlacedMemo::TRUE != 0))
}

/// [`placed`], read from the trail and the implicit zeros' causes.
#[inline]
fn placed_on_trail(ctx: &CutContext<'_>, j: VarId) -> Option<(Option<usize>, bool)> {
    if ctx.is_new(j) {
        return Some((None, false));
    }
    if let Some(v) = ctx.crisp[j.0 as usize] {
        return Some((None, v));
    }
    let on_trail = ctx.trail.position(j);
    if ctx.trail.value(j) != Some(true) && ctx.virtually_false(j) {
        return Some((None, false));
    }
    if ctx.implicit.is_none() {
        return Some((Some(on_trail?), ctx.trail.value(j)?));
    }
    let implicit = || implicit_at(ctx, j);
    match on_trail {
        Some(pos) if ctx.trail.value(j) == Some(false) => {
            let first = implicit().map_or(Some(pos), |p| p.map(|p| p.min(pos)));
            Some((first, false))
        }
        Some(pos) => Some((Some(pos), ctx.trail.value(j)?)),
        None => implicit().map(|pos| (pos, false)),
    }
}

/// Where the first cause of `j`'s implicit zero is fixed
/// ([`implicit_cause`]), read once per analysis.
fn implicit_at(ctx: &CutContext<'_>, j: VarId) -> Option<Option<usize>> {
    let Some(slot) = ctx.placements.slot(j) else {
        return implicit_cause(ctx, j).map(|(at, ..)| at);
    };
    let mut m = ctx.placements.read(slot);
    if m.bits & PlacedMemo::CAUSE == 0 {
        let at = implicit_cause(ctx, j).map(|(at, ..)| at);
        m.bits |= PlacedMemo::CAUSE;
        if let Some(at) = at {
            m.bits |= PlacedMemo::CAUSE_SOME;
            m.cause = PlacedMemo::pack(at);
        }
        slot.set(m);
    }
    (m.bits & PlacedMemo::CAUSE_SOME != 0).then(|| PlacedMemo::unpack(m.cause))
}

/// For `j` off the trail, its first cause at 0 ([`ImplicitZeros`]): where
/// the cause is fixed (`None` below the wall), the cause and its row.
fn implicit_cause(ctx: &CutContext<'_>, j: VarId) -> Option<(Option<usize>, VarId, ConstraintId)> {
    let implicit = ctx.implicit?;
    let mut first: Option<(usize, VarId, ConstraintId)> = None;
    for i in 0..implicit.num_causes(j) {
        let (z, c) = implicit.cause(j, i);
        let pos = match ctx.trail.position(z) {
            Some(pos) if ctx.trail.value(z) == Some(false) => pos,
            None if ctx.crisp[z.0 as usize] == Some(false) => return Some((None, z, c)),
            _ => continue,
        };
        if first.is_none_or(|(p, ..)| pos < p) {
            first = Some((pos, z, c));
        }
    }
    first.map(|(pos, z, c)| (Some(pos), z, c))
}

/// Whether `j` was fixed before trail position `end`: below the wall, or at
/// a position (an implicit zero's, see [`placed`]) under `end`.
fn fixed_before(ctx: &CutContext<'_>, j: VarId, end: usize) -> bool {
    placed(ctx, j).is_some_and(|(pos, _)| pos.is_none_or(|pos| pos < end))
}

/// The order of `j` on the trail, for a walk from its end: twice its
/// position, plus one for an implicit zero, which follows its cause. `None`
/// below the wall or when not fixed.
fn trail_rank(ctx: &CutContext<'_>, j: VarId) -> Option<usize> {
    let pos = placed(ctx, j)?.0?;
    Some(2 * pos + usize::from(ctx.trail.position(j) != Some(pos)))
}

/// How a reason is prepared before it is added.
#[derive(Clone, Copy)]
struct Rules {
    /// Weaken a non-divisible term that is not falsified away entirely,
    /// rather than down to a multiple of the pivot's coefficient.
    full_weakening: bool,
    /// Saturate the reason before weakening it and after dividing it.
    saturate: bool,
}

/// What a reason propagated: a literal (its variable and value) or a bound on
/// a slack (its row, whether a lower bound, and the bound).
#[derive(Clone, Copy, Debug)]
enum Pivot {
    Lit(VarId, bool),
    Slack(ConstraintId, bool, i128),
}

/// A reason prepared in `buf.lits` and `buf.rslacks`: its degree, and the step
/// that derives it.
struct Prepared {
    degree: i128,
    step: Option<DerivationStep<CutRow>>,
}

/// Where a reason comes from.
#[derive(Clone, Copy)]
enum Source {
    /// A side of a row of the matrix (bound consistency).
    Row,
    /// The definition of a slack, for a bound the literals of its row imply.
    Definition,
    /// The slack form a family holds for the row.
    Form(u8),
    /// A propagator's explanation.
    Explained(u8, u8, u32),
}

/// A trail entry the analysis resolves: what it propagated, its coefficient
/// in the resolvent, the row that propagated it, the trail position its reason
/// reads up to, and where the reason comes from.
struct Resolvable {
    /// The entry's trail position.
    pos: usize,
    pivot: Pivot,
    coeff: i128,
    row: ConstraintId,
    antecedent_end: u32,
    source: Source,
}

/// The trail entry at `pos` if the analysis resolves it: a literal that
/// falsifies the constraint, or a slack bound the constraint reads. Restart
/// mode resolves rows only (`groups` is `None`).
fn resolvable(
    pos: usize,
    buf: &CutBuffers,
    ctx: &CutContext<'_>,
    groups: Option<&Propagators>,
) -> Option<Resolvable> {
    let (pivot, coeff, reason) = match ctx.trail.entry_at(pos) {
        Entry::Lit(j, v) => {
            let c = buf.coeff[j.0 as usize];
            if c == 0 || (v && c > 0) || (!v && c < 0) {
                return None;
            }
            // False by the virtual bound, which has no reason: a seed.
            if !v && ctx.virtually_false(j) {
                return None;
            }
            (Pivot::Lit(j, v), c, ctx.trail.reason(j))
        }
        Entry::Bound(bound) => {
            let g = buf.slacks.iter().find(|t| t.row == bound.row)?.coeff;
            if g == 0 || (g < 0) != bound.lower {
                return None;
            }
            (
                Pivot::Slack(bound.row, bound.lower, i128::from(bound.value)),
                g,
                ctx.trail.bound_reason(pos).clone(),
            )
        }
    };
    let Reason::Propagated {
        constraint: e,
        kind,
        antecedent_end,
    } = reason
    else {
        return None;
    };
    let source = match (kind, groups) {
        (PropagationKind::Bound, _) if matches!(pivot, Pivot::Lit(..)) => Source::Row,
        (PropagationKind::Bound, _) if matches!(pivot, Pivot::Slack(t, ..) if t == e) => {
            Source::Definition
        }
        (PropagationKind::Family { family, rule, data }, Some(groups)) => {
            if groups.slack_form(family, e).is_some() {
                Source::Form(family)
            } else if !matches!(pivot, Pivot::Lit(..)) {
                return None;
            } else if groups.explained(family, rule) && !groups.implied_by_row(family, rule) {
                Source::Explained(family, rule, data)
            } else {
                // The row alone implies what the family forced.
                Source::Row
            }
        }
        _ => return None,
    };
    Some(Resolvable {
        pos,
        pivot,
        coeff,
        row: e,
        antecedent_end,
        source,
    })
}

/// The terms of the reason in `buf.rslacks` that the division by the pivot's
/// coefficient would round, other than the pivot's, on a slack under a
/// virtual bound, which has no reason to cancel them with. With `substitute`,
/// each is replaced by what the literal's row gives: `c·s` by
/// `c·u + c·(U−u)·ℓ`, `ℓ = [s ≥ u+1]` false (adding `c` times the slack's
/// definition `a·x − s ≥ b` and `c` times row (B)); the literal may be new.
/// `buf.virtual_left` says, without `substitute`, that a term could be
/// replaced, and with it, that one was kept. `None` on overflow or when the
/// pivot is not in the reason.
#[allow(clippy::too_many_arguments)]
fn substitute_literals(
    pivot: Pivot,
    end: usize,
    substitute: bool,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    step: &mut DerivationStep<CutRow>,
    b: &mut i128,
    read: &mut u64,
) -> Option<()> {
    buf.virtual_left = false;
    if !buf.rslacks.iter().any(|r| r.virtual_max) {
        return Some(());
    }
    let pivot_var = match pivot {
        Pivot::Lit(j, _) => Some(j),
        Pivot::Slack(..) => None,
    };
    let mut i = 0;
    while i < buf.rslacks.len() {
        // A substitution on the pivot's literal changes its weight.
        let p = pivot_weight(pivot, buf)?;
        let r = buf.rslacks[i];
        let pivot_term =
            matches!(pivot, Pivot::Slack(t, lower, _) if t == r.row && r.complement != lower);
        let virtual_term = r.virtual_max && !r.complement;
        if pivot_term || r.coeff % p == 0 || !virtual_term {
            i += 1;
            continue;
        }
        let literal = if substitute {
            buf.slack_literal(ctx, r.row, r.max + 1, r.bound, end, pivot_var, read)
        } else {
            None
        };
        // The literal joins the reason's term on it, if it has one: with the
        // same sign the weights add, with the opposite they cancel through
        // `ℓ + ~ℓ = 1`. On the pivot only with its sign (`ℓ` forced to 1 by a
        // reason that read the virtual bound below it): the reason then
        // forces it without the bound.
        let at = literal.and_then(|(l, _)| buf.lits.iter().position(|&(k, ..)| k == l));
        let usable = literal.filter(|&(l, _)| match pivot {
            Pivot::Lit(j, v) if j == l => r.complement != v,
            _ => true,
        });
        let Some((l, link)) = usable else {
            if literal.is_some() {
                buf.cause |= unresolved_cause::CLASH;
            }
            buf.virtual_left = true;
            i += 1;
            continue;
        };
        let w = bounded(r.coeff.checked_mul(r.bound - r.max)?)?;
        *b = bounded(*b - r.coeff.checked_mul(r.max)?)?;
        match at {
            Some(a) if buf.lits[a].1 == r.complement => {
                buf.lits[a].2 = bounded(buf.lits[a].2 + w)?;
            }
            Some(a) => {
                // `w·ℓ + w′·~ℓ = min(w, w′) + |w − w′|` on the heavier side.
                let held = buf.lits[a].2;
                *b = bounded(*b - held.min(w))?;
                if held == w {
                    buf.lits.swap_remove(a);
                } else if held > w {
                    buf.lits[a].2 = held - w;
                } else {
                    buf.lits[a] = (l, r.complement, w - held);
                }
            }
            None => buf.lits.push((l, r.complement, w)),
        }
        let c = i64::try_from(r.coeff).ok()?;
        step.extra
            .push((CutBuffers::definition_row(r.bits, r.complement), false, c));
        step.extra.push((link, false, c));
        buf.literal_substitutions += 1;
        buf.rslacks.swap_remove(i);
    }
    Some(())
}

/// Why an entry is left unresolved: what stopped the rewriting of a slack
/// term of its reason (`CutBuffers::unresolved_causes`, by bit index).
pub mod unresolved_cause {
    /// Under a virtual bound, the literal would be at depth 2.
    pub const DEPTH: u16 = 1 << 0;
    /// Under a virtual bound, the run's literal is not false there.
    pub const NOT_FALSE: u16 = 1 << 1;
    /// Under a virtual bound, the literal is the reason's pivot, with the
    /// other sign.
    pub const CLASH: u16 = 1 << 2;
    /// At a bound, no trail entry for it before the position.
    pub const NO_ENTRY: u16 = 1 << 3;
    /// At a bound, the trail's bound differs from the one the reason read.
    pub const STALE: u16 = 1 << 4;
    /// At a bound, its reason is not a slack definition or a slack form.
    pub const NO_SOURCE: u16 = 1 << 5;
    /// The bound's reason, prepared, does not imply the bound.
    pub const REASON_FAILED: u16 = 1 << 6;
    /// The bound's reason, prepared, does not hold the slack with
    /// coefficient 1.
    pub const NOT_ADDED: u16 = 1 << 7;
    /// The reduction's limits: depth, terms per reason, literals.
    pub const LIMIT: u16 = 1 << 8;
    /// A bound's reason holds the pivot with the other sign, and adding it
    /// cancelled the pivot's term.
    pub const PIVOT_LOST: u16 = 1 << 9;
    /// Every slack term was rewritten, or left as the reason read it without
    /// losing anything to the division, yet the reason divided does not imply
    /// the pivot: a bound's reason brought in literals that are not false.
    pub const NOT_IMPLIED: u16 = 1 << 10;
    /// The number of counters: the bits above, then the entries with none of
    /// them.
    pub const COUNT: usize = 12;
}

/// How deep [`reduce_slack_terms`] follows a reason of a slack bound that
/// needs a reduction of its own.
const REDUCTION_DEPTH: u32 = 8;
/// The most terms cancelled in one reason, past which the entry is left
/// unresolved.
const REDUCTIONS_PER_REASON: u32 = 64;
/// The most literals a reason reaches through the terms it cancels, past
/// which the entry is left unresolved.
const REDUCED_REASON_LITERALS: usize = 1 << 12;

/// A reason held while the reason of one of its slack bounds is prepared.
type SetAsideReason = (Vec<(VarId, bool, i128)>, Vec<ReasonSlack>);

/// Cancel each term of the reason that the division by the pivot's
/// coefficient would weaken and whose bound is on the trail, with the reason
/// `Q` of that bound: the slack's definition when the literals of its row
/// imply the bound, or the slack form that pushed it (a learned row, or the
/// row of a literal on the slack stating it). `Q` is prepared with the slack
/// as its pivot, so that it holds the slack with coefficient 1 and implies
/// exactly that bound, and `c` times it is added for the term `c·ŝ`: the sum
/// implies what the reason did, without the term
/// (`docs/NOTEBOOK.md`, "The slack-variables plan, closed", "The reduction,
/// for a bound with a reason"). Terms `Q` brings are treated in turn; their bounds are earlier on
/// the trail, so this ends. Past the limits the remaining terms are kept.
/// `None` when the pivot is lost or a value overflows.
#[allow(clippy::too_many_arguments)]
fn reduce_slack_terms(
    pivot: Pivot,
    end: usize,
    depth: u32,
    rules: Rules,
    groups: Option<&Propagators>,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    step: &mut DerivationStep<CutRow>,
    b: &mut i128,
    read: &mut u64,
) -> Option<()> {
    let (mut i, mut reductions) = (0, 0);
    while i < buf.rslacks.len() {
        let r = buf.rslacks[i];
        let p = pivot_weight(pivot, buf)?;
        let pivot_term =
            matches!(pivot, Pivot::Slack(t, lower, _) if t == r.row && r.complement != lower);
        let rem = r.coeff % p;
        if pivot_term
            || r.virtual_max
            || rem == 0
            || (rem * (r.bound - r.max)).min((p - rem) * r.max) == 0
        {
            i += 1;
            continue;
        }
        let lower = r.complement;
        let Some((
            value,
            &Reason::Propagated {
                constraint: q,
                kind,
                antecedent_end,
            },
        )) = ctx.trail.slack_bound_entry_before(r.row, lower, end)
        else {
            buf.cause |= unresolved_cause::NO_ENTRY;
            i += 1;
            continue;
        };
        let at_bound = i128::from(value);
        let held = if lower { r.bound - at_bound } else { at_bound };
        let input = match kind {
            _ if held != r.max => None,
            PropagationKind::Bound if q == r.row => Some(ReasonInput::Definition),
            PropagationKind::Family { family, .. } => groups
                .and_then(|g| g.slack_form(family, q))
                .map(ReasonInput::Form),
            _ => None,
        };
        let Some(input) = input else {
            buf.cause |= if held != r.max {
                unresolved_cause::STALE
            } else {
                unresolved_cause::NO_SOURCE
            };
            i += 1;
            continue;
        };
        let definition = matches!(input, ReasonInput::Definition);
        reductions += 1;
        if reductions > REDUCTIONS_PER_REASON {
            buf.cause |= unresolved_cause::LIMIT;
            break;
        }
        let bound_pivot = Pivot::Slack(r.row, lower, at_bound);
        let args = (bound_pivot, q, input, antecedent_end, 1, rules);
        // Set this reason aside: preparing `Q` uses the same buffers.
        let (mut lits, mut rslacks) = buf.reduction_pool.pop().unwrap_or_default();
        std::mem::swap(&mut buf.lits, &mut lits);
        std::mem::swap(&mut buf.rslacks, &mut rslacks);
        let mark = buf.preparation_mark();
        // Whether this reason keeps a term under a virtual bound, not `Q`.
        let virtual_left = buf.virtual_left;
        let cause = buf.cause;
        let mut prepared = prepare_reason_once(args, SlackTerms::Kept, groups, ctx, buf, read);
        if !matches!(prepared, Some(Some(_))) {
            if depth > 0 {
                buf.undo_preparation(&mark);
                let terms = SlackTerms::Reduced(depth - 1);
                prepared = prepare_reason_once(args, terms, groups, ctx, buf, read);
            } else {
                buf.cause |= unresolved_cause::LIMIT;
            }
        }
        // What stopped the bound's reason is a cause only if it failed.
        buf.cause = if matches!(prepared, Some(Some(_))) {
            cause
        } else {
            buf.cause | unresolved_cause::REASON_FAILED
        };
        buf.virtual_left = virtual_left;
        std::mem::swap(&mut buf.lits, &mut lits);
        std::mem::swap(&mut buf.rslacks, &mut rslacks);
        let merged = match prepared {
            Some(Some(mut reason)) => {
                // `Q` implies the bound with its literals that were not false
                // at the bound counted at 1: weakening them away leaves the
                // bound it implies as it is, and adds none of their slack to
                // the reason.
                let mut weakened = std::mem::take(&mut buf.weakened);
                weakened.clear();
                let q_end = antecedent_end as usize;
                *read += lits.len() as u64;
                let mut fits = true;
                lits.retain(|&(k, neg, w)| {
                    let keep = fixed_before(ctx, k, q_end) && self::value(ctx, k) == Some(neg);
                    if !keep {
                        reason.degree -= w;
                        fits &= i64::try_from(w).is_ok_and(|w| {
                            weakened.push((k, neg, w));
                            true
                        });
                    }
                    keep
                });
                let added = fits.then(|| {
                    let bound_reason = BoundReason {
                        reason,
                        lits: &lits,
                        rslacks: &rslacks,
                        weakened: &weakened,
                        definition,
                    };
                    add_bound_reason(&r, i, bound_reason, end, ctx, buf, step, b, read)
                });
                buf.weakened = weakened;
                added?
            }
            _ => {
                buf.undo_preparation(&mark);
                Some(false)
            }
        };
        lits.clear();
        rslacks.clear();
        buf.reduction_pool.push((lits, rslacks));
        if merged? {
            // The terms moved: read them again.
            i = 0;
        } else {
            i += 1;
        }
    }
    Some(())
}

/// The prepared reason of a slack bound, set apart from the reason it cancels
/// a term of.
struct BoundReason<'a> {
    reason: Prepared,
    lits: &'a [(VarId, bool, i128)],
    rslacks: &'a [ReasonSlack],
    /// The literals weakened out of it, as literal axioms.
    weakened: &'a [(VarId, bool, i64)],
    /// Whether it is the slack's definition.
    definition: bool,
}

/// Add `r.coeff` times the prepared reason of `r`'s bound, in `lits` and
/// `rslacks` (the slack's definition when `definition`), to the reason,
/// cancelling term `i`, which is `r`. `Some(false)` when the bound's reason
/// does not hold the slack with coefficient 1, or would take the reason past
/// [`REDUCED_REASON_LITERALS`].
#[allow(clippy::too_many_arguments)]
fn add_bound_reason(
    r: &ReasonSlack,
    i: usize,
    BoundReason {
        reason,
        lits,
        rslacks,
        weakened,
        definition,
    }: BoundReason<'_>,
    end: usize,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    step: &mut DerivationStep<CutRow>,
    b: &mut i128,
    read: &mut u64,
) -> Option<bool> {
    let opposite = |t: &ReasonSlack| t.row == r.row && t.complement != r.complement;
    if rslacks.iter().find(|t| opposite(t)).map(|t| t.coeff) != Some(1) {
        buf.cause |= unresolved_cause::NOT_ADDED;
        return Some(false);
    }
    if buf.lits.len() + lits.len() > REDUCED_REASON_LITERALS {
        buf.cause |= unresolved_cause::LIMIT;
        return Some(false);
    }
    let c = r.coeff;
    let row = match reason.step {
        Some(bound_step) => {
            let at = buf.log_len;
            buf.log_len += 1;
            let derivation = Derivation {
                steps: vec![bound_step],
                ..Derivation::default()
            };
            buf.new_defs.push(((None, Some(derivation)), None));
            if weakened.is_empty() {
                CutRow::Learned(at)
            } else {
                let mut weaken = DerivationStep::of_row(CutRow::Learned(at), false, 1);
                weaken.axioms.extend_from_slice(weakened);
                let derivation = Derivation {
                    steps: vec![weaken],
                    ..Derivation::default()
                };
                buf.new_defs.push(((None, Some(derivation)), None));
                buf.log_len += 1;
                CutRow::Learned(at + 1)
            }
        }
        None => CutRow::Learned(0),
    };
    let c_step = i64::try_from(c).ok()?;
    if ctx.record {
        step.extra.push((row, false, c_step));
    }
    // `c·ŝ + c·(U − ŝ) = c·U`.
    *b = bounded(*b + c.checked_mul(reason.degree)? - c.checked_mul(r.bound)?)?;
    buf.rslacks.swap_remove(i);
    *read += (lits.len() + rslacks.len() + buf.lits.len()) as u64;
    let merged = add_reason_literals(c, lits, buf, b);
    for at in 0..buf.lits.len() {
        let j = buf.lits[at].0;
        if let Some(slot) = buf.reason_at.get_mut(j.0 as usize) {
            *slot = u32::MAX;
        }
    }
    merged?;
    buf.lits.retain(|&(_, _, w)| w != 0);
    for t in rslacks.iter().filter(|t| !opposite(t)) {
        let g = c.checked_mul(t.coeff)?;
        add_reason_slack(t, g, end, ctx, buf, b)?;
    }
    if definition {
        buf.slack_expansions += 1;
    } else {
        buf.slack_reductions += 1;
    }
    Some(true)
}

/// Add `c` times `lits` to the literals of the reason.
fn add_reason_literals(
    c: i128,
    lits: &[(VarId, bool, i128)],
    buf: &mut CutBuffers,
    b: &mut i128,
) -> Option<()> {
    for at in 0..buf.lits.len() {
        buf.index_reason_literal(buf.lits[at].0, at as u32);
    }
    for &(k, neg, w) in lits {
        buf.merge_reason_literal(k, neg, bounded(c.checked_mul(w)?)?, b)?;
    }
    Some(())
}

/// Add `g` of the slack term `t` to the reason's terms, its range read before
/// `end`, where this reason stands. Two terms on the two sides of a slack
/// cancel: `u·ŝ + w·(U − ŝ) = min(u, w)·U + …`.
fn add_reason_slack(
    t: &ReasonSlack,
    g: i128,
    end: usize,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    b: &mut i128,
) -> Option<()> {
    // Every coefficient of the reason stays within the magnitude analysis
    // allows, a new term's as well as a merged one's.
    let g = bounded(g)?;
    let (lb, ub, virtual_ub) = slack_range_before(ctx, t.row, t.bound, end);
    let term = |complement: bool, coeff: i128| ReasonSlack {
        complement,
        coeff,
        max: if complement { t.bound - lb } else { ub },
        virtual_max: !complement && virtual_ub,
        ..*t
    };
    let Some(at) = buf.rslacks.iter().position(|s| s.row == t.row) else {
        buf.rslacks.push(term(t.complement, g));
        return Some(());
    };
    let held = buf.rslacks[at];
    if held.complement == t.complement {
        buf.rslacks[at].coeff = bounded(held.coeff + g)?;
        return Some(());
    }
    let common = held.coeff.min(g);
    *b = bounded(*b - common.checked_mul(t.bound)?)?;
    if held.coeff == g {
        buf.rslacks.swap_remove(at);
    } else if g > held.coeff {
        buf.rslacks[at] = term(t.complement, g - common);
    } else {
        buf.rslacks[at].coeff = held.coeff - common;
    }
    Some(())
}

/// The pivot's coefficient in the reason in `buf.lits` and `buf.rslacks`.
fn pivot_weight(pivot: Pivot, buf: &CutBuffers) -> Option<i128> {
    match pivot {
        Pivot::Lit(j, v) => buf
            .lits
            .iter()
            .find(|&&(k, neg, _)| k == j && neg != v)
            .map(|&(_, _, w)| w),
        Pivot::Slack(t, lower, _) => buf
            .rslacks
            .iter()
            .find(|r| r.row == t && r.complement != lower)
            .map(|r| r.coeff),
    }
}

/// How far [`prepare_reason_once`] rewrites the reason's slack terms.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlackTerms {
    /// As the reason reads them.
    Kept,
    /// Each that the division would weaken goes through its bound's source:
    /// under a virtual bound it becomes a literal, at a bound on the trail it
    /// is cancelled with that bound's reason, following reasons that need the
    /// same to the given depth.
    Reduced(u32),
}

/// Where [`prepare_reason`] reads the reason.
#[derive(Clone, Copy)]
enum ReasonInput<'a> {
    /// A side of the row, with its slack when that side read a slack bound.
    Row,
    /// The slack form a family holds for the row.
    Form(SlackFormRef<'a>),
    /// A propagator's explanation, summed in `buf.sum`.
    Sum,
    /// The definition of the row's slack, `a·x − s ≥ b` for an upper bound on
    /// it, `s − a·x ≥ −b` for a lower bound: the reason of a bound the row's
    /// literals imply.
    Definition,
}

/// Read the reason row `e` gives for `pivot` into `buf.lits` and
/// `buf.rslacks` in normal form `Σ w ℓ + Σ g ŝ ≥ B`, where `ŝ` is a slack or
/// its complement `U − s`, then weaken it and divide it by the pivot's
/// coefficient. The reason is a side of row `e` (with its slack when that side
/// read a slack bound: `s − a·x ≥ −b` for a `≤` side, `a·x − s ≥ b` for a `≥`
/// side that read a lower bound), the slack form a family holds for it, or
/// the rows a propagator explained the pivot with, as `input` says.
/// `Some(None)` when the reason, divided, no longer implies the pivot;
/// `None` when the side is a `≤` side with no bound on its slack, the pivot
/// is not in the reason, or a value overflows.
///
/// When the run may add literals on slacks (`ctx.literals`), each slack term
/// the division would weaken goes, in the same preparation, through the
/// source of its bound: a term under a virtual bound is replaced by a literal
/// ([`substitute_literals`], [`crate::slack_literals`]), a term at a bound on
/// the trail is cancelled with that bound's reason ([`reduce_slack_terms`]).
/// What a failed preparation created is undone.
#[allow(clippy::too_many_arguments)]
fn prepare_reason(
    pivot: Pivot,
    e: ConstraintId,
    input: ReasonInput<'_>,
    antecedent_end: u32,
    times: i128,
    rules: Rules,
    groups: Option<&Propagators>,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    read: &mut u64,
) -> Option<Option<Prepared>> {
    let args = (pivot, e, input, antecedent_end, times, rules);
    let first = prepare_reason_once(args, SlackTerms::Kept, groups, ctx, buf, read)?;
    if first.is_some() {
        return Some(first);
    }
    buf.cause = 0;
    if ctx.literals.is_some() {
        let virtual_left = buf.virtual_left;
        let mark = buf.preparation_mark();
        let terms = SlackTerms::Reduced(REDUCTION_DEPTH);
        if let Some(Some(prepared)) = prepare_reason_once(args, terms, groups, ctx, buf, read) {
            return Some(Some(prepared));
        }
        buf.undo_preparation(&mark);
        buf.virtual_left = virtual_left;
    }
    buf.unresolved += 1;
    buf.unresolved_virtual += u64::from(buf.virtual_left);
    if buf.cause == 0 {
        buf.unresolved_causes[unresolved_cause::COUNT - 1] += 1;
    }
    for (i, n) in buf.unresolved_causes.iter_mut().enumerate() {
        *n += u64::from(buf.cause >> i & 1);
    }
    Some(None)
}

/// [`prepare_reason`] once, with its slack terms rewritten as `terms` says.
#[allow(clippy::type_complexity)]
fn prepare_reason_once(
    (pivot, e, input, antecedent_end, times, rules): (
        Pivot,
        ConstraintId,
        ReasonInput<'_>,
        u32,
        i128,
        Rules,
    ),
    terms: SlackTerms,
    groups: Option<&Propagators>,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    read: &mut u64,
) -> Option<Option<Prepared>> {
    let matrix = ctx.matrix;
    let end = antecedent_end as usize;
    buf.lits.clear();
    buf.rslacks.clear();
    let rounded = buf.rounded;
    buf.rounded |= e.0 >= ctx.first_learned_row;
    buf.learned_reasons += u64::from(e.0 >= ctx.first_learned_row);
    let mut step = DerivationStep::of_row(CutRow::Row(e), false, times as i64);
    let mut b: i128;
    match input {
        ReasonInput::Form(form) => {
            *read += (form.terms.len() + form.slacks.len()) as u64;
            step.base = form.scale;
            b = i128::from(form.rhs);
            for &(k, c) in form.terms {
                if c < 0 {
                    b -= i128::from(c);
                }
                buf.lits.push((k, c < 0, i128::from(c.abs())));
            }
            for &(i, g) in form.slacks {
                let bits = buf.push_reason_slack(ctx, i, i128::from(g), end, &mut b, read)?;
                step.extra
                    .push((CutBuffers::definition_row(bits, g > 0), false, g.abs()));
            }
        }
        ReasonInput::Sum => {
            // The rows summed hold the slack terms already.
            let sum = std::mem::take(&mut buf.sum);
            *read += (sum.dirty.len() + sum.slacks.len()) as u64;
            step.base = 0;
            if ctx.record {
                step.extra.extend_from_slice(&sum.rows);
            }
            b = sum.rhs;
            for &k in &sum.dirty {
                let c = sum.coeff[k.0 as usize];
                if c < 0 {
                    b -= c;
                }
                if c != 0 {
                    buf.lits.push((k, c < 0, c.abs()));
                }
            }
            let mut pushed = Some(());
            for &(i, g) in &sum.slacks {
                if g != 0 && pushed.is_some() {
                    pushed = buf
                        .push_reason_slack(ctx, i, g, end, &mut b, read)
                        .map(|_| ());
                }
            }
            buf.sum = sum;
            pushed?;
        }
        ReasonInput::Row => {
            let Pivot::Lit(j, v) = pivot else {
                return None;
            };
            *read += matrix.row_len(e) as u64;
            let a_ej = matrix.row(e).find(|&(k, _)| k == j).map(|(_, a)| a)?;
            let side: i128 = if (a_ej > 0) == v { 1 } else { -1 };
            b = side * i128::from(matrix.rhs(e));
            let mut top = 0i128;
            for (k, a) in matrix.row(e) {
                let d = side * i128::from(a);
                if d < 0 {
                    b += -d;
                }
                if d != 0 {
                    buf.lits.push((k, d < 0, d.abs()));
                }
                top += i128::from(a.max(0));
            }
            step.le_side = side < 0;
            if !matrix.is_equality(e) {
                let bound = bounded(top - i128::from(matrix.rhs(e))).filter(|&u| u >= 0)?;
                let trail = ctx.trail;
                // A bound the row's own literals imply shifts neither side by
                // anything they do not already give: it is left out.
                let slack = if side < 0 {
                    // A `≤` side propagates only under a bound on its slack.
                    let ub = i128::from(trail.slack_bound_before_from_others(e, false, end));
                    let allowance = ctx.allowance(e).map(i128::from);
                    let max = match allowance {
                        Some(u) => ub.min(u),
                        _ if ub == i128::from(NO_SLACK_BOUND) => return None,
                        _ => ub,
                    };
                    let virtual_max = allowance.is_some_and(|u| u >= 0 && u < ub.min(bound));
                    // Inside the slack's domain, as `slack_range` reads it.
                    Some((false, max.min(bound).max(0), virtual_max))
                } else {
                    let lb = i128::from(trail.slack_bound_before_from_others(e, true, end));
                    (lb > 0).then_some((true, (bound - lb).max(0), false))
                };
                if let Some((complement, max, virtual_max)) = slack {
                    if complement {
                        b = bounded(b + bound)?;
                    }
                    let bits = buf.slack_bits(e, bound, matrix, ctx.slack_defs);
                    buf.rslacks.push(ReasonSlack {
                        row: e,
                        complement,
                        coeff: 1,
                        bound,
                        max,
                        virtual_max,
                        bits,
                    });
                    step.row = CutBuffers::definition_row(bits, !complement);
                    step.le_side = false;
                }
            }
        }
        ReasonInput::Definition => {
            let Pivot::Slack(t, lower, _) = pivot else {
                return None;
            };
            debug_assert_eq!(t, e, "a slack's definition bounds that slack");
            *read += matrix.row_len(e) as u64;
            let side: i128 = if lower { -1 } else { 1 };
            b = side * i128::from(matrix.rhs(e));
            for (k, a) in matrix.row(e) {
                let d = side * i128::from(a);
                if d < 0 {
                    b += -d;
                }
                if d != 0 {
                    buf.lits.push((k, d < 0, d.abs()));
                }
            }
            let bits = buf.push_reason_slack(ctx, e, -side, end, &mut b, read)?;
            step.row = CutBuffers::definition_row(bits, lower);
        }
    }
    let substitute = terms != SlackTerms::Kept;
    substitute_literals(pivot, end, substitute, ctx, buf, &mut step, &mut b, read)?;
    let rewrites = buf.slack_expansions + buf.slack_reductions;
    if let SlackTerms::Reduced(depth) = terms {
        let before = buf.slack_expansions + buf.slack_reductions;
        reduce_slack_terms(
            pivot, end, depth, rules, groups, ctx, buf, &mut step, &mut b, read,
        )?;
        // The reasons added may bring terms under a virtual bound.
        if buf.slack_expansions + buf.slack_reductions != before {
            substitute_literals(pivot, end, substitute, ctx, buf, &mut step, &mut b, read)?;
        }
    }
    // Saturate the reason as it stands.
    if rules.saturate {
        if b <= 0 {
            return None;
        }
        for lit in &mut buf.lits {
            if lit.2 > b {
                lit.2 = b;
                step.saturate_row = true;
            }
        }
        let mut slacks = Vec::new();
        for r in &mut buf.rslacks {
            let before = r.coeff;
            if r.coeff > b {
                r.coeff = b;
                step.saturate_row = true;
            }
            if ctx.record {
                slacks.push(SlackRounding {
                    slack: CutBuffers::slack_ref(r.bits, r.bound),
                    complement: r.complement,
                    before: before as i64,
                    after: r.coeff as i64,
                });
            }
        }
        if step.saturate_row {
            step.row_saturation = Saturation {
                degree: b as i64,
                slacks,
            };
        }
    }
    let p = match pivot {
        Pivot::Lit(j, v) => buf
            .lits
            .iter()
            .find(|&&(k, neg, _)| k == j && neg != v)
            .map(|&(_, _, w)| w),
        Pivot::Slack(t, lower, _) => buf
            .rslacks
            .iter()
            .find(|r| r.row == t && r.complement != lower)
            .map(|r| r.coeff),
    };
    let Some(p) = p else {
        if terms != SlackTerms::Kept {
            buf.cause |= unresolved_cause::PIVOT_LOST;
        }
        return None;
    };
    // Weaken the literals the division would round up and that were not
    // false when `e` propagated: dividing then keeps the reason propagating.
    let before = |k: VarId| fixed_before(ctx, k, end);
    // Rewriting a term can change the pivot's own coefficient, so what it
    // gives is checked as well.
    let slack_terms =
        !buf.rslacks.is_empty() || buf.slack_expansions + buf.slack_reductions != rewrites;
    let mut i = 0;
    while i < buf.lits.len() {
        let (k, neg, w) = buf.lits[i];
        let falsified = before(k) && value(ctx, k) == Some(neg);
        // Cancelling `r` of literal `ℓ` adds `r` times the axiom `~ℓ ≥ 0`.
        let removed = if matches!(pivot, Pivot::Lit(j, _) if j == k) || w % p == 0 || falsified {
            0
        } else if rules.full_weakening {
            w
        } else {
            w % p
        };
        if removed > 0 {
            b -= removed;
            step.axioms.push((k, neg, removed as i64));
        }
        if removed == w {
            buf.lits.swap_remove(i);
        } else {
            buf.lits[i].2 = ceil_div(w - removed, p);
            i += 1;
        }
    }
    // A slack term the division would round up: weakening it costs `r·(U −
    // max)` of propagation strength, rounding it up `(p − r)·max`. Weaken it
    // when that is the cheaper; cancelling `r` of `ŝ` adds `r` times `U − ŝ ≥
    // 0`.
    let mut i = 0;
    while i < buf.rslacks.len() {
        let r = buf.rslacks[i];
        let pivot_term =
            matches!(pivot, Pivot::Slack(t, lower, _) if t == r.row && r.complement != lower);
        let rem = r.coeff % p;
        let removed = if pivot_term || rem == 0 || rem * (r.bound - r.max) > (p - rem) * r.max {
            0
        } else if rules.full_weakening {
            r.coeff
        } else {
            rem
        };
        if removed > 0 {
            b = bounded(b - removed * r.bound)?;
            step.slack_axioms.push(SlackAxiom {
                slack: CutBuffers::slack_ref(r.bits, r.bound),
                complement: !r.complement,
                amount: removed as i64,
            });
        }
        if removed == r.coeff {
            buf.rslacks.swap_remove(i);
        } else {
            let after = ceil_div(r.coeff - removed, p);
            if p > 1 {
                step.division.push(SlackRounding {
                    slack: CutBuffers::slack_ref(r.bits, r.bound),
                    complement: r.complement,
                    before: (r.coeff - removed) as i64,
                    after: after as i64,
                });
            }
            buf.rslacks[i].coeff = after;
            i += 1;
        }
    }
    let degree = ceil_div(b, p);
    // Literals lose no propagation strength above, but a slack term the
    // trail bounds strictly inside its range loses some either way, and the
    // reason can stop implying the pivot, or imply a weaker bound on a slack
    // than the one propagated: dividing by the pivot's coefficient, rounding
    // a slack term up loses what rounding the propagated bound up gained.
    // Then the pivot is not resolved, since the resolvent, which reads the
    // bound propagated, would stop being in conflict.
    if slack_terms {
        *read += (buf.lits.len() + buf.rslacks.len()) as u64;
        let mut others = 0i128;
        for &(k, neg, w) in &buf.lits {
            let pivot_lit = matches!(pivot, Pivot::Lit(j, _) if j == k);
            let false_before = before(k) && value(ctx, k) == Some(neg);
            if !(pivot_lit || false_before) {
                others += w;
            }
        }
        for r in &buf.rslacks {
            if !matches!(pivot, Pivot::Slack(t, lower, _) if t == r.row && r.complement != lower) {
                others = bounded(others + r.coeff * r.max)?;
            }
        }
        // The pivot's term `c·ℓ` (or `c·ŝ`, `ŝ` the slack or its complement)
        // must reach `v` (1 for a literal): `degree − others > c·(v − 1)`.
        let need = match pivot {
            Pivot::Lit(..) => 1,
            Pivot::Slack(t, lower, value) => {
                let r = buf
                    .rslacks
                    .iter()
                    .find(|r| r.row == t && r.complement != lower)?;
                let v = if lower { value } else { r.bound - value };
                bounded(r.coeff.checked_mul(v - 1)? + 1)?
            }
        };
        if degree - others < need {
            crate::debug_eprintln!("[CUT] the reason C{} divided does not propagate", e.0);
            if terms != SlackTerms::Kept && buf.cause == 0 {
                buf.cause = unresolved_cause::NOT_IMPLIED;
            }
            buf.rounded = rounded;
            buf.learned_reasons -= u64::from(e.0 >= ctx.first_learned_row);
            return Some(None);
        }
    }
    step.pivot = p as i64;
    buf.rounded |= step.saturate_row || b.rem_euclid(p) != 0;
    if rules.saturate {
        if degree <= 0 {
            return None;
        }
        for lit in &mut buf.lits {
            if lit.2 > degree {
                lit.2 = degree;
                step.saturate = true;
            }
        }
        let mut slacks = Vec::new();
        for r in &mut buf.rslacks {
            let before = r.coeff;
            if r.coeff > degree {
                r.coeff = degree;
                step.saturate = true;
            }
            if ctx.record {
                slacks.push(SlackRounding {
                    slack: CutBuffers::slack_ref(r.bits, r.bound),
                    complement: r.complement,
                    before: before as i64,
                    after: r.coeff as i64,
                });
            }
        }
        if step.saturate {
            buf.rounded = true;
            step.saturation = Saturation {
                degree: degree as i64,
                slacks,
            };
        }
    }
    Some(Some(Prepared {
        degree,
        step: ctx.record.then_some(step),
    }))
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
    let mut reason = ReasonRows::cut(ctx.matrix, ctx.trail, ctx.rc, ticks, buf, ctx.slack_defs);
    let explained = groups.explain(c, family, rule, data, pivot, end, &mut reason);
    *read += reason.entries();
    explained
}

/// Resolve the trail entry `r` against the resolvent: add its reason,
/// prepared by `rules`, as many times as cancels it. Returns the steps that
/// derive what was added, `Some(None)` when the entry is left unresolved (see
/// [`prepare_reason`]), or `None` when it cannot be resolved.
#[allow(clippy::too_many_arguments)]
fn resolve_entry(
    r: Resolvable,
    rules: Rules,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    groups: Option<&mut Propagators>,
    ticks: &mut TickCounter,
    read: &mut u64,
) -> Option<Option<Vec<DerivationStep<CutRow>>>> {
    let m = r.coeff.abs();
    // The resolvent reads the slack's bound in its past, which a bound kept
    // above the entry can make tighter than the one this entry pushed. Its
    // reason implies this entry's bound only, so the resolvent would lose the
    // difference: the entry is kept.
    if let Pivot::Slack(t, lower, v) = r.pivot {
        let bound = buf.slacks.iter().find(|s| s.row == t)?.bound;
        let (lb, ub) = buf.slack_range(ctx, t, bound);
        if (lower && lb > v) || (!lower && ub < v) {
            crate::debug_eprintln!(
                "[CUT] the bound on the slack of C{} is tighter than its entry",
                t.0
            );
            return Some(None);
        }
    }
    let mut against_resolvent = false;
    let mut groups = groups;
    let input = match r.source {
        Source::Explained(family, rule, data) => {
            let groups = groups.as_deref_mut()?;
            let Pivot::Lit(j, _) = r.pivot else {
                return None;
            };
            // The propagator's rows cancel `j`. They are summed apart and
            // prepared as a reason row would be: added as they stand, their
            // sum can have slack under the assignment and leave the
            // resolvent satisfiable.
            let pivot = Some((j, ActiveScalar::from(r.coeff as i64)));
            buf.sum.start(buf.coeff.len());
            against_resolvent = groups.explains_against_resolvent(family);
            buf.sum.against_resolvent = against_resolvent;
            let explained = explain(
                r.row,
                (family, rule, data),
                pivot,
                r.antecedent_end,
                ctx,
                buf,
                groups,
                ticks,
                read,
            );
            buf.sum.active = false;
            if explained.is_none() {
                crate::debug_eprintln!("[CUT] the explanation of x{} is not integral", j.0);
                return None;
            }
            if buf.coeff[j.0 as usize] + buf.sum.coeff[j.0 as usize] != 0 {
                debug_assert!(false, "the explanation must cancel the pivot");
                return None;
            }
            ReasonInput::Sum
        }
        Source::Form(family) => ReasonInput::Form(groups.as_deref()?.slack_form(family, r.row)?),
        Source::Row => ReasonInput::Row,
        Source::Definition => ReasonInput::Definition,
    };
    if against_resolvent {
        return resolve_against_resolvent(&r, rules, ctx, buf, read);
    }
    let Some(reason) = prepare_reason(
        r.pivot,
        r.row,
        input,
        r.antecedent_end,
        m,
        rules,
        groups.as_deref(),
        ctx,
        buf,
        read,
    )?
    else {
        return Some(None);
    };
    buf.add_reason(m, reason.degree)?;
    debug_assert!(
        match r.pivot {
            Pivot::Lit(j, _) => buf.coeff[j.0 as usize] == 0,
            Pivot::Slack(t, ..) => buf.slacks.iter().all(|s| s.row != t || s.coeff == 0),
        },
        "pivot must cancel"
    );
    Some(Some(reason.step.into_iter().collect()))
}

/// Resolve entry `r` through the explanation summed in `buf.sum`, which the
/// propagator built against the resolvent: it leaves the charges the
/// resolvent offsets, so on its own it need not imply the pivot. Prepared as
/// a reason, its weakening drops those charges and its division rounds what
/// is left; that keeps the conflict when the charges left on unassigned
/// literals are below the pivot's coefficient. Otherwise the sum is added as
/// it stands, its charges then cancelling against the resolvent's, and when
/// even that leaves the resolvent satisfiable the entry is kept.
fn resolve_against_resolvent(
    r: &Resolvable,
    rules: Rules,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    read: &mut u64,
) -> Option<Option<Vec<DerivationStep<CutRow>>>> {
    let m = r.coeff.abs();
    let mark = buf.preparation_mark();
    // The resolvent must stay in conflict on the trail before the entry.
    let in_conflict = |buf: &mut CutBuffers, read: &mut u64| {
        // `conflicting` reads every literal of the resolvent.
        *read += buf.dirty.len() as u64;
        let cursor = std::mem::replace(&mut buf.cursor, r.pos);
        let conflicting = buf.conflicting(ctx, read);
        buf.cursor = cursor;
        conflicting
    };
    let prepared = prepare_reason(
        r.pivot,
        r.row,
        ReasonInput::Sum,
        r.antecedent_end,
        m,
        rules,
        None,
        ctx,
        buf,
        read,
    );
    if let Some(Some(reason)) = prepared {
        buf.add_reason(m, reason.degree)?;
        if in_conflict(buf, read) {
            buf.explained_prepared += 1;
            return Some(Some(reason.step.into_iter().collect()));
        }
        buf.add_reason(-m, reason.degree)?;
    }
    // Only table explanations are read against the resolvent, and they sum
    // equalities: the reason has no slack term, so no literal replaced one.
    // A family whose explanation sums inequalities would break this, and a
    // reason not used would then leave its literals behind, their rows cited
    // by nothing: undo with `undo_preparation(&mark)` instead.
    debug_assert_eq!(
        buf.literal_substitutions, mark.literal_substitutions,
        "a reason read against the resolvent replaced a slack term by a literal"
    );
    buf.rounded = mark.rounded;
    buf.learned_reasons = mark.learned_reasons;
    if buf.sum.slacks.iter().any(|&(_, g)| g != 0) {
        return Some(None);
    }
    buf.add_sum(1)?;
    if !in_conflict(buf, read) {
        crate::debug_eprintln!("[CUT] the explanation of C{} leaves no conflict", r.row.0);
        buf.add_sum(-1)?;
        return Some(None);
    }
    buf.explained_unchanged += 1;
    let steps = if ctx.record {
        buf.sum
            .rows
            .iter()
            .map(|&(row, le_side, times)| DerivationStep::of_row(row, le_side, times))
            .collect()
    } else {
        Vec::new()
    };
    Some(Some(steps))
}

/// Derive a learned row from the conflict on `conflict_c` and return it, or
/// `None` when the conflict is not one the analysis reads, an intermediate
/// value overflows, or the result is not violated. When `ctx.record`, `chain`
/// receives the slack definitions it needs, then the row with its derivation;
/// the first takes position `first` in the solver's log. This is the restart
/// mode: the whole conflict resolved at once, unsaturated.
pub(crate) fn learn_cut(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    ticks: &mut TickCounter,
    first: usize,
    chain: &mut Chain,
) -> Option<LearnedRow> {
    crate::trace_scope!("integer_analysis");
    let mut read = ctx.matrix.row_len(conflict_c) as u64;
    chain.clear();
    let result = derive(conflict_c, kind, ctx, buf, ticks, first, chain, &mut read);
    if result.is_none() {
        chain.clear();
    }
    crate::debug_eprintln!(
        "[CUT] conflict C{} {:?}: learned {:?}",
        conflict_c.0,
        kind,
        result
    );
    crate::charge_span!(ticks, CUT_ALPHA * read, "integer_analysis", items = read);
    let walked = buf.walked;
    crate::charge_span!(ticks, CUT_TRAIL_ALPHA * walked, "cut_trail", items = walked);
    let saturated = buf.saturated;
    crate::charge_span!(
        ticks,
        CUT_SATURATE_ALPHA * saturated,
        "cut_saturate",
        items = saturated
    );
    result
}

#[allow(clippy::too_many_arguments)]
fn derive(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    ticks: &mut TickCounter,
    first: usize,
    chain: &mut Chain,
    read: &mut u64,
) -> Option<LearnedRow> {
    buf.reset(ctx.crisp.len(), first);
    buf.record = ctx.record;
    buf.track = ctx.minimize.each_step();
    if buf.seed(conflict_c, kind, ctx, None, read)? {
        return None;
    }
    if !buf.conflicting(ctx, read) {
        return None;
    }
    let rules = Rules {
        full_weakening: true,
        saturate: false,
    };
    let mut steps = Vec::new();
    let from = ctx.walk_from.min(ctx.trail.len());
    let positions = (from..ctx.trail.len()).rev().map(Some);
    for at in positions.chain(std::iter::once(None)) {
        buf.walked += 1;
        buf.cursor = at.map_or(from, |pos| pos + 1);
        buf.file_implicit(ctx, read);
        buf.resolve_implicit_at(at.unwrap_or(from), at.is_none(), ctx, &mut steps, read)?;
        let Some(pos) = at else {
            if let Some(derivation) = &mut buf.derivation {
                derivation.steps.append(&mut steps);
            }
            break;
        };
        let resolved = match resolvable(pos, buf, ctx, None) {
            Some(r) => resolve_entry(r, rules, ctx, buf, None, ticks, read)?,
            None => None,
        };
        match resolved {
            Some(entry) => steps.extend(entry),
            None => buf.keep_at(pos, ctx),
        }
        if let Some(derivation) = &mut buf.derivation {
            derivation.steps.append(&mut steps);
        }
        steps.clear();
    }
    buf.cursor = usize::MAX;
    if !buf.conflicting(ctx, read) {
        buf.lost_conflicts += 1;
        return None;
    }
    let finished = finish(buf, ctx, read)?;
    if !buf.rounded && !ctx.linear {
        crate::debug_eprintln!("[CUT] the row is a linear combination: {:?}", finished.row);
        return None;
    }
    buf.flush_defs(chain);
    let mut derivation = buf.derivation.take();
    if let Some(derivation) = &mut derivation {
        derivation.divisor = finished.divisor;
        derivation.substitution = finished.substitution;
        derivation.row_saturate = finished.row_saturate;
        derivation.row_divisor = finished.row_divisor;
    }
    chain.push((Some(finished.row.clone()), derivation));
    Some(finished.row)
}

/// The learned row a final resolvent gives.
struct Finished {
    /// The row, its slacks substituted out.
    row: LearnedRow,
    /// The gcd the resolvent was divided by.
    divisor: i64,
    /// The rows that substitute each slack out, when recorded.
    substitution: Vec<(CutRow, i64)>,
    /// Whether saturating the row after the substitution changed it.
    row_saturate: bool,
    /// The gcd the row was then divided by.
    row_divisor: i64,
}

/// Divide the resolvent by the gcd of its coefficients (slacks included),
/// rounding the right-hand side up, keep its slack form in `buf.slack_form`
/// when it has slack terms, and substitute each slack out; then saturate the
/// row and divide it by the gcd of its coefficients again: the row. `None`
/// when every point of the box satisfies the row or it does not fit one.
fn finish(buf: &mut CutBuffers, ctx: &CutContext<'_>, read: &mut u64) -> Option<Finished> {
    buf.slacks.retain(|t| t.coeff != 0);
    let mut g = 0;
    for &j in &buf.dirty {
        g = gcd(g, buf.coeff[j.0 as usize]);
    }
    for t in &buf.slacks {
        g = gcd(g, t.coeff);
    }
    if g == 0 {
        return None;
    }
    buf.rounded |= buf.rhs.rem_euclid(g) != 0;
    for &j in &buf.dirty {
        buf.coeff[j.0 as usize] /= g;
    }
    buf.resync();
    for t in &mut buf.slacks {
        t.coeff /= g;
    }
    buf.rhs = ceil_div(buf.rhs, g);
    buf.slack_form = None;
    buf.slack_violated = false;
    let fits = |v: i128| i64::try_from(v).ok();
    let mut slacks: Option<Vec<(ConstraintId, i64)>> = None;
    if !buf.slacks.is_empty() {
        buf.slack_violated = buf.conflicting(ctx, read);
        slacks = buf
            .slacks
            .iter()
            .map(|t| Some((t.row, fits(t.coeff)?)))
            .collect();
    }
    let substitution = if buf.record {
        buf.slacks
            .iter()
            .map(|t| {
                (
                    CutBuffers::definition_row(t.bits, t.coeff < 0),
                    t.coeff.abs() as i64,
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let substituted = !buf.slacks.is_empty();
    buf.add_slack_rows(ctx, 1, read)?;
    buf.slacks.clear();
    let (mut row_saturate, mut row_divisor) = (false, 1);
    if substituted {
        row_saturate = buf.saturate()?;
        let mut g = 0;
        for &j in &buf.dirty {
            g = gcd(g, buf.coeff[j.0 as usize]);
        }
        if g > 1 {
            buf.rounded |= buf.rhs.rem_euclid(g) != 0;
            for &j in &buf.dirty {
                buf.coeff[j.0 as usize] /= g;
            }
            buf.resync();
            buf.rhs = ceil_div(buf.rhs, g);
            row_divisor = g as i64;
        }
    }
    let row = buf.row()?;
    let min: i64 = row.terms.iter().map(|&(_, c)| c.min(0)).sum();
    // A row every point of the box satisfies teaches nothing.
    if min >= row.rhs {
        return None;
    }
    // The slack form: the row times what it was divided by after the
    // substitution, less each slack's row. The rounding of that division and
    // the saturation only strengthen it.
    if let Some(slacks) = slacks {
        let scale = i128::from(row_divisor);
        for &j in &buf.dirty {
            buf.coeff[j.0 as usize] *= scale;
        }
        buf.resync();
        buf.rhs *= scale;
        for &(e, g) in &slacks {
            let g = i128::from(g);
            *read += ctx.matrix.row_len(e) as u64;
            for (k, a) in ctx.matrix.row(e) {
                buf.add(k, -g * i128::from(a))?;
            }
            buf.add_rhs(-g * i128::from(ctx.matrix.rhs(e)))?;
        }
        let terms: Option<Vec<(VarId, i64)>> = buf
            .dirty
            .iter()
            .filter(|&&j| buf.coeff[j.0 as usize] != 0)
            .map(|&j| Some((j, fits(buf.coeff[j.0 as usize])?)))
            .collect();
        if let (Some(mut terms), Some(rhs)) = (terms, fits(buf.rhs)) {
            terms.sort_unstable_by_key(|&(j, _)| j);
            buf.slack_form = Some(SlackForm {
                terms,
                slacks,
                rhs,
                scale: row_divisor,
                explicit_bounds_only: false,
            });
        }
    }
    Some(Finished {
        row,
        divisor: g as i64,
        substitution,
        row_saturate,
        row_divisor,
    })
}

/// Analyse the conflict on `conflict_c` by cutting planes, as RoundingSat does
/// (see the module documentation), and return the learned row. When
/// `ctx.record`, `chain` receives every resolvent in order, each with its
/// derivation from the one before, after the slack definitions it needs; the
/// first constraint of the chain takes position `first` in the solver's log,
/// and the last is the row returned. `None` when the conflict is not one the
/// analysis reads, an intermediate value overflows, nothing is resolved, or the
/// result is not violated.
#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_integer(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    groups: &mut Propagators,
    ticks: &mut TickCounter,
    first: usize,
    chain: &mut Chain,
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
        "[CUT] conflict C{} {:?}: {} constraints, learned {:?}",
        conflict_c.0,
        kind,
        chain.len(),
        result
    );
    crate::charge_span!(ticks, CUT_ALPHA * read, "integer_analysis", items = read);
    let walked = buf.walked;
    crate::charge_span!(ticks, CUT_TRAIL_ALPHA * walked, "cut_trail", items = walked);
    let saturated = buf.saturated;
    crate::charge_span!(
        ticks,
        CUT_SATURATE_ALPHA * saturated,
        "cut_saturate",
        items = saturated
    );
    result
}

/// Whether the resolvent's literal on `k` is false.
fn false_in_resolvent(ctx: &CutContext<'_>, buf: &CutBuffers, k: VarId) -> bool {
    let c = buf.coeff[k.0 as usize];
    // A positive coefficient is the literal `x_k`, false at 0.
    c != 0 && buf.known(ctx, k) == Some(c < 0)
}

/// The statuses of a false literal at the resolvent's degree.
const STATUS_POSITIVE_AT_DEGREE: u8 = 2;
const STATUS_NEGATIVE_AT_DEGREE: u8 = 4;

/// What the row pass of minimization reads of `k`: 0 unless the resolvent's
/// literal on it is false; else its sign (1 for `x_k`, 3 for its negation),
/// plus 1 when its coefficient is at least `degree`.
fn row_status(ctx: &CutContext<'_>, buf: &CutBuffers, k: VarId, degree: i128) -> u8 {
    if !false_in_resolvent(ctx, buf, k) {
        return 0;
    }
    let c = buf.coeff[k.0 as usize];
    let base = if c > 0 { 1 } else { 3 };
    base + u8::from(c.abs() >= degree)
}

/// Whether the resolvent's literal on `k` is false and its coefficient is at
/// least `degree`: adding to it changes nothing once saturated.
fn at_degree(ctx: &CutContext<'_>, buf: &CutBuffers, k: VarId, degree: i128) -> bool {
    false_in_resolvent(ctx, buf, k) && buf.coeff[k.0 as usize].abs() >= degree
}

/// The degree of the resolvent as [`CutBuffers::saturate`] reads it, when
/// positive.
fn resolvent_degree(buf: &CutBuffers) -> Option<i128> {
    let degree = buf.degree();
    (degree > 0).then_some(degree)
}

/// The reason row of the trail literal on `j`, as [`Minimizer::clausal_reason`]
/// reads it: the row and whether it is its `≤` side, what the literals left
/// out of a clausal reason may sum to at most, and the range in
/// [`Minimizer::reason_lits`] of the row's literals fixed before it
/// propagated `j`. `None` when the side is an inequality's `≤` side, or `j`
/// has no reason row. It reads only the trail, which the analysis does not
/// change, so it is read once per analysis.
#[derive(Clone, Copy, Debug)]
struct ReasonRow {
    row: ConstraintId,
    le: bool,
    excess: i128,
    start: u32,
    len: u32,
}

/// Read the reason row of `j` (see [`ReasonRow`]), appending its literals
/// fixed before it propagated `j` to `lits`, heaviest first, then by variable:
/// each with its weight and the value that makes it false.
fn reason_row(
    j: VarId,
    ctx: &CutContext<'_>,
    lits: &mut Vec<(i128, VarId, bool)>,
    read: &mut u64,
) -> Option<ReasonRow> {
    // An implicit zero propagates from its cause, through the cause's row,
    // unless a propagator pushed it to the trail first.
    let pos = placed(ctx, j)?.0?;
    let (e, antecedent_end) = if ctx.trail.position(j) == Some(pos) {
        let Reason::Propagated {
            constraint,
            antecedent_end,
            ..
        } = ctx.trail.reason(j)
        else {
            return None;
        };
        (constraint, antecedent_end as usize)
    } else {
        let (_, _, c) = implicit_cause(ctx, j)?;
        (c, pos + 1)
    };
    let v = value(ctx, j)?;
    let matrix = ctx.matrix;
    *read += matrix.row_len(e) as u64;
    let a_j = matrix.row(e).find(|&(k, _)| k == j)?.1;
    let side: i128 = if (a_j > 0) == v { 1 } else { -1 };
    if side < 0 && !matrix.is_equality(e) {
        return None;
    }
    let mut b = side * i128::from(matrix.rhs(e));
    let mut others = 0i128;
    let start = lits.len();
    for (k, a) in matrix.row(e) {
        let d = side * i128::from(a);
        if d < 0 {
            b -= d;
        }
        if k == j || d == 0 {
            continue;
        }
        others += d.abs();
        if fixed_before(ctx, k, antecedent_end) {
            lits.push((d.abs(), k, d < 0));
        }
    }
    lits[start..].sort_unstable_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
    Some(ReasonRow {
        row: e,
        le: side < 0,
        excess: others - b,
        start: start as u32,
        len: (lits.len() - start) as u32,
    })
}

/// A literal whose clausal reason the search is reading: its variable, where
/// its reason starts in [`Minimizer::arena`], and the next literal to read.
#[derive(Clone, Copy, Debug)]
struct Frame {
    var: VarId,
    start: usize,
    cursor: usize,
}

/// A failure nothing can lift ([`Minimizer::blocker`]).
const NO_BLOCKER: u32 = u32::MAX;

/// The end of a list of [`Minimizer::edges`].
const NO_EDGE: u32 = u32::MAX;

/// The change lists of [`CutBuffers::changed`]: the pass along reasons, and
/// the pass through rows.
const CHANGED_REASONS: usize = 0;
const CHANGED_ROWS: usize = 1;

/// Reusable state of clause minimization.
#[derive(Default)]
pub(crate) struct Minimizer {
    /// Variables whose literal is redundant, or is not, for the clause at hand.
    redundant: StampSet<u32>,
    failed: StampSet<u32>,
    /// Literals found not redundant earlier in the analysis, and for each the
    /// literal that stopped its search (`NO_BLOCKER`: none can let it
    /// through). A literal of the walk's past keeps its reason, so the failure
    /// stands while that literal is neither at the degree nor redundant
    /// ([`Minimizer::still_fails`]).
    held: StampSet<u32>,
    blocker: Vec<u32>,
    /// For each blocker in `blocked`, the first of the literals it stopped,
    /// as a list in `edges` (`(literal, next)`): a literal whose blocker has
    /// changed since is skipped as the list is read. Kept for the analysis.
    first_blocked: Vec<u32>,
    blocked: StampSet<u32>,
    edges: Vec<(u32, u32)>,
    /// Whether the next call of each pass is the analysis's first, which
    /// reads every literal of the resolvent; and the degree each pass last
    /// read the resolvent at.
    fresh: bool,
    fresh_rows: bool,
    last_degree: i128,
    last_degree_rows: i128,
    /// The literals of the resolvent a call of the pass along reasons reads,
    /// by their position in it; the variables whose failures it has looked
    /// past; the literals found redundant since the call last looked.
    work: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32)>>,
    in_work: StampSet<u32>,
    visited: StampSet<u32>,
    climb: Vec<VarId>,
    settled: Vec<VarId>,
    /// The sum of the column degrees of the literals whose `status` is at
    /// the degree ([`remove_through_rows`]).
    at_weight: u64,
    /// The literals [`Minimizer::still_fails`] passed through.
    chain: Vec<VarId>,
    /// Variables queued for removal.
    queued: StampSet<u32>,
    /// The clausal reason of the variable being removed.
    in_reason: StampSet<u32>,
    /// The clausal reason of each redundant variable: its range in `sets`,
    /// its row and side.
    reason_of: Vec<(u32, u32, ConstraintId, bool)>,
    sets: Vec<VarId>,
    /// The reasons the search is reading, as a stack.
    arena: Vec<VarId>,
    stack: Vec<Frame>,
    /// The row and side of each frame's reason, parallel to `stack`.
    rows: Vec<(ConstraintId, bool)>,
    scratch: Vec<(i128, bool, VarId)>,
    /// Literals to remove, latest on the trail first.
    heap: std::collections::BinaryHeap<(usize, VarId)>,
    /// The literals through whose rows [`remove_through_rows`] looks, and
    /// the row sides it has read.
    candidates: Vec<VarId>,
    /// The false literals of the resolvent at its degree, the other way in.
    at_degree: Vec<VarId>,
    rows_seen: StampSet<u32>,
    /// For each row side in `weighed` (`2e`, `2e + 1` for the `≤` side of
    /// equality `e`), the weight its literals that are false literals of
    /// the resolvent at its degree, with the resolvent's sign, hold of it,
    /// as `status` reads them; the others hold 0. Kept with `status`.
    weight: Vec<i128>,
    weighed: StampSet<u32>,
    /// For each row side in `sides_read`, what its other literals can spare
    /// above its degree (`Σ|a| − b`) and its largest coefficient: a row
    /// whose held weight and largest coefficient do not exceed what it can
    /// spare implies no literal. Read once per analysis.
    spare: Vec<(i128, i128)>,
    sides_read: StampSet<u32>,
    /// Variables a removal changed: the next pass reads the rows through
    /// them.
    recheck: StampSet<u32>,
    /// What [`remove_through_rows`] last read of each literal of the
    /// resolvent ([`row_status`]), for the variables in `statused`; the
    /// others read 0. Kept for one analysis: a row whose literals all read
    /// as they did is not read again.
    status: Vec<u8>,
    statused: StampSet<u32>,
    /// The reason row of each variable in `reasoned` (`None`: it has none),
    /// read once per analysis.
    reason_rows: Vec<Option<ReasonRow>>,
    reasoned: StampSet<u32>,
    /// The literals of the reason rows read, ranges of [`ReasonRow`].
    reason_lits: Vec<(i128, VarId, bool)>,
    /// The literals a row could imply false, with their weights.
    implied: Vec<(VarId, i128)>,
    /// The degree of the resolvent being minimized.
    degree: i128,
    /// Literals removed from resolvents, over all analyses.
    pub(crate) removed: u64,
}

impl Minimizer {
    /// Forget what the row pass read, for a new analysis.
    fn begin_analysis(&mut self) {
        self.blocked.clear();
        self.edges.clear();
        self.fresh = true;
        self.fresh_rows = true;
        self.at_weight = 0;
        self.weighed.clear();
        self.sides_read.clear();
        self.recheck.clear();
        self.held.clear();
        self.statused.clear();
        self.reasoned.clear();
        self.reason_lits.clear();
    }

    fn reset(&mut self, num_vars: usize) {
        if self.redundant.len() < num_vars {
            self.redundant.resize(num_vars);
            self.failed.resize(num_vars);
            self.queued.resize(num_vars);
            self.in_reason.resize(num_vars);
            self.reason_of
                .resize(num_vars, (0, 0, ConstraintId(u32::MAX), false));
        }
        if self.held.len() < num_vars {
            self.held.resize(num_vars);
            self.blocker.resize(num_vars, NO_BLOCKER);
            self.first_blocked.resize(num_vars, NO_EDGE);
            self.blocked.resize(num_vars);
            self.in_work.resize(num_vars);
            self.visited.resize(num_vars);
        }
        if self.reason_rows.len() < num_vars {
            self.reason_rows.resize(num_vars, None);
            self.reasoned.resize(num_vars);
        }
        self.redundant.clear();
        self.failed.clear();
        self.queued.clear();
        self.sets.clear();
        self.heap.clear();
        self.work.clear();
        self.in_work.clear();
        self.visited.clear();
        self.settled.clear();
    }

    /// Record that the literal of the frame on top of the stack is redundant.
    fn settle(&mut self, frame: Frame, row: (ConstraintId, bool)) {
        let start = self.sets.len() as u32;
        self.sets.extend_from_slice(&self.arena[frame.start..]);
        let len = self.sets.len() as u32 - start;
        self.reason_of[frame.var.0 as usize] = (start, len, row.0, row.1);
        self.redundant.insert(frame.var.0 as usize);
        self.settled.push(frame.var);
        self.arena.truncate(frame.start);
    }

    /// The clausal reason of the trail literal on `j` (§9.5): a smallest set,
    /// chosen greedily, of the literals of its reason row that were false
    /// before the row propagated `j` and that alone make the row propagate it.
    /// Taken by decreasing coefficient, literals at the resolvent's degree
    /// first among equals, then by variable, so that a literal the propagation
    /// did not need never enters (in `3x + 3y + z + w ≥ 5`, `x = 0` alone
    /// forces `y`). Appends the variables of the set to `arena` (each literal
    /// is the false one of its variable) and returns the row and whether it is
    /// its `≤` side, or `None` when the side is an inequality's `≤` side or
    /// the row alone does not propagate `j`. A row a propagator owns is read
    /// like any other: `ctx.matrix` keeps it in full, and a propagator records
    /// the trail end at its fixing as a row does, so the test that the row
    /// alone propagates `j` holds for its fixings too. The row is read once
    /// per analysis ([`ReasonRow`]); which of its literals are false in the
    /// resolvent's past, and which are at its degree, is read at each call.
    fn clausal_reason(
        &mut self,
        j: VarId,
        ctx: &CutContext<'_>,
        buf: &CutBuffers,
        read: &mut u64,
    ) -> Option<(ConstraintId, bool)> {
        let i = j.0 as usize;
        if self.reasoned.insert(i) {
            self.reason_rows[i] = reason_row(j, ctx, &mut self.reason_lits, read);
        }
        let r = self.reason_rows[i]?;
        let lits = &self.reason_lits[r.start as usize..(r.start + r.len) as usize];
        let mut sum = 0i128;
        let mut at = 0;
        // By groups of equal weight: those at the degree, then the others.
        while at < lits.len() && sum <= r.excess {
            let w = lits[at].0;
            let end = at + lits[at..].iter().take_while(|x| x.0 == w).count();
            *read += (end - at) as u64;
            for first in [true, false] {
                for &(_, k, falsified_by) in &lits[at..end] {
                    if sum > r.excess {
                        break;
                    }
                    if buf.known(ctx, k) == Some(falsified_by)
                        && at_degree(ctx, buf, k, self.degree) == first
                    {
                        sum += w;
                        self.arena.push(k);
                    }
                }
            }
            at = end;
        }
        (sum > r.excess).then_some((r.row, r.le))
    }

    /// Record that `var`'s search stopped at `blocker`.
    fn hold(&mut self, var: VarId, blocker: u32) {
        self.held.insert(var.0 as usize);
        self.blocker[var.0 as usize] = blocker;
        if blocker != NO_BLOCKER {
            let b = blocker as usize;
            let next = if self.blocked.insert(b) {
                NO_EDGE
            } else {
                self.first_blocked[b]
            };
            self.first_blocked[b] = self.edges.len() as u32;
            self.edges.push((var.0, next));
        }
    }

    /// Queue the literal of the resolvent on `j` for this call.
    fn enqueue(&mut self, j: VarId, buf: &CutBuffers) {
        if self.in_work.insert(j.0 as usize) {
            self.work
                .push(std::cmp::Reverse((buf.dirty_at[j.0 as usize], j.0)));
        }
    }

    /// `t` is at the degree or redundant: queue every literal of the
    /// resolvent whose kept failure passes through it, after position
    /// `after` in the resolvent when given (the call has read those before).
    fn climb_from(&mut self, t: VarId, after: Option<u32>, buf: &CutBuffers, read: &mut u64) {
        self.climb.clear();
        self.climb.push(t);
        while let Some(x) = self.climb.pop() {
            if !self.blocked.contains(x.0 as usize) {
                continue;
            }
            let mut e = self.first_blocked[x.0 as usize];
            while e != NO_EDGE {
                let (v, next) = self.edges[e as usize];
                e = next;
                *read += 1;
                let vi = v as usize;
                if !self.held.contains(vi) || self.blocker[vi] != x.0 || !self.visited.insert(vi) {
                    continue;
                }
                if buf.in_dirty.contains(vi) && after.is_none_or(|p| buf.dirty_at[vi] > p) {
                    self.enqueue(VarId(v), buf);
                }
                self.climb.push(VarId(v));
            }
        }
    }

    /// Whether an earlier failure of `var` in this analysis still stands: the
    /// literal that stopped its search is not at the degree, and itself still
    /// fails, or has nothing that can let it through. The search keeps the
    /// clausal reason it read then, so another reason the row could give now
    /// is not tried. Blockers lie earlier on the trail, so the chain ends.
    /// With `mark`, a chain that stands is recorded as failed for the rest of
    /// the call; without it, nothing is recorded, so a later check reads the
    /// chain afresh (a literal found redundant since may let it through).
    fn still_fails(
        &mut self,
        var: VarId,
        ctx: &CutContext<'_>,
        buf: &CutBuffers,
        read: &mut u64,
        mark: bool,
    ) -> bool {
        self.chain.clear();
        let mut v = var;
        let stands = loop {
            if self.failed.contains(v.0 as usize) {
                break true;
            }
            if !self.held.contains(v.0 as usize) {
                break false;
            }
            self.chain.push(v);
            let b = self.blocker[v.0 as usize];
            if b == NO_BLOCKER {
                break true;
            }
            *read += 1;
            let b = VarId(b);
            if at_degree(ctx, buf, b, self.degree) || self.redundant.contains(b.0 as usize) {
                break false;
            }
            v = b;
        };
        if stands && mark {
            for &v in &self.chain {
                self.failed.insert(v.0 as usize);
            }
        }
        stands
    }

    /// Whether the trail literal on `top` is redundant in the resolvent: every
    /// literal of its clausal reason is a false literal of the resolvent at its
    /// degree, or redundant itself, as in MiniSat's recursive minimization
    /// (where every literal of a clause is at the degree). The search is depth first along
    /// reasons, which lie earlier on the trail.
    fn is_redundant(
        &mut self,
        top: VarId,
        ctx: &CutContext<'_>,
        buf: &CutBuffers,
        read: &mut u64,
    ) -> bool {
        if self.redundant.contains(top.0 as usize) {
            return true;
        }
        // A literal of the resolvent whose failure stands is not marked: the
        // check is the same whether or not a call reads it, so a pass may
        // read only the literals whose failure can have lifted.
        if self.still_fails(top, ctx, buf, read, false) {
            return false;
        }
        self.arena.clear();
        self.stack.clear();
        self.rows.clear();
        match self.clausal_reason(top, ctx, buf, read) {
            Some(row) => self.rows.push(row),
            None => {
                self.failed.insert(top.0 as usize);
                self.hold(top, NO_BLOCKER);
                return false;
            }
        }
        self.stack.push(Frame {
            var: top,
            start: 0,
            cursor: 0,
        });
        while let Some(frame) = self.stack.last_mut() {
            if frame.cursor == self.arena.len() {
                let frame = self.stack.pop().expect("a frame");
                let row = self.rows.pop().expect("a row");
                self.settle(frame, row);
                continue;
            }
            let k = self.arena[frame.cursor];
            frame.cursor += 1;
            if at_degree(ctx, buf, k, self.degree) || self.redundant.contains(k.0 as usize) {
                continue;
            }
            let start = self.arena.len();
            let row = if trail_rank(ctx, k).is_none() {
                self.hold(k, NO_BLOCKER);
                None
            } else if self.still_fails(k, ctx, buf, read, true) {
                None
            } else {
                let row = self.clausal_reason(k, ctx, buf, read);
                if row.is_none() {
                    self.hold(k, NO_BLOCKER);
                }
                row
            };
            match row {
                Some(row) => {
                    self.rows.push(row);
                    self.stack.push(Frame {
                        var: k,
                        start,
                        cursor: start,
                    });
                }
                None => {
                    self.failed.insert(k.0 as usize);
                    let mut blocker = k;
                    for i in (0..self.stack.len()).rev() {
                        let f = self.stack[i].var;
                        self.failed.insert(f.0 as usize);
                        self.hold(f, blocker.0);
                        blocker = f;
                    }
                    self.arena.clear();
                    self.stack.clear();
                    return false;
                }
            }
        }
        true
    }
}

/// Minimize the resolvent (`--cut-minimize`, §9.5): remove every false
/// literal whose clausal reason is made of false literals at the resolvent's
/// degree or of literals redundant themselves, recursively, as MiniSat
/// minimizes a learned clause. Each removal resolves the literal against its
/// clausal reason, which a step derives from the reason row by weakening the
/// other literals, dividing by the degree left, and saturating; what it adds to
/// the literals at the degree, saturation takes off again, so the resolvent
/// only loses the literal. The literals are removed latest on the trail first,
/// so that each is resolved once with the coefficient it has gathered. A
/// resolvent whose every false literal is redundant is left as it is. Returns
/// whether a literal was removed; the resolvent then needs saturating.
fn minimize(
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    steps: &mut Vec<DerivationStep<CutRow>>,
    ticks: &mut TickCounter,
) -> Option<bool> {
    let Some(degree) = resolvent_degree(buf) else {
        return Some(false);
    };
    let mut m = std::mem::take(&mut buf.minimizer);
    m.degree = degree;
    let along_reasons = {
        crate::trace_scope!("cut_minimize_reasons");
        let mut read = 0;
        let r = minimize_with(&mut m, ctx, buf, steps, &mut read);
        crate::charge_span!(
            ticks,
            CUT_MINIMIZE_REASONS_ALPHA * read,
            "cut_minimize_reasons",
            items = read
        );
        r
    };
    let along_rows = along_reasons.and_then(|r| {
        if ctx.minimize == ClauseMinimization::StepReasons {
            return Some(r);
        }
        crate::trace_scope!("cut_minimize_rows");
        let mut read = 0;
        let s = remove_through_rows(&mut m, ctx, buf, steps, &mut read);
        crate::charge_span!(
            ticks,
            CUT_MINIMIZE_ROWS_ALPHA * read,
            "cut_minimize_rows",
            items = read
        );
        Some(r | s?)
    });
    buf.minimizer = m;
    along_rows
}

/// What a literal of status `status` ([`row_status`]) holds of a row side
/// in which its coefficient is `d`: `|d|` when it is a false literal of the
/// resolvent at its degree with the row's sign, else 0.
fn held_weight(status: u8, d: i128) -> i128 {
    let same = match status {
        STATUS_POSITIVE_AT_DEGREE => d > 0,
        STATUS_NEGATIVE_AT_DEGREE => d < 0,
        _ => false,
    };
    if same { d.abs() } else { 0 }
}

impl Minimizer {
    /// The status the row pass last recorded for `k` in this analysis (0
    /// when none), recording it.
    fn status_of(&mut self, k: VarId) -> u8 {
        if self.statused.insert(k.0 as usize) {
            self.status[k.0 as usize] = 0;
        }
        self.status[k.0 as usize]
    }

    /// Record that `k`'s status went from `before` to `now`, in the held
    /// weight of every row side through it.
    fn restatus(&mut self, ctx: &CutContext<'_>, k: VarId, before: u8, now: u8, read: &mut u64) {
        self.status[k.0 as usize] = now;
        let at = |s| s == STATUS_POSITIVE_AT_DEGREE || s == STATUS_NEGATIVE_AT_DEGREE;
        if !at(before) && !at(now) {
            return;
        }
        if at(before) != at(now) {
            let w = ctx.var_index.degree(k);
            if at(now) {
                self.at_weight += w;
            } else {
                self.at_weight -= w;
            }
        }
        *read += ctx.var_index.degree(k);
        for (e, a) in ctx.var_index.constraints_of_with_coeff(k) {
            for side in [1i128, -1] {
                if side < 0 && !ctx.matrix.is_equality(e) {
                    continue;
                }
                let d = side * i128::from(a);
                let delta = held_weight(now, d) - held_weight(before, d);
                if delta != 0 {
                    let i = 2 * e.0 as usize + usize::from(side < 0);
                    if self.weighed.insert(i) {
                        self.weight[i] = 0;
                    }
                    self.weight[i] += delta;
                }
            }
        }
    }

    /// What side `side` of row `e` can spare above its degree, and its
    /// largest coefficient ([`Minimizer::spare`]).
    fn spare(
        &mut self,
        ctx: &CutContext<'_>,
        e: ConstraintId,
        side: i128,
        read: &mut u64,
    ) -> (i128, i128) {
        let i = 2 * e.0 as usize + usize::from(side < 0);
        if self.sides_read.insert(i) {
            let matrix = ctx.matrix;
            *read += matrix.row_len(e) as u64;
            let mut b = side * i128::from(matrix.rhs(e));
            let (mut total, mut largest) = (0i128, 0i128);
            for (_, a) in matrix.row(e) {
                let d = side * i128::from(a);
                if d < 0 {
                    b -= d;
                }
                total += d.abs();
                largest = largest.max(d.abs());
            }
            self.spare[i] = (total - b, largest);
        }
        self.spare[i]
    }
}

/// Remove, one at a time, each false literal `ℓ` of the resolvent that some
/// row implies false from false literals of the
/// resolvent at its degree: the row's literal on `ℓ`'s variable is the true
/// one, and its literals at the degree outweigh what the row can spare. The
/// row need not be `ℓ`'s reason on the trail, nor precede it; each removal
/// reads the resolvent as the removals before it left it, so no literal is
/// removed through itself. Returns whether a literal was removed.
fn remove_through_rows(
    m: &mut Minimizer,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    steps: &mut Vec<DerivationStep<CutRow>>,
    read: &mut u64,
) -> Option<bool> {
    let matrix = ctx.matrix;
    let degree = m.degree;
    let mut any = false;
    let sides = 2 * matrix.num_constraints();
    if m.rows_seen.len() < sides {
        m.rows_seen.resize(sides);
        m.weighed.resize(sides);
        m.weight.resize(sides, 0);
        m.sides_read.resize(sides);
        m.spare.resize(sides, (0, 0));
    }
    m.rows_seen.clear();
    // What a row can remove depends only on the status of its literals in
    // the resolvent (`row_status`): a row none of whose literals changed
    // status since the last pass of this analysis reads as it did then, and
    // removed nothing then, or the literals of that removal would be
    // rechecked. So the rows through the literals whose status changed are
    // all the rows that can. Of those, a row reads in full only when what
    // its literals at the degree hold of it, kept up to date as statuses
    // change, and its largest coefficient exceed what it can spare: else it
    // implies no literal.
    let n = ctx.crisp.len();
    if m.status.len() < n {
        m.status.resize(n, 0);
        m.statused.resize(n);
        m.recheck.resize(n);
    }
    m.candidates.clear();
    m.at_degree.clear();
    let mut through_changed = 0u64;
    // A literal's status changes only with its coefficient, its value as
    // the analysis knows it, or the degree: after the analysis's first pass
    // and at an unchanged degree, the literals logged as changed are all
    // the pass need read, in the resolvent's order.
    let mut changed = std::mem::take(&mut buf.changed[CHANGED_ROWS]);
    buf.in_changed[CHANGED_ROWS].clear();
    let last = std::mem::replace(&mut m.last_degree_rows, degree);
    let every = std::mem::take(&mut m.fresh_rows) || degree != last;
    if every {
        changed.clear();
        changed.extend_from_slice(&buf.dirty);
    } else {
        changed.retain(|&k| buf.in_dirty.contains(k.0 as usize));
        changed.sort_unstable_by_key(|&k| buf.dirty_at[k.0 as usize]);
    }
    *read += changed.len() as u64;
    for &k in &changed {
        // A column this analysis created is in no row of the index yet.
        if ctx.is_new(k) {
            continue;
        }
        let now = row_status(ctx, buf, k, degree);
        let before = m.status_of(k);
        if now != before {
            m.restatus(ctx, k, before, now, read);
        }
        if now != before || m.recheck.contains(k.0 as usize) {
            m.candidates.push(k);
            through_changed += 2 * ctx.var_index.degree(k);
        }
        if every && (now == STATUS_POSITIVE_AT_DEGREE || now == STATUS_NEGATIVE_AT_DEGREE) {
            m.at_degree.push(k);
        }
    }
    changed.clear();
    buf.changed[CHANGED_ROWS] = changed;
    m.recheck.clear();
    // A row that can remove has weight, so it holds a false literal of the
    // resolvent at its degree with the resolvent's sign: the rows through
    // those literals, on that side, are also all the rows that can. The
    // pass takes the shorter list of columns.
    let changed = through_changed < m.at_weight;
    if !changed && !every {
        *read += buf.dirty.len() as u64;
        for &k in &buf.dirty {
            if !ctx.is_new(k) && m.statused.contains(k.0 as usize) {
                let s = m.status[k.0 as usize];
                if s == STATUS_POSITIVE_AT_DEGREE || s == STATUS_NEGATIVE_AT_DEGREE {
                    m.at_degree.push(k);
                }
            }
        }
    }
    if !changed {
        std::mem::swap(&mut m.candidates, &mut m.at_degree);
    }
    for c in 0..m.candidates.len() {
        let t = m.candidates[c];
        let negative = buf.coeff[t.0 as usize] < 0;
        *read += ctx.var_index.degree(t);
        for (e, a) in ctx.var_index.constraints_of_with_coeff(t) {
            for side in [1i128, -1] {
                if side < 0 && !matrix.is_equality(e) {
                    continue;
                }
                if !changed && negative != (side * i128::from(a) < 0) {
                    continue;
                }
                let key = 2 * e.0 as usize + usize::from(side < 0);
                if !m.rows_seen.insert(key) {
                    continue;
                }
                *read += 1;
                let held_now = if m.weighed.contains(key) {
                    m.weight[key]
                } else {
                    0
                };
                if held_now == 0 {
                    continue;
                }
                let (spare, largest) = m.spare(ctx, e, side, read);
                if held_now + largest <= spare {
                    continue;
                }
                *read += matrix.row_len(e) as u64;
                // One pass: what the row can spare above its degree, what its
                // literals at the resolvent's degree hold of it, and the
                // literals it could imply false (its literal true, the
                // resolvent's false). A variable outside the resolvent is
                // neither, so its value is not read.
                let mut b = side * i128::from(matrix.rhs(e));
                let (mut total, mut held) = (0i128, 0i128);
                m.implied.clear();
                for (k, a) in matrix.row(e) {
                    let d = side * i128::from(a);
                    if d < 0 {
                        b -= d;
                    }
                    total += d.abs();
                    let c = buf.coeff[k.0 as usize];
                    if c == 0 || d == 0 {
                        continue;
                    }
                    // Both false: the same literal; opposite: the row's true.
                    let same = (c < 0) == (d < 0);
                    if buf.known(ctx, k) != Some(c < 0) {
                        continue;
                    }
                    if same {
                        if c.abs() >= degree {
                            held += d.abs();
                        }
                    } else {
                        m.implied.push((k, d.abs()));
                    }
                }
                // A row that removes a literal holds false literals of the
                // resolvent at its degree, with the resolvent's sign.
                if held == 0 {
                    continue;
                }
                // The first literal the row implies false.
                let Some(&(l, d_l)) = m.implied.iter().find(|&&(_, d)| held > total - d - b) else {
                    continue;
                };
                // Its clausal reason: the literals at the degree, largest
                // first, until they outweigh the rest.
                let excess = total - d_l - b;
                m.scratch.clear();
                for (k, a) in matrix.row(e) {
                    let d = side * i128::from(a);
                    if d != 0 && buf.known(ctx, k) == Some(d < 0) && at_degree(ctx, buf, k, degree)
                    {
                        m.scratch.push((d.abs(), true, k));
                    }
                }
                m.scratch
                    .sort_unstable_by(|x, y| y.0.cmp(&x.0).then(x.2.cmp(&y.2)));
                m.arena.clear();
                let mut sum = 0i128;
                for &(w, _, k) in &m.scratch {
                    if sum > excess {
                        break;
                    }
                    sum += w;
                    m.arena.push(k);
                }
                debug_assert!(sum > excess, "the row implies the literal");
                // Its value where the resolvent reads it, as for the reason's
                // literals: with implicit zeros a column can be 0 there and 1
                // on the trail.
                let v = buf.known(ctx, l)?;
                let times = buf.coeff[l.0 as usize].abs();
                buf.lits.clear();
                buf.rslacks.clear();
                buf.lits.push((l, !v, 1));
                m.in_reason.clear();
                for i in 0..m.arena.len() {
                    let k = m.arena[i];
                    let negated = buf.known(ctx, k) == Some(true);
                    buf.lits.push((k, negated, 1));
                    m.in_reason.insert(k.0 as usize);
                }
                buf.add_reason(times, 1)?;
                debug_assert_eq!(buf.coeff[l.0 as usize], 0, "the literal must cancel");
                // The rows read after this removal read these literals as it
                // left them: the next pass rereads the rows through them.
                for i in 0..=m.arena.len() {
                    let k = if i == 0 { l } else { m.arena[i - 1] };
                    if ctx.is_new(k) {
                        continue;
                    }
                    let before = m.status_of(k);
                    let now = row_status(ctx, buf, k, degree);
                    m.restatus(ctx, k, before, now, read);
                    m.recheck.insert(k.0 as usize);
                }
                if ctx.record {
                    steps.push(clause_step(ctx, e, side < 0, l, times, &m.in_reason));
                }
                m.removed += 1;
                any = true;
            }
        }
    }
    buf.rounded |= any;
    Some(any)
}

/// The step that derives `times` the clause `ℓ' ∨ S` from side `le_side` of
/// row `e`, `ℓ'` its literal on `l` and `S` its literals in `in_reason`:
/// weaken every other literal, divide by the degree left, saturate.
fn clause_step(
    ctx: &CutContext<'_>,
    e: ConstraintId,
    le_side: bool,
    l: VarId,
    times: i128,
    in_reason: &StampSet<u32>,
) -> DerivationStep<CutRow> {
    // Proof-only work: not charged (docs/VERIPB.md, "Keep proof-only work off
    // normal runs"), so a run with proof logging follows the same trajectory.
    let side: i128 = if le_side { -1 } else { 1 };
    let mut step = DerivationStep::of_row(CutRow::Row(e), le_side, times as i64);
    let mut b = side * i128::from(ctx.matrix.rhs(e));
    for (k, a) in ctx.matrix.row(e) {
        let d = side * i128::from(a);
        if d < 0 {
            b -= d;
        }
        if k == l || d == 0 || in_reason.contains(k.0 as usize) {
            continue;
        }
        step.axioms.push((k, d < 0, d.abs() as i64));
        b -= d.abs();
    }
    debug_assert!(b > 0, "the reason propagates");
    step.pivot = b as i64;
    step.saturate = true;
    step.saturation = Saturation {
        degree: 1,
        slacks: Vec::new(),
    };
    step
}

fn minimize_with(
    m: &mut Minimizer,
    ctx: &CutContext<'_>,
    buf: &mut CutBuffers,
    steps: &mut Vec<DerivationStep<CutRow>>,
    read: &mut u64,
) -> Option<bool> {
    m.reset(buf.coeff.len());
    let degree = m.degree;
    let last = std::mem::replace(&mut m.last_degree, degree);
    let mut changed = std::mem::take(&mut buf.changed[CHANGED_REASONS]);
    buf.in_changed[CHANGED_REASONS].clear();
    let mut literals = None;
    if std::mem::take(&mut m.fresh) {
        // The first call reads every literal.
        let mut count = 0usize;
        *read += buf.dirty.len() as u64;
        for i in 0..buf.dirty.len() {
            let j = buf.dirty[i];
            if !false_in_resolvent(ctx, buf, j) {
                continue;
            }
            count += 1;
            let Some(rank) = trail_rank(ctx, j) else {
                continue;
            };
            if m.is_redundant(j, ctx, buf, read) && m.queued.insert(j.0 as usize) {
                m.heap.push((rank, j));
            }
        }
        literals = Some(count);
    } else {
        // A literal reads as the call before left it unless it changed, or
        // its kept failure passes through a literal now at the degree, or
        // through one this call finds redundant: those are read, in the
        // resolvent's order, which is all a call reading every literal would
        // see differently (its kept failure is not marked).
        let triggered = |t: VarId, m: &mut Minimizer, read: &mut u64| {
            if buf.in_dirty.contains(t.0 as usize) {
                m.enqueue(t, buf);
            }
            if at_degree(ctx, buf, t, degree) {
                m.climb_from(t, None, buf, read);
            }
        };
        *read += changed.len() as u64;
        for &t in &changed {
            triggered(t, m, read);
        }
        if degree < last {
            // Literals the lower degree puts at it.
            *read += buf.dirty.len() as u64;
            for i in 0..buf.dirty.len() {
                let j = buf.dirty[i];
                let c = buf.coeff[j.0 as usize].abs();
                if c >= degree && c < last && false_in_resolvent(ctx, buf, j) {
                    triggered(j, m, read);
                }
            }
        }
        while let Some(std::cmp::Reverse((at, v))) = m.work.pop() {
            let j = VarId(v);
            *read += 1;
            if false_in_resolvent(ctx, buf, j)
                && let Some(rank) = trail_rank(ctx, j)
                && m.is_redundant(j, ctx, buf, read)
                && m.queued.insert(j.0 as usize)
            {
                m.heap.push((rank, j));
            }
            while let Some(x) = m.settled.pop() {
                if buf.in_dirty.contains(x.0 as usize) && buf.dirty_at[x.0 as usize] > at {
                    m.enqueue(x, buf);
                }
                m.climb_from(x, Some(at), buf, read);
            }
        }
    }
    changed.clear();
    buf.changed[CHANGED_REASONS] = changed;
    let removed = m.heap.len();
    if removed == 0 {
        return Some(false);
    }
    let literals = literals.unwrap_or_else(|| {
        *read += buf.dirty.len() as u64;
        buf.dirty
            .iter()
            .filter(|&&j| false_in_resolvent(ctx, buf, j))
            .count()
    });
    if removed == literals {
        // Nothing is removed: the next call reads these literals again, as
        // one reading every literal would.
        while let Some((_, l)) = m.heap.pop() {
            if buf.in_changed[CHANGED_REASONS].insert(l.0 as usize) {
                buf.changed[CHANGED_REASONS].push(l);
            }
        }
        return Some(false);
    }
    m.removed += removed as u64;
    buf.rounded = true;
    while let Some((_, l)) = m.heap.pop() {
        // A literal queued from another's reason need not be a false literal
        // of the resolvent: its other polarity may be there already, and the
        // reasons added since can cancel it or leave it true. It then stays.
        if !false_in_resolvent(ctx, buf, l) {
            continue;
        }
        let times = buf.coeff[l.0 as usize].abs();
        let v = value(ctx, l)?;
        let (start, len, e, le_side) = m.reason_of[l.0 as usize];
        let set = &m.sets[start as usize..(start + len) as usize];
        // The clause `ℓ' ∨ S`, `ℓ'` the literal on `l` the row propagated.
        buf.lits.clear();
        buf.rslacks.clear();
        buf.lits.push((l, !v, 1));
        m.in_reason.clear();
        for &k in set {
            let negated = buf.known(ctx, k) == Some(true);
            buf.lits.push((k, negated, 1));
            m.in_reason.insert(k.0 as usize);
            if m.redundant.contains(k.0 as usize) && m.queued.insert(k.0 as usize) {
                m.heap.push((trail_rank(ctx, k)?, k));
            }
        }
        buf.add_reason(times, 1)?;
        debug_assert_eq!(buf.coeff[l.0 as usize], 0, "the literal must cancel");
        if ctx.record {
            steps.push(clause_step(ctx, e, le_side, l, times, &m.in_reason));
        }
    }
    Some(true)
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
    chain: &mut Chain,
    read: &mut u64,
) -> Option<LearnedRow> {
    buf.reset(ctx.crisp.len(), first);
    buf.record = ctx.record;
    buf.track = ctx.minimize.each_step();
    let explain_seed = buf.seed(conflict_c, kind, ctx, Some(groups), read)?;
    // A propagator's conflict: its named row alone need not be violated, and
    // the propagator adds the rest of the violated combination. Those rows
    // enter the first resolvent's derivation.
    if let ConflictKind::Family {
        family, rule, data, ..
    } = kind
        && explain_seed
    {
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
    }
    let mut pending = std::mem::take(&mut buf.explained);
    if !buf.conflicting(ctx, read) {
        crate::debug_eprintln!("[CUT] the conflict is not violated");
        return None;
    }
    // Saturating before the explanation's rows are summed would misstate the
    // derivation, which adds them to the named row.
    let saturate_conflict = !explain_seed && buf.saturate()?;
    let conflict_saturation = std::mem::take(&mut buf.saturation);
    let seed = buf.derivation.take();
    let rules = Rules {
        full_weakening: false,
        saturate: true,
    };
    let mut previous: Option<(CutRow, bool)> = None;
    let mut resolved = 0usize;
    // The walk reads the resolvent in its past: the trail before the entry
    // it is at, and the entries it kept. Resolving the entry at `pos` keeps
    // the resolvent in conflict there, without it.
    // Past the last entry, `None`: the implicit zeros whose cause is below
    // the walk, each resolved into its cause.
    let from = ctx.walk_from.min(ctx.trail.len());
    let positions = (from..ctx.trail.len()).rev().map(Some);
    for at in positions.chain(std::iter::once(None)) {
        buf.walked += 1;
        buf.cursor = at.map_or(from, |pos| pos + 1);
        // The implicit zeros the entry caused follow it: resolved first.
        buf.file_implicit(ctx, read);
        let mut implicit = Vec::new();
        let implicit_here =
            buf.resolve_implicit_at(at.unwrap_or(from), at.is_none(), ctx, &mut implicit, read)?;
        debug_assert!(
            !implicit_here || buf.conflicting(ctx, read),
            "resolving implicit zeros keeps the conflict"
        );
        let resolved_here = match at.and_then(|pos| resolvable(pos, buf, ctx, Some(groups))) {
            Some(r) => resolve_entry(r, rules, ctx, buf, Some(groups), ticks, read)?,
            None => None,
        };
        match (resolved_here.is_some(), at) {
            (true, Some(pos)) => buf.cursor = pos,
            (false, Some(pos)) => buf.keep_at(pos, ctx),
            _ => {}
        }
        if resolved_here.is_none() && !implicit_here {
            continue;
        }
        // Each reason, weakened and divided, propagates its pivot, so adding
        // it keeps the resolvent in conflict.
        debug_assert!(buf.conflicting(ctx, read), "resolution keeps the conflict");
        let mut steps = std::mem::take(&mut pending);
        steps.extend(implicit);
        steps.extend(resolved_here.into_iter().flatten());
        if ctx.minimize.each_step() {
            minimize(ctx, buf, &mut steps, ticks)?;
            debug_assert!(
                buf.conflicting(ctx, read),
                "minimization keeps the conflict"
            );
        }
        let saturated = buf.saturate()?;
        if ctx.record {
            let mut derivation = Derivation {
                steps,
                saturate: saturated,
                saturation: std::mem::take(&mut buf.saturation),
                ..Derivation::default()
            };
            match previous {
                Some(p) => derivation.conflict = Some(p),
                None => {
                    let seed = seed.clone().expect("the seed is recorded");
                    derivation.conflict = seed.conflict;
                    derivation.conflict_extra = seed.conflict_extra;
                    derivation.saturate_conflict = saturate_conflict;
                    derivation.conflict_saturation = conflict_saturation.clone();
                }
            }
            buf.flush_defs(chain);
            previous = Some((CutRow::Learned(buf.log_len), false));
            buf.log_len += 1;
            chain.push((None, Some(derivation)));
        }
        resolved += 1;
        // The work so far is charged when the analysis ends: counted here, so
        // that one long analysis cannot run past the solve's budget. A row
        // learned past it would go unused, the solve ending before its pass.
        if ticks.budget_exceeded_with(buf.pending_ticks(*read)) {
            crate::debug_eprintln!("[CUT] tick budget spent after {resolved} resolutions");
            return None;
        }
    }
    buf.cursor = usize::MAX;
    if resolved > 0 && ctx.minimize == ClauseMinimization::Final {
        let mut steps = Vec::new();
        if minimize(ctx, buf, &mut steps, ticks)? {
            debug_assert!(
                buf.conflicting(ctx, read),
                "minimization keeps the conflict"
            );
            let saturated = buf.saturate()?;
            if ctx.record {
                let derivation = Derivation {
                    conflict: previous,
                    steps,
                    saturate: saturated,
                    saturation: std::mem::take(&mut buf.saturation),
                    ..Derivation::default()
                };
                buf.flush_defs(chain);
                previous = Some((CutRow::Learned(buf.log_len), false));
                buf.log_len += 1;
                chain.push((None, Some(derivation)));
            }
        }
    }
    if resolved == 0 {
        return None;
    }
    if !buf.conflicting(ctx, read) {
        crate::debug_eprintln!("[CUT] {resolved} resolved, no longer violated");
        buf.lost_conflicts += 1;
        return None;
    }
    let hypothesis = buf.slacks.iter().any(|t| {
        t.coeff > 0
            && ctx
                .le_allowance
                .get(t.row.0 as usize)
                .is_some_and(|&u| u != NO_LE_SIDE)
    });
    if ctx.literals.is_some() && buf.slack_bound_literals {
        let added = buf.literals_for_slack_bounds(ctx, read)?;
        if ctx.record && !added.is_empty() {
            let derivation = Derivation {
                conflict: previous,
                conflict_extra: added,
                ..Derivation::default()
            };
            buf.flush_defs(chain);
            buf.log_len += 1;
            chain.push((None, Some(derivation)));
        }
    }
    let finished = finish(buf, ctx, read)?;
    // The LP implies a non-negative combination of its rows; its analysis
    // finds the same conflict without the row.
    if !buf.rounded && !ctx.linear {
        crate::debug_eprintln!("[CUT] the row is a linear combination: {:?}", finished.row);
        return None;
    }
    // A slack of a row a propagator owns has no implied bound to read. A
    // family that can give the row back does so when the form is adopted.
    if buf
        .slack_form
        .as_ref()
        .is_some_and(|form| form.slacks.iter().any(|&(e, _)| !groups.releasable(e)))
    {
        buf.slack_form = None;
    }
    let row = finished.row;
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
    buf.shape = (
        RowShape::of(&row),
        row.terms.iter().filter(|&&(_, c)| c != 0).count() as u64,
    );
    // Recording, each resolvent's derivation took the definitions made
    // before it; any made since (by a reason left unresolved) are cited by
    // nothing. Not recording, the rows defining the literals the analysis
    // created precede the row learned.
    if ctx.record {
        debug_assert!(
            buf.new_defs.iter().all(|(_, literal)| literal.is_none()),
            "a literal's rows precede the derivation citing them"
        );
    } else {
        buf.flush_defs(chain);
    }
    if ctx.record
        && let Some((last, Some(derivation))) = chain.last_mut()
    {
        *last = Some(row.clone());
        derivation.divisor = finished.divisor;
        derivation.substitution = finished.substitution;
        derivation.row_saturate = finished.row_saturate;
        derivation.row_divisor = finished.row_divisor;
    } else {
        chain.push((Some(row.clone()), None));
    }
    Some(row)
}
