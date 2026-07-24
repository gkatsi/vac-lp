# Unexplored Performance Ideas

This document lists **only performance work that has not yet been tried** — one
crisp entry per candidate future change. Keep it lean: anything that is done,
measured, rejected, or purely historical belongs in `NOTEBOOK.md`, not here.
When an item lands or dies, delete it from this file and record the outcome and
numbers in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by the
present estimate of value and tractability, but profiles and solver changes can
invalidate that ordering.

## 1. Avoid constructing variable names when debug output is disabled

`Solver::solve_impl` unconditionally calls `internal_var_names`, allocating one
`String` per variable that the propagation, conflict-analysis, and discarded-
direction paths use only for debug messages. When debug output is disabled, pass
an empty name slice into the solve-time `Problem` and keep the numeric-name
fallback in the debug-only formatting. Check the proof and certificate paths
separately: they build names outside this path and must keep their output. Cost
was below 1% on `problem.lp`, likely more visible on variable-heavy inputs.

## 2. Accumulate the breakpoint sweep slope in native `ActiveScalar`

The projection breakpoint sweep still accumulates its running **slope** in
`Ratio<i64>` (ordering and per-breakpoint division were already moved off
`Ratio`; see `NOTEBOOK.md`). Moving the slope to native dyadic is worth ~1.3% on
`problem`, but it is **not** bit-identical: native dyadic addition narrows the
i64-base overflow headroom versus the current `Ratio` add's i128 fallback (added
because the slope reaches overflow by accumulation), so it can discard a direction
the current code keeps. Correctness-critical path — wants a deliberate,
separately-validated pass. Most attractive for the rational-oracle upper-bound
runs, where the earlier division reduction does not apply.

## 3. Algorithmic experiments

These may cut the number or cost of full propagation passes, but all change the
solver trajectory:

- score a direction by bound gain relative to its support or affected-row cost;
- collect several independent conflicts from one closure and apply directions
  with disjoint support;
- replace guided replay's fixed 256-call unproductive drought limit with a yield
  rule such as `replay_unproductive / replay_productive < alpha *
  ordinary_unproductive / ordinary_productive`, with an empirically tuned
  `alpha < 1`;
- tune the dyadic exponent cap adaptively (bound quality is not monotone in step
  granularity).

Measure support distributions and candidate counts before the direction
experiments. For adaptive replay, first decide how to estimate the ordinary ratio
without adding work to the hot FIFO loop. Compare certified bound progress per
wall-clock time, not gain per projection.

## 4. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may beat solver changes on end-to-end time. Treat as a
separate workload goal so parser wins are not mistaken for propagation wins.

## 5. Represent box-bound rows implicitly (memory)

Peak RSS is ~810 bytes per internal constraint and **~73% of internal
constraints are the two hidden domain rows per variable** (`x ≥ 0`, `−x ≥ −1`);
judgment materializes ~4.2 M of 5.78 M, reaching 4.7 GB (profile and attribution
in `NOTEBOOK.md`). These rows are **inert for propagation** — a 0/1 column can
never violate them — and exist only as the per-column dual reservoir the conflict
engine parks box-bound multipliers on, reclaimed at solve exit by
`ReducedCosts::harvest_domain_pair`. Storing them as full matrix rows costs
`ConstraintSlack` (56 B) + `rc_slack` (16 B) + CSR/CSC entries each.

The direction: hold each column's lower/upper box-bound multiplier as **two
scalars in `ReducedCosts`** instead of `rc_slack` on two materialized rows, and
drop the rows from the working matrix entirely. Touch points to work through:

- **conflict deposit** — `try_apply_bound`/`cancel_direction_domain_waste` in
  `vac.rs` deposit mass on `lower_bounds[k]`/`upper_bounds[k]` via the direction's
  slack channel; this needs a per-column bound-multiplier channel on `Direction`
  instead of a `ConstraintId` slack entry;
- **harvest** — `harvest_domain_pair`/`cancel_domain_pair_waste` already operate
  per column; repoint them at the two scalars;
- **dual-feasibility identity** — the box rows contribute `y_l·1 + y_u·(−1)` to
  column `j`; keep that term in the invariant `Σ rc_slack·a + signed_rc = obj`
  once the rows are gone;
- **certificate / VeriPB export** — the exported proof references these rows'
  multipliers; represent them as per-column box duals (see the box-mass work that
  already removed most box-bound multiplier uses and added
  `decomposition_chain_multipliers`).

Removing the rows also drops them from `ConstraintSlack` and the per-iteration
enqueue scan, so this is a propagation-time win as well as the memory win.

## Recommended next experiment

Choose by workload goal. For end-to-end time on the slow MIPLIB subset, profile
parser and model construction (item 4): most corpus time is in instances with no
projection-driven virtual-set updates, dominated by parsing, allocation, sorting,
and sparse-matrix construction. For projection-heavy MaxSAT workloads, item 3's
trajectory-changing experiments. To cut peak memory (and per-iteration
propagation) on the large instances, item 5 — the box-bound-row elimination — is
the highest-value structural change.
