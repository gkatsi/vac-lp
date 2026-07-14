# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Skip replay calls with unchanged inputs

Guided propagation replay now re-runs the productive propagator batches from
the preceding projection iteration. Some calls can be skipped entirely when
their inputs are unchanged. A bound-consistency batch needs the same row
assignment state; a knapsack batch additionally needs unchanged row reduced
costs, slack multiplier, and threshold. Reapply the recorded batch directly
only when these conditions are established conservatively.

Measure how many replay calls this removes before adding row fingerprints or
version counters. The first replay implementation and its mixed bound-quality
and timing results are recorded in `NOTEBOOK.md`.

## 2. Avoid rational work in the breakpoint sweep

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Breakpoint ordering and feasibility sign tests can often use exact
cross-products without materializing reduced ratios, with a fallback when an
intermediate does not fit. This is most attractive for rational-oracle
upper-bound runs; its ceiling on the dyadic default is smaller.

## 3. Algorithmic experiments

The following may reduce the number or cost of full propagation passes, but all
can change the solver trajectory:

- score a direction by bound gain relative to its support or affected-row cost;
- collect several independent conflicts from one closure and apply directions
  with disjoint support;
- tune the dyadic exponent cap adaptively, recognizing that bound quality is
  not monotone in step granularity.

Measure support distributions and candidate counts before implementing any of
these. Compare certified bound progress per wall-clock time, not just gain per
projection.

## 4. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 4: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
unchanged-input replay shortcut in item 1. The rejected ordered conflict index,
direct-row iteration measurement, completed candidate proxy, and guided
propagation replay are recorded in `NOTEBOOK.md`.
