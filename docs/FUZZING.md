# Incremental Solver Fuzzing Design

## 1. Purpose

The primary target is the incremental `Solver` interface:

- adding variables and constraints;
- solving repeatedly while retaining the dual state;
- adding or modifying constraints between solves;
- decomposing a continuous slack variable;
- tightening the incumbent upper bound;
- changing supported solver modes; and
- exercising the same sequences through the C++ interface.

The fuzzer should find incorrect bounds, incorrect infeasibility results, invalid
fixings, loss of dual feasibility, failures in incremental state maintenance,
panics, assertion failures, hangs, nondeterminism, and API/FFI inconsistencies.

Every failure must be reproducible as a versioned JSON API trace. The same trace
is the unit of generation, execution, minimization, debugging, and permanent
regression testing.

The primary lane generates valid solver calls. A separate robustness lane may
later generate invalid calls and check that documented errors are returned
without corrupting state or allowing a Rust panic to cross the C++ boundary.

### 1.1 History is part of the solver state

VAC does not have a unique fixpoint for a mathematical model. Execution is
deterministic for one fixed binary and one complete call history, but the
retained dual state affects subsequent optimization. In particular, if `p2` is
obtained by modifying `p1`, then

```text
solve(p1) -> modify(p1 into p2) -> solve(p2)
```

is not required to produce the same bound, fixings, events, tick count, or
other solver observations as constructing `p2` directly and calling
`solve(p2)`.

Consequently, a fresh solve of the current mathematical model is not an oracle
for an incremental solve. Alternative construction and update histories are
useful for exploring more solver states, but every execution must be checked
independently against mathematical validity, dual feasibility, fixing validity,
and same-history determinism. A difference between two valid histories is not
itself a failure.

This also applies to stop reasons. An `Infeasible` result is a claim that can be
checked for soundness against the independent model, but another history is not
required to derive the same conflict. Unless an API mode explicitly promises a
complete feasibility decision, failure to report infeasibility is not a bug.

## 2. Prior work and adopted ideas

The design follows several successful solver-testing patterns:

- [Murxla](https://doi.org/10.1007/978-3-031-13188-2_5) models an SMT solver API
  as a weighted state machine. Its actions can be generated, executed, traced,
  replayed, and minimized. This is the closest precedent for the proposed
  architecture.
- [Automated Benchmarking of Incremental SAT and QBF
  Solvers](https://arxiv.org/abs/1506.08563) extracts incremental application
  behavior into standalone programs that replay solver calls independently of
  the original application.
- [OpFuzz](https://doi.org/10.1145/3428261) demonstrates the effectiveness of
  simple type-preserving mutations over an existing solver corpus.
- [STORM](https://arxiv.org/abs/2004.05934) combines seed mutation with
  differential testing to find soundness errors in mature solvers.
- [Metamorphic Testing of Constraint
  Solvers](https://doi.org/10.1007/978-3-319-98334-9_46) compares equivalent
  constraint representations when a direct expected result is unavailable.

The corresponding choices here are:

1. Generate API actions from an explicit model of legal solver states.
2. Keep generation deterministic from a recorded seed.
3. Use independently checked VeriPB and LP-dual certificates rather than
   equality between executions with different retained states.
4. Mutate valid seeds without destroying their structural validity.
5. Minimize failures at the API-action level rather than minimizing serialized
   bytes.

## 3. Overall architecture

The implementation should separate five components:

```text
                 generated model / seed trace
                              |
                              v
                    +-------------------+
                    | action generator  |
                    | or trace mutator  |
                    +-------------------+
                              |
                         ApiProgram
                              |
             +----------------+----------------+
             |                                 |
             v                                 v
      +--------------+                 +---------------+
      | state model  |                 | solver driver |
      | and oracle   |<--------------->| Rust / FFI    |
      +--------------+                 +---------------+
             |                                 |
             +----------------+----------------+
                              |
                       outcome / failure
                              |
                              v
                    +-------------------+
                    | trace minimizer   |
                    +-------------------+
                              |
                              v
                  incremental fixture JSON
```

### 3.1 `ApiProgram`

`ApiProgram` is an in-memory sequence of input actions. It uses the same data
types as `api_trace`. Generation and mutation produce actions only: an
observation is output, not something the generator has any business writing.

This distinction suggests splitting the present trace records conceptually into:

- `Setup`: empty model or an LP/MPS source;
- `Action`: a call made to the solver;
- `Observation`: returned IDs, solve status, lower bound, fixings, events, and
  optional tick count.

Committed regression traces and client captures contain actions *and*
observations, and a program that carries them is executed, not refused. Each
observation is an expectation about the solve just executed: the executor
compares the recorded status, bound, fixings and events against what this run
saw and reports `ReplayMismatch` on a difference (§8). That is the strongest
oracle a client capture brings, since the harness plants no witness in a trace
it did not generate.

Ticks are not compared. They are a work proxy that is stable only within one
binary — which is exactly where `check_determinism` does compare them — so
requiring them of a capture would make every recompile a finding.

The recorded observation is not copied into the completed trace: that already
carries this run's own, so a program round-trips through execution unchanged.
Mutation, minimization and derivation all drop observations before transforming,
because a program that reaches the model by another route was never observed.

### 3.2 Execution drivers

The first driver calls the Rust API in-process. Further drivers should use:

- the C++ interface, in a subprocess so boundary failures and signals are
  isolated. This is `cxx/src/api_driver.cc`: it replays a bridged history and
  prints one canonical caller-visible observation per solve, which `ffi_check.rs`
  compares against a native reference run of the same history (enabled with
  `--ffi-driver`). Only the operations the bridge exposes with equivalent
  semantics are compared; a program's semantics-changing modes (`set_pure_lp`,
  `set_fold_min`, `set_tolerance`, per-iteration dual verification) are not on
  the bridge, so they are dropped and the remaining bridged operations are
  compared under the reduced history, which both interfaces run identically;
- the default dyadic backend;
- the exact rational backend; and
- VeriPB as the integer lower-bound proof checker.

Drivers return a normalized `RunOutcome`. This contains solver observations plus
oracle results and a stable failure classification. Raw panic strings or stack
traces should be retained for debugging but should not be the only failure key.

### 3.3 Model state

The fuzzer maintains a model independent of the solver. At minimum it stores:

- objective coefficients and stable variable IDs;
- public constraints and stable constraint IDs;
- the current coefficients, right-hand side, and relation of every constraint;
- whether a constraint has been decomposed;
- variables and constraints introduced by each decomposition;
- the incumbent upper bound;
- solver configuration relevant to semantics;
- the number and location of solve checkpoints;
- the planted witness, an assignment the generator keeps satisfying the model;
- the incumbent, when a cutoff was justified by a solution handed to the solver;
  and
- enough history to construct alternative solver histories ending at the same
  caller-visible model.

The model is updated only after an action succeeds. It supplies action
preconditions, expected returned IDs, witness and incumbent checks, proof-model
construction, alternative history construction, and dependency information for
minimization.

## 4. Valid action state machine

The initial fuzzer should strongly favor short sequences, frequent solves, and
small models. Long sequences can be introduced as corpus coverage improves.

### 4.1 Actions

| Action | Preconditions | State effect |
|---|---|---|
| `AddVariable(c)` | No retained fixing makes variable addition unsupported; extend the witness and any incumbent | Append a Boolean variable with objective coefficient `c` |
| `AddConstraint(terms, rhs, equality)` | Every referenced variable exists; preserve the witness | Append a public row |
| `ModifyConstraint(id, ...)` | `id` denotes a caller-modifiable public row; preserve the witness | Replace its terms, right-hand side, and relation |
| `DecomposeSlack(id, n)` | Row is an undecomposed inequality and `n` is large enough | Add the unary encoding variables and linking rows |
| `SetUpperBound(value, incumbent)` | No previous upper bound, or `value` is no larger; with an incumbent, it satisfies the model and is worth exactly `value` | Tighten the cutoff, and retain the incumbent when one was supplied |
| `SetPureLp(enabled)` | Supported at this point in the sequence | Change the reasoning mode |
| `SetFoldMin(value)` | Always | Change the constraint-folding threshold |
| `SetVerifyDual(enabled)` | Always | Enable or disable internal dual verification |
| `SetCollectCertificate(enabled)` | Always | Change certificate collection |
| `Solve` | Model is structurally valid | Execute one incremental solve |

The generator should use explicit precondition functions rather than generating
arbitrary calls and discarding most of them. This gives substantially more
coverage of deep incremental behavior.

For upper-bound campaigns, plant an assignment as variables are created and
generate rows that it satisfies. Its objective gives a feasible upper bound
without solving the optimization problem. Once a bound is passed to the solver,
restrict later additions and modifications to rows still satisfied by the
planted assignment. Separate campaigns can freely generate infeasible models
when they do not use upper-bound assumptions.

A cutoff is generated in one of two lanes, and §5.2 says what each one buys:

- **justified** — the cutoff equals the planted assignment's objective and that
  assignment is handed along with it, so the proof derives the cutoff from a
  logged solution and the whole proof is checked; or
- **bare** — the cutoff is tighter than anything the program holds a solution
  for, the shape a client takes while searching below its incumbent, so the
  proof asserts it as an unchecked axiom and the harness's own witness oracles
  are what stand behind it.

### 4.2 Initial action weights

Suggested weights after at least one variable exists:

| Action | Weight |
|---|---:|
| Add variable | 8 |
| Add constraint | 24 |
| Modify constraint | 18 |
| Decompose slack | 8 |
| Tighten upper bound | 8 |
| Solve | 28 |
| Change a supported mode | 6 |

Weights should depend on state. Examples:

- Heavily favor `Solve` when structural changes have occurred since the last
  solve.
- Favor modification and decomposition after at least one solve, because this
  exercises retained state.
- Stop adding variables at the configured structural or proof-size limit.
- Increase the chance of another `Solve` immediately after a budget-exhausted
  solve.
- Occasionally solve twice without a mutation to exercise fixed-point and
  determinism properties.

The initial maximum should be approximately 10 original variables, 15 public
constraints, 30 actions, and 8 solve calls. Larger non-oracle runs can use
separate limits.

### 4.3 Coefficient generation

Most generated values should be small, with a deliberate tail of boundary
values:

- 70% from `{-3, -2, -1, 0, 1, 2, 3}`;
- 20% from a moderate signed range such as `[-32, 32]`;
- 8% powers of two and adjacent values;
- 2% values close to checked-arithmetic boundaries, selected so model
  construction itself remains representable.

Rows should commonly contain two to five variables. The generator should also
produce empty rows, singleton rows, repeated variables, zero coefficients,
mixed signs, equalities, and right-hand sides at or just beyond attainable row
bounds.

For a row `a x >= b`, useful right-hand-side candidates derive from

```text
lhs_min = sum(min(a_j, 0))
lhs_max = sum(max(a_j, 0))
```

and include `lhs_min - 1`, `lhs_min`, `lhs_min + 1`, `lhs_max - 1`, `lhs_max`,
and `lhs_max + 1`. These values concentrate tests around feasibility and
propagation boundaries.

### 4.4 Sequence templates

Pure random walks should be supplemented with templates targeting known sources
of incremental defects:

1. Build → solve → add row → solve.
2. Build → solve → modify a row → solve.
3. Build → solve → decompose a row → solve.
4. Build → solve with a budget → resume with repeated solves.
5. Build → set upper bound → solve → tighten upper bound → solve.
6. Build → solve → modify an ignored box row into a nontrivial row → solve.
7. Build → decompose → solve → modify the decomposed row → solve.
8. Load seed LP → solve → apply several small row modifications → solve after
   each change.
9. Alternate additions and modifications without solving, then solve once.
10. Repeat an unchanged solve under the same tick budget.

Templates remain ordinary `ApiProgram` values and therefore use the same
executor and minimizer as generated programs.

## 5. Correctness oracles

No single comparison is sufficient. In particular, neither the current
mathematical model nor a fresh solve determines the valid VAC state reached by
an incremental history. Different source versions are also not required to
consume identical ticks. Oracles must encode mathematical requirements rather
than compare incidental solver observations from different histories.

### 5.1 Always-on structural oracles

These checks are cheap and should run after every action:

- returned IDs are the IDs predicted by the independent state model;
- public row inspection reconstructs the caller-visible row exactly;
- variable and public-constraint counts agree with the state model;
- rational values have positive denominators and are reduced;
- failed operations leave caller-visible state unchanged; and
- serializing and replaying a completed trace reproduces its observations with
  the same binary.

### 5.2 VeriPB integer lower-bound oracle

The primary soundness oracle is the existing VeriPB proof path, not a search for
the true integer optimum. Generated runs enable certificate collection. After
every solve, the driver calls `Solver::write_prooflog` and checks the emitted
OPB model and PBP proof.

The proof is emitted **per solve**, not once for the program. A consumer of
proof logging asks for one proof, of the bound its sequence of solves ends on,
and for a long time the fuzzer imitated that — which meant a wrong bound
reported by any but the last solve of a program was certified by nothing, and
survived as long as a later solve raised the bound over it. Certifying each
solve is what closes that: it costs one emission and one check per solve
(13 µs + 26 µs against 74 µs to run a whole generated program — a 2000-run
campaign checks 81178 proofs where it used to check 8000, for 5.8 s of wall
clock against 4.0 s), and each is checked in the state that produced it, so a
proof is never emitted over a model edited since its solve.

The checker runs **in this process**, as a library dependency pinned to a
revision in `tools/api-fuzz/Cargo.toml`. Checking a generated program's proof
takes tens of microseconds; spawning `veripb` takes milliseconds, nearly all of
it exec() before the process reads a byte (measured: 26 µs against 4.2 ms per
proof over 2000 generated programs). That gap is what makes per-solve
certification affordable at all. Nothing skips when no checker binary is on
`PATH`, and the pin is what keeps a checker change from reaching the oracle
without a deliberate bump.

Two things are checked, not one. The conclusion the checker verified must name
the bound the solve claimed — a proof that checks out for a *different* bound
certifies nothing about the solve that produced it. That claim is worked out
from what the solver reported and from the model mirror's cutoff
(`ExpectedConclusion` in `oracle.rs`), not read from the emitter's
`ProofSummary`: the summary describes the conclusion the emitter chose to write,
so holding the proof to it would accept a proof of a weaker bound. The claim is
`ceil(L)`, clamped to `ub` under a justified cutoff (below); for a refutation it
is `ub` under a cutoff and infeasibility without one. The emitter's
`logged_solution` must likewise match whether the program supplied a solution
for its cutoff, and its summarized bound must match the checked one. And an
unchecked axiom must
have been declared: the emitter reports whether it wrote one, the proof is read
for whether it contains one, and they must agree, so a bound resting on an
assumption the fuzzer never sanctioned is a finding rather than a pass. That
last reading comes from the proof rather than from the checker's `s UNDER
ASSERTIONS` verdict only because the library exposes the checked conclusion and
not the assertion flag behind it.

For a finite reported rational bound `L`, the checked claim is

```text
ceil(L) <= integer optimum.
```

The proof must mirror the complete solver state. It checks the original row
multipliers, reduced-cost-fixing groups, derived fixing rows, bound-consistency
consequences, and the final integer lower bound. A VeriPB rejection is a
soundness or proof-emission failure and must be retained for minimization.

The main proof-checked generation lane should initially stay within the scope
documented in `VERIPB.md`, including non-negative objective coefficients. An
unsupported proof-log result is classified separately from a rejected proof:

- `ProofUnsupported` means the generator left the currently supported proof
  scope;
- `ProofEmissionFailed` means the solver could not faithfully render facts it
  claims to support; and
- `ProofRejected` means VeriPB rejected the emitted derivation.

When the solver reports infeasibility, VeriPB certifies it only when the current
proof logger can replay the contradiction, presently a bound-consistency
conflict. An elementary-projection conflict that the proof logger declines is
an uncertified outcome, not automatically a false infeasibility result. It can
still be retained for future proof-coverage work.

#### Upper-bound assumptions

A cutoff enters the proof one of two ways, and only one of them is checked.

**Justified.** The caller hands `set_upper_bound` a solution worth exactly the
bound. The solver validates it once — it must satisfy every current row and its
objective must equal the cutoff — then carries it, extending it over later
columns the way it extends everything else, and the emitter logs it as VeriPB's
`soli`. The checker propagates the assignment against the constraint database,
cross-checks the value hint, and derives `Σ -obj_j x_j >= 1 - ub` itself, so the
cutoff is a consequence of a solution the proof exhibits rather than an
assumption. Nothing in such a proof is unchecked, and the conclusion is a
verified `BOUNDS lb INF` with no `UNDER ASSERTIONS`.

The equality is not a stylistic choice. `soli` derives its constraint from the
logged solution's own cost, so a cutoff strictly below that cost is a different,
stronger constraint than the one the rule produces; only `ub == cost(incumbent)`
makes the logged solution justify the bound the solver installed. For the same
reason the conclusion's lower bound is clamped to `ub` once a solution is
logged: past the cutoff the solver's `δ_∅` is conditional, and `BOUNDS lb INF`
with `lb > ub` contradicts the solution in the proof — which VeriPB catches.

**Bare.** The caller supplies no solution, which is what a client searching
strictly below its incumbent does: a binary or linear UNSAT→SAT search asks for
a bound no solution it holds attains. The bound is then the single permitted
unchecked axiom `obj <= ub - 1`, VeriPB reports `s UNDER ASSERTIONS`, and a
successful run is not an unconditional certificate. Here the harness is the
oracle: the planted assignment must still satisfy the model, and `ceil(L) <= ub`
is required, so any integer solution violating the claimed lower bound has
objective at most `ceil(L) - 1 <= ub - 1` and lies within the assumption the
derivation covers.

The emitter reports which of the two it wrote, and §5.2's axiom cross-check
makes disagreeing with the proof a finding. A later model edit that breaks a
logged solution is not silently downgraded to the bare lane: the `soli` stays,
and the checker rejecting it is the bug being surfaced.

Loaded seed traces plant no witness at all. They carry neither lane's
justification, so they generate no upper-bound actions of their own; a cutoff
they already contain replays as recorded, with the proof as the only oracle.

No other unchecked VeriPB axioms are accepted.

**Streamed proofs.** The main run stores its certificate and writes a proof
after every solve (`write_prooflog`). The CLI streams instead
(`stream_proof` … `finish_proof`), writing each step as the solver takes it,
so every program also runs a second time that way (`StreamRun` in
`execute.rs`), configured as the CLI is: `SetCollectCertificate` is skipped.
A stream is one proof of the formula as it stood when it started, so it starts
at the first solve and ends before the first model edit after it, or at the end
of the program; solves and setting changes in between, upper bounds included,
are in the one proof. At every streamed solve the run must observe what the
main run observed (result, bound, fixed literals, ticks; not the fixing events,
which export the stored certificate), else `StreamDiverged`. The finished
proof is checked like the main run's; a rejection is `StreamedProofRejected`,
and an emission failure keeps its usual class with "streamed proof" in the
message. The campaign summary counts the streamed proofs and the solves they
covered.

### 5.3 Exact pure-LP dual oracle

For a pure-LP solve, VeriPB certifies only the rounded integer statement
`ceil(L) <= integer optimum`. The fuzzer should additionally validate the exact
rational lower bound with a small independent checker using
`num_rational::BigRational` and `num_bigint::BigInt`.

Let `y_i` be the exported dual multiplier of caller-visible row `i`, and let
row `i` be `a_i x >= b_i`. For every variable `j`, compute the residual column
price

```text
r_j = c_j - sum_i y_i * a_ij.
```

The checker validates all of the following in unbounded exact arithmetic:

1. `y_i >= 0` for inequalities; equality multipliers may have either sign.
2. The API reduced costs satisfy

   ```text
   r_j = reduced_cost(j, true) - reduced_cost(j, false).
   ```

3. Completing each column with the Boolean-domain rows is dual feasible:

   - if `r_j >= 0`, place `r_j` on `x_j >= 0`;
   - if `r_j < 0`, place `-r_j` on `-x_j >= -1`.

4. The exact completed dual objective is

   ```text
   B = sum_i y_i * b_i + sum_j min(0, r_j).
   ```

5. `B` equals the rational lower bound reported by the solver exactly.

The validator must reconstruct `B` from both the primal-row multipliers and the
reduced column prices. Checking only `sum_i y_i b_i` is insufficient because
the residual reduced costs carry part of the bound through the variable-domain
completion. `BigRational` avoids accepting or rejecting a certificate because
an intermediate numerator or denominator exceeded the public `Ratio<i64>`
representation.

This proves that the claimed rational value is a feasible LP-dual bound. Since
the pure-LP relaxation contains every integer solution, it also proves
`B <= integer optimum` without finding the optimum.

For non-pure VAC solves, integer reasoning and derived fixing rows can raise the
bound above the LP optimum. Their primary oracle is therefore VeriPB rather than
this pure LP-dual validator.

### 5.4 Alternative-history validation

After each mutation, the fuzzer may construct a fresh solver from the
independent current model and solve it separately. This creates another test
execution; it does not create an expected result for the incremental execution.

Validate each history independently:

- VeriPB accepts its integer lower-bound proof;
- a bare upper-bound assumption has a feasible planted witness behind it, and a
  justified one a logged solution the checker accepts;
- a pure-LP bound passes exact `BigRational` dual validation; and
- replaying that exact history with the same binary is deterministic.

Do not compare lower bounds, fixing sets or order, solve events, ticks, or other
VAC state between the incremental and fresh histories. Both executions may be
valid while reaching different fixpoints.

Some same-history properties remain strong oracles. Repeating `solve` with no
intervening state change must not decrease the lower bound. Nor may a solve
after added rows or columns, a decomposition or a tighter upper bound: these
keep the dual (`carry_bound` in `execute.rs`, checked since 2026-12-18). The
exceptions are a modified row, and, in pure-LP mode, an upper bound below some
column's cost, which clamps that cost. A column of negative cost moves the floor by its cost.

### 5.5 Cross-backend validation

Run the same input-only trace through separately built dyadic and rational
drivers, but validate each execution independently. For each backend check:

- crash, assertion, and timeout behavior;
- VeriPB proof acceptance;
- exact pure-LP dual validity;
- validity of planted witnesses and logged incumbents; and
- deterministic replay within that fixed binary.

`--both-backends` runs a campaign this way: every program goes through this
binary and then through the sibling built for the other backend (the same
sibling `--replay` and §9.5 use), and each outcome is judged on its own. A
failure found there is preserved under a fixture name ending in that backend's
name, and shrunk by that binary — a trial that reproduces here says nothing
about a failure only the other backend reaches.

Backend disagreement is useful for prioritizing and diagnosing a case, but is
not by itself a correctness failure. A dyadic step can be rounded downward or
abandoned, and even exact executions can reach different valid fixpoints from
different retained states. Report a bug only when at least one execution
violates an independent oracle or its documented API contract.

### 5.6 Determinism oracle

Execute the same trace twice with the same binary, configuration, and tick
budget. The two executions must agree on:

- solve status;
- reported lower bound;
- fixing and event order;
- ticks consumed by each solve; and
- every caller-visible API result.

This comparison is strictly within one fixed binary. It does not compare tick
counts across source revisions.

### 5.7 API-contract mirror oracle

The runner maintains a lightweight model mirror alongside the real solver and
applies each action to both. The mirror encodes the solver's documented
preconditions (a variable named once per row, known IDs, a decomposable target
row, an only-tightened upper bound). The solver now reports a violated
precondition as a typed `MisuseError` rather than corrupting state or panicking,
so the two can be cross-checked directly:

- both accept, or both reject: consistent — an accepted action proceeds; a
  jointly-rejected action is off-contract input, classified `OffContract` (or
  `MalformedTrace` for a non-action-only trace) and not treated as a finding;
- they disagree on a *mirrored* precondition — the solver accepts what the mirror
  forbids, or rejects what the mirror allows: `ContractMismatch`, a finding. The
  two contracts have drifted and one is wrong.

The mirror also enforces harness-only guards (proof-emission soundness, campaign
separation) that the solver deliberately does not; those are not cross-checked.
Because a malformed or off-contract input is a property of the input rather than
a solver bug, the minimizer refuses to shrink one — otherwise almost any fragment
reproduces "the input is invalid" and the shrink lands on unrelated garbage.

## 6. Metamorphic tests

Metamorphic transformations create a second program with a mathematically
related model. They are useful both as generators and as oracles.

### 6.1 Equivalent-model transformations

- Permute variables and consistently rewrite all terms.
- Permute constraint insertion order.
- Permute terms within each row.
- Add or remove zero-coefficient terms.
- Multiply an entire row and its right-hand side by a positive integer.
- Add a constraint implied by the Boolean variable bounds.
- Replace a row with an algebraically identical row containing combined or
  split duplicate terms.
- Decompose an inequality slack variable into an equivalent unary encoding.
- Add duplicate constraints.

These transformations must preserve feasibility and the exact integer optimum.
They need not preserve the solver's lower-bound trajectory.

### 6.2 Incremental-history transformations

- Apply all additions before the first solve versus solving after every
  addition.
- Construct the final version of a row directly versus adding then modifying
  it.
- Perform two modifications with an intermediate solve versus only the final
  modification in a fresh solver.
- Tighten an upper bound in one step versus several monotone steps.
- Solve once with a large budget versus repeatedly with smaller per-call
  budgets, without assuming the two schedules stop at the same intermediate
  bound.

The final mathematical model is the same, but retained state differs. Validate
each execution independently. Do not treat a difference in bounds, fixings,
events, or ticks as a failure.

`derive.rs` implements eleven of the transformations above. Still unwritten:
permuting constraint insertion order, splitting or combining duplicate terms
within a row, re-encoding a slack variable as a unary decomposition, and
varying the per-solve budget. A transformation is worth adding only if some
generated program admits it — `every_transformation_applies_to_some_program`
holds each one to that.

## 7. Seed mutation

Once trace replay is the common representation, existing fixtures and captured
production traces become mutation seeds.

Mutation operators should preserve reference validity by operating on the
structured program:

- insert, delete, duplicate, or move an action when dependencies allow;
- replace an action with another action valid in the same state;
- perturb an objective coefficient, row coefficient, or right-hand side;
- toggle inequality/equality where the resulting action remains supported;
- replace a variable reference with another existing variable;
- add or remove a row term;
- select another modifiable constraint;
- alter the slack decomposition size while respecting its lower bound;
- insert a solve checkpoint;
- remove an observation while retaining the action; and
- perturb solver configuration and tick budgets.

Mutations should be biased toward values already present in the trace and toward
the boundary-value families in Section 4.3. This retains realistic structure
while exploring nearby corner cases.

## 8. Failure classification

Each run should return one stable classification:

- `Crash`: panic, assertion failure, signal, or abort;
- `Hang`: action or solve exceeds its wall-time limit;
- `ProofRejected`: VeriPB rejects a lower-bound or infeasibility proof;
- `ProofEmissionFailed`: proof emission fails inside its documented scope;
- `ProofUnsupported`: the generated case is outside the current proof scope;
- `UncheckedAssumption`: a proof contains an unrecognized or unjustified
  unchecked axiom;
- `DualInvalid`: the exact pure-LP dual is infeasible or reconstructs a
  different rational bound;
- `InvalidWitness`: the planted assignment a bare cutoff rests on no longer
  satisfies the model;
- `ApiMismatch`: returned IDs or inspected rows disagree with the model;
- `ContractMismatch`: the solver and the model mirror disagree on whether an
  action violates a documented precondition (§5.7);
- `ReplayMismatch`: a recorded observation does not reproduce — the same
  actions reached a different status, bound, fixing set or event order. Note
  what this is an oracle *about*: VAC's fixpoint is not unique, so a solver
  change moves the trajectory and lands somewhere else, and a capture taken
  with another build reports a mismatch that says only that. Re-capture with
  the current binary before reading one as a finding;
- `Nondeterministic`: repeated identical runs disagree;
- `PerformanceRegression`: a configured stable workload exceeds a separately
  defined threshold.

Two classifications describe an *invalid input* rather than a solver defect and
are therefore never findings: `MalformedTrace` (not a well-formed program — a
header inside the action stream, an observation with no solve before it, a row
reference naming nothing) and `OffContract` (an action
the solver and the mirror agree violates a precondition, or a harness-only
guard). The minimizer refuses to shrink either; the campaign loop treats one, if
the generator ever emits it, as a generator bug rather than a solver finding.

A difference between histories or backends may be recorded as diagnostic
metadata and used to prioritize a case, but it is not a failure classification
until an independent oracle identifies an invalid execution.

A failure fingerprint should combine classification with the first relevant
panic location or violated invariant. It should not depend solely on the full
error string, which makes deduplication fragile.

### 8.1 Tolerated classifications

A single common defect otherwise ends every run at its first occurrence and
hides every other oracle. A campaign may therefore declare a classification
tolerated (`--tolerate KIND`). A tolerated failure is counted by fingerprint and
reported at the end of the campaign, but execution continues with the remaining
actions so later solves still reach the other oracles, and the run is not
counted as a finding. Tolerance applies only to the oracles; an invalid program
or an API mismatch always ends the run.

Only a defect that is already captured as a fixture should be tolerated, and a
tolerated classification must be removed again once the defect is fixed.

## 9. Minimization

The minimizer consumes an `ApiProgram` and a predicate that reproduces a failure
fingerprint. It operates in stages.

### 9.1 Action minimization

1. Remove suffixes after the first failing action.
2. Apply chunk-based `ddmin` to action ranges.
3. Remove individual actions.
4. Remove redundant solve checkpoints.

Deleting an action is accepted only if all later references remain valid, or if
a deterministic repair pass can remap them without changing unrelated actions.
Returned variable and constraint IDs are dependencies, not arbitrary integers.

### 9.2 Model minimization

1. Remove unreferenced variables.
2. Remove constraints and row terms.
3. Replace referenced variables with earlier variables.
4. Reduce decomposition sizes toward their minimum valid value.
5. Simplify equalities to inequalities when the failure persists.

### 9.3 Numeric minimization

Try values in an ordered sequence such as:

```text
0, sign(x), -sign(x), x/2, nearest power of two,
nearest power of two +/- 1, row feasibility boundaries
```

Minimize objectives, coefficients, right-hand sides, upper bounds, and budgets
independently. Rational upper bounds should minimize numerator and denominator
while retaining a positive denominator.

### 9.4 Observation regeneration

Observations are not minimized as inputs. Once the failure-triggering actions
are minimal, rerun the program and write fresh observations. For a crash, the
last action intentionally has no following observation. For a permanent
regression of a fixed bug, run the corrected binary and record the expected
successful observations.

The regenerated observations are written as indented JSON beside the fixture,
as `<name>.observations.json`, and the corpus replay skips them.

They sit beside the fixture rather than in it because the two answer different
questions. The fixture is an *input*, and stays action-only so that both scalar
backends replay it — which §9.5 relies on. Observations record what one backend
reported: its bounds, its ticks, its fixing order. Writing them into the fixture
would make the corpus assert a trajectory, and a deliberate non-bit-identical
change (which the determinism contract permits) would then have to re-pin every
fixture rather than none. Move a fixture's observations inline only when its
bounds are wanted as a regression assertion and both backends agree on them.

### 9.5 Cross-backend replay

Every minimized failure is replayed against a binary built for the other scalar
backend, and the verdict is reported with the fixture. A finding that reproduces
on both is an algorithmic one; a finding on one backend alone is about that
backend's arithmetic, and the difference is easy to get backwards by hand.

Both backends are exact, so neither is the authority on what bound a program
*should* reach — they round, block and stop in different places. The replay
therefore reports what the other backend did; it does not require agreement.

```bash
cargo build --release -p vac-api-fuzz
cargo build --release -p vac-api-fuzz --no-default-features \
    --target-dir target/rational
cp target/rational/release/vac-api-fuzz target/release/vac-api-fuzz-rational
```

The sibling is found next to the running executable under that name, or named
with `--other-backend`. Without one, campaigns run normally and say so per
finding. `--replay TRACE` is the single-trace mode the two binaries use to ask
each other the question, and is useful on its own.

## 10. Execution strategy

### 10.1 Deterministic random runner

Start with a normal Rust binary accepting:

```text
vac-api-fuzz --seed N --runs N --max-vars N --max-actions N
```

This runner is easy to debug, runs both mathematical oracles, and can be used in
CI for a short fixed-seed sweep. Here the oracles are certificate checks, not
optimization searches. The runner should print the seed before executing a
program and write the input trace before invoking the solver.

### 10.2 Coverage-guided runner

`fuzz/fuzz_targets/api_program.rs` is a `cargo-fuzz` target over the same action
engine. It decodes libFuzzer's byte slice into weighted action decisions using
the same state model, so the two frontends differ only in where a decision comes
from: `Choices::index` is answered by a seeded stream for the deterministic
runner and by the input bytes for this one.

Every byte string decodes, including the empty one. Bytes that run out are
answered as zeroes and end generation, and a decision consumes only as many
bytes as its range needs — so a flipped byte usually changes one action, and a
truncated input decodes to a shorter program, which is what makes libFuzzer's
own shrinking useful here. Rejecting an input would spend a mutation for no
coverage, so nothing rejects one.

```bash
cargo +nightly fuzz run api_program                    # dyadic
cargo +nightly fuzz run --no-default-features api_program   # rational oracle
```

Without `cargo-fuzz` installed, the same build is two commands. The explicit
`--target` is not optional: it keeps the instrumentation off host build
scripts, which otherwise fail to link.

```bash
cd fuzz
RUSTFLAGS="-Cpasses=sancov-module \
  -Cllvm-args=-sanitizer-coverage-level=4 \
  -Cllvm-args=-sanitizer-coverage-inline-8bit-counters \
  -Cllvm-args=-sanitizer-coverage-pc-table \
  -Cllvm-args=-sanitizer-coverage-trace-compares \
  --cfg fuzzing -Cdebug-assertions -Coverflow-checks" \
  cargo +nightly build --release --target x86_64-unknown-linux-gnu
./target/x86_64-unknown-linux-gnu/release/api_program -max_total_time=900 corpus/
```

`-Coverflow-checks` is load-bearing rather than incidental: an ordinary release
campaign wraps silently where this one panics, and the first defect this target
found was an unchecked subtraction that only a checked build reports.

The target runs the cheap in-process oracles only: the model mirror, the
planted witness, the exact dual validator in pure-LP mode, and panics. The proof
checker is left out of this binary on purpose, and `fuzz/Cargo.toml` takes
`vac-api-fuzz` with `default-features = false` to enforce it: everything
cargo-fuzz compiles is instrumented, so a linked checker would report its own
coverage, and libFuzzer would spend mutations reaching VeriPB rules instead of
solver states. (rustc exposes no per-crate sancov ignorelist — `-Cllvm-args`
has no such option, and per-package `profile.rustflags` are appended *before*
the global ones, so they cannot switch instrumentation back off. Leaving the
checker out of the dependency graph is the ignore list.)

Cost is not the reason: an in-process check of one of these proofs costs ~26 µs
against ~74 µs to run the program itself. Proof checking therefore happens in a
second stage over the saved corpus, which certifies every solve of every entry
libFuzzer kept:

```bash
cargo run --release -p vac-api-fuzz -- --corpus-dir fuzz/corpus/api_program
```

`--corpus-dir` decodes the same bytes to the same programs and gives each one
the full campaign treatment — VeriPB, the determinism oracle, alternative
histories, and minimization of whatever fails. It runs on stable: a corpus is
bytes, so reading one needs none of the fuzzer's toolchain.

### 10.3 Isolation and timeouts

In-process execution gives the best throughput and coverage, and stays the
default. `--isolate` runs every program in a child process instead, under a
wall clock set by `--timeout SECS` (60 by default). Subprocess execution is
required for:

- FFI testing;
- fatal signals or aborting assertions;
- reliable wall-time enforcement;
- comparing separately compiled backends; and
- minimizing failures that corrupt process-global state.

The child is this same binary run with `--replay`, so the parent and the child
share one classification vocabulary; the cross-backend replay of §9.5 is the
same mechanism pointed at a differently built binary. A child adds three
outcomes the in-process path cannot report at all — `Signaled`, `Timeout`, and
`Unreadable` — because the process that would report them is the one that
died. It costs a spawn and a re-read per program, and gives up the
tolerated-failure accounting, which is why it is opt-in.

**A wall-clock timeout is not tick-budget exhaustion.** The budget is
deterministic and part of the program: reaching it is an ordinary result the
solver reports and the campaign checks, and two runs of one binary reach it at
exactly the same bound. A timeout is a property of one run on one machine, and
means the run stopped making progress at all. They are separate outcomes and
never collapse into each other.

A failure found in a child is also *shrunk* in one (`Reproducer::Isolated`).
This is not a detail: a failure that kills or hangs the process would take an
in-process minimizer down on the first trial that still reproduced it.

### 10.4 Action and state-transition coverage

Source-code coverage answers "which lines ran". It does not answer the question
§12 stage 5 asks to track separately: which *actions* the generator has emitted,
and which model *state class* it emitted them from. A campaign can execute for a
long time and never modify a row after decomposing it, or never tighten an upper
bound once one is installed — gaps a line counter cannot see, because the line
that adds a constraint is the same line whether or not a cutoff already exists.

`coverage.rs` tracks both. Every program a campaign runs — base, alternative
history, corpus entry, or seed mutation — is walked through the same model mirror
the executor trusts, and each action contributes its `ActionKind` and the
`(StateClass, ActionKind)` transition it took. The state class is deliberately
coarse: it holds only the caller-visible features the action weights in
`generate.rs` branch on — how many variables exist (none, one, several), whether
any rows do, whether a cutoff is installed and whether a logged solution
justifies it, whether pure-LP is engaged, and whether a solve has happened — so
two models in one class offer the generator the same menu of legal actions. The
two cutoff lanes are separate classes because they are separate states: one
certifies its bound inside the proof, the other leans on the harness. Both are sets, so a program observed twice, or the
same actions reached by two histories, never inflate the totals.

Every campaign prints a one-line summary — how many of the action kinds were
reached, how many distinct transitions, and which actions were never generated —
and `--coverage` dumps the full `class -> action` matrix. The summary is honest
about its own generator, and it earned its keep on the first run: it reported
`SetVerifyDual` as never generated, because the weighted menu did not emit
per-iteration dual verification. That gap is now closed — the generator emits
`SetVerifyDualEachIteration(true)`, arming the solver's own exact-dual re-check
for the solves that follow, so a full sweep now reaches every action kind.

### 10.5 Scheduled soak

The deterministic runner also serves as a long-running soak. `--max-seconds N`
stops generating new programs once `N` seconds of wall clock have passed,
checked between programs so every run it reports is a whole one. This is what
makes a scheduled campaign robust: it ends *itself* cleanly and uploads its
artifacts wherever the CI runner's job-timeout ceiling happens to sit, rather
than being killed mid-run and losing them.

The ceiling matters because GitLab caps every job. This project's per-job
timeout is the default one hour (`build_timeout` in the project API), and a
runner may enforce a shorter maximum that overrides a longer job value. So the
`fuzz-soak` job sets `FUZZ_SECONDS` (default 2400) well under its `timeout: 1h`
backstop, leaving room for the release build, the VeriPB install, and the
artifact upload. The job runs every oracle — VeriPB, the exact dual,
determinism, alternative histories, and the C++/FFI cross-check — with each
program isolated in a child so a signal or hang is caught rather than ending the
campaign, and seeds from the pipeline ID so each run explores fresh programs.

GitLab keeps the *cadence* in a pipeline schedule, not in `.gitlab-ci.yml`; the
YAML only gates the job to `$CI_PIPELINE_SOURCE == "schedule"`. Create the weekly
schedule once, in the UI under Settings → CI/CD → Pipeline schedules targeting
`main`, or via the API:

```bash
glab api --method POST projects/:id/pipeline_schedules \
  -f description="weekly fuzz soak" -f ref=main \
  -f cron="0 3 * * 1" -f cron_timezone="Europe/Paris" -f active=true
# optional: raise the per-run budget for this schedule only
glab api --method POST projects/:id/pipeline_schedules/:schedule_id/variables \
  -f key=FUZZ_SECONDS -f value=3000
```

On GitHub, `.github/workflows/ci.yml` carries the cadence itself (a weekly
`schedule` trigger) and runs the same job; a manual run with the `soak` input
ticked also runs it. The seed is the workflow run ID, and `FUZZ_SECONDS` is read
from a repository variable of that name when one is set.

## 11. Proposed source layout

```text
src/api_trace.rs                 Existing trace schema and replay
tools/api-fuzz/
  Cargo.toml
  src/main.rs                    Deterministic campaign CLI
  src/action.rs                  Input-only API actions
  src/state.rs                   Independent model and preconditions
  src/generate.rs                Weighted state-machine generator
  src/mutate.rs                  Structured seed mutations
  src/execute.rs                 Rust driver and normalized outcomes
  src/oracle.rs                  VeriPB and exact dual checks
  src/minimize.rs                Dependency-aware minimizer
  src/isolate.rs                 Child-process execution under a wall clock
  src/coverage.rs                Action and state-transition coverage of a campaign
  src/ffi_check.rs               C++/FFI cross-check against the native API
  src/corpus.rs                  Trace import/export and deduplication
cxx/src/api_driver.cc            C++/FFI program driver (replays a bridged history)
scripts/build_ffi_api_driver.sh  Builds the C++/FFI program driver
fuzz/
  Cargo.toml                     Own workspace: nightly, sanitizer-instrumented
  fuzz_targets/api_program.rs    libFuzzer frontend
instances/incremental-fixtures/  Minimized permanent regressions
instances/fuzz-seeds/            Larger non-regression seed traces
```

Reusable logic should live in a library target under `tools/api-fuzz` so the
deterministic runner, libFuzzer target, tests, and future backend controller use
the same action semantics.

## 12. Staged implementation plan

### What has landed

Stages 1 to 4 are complete in `tools/api-fuzz`; stage 5 has begun.

- **Stage 1** — the model-aware generator, the model mirror, the planted
  witness, and the per-solve VeriPB check.
- **Stage 2** — the exact `BigRational` pure-LP dual validator; alternative
  histories (`derive.rs`), each validated independently; the determinism
  oracle; the retained-bound check; and corpus import, through
  `--seed-trace` for one trace and `--seed-dir` for a directory of them. A
  client-recorded capture imports like any other trace, observations included:
  `--replay` runs it under every oracle, and seeding mutates it. Rows in such a
  trace are addressed by id, which no shrunk or mutated program can predict, so
  `repair_actions` gives every unnamed row an alias and rewrites the references
  to it.
- **Stage 3** — dependency-aware action deletion, numeric simplification,
  regenerated observations as indented JSON beside each fixture (§9.4), and
  automatic replay of every minimized failure against the other scalar backend
  (§9.5).

- **Stage 4** — the libFuzzer frontend over the shared action engine
  (`fuzz/fuzz_targets/api_program.rs`); the second-stage `--corpus-dir`
  revalidation that gives a saved corpus the oracles the hot path skips
  (§10.2); subprocess isolation with wall-clock timeouts, under `--isolate`,
  including isolated shrinking (§10.3); dyadic/rational campaign coordination,
  under `--both-backends` (§5.5); and the C++/FFI program driver
  (`cxx/src/api_driver.cc`), which replays a bridged history and whose
  caller-visible observations are cross-checked against a native reference run
  under `--ffi-driver` (`ffi_check.rs`, §3.2, §10.3).

Of stage 5, fingerprint deduplication and promotion to
`instances/incremental-fixtures/` are in; a short campaign runs in ordinary CI
through `deterministic_campaign_smoke`; action and state-transition coverage are
tracked and reported (`coverage.rs`, §10.4); and a wall-clock-limited long
campaign is wired as the schedule-only `fuzz-soak` CI job (§10.5). All that is
left is to create the weekly pipeline schedule that drives it, which lives in
GitLab rather than in the repository.

### Immediate implementation checklist

1. Create `tools/api-fuzz` with a deterministic, model-aware action generator
   and an NDJSON program format shared with API tracing.
2. Execute generated programs through the Rust API, checking planted
   witnesses, solver results, exact pure-LP dual bounds, and VeriPB proofs at
   every supported solve checkpoint.
3. Preserve every failure as a replayable trace, then add structured mutation
   and dependency-aware shrinking over actions, rows, and coefficients.
4. Add a small deterministic regression campaign and replay all files in
   `instances/incremental-fixtures/` in ordinary tests; leave libFuzzer, FFI
   subprocesses, and long-running campaigns as follow-up frontends over the
   same action engine.

Each numbered item should land as a separate reviewable commit, including its
tests. If a campaign exposes a solver defect, retain the unreduced or minimized
trace in `instances/incremental-fixtures/` and continue with later items unless
the defect prevents the harness from making progress.

### Stage 1: Model-aware deterministic generator

- Refactor trace actions and observations into reusable input/output types.
- Implement the independent model and valid-action preconditions.
- Generate small empty-model sequences with `add`, `modify`, `decompose`, upper
  bounds, and repeated solves.
- Emit and check a VeriPB proof after every supported solve.
- Generate upper bounds in both lanes: justified by a logged solution the proof
  checks, or bare and backed by the planted witness (§5.2).
- Write every run as NDJSON before execution.
- On failure, preserve the seed and trace without minimization.

This stage should already find meaningful state-maintenance and soundness bugs.

### Stage 2: Alternative histories and metamorphic checks

- Build alternative histories that end at the same caller-visible model.
- Validate every history independently rather than comparing VAC results.
- Add the exact `BigRational` pure-LP dual validator.
- Add equivalent-model and incremental-history transformations.
- Import existing incremental fixtures and production traces as mutation seeds.

### Stage 3: Structured minimization

- Implement dependency-aware action deletion.
- Add row, variable, and numeric simplification.
- Regenerate formatted JSON observations.
- Automatically run minimized cases through both backends.

All four have landed. The last two interact: see §9.4 for why the regenerated
observations are a sibling of the fixture rather than part of it.

### Stage 4: Coverage-guided and FFI campaigns

- Add the libFuzzer byte-to-action frontend.
- Add subprocess execution and timeouts.
- Add the C++ driver and validate the FFI contract, comparing with Rust only for
  operations whose contract requires equivalent caller-visible behavior under
  the same history.
- Add dyadic/rational campaign coordination.

All four have landed. The C++ driver is `cxx/src/api_driver.cc`, built by
`scripts/build_ffi_api_driver.sh`; `--ffi-driver` runs it as a subprocess and
`ffi_check.rs` compares its per-solve observations against a native reference
run, stripping the semantics-changing modes the bridge does not expose so only
equivalent-contract operations are compared. `binary-smoke` builds it and runs
a short cross-check in CI.

### Stage 5: Continuous operation

- Run a short deterministic seed set in ordinary CI.
- Run longer campaigns on a schedule (`fuzz-soak`, §10.5; the weekly pipeline
  schedule that drives it is created in GitLab, not in the repository).
- Deduplicate by failure fingerprint.
- Promote every confirmed, minimized failure to
  `instances/incremental-fixtures/`.
- Track corpus coverage and action/state-transition coverage separately from
  source-code coverage (`coverage.rs`, reported every campaign; §10.4).

## 13. Initial acceptance criteria

The first usable fuzzer should satisfy all of the following:

1. A seed deterministically produces the same input trace.
2. Every generated trace is structurally valid and replayable.
3. Every bound a solve reports is checked by VeriPB, at the scope §5.2
   documents: one proof per solve, in the state that produced it.
4. Every finite pure-LP bound is reconstructed and validated exactly with
   `BigRational`.
5. `add_constraint`, `modify_constraint`, `decompose_slack`, upper-bound
   tightening, and repeated `solve` all appear in generated campaigns.
6. Failures retain the action that triggered a panic or hang.
7. A failing trace can be minimized without breaking ID dependencies.
8. A minimized fixed bug can be committed directly as an incremental fixture.
9. The same action engine can drive the deterministic runner and a future
   coverage-guided target.

## 14. Explicit non-goals for the first version

- Treating a fresh solve of the current model as the expected result of an
  incremental solve.
- Requiring identical bounds, fixings, events, or ticks from different solver
  histories.
- Requiring identical trajectories from the dyadic and rational backends.
- Treating tick stability across source changes as correctness.
- Generating arbitrary malformed JSON or random invalid IDs in the main lane.
- Searching for the true integer optimum by exhaustive enumeration.

These can be separate campaigns. Keeping them out of the initial action model
will make failures precise and the first implementation substantially easier to
trust.
