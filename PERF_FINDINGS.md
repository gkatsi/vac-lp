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

## 4. Make the per-column reduced-cost fixing decision cheaper

The per-EPT-step rc-fixing scan is still ~28% of the upper-bound run on
`problem.lp` after the two passes were fused (`NOTEBOOK.md`). What is left is not
loop overhead — it is the cost of one decision, about **37 cycles per column**.
Each decision is a `FixTest::fixable`, and `Dyadic`'s comparison widens both
sides to `u128` and does a variable-distance shift guarded by `leading_zeros`.

The standard remedy is an exact prefilter: a parallel `Vec<f64>` holding a
rounded-**up** upper bound of `|rc[j]|`, refreshed only for the step's dirty
columns in the O(dirty) loop that already runs. `approx[j] < threshold` proves
the column cannot fix; anything else falls through to the exact comparison. No
false negatives, so fixings stay bit-identical, and the common case becomes one
vectorizable `f64` compare. Clamp to `+inf` when the exponent leaves `f64` range.

This is instance-independent — every scan on every instance pays the per-column
cost — which is what makes it preferable to a skip structure. **Do not build a
blocked or bucketed skip structure yet**: it would work (only 0.49% of
512-column blocks hold a fixable column at ub=150000), but only one corpus
instance runs long enough under an upper bound to justify the design. Add
upper-bound-exercising instances to the regression corpus first.

Related and cheap: the scan is not tick-charged at all, so ticks undercount the
upper-bound path badly (287M ticks/s without an upper bound against 126M with
one). Adding a charge point would restore ticks as a CPU-time proxy, at the cost
of re-pinning exact-tick fixtures.

## 5. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may beat solver changes on end-to-end time. Treat as a
separate workload goal so parser wins are not mistaken for propagation wins.

## Recommended next experiment

For upper-bound (branch-and-bound) workloads, item 4: the rc-fixing scan is the
single largest remaining cost there and the fix does not change the trajectory.
Otherwise choose by workload goal. For end-to-end time on the slow MIPLIB subset,
profile parser and model construction (item 5): most corpus time is in instances with no
projection-driven virtual-set updates, dominated by parsing, allocation, sorting,
and sparse-matrix construction. For projection-heavy MaxSAT workloads, item 3's
trajectory-changing experiments. The box-bound-row elimination that used to sit
here is done: the rows are gone, so peak memory on the large instances is no
longer dominated by them.
