//! Criterion micro-benchmarks for the VAC-LP solver hot paths (§11.4).
//!
//! These deliberately target the *components* that `docs/PERF_FINDINGS.md` and the
//! tick cost model (`ticks.rs`) flag as performance-critical, so that an
//! optimization can be measured in isolation:
//!
//! - `knapsack`: the continuous-knapsack LP solver (§1.4) — the per-call sort,
//!   the GCD-heavy ratio comparator, and the mixed-sign complement transform.
//! - `conflict_analysis`: CDCL-style resolution down a long trail (§2.3/§2.4).
//! - `step_size`: the EPT breakpoint sweep, dominated by the sort at
//!   `ept.rs:469` (§2.4).
//! - `rational`: the `Ratio<i64>` primitives every path is built on, including
//!   the `*_wide` (i128-intermediate) variants used on the knapsack/EPT hot
//!   paths and the overflow-detection path.
//!
//! These are micro-benchmarks: they do *not* run full solves. Use them locally
//! to compare a change against a baseline —
//!
//!     cargo bench --bench vac_bench -- --save-baseline before
//!     # ... make a change ...
//!     cargo bench --bench vac_bench -- --baseline before
//!
//! and use the hyperfine macro suite on the real instances for end-to-end
//! wall-clock. Inputs are shaped like the MaxSAT target domain: clause rows
//! (Σx ≥ 1), cardinality rows (unit coeffs, Σx ≥ k), and mixed-coefficient
//! covering / packing rows.

use criterion::{BenchmarkId, Criterion, black_box, criterion_group, criterion_main};

use vac_lp::conflict::{ConflictAnalysisResult, Direction, analyze_conflict};
use vac_lp::ept::{EptBuffers, EptStepResult, compute_step_size_with_buffers};
use vac_lp::knapsack::{KnapsackBuffers, KnapsackVar, solve_knapsack, solve_knapsack_with_buffers};
use vac_lp::model::{ConstraintId, Model, ModelBuilder, VarId};
use vac_lp::propagation::ConflictKind;
use vac_lp::rational::{
    Rational, checked_add_wide, checked_div_wide, checked_mul, checked_mul_wide, r, rat,
};
use vac_lp::reduced_costs::ReducedCosts;
use vac_lp::ticks::TickCounter;
use vac_lp::trail::{PropagationKind, Trail};

// ── helpers ─────────────────────────────────────────────────────────────────

/// Deterministic pseudo-random spread in `1..=97`, used to give variables
/// distinct objective coefficients / costs so the sorts in the knapsack and
/// step-size paths do real comparison work instead of degenerating on ties.
fn spread(j: usize) -> i64 {
    1 + (j.wrapping_mul(2_654_435_761) % 97) as i64
}

// ── knapsack ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Shape {
    /// Unit weights (`a_j = 1`), varied costs — clause / cardinality rows.
    Cardinality,
    /// Mixed positive weights — general covering / packing rows.
    Covering,
    /// Half the weights negative — exercises the complement transform.
    MixedSign,
}

/// Build a knapsack row of `n` variables in the given shape, returning the
/// variables, the slack reduced cost (`None` ⇒ equality row), and the residual.
fn make_knapsack(n: usize, shape: Shape) -> (Vec<KnapsackVar>, Option<Rational>, Rational) {
    let vars: Vec<KnapsackVar> = (0..n)
        .map(|j| {
            let a_j = match shape {
                Shape::Cardinality => 1,
                Shape::Covering => 1 + (j % 9) as i64,
                Shape::MixedSign => {
                    let m = 1 + (j % 5) as i64;
                    if j % 2 == 0 { m } else { -m }
                }
            };
            // Fractional, varied costs stress the ratio comparator (GCD-heavy
            // cross-multiplication of Ratio<i64>) flagged in PERF_FINDINGS §1.4b.
            KnapsackVar {
                id: VarId(j as u32),
                a_j,
                c_j: rat(spread(j), 1 + (j % 7) as i64),
            }
        })
        .collect();

    // Residual that forces a genuine partial fill (≈ a quarter of the positive
    // weight), so the solver must sort and sweep rather than trivially accept
    // or reject everything.
    let sum_pos: i64 = vars.iter().map(|v| v.a_j.max(0)).sum();
    let residual = r((sum_pos / 4).max(1));

    let rc_slack = match shape {
        Shape::Cardinality => Some(rat(1, 3)),
        Shape::Covering => Some(rat(1, 2)),
        Shape::MixedSign => Some(r(1)),
    };
    (vars, rc_slack, residual)
}

