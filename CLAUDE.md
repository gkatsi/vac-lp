# CLAUDE.md — VAC-LP

## Build and test

The **default features select the dyadic `{base, exp}` scalar backend**; the
exact `Ratio<i64>` reference (oracle) backend is `--no-default-features`. CI
runs both backends for lint/test; benches are Rational-backend artifacts and
build only with `--no-default-features`.

**The two backends never share a target directory.** `--no-default-features`
always carries `--target-dir target/rational`, so:

> `target/release` is **always** the dyadic build.
> `target/rational/release` is **always** the oracle.

Keep it that way in any new command or script. A shared directory lets whichever
backend built last decide what a later `target/release/...` path means, and the
result reads as a real measurement: a different trajectory, a shifted rate, a
bound that moved. `cargo bench` and `cargo test` build the package's *binaries*
too, so an innocuous-looking rational bench step is enough to replace
`target/release/vac-lp`.

```bash
cargo fmt --all                                                 # format
cargo clippy --workspace --lib --bins --tests -- -D warnings   # lint, dyadic (zero warnings)
cargo clippy --workspace --all-targets --no-default-features --target-dir target/rational -- -D warnings
cargo test --workspace                                          # all tests (dyadic)
cargo test --workspace --no-default-features --target-dir target/rational
cargo build -p vac-lp --bin vac-lp                              # standalone binary (dyadic)
cargo bench --no-default-features --target-dir target/rational --bench vac_bench -- --test
./scripts/regression.sh [--rational]                            # bound regression suite
```

`regression.sh` builds the binary for the backend you ask for and pairs it with
that backend's manifest; do not hand it a binary built elsewhere unless you also
set `MANIFEST`. `build_ffi_driver.sh` and `build_ffi_api_driver.sh` follow the
same rule: with `CARGO_FEATURE_ARGS=--no-default-features` they build from and
write to `target/rational`.

**The binary says which backend it is** — `vac-lp --version`, a `Backend:` line
on every text run, and a `"backend"` field in the JSON. `vac-calibrate` prints
what the binary it was handed reports before it measures anything. Check it
before trusting a number: tools are pointed at binaries *by path* (`--binary`, a
copy in a scratch directory), where no build rule can protect them.

CI (`.gitlab-ci.yml`) runs exactly these checks in order: lint → test → bench →
regression. All must pass before merging.

## Performance work

Three committed documents govern performance work; consult them before starting:

- **`PERF_FINDINGS.md`** — the queue of *untried* performance directions,
  ordered by present estimate of value. Pick the next experiment from here.
  Re-profile the current binary before choosing: the ordering can drift as the
  solver changes.
- **`NOTEBOOK.md`** — the historical record of completed investigations,
  measurements, and *rejected* experiments, plus general lessons. Check it to
  avoid re-running a dead end. **Update it as findings land** (what was measured,
  the numbers, and whether the change was retained or reverted), and move any
  item that graduates out of `PERF_FINDINGS.md`.
- **`TICKS.md`** — the tick cost model and its calibration methodology: the rules
  the investigations in `NOTEBOOK.md` produced, distilled. Consult it for any
  work touching `ticks.rs`, `charge_span!`, `trace_scope!`, or `vac-calibrate`.

## Algorithm terminology

- **δ_∅** (`delta_zero`) — the global lower bound accumulated so far.
- **rc[j]** — signed reduced cost for variable j: `rc[j] = rc[j][0] − rc[j][1]`.
  - `rc0(j) = max( rc[j], 0)` — cost of setting x_j = 0.
  - `rc1(j) = max(−rc[j], 0)` — cost of setting x_j = 1.
- **rc_slack[i]** — dual multiplier for constraint i (also called the slack reduced cost).
- **θ (theta)** — variable-fixing threshold; halved each pass when no progress.
- **tolerance** — convergence tolerance (default `2^-20`, `Solver::set_tolerance`).
  The loop stops when θ falls to it, or when a step gains bound but no more than
  it. A step gaining *nothing* does not stop the loop — that means θ is still too
  coarse, and the schedule lowers it instead.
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
  BC-forcing; the general guarantee is `≤ IP_opt`.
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

## Ticks and charge points

`TICKS.md` is the authoritative reference for the tick cost model: what ticks
guarantee, how to add a charge point, how to read a `vac-calibrate` fit, and how
to measure a change to the constants. **Read it before adding a charge point,
changing a cost constant, or quoting a tick measurement.** The rules that catch
people most often:

- **One constant prices one kind of work.** Split an `ALPHA` that covers two call
  sites with different per-item costs.
- **Charge for work actually performed** — a charge placed before the test that
  skips the work prices work not done. `TICKS.md` records the one deliberate
  exception and why it is one.
- **Always pass `items =`** to `charge_span!` unless the charge is a flat
  per-call cost; without it `vac-calibrate` can only recover `n` by dividing by
  the constant under test.
- **Mark a region with `trace_scope!`** even before it has a charge point — a
  region that charges nothing is reported as a gap.
- **Quote tick counts, not milliseconds.** Ticks are deterministic; a single
  calibration run at region scale is noise. For a wall-clock change under a few
  percent, count cycles (`perf stat -e cycles` under `taskset`) rather than
  timing it — on a loaded machine `hyperfine`'s σ can exceed the effect and
  invert its sign.
- **Stop when the budget is a good enough proxy.** What matters is ns/tick
  agreeing across instances (`vac-calibrate` prints it per instance with the
  spread); it is 3.0× and serviceable. Individual constants being several times
  off costs nothing while that holds — fix *shapes*, not values, until an
  instance falls outside the band.
- **Read the rate, not only R².** Coverage asks whether a region is charged, R²
  whether the formula has the right shape, and `ns/tick` whether it has the right
  scale — they fail independently. `vac-calibrate` flags the last two.
- **Read a multi-instance rate per trace, not merged.** The merged `ns/tick` is
  weighted by instance size, so the largest input sets it and a constant correct
  where it was fitted can still read `MISPRICED`.
- **Check the backend before trusting a measurement.** `vac-calibrate` prints it;
  so does `vac-lp --version`. See "Build and test" for why a path is not enough.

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
