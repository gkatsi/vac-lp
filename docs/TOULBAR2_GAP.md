# The gap to toulbar2 on weighted CSP input

Findings of 10 November 2026 (commit 41e25180, dyadic backend). This document
records where vac-lp is slower than toulbar2's VAC on the `evalgm` corpus, what
toulbar2 does differently, and which of those differences can be closed while

- conflict analysis stays a resolution over rows, and
- tuple indicators stay ordinary variables that exist in the model and on the
  trail.

Proposal B is implemented (see its section); the others are not. The gains
quoted for the open proposals are estimates from profile shares, not
measurements. When an item is tried, its outcome goes to `NOTEBOOK.md` and the
item is deleted from this file; B keeps a short section for the state it adds
and what that state needs inside a search.

## Method

- vac-lp: default options, built with frame pointers into `target/perf-fp`
  (`RUSTFLAGS="-C force-frame-pointers=yes -g"`), 60 s time limit,
  `perf record -F 499 --call-graph fp`.
- toulbar2 (`ca-for-vac/toulbar2`, the build of the September comparison):
  `-A -bt=0 -e=0 -dee=0`, with and without `-C=1000000`. Its time is the
  preprocessing time it reports.
- One pinned core per run, 10 GB memory cap. Two instances ran at the same time
  on separate physical cores, so the ratios are reliable and the seconds are
  not. Re-measure alone on a quiet machine before quoting a time.
- "Time to toulbar2's bound" is the first vac-lp iteration whose bound exceeds
  toulbar2's minus 1 (costs are integers).

The earlier profiles in `NOTEBOOK.md` ("Where the time goes on CFN tables",
"Re-profile after the three changes") date from 23–24 September 2026 and
predate restarts, the interior step rule and the code-health refactoring.

## Where we stand

| instance | toulbar2 `-C 1` | vac-lp | ratio | toulbar2 `-C 1e6` | vac-lp | ratio |
|---|---:|---:|---:|---:|---:|---:|
| CELAR graph13_r | 9176, 2.57 s | 4.85 s | 1.9× | 9342, 39.9 s | 57.7 s | 1.45× |
| CELAR scen07_r | 28499, 2.45 s | 5.28 s | 2.2× | 28885, 11.8 s | 6.7 s | 0.57× |
| ProteinDesign 1UBI.13p.19aa | 372956, 1.16 s | 7.2 s | 6.2× | 372962, 1.55 s | 7.4 s | 4.8× |

Small instances show no gap worth pursuing:

| instance | toulbar2 `-C 1` | vac-lp (whole run) |
|---|---:|---:|
| CVPR GeomSurf-7 gm100 | 0.045 s | 0.149 s |
| MRF Linkage pedigree44 | 0.017 s | 0.011 s |
| CFN Pedigree moissac2 (bound 0 on both) | 0.90 s | 0.20 s |

Final vac-lp bounds: graph13 9341.82 at the 60 s limit, scen07 29786.88 at the
limit, 1UBI 373150.82 converged at 32.3 s.

## Where vac-lp's time goes

Inclusive shares of the 60 s run:

| | graph13 | scen07 | 1UBI |
|---|---:|---:|---:|
| table support tests (propagation and guided replay) | 60% | 39% | 12% |
|  of which `TableGroups::live`, self | 26% | 20% | 5% |
| conflict analysis, with candidate scoring | 19% | 35% | 29% |
|  of which table `explain` | 7% | 13% | 10% |
|  of which `ReasonRows::add_row` | 6% | 11% | 9% |
|  of which `structural_step` | 7% | 13% | 11% |
| passes over all columns at each θ level | – | – | 30% |
|  `next_theta`, self | – | – | 10% |
|  `rebuild_virtual_base`, with its callees | – | – | 19% |
|   of which the threshold test of every column | – | – | 12% |
|   of which table `rebuild_base` | – | – | 6% |
|   of which row-counter updates of the seeds | – | – | 1% |
| `update_virtual_base_dirty` (seeds of the columns a step touched) | – | 6% | 7% |

Per iteration:

| | graph13 | scen07 | 1UBI |
|---|---:|---:|---:|
| iterations in the run | 6242 | 8958 | 2690 |
| θ levels | 28 | 42 | 372 (8 restarts) |
| time per iteration | 9.5 ms | 6.7 ms | 12 ms |
| direction columns per iteration | 28.7 k | 34.4 k | 61.6 k |
| direction rows per iteration | 866 | 986 | 430 |
| resolutions per iteration | 395 | 411 | 234 |

