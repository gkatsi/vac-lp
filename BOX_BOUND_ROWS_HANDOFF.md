# Handoff: eliminating box-bound rows and their dual multipliers

Status as of 2026-07-24. This document hands off the effort to stop materializing
the two per-variable `[0, 1]` domain rows as explicit matrix constraints, and to
carry their dual multipliers as per-column scalars instead. It records what has
already been built, why the rows still exist, and the concrete plan for removing
them. The forward-looking summary also lives as item 5 of `PERF_FINDINGS.md`; this
document is the fuller narrative and the state of the parts already done.

## Why

Peak RSS is roughly **810 bytes per internal constraint** and grows linearly
(af: 392 MB / 482k constraints; judgment: 4.7 GB / 5.78M constraints — massif
profile 2026-07-24, default dyadic backend, peak is *during solve*, not parse).
**About 73% of internal constraints are the two hidden domain rows per variable**
(`x ≥ 0` and `−x ≥ −1`). Judgment materializes ~4.2M of 5.78M rows this way. Each
such row costs a `ConstraintSlack` (56 B) + `rc_slack` (16 B) + CSR/CSC entries,
and is scanned every propagation enqueue — all for a row a 0/1 column can never
violate.

These rows are **inert for propagation**. They exist only as a **per-column dual
reservoir**: conflict analysis parks box-bound multipliers on them to cancel a
variable's coefficient in a reason, and the mass is reclaimed into the reduced
cost at solve exit. So the rows can be replaced by two scalars per column without
changing any bound — a large memory win and a per-iteration propagation win.

## Background: what the box rows are and how the reservoir works

- The LP parser emits explicit domain rows, but `from_model_with_budget` filters
  them out (`implied_by_unit_box` → `IgnoredBoxRow`, `solver.rs`) and re-adds its
  own two hidden canonical box rows per variable into the working matrix
  (`domain_row_for_var`). Those hidden rows are the 73%.
- **Deposit**: during conflict analysis, `try_apply_bound` (inside `vac.rs`, near
  the `find_domain_bound_rows` machinery) deposits multiplier on a variable's
  lower/upper bound row through the `Direction` slack channel, to cancel that
  variable's coefficient in a reason row.
- **Harvest**: `ReducedCosts::harvest_domain_pair` (`reduced_costs.rs`) reclaims
  `y_l` (on `x ≥ 0`, opposes `rc0`, `s > 0`) and `y_u` (on `−x ≥ −1`, opposes
  `rc1`, `s < 0`) back into `rc[j]` and `δ_∅` at **solve exit**
  (`canonicalize_domain_row_duals` in `solver.rs`). Harvesting mid-run would
  starve the rc-driven heuristics; only the *pure-pair* waste is cancelled eagerly
  (`cancel_direction_domain_waste` → `cancel_domain_pair_waste`, touches no `rc`).

## What is already done

Commits, newest last:

- **`861eda45` (2026-07-17) — "Make variable bounds implicit and canonicalize
  box-row duals at solve exit".** Public variable bounds became implicit
  (`IgnoredBoxRow` capture of the parser's domain rows), and the post-solve
  harvest (`harvest_domain_pair` / `canonicalize_domain_row_duals`) that reclaims
  residual box-row dual mass into `rc` + `δ_∅` was introduced. The rc-opposing
  steps of the harvest fix a **real** `δ_∅` under-report on the external OLLLP
  instances red6 (`y_l=262, y_u=35, s=+35` → banks 70) and muser-amo
  (`y_u=21, s=−3` → banks 3). These ledger states are pinned by
  `tests/reduced_costs_tests.rs::harvest_red6_var150_ledger_state` and
  `harvest_muser_amo_var1089_ledger_state`.
- **`43186394` (2026-07-17) — "Cancel box-pair dual waste eagerly after each
  applied conflict direction".** Added only the eager *pure-pair* waste cancel; the
  rc-opposing fold remains deferred to solve exit. The deferral was **not**
  reverted.
- **`c0319fb3` — "Reconstruct the pure-LP dual without the leaky reduced cost"**
  and **`12c42381` (2026-07-23) — "Expose slack decomposition chain multipliers".**
  Resolved the fuzzer `InvalidLpDual` family, which was an *oracle* bug, not solver
  unsoundness: a box-pinned column's dual price sits on its box row, so its exported
  `reduced_cost` reads ~0. Fixes: (1) drop the oracle's `reconstructed residual ==
  exported reduced_cost` cross-check — the bound check alone certifies soundness;
  (2) new accessor `Solver::decomposition_chain_multipliers(c_id)` returns the
  internal chain-row `rc_slack` values, the one dual piece a client genuinely cannot
  reconstruct. This is the export-side groundwork the row-elimination will build on.
  (See the `invalidlpdual-box-mass` note.)
- **`246c1181` (2026-07-21) — "Add a fixture for the domain-dual harvest addition
  overflow".** See the open hazard below.
- **`3b7f6be2` (2026-07-24) — "Slim PERF_FINDINGS to future-only; scope box-bound-row
  elimination".** Wrote the touch-point list into `PERF_FINDINGS.md` item 5.

### Dormancy — verified, and it matters for validation

Instrumented probes on 2026-07-24 established that the box reservoir is **dormant
on the entire locally available corpus**:

- All 4 regression instances (problem, af, judgment, very-long-running):
  `box_rows_with_mass = 0` at solve exit, `canonicalize` `delta_gain = 0`,
  `eager_domain_harvests = 0` mid-run.
- All 95 `miplib-2017-interesting` instances (mps.gz live at
  `/home/gkatsi/research/benchmarks/ilp/miplib-2017/`, not in repo): post-solve
  harvest `delta_gain = 0` on all 95.

The reservoir fires **only** on the external OLLLP instances red6 / muser-amo,
which are **not in the repo**. Their firing states are encoded as the two
ledger-state unit tests above, and `weaken_direction_with_root_units`
(`vac.rs`, unit-tested near line 4709) asserts a box-row deposit
(`dir.slack_coeff(lower_x) == −1`), so conflict-analysis weakening against a
root-fixed variable's domain bound *does* deposit box mass on some inputs.

**Consequence for whoever picks this up:** because nothing fires locally, dropping
the rows will be **bit-identical on the corpus** — that is necessary but *not*
sufficient evidence of correctness. The reservoir semantics must be validated on
red6 / muser-amo (or a synthetic firing instance) before trusting the rewrite. The
ledger-state tests are the minimum bar; they encode the exact `y_l / y_u / s`
arithmetic the new per-column scalars must reproduce.

## What remains: remove the rows themselves

Hold each column's lower/upper box-bound multiplier as **two scalars in
`ReducedCosts`** instead of `rc_slack` on two materialized rows, and drop the rows
from the working matrix entirely. Touch points:

1. **Conflict deposit.** `try_apply_bound` / `cancel_direction_domain_waste`
   (`vac.rs`) currently deposit mass on `lower_bounds[k]` / `upper_bounds[k]` via
   the `Direction`'s `ConstraintId` slack channel. This needs a **per-column
   bound-multiplier channel on `Direction`** rather than a slack entry keyed by a
   box-row `ConstraintId`. `find_domain_bound_rows` (which currently locates the
   two rows per column) goes away in favour of the column index itself.
2. **Harvest.** `harvest_domain_pair` / `cancel_domain_pair_waste`
   (`reduced_costs.rs`) already operate per column — repoint them at the two
   scalars instead of reading `rc_slack` on the box rows. `canonicalize_domain_row_duals`
   (`solver.rs`) becomes a scalar sweep.
3. **Dual-feasibility identity.** The box rows contribute `y_l·1 + y_u·(−1)` to
   column `j`. Keep that term in the invariant `Σ rc_slack·a + signed_rc = obj`
   once the rows are gone — this is where `verify_dual` (`vac.rs`) and every
   soundness assertion must be updated in lockstep.
4. **Certificate / VeriPB export.** The exported proof references these rows'
   multipliers; represent them as **per-column box duals**. Build on
   `decomposition_chain_multipliers` and the `invalidlpdual-box-mass` /
   `rc-fix-certificate-design` work. Check `prooflog.rs` and the emitter's row
   pricing (`VERIPB.md`).

**Bonus wins:** removing the rows also drops them from `ConstraintSlack` and from
the per-iteration enqueue scan, so this is a propagation-time improvement in
addition to the memory reduction.

## Open hazard: dyadic representability of harvested mass

`harvest_domain_pair` can produce a value the dyadic backend cannot represent
(`base·2^exp` cannot hold the exact result) — an addition-overflow crash at
`dyadic.rs:308`, reproduced by
`instances/incremental-fixtures/crash-domain-dual-harvest-addition-overflow.ndjson`
(committed `246c1181`, fuzz seed 24931). Root cause: a pure-LP dual with a
**non-power-of-two denominator** (the trace uses `524287 = 2^19 − 1`, prime, so
`1/524287` is not dyadic) → dyadic rounds → exponents drift → overflow. This is a
harvest-path bug independent of *where* the multipliers live, but the rewrite must
not lose sight of it: a graceful skip is **not** a fix, because the harvest is
exactly what makes `reported == oracle-reconstructed` (it moves hidden box-row mass
into `δ_∅` without touching public multipliers). Skipping it trades the crash for
an `InvalidLpDual`. The real fix must resolve pure-LP exactness vs. dyadic
representability. (See the `invalidlpdual-box-mass` note.)

## Code map

- `src/solver.rs` — `implied_by_unit_box`, `IgnoredBoxRow`, `public_box_constraint`,
  `domain_row_for_var` (the hidden-row emitter), `canonicalize_domain_row_duals`
  (post-solve harvest driver), `decomposition_chain_multipliers`.
- `src/reduced_costs.rs` — `harvest_domain_pair`, `cancel_domain_pair_waste`.
- `src/vac.rs` — `find_domain_bound_rows`, `try_apply_bound` (deposit),
  `cancel_direction_domain_waste`, `weaken_direction_with_root_units`, `verify_dual`.
- `tests/reduced_costs_tests.rs` — `harvest_red6_var150_ledger_state`,
  `harvest_muser_amo_var1089_ledger_state`, `harvest_fixed_column_cancels_pair_but_leaves_rc`,
  `harvest_canonical_column_is_a_no_op`.
- `instances/incremental-fixtures/crash-domain-dual-harvest-addition-overflow.ndjson`
  — the representability crash.
- `PERF_FINDINGS.md` item 5, `NOTEBOOK.md` (profile + attribution), `VERIPB.md`.

## Validation checklist for the rewrite

1. Dyadic + rational unit/integration tests green (`cargo test --workspace` both
   backends).
2. `harvest_*_ledger_state` tests still pass — the per-column scalars reproduce the
   exact red6 / muser-amo arithmetic.
3. `weaken_direction_with_root_units` still asserts the box deposit (adapted to the
   new per-column channel).
4. Regression suites bit-identical (expected, since the corpus is dormant):
   `./scripts/regression.sh` and `--rational`.
5. `verify_dual` identity holds with the `y_l·1 + y_u·(−1)` term carried per column.
6. Certificate / VeriPB export still reconstructs the bound (fuzz the pure-LP dual
   path; the OLLLP client reconstruction is the real-world consumer).
7. Re-profile peak RSS on judgment to confirm the ~73%-of-rows reduction lands.
