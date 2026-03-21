//! Criterion benchmarks (§11.4): knapsack solver, full VAC, rational throughput.

use criterion::{BenchmarkId, Criterion, black_box, criterion_group, criterion_main};
use vac_lp::knapsack::{KnapsackVar, solve_knapsack};
use vac_lp::model::VarId;
use vac_lp::rational::Rational;
use vac_lp::solver::Solver;
use vac_lp::ticks::TickCounter;

// ── helpers ───────────────────────────────────────────────────────────────────

fn r(n: i64) -> Rational {
    Rational::from(n)
}

fn make_uniform_knapsack(n: usize) -> Vec<KnapsackVar> {
    (0..n)
        .map(|i| KnapsackVar {
            id: VarId(i as u32),
            a_j: 1,
            c_j: r(1),
        })
        .collect()
}

fn make_chain_solver(n: usize) -> Solver {
    let mut s = Solver::new();
    let vars: Vec<u32> = (0..n).map(|_| s.add_variable(1).0).collect();
    for i in 0..n {
        let j = (i + 1) % n;
        let terms = [(VarId(vars[i]), 1i64), (VarId(vars[j]), 1i64)];
        s.add_constraint(&terms, 1, false);
    }
    s
}

// ── benchmarks ────────────────────────────────────────────────────────────────

/// Knapsack LP with n=100, 1k, 10k uniform variables.
fn bench_knapsack(c: &mut Criterion) {
    let mut group = c.benchmark_group("knapsack");

    for n in [100usize, 1_000, 10_000] {
        let vars = make_uniform_knapsack(n);
        let residual = r(n as i64 / 2);

        group.bench_with_input(BenchmarkId::new("uniform", n), &n, |b, _| {
            let mut ticks = TickCounter::unlimited();
            b.iter(|| {
                solve_knapsack(
                    black_box(&vars),
                    black_box(None),
                    black_box(residual),
                    &mut ticks,
                )
            });
        });
    }
    group.finish();
}

/// Full VAC solve on chain instances of varying sizes.
fn bench_vac_chain(c: &mut Criterion) {
    let mut group = c.benchmark_group("vac_chain");

    for n in [4usize, 8, 16] {
        group.bench_with_input(BenchmarkId::new("chain", n), &n, |b, &n| {
            b.iter(|| {
                let mut s = make_chain_solver(n);
                s.solve()
            });
        });
    }
    group.finish();
}

/// Rational arithmetic throughput: addition and multiplication.
fn bench_rational(c: &mut Criterion) {
    let mut group = c.benchmark_group("rational");

    group.bench_function("add_1000", |b| {
        b.iter(|| {
            let mut acc = r(0);
            for i in 1..=1000i64 {
                acc += r(i) / r(i + 1);
            }
            black_box(acc)
        });
    });

    group.bench_function("mul_1000", |b| {
        let vals: Vec<Rational> = (1..=1000i64).map(|i| r(i) / r(i + 1)).collect();
        b.iter(|| {
            let mut acc = r(1);
            for &v in &vals {
                acc *= v;
            }
            black_box(acc)
        });
    });

    group.finish();
}

criterion_group!(benches, bench_knapsack, bench_vac_chain, bench_rational);
criterion_main!(benches);
