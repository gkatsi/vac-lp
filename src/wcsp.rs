//! Weighted CSP input: the `.wcsp` reader and the local polytope encoding.
//!
//! The reader accepts the toulbar2 `.wcsp` text format restricted to cost
//! functions in extension, of any arity, including shared cost functions,
//! and the hard linear constraints `knapsack`, `knapsackp` and `knapsackv`.
//! Other cost functions in intension and interval domains are rejected.
//!
//! The encoding is the local polytope relaxation (Schlesinger's LP) as a 0/1
//! program over
//!
//! - a *value indicator* `x_{v,a}` per variable `v` and value `a`, with the
//!   normalization row `Σ_a x_{v,a} = 1`;
//! - a *tuple indicator* `y_t` per tuple `t` of each cost function `f` of arity
//!   at least two, with objective coefficient `f(t)`, and one marginalization
//!   row `Σ_{t : t_k = a} y_t − x_{v_k,a} = 0` per scope position `k` and value
//!   `a`.
//!
//! Unary costs go directly on the value indicators and arity-0 costs into a
//! constant [`LocalPolytope::objective_offset`]. A cost at or above the
//! problem's upper bound `top` is forbidden: a forbidden tuple has no tuple
//! indicator, and a forbidden value keeps its indicator but gets the unit row
//! `−x_{v,a} ≥ 0`. A linear constraint `Σ w·[v = a] ≥ capacity` becomes the
//! row `Σ w·x_{v,a} ≥ capacity` over the value indicators.

use std::collections::HashMap;
use std::fmt;

use crate::model::{ConstraintId, Model, ModelBuilder, VarId};

/// A parsed weighted CSP. Costs are non-negative; a cost at or above `top` is
/// forbidden.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wcsp {
    pub name: String,
    /// Domain size of each variable; values are `0..size`.
    pub domain_sizes: Vec<u32>,
    /// The problem's upper bound: a solution must cost strictly less.
    pub top: i64,
    pub functions: Vec<CostFunction>,
    /// The hard linear constraints, in order of appearance.
    pub linear: Vec<LinearConstraint>,
}

/// A hard linear constraint `Σ weight·[variable = value] ≥ capacity`, from a
/// `knapsack`, `knapsackp` or `knapsackv` cost function.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinearConstraint {
    /// Position of the cost function in the file, counting every kind.
    pub position: usize,
    /// `(variable, value, weight)`, a pair possibly repeated.
    pub terms: Vec<(u32, u32, i64)>,
    pub capacity: i64,
}

/// A cost function in extension: `default_cost` for every tuple not listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostFunction {
    pub scope: Vec<u32>,
    pub default_cost: i64,
    /// Listed tuples, flattened: tuple `i` is `tuple_values[i * arity..(i + 1) * arity]`.
    pub tuple_values: Vec<u32>,
    /// Cost of each listed tuple.
    pub tuple_costs: Vec<i64>,
}

impl CostFunction {
    pub fn arity(&self) -> usize {
        self.scope.len()
    }

    pub fn num_listed_tuples(&self) -> usize {
        self.tuple_costs.len()
    }

    pub fn listed_tuple(&self, i: usize) -> (&[u32], i64) {
        let r = self.arity();
        (&self.tuple_values[i * r..(i + 1) * r], self.tuple_costs[i])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WcspError {
    /// The input ended while `expected` was still to be read.
    UnexpectedEof { expected: &'static str },
    /// Token number `token` (0-based) is not a valid `expected`.
    InvalidToken {
        token: usize,
        expected: &'static str,
        found: String,
    },
    /// A construct of the format this reader does not support.
    Unsupported(String),
    /// Well-formed input describing an invalid problem.
    Invalid(String),
    /// Encoding cost function `function` would materialize more tuple
    /// indicators than the cap allows.
    TooManyTuples {
        function: usize,
        tuples: u128,
        cap: u64,
    },
}

impl fmt::Display for WcspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WcspError::UnexpectedEof { expected } => {
                write!(f, "unexpected end of input, expected {expected}")
            }
            WcspError::InvalidToken {
                token,
                expected,
                found,
            } => write!(f, "token {token}: expected {expected}, found {found:?}"),
            WcspError::Unsupported(what) => write!(f, "unsupported: {what}"),
            WcspError::Invalid(what) => write!(f, "invalid problem: {what}"),
            WcspError::TooManyTuples {
                function,
                tuples,
                cap,
            } => write!(
                f,
                "cost function {function} needs {tuples} tuple indicators (cap {cap})"
            ),
        }
    }
}