## Per iteration against toulbar2

toulbar2's iteration count includes passes that only lower the threshold, so
its time per iteration is, if anything, flattered.

| | toulbar2 `-C 1e6` | vac-lp |
|---|---:|---:|
| graph13 | 5.6 ms | 9.5 ms |
| scen07 | 1.8 ms | 6.7 ms |

toulbar2 spends 70–80% of an iteration in pass 1 (arc consistency with
killers recorded) and under 10% in passes 2 and 3 (`NOTEBOOK.md`, September
profile of the same build). Splitting each iteration by those shares and by the
table above gives roughly:

| per iteration | toulbar2 | vac-lp |
|---|---:|---:|
| graph13, propagation | ~4.4 ms | ~5.7 ms |
| graph13, direction, step and its application | ~0.4 ms | ~3 ms |
| scen07, propagation | ~1.3 ms | ~2.6 ms |
| scen07, direction, step and its application | ~0.15 ms | ~3.5 ms |

Propagation is within 1.3–2×. Everything after the conflict costs 10–20× more
in vac-lp. The toulbar2 column is derived from profile shares of a different
run, so read it as an order of magnitude.

## What toulbar2 does differently

From `core/tb2vac.cpp`, `core/tb2vacutils.cpp` and `core/tb2binconstr.hpp`.

1. **Tuple costs are never written.** A binary cost is
   `costs[a,b] − δx[a] − δy[b]` (`BinaryConstraint::getCost`). `VACproject` and
   `VACextend` add to one `δ` entry, so applying a step costs O(1) per row.
   vac-lp stores each tuple indicator's reduced cost and rewrites every one the
   direction touches.

2. **The direction is one integer per value.** Pass 2 (`enforcePass2`) walks
   back from the wiped-out variable through one killer per removed value and
   keeps a counter `k` per value. That counter is the multiplier of the value's
   marginalization row. The walk reads the `d` costs of that row once and never
   forms a coefficient on a tuple. vac-lp's resolution writes `d` tuple
   coefficients per row added (`ReasonRows::add_row`), each with a checked
   addition, a source and a dirty-list entry, and then gathers them again
   (`DirectionVars::gather`).

3. **The step falls out of the same walk.** λ is the running minimum of
   `cost / k`, in integer arithmetic, updated while pass 2 reads the costs.
   There is no breakpoint list, no precheck and no search for a representable
   step. vac-lp makes three more passes over the direction's columns
   (breakpoints, precheck, write).

4. **The threshold is a comparison, not state.** `getVACCost` returns 0 for a
   cost below the threshold. Nothing is rebuilt when θ changes and nothing is
   updated after a step. Variables are queued per level from buckets by cost
   magnitude (`getNCBucket`). vac-lp keeps the seeds as trail literals,
   re-evaluates every column at each θ level and every touched column after
   each step.

5. **Propagation reads less per test.** `revise` iterates over the live values
   of the other variable only, reads a contiguous `d×d` array, and a removal is
   a timestamp. `TableGroups::live` goes entry → tuple indicator → trail byte →
   other row → value indicator, for every tuple of the row whether its other
   value is live or not.

6. **A stronger pass before VAC.** On 1UBI, toulbar2's EDAC reaches 371615
   before VAC starts. vac-lp's DAC and F∅IC give 367567, and 216 VAC iterations
   (about 2.5 s of the 7.2 s) go to reaching 371615. EDAC is specific to cost
   function networks and is not proposed here.

What toulbar2 gives up for this: its VAC covers binary cost functions only, its
step is the first breakpoint (the optimum on these instances; `NOTEBOOK.md`,
"Stopping at the first breakpoint"), and integer division loses precision,
which is why it needs `-C 1e6` for the stronger bounds.

## Proposals

Ordered by estimated value. B is done; A is now the largest share on CELAR
(conflict analysis, 23% of the run on graph13 after B).

### A. Member rows in factored form during conflict analysis

Answers differences 2 and 3.

A tuple indicator occurs only in the marginalization rows of its cost function
(the declaration guarantees it), so its coefficient in a direction is the sum
of the multipliers of those rows. `add_row` on a member row would record the
row's multiplier and the value indicator's coefficient only, O(1) instead of
O(d). `reason.coeff(y)` for a tuple indicator becomes a sum of `arity`
multipliers. Tuple coefficients are expanded once per candidate, for the rows
with a non-zero multiplier, directly into the gathered list. The resolution is
the same sequence of rows with the same weights.