fn bench_knapsack(c: &mut Criterion) {
    let mut group = c.benchmark_group("knapsack");

    for n in [100usize, 1_000, 10_000] {
        for (name, shape) in [
            ("cardinality", Shape::Cardinality),
            ("covering", Shape::Covering),
            ("mixed_sign", Shape::MixedSign),
        ] {
            let (vars, rc_slack, residual) = make_knapsack(n, shape);
            // Reused across iterations: the propagation hot path threads buffers
            // so steady-state knapsack solves do not allocate (PERF_FINDINGS §1.4d).
            let mut buffers = KnapsackBuffers::default();
            group.bench_with_input(BenchmarkId::new(name, n), &n, |bch, _| {
                let mut ticks = TickCounter::unlimited();
                bch.iter(|| {
                    let y_c = solve_knapsack_with_buffers(
                        black_box(&vars),
                        black_box(rc_slack),
                        black_box(residual),
                        &mut ticks,
                        &mut buffers,
                    );
                    black_box(y_c);
                    black_box(buffers.forced());
                });
            });
        }

        // Allocating variant of the same covering row, so the per-call
        // allocation overhead (PERF_FINDINGS §1.4d) is visible against the
        // buffer-reusing `covering` benchmark above.
        let (vars, rc_slack, residual) = make_knapsack(n, Shape::Covering);
        group.bench_with_input(BenchmarkId::new("covering_alloc", n), &n, |bch, _| {
            let mut ticks = TickCounter::unlimited();
            bch.iter(|| {
                black_box(solve_knapsack(
                    black_box(&vars),
                    black_box(rc_slack),
                    black_box(residual),
                    &mut ticks,
                ))
            });
        });
    }
    group.finish();
}

// ── conflict analysis ─────────────────────────────────────────────────────────

/// State for a conflict-analysis benchmark, kept alive so `analyze_conflict`
/// can borrow the matrix, trail, and reduced costs.
struct ConflictFixture {
    model: Model,
    trail: Trail,
    rc: ReducedCosts,
    conflict: ConstraintId,
    num_vars: usize,
    num_constraints: usize,
}

/// Build a length-`n` resolution chain that forces conflict analysis to resolve
/// all the way back through the trail.
///
/// Variables `x_0 .. x_n`; reason rows `C_i: x_{i-1} − x_i ≥ 0` (so `x_i` is
/// propagated false once `x_{i-1}` is false); conflict row `x_n ≥ 1` (undershoot
/// when `x_n = 0`). `x_0` is an active virtual literal (`rc1 ≥ θ`) that stops the
/// resolution. Each of the `n` propagated literals triggers one resolution pass,
/// so analysis does Θ(n) passes, each currently rescanning the trail
/// (PERF_FINDINGS §2.3). This generalizes the `resolution_against_inequality`
/// integration test.
fn build_resolution_chain(n: usize) -> ConflictFixture {
    let mut b = ModelBuilder::new();
    let xs: Vec<VarId> = (0..=n).map(|_| b.add_variable(0)).collect();

    let mut reasons = Vec::with_capacity(n);
    for i in 1..=n {
        reasons.push(
            b.add_constraint(&[(xs[i - 1], 1), (xs[i], -1)], 0, false)
                .unwrap(),
        );
    }
    let conflict = b.add_constraint(&[(xs[n], 1)], 1, false).unwrap();
    let model = b.build();

    let num_constraints = model.matrix.num_constraints();
    let num_vars = xs.len();

    let mut trail = Trail::new(num_vars);
    trail.push_virtual(xs[0], false);
    for i in 1..=n {
        trail.push_propagated(
            xs[i],
            false,
            reasons[i - 1],
            PropagationKind::Bound,
            i as u32,
        );
    }

    let mut rc = ReducedCosts::new(&model.obj, num_constraints);
    rc.set_signed(xs[0], r(-2)); // rc1(x_0) = 2 ≥ θ = 1 → active root, stops resolution

    ConflictFixture {
        model,
        trail,
        rc,
        conflict,
        num_vars,
        num_constraints,
    }
}

fn bench_conflict_analysis(c: &mut Criterion) {
    let mut group = c.benchmark_group("conflict_analysis");

    for n in [16usize, 64, 256] {
        let fx = build_resolution_chain(n);
        let mut dir = Direction::new(fx.num_vars, fx.num_constraints);

        // Sanity (runs under `cargo bench -- --test`): the chain must resolve
        // fully to Ok and collapse onto x_0, otherwise we would be timing a
        // short-circuited analysis rather than the intended Θ(n) resolution.
        let result = analyze_conflict(
            fx.conflict,
            ConflictKind::Undershoot,
            &fx.model.matrix,
            &fx.trail,
            &fx.rc,
            r(1),
            &mut dir,
            &mut TickCounter::unlimited(),
            vac_lp::model::VarNames::empty(),
        );
        assert!(
            matches!(result, ConflictAnalysisResult::Ok),
            "resolution chain n={n} did not resolve to Ok"
        );
        assert_eq!(
            dir.coeff(VarId(0)),
            r(1),
            "resolution chain n={n} did not collapse onto x_0"
        );

        group.bench_with_input(BenchmarkId::new("resolution_chain", n), &n, |bch, _| {
            let mut ticks = TickCounter::unlimited();
            bch.iter(|| {
                // `analyze_conflict` resets `dir` internally, so reuse is safe.
                analyze_conflict(
                    black_box(fx.conflict),
                    ConflictKind::Undershoot,
                    black_box(&fx.model.matrix),
                    black_box(&fx.trail),
                    black_box(&fx.rc),
                    black_box(r(1)),
                    &mut dir,
                    &mut ticks,
                    vac_lp::model::VarNames::empty(),
                )
            });
        });
    }
    group.finish();
}