impl std::error::Error for WcspError {}

struct Tokens<'a> {
    lines: std::str::Lines<'a>,
    line: std::str::SplitWhitespace<'a>,
    index: usize,
}

impl<'a> Tokens<'a> {
    fn new(input: &'a str) -> Self {
        Tokens {
            lines: input.lines(),
            line: "".split_whitespace(),
            index: 0,
        }
    }

    fn next_str(&mut self, expected: &'static str) -> Result<(usize, &'a str), WcspError> {
        let token = loop {
            if let Some(token) = self.line.next() {
                break token;
            }
            let line = self
                .lines
                .next()
                .ok_or(WcspError::UnexpectedEof { expected })?;
            self.line = line.split_whitespace();
        };
        let index = self.index;
        self.index += 1;
        Ok((index, token))
    }

    /// Whether the line of the last token read has no more tokens.
    fn at_line_end(&self) -> bool {
        self.line.clone().next().is_none()
    }

    fn next_i128(&mut self, expected: &'static str) -> Result<i128, WcspError> {
        let (token, s) = self.next_str(expected)?;
        s.parse::<i128>().map_err(|_| WcspError::InvalidToken {
            token,
            expected,
            found: s.to_string(),
        })
    }

    fn next_i64(&mut self, expected: &'static str) -> Result<i64, WcspError> {
        let (token, s) = self.next_str(expected)?;
        s.parse::<i64>().map_err(|_| WcspError::InvalidToken {
            token,
            expected,
            found: s.to_string(),
        })
    }

    fn next_u32(&mut self, expected: &'static str) -> Result<u32, WcspError> {
        let (token, s) = self.next_str(expected)?;
        s.parse::<u32>().map_err(|_| WcspError::InvalidToken {
            token,
            expected,
            found: s.to_string(),
        })
    }

    fn next_cost(&mut self, expected: &'static str) -> Result<i64, WcspError> {
        let (token, s) = self.next_str(expected)?;
        match s.parse::<i64>() {
            Ok(c) if c >= 0 => Ok(c),
            _ => Err(WcspError::InvalidToken {
                token,
                expected,
                found: s.to_string(),
            }),
        }
    }
}

