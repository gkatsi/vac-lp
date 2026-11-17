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
cargo clippy --workspace --all-targets --no-default-features --features vac-api-fuzz/checker --target-dir target/rational -- -D warnings
cargo test --workspace                                          # all tests (dyadic)
cargo test --workspace --no-default-features --features vac-api-fuzz/checker --target-dir target/rational
cargo build -p vac-lp --bin vac-lp                              # standalone binary (dyadic)
cargo bench --no-default-features --target-dir target/rational --bench vac_bench -- --test
./scripts/regression.sh [--rational]                            # bound regression suite
```

`--no-default-features` also turns off `vac-api-fuzz`'s default `checker`
feature, the linked VeriPB that certifies the fuzzer's proofs. Without
`--features vac-api-fuzz/checker` the rational lint and test quietly skip every
proof-checking test in that crate, so ask for it by name.

`regression.sh` builds the binary for the backend you ask for and pairs it with
that backend's manifest; do not hand it a binary built elsewhere unless you also
set `MANIFEST`. `build_ffi_driver.sh` and `build_ffi_api_driver.sh` follow the
same rule: with `CARGO_FEATURE_ARGS=--no-default-features` they build from and
write to `target/rational`.

The Farkas oracle (`--oracle-directions`) needs the `highs` feature, which
links a static HiGHS from `HIGHS_LIB_DIR` (`scripts/build_highs.sh` builds one
and prints the directory). Build it into `target/highs`, never `target/release`;
`scripts/oracle_smoke.sh target/highs/release/vac-lp` is the CI check (VeriPB on
its proofs, bounds pinned in `instances/regression/expected-oracle.tsv`).

**The binary says which backend it is** — `vac-lp --version`, a `Backend:` line
on every text run, and a `"backend"` field in the JSON. `vac-calibrate` prints
what the binary it was handed reports before it measures anything. Check it
before trusting a number: tools are pointed at binaries *by path* (`--binary`, a
copy in a scratch directory), where no build rule can protect them.

CI (`.gitlab-ci.yml`, mirrored for GitHub in `.github/workflows/ci.yml`; change
both together) runs exactly these checks in order: lint → test → bench →
regression. All must pass before merging.

### Minimizing a failing instance

To shrink an LP file that shows a bug (a panic, an assertion, two builds or two
flags disagreeing on the bound), use `scripts/lp_minimize.py`. It is a delta
debugger driven by any shell predicate. It deletes rows and terms and shrinks
coefficients while the predicate keeps exiting 0:

```bash
scripts/lp_minimize.py --timeout 10 big.lp small.lp -- sh -c \
    'test "$(target/release/vac-lp {} | grep "^Lower bound")" != \
          "$(target/release/vac-lp --no-quiet-rows {} | grep "^Lower bound")"'
