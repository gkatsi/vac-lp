# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Keep the virtual-assignment trail segment persistent

The slack base is incremental, but the trail still performs dense work each
inner iteration:

1. truncate every propagated and virtual assignment above the root closure;
2. scan all `seed_value` entries;
3. push every virtual assignment again, updating the trail's position, reason,
   and literal storage.

Preserve `[root | virtual assignments]`, patch changes from
`dir.dirty_vars()`, and truncate only the propagated suffix. Start with an
order-exact representation. Tombstones may reduce movement further, but they
complicate reverse iteration and trail-position semantics. Verify that the
virtual segment remains in variable order and that propagated assignments
always sit above it before considering a representation that changes
positions.

## 2. Remove small propagation-path overheads

`PropagationBuffers::forcing_seen` is still a `HashMap` cleared on every
forcing application. A generation-stamped array keyed by `VarId` would remove
hashing and reuse storage. Likewise, the debug-output flag is still queried for
each debug string attempt; it can be hoisted into the solve or propagation
context.

These changes appear low risk, but instrument or profile them first because
their likely ceiling is small.

## 3. Resume a valid propagation prefix

After making the virtual segment persistent, retain the propagated prefix that
remains valid after a projection. Bound-consistency reasons remain valid until
an earlier assignment changes; reduced-cost-dependent reasons also become
stale when their row intersects the direction's dirty variables. Truncate at
the earliest stale position and enqueue only affected rows.

This has high potential and high correctness risk. It will probably change the
trajectory, so validate invariants and convergence quality rather than relying
only on bit-identity tests.

## 4. Reduce conflict-analysis scans

Conflict analysis scans the trail above the wall to find variables with a
nonzero direction coefficient. Maintaining active variables ordered by trail
position could replace the full scan while preserving selection order. The
resolution path also copies a constraint row into `e_row` to iterate it more
than once; splitting borrows may allow direct CSR iteration.

Measure the indirect cost of candidate scoring and projection prechecks before
prioritizing this over propagation work.

## 5. Avoid rational work in the breakpoint sweep

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Breakpoint ordering and feasibility sign tests can often use exact
cross-products without materializing reduced ratios, with a fallback when an
intermediate does not fit. This is most attractive for rational-oracle
upper-bound runs; its ceiling on the dyadic default is smaller.

## 6. Algorithmic experiments

The following may reduce the number or cost of full propagation passes, but all
can change the solver trajectory:

- score a direction by bound gain relative to its support or affected-row cost;
- use a cheap proxy during resolution and compute the exact step for only the
  most promising candidates;
- collect several independent conflicts from one closure and apply directions
  with disjoint support;
- tune the dyadic exponent cap adaptively, recognizing that bound quality is
  not monotone in step granularity.

Measure support distributions and candidate counts before implementing any of
these. Compare certified bound progress per wall-clock time, not just gain per
projection.

## 7. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Measure the remaining virtual-trail rebuild on the current folded, dyadic
binary. Add temporary counters for each inner iteration:

- entries removed by `Trail::truncate(root_len)`;
- virtual assignments pushed by `apply_virtual_seeds`;
- virtual statuses changed by `update_virtual_base_dirty`;
- propagated suffix length;
- time or samples in trail truncation, seed scanning, and seed pushing.

Run the projection-heavy, parse-heavy, many-constraint, and upper-bound
variants. If the dense removed/pushed counts remain large while dirty changes
remain small, prototype an order-exact persistent `[root | virtual]` segment.
Validate both scalar backends, exact ticks and bounds where order is preserved,
the regression corpus, dual verification, and proof-log tests.
