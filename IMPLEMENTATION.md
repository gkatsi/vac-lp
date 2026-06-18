# VAC-LP Implementation Plan

Step-by-step build order for the VAC-LP library. Each step lists modules,
dependencies, what becomes testable, and key pitfalls.

## Critical path

Steps 1 → 3 → 4 → 6 → 7 → 8 → 9 → 10 → 12 → 13 (10 steps).

## Parallelism opportunities

- Steps 2 (sparse matrix) and 3 (reduced costs/ticks): parallel after Step 1.
- Steps 4 (knapsack) and 5 (trail/queue): parallel after Step 2
  (Step 5 only needs Step 2; Step 4 needs Steps 1–3).
- Step 11 (LP parser): parallel with Steps 6–10 (depends only on Step 2).
- Step 14 (tracing): parallel with Steps 12–13.
- Step 15 (C++ FFI): parallel with Steps 13–14, after Step 12.
- Step 16 (calibration tool): after Steps 13 + 14.

---

## Step 1: Project skeleton and rational arithmetic

**Modules:** `Cargo.toml`, `src/lib.rs`, `src/rational.rs`

**Dependencies:** None.

**Work:**
- Initialize Cargo project. Dependencies: `num-rational`, `num-traits`,
  `num-integer`. Dev-dependencies: `proptest`, `criterion`.
- Define `pub type Rational = Ratio<i64>` and `CheckedRational` helper
  with overflow-safe wrappers (§3.1). Conservative rounding: checked
  operations returning `Result<Rational, Overflow>`.

**Testable:** `tests/rational_tests.rs` — basic arithmetic, overflow
detection, GCD normalization, comparison, property-based tests with
`proptest` against f64/big-integer reference (§11.1).

**Pitfalls:**
- `Ratio<i64>` panics on overflow. Use `checked_*` methods from
  `num-traits`, not panic-catching.
- Implement the "round k down" overflow policy (§3.1) as a reusable
  helper — every subsequent module depends on it.

---

## Step 2: IDs, sparse matrix, and model builder

**Modules:** `src/model.rs`, `src/sparse.rs`

**Dependencies:** Step 1 (Rational type, though these modules mainly use `i64`).

**Work:**
- Define `VarId(u32)`, `ConstraintId(u32)` newtypes (§4.2).
- Implement `ConstraintMatrix` (CSR) and `VariableIndex` (CSC) per §4.1.
  Include the full rebuild method that constructs both from a constraint
  list. Document that structural changes require rebuild (§4.1).
- Implement `model.rs`: builder API accepting variables (objective
  coefficients) and constraints (coefficients, RHS, equality flag).
  Handle inequality→equality conversion (add implicit slack, §2.1).

**Testable:** CSR/CSC construction unit tests, model builder tests
(verify matrix dimensions, coefficients, RHS, slack handling).

**Pitfalls:**
- CSC must be the transpose of CSR — build both atomically.
- Slack variables are identified by `ConstraintId`, not `VarId` (§4.2).

---

## Step 3: Reduced costs and tick counter

**Modules:** extend `src/model.rs` or new file for `ReducedCosts`, `src/ticks.rs`

**Dependencies:** Steps 1–2.

**Work:**
- Implement `ReducedCosts` struct (§4.3): signed `rc` vector (by VarId),
  `rc_slack` vector (by ConstraintId). Initialize from objective
  coefficients.
- Implement `TickCounter` with `charge()`, `budget_exceeded()`,
  `elapsed()` per §6.1. Include compile-time cost constants.

**Testable:** Reduced cost initialization and signed-representation
mapping. TickCounter charge and budget checking.

**Pitfalls:**
- Sign convention: variable with `obj = 3` has `rc[j][0] = 0`,
  `rc[j][1] = 3`, so `rc_signed = 0 - 3 = -3`. Knapsack cost
  `c_j = -rc_signed = 3`. Get this right and test it — every
  subsequent module depends on it.

