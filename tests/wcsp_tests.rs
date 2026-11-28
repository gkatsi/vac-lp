//! The `.wcsp` reader and the local polytope encoding.

use vac_lp::lp_parser::{parse_lp, write_lp};
use vac_lp::model::{ConstraintId, Model, VarId};
use vac_lp::rational::{Rational, rat};
use vac_lp::solver::{IterPhase, MisuseError, SolveResult, Solver};
use vac_lp::table::TableExplanation;
use vac_lp::wcsp::{
    EncodeOptions, LocalPolytope, Wcsp, WcspError, encode_local_polytope, is_wcsp_path, parse_wcsp,
};

fn encode(text: &str) -> (Wcsp, Model, LocalPolytope) {
    let wcsp = parse_wcsp(text).expect("parses");
    let (model, polytope) =
        encode_local_polytope(&wcsp, EncodeOptions::default()).expect("encodes");
    (wcsp, model, polytope)
}

fn row(model: &Model, c: ConstraintId) -> (Vec<(VarId, i64)>, i64, bool) {
    let mut terms: Vec<_> = model.matrix.row(c).collect();
    terms.sort();
    (terms, model.matrix.rhs(c), model.matrix.is_equality(c))
}

// ── Reader ──────────────────────────────────────────────────────────────────

#[test]
fn parses_header_domains_and_tuples() {
    let wcsp = parse_wcsp(
        "tiny 2 3 2 10
         2 3
         1 1 5 1
         2 3
         2 0 1 0 2
         0 0 4
         1 2 7",
    )
    .unwrap();
    assert_eq!(wcsp.name, "tiny");
    assert_eq!(wcsp.domain_sizes, vec![2, 3]);
    assert_eq!(wcsp.top, 10);
    assert_eq!(wcsp.functions.len(), 2);
    let unary = &wcsp.functions[0];
    assert_eq!(unary.scope, vec![1]);
    assert_eq!(unary.default_cost, 5);
    assert_eq!(unary.listed_tuple(0), (&[2u32][..], 3));
    let binary = &wcsp.functions[1];
    assert_eq!(binary.scope, vec![0, 1]);
    assert_eq!(binary.num_listed_tuples(), 2);
    assert_eq!(binary.listed_tuple(1), (&[1u32, 2][..], 7));
}

#[test]
fn shared_cost_functions_are_reused_by_occurrence_number() {
    let wcsp = parse_wcsp(
        "alldiff 3 2 3 1
         2 2 2
         -2 0 1 0 2
         0 0 1
         1 1 1
         2 0 2 0 -1
         2 1 2 0 -1",
    )
    .unwrap();
    for f in &wcsp.functions {
        assert_eq!(f.tuple_costs, vec![1, 1]);
        assert_eq!(f.tuple_values, vec![0, 0, 1, 1]);
    }
    assert_eq!(wcsp.functions[2].scope, vec![1, 2]);
}

/// The examples of toulbar2's format documentation (`tb2reader.cpp`), each
/// with its delta-cost list written out (`0 0 0`) or ended by the line.
#[test]
fn reads_the_knapsack_constraints() {
    let header = "k 4 3 1 100\n3 3 3 3\n";
    let boolean = "k 4 2 1 100\n2 2 2 2\n4 0 1 2 3 -1 knapsack 10 2 3 4 5";
    let p = "4 0 1 2 3 -1 knapsackp 10 1 0 2 1 1 3 1 2 4 2 0 5 1 5";
    let v = "4 0 1 2 3 -1 knapsackv 10 5 0 0 2 1 1 3 2 2 4 3 0 5 3 1 5";
    let expected_p = vec![(0, 0, 2), (1, 1, 3), (2, 2, 4), (3, 0, 5), (3, 1, 5)];
    for trailer in ["", " 0 0 0"] {
        let w = parse_wcsp(&format!("{boolean}{trailer}")).unwrap();
        assert!(w.functions.is_empty());
        assert_eq!(w.linear[0].capacity, 10);
        assert_eq!(
            w.linear[0].terms,
            vec![(0, 1, 2), (1, 1, 3), (2, 1, 4), (3, 1, 5)]
        );
        for text in [p, v] {
            let w = parse_wcsp(&format!("{header}{text}{trailer}")).unwrap();
            assert_eq!(w.linear[0].terms, expected_p);
        }
    }
    // A cost function after one on the same line is not read as delta costs.
    let next = parse_wcsp("k 2 2 2 100\n2 2\n2 0 1 -1 knapsack 1 1 1\n1 0 0 1 1 5").unwrap();
    assert_eq!(next.linear.len(), 1);
    assert_eq!(next.functions[0].listed_tuple(0), (&[1u32][..], 5));
}

