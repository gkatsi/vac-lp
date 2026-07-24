# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Avoid constructing variable names when debug output is disabled

`Solver::solve_impl` unconditionally calls `internal_var_names`, cloning or
formatting one `String` per variable before entering VAC. The VAC propagation,
conflict-analysis, and discarded-direction paths use these names only for
debug messages. The cost was below 1% on `problem.lp.xz`, but it is a one-time
allocation cost that may be more visible on variable-heavy, parse-dominated
inputs.

When debug output is disabled, pass an empty name slice into the solve-time
`Problem` and retain the existing numeric-name fallback inside debug-only
formatting. Check proof and certificate paths separately: they construct names
outside this solve-time debug path and must retain their current output.

## 2. Avoid rational work in the breakpoint sweep (mostly done)

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Two of the three pieces are done, both **bit-identical** (see
`NOTEBOOK.md`, 2026-07-24) — a profile put the old `Ratio<i64>` work well above
the earlier "small ceiling on dyadic" estimate:
- **breakpoint ordering** → exact i128 cross-product, replacing `Ratio`'s
  continued-fraction `Ord` (old sort 4.75%; ~2.2% on `problem.lp`);
- **per-breakpoint division** `k = rc/c_j` → `Scalar::checked_ratio`, which on
  the dyadic backend reduces from the odd significands with an i64 gcd + shift
  instead of `Ratio<i64>`'s i128 gcd (old `checked_div` 2.23% → 0.61%; ~1.8% on
  `problem.lp`).

One residue remains: accumulate the sweep **slope** in native `ActiveScalar`
instead of `Ratio` (~1.3%). This one is *not* bit-identical — native dyadic
addition narrows the i64-base overflow headroom versus the current `Ratio` add's
i128 fallback (added precisely because the slope reaches overflow by
accumulation), so it can prematurely discard a direction the current code keeps.
Problem-only ~1.3% on a correctness-critical path; wants a deliberate,
separately-validated pass. Still most attractive for rational-oracle
upper-bound runs, where the division reduction does not help (that backend is
`Ratio` already) but the ordering change does.

## 3. Algorithmic experiments

The following may reduce the number or cost of full propagation passes, but all
can change the solver trajectory:

- score a direction by bound gain relative to its support or affected-row cost;
- collect several independent conflicts from one closure and apply directions
  with disjoint support;
- replace guided replay's fixed 256-call unproductive drought limit with a
  yield rule such as `replay_unproductive / replay_productive < alpha *
  ordinary_unproductive / ordinary_productive`, with an empirically tuned
  `alpha < 1`;
- tune the dyadic exponent cap adaptively, recognizing that bound quality is
  not monotone in step granularity.

Measure support distributions and candidate counts before implementing the
direction experiments. For adaptive replay, first decide how to estimate the
ordinary ratio without adding measurable work to the hot FIFO loop. A
tick-weighted version is preferable in principle but should wait until tick
calibration and profile coverage are sufficient. Compare certified bound
progress per wall-clock time, not just gain per projection.

## 4. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## 5. Memory footprint

A `massif` profile (2026-07-24) put peak resident memory at roughly **810 bytes
per internal constraint**, scaling linearly: `af-synthesis-stb-50-200-5` peaks at
392 MB over 482 k internal constraints, `judgment-aggregation-kemeny-00043` at
4.7 GB over 5.78 M. There is no super-linear blowup — it is a large per-row
constant times a row count that is itself inflated by materialized bound rows.
The peak occurs *during solve*, not parse (parser strings are freed by then).
Every instance in the corpus has all constraint coefficients in {−1, 0, +1}.

Peak attribution (from the `af` snapshot, representative):

| allocator | ~MB | note |
| --- | --- | --- |
| `Solver::from_model_with_budget` (CSR + initial buffers) | 130 | matrix build + index/dual init |
| `ConstraintSlack::new` — seven `Vec<i64>` | 81 | residual / lhs_max / lhs_min / max_abs + three `base_*` reset snapshots |
| `Direction` + `ConflictBuffers` | 46 | conflict working buffers |
| `ConstraintMatrix::fold_below_wall_into` | 29 | folded working matrix (third matrix copy) |
| `build_csc_into` (CSC transpose) | 24 | duplicates the CSR coefficients |
| raw input `String` | 22 | still alive through the solve |
| `ReducedCosts`, `PropQueue` | 14 | dual + queue state |

Roughly 73% of the internal constraints are trivial single-variable domain rows
(`x ≥ 0`, `−x ≥ −1`): judgment materializes ~4.2 M of them out of 5.78 M, each
carrying full `ConstraintSlack` (56 B) and `rc_slack` (16 B) state.

Candidates, with the direction decided on 2026-07-24:

- **(5a, top priority) Represent box-bound rows implicitly instead of
  materializing them.** These ~73% of rows dominate the per-constraint mass. The
  algorithm currently relies on explicit domain rows for dual pricing, so this is
  an algorithmic change, not a refactor. Recent work has already removed most uses
  of the dual multiplier of a box-bound constraint (see the box-mass oracle-bug
  fix and `decomposition_chain_multipliers`); the next step is to examine the
  *last remaining use* of those box-bound multipliers and fold it entirely into
  the reduced cost, after which the explicit rows need not be stored at all. This
  is the memory direction to pursue first.
- **(5b, DONE 2026-07-24) Drop the raw input `String` after parsing.** It was a
  `main` local held until program exit for no reason; `parse_cli_input` returns an
  owned `Model`. Peak RSS fell 4.8% on `af` (−21.7 MB), 2.8% on `problem`, and
  1.9% on judgment (−90 MB); output bit-identical. See `NOTEBOOK.md`.
- **(rejected) Narrow the coefficient / slack integer widths (`i64` → `i8`/`i32`)
  exploiting unit coefficients.** Largest raw byte lever, but risky and unsound in
  general: the solver must keep working when coefficients are not all ±1, so a
  representation keyed on unit coefficients is not acceptable.
- **(rejected) Drop the three `base_*` reset snapshots in `ConstraintSlack`** (recompute
  on reset) and **(rejected) drop the duplicated CSC `coeff`** (look up via CSR).
  Both are deliberate speed/memory tradeoffs and are not worth reversing.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 4: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
breakpoint representation work in item 2 before trying a trajectory-changing
algorithmic experiment. To reduce peak memory on the large instances, item 5:
land the trivial input-`String` drop (5b) first, then pursue implicit box-bound
rows (5a) by folding the last box-bound dual-multiplier use into the reduced
cost. The rejected ordered conflict index, direct-row iteration measurement,
completed candidate proxy, guided propagation replay, and conservative
replay-call skipping are recorded in `NOTEBOOK.md`.
