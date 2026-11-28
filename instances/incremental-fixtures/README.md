# Incremental API fixtures

Replayable API traces in the schema of `src/api_trace.rs`. Every file here is
replayed by `tests/api_trace_tests.rs`. Files whose name starts with `crash-`
reproduce a panic that is still open, so that test replays them without
requiring them to return. There are none at present.

`tools/api-fuzz/tests/fixtures.rs` also runs each fixture under the fuzzer's
oracles (proof, witness, pure-LP dual, recorded observations), with certificate
collection turned on. The few the harness cannot run are listed there with the
reason, and a listed fixture that starts passing fails the test.

Findings below were produced by `tools/api-fuzz` and shrunk by its minimizer.
Each was checked against both scalar backends.

| Fixture | Classification | Notes |
|---|---|---|
| `dyadic-significand-exhausted-addition.ndjson` | fixed | Formerly panicked in `Dyadic::add` (`src/dyadic.rs`) under the fuzzer's executor, and in the `bound_delta` subtraction (`src/solver.rs`) under `replay_file`, which installs an iteration observer. A decomposed row, a solve, an equality row over two order variables, and a second solve. See the note below for the condition and the fix. Kept as a passing regression fixture; replays cleanly on both backends. |
| `foic-ept-step-overflow.ndjson` | fixed | Formerly reached `apply_constraint_ept`'s `overflow!` (`src/vac.rs`), the branch whose own message called itself "a bug in knapsack or FOIC". A pure-LP program: a row modified from an equality to an inequality, then an equality row pinning the same variable. See the note below. Kept as a passing regression fixture; replays cleanly on both backends. |
| `bound-rounding-keeps-previous-bound.ndjson` | fixed | A repeated solve reported a lower bound than the solve before it (`BoundDecreased`): an increment of `2^-60` to a bound with a full significand was rounded, and flooring the bound to the grid took off more than the increment added. A non-negative increment now keeps the bound (`ReducedCosts::bound_plus`). Bisected to e856b5f3. |
| `pure-lp-dual-above-rounded-bound.ndjson` | fixed (harness) | The pure-LP dual rebuilt from the exported multipliers exceeded the reported bound by `127·2^-62` (`InvalidLpDual`), because the bound had been rounded down. The harness now accepts a dual above the bound when `Solver::bound_is_exact` is false. Bisected to e856b5f3. |
| `prooflog-repeated-solve-missing-derived-unit.ndjson` | fixed | A second solve of a single variable under an upper bound left a converged crisp variable without a derived unit: the certificate log was replaced by each solve while the fixing ledger it describes accumulates, so a solve that fixed nothing new discarded the earlier solve's provenance. Fixed by accumulating the log. Kept as a regression fixture. |
| `dual-residual-mismatch-equality-pair.ndjson` | fixed | Pure-LP solve of two equality rows that pins a variable at a `[0, 1]` box bound. The solver carries box bounds as explicit internal rows, so the pinned variable's dual price sits on its box row and its exported reduced cost reads zero — while the column price reconstructed from the public row multipliers is nonzero. This was an oracle bug: `validate_pure_lp_dual` wrongly required the reconstructed column price to equal the exported reduced cost. The reconstructed price is dual-feasible at either sign for a two-sided box, and the reported bound was correct throughout. Fixed by dropping that cross-check and certifying via the bound alone. Kept as a passing regression fixture. |
| `pure-lp-decomposition-box-pinned-excess.ndjson` | fixed | Same root cause reaching the decomposition path: a slack decomposition whose excess variable is pinned at a box bound. The oracle reconstructed the hidden chain-equality multiplier from that excess variable's reduced cost, which reads zero because the price is on the box row, so the reconstructed dual fell short of the reported bound (a `dual objective mismatch`, previously masked by the residual cross-check above). Fixed by exporting the chain-row multipliers through `Solver::decomposition_chain_multipliers` and reconstructing from those. Kept as a passing regression fixture. |
| `prooflog-rejected-modified-row.ndjson` | fixed | VeriPB reported a constraint not syntactically implied by the database. The `modify_constraint` was incidental: the solve stopped early, and only the convergence exit exported the crisp closure, so the emitter read a stale one and folded the trivial `x_k >= 0` axiom where the bound was banked on a derived unit. Fixed by exporting the closure from every exit. Kept as a regression fixture. |
| `prooflog-rejected-excess-var-row.ndjson` | fixed | Same root cause as the row above; the decomposition excess variable was likewise incidental. Kept as a regression fixture. |
| `prooflog-rejected-modify-after-last-solve.ndjson` | fixed | A `modify_constraint` after the program's last solve, emptying the row's terms, so the proof described the modified model while the bound it claimed was reached before the modification. This was a generator bug — a program must end on a solve, and ddmin/mutation could strip the trailing one — fixed in `repair_actions`. The API was hardened alongside it: `write_prooflog` now returns `ProofLogError::ModelEditedSinceSolve` rather than emit a proof VeriPB can only reject. Kept as a regression fixture. |
| `prooflog-rejected-budget-stop-after-foic.ndjson` | fixed | Weekly soak, seed 606196. VeriPB: the final bound not syntactically implied. The tick budget ran out right after F∅IC, which had rc-fixed three variables; the stop exported the crisp closure as it stood before F∅IC, so the emitter treated the two forced-to-1 variables as free and priced them on `x_k >= 0` rather than on their derived units, proving 20 where the solver reported 22. Fixed by exporting the rc-fixed literals with the closure at every stop. Kept as a regression fixture; fails on both backends without the fix. |
| `prooflog-rejected-rc-fix-contradicted-by-later-row.ndjson` | fixed | Weekly soak, seed 590806. VeriPB: the closing `rup` of an infeasible solve not implied by RUP. The first solve rc-fixed `x0 = 0` under the upper bound; a row added before the second solve forces `x0 = 1`, and the solve reports infeasible. The emitter skipped a group's reduced-cost `pol` for any variable that already had a bound-consistency unit, assuming the two agree; here they conflict, so the fixing was never derived and nothing refuted the unit. Fixed by skipping only when the values agree. Kept as a regression fixture; fails on both backends without the fix. |
| `prooflog-rejected-rc-fix-after-last-pass.ndjson` | fixed | Weekly soak, seed 627286. VeriPB: the final bound not syntactically implied. The second solve rc-fixed `x0 = 1` after its last propagation pass and then converged. The early exits export the rc-fixed literals with the crisp closure, but the convergence exit exported the closure alone, so the emitter priced `x0` on `x0 >= 0` rather than on its derived unit and proved 86 where the solver reported 87. Fixed by exporting the rc-fixed literals at the convergence exit too. Dyadic only, and only under the ascending queue order (`set_queue_seed(None)`); the default order since 5e8eefcf does not reach this state, so this fixture passes without the fix. `converged_closure_includes_rc_fixings_after_the_last_pass` in `tests/solver_tests.rs` pins the old order and fails without the fix. |
| `prooflog-rejected-empty-model.ndjson` | fixed | A solve of a model with no variables and no rows emits `conclusion BOUNDS 0 INF` over an empty objective. The conclusion was right, but the emitter skipped the final derivation whenever the dual reconstruction collapsed to no tokens, on the grounds that a bound of 0 is vacuous. VeriPB checks the conclusion against the constraint database, which for a model with no rows is empty, so it had nothing to imply `obj >= 0`. Fixed by deriving the trivially-true empty constraint (`rup >= 0`) in that case. Kept as a passing regression fixture. |
| `step-size-breakpoint-not-representable.ndjson` | fixed | Pure-LP solve of a decomposed row that formerly panicked with a `Ratio<i64>` multiply overflow in `ept::compute_step_size_with_buffers`. The breakpoint sweep divides values lifted out of the backend, and division multiplies denominators: `rc1 = 1/2^62` over `c_j = 3` needs a denominator of `3·2^62`. Both operands are representable and the dyadic backend would simply report the quotient as non-dyadic, but the lifted division ran through `Ratio`'s panicking `Div`. Fixed by taking the sweep's divisions through `CheckedDiv` — the same cross-cancellation, reporting overflow rather than panicking — and discarding the direction when a breakpoint is not representable. Kept as a passing regression fixture; replays cleanly on both backends. |
| `theta-halving-not-representable.ndjson` | fixed | Pure-LP solve that formerly panicked on a dyadic division it could not represent. The division was the `theta` halving: `theta` had reached the bottom of the dyadic exponent range (`base · 2^-62`, inherited from a reduced cost — its *magnitude* was ≈ 1.42, so the existing `theta ≥ 10^-6` loop guard could not catch it), and a value at the exponent floor has no representable half. Fixed by taking the halving through checked arithmetic and falling back to the schedule's other rule, the largest reduced cost strictly below `theta`, which decreases `theta` strictly on its own. Kept as a passing regression fixture; replays cleanly on both backends. |
| `domain-dual-harvest-addition-overflow.ndjson` | fixed | Pure-LP solve that formerly panicked at `src/dyadic.rs:308`: `ReducedCosts::harvest_domain_pair` (`canonicalize_domain_row_duals` at solve exit) banked freed box-row mass into a `delta_zero` whose dyadic mantissa was already near `i64::MAX`, overflowing. The box-row mass came from conflict-analysis weakening; removing weakening (reasons are now chronological, so nothing needs weakening away) means no such mass is ever parked, so the harvest has nothing to bank and the overflow cannot arise. Kept as a passing regression fixture; replays cleanly on both backends. |