#[test]
fn a_knapsack_is_a_row_over_the_value_indicators() {
    // 2·[x0 = 0] + 3·[x1 = 1] + 1·[x1 = 1] − 1·[x0 = 2] ≥ 2, with a table
    // beside it; the repeated pair is summed.
    let (_, model, polytope) = encode(
        "k 2 3 2 100
         3 3
         2 0 1 0 1 0 0 1
         2 0 1 -1 knapsackv 2 4 0 0 2 1 1 3 1 1 1 0 2 -1 0 0 0",
    );
    let x = &polytope.value_vars;
    assert_eq!(polytope.tables.len(), 1);
    let (terms, rhs, equality) = row(&model, polytope.linear_rows[0]);
    let mut expected = vec![(x[0][0], 2), (x[1][1], 4), (x[0][2], -1)];
    expected.sort();
    assert_eq!((terms, rhs, equality), (expected, 2, false));
}

#[test]
fn upper_bound_beyond_i64_saturates() {
    let wcsp = parse_wcsp("big 1 1 0 99999999999999999999999\n1").unwrap();
    assert_eq!(wcsp.top, i64::MAX);
}

#[test]
fn rejects_what_it_does_not_support() {
    let intension = parse_wcsp("p 2 5 1 10\n5 5\n2 0 1 -1 >= 0 3");
    assert!(matches!(intension, Err(WcspError::Unsupported(_))));
    let deltas = parse_wcsp("p 2 2 1 10\n2 2\n2 0 1 -1 knapsack 1 1 1 1 0 1 3 0 0");
    assert!(matches!(deltas, Err(WcspError::Unsupported(_))));
    let not_boolean = parse_wcsp("p 2 3 1 10\n3 2\n2 0 1 -1 knapsack 1 1 1");
    assert!(matches!(not_boolean, Err(WcspError::Invalid(_))));
    let outside = parse_wcsp("p 3 2 1 10\n2 2 2\n2 0 1 -1 knapsackv 1 1 2 0 1");
    assert!(matches!(outside, Err(WcspError::Invalid(_))));
    let interval = parse_wcsp("p 1 5 0 10\n-5");
    assert!(matches!(interval, Err(WcspError::Unsupported(_))));
    let repeated = parse_wcsp("p 1 2 1 10\n2\n2 0 0 0 0");
    assert!(matches!(repeated, Err(WcspError::Unsupported(_))));
    let out_of_domain = parse_wcsp("p 1 2 1 10\n2\n1 0 0 1\n2 1");
    assert!(matches!(out_of_domain, Err(WcspError::Invalid(_))));
    let undefined_shared = parse_wcsp("p 2 2 1 10\n2 2\n2 0 1 0 -1");
    assert!(matches!(undefined_shared, Err(WcspError::Invalid(_))));
    let truncated = parse_wcsp("p 2 2 1 10\n2 2\n2 0 1 0 1\n0 0");
    assert!(matches!(truncated, Err(WcspError::UnexpectedEof { .. })));
    let negative_cost = parse_wcsp("p 1 2 1 10\n2\n1 0 0 1\n1 -3");
    assert!(matches!(negative_cost, Err(WcspError::InvalidToken { .. })));
}

#[test]
fn recognizes_wcsp_paths() {
    assert!(is_wcsp_path("dir/a.wcsp"));
    assert!(is_wcsp_path("a.WCSP.xz"));
    assert!(is_wcsp_path("a.wcsp.gz"));
    assert!(!is_wcsp_path("a.lp.xz"));
    assert!(!is_wcsp_path("wcsp.lp"));
}

// ── Encoding ────────────────────────────────────────────────────────────────

#[test]
fn encodes_the_local_polytope() {
    let (_, model, p) = encode(
        "tiny 2 3 3 10
         2 3
         0 4 0
         1 1 5 1
         2 3
         2 0 1 0 2
         0 0 4
         1 2 7",
    );
    assert_eq!(p.objective_offset, 4);
    // Value indicators carry the unary costs.
    let x = &p.value_vars;
    assert_eq!(model.obj[x[0][0].0 as usize], 0);
    assert_eq!(model.obj[x[1][0].0 as usize], 5);
    assert_eq!(model.obj[x[1][2].0 as usize], 3);
    for (v, &c) in p.normalization_rows.iter().enumerate() {
        let terms: Vec<_> = x[v].iter().map(|&j| (j, 1)).collect();
        assert_eq!(row(&model, c), (terms, 1, true));
    }
    // The binary function has the full 2 × 3 table.
    let table = &p.tables[0];
    assert_eq!(table.tuple_vars.len(), 6);
    let costs: Vec<i64> = table
        .tuple_vars
        .iter()
        .map(|y| model.obj[y.0 as usize])
        .collect();
    assert_eq!(costs, vec![4, 0, 0, 0, 0, 7]);
    // Marginalization row for position 1, value 2: y_(0,2) + y_(1,2) − x_{1,2} = 0.
    let (terms, rhs, eq) = row(&model, table.marginal_rows[1][2]);
    let mut expected = vec![
        (table.tuple_vars[2], 1),
        (table.tuple_vars[5], 1),
        (x[1][2], -1),
    ];
    expected.sort();
    assert_eq!((terms, rhs, eq), (expected, 0, true));
    assert!(p.forbidden_value_rows.is_empty());
}