The first positive breakpoint can be taken during that expansion, since on
weighted CSP input the step is always there. The exact arithmetic and the fit
check stay.

- Cost it removes: `add_row`, `Dyadic::checked_add`,
  `Direction::set_coeff_with_source` and `Direction::reset` are 11–17% self on
  scen07 and 1UBI, and `gather` another 4–5%. Perhaps half is recoverable.
- Risk: rows that are not member rows still write dense coefficients, and a
  tuple indicator may also occur in a learned or nested-support row. The dense
  and factored parts have to be summed wherever a coefficient is read.
- Trajectory: should be unchanged. Check step for step with `--verb`.

### B. Bitset supports for binary tables — done

Implemented on 10 November 2026 (`TableOptions::bitsets`, ablation
`--no-table-bitsets`; ALGORITHM.md §7.5, "Bitset supports"). Same bounds and
the same step-by-step trajectory; 2.0× faster to toulbar2's `-C 1` bound on
graph13 and scen07, 1.5× on the whole 1UBI run. Measurements in
`NOTEBOOK.md`, "Bitset supports for binary tables". What follows is the state
the change adds and what it needs inside a search.

**State and its restoration.**

- *Row bitsets* are base state: a bit per value of the other position's
  domain, set when the tuple exists and no seed or root fixing removes it.
  `rebuild_base` and `patch_base` maintain them with the supports; a pass never
  writes them.
- *Domain masks* are pass state: one per class of value indicators that share a
  position (the values of one variable), shared by every group over it, a bit
  per value whose indicator is not 0. A mask carries a pass stamp: it is built
  from the trail the first time a pass reads it, and `notify` clears a bit on
  every fixing of a value indicator to 0, the running group's own included.
  Every pass and root closure advances the epoch, so undoing a pass costs
  nothing.
- *Blocked overlays* are pass state: per group position, the values whose
  member row is blocked, which count as live. They are read once per pass from
  the list of blocked constraints `ReducedCosts` keeps (usually empty). The
  blocked flags change only between passes.

Explanations read trail positions against the cutoff, not masks, and guided
replay is forward propagation at the start of a pass, so neither needs masks
for an earlier trail position.

### Considerations for use inside branch and bound

When vac-lp bounds the nodes of a branch-and-bound search (depth-first,
best-first, or a hybrid as in toulbar2), the propagated assignment of a node
plays the part of the root. There are then two levels of undo.

- **Within a node.** Each pass is undone to the node's root, and the domain
  masks and overlays are rebuilt from the trail and the blocked flags on first
  use in the next pass. Nothing changes.
- **Between nodes.** The masks and overlays need nothing either: a node change
  is followed by a pass, which advances the epoch. The base (row bitsets,
  supports, the lists of rows without support, of tuples seeded to 1 and of
  values seeded to 0) is a function of the node's root closure and its seeds.
  Going down only adds root fixings, which `patch_base` handles. Going up
  removes them, which nothing handles today: `rebuild_base` assumes the root
  closure only grows, and rebuilding at every node costs O(tuples).
  - *Depth-first*: an undo log for the base, tagged with the search depth,
    restored on backtrack (toulbar2's backtrackable store). A cleared bit is
    restored by setting it, a list by truncating it to its length on entry.
    Supports need no log: a support at a child is still one at its parent,
    where fewer tuples are removed.
  - *Best-first*: a jump to a distant node undoes to the common ancestor with
    the log, then re-applies the target's decisions downward, as toulbar2's
    hybrid best-first search does. A full rebuild per jump is affordable only
    if jumps are much rarer than expansions.
- **Dual state decides the base.** The seeds are a function of the reduced
  costs. If a node restores its duals through the same undo log, the base
  follows the log. If it restores them from a snapshot or warm-starts them
  from elsewhere, the seeds change wholesale and the base has to be patched
  from the difference in seeds, or rebuilt. The blocked-constraint list is
  reset with the flags.
- **Backtracking above a node's root but before the end of a pass** (none in
  the present solver) would need either an undo hook for families that sets
  the bit of each value indicator unfixed from 0 in a mask with a current
  stamp, or invalidation of the domains whose value indicators were undone
  (rebuilt from the trail, O(d) each).