/// Parse a `.wcsp` document.
pub fn parse_wcsp(input: &str) -> Result<Wcsp, WcspError> {
    let mut t = Tokens::new(input);
    let (_, name) = t.next_str("problem name")?;
    let n = t.next_u32("number of variables")? as usize;
    let _max_domain = t.next_i64("maximum domain size")?;
    let num_functions = t.next_u32("number of cost functions")? as usize;
    // The upper bound is often written far beyond any reachable cost; anything
    // past `i64::MAX` forbids nothing more than `i64::MAX` does.
    let top = t.next_i128("upper bound")?;
    if top <= 0 {
        return Err(WcspError::Invalid(format!(
            "upper bound {top} is not positive"
        )));
    }
    let top = top.min(i64::MAX as i128) as i64;

    let mut domain_sizes = Vec::with_capacity(n);
    for _ in 0..n {
        let d = t.next_i64("domain size")?;
        if d < 0 {
            return Err(WcspError::Unsupported(format!(
                "interval domain (size {d}) for variable {}",
                domain_sizes.len()
            )));
        }
        if d == 0 {
            return Err(WcspError::Invalid(format!(
                "variable {} has an empty domain",
                domain_sizes.len()
            )));
        }
        domain_sizes.push(u32::try_from(d).map_err(|_| {
            WcspError::Invalid(format!(
                "domain size {d} of variable {}",
                domain_sizes.len()
            ))
        })?);
    }

    // Shared cost functions, numbered from 1 in order of definition.
    let mut shared: Vec<usize> = Vec::new();
    let mut functions: Vec<CostFunction> = Vec::with_capacity(num_functions);
    let mut linear: Vec<LinearConstraint> = Vec::new();
    for f in 0..num_functions {
        let arity = t.next_i64("arity")?;
        let is_shared = arity < 0;
        let arity = arity.unsigned_abs() as usize;
        let mut scope = Vec::with_capacity(arity);
        for _ in 0..arity {
            let v = t.next_u32("scope variable")?;
            if v as usize >= n {
                return Err(WcspError::Invalid(format!(
                    "cost function {f}: scope variable {v} out of range"
                )));
            }
            if scope.contains(&v) {
                return Err(WcspError::Unsupported(format!(
                    "cost function {f}: variable {v} repeated in the scope"
                )));
            }
            scope.push(v);
        }
        let (token, default_cost) = t.next_str("default cost")?;
        if default_cost == "-1" && !is_shared {
            let (_, keyword) = t.next_str("global cost function keyword")?;
            linear.push(read_linear(&mut t, f, keyword, &scope, &domain_sizes)?);
            continue;
        }
        let default_cost: i64 = default_cost.parse().map_err(|_| WcspError::InvalidToken {
            token,
            expected: "default cost",
            found: default_cost.to_string(),
        })?;
        if default_cost < 0 {
            return Err(WcspError::Unsupported(format!(
                "cost function {f} in intension (default cost {default_cost})"
            )));
        }
        let num_tuples = t.next_i64("number of tuples")?;
        let (tuple_values, tuple_costs) = if num_tuples < 0 {
            let occurrence = num_tuples.unsigned_abs() as usize;
            let &source = shared.get(occurrence - 1).ok_or_else(|| {
                WcspError::Invalid(format!(
                    "cost function {f} refers to shared cost function {occurrence}, \
                     which is not defined"
                ))
            })?;
            let source = &functions[source];
            let compatible = source.arity() == arity
                && source
                    .scope
                    .iter()
                    .zip(&scope)
                    .all(|(&a, &b)| domain_sizes[a as usize] == domain_sizes[b as usize]);
            if !compatible {
                return Err(WcspError::Invalid(format!(
                    "cost function {f} reuses shared cost function {occurrence} \
                     over a scope of different arity or domain sizes"
                )));
            }
            (source.tuple_values.clone(), source.tuple_costs.clone())
        } else {
            let count = num_tuples as usize;
            let mut values = Vec::with_capacity(count.saturating_mul(arity));
            let mut costs = Vec::with_capacity(count);
            for _ in 0..count {
                for &v in &scope {
                    let a = t.next_u32("tuple value")?;
                    if a >= domain_sizes[v as usize] {
                        return Err(WcspError::Invalid(format!(
                            "cost function {f}: value {a} out of the domain of variable {v}"
                        )));
                    }
                    values.push(a);
                }
                costs.push(t.next_cost("tuple cost")?);
            }
            (values, costs)
        };
        if is_shared {
            shared.push(functions.len());
        }
        functions.push(CostFunction {
            scope,
            default_cost,
            tuple_values,
            tuple_costs,
        });
    }

    Ok(Wcsp {
        name: name.to_string(),
        domain_sizes,
        top,
        functions,
        linear,
    })
}

/// Global cost function `f`, `keyword` over `scope`: its parameters, then
/// the optional list of delta costs, which must be empty.
fn read_linear(
    t: &mut Tokens<'_>,
    f: usize,
    keyword: &str,
    scope: &[u32],
    domain_sizes: &[u32],
) -> Result<LinearConstraint, WcspError> {
    let check_value = |v: u32, a: u32| {
        if a < domain_sizes[v as usize] {
            Ok(())
        } else {
            Err(WcspError::Invalid(format!(
                "cost function {f}: value {a} out of the domain of variable {v}"
            )))
        }
    };
    if !matches!(keyword, "knapsack" | "knapsackp" | "knapsackv") {
        return Err(WcspError::Unsupported(format!(
            "cost function {f} in intension ({keyword})"
        )));
    }
    let capacity = t.next_i64("capacity")?;
    let mut terms = Vec::new();
    match keyword {
        "knapsack" => {
            for &v in scope {
                if domain_sizes[v as usize] != 2 {
                    return Err(WcspError::Invalid(format!(
                        "cost function {f}: knapsack over variable {v}, which is not Boolean"
                    )));
                }
                terms.push((v, 1, t.next_i64("weight")?));
            }
        }
        "knapsackp" => {
            for &v in scope {
                let count = t.next_u32("number of values")?;
                for _ in 0..count {
                    let a = t.next_u32("value")?;
                    check_value(v, a)?;
                    terms.push((v, a, t.next_i64("weight")?));
                }
            }
        }
        "knapsackv" => {
            let count = t.next_u32("number of triplets")?;
            for _ in 0..count {
                let v = t.next_u32("variable")?;
                if !scope.contains(&v) {
                    return Err(WcspError::Invalid(format!(
                        "cost function {f}: variable {v} is not in the scope"
                    )));
                }
                let a = t.next_u32("value")?;
                check_value(v, a)?;
                terms.push((v, a, t.next_i64("weight")?));
            }
        }
        _ => unreachable!("checked above"),
    }
    // A line that ends here has no delta costs; otherwise they follow, with
    // the projected lower bound and the assigned delta costs, all written by
    // a solver that has already propagated the constraint.
    if !t.at_line_end() {
        let deltas = t.next_u32("number of delta costs")?;
        if deltas != 0 {
            return Err(WcspError::Unsupported(format!(
                "cost function {f}: {keyword} with delta costs"
            )));
        }
        let lb = t.next_i64("lower bound")?;
        let assigned = t.next_i64("assigned delta costs")?;
        if lb != 0 || assigned != 0 {
            return Err(WcspError::Unsupported(format!(
                "cost function {f}: {keyword} with a projected lower bound"
            )));
        }
    }
    Ok(LinearConstraint {
        position: f,
        terms,
        capacity,
    })
}