#[test]
fn forbidden_costs_omit_tuples_and_forbid_values() {
    let (_, model, p) = encode(
        "hard 2 2 2 5
         2 2
         1 0 0 1
         1 9
         2 0 1 5 2
         0 1 2
         1 0 0",
    );
    // Default cost at `top`: only the two listed tuples exist, in lexicographic order.
    let table = &p.tables[0];
    assert_eq!(table.tuple_values, vec![0, 1, 1, 0]);
    // Value (1, 1) has no allowed tuple at position 1: the row reduces to −x = 0.
    let (terms, _, _) = row(&model, table.marginal_rows[1][0]);
    assert_eq!(terms.len(), 2);
    // x_{0,1} has unary cost 9 ≥ top: kept, cost-free, and forbidden by a unit row.
    let x01 = p.value_vars[0][1];
    assert_eq!(model.obj[x01.0 as usize], 0);
    assert_eq!(p.forbidden_value_rows.len(), 1);
    assert_eq!(
        row(&model, p.forbidden_value_rows[0]),
        (vec![(x01, -1)], 0, false)
    );
}

#[test]
fn caps_the_table_size() {
    let wcsp = parse_wcsp("wide 3 10 1 100\n10 10 10\n3 0 1 2 1 0").unwrap();
    let capped = encode_local_polytope(
        &wcsp,
        EncodeOptions {
            max_tuples_per_function: 999,
        },
    );
    assert!(matches!(
        capped,
        Err(WcspError::TooManyTuples { tuples: 1000, .. })
    ));
}

#[test]
fn lp_round_trip_preserves_the_model() {
    let (_, model, _) = encode(
        "tiny 3 3 3 10
         2 3 2
         1 1 5 1
         2 3
         2 0 1 0 2
         0 0 4
         1 2 7
         3 0 1 2 1 0",
    );
    let mut text = Vec::new();
    write_lp(&model, &["round trip".to_string()], &mut text).unwrap();
    let (parsed, _) = parse_lp(std::str::from_utf8(&text).unwrap()).unwrap();
    let solve = |m: Model| {
        let mut solver = Solver::from_model_with_budget(m, u64::MAX);
        solver.set_pure_lp(true);
        assert_eq!(solver.solve(), SolveResult::VACConsistent);
        solver.lower_bound()
    };
    assert_eq!(parsed.num_vars, model.num_vars);
    assert_eq!(solve(parsed), solve(model));
}

// ── Bound validity against brute force ──────────────────────────────────────

/// xorshift64*, so the instances do not depend on an external generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A random weighted CSP in `.wcsp` text, mixing arities 0 to 3, full and
/// sparse tables, soft and forbidden costs.
fn random_wcsp(rng: &mut Rng) -> String {
    let n = 2 + rng.below(3) as usize;
    let domains: Vec<u64> = (0..n).map(|_| 1 + rng.below(3)).collect();
    let top = 8 + rng.below(8);
    let num_functions = 1 + rng.below(5) as usize;
    let mut out = format!(
        "random {n} 3 {num_functions} {top}\n{}\n",
        domains
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    );
    let cost = |rng: &mut Rng| {
        if rng.below(6) == 0 { top } else { rng.below(5) }
    };
    for _ in 0..num_functions {
        let arity = (rng.below(4) as usize).min(n);
        let mut scope: Vec<usize> = (0..n).collect();
        for i in 0..arity {
            let j = i + rng.below((n - i) as u64) as usize;
            scope.swap(i, j);
        }
        scope.truncate(arity);
        let default = if rng.below(4) == 0 { top } else { cost(rng) };
        let size: u64 = scope.iter().map(|&v| domains[v]).product();
        let listed: Vec<u64> = (0..size).filter(|_| rng.below(2) == 0).collect();
        out.push_str(&format!(
            "{arity} {} {default} {}\n",
            scope
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(" "),
            if arity == 0 { 0 } else { listed.len() }
        ));
        if arity == 0 {
            continue;
        }
        for mut index in listed {
            let mut tuple = vec![0; arity];
            for k in (0..arity).rev() {
                tuple[k] = index % domains[scope[k]];
                index /= domains[scope[k]];
            }
            let values: Vec<String> = tuple.iter().map(u64::to_string).collect();
            out.push_str(&format!("{} {}\n", values.join(" "), cost(rng)));
        }
    }
    out
}