---

## Step 4: Knapsack LP solver

**Module:** `src/knapsack.rs`

**Dependencies:** Steps 1–3.

**Work:**
- Implement continuous knapsack LP solver per §2.8. Input: free
  variables with `a_j` and `c_j`, plus `rc_slack` and `residual`.
  Output: dual multiplier `y_c`, per-variable knapsack reduced costs,
  forced variables.
- Handle negative coefficients (§2.8 "Negative coefficients").
- Handle equality constraints by treating `rc_slack = +∞` (§2.3/§2.8).
- Handle slack as explicit variable with coefficient -1 and cost `rc_slack`.
- Tick charging for sort step.

**Testable:** `tests/knapsack_tests.rs` — worked example from §2.9,
hand-computed instances, edge cases (empty, single variable, all same
ratio, negative coefficients, equality constraint case, equality
constraint with negative dual multiplier `y_c < 0`).

**Pitfalls:**
- Sorting by `c_j / a_j` with mixed-sign `a_j`: dividing by negative
  flips ordering. Test with negative-coefficient cases.
- Split variable logic: at most one variable is fractional. Dual
  multiplier equals ratio at split, or `rc_slack` at slack boundary.
- For equality constraints, `y_c` can be negative (unconstrained
  sign). Test this case explicitly.

---

## Step 5: Trail and propagation queue

**Modules:** `src/trail.rs`, propagation queue (in `src/propagation.rs`)

**Dependencies:** Step 2 (for VarId/ConstraintId types only).

**Work:**
- Implement `Trail` struct (§4.4): `literals`, `position`, `reason`.
  Methods: `push_decision`, `push_propagated`, `clear`, `is_fixed`,
  `latest_in_trail`.
- Implement `PropQueue` (§4.5): FIFO with `in_queue` dedup.

**Testable:** Trail push/query/clear, PropQueue enqueue/dequeue/dedup.

**Pitfalls:**
- Literal encoding `(1 + var) * (2*value - 1)` — test roundtrip.
- `latest_in_trail` uses `position` lookup, not linear scan.

---

## Step 6: Constraint propagation

**Module:** `src/propagation.rs`

**Dependencies:** Steps 2–5.

**Work:**
- Three-step propagation from §2.3:
  1. Substitute fixed variables, compute residual.
  2. Feasibility check (LHS_min, LHS_max vs residual). Detect both
     undershoot and overshoot conflicts (equality constraints). Force
     variables when bounds are tight — including negative coefficient
     cases.
  3. Knapsack LP propagation (for both inequality and equality
     constraints).
- Enqueuing via CSC index.
- Tick charging for constraint visits.

**Testable:** `tests/propagation_tests.rs` — worked example (fix all to
0, expect conflict), forcing tests, equality constraint overshoot
conflicts.

**Pitfalls:**
- `LHS_min > residual` is conflict only for equality constraints (§2.3).
- Knapsack propagation is called for every constraint visit, not just
  when basic feasibility fails.

---

## Step 7: Conflict analysis and direction

**Modules:** `src/conflict.rs`, `Direction` struct (§4.6)

**Dependencies:** Steps 1–6.

**Work:**
- Implement `Direction` struct (§4.6): dense `coeff`, `slack_coeff`,
  `eq_weight`, `rhs`, dirty lists. Reset via dirty lists.
