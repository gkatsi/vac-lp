# CLAUDE.md — VAC-LP

## Build and test

The **default features select the dyadic `{base, exp}` scalar backend**; the
exact `Ratio<i64>` reference (oracle) backend is `--no-default-features`. CI
runs both backends for lint/test; benches are Rational-backend artifacts and
build only with `--no-default-features`.

```bash
cargo fmt --all                                                 # format
cargo clippy --workspace --lib --bins --tests -- -D warnings   # lint, dyadic (zero warnings)
cargo clippy --workspace --all-targets --no-default-features -- -D warnings  # lint, rational
cargo test --workspace                                          # all tests (dyadic)
cargo test --workspace --no-default-features                    # all tests (rational)
cargo build -p vac-lp --bin vac-lp                              # standalone binary (dyadic)
cargo bench --no-default-features --bench vac_bench -- --test  # compile-check benchmarks
```

CI (`.gitlab-ci.yml`) runs exactly these checks in order: lint → test → bench →
regression. All must pass before merging.

## Project structure

```
src/           Core library (rlib + staticlib for C++ linking)
  rational.rs     Exact arithmetic: Rational = Ratio<i64>
  dyadic.rs       Dyadic {base, exp} scalar (base · 2^exp)
  scalar.rs       ActiveScalar alias: Dyadic (default) or Rational (--no-default-features)
  model.rs        VarId, ConstraintId, ModelBuilder
  sparse.rs       CSR (ConstraintMatrix) and CSC (VariableIndex)
  reduced_costs.rs  rc[j], rc_slack[i], delta_zero
  ticks.rs        Deterministic tick budget and cost constants
  trail.rs        Assignment trail and PropQueue
  knapsack.rs     Continuous knapsack LP solver
  propagation.rs  Three-phase constraint propagation
  conflict.rs     CDCL-style conflict analysis → Direction
  ept.rs          Elementary projection, step-size computation
  vac.rs          Main VAC loop and F∅IC preprocessing
  solver.rs       Public Solver API (incremental, warm-start)
  lp_parser.rs    CPLEX .lp format parser
  trace.rs        Perfetto tracing (always compiled in)
  ffi.rs          C++ interop via cxx bridge
  bin/vac-lp.rs   CLI binary

tools/calibrate/  Standalone tick-calibration tool
tests/            Integration and unit tests (one file per module)
benches/          Criterion benchmarks
instances/        CPLEX .lp test instances
```

## Algorithm terminology

- **δ_∅** (`delta_zero`) — the global lower bound accumulated so far.
- **rc[j]** — signed reduced cost for variable j: `rc[j] = rc[j][0] − rc[j][1]`.
  - `rc0(j) = max( rc[j], 0)` — cost of setting x_j = 0.
  - `rc1(j) = max(−rc[j], 0)` — cost of setting x_j = 1.
- **rc_slack[i]** — dual multiplier for constraint i (also called the slack reduced cost).
- **θ (theta)** — variable-fixing threshold; halved each pass when no progress.
- **EPT** — Elementary Projection Transform: updates rc, rc_slack, delta_zero by applying a direction.
- **Direction** — a set of per-constraint coefficients d_E computed by conflict analysis.
- **F∅IC** — preprocessing pass that tightens the bound constraint-by-constraint before the VAC loop.

When writing comments, documentation, commit messages, and explanations, use only
established linear programming / constraint programming terminology. Avoid
terminology specific to this codebase, unless necessary to express yourself.

## Key invariants

- **Node consistency**: after every EPT, `rc0(j) ≥ 0` and `rc1(j) ≥ 0` for all j.
- **Dual feasibility**: `Σ_i rc_slack[i] * a_{ij} + signed_rc[j] = obj[j]` for all j.
- **Lower bound**: `delta_zero ≤ IP_opt` always (the integer optimum); it increases
  monotonically. Pure EPT keeps `delta_zero ≤ LP_opt`, but **bound-consistency forcing is
  integer reasoning** — it can round a fractional variable to an integer (e.g. `x≤0.5 ⇒ x=0`)
  and bank bound *above* the LP optimum. So `delta_zero ≤ LP_opt` holds only without
  BC-forcing; the general guarantee is `≤ IP_opt`. (This is why `--prooflog` can't emit a pure
  LP-dual certificate for such bounds — see `ProofLogError::BoundNotCertifiable`.)
