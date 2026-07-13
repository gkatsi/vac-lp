# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Resume a valid propagation prefix

Retain the propagated prefix that remains valid after a projection.
Bound-consistency reasons remain valid until an earlier assignment changes;
reduced-cost-dependent reasons also become stale when their row intersects the
direction's dirty variables. Truncate at the earliest stale position and
enqueue only affected rows.

This has high potential and high correctness risk. It will probably change the
trajectory, so validate invariants and convergence quality rather than relying
only on bit-identity tests. The sparse unordered persistent virtual segment in
`NOTEBOOK.md` supplies the stable base below the propagated suffix.

## 2. Reduce conflict-analysis scans

Conflict analysis scans the trail above the wall to find variables with a
nonzero direction coefficient. Maintaining active variables ordered by trail
position could replace the full scan while preserving selection order. The
resolution path also copies a constraint row into `e_row` to iterate it more
than once; splitting borrows may allow direct CSR iteration.

Measure the indirect cost of candidate scoring and projection prechecks before
prioritizing this over propagation work.

## 3. Avoid rational work in the breakpoint sweep

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Breakpoint ordering and feasibility sign tests can often use exact
cross-products without materializing reduced ratios, with a fallback when an
intermediate does not fit. This is most attractive for rational-oracle
upper-bound runs; its ceiling on the dyadic default is smaller.

## 4. Algorithmic experiments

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

## 5. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 5: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
conflict-analysis candidate-scoring and projection-precheck costs before trying
item 2. The persistent virtual-segment work is complete and recorded in
`NOTEBOOK.md`.
