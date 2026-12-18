# VAC-LP

A Rust library that computes valid lower bounds for 0/1 linear programs with
integer coefficients. It implements a variant of Virtual Arc Consistency (VAC)
specialized for linear constraints, combining dual improvements with Boolean
bound propagation and chronological conflict analysis.

The solver is not a general-purpose LP solver. It targets Boolean linear models
arising in MaxSAT, WCSP, and similar combinatorial optimization contexts, and is
designed to be called repeatedly as a preprocessing or bounding component
inside a larger solver.

### Disclaimer

Everything in this repository except for this note is
LLM-generated. For a human-written description of the algorithms,
refer to the published papers below. However, some parts are under
submission, so for anything in the "Beyond the published algorithms"
section, this repository has the only publically available
description.

## Key properties

- **Lower-bound guarantee**: the bound never exceeds the 0/1 optimum. Pure EPT
  updates are LP-dual valid; Boolean bound-consistency forcing can additionally
  raise the bound above the LP relaxation optimum by integer reasoning.
- **Certification**: `--prooflog` writes a VeriPB proof of the reported bound.
- **Incrementality**: `add_variable`, `add_constraint`, `decompose_slack` and a
  tighter upper bound all keep the dual state, and the next solve continues from
  it. Two cases can lose bound: a decomposition while learned rows are held, and,
  in pure-LP mode or with a fractional bound, an upper bound below some column's
  cost, which clamps that cost. Repeated `solve()` calls are idempotent
  once VAC-consistent.
- **Determinism**: budgets use abstract ticks rather than wall-clock time, so a
  fixed binary follows the same budgeted trajectory across runs.
- **Exact arithmetic**: the default backend stores exact dyadic values; the
  `--no-default-features` reference backend uses `Ratio<i64>`. Neither silently
  rounds scalar operations.
- **C++ interop**: the library exposes a `cxx`-based FFI and builds as both an `rlib`
  and a static library (`libvac_lp.a`).

## Algorithm overview

The starting point is F∅IC + VAC as described in:

- Cooper et al., "Soft arc consistency revisited", *AIJ* 174 (2010) 449–478. — VAC and
  the θ-scheduling optimization (VAC_ε).
- Montalbano, de Givry, Katsirelos, "Multiple-choice knapsack constraint in graphical
  models", *CPAIOR* 2022. — F∅IC for PB constraints, knapsack LP solving, and EPTs
  for linear constraints.
- Montalbano, de Givry, Katsirelos, "Virtual Arc Consistency for
  Linear Constraints in Cost Function Networks". *ICTAI* 2025 — VAC
  for linear constraints with a slightly more complicated algorithm.
- Dlask & Werner, "Bounding linear programs by constraint propagation", *CP* 2020. —
  BCA generalization of VAC to arbitrary linear constraints.

At a high level:

1. **F∅IC**: for each constraint, solve its continuous knapsack LP and apply
   the resulting Equivalence Preserving Transformation (EPT) to tighten the
   dual; rows sharing a column with an improved row are revisited.
2. **VAC loop**: pick a threshold θ and virtually fix all variables
   whose reduced cost exceeds θ. Propagate, detect conflicts, use
   a single chronological reverse-trail analysis to combine existing
   constraints into an improving direction, solve another knapsack LP
   to find the maximum feasible step, then apply the EPT for that
   direction with the computed step. Repeat until no conflicts remain
   at the current θ, then lower θ.
3. **Termination**: stop when θ falls to the convergence tolerance
   (VAC-consistent), when the problem is found infeasible, or when the tick
   budget is exhausted.

### Beyond the published algorithms

The solver goes well past the papers above. The main additions, each described
in [`docs/ALGORITHM.md`](docs/ALGORITHM.md):

- **Integer reasoning, not only LP reasoning.** Boolean bound-consistency
  forcing and knapsack fixing use the 0/1 domain, so the bound can exceed the
  LP relaxation optimum (§7.1–7.2). Optional cutting-planes conflict analysis,
  as in pseudo-Boolean solvers, learns rows when a conflict yields no LP
  direction, including rows over integer slack variables (§9.5–9.6).
- **A propagation engine.** A prioritized queue over propagator families (§7.4):
  bound consistency, single-row knapsack LP propagation (§7.2), guided replay
  of the previous successful propagation (§7.3), table propagation of cost
  functions from WCSP local-polytope encodings (§7.5), and rows derived from
  nested constraints (§7.6).
- **Directions from an LP oracle.** Optionally, a Farkas certificate of the
  θ-restricted LP, found by HiGHS or a built-in least-squares method, is used
  as a direction (§6.6). `--learn-lsq` (learning plus the least-squares oracle)
  is the recommended configuration when bound matters more than time.