- **Determinism**: tick charges are integer constants; given the same instance, the solver
  always produces the same output regardless of platform clock. Determinism means *run-to-run
  reproducibility for a fixed binary*, not stability across code changes. The load-bearing
  guarantee is: **the same binary, run twice with the same tick budget, stops at exactly the
  same bound** — something a *CPU-time* budget could never promise, which is the whole reason
  ticks exist. It is emphatically **not** a guarantee that a source change reproduces the prior
  trajectory bit-for-bit.
  - Ticks are a deterministic proxy for true CPU time, so they should stay correlated with it:
    if a change alters the work performed (adds, removes, or reorders operations), the tick
    count is *expected* to change to match. Do not preserve a prior tick total by re-inserting
    work the new code no longer does — update any exact-tick test fixtures to the new values
    instead.
  - **Bit-identity across source changes is a convenience, not a requirement.** Aim to preserve
    it when it's cheap (it keeps the regression corpus a clean diff), but it is fine to make a
    change that alters the trajectory — different propagation order, a different improving
    direction, a coarser step, fixings discovered in a different order — *as long as the change
    is made consciously* and the new bounds are still validated (dual-certified / regression
    manifest re-derived). Never bend an algorithm to chase a prior bound. When a change is
    deliberately non-bit-identical, say so and re-pin the affected `expected*.tsv` /
    exact-tick fixtures to the new values.
- **Scalar arithmetic**: the default backend stores exact dyadic values and the
  `--no-default-features` oracle stores exact `Ratio<i64>` values. Checked operations never
  round silently. Non-representable candidates are blocked or abandoned; a positive EPT step
  may be rounded downward to a representable dyadic step without violating feasibility.

## Coding conventions

- `ALGORITHM.md` describes the current solver and is the authoritative algorithm reference.
- Newtypes `VarId(u32)` and `ConstraintId(u32)` are used everywhere; never pass bare integers
  where an ID is expected.
- `ReducedCosts` is the single source of truth for all dual state; do not cache rc values
  outside it.
- Solver hot paths should not allocate during solving. Buffers may grow when needed, but after
  use they should be cleared and reused rather than dropped and recreated. In particular,
  propagation, conflict analysis, EPT, and knapsack code should treat fresh `Vec` / `HashMap`
  allocation in the steady state as a performance bug.
- Prefer solver APIs that group state into a small number of structs, ideally along the lines of
  `Problem`, `State`, `Buffers`, and `Stats`, rather than long argument lists. Keeping function
  signatures compact helps both readability and `clippy`, even if it takes some care to borrow
  subfields cleanly.
- Tests use `r(n)` / `rat(n, d)` helpers from `rational.rs` and `Rational::from`.
- Tracing is always compiled in. Overhead when no trace output is installed: one TLS
  read + `RefCell` borrow per `charge_span!` call, ~3–5 ns each.
- C++ interop: rationals cross the FFI as `(i64, i64)` num/den pairs (`RationalFfi`);
  Rust panics must not cross the bridge.
- VeriPB proof logging conventions and principles are detailed in
  `VERIPB.md`. Read this document before doing any work on
  VeriPB-related parts of the code.

## Adding a new charge point

1. Pick cost constants in `ticks.rs` (`ALPHA` = per-item, `BETA` = fixed overhead).
2. Call `ticks.charge(n * ALPHA + BETA)` at the appropriate site in the algorithm.
3. Add a `charge_span!("name", tick_amount)` call in `trace.rs` wrappers if tracing
   for the calibration tool is desired.
4. Update `ticks_tests.rs` to assert the new constants are non-zero.

## Incremental usage pattern

```rust
let mut solver = Solver::new();
let x = solver.add_variable(1)?;   // warm-start guaranteed
let c = solver.add_constraint(&[(x, 1)], 1, false)?;
solver.solve();                    // converge
solver.add_constraint(...)?;       // incremental: preserves dual state
solver.solve();                    // continues from prior bound
```

The model-building calls are fallible: `add_variable`, `add_constraint`,
`modify_constraint`, `decompose_slack`, and `try_set_upper_bound` (and
`ModelBuilder::add_constraint`) return `Result<_, MisuseError>`, reporting a
violated precondition — a repeated or unknown variable, an unknown or
non-modifiable constraint, a non-decomposable row, a relaxed upper bound, or a
negative-objective column added after reduced-cost fixing — rather than
silently corrupting the model or panicking. Over the C++ bridge these surface as
a thrown `rust::Error`. `decompose_slack` and `modify_constraint` also support
incremental use; see `solver.rs`.