- Initialize from conflicting constraint with σ-negation for
  overshoot conflicts (§2.4). When the conflicting constraint C is an
  equality, set `eq_weight[C] = σ` (tracks C's own dual contribution).
  Backward trail traversal: complement substitution for decisions,
  resolution (`λ = -c_j / a_{E,j}`) for propagated variables. Branch
  on inequality (update `d_E`) vs equality (update `eq_weight[E]`).
- The resolution loop skips variables flagged as `rounding_zero[j]`,
  even if their charged-side rc < θ. These remain in the direction
  and are handled by the step size computation via projection cost.
- Strengthening is a no-op in the variable form — no implementation
  needed.
- Defensive check: discard if R ≤ 0.
- Tick charging for resolution steps.

**Testable:** `tests/conflict_tests.rs` — worked example (no resolution
needed), multi-constraint with propagation requiring resolution, verify
direction coefficients/RHS/eq_weights. Overflow test: craft instance
where resolution produces large coefficients (near `i64::MAX / 2`),
verify graceful abort.

**Pitfalls:**
- Complement substitution order: `R -= c_j` then `c_j = -c_j` (use
  old `c_j` for RHS).
- `λ = -c_j / a_{E,j}` is rational division — may overflow. Use checked
  arithmetic, abort on overflow.
- Dirty-list cleanup after EPT — missing cleanup corrupts next iteration.
- When conflicting constraint C is an equality, must set
  `eq_weight[C] = σ` during initialization, not just during resolution.
  Missing this means `rc_slack[C]` is never updated by the EPT.

---

## Step 8: EPT application and step size computation

**Module:** extend `src/vac.rs` or `src/ept.rs`

**Dependencies:** Steps 1–4, 7.

**Work:**
- Step size via knapsack LP on the direction (§2.5): solve the same
  greedy knapsack as §2.8, but on the direction constraint. The optimal
  k maximizes `k×R - Σ projection_costs + Σ projection_gains`, subject
  to slack non-negativity. Collect breakpoints from both `c_j > 0`
  variables (at `rc[j][1] / c_j`) and `c_j < 0` variables (at
  `rc[j][0] / |c_j|`), sort, scan. Initial slope is
  `R + Σ_{c_j < 0} |c_j|`. Reuses the knapsack solver from Step 4.
- During step size computation, if any inequality slack has
  `rounding_zero_slack[i] = true` and `d_i > 0`, k is capped by that
  slack. If this forces k = 0, discard the direction entirely.
- When optimal k = 0: if bottleneck is an inequality slack with
  `rc_slack[i] = 0` and `d_i > 0`, set `rounding_zero_slack[i] = true`.
  If bottleneck is free variables with zero rc (initial slope ≤ 0
  after k=0 breakpoints), discard the direction.
- EPT application (§2.5): update `rc[j]`, `rc_slack[i]` (for inequality
  slacks via `d_i`, for equality via `eq_weight`), and `δ_∅`. rc[j][1]
  may go negative after the raw EPT — projection fixes it.
- Node consistency projection: shift `min(rc[0], rc[1])` to `δ_∅`.
  Handles both positive shifts (gains from `c_j < 0` variables) and
  negative shifts (costs from `c_j > 0` variables that exceeded rc).
- Tick charging for EPT application.

**Testable:** Worked example EPT (k=1, verify post-EPT state).
Projection test (both rc sides positive → shift; one side negative →
restore). Bottleneck test: direction `10x + 10y + z = 10` with
`rc[z] = 0` — verify k = 1/2 and net δ_∅ = 9/2, not k = 0.
Rounding-zero-slack test: direction where an inequality slack with
`rc_slack = 0` forces k = 0 — verify flag is set, next iteration
either avoids that slack or decreases θ. Equivalence invariant
verification after EPT on a small instance.

**Pitfalls:**
- The knapsack on the direction is the same algorithm as §2.8 but
  the "slack" role is played by the inequality slacks in the direction
  (with `d_i > 0` acting as capacity consumers).
- Node consistency projection with negative min: `shift = min(rc[0],
  rc[1])` can be negative (when rc[1] < 0), which INCREASES rc[0] and
  DECREASES δ_∅. This is correct — work through the `rc = 0` example.
- Sign convention for EPT updates: inequality slacks use
  `rc_slack[i] -= k × d_i` while equality constraints use
  `rc_slack[i] += k × eq_weight[i]`. These differ because `d_i` is
  the slack's coefficient in the direction (involving the -1 slack
  coefficient), whereas `eq_weight` is the accumulated resolution
  multiplier.