// ── EPT step size ───────────────────────────────────────────────────────────

/// State for a step-size benchmark.
struct StepSizeFixture {
    rc: ReducedCosts,
    dir: Direction,
    rc_fixed: Vec<Option<bool>>,
}

/// Build a `Direction` with `n` positive-coefficient breakpoints from a single
/// wide clause row `Σ x_j ≥ 1` whose variables carry distinct objective
/// coefficients (so the breakpoints are spread out and the sort at `ept.rs:469`
/// does real work). All variables are active virtual literals, so analysis
/// produces a direction with `n` nonzero coefficients and no resolution.
fn build_wide_direction(n: usize) -> StepSizeFixture {
    let mut b = ModelBuilder::new();
    let xs: Vec<VarId> = (0..n).map(|j| b.add_variable(spread(j))).collect();
    let terms: Vec<(VarId, i64)> = xs.iter().map(|&x| (x, 1)).collect();
    let c0 = b.add_constraint(&terms, 1, false).unwrap(); // clause Σx ≥ 1
    let model = b.build();

    let num_constraints = model.matrix.num_constraints();
    let mut trail = Trail::new(n);
    for &x in &xs {
        trail.push_virtual(x, false);
    }

    let rc = ReducedCosts::new(&model.obj, num_constraints);
    let mut dir = Direction::new(n, num_constraints);
    analyze_conflict(
        c0,
        ConflictKind::Undershoot,
        &model.matrix,
        &trail,
        &rc,
        r(1),
        &mut dir,
        &mut TickCounter::unlimited(),
        vac_lp::model::VarNames::empty(),
    );

    StepSizeFixture {
        rc,
        dir,
        rc_fixed: Vec::new(),
    }
}

fn bench_step_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("step_size");

    for n in [16usize, 64, 256, 1_024] {
        let fx = build_wide_direction(n);
        let mut buffers = EptBuffers::default();

        // Sanity under `--test`: must produce a finite Step (not Discard), so we
        // are timing the full breakpoint sweep over n breakpoints.
        let result = compute_step_size_with_buffers(
            &fx.dir,
            &fx.rc,
            &mut TickCounter::unlimited(),
            &fx.rc_fixed,
            &mut buffers,
        );
        assert!(
            matches!(result, EptStepResult::Step(_)),
            "wide direction n={n} did not yield a Step"
        );

        group.bench_with_input(BenchmarkId::new("clause_breakpoints", n), &n, |bch, _| {
            let mut ticks = TickCounter::unlimited();
            bch.iter(|| {
                compute_step_size_with_buffers(
                    black_box(&fx.dir),
                    black_box(&fx.rc),
                    &mut ticks,
                    black_box(&fx.rc_fixed),
                    &mut buffers,
                )
            });
        });
    }
    group.finish();
}

// ── rational arithmetic ───────────────────────────────────────────────────────

fn bench_rational(c: &mut Criterion) {
    let mut group = c.benchmark_group("rational");

    // Plain operator paths (GCD reduction on every step).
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

    // Checked wide (i128-intermediate) variants used on the knapsack / EPT hot
    // paths. These fall back to the running accumulator on overflow so the loop
    // keeps making progress.
    let frac: Vec<Rational> = (1..=1000i64).map(|i| rat(i, i + 1)).collect();

    group.bench_function("checked_add_wide_1000", |b| {
        b.iter(|| {
            let mut acc = r(0);
            for &v in &frac {
                acc = checked_add_wide(acc, v).unwrap_or(acc);
            }
            black_box(acc)
        });
    });

    group.bench_function("checked_mul_wide_1000", |b| {
        b.iter(|| {
            let mut acc = r(1);
            for &v in &frac {
                acc = checked_mul_wide(acc, v).unwrap_or(acc);
            }
            black_box(acc)
        });
    });

    group.bench_function("checked_div_wide_1000", |b| {
        b.iter(|| {
            let mut acc = r(1);
            for &v in &frac {
                acc = checked_div_wide(acc, v).unwrap_or(acc);
            }
            black_box(acc)
        });
    });

    // Overflow-detection path: a multiplication that always overflows i64, so we
    // measure the cost of detecting and reporting overflow (the conservative
    // path that triggers a rounding-zero reset in the solver).
    group.bench_function("overflow_detect_1000", |b| {
        let big = r(i64::MAX / 2);
        b.iter(|| {
            let mut hits = 0u64;
            for _ in 0..1000 {
                if checked_mul(black_box(big), black_box(r(4))).is_err() {
                    hits += 1;
                }
            }
            black_box(hits)
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_knapsack,
    bench_conflict_analysis,
    bench_step_size,
    bench_rational
);
criterion_main!(benches);