/// Minimum cost below `top` over all assignments, or `None` if every
/// assignment is forbidden.
fn brute_force_optimum(wcsp: &Wcsp) -> Option<i64> {
    let n = wcsp.domain_sizes.len();
    let mut assignment = vec![0u32; n];
    let mut best: Option<i64> = None;
    loop {
        let mut total: i64 = 0;
        for f in &wcsp.functions {
            let tuple: Vec<u32> = f.scope.iter().map(|&v| assignment[v as usize]).collect();
            let cost = (0..f.num_listed_tuples())
                .rev()
                .map(|i| f.listed_tuple(i))
                .find(|(t, _)| *t == tuple.as_slice())
                .map_or(f.default_cost, |(_, c)| c);
            total = total.saturating_add(cost);
        }
        if total < wcsp.top {
            best = Some(best.map_or(total, |b| b.min(total)));
        }
        let mut v = 0;
        loop {
            if v == n {
                return best;
            }
            assignment[v] += 1;
            if assignment[v] < wcsp.domain_sizes[v] {
                break;
            }
            assignment[v] = 0;
            v += 1;
        }
    }
}

#[test]
fn local_polytope_bound_never_exceeds_the_optimum() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut feasible = 0;
    for case in 0..400 {
        let text = random_wcsp(&mut rng);
        let (wcsp, _, _) = encode(&text);
        let optimum = brute_force_optimum(&wcsp);
        use TableExplanation::{Cover, Removal};
        for (pure_lp, tables, binary, derived, explanation) in [
            (false, false, true, false, Removal),
            (false, true, true, false, Removal),
            (false, true, false, false, Removal),
            (false, true, true, false, Cover),
            (false, true, false, false, Cover),
            (false, true, true, true, Removal),
            (false, true, true, true, Cover),
            (true, false, true, false, Removal),
            (true, true, true, false, Removal),
            (true, true, false, false, Removal),
            (true, true, true, true, Cover),
        ] {
            let (_, model, polytope) = encode(&text);
            // Without the root closure an infeasible LP has an unbounded dual,
            // and the pure-LP loop can climb it by finite steps indefinitely
            // (docs/NOTEBOOK.md, "Pure-LP mode does not terminate on an infeasible
            // LP"). Every bound is valid there, so a budget suffices.
            let budget = if optimum.is_some() {
                u64::MAX
            } else {
                1_000_000
            };
            let mut solver = Solver::from_model_with_budget(model, budget);
            solver.set_pure_lp(pure_lp);
            solver.set_verify_dual_each_iteration(pure_lp);
            solver.set_binary_tables(binary);
            solver.set_table_explanation(explanation);
            solver.set_derived_tables(derived);
            if tables {
                declare_tables(&mut solver, &polytope);
            }
            let result = solver.solve();
            let bound = solver.lower_bound() + Rational::from(polytope.objective_offset);
            match (result, optimum) {
                (SolveResult::Infeasible, None) => {}
                (SolveResult::Infeasible, Some(opt)) => {
                    panic!(
                        "case {case} (tables={tables}, binary={binary}): reported infeasible, optimum {opt}\n{text}"
                    )
                }
                (_, Some(opt)) => assert!(
                    bound <= Rational::from(opt),
                    "case {case} (pure_lp={pure_lp}, tables={tables}, binary={binary}, derived={derived}, {explanation:?}): bound {bound} above optimum {opt}\n{text}"
                ),
                (_, None) => {}
            }
        }
        feasible += usize::from(optimum.is_some());
    }
    assert!(feasible > 100, "only {feasible} feasible instances");
}

/// Bitset supports remove the same values in the same order as the
/// tuple-by-tuple test, so the solve is the same; only its ticks differ.
#[test]
fn binary_table_bitsets_follow_the_same_trajectory() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for case in 0..200 {
        let text = random_wcsp(&mut rng);
        let solve = |bitsets: bool| {
            let (_, model, polytope) = encode(&text);
            // Unbudgeted: the two paths charge different ticks.
            let mut solver = Solver::from_model_with_budget(model, u64::MAX);
            solver.set_table_bitsets(bitsets);
            declare_tables(&mut solver, &polytope);
            let result = solver.solve();
            (
                format!("{result:?}"),
                solver.lower_bound(),
                solver.stats().ept_steps,
                solver.stats().theta_levels,
            )
        };
        assert_eq!(solve(true), solve(false), "case {case}\n{text}");
    }
}

#[test]
fn theta_buckets_follow_the_same_trajectory() {
    // Most random instances end within one θ level; 1000 give a few hundred
    // that lower it.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..1000 {
        let text = random_wcsp(&mut rng);
        let solve = |buckets: bool| {
            let (_, model, polytope) = encode(&text);
            // Unbudgeted: the two paths charge different ticks.
            let mut solver = Solver::from_model_with_budget(model, u64::MAX);
            solver.set_theta_buckets(buckets);
            declare_tables(&mut solver, &polytope);
            let result = solver.solve();
            (
                format!("{result:?}"),
                solver.lower_bound(),
                solver.stats().ept_steps,
                solver.stats().theta_levels,
                solver.stats().restarts,
            )
        };
        assert_eq!(solve(true), solve(false), "case {case}\n{text}");
    }
}

