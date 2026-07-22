# Incremental API fixtures

Replayable API traces in the schema of `src/api_trace.rs`. Every file here is
replayed by `tests/api_trace_tests.rs`. Files whose name starts with `crash-`
reproduce a panic that is still open, so that test replays them without
requiring them to return.

Findings below were produced by `tools/api-fuzz` and shrunk by its minimizer.
Each was checked against both scalar backends.

| Fixture | Classification | Notes |
|---|---|---|
| `crash-dyadic-addition-not-representable.ndjson` | **open** | See the note below: `delta_zero` reaches the dyadic rounding of `1/3` and the next exact addition overflows, in `Dyadic::add` (`src/dyadic.rs:308`) under the fuzzer's executor and in the `bound_delta` subtraction (`src/solver.rs:1004`) under `replay_file`, which installs an iteration observer. A decomposed row, a solve, an equality row over two order variables, and a second solve. |
| `crash-foic-ept-step-overflow.ndjson` | **open** | See the note below. A pure-LP program whose second solve reaches `apply_constraint_ept`'s `overflow!` (`src/vac.rs:4143`), the branch whose own message calls itself "a bug in knapsack or FOIC": the F∅IC step's headroom check lifts `delta_zero` back to a rational and the addition no longer fits. Reached by a row modified from an equality to an inequality, then an equality row pinning the same variable. |
| `prooflog-repeated-solve-missing-derived-unit.ndjson` | fixed | A second solve of a single variable under an upper bound left a converged crisp variable without a derived unit: the certificate log was replaced by each solve while the fixing ledger it describes accumulates, so a solve that fixed nothing new discarded the earlier solve's provenance. Fixed by accumulating the log. Kept as a regression fixture. |
| `dual-residual-mismatch-equality-pair.ndjson` | fixed | Pure-LP solve of two equality rows that pins a variable at a `[0, 1]` box bound. The solver carries box bounds as explicit internal rows, so the pinned variable's dual price sits on its box row and its exported reduced cost reads zero — while the column price reconstructed from the public row multipliers is nonzero. This was an oracle bug: `validate_pure_lp_dual` wrongly required the reconstructed column price to equal the exported reduced cost. The reconstructed price is dual-feasible at either sign for a two-sided box, and the reported bound was correct throughout. Fixed by dropping that cross-check and certifying via the bound alone. Kept as a passing regression fixture. |
| `pure-lp-decomposition-box-pinned-excess.ndjson` | fixed | Same root cause reaching the decomposition path: a slack decomposition whose excess variable is pinned at a box bound. The oracle reconstructed the hidden chain-equality multiplier from that excess variable's reduced cost, which reads zero because the price is on the box row, so the reconstructed dual fell short of the reported bound (a `dual objective mismatch`, previously masked by the residual cross-check above). Fixed by exporting the chain-row multipliers through `Solver::decomposition_chain_multipliers` and reconstructing from those. Kept as a passing regression fixture. |
| `prooflog-rejected-modified-row.ndjson` | fixed | VeriPB reported a constraint not syntactically implied by the database. The `modify_constraint` was incidental: the solve stopped early, and only the convergence exit exported the crisp closure, so the emitter read a stale one and folded the trivial `x_k >= 0` axiom where the bound was banked on a derived unit. Fixed by exporting the closure from every exit. Kept as a regression fixture. |
| `prooflog-rejected-excess-var-row.ndjson` | fixed | Same root cause as the row above; the decomposition excess variable was likewise incidental. Kept as a regression fixture. |
| `prooflog-rejected-modify-after-last-solve.ndjson` | fixed | A `modify_constraint` after the program's last solve, emptying the row's terms, so the proof described the modified model while the bound it claimed was reached before the modification. This was a generator bug — a program must end on a solve, and ddmin/mutation could strip the trailing one — fixed in `repair_actions`. The API was hardened alongside it: `write_prooflog` now returns `ProofLogError::ModelEditedSinceSolve` rather than emit a proof VeriPB can only reject. Kept as a regression fixture. |
| `prooflog-rejected-empty-model.ndjson` | fixed | A solve of a model with no variables and no rows emits `conclusion BOUNDS 0 INF` over an empty objective. The conclusion was right, but the emitter skipped the final derivation whenever the dual reconstruction collapsed to no tokens, on the grounds that a bound of 0 is vacuous. VeriPB checks the conclusion against the constraint database, which for a model with no rows is empty, so it had nothing to imply `obj >= 0`. Fixed by deriving the trivially-true empty constraint (`rup >= 0`) in that case. Kept as a passing regression fixture. |
| `step-size-breakpoint-not-representable.ndjson` | fixed | Pure-LP solve of a decomposed row that formerly panicked with a `Ratio<i64>` multiply overflow in `ept::compute_step_size_with_buffers`. The breakpoint sweep divides values lifted out of the backend, and division multiplies denominators: `rc1 = 1/2^62` over `c_j = 3` needs a denominator of `3·2^62`. Both operands are representable and the dyadic backend would simply report the quotient as non-dyadic, but the lifted division ran through `Ratio`'s panicking `Div`. Fixed by taking the sweep's divisions through `CheckedDiv` — the same cross-cancellation, reporting overflow rather than panicking — and discarding the direction when a breakpoint is not representable. Kept as a passing regression fixture; replays cleanly on both backends. |
| `theta-halving-not-representable.ndjson` | fixed | Pure-LP solve that formerly panicked on a dyadic division it could not represent. The division was the `theta` halving: `theta` had reached the bottom of the dyadic exponent range (`base · 2^-62`, inherited from a reduced cost — its *magnitude* was ≈ 1.42, so the existing `theta ≥ 10^-6` loop guard could not catch it), and a value at the exponent floor has no representable half. Fixed by taking the halving through checked arithmetic and falling back to the schedule's other rule, the largest reduced cost strictly below `theta`, which decreases `theta` strictly on its own. Kept as a passing regression fixture; replays cleanly on both backends. |
| `domain-dual-harvest-addition-overflow.ndjson` | fixed | Pure-LP solve that formerly panicked at `src/dyadic.rs:308`: `ReducedCosts::harvest_domain_pair` (`canonicalize_domain_row_duals` at solve exit) banked freed box-row mass into a `delta_zero` whose dyadic mantissa was already near `i64::MAX`, overflowing. The box-row mass came from conflict-analysis weakening; removing weakening (reasons are now chronological, so nothing needs weakening away) means no such mass is ever parked, so the harvest has nothing to bank and the overflow cannot arise. Kept as a passing regression fixture; replays cleanly on both backends. |