- `c_j < 0` variables contribute *gain* (not cost) to the objective.
  Their breakpoints are at `rc[j][0] / |c_j|` (not `rc[j][1] / c_j`).
  Missing these underestimates the optimal k.

---

## Step 9: F∅IC preprocessing

**Module:** extend `src/vac.rs`

**Dependencies:** Steps 4, 8.

**Work:**
- Implement F∅IC (§2.3a): for each constraint, solve the knapsack LP
  over all variables (none fixed). The direction is the constraint
  itself. Compute the optimal step size k via the knapsack-on-direction
  method (reusing Step 8), apply the full EPT including rc updates and
  node consistency projection. Repeat until no constraint improves.
- Budget checking counts F∅IC passes as iterations (§6.3).

**Testable:** F∅IC on worked example; multi-constraint instance with
independent progress. Multi-pass convergence test: two constraints
sharing variables where F∅IC on constraint 1 changes rc values that
allow constraint 2 to improve on the next pass — verify the loop
runs more than one pass.

**Pitfalls:**
- Multiple passes needed: changing one constraint's rc affects others.
- Convergence check compares dual multiplier, not just `δ_∅`.
- Must apply the full EPT (including node consistency projection),
  not just update `rc_slack`.

---

## Step 10: Main VAC loop

**Module:** `src/vac.rs`

**Dependencies:** Steps 3, 5–9.

**Work:**
- Full VAC loop with theta schedule (§2.2): auto theta selection
  (`max(rc[j][v])`), virtual phase, propagation, conflict analysis,
  step computation, EPT, theta halving.
- Wire F∅IC as preprocessing.
- Budget checking at two points (§6.3): top of outer loop, after EPT.
- Rounding-zero + rounding_zero_slack reset on theta decrease.
- `StopReason` enum.

**Testable:** `tests/vac_tests.rs` — full end-to-end worked example
(δ_∅ = 1). Multi-constraint instances. Equivalence invariant
verification. Determinism test. Budget exhaustion test.

**Pitfalls:**
- Auto theta: if all rc are equal, theta = max(rc) may fix everything
  on the first pass. Make sure this works.
- Inner loop termination: either improving direction (k > 0) or
  rounding_zero flags until nothing fixable.
- Virtual phase sign convention: in signed representation,
  `rc[j] ≥ θ` means `rc[j][0] ≥ θ`, fix `x_j = 1`.
  `rc[j] ≤ -θ` means `rc[j][1] ≥ θ`, fix `x_j = 0`.
  Getting this backwards silently produces wrong conflicts.
- Initialize propagation queue with all constraints containing at
  least one fixed variable after the virtual phase.

---

## Step 11: CPLEX LP parser

**Module:** `src/lp_parser.rs`

**Dependencies:** Step 2 (model builder).

**Work:**
- Parse CPLEX `.lp` subset (§10): `Minimize`/`Maximize`, `Subject To`,
  `Bounds`, `Binary`/`Generals`, `End`.
- Validate integer coefficients. Reject floats.
- `Maximize` → negate objective (§10).
- Emit LP relaxation warning.

**Testable:** `tests/lp_parser_tests.rs` — valid/invalid files, round-trip.

**Pitfalls:**
- `.lp` format quirks: optional coefficient 1, +/- signs, constraint
  names, whitespace. Be robust but reject unsupported features clearly.

---

## Step 12: Public API and Solver struct

**Module:** `src/lib.rs`

**Dependencies:** Steps 2–3, 10–11.

**Work:**
- Top-level `Solver` struct owning all state.
- Public API: `new()`, `add_variable()`, `add_constraint()`, `solve()`,
  `reduced_cost()`, `dual_multiplier()`, `lower_bound()`,
  `ticks_elapsed()`.
