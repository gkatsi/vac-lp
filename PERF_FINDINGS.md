# Unexplored Performance Ideas

This document contains only performance work that has not yet been tried.
Completed investigations, measurements, rejected experiments, and general
lessons are recorded in `NOTEBOOK.md`.

Profile the current binary before choosing an item. The ideas are ordered by
the present estimate of value and tractability, but profiles and solver changes
can invalidate that ordering.

## 1. Avoid dense slack restoration on ordinary projection iterations

A DWARF-unwound profile of the default dyadic release binary on
`problem.lp.xz` attributes nearly all of the 6--9% spent in glibc's
`__memmove_avx_unaligned_erms` to `ConstraintSlack::restore_from`. In
particular, `RootClosureCache::apply_virtual_seeds` restores the working slack
from `vbase_slack` on every ordinary projection iteration by copying the full
`residual`, `lhs_max`, and `lhs_min` arrays. The same copies in
`rebuild_virtual_base` are much smaller contributors because rebuilds are less
frequent. Rust emits these `copy_from_slice` operations as `memcpy`; glibc's
selected implementation is named `__memmove_avx_unaligned_erms` even though
the source and destination do not overlap.

The simplest experiment is incremental rollback. Before `prepare_pass`
truncates the propagated trail suffix, reverse each removed literal with the
existing `ConstraintSlack::on_unfix`. When a persistent virtual assignment
changes, undo its old value and apply its new value to the working slack as well
as updating the trail and seeded snapshot. A dense restore remains necessary
when the root closure or theta epoch is rebuilt, but it leaves the ordinary
inner iterations allocation-free and free of full-array copies.

The risk is that rollback costs the sum of the removed literals' variable
degrees and may repeat much of the incidence work performed during
propagation. Sequential `memcpy` is efficient, so a dense or high-degree
propagated suffix can make incremental rollback slower despite removing the
profiled copies. Measure the basic rollback implementation on the
projection-heavy regressions before retaining it.

If direct rollback loses, try a hybrid dirty-row restore. Maintain a reusable
list plus generation stamp for constraints whose live slack changed after the
seeded snapshot was installed. Restore only those rows' three scalars at the
next restart, falling back to the current dense copies when the dirty set is a
large fraction of all constraints. This trades a small amount of hot-path
marking for work proportional to the number of distinct affected constraints
rather than either all constraints or the sum of variable degrees. Tune the
fallback threshold empirically.

Swapping the working and seeded buffers is not sufficient: the seeded snapshot
must remain unchanged while propagation mutates the working state. Combining
the three arrays into one array-of-structs copy would reduce call overhead but
move the same number of bytes, so it is unlikely to recover the measured time.

## 2. Simplify propagation queue storage

The performance-core section of the `problem.lp.xz` DWARF profile attributes a
material part of `vac_with_stats` to `PropQueue`'s `VecDeque`: approximately
2.35% reaches ring-index wrapping, 1.48% reaches `pop_front`, and 0.81% reaches
`push_back`. These are overlapping call-path percentages, so they indicate a
roughly 2--3% ceiling rather than additive costs.

`PropQueue` requires FIFO append, sequential dequeue, cancellation, and bulk
clear, but never needs insertion at the front. Test a reusable
`Vec<ConstraintId>` plus a head cursor. Enqueue appends, dequeue advances the
cursor, and clear resets the remaining flags before clearing the vector and
cursor. Preserve the existing stale-entry and cancellation semantics exactly
so propagation order does not change. This should remove the ring-buffer index
wrapping while retaining allocation reuse.

As a separate micro-experiment, compare the bit-packed `in_queue: Vec<bool>`
with `Vec<u8>`. The profile contains visible `Vec<bool>` indexing work, but the
larger representation can increase cache traffic on constraint-heavy inputs;
do not combine this change with the `VecDeque` replacement when first measuring
either effect.

## 3. Retain conflict candidates with one direction snapshot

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

## 4. Avoid constructing variable names when debug output is disabled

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

## 7. Parser work

For parse-heavy inputs, variable registration with a faster deterministic hash
and fewer allocations may improve end-to-end time more than solver changes.
Treat this as a separate workload goal so parser wins are not mistaken for
propagation wins.

## Recommended next experiment

Choose the follow-up by workload goal. For end-to-end performance on the slow
MIPLIB subset, profile parser and model construction in item 7: most of the
corpus time is in instances with no projection-driven virtual-set updates, and
the slowest such cases expose parsing, allocation, sorting, and sparse-matrix
construction costs. For projection-heavy MaxSAT workloads, measure the
breakpoint representation work in item 5 before trying a trajectory-changing
algorithmic experiment. The rejected ordered conflict index, direct-row
iteration measurement, completed candidate proxy, guided propagation replay,
and conservative replay-call skipping are recorded in `NOTEBOOK.md`.
