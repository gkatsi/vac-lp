# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Avoid rational work in the breakpoint sweep

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Breakpoint ordering and feasibility sign tests can often use exact
cross-products without materializing reduced ratios, with a fallback when an
intermediate does not fit. This is most attractive for rational-oracle
upper-bound runs; its ceiling on the dyadic default is smaller.

## 2. Algorithmic experiments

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

## 3. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 3: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
breakpoint representation work in item 1 before trying a trajectory-changing
algorithmic experiment. The rejected ordered conflict index, direct-row
iteration measurement, completed candidate proxy, guided propagation replay,
and conservative replay-call skipping are recorded in `NOTEBOOK.md`.
