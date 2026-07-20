# Incremental API fixtures

Replayable API traces in the schema of `src/api_trace.rs`. Every file here is
replayed by `tests/api_trace_tests.rs`. Files whose name starts with `crash-`
reproduce a panic that is still open, so that test replays them without
requiring them to return.

Findings below were produced by `tools/api-fuzz` and shrunk by its minimizer.
Each was checked against both scalar backends. None is fixed yet.

| Fixture | Classification | Notes |
|---|---|---|
| `prooflog-repeated-solve-missing-derived-unit.ndjson` | `ProofEmissionFailed` | A second solve of a single variable under an upper bound leaves a converged crisp variable without the derived unit the proof emitter requires. By far the most common failure in campaigns, so campaigns tolerate this classification (`--tolerate ProofEmissionFailed`) to reach other oracles. |
| `dual-residual-mismatch-equality-pair.ndjson` | `InvalidLpDual` | Pure-LP solve of two equality rows: the residual column price reconstructed from the exported row multipliers disagrees with the exported reduced cost. Reproduces on both backends, so it is not dyadic rounding. |
| `prooflog-rejected-modified-row.ndjson` | `ProofRejected` | VeriPB reports a constraint not syntactically implied by the database. No decomposition involved; the model reaches its final form through `modify_constraint`. |
| `prooflog-rejected-excess-var-row.ndjson` | `ProofRejected` | As above, for a public row over a variable introduced as a decomposition excess variable. |
| `crash-dyadic-division-not-representable.ndjson` | `Crash` | The dyadic backend panics at `src/dyadic.rs` on a division it cannot represent, rather than blocking or abandoning the candidate as the scalar-arithmetic invariant requires. The rational backend replays the same trace without failing. |

The remaining files are ordinary regression fixtures, not findings.