- **Upper bounds.** With an upper bound, reduced-cost fixing feeds the root
  closure (§12).
- **Exact, checked arithmetic.** Dyadic or rational scalars with no silent
  rounding (§5.1).
- **Certified bounds.** `--prooflog` writes a VeriPB proof of the reported
  bound or of infeasibility ([`docs/VERIPB.md`](docs/VERIPB.md)).
- **Incremental use and deterministic budgets** (below).

See [`docs/ALGORITHM.md`](docs/ALGORITHM.md) for the full description, and
[`docs/BOUND_QUALITY.md`](docs/BOUND_QUALITY.md) for what limits the bound.
Completed design and performance investigations are recorded in
[`docs/NOTEBOOK.md`](docs/NOTEBOOK.md); [`docs/PERF_FINDINGS.md`](docs/PERF_FINDINGS.md) contains
only performance ideas that have not yet been explored.

## Rust API

Add to `Cargo.toml`:

```toml
[dependencies]
vac-lp = { path = "path/to/vac-lp" }
```

```rust
use vac_lp::model::VarId;
use vac_lp::solver::{Solver, SolveResult};

let mut solver = Solver::new();

// Add variables with objective coefficients. The model-building calls are
// fallible: they return `Result<_, MisuseError>`, reporting a violated
// precondition (a repeated or unknown variable, a relaxed upper bound, ...)
// rather than corrupting the model or panicking.
let x0 = solver.add_variable(1)?;
let x1 = solver.add_variable(2)?;
let x2 = solver.add_variable(3)?;

// Variables carry the implicit Boolean domain x in [0, 1]. Explicit
// box-bound rows (x >= 0, -x >= -1, or looser) are accepted but ignored:
// they keep their public ID and report a zero dual multiplier.

// Add constraints: Σ terms >= rhs  (is_equality = false for >=, true for =).
let c0 = solver.add_constraint(&[(x0, 1), (x1, 1), (x2, 1)], 1, false)?;

match solver.solve() {
    SolveResult::VACConsistent => {
        println!("Lower bound: {}", solver.lower_bound());
    }
    SolveResult::Infeasible     => println!("Infeasible"),
    SolveResult::BudgetExhausted => println!("Partial: {}", solver.lower_bound()),
    SolveResult::InvalidModel => unreachable!("bounds are implicit"),
}

// Access the dual solution.
println!("dual[0] = {}", solver.dual_multiplier(c0));
println!("rc(x0=0) = {}", solver.reduced_cost(x0, false));
println!("rc(x0=1) = {}", solver.reduced_cost(x0, true));
```

### Tick budget

To bound solver time, create the solver with a tick budget:

```rust
let mut solver = Solver::with_budget(1_000_000);
```

Ticks are deterministic integer counters calibrated to approximate wall-clock time on
a target machine.

### Incremental use

Structural changes warm-start the dual solution:

```rust
solver.add_constraint(&[(x0, 1), (x1, 1)], 1, false)?;
solver.solve();
let lb1 = solver.lower_bound();

solver.add_constraint(&[(x1, 1), (x2, 1)], 1, false)?;  // warm-start preserved
solver.solve();                                           // continues from lb1
let lb2 = solver.lower_bound();                          // lb2 >= lb1
```

### Slack decomposition

For MaxSAT integration, a continuous slack can be decomposed into a unary encoding:

```rust
let c = solver.add_constraint(&[(x0, 1), (x1, 2)], 1, false)?;
// max_slack = 1 + 2 − 1 = 2; n must be >= max_slack.
let (order_vars, equality_vars) = solver.decompose_slack(c, 2).unwrap();
```

## C++ API

The library exposes a `cxx`-based bridge. Add it to your build system (see `build.rs`
and `cxx/src/test.cc` for a complete example) and include the generated headers:

```cpp
#include "vac_lp/src/ffi.rs.h"

vac_lp::Config cfg{ .tick_budget = UINT64_MAX, .trace_path = "" };
auto solver = vac_lp::new_solver(cfg);

uint32_t x0 = solver->add_variable(1);
uint32_t x1 = solver->add_variable(1);
for (uint32_t x : {x0, x1}) {
    uint32_t bound_var[] = {x};
    int64_t lower[] = {1}, upper[] = {-1};
    solver->add_constraint(bound_var, lower, 0, false);   // x >= 0
    solver->add_constraint(bound_var, upper, -1, false); // x <= 1
}
rust::Slice<const uint32_t> vars{ &x0, 2 };
rust::Slice<const int64_t>  cfs { (int64_t[]){1, 1}, 2 };
solver->add_constraint(vars, cfs, 1, false);

auto result = solver->solve();
if (result.stop_reason == vac_lp::SolveStatus::VACConsistent) {
    // The solver converged.
}
// result.lower_bound_num / result.lower_bound_den: the dual bound.
// If it does not fit the i64 rational it is rounded down, and
// solver->bound_is_exact() is false: the exported dual then proves a
// higher bound than the one reported.
```