```

The predicate should check that the bug is still there, not merely that the run
fails: a bare `! vac-lp {}` happily shrinks a soundness bug down to a parse
error. Columns that are in no row are kept unless you pass `--drop-columns`,
since renumbering them often changes the trajectory. See the script's docstring
for the details. `tools/api-fuzz --minimize` is the counterpart for API-call
programs the fuzzer found; it does not take LP files.

`scripts/random_debug.py` generates random small 0/1 LPs and runs builds with
the `release-debug` profile (debug assertions and overflow checks at release
speed) under every cut mode and propagation switch. It fails on a panic, a hang,
or a bound above the enumerated optimum. The scheduled `random-debug` CI job
runs it on both backends (`target/release-debug`,
`target/rational/release-debug`); its failures are inputs for
`lp_minimize.py`. With `--tables` it generates small weighted CSPs with linear
constraints instead (`.wcsp`, tables beside inequalities), run by the
scheduled `random-debug-tables` job; `lp_minimize.py` cannot shrink those. With `--tables` it generates small weighted CSPs with linear
constraints instead (`.wcsp`, tables beside inequalities), run by the
scheduled `random-debug-tables` job; `lp_minimize.py` cannot shrink those.

## Performance work

Three committed documents govern performance work; consult them before starting:

- **`docs/PERF_FINDINGS.md`** — the queue of *untried* performance directions,
  ordered by present estimate of value. Pick the next experiment from here.
  Re-profile the current binary before choosing: the ordering can drift as the
  solver changes.
- **`docs/NOTEBOOK.md`** — the historical record of completed investigations,
  measurements, and *rejected* experiments, plus general lessons. Check it to
  avoid re-running a dead end. **Update it as findings land** (what was measured,
  the numbers, and whether the change was retained or reverted), and move any
  item that graduates out of `docs/PERF_FINDINGS.md`.
- **`docs/TICKS.md`** — the tick cost model and its calibration methodology: the rules
  the investigations in `docs/NOTEBOOK.md` produced, distilled. Consult it for any
  work touching `ticks.rs`, `charge_span!`, `trace_scope!`, or `vac-calibrate`.

### Benchmark corpora

The committed corpus is `instances/regression` (bound regression, LFS) plus
`instances/miplib-2017-interesting.csv`. Four larger sets live outside the
repository and are reachable through gitignored symlinks in the tree, so `ls`
shows them:

| symlink | what | n |
|---|---|---:|
| `miplib-2017/` | MIPLIB 2017, `.mps.gz` (needs `--clamp`) | — |
| `pb-lp/` | PB25 evaluation, `OPT-LIN`, `intsize <= 24` | 413 |
| `maxsat-2024-lp/` | MaxSAT evaluation 2024, under 50 MB | 510 |
| `evalgm/` | WCSP/CFN/MRF graphical models, `.wcsp(.xz)`, read directly | ~3000 |

`pb-lp/` and `maxsat-2024-lp/` are generated by `scripts/opb2lp.py` and
`scripts/wcnf2lp.py`; both emit `.lp.xz` with an explicit `Bounds` section, so
they need no `--clamp`. Use them for anything where four instances cannot
separate a change — see `docs/NOTEBOOK.md`, "Two new corpora". Rules that cost real
time to learn:

- **Bounds are deterministic, timings are not.** A parallel sweep is fine for
  bounds and useless for wall time; it inflates every run by roughly 1.6× at
  six-way, which is enough to manufacture a timeout that does not exist.
- **`af-synthesis` is preprocessed**, so it is an outlier rather than a
  representative MaxSAT instance. Check a raw 2024 instance beside it.
- **Run WCSP sweeps under a memory cap** (`ulimit -v`, two or three at a time).
  Every tuple gets an indicator variable, so a large table expands in full:
  CFN Warehouse needs 16–54 M indicators and took the machine down once. For the
  table propagator, the useful families are CFN/SPOT5 and CELAR (binary),
  CFN/Pedigree (ternary), CVPR/GeomSurf-3 and -7 (the same graphs at domain 3
  and 7) and MRF/Linkage (arity ≥ 4); `WPMS/*` is MaxSAT written as tables and
  is skipped (docs/NOTEBOOK.md, "The `evalgm` corpus, by arity").

### Cluster runs (Slurm)

For sweeps too large to run locally, `scripts/slurm/deploy.sh` builds a static
dyadic `vac-lp` (in `target/static`, so `target/release` is untouched),
uploads it with a runner script and the listed instances, and submits a job
array; `scripts/slurm/fetch.sh` brings back the finished outputs and can be
rerun while the job is in progress. A resubmitted array skips instances that
already finished. Site settings (login host, remote directory, partition)
come from a config file passed with `--config` or from `VACLP_*` environment
variables; see `slurm.conf.example`. Keep them out of the repository. Runners
live in `scripts/slurm/runners/`. Each is called as `runner.sh INSTANCE OUTDIR`.
`vac-veripb.sh` solves with `--prooflog` and checks the proof with a VeriPB
binary uploaded with `--tool`, keeping the proof on node-local scratch.
`vac-highs.sh` times HiGHS's dual simplex on the LP relaxation against vac-lp
configurations on the same node.
`vac-grid.sh` runs one instance under every configuration line of a file
uploaded with `--tool`, after a discarded warm-up run of the first
configuration (the first run on an instance is 6–8% slower; `WARMUP=0` skips
it), so give `--time-limit` = (configurations + 1) × limit per configuration.
`deploy.txt` in each run records the commit, whether the tree
was dirty, and `vac-lp --version`; a dirty tree also ships its diff. Commit
before a run that has to be reproducible.

A cluster's nodes may differ in CPU, and then the same run takes different
times on different nodes. Where time matters (a wall-clock limit that can cut
runs short, or a timing), keep the run on one node type with `--constraint`,
and compare configurations by a tick budget rather than by a wall-clock limit.

Results do not stay on the cluster. Once a job has left the queue,
`fetch.sh RUN.env --clean` brings the run home and deletes it remotely.
Clusters cap the number of files as well as space, and a full quota makes the
next job's writes fail in its first minute. So a runner writes a few files per
instance, not one per configuration: `vac-grid.sh` appends every
configuration's JSON to a single `results.tsv`.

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

- Documentation other than `README.md` and this file lives in `docs/`; put new
  design documents and plans there, not in the repository root.
- `docs/ALGORITHM.md` describes the current solver and is the authoritative algorithm reference.
- A new solver option enters through an option struct (`LoopOptions` and the structs it
  holds, `src/vac/options.rs`) and is read by a policy object (`QueueOrder`, `RunControl` in
  `src/vac/runs.rs`, a `CutMode` method), never as a new parameter of `vac_with_stats` or a
  new option test in the loop body. Label it *Ablation*, *Experimental* or *Tooling* in its
  documentation (see `options.rs`), and check that the default configuration's bounds and
  tick counts are unchanged.
- Newtypes `VarId(u32)` and `ConstraintId(u32)` are used everywhere; never pass bare integers
  where an ID is expected.
- `ReducedCosts` is the single source of truth for all dual state; do not cache rc values
  outside it.
- Solver hot paths should not allocate during solving. Buffers may grow when needed, but after
  use they should be cleared and reused rather than dropped and recreated. In particular,
  propagation, conflict analysis, EPT, and knapsack code should treat fresh `Vec` / `HashMap`
  allocation in the steady state as a performance bug.
- To clear a per-item flag or buffer in bulk, use `StampSet` (`src/stamp.rs`) rather than a
  `Vec<bool>` and a list of what to reset.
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
  `docs/VERIPB.md`. Read this document before doing any work on
  VeriPB-related parts of the code.

## Ticks and charge points

`docs/TICKS.md` is the authoritative reference for the tick cost model: what ticks
guarantee, how to add a charge point, how to read a `vac-calibrate` fit, and how
to measure a change to the constants. **Read it before adding a charge point,
changing a cost constant, or quoting a tick measurement.** The rules that catch
people most often:

- **One constant prices one kind of work.** Split an `ALPHA` that covers two call
  sites with different per-item costs.
- **Charge for work actually performed** — a charge placed before the test that
  skips the work prices work not done. `docs/TICKS.md` records the one deliberate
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