The remaining files are ordinary regression fixtures, not findings.

## The condition behind both open crashes

The two `crash-` fixtures are one bug, and the panic site is a symptom rather
than the defect. Each program carries a row with a coefficient of `3`, so a
step of `1/3` arises, which no dyadic represents. The backend rounds the step
down to the nearest representable value, as it is allowed to — but the nearest
dyadic below `1/3` is `floor(2^62/3) · 2^-62`, a 61-bit mantissa sitting at the
bottom of the exponent range. Once `delta_zero` holds that value it has no
headroom left, and the *next* exact operation to touch it overflows, wherever
that happens to be.

A 25 000-run campaign over 293 515 programs bears this out: 131 failures, every
one a crash, folding to five distinct fingerprints across five source lines —
`dyadic.rs:308`, three separate `overflow!` arms inside `apply_constraint_ept`
(`vac.rs:4110`, `:4128`, `:4143`), and the `bound_delta` subtraction an
iteration observer needs (`solver.rs:1004`). The same shape arrives from other
non-dyadic steps, not just `1/3`: the campaign produced it from `2/5` and `1/9`
as well. Both fixtures are dyadic-only; the rational backend replays each
without panicking.

`domain-dual-harvest-addition-overflow` and `theta-halving-not-representable`
were this same condition met at two further call sites, and each was fixed
where it was met — which is why it keeps returning. Fixing the general case
means bounding mantissa growth when a step is rounded, not hardening the next
arithmetic site: rounding a step to a representable value keeps that step
sound, but can leave the accumulated bound with no room for the operation
after it.