The static library is built automatically by Cargo: `target/debug/libvac_lp.a` (or
`target/release/libvac_lp.a`). Link it with `-lpthread -ldl`.

### Standalone FFI driver and validation

`cxx/src/driver.cc` is a retained C++ command-line driver that loads and solves
through the public FFI. It exports the complete dual and both reduced costs for
every variable, then independently verifies inequality-multiplier signs, zero
dual slack in every column, lower-bound reconstruction, reduced-cost
non-negativity, and node consistency using arbitrary-precision arithmetic.
Its JSON `validation_status` is `passed` for a checked dual, `requires-veripb`
for an infeasible result, `not-applicable` for an invalid model, or `disabled`
when invoked with `--no-validate`.

```bash
scripts/build_ffi_driver.sh
target/release/vac-lp-ffi --clamp instances/fixtures/worked_example.lp
```

To compare it with the Rust command-line driver over every regression instance
and every path selected by `instances/miplib-2017-interesting.csv`:

```bash
scripts/compare_ffi_driver.py --require-all > comparison.tsv
```

The comparison alternates driver order, reports median solve/load/validation
and process-wall times, and requires exact agreement on the bound, stop reason,
and deterministic tick count. Use `--repetitions N` to change the default of
three repetitions.

## Standalone binary

```
cargo build --bin vac-lp
./target/debug/vac-lp [OPTIONS] <input.lp>

Options:
  --tick-budget <N>         Tick budget per solve (0 = unlimited)
  --output-format <fmt>     text (default) or json
  --clamp                   Add missing bounds and restrict wider bounds to [0,1]
  --prooflog                Write ./<stem>.opb and a VeriPB proof ./<stem>.pbp
  --learn-lsq               Learned rows plus the least-squares LP oracle
  -q, --quiet               Print only the lower bound value
```

Run `vac-lp` with no input file to list every option.

The binary accepts the supported CPLEX `.lp` and MPS subsets, including gzip and
xz-compressed input. By default every variable must have explicit lower and
upper bounds within `[0,1]`. `--clamp` explicitly opts into adding missing
bounds or restricting wider domains to `[0,1]`; the solver then computes a bound
for the resulting 0/1 problem.

A `.wcsp` file (toulbar2's weighted CSP format, extensional cost functions of
any arity) is read as its local polytope: value and tuple indicators,
normalization and marginalization rows. The hard linear constraints
`knapsack`, `knapsackp` and `knapsackv` become inequality rows over the value
indicators; other cost functions in intension are rejected. Each cost function is then propagated
by the table propagator rather than row by row (docs/ALGORITHM.md §7.5).
`--wcsp-ub` uses the file's upper bound for reduced-cost fixing, `--no-tables`
propagates the rows one by one, and `--no-derived-tables`,
`--no-binary-tables` and `--table-cover` select table variants for
measurement.

```
$ ./target/debug/vac-lp --clamp instances/fixtures/worked_example.lp
Lower bound: 1
Ticks: 28
Stop reason: VAC-consistent

Dual solution:
  constraint 0: 1

Reduced costs:
  x0: rc[0]=0 rc[1]=0
  x1: rc[0]=0 rc[1]=0
  x2: rc[0]=0 rc[1]=0
```

## Incremental API traces

Call `Solver::enable_api_trace(path)` before configuring the solver to record
incremental API calls as newline-delimited JSON. Every call is written before
it runs and flushed immediately, so a crash leaves the failing call in the
trace. `finish_api_trace()` flushes the file and reports delayed I/O errors.

```rust
let mut solver = vac_lp::solver::Solver::new();
solver.enable_api_trace("session.ndjson")?;
// add_variable, add_constraint, solve, modify_constraint, ...
solver.finish_api_trace()?;
```

The C++ bridge exposes the same `enable_api_trace` and `finish_api_trace`
methods. Live NDJSON traces and formatted JSON documents can be replayed with
`vac_lp::api_trace::replay_file`. Checked-in incremental regressions live in
`instances/incremental-fixtures`; JSON fixtures may assign symbolic aliases to
returned variable and constraint IDs. Rational values are strings such as
`"3/2"`, and exact ticks are checked only when an observation includes `ticks`.

## Perfetto tracing

Pass `--trace <path>` to emit a Perfetto `.pftrace` file for profiling:

```
cargo run --bin vac-lp -- --trace out.pftrace instance.lp
```