- Explanations and the trail-read liveness of the paths without masks are
  unaffected at either level.

### C. Columns bucketed by reduced-cost magnitude

Answers difference 4 without removing seeds from the trail.

Bucket columns by the exponent of max(rc0, rc1), updated in the path that
already re-evaluates the seeds of touched columns. Lowering θ then visits only
the buckets between the new and the old threshold, for `next_theta`, the seed
rebuild and the table base.

- Cost it removes: up to the 30% on 1UBI (372 θ levels, three passes over
  2 M columns each). Nothing on CELAR, which has 28–42 levels.
- Watched literals for clausal rows do not shrink this. Of the 19% in
  `rebuild_virtual_base`, 12 points are the threshold test of every column, 6
  the table base and 1 the row-counter updates of the seeds; only the last is
  work a watched row would not do.
- A restart re-enters the θ schedule from the top, so most of 1UBI's levels
  come from its 8 restarts. Check first whether the restart can reuse the
  seeds of the level it returns to.

### D. Tuple reduced costs computed from row multipliers

Answers difference 1. Invasive, and listed for completeness.

`ReducedCosts` would return a tuple indicator's reduced cost as its objective
coefficient minus the multipliers of its rows, and applying a step would write
the multipliers only. It remains the single source of truth and the variables
still exist. Every read gains `arity` loads, and the breakpoint pass still
reads each tuple, so the saving is the write pass (`write_prechecked`, 2%) and
part of the seed update. Not worth it before A–C are measured.

### Row propagation is a separate track

Watched literals for clausal rows and the newer pseudo-Boolean propagation
schemes (`PERF_FINDINGS.md` §8) do not change A–D or their order. On the three
instances above, the linear rows left after the tables are taken out are the
exactly-one row of each variable (13–458 rows), and their propagation is
under 2% of the time. The counts §8 asked for are in `NOTEBOOK.md`, "Row loads
and forcing scans by row kind": the gain is on MaxSAT and PB input, where row
propagation and its undo are about 60% of solve time.

## What stays

- One pass per step over the tuple indicators of the direction's rows, to find
  the step. toulbar2 pays the same reads in pass 2.
- Exact dyadic arithmetic and the fit check on every update.
- The per-step update of the seeds of touched columns.

Estimate with A–C: 1.2–1.5× of toulbar2 on CELAR and 2–3× on protein design.

## Tuple indicators on the trail

The default does not write tuple indicators to 0 above the root. Their
liveness is read from the value indicators (`TableOptions::binary`,
`::derived`). Writing every one (`--no-binary-tables`) is about 4× slower to
toulbar2's bound:

| | default | `--no-binary-tables` |
|---|---:|---:|
| graph13 to 9176 | 4.85 s | 21.5 s |
| scen07 to 28499 | 5.3 s | 18.0 s |

If a later application reads tuple indicators from the trail, the affordable
form is the one `NOTEBOOK.md` left open ("Materializing derived zeros"): write
the zeros only for the tuples another constraint watches, through the group
watches. Proposals A–C are compatible with that.

## Reproducing

```bash
RUSTFLAGS="-C force-frame-pointers=yes -g" \
    cargo build --release -p vac-lp --bin vac-lp --target-dir target/perf-fp
target/perf-fp/release/vac-lp --version        # dyadic backend

I=evalgm/CFN/CELAR/graph13_r.wcsp.xz
( ulimit -v 10000000
  taskset -c 0 toulbar2 $I -A -bt=0 -e=0 -dee=0
  taskset -c 0 toulbar2 $I -A -bt=0 -e=0 -dee=0 -C=1000000
  taskset -c 0 perf record -F 499 --call-graph fp -o graph13.perf \
      target/perf-fp/release/vac-lp --time-limit 60 --verb $I > graph13.vac )
perf report -i graph13.perf --children --stdio -g none --percent-limit 4
```

Instances: `evalgm/CFN/CELAR/{graph13_r,scen07_r}.wcsp.xz`,
`evalgm/CFN/ProteinDesign/1UBI.13p.19aa.usingEref_self_digit2.wcsp.xz`,
`evalgm/CVPR/GeomSurf-7/gm100.wcsp`, `evalgm/MRF/Linkage/pedigree44.wcsp.xz`,
`evalgm/CFN/Pedigree/moissac2.wcsp.xz`.
