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

The Farkas oracle (`--oracle-directions`) with its default HiGHS backend needs
the `highs` feature, which links a static HiGHS from `HIGHS_LIB_DIR`
(`scripts/build_highs.sh` builds one and prints the directory). Build it into
`target/highs`, never `target/release`;
`scripts/oracle_smoke.sh target/highs/release/vac-lp` is the CI check (VeriPB on
its proofs, bounds pinned in `instances/regression/expected-oracle.tsv`). The
least-squares backend (`--oracle-backend least-squares`, and `--learn-lsq`,
the recommended learning configuration) needs no feature:
`scripts/oracle_smoke.sh target/release/vac-lp least-squares` is its CI check
(bounds in `instances/regression/expected-lsq.tsv`).

**The binary says which backend it is** — `vac-lp --version`, a `Backend:` line
on every text run, and a `"backend"` field in the JSON. `vac-calibrate` prints
what the binary it was handed reports before it measures anything. Check it
before trusting a number: tools are pointed at binaries *by path* (`--binary`, a
copy in a scratch directory), where no build rule can protect them.

CI (`.gitlab-ci.yml`, mirrored for GitHub in `.github/workflows/ci.yml`; change
both together) runs exactly these checks in order: lint → test → bench →
regression. All must pass before merging.

### Random tests and minimizing a failing instance

`scripts/random_debug.py` runs random small 0/1 LPs (`--tables`: small weighted
CSPs) under every cut mode and propagation switch with debug assertions;
`scripts/lp_minimize.py` and `scripts/wcsp_minimize.py` shrink a failing input
under any shell predicate. **The predicate must check that the bug is still
there**, not merely that the run fails: a bare `! vac-lp {}` shrinks a soundness
bug down to a parse error. Usage and examples: `docs/DEBUGGING.md`.

## Performance work

Three committed documents govern performance work; consult them before starting:

- **`docs/PERF_FINDINGS.md`** — the queue of *untried* performance directions,
  ordered by present estimate of value. Pick the next experiment from here.
  Re-profile the current binary before choosing: the ordering can drift as the
  solver changes.
- **`docs/NOTEBOOK.md`** — the historical record of completed investigations,
  measurements, and *rejected* experiments: general lessons and a one-line index,
  with the entries themselves in `docs/notebook/YYYY-MM.md`. Check the index to
  avoid re-running a dead end. **Record findings as they land** (what was
  measured, the numbers, and whether the change was retained or reverted) as an
  entry in the current month's file plus its index line, and move any item that
  graduates out of `docs/PERF_FINDINGS.md`.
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

`scripts/slurm/` deploys a static dyadic build and a runner as a job array and
fetches the results; `scripts/slurm/README.md` has the workflow, the runners and
the config. Site settings stay out of the repository. The rules:

- Where time matters, keep the run on one node type (`--constraint`) and compare
  configurations by a tick budget, not a wall-clock limit.
- The second run of a pair on a node is 1–5% faster than the first, warm-up or
  not. Compare timings over a mirrored grid (A-B-B-A; with more settings,
  A-B-C-C-B-A), never A-B alone: in A-B-A-B, B still runs one slot later than A
  in each pair, and the drift stays in the result.
- Commit before a run that has to be reproducible (`deploy.txt` records the
  commit; a dirty tree ships its diff).
- Clusters cap file counts: a runner writes a few files per instance, and
  `fetch.sh RUN.env --clean` brings each finished run home and deletes it
  remotely.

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
- **Dual feasibility**: `Σ_i rc_slack[i] * a_{ij} = obj[j] + rc[j]` for all j, with
  `obj` the solver's effective objective and `rc[j] = rc0(j) − rc1(j)`: a positive
  `rc[j]` means the rows over-price `x_j`, so setting it to 0 costs `rc[j]`.
- **Lower bound**: `delta_zero ≤ IP_opt` always (the integer optimum); it increases
  monotonically. Pure EPT keeps `delta_zero ≤ LP_opt`, but **bound-consistency forcing is
  integer reasoning** — it can round a fractional variable to an integer (e.g. `x≤0.5 ⇒ x=0`)
  and raise the bound *above* the LP optimum. So `delta_zero ≤ LP_opt` holds only without
  BC-forcing; the general guarantee is `≤ IP_opt`.
- **Determinism**: tick charges are integer constants, so **the same binary, run twice
  with the same tick budget, stops at exactly the same bound** — the reason ticks exist.
  It is not a promise that a source change reproduces the prior trajectory.
  - A change to the work performed should change the tick count to match; never
    re-insert work to preserve a prior total.
  - Bit-identity across source changes is a convenience: keep it when cheap, but a
    change of trajectory (propagation order, direction, step, fixing order) is fine
    when made consciously. Say so, validate the new bounds, and re-pin the affected
    `expected*.tsv` and exact-tick fixtures. Never bend an algorithm to chase a prior
    bound.
- **Scalar arithmetic**: the default backend stores exact dyadic values and the
  `--no-default-features` oracle stores exact `Ratio<i64>` values. Checked operations never
  round silently. Non-representable candidates are blocked or abandoned; a positive EPT step
  may be rounded downward to a representable dyadic step without violating feasibility.
  δ_∅ alone may be rounded **down** when an exact update would not fit
  (`ReducedCosts::bound_plus`); the dual still proves the exact value, and under
  `--verify-dual` the amount taken off is tracked exactly and checked.

## Coding conventions

- Documentation other than `README.md` and this file lives in `docs/`; put new
  design documents and plans there, not in the repository root.
- `docs/ALGORITHM.md` describes the current solver and is the authoritative algorithm reference.
- A new solver option enters through an option struct (`LoopOptions` and the structs it
  holds, `src/vac/options.rs`) and is read by a policy object (`QueueOrder`, `RunControl` in
  `src/vac/runs.rs`, a `CutMode` method), never as a new parameter of `vac_with_stats` or a
  new option test in the loop body. Label it *Ablation*, *Experimental*, *Supported* or *Tooling* in its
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

`docs/TICKS.md` is the authoritative reference for the tick cost model. **Read it
before adding a charge point, changing a cost constant, or quoting a tick
measurement.** The rules broken most often:

- **One constant prices one kind of work**, and **charge for work actually
  performed** (not before the test that skips it).
- **Always pass `items =`** to `charge_span!` unless the charge is a flat
  per-call cost, and mark every region with `trace_scope!`, even before it
  charges anything.
- **Quote tick counts, not milliseconds**; for a wall-clock change of a few
  percent, count cycles (`perf stat -e cycles` under `taskset`).
- **Fix shapes, not values**: what matters is ns/tick agreeing across instances,
  read per trace, not merged.

## Incremental usage

`Solver` (`src/solver.rs`) is incremental: rows and columns added between
`solve()` calls keep the dual state, and the next solve continues from the prior
bound. The model-building calls return `Result<_, MisuseError>` for a violated
precondition instead of corrupting the model or panicking; over the C++ bridge
they throw `rust::Error`.