| `foic-watchpoint-rc-step-overflow.ndjson` | fixed | Formerly panicked with an unchecked `Ratio<i64>` subtraction in `num-rational`, reached from a debug watchpoint in `apply_constraint_ept` (`src/vac.rs`) that reported large reduced-cost steps. The watchpoint widened both dual values and subtracted them on *every* updated variable, whether or not debug output was installed — so it was both unchecked arithmetic on a hot path and work nobody was reading. Two values that each fit in `Ratio<i64>` need not have a difference that does: dyadic duals acquire denominators near `2^62`, and subtracting multiplies those out. Fixed by skipping the watchpoint unless debug output is on and taking the difference through `checked_sub_wide`, reporting a step too large to represent instead of computing it — which is the event the watchpoint exists to notice. Dyadic only: rational duals stay in range under the solver's own checked arithmetic. Found by the coverage-guided frontend, whose instrumented build enables overflow checks. Kept as a passing regression fixture; replays cleanly on both backends. |

| `ept-negative-slope-step-lowers-bound.ndjson` | fixed | A repeated solve reported a *lower* bound than the solve before it — δ_∅ fell from ≈ 0.0015 to ≈ −8184 with no model edit in between, breaking monotonicity. Not an overflow: every operation was checked and the resulting dual was still feasible, just far worse. The breakpoint sweep maximizes a concave gain function, so it reads the optimum off the last breakpoint at which the slope was still positive — correct only if the slope started positive. This direction aggregated to `rhs = −523775` with no term to offset it, so the slope was negative at `k = 0`, and the sweep stepped to the first breakpoint anyway, banking `k·rhs < 0`. `apply_constraint_ept` already guarded the same condition in F∅IC; the sweep now discards such a direction, which is the established response (§`EptStepResult::Discard`). But the direction should never have been offered: it came from conflict analysis, whose *root* cause is recorded below. Found by the coverage-guided frontend through the repeated-solve bound oracle, on an infeasible-then-modified incremental history. Bounds are unchanged across the regression corpus on both backends. Kept as a passing regression fixture; the property itself is asserted in `tests/ept_tests.rs`, since a bound that merely decreases does not panic. |