- Incrementality (§2.7): `add_constraint` (rebuild, warm start),
  `decompose_slack` (one-hot/unary encoding: create `n` order variables
  with chain equality constraints `o_k - e_k = o_{k+1}`, verify
  soundness `n ≥ max_slack`, return `(order_vars, excess_vars)`),
  `modify_constraint` (best-effort warm start, full reset if infeasible).
- `solve()` continues from current state, resets theta and tick counter.

**Testable:** Integration tests through public API. Incrementality
tests (§11.2): monotonic bound, incremental vs from-scratch comparison.
`decompose_slack` tests: verify chain constraints are created, order
variables have correct rc, excess variables are created, and the
unary ordering is enforced.

**Pitfalls:**
- `decompose_slack` soundness: `max_slack = Σ_{a_j > 0} a_j - b_i`.
- `decompose_slack` creates `n-1` chain equality constraints — each
  must be properly indexed and wired into the sparse matrix.
- `modify_constraint`: if feasibility check fails, full reset (not
  partial — shared variables make partial reset unsound).

---

## Step 13: Standalone binary

**Module:** `src/bin/vac-lp.rs`

**Dependencies:** Steps 11–12.

**Work:**
- CLI argument parsing per §9.
- Read `.lp`, build solver, solve, output results (text/JSON).
- Theta CLI values as rationals (e.g., "1/2" or integer).

**Testable:** End-to-end: binary on test `.lp` file, verify output.

---

## Step 14: Perfetto tracing

**Modules:** `src/trace.rs`, update `charge_span!` macro

**Dependencies:** Steps 6–10 (charge points must exist).

**Work:**
- `TraceWriter` (§7.1): accumulate events, write protobuf `.pftrace`.
- `SpanGuard`: two compile-time variants (§6.2). Zero-sized no-op
  without `tracing` feature.
- `charge_span!` macro at all charge points.
- Gate behind `#[cfg(feature = "tracing")]`.

**Testable:** `cargo test --features tracing`. Verify `.pftrace` output.

**Pitfalls:**
- Protobuf encoding for perfetto: use `prost` or minimal hand-rolled.
- Verify zero-sized `SpanGuard` is eliminated without feature flag.

---

## Step 15: C++ interop (FFI)

**Modules:** `src/ffi.rs`, `cxx/include/vac_lp.h`, `cxx/src/bridge.cc`

**Dependencies:** Step 12.

**Work:**
- `cxx` bridge per §8.1: `Config`, `SolveResult`, all Solver methods
  including `decompose_slack` (returns `Result<u32>`) and
  `modify_constraint`.
- Build integration: `cxx-build` in `build.rs`.
- Minimal C++ test program.

**Testable:** C++ interface tests (§11.2): worked example, two-constraint
instance, equality-constraint instance via C++.

**Pitfalls:**
- Rationals cross FFI as `(i64, i64)` pairs.
- Rust panics must not cross FFI. Use `Result` types.
- Document system library link requirements (pthread, dl).

---

## Step 16: Tick calibration tool

**Module:** `tools/calibrate/`

**Dependencies:** Steps 13–14.

**Work:**
- Calibration pipeline (§7.3): run binary with tracing, parse
  `.pftrace`, linear regression per charge point, report R² and
  suggested cost adjustments.

**Testable:** Run on small instances, verify report format.

---

## Step 17: Integration tests, benchmarks, and CI

**Modules:** `tests/integration/`, `benches/`, CI config

**Dependencies:** All prior steps.

**Work:**
- Test instances in `instances/fixtures/` (fast) and `instances/regression/` (longer-running).
- Integration tests (§11.2): known-optimal, incrementality, determinism,
  regression, mutation testing with `cargo-mutants`.
- Criterion benchmarks (§11.4): knapsack, full VAC, rational throughput.
- CI pipeline (§12): fmt, clippy, test, test with tracing, binary smoke.
- Optional: SoPlex reference comparison (§11.3).
