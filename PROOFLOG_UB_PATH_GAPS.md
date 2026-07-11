# Prooflog fuzzing status

Known issues and resolved defects found through `--prooflog` fuzzing.

Reproduce with the fuzz sweep:

```
for seed in 2 3 7 42; do
  VACLP_FUZZ_SEED=$seed VACLP_FUZZ_COUNT=20000 \
    cargo test --release --test prooflog_fuzz -- --ignored --nocapture
done
```

Failing instances dump to `/tmp/vaclp_fuzz_fails_seed<N>/` (override with
`VACLP_FUZZ_DUMP_DIR`). Add `VACLP_FUZZ_VERIPB=1` to check every emitted proof
with veripb (needed to catch a genuinely unsound proof — the plain sweep only
catches emitter errors, panics, and timeouts).

## Scope limitations (by design — not bugs)

- **Negative objective coefficients** → `ProofLogError::Unsupported`. No complement
  encoding in the proof yet.
- **LP-Farkas / elementary-projection infeasibility** → `ProofLogError::Infeasible`.
  A Farkas conflict is not `rup`-replayable; only bound-consistency conflicts get a
  refutation.
- **Missing provenance** (`ProofEmitError::SelfCheckFailed`) — a converged crisp
  variable with no derived unit to fold, or an rc-fixing group without the
  upper-bound axiom its dual prices. A should-never-fire invariant of a complete
  certificate log (the emitter never floors over it); **not observed** anywhere in
  the fuzz corpus.

## History (all fixed)

The gaps this file originally tracked are resolved and covered by regressions:

- Conflict-analysis non-termination: resolving `x2` through one equality
  reintroduced `x5`, and resolving `x5` through another equality reintroduced
  `x2`; later passes resolved the same variable again indefinitely. Conflict
  analysis now records resolved variables with a per-analysis generation stamp
  and retains a propagated literal if its variable was already resolved. Covered
  by `reintroduced_propagated_literal_is_not_resolved_twice` and
  `denominator-explosion.lp` (fuzzer seed 3, instance #10487, `ub = None`).

- Dyadic `to_r` overflow: EPT could commit a valid `{base, exp}` value whose
  reduced denominator exceeded `i64`, then panic when the VAC decision/reporting
  layer widened it to `Ratio<i64>`. `Dyadic` checked construction and arithmetic
  now preserve exact `Ratio<i64>` convertibility. Covered by
  `dyadic_to_r_overflow_stops_at_representable_bound` and the scalar boundary
  tests in `tests/dyadic_tests.rs`.

- Root-closure BC co-variable floored instead of folded in a group `pol`
  (`prooflog_root_forced_bc_covariable_folds`,
  `prooflog_bc_forced_and_rc_fixed_variable`).
- Infeasible-goal rc-fixing `pol` with an empty BC log — lost provenance on the
  conflict path (`prooflog_infeasible_bc_forced_reaches_emitter`,
  `prooflog_infeasible_reduced_cost_fixing_pol`).
- Integer bound `δ_∅ > LP_opt` certified by folding the BC-forced closure
  (`prooflog_integer_bound_above_lp_certified_by_folding` and siblings).
- Reduced-LP-dual cert gap: rc-fixing group `pol`s built from original rows + the
  reduced dual + a self-check produced non-propagating constraints
  (`SelfCheckFailed "fix x=v does not propagate"`). Fixed by building each group
  `pol` from the *reduced* rows (`vac::reduce_row`) and by moving the final-bound
  reconstruction into the emitter, with the redundant self-checks removed
  (`prooflog_reduced_cost_fixing_to_{zero,one}_reduced_row_verifies`).
- Final-bound cert gap: the final `pol` reconstructed `δ_∅` from the *original*
  rows + the converged dual, then folded (`compute_fold_plan`) to bank the integer
  lift `δ_∅ > LP_opt`, declining with `BoundNotCertifiable` when the fold fell
  short and distributing an integer "shortfall" over the forced-to-1 units. Fixed
  by pricing the converged dual over the same *reduced* rows (the
  reduced-constraint map): each fixed column is already substituted out, so a
  forced-to-1 variable banks the full `d·obj_k` directly on its derived unit and
  `δ_∅` lands exactly — no fold, no shortfall, no `BoundNotCertifiable`. This also
  fixed every `not_certifiable` and the final-bound `veripb_fail`s the old fold
  produced (0 over ~100k instances across 5 seeds with `VACLP_FUZZ_VERIPB=1`).
  `compute_fold_plan` survives only for the MaxSAT embedding's exported dual
  certificate (`prooflog::fold_unit_multipliers`).
