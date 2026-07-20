# Incremental API fixtures

Replayable API traces in the schema of `src/api_trace.rs`. Every file here is
replayed by `tests/api_trace_tests.rs`. Files whose name starts with `crash-`
reproduce a panic that is still open, so that test replays them without
requiring them to return.

Findings below were produced by `tools/api-fuzz` and shrunk by its minimizer.
Each was checked against both scalar backends.

| Fixture | Classification | Notes |
|---|---|---|
| `prooflog-repeated-solve-missing-derived-unit.ndjson` | fixed | A second solve of a single variable under an upper bound left a converged crisp variable without a derived unit: the certificate log was replaced by each solve while the fixing ledger it describes accumulates, so a solve that fixed nothing new discarded the earlier solve's provenance. Fixed by accumulating the log. Kept as a regression fixture. |
| `dual-residual-mismatch-equality-pair.ndjson` | `InvalidLpDual` | Pure-LP solve of two equality rows: the residual column price reconstructed from the exported row multipliers disagrees with the exported reduced cost. Reproduces on both backends, so it is not dyadic rounding. |
| `prooflog-rejected-modified-row.ndjson` | fixed | VeriPB reported a constraint not syntactically implied by the database. The `modify_constraint` was incidental: the solve stopped early, and only the convergence exit exported the crisp closure, so the emitter read a stale one and folded the trivial `x_k >= 0` axiom where the bound was banked on a derived unit. Fixed by exporting the closure from every exit. Kept as a regression fixture. |
| `prooflog-rejected-excess-var-row.ndjson` | fixed | Same root cause as the row above; the decomposition excess variable was likewise incidental. Kept as a regression fixture. |
| `prooflog-rejected-modify-after-last-solve.ndjson` | fixed | A `modify_constraint` after the program's last solve, emptying the row's terms, so the proof described the modified model while the bound it claimed was reached before the modification. This was a generator bug — a program must end on a solve, and ddmin/mutation could strip the trailing one — fixed in `repair_actions`. The API was hardened alongside it: `write_prooflog` now returns `ProofLogError::ModelEditedSinceSolve` rather than emit a proof VeriPB can only reject. Kept as a regression fixture. |
| `prooflog-rejected-empty-model.ndjson` | `ProofRejected` | A solve of a model with no variables and no rows emits `conclusion BOUNDS 0 INF` over an empty objective with nothing in the database to imply it, and VeriPB rejects the conclusion. Degenerate but reproduces on both backends. |
| `crash-step-size-to-rational-overflow.ndjson` | `Crash` | `Ratio<i64>` multiply overflow in `ept::compute_step_size_with_buffers`, reached from `solve()` — a step-size candidate whose denominator has grown past what the reference backend can multiply. Pure-LP solve of a decomposed row. Panics on the dyadic backend only; the rational backend replays it. The overflow is therefore in a dyadic-to-rational conversion on the step-size path, not in the exact backend. Distinct from the division crash below, which is a different site. |
| `crash-dyadic-division-not-representable.ndjson` | `Crash` | The dyadic backend panics at `src/dyadic.rs` on a division it cannot represent, rather than blocking or abandoning the candidate as the scalar-arithmetic invariant requires. The rational backend replays the same trace without failing. |

The remaining files are ordinary regression fixtures, not findings.