Open `out.pftrace` in [Perfetto UI](https://ui.perfetto.dev) to inspect per-charge-point
tick usage. The trace carries two kinds of event: instants at each tick charge
(`charge_span!`), annotated with the amount charged, and nested duration slices over the
solver's phases (`trace_scope!`), which give each region a width to compare that amount
against.

## Tick calibration tool

The `vac-calibrate` binary runs the solver on a set of instances with tracing enabled and
reports two things: how well each charge point's ticks predict its wall time
(**correlation**), and how much of the solve any charge point covers at all
(**coverage**).

```
cargo build -p vac-calibrate
./target/debug/vac-calibrate [--binary <vac-lp>] [--threshold <r2>]
                             [--gap-threshold <f>] [--min-gap-ms <f>]
                             [--solver-arg <arg>]... <instances...>
```

`--solver-arg` is repeatable and passes extra flags through to `vac-lp` (`--clamp` and a
`--budget` are the usual ones).

### Correlation

A linear regression of wall time against tick amount, per charge point:

```
Charge Point             Count   Total Ticks   Total Time(ms)      R²  Status
--------------------------------------------------------------------------------
ept_apply                  128           512          103.200   0.9821  OK
knapsack_sort              512         32768          214.500   0.9654  OK
prop                      1024         65536          389.100   0.7830  WARN

WARN: one or more charge points have R² < 0.85
```

A `WARN` status indicates that the tick model for that charge point is poorly linear on
this hardware; the cost constants in `src/ticks.rs` may need adjustment.

### Coverage

Correlation only ever sees code that *does* charge, so it cannot detect the other way
ticks drift from wall time: solving spending its time in code no charge point covers.
The solver marks regions with `trace_scope!`, which emit duration slices; the coverage
pass subtracts each region's nested children from its total to get its **self time**, and
attributes charge instants to the innermost region enclosing them. Self time in a region
that charges nothing is a **gap** — real wall time the tick counter never saw.

```
Span                                       Calls    Total(ms)     Self(ms)     Self ticks   ns/tick
solve                                          1     2068.054        4.220              0       GAP
  vac                                          1     2061.786        5.283              0       GAP
    theta_level                               36     2020.877        0.101              0       GAP
      vac_pass                               818     2001.240       37.286        9323165     3.999
        prepare_pass                         818      111.302      111.302              0       GAP
        propagation                          818      501.745      501.745      269660204     1.861
        conflict_analysis                    782      331.048      331.048        9134212    36.243

Traced wall time (outermost spans): 2068.054 ms
  charged       1776.249 ms  ( 85.9%)  in regions that charge ticks
  GAP            291.805 ms  ( 14.1%)  in regions that charge nothing
```

Gaps are then listed largest-first, and the run is flagged when the uncharged fraction
exceeds `--gap-threshold` (default 0.10); `--min-gap-ms` hides regions too small to be
worth chasing. The gap is a **lower bound**: a region counts as charged if it charges
anything at all, so a coarse region hides uncharged work inside itself, and marking more
regions can only move the figure up.

The `ns/tick` and `R²` columns compare the charged regions against each other. `R²` fits
a region's measured duration against the ticks charged inside it, across its occurrences
— a fit the per-charge-point regression cannot produce, since its intervals between
adjacent instants are mostly timer noise. A region with high `R²` and an off-average
`ns/tick` has the right charge formula and a mis-scaled constant; low `R²` means the
formula is missing a term, and no constant will fix it.

A final table compares each instance's process wall time against the traced region, which
covers the solve only — the difference is reading and building the model.

This is primarily meant to be used during development to measure time
deterministically, approximating actual performance on *some* real
machine, not to adjust to each individual user's hardware.

## Building

**Requirements**: Rust stable (edition 2024), `g++` for the C++ bridge tests
(optional), and Boost headers for the standalone FFI driver's arbitrary-precision
validator.

```bash
cargo build                           # debug build
cargo build --release                 # optimised build
cargo test --workspace                # dyadic test suite
cargo test --workspace --no-default-features --features vac-api-fuzz/checker \
    --target-dir target/rational      # rational (reference) test suite
cargo clippy --workspace --lib --bins --tests -- -D warnings
cargo clippy --workspace --all-targets --no-default-features \
    --features vac-api-fuzz/checker --target-dir target/rational -- -D warnings
./scripts/regression.sh [--rational]  # bound regression suite
```

The default build is the dyadic backend; the rational reference backend always
builds into `target/rational`, so `target/release` is always the dyadic build.
`vac-lp --version` reports which backend a binary is.

CI is configured in `.gitlab-ci.yml` (GitLab) and mirrored in
`.github/workflows/ci.yml` (GitHub Actions). Both run lint, tests, benchmark
compile-checks, and regression checks on every push.