/// Options for [`encode_local_polytope`].
#[derive(Clone, Copy, Debug)]
pub struct EncodeOptions {
    /// Largest number of tuple indicators one cost function may introduce.
    pub max_tuples_per_function: u64,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            max_tuples_per_function: 10_000_000,
        }
    }
}

/// The tuple indicators and marginalization rows of one cost function of arity
/// at least two.
#[derive(Clone, Debug)]
pub struct TableEncoding {
    /// Index of the cost function in [`Wcsp::functions`].
    pub function: usize,
    pub scope: Vec<u32>,
    /// Allowed tuples, flattened as in [`CostFunction::tuple_values`], in
    /// increasing lexicographic order.
    pub tuple_values: Vec<u32>,
    /// Tuple indicator of each allowed tuple.
    pub tuple_vars: Vec<VarId>,
    /// `marginal_rows[k][a]`: the marginalization row for scope position `k`
    /// and value `a`.
    pub marginal_rows: Vec<Vec<ConstraintId>>,
}

impl TableEncoding {
    pub fn arity(&self) -> usize {
        self.scope.len()
    }

    pub fn tuple(&self, i: usize) -> &[u32] {
        let r = self.arity();
        &self.tuple_values[i * r..(i + 1) * r]
    }
}

/// Where the parts of a weighted CSP ended up in its local polytope encoding;
/// see the module documentation. Variable and constraint IDs are those of the
/// [`Model`] returned beside it.
#[derive(Clone, Debug)]
pub struct LocalPolytope {
    /// `value_vars[v][a]`: the value indicator of variable `v`, value `a`.
    pub value_vars: Vec<Vec<VarId>>,
    /// Normalization row `Σ_a x_{v,a} = 1` of each variable.
    pub normalization_rows: Vec<ConstraintId>,
    /// Unit rows `−x_{v,a} ≥ 0` forbidding values whose unary cost reaches `top`.
    pub forbidden_value_rows: Vec<ConstraintId>,
    /// The row of each of [`Wcsp::linear`], in order.
    pub linear_rows: Vec<ConstraintId>,
    pub tables: Vec<TableEncoding>,
    /// Total arity-0 cost, added to every solution's cost.
    pub objective_offset: i64,
    /// The problem's upper bound, as read.
    pub top: i64,
}

impl LocalPolytope {
    pub fn num_tuple_vars(&self) -> usize {
        self.tables.iter().map(|t| t.tuple_vars.len()).sum()
    }
}

fn add_cost(a: i64, b: i64, top: i64) -> i64 {
    a.saturating_add(b).min(top)
}

