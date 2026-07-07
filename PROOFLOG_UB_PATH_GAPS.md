# Prooflog known bugs

Current open issues in `--prooflog` emission (`Solver::write_prooflog`,
`vac::emit_prooflog`, `src/prooflog.rs`). Both are pre-existing and orthogonal to
the reduced-row / reduced-LP-dual work; neither is a proof-logic soundness bug.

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

## 1. Dyadic `to_r` overflow panic (dyadic backend only)

Converting a converged dyadic slack whose value does not fit `Ratio<i64>` back to
rational panics at `vac.rs` `to_r` (`.expect("active scalar value fits in
Ratio<i64>")`). This is a scalar-backend representability limit, **not** an
emitter assert: the exact `Ratio<i64>` backend (`--no-default-features`) emits the
same instance fine.

- Frequency: ~1 in 20k random instances.
- Repros: seed 2 `#7035`, seed 7 `#7674` (both `ub = None`, i.e. the final-bound
  path). Rational backend: 0 panics on the same seeds.

## 2. UB-path denominator-explosion timeout (both backends)

A rare instance drives the reduced-cost-fixing / upper-bound path into an
i128-modulo denominator blowup and spins effectively forever (bounded only by the
fuzz harness's per-instance `VACLP_FUZZ_TIMEOUT_MS`).

- Frequency: ~1 in 20k random instances.
- Repro: seed 3 `#10487` (`ub = None`).

## Scope limitations (by design — not bugs)

- **Negative objective coefficients** → `ProofLogError::Unsupported`. No complement
  encoding in the proof yet.
- **LP-Farkas / elementary-projection infeasibility** → `ProofLogError::Infeasible`.
  A Farkas conflict is not `rup`-replayable; only bound-consistency conflicts get a
  refutation.
- **`BoundNotCertifiable`** — an integer bound `δ_∅ > LP_opt` whose integer lift the
  emitter cannot source. Retained as the one honest missing-provenance outcome, but
  **not observed** anywhere in the fuzz corpus (`not_certifiable = 0` over 80k
  instances).

## History (all fixed)

The gaps this file originally tracked are resolved and covered by regressions in
`tests/prooflog_tests.rs`:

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