// ── Table groups ────────────────────────────────────────────────────────────

fn declare_tables(solver: &mut Solver, polytope: &LocalPolytope) {
    for table in &polytope.tables {
        solver
            .declare_table_group(&table.marginal_rows)
            .expect("the encoding's marginalization rows form a table");
    }
}

const TWO_TABLES: &str = "two 2 2 2 10
     2 2
     2 0 1 0 1
     0 0 3
     2 0 1 0 1
     1 1 4";

#[test]
fn table_declarations_are_validated() {
    let (_, model, p) = encode(TWO_TABLES);
    let mut solver = Solver::from_model_with_budget(model, u64::MAX);
    let first = &p.tables[0].marginal_rows;
    let second = &p.tables[1].marginal_rows;
    let invalid = |result: Result<(), MisuseError>| {
        matches!(result, Err(MisuseError::InvalidTableGroup { .. }))
    };

    assert!(invalid(solver.declare_table_group(&[])));
    // A normalization row is not a marginalization row.
    assert!(invalid(
        solver.declare_table_group(&[vec![p.normalization_rows[0]]])
    ));
    // Positions of different cost functions do not share their tuples.
    assert!(invalid(
        solver.declare_table_group(&[first[0].clone(), second[1].clone()])
    ));
    // One position alone leaves each tuple indicator in a row outside the group.
    assert!(invalid(solver.declare_table_group(&first[..1])));
    assert!(matches!(
        solver.declare_table_group(&[vec![vac_lp::model::ConstraintId(999)]]),
        Err(MisuseError::UnknownConstraint { .. })
    ));

    solver.declare_table_group(first).unwrap();
    // A row belongs to at most one group.
    assert!(invalid(solver.declare_table_group(first)));
    solver.declare_table_group(second).unwrap();
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
}

#[test]
fn a_member_row_that_stops_marginalizing_dissolves_its_group() {
    // The same edit with and without a declaration: once the edited row no
    // longer fits the table, the group is propagated row by row, so the two
    // solves take the same path.
    let solve = |declare: bool| {
        let (_, model, p) = encode(TWO_TABLES);
        let mut solver = Solver::from_model_with_budget(model, u64::MAX);
        if declare {
            solver
                .declare_table_group(&p.tables[0].marginal_rows)
                .unwrap();
        }
        let row = p.tables[0].marginal_rows[0][0];
        let x = p.value_vars[0][0];
        let y = p.tables[0].tuple_vars[0];
        solver
            .modify_constraint(row, &[(y, 1), (x, -1)], -1, false)
            .unwrap();
        let result = solver.solve();
        (result, solver.lower_bound(), solver.ticks_elapsed())
    };
    let (declared, plain) = (solve(true), solve(false));
    assert_eq!(declared, plain);
}

#[test]
fn the_root_closure_fixes_the_only_tuple_left_and_its_values() {
    // One tuple `y` over value indicators `x0` (position 0) and `x3` (position
    // 1), with `x3 = 1`. `y` is the only tuple left, and the row of `x3` fixes
    // it to 1; `y` then fixes `x0`, whose row the sweep has already passed.
    let mut solver = Solver::with_budget(u64::MAX);
    let x: Vec<VarId> = [3, 0, 0, 0]
        .iter()
        .map(|&o| solver.add_variable(o).unwrap())
        .collect();
    solver.add_constraint(&[(x[3], 1)], 1, true).unwrap();
    // Normalization rows: without them the group is propagated row by row.
    solver
        .add_constraint(&[(x[0], 1), (x[1], 1)], 1, true)
        .unwrap();
    solver
        .add_constraint(&[(x[2], 1), (x[3], 1)], 1, true)
        .unwrap();
    let y = solver.add_variable(0).unwrap();
    let c1 = solver
        .add_constraint(&[(y, 1), (x[0], -1)], 0, true)
        .unwrap();
    let c2 = solver.add_constraint(&[(x[1], -1)], 0, true).unwrap();
    let c3 = solver.add_constraint(&[(x[2], -1)], 0, true).unwrap();
    let c4 = solver
        .add_constraint(&[(y, 1), (x[3], -1)], 0, true)
        .unwrap();
    solver
        .declare_table_group(&[vec![c1, c2], vec![c3, c4]])
        .unwrap();
    assert_eq!(solver.solve(), SolveResult::VACConsistent);
    assert_eq!(solver.crisp_closure()[x[0].0 as usize], Some(true));
    assert_eq!(solver.lower_bound(), Rational::from(3));
}

