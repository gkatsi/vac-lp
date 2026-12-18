# VeriPB Proof Logging Notes

## Purpose

`--prooflog` writes two files for the last solver run:

- an OPB 0/1 ILP (`.opb`) containing the original objective and constraints;
- a VeriPB proof (`.pbp`) certifying the reported lower bound, or certifying
  infeasibility — a `rup` contradiction for a bound-consistency conflict, a
  single Farkas `pol` for an elementary-projection (LP) conflict, or the derived
  lower bound and a `rup` when the bound passes the objective's range.

There are two ways to produce the proof, and both write the same steps:

- **Streamed** (`Solver::stream_proof` before the first `solve()`,
  `Solver::finish_proof` after the last; the CLI's `--prooflog`). The OPB and
  the proof header are written when the stream starts, and each derivation is
  written as the solver performs it: learned rows when they are learned,
  bound-consistency units when the closure forces them, a fixing group when
  the fixings are made, the cutoff when the upper bound changes. The solver
  then drops what it has written: a learned row's derivation and a
  proof-only intermediate's terms, and the logged closure literals. Peak
  memory stays near an unlogged run's. A model edited while streaming breaks
  the proof (`ProofLogError::ModelEditedWhileStreaming`).
- **Stored** (`set_collect_certificate(true)`, then `Solver::write_prooflog`;
  the CLI's `--proof-stored`). The solver keeps every fact and the whole proof
  is written at the end. The API fuzzer uses it to write a proof after any
  solve of a sequence.

Both are implemented in `src/prooflog.rs` and `vac/prooflog_emit.rs`
(`ProofStream`; `emit_prooflog` drives one over the stored facts). The streamed
proof writes bound-consistency units in the order they were forced rather than
grouped at the end, so its text can differ from the stored one; the bound and
the steps that derive it are the same.

Proof logging is a **checking and debugging facility, not an output consumers
are expected to use**. It is public so the API fuzzer (`tools/api-fuzz`, see
`FUZZING.md`) can hold the solver to an external checker without duplicating
the dual bookkeeping, and so a developer can inspect why a bound was derived.
Nothing downstream reads these proofs, and the emitter carries no stability
contract for such a reader.

A sequence of incremental solves is certified by **one** proof, of the bound
the sequence ends on. The fixing ledger and its certificate accumulate across
solves — a solve records a certificate group only for what it newly fixes — so
the emitted proof describes the whole sequence rather than the last `solve()`.

`write_prooflog` requires `set_collect_certificate(true)` before the first
`solve()` whose fixings it must certify; without collection the per-fixing
certificates and BC-forced log are empty, so rc-fixed literals would be emitted
as plain `rup` units VeriPB cannot replay. Collection is all-or-nothing: a solve
that ran without it leaves a gap no later solve fills, because a later solve
records only its own facts. `write_prooflog` rejects that case with
`ProofLogError::CertificateNotCollected` rather than emit an unverifiable proof.

The proof states the bound the last `solve()` reached over the rows as they
stand when it is written, so those must be the same model. A row or column
added or edited in between is rejected with
`ProofLogError::ModelEditedSinceSolve`; call `solve()` again first.

## Supported Scope

Objective coefficients of either sign are supported. A negative column
`obj_k < 0` is handled through the same complement encoding the solver uses
internally: `obj_k·x_k = obj_k + |obj_k|·~x_k`, so the reduced-cost fixing and
`δ_∅ ≥ ub` conflict tests run in the complement-encoded objective space, where
`δ_∅` is shifted up by `Σ|min(obj,0)|`. They compare it against the matching
ceiling `ub' = ub − Σ min(obj,0)`, **not** the raw incumbent ub — comparing a
complement-space `δ_∅` to the raw ub over-fixes (bank a spurious fixing VeriPB
rejects). For a non-negative objective `ub' = ub`, so this is a no-op there.

Under an upper bound the solver also clamps every objective coefficient into
`[−⌊ub'⌋, ⌊ub'⌋]`, which lowers the cost of the literal that carries it:
`x_k` for a positive coefficient, `~x_k` for a negative one. The final bound
is derived for the clamped objective and lifted to the real one by
`(obj_k − eff_k)·(x_k ≥ 0)` for a positive coefficient and
`(eff_k − obj_k)·(~x_k ≥ 0)` for a negative one. The second costs
`eff_k − obj_k` on the right-hand side, the difference between the two
objectives' constants, so the lifted bound is the one the solver reports.
A clamped column is also fixed, by a group with every row multiplier 0: the
cutoff alone rules its literal out.

The final bound `pol` prices the complement axiom (`~x_k`) for a negative
`obj_k`. The conclusion bound is stated on the original objective.

Both inequalities and equalities are supported. Inequalities are emitted as one
`>=` OPB row. Equalities are emitted as two rows: the original `>=` row and the
negated `<=` row, also written in `>=` form. A VeriPB `pol` step chooses the row
matching the sign of the equality's dual multiplier, so every cutting-plane
multiplier remains non-negative.

When an integer upper bound is set, the proof may use the unchecked VeriPB
axiom `obj <= ub - 1` to derive reduced-cost fixings. This axiom is deliberately
unchecked: the `.pbp` certifies only the lower bound, not the incumbent upper
bound, and VeriPB will report unchecked assumptions. Do not add other unchecked
`a` lines.

With an incumbent (`try_set_upper_bound_with_incumbent`) the proof logs the
solution instead (`soli`), and VeriPB derives `obj <= ub - 1` from it. VeriPB
checks the solution against every constraint the proof holds, so the line
assigns the variables the proof introduced too: each slack bit takes its
value in the binary encoding of the slack at the solution, and each column a
solve added takes the value its definition forces, which the solver keeps in
the incumbent.

## Proof Shape

The emitted `.opb` is the original LP treated as a 0/1 ILP: `min: obj`, with
constraints in OPB `>=` form and variables named `x1`, `x2`, ...

A constant the caller keeps outside the model's objective
(`Solver::set_objective_offset`, set by `vac-lp` to a `.wcsp` file's arity-0
cost) is written as the objective's constant term and added to the bound in
the conclusion. VeriPB accounts for it itself, so the derivations stay in the
model's objective, and so does the upper-bound axiom.

The `.pbp` mirrors the data the VAC solver actually produced:

1. If an upper bound is present, emit `obj <= ub - 1` as the single allowed
   unchecked axiom.
2. For each reduced-cost-fixing group, emit one `pol` combining that group's
   stored `rc_slack` multipliers with the upper-bound axiom, then emit each of
   the group's fixing literals as `rup`: every fixed variable's reduced cost
   exceeds the gap the combination leaves, so the one constraint propagates
   them all. A `pol` per fixing, flooring the other columns, made the proof
   O(fixings × columns): 68 GB and growing on `problem.lp --upper-bound 148000`,
   98 MB with one per group.
   A group's multipliers are the dual at the step that made its fixings,
   taken before the next step changes it. A step that may lower the bound
   (each row of a perturbation move) makes this binding: a dual taken after
   the whole move may no longer justify a fixing made partway through it.
3. Replay bound-consistency consequences as `rup` units when they are needed by
   later groups or by the final folded bound.
4. Emit a final `pol` deriving `obj >= ceil(delta_zero)` from the converged dual
   state, using row multipliers, literal axioms, and any derived BC units that
   must be folded. When the reconstruction has nothing to combine (every
   multiplier zero, so the bound is 0), derive the trivially-true empty
   constraint `rup >= 0` instead: the conclusion is checked against the
   constraint database, so even a vacuous bound needs a constraint to rest on.
5. Finish with `conclusion BOUNDS <lb> INF`. For unconditional BC infeasibility,
   the conclusion is `BOUNDS INF INF`.

`ReducedCosts` remains the source of truth for dual state. In addition to the
original-row multipliers it maintains the derived unit-row multiplier for every
fixed variable. The reported bound is the exact value of this complete
certificate, or lies below it when an update of δ_∅ was rounded down (an
exact sum that does not fit is rounded to a coarser grid,
`ReducedCosts::bound_plus`). The final `pol` is rebuilt from the multipliers,
so it derives the exact value and the conclusion states the weaker
`ceil(δ_∅)`. Proof rendering may still reduce rows algebraically when
producing compact VeriPB steps.

In the final `pol`, a free column is floored by the solver's reduced cost:
its coefficient in the dual sum is `obj_k + rc_k` (`rc_k = rc0 − rc1`, so
`Σ_i y_i a_ik = c_k + rc_k`), and `rc_k` copies of `~x_k >= 0` (or `−rc_k` of
`x_k >= 0`) take the excess off. The emitter does not add up the columns
itself.

### Number widths

No number in the proof is wider than 64 bits, and the emitter does no wide
arithmetic: the checker does it. A `pol` with rational multipliers `q_t` is
scaled by `D = lcm(den q_t)`, which on the rational backend reaches 139 bits.
Neither `D` nor `D·q_t` is formed. Terms are grouped by denominator, each group
is summed with its numerators, and the group is multiplied by `D/den`, written
as a chain `f1 * f2 * …` of 64-bit factors over a pairwise coprime basis of the
denominators. For the dyadic backend the basis is a single power of two, so a
group is an exponent class. The final division by `D` is a chain of `d` steps,
because `⌈⌈x/a⌉/b⌉ = ⌈x/ab⌉` holds for VeriPB's literal-normalized division.
A reduced row is cited by id and reduced by axioms whose multipliers are the
row's own coefficients, so the emitter keeps no copy of the rows: it keeps,
for each row, the id of its latest reduced form and how many crisp literals
that form has folded. The bound in the conclusion is `ceil(δ_∅)` from the
solver's bound.

## Integer Bounds and Folding

Pure LP-dual reconstruction proves bounds with non-negative combinations of the
OPB rows plus literal axioms. VAC can also bank integer bounds from
bound-consistency forcing: a BC-forced variable may round a fractional LP value
to 0 or 1 and raise `delta_zero` above the LP optimum while still preserving the
integer guarantee `delta_zero <= IP_opt`.

The proof path handles these bounds by folding derived units into the final
`pol`. The fold covers the **whole converged crisp closure** — BC-forced
literals via their interleaved `rup` units, and rc-fixed literals via their
group's derived `rup` unit — because the converged dual lives on the fully
folded LP; flooring an rc-fixed variable whose column the dual over-charges
(`lhs > obj`) would subtract bound the solver never paid. Group `pol`s fold
only the closure before the group; VeriPB's propagation of the group constraint
does the rest.

- a variable forced to 0 is folded by the derived `~x >= 1` unit;
- a variable forced to 1 is folded by the derived `x >= 1` unit and by the
  corresponding `b'_i = b_i - a_ik` substitution.

Crisp literals have a single provenance: the rc-fixing scans refuse to re-fix a
literal the BC closure already forced to the same value (a disagreeing fixing
is still recorded — it is the `delta_zero >= ub` infeasibility signal, and the
next closure extension surfaces it as a conflict). Solver-side bookkeeping and
the proof fold rely on this exclusivity; do not reintroduce double-recorded
literals to make some other invariant easier.

The maintained unit-row ledger eliminates post-hoc bound reconstruction: the
numeric certificate value must equal the reported bound exactly. A mismatch is
an internal invariant violation; it must not be repaired by an unchecked
assertion or by redistributing a residual after solving.

## Learned Rows

A row learned by integer conflict analysis (ALGORITHM.md §9.5) is a model row
for the solver but not for the proof: the `.opb` leaves it out, and the `.pbp`
derives it right after the header, in the order the rows were learned, by a
single `pol`. Each resolved reason is a subexpression of it — its row plus
literal axioms, divided by the pivot coefficient `p`. The `pol` adds the
conflicting row and each reason the number of times the analysis did,
divides by the gcd, adds the slack definitions that substitute each slack
out, and saturates and divides again. `ia` then states the row as the solver
holds it, which VeriPB checks against that `pol`, and every later step prices
the row by the `ia` line's id.

When the analysis rounds at each step (`--cut-mode always`), each
intermediate resolvent is a derivation of its own that the next step cites.
One cited once is not written: its expression goes inside the `pol` that
cites it, so a whole analysis is one `pol`. VeriPB keeps every constraint a
proof derives, and a line per reason and per running sum made the check
need 28 GB on PB24-opm2-z7-s2 and 18 GB on test_1000_2000_r0.02-0 (KPCG
C1000); with one `pol` per analysis they need 227 MB and 165 MB. An
intermediate cited more than once is written and cited by id, so no
expression is copied.

### Slacks in binary

The analysis treats a row's slack `s = a·x − b` as an integer variable in
`[0, U]`, `U = Σ max(a, 0) − b`. The proof writes it in binary over fresh
variables `s<c>b<k>` (named after the constraint that introduces them), with
weights `w_k = 2^k` below the top bit and a top weight `U − (2^(m−1) − 1)`, so
that all bits set is exactly `U` and the complement `Σ w_k ~y_k` is `U − s`.
The first time an analysis reads a slack, it records the two sides of its
definition as learned constraints of their own, before the step that reads
them:

- `E+`: `a·x − Σ w_k y_k >= b`, and `E−`: `−a·x + Σ w_k y_k >= −b`.
- Each is introduced by redundance top-down, one bit at a time:
  `L_k: a·x − Σ_{j>=k} w_j y_j >= b` by `red … : y_k -> 0`, then
  `G_k: −a·x + Σ_{j>=k} w_j y_j >= −b − (2^k − 1)` by `red … : y_k -> 1`, for
  `k` from the top bit down; `L_0` is `E+` and `G_0` is `E−`. VeriPB proves
  each witness's side conditions automatically. A row with `U = 0` has no bits,
  and its two sides are `rup`.

A step that reads a slack cites `E−` (`+s`, a `<=` side) or `E+` (`−s`). A
weakened slack term adds literal axioms on its bits. VeriPB's `d` and `s` round
each bit's coefficient on its own: after `d p` bit `k` holds `⌈g·w_k / p⌉`,
after `s` `min(g·w_k, degree)`, both at most the analysis's coefficient times
`w_k`; literal axioms on the bits raise each to exactly that, so every
constraint the proof derives is the one the analysis holds. The final gcd
division divides every slack coefficient, and needs no raise. A definition
lives as long as the learned rows: the registry is cleared with them, and a
later analysis defines the slack again under new names.

In the cut modes that resolve as RoundingSat does (`retry`, `level`,
`always`), every intermediate resolvent is a learned constraint of its own,
derived the same way from the one before it (its `conflict`) and one reason.
Saturation is VeriPB's `s`, written where the analysis saturated: after a
reason's row and after its division, after the conflicting row, and after the
final sum. Only the last of a chain is a model row and is stated by `ia`; the
others are not stated at all, as RoundingSat does: each is what its last `pol`
derives, cited by that line's id, with no multiplier. The analysis never holds
them in the variables of the model (its slacks stay in until the end), and
restating them would be proof-only work that can fail where the analysis does
not. They are recorded only
when the derivations are, so with recording off a solve learns the last row
alone, and the public ids that follow differ.

The solver records the derivation as it learns the row, while certificates are
collected or a proof tracer is connected; a learned row without one makes
`write_prooflog` return `ProofLogError::CertificateNotCollected`.

A learned row is removed when a model row is modified or decomposed, since its
derivation cites the rows as they were. It becomes `0 >= 0` with multiplier 0
and keeps its id; the proof derives it by `rup >= 0`. The fixings may rest on
it and go too. Without learned rows a decomposition keeps them: their
certificates cite the row, and the `>=` half of the equality it became proves
the same, each order variable entering with a cost of at least 0.

### Columns added during a solve

A solve may add a column: a 0/1 literal `ℓ` (written `x{j+1}` like any
column, objective 0) on the slack of model row `e`, defined by learned rows
(ALGORITHM.md §9.5). Each defining row is introduced by redundance
on `ℓ` alone, `red <row> : x{j+1} -> 0` for the row true at `ℓ = 0` and
`… -> 1` for the one true at `ℓ = 1`, and cites nothing; VeriPB proves the
side conditions. So the name must be fresh where the definition is written:
the OPB leaves the defining rows out (they are learned) and nothing mentions
`ℓ` before them. The OPB's `#variable=` counts the column; the objective does
not mention it. A definition outlives an edit of any row but `e`: the edit
removes the other learned rows, but the definition still holds over the rows
as they now are. Editing or decomposing `e` retires the column: its
definitions are removed like any learned row, and the column stays, in no row,
its id never reused. A column is a function of the others, so the solver
sets it in an incumbent, whatever a caller's says. The `--test-columns <n>`
hook (*Tooling*) adds such columns on conflicting rows' slacks, with nothing
using them, to test this path.

## Proof tracing

A caller that writes its own proof connects a tracer
(`Solver::connect_proof_tracer`, the `ProofTracer` trait in `src/cuts.rs`; over
the C++ bridge the abstract class in `cxx/include/vac-lp/proof_tracer.h`). The
tracer is told of each learned row when the solver adds it, inside `solve()`,
and of each one removed. Dual multipliers are read after `solve()`, as for any
other row.

- A learned row takes a fresh public constraint id, from the space
  `add_constraint` draws from, so later derivations cite it by id rather than
  repeating its own derivation, and `dual_multiplier(id)` reads it. It cannot
  be modified or decomposed. So does each proof-only intermediate constraint,
  reported in order before the row it leads to; it is not stated (empty terms,
  `stated` false), its constraint reads `0 >= 0` and its multiplier 0.
- A derivation cites only rows the caller knows: a constraint (a model row or
  a learned row) or a chain equality of a decomposed row. Rows the solver
  derives for propagation (nested supports, merged equivalences) are never
  resolved on; what they force stays in the learned row as a literal.
- A derivation that reads a slack is preceded by the slack's definitions,
  each an unstated learned constraint of its own ("Slacks in binary").
  `Derivation::has_slacks` tells whether a derivation needs the binary
  encoding; over the C++ bridge such a derivation is flagged `slacks` and only
  `veripb` describes it.
- A column the solve adds is announced by `ProofTracer::variable_added`
  (`variable_added(var)` over the C++ bridge) before the first learned row
  that mentions it; its defining rows follow as learned rows whose
  derivation is the `red` line ("Columns added during a solve"), flagged
  `slacks` over the bridge.
- `LearnedConstraint::veripb_lines` renders the derivation as VeriPB lines,
  given the caller's proof id for each cited row. The steps refer to each
  other by relative ids (`-1`, `-2`, ...), so the lines need only be written
  consecutively; the closing `ia` line states a model row, and its id is the
  row's. An unstated constraint's id is its last line's. `write_prooflog`
  renders its learned rows the same way. Over the C++ bridge the lines come
  in `row.veripb`, a cited row written `@c`, `@c<` or `@c#k`.

## Infeasibility

The proof logger emits an infeasibility refutation for both conflict sources.

A `InfeasibilitySource::BoundConsistency` conflict is a `rup` contradiction:
VeriPB replays the same integer propagation over the OPB rows and already
derived units.

An `InfeasibilitySource::ElementaryProjection` (LP/Farkas) conflict is not
`rup`-replayable, but its dual-ray is a single `pol`: the transient conflict
direction that `compute_step_size` reported infeasible is a non-negative
combination of the rows (`m[i] = eq_weight(i) − slack_coeff(i)`; at infeasibility
no hard cap bounds the step, so every inequality's `slack_coeff` is `≤ 0`, making
`−slack_coeff(i) ≥ 0` a valid Farkas multiplier on the `>=` row). The emitter
prices each row reduced by the crisp closure and weakens (`x_k w`) every free
column of the priced rows, deriving a `0 >= positive` contradiction. Weakening
adds the column's box bound with the coefficient it has in the sum, which
VeriPB knows, so the emitter need not add up the columns. `write_prooflog`
declines with `ProofLogError::Infeasible` only when the ray was not captured
(provenance missing) — never merely because the conflict was an LP one.

The solver captures the ray at the conflict site (`CertLog::record_farkas_ray`)
rather than reconstructing it in the emitter; the emitter only logs it, and
VeriPB checks it. Emitting a claim VeriPB might reject is deliberate: declining
would mask a bug on this path (see Engineering Principles).

An `InfeasibilitySource::ObjectiveBox` stop (the bound passed `Σ_j max(c_j, 0)`,
ALGORITHM.md §6.5) has no ray to log; the converged dual is the certificate.
The emitter derives the lower bound exactly as for a feasible run
(`ProofGoal::Bound` with `refute`), and that constraint's right-hand side
exceeds the sum of its coefficients, so a `rup >= 1` follows from it alone.

## Engineering Principles

Emit faithful claims and let VeriPB check them. A VeriPB rejection means either
the solver fact is wrong or the proof emission failed to mirror enough solver
state. Both are bugs to fix at their source.

Keep proof-only work off normal runs. Proof-only vectors, maps, rendered
strings, and denominator-clearing helpers should be populated only when proof
logging or certificate collection is active, unless the data is also needed by
normal solving. Proof-only work is not charged to ticks either: a tick budget
and the restart schedule read the count, so a charge for it would stop a run
with proof logging at a different bound than the same run without.

Keep solver algorithms readable. Put proof-specific arithmetic and rendering in
focused helpers (`src/prooflog.rs`, `vac::emit_prooflog`, and nearby helper
functions). Solver code should expose typed solver facts; proof code should
translate those facts into OPB/PBP rows.

Strings are output only. Variable names such as `x1` and row ids are rendering
details, not durable solver identity. Solver-facing APIs should pass `VarId`,
`ConstraintId`, `RcFixGroup`, and structured multipliers rather than rendered
tokens.

Preserve proof-sensitive order explicitly. OPB row ids are assigned in
`ConstraintId` order, with an equality's `<=` row immediately after its `>=`
row. Reduced-cost-fixing groups are emitted in solve order. If a proof step
depends on unit-propagation order, thread the solver's order through explicitly
rather than relying on maps or string sorting.

Do not add proof-mode shortcuts that change solver behavior just to make a
certificate easier to emit. If required provenance is missing, return a precise
`ProofLogError`, add a focused regression, and fix the transform that lost the
provenance.

## Tests

`tests/prooflog_tests.rs` contains deterministic examples and runs `veripb`
when it is available on `PATH`. `tests/prooflog_fuzz.rs` is an ignored
randomized sweep for small instances. A representative multi-seed run is:

```bash
for seed in 2 3 7 42; do
  VACLP_FUZZ_SEED=$seed VACLP_FUZZ_COUNT=20000 \
    cargo test --release --test prooflog_fuzz -- --ignored --nocapture
done
```

Set `VACLP_FUZZ_VERIPB=1` to check every emitted proof with VeriPB. Without it,
the sweep catches emitter errors, panics, and timeouts, but not a proof rejected
by VeriPB. Failing instances are written under
`/tmp/vaclp_fuzz_fails_seed<N>/`; override the location with
`VACLP_FUZZ_DUMP_DIR`. See the test module documentation for the remaining
controls and result classifications.