Root cause of the same fixture: conflict analysis keeps two candidate
directions — the conflicting row as seeded, and the final resolvent — scores
them with a float proxy, and checks only the *winner* for an effective RHS above
zero. The runner-up was never checked, and `select_fallback` hands it to the
sweep verbatim when exact validation discards the winner. That is how a
non-direction reached EPT here: the seed was sound (`R = 1`) and won, and the
resolvent (`R = −523775`) became the fallback.

The resolvent is vacuous for a reason worth stating, because it is not
corruption and it is not specific to this instance. `c4: 1048577·x1 ≥ 1`
conflicts; `c1: x0 − 1048577·x1 ≥ −523776` is the reason that propagated
`x1 = 0`, and it propagated with slack to spare. Resolving `c4` against `c1` on
`x1` cancels the coefficient exactly (λ = 1) and yields `x0 ≥ −523775` — valid,
implied, and satisfied by every point of the box. Cancelling against a
slack-carrying reason spends the slack, so resolution does not preserve
violation; this is the ordinary behaviour of pseudo-Boolean conflict analysis,
not a defect in the resolution step. The defect was recording such a resolvent
as a candidate. `consider_candidate` now rejects any aggregation whose effective
RHS is not above zero, which also stops a vacuous resolvent from *winning* the
proxy score and aborting an analysis that had a usable seed all along.

The remaining files are ordinary regression fixtures, not findings.

## Significand exhaustion, and what closed it

Four fixtures here — the two above plus `domain-dual-harvest-addition-overflow`
and `theta-halving-not-representable` — were one condition surfacing at
different call sites.

`delta_zero` converges on the optimum from below. When that optimum is a
rational no dyadic represents, the approach is an infinite series: each step is
exactly representable, each partial sum is exactly representable, and each one
consumes one more bit of a bounded significand. The value in these fixtures is
`floor(2^62/3) · 2^-62`, which is exactly the 31-term partial sum of the series
for `1/3`. After about sixty such steps the significand is spent, and the next
exact operation on `delta_zero` — whichever one comes first — has nowhere to put
its result.

A 25 000-run campaign over 293 515 programs found 131 failures, every one a
crash, folding to five fingerprints across five source lines: `Dyadic::add`,
three separate `overflow!` arms in `apply_constraint_ept`, and the `bound_delta`
subtraction an iteration observer needs. The same shape arrived from `2/5` and
`1/9`, not just `1/3`. The two earlier fixtures were this condition met
elsewhere, and each was fixed at its own call site, which is why it kept
returning.

Two changes closed it. An intermediate that does not fit now *rejects the step*
rather than panicking: every such site sits in `apply_constraint_ept`'s
pre-check phase, before the first mutation, so the row is left exactly as it was
— the same outcome as choosing step 0 — and blocked for the theta level. And the
solver now stops when a step gains no more than its convergence tolerance
(`vac::DEFAULT_TOLERANCE`, `2^-20`), which ends the approach while the
significand still has room. Together these abandon the series as soon as it
stops being worth walking, rather than walking it until the arithmetic gives
out. The identical campaign re-run afterwards found 0 failures over 293 194
programs, every one of which produced a proof.