/// The bound after preprocessing, before the VAC loop: the last F∅IC event.
fn foic_bound(text: &str, tables: bool) -> Rational {
    let (_, model, polytope) = encode(text);
    let mut solver = Solver::from_model_with_budget(model, u64::MAX);
    solver.set_pure_lp(true);
    solver.set_verify_dual_each_iteration(true);
    if tables {
        declare_tables(&mut solver, &polytope);
    }
    let mut bound = Rational::from(0);
    let mut in_foic = true;
    solver.solve_verbose(|info| {
        if in_foic && matches!(info.phase, IterPhase::Foic | IterPhase::FoicStep) {
            bound = info.bound;
        } else {
            in_foic = false;
        }
    });
    bound + Rational::from(polytope.objective_offset)
}

#[test]
fn table_dac_moves_the_least_tuple_cost_into_the_bound() {
    // One binary cost function whose tuples all cost at least 2, and a
    // ternary one whose least tuple costs 1 once the binary costs are moved.
    let text = "foic 3 2 2 10
     2 2 2
     2 0 1 4 4
     0 0 2
     0 1 3
     1 0 5
     1 1 2
     3 0 1 2 1 1
     1 1 1 7";
    assert_eq!(foic_bound(text, true), Rational::from(3));
    assert_eq!(foic_bound(text, false), Rational::from(0));
}

// ── Integer conflict analysis ───────────────────────────────────────────────

/// Three variables and four binary tables whose local polytope optimum is 5.5;
/// the optimum is 6.
const HALF_GAP: &str = "half 3 3 5 1000
3 2 2
1 0 0 3
0 0
1 3
2 0
1 1 0 2
0 1
1 0
2 1 2 0 4
0 0 3
0 1 1
1 0 2
1 1 4
2 0 2 0 6
0 0 1
0 1 0
1 0 4
1 1 3
2 0 4
2 1 1
2 0 1 0 6
0 0 4
0 1 4
1 0 4
1 1 0
2 0 4
2 1 1";

fn solve_with_cuts(text: &str, mode: vac_lp::cuts::CutMode, linear: bool) -> (Solver, Rational) {
    solve_with_cuts_derived(text, mode, linear, true)
}

/// As [`solve_with_cuts`]; with `derived` false, every table fixes its dead
/// tuples to 0 above the root rather than deriving their liveness.
fn solve_with_cuts_derived(
    text: &str,
    mode: vac_lp::cuts::CutMode,
    linear: bool,
    derived: bool,
) -> (Solver, Rational) {
    let (_, model, polytope) = encode(text);
    let mut solver = Solver::from_model_with_budget(model, u64::MAX);
    solver.set_binary_tables(derived);
    solver.set_derived_tables(derived);
    declare_tables(&mut solver, &polytope);
    solver.set_cut_mode(mode);
    solver.set_learn_linear_cuts(linear);
    solver.set_collect_certificate(true);
    solver.solve();
    let bound = solver.lower_bound() + Rational::from(polytope.objective_offset);
    (solver, bound)
}

/// Run `veripb` on the solver's proof; `None` when it is not on `PATH`.
fn veripb_verifies(solver: &Solver) -> Option<bool> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (mut opb, mut pbp) = (Vec::new(), Vec::new());
    let summary = solver.write_prooflog(&mut opb, &mut pbp).expect("prooflog");
    let uniq = format!(
        "{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir();
    let opb_path = dir.join(format!("vaclp_wcsp_{uniq}.opb"));
    let pbp_path = dir.join(format!("vaclp_wcsp_{uniq}.pbp"));
    std::fs::File::create(&opb_path)
        .unwrap()
        .write_all(&opb)
        .unwrap();
    std::fs::File::create(&pbp_path)
        .unwrap()
        .write_all(&pbp)
        .unwrap();
    let out = std::process::Command::new("veripb")
        .arg(&opb_path)
        .arg(&pbp_path)
        .output();
    let _ = std::fs::remove_file(&opb_path);
    let _ = std::fs::remove_file(&pbp_path);
    let out = out.ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(
        out.status.success()
            && (text.contains("s VERIFIED")
                || (summary.used_unchecked_axiom && text.contains("s UNDER ASSERTIONS"))),
    )
}

/// A conflict found by a table propagator is analysed with integer reasoning:
/// its explanation and those of the propagated values are added with integer
/// multipliers, and the learned rows close the gap between the local polytope
/// and the optimum. The proof derives them and VeriPB checks it.
///
/// The first row learned is a linear combination of the model's rows, which
/// the LP implies; the row that closes the gap saturates it after a later
/// conflict on its `≤` side. Without linear cuts, neither is learned.
#[test]
fn integer_analysis_resolves_table_conflicts() {
    use vac_lp::cuts::CutMode;
    let (_, off) = solve_with_cuts(HALF_GAP, CutMode::Off, true);
    assert_eq!(off, rat(11, 2));
    let (solver, always) = solve_with_cuts(HALF_GAP, CutMode::Always, true);
    assert_eq!(always, Rational::from(6));
    assert!(solver.num_learned_rows() > 0);
    if let Some(ok) = veripb_verifies(&solver) {
        assert!(ok, "veripb must verify the learned rows and the bound");
    }
    let (solver, no_linear) = solve_with_cuts(HALF_GAP, CutMode::Always, false);
    assert_eq!(no_linear, rat(11, 2));
    assert_eq!(solver.num_learned_rows(), 0);
}

