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

Solving certain instances drives a slack to a value that does not fit
`Ratio<i64>`; widening it back to rational panics at `vac.rs` `to_r`
(`.expect("active scalar value fits in Ratio<i64>")`). This is a scalar-backend
representability limit — it reproduces in a plain `solve()` with **no**
`--prooflog`, and the exact `Ratio<i64>` backend (`--no-default-features`) solves
the same instances fine.

- Frequency: ~1 in 20k random instances.
- Repros: seed 2 `#7035`, seed 7 `#7674` (both `ub = None`). Rational backend: 0
  panics on the same seeds.
- Fixture: `instances/fixtures/dyadic-to-r-overflow.lp` (seed 2 `#7035`; rational
  bound 1/6). Tests: `dyadic_to_r_overflow_panics` (dyadic),
  `dyadic_to_r_overflow_solves_on_rational` (rational) in
  `tests/integration_tests.rs`.

## 2. Denominator-explosion non-termination (both backends)

A rare instance drives the elementary-projection / knapsack arithmetic into an
i128-modulo denominator blowup and spins effectively forever (in the fuzz sweep it
is bounded only by the per-instance `VACLP_FUZZ_TIMEOUT_MS`). `ub = None` here, so
this is *not* the reduced-cost-fixing / upper-bound path — the blowup is in the
core EPT arithmetic.

- Frequency: ~1 in 20k random instances.
- Repro: seed 3 `#10487` (`ub = None`).
- Fixture: `instances/fixtures/denominator-explosion.lp` (excluded from the solve
  corpus — it does not terminate on either backend).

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
