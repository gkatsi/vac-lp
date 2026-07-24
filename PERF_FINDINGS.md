# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Compare the `in_queue` flag representation

The `VecDeque`-to-cursor-vector replacement for `PropQueue` landed on
2026-07-24 (bit-identical, ~1.02--1.05x on `problem.lp`; see `NOTEBOOK.md`).
The remaining untried piece is the flag representation: compare the bit-packed
`in_queue: Vec<bool>` with `Vec<u8>`. The `problem.lp.xz` profile contains
visible `Vec<bool>` indexing work, but the larger representation can increase
cache traffic on constraint-heavy inputs, so measure both the projection-heavy
and the clause-heavy workloads before deciding.

## 2. Retain conflict candidates with one direction snapshot

On the same performance-core profile, `Direction::copy_from_active` accounts
for about 1.02% self time; `Direction::reset` accounts for another 0.59%, only
part of which belongs to candidate copying. Current candidate selection copies
the first candidate into `best_dir`, then may copy the old winner into
`fallback_dir` and the new candidate into `best_dir`.

Conflict analysis currently produces at most two candidates. Retain the first
candidate in one reusable snapshot and leave the second in the working
`Direction`. After both scores are known, swaps can put the winner in the
working direction and leave the runner-up in the snapshot for exact fallback.
If no valid second candidate exists, swap the saved first candidate back. This
should need one active-support copy per analysis and may eliminate `best_dir`
without changing candidate generation, scoring, or selection order.

## 3. Avoid constructing variable names when debug output is disabled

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

## 4. Avoid rational work in the breakpoint sweep

The projection breakpoint sweep is the main deliberate rational residue on the
dyadic path. Breakpoint ordering and feasibility sign tests can often use exact
cross-products without materializing reduced ratios, with a fallback when an
intermediate does not fit. This is most attractive for rational-oracle
upper-bound runs; its ceiling on the dyadic default is smaller.

## 5. Algorithmic experiments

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

## 6. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 6: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
breakpoint representation work in item 4 before trying a trajectory-changing
algorithmic experiment. The rejected ordered conflict index, direct-row
iteration measurement, completed candidate proxy, guided propagation replay,
and conservative replay-call skipping are recorded in `NOTEBOOK.md`.