/// A tuple dead because its other value is 0 is an implicit zero there, and
/// a row may still propagate the tuple to 1 on the trail, since rows do not
/// see the zero. Where the past holds both, analysis reads the tuple's term
/// as the value that falsifies it, and resolves the later of the two where
/// the walk passes it. Each instance once left the resolvent out of conflict,
/// which debug builds caught: in the first, the zero comes first and a value
/// removed for lack of support read it (the tuple read as unassigned there);
/// in the second, under step minimization, the 1 comes first and a value
/// propagated to 1 by its row read it (the tuple read as 0 there).
const DEAD_TUPLE_THEN_ONE: &str = "\
random 2 4 4 100
3 4
2 0 1 0 12
0 0 3
0 1 3
0 2 0
0 3 1
1 0 9
1 1 2
1 2 100
1 3 4
2 0 3
2 1 1
2 2 5
2 3 100
1 0 0 3
0 2
1 0
2 7
2 0 1 9 10
1 0 1
2 0 3
2 3 4
2 2 5
0 1 0
0 0 6
1 2 1
2 1 1
0 3 0
0 2 2
1 0 0 3
0 9
1 4
2 8";

const ONE_THEN_DEAD_TUPLE: &str = "\
random 4 4 11 100
4 3 3 3
1 2 0 3
0 4
1 2
2 9
2 3 2 0 9
0 0 6
0 1 3
0 2 0
1 0 7
1 1 7
1 2 9
2 0 7
2 1 1
2 2 6
2 3 0 0 12
0 0 9
0 1 1
0 2 100
0 3 1
1 0 3
1 1 0
1 2 9
1 3 100
2 0 9
2 1 6
2 2 100
2 3 100
2 2 0 0 12
0 0 9
0 1 9
0 2 3
0 3 4
1 0 0
1 1 9
1 2 4
1 3 5
2 0 2
2 1 2
2 2 1
2 3 2
2 3 1 0 9
0 0 5
0 1 0
0 2 6
1 0 5
1 1 5
1 2 7
2 0 2
2 1 7
2 2 1
3 3 1 2 0 20
0 1 1 100
2 1 2 9
0 1 0 7
1 1 2 7
1 2 2 3
2 2 2 0
0 0 2 4
2 1 0 8
1 0 2 100
1 1 0 7
0 0 1 100
1 2 1 100
1 0 1 0
1 2 0 100
0 2 0 4
0 2 2 100
2 0 2 1
0 0 0 7
1 0 0 8
2 0 0 6
2 2 1 0 9
0 0 8
0 1 2
0 2 8
1 0 8
1 1 1
1 2 8
2 0 9
2 1 3
2 2 3
2 0 2 0 12
0 0 100
0 1 4
0 2 5
1 0 7
1 1 9
1 2 100
2 0 5
2 1 0
2 2 100
3 0 100
3 1 7
3 2 100
2 1 2 0 9
0 0 9
0 1 5
0 2 1
1 0 100
1 1 1
1 2 4
2 0 2
2 1 6
2 2 8
2 2 0 0 12
0 0 5
0 1 100
0 2 100
0 3 7
1 0 100
1 1 0
1 2 100
1 3 5
2 0 100
2 1 0
2 2 2
2 3 8
3 3 0 2 0 36
0 0 0 3
0 0 1 4
0 0 2 6
0 1 0 5
0 1 1 9
0 1 2 3
0 2 0 8
0 2 1 7
0 2 2 4
0 3 0 0
0 3 1 0
0 3 2 5
1 0 0 0
1 0 1 9
1 0 2 0
1 1 0 0
1 1 1 9
1 1 2 2
1 2 0 7
1 2 1 9
1 2 2 5
1 3 0 6
1 3 1 9
1 3 2 3
2 0 0 1
2 0 1 6
2 0 2 9
2 1 0 9
2 1 1 0
2 1 2 3
2 2 0 7
2 2 1 0
2 2 2 9
2 3 0 6
2 3 1 2
2 3 2 4";