/// Encode `wcsp` as its local polytope.
pub fn encode_local_polytope(
    wcsp: &Wcsp,
    options: EncodeOptions,
) -> Result<(Model, LocalPolytope), WcspError> {
    let top = wcsp.top;
    let n = wcsp.domain_sizes.len();

    // Unary costs, capped at `top`, and the constant offset.
    let mut unary: Vec<Vec<i64>> = wcsp
        .domain_sizes
        .iter()
        .map(|&d| vec![0; d as usize])
        .collect();
    let mut objective_offset: i64 = 0;
    for f in &wcsp.functions {
        match f.arity() {
            0 => {
                objective_offset =
                    objective_offset
                        .checked_add(f.default_cost)
                        .ok_or_else(|| {
                            WcspError::Invalid("the arity-0 costs overflow i64".to_string())
                        })?;
            }
            1 => {
                let v = f.scope[0] as usize;
                let mut costs = vec![f.default_cost; wcsp.domain_sizes[v] as usize];
                for i in 0..f.num_listed_tuples() {
                    let (tuple, cost) = f.listed_tuple(i);
                    costs[tuple[0] as usize] = cost;
                }
                for (total, cost) in unary[v].iter_mut().zip(costs) {
                    *total = add_cost(*total, cost, top);
                }
            }
            _ => {}
        }
    }

    let mut builder = ModelBuilder::new();
    let mut var_names = crate::model::VarNames::new();
    let mut value_vars = Vec::with_capacity(n);
    for (v, costs) in unary.iter().enumerate() {
        let vars: Vec<VarId> = costs
            .iter()
            .enumerate()
            .map(|(a, &cost)| {
                var_names.push(&format!("x{v}_{a}"));
                builder.add_variable(if cost >= top { 0 } else { cost })
            })
            .collect();
        value_vars.push(vars);
    }

    let mut normalization_rows = Vec::with_capacity(n);
    for vars in &value_vars {
        let terms: Vec<(VarId, i64)> = vars.iter().map(|&x| (x, 1)).collect();
        normalization_rows.push(add_row(&mut builder, &terms, 1, true));
    }

    let mut tables = Vec::new();
    for (index, f) in wcsp.functions.iter().enumerate() {
        if f.arity() < 2 {
            continue;
        }
        let (tuple_values, tuple_costs) = allowed_tuples(wcsp, index, options)?;
        let r = f.arity();
        let tuple_vars: Vec<VarId> = tuple_costs
            .iter()
            .enumerate()
            .map(|(i, &cost)| {
                var_names.push(&format!("y{index}_{i}"));
                builder.add_variable(cost)
            })
            .collect();
        let mut marginal_rows = Vec::with_capacity(r);
        let mut terms: Vec<(VarId, i64)> = Vec::new();
        for (k, &v) in f.scope.iter().enumerate() {
            let d = wcsp.domain_sizes[v as usize] as usize;
            // Bucket the tuples by their value at position `k`.
            let mut buckets: Vec<Vec<VarId>> = vec![Vec::new(); d];
            for (i, &y) in tuple_vars.iter().enumerate() {
                buckets[tuple_values[i * r + k] as usize].push(y);
            }
            let mut rows = Vec::with_capacity(d);
            for (a, bucket) in buckets.into_iter().enumerate() {
                terms.clear();
                terms.extend(bucket.into_iter().map(|y| (y, 1)));
                terms.push((value_vars[v as usize][a], -1));
                rows.push(add_row(&mut builder, &terms, 0, true));
            }
            marginal_rows.push(rows);
        }
        tables.push(TableEncoding {
            function: index,
            scope: f.scope.clone(),
            tuple_values,
            tuple_vars,
            marginal_rows,
        });
    }

    let mut forbidden_value_rows = Vec::new();
    for (v, costs) in unary.iter().enumerate() {
        for (a, &cost) in costs.iter().enumerate() {
            if cost >= top {
                forbidden_value_rows.push(add_row(
                    &mut builder,
                    &[(value_vars[v][a], -1)],
                    0,
                    false,
                ));
            }
        }
    }

    let mut linear_rows = Vec::with_capacity(wcsp.linear.len());
    for c in &wcsp.linear {
        // One term per value indicator, repeats summed.
        let mut weights: Vec<((u32, u32), i64)> =
            c.terms.iter().map(|&(v, a, w)| ((v, a), w)).collect();
        weights.sort_unstable_by_key(|&(key, _)| key);
        let mut terms: Vec<(VarId, i64)> = Vec::with_capacity(weights.len());
        let mut last = None;
        for ((v, a), w) in weights {
            let x = value_vars[v as usize][a as usize];
            if last == Some(x) {
                let sum = terms.last_mut().expect("a term was pushed for `last`");
                sum.1 = sum.1.checked_add(w).ok_or_else(|| {
                    WcspError::Invalid(format!(
                        "cost function {}: weights overflow i64",
                        c.position
                    ))
                })?;
            } else {
                terms.push((x, w));
                last = Some(x);
            }
        }
        terms.retain(|&(_, w)| w != 0);
        linear_rows.push(add_row(&mut builder, &terms, c.capacity, false));
    }

    let mut model = builder.build_without_domain_rows();
    model.var_names = var_names;
    Ok((
        model,
        LocalPolytope {
            value_vars,
            normalization_rows,
            forbidden_value_rows,
            linear_rows,
            tables,
            objective_offset,
            top,
        },
    ))
}