#[test]
fn a_tuple_both_zero_and_one_reads_as_falsifying() {
    use vac_lp::cuts::{ClauseMinimization, CutMode};
    for (text, minimize) in [
        (DEAD_TUPLE_THEN_ONE, ClauseMinimization::Off),
        (ONE_THEN_DEAD_TUPLE, ClauseMinimization::Step),
    ] {
        let (wcsp, model, polytope) = encode(text);
        let optimum = brute_force_optimum(&wcsp).expect("feasible");
        let mut solver = Solver::from_model_with_budget(model, 10_000_000);
        declare_tables(&mut solver, &polytope);
        solver.set_cut_mode(CutMode::Always);
        solver.set_cut_minimize(minimize);
        solver.set_collect_certificate(true);
        solver.solve();
        let bound = solver.lower_bound() + Rational::from(polytope.objective_offset);
        assert!(
            bound <= Rational::from(optimum),
            "bound {bound} above optimum {optimum}"
        );
        assert!(solver.num_learned_rows() > 0);
        if let Some(ok) = veripb_verifies(&solver) {
            assert!(ok, "veripb must verify the learned rows and the bound");
        }
    }
}

/// Integer analysis of table conflicts never takes the bound above the
/// optimum, and its proof checks, with linear cuts or without. (Without
/// them, these small instances learn nothing: a table's rows enter with
/// integer weights and its value indicators have coefficient −1, so the
/// first resolvent of a table conflict rounds nothing.)
#[test]
fn integer_analysis_of_tables_stays_below_the_optimum() {
    use vac_lp::cuts::CutMode;
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut learned = 0;
    for case in 0..300 {
        let text = random_wcsp(&mut rng);
        let (wcsp, _, _) = encode(&text);
        let Some(optimum) = brute_force_optimum(&wcsp) else {
            continue;
        };
        for linear in [true, false] {
            let (solver, bound) = solve_with_cuts(&text, CutMode::Always, linear);
            assert!(
                bound <= Rational::from(optimum),
                "case {case}, linear {linear}: bound {bound} above optimum {optimum}\n{text}"
            );
            if solver.num_learned_rows() > 0 {
                learned += 1;
                if let Some(ok) = veripb_verifies(&solver) {
                    assert!(
                        ok,
                        "case {case}, linear {linear}: veripb rejects the proof\n{text}"
                    );
                }
            }
        }
    }
    assert!(learned > 0, "no case learned a row");
}

/// Tables that fix their dead tuples to 0 above the root, under integer
/// analysis: a learned row may contain a tuple indicator, so a table's fixing
/// of it must patch that row's slack and wake it like any other fixing. (It
/// once wrote the tuple to the trail alone, which debug builds caught.) The
/// bound stays below the optimum and the proof checks.
#[test]
fn tables_fixing_tuples_update_the_learned_rows_containing_them() {
    use vac_lp::cuts::CutMode;
    let mut rng = Rng(0x5DEE_CE66_D1CE_4E5B);
    let mut learned = 0;
    for case in 0..200 {
        let text = random_wcsp(&mut rng);
        let (wcsp, _, _) = encode(&text);
        let Some(optimum) = brute_force_optimum(&wcsp) else {
            continue;
        };
        let (solver, bound) = solve_with_cuts_derived(&text, CutMode::Always, true, false);
        assert!(
            bound <= Rational::from(optimum),
            "case {case}: bound {bound} above optimum {optimum}\n{text}"
        );
        if solver.num_learned_rows() > 0 {
            learned += 1;
            if let Some(ok) = veripb_verifies(&solver) {
                assert!(ok, "case {case}: veripb rejects the proof\n{text}");
            }
        }
    }
    assert!(learned > 0, "no case learned a row");
}

/// A column added during the solve (a literal on a slack) that the root
/// closure then fixes: the clause propagator's root fold counts the
/// occurrences of every variable the closure fixes, and its count array was
/// not grown with the columns, so the fold indexed past it and panicked, in
/// release builds too. Found by `random_debug.py --tables` (seed 33,
/// instance 186), 2026-11-28; the run is that of `--upper-bound 37
/// --perturb-each-level 100 --cut-mode always --slack-literals`.
#[test]
fn a_new_column_fixed_by_the_root_closure_is_counted() {
    let text = std::fs::read_to_string("instances/fixtures/new-column-root-fold.wcsp").unwrap();
    let wcsp = parse_wcsp(&text).unwrap();
    let (model, _) = encode_local_polytope(&wcsp, EncodeOptions::default()).unwrap();
    let mut s = Solver::from_model_with_budget(model, 100_000_000);
    s.set_cut_mode(vac_lp::cuts::CutMode::Always);
    s.set_slack_literals(true);
    s.set_perturb(Some(vac_lp::vac::PerturbOptions {
        tries: 0,
        mode: vac_lp::vac::PerturbMode::Random,
        loss_ppm: 1000,
        grid_bits: 10,
        seed: vac_lp::vac::DEFAULT_QUEUE_SEED,
        level_loss_pct: Some(100),
        average: false,
    }));
    s.set_upper_bound(Rational::from(37));
    assert_eq!(s.solve(), SolveResult::VACConsistent);
    assert!(s.lower_bound() <= Rational::from(37));
}