fn add_row(
    builder: &mut ModelBuilder,
    terms: &[(VarId, i64)],
    rhs: i64,
    is_equality: bool,
) -> ConstraintId {
    builder
        .add_constraint(terms, rhs, is_equality)
        .expect("the encoding names each known variable once per row")
}

/// The tuples of cost function `index` whose cost is below `top`, in increasing
/// lexicographic order, with their costs.
fn allowed_tuples(
    wcsp: &Wcsp,
    index: usize,
    options: EncodeOptions,
) -> Result<(Vec<u32>, Vec<i64>), WcspError> {
    let f = &wcsp.functions[index];
    let top = wcsp.top;
    let r = f.arity();
    let domains: Vec<u32> = f
        .scope
        .iter()
        .map(|&v| wcsp.domain_sizes[v as usize])
        .collect();
    let cap = options.max_tuples_per_function;

    if f.default_cost < top {
        // Every tuple not listed is allowed: enumerate the whole table.
        let size = domains.iter().map(|&d| d as u128).product::<u128>();
        if size > cap as u128 {
            return Err(WcspError::TooManyTuples {
                function: index,
                tuples: size,
                cap,
            });
        }
        let size = size as usize;
        let mut costs = vec![f.default_cost; size];
        for i in 0..f.num_listed_tuples() {
            let (tuple, cost) = f.listed_tuple(i);
            costs[mixed_radix_index(tuple, &domains)] = cost;
        }
        let mut values = Vec::new();
        let mut kept = Vec::new();
        let mut tuple = vec![0u32; r];
        for cost in costs {
            if cost < top {
                values.extend_from_slice(&tuple);
                kept.push(cost);
            }
            increment_tuple(&mut tuple, &domains);
        }
        Ok((values, kept))
    } else {
        // Only listed tuples can be allowed. A tuple listed twice takes the
        // later cost.
        let mut by_index: HashMap<usize, i64> = HashMap::new();
        for i in 0..f.num_listed_tuples() {
            let (tuple, cost) = f.listed_tuple(i);
            by_index.insert(mixed_radix_index(tuple, &domains), cost);
        }
        let mut allowed: Vec<(usize, i64)> =
            by_index.into_iter().filter(|&(_, c)| c < top).collect();
        if allowed.len() as u64 > cap {
            return Err(WcspError::TooManyTuples {
                function: index,
                tuples: allowed.len() as u128,
                cap,
            });
        }
        allowed.sort_unstable();
        let mut values = Vec::with_capacity(allowed.len() * r);
        let mut costs = Vec::with_capacity(allowed.len());
        for (i, cost) in allowed {
            let start = values.len();
            values.resize(start + r, 0);
            decode_mixed_radix(i, &domains, &mut values[start..]);
            costs.push(cost);
        }
        Ok((values, costs))
    }
}

/// Lexicographic index of `tuple` (first position most significant).
fn mixed_radix_index(tuple: &[u32], domains: &[u32]) -> usize {
    tuple
        .iter()
        .zip(domains)
        .fold(0usize, |acc, (&a, &d)| acc * d as usize + a as usize)
}

fn decode_mixed_radix(mut index: usize, domains: &[u32], out: &mut [u32]) {
    for (slot, &d) in out.iter_mut().zip(domains).rev() {
        *slot = (index % d as usize) as u32;
        index /= d as usize;
    }
}

fn increment_tuple(tuple: &mut [u32], domains: &[u32]) {
    for (a, &d) in tuple.iter_mut().zip(domains).rev() {
        *a += 1;
        if *a < d {
            return;
        }
        *a = 0;
    }
}

/// Whether `path` names a `.wcsp` file, ignoring a `.gz`/`.xz` suffix.
pub fn is_wcsp_path(path: impl AsRef<std::path::Path>) -> bool {
    let path = path.as_ref();
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let name = name
        .strip_suffix(".gz")
        .or_else(|| name.strip_suffix(".xz"))
        .unwrap_or(&name);
    name.ends_with(".wcsp")
}
