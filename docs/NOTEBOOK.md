# VAC-LP Engineering Notebook

This document records completed investigations, measurements, rejected
experiments, and the reasoning behind implementation choices. It is not the
current algorithm specification: see `ALGORITHM.md` for implemented behavior.
Measurements are local and should be treated as directional. `PERF_FINDINGS.md`
contains only ideas that have not yet been explored.

## Performance investigations

The default backend is dyadic. The exact `Ratio<i64>` backend remains the
oracle and is selected with `--no-default-features`.

### Observed performance regimes

There is no single representative workload. Long regression instances have
shown several different limiting regimes:

| workload shape | dominant cost | consequence |
|---|---|---|
| many variables, repeated elementary projections | rebuilding and re-propagating the closure | reduce repeated work across projection steps |
| many constraints, unit coefficients | gathering live row entries and knapsack propagation | shrink the working matrix; ordering changes are not useful |
| large compressed input | parsing, allocation, hashing, and decompression | solver-only changes have a limited wall-clock ceiling |
| upper-bound solving | reduced-cost fixing and projection arithmetic, followed by propagation volume | keep predicates native and reduce dense scans |

On the dyadic backend, wide integer division and gcd normalization ceased to be
the general bottleneck they had been on the rational backend. Before the
permanent working-matrix fold, propagation machinery accounted for roughly 70%
of the projection-heavy profile. The clause-heavy profile was dominated by row
gathering and knapsack work, while parsing accounted for about one quarter of
the parse-heavy workload. These proportions explain the optimizations below;
they are not current line-level percentages.

### Improvements retained

#### Incremental constraint slack

Constraint feasibility and the forcing-scan gate use incrementally maintained
integer slack instead of repeatedly recomputing row sums with rational
arithmetic. The forcing gate must use the largest absolute coefficient: both
positive- and negative-coefficient forcings satisfy
`|a_j| > lhs_max - residual`.

This was a large win on sparse-fixing instances and a small regression on a
dense-fixing instance. Maintaining slack and restoring its snapshots can cost
more than the rescans it replaces when almost every constraint is touched. The
net corpus result justified keeping it; the tradeoff is intrinsic, not an
obvious implementation defect.

#### Selective incremental slack rollback (2026-07-17)

Ordinary projection restarts previously restored the working constraint slack
from the virtual-seed snapshot by copying the complete `residual`, `lhs_max`,
and `lhs_min` arrays. A direct prototype instead reversed every propagated
literal with `ConstraintSlack::on_unfix` before patching changed virtual
assignments. The first implementation traversed the suffix twice and was about
1.3% slower on `problem` (6.343 versus 6.425 seconds in six-run grouped
measurements).

Popping each suffix literal and reversing its slack contribution in one pass
changed the result. Six adjacent pairs on CPU 2, alternating binary order,
averaged 6.68 seconds for dense restoration and 6.47 seconds for rollback on
`problem`, a 3.2% improvement; rollback won five pairs. Bounds and deterministic
ticks were unchanged.

Unconditional rollback was not suitable for large propagated suffixes. A
one-pair screen measured `judgment-aggregation` at 12.51/13.11 seconds
(dense/rollback). A dirty-row prototype was worse: generation-stamp marking in
the propagation hot path produced 6.245/7.193 seconds on `problem`, so it was
discarded.

The retained implementation selects rollback only when the propagated suffix
has at most `MAX_INCREMENTAL_SLACK_ROLLBACK_LITERALS` entries; larger suffixes
keep the dense snapshot copy. The named cutoff is `2^16`, between the observed
average suffix sizes of about 14k on `problem` and 740k on
`judgment-aggregation`. A selective one-pair screen measured 5.95/5.77 seconds
on `problem` and 12.58/12.55 seconds on `judgment-aggregation` (baseline versus
selective). `af-synthesis` was slightly slower in one noisy pair (3.14/3.22
seconds), so the result should be rechecked if its workload becomes a primary
target. All four default regression bounds remained exact.

#### Incremental virtual-assignment slack base

Only variables changed by an elementary projection can change virtual status.
The solver therefore patches a persistent virtual-assignment slack snapshot
from the direction's dirty variables instead of recomputing it from all
variables. This improved the projection-heavy instance by about 1.19x and the
parse-heavy instance by about 1.10x, while remaining neutral on the
many-constraint instance.

The working trail is not yet persistent: every inner iteration still truncates
the trail to the root closure, scans the dense `seed_value` array, and pushes
all virtual assignments again. One measurement found about 137,000 virtual
assignments on a 158,000-variable instance, while only about 447 assignments
changed virtual status after an average projection. This result motivated the
order-exact persistent-trail experiment recorded below.

#### Current virtual-trail rebuild measurement (2026-07-13)

The measurement was repeated on the folded default-backend binary after the
chronological conflict-analysis changes. Temporary aggregate counters measured
`VacStats` / `SolveStats` for dense seed scans, virtual pushes, root truncation,
propagated suffix entries, dirty variables, and virtual-set additions/removals/
flips. The four regression workloads produced:

| instance | seed entries scanned | virtual pushes | propagated suffix | dirty vars | virtual changes |
|---|---:|---:|---:|---:|---:|
| `very-long-running` | 805,448 | 525,565 | 104,320 | 56,640 | 6,873 |
| `af-synthesis` | 1,378,630 | 10,681 | 378,722 | 252 | 98 |
| `judgment-aggregation` | 138,800,508 | 371,340 | 39,895,768 | 815 | 501 |
| `problem` | 100,194,120 | 87,077,471 | 8,705,726 | 1,782,994 | 217,656 |

The projection-heavy `problem` run therefore still rebuilds about 400 virtual
trail entries per actual status change. There were no value flips: all changes
were insertions or removals, so an order-exact contiguous representation must
also account for position movement after a change. An upper-bound run of the
same instance (`--upper-bound 140888`) pushed 7,329,148 virtual entries for
121,797 changes, while frequent root-closure growth also rebuilt the working
trail through `reset_from`.

The large work ratio does not translate into an equally large time ceiling.
With `apply_virtual_seeds` temporarily kept out of line for attribution, it was
about 2.85% self time on `problem` and 0.54% on the parse-heavy
`judgment-aggregation` run. `prepare_pass` was about 0.6--0.75%, only part of
which is trail truncation. Slack snapshot restoration remains necessary with a
persistent trail and appeared separately as `memmove`, so it is not part of the
available saving.

The same frame-pointer profile put the propagation debug-string gate and
forcing-set hashing at a comparable or larger combined share on `problem`.
Consequently, the low-risk propagation-overhead experiment now precedes the
persistent-trail prototype. Persistent virtual assignments remain plausible,
but their measured ceiling is only a few percent on the workload where they
look best and much smaller on the parse-heavy workload.

#### MIPLIB virtual-trail follow-up (2026-07-13)

The same temporary counters were run on every entry in the 95-instance MIPLIB
probe whose recorded solve time was at least 0.2 seconds. This selected 31
instances; current aggregate solve time was 41.35 seconds. Only 13 instances
performed a successful projection-to-seed update, and those accounted for 8.50
seconds of the total. The other 18 spent 32.85 seconds without ever patching the
virtual base after a projection, so a persistent virtual segment cannot help
their dominant work.

Every one of the 13 projection-active instances changed the virtual set after
every valid update. As in the regression workloads, all changes were additions
or removals and none were value flips. The set changes were sparse relative to
the rebuilt segment, but there were no unchanged iterations that could reuse a
contiguous segment without handling position movement.

Representative results:

| instance | solve time | virtual applications | virtual pushes | propagated suffix | updates | changes |
|---|---:|---:|---:|---:|---:|---:|
| `a2864-99blp` | 13.60 s | 1 | 13,824 | 0 | 0 | 0 |
| `scpn2` | 5.88 s | 8 | 6,042,087 | 83 | 0 | 0 |
| `netdiversion` | 3.28 s | 276 | 9,018,262 | 9,300,595 | 260 | 13,971 |
| `scpm1` | 3.22 s | 8 | 3,014,057 | 111 | 0 | 0 |
| `pb-fit2d` | 1.75 s | 22 | 1,224,136 | 83 | 0 | 0 |
| `nw04` | 0.77 s | 47 | 3,860,395 | 588 | 26 | 191 |

An out-of-line attribution profile put `apply_virtual_seeds` at about 0.9% on
the performance-core samples for `netdiversion` (1.7% on the small
efficiency-core section), with `prepare_pass` at 0.3%. The debug-string gate was
about 1.9%, while propagation-path hashing contributed roughly another 3%.
On `nw04`, the virtual phase was about 0.8%. These samples again favor removing
the small propagation overheads before redesigning the trail.

The slow non-projection cases expose a different regime. `scpn2` was dominated
by sorting, MPS parsing, CSC construction, allocation, and knapsack work;
`a2864-99blp` was dominated by allocation/freeing, parsing, and matrix
construction. For end-to-end MIPLIB performance, parser/model-construction work
has a higher corpus ceiling than persistent virtual assignments.

#### Order-exact persistent virtual trail (2026-07-13)

An order-exact prototype kept the contiguous `[root | virtual assignments]`
trail prefix across projection iterations and truncated only the propagated
suffix. It maintained the virtual literals in variable order, merged changes
from the direction's dirty variables through reusable buffers, preserved equal
prefixes and suffixes, and refreshed trail positions only from the first
changed entry onward. Consequently, conflict-analysis order and propagation
reason cutoffs retained exactly the existing semantics.

The prototype passed the dyadic workspace tests and produced the identical
bound and deterministic tick count on `problem`. A pinned-core Hyperfine run
with eight executions per binary measured 7.104 s for the baseline and 7.147 s
for the prototype. Because that block-ordered run is vulnerable to thermal
drift, six additional pairs alternated binary order: their arithmetic means
were 7.362 s and 7.327 s respectively. The opposite signs and roughly 0.5%
magnitudes make the result neutral, not evidence of a useful improvement.

The sparse set changes do not imply sparse maintenance for an order-exact
contiguous trail. Merging the ordered seed list reads much of the virtual
segment, and any insertion or removal shifts the positions of later literals;
the dense position index must then be refreshed over that suffix. This replaces
the old truncate/scan/push passes with different linear passes instead of
removing them. Given the earlier 2.85% attribution ceiling, the extra state and
complexity are not justified, so the prototype was reverted.

That conclusion applies to a contiguous representation that preserves the
relative order of all virtual literals. Dropping that unnecessary constraint
admits the sparse representation investigated next.

#### Sparse unordered persistent virtual trail (2026-07-13)

A second prototype retained the contiguous `[root | virtual assignments]`
segment but did not preserve the relative order of virtual assignments across
updates. Removal swaps the last virtual literal into the removed literal's
position and repairs that one position entry; insertion appends; a value change
edits one encoded literal in place. Propagated assignments are still always
above the virtual segment. Complete variable scans and ordered rebuilds now
occur only when theta or the root closure changes, while ordinary projection
updates cost O(number of changed virtual assignments).

Changing virtual order can change conflict-analysis selection and therefore the
solver trajectory. That is permitted: correctness depends on the root wall and
on propagated assignments following all their antecedents, not on virtual
literals being in variable order. Both scalar-backend test suites passed. On
all four regression workloads, the prototype happened to retain identical
bounds, ticks, iteration counts, and conflict diagnostics, but this identity is
not an invariant of the representation.

Twelve pinned-core pairs on `problem` alternated binary order. Arithmetic mean
wall times were 7.194 s for the baseline and 6.958 s for the sparse persistent
trail; the geometric mean of paired speedups was 1.034x, and the new version won
9 of 12 pairs. Thermal drift remained visible, so the exact magnitude is
directional, but the result is consistent with removing the previously
attributed virtual-trail rebuild work. The implementation was retained.

#### Conflict-analysis scan and candidate measurement (2026-07-13)

Maintaining the variables with nonzero direction coefficients in trail order
was rejected without a prototype. The existing reverse scan is a contiguous
read plus a coefficient-zero test. A priority queue or another ordered index
would add updates whenever resolution changes the direction, introduce
indirection, and lose the cache behavior of the trail scan. This is the same
tradeoff that favors linear trail scans in CDCL conflict analysis.

Temporary aggregate instrumentation measured a duplicate contiguous scan,
exact candidate scoring, and copying explaining rows into reusable scratch.
The instrumentation was removed after measurement. Default-backend results
were:

| instance | trail entries | scan time | candidates | candidate time | copied row entries | copy time |
|---|---:|---:|---:|---:|---:|---:|
| `problem` | 91,161,428 | 148.2 ms | 1,192 | 311.7 ms | 2,234,111 | 10.8 ms |
| `very-long-running` | 485,939 | 0.35 ms | 192 | 6.75 ms | 73,278 | 0.11 ms |
| `af-synthesis` | 238,221 | 0.73 ms | 66 | 0.52 ms | 1,346 | 0.18 ms |
| `judgment-aggregation` | 36,531,941 | 149.6 ms | 118 | 0.88 ms | 1,895 | 0.20 ms |

The two long scans process entries at only a few nanoseconds each and have a
roughly 2% whole-run ceiling. An ordered auxiliary structure would need to
recover that entire ceiling merely to pay no maintenance cost, which is not
credible. Copying explaining rows has at most about a 0.2% ceiling on the
projection-heavy case; splitting borrows to iterate CSR directly is also not
worth the complexity.

Candidate scoring is the material result. It calls the complete step-size
computation for both the initial conflict direction and the direction after
chronological resolution. On `problem` this consumed 312 ms on the default
backend. The Rational backend performed 1,296 candidate evaluations in 454 ms;
its corresponding sampling profile put projection prechecks at 4.35% self time
and step-size computation at 1.64%. The default-backend profile put those at
2.02% and 0.96%, with conflict analysis itself at 4.10%.

This gave a plausible 4--6% ceiling for replacing exact candidate scoring with
a cheap proxy and computing the exact step only for the selected candidate. The
following experiment tested that design.

#### Floating-point conflict-candidate proxy (2026-07-13)

Candidate selection now approximates the structural breakpoint sweep in
floating point. It computes the effective right-hand side, inequality hard cap,
initial slope, and ordered breakpoints in a reusable `Vec<(f64, f64)>`, then
scores the candidate by approximate bound gain. It constructs no exact ratios
and performs no projection precheck. The selected direction still goes through
the ordinary exact step-size computation before any dual state changes, so the
proxy cannot make an infeasible projection applicable.

The proxy is allowed to choose a different improving direction. On the four
regression workloads it happened to select exactly the same directions on both
scalar backends: bounds, ticks, iteration counts, and conflict diagnostics were
unchanged. Both backend test and lint configurations pass. A focused unit test
covers the proxy's structural-gain ordering.

Twelve default-backend `problem` pairs used one binary with a temporary runtime
switch between exact and proxy scoring, pinned to the same performance core and
alternating execution order. Exact scoring averaged 6.953 s and proxy scoring
averaged 6.720 s. The geometric mean paired speedup was 1.035x, and the proxy won
11 of 12 pairs. This recovers most of the measured candidate-scoring ceiling;
the proxy implementation was retained and the temporary comparison path was
removed.

Review identified one applicability edge case: the highest proxy-scored
direction can fail the exact precheck even when the runner-up remains
applicable. Conflict analysis produces at most two candidates, so it now keeps
the runner-up in a second reusable `Direction`. The selected direction and its
root-unit-weakened form are validated first; if both are discarded, the caller
retries exact validation with the runner-up before blocking the threshold
level. This preserves the proxy's common-case cost and restores the previous
guarantee that an applicable candidate is not hidden by an inapplicable winner.

Pre-fix and post-fix release binaries were compared on both scalar backends over
30 fixtures, all four compressed regression instances, and all 95 MIPLIB files
listed in `instances/miplib-2017-interesting.csv`. All 129 inputs per backend
matched in every deterministic JSON field: bound, stop reason, ticks, iteration
counts, and diagnostics. Only wall-clock time was excluded from comparison.

#### Remove propagation bookkeeping overhead

`PropagationBuffers::forcing_seen` was replaced by generation-stamped arrays
indexed by `VarId`. The arrays retain both the inferred value and whether the
inference came from reduced-cost reasoning, so deduplication, conflict
detection, and discovery order are unchanged. Storage grows only when an
inference is first recorded; no-forcing MIPLIB instances therefore do not pay
for a dense table. Clearing the logical set is a generation increment, with a
full stamp reset only on counter wraparound.

The propagation debug-output state is now captured when the reusable buffers
are constructed. With debugging disabled, propagation skips the constraint
renderer entirely instead of clearing its string and loading the global flag
for every row. Actual propagation messages use the same cached state.

Both scalar-backend test suites and clippy configurations pass, with unchanged
bounds and deterministic ticks on the sampled MIPLIB cases. A post-change
`netdiversion` profile contains neither the propagation forcing-map hash work
nor the debug-string gate; remaining hash samples are in parsing and unrelated
tables.

A subsequent controlled comparison built the unmodified `HEAD` and the changed
worktree as separate release binaries. Hyperfine 1.20 ran both on CPU 2, one
hardware thread of a 4.8 GHz P-core (CPU 3 is its sibling); all solver children
inherited that affinity. After one cache-warming execution, each instance used
ten one-run pairs, reversing `before, after` to `after, before` on alternate
pairs to counter laptop thermal drift. Bounds and ticks were identical. Times
below are arithmetic means of the ten wall-time observations; speedup is the
geometric mean of the ten paired before/after ratios, with an approximate 95%
paired interval:

| MIPLIB instance | before | after | paired speedup | after wins |
|---|---:|---:|---:|---:|
| `netdiversion` | 3.824 s | 3.660 s | 1.0447x [1.0287, 1.0609] | 9/10 |
| `nw04` | 1.114 s | 1.112 s | 1.0027x [0.9870, 1.0186] | 7/10 |
| `t1717` | 0.694 s | 0.688 s | 1.0093x [0.9934, 1.0254] | 9/10 |

Thermal drift was substantial (`netdiversion` observations moved from roughly
3.4 s toward 3.9 s), validating the paired alternating protocol. The change
delivers a clear roughly 4.5% win on `netdiversion`; the shorter `nw04` and
`t1717` results are consistent with anything from a small regression to a
small improvement and should be treated as neutral.

The same pinned, alternating protocol was then applied to every compressed LP
in `instances/regression`. Ten pairs were used for `af-synthesis`, six for each
long case (`judgment-aggregation` and `problem`), and twenty for the short
`very-long-running` case. Sustained throttling was especially visible on
`judgment-aggregation`: its initial warm execution took 6.9 s, while paired
observations averaged roughly 17 s. Alternation again prevents that drift from
systematically favoring one binary.

| regression instance | pairs | before | after | paired speedup | after wins |
|---|---:|---:|---:|---:|---:|
| `af-synthesis-stb-50-200-5` | 10 | 3.194 s | 3.122 s | 1.0230x [1.0032, 1.0432] | 8/10 |
| `judgment-aggregation-kemeny-00043` | 6 | 17.739 s | 17.154 s | 1.0342x [1.0054, 1.0638] | 5/6 |
| `problem` | 6 | 7.155 s | 6.938 s | 1.0313x [1.0192, 1.0436] | 6/6 |
| `very-long-running` | 20 | 86.56 ms | 84.66 ms | 1.0226x [1.0082, 1.0373] | 19/20 |

The mean wall-time reductions are 2.3%, 3.3%, 3.0%, and 2.2%, respectively;
mean user CPU time moves in the same direction on all four. The intervals are
approximate paired t-intervals and do not model thermal autocorrelation, but
the consistent pair outcomes support a real small corpus-wide improvement
rather than a clock-placement artifact.

#### Skip degenerate knapsack rows

A row has no unfixed variables exactly when its maintained `lhs_min` and
`lhs_max` are both zero. Reusing that state to skip the knapsack phase improved
the measured corpus by roughly 4--5%.

An explicit unfixed-variable counter was worse: maintaining it on every fixing
cost more than walking already-fixed row entries. Reusing an existing invariant
was cheaper than adding hot-path bookkeeping.

#### Permanent working-matrix fold

Assignments below the conflict-analysis wall are permanent. The solver
geometrically folds them out of a separate working matrix and CSC while
retaining the original model for conflict analysis, dual verification, and
proof logging. The folded matrix also drives the per-iteration constraint
enqueue scan, with a bitmap preserving partially folded rows.

The fold improved the upper-bound projection-heavy workload by about 1.20x and
was neutral on the no-upper-bound many-constraint workload. Folding only the
knapsack gather was slower; the important win was avoiding repeated walks over
folded entries during queue seeding and propagation. Constraint identifiers
stay stable, with fully folded rows represented as empty rows.

#### Propagation queue: cursor vector replaces the ring buffer (2026-07-24)

`PropQueue` previously stored pending constraint ids in a `VecDeque`. The
projection-heavy `problem.lp.xz` DWARF profile attributed a small but real slice
of `vac_with_stats` to the ring-buffer index arithmetic (roughly 2--3% across
overlapping call paths: wrapping, `pop_front`, `push_back`). The queue never
inserts at the front, so the deque was replaced with a reusable `Vec` consumed
by a monotonically advancing head cursor: enqueue appends, dequeue reads at the
cursor and advances it, and `clear` resets the surviving suffix before
truncating the vector and cursor to zero. The stale-occurrence and cancellation
semantics are unchanged, so propagation order — and therefore the whole solver
trajectory — is identical.

The clear-fill-drain cycle bounds each projection iteration, and `Vec::clear`
retains capacity, so allocation reuse is preserved; the vector grows only within
a single iteration. `clear` only needs to reset entries at or beyond the cursor,
because dequeue already reset the flags and stale counts of everything it passed
— exactly the suffix the old `pop_front` drain loop processed.

On `problem.lp` the change is bit-identical (same bound `591675/4`, same
`ticks = 1370662133`, same iteration and diagnostic counts; only wall time
differs). Twelve pinned-core Hyperfine runs measured 6.899 s baseline versus
6.576 s (1.05x, near-disjoint ranges) in block order; eight alternating pinned
pairs — the drift-controlled protocol — measured cursor faster in 7 of 8 pairs
with a geometric-mean speedup of 1.022x, the single loss being a warm-up cache
artifact in the first measured pair. The magnitude lands in the profile's
predicted 2--3% ceiling.

The other regression instances confirm the expected shape and are all
trajectory-identical. The propagation-heavy `judgment-aggregation-kemeny-00043`
(11.8M replay calls) improved by about 1.9% (geometric mean 1.019x over six
alternating pairs). The knapsack-dominated `af-synthesis-stb-50-200-5` was
neutral (0.999x over ten pairs, within noise), as expected where knapsack
arithmetic rather than the queue is the critical path. `very-long-running` runs
in 0.03 s, below the timing floor. No instance regressed. Retained.

#### Conflict candidates: one runner-up snapshot replaces two copies (2026-07-24)

Conflict analysis produces at most two candidates: the pre-resolution direction
and the post-resolution resolvent. Selection used two spare `Direction` buffers
(`best_dir`, `fallback_dir`) and copied candidates between them with
`copy_from_active` — up to three active-support copies when the second candidate
won (promote first to best, demote it to fallback, promote second to best), two
when the first won. The `problem.lp.xz` profile attributed roughly 1.0% self
time to `copy_from_active` and part of another 0.6% to `reset`.

The pre-resolution candidate must be preserved across the resolution loop (which
mutates the working direction into the second candidate), so one snapshot is
unavoidable. Everything else is now swaps: the winner is left in the working
direction and the runner-up in the single `snapshot` buffer, so no candidate is
copied a second time. `fallback_dir` and `best_dir` collapse into one buffer.

This is not bit-identical. The selected direction previously always came from
`copy_from_active`, which strips dirty-list entries whose coefficient resolution
drove back to zero; leaving the resolvent in place keeps those stale entries, so
`cancel_direction_domain_waste` — which charges and iterates over
`dir.dirty_slacks()` — does a little more work. The effect is tiny and additive:
`problem` moved by +1690 ticks on 1.37e9, `judgment` by +9, with `af` and
`very-long-running` unchanged. Every bound is identical and still dual-certified
(regression VAC-consistent), and iteration and resolution counts are unchanged;
only the tick total shifts, to match the extra sweep iteration. No fixture pins
the old totals.

Eight alternating pinned pairs on `problem` measured 6.881 s baseline versus
6.791 s (geometric mean 1.012x, 6 of 8 pairs). The conflict-light `judgment`
(728 resolutions, versus 63881 on `problem`) and the knapsack-dominated `af`
were neutral (0.999x and 1.003x). The win tracks conflict-analysis volume, as
expected. Retained: a small win where conflict analysis is hot, neutral
elsewhere, and one fewer direction buffer.

#### EPT breakpoint sort: i128 cross-product replaces Ratio compare (2026-07-24)

The step-size sweep in `compute_step_size` orders its breakpoints by the step
ratio `k = numer/denom`. It sorted a `Vec<(Ratio<i64>, Ratio<i64>)>` by the
ratio key with `sort_unstable_by_key`, which uses `Ratio<i64>`'s own `Ord`. That
comparison avoids overflow with a continued-fraction (Euclidean) recursion
rather than a plain cross-multiply, and on the sweep-heavy `problem.lp.xz` it was
the single largest slice of the function: a DWARF profile put
`compute_step_size_with_buffers` at 14.4% inclusive, of which the sort alone was
4.75% (versus 2.2% for the per-breakpoint `checked_div`+`gcd` and 1.3% for the
`Ratio` slope accumulation). This refutes the standing note that item 3's ceiling
on the dyadic backend is small — on an instance where the sweep dominates it is
the biggest addressable chunk.

`Ratio<i64>` is stored normalized with a strictly positive denominator, so
`a < b ⇔ a.numer·b.denom < b.numer·a.denom`, and an `i64 × i64` product always
fits in `i128`. The sort now uses `sort_unstable_by` with that exact i128
cross-product, replacing the recursion with two multiplies and a compare. The
order is identical for distinct ratios, and equal ratios compare equal either
way — and because the sweep returns the crossing breakpoint's `k` value (shared
by any tie) and slope accumulation is commutative, the selected step is invariant
to how ties reorder. So the change is **bit-identical**: all four regression
instances match on bound, `ticks`, and iteration counts; only wall time differs.
No tick fixture changes (the sort tick charge is by breakpoint count, unchanged).

Eight alternating pinned pairs on `problem` (discarding two thermal-ramp warm-up
pairs) measured ~6.66 s baseline versus ~6.51 s, item3 faster in 5 of 6 steady
pairs (~2.2%). `af` (knapsack-heavy) and `judgment` (propagation-heavy) were
neutral — their sweeps are neither frequent nor wide, so the sort is not on their
critical path. The win is confined to instances where the breakpoint sweep
dominates, and it is free of trajectory risk. Retained.

**Deferred (measured, not taken):** the remaining rational residue is the
per-breakpoint division (`k = rc/c_j`, 2.2%) and the `Ratio` slope accumulation
(1.3%). Deferring the division to only the *selected* breakpoint would drop the
`gcd`s, but it changes discard behaviour: today an unrepresentable ratio for
*any* breakpoint discards the whole direction, whereas a deferred division only
tests the winner — a non-bit-identical divergence. Moving the slope to native
`ActiveScalar` similarly narrows overflow headroom on the dyadic backend
(i64-base sums versus the current i128 fallback), another possible divergence.
Both are problem-only ~1--2% with real bit-identity/soundness surface on a
correctness-critical function, so they were left for a deliberate,
separately-validated pass rather than folded into this safe change.

#### EPT breakpoint division: reduce from dyadic parts (2026-07-24)

The per-breakpoint division (the *first* deferred item above) turned out to be
takeable **bit-identically** after all — by making each division cheaper rather
than deferring it. The sweep computes `k = rc/c_j` by lifting both operands to
`Ratio<i64>` and dividing, whose reduction runs an **i128** gcd (`__umodti3` in
the profile) because `Ratio<i64>` division cross-multiplies into i128 before
reducing. But on the dyadic backend `rc` and `c_j` have **odd** significands
(canonical form), so `rc/c_j = (base_r/base_c)·2^(e_r−e_c)` reduces with a plain
**i64** gcd of the two significands, after which the power-of-two exponent folds
onto the (still coprime) odd numerator or denominator — so `Ratio::new_raw` skips
the reduction `Ratio::new` would repeat. This is exactly the dyadic module's
existing `to_rational` trick, extended to a quotient.

Added `Scalar::checked_ratio(self, denom) -> Option<Rational>`: the `Rational`
impl is the narrow `CheckedDiv` (identical to the old `checked_ratio_div`, so the
oracle backend is untouched); the `Dyadic` impl is the i64-gcd construction. All
four breakpoint/hard-cap division sites in `compute_step_size` and the refinement
pass now use it, and the old `checked_ratio_div` helper is gone. A proptest
(`checked_ratio_matches_oracle`) pins the dyadic result to the exact wide-division
oracle: equal value whenever representable, `None` on the same conditions.

The dyadic `checked_ratio` differs from the *narrow* `Ratio` division only when a
pre-reduction i64 cross-product overflows on a large-but-reducible quotient — the
narrow path spuriously discards there, the reduce-first path succeeds. That
divergence does not arise on the corpus: all four regression instances are
**bit-identical** (same bound, ticks, iteration counts). A re-profile put
`checked_ratio` at 0.61% of `compute_step_size`, down from the old `checked_div`'s
2.23% (gcd 1.51%) — the i128 `__umodti3` under the sweep is gone. Nine alternating
pinned pairs on `problem` (one warm-up discarded) measured ~6.53 s versus ~6.41 s,
new faster in 8 of 8 steady pairs (~1.8%). `af` was neutral-to-slightly-faster
(~1%) and `judgment` neutral. Retained. The slope-accumulation residue (`Ratio`
add, ~1.3%) is still deferred: moving it to native dyadic narrows i64 overflow
headroom versus the current i128 fallback, a non-bit-identical change on a
correctness-critical path.

#### Memory profile: where peak RSS goes (2026-07-24)

A `massif` run on the standalone binary (default dyadic backend) put peak resident
memory at roughly **810 bytes per internal constraint**, scaling linearly:
`af-synthesis-stb-50-200-5` peaks at 392 MB over 482 k internal constraints,
`judgment-aggregation-kemeny-00043` at 4.7 GB over 5.78 M. No super-linear blowup —
a large per-row constant times a row count inflated by materialized bound rows. The
peak snapshot lands *during solve*, not parse; parser strings are freed by then.
Every corpus instance has all constraint coefficients in {−1, 0, +1}.

Peak attribution (from the `af` snapshot, representative):

| allocator | ~MB | note |
| --- | --- | --- |
| `Solver::from_model_with_budget` (CSR + initial buffers) | 130 | matrix build + index/dual init |
| `ConstraintSlack::new` — seven `Vec<i64>` | 81 | residual / lhs_max / lhs_min / max_abs + three `base_*` reset snapshots |
| `Direction` + `ConflictBuffers` | 46 | conflict working buffers |
| `ConstraintMatrix::fold_below_wall_into` | 29 | folded working matrix (third matrix copy) |
| `build_csc_into` (CSC transpose) | 24 | duplicates the CSR coefficients |
| raw input `String` | 22 | still alive through the solve (fixed, see below) |
| `ReducedCosts`, `PropQueue` | 14 | dual + queue state |

Roughly **73%** of the internal constraints are trivial single-variable domain rows
(`x ≥ 0`, `−x ≥ −1`): judgment materializes ~4.2 M of 5.78 M. Each carries full
`ConstraintSlack` (56 B) and `rc_slack` (16 B) state plus its matrix entries, yet is
inert for propagation (a 0/1 column can never violate `x ≥ 0` or `x ≤ 1`). The rows
exist only as the dual reservoir the conflict engine parks box-bound multipliers on
(`harvest_domain_pair` reclaims them at exit). Removing them is `PERF_FINDINGS`
item 5; the two `i64→i8/i32` narrowing and dedup-reversal ideas were rejected there
(unsound for non-unit coefficients / deliberate speed tradeoffs).

#### Memory: free the raw input text before solving (2026-07-24)

A `massif` profile of the standalone binary showed the raw file contents (the
`String` returned by `read_lp_file`) still resident during the solve — 22 MB on
`af-synthesis-stb-50-200-5`, ~115 MB on `judgment-aggregation-kemeny-00043`. The
parser borrows it and returns an owned `Model`, so the text is dead after parsing,
but it was a `main` local that lived until program exit. Dropping it right after
`parse_cli_input` cut peak RSS by 4.8% on `af` (−21.7 MB), 2.8% on `problem`, and
1.9% on judgment (−90 MB; the freed 115 MB overlaps other solve-time growth so the
net is smaller than the file). Output bit-identical on all four instances. This
was `PERF_FINDINGS` item 5b, now done; the memory profile it came from is the entry
above, and the larger box-bound-row direction remains as `PERF_FINDINGS` item 5.

#### Rejected: `in_queue` flag as `Vec<u8>` instead of `Vec<bool>` (2026-07-24)

`PropQueue::in_queue` is the dedup flag touched by `enqueue`/`dequeue`/`cancel`/
`clear`; the profile of `problem` puts those ops at roughly 8–10% combined, so the
flag load is visible. `PERF_FINDINGS` item 1 proposed comparing the flag's
representation against `Vec<u8>`, on the premise that `Vec<bool>` is bit-packed and
`u8` is a "larger" representation that might trade codegen for cache traffic.

That premise is simply wrong: Rust's `Vec<bool>` is **one byte per element** —
byte-identical layout to `Vec<u8>` — so there is no footprint difference to trade,
only a codegen difference (a `bool` load carries the 0/1 validity invariant; a `u8`
needs an explicit `!= 0`). After optimization these are equivalent. Swapping the
field to `Vec<u8>` (with `== 0` / `!= 0` / `0` / `1` in place of the bool literals)
was **bit-identical** on all four regression instances, as expected — semantics
unchanged. Benchmarks confirmed no effect: on `problem` (projection-heavy, where the
flag work is most visible) seven steady alternating pinned pairs split 4/3 with means
6.323 s vs 6.331 s (0.13%); on `af` (clause-heavy) four steady pairs meant 2.643 s
vs 2.645 s (0.08%). Both within noise. Reverted; item 1 closed. Lesson: `Vec<bool>`
in Rust is not a bitset, so "bool vs u8" is never a cache-footprint question.

#### Exact-arithmetic work

The active scalar abstraction and native dyadic arithmetic removed most
rational normalization from the default path. Important details are:

- projection precheck and application operate on `ActiveScalar`;
- `theta` is stored in the active backend;
- knapsack ratio ordering and sign tests avoid division when a dyadic quotient
  is not representable, using exact cross-products;
- dyadic step refinement uses an absolute exponent cap, preventing mantissa
  exhaustion because dyadic denominators combine by `max`, not multiplication;
- reduced-cost fixing computes `ub - delta_zero` once and compares against it,
  with an exact rational fallback when the threshold is not representable.

The exponent cap mattered more than merely replacing gcd operations. Overly
coarse steps multiplied the iteration count; maximally fine steps exhausted the
mantissa and stopped at a weak bound. A bounded exponent recovered the useful
trajectory while retaining cheaper native arithmetic.

Native reduced-cost comparisons were correct and removed conversions, but were
wall-clock neutral in isolation: the scan was dominated by visiting
already-fixed variables. The subsequent matrix fold was the structural
optimization that made the native predicate the right primitive.

#### Other retained wins

- Rational upper-bound fallback takes a coarse representable step instead of
  chasing a large-denominator upper step. This removed a denominator-growth
  feedback loop and greatly improved pruning runs.
- Conflict analysis stops at the permanent-assignment wall rather than walking
  a prefix whose reasons are all fixed facts.
- No-trace charge recording checks a process-wide active-writer count before
  accessing thread-local state. A count is required because trace tests can run
  concurrently.
- Reusable buffers replaced fresh allocations in knapsack, weakening, and
  domain-bound discovery paths.
- Entire debug-only computations are gated before building strings, cloning
  rows, or sorting.

### Experiments rejected without new evidence

#### Knapsack ordering

Caching sorted ratios, scanning a cached full row, using linear-time selection
for unit-weight rows, and maintaining a per-round ordering all lost on the
measured workloads. The sort was not the bottleneck. The cost was call volume
multiplied by gathering and per-term forcing work.

Scanning cached rows was especially poor after many variables became fixed: it
performed several full-row passes with an `is_fixed` check instead of gathering
the live entries once into a compact buffer. A specialized unit-weight
selection path also added more linear passes than it removed sorting work.

Do not revisit knapsack ordering unless a new profile shows sorting itself as a
substantial current cost.

#### Generic denominator-one comparison fast paths

The hot sorted values were usually genuine fractions. A denominator-one guard
almost always failed and merely added a branch. Integer propagation arithmetic
should use integers directly; a generic rational comparison wrapper is not a
substitute.

Division by `+1` or `-1` in `ratio_parts` may still help the rational oracle on
unit-coefficient instances, but dyadic division already handles it cheaply. It
is an oracle-only micro-optimization, not a default-backend priority.

#### Extra hot-path counters and indices

An explicit unfixed count, a reduced-cost-fixing heap, and incremental enqueue
construction all made theoretically dense scans more expensive in practice.
The scans already skipped most expensive work with cheap branches, whereas
maintaining the auxiliary state touched a high volume of fixings or columns.

The incremental enqueue experiment also changed constraint order. VAC is not
confluent: changing which conflict is encountered first can produce a tighter
or weaker final bound and can change the number of iterations enough to
dominate a small per-iteration saving. Preserve ascending constraint order when
bit identity is the goal.

#### Queue seeding in isolation

The original `O(nc)` loop was not uniformly expensive: the workload with the
most constraints spent little time in the surrounding solver frame. The costly
part was walking original row entries, which the permanent fold addressed.
Replacing the loop with CSC collection or sorting was not justified by its
asymptotic form alone.

### Durable performance lessons

#### Measure work, not proxies

`sum(row_len)` substantially overestimates gathering cost when most entries are
fixed: those entries cost little more than a predictable branch. Counts such as
constraints, nonzeros, or calls are useful only when paired with the number and
kind of live terms processed.

Before building a cache or incremental index, measure:

- calls per `(round, constraint)`;
- full row length and unfixed row length at each call;
- variables whose virtual status actually changes per projection;
- direction support and the rows reached through its variables;
- maintenance work performed by the proposed cache.

#### Optimize volume before arithmetic

The dominant costs were generally repeated closure construction, propagation,
and row walks. Removing a rational operation matters only after confirming that
it sits on the active backend's current hot path. Structural shrinking has
repeatedly beaten local arithmetic shortcuts.

#### Incremental state has a price

Incremental slack is valuable when it prevents enough scans, but every
`on_fix`, rollback, snapshot copy, cache invalidation, or dirty-list update must
be charged against the saved work. Dense fixing patterns can reverse the
result.

#### Preserve work order deliberately

Propagation order can change conflicts, directions, iteration counts, bounds,
and ticks. Bit identity across a refactor is useful evidence when the intended
change is operational only. When an algorithmic experiment changes order,
validate dual feasibility and lower-bound correctness, compare convergence and
wall-clock time, and consciously re-pin regression results if the change is
accepted.

#### Removing the implicit [0, 1] domain rows (2026-07-25)

The two hidden box rows per column (`x >= 0`, `-x >= -1`) were removed, together
with the post-analysis root-unit weakening that was their last remaining reader.
That was a correctness/design change — no step of the algorithm priced those rows
any more — but it is also the largest single memory and propagation win measured
so far. Bounds are bit-identical across both regression suites, both backends,
and both external OLLLP API traces, so this is a pure work reduction.

Measured on the dyadic backend, median of five **interleaved** rounds
(one run of each binary per round, so thermal drift and background load hit all
three equally — the machine had a persistent ~25% single-core load that could not
be quiesced, and blocked A-then-B runs on it gave differences of up to 2x that
interleaving showed to be drift):

| instance | pre-removal | weakening gone | box rows gone |
|---|---|---|---|
| problem | 6.42 s / 286 MB | 6.06 s (1.06x) / 271 MB (1.06x) | **2.25 s (2.85x)** / **146 MB (1.97x)** |
| judgment | 13.92 s / 4513 MB | 13.63 s (1.02x) / 4289 MB (1.05x) | **10.29 s (1.35x)** / **2572 MB (1.75x)** |
| af | 2.78 s / 418 MB | 2.81 s (0.99x) / 403 MB (1.04x) | 2.64 s (1.05x) / 383 MB (1.09x) |

Reading:

- **The weakening removal is performance-neutral** (1.06x / 1.02x / 0.99x). It
  was worth doing because the mechanism was inert, not because it was slow. Its
  small memory drop is the second dense `Direction` (nv coefficients plus nc
  slack and equality weights) that the candidate comparison kept alive.
- **The row removal is where the win is**, and it scales with how much of the
  matrix was domain rows. F0IC sweeps every row each pass and the enqueue scan
  visits every row per iteration, so deleting ~73% of the rows cuts both by
  roughly 4x — hence 2.85x on the projection-heavy instance and only 1.05x on
  `af`, whose rows are mostly real clauses.
- **The memory prediction was too optimistic.** The attribution of ~810 B per
  internal constraint predicted ~3.4 GB off judgment; the actual saving is
  1.94 GB (4.5 GB to 2.6 GB). A domain row carries one matrix entry, so it costs
  well under the average row; per-row averages overstate what removing the
  cheapest rows can return.

Hazard hit while measuring: `scripts/build_ffi_api_driver.sh` with
`CARGO_FEATURE_ARGS=--no-default-features` builds `-p vac-lp --lib` into the
**default** target directory, which silently leaves `target/release` holding a
rational-backend library. A binary taken from there afterwards is the wrong
backend, and the first run of this benchmark compared dyadic against rational
without failing — it was caught only because the reported bounds differed.
Build benchmark binaries in their own worktree or target directory, and assert
the bound before trusting a timing.

#### Fusing the reduced-cost fixing scan (2026-07-25)

With the domain rows gone, propagation on `problem.lp` got ~2.85x cheaper and the
per-step rc-fixing scan became the largest single cost of the upper-bound path.
Two passes were run per EPT step over every column: `rc_fix_scan`, then
`max_unfixed_rc` to re-tighten the section 3.4 gate bound. They read the same
`rc`, the same crisp assignment, and computed the same per-column quantity.

Merged into one pass, walking a retained list of not-yet-fixed columns instead of
`0..nv`. `Vec::retain` preserves order, so fixings are produced in the same order
a full index scan produces them. Also replaced `max(rc0(j), rc1(j))` with
`ReducedCosts::rc_magnitude` = `|rc_signed(j)|`: the two sides are never both
non-zero, so this is a sign test rather than a comparison of two scalars, and a
dyadic comparison is a `u128` exponent alignment.

Bit-identical: 16 (instance, upper bound) pairs across all four regression
instances, comparing full `--print-solution` output — every constraint dual,
every column's reduced costs, and the ordered fixed-literal list, about 20M lines
per pass — plus identical ticks and iteration counts.

Median of five interleaved rounds, dyadic, load settled below 0.6 first:

| ub on problem.lp | before | after | speedup |
|---|---|---|---|
| 148000 | 5.15 s | 4.31 s | 1.19x |
| 150000 | 6.50 s | 5.50 s | 1.18x |
| 160000 | 5.75 s | 4.80 s | 1.20x |
| 200000 | 6.42 s | 5.17 s | 1.24x |

Lessons, mostly about measurement:

- **Do not size a hot block from one `perf record` run.** A single profile put
  the rc-fixing symbols at 52% of the run. Repeated profiles of the *same binary*
  put the same symbols anywhere from 40% to 100%, and unrelated symbols swung
  from 2% to 25% between runs. Directly clocking the region instead gave a stable
  answer: **40% before, 28% after, scan time 2.50 s to 1.36 s (1.8x)**. Those
  numbers predict 1.22x overall, which is what the A/B benchmark measured.
- **Skipped work is not the same as done work.** The pre-change loop already
  skipped fixed columns with an `is_some()` test. Densifying was predicted to be
  worth 1.66x because ~40% of the 158535 columns are already fixed before the VAC
  loop starts; it was worth far less, because a skipped column costs a couple of
  cycles against roughly 37 for an evaluated one. The gain came from halving the
  number of *evaluations*, not from shortening the loop.
- The section 3.4 gate is **dead on two of the four regression instances**: on
  `problem` and `very-long-running` it fires on 100% of EPT steps at every upper
  bound tried, because it tests a single global max over all unfixed columns and
  one heavy column anywhere holds it open. On `problem` at ub=150000 that is 1641
  full scans yielding 2802 fixings; at ub=200000, 1712 scans yielding 126.

Not pursued, deliberately: a blocked or bucketed skip structure over the columns.
Measured hot-block fractions are tiny (0.49% of 512-column blocks contain a
fixable column at ub=150000, 0.02% at ub=200000), so it would work — but only
`problem.lp` runs long enough under an upper bound for it to matter (1522-1712
steps, against 11-75 for every other corpus instance). **The corpus cannot
support that design decision yet**; it needs instances that exercise a long
upper-bound run first.

Still open: the scan is ~28% of the upper-bound run, and the per-column decision
costs ~37 cycles. That cost is instance-independent — every scan on every
instance pays it — and is the robust target. See `PERF_FINDINGS.md`.

#### Profile the right CPU

On hybrid CPUs, combining performance- and efficiency-core event sections once
produced a wrong ranking. Pin benchmarks to a quiet core, inspect the samples
from the core class on which the workload ran, interleave before/after runs, and
report variance rather than relying on one timing.

#### Keep ticks correlated with work

When an optimization removes or reorders charged work, tick counts should
change to describe the new execution. Do not preserve old totals by charging
work the solver no longer performs. Conversely, new unticked collection or
maintenance can make ticks undercount CPU time and should receive a calibrated
charge if retained.

## How often the pre-resolution candidate wins (2026-07-26)

Conflict analysis carries two candidate directions — the conflicting row as it
stands, and the resolvent after the single reverse trail pass — scores both with
the `f64` proxy and applies the better. It also kept the loser as a runner-up to
retry if exact step-size validation discarded the winner; that retry is deleted
as of this entry. The mechanism dates to `04903aa4` (2026-03-31), "compute step size for all
intermediate directions and keep the best", when analysis made several greedy
passes and intermediate directions were a real population; chronological reasons
later collapsed that population to two. The question asked here was whether the
second candidate still earns its keep, since keeping one direction would delete
the snapshot, the runner-up retry, and the proxy scoring machinery outright —
with one candidate there is nothing to rank, and direction-ness is already
decided by the effective-RHS check the analysis performs at the end.

**Answer: it earns its keep, but only through one of its three mechanisms, and
materially on only two instances in the corpus.** Do not remove it. The
runner-up retry, by contrast, was dead and has been removed — see "What went"
below.

### Instrumentation

`CandidateStats` (in `conflict.rs`, surfaced through `VacStats`/`SolveStats` and
both binary output formats) classifies every analysis:

| counter | meaning |
|---|---|
| `unresolved` | the resolution loop eliminated nothing, so the two candidates are the same object and no choice existed |
| `resolvent_only` | resolution happened; only the resolvent scored |
| `both_resolvent` | both scored, resolvent won on strictly greater score |
| `both_pre` | both scored, pre-resolution row won (ties land here — selection is strictly-greater) |
| `pre_only` | resolution spent the violation and left `R ≤ 0`; only the pre-resolution row survived |
| `neither` | neither scored; the analysis aborts and the theta level is blocked |
| `fallback` / `fallback_to_pre` | exact validation discarded the proxy winner and the runner-up was retried, and how often that runner-up was the pre-resolution row |

The two `fallback` counters existed only to answer this question and were removed
with the mechanism they measured; the rest of `CandidateStats` is retained. Three
ablations were placed behind a `VACLP_CANDIDATES` environment variable read once
per process, and removed once measured:
`resolvent` drops the first candidate but still scores the resolvent (isolates
*value*); `resolvent-cheap` also drops the proxy score (isolates *cost*);
`prefer-resolvent` scores both exactly as today but breaks the choice toward the
resolvent, so it differs from shipped behaviour in precisely the `both_pre`
decisions and nowhere else (isolates *attribution*).

### Frequency, whole corpus

31 `.lp`/`.mps` fixtures, 4 regression instances, 17 incremental API traces, and
all 1065 MIPLIB-2017 instances (of which 415 are comparable — the rest are
rejected at parse for float coefficients or non-0/1 bounds, or time out).
**66,593 conflict analyses:**

| | count | share |
|---|---:|---:|
| `unresolved` | 17,789 | 26.7% |
| `both_resolvent` | 41,887 | 62.9% |
| `resolvent_only` | 6,490 | 9.7% |
| `neither` | 356 | 0.5% |
| **`both_pre`** | **70** | **0.105%** |
| **`pre_only`** | **1** | **0.002%** |
| **`fallback`** | **0** | **0 of 41,957 opportunities** |

The 70 `both_pre` are confined to seven MIPLIB instances (30 `aflow30a`, 35
`aflow40b`, 1 each `air03`/`air04`/`air05`/`n3div36`/`t1717`). The single
`pre_only` is one incremental fixture. On the MaxSAT-shaped instances the first
candidate scores `None` *every time*: the raw conflicting row is a direction
only when the crisp closure alone already violates it, and there it takes
resolving out the propagated literals to expose the violation.

### Value

Ablating to the resolvent alone changes 6 of 415 comparable MIPLIB instances and
1 of 52 elsewhere; the other 409 are bit-identical. `prefer-resolvent`
reproduces the ablated result *exactly* on all six, which attributes the entire
effect to the `both_pre` decisions — the `pre_only` rescue and the fallback
contribute nothing.

| instance | with both | resolvent only | at equal tick budget |
|---|---|---|---|
| `aflow30a` | 552,743 (budget, 43,821 it) | 4,079 (VAC-consistent, 582 it) | 8,213 vs 4,079 |
| `aflow40b` | 29,944 (budget, 14,404 it) | 1,324 (VAC-consistent, 194 it) | 1,339 vs 1,324 |
| `air03` | 210,644 | 198,949 (−5.6%) | — |
| `n3div36` | 80,330 | 78,273 (−2.6%) | — |
| `air04` | 50,669 (budget) | 50,337 (−0.7%) | 50,370 vs 50,337 |
| `air05` | 24,043 | 24,433 (**+1.6%**) | — |
| `ept-negative-slope-step-lowers-bound.ndjson` | 0.0015039428899408 | 0.0015039428899399 | — |

Note MIPLIB absolute values are not the published bounds: `--clamp` forces every
domain to [0,1], so these are bounds for a different LP. Only the comparison is
meaningful.

The `aflow` pair is the whole story. Losing 30 and 35 direction choices does not
merely cost a little bound — it makes the solver reach a *fixpoint* 135× and 23×
lower and declare VAC-consistency there. That is legitimate (VAC has no unique
fixpoint) and it is not an artefact of spending more work: at the ablation's own
tick count the two-candidate run is still 2× ahead on `aflow30a`. `air05` shows
the effect is not one-directional — there dropping the candidate helps by 1.6%.

### Cost

Removing the scoring entirely (`resolvent-cheap`, bit-identical bound on
`problem.lp`, `af-synthesis`, `very-long-running`) is worth **−3.9%** of charged
ticks on `problem.lp` (1.880 G → 1.806 G), −6.2% on `very-long-running`, and
−0.002% on `af-synthesis` (only 33 analyses). Wall clock could not resolve it:
repeated interleaved runs on `problem.lp` spread 1.73–2.60 s against a ~3%
expected effect, and single-direction batches disagreed with interleaved ones.
Treat the tick figure as the honest number and the wall-clock as "below noise".
That the removed charge is 3.9% while the trajectory is identical also somewhat
*overstates* the real work: `score_candidate` charged
`CA_SCORE_ALPHA * scanned + CA_SCORE_SORT_ALPHA * b log b` *before* it tested the
effective RHS, so a candidate the test rejected paid for a breakpoint sweep and
sort that never ran. That is fixed below, and the fix revises the size of the
error sharply downward.

### What went: the runner-up retry (removed 2026-09-08)

`select_fallback` fired **0 times in 41,957 opportunities** — every analysis that
had a runner-up available. The exact step size never once discarded a direction
the proxy had ranked first. Its original trigger — "the proxy winner *and its
root-unit-weakened form* are both discarded" (`1040d179`) — had lost half its
meaning when root-unit weakening was deleted in `124a0804`.

Removed: the retry loop around `compute_step_size_with_buffers` in `vac.rs`
(now a single call), `ConflictBuffers::select_fallback`, the
`fallback_available` and `fallback_holds_pre` flags, and the two fallback
counters. The `snapshot` field stays — it is what preserves the first candidate
across the resolution loop, which is a live mechanism (above). Regression suite
bit-identical on all four instances, so no fixture re-pin.

The instrumentation itself is retained: `CandidateStats` costs one predictable
branch and one `u64` increment per conflict analysis — tens of thousands of
increments across an entire corpus run, against 1.88 G charged ticks on
`problem.lp` alone — and it is the only way to see this choice being made.

### The `score_candidate` over-charge, fixed and re-measured (2026-09-08)

`score_candidate` charged its whole formula up front and only then tested the
effective RHS, so a rejected candidate paid for a breakpoint build and sort it
never ran. The gate is now charged separately, scoped as `ca_score_rhs_check`
and priced with `CA_RHS_ALPHA` — the constant already used at `ca_final_rhs`,
which runs the identical `effective_rhs_fixed` walk. An early return now pays for
that walk and nothing else, and each region again holds exactly one charge point.

**The recorded size of the defect was wrong, and measuring it properly reversed
the sign of the tick change.** The claim carried into `PERF_FINDINGS` was that the
RHS test rejects *every one of the 782 pre-resolution scorings* on `problem.lp`.
It does not. The trace counts 1,564 scoring calls (782 analyses × both candidates)
and 1,307 that reach the proxy, so the gate rejects **257, or 16.4%** — and it
rejects some of *both* candidates, not the pre-resolution one specifically. The
earlier figure conflated two different ways of scoring `None`: the gate's `R ≤ 0`,
and the proxy's own `hard_cap == 0` return further down. It is the latter that
makes the pre-resolution candidate score `None` every time on MaxSAT-shaped
instances, and no charge was ever wrong about that path.

So the saving on 257 rejected calls is outweighed by pricing the gate on all
1,564, and charged ticks go **up**, not down:

| | `problem.lp` | `very-long-running` | `af-synthesis` |
|---|---:|---:|---:|
| before | 1,879,877,103 | 11,374,596 | 818,850,592 |
| after | 1,882,570,913 | 11,400,138 | 818,852,223 |
| | +0.14% | +0.22% | +0.0002% |

Within the `ca_score_candidate` region alone it is +3.6% (73.80 M → 76.49 M),
because the accepted path walks `dirty_vars` three times — the gate, the proxy's
own fold, and the breakpoint build — and had been charged for about two. Bounds
and stop reasons are unchanged on every regression instance under both backends,
and no instance here runs on a budget, so nothing needed re-pinning.

**Calibration cannot adjudicate this, and one sample said otherwise.** A single
`vac-calibrate` run put the region at 1.001 ns/tick before and 1.043 after, which
reads as a small regression. Three runs of each show that reading is noise: the
same region, doing identical work, measures 97, 127, and 180 ms on the old binary
and 82, 100, and 144 ms on the new. The ~4% calibration shift sits inside a ±40%
measurement spread. The tick counts above are deterministic and are the only
numbers here worth quoting; the ns/tick figures are not resolvable at this
region's size. Retain the fix on the argument that ticks should price work
actually performed — not on a measured improvement, because there isn't one.

## Wide knapsacks do not identify the split; the budget is fine anyway (2026-09-08)

Two questions, after the charge points were split apart: can a wider corpus
identify what the fit withheld, and does it matter?

**No, and no.** Adding MIPLIB instances with wide rows — `nw04` (set
partitioning), `scpn2` (set covering), `graph40-80-1rand` — to `problem.lp`
left `propagation` and `foic_pass` withheld exactly as before. The reasoning
that more instances would help was wrong, and wrong in an instructive way: the
collinearity is not between *instances*, it is within every single occurrence.
One entry into `propagation` drains some number of constraints off the queue,
and that one quantity drives `constraint_prop`, `constraint_prop_forcing`,
`fix_column_update` and all four knapsack points together. No instance changes
that, because it is a property of the region, not of the workload. **Only
splitting the region separates them** — and that means `trace_scope!` calls on a
5.4 M-call path, at roughly 1.2% of run time, to price constants that are not
currently costing anything.

The wider corpus did show how far the per-point figures travel. `ca_score_scan`
fits at 14–17 ns/entry on the MaxSAT instances and **0.99 ns** on `nw04`; the
five-instance pool splits the difference at 4.6. That is the same
working-set-residency effect already recorded for `enqueue_scan`, and it means
these constants have no single correct value to find.

**What actually matters is whether a tick still buys comparable work.** A budget
is a promise about how much work it authorizes, and that promise is worth
exactly the agreement of ns/tick across instances — individual constants can be
several times off, and several are, at no cost, so long as the errors do not
pull instances apart. `vac-calibrate` had been computing each trace's ns/tick
all along, as the baseline for its dispersion check, and never printing it. It
now does, with the spread, on every run:

| instance | shape | ticks | ns/tick |
|---|---|---:|---:|
| `nw04` | set partitioning, wide rows | 511,247,077 | 0.979 |
| `scpn2` | set covering, wide rows | 4,666,074,995 | 1.065 |
| `problem.lp` | MaxSAT clauses | 2,222,533,206 | 1.251 |
| `graph40-80-1rand` | random graph | 220,289,032 | 2.895 |
| `af-synthesis-stb-50-200-5` | MaxSAT clauses | 1,210,242,205 | 2.915 |

**3.0×** end to end, and roughly bimodal rather than a smear: three instances
near 1 ns/tick and two near 2.9, which matches the earlier finding that
`af-synthesis`'s propagation is memory-bound where `problem.lp`'s is not. Across
four unrelated problem shapes that is a serviceable proxy, and the tick model is
therefore **good enough as it stands**.

So the re-pricing is not worth doing now. The trigger to revisit is a **poor
correlation between run time and ticks**, which is now a printed number and a
`WARN` past `--rate-threshold` (default 3.0×), rather than something that would
have to be noticed. An instance whose ns/tick sits well outside this band is the
signal — and the knapsack's missing flat term, `n ≈ 3` under an `n·log₂n` price,
is the first thing to suspect when one appears.

### What is left unpriced, for whoever trips the trigger

Parking the re-pricing leaves a known list. It is recorded here rather than in
`PERF_FINDINGS.md` because none of it is work to pick up on its merits — it is
what to read first if an instance ever lands outside the ns/tick band.

**The constraint visit is under-charged and the row entry over-charged.**
Measured 2026-07-25 (entry above): a constraint visit costs ~30 ns, corroborated
independently in two disjoint regions (31.6 ns in `bc_closure_rebuild`, 29.2 ns
in `foic_pass`), and a row entry 0.76 ns. Measured fixed:variable is ~40:1
against 2.7:1 charged. Three terms are wanted, not two, because a slack check and
a row pull-in are separately skippable and their ratio moves with the instance:

| term | charged | measured |
|---|---:|---:|
| slack check per constraint visit | `PROP_BETA` = 8 | 31.6 ns |
| row pull-in per forcing scan | **unpriced** | 58.5 ns |
| per row entry | `PROP_ALPHA` = 3 | 0.76 ns |

**Those three values are refuted and must not be implemented as measured.** Held
out against three unlike MIPLIB instances they underpredict by 2.0× (`square47`),
3.0× (`scpn2`) and 32.6× (`a2864-99blp`); the fit was exactly determined by three
instances and therefore unfalsifiable.

**The knapsack's missing flat term is the first suspect.** `knapsack_sort` is the
largest single charge point in the model — 42% of `propagation`'s ticks over
5.4 M calls — and it applies an `n·log₂n` price to a mean `n` of ~3, taking 82%
of the knapsack's 115.6 ticks per call. What it is really pricing is the fixed
cost of entering the knapsack, for which there is no constant. Adding one is two
lines; giving it a defensible value is the problem, since at `n ≈ 3` the flat,
linear and `n log n` shapes are near-collinear and the region is withheld.

**Any re-pricing is a single deliberate rescale, not a sequence of fixes.**
`q = 0.76` does not fit an integer tick beside a 40:1 ratio, so the whole set
needs scaling ~4× (`q` = 3, slack ≈ 126, pull-in ≈ 234), and budgets would then
buy ~4× less work again — roughly 11× cumulative with the previous re-fit. Do it
once, and re-derive `probe_tick_budget` in `instances/miplib-2017-interesting.csv`
in the same change; it is already stale by ~3.2×.

Two things already ruled out, so they are not re-tried: a cache-line or
"modulo 256" surcharge for long rows (collinear with the per-entry term, hence
unidentifiable — and at 0.76 ns/entry the curvature is concave, not convex), and
widening the corpus to separate a region's charge points (refuted above).

Finally, two regions that no constant can price, and that should be left where
they are rather than re-scaled to flatter a merged number: `enqueue_scan`
disagrees 7.0× across instances and solving its two measurements for a per-scan
and a per-probe cost yields a *negative* per-probe cost, and `bc_closure_rebuild`
disagrees 3.2× as a cold first-touch pass over state the rest of the solve keeps
warm. Both are correctly priced on `problem.lp`, the instance the model is
calibrated to. What would express them is a working-set-residency term, which a
model of compile-time constants has no way to represent.

## Splitting the blended charge points, and what the joint fit then saw (2026-09-08)

Four charge points priced two or more different shapes under one name. Each was
split, and `vac-calibrate` was taught to fit a region's points *jointly* — one
regressor per point, so a mixed region yields a constant each rather than a
pooled `ns/item` that fits none of them.

**The tool change.** `work_fit` builds one column per charge point from the item
counts that point reported, plus the region's call count, and solves the normal
equations with diagonal scaling and partial pivoting. Collinear columns are
rejected on a pivot-ratio test rather than split arbitrarily: a region whose
points move together on every occurrence is withheld and its point names listed,
which is the honest answer and, as it turns out, the common one.
`propagation`, `replay` and `foic_pass` are all withheld.

**`ca_score_candidate` → `ca_score_scan` + `ca_score_sort`.** The clean case. The
blend fitted 24.5 ns per scanned entry; split, the walk is **14–17 ns/entry** and
the sort **0.4–0.7 ns per `b·log₂b` unit** (R² 0.98). Note the blend lies
*outside* both: pooling forced the sort's ticks — 92% of the region's charge — to
be explained by the walk's item count. Both constants are currently 2.

Those are ranges over two runs, not rounding. The split is firmly identified —
the walk costs tens of times the sort unit in both — but at 66 ms of region self
time its *scale* moves ±25% between runs, which is the usual caution about a
single calibration run at region scale and applies to a joint fit exactly as it
does to a pooled one. Re-pricing needs repeated runs, not one.

**`knapsack_sort` was two charge points in two files.** `compute_step_size`
priced the EPT breakpoint sort with the knapsack's constants *and emitted it under
the knapsack's name*, so every fit ever run pooled two unrelated pieces of work:
one sorts exact `Rational` step ratios, the other native keys. Nothing in the
coverage, R² or rate checks can see this — to the tool they were one point
appearing in several regions. Now `ept_breakpoint_sort` / `ept_breakpoint_scan`,
charged past the discard arm that used to return before a breakpoint was
collected. The sort fits at 13.5–15.0 ns/unit against a constant of 7; the scan
term is **not identified** (−59 and −78 ns on two runs), `n` and `n·log₂n` not
moving far enough apart over one instance's range of `n`. A negative cost is the
tell that the pivot-ratio guard let a near-collinear pair through, and it
condemns the sort figure beside it too — both come out of the same solve.

**The knapsack's own split is the substantive finding.** Its single constant hid
five per-variable passes; it is now four points — `knapsack_sort` (`n·log₂n`),
`knapsack_linear` (the transform and pricing loops, unconditional and therefore
deliberately inseparable), `knapsack_scan` (charged after the greedy loop against
its true trip count), and `knapsack_fallback` (the interval reconstruction, only
when the scan did not pin the dual). The counts that came back:

| point | calls (propagation) | mean ticks | implied items |
|---|---|---|---|
| `knapsack_sort` | 5,380,366 | 94.38 | 13.5 sort-units |
| `knapsack_linear` | 5,380,366 | 14.68 | **n ≈ 2.9** |
| `knapsack_fallback` | 5,267,435 (97.9%) | 4.43 | n |
| `knapsack_scan` | 5,380,366 | 2.14 | **≈ 1.1 entries** |

The largest charge point in the whole model is an `n·log₂n` sort of a
**three-element array**, taking 82% of the knapsack's 115.6 ticks per call. The
greedy scan reaches about one entry before breaking, so the old `β·n` was
charging `n` for a loop that walks one. What the sort term is actually pricing is
the fixed cost of entering the knapsack 5.4 M times, for which the model has no
flat constant at all. At `n ≈ 3` the flat, linear and `n log n` shapes are
near-collinear, so no fit over this corpus can apportion them — that needs a
workload with wide knapsacks, and it is the head of the re-pricing work.

**Values were apportioned, not re-fitted.** Splitting a constant requires
dividing it: `KNAPSACK_SORT_BETA`'s 7 became `knapsack_linear` 5 + `knapsack_scan`
2 + `knapsack_fallback` 2, which holds the per-call total roughly where it was.
No *new* constant was introduced and no existing value was re-scaled. The
measured re-pricing is a separate, single, deliberate step (`PERF_FINDINGS.md`
item 6a) — the constants above are known to be 2× to 7× off, and changing them
piecemeal would invalidate `probe_tick_budget` twice.

Tick totals move (the charges now sit past the discard arm and price the scan's
real trip count); bounds do not — the regression corpus is bit-identical across
all 11 rows on both backends, no budget being imposed. The exact-tick FFI
fixtures were re-pinned and both drivers rebuilt.

## Pinning the upper-bound path (2026-09-08)

The regression corpus solved every instance as a raw relaxation, so nothing in it
reached reduced-cost fixing, bound-consistency forcing, or the Farkas ray behind
an `infeasible` verdict. Those are the paths where a defect is *silent* — an
over-fixing produces a wrong bound rather than a slow one — and the one real bug
of that shape (the complement-encoded rc-fixing predicate) was caught by VeriPB,
not by any test.

`scripts/regression.sh` gained an optional fifth manifest column of extra solver
arguments, so one instance can be pinned under several configurations. Seven
upper-bound rows were added to both backends' manifests:

| instance | `--upper-bound` | dyadic result | unbounded |
|---|---:|---|---|
| `very-long-running` | 29600 | infeasible | 29599.5 |
| | 40000 | 29615.625 | |
| `af-synthesis` | 12 | infeasible | 10.390245 |
| `judgment-aggregation` | 426 | 424.791667 | 425.458333 |
| `problem` | 148000 | 147925.142517 | 147918.75 |
| | 150000 | 147934.937692 | |
| | 200000 | 147932.721398 | |

Every row pins a value no other row produces. The two `infeasible` rows sit below
their instance's optimum, so they pin that the solver still *proves* it: a change
that weakens the bound enough to lose the proof reports a bound there and fails.

**The bound is not monotone in the upper bound**, which is why three values are
pinned on `problem.lp` rather than one. The *tightest* of them, 148000, yields
the *weakest* bound — below both 150000 and 200000. A smaller gap does fix more
variables, but reduced-cost fixing is incomplete and the fixings change the
trajectory, so which variables are fixed and in what order decides the fixpoint
reached; more fixing is not more bound. (The 150000-versus-200000 pair runs the
expected way round and is the unremarkable half of the table.)

Cost: the suite goes from 4 rows to 11, 15 s to 42 s on the dyadic backend and
17 s to 68 s on the rational one. Both CI regression jobs still finish inside two
minutes between them.

**What this does not cover**, recorded because the gap is easy to mistake for
closed. Every corpus instance has a non-negative objective, so no choice of upper
bound exercises the complement-encoded predicate where the bug actually was; that
needs a derived instance, not a configuration. And the rows pin the final bound,
so an over-fixing that happens not to move it would pass — the sharper check for
that is the certificate, not the manifest. It also does nothing for item 4's
design question: `problem.lp` remains the only instance spending real time in the
scan.

## Retiring a generation instead of walking the queue (2026-09-08)

Charging `PropQueue::clear` for the occurrences it walks (previous entry) made
the case for not walking them. `clear` reset two constraint-indexed arrays —
membership and the stale count — for every occurrence still pending, and the
codebase already had the alternative in `next_mark_stamp`: stamp the entries with
a generation and retire the generation instead.

The design keeps the memory footprint identical, which matters because the
enqueue scan streams the membership array over every constraint:

- membership becomes `stamp: Vec<u8>`, queued iff `stamp[i] == generation` —
  the same byte per constraint the `bool` occupied, rather than the `u32` the
  obvious version of this trick would have cost;
- the stale count keeps its `u32` with the generation packed into the top 8 bits,
  so `dequeue` still reads one word from one array;
- the generation cycles over `1..=255`, never 0, so `stamp[i] = 0` means "not
  queued" under every generation — that is what lets `dequeue` and `cancel` retire
  an entry without knowing the generation;
- the wrap zeroes both arrays, once per 255 clears.

`cancel` is live (three call sites), so the stale counts are load-bearing for FIFO
order and had to retire with the stamps rather than be dropped. Skipping stale
occurrences by membership alone would accept the *first* occurrence of a
re-enqueued constraint instead of the newest, which changes propagation order.

**The result is bit-identical**, and the tick counts prove it more sharply than
the bounds do: the totals fall by exactly the deleted charge and by nothing else
— 2,233,624,759 → 2,227,436,120 on `problem.lp`, a difference of 6,188,639, which
is precisely what `queue_clear` had been charging; and 1,211,913,120 →
1,201,625,021 on `af-synthesis`, a difference of 10,288,099, likewise exact. Same
bound, same iteration counts, same blocked/discarded counts.

**Measuring it needed cycle counts, not wall time.** `hyperfine` on a machine at
load 2.2 reported the new binary **2% slower** on `af-synthesis` with σ = 8% — a
verdict with the wrong sign, on an expected effect near 1%. Two instruments
settled it:

| instrument | head | new | |
|---|---:|---:|---|
| `queue_clear` region self time | 28.371 ms | 0.003 ms | the operation is gone |
| instructions | 18.901 G | 18.913 G | +0.07%, a wash |
| cycles (median of 5) | 10.284 G | 10.151 G | −1.3%, no overlap |

The instruction count barely moves while cycles fall, which says what was
actually removed: not work but cache traffic. Every one of the five `new` runs
came in below every one of the five `head` runs. On `problem.lp` (7,033
constraints against af's 432,096, so far less suffix to walk) the medians favour
the new code by ~1.25% but three of eight pairs invert — directionally right,
within noise there.

**General lesson: for a change under a few percent on a machine that is not
quiet, count cycles rather than time it.** Wall time on a loaded box has a
standard deviation several times the effect, and a single `hyperfine` verdict at
that ratio is as likely to invert the sign as to report it. `perf stat -e cycles`
under `taskset` separated a 1.3% change cleanly in five runs. Instructions
alongside cycles is what distinguishes "does less work" from "touches less
memory", and they can disagree — here they did.

The charge point went with the walk. The clear now costs an amortised 5/255 of a
byte per constraint, below what any constant could express, so it carries none;
the `trace_scope!` stays, so a future change that makes it O(n) again shows up as
a region rather than hiding in `vac_pass`.

## The rate check's first findings, and what each one turned out to be (2026-09-08)

The rate check from the previous entry produced four findings on the two-instance
run (`problem.lp` and `af-synthesis-stb-50-200-5.lp`, both `--clamp`). Working
them one at a time was worth more than the constants they moved, because only one
of the four was the thing its verdict said it was.

**`conflict_analysis`, `MISPRICED` 10.5× — real, and a split.** Its self time is
whatever `conflict_analysis` does outside its sub-regions, and the only charge
reaching it was `CA_MARK_ALPHA · row_len(conflict_c)`. Reading the region turned
up a *second* pass over that same row: the loop seeding the direction from the
conflicting constraint, one `set_coeff_with_source` per entry, charging nothing.
`prepare_for_conflict` and `next_mark_stamp` were ruled out first — both are O(1)
in the steady state.

Both passes scale with the same `row_len`, which is exactly why one constant
could not stand in for both: a single α covering them is not merely wrong, it is
*unidentifiable* — no run separates them, because nothing varies one without the
other. Scoping them apart (`ca_seed_direction`, `ca_mark_conflict`) made them
measurable, and they are not close:

| pass | measured | constant |
|---|---:|---|
| direction seed | 21.7 ns/entry | `CA_SEED_ALPHA = 22` |
| reason marking | 12.7 ns/entry | `CA_MARK_ALPHA` 3 → 13 |

Both are cache misses per entry — a scattered write into a variable-indexed array
larger than L2 against a single stamp write — which is why the seed is only 1.7×
the marking rather than the order the code shapes suggest. Afterwards both read
1.01 and 1.02 ns/tick. The marking constant had been under-priced 4× on its own
account for as long as it existed; sharing a region with dearer work hid it.

Splitting them leaves `conflict_analysis`'s own self time charging nothing —
0.9 ms across both instances, now reported as a gap. That is honest: the residual
really is uncharged, and 0.02% of traced time is not worth a constant.

**`vac_pass`, `DISPERSED` 13.7× — real, and a missing term.** `problem.lp` read
0.92 against its own average and `af-synthesis` 12.66, so the flag said a term one
workload switches off. Bisecting the pass with temporary `SpanGuard`s found all of
it in one stretch: 28.5 ms of self time between `apply_virtual_seeds` returning
and the enqueue scan, over 55 passes.

The stretch contains almost nothing — and `bound_queue.clear()` and
`knapsack_queue.clear()`. `PropQueue::clear` walks the occurrences at or beyond
the cursor, resetting two constraint-indexed flags each. A queue propagation
drained is free to clear; a queue propagation *abandoned on a conflict* holds up
to one occurrence per constraint. `af-synthesis` breaks out on a conflict in 33 of
55 passes with 432,096 constraints enqueued; `problem.lp` has 7,033. Same code,
and the cost is present on one instance and absent on the other — which is the
shape the dispersion check exists to point at, and the reason the merged rate
could never have found it.

`PROP_QUEUE_CLEAR_ALPHA = 1` per pending occurrence fits both: 1.006 ns/tick on
`problem.lp` and 2.559 against `af-synthesis`'s own 2.558 average. `vac_pass` self
on `af-synthesis` fell from 25.99 ms to 0.841 ms. (That constant was deleted the
same day — pricing the walk correctly made it obvious the walk should not exist;
see the entry below.)

**`enqueue_scan` at 4.1× and `bc_closure_rebuild` at 3.3× — neither was
mispriced.** Both read correctly on `problem.lp` alone (0.906 and 0.956 ns/tick),
the instance the constants are fitted to. Their merged rates were `af-synthesis`
speaking: it holds 432,096 of the 439,129 constraints across the two traces, so it
holds the regions' mass, and the merged rate is a mass-weighted blend.

For `enqueue_scan` the two instances are not reconcilable. Solving

| instance | scans/call | probes/call | ns/call |
|---|---:|---:|---:|
| `problem.lp` | 7,033 | 16,880 | 58,600 |
| `af-synthesis` | 432,096 | 1,470,000 | 1,369,000 |

for a per-scan and a per-probe cost gives a per-probe cost of **−5.15 ns**. No
pair of constants fits both, so this is not a fit that was done badly. It is a
working-set difference: `af-synthesis` probes into a 25 k-variable `is_fixed`
array that stays resident where `problem.lp` probes into a 158 k one that does
not. `bc_closure_rebuild` is the same story one level down — a cold first-touch
pass over state the rest of the solve keeps warm.

Two genuinely uncharged O(nc) terms did turn up in the closure rebuild while
looking: the reset (three constraint-indexed arrays copied back to base) and the
unconditional enqueue of every constraint. Both fit at α = 1 and neither explains
the gap — together they are 1.4% of the region's ticks. Charged anyway, because
the rule is to charge for work performed.

**What the tool learned.** Two of four verdicts were wrong in the same way, so the
check changed rather than the constants:

- *Dispersion is now tested before the level, not only when the level passes.* The
  old order reasoned that a mispriced region does not need a second line saying
  its traces disagree about how mispriced it is. That is backwards. The merged
  rate is one number over every trace's self time, so when the traces disagree it
  is a blend weighted by instance size — and `MISPRICED` then sends someone to
  re-scale a constant that is correct where it was fitted.
- *Every finding now prints its per-trace breakdown*, not just the dispersed ones.
  `bc_closure_rebuild` sits on the seam — 2.7× dispersion, 3.2× level, so it
  reports `MISPRICED` at the default threshold — and `0.86 / 2.73` beside that
  verdict says at a glance what the verdict denies.
- *Where fewer traces timed a region than the report has*, the line says so
  rather than letting a single instance's rate read as the corpus's.

The two-instance run went from 4 findings to 2, and both survivors are regions no
compile-time constant can price. They are recorded in "Wide knapsacks do not
identify the split" below, with the standing instruction not to re-scale them.

All four regression instances hold their bounds on both backends; the exact-tick
fixtures did not move, and the FFI driver was rebuilt for both.

## The backend mix-up was structural, and it fired on every commit (2026-09-08)

Profiling the new rate check produced nonsense — a trajectory with 2168
`vac_pass` calls against the 1777 measured an hour earlier, `ept_apply_step` at
15.6 ns/tick against 1.08. The tell was the bound: `1566258259692179539 /
10590289920000`, a denominator that is not a power of two. `target/release/vac-lp`
was the **Rational** binary.

This has happened repeatedly and had been filed as a caution about
`--no-default-features` builds. It is not a caution; it is structural, and it
fires on **every successful commit**:

```
cargo build --release -p vac-lp --bin vac-lp        → md5 c2e5f7e4…
cargo bench --no-default-features --bench vac_bench -- --test
                                                     → md5 952253b5…
```

`cargo bench`, like `cargo test`, builds the package's *binaries* as well as the
bench target. The hook's bench step is the last thing before "All checks passed",
so the guaranteed post-commit state of the tree was a Rational
`target/release/vac-lp`. Every measurement taken after a commit and before the
next dyadic build was of the wrong backend.

### The fix was already in the tree, applied once

`regression.sh` had it right and had had it right all along:

```bash
feature_args=(--no-default-features --target-dir "$ROOT/target/rational")
```

Generalized to an invariant, now in `CLAUDE.md`: **`target/release` is always the
dyadic build; `target/rational/release` is always the oracle.** Every
`--no-default-features` invocation carries `--target-dir target/rational` — the
pre-commit hook's clippy, test and bench steps, the three matching CI jobs,
`dyadic_regression.sh` and `miplib_compare.sh` (which built rational then copied,
clobbering as a side effect), and both FFI driver scripts.

It is not only a safety change. The two backends were evicting each other's
artifacts from the shared directories, so every backend switch paid a full
rebuild; separate directories keep both warm.

### The FFI driver test was comparing across backends

`build_ffi_api_driver.sh` wrote to `target/release/vac-lp-api-ffi` under either
backend, and `api_ffi_driver()` looked there unconditionally — so a rational
`cargo test` run checked a *dyadic* driver against a Rational native run, on a
test whose whole point is comparing tick counts. Each backend now builds its
driver into its own target directory and the test selects on
`cfg!(feature = "dyadic")`. The rational run's FFI test genuinely passes now
rather than passing by accident or skipping.

### A path cannot carry this, so the binary says it

The target-dir rule cannot protect a tool pointed at a binary *by path* —
`vac-calibrate --binary`, a copy in a scratch directory, a `mktemp` from one of
the comparison scripts. So the binary reports its own backend: `vac-lp
--version`, a `Backend:` line on every text run, and a `"backend"` field in the
JSON, with `vac-calibrate` printing what the binary it was handed says before it
measures anything. The signal that caught this today was a denominator; it should
be a line of output.

## `vac-calibrate` judges the rate it was only printing (2026-09-08)

The last of item 7. Every defect the pass fixed — a region priced at 429 ns/tick,
an enqueue split 2.3× apart on two workloads, an `effective_rhs_fixed` walk
costing 2× at one of its two sites — was visible in output the tool already
produced, and none of it was *flagged*. The run's verdict was `Coverage OK`.

The reason is that the tool checked two things and the defects were in a third:

| verdict | asks | fails when |
|---|---|---|
| coverage / `GAP` | is this region charged **at all**? | a region charges nothing |
| R² | does the formula have the right **shape**? | it is missing a term |
| ns/tick | does it have the right **scale**? | the constant is out |

`ns/tick` — the one number the constants are fitted to — was printed in every row
and compared to nothing. Worse, the check that did run was the noise-dominated
per-charge-point regression, which WARNed 16 of 19 rows including well-formed
charges, so the table had trained its reader to ignore it.

### What the check does

Each region's rate is compared against the run's average, above a minimum self
time (`--min-gap-ms`, default 1 ms — below that a rate is a ratio of two small
numbers, and flagging on it is how the previous check came to be ignored):

- **`MISPRICED`** — more than `--rate-threshold` (default 3×) off the average.
- **`UNBILLED?`** — more than 20× over. No plausible per-item cost is out by that
  much while its formula still tracks the region's shape, so the message says to
  check that the charges reach the solve's counter *before* re-scaling anything.
  This is the `warm_start_revalidate` shape, and it is invisible to coverage:
  `charge_span!` emits its trace event whether or not the counter it charges is
  ever read, so the region is counted as charged and reports no gap.
- **`DISPERSED`** — the region's rate disagrees across input traces.

### Cross-trace comparison has to be normalized, or it reports the instance

The first cut compared raw per-trace rates, and on `problem.lp` + `af-synthesis`
it flagged `propagation` at 1.21 against 4.16 ns/tick. That is not a defect in
`PROP_ALPHA`: `af-synthesis` is memory-bound and runs several times `problem.lp`'s
rate **everywhere**, a property `NOTEBOOK` and `TICKS.md` already record and no
cost model can express. The offset moves every region of the run together, so
comparing raw rates reports the slower instance's whole span tree and buries the
real finding.

Dividing each per-trace rate by that trace's own average removes it. `propagation`
normalizes to ~1.0 on both and drops out; what survives is `vac_pass` at 0.92
against 11.75 — a region genuinely moving against its own run, which is the
"different instances are dominated by different uncharged terms" lesson showing up
as a flag rather than as a paragraph.

### What it says about the current model

One trace, `problem.lp --upper-bound 200000`: **1 of 28 regions** flags —
`conflict_analysis`, 17.2 ns/tick against a 1.25 average. Its self time is the
per-analysis overhead outside the sub-regions, priced by `CA_BETA` and
`CA_MARK_ALPHA` alone, and 4 ms of it is charged 233 k ticks.

Two traces, `problem.lp` + `af-synthesis`, no upper bound: 4 of 20 —
`vac_pass` (dispersed, above), `conflict_analysis` again, `enqueue_scan` at 4.2×,
and `bc_closure_rebuild` at 3.2×. Queued in `PERF_FINDINGS`; the point of the
exercise is that they are now queued by the tool rather than found by reading.

### Incidental

Measuring this caught the recorded cross-backend trap again: the pre-commit
hook's `regression.sh --rational` rebuilds `target/release/vac-lp` with
`--no-default-features`, so the first rate runs were profiling the **Rational**
binary. The tell was in the output — a different trajectory (2168 `vac_pass`
against 1777) and a bound with a non-power-of-two denominator. Assert the bound
before trusting any measurement taken after a rational build.

## Item 7: the three re-fits, and a phase that charged a discarded counter (2026-09-08)

Closing item 7's constants in one pass, since a constants change costs one
FFI-driver rebuild and one budget re-derivation whether it moves one or four.
Bounds are identical on both paths and both backends; tick totals move 1.20%
(upper bound) and 0.15% (without), so `probe_tick_budget` stays ~3.2× stale
rather than getting worse.

### Warm-start revalidation was charging a counter nobody read

The profile said `warm_start_revalidate` charged 30,919 ticks for 13.3 ms —
429 ns/tick, the worst-priced site in the tree by two orders of magnitude.
`PERF_FINDINGS` proposed a flat per-call charge, on the reasoning that it runs
once per solve. That was the wrong remedy, because the number was not a
mis-scaled constant at all. `try_rebuild_warm_start_state` ended with

```rust
let mut ticks = TickCounter::unlimited();
for i_raw in 0..self.matrix.num_constraints() {
    ...
    let kr = solve_knapsack(&vars, ..., &mut ticks);
```

— a **local counter, constructed and dropped**. The knapsack calls charged into
it, so the solver's budget never saw them, while `charge_span!` still emitted the
trace events. The 30,919 ticks were `knapsack_sort` charges leaking into the
trace from a phase that billed the user nothing. Not an under-priced region: an
*unbilled* one.

The counter is now the solve's own, and the phase carries five regions:

| region | shape | constant | measured |
|---|---|---|---|
| `warm_start_sign_scan` | per row | `WARM_START_SIGN_ALPHA = 1` | 0.43 ns |
| `warm_start_dual_rebuild` | per matrix entry | `WARM_START_ROW_ALPHA = 27` | 27.7 ns |
| `warm_start_var_passes` | 3 × per variable | `WARM_START_VAR_ALPHA = 2` | 1.65 ns |
| `warm_start_install` | per variable | `WARM_START_VAR_ALPHA` | success path only |
| `warm_start_fallback` | per variable | `WARM_START_FALLBACK_ALPHA = 8` | 8.4 ns |

`WARM_START_ROW_ALPHA` at 27 is an order above `PROP_ALPHA`'s row scan and is
meant to be: every entry costs a `Rational` multiply and add — gcd
normalization, not a machine word — landing in `signed` by a scattered write.
The fallback is four times a rational pass because it is allocation and
initialization, not arithmetic: a fresh `ReducedCosts` over every variable and
constraint. Two mistakes were caught while placing these:

- The first cut charged the knapsack loop `nnz` up front. The loop returns on
  the first row whose multiplier the relaxation will not price, and on
  `problem.lp` it **reaches 14 rows of 7033** before bailing — an up-front charge
  would have billed 500× the work performed. It charges per row now.
- The first cut also charged four per-variable passes in `try_rebuild`. The
  fourth is the caller's `set_signed` install, which runs only when the rebuild
  *succeeds* — and on this instance it does not. Charged separately at the site.

The region now leaves 0.202 ms uncharged (`set_objective_ceiling`), against
13.3 ms before.

**Lesson: a wildly off ns/tick is worth reading as "is this charged at all?"
before reaching for a constant.** A discarded `TickCounter` is invisible to
every check the tool runs — coverage sees the region as charged, because trace
events are emitted either way.

### The enqueue split: both paths now land on 1.0

`(ENQUEUE_SCAN_ALPHA, ENQUEUE_ROW_ALPHA)` from (1, 4) to (2, 3), as the
`workCV` column had identified. The confirmation is that the *cross-path
disagreement* collapses, which no single-path fit could have shown:

| | before | after |
|---|---|---|
| upper bound (no probes) | 2.053 ns/tick | **1.006** |
| no upper bound | 0.891 ns/tick | **1.066** |

A 2.3× spread between two paths becomes 1.06×. That is the signature of a
correct split: one path zeroed the probe term and identified the scan, and the
constant recovered by subtraction then priced the other path too.

### `CA_RHS_ALPHA` split per site

To `CA_RHS_FINAL_ALPHA = 2` and `CA_RHS_GATE_ALPHA = 4`, on the diagnosis
recorded above — identical code, 2× the per-entry cost at the colder site.

| | before (no ub / ub) | after |
|---|---|---|
| `ca_final_rhs_check` | 1.374 / 1.999 | **0.803 / 1.062** |
| `ca_score_rhs_check` | 2.746 / 3.946 | **0.728 / 1.004** |

The two sites now agree to within 10% instead of differing by 2.0×, which is the
claim being tested; both landing near 1 ns/tick is the target.

### Incidental

The knapsack revalidation loop allocated a fresh `Vec` per constraint inside the
loop. Hoisted and cleared, per the no-allocation-in-solve-paths convention. It
is once per solve, not a steady-state path, so no measurable effect is claimed.

## Reading a low R²: a degenerate regressor is not a missing term (2026-09-08)

`PERF_FINDINGS` item 7 led with `rc_fix_columns` fitting its duration at
R² 0.00–0.13 over 1712 occurrences on 11.8% of the upper-bound solve, while its
sibling `rc_fix_gate` — the same shaped scan — fit at 0.83–0.91. The item warned
against assuming a missing term. It was right to: **there is no missing term.**

`rc_fix_columns` charges `items = self.unfixed.len()`. That count shrinks only
when a column is actually fixed, and a whole `--upper-bound 200000` run fixes
126 columns against a mean of ~98,043. The regressor moves by about 0.13% across
the entire population. R² is the fraction of variance explained; with essentially
no variance to explain, it is ~0 **no matter how good the formula is**. The fit
was measuring the timer.

### The tell is the regressor's spread, so report it

`work_fit()` already rejected this case silently — its determinant test
(`det / (scc * sii) < 1e-6`) is why `rc_fix_columns` never appeared in the
work-fit table at all. The region fit had no such guard, so it printed a number
that could only mislead. `vac-calibrate` now:

- computes the coefficient of variation of the per-occurrence charge and prints
  it as a **`workCV`** column beside R²;
- prints `const` in place of R² below a 1% spread, where the charge is
  near-constant and the fit is noise.

Four regions were reclassified on the upper-bound path — `rc_fix_columns`
(1.192 ns/tick), `enqueue_scan` (2.053), `theta_schedule` (0.762), `rc_fix_scan`
(1.170) — every one of them well-calibrated and every one previously carrying a
false R² ≈ 0.

**Rule: read R² against `workCV`. A low R² is evidence of a missing term only
when the regressor actually moved.** The two cases want opposite responses —
add a term, or leave the formula alone and read the rate.

### What the column exposed on its own

Printing the spread immediately settled two more of item 7's questions.

**The enqueue split is exactly identified, and it is wrong.** `enqueue_scan`
reads `workCV` 0.0% on the upper-bound path and 95.3% without one, which is the
whole story: with an upper bound the row probe never fires (12,497,641 ticks over
1777 calls is 7033 = `num_constraints`, exactly the `ALPHA` term), so that path
prices the bare scan alone at **2.05 ns per constraint against `ALPHA = 1`**.
Subtracting it from the no-upper-bound run — 7033 constraints plus ~16,880 probes
in 66.5 µs — leaves **~3.1 ns per probe against `ROW_ALPHA = 4`**. One path
zeroing one term is what makes this a determined two-parameter fit rather than a
blend; (1, 4) should be about (2, 3).

**`CA_RHS_ALPHA`'s two sites disagree 2×, and it is locality, not a missing
`BETA`.** `PERF_FINDINGS` read the 1.8× spread as a missing per-call term. The
per-call durations refute that: `ca_score_rhs_check` takes 7.52 µs per call and
`ca_final_rhs_check` 7.53 µs — while the final site folds *twice* as many entries
(3766 against 1905 per call). Equal time at double the work is a per-item rate
that halves, not a fixed cost. The final check walks variables the resolution
loop has just touched; the gate walks a candidate's colder list. Identical code,
identical instruction count, 2× the cost — the same phenomenon as
`VSEED_EVAL_ALPHA` against `VSEED_PATCH_ALPHA` (5.51 against 14.4 ns for the
identical call, reached in index order versus through a scattered dirty list).
The remedy is to split the constant per site; a `BETA` here would be fitted
against a call-count variation that does not exist.

Both re-fits are queued in item 7 rather than applied here, so that the
diagnostic instrument and the constants it condemns land in separate commits.

## Item 6: the VAC-loop maintenance regions priced (2026-09-08)

Acting on the profile above. The six regions that charged nothing now charge,
and tick coverage goes from **12.0% uncharged to 0.5%** without an upper bound,
9.2–9.7% to **0.8%** with one, and 9.9–10.3% to **2.2%** on `af-synthesis`.

### The shapes

Each region turned out to mix two or three shapes whose ratio moves with the
instance, so none of them takes a single `n · ALPHA + BETA`:

| region | shapes charged |
|---|---|
| `restart` (in `prepare_pass`) | literals popped off the propagated suffix + their column fan-out; or, on the large-restart branch, a dense `O(nc)` slack copy |
| `virtual_base_rebuild` | dense `O(nc)` copy + `O(nv)` seed scan + column fan-out of the seeds that land |
| `virtual_base_update` | per dirty variable + column fan-out of the seeds that change |
| `virtual_seeds` | dense `O(nc)` copy + `O(nv)` array scan (rebuild path); per applied change + column fan-out (patch path) |
| `enqueue_scan` | per constraint visited + per row entry probed |
| `theta_schedule` | `O(nv)` scan |

Column fan-out is priced by the existing `FIX_COLUMN_ALPHA` throughout rather
than re-priced per site, and the dense copy by one new `SLACK_RESTORE_ALPHA` —
which is the `O(num_constraints)` shape item 6a listed as open.

The enqueue scan's row probe `.any(|(j, _)| trail.is_fixed(j))` short-circuits at
the first fixed entry, so the entries it visits are **counted** rather than
derived from row length. Charging `nnz` there would have priced rows never read —
the defect fixed in `score_candidate` earlier the same week.

### The fit

Charged once with every `ALPHA = 1` to read ns/item off the measured rates, then
scaled. Resulting rates, all six inside 0.94–1.26 ns/tick against the 1.0 target:

| region | before | after | R² |
|---|---:|---:|---:|
| `restart` | uncharged | 1.146 | 0.80 |
| `virtual_base_rebuild` | uncharged | 0.968 | 0.05 |
| `virtual_base_update` | uncharged | 0.988 | 0.87 |
| `virtual_seeds` | uncharged | 1.262 | 0.95 |
| `enqueue_scan` | uncharged | 0.993 | 0.50 |
| `theta_schedule` | uncharged | 0.940 | — |

**`VSEED_EVAL_ALPHA` had to be split.** The identical `virtual_seed_value` call
measures **5.51 ns** in the dense rebuild, which walks `0..nv` in index order, and
**14.4 ns** in the sparse update, which reaches the same array through the step's
scattered dirty list — 2.6× for the same work at a different access pattern.
That is the "one constant, one kind of work" rule biting in its subtlest form:
not two different jobs under one name, but one job whose cost is set by how it is
reached. `VSEED_PATCH_ALPHA` now prices the scattered site.

Two cross-checks fell out. `THETA_SCAN_ALPHA` walks the same reduced-cost array
with a different predicate and measures 6.57 against the rebuild's 5.51, which is
the consistency the two constants should have. And the enqueue scan splits into a
1 ns sequential constraint visit against a 4 ns scattered `trail.is_fixed` probe,
the same 4× sequential-versus-scattered ratio.

### The 44 µs/call intercept was a fit artifact

The α=1 measurement showed `prepare_pass` carrying 43.9 µs per call that no item
count explained, which read as a large missing term. It was not. Scoping the
restart block moved 146.590 of `prepare_pass`'s 146.811 ms into `restart`,
leaving 0.222 ms behind: the intercept came from fitting **two branches**
(pop-suffix and dense-restore) as one population, where the branch taken is not a
function of the item count. Splitting a region is the cheaper diagnostic than
inventing a term — and this is the second time this week that reading an R² or an
intercept without splitting first would have produced a wrong constant.

### Cost and verification

Ticks rise as expected, since work that was performed and not counted is now
counted: 1.883 G → 2.223 G (+18.1%) on `problem.lp`, 3.611 G → 4.116 G (+14.0%)
under `--upper-bound 200000`. **Budgets buy correspondingly less work**, on top of
the 2.7× from the previous re-fit; `probe_tick_budget` in
`instances/miplib-2017-interesting.csv` is now stale by ~3.2× cumulative.

`af-synthesis`'s charged-region average also improved as a side effect, 3.26–3.68
→ 2.541 ns/tick, because the newly-charged regions were a larger share of its
uncharged time than of `problem.lp`'s. Item 6a's cross-instance dispersion is
narrower but not gone.

Bounds and stop reasons unchanged on all four regression instances under both
backends — the corpus runs unbudgeted, so constants cannot move it. The stale C++
FFI driver failed loudly on the tick comparison, as designed, and was rebuilt.

### What is left uncharged

0.5% on `problem.lp`: `build_csc`, `dyadic_scan`, `effective_objective`, and the
`solve`/`vac` prologues — one-off setup, not loop work. Stop here; the next
finer split would cost more than it can find.

## Profile refresh: the queue re-checked against the current binary (2026-09-08)

Re-profiling before picking the next `PERF_FINDINGS` item, as that document
instructs. Three interleaved rounds each of `problem.lp --clamp`, the same under
`--upper-bound 200000`, and `af-synthesis`, at load 1.2–1.6 on 12 cores.

**Quote shares, not milliseconds.** Absolute times swung 26% between rounds on
identical work — charged time 2264 / 2806 / 2844 ms, round 1 fastest, the
warm-up effect already recorded above. Region *shares* were stable to ±0.1 pp
across rounds, and the charged-region average reads 1.20–1.51 ns/tick against
the 1.016 the re-fit achieved, which is the load rather than model drift.

### Where the time goes

| region | no ub | ub=200000 | charged? |
|---|---:|---:|---|
| `replay` | **35.1%** | **29.6%** | yes, 4 charge points |
| `propagation` | **22.8%** | **17.5%** | yes, 4 charge points |
| `ept_step_size` | 10.5% | 12.8% | yes |
| `rc_fix_columns` | — | **11.8%** | yes |
| `ca_resolution_loop` (incl. `ca_resolve_one`) | 10.6% | 9.7% | yes |
| `prepare_pass` | 4.7% | 3.4% | **gap** |
| `ca_score_candidate` | 2.6% | 3.0% | yes |
| `ept_apply_step` | 2.1% | 2.5% | yes |
| `virtual_base_rebuild` | 2.1% | 2.2% | **gap** |
| `enqueue_scan` | 2.0% | 0.5% | **gap** |
| `virtual_base_update` | 1.3% | 1.5% | **gap** |
| `theta_schedule` | 0.8% | 0.6% | **gap** |
| `virtual_seeds` (own code) | 0.7% | 0.6% | **gap** |

Gap totals: **12.0%** without an upper bound (12.0/12.2/12.0 across rounds) and
**9.2–9.7%** with one. Item 6's headline 14.0% was stale; 12.0% is what item 6b
already recorded. The five regions it lists are confirmed, and `virtual_seeds`'s
*own* code is a sixth, distinct from the `virtual_base_rebuild` child it names.

Item 4 is confirmed unchanged: `rc_fix_columns` is 11.8% of the ub solve against
the 11.4% recorded. `af-synthesis` still averages 3.26–3.68 ns/tick against
1.20–1.51 on `problem.lp`, so item 6a's cross-instance dispersion is untouched.

### Replay sized

Replay is the largest region on both paths, and item 3's yield-rule bullet is the
only thing in the queue aimed at it. The stats now bound it: **16.7% of replay
calls are unproductive** (260,113 of 1,554,127) without an upper bound and 18.5%
(557,598 of 3,020,748) with one, and `replay_longest_unproductive_streak` is
exactly 256 on both — the fixed drought limit is binding. A perfect yield rule
therefore caps out near 5–6% of total solve time, and realistically well under.
Worth knowing before committing to a trajectory-changing experiment.

### Three charge defects the profile exposed

1. **`rc_fix_columns` region R² is 0.00–0.13** over 1712 occurrences, on 11.8% of
   the ub solve, while its sibling `rc_fix_gate` — the same shaped scan — fits at
   0.83–0.91. Do not call this a missing term yet: the scan covers nearly every
   column on every call, so the regressor may carry almost no variance, which
   produces R² ≈ 0 by construction. Distinguishing the two is one experiment, and
   it should happen *before* item 4 rewrites what that scan reads.
2. **`warm_start_revalidate` charges 30,919 ticks for 11.4–12.1 ms: 369–393
   ns/tick**, consistent across all three rounds. Roughly 370× under-priced, and
   the worst-priced site in the tree by two orders of magnitude. Only 0.2% of the
   ub solve, so this is model honesty, not speed.
3. **`CA_RHS_ALPHA` under-prices its walk and its two sites disagree.**
   `ca_final_rhs_check` reads 1.70 (no ub) / 2.52 (ub) ns/tick; `ca_score_rhs_check`
   reads 3.16 / 4.45. Same function, same constant, 1.8× apart — and the gate's
   calls carry about half the entries of the final check's, which points at a
   missing per-call term rather than a mis-scaled `ALPHA`.

`ca_resolution_loop` also still has the lowest region R² of any major region
(0.55–0.74), and `ca_trail_scan`'s work fit returns wildly unstable ns/call
across rounds (−61,550, +8,915, +132,814). The missing-term diagnosis in item 6a
stands.

### `vac-calibrate` cannot flag any of this

None of the three defects above produced a warning; the ub run's only verdict was
`Coverage OK: uncharged wall time 9.2% within threshold 10.0%`. Three structural
blind spots, all in the tool rather than the data:

- **No rate check exists anywhere.** `ok: r2 >= threshold` is the only status a
  charge point can get, and the span report tests only the aggregate gap
  fraction. `ns/tick` is printed everywhere and compared to nothing — the single
  number the whole model is fitted to is never asserted.
- **The one check that does run is noise-dominated**, exactly as this notebook
  already established for the per-charge-point regression: 16 of 19 charge points
  WARN, most at R² ≈ 0, including well-formed charges like `constraint_prop`. A
  table that cries wolf on 84% of its rows is a table nobody reads, which is how
  a 370 ns/tick region passes unnoticed.
- **A single-occurrence region cannot be fitted at all**, so it escapes even that
  check. `warm_start_revalidate` is called once per solve.

The fix is to flag on *rate*, using the region fit rather than the charge-point
one, above a minimum self-time so small regions do not spam. Queued in
`PERF_FINDINGS.md` beside the cross-trace dispersion item, which is the same
class of defect: the tool reports the number and never judges it.

## The knapsack's gate priced a step, not a bound (2026-09-10)

A design discussion asked a plain question. A row that VAC's fixings have
reduced to `x_1 + ... + x_10 >= 9`, every literal costing `theta/2`, cannot be
satisfied for less than `4.5*theta`. Why does nothing fire on it?

**Because the threshold gate compared a price against theta while the bound at
stake is a price times a residual.** `y_c` is the marginal cost of covering one
more unit, equivalently the largest elementary-projection step the row admits
on its own: raising the multiplier by `t` drops every literal's reduced cost by
`t*a_j`, so node consistency caps `t` at the cheapest ratio, and the bound the
step banks is `t * l'`. On the example the price is `theta/2` and the bound
`9 * theta/2`, and `lp_active = y_c > theta` shut the conflict out. The gate was
not wrong for the forcings it also covered — those are integer deductions that
land on the trail as conflict-analysis reasons — but it was the wrong shape for
the conflict, which only raises a multiplier and so stays inside
`delta_zero <= LP_opt`.

The gate now splits. Forcings keep `y_c > theta`; the conflict adds
`(y_c - rc_slack) * residual >= theta` for rows with a positive residual. The
residual condition is not cosmetic: a satisfied row yields `R <= 0` and conflict
analysis aborts on it, which is what the original gate was suppressing when it
was introduced as "do not mark a conflict for objective < theta".

**On the corpus this changed nothing, because the conflict never reaches the
gate.** Bit-identical bounds on all 22 regression entries, both backends.
Instrumenting the call site said why: over 414,765 knapsack solves inside theta
levels on `af-synthesis-stb-50-200-5`, `y_c > rc_slack` was true **zero** times.
The test that blocks it sits one line earlier than the one that was fixed, and
the reason is structural — F∅IC leaves every row priced at its own single-row
optimum, and the dual reconstruction caps `y_c` at `rc_slack` on the fallback
path by construction.

The distribution of those solves said something more useful:

| `y_c` | `rc_slack` | residual | solves |
|---|---|---:|---:|
| 0 | 0 | −1 | 343,910 |
| 0 | 0 | 1 | 42,837 |
| 0 | 0 | 0 | 27,981 |
| anything else | | | 37 |

**414,728 of 414,765 solves gather a row, sort it and scan it to return zero.**
Those rows have free literals costing nothing that already cover what is left to
cover, so the greedy fill never reaches a priced item.

### Skipping the solve that cannot deduce anything

That is decidable without the sort. If the free literals of transformed cost
`<= 0` carry total weight at least the transformed residual, the fill stops
among them and `y_c <= rc_slack` on every path out of the solver — so the
conflict test `y_c > rc_slack` fails, and with `rc_slack <= theta` so does the
forcing gate. `knapsack_is_inert` checks exactly that in one pass over the row,
ahead of the gather, and answers `false` on any overflow: a skipped row has to
be provably inert, not probably. Equality rows are excluded, since they price
slack as infinite and `rc_slack` does not cap their dual. The pass is traced as
`knapsack_inert` and charged `KNAPSACK_INERT_ALPHA` per row entry; the constant
is set by analogy with the greedy fill rather than fitted, which the current
ns/tick spread makes harmless.

Median `SolveStats::elapsed` over 15 interleaved runs pinned to one core, range
in brackets, dyadic backend. That timer covers `solve()` only, so parsing and
decompression are out of it:

| instance | baseline | with the skip | |
|---|---:|---:|---:|
| `af-synthesis-stb-50-200-5` | 2.109 s [2.011–2.218] | 1.588 s [1.523–1.712] | **1.33×** |
| `judgment-aggregation-kemeny-00043` | 3.874 s [3.687–4.528] | 3.959 s [3.732–4.462] | 0.98× |
| `problem.lp` | 2.443 s [2.398–2.562] | 2.477 s [2.395–2.596] | 0.99× |
| `problem.lp --upper-bound 200000` | 5.014 s [4.849–5.689] | 5.051 s [4.865–5.393] | 0.99× |

Bounds bit-identical on both regression manifests. **Only `af-synthesis`
separates** — its two ranges are disjoint; the other three overlap almost
entirely and are a wash, if anything a hair negative, which is what a pre-pass
that reads a row and then runs the solve anyway ought to cost. The spread
matches the fully-fixed-row skip already in the split knapsack propagator, which
takes 80–99% of the calls on `problem` and `judgment` and leaves the new test
little to remove there; on `af-synthesis` the calls that survived it were nearly
all inert.

A first pass measured whole-process cycles under `perf stat` instead, and read
1.03× and 1.01× on `problem` and `judgment` — wins, where the solver-only timer
shows a wash. Parsing and decompression are a large share of those processes and
dilute everything in them: **`perf stat` on the whole binary is the wrong
instrument for a change inside the solve loop.**

### Where the knapsack step is active at all: MIPLIB, not MaxSAT

The clause corpus turned out to be the wrong place to have been looking. Over
the 95 MIPLIB-2017 instances that complete VAC (`instances/miplib-2017-interesting.csv`,
`--clamp --debug`), **13 show any knapsack activity at all and 82 show none**:

| instance | knapsack forcings | LP-dual conflicts | conflicts |
|---|---:|---:|---:|
| `air04` | 0 | 17 | 5,018 |
| `air05` | 0 | 15 | 466 |
| `air03` | 0 | 12 | 362 |
| `t1722` | 0 | 11 | 239 |
| `nw04` | 0 | 9 | 34 |
| `t1717` | 0 | 4 | 189 |
| `n2seq36q` | 0 | 1 | 3 |
| `n3seq24` | 0 | 1 | 1 |
| `netdiversion` | 53 | 0 | 176 |
| `n3div36` | 24 | 0 | 4 |
| `wnq-n100-mw99-14` | 23 | 0 | 28 |
| `supportcase10` | 21 | 0 | 9 |
| `f2000` | 4 | 0 | 115 |

**The LP-dual conflicts cluster on set partitioning** — `air03`/`air04`/`air05`
and `nw04` are equality-row instances, and an equality row passes no slack price
to the knapsack, so nothing caps `y_c` at the row's own multiplier. That is the
structural reason the MaxSAT corpus sees none: its rows are inequalities, and
the dual reconstruction caps `y_c` at `rc_slack` on the fallback path.

### Removing the step entirely

`--no-knapsack` (`Solver::set_knapsack_propagation`) leaves bound consistency as
the only propagator. The expectation was that nothing is lost, only deferred: a
row the knapsack prices above the threshold fails bound consistency once theta
has fallen far enough to fix its cheap literals away.

**Half right.** The deferral is visible and often free — same bound, more theta
levels: `air03` 20→30, `air04` 26→43, `t1722` 15→26, `netdiversion` 14→19. But
the loop stops on a theta level that gains no more than the tolerance, so a
deferred conflict is sometimes a conflict never reached, and taking a different
route sometimes lands somewhere better. Both happen:

Bounds, and the cost of keeping the step, over the 13 active instances. Times
are median `SolveStats::elapsed` over 9 interleaved runs on one pinned core;
the last two columns are with/without, so above 1 means the step costs:

| instance | bound with | bound without | theta levels | ticks | time |
|---|---:|---:|---:|---:|---:|
| `n2seq36q` | **6400** | 5600 | 10 → 9 | 1.13 | 1.09 |
| `n3seq24` | **6400** | 5600 | 11 → 10 | 1.09 | 1.02 |
| `nw04` | **5866** | 5834 | 14 → 21 | 1.21 | 1.28 |
| `wnq-n100-mw99-14` | **173.213** | 172.472 | 15 → 15 | 1.07 | 1.26 |
| `air05` | 23908.189 | **24043.052** | 17 → 41 | 0.71 | 0.75 |
| `t1717` | 110789.750 | **110802.250** | 15 → 18 | 1.14 | 1.17 |
| `air03` | same | same | 20 → 30 | 0.99 | 0.99 |
| `air04` | same | same | 26 → 43 | 1.00 | 1.01 |
| `t1722` | same | same | 15 → 26 | 1.05 | 1.13 |
| `netdiversion` | same | same | 14 → 19 | 1.00 | 1.04 |
| `n3div36` | same | same | 13 → 13 | 1.29 | 1.22 |
| `supportcase10` | same | same | 14 → 14 | 1.10 | 1.34 |
| `f2000` | same | same | 12 → 12 | 1.01 | 1.06 |

Ticks and time agree in sign everywhere here but not in size:
`supportcase10` reads 1.10 in ticks and 1.34 in time, `wnq-n100-mw99-14` 1.07
against 1.26. The tick figure is the deterministic one and the right thing to
put in a budget; it is not the right thing to decide a design question with.

So the step is **not a pure accelerator, and it is not free either**. Four
instances lose bound without it, two gain, seven are unchanged; keeping it costs
up to 1.34× of the solve on the instances where it does anything, and 1.81× on
`af-synthesis`, where it does nothing at all. That is a real trade rather than a
free win, and which way it falls is not something this corpus predicts: the
instances that need it and the instances it merely taxes look alike from
outside.

On the MaxSAT trio it earns nothing whatever — identical bound and identical
theta-level count with and without — and on one of them it is far from free:

| instance | ticks with/without | time with/without | |
|---|---:|---:|---:|
| `af-synthesis-stb-50-200-5` | 730.3 M / 656.3 M = 1.11 | 1.583 s / 0.877 s | **1.81×** |
| `judgment-aggregation-kemeny-00043` | 3941.0 M / 3790.8 M = 1.04 | 4.018 s / 3.750 s | 1.07× |
| `problem.lp` | 2222.5 M / 2140.0 M = 1.04 | 2.328 s / 2.126 s | 1.10× |

**The tick model badly underprices this path on `af-synthesis`**: 1.11× of the
ticks, 1.81× of the time. That is the same instance already recorded at 2.9
ns/tick against `problem.lp`'s 1.25 — its propagation is memory-bound, and the
knapsack queue traffic and the scattered reads behind it are exactly the work a
per-item constant cannot see. Taken with the baseline above, turning the step
off entirely is **2.40×** on `af-synthesis` (2.109 s → 0.877 s) for no bound at
all, where the inert pre-pass alone bought 1.33×: what costs the time there is
not the solve the pre-pass removes but the queue that carries the rows to it.
This is the first instance to fall visibly outside the ns/tick band since the
budget was parked as good enough, and it is the trigger that section named.

### Two new corpora, and what they said about switching the step off

(Superseded for MaxSAT 2024 since ed3de2ec: see "The knapsack step on the
cluster corpora" below.)

The MaxSAT trio and the 13 active MIPLIB rows are too thin to decide whether the
knapsack step earns its keep, and both under-represent non-unit coefficients. Two
larger corpora were built (`scripts/opb2lp.py`, `scripts/wcnf2lp.py`; symlinked
into the tree as `pb-lp/` and `maxsat-2024-lp/`, and **not** in the repository —
they are 715 MB):

- **Pseudo-Boolean evaluation, 413 instances.** PB26's archives are linked from
  its page but 404; PB25's `selected-PB25.tar` is the latest that serves. The
  `OPT-LIN` categories only (`DEC-*` has no objective, `*-NLC` has product terms),
  filtered to `intsize <= 24` bits, which drops the whole above-64-bit tail.
- **MaxSAT evaluation 2024, 510 instances**, everything under 50 MB uncompressed.
  Solve times: median 0.139 s, p75 0.945 s, p90 5.6 s, p99 84 s, max 163 s — a
  quarter of the set runs long enough to time properly, where 297 of the 413 PB
  instances finish under 50 ms.

The question put to them was a proposed heuristic: switch the knapsack off when
the constraints have unit coefficients and a unit right-hand side. **It is
exactly backwards.** Classifying rows in the frame the solver actually sees
(weight `|a_j|`, requirement `rhs + sum_{a_j<0} |a_j|`, so a clause with negated
literals still counts as a clause), across the PB corpus:

| | LP-dual conflict fires | knapsack forcing fires |
|---|---:|---:|
| every row a clause (134 instances) | **0** | 9 |
| some non-clause row (279) | 10 | 18 |

The LP-dual *conflict* is provably dead on a clause row — with all weights one
and a requirement of one the knapsack dual is `min_j c_j`, which is the
single-literal projection `rc_slack` already carries, so `y_c > rc_slack` cannot
hold. That part of the heuristic is sound and is already subsumed by the inert
pre-pass. But the *forcing* gate is a different deduction and fires on clause
rows perfectly happily, and it is where the value is:

| | identical bound | higher with the step | lower with the step |
|---|---:|---:|---:|
| PB25, 413 instances | 396 | 12 | 5 |
| MaxSAT 2024, 510 instances (all clause rows) | 459 | **43** | 5 |

and the MaxSAT gains are an order of magnitude larger than anything PB produced:
`+15.8%` (`pseudoBoolean_factor-size=9-P=83-Q=367`), `+15.6%`, `+15.2%`, `+13.0%`
(`RBAC_role_smallcomp_multiple`), `+7.7%`, `+5.9%` (`planning_driverlog05cc`),
`+5.1%` (`af-synthesis_stb_50_160_5`), against a worst loss of `-13.9%` on one
`RBAC_role_smallcomp` row. So the heuristic would forfeit the largest bound gains
in the study on precisely the corpus this solver exists for. **Dropped.**

The price of keeping the step, median of 3–5 interleaved runs on one pinned core,
counting only instances whose bound *and* theta-level count are unchanged, so the
ratio is pure overhead:

| corpus | n | min | median | p90 | max |
|---|---:|---:|---:|---:|---:|
| PB25, 40 slowest | 25 | 0.911 | **1.051** | 1.081 | 1.171 |
| MaxSAT 2024, 45 slowest | 35 | 0.899 | **1.067** | 1.548 | 1.847 |

Around 5–7% in the middle, with a tail that is one family at a time (`CSG*` at
1.55–1.85×, none of it earning anything).

### Preprocessing is why `af-synthesis` looks like pure overhead

The corpus `af-synthesis-stb-50-200-5.lp.xz` is a *preprocessed* form of the 2024
instance `af-synthesis_wt-af-synthesis_stb_50_200_5`. Both forms, same harness:

| | bound with / without | theta levels with → without | time with / without |
|---|---|---:|---:|
| preprocessed (corpus) | 10388.9 / 10388.9 | 22 → **22** | 2.154 s / 1.141 s = **1.89×** |
| raw (converted) | 8583.4 / 8583.4 | 14 → **21** | 1.431 s / 1.280 s = **1.12×** |

Same verdict on the bound, opposite reading of the step. On the raw instance the
knapsack is worth seven theta levels for 12% of the time; on the preprocessed one
it changes the schedule by nothing and costs 89%. Preprocessing has already
extracted what the step would have found, and the step then keeps paying to
re-derive it. `af-synthesis` is therefore the *worst* case for the knapsack, not
the typical one, and any conclusion drawn from it alone will overstate the cost.
(The two LPs differ in their optimum, so they are different relaxations, not two
encodings of one.)

### A parallel sweep cannot measure a timeout

The 510-instance sweep ran six-way and reported three `RBAC_role_domino`
instances timing out at 180 s with the step and finishing without it. That was an
artifact: contention inflates every run about 1.6×, enough to push the slower
configuration over the wall. Re-run on one pinned core, **all six converge**
`VAC-consistent`:

| instance | time with / without | bound with / without | theta | VAC iterations | ticks |
|---|---:|---:|---:|---:|---:|
| `role_domino_0.5_6` | 177.9 s / 37.3 s = 4.8× | **32993.5** / 32560.1 | 24 / 19 | 641 / 296 | 31.6 G / 13.9 G |
| `role_domino_0.5_7` | 133.0 s / 37.9 s = 3.5× | **32773.3** / 32367.3 | 20 / 21 | 505 / 294 | 25.2 G / 14.4 G |
| `role_domino_0.7_7` | 124.2 s / 26.5 s = 4.7× | **21742.2** / 20949.1 | 18 / 19 | 549 / 311 | 23.7 G / 12.4 G |

The cost is not per-iteration overhead: the step roughly *doubles* the VAC
iteration count (641 against 296) as well as the ticks, at a comparable ns/tick.
It finds more work, it does not merely do the same work more slowly. Timed
against each other rather than at convergence the gap is far smaller — the
knapsack run passes the other's *final* bound at 39.1 s, 44.6 s and 62.0 s
against 37.3 s, 37.9 s and 26.5 s — and then spends the remaining two thirds of
its run climbing 1.3–3.8% above it. Under an anytime budget the two are close.

**Never read a timeout off a parallel sweep.** Use one for bounds, which are
deterministic, and re-measure anything time-shaped on a quiet pinned core.

### What this does not settle

The gate fix is still unexercised code. The PB corpus supplies what the MaxSAT
one could not — 279 instances carrying non-clause rows, and 10 of them raising
LP-dual conflicts — but the conflicts that fire there pass the *price* test, so
the product disjunct has yet to be the reason for a single one. The case to look
for remains a row that fixings have made narrow and demanding: most of its
coverage fixed away, several units still required. That is a bound-quality
question rather than a speed one, so it is recorded here and not in
`PERF_FINDINGS.md`.

What the two corpora do settle is that **the step is worth keeping**. It is not
the free accelerator it was taken for, and it is not the dead weight
`af-synthesis` made it look like either; it is a real trade that falls in its
favour 55 times against 10 across 923 instances, at a median 5–7% of solve time.
The open question is no longer *whether* to run it but *where*: the pre-pass aims
at not paying for it on rows that cannot use it, and so does the enqueue-time
filter in the next entry.


## Filtering the knapsack queue at enqueue, and why the queue was not the cost (2026-09-10)

Was `PERF_FINDINGS` item 1, now deleted. The dequeue-time pre-pass rejects almost
every row it is handed, and the item's premise was that the queue carrying those
rows to a rejected solve is where the time goes. That premise is wrong on
clause-heavy inputs, and finding out cost most of the work recorded here. The
filter landed anyway, on the strength of the corpora where it does pay.

### What landed

`propagate_bounds_split_with_buffers` now consults
`knapsack_enqueue_is_pointless` before offering a row, and declines to offer one
it can rule out. The test is constant time and never walks the row:

- fully fixed (`lhs_max == 0 && lhs_min == 0`), or requirement already met, from
  the incremental slack alone. `need = residual − lhs_min` is the requirement in
  the knapsack's transformed frame and `ConstraintSlack` already carries both
  terms, so it costs no scan;
- otherwise, a cached *witness* — the position of one free literal whose weight
  covers `need` on its own — re-validated against the current trail and reduced
  costs by `ConstraintMatrix::row_entry`.

The witness comes from `knapsack_is_inert`, the dequeue pre-pass, which walks the
row regardless: it now tracks the widest free literal it passes and reports it
through an out-parameter. So a row is filtered from its *second* offer onward and
nothing scans a row twice.

Declining an offer is sound because within a propagation pass `ReducedCosts` is
immutable and theta is fixed, so only the trail moves — and `apply_forcings`
enqueues every *other* row containing a variable it fixes, while the row itself
is enqueued after its own forcings land. A row that becomes able to deduce is
always re-offered. Every path that cannot prove inertness admits the row,
arithmetic that does not fit included.

### What it is worth

180 instances, medians of three interleaved runs pinned to one core. **The bound
and the theta-level count are identical on every one**, and both regression
manifests matched without re-pinning on both backends.

| corpus | n | total | median | range | faster / slower |
|---|---:|---:|---:|---|---:|
| MaxSAT 2024 | 45 | 124.4 s → 124.6 s (0.999×) | 0.978 | 0.849–1.243 | 13 / 23 |
| PB25 | 40 | 43.8 s → 43.0 s (1.017×) | 1.023 | 0.940–1.253 | 22 / 5 |
| MIPLIB 2017 | 95 | 25.5 s → 24.7 s (1.033×) | 1.000 | 0.928–1.333 | 22 / 6 |

The MaxSAT column splits cleanly on the **tick ratio**, which is the honest
measure of whether the filter removed solver work rather than merely queue
traffic:

| tick ratio | families | wall |
|---|---|---|
| ≥ 1.018 | CSG (×6), af-synthesis (×2), haplotyping | 1.02–1.24 |
| ≈ 1.000–1.005 | upgradeability, css-refactoring, causal-discovery, judgment-aggregation, synplicate | 0.85–1.03 |

So it is a redistribution, not a free win: it buys 6–24% where rows reach the
pre-pass scan and costs 5–11% where they do not. It was kept for the PB and
MIPLIB gains, with the MaxSAT wash understood and recorded.

### The premise, falsified

Instrumenting the verdict showed the filter rejecting **93–100% of offers on
every instance measured, losers included**. On
`maxsat-2024-lp/upgradeability_wt-rand196_l2` it rejects 97.8% of 60,829,823
offers — nearly all the queue traffic the item wanted gone — and the instance
still runs 9% slower.

`perf stat` on that instance, baseline against the filter:

| | cycles | instructions | cache-misses |
|---|---:|---:|---:|
| baseline | 11.85 G | 25.46 G | 25.95 M |
| filter | 13.13 G | 27.15 G | 41.30 M |

About 28 extra instructions and 0.25 extra cache misses per offer. The whole
enqueue path is only **~130 cycles per offer** on a clause-heavy input, so any
per-offer test at all is several percent — and a fully-fixed row is rejected at
dequeue in three reads, so filtering it there was never expensive. The queue is
cheap. What is expensive is the pre-pass *scan*, and only rows that reach it are
worth intercepting.

### Three discriminators that do not predict the sign

Each was implemented as a self-disabling sample and measured; each traded one
extreme for the other, and all three were reverted.

| rule | `rand196_l2` (loses 0.909) | `ebay` (loses 0.885) | CSG (gains 1.190) | `wnq_12` (gains 1.154) |
|---|---:|---:|---:|---:|
| rejections backed by a witness | 6.9% | 15.3% | 46.1% | **0.0%** |
| rejections that saved a scan | 47.1% | **76.6%** | 72.4% | **7.5%** |
| entries saved per offer | low | low | **low** | high |

The first two are anti-correlated at the extremes: `ebay` saves a scan on 76.6%
of its rejections and loses 11%, while `wnq_12` does so on 7.5% and gains 15%.
The third is the principled one — the saving is the *length* of the row scan
avoided, the cost is per offer, so only entries per offer compares them — and it
recovers every loser (0.909 → 0.992, 0.885 → 0.973, 0.922 → 0.982) but switches
off CSG, which gains 19% while saving too few entries per offer to stay on.

**Lesson: a per-offer test on a path this cheap has no adaptive rule to hide
behind.** Every signal available at enqueue time is a proxy for work that has not
happened yet, and the three natural proxies each misread one of the two regimes.
Do not re-derive them.

### Also tried, and worse

- **Rescanning the row at enqueue** when the cached witness did not hold. It paid
  for a full scan on exactly the rows it then admitted, and the dequeue pre-pass
  scanned them again: 0.989× over 26 MaxSAT instances, worst 0.829. Replaced by
  taking the witness from the pre-pass, which walks the row anyway.
- **Reading the witness before the state gates**, on the theory that the cheapest
  discriminator should come first. Worse on every instance measured (the PB
  winner fell from 1.156 to 0.960): most rejections come from the state gates, so
  moving them behind a memory read costs more than it saves. This also refuted
  the gate reads being the expense, which is what sent the investigation to
  `perf`.
- **`InertScan` as a returned struct** rather than an out-parameter. A wash
  (0.983/0.994/0.988/0.971/0.967 against 0.978/1.014/0.949/0.960/0.973), so the
  ~2% cost of tracking the widest free literal is inherent to the tracking, not
  to the return type. The out-parameter was kept for the plain `bool` return.

### Measurement notes

Two runs had to be thrown away and redone. One ran two copies of the sweep
concurrently against the same output file, both pinned to the same core — the
script now takes an `flock`. Another had `cargo build` running beside it and read
the baseline 15% slow. A third was contaminated by an unrelated desktop process
holding 46% of a core. **Rebuild every binary before the first timing run, then
touch nothing until the last one lands.**


## Reduced-cost fixing: an `f64` pre-filter, and the upper-bound path priced (2026-07-25)

Two items landed together, deliberately: `PERF_FINDINGS` item 4 (make the
per-column fixing decision cheaper) and item 6b (charge the region at all). The
charge had to come second so the constant would price the scan as it *is*, not
as it was.

### The pre-filter

Per-column, the scan cost about 37 cycles, and none of it was loop overhead: it
was one `FixTest::fixable`, a `Dyadic` comparison that widens both significands
to `u128` and shifts by a `leading_zeros`-guarded distance. Two such comparisons
ran per column, in fact — one for the fixing test, one to re-tighten the gate
bound.

Both are now decided in floating point. `Scalar` grew `abs_upper_f64` (an `f64`
at or above `|self|`) and `lower_f64` (at or below `self`); the scan compares a
rounded-**up** reduced-cost magnitude against a rounded-**down** threshold.
Both roundings point away from firing, so the filter can only ever *fail* to
reject — every column it does not reject still gets the exact comparison, and
the fixings, and their order, are exactly those of the unfiltered scan. The run
is bit-identical.

The conversion is exact enough to be cheap because a canonical `Dyadic` is
confined to `-62 ≤ exp < 63` (`from_parts` rejects a smaller exponent, and
`base · 2^exp` must fit an `i64`). So `2^exp` is always a normal `f64`, the
scaling is exact, the only rounding is `i64 → f64` on the significand, and one
`next_up` dominates it. No infinity or underflow case exists to handle, and the
power of two is built from its exponent field rather than by calling `exp2`.

Two consequences worth noting:

- The gate bound is now an `f64` over-estimate rather than an exact scalar, so
  it is very slightly weaker: it can let through a scan an exact bound would
  have skipped. That scan then fixes nothing. Worth it — the exact version cost
  a `Dyadic` comparison per column to maintain.
- The bound tracks `|rc(j)|` rather than `rc_fix_magnitude(j)`. It dominates all
  three of that function's branches, needs neither the crisp assignment nor a
  branch, and — unlike a cached crisp-aware magnitude — stays valid as the
  closure forces further literals.

`FixTest` became an enum in the process. It had been eagerly building the
rational fallback context (`to_r` plus a `Ratio<i64>` subtraction, i128 gcd and
all) on every construction, for a branch the common integer-`ub` case never
reads. That is once per EPT step: 400 ns × 1712 steps on `problem.lp`. The
`Native`/`Exact` split makes the fallback's cost fall where it is used, and
makes the region's per-call cost small enough to stop distorting the fit.

**Measured**, `problem.lp --upper-bound 200000`, dyadic, 10 runs each:
5.530 s ± 0.084 → **4.480 s ± 0.098, 1.23× faster**. Per column, 7.4 ns
unfiltered (`rc_fix_scan`, which has no filter, measured independently) against
3.34 ns filtered. Bounds unchanged on both backends, with and without an upper
bound.

### The charge points

| constant | prices | fitted |
|---|---|---:|
| `RC_FIX_GATE_ALPHA` / `_BETA` | per dirty variable folded into the gate bound; per step to build the threshold | 2 / 16 |
| `RC_FIX_COLUMN_ALPHA` | per column tested after a step | 3 |
| `RC_FIX_FULL_ALPHA` | per column in the unfiltered root / post-F∅IC scan | 7 |

`RC_FIX_GATE_BETA` is **not** identified by the fit: every step folds thousands
of dirty variables, so the items-per-call ratio barely varies and only the sum
of the two terms is determined — `vac-calibrate` correctly declines to report
two coefficients. It is priced from what the threshold construction does rather
than read off a regression, and it is negligible either way (0.2% of the
region's ticks).

Upper-bound coverage: **33.2% uncharged → 9.1%**, with all three new regions
reading 1.11–1.22 ns/tick against a charged-region average of 1.275. The no-ub
path is untouched at 12.0% and 1.185 ns/tick.

### What is left

`rc_fix_columns` is still 11.4% of the upper-bound solve, but it is no longer a
*decision* cost — at 3.34 ns per column against a 16-byte reduced cost it is a
streaming cost, and the next lever would be narrowing what the scan reads (a
parallel array of `f64` magnitudes is 8 bytes, `f32` 4) rather than making the
comparison cheaper. That trades the no-new-state property this change kept, so
it needs its own justification. Its R² is ~0.01, which says nothing bad: the
column count barely varies across steps, so there is no variation for the fit to
explain.

## Tick coverage measurement (2026-07-25)

Ticks had drifted out of step with wall time, and `vac-calibrate` could not say
why: it regressed wall time against tick amount *per charge point*, so it only
ever observed code that charges. Code charging nothing is invisible to that
analysis no matter how badly it distorts the total. Recalibrating the constants
in `src/ticks.rs` cannot fix a total whose error comes from work that is never
counted.

The trace had the same blind spot by construction. `charge_span!` records a
Perfetto *instant*, which has no width; the old tool paired each instant with
the interval since the previous one, so every nanosecond between two charges was
attributed to the later charge and the sum was the whole run by definition. No
arrangement of instants can distinguish counted from uncounted time.

### Duration slices

`trace_scope!` was added alongside `charge_span!`. It opens a Perfetto slice
(`TYPE_SLICE_BEGIN` / `TYPE_SLICE_END`) via a guard whose `Drop` closes it, so
the nesting stays balanced across `finish!` returns, `break`, and `continue` —
all of which the VAC loop uses. Regions were marked in `solve_impl` and along
the VAC loop (`vac`, `theta_level`, `vac_pass`, `prepare_pass`, `propagation`,
`conflict_analysis`, `ept_step_size`, `ept_apply_step`, `replay`,
`virtual_seeds`, `enqueue_scan`, `theta_schedule`, `foic_pass`, `build_csc`,
`dyadic_scan`). The three remaining raw `ticks.charge` calls (replay batch,
replay collect, matrix fold) were routed through `charge_span!` so the traced
charges account for every tick charged.

`vac-calibrate` builds the span tree, subtracts nested children from each
region's total to get its **self time**, and attributes each charge instant to
the innermost region enclosing it. Self time in a region with no charge is a
**gap**. It also fits each region's duration against the ticks charged inside it
across occurrences, which is what separates a mis-scaled constant from a charge
formula missing a term. The correlation report is unchanged except that slice boundaries are
excluded from it and wall-time deltas are no longer computed across two traces'
independent clocks.

Cost when no trace is installed: two relaxed atomic loads per region. Measured
old-versus-new on `problem.lp` in an old/new/old/new sandwich (12 runs each,
quiesced): 2.159 s, 2.217 s, 2.198 s, 2.190 s. The first position is
consistently the fastest for either binary, so the difference is machine
warm-up, not the instrumentation. Bounds are bit-identical; the regression suite
passes unchanged.

### First measurement (`problem.lp`, dyadic, converged)

Of 1998 ms of traced solve time, 81.3% is inside a region that charges ticks and
18.7% is not. The uncharged regions, largest first:

| region | self time | share of solve |
|---|---:|---:|
| `vac_pass/prepare_pass` | 104.6 ms | 5.2% |
| `ca_score_candidate` | 69.9 ms | 3.5% |
| `virtual_seeds/virtual_base_rebuild` | 51.6 ms | 2.6% |
| `vac_pass/enqueue_scan` | 46.6 ms | 2.3% |
| `vac_pass/virtual_base_update` | 31.7 ms | 1.6% |
| `theta_level/theta_schedule` | 19.5 ms | 1.0% |
| `conflict_analysis` (own code) | 18.2 ms | 0.9% |

**Coverage is a lower bound on uncounted time, and improves as regions get
finer.** The first run marked conflict analysis as one region: it charged ticks,
so all 331 ms counted as charged and the gap read 14.1%. Splitting it into
`ca_score_candidate` and `ca_resolution_loop` moved 88 ms into the gap and the
figure rose to 18.7%. A region is credited as charged if it charges anything at
all, so any coarse region hides uncharged work inside itself. Never read the
charged fraction as an achievement; read the gap as "at least this much".

The per-region rates are the larger finding. Across the charged regions the
average is 3.27 ns/tick, but the spread within them is about 15×:

| region | self time | self ticks | ns/tick | R² |
|---|---:|---:|---:|---:|
| `propagation` | 474.6 ms | 269,660,204 | 1.76 | 0.65 |
| `replay` | 542.5 ms | 161,622,895 | 3.36 | 0.91 |
| `ept_step_size` | 250.4 ms | 36,519,254 | 6.86 | 0.83 |
| `foic_pass` | 31.5 ms | 4,599,400 | 6.85 | 0.00 |
| `ept_apply_step` | 49.6 ms | 5,383,132 | 9.21 | 0.95 |
| `ca_resolution_loop` | 240.5 ms | 9,134,212 | 26.33 | 0.69 |

The R² column is a second regression the instant-based one cannot perform: it
fits each region's *measured duration* against the ticks charged inside it,
across the region's occurrences. The per-charge-point R² pairs each instant with
the interval since the previous instant, and at millions of events a few
nanoseconds apart those intervals are mostly timer noise — which is why
`constraint_prop` scores 0.0000 there despite being a well-formed charge. A
region has a real width, so its fit separates the two failure modes: high R²
with an off-average rate means the formula has the right shape and a mis-scaled
constant, and low R² means the formula is missing a term.

### Where conflict analysis actually diverges

Conflict analysis charges `RESOLUTION_ALPHA * nnz + RESOLUTION_BETA` (3, 5) once
per resolution, about 143 ticks each over 63,881 resolutions. Its span breaks
down as three separate defects, only one of which is a constant:

1. **Scale.** The resolution loop runs at 26.33 ns/tick against propagation's
   1.76, so a row entry costs about 82 ns of real time in resolution and 3.6 ns
   in propagation, while being charged only 1.5× more (`ALPHA` 3 against 2).
   Resolution does dyadic multiply-add per entry where propagation does integer
   slack arithmetic, so a large constant factor is expected; roughly 15× is not.
2. **A missing term.** R² = 0.69 leaves real variance unexplained. The loop is
   `for j in trail.iter_rev_above(*wall)`, which walks *every* trail entry above
   the wall and charges only for those with a non-zero direction coefficient, so
   its cost carries a term in trail length that no charge counts. `mark_reason`
   also rescans the reason row inside the loop. This is a shape defect: no value
   of `RESOLUTION_ALPHA` fixes it. Charging the scan itself would confirm it.
3. **Uncharged neighbours.** 88 ms — 27% of conflict analysis — is in
   `score_candidate` (two calls per analysis, each scanning the accumulated
   direction's dirty support and sorting breakpoints) and the marking/selection
   tail. Both scale with the direction's support rather than with any reason
   row, so neither belongs in a per-resolution charge.

`ca_snapshot` never appears in the tree on this instance: `score_first` is always
`None`, so the pre-resolution candidate is never a direction here and the
runner-up snapshot is never taken. Worth knowing before optimising that path.

## Cross-instance tick error: missing cost shapes, not a mispriced one (2026-07-25)

The re-fit below left one defect standing: the same binary reads ~1 ns/tick on
`problem.lp` and ~3.9 on `af-synthesis`. Hypothesis tested here — the cost model
prices iterating a row but not *reaching* it, so instances with many short rows
are undercharged. The two calibration instances sit at opposite ends of that
spectrum (`problem.lp`: 7,033 rows of mean length 46; `af-synthesis`: 432,096
rows of mean length 4.4), which makes a fixed-per-row term identifiable.

### The probe

`bc_closure_rebuild` is the only region that charges nothing but constraint
scanning — no knapsack, no replay — and it sweeps every row exactly once:

| instance | slack checks | row scans | entries | self time |
|---|---:|---:|---:|---:|
| `af-synthesis` | 432,096 | **0** | 0 | 13.656 ms |
| `problem` | 7,033 | 7,033 | 323,505 | 0.881 ms |
| `kemeny` | 1,572,864 | 1,572,864 | 5,242,880 | 145.744 ms |

`af-synthesis`'s root closure ran **zero** forcing scans — the slack test skipped
every one — which isolates the per-constraint cost with no row touched at all:
**31.6 ns**, charged 8 ticks.

### Holdouts

A two-term model (fixed per constraint + per entry) fitted on `problem` +
`af-synthesis` predicts `kemeny` at 60.4 ms against 145.7 ms measured — **2.41×
low**. Two terms are not enough: a slack check and a row pull-in are *separately
skippable*, so their ratio moves with the instance and no single constant prices
both. Adding a row pull-in term fits all three (31.6 / 58.5 / 0.76 ns), but that
system is exactly determined and hence unvalidated.

The real validation came from a disjoint region. `foic_pass` (knapsack + F∅IC,
no closure code) fitted on the same two instances gives **29.24 ns per constraint
visit** — an independent corroboration of the 31.6 ns above, from different code
on a different path — and knapsack at 1.041 ns/tick, i.e. `KNAPSACK_SORT_*` is
already correctly scaled. It predicts `kemeny` 1.33× low.

> **Superseded 2026-09-08 on the knapsack.** That 1.041 ns/tick was a correct
> rate over an *incoherent charge point*: `knapsack_sort` then covered five
> per-variable passes across two files, including the EPT breakpoint sort in
> `ept.rs`, which is not the knapsack at all. A region rate says nothing about a
> constant whose name spans unrelated work. See "Splitting the blended charge
> points" below.

### The three-instance fit was overfitting

Three MIPLIB instances with unlike shapes, held out and scored against
`A=31.60, B=58.51, q=0.7642`:

| instance | predicted | measured | | dominated by |
|---|---:|---:|---:|---|
| `square47` | 50.9 ms | 102.6 ms | **2.0×** | per-entry row scan (54.5 M entries) |
| `scpn2` | 0.16 ms | 0.48 ms | **3.0×** | `trail.clear()`, O(nv) |
| `a2864-99blp` | 2.08 ms | 67.9 ms | **32.6×** | per-forcing column fan-out |

The model fails on all three, and **different instances are dominated by
different uncharged terms** — which is precisely why three parameters fitted to
three instances succeeded and then generalized to nothing. `rebuild_BC_closure`
has at least four cost shapes and the charge points cover one:

1. **O(num_variables)** — `Trail::clear()` did `position.fill(NOT_ON_TRAIL)`, a
   dense fill over every variable. `scpn2` has 1,000,000 variables; the 4 MB fill
   was 0.24 ms of a 0.48 ms region. **Fixed**: `clear` is now `truncate(0)`,
   O(len), which `reset_from` already used deliberately. `scpn2`'s root closure
   halved (0.480 → 0.239 ms); neutral on instances with fewer variables, as
   expected. Semantically identical — regression bounds bit-identical on both
   backends. The sparse form relies on `position[j] != NOT_ON_TRAIL ⇒ j` is on
   the trail, an invariant the dense fill was masking, now pinned by
   `clear_unfixes_every_variable_after_out_of_order_removals`. One call site
   (`rebuild_BC_closure`), once per solve, so this is a cost-model fix — removing
   a shape ticks cannot express — more than a speed win.
2. **Per-forcing column fan-out** — `slack.on_fix` runs per *forced variable*
   over `degree(j)`, **indexed by column, not row**. Dominates `a2864-99blp`:
   44,568 constraint visits and 786 k entries cost ~2 ms under any row-indexed
   model, and cost 68 ms.
3. **O(num_constraints)** — `slack.reset_to_empty` (three memcpys) plus the
   enqueue-all sweep.
4. **Per-constraint visit and per-entry row scan** — the only shapes charged.

The cost model has no column-indexed vocabulary at all: every constant is
`n · ALPHA + BETA` over a row. Shape 2 cannot be expressed without adding one.

### What this settles

- **Measured fixed:variable is ~40:1; charged is 2.7:1.** Re-pricing the
  constraint visit remains a real and large error — `scpn2`'s apparent 96 ns per
  check dissolves once its O(nv) fill is attributed, so that 3× spread was an
  artifact rather than evidence against a ~30 ns constant.
- **Residency is *not* the main residual.** The earlier reading of holdout 2 —
  1.33× unexplained on `kemeny`, attributed to working-set size — did not
  survive the MIPLIB holdouts. Most of the cross-instance error is missing terms
  with *different functional shapes*, not the same shape mispriced. That is the
  better outcome: missing terms are fixable, residency is not. Do not re-derive
  the residency conclusion from the three-instance numbers alone.
- **Never fit n parameters to n instances and call it validated.** The fit was
  exactly determined, hence unfalsifiable, and it read as confirmation for two
  turns. Hold out unlike shapes — a many-variables instance, a
  high-column-degree instance — before trusting any tick constant.
- **A cache-line / "modulo 256" surcharge is the wrong instrument.** Lines
  spanned is proportional to nnz, so such a term is collinear with the per-entry
  term and cannot be fitted separately; and at 0.76 ns/entry, streaming is
  already under a clock per entry, so any real curvature is concave, not convex.
- **This is a departure from Knuth's mems, not an application of it.** Counting
  every word touched as one unit gives α ≈ β — essentially the current model. The
  data says the first touch is worth ~40 of the rest.

Caveat on interpretation: a region's self time includes its *uncharged* loop
overhead, so ~30 ns is the cost of a whole constraint visit, not of a cache miss
specifically — a sequential sweep of 432 k slack records should not miss on every
access. That is the right quantity for a charge point to price, but the
cache-miss reading is a hypothesis the timing does not confirm.

### Acted on (same day)

Three changes followed directly from the holdout, all verified on both backends
with regression bounds unchanged:

1. **`Trail::clear` is now `truncate(0)`** (see shape 1 above).
2. **Column-indexed charge point.** `FIX_COLUMN_ALPHA` prices one pass over one
   column entry; sites that patch slack *and* re-enqueue charge `2 · degree`,
   the root closure charges `degree`. Fitted at **1.82 ns/entry** on
   `a2864-99blp`, whose root closure is 97.6% this charge point — 37.4 M entries
   in 68.1 ms. That region went from **25.0 ns/tick to 0.900**, confirming the
   fan-out diagnosis quantitatively. `problem.lp`'s gap fell 14.0% → 11.7%.
3. **`charge_span!` gained an `items =` clause**, and the trace carries the work
   count beside the tick amount. This is the methodological fix: previously the
   only way to recover `n` was `tick_amount / ALPHA`, which is circular (it
   decodes the data using the constant under test) and impossible once a charge
   point mixes two constants. `vac-calibrate` now reports a **work fit** —
   `self_ns ≈ per_call · calls + per_item · items` by least squares over
   occurrences — so constants come out in nanoseconds as regression *outputs*.
   It independently reproduces two constants fitted the old way: `ept_apply`
   measures 19.92 ns/item against `EPT_ALPHA = 19`, `ca_reset` 4.44 against
   `CA_RESET_ALPHA = 4`.

Two traps found while building the work fit, both worth remembering: regress
**self** time, not total, or a parent's constants absorb its children's work
(this produced a −4 ms/call intercept); and make the collinearity guard
*relative* (`det / (scc · sii)`, which is `1 − r²` for the two regressors) — an
absolute ε-scaled threshold silently rejected every region.

Still unrecorded: charge points that mix two shapes under one name report only
one item count (`ca_score_candidate` reports `scanned`, not the breakpoint sort;
`knapsack_sort` reports `n`, not `n log n`), so their `ns/item` is a blend.
Splitting those is the natural next step.

> **Outcome (2026-09-08).** The splits were made and the joint fit built; see
> "Splitting the blended charge points" below. The re-fit this entry calls for
> was then **not** done, deliberately — the budget's cross-instance ns/tick
> spread is 3.0×, which is what a budget actually promises, so the values were
> left alone. See "Wide knapsacks do not identify the split" for the decision and
> its trigger.

MIPLIB instances are available at `miplib-2017/` (symlink to a local checkout,
1065 instances) and make good holdouts; the four regression instances alone
cannot falsify a three-parameter model.

`vac-calibrate` gained absolute ticks and call counts per charge point per
region for this; the previous percentage-only breakdown could not separate a
fixed per-call cost from a per-item one.

## Tick re-fit against measured coverage (2026-07-25)

Acting on the coverage measurement above. Three charge points were added to
conflict analysis, one constant was split, and every constant was re-fitted.

### The charge points

`RESOLUTION_*` prices one resolution against the row it reads, which left three
costs unpriced. Splitting conflict analysis into sub-regions measured each:

| region | self time | what was unpriced |
|---|---:|---|
| `ca_resolution_loop` (walk) | 197 ms | the trail walk that *finds* the rows |
| `ca_score_candidate` | 70 ms | two scans of the direction plus a breakpoint sort |
| `ca_reset` + tail | 18 ms | clearing the previous direction, marking, the final RHS fold |

The walk is **77% of the resolution loop** — the loop visits every trail entry
above the wall and resolves only those with a non-zero coefficient, so its cost
carries a trail-length term no reason row determines. This is why the region sat
at 26 ns/tick with R² = 0.69: not a mis-scaled constant, a missing term.

Charges added: `CA_TRAIL_SCAN_ALPHA` per entry above the wall (once up front —
the loop can `return Abort` partway, and a per-entry charge would sit on the
hottest path), `CA_SCORE_ALPHA`/`CA_SCORE_SORT_ALPHA` (linear plus `b·log₂ b`
for the sort, following the knapsack precedent), `CA_RESET_ALPHA`/`CA_BETA`,
`CA_MARK_ALPHA`, `CA_RHS_ALPHA`.

Adding the scan term alone made the region's fit *worse* (R² 0.69 → 0.46): with
`ALPHA = 1` the scan took 92% of the region's ticks, over-weighting cheap
skipped entries against expensive resolutions. Nesting `ca_resolve_one` inside
the walk separated the two so each could be fitted independently. **A charge
formula with the right terms in the wrong proportion can fit worse than one
missing a term outright** — add the term and re-fit together, never separately.

### One constant, two jobs

`REPLAY_ALPHA` priced both the replay batch (which re-runs propagators) and the
replay *collection* loop (which copies trail entries into a vec). Backing the
blend out of the mixed regions put them at 29.3 and 4.0 ns/tick — a 7× spread
under one constant. `REPLAY_COLLECT_ALPHA` now prices the collection.

This needed a per-region, per-charge-point tick breakdown, since four regions
mix charge points (`propagation` is 91% forcing / 5% prop / 5% knapsack sort,
`replay` is 88% forcing / 7% replay batch / 5% prop). `vac-calibrate` reports
the split and flags those regions: their aggregate rate fits no single constant.

### The fit

Solving the region equations for per-charge-point rates and rescaling to a
common target gives **1 tick ≈ 1 ns** on `problem.lp`. Measured after:

| region | before | after |
|---|---:|---:|
| `propagation` | 1.76 | 1.07 |
| `ca_resolution_loop` (walk) | — | 0.85 |
| `ca_resolve_one` | 26.33 (whole loop) | 0.97 |
| `ca_score_candidate` | uncharged | 0.96 |
| `ca_reset` | uncharged | 0.99 |
| `replay` | 3.36 | 1.06 |
| `ept_step_size` | 6.86 | 1.00 |
| `ept_apply_step` | 9.21 | 0.99 |
| `foic_pass` | 6.85 | 1.00 |

Spread across regions fell from 15× to 1.5× (0.85–1.29), and the average is
1.016 ns/tick. Propagation's fit also improved (R² 0.65 → 0.98) purely from
rebalancing `PROP_ALPHA`/`PROP_BETA` from 2/5 to 3/8.

**Budgets now buy about 2.7× less work**: the same solve charges ~1.79 G ticks
where it charged ~660 M. Nothing in CI depends on a budget, but the
`probe_tick_budget` column in `instances/miplib-2017-interesting.csv` and any
externally recorded budget now mean proportionally less.

### What the fit cannot do

On `af-synthesis` the same binary averages 3.74 ns/tick, and its propagation
runs at 4.01 against `foic_pass` at 0.77 — a 5× spread that fitting `problem.lp`
does not remove, and fitting `af-synthesis` would only invert. That instance is
21× larger and its propagation is memory-bound; a per-nnz charge cannot express
cache behaviour. Ticks remain a proxy that is proportional *within* a run, which
is what a deterministic budget needs, and not a cross-instance wall-clock
predictor. Do not chase this by re-fitting per instance.

### Diagnostics counters, not charges

`SolveStats.conflict_direction_vars`/`_rows` were computed by three filtered
scans of the direction's dirty lists per analysis, unconditionally. Charging
that would have put statistics collection into every user's budget. Instead
`Direction` maintains live non-zero counts: every writer already branches on the
zero/non-zero transition, so this is one increment inside an existing branch and
the scans are gone. Guarded by
`nonzero_counts_track_cancellation_and_reintroduction`, which checks the
counters against the scan they replaced through cancellation, re-introduction,
`copy_from_active`, and `reset` — a drift there would silently corrupt the
reported stats.

### Verification

Both backends' tests and lints pass. Regression bounds are **unchanged** on both
manifests: the corpus runs unbudgeted, so tick constants cannot affect it — no
manifest re-derivation was needed, and the exact-tick assertions are computed
from the constants rather than hardcoded. The stale C++ FFI driver had to be
rebuilt (`scripts/build_ffi_api_driver.sh`); it compares tick counts against the
native run and fails loudly when built against different constants.

Net runtime cost of the added charges, spans, and counters, minus the removed
scans, on `problem.lp` in an A/B/A/B sandwich: 2.285 / 2.278 / 2.298 s — within
noise of the baseline.

## Conflict analysis: chronological reasons

Status: implemented. This section records the motivation, the rejected cyclic
design, the implemented cutoff design, and remaining limitations.

### Previous cyclic analysis

The old trail representation distinguished only:

```rust
Reason::Virtual
Reason::Propagated(ConstraintId)
```

Conflict analysis initialized a direction from the conflicting row. For a
damaging assignment `x_j = v` propagated by row `E`, it eliminated `x_j` with

```text
lambda = -c_j / a_Ej.
```

The multiplier is the unique value that makes the resulting coefficient of
`x_j` zero. The algebraic row combination was valid, but the constraint ID did
not identify the state in which the propagation had occurred.

A source row could propagate several assignments in one batch. Reconstructing
the complete row from the current trail could therefore introduce a sibling
that was assigned later than the pivot, including a sibling already visited by
the reverse iterator. Equality rows could similarly reintroduce one another's
pivots.

The implementation compensated with repeated reverse-trail passes, one use of
a source row per pass, a resolved-variable guard, and persistent weakening of
siblings already resolved through a row. These termination devices made the
analysis cyclic in the explanation sense: a propagation could effectively be
eliminated using an assignment that did not exist when it was made.

This was the central justification problem. Some instances reached stronger
VAC fixpoints, but those bounds depended on the direction constructed by the
cyclic traversal rather than on a chronological implication argument.

### Implemented chronological reason

Propagated assignments now store:

```rust
Reason::Propagated {
    constraint: ConstraintId,
    antecedent_end: u32,
}
```

`antecedent_end` is the trail length at the entry state used to calculate a
propagation batch. Bound propagation and knapsack propagation record their own
entry cutoffs because they can observe different states.

The representation remains lazy. Propagation stores no materialized row or
heap-allocated explanation. Conflict analysis reconstructs an elimination row
only when it resolves the assignment.

For a pivot `x_j` propagated by row `E`, conflict analysis:

1. identifies damaging fixed contributors before `antecedent_end`;
2. computes `lambda = -c_j / a_Ej`;
3. examines every other row variable fixed at or after the cutoff;
4. retains its row term if `c_k + lambda a_Ek = 0` exactly;
5. otherwise eliminates the term with the canonical bound row `x_k >= 0` or
   `-x_k >= -1`;
6. adds the resulting row combination to the direction.

The exact-cancellation case is important. Replacing every post-cutoff term with
a bound row is valid but unnecessarily weak when the term would disappear from
the combined direction anyway. Retaining an exactly cancelling term does not
let a later assignment justify the propagation: the variable has coefficient
zero in the resulting direction. If the speculative cancellation arithmetic is
not representable, analysis falls back to bound weakening.

After a resolution, every newly introduced fixed variable with a nonzero
coefficient is earlier than the pivot. Conflict analysis can therefore use one
reverse traversal without pass stamps, per-pass row-use restrictions, or cycle
breaking.

### Clausal marking

The direction row and the clausal reason serve different purposes.

Clausal marking decides which propagated trail assignments conflict analysis
may resolve. For undershoot, a fixed assignment is marked only when it reduces
the attainable row value; equality overshoot uses the symmetric orientation.
For a propagation reason, only assignments before `antecedent_end` can be
marked as antecedents.

The complete source row is still the algebraic object used for resolution.
Post-cutoff terms are not simply omitted: they are either canceled in the
combined direction or accounted for by explicit bound-row multipliers.

### Bound propagation versus knapsack fixing

For a bound-consistency deduction, the cutoff has a direct implication
interpretation: it identifies the state in which the row forced the value.

For a knapsack reduced-cost fixing, the row and cutoff do not reconstruct the
full propagation certificate. That certificate also depends on the local
reduced costs and the forcing price. The current implementation uses the row as
a valid chronological algebraic pivot and does not claim it is a complete CDCL
reason.

The knapsack multiplier does not change the amount of the original row needed
to eliminate `x_j`. Scaling `E` by a price `y` and then eliminating the pivot
uses multiplier `-c_j / (y a_Ej)`, whose net contribution of `E` remains
`-c_j / a_Ej`. A retained knapsack certificate would matter only for validating
the propagation or selecting a different derived elimination row.

The reason now retains the propagation kind for guided propagation replay, but
not the forcing price. This is scope control, not an assertion that the two
kinds of justification are identical. If later proof logging or validation
needs the full knapsack justification, the reason representation must be
extended with the actual price used for that fixing.

### Empirical outcome

Strictly weakening every post-cutoff term produced noticeably weaker directions
on several regression instances. Selective exact cancellation recovered much
of that loss while keeping the chronological argument.

On the 95-instance MIPLIB sample used during the redesign, relative to strict
cutoff weakening:

- 11 final bounds increased;
- 82 were unchanged;
- 2 decreased;
- aggregate deterministic ticks decreased by about 9%.

The rational and dyadic backends did not always move in the same direction.
That is expected: VAC has no unique fixpoint, and a different valid direction
changes later propagation and EPT choices. These results support the selective
cancellation rule but do not imply that it dominates cyclic analysis or strict
weakening on every instance.

### Remaining questions

- Whether a full knapsack forcing certificate is needed for future proof
  logging.
- Whether other nonzero but harmless post-cutoff coefficients can safely be
  retained. The current implementation intentionally accepts only exact zero,
  which keeps the single-pass invariant straightforward.

## Guided propagation replay (2026-07-14)

Status: implemented and retained. The experiment changes propagation order, so
trajectory identity is not expected; correctness is established by the
backend tests, re-derived regression manifests, and VeriPB certification noted
below.

The working trail still discards its propagated suffix after every elementary
projection, but the solver now saves a compact copy as a schedule for the next
iteration. Each saved entry records the variable, value, forcing constraint,
entry-state trail length, and whether bound consistency or the knapsack
reduced-cost propagator produced it. Consecutive entries with the same call
metadata form one replay batch, so a propagator that previously produced many
literals is invoked once rather than once per literal.

The new iteration builds its virtual assignment base and initial queues
normally, then walks the saved batches. It removes the saved propagator from
its queue, invokes it under the current state, and accepts every deduction it
now makes. An old batch may therefore be reproduced with additional literals
interleaved. The initial implementation returned to FIFO propagation when one
batch was not completely reproduced. The retained implementation was later
relaxed to continue after changed batches while calls remain productive; see
"Replay beyond the first changed batch" below. A saved literal already fixed
to the same value by the root, virtual phase, or an earlier new deduction
requires no call.

Knapsack replay uses the combined bound-plus-knapsack propagator. The ordinary
split knapsack path assumes the global bound queue is empty and skips its own
bound pass, an invariant guided out-of-order replay does not provide. Queue
cancellation uses per-constraint stale-occurrence counts: queue entries remain
the original single `ConstraintId`, cancellation is O(1), and re-enqueued
occurrences follow all stale occurrences in FIFO order.

Every sampled replay attempt eventually reached a changed batch and returned
to FIFO propagation, but first reproduced substantial useful work. For example,
the default regression runs reproduced 38,609 batches on `af-synthesis`, 12,176
on `judgment-aggregation`, 27,828 on `problem`, and 637 on
`very-long-running`. Additional deductions during replay were rare; the gain
comes from scheduling previously productive calls before millions of empty
queue calls.

Three alternating, performance-core-pinned pairs per default regression gave:

| instance | baseline mean | replay mean | effect | bound effect |
|---|---:|---:|---:|---|
| `af-synthesis` | 3.076 s | 3.172 s | 3% slower | unchanged |
| `judgment-aggregation` | 17.886 s | 16.000 s | 11% faster | 414.917 → 410 |
| `problem` | 6.947 s | 7.208 s | 4% slower | 140887.25 → 142338 |
| `very-long-running` | 0.091 s | 0.069 s | 24% faster | 30274.75 → 29031 |

The total time of these four means decreased about 5.5%; the unweighted
geometric-mean speedup was about 1.08x. The result is deliberately not
trajectory-identical: two final bounds weakened, one strengthened, and one was
unchanged. On the 95 CSV-selected MIPLIB instances, 87 bounds were unchanged,
six strengthened, two weakened, and aggregate deterministic ticks increased by
0.35%.

Upper-bound variants were measured separately with the CLI's
`--upper-bound` option. The integer ceilings were 29,031, 11, 410, and 142,477
for `very-long-running`, `af-synthesis`, `judgment-aggregation`, and `problem`,
respectively. These values define reduced-cost-fixing workloads; they are not
assertions that each ceiling is a known incumbent. GNU `time` measured total
user-plus-system CPU time, including parsing and model construction. Runs were
pinned to CPU 2 and baseline/replay order alternated by pair. The short case
used 20 pairs of 20 solves per observation; the other pair counts were 10, 6,
and 10 respectively.

| upper-bound instance | baseline CPU | replay CPU | effect | replay wins |
|---|---:|---:|---:|---:|
| `very-long-running` | 30.83 ms | 31.10 ms | 0.9% slower | 9/20 |
| `af-synthesis` | 1.405 s | 1.420 s | 1.1% slower | 3/10 |
| `judgment-aggregation` | 16.898 s | 16.703 s | 1.2% faster | 4/6 |
| `problem` | 3.438 s | 3.146 s | 9.3% faster | 10/10 |

The sum of the four means decreased by 2.2%, and the unweighted geometric-mean
speedup was about 1.02x. Parsing dilutes the solver-side gain on the
two-million-variable judgment-aggregation input. The runs are not
trajectory-identical: baseline/replay terminal lower bounds were 29,000/29,006,
8.95/8.95, 409/409, and approximately 142,440.139/142,432.715 in table order.

Both scalar-backend test suites pass. VeriPB certified all four new default
regression bounds and the distinct Rational `problem` bound. The regression
manifests were re-derived for both backends. A possible next layer is to bypass
a replay call when the relevant assignment and reduced-cost inputs are known to
be unchanged, directly restoring the already validated batch.

### Conservative replay-call skipping (2026-07-14)

Status: implemented, measured, and rejected. The original guided replay above
remains in place.

The experiment used one generation-stamped array indexed by `ConstraintId`.
After each successful elementary projection, every constraint incident to a
dirty variable was marked unskippable, as were constraints whose inequality
slack multiplier or equality weight changed. Replay restored saved batches
directly until it encountered the first marked or blocked constraint; from
that frontier onward it invoked the saved propagators normally. Directly
restored literals received fresh chronological cutoffs and performed the same
trail, incremental-slack, and incidence-queue updates as ordinary propagation.

The first conservative version left every skipped row in the bound queue, so a
real bound-first propagator call eventually checked the stronger state for
additional deductions or a conflict. Across the four regression and 95
CSV-selected MIPLIB workloads, it deferred 199,114 of 623,989 productive replay
calls (31.9%), but ordinary calls increased by 198,488. Only 626 propagator
calls disappeared in total. The projection-active subset was about 0.8% slower
in aggregate, the regression sum was about 1.0% slower, and the full MIPLIB sum
was neutral.

A cumulative second version elided the deferred queue call when the root
closure length was unchanged. In that case an unmarked row has the same root
assignment and unchanged propagation prices; any later new assignment in the
row re-enqueues it through the normal incidence update. All 199,114 deferred
batches qualified. Relative to the original replay implementation, productive
replay calls fell from 623,989 to 424,875 and ordinary calls fell from
487,937,441 to 487,908,624. Total propagator calls therefore decreased by
227,931 (0.047%), and deterministic ticks decreased by 3,389,388 of
6,071,257,326 (0.056%). The small fraction reflects that productive replay
calls are rare beside the hundreds of millions of ordinary empty calls.

Both experiments used separate release binaries. Every instance was warmed
once with each binary and then measured in three adjacent before/after pairs,
reversing order on alternate pairs. Solver processes were pinned to CPU 2, one
hardware thread of a 4.8 GHz P-core; adjacency and alternation were necessary
because sustained laptop thermal throttling was substantial. Regression inputs
ran to convergence. MIPLIB inputs used the tick budgets recorded in
`instances/miplib-2017-interesting.csv`, or unlimited convergence where the CSV
records zero.

The cumulative queue-elision results were neutral within the noise:

| corpus | baseline pair-sum | cumulative pair-sum | paired aggregate effect |
|---|---:|---:|---:|
| four regression instances | 25.04 s | 25.07 s | 0.1% slower |
| 95 MIPLIB instances | 97.37 s | 97.47 s | 0.1% slower |
| 27 shortcut-active instances | 37.59 s | 37.67 s | 0.2% slower |

The regression means were `af-synthesis` 3.143/3.107 s (1.2% faster),
`judgment-aggregation` 15.013/15.070 s (0.4% slower), `problem` 6.833/6.837 s
(neutral), and `very-long-running` 53/53 ms (timer-limited). No input changed
its lower bound or stop reason, and repeated observations of each binary were
deterministic. The cumulative shortcut changed exact ticks on the 27 active
workloads, as expected from the removed work.

The generation marking, direct literal restoration, and queue cancellations
cost at least as much wall time as the very small amount of propagation they
removed. Row fingerprints or finer version counters would add more hot-path
maintenance without addressing that ceiling, so the entire shortcut was
removed rather than retained as complexity with no measured benefit.

### Replay beyond the first changed batch (2026-07-15)

Status: implemented and retained with a fixed drought limit of 256 executed
propagator calls. The change is cumulative with guided replay above and, like
the original scheduling change, deliberately permits a different solver
trajectory.

The safety condition is only that replay invokes the real propagators under
the current state and eventually returns to ordinary propagation. Therefore a
saved batch need not be reproduced to make its call useful. Replay now counts
an executed call as productive whenever it adds at least one literal,
regardless of whether that literal occurred in the old batch. A conflict is
handled immediately. Calls are unproductive only when they add no literal and
find no conflict; already-satisfied saved batches require no call and do not
enter the ratio. Any productive call resets the consecutive-unproductive
counter, and 256 consecutive unproductive calls return control to FIFO.

An unlimited-replay diagnostic established the opportunity and the need for a
limit. Across one run of each of the four regression and 95 CSV-selected MIPLIB
instances, it made 8,286,308 productive and 1,741,154 unproductive replay
calls. After the first changed batch alone it still found 7,952,174 productive
calls, so the old frontier discarded most of the useful trace. Temporary
ordinary-call instrumentation measured an unproductive/productive ratio of
44.19 for FIFO versus 0.210 for replay, an empirical ratio of about 0.00475.
This suggests a future adaptive rule of the form
`replay_ratio < alpha * ordinary_ratio` with `alpha < 1`, but does not select a
stable alpha. Unlimited replay also produced droughts as long as 166,500 calls
and changed `qap10` from converged to budget-exhausted, so it was not retained.

A one-observation screening sweep over the four regressions plus `qap10`
compared drought limits 1, 4, 16, 64, 256, and unlimited. The regression sums
were respectively 24.12, 25.01, 25.28, 25.85, 23.57, and 23.89 seconds.
Different limits deliberately followed different trajectories. `K=256` was
the fastest screened finite limit and kept `qap10` convergent; it was selected
for the full comparison.

The full measurement used the same laptop protocol as the conservative-skip
experiment: separate release binaries, one warmup per binary and input, three
adjacent before/after pairs with order reversed on alternate pairs, and CPU 2
on a P-core. Regression inputs ran to convergence; MIPLIB used the CSV tick
budgets, or unlimited convergence where the recorded budget is zero.

| corpus | old replay pair-sum | `K=256` pair-sum | effect |
|---|---:|---:|---:|
| four regression instances | 25.117 s | 24.690 s | 1.7% faster |
| 95 MIPLIB instances | 106.453 s | 104.280 s | 2.0% faster |

The regression means were:

| instance | old replay | `K=256` | effect | bound change |
|---|---:|---:|---:|---|
| `af-synthesis` | 2.780 s | 2.800 s | 0.7% slower | unchanged |
| `judgment-aggregation` | 15.323 s | 15.063 s | 1.7% faster | 410 → 1657/4 |
| `problem` | 6.957 s | 6.767 s | 2.7% faster | 142338 → 569235/4 |
| `very-long-running` | 0.057 s | 0.060 s | timer noise | 29031 → 29741 |

In one run per instance, `K=256` made 7,383,520 productive and 909,274
unproductive replay calls, a ratio of 0.123. The total propagator-call count
fell from 256,938,413 to 198,772,975 on the regressions and from 231,623,017 to
166,579,991 on MIPLIB. These reductions include trajectory effects; they are
not a claim that replay alone removed each call.

All 99 inputs retained their stop reason. Bounds strengthened on ten, weakened
on seven, and were unchanged on 82; exact ticks changed on 39. The default and
Rational regression manifests were re-derived, and the Rational
`ept-overflow.lp` fixture was re-pinned from 21,884 to 22,897. Both backend
test/lint suites pass, and VeriPB certified all four default regression bounds
plus the distinct Rational `problem` bound.

## WCSP input through the local polytope: a baseline before group propagators (2026-09-16)

`src/wcsp.rs` reads toulbar2's `.wcsp` format (extensional cost functions of
any arity, shared functions; intension and global cost functions are rejected)
and encodes it as Schlesinger's LP, the local polytope: value indicators with
normalization rows, tuple indicators carrying the cost, and one marginalization
equality per (scope position, value). A cost at or above the header's `top`
omits the tuple indicator; a forbidden unary value becomes a unit row. On this
LP the solver computes VAC in the WCSP sense, so the group propagators planned
in BOUND_QUALITY.md §3 can change speed but not the ceiling. These are the
numbers the propagator will be measured against. The solver is unchanged.

Bounds and ticks are deterministic; the wall times were taken with a test
suite running alongside and only show order of magnitude.

| instance | tuple indicators | bound | LP optimum | toulbar2 `-A` | ticks (knapsack / BC only) |
|---|---:|---:|---:|---:|---:|
| `example` | 1,575 | 23.2448 | 24.25 (HiGHS) | 22 | 10.0M / 8.8M |
| `404` | 3,343 | 67 | 67 | 66 | 5.29M / 5.14M |
| `505` | 27,760 | 12118.5 | — | — | 69.8M / 64.3M |
| `GEOM40_6` | 2,808 | 0 | — | — | 0.49M / 0.34M |
| `CELAR6-SUB0_r` | 93,744 | 0 | 0 (HiGHS) | 0 | 67.7M / 42.6M |
| `scen06` | 2,036,776 | 0.2198 | — | — | 44.2G / 43.3G |

Two observations. The knapsack step never changed a bound, which fits the
structure: every row is a unit-coefficient equality. And `scen06` spends 44G
ticks (about a minute) on two million tuple indicators; this is the kind of
workload the group propagator is meant to shorten, since each marginalization
row there has hundreds of terms.

### Pure-LP mode does not terminate on an infeasible LP

The brute-force test of the encoding (random WCSPs, bound ≤ optimum) appeared
to hang. The input was a WCSP with no feasible assignment, so its local polytope
is empty. With the root closure on, bound propagation refutes it at the root
(`Stop reason: infeasible`). Under `--pure-lp` there is no root closure, the
dual is unbounded, and the loop climbs it by finite steps: +1.5 per iteration,
7118 after 4745 iterations, with no end. Every bound it reports is valid (the
optimum is +∞), but the run stops only when the budget does. Infeasibility is
recognized only when a single direction has no finite step cap (§10 of
ALGORITHM.md). Here each direction is capped by a reduced cost that the next
direction replenishes, so the ray is never recognized.

This is not new: the `main` binary at `a4f3b50f` behaves the same on both
backends, starting from the written `.lp` file. The test now gives infeasible
cases a 1M-tick budget. It has not been fixed. A fix would need to detect the
repeated ascent (a Farkas certificate assembled across directions), or run a
root feasibility check even in pure-LP mode. Retained: the test workaround
only.

## Table propagation for WCSP cost functions (2026-09-16)

BOUND_QUALITY.md §3, proof of concept: `Solver::declare_table_group` marks the
marginalization rows of one cost function in the local polytope, and one
propagator handles the group in place of its rows (ALGORITHM.md §7.5). `vac-lp`
declares every table of a `.wcsp` input; `--no-tables` turns this off.

### First cut: explanations that ignored the direction

The first explanation of a support fixing (`x_{k,a} = 0`: no tuple left in
its row) subtracted, for every tuple of the row, one row that had removed it,
chosen independently of the direction. Removing rows are shared: one
`x_{k',b} = 0` removes all of its row's tuples, so it was subtracted once for
each tuple, and the direction came out with coefficients down to −8 on
unrelated tuples. The bound collapsed: `scen06` 0 (rows: 3.385), `scen08`
0.0001 (rows: 32), `graph11` 2500 (rows: 2753). On `scen06` the first direction
touched 23,000 variables with a step of 65/2^29, and θ then fell below the
tolerance.

Fix (retained): add `λ·row`, then cancel the tuples one at a time against the
direction as it stands. A tuple with coefficient `d > 0` that the base does not
fix to 0 receives `−d` times its earliest removing row, and that row's value
indicator is marked for resolution. A tuple an earlier subtraction has already
cancelled needs nothing. The result is the same combination as putting tuples on
the trail with their own reasons.

### Root closure skipped rows it had already visited

Found by the API fuzzer as VeriPB rejections ("not syntactically implied"). The
minimized case was a tuple `y` over `x0` and `x3`, with `x3 = 1`. The group's
root pass processes the row of `x0` (nothing to do), then the row of `x3`,
which forces `y = 1`. The row of `x0` was still flagged as scheduled, so it was
not scheduled again, and `x0 = 1` was never deduced. When the same model had
been solved before the declaration, the earlier row-based closure had already
priced `x0` into δ_∅. The rebuilt closure left it out, the emitter treated
`x0` as a free column, and the final `pol` came up short. Fix: clear the flag
when a row is taken off the schedule. Guard:
`the_root_closure_revisits_a_row_after_a_later_row_fixes_its_tuple`. None of
the benchmark bounds below changed.

### Wall-clock timings (dyadic, knapsack on)

Sequential runs on a quiet machine, 600 s timeout. `time` is the solve alone,
without parsing. Instances are from evalgm/CFN (SPOT5, CELAR). The binary
includes the `begin_pass` change below.

| instance | tables: bound, time, iterations | rows: bound, time, iterations |
|---|---|---|
| `404` | 67, 0.003 s, 37 | 67, 0.004 s, 36 |
| `505` | 12118.5, 0.018 s, 73 | 12118.5, 0.037 s, 72 |
| `CELAR6-SUB0/SUB2`, `CELAR7-SUB4` | 0, 0.069/0.063/0.088 s | 0, 0.065/0.100/0.123 s |
| `graph05` | 221, 0.31 s, 6 | 221, 0.54 s, 24 |
| `graph06` | 4123, 0.83 s, 18 | 4123, 1.13 s, 18 |
| `scen06` | 3.2453, 0.90 s, 109 | 3.3847, 1.86 s, 105 |
| `graph11` | 2829.80, 248.5 s, 9754 | 2753.13, 11.3 s, 164 |
| `scen08` | 38.176, 38.7 s, 4509 | 32.000, 22.5 s, 435 |
| `graph13` | 9359.78, 568 s, 25431 | 9252.83, 72.0 s, 945 |
| `scen07` | 29231.44, 259.9 s, 15960 | 29311.97, 112.9 s, 3469 |

RSS is the same in both modes (up to 1.8 GB on `graph13`).

The totals compare runs that stop at different bounds. Time and iterations to
the lower of the two final bounds:

| instance | target | tables: 90% / 100% | rows: 90% / 100% |
|---|---|---|---|
| `graph11` | 2753.13 | 0.60 s / 3.62 s (140 it.) | 1.50 s / 10.90 s (148 it.) |
| `graph13` | 9252.83 | 0.96 s / 12.96 s (638 it.) | 1.40 s / 71.2 s (934 it.) |
| `scen08` | 32 | 2.73 s / 3.92 s (286 it.) | 11.8 s / 21.2 s (420 it.) |
| `graph05` | 221 | — / 0.28 s | — / 0.52 s |
| `graph06` | 4123 | — / 0.77 s | — / 1.05 s |
| `scen06` | 3.2453 | 0.40 s / 0.88 s (106 it.) | 0.61 s / 0.73 s (24 it.) |
| `scen07` | 29231.44 | 5.21 s / 240 s (14717 it.) | 3.78 s / 53.9 s (1505 it.) |

Tables reach the common bound 1.4–5.5× sooner everywhere except `scen07`
(4.5× slower) and the last steps of `scen06`. The long totals on `graph11`,
`graph13` and `scen08` are tails: they come after the rows run has already
stopped, at a bound the rows run never reaches. Each halving of θ buys about
half the previous gain (`graph11`, tables: 2788 at 8 s, 2805 at 16 s, 2820 at
32 s, 2827 at 64 s, 2829.4 at 128 s). The rows mode stops sooner because it
discards directions and meets the stopping test earlier, not because it
converges faster.

### Why `scen07` is slower with tables: shorter steps

Per θ level, tables take 2–3× more steps on `scen07`, and each step gains less.
A temporary print at every step (removed; kept in the scratchpad as
`stepstat-snippet.rs`) recorded `k`, `R` and the largest `|c_j|` of the
direction. The first 25–40 s of each run:

| instance | mode | steps | median k/θ | median max `|c_j|` | median (k/θ)·max `|c_j|` |
|---|---|---|---|---|---|
| `scen07` | tables | 2136 | 0.026 | 49 | 1.24 |
| `scen07` | rows | 922 | 0.087 | 15 | 1.25 |
| `graph13` | tables | 1625 | 0.178 | 8 (max 17971) | 1.30 |
| `graph13` | rows | 489 | 0.340 | 4 (max 104) | 1.27 |
| `scen06` | tables | 109 | 0.374 | 4 | 1.52 |
| `scen06` | rows | 105 | 0.392 | 3 | 1.33 |

`R` is 1 on every step, so the gain per step is `k`. In both modes `k ≈
1.25·θ / max |c_j|`: the step is set by the largest coefficient. Table
directions carry larger coefficients, 3× larger on `scen07`. The step is
correspondingly shorter, and the number of steps per level grows by the same
factor. On every `scen07` step the largest coefficient sits on a free tuple
indicator, not on a value indicator.

Cancelling a removed tuple subtracts its removing row `R_{k',b}`. That row puts
`−d` on every other tuple with `t_{k'} = b`. When several values of the same
variable are explained through the same `b`, those contributions add up on the
shared tuples, up to the domain size (44 on CELAR). This is the effect the
first cut had in excess. The present cancellation limits it but does not
remove it. **Unconfirmed:** the row-by-row trail should build the same
combination. Why it does not has not been isolated. Candidates are the order
in which tuples are cancelled (at resolution time, before later resolutions add
to the same tuple) and a different propagation order that yields deeper
reasons.

### Tick calibration

The table propagator had charge points but no fit. `vac-calibrate` at a 500M
tick budget on `problem.lp` plus 505, graph06, scen06, graph11, scen08 and
scen07 found:

- Declaration validation was charged nothing: a 7.7% coverage gap.
- `table_build` ran at 3.3 ns/tick and `table_base_patch` at 10.8.
- The virtual-seed regions ran at ~0.3 ns/tick. They charged a full evaluation
  for tuple indicators that the seed pass only skips.

Changes, with constants fitted per item and scaled by the machine's
`problem.lp` rate:

- New `TABLE_VALIDATE_ALPHA = 16` (per term scanned by `resolve_table_group`).
- `TABLE_BUILD_ALPHA` 4 → 11.
- `TABLE_PATCH_ALPHA` 6 → 8.
- New `TABLE_PATCH_SCAN_ALPHA = 5` (dirty entries scanned).
- New `TABLE_SEED_SKIP_ALPHA = 2` and `TABLE_SEED_PATCH_SKIP_ALPHA = 3`.
  Tuple indicators skipped by the virtual seed rebuild and update are no
  longer charged `VSEED_*_ALPHA`.

The confirming run on a quiet machine gives per-instance ns/tick of problem.lp
1.110, 505 1.598, graph06 1.036, scen06 1.046, graph11 1.147, scen08 1.286 and
scen07 1.152, against a charged-region average of 0.931. No table region is
flagged. `table_declarations` reads 1.137, `table_build` 1.183,
`table_base_rebuild` 1.098, `table_base_patch` 1.154, `table_propagate` 1.269
and replay 1.287.

The 17.8% coverage gap (`solve` 8.3%, `solve/vac` 5.1%, `build_csc` 2.7%) is
outside the tables and predates them. The propagation constants (`PASS`,
`KILL`, `SUPPORT`) sit in collinear regions, where only the region rate was
checked. The rows mode on the same corpus, before these changes, spread
1.04–2.07 ns/tick with a 24.1% gap. That run may have overlapped other load,
and it was not repeated.

A calibration pass held every parsed trace in memory. Seven instances at a 3G
tick budget reached 22.5 GB RSS and were killed by the OOM killer. Use a 500M
budget and `systemd-run --user --scope -p MemoryMax=6G -p MemorySwapMax=0`.
Peak RSS was then 2.5 GB with tables and 5.0 GB without.

### `begin_pass` no longer scans every member row

`begin_pass` rebuilt its lists of removed tuples by scanning every member row,
O(member rows) per pass. It now walks the virtual seeds fixed to 0 above the
root, then only the groups listed by `rebuild_base`/`patch_base`, and charges
`TABLE_PASS_ALPHA` per seed and listed group. `reset_events` walks the group
queue instead of all groups. The propagation order changed, deliberately:
`404` takes 37 iterations instead of 38, and `505` stops at
26024280588287/2^31 instead of 24237/2.

### Against toulbar2

`toulbar2 -A -bt=0` stops after preprocessing. It prints the VAC iterations,
the preprocessing time and the initial lower bound. By default preprocessing
also eliminates variables. That is how `CELAR7-SUB4` starts at 10000 while
VAC alone gives 0 (`-e=0` gives 0 there too). The table below uses
`-e=0 -dee=0`. `-C=1000000` scales costs by 10^6, which lets integer EPTs
approximate fixed point; bounds are reported in original units. The vac-lp
columns give the time and iterations until the bound rounds up to toulbar2's
(costs are integers). They come from the timing runs above.

| instance | tb2 `-A`: lb, time, it. | tb2 `-A -C 1e6`: lb, time, it. | tables → `-A` / `-C` | rows → `-A` / `-C` | final tables / rows |
|---|---|---|---|---|---|
| `404` | 66, 0.003 s, 39 | 66, 0.006 s, 240 | ≤0.003 s | ≤0.004 s | 67 / 67 |
| `505` | 12116, 0.018 s, 65 | 12118, 0.029 s, 224 | 0.01 s | 0.03 s | 12118.5 / 12118.5 |
| `graph05` | 221, 0.09 s, 146 | 221, 0.10 s, 321 | 0.26 s | 0.34 s | 221 / 221 |
| `graph06` | 4123, 0.19 s, 179 | 4123, 0.21 s, 355 | 0.58 s | 0.95 s | 4123 / 4123 |
| `scen06` | 0, 0.09 s, 151 | 2, 0.17 s, 446 | – / 0.26 s | – / 0.44 s | 3.25 / 3.38 |
| `graph11` | 2684, 0.57 s, 194 | 2827, 13.2 s, 4867 | 1.45 s / 57.3 s | 4.14 s / never | 2829.8 / 2753.1 |
| `scen08` | 11, 0.71 s, 227 | 38, 9.2 s, 3085 | 0.98 s / 10.9 s | 1.80 s / never | 38.18 / 32 |
| `graph13` | 9176, 2.20 s, 487 | 9342, 30.1 s, 7092 | 5.60 s / 79.3 s | 27.0 s / never | 9359.8 / 9252.8 |
| `scen07` | 28499, 2.30 s, 1431 | 28885, 10.1 s, 6446 | 24.3 s / 34.9 s | 17.2 s / 25.9 s | 29231.4 / 29312.0 |

The CELAR6/7 subproblems stay at 0 in every configuration. toulbar2 is 2–10×
faster to its own bound. With tables, vac-lp reaches the scaled toulbar2 bound
in about the same time on `scen08` and within 2.6–4.4× on `graph11`, `graph13`
and `scen07`. It ends above the scaled toulbar2 bound on every instance where
they differ. toulbar2's iteration counts are not comparable to vac-lp's steps:
a toulbar2 iteration is one pass of its VAC loop, including passes that only
lower the threshold.

### Caveats, corrected

- *Knapsack and LP-dual reasoning do not see member rows.* This costs little
  or nothing. A marginalization row is an equality with unit coefficients, so
  knapsack fixing on it deduces what bound consistency deduces. The LP-dual
  test on such a row, with `y` the least `rc1` over its tuples, amounts to the
  table's support test. The one exception is the gain disjunct, which also
  uses the row's `rc_slack`.
- *O(member rows) per pass*: fixed above. What remains per pass is proportional
  to the seeds fixed to 0 and the groups they touch. Propagation uses residual
  supports, as in GAC with residues: removing a value visits the row's tuples,
  and for each removed tuple checks the support of its other rows.
- *Re-validation at every solve.* `modify_constraint` and `decompose_slack` can
  change a declared row between solves. So each solve re-checks that each
  group's rows still form the marginalization encoding: every tuple indicator
  occurs once per scope position and nowhere else, with the right coefficients
  and right-hand sides. It then rebuilds the index, at 16 ticks per term. A
  group that fails the check is propagated row by row. Its rows stay recorded
  as declared, so the group is used again if they come back into shape. A
  cheaper alternative is to validate once and dissolve a group when one of its
  rows is modified. It was not implemented.
- The deductions match bound consistency on the rows only when normalization
  rows are present. This is accepted.
- The pure-LP infeasible non-termination above is the known VAC failure mode.

Checked: the brute-force WCSP test with tables on and off in both LP modes,
3000 isolated fuzz runs per backend (after the root-closure fix: 0 failures,
including proof checks), and 1000 FFI cross-check runs (0 failures).

### Tuple indicators on the trail, no support counts (2026-09-17)

The first version kept tuple indicators off the working trail. Each tuple had a
state derived from the seeds and the value indicators, and each row counted its
live tuples, updated on every removal. Now tuple indicators are ordinary trail
variables. Removing a value fixes its row's free tuples to 0 (reason: the row),
and a row with no live tuple left is found by a circular search from its last
support, as in GAC with residues. No count is kept, so a removal writes only
the trail and the supports it disturbs. It wastes at most one scan of a row per
removal, where counts pay a write per tuple per row on every removal. The
support explanation is still the combination of rows the table computes
(ALGORITHM.md §7.5). It now reads each tuple's reason off the trail, where it
used to search for a row that had removed the tuple.

The trajectory changes. Removed tuples are now on the trail, so the CA marks
and the order of trail entries differ. The bounds are unchanged on `404`,
`505`, `graph05` and `graph06` (`graph06` ends 2^−30 lower).

| instance | before: bound, it., time | after: bound, it., time |
|---|---|---|
| `404` | 67, 37, 0.003 s | 67, 38, 0.003 s |
| `505` | 12118.5, 73, 0.016 s | 12118.5, 75, 0.019 s |
| `graph05` | 221, 6, 0.286 s | 221, 6, 0.318 s |
| `graph06` | 4123, 18, 0.806 s | 4123 − 2^−30, 18, 0.957 s |
| `scen06` | 3.2453, 109, 0.824 s | 3.3281, 207, 2.04 s |

On `graph06`, P-core cycles go from 5.62 G to 6.27 G (1.12×). The table's own
work is about the same. The extra comes from the longer trail: truncation,
guided replay and the CA trail scan all walk the tuple entries now.
`remove_row_tuples` is 24.7% of the cycles, and `virtual_seed_value` is 6.2%
because it now evaluates tuple indicators too. The per-item constants
`TABLE_*_ALPHA` are not recalibrated for the new shapes.

Large-instance timings are pending. A first batch (`graph11`, `scen08`,
`graph13`, `scen07`) ran on a busy machine (a video call, and builds running
beside the second binary). It was stopped after `graph11`: the old binary took
249 s and the new one hit the 300 s timeout, which says nothing under that
load. Re-measure on a quiet machine.

Checked: `--verify-dual` in a debug build on `404`, `505` and `CELAR6-SUB0`,
3000 isolated fuzz runs per backend and 1000 FFI runs, 0 failures.

### A propagator interface (2026-09-17)

The table code is now behind a trait, `group::GroupPropagator`. The VAC loop,
guided replay and conflict analysis name no table type. What they see:

- **Ownership.** A merged ownership mask empties the owned rows of the working
  matrix.
- **Events.** `notify_fix` receives every fixing. After a propagator's call, the
  container tells the other propagators about the fixings it made.
- **Root closure.** `begin_root` starts one.
- **Base.** `rebuild_base`/`patch_base` keep state in step with the virtual
  seeds.
- **Propagation.** `begin_pass`, `is_idle` and `propagate` run the working
  propagation.
- **Replay.** `replay(c, rule)` re-runs a recorded propagation.
- **Explanation.** `explain` supplies explanations as rows. Two trail kinds
  replace the three table kinds: `Group { rule }`, whose reason is the row and
  which the CA resolves like a bound propagation, and `GroupExplained { rule }`.
  For `GroupExplained`, the CA hands the owner a `conflict::ReasonRows`, which
  offers `add_row(c, weight, mark)` over the direction as it stands, plus the
  pivot and its coefficient. The conflict kind `GroupExplained { rule }` works
  the same way, after the CA seeds the conflicting row.

Tables use rules `REMOVE`/`TUPLE` (plain) and `SUPPORT` (explained). A learned-row
propagator (BOUND_QUALITY.md §4) would be one more implementation. Its knapsack
propagations on owned rows have to use the `Group` kinds, because owned rows are
empty in the working matrix.

The change is bit-identical to the version before it: bound and tick count
match on `404`, `505`, `1401`, `28`, `29`, `CELAR6-SUB0/SUB1` and `graph05`. The
propagators are called through `Box<dyn>`, which costs one indirect call per
fixing when a model has group propagators, and none without.

### Table F∅IC (2026-09-17)

(The pass is directional arc consistency, not F∅IC, and the code has since
been renamed to say so: `TableGroups::dac`, `TABLE_DAC_ALPHA`, trace region
`table_dac`.)

Before this change, the row F∅IC left every WCSP instance at bound 0 (or
nearly). Each marginalization row has right-hand side 0, so the row knapsack
gains nothing on it. The unary projection on the normalization rows finds
nothing either, because the costs are on the tuple indicators. Table F∅IC
(ALGORITHM.md §7.5) is one directional pass per cost function:

- compute the least cost of each value of the target (the scope variable with
  the largest index);
- extend from the other positions' value indicators only what that least cost
  needs;
- project onto the target.

The steps go through `vac::DualSteps`, the checked single-row multiplier step
of the row F∅IC, offered to group propagators through
`GroupPropagator::tighten`. The rows' F∅IC then projects the unary costs into
the bound. The pass runs once and is not iterated.

Bound after all preprocessing (table pass, then rows), against toulbar2's
initial lower bound (`-bt=0 -e=0 -dee=0`, `-k=3` FDAC, `-k=4` EDAC):

| instance | rows only | table F∅IC | tb2 FDAC | tb2 EDAC |
|---|---|---|---|---|
| `404` | 0 | 62 | 65 | 65 |
| `505` | 0 | 8124 | 11115 | 12114 |
| `1401` | 0 | 140055 | 138060 | 158061 |
| `28` | 0 | 102065 | 103065 | 101065 |
| `29` | 0 | 6032 | 7034 | 7035 |
| `graph05` | 0 | 220 | 220 | 220 |
| `graph06` | 0 | 4111 | 4111 | 4111 |
| `scen06` | 0 | 0 | 0 | 0 |
| `graph11` | 0 | 2553 | 2556 | 2558 |
| `scen08` | 0 | 5 | 4 | 5 |
| `graph13` | 0 | 8688 | 8704 | 8713 |
| `scen07` | 0 | 10000 | 9798 | 10000 |
| `CELAR6-SUB2`, `CELAR7-SUB4` | 0 | 0 | 0 | 0 |

The "rows only" column is the previous commit, whose F∅IC made no improving
pass. The bounds of a single directional pass land between FDAC and EDAC; the
SPOT5 instances `505` and `29` stay furthest below EDAC. On `graph11`/`graph13`
the first VAC step used to jump from 0 to 1000; now the loop starts at the
preprocessing bound.

The VAC fixpoint changes too (dyadic, default settings):

| instance | before: bound, it., ticks | after: bound, it., ticks |
|---|---|---|
| `404` | 67, 38, 1.87 M | 67, 9, 2.04 M |
| `505` | 12118.5, 75, 23.5 M | 12118.33, 29, 30.6 M |
| `1401` | 146646.6, 158, 421 M | 161219.7, 28, 247 M |
| `28` | 94057.2, 114, 63.7 M | 104567.5, 5, 23.2 M |
| `29` | 7038.5, 35, 2.39 M | 7038.5, 9, 1.86 M |
| `graph05` | 221, 6, 354 M | 221, 5, 540 M |
| `graph06` | 4123, 18, 1.17 G | 4123, 29, 2.02 G |
| `scen06` | 3.3281, 207, 2.80 G | 2.8973, 150, 2.53 G |

VAC is a local fixpoint, and the starting dual picks which one: `1401` ends
10% higher and `28` 11% higher, `scen06` 13% lower, `505` 1/6 lower. `graph05`
and `graph06` spend more ticks to reach the same bound. The pass itself is
cheap: 0.36 M ticks on `404`, 17.6 M on `1401`. Wall-clock timings are owed,
like those of the previous entries (see the timings entry below).

The `rc0` move onto the other values (via the normalization row) never fires
on these first solves, where no value indicator has `rc0 > 0` yet. It matters
for a warm start. `TABLE_FOIC_ALPHA` and `DUAL_STEP_ALPHA` are uncalibrated.

Checked: `--pure-lp --verify-dual` in a debug build on `404`, `29`, `28`, `505`
and `1401` (exact dual identity after every iteration); the brute-force WCSP
bound test; a new test that one pass reaches the optimum 3 on a two-function
instance where the rows alone give 0; and 3000 isolated fuzz runs per backend
plus 1000 FFI runs, 0 failures.

### Wall-clock timings of the last three commits, with HiGHS and toulbar2 (2026-09-17)

Sequential runs pinned to one performance core (`taskset -c 2`), 600 s limit,
dyadic backend. The machine ran a video call during the HiGHS half, so read
the times as orders of magnitude. vac-lp and toulbar2 times exclude parsing;
HiGHS's is its reported run time. `ec36e949` is table propagation with
support counts, `626761de` puts tuple indicators on the trail behind the
propagator interface, `f85d1e17` adds the table F∅IC.

HiGHS 1.14 solved the LP that `--write-lp` writes (the same local polytope,
hard tuples omitted), default options with `--parallel off`. On a time-out
the column gives the dual simplex objective when it stopped, not the LP
optimum. toulbar2 is `-A -bt=0 -e=0 -dee=0`, and `-C=1000000` for the second
column.

| instance | HiGHS: LP opt, time | tb2 `-A` | tb2 `-A -C 1e6` | `ec36e949` | `626761de` | `f85d1e17` |
|---|---|---|---|---|---|---|
| `404` | 67, 0.04 s | 66, 0.003 s | 66, 0.006 s | 67, 0.003 s | 67, 0.003 s | 67, 0.003 s |
| `505` | 12118.5, 0.85 s | 12116, 0.018 s | 12118, 0.029 s | 12118.5, 0.017 s | 12118.5, 0.018 s | 12118.33, 0.023 s |
| `29` | 7038.5, 0.04 s | 7035, 0.003 s | 7038, 0.005 s | 7038.5, 0.002 s | 7038.5, 0.003 s | 7038.5, 0.002 s |
| `28` | 105067.5, 1.5 s | 104066, 0.10 s | 104067, 0.17 s | 101380, 0.037 s | 94057.2, 0.062 s | 104567.5, 0.027 s |
| `1401` | 165553, 131 s | 165552, 0.41 s | 165553, 0.81 s | 142769.7, 0.22 s | 146646.6, 0.29 s | 161219.7, 0.17 s |
| `CELAR6-SUB0` | 0, 16 s | 0, 0.016 s | 0, 0.020 s | 0, 0.034 s | 0, 0.034 s | 0, 0.040 s |
| `CELAR6-SUB2` | 0, 26 s | 0, 0.028 s | 0, 0.033 s | 0, 0.063 s | 0, 0.065 s | 0, 0.074 s |
| `CELAR7-SUB4` | 0, 95 s | 0, 0.039 s | 0, 0.048 s | 0, 0.084 s | 0, 0.084 s | 0, 0.107 s |
| `graph05` | 221, 13 s | 221, 0.094 s | 221, 0.099 s | 221, 0.28 s | 221, 0.31 s | 221, 0.49 s |
| `graph06` | 4123, 188 s | 4123, 0.19 s | 4123, 0.21 s | 4123, 0.80 s | 4123, 0.95 s | 4123, 1.56 s |
| `scen06` | 3.5, 583 s | 0, 0.094 s | 2, 0.17 s | 3.245, 0.82 s | 3.328, 1.99 s | 2.897, 1.91 s |
| `graph11` | ≥2820, time-out | 2684, 0.57 s | 2827, 13 s | 2829.8, 222 s | 2830.1, time-out | 2833.4, time-out |
| `scen08` | ≥5.0, time-out | 11, 0.71 s | 38, 9.2 s | 38.18, 35 s | 31.02, 29 s | 29.62, 75 s |
| `graph13` | ≥9182, time-out | 9176, 2.2 s | 9342, 30 s | 9359.8, 553 s | 9372.6, time-out | 9332.9, time-out |
| `scen07` | ≥10927, time-out | 28499, 2.3 s | 28885, 10 s | 29231.4, 258 s | 29077.0, time-out | 30114.5, time-out |

Orders of magnitude:

- HiGHS is 10–1000× slower than either VAC solver wherever it finishes, and
  on the four large CELAR instances it is still far below the VAC bounds after
  600 s (`scen07`: 10927 against 28499–30115).
- toulbar2 `-A` is the fastest everywhere. On the small instances vac-lp is
  within 1–10× of it with a bound at least as high, except `1401` and `28`,
  where toulbar2 ends at the LP optimum and vac-lp stops below.
- On the large instances vac-lp takes minutes where toulbar2 `-C 1e6` takes
  10–30 s, for a bound up to 4% higher.

Per iteration, putting tuple indicators on the trail is the regression:
`graph11` goes from 22.6 ms to 59 ms per VAC iteration (9798 → 10168
iterations in 222 s → 600 s), `graph13` and `scen07` about 3×. On `graph06`
the same change had cost only 1.12× cycles. The F∅IC changes where the loop
ends, not its per-iteration cost: it reaches `ec36e949`'s final bound on
`graph11` at 281 s, never on `scen08` or `graph13`. On `scen07` it reaches
29077 (`626761de`'s bound at 600 s) at 33 s, against 42 s for `ec36e949`. Not yet profiled.

Time for vac-lp to reach toulbar2's bound, from the same logs (costs are
integers, so a bound above b − 1 counts as b). Each cell is time to the `-A`
bound / time to the `-A -C 1e6` bound; "never" means the run stopped below it
or hit the limit.

| instance | tb2 bound `-A` / `-C` | tb2 time | `ec36e949` | `626761de` | `f85d1e17` |
|---|---|---|---|---|---|
| `graph11` | 2684 / 2827 | 0.57 s / 13 s | 1.4 s / 54 s | 2.3 s / 222 s | 3.3 s / 199 s |
| `scen08` | 11 / 38 | 0.71 s / 9.2 s | 0.9 s / 9.6 s | 1.3 s / never | 1.7 s / never |
| `graph13` | 9176 / 9342 | 2.2 s / 30 s | 5.4 s / 79 s | 14 s / 152 s | 23 s / never |
| `scen07` | 28499 / 28885 | 2.3 s / 10 s | 21 s / 31 s | 58 s / 112 s | 17 s / 32 s |
| `scen06` | 0 / 2 | 0.09 s / 0.17 s | – / 0.22 s | – / 0.23 s | – / 0.29 s |
| `graph05` | 221 | 0.09 s | 0.24 s | 0.25 s | 0.32 s |
| `graph06` | 4123 | 0.19 s | 0.56 s | 0.62 s | 1.0 s |
| `505` | 12116 / 12118 | 0.018 s / 0.029 s | 0.015 s / 0.015 s | 0.016 s / 0.017 s | 0.018 s / 0.019 s |
| `28` | 104066 / 104067 | 0.10 s / 0.17 s | never | never | 0.022 s / 0.022 s |
| `1401` | 165552 / 165553 | 0.41 s / 0.81 s | never | never | never |

`ec36e949` is within 1–4× of toulbar2 to the scaled bound on the large
instances. Tuple indicators on the trail make that 2–4× worse. The F∅IC
restores `scen07` but stops below the scaled bound on `scen08` and `graph13`,
and is the only variant that reaches toulbar2's bound on `28`.

### Where tuple indicators on the trail cost time on `graph11`

`perf record` (DWARF call graphs, 499 Hz) of 60 s of `graph11` on one core,
line-table builds of `ec36e949` and `626761de`. The first ran 2549 VAC
iterations (23.5 ms each), the second 980 (61 ms each). Self time per
iteration:

| where | `ec36e949` | `626761de` |
|---|---:|---:|
| table propagation (`propagate`/`tuple_alive` before, `remove_row_tuples` after) | 10.4 ms | 29 ms |
| VAC loop, mostly copying trail entries above the seeds into the replay list | 0.6 ms | 6.2 ms |
| conflict analysis, mostly the trail scan reading `dir.coeff[j]` | 0.3 ms | 5.7 ms |
| EPT precheck | 2.3 ms | 3.0 ms |

Inside `remove_row_tuples`, about half the samples are the scan of the row's
tuples: four chained loads per tuple (entry → tuple → variable → trail
position → literal) on arrays sized by the two million tuple indicators, and
most of those tuples are already 0. The other half is the support check for
each tuple just removed (its entries, and whether another row used it as its
support). All three costs grow with the number of tuple entries on the trail,
which is why `graph06` showed 1.12× and `graph11` 2.6×.

### Pedigree: the ternary tables (2026-09-17)

No instance in the local CFN corpus has a cost function of arity above 3.
Ternary tables occur only in SPOT5 (domains of 4, at most 64 tuples) and
Pedigree (nearly every cost function ternary, domains up to 28, tables up to
21952 tuples on `moissac2`). A baseline on the ten Pedigree instances, one
core, quiet machine. Each cell is the bound and the time: vac-lp's `Time`,
toulbar2's preprocessing time, HiGHS's run time.

| instance | HiGHS | tb2 -A | tb2 -A -C 1e6 | `ec36e949` | `f85d1e17` |
|---|---|---|---|---|---|
| `moissac1` | 0, 0.03 s | 0, 0.007 s | 0, 0.010 s | 0, 0.006 s | 0, 0.004 s |
| `moissac4` | 0, 0.03 s | 0, 0.006 s | 0, 0.010 s | 0, 0.001 s | 0, 0.001 s |
| `moissac3` | 0, 0.10 s | 0, 0.011 s | 0, 0.017 s | 0, 0.003 s | 0, 0.004 s |
| `moissac2` | 0, 3.5 s | 0, 0.72 s | 0, 0.75 s | 0, 0.094 s | 0, 0.14 s |
| `langladeM7` | 23, 1.1 s | 23, 0.088 s | 23, 0.19 s | 23, 0.045 s | 23, 0.076 s |
| `langladeM2` | 90.5, 4.8 s | 86, 0.31 s | 86, 0.40 s | 90.5, 0.24 s | 90.5, 0.35 s |
| `langladeM4` | 48, 4.0 s | 42, 0.26 s | 42, 0.33 s | 48, 0.27 s | 48, 0.40 s |
| `langladeM9` | 24, 10.9 s | 22, 0.66 s | 22, 0.77 s | 24, 0.26 s | 24, 0.44 s |
| `langlade3` | 39, 6.6 s | 34, 0.70 s | 34, 0.78 s | 39, 0.37 s | 39, 0.66 s |
| `berrichon1` | time limit | 23, 2.7 s | 23, 3.7 s | 23, 1.05 s | 23, 1.19 s |

- Every vac-lp run reaches the LP optimum where HiGHS has one, and ends at or
  above toulbar2's bound, in about the same time as toulbar2. These instances
  are easy for both: the difficulty seen on CELAR does not show up.
- `f85d1e17` (tuple indicators on the trail, table F∅IC) is 1.1–1.8× slower
  than `ec36e949`, with fewer iterations (45 against 94 on `langladeM2`).
- Loading dominates the larger instances: `berrichon1` takes 3.4 s of wall
  time and 1.75 GB (2.29 million variables, almost all tuple indicators),
  against 218 MB for toulbar2.

### The `evalgm` corpus, by arity (2026-09-21)

`evalgm/` (gitignored symlink, ~3000 WCSPs; published results at
<https://web-genobioinfo.toulouse.inrae.fr/~degivry/evalgm/>) parsed
instance by instance for the cost-function arity histogram —
`scripts/wcsp_arity.py`, 3008 `.wcsp`/`.wcsp.xz` files, no parse errors.
This supersedes "No instance in the local CFN corpus has a cost function of
arity above 3" in the previous section: the local corpus, not WCSP generally.

| | instances |
|---|---:|
| total | 3008 |
| unary/binary only | 1970 |
| some ternary | 1038 |
| ternary and nothing above | 630 |
| some arity ≥ 4 | 408 |

Where the ternary cost functions are, and what each family is good for:

| family | n | nvar | d | binary | ternary | note |
|---|---:|---:|---:|---:|---:|---|
| `CVPR/GeomSurf-3` | 300 | 29–1133 | 3 | 62–3251 | 2–538 | |
| `CVPR/GeomSurf-7` | 300 | 29–1133 | 7 | 62–3251 | 2–538 | same graphs, d = 7 |
| `CFN/SPOT5` | 20 | 311–1057 | 4 | ≤ 14854 | ≤ 5875 | binary-heavy *and* ternary |
| `CFN/Pedigree` | 10 | 225–10017 | 3–28 | ≤ 154 | ≤ 8704 | the current baseline |
| `WPMS/*` | 265 | ≤ 215k | 2 | ≤ 781k | ≤ 391k | also arity ≥ 4; very large |
| `MRF/Linkage` | 22 | ~917 | — | — | ≤ 225 | also arity ≥ 4 |

Three things this buys over Pedigree alone, for the propagator work:

- **`GeomSurf-3` vs `GeomSurf-7` is a domain-size sweep on identical
  structure**: 300 matched pairs, same variables and same scopes, d = 3 against
  d = 7. The support sweep costs Θ(Σ_k d_k) per call and a removal costs
  Θ(d^{r−1}) entries, so the pair separates the two terms directly. (The `.wcsp`
  files are uncompressed and dense: 0.7 MB at d = 3, 6.8 MB at d = 7.)
- **SPOT5 is the mixed-arity case Pedigree is not.** Pedigree is nearly
  binary-free (154 binary against 8704 ternary on `berrichon1`); SPOT5/1407 is
  14854 binary against 5875 ternary at d = 4. That is the instance shape where a
  specialized binary propagator beside the generic table propagator would show
  up, and where the priority buckets have something to order.
- **Arity ≥ 4 exists and is not rare** — 408 instances, all in `WPMS/*`,
  `MRF/Linkage`, `CP/*`. Nothing in the table propagator or the encoder depends
  on arity; the limit is table size (one tuple indicator per non-hard tuple,
  capped at `max_tuples_per_function` = 10⁷).
- **`WPMS/*` is skipped.** These are MaxSAT instances written as tables: a
  clause of length r becomes 2^r tuple indicators where the MaxSAT LP has one
  row. MaxSAT is already covered, in its natural encoding, by `maxsat-2024-lp/`.
  That also drops the two very large ternary instances (`TimeTabling`, 128k
  variables; `Haplotyping/ped2.G.recomb5-0.20-11`, 1.13M cost functions).

### One table algorithm at the root and above it (2026-09-22)

Step 5 of the propagator layer (ALGORITHM.md §7.5). The root closure
used to run bound consistency row by row on the member rows (`root_row`); above
the root, a group reacted to removed values only (`remove_row_tuples`). Both
are replaced by one run per cost function, at both levels:

1. tuples at 1 fix their values to 1;
2. values at 0 remove their tuples;
3. one sweep over the rows: a value with no support left is removed;
4. when every value left has the same support, that tuple is the only one left,
   and it is fixed to 1 through a row whose value is already 1
   (`RULE_TUPLE_FIXED`), then taken through step 1.

A run is the cost function's fixpoint, so the queue suppresses its own events
while it runs (`PropQueue::begin_run`). At the root every fixing is recorded as
bound consistency on its reason row. The run is as strong as bound consistency
on the marginalization rows only together with the normalization rows, so a
group whose positions lack them is now propagated row by row (checked at
solve time, `Solver::has_normalization_rows`); a debug build asserts, after
every root closure without conflict, that no unblocked member row admits a
further bound-consistency deduction. The whole test suite, the WCSP tests
included, runs with that assertion.

Twelve CFN instances, dyadic, tick budget 3·10⁹. Cycles are `perf stat -r 3`
under `taskset` (σ ≤ 1.3%), on the four instances that take measurable time:

| instance | bound (4 → 5) | ticks step 4 | ticks step 5 | iterations | cycles 4 → 5 |
|---|---|---:|---:|---|---|
| SPOT5/404 | 67 | 2.04M | 2.16M | 9 → 9 | |
| SPOT5/505 | 12118.333 → **12118.5** | 30.6M | 36.9M | 29 → 37 | |
| SPOT5/28 | 104567.5 | 23.2M | 24.2M | 5 → 5 | |
| SPOT5/29 | 7038.5 | 1.86M | 2.09M | 9 → 10 | |
| SPOT5/1401 | 161219.667 | 247M | 261M | 28 → 32 | 1.33G → 1.32G (−1%) |
| CELAR6-SUB0_r | 0 | 41.4M | 40.2M | 0 | |
| CELAR7-SUB4_r | 0 | 114M | 111M | 0 | |
| graph05_r | 221 | 540M | 935M | 5 → 22 | 3.05G → 4.05G (+33%) |
| scen06_r | 2.897 → **3.004** | 2531M | 2452M | 150 → 165 | 9.20G → 7.87G (−14%) |
| langlade3 | 39 | 951M | 1057M | 33 → 46 | 4.44G → 4.44G (0%) |
| moissac3 | 0 | 4.09M | 4.02M | 0 | |
| cat_paths_60_100_0000 | 42560.5 | 2.01M | 2.17M | 13 → 13 | |

Not bit-identical, as expected: the order of inference changes, and step 4 is
new. No bound is lower; two are higher. Where the iteration count is unchanged
the tick totals move by a few percent either way. Where ticks rise, the cause
is the trajectory, not the propagator. On `graph05_r` the first eighteen
events are the same steps at 6% fewer ticks (361M against 384M), then step 5
takes a smaller step along a different direction at θ = 195/512 and closes on
221 in twenty small steps where step 4 took two. Its passes that find nothing
are cheaper (3.8M against 5.2M ticks on the short ones).

The first build pushed each removed tuple through the generic fixing path
(`Io::push`: a column walk and slack patch, then the watch lookup of
`notify_own`), all for a variable with no column whose only watcher is the
running group, which drops the event. None of it is charged: `vac-calibrate`
put the working `table_propagate` at 5.9 ns/tick against a 1.38 average,
dispersed 2.2–8.8 across traces. Pushing removed tuples straight onto the
trail, as step 4 did, takes its self time from 523 ms to 144 ms on the
calibration set, at 1.6 ns/tick against 1.17 — inside the band, so the new
constants (`TABLE_SWEEP_ALPHA`, `TABLE_TUPLE_ALPHA`) stay uncalibrated. Ticks
are unchanged by the fix. A fixed *value* indicator still goes through
`notify_own` while its group runs, and must: the variable is shared by every
cost function over it, and skipping the lookup there loses the other groups'
events (the root-closure check caught it at once).

### Bound consistency split into its two sides (2026-09-22)

Step 6 of the propagator layer (ALGORITHM.md §7.1). Bound consistency on a
row was one call: at the root it looped over both sides of an equality until
neither forced anything (`forcing_scan_fixpoint`, the `WITHIN_ROW_FIXPOINT`
const generic); above the root it scanned both sides once from the row's entry
state and left the other side's consequences to the knapsack step. Now each side
is its own propagator instance (`bc_prop(c, Side::Ge)`, `bc_prop(c, Side::Le)`),
at both levels. One side of a row over 0/1 variables reaches its fixpoint in one
scan, since a forcing puts its variable at the value that achieves the extreme
the side tests; the alternation between the sides of an equality is carried by
the queue — the `≥` side enqueues the `≤` side after it runs, and a `≤` side
that forced something enqueues the `≥` side. Each call records its own trail
position as the cutoff of its reasons, so a forcing that depends on the other
side's forcing gets a reason conflict analysis can resolve against
(`ca-alternating-reason-loop.lp` converges as before). The per-row redundancy
test is split to match (`max_side_redundant`, `min_side_redundant`).

Above the root the split reaches each equality's bound-consistency fixpoint where
the entry-state scan did not, so it forces more and the directions change. Not
bit-identical; everything re-pinned.

**Twelve CFN instances** (dyadic, tick budget 3·10⁹): the same bounds and
iteration counts as step 5 on all twelve, ticks within ±0.2%; propagator calls
rise 2–49% (an equality is two calls now; `langlade3` 62.8k → 93.5k).
Cycles (`perf stat -r 3` under `taskset`, σ ≤ 2.4%): `1401` 1.47G → 1.36G
(−8%), `graph05_r` 4.19G → 4.30G (+2.5%, inside σ), `scen06_r` 7.83G → 7.77G
(−1%), `langlade3` 4.45G → 4.58G (+3%). No tick constant re-priced: ticks moved
by under 0.2%, and the extra calls are cheap single-side scans.

**PB25 and MaxSAT 2024** (923 instances, tick budget 3·10⁸, six-way parallel):
812 identical; 100 at the same bound with ticks −13% to +28%; 10 higher
(`PB07-11_22` 6321 → 6897, `PB07-5_10` 3618 → 3911, `PB06-data6_3` 16618 →
16795, the SMTI and Charlotte instances by under 1%); 1 lower (`PB07-8_16`
5077 → 4780).

**Regression corpus**: every row that reaches bound-consistency forcing moved.

| row | dyadic step 5 → 6 | rational step 5 → 6 |
|---|---|---|
| very-long-running | 29599.5 → **30566** | 29599.67 → **29855** |
| kemeny-00043 | 425.458 → 417 | 425.458 → 417 |
| problem | 147918.75 → **147921** | 147087.5 → **147579.5** |
| very-long-running, ub 29600 | infeasible | infeasible |
| very-long-running, ub 40000 | 29615.625 → 29527.875 | 29615.625 → 29527.875 |
| kemeny-00043, ub 426 | 424.792 → 417 | 424.792 → 417 |
| problem, ub 148000 | 147925.14 → 147898.51 | 147908.43 → 147892.78 |
| problem, ub 150000 | 147934.94 → 147919.36 | 147914.61 → 147901.21 |
| problem, ub 200000 | 147932.72 → 147897.65 | 147895.69 → 147889.40 |
| af-synthesis (both rows) | unchanged | unchanged |

The rows without an upper bound now go past the LP optimum through
bound-consistency forcing. On `very-long-running` the dyadic bound is 30566,
the integer optimum (HiGHS, gap 0), and VeriPB certifies it (`--prooflog`,
`VERIFIED BOUNDS 30566 <= obj`); the verbose trace shows no fixing at all, so
all of it comes from forcings found above the root. `kemeny` goes the other
way: it stops after 7 threshold levels rather than 12, at 417. A bound below
the optimum says only that the number is valid, not that the reasoning behind
it is; the moved rows are certified by VeriPB below. The fixture `ept-overflow.lp` (rational only) goes from 22651 to
22928.5 against an integer and LP optimum of 22956.

The fixpoint the loop reaches is not unique, so a change in the order of
inference alone moves a bound either way. What the split must not do is lose a
deduction, and it does not: each side tests exactly what the entry-state scan
tested, and the closure at each threshold contains the old one.

VeriPB certification of the moved dyadic rows (`--proof-opb`/`--proof-pbp`):
| row | certified |
|---|---|
| very-long-running | 30566 ≤ obj |
| kemeny-00043 | 417 ≤ obj |
| problem | 147921 ≤ obj |
| very-long-running, ub 29600 | 29600 ≤ obj (infeasible under the upper bound) |
| very-long-running, ub 40000 | 29528 ≤ obj |
| kemeny-00043, ub 426 | 417 ≤ obj |
| problem, ub 148000 / 150000 / 200000 | **not certified**: each proof exceeds 12 GB |

The upper-bound rows take the upper bound as an unchecked assumption, which is
how the proof log treats it. The `problem` upper-bound proofs were cut off at a
12 GB file-size limit (the disk had 34 GB free, and VeriPB maps the file, so it
cannot read from a pipe); those three rows remain uncertified.

### Row F∅IC on the propagation queue (2026-09-22)

Step 7a of the propagator layer (ALGORITHM.md §6.2). F∅IC swept
every row in index order and repeated the sweep until one gained nothing. Each
row is now an instance on the propagation queue (`foic_prop(c) = 4c+3`,
`FOIC_LEVEL`, above every propagating family). Every row is scheduled once in
index order, so the first round is the old first sweep. After that, a step that
raises the bound by more than the tolerance schedules the rows that share a
non-fixed column with it (`F0IC_WAKE_ALPHA` per column entry visited,
uncalibrated). A row's step depends only on its columns' reduced costs, its own
multiplier and the root closure, and reduced-cost fixing changes none of these,
so the queue reaches the sweep's fixpoint up to order and the tolerance rule. A
round is the set of rows scheduled when the previous round ended. After each
improving round, the full reduced-cost fixing scan, the dual check and the
`Foic` event run as they did after each sweep.

**Step maximality**, checked before the change: re-solving the row's knapsack
straight after each accepted step gave k ≤ 0 on every step, on both backends,
on the regression corpus and on all 923 PB25/MaxSAT 2024 instances at a tick
budget of 10⁸. That is 120,609 dyadic and 119,759 rational steps with no
residue at all. So a row never reschedules itself.

**Regression corpus**, dyadic: every row has the same bound, stop reason and
iteration count as step 6. **Twelve CFN instances**: the same bounds,
iterations, propagator and replay calls. Only the tick totals move, and they
are not a speed measurement: the wake charge is new and uncalibrated.

**Cycles** (`perf stat -r 5` under `taskset`, load < 1, σ ≤ 1.8%), step 6 → 7a:

| instance | cycles |
|---|---|
| kemeny-00043 | 36.85G → 34.96G (−5.1%) |
| very-long-running | 163.9M → 162.2M (−1.0%) |
| problem | 6.296G → 6.251G (−0.7%) |
| problem, ub 200000 | 11.007G → 10.964G (−0.4%) |
| SPOT5 `1401` | 1.308G → 1.277G (−2.4%) |
| CELAR `graph05_r` | 4.066G → 3.890G (−4.3%) |
| CELAR `scen06_r` | 8.099G → 7.824G (−3.4%) |
| Pedigree `langlade3` | 4.464G → 4.311G (−3.4%) |

The saving has not been profiled. The likely source is the knapsacks the sweep
solved again on rows that no step had touched.

**PB25 and MaxSAT 2024** (923 instances, tick budget 3·10⁸, six-way parallel):
587 identical; 284 at the same bound with different ticks; 35 higher; 17 lower.
Most of the moved bounds are budget-limited runs, where the new tick totals
move the cutoff. A few runs converge under both binaries and still move:
eight of the nine PB06 `domset_v500` instances move, both ways (for example
`_13` 98.62 → 94.81, `_21` 95.86 → 96.84), `PB11-n3div36` goes 314.54 → 314.17,
and `PB15eval-edgecross14-019` goes −122 → −127. Two SMTI instances now
converge where they were cut off (`SMTI_25000_10_0.75_2` 2 → 4,
`SMTI_25000_5_0.75_3` 424 → 436).

Three throwaway variants separate the causes:

- **No tolerance gate** (every applied step schedules its neighbours): the
  same bounds as 7a on all of them. The tolerance rule is not the cause.
- **Each round sorted by row index**: `n3div36` and `edgecross` return to
  step 6 exactly; `domset` still differs.
- **A sweep in index order that solves only the rows marked by a
  wake**: exactly step 6 on all nine `domset` instances. A marked row ahead of
  the cursor runs in the same pass, as in the sweep, whereas the queue defers
  it to the next round.

So every converged move comes from the order within later rounds. The
locality argument and step maximality hold: solving only the scheduled rows
loses no step. The FIFO order is kept deliberately, since step 7c puts BC on
the same queue, and the fixpoint is not unique.

VeriPB (`--proof-opb`/`--proof-pbp`, dyadic 7a) verifies the 7a bound on every
converged instance whose bound moved: `domset` `_18` 96, `_20` 97, `_21` 97,
`_13` 95; `SMTI_25000_10_0.75_2` 4; `SMTI_25000_5_0.75_3` 436;
`edgecross14-019` −127; `n3div36` 315 (each `VERIFIED BOUNDS … <= obj`).

### Does DAC gain from a second round after F∅IC? (2026-09-22)

This was the question to answer before putting DAC on the queue (step 7b). A
throwaway build ran DAC and F∅IC alternately after the first F∅IC fixpoint.
Each round was a full DAC pass followed by F∅IC to its fixpoint, stopping when
DAC applied no step or the bound gained no more than the tolerance. Run on the
`evalgm` CFN corpus, dyadic, with a tick budget of 3·10⁹ and no upper bound.

On all 268 instances that reached the loop, the second DAC pass applied **zero
steps**, not merely steps below the tolerance. The bound gain was 0 on every
one. The other 13 instances, all of `Warehouse`, cannot be loaded. The first
run, six at a time without a memory cap, grew to about 10 GB of virtual memory
per process and set off the OOM killer. A rerun two at a time, capped at 4 GB
of address space per process (`ulimit -v`), hit the cap on all 13 within 26 s,
before preprocessing. The cause is size, not a leak: each file lists about two
tuples per binary cost function and gives the rest a default cost, but the
tables are expanded in full. `capa` has 100,000 binary functions over domains
of up to 100 values (20.1 M tuples), `capmp1` 40,000 over 200 (16.0 M), and
`capmq1` 90,000 over 300 (54.1 M). Warehouse needs a table representation
that does not give every tuple an indicator variable.

So at the root without an upper bound, one DAC pass followed by F∅IC already
reaches the joint fixpoint of the two. Scheduling DAC on rc events would only
add overhead there. What could still wake DAC is a change to the root closure
during F∅IC, which is step 7c (bound consistency on the same queue, with an
upper bound).

### Bound consistency and F∅IC to a joint fixpoint (2026-09-22)

Step 7c of the propagator layer (ALGORITHM.md §6.2).
Before this, the root closure was built once before F∅IC. The reduced-cost
fixings that F∅IC's steps made reached the closure only at the first
`prepare_pass` of the threshold loop, and the literals that extension forced
never came back to F∅IC. Now, after F∅IC drains, the closure is extended with
any new fixings. F∅IC then resumes on the rows over the new closure literals,
and the two alternate until F∅IC fixes nothing new. The new counter
`root_closure_rounds` reports how many extensions ran.

It changes nothing measured:

- **Regression corpus, upper-bound rows** (dyadic): identical bounds, stop
  reasons and iteration counts. One round runs on `very-long-running` (29600,
  40000) and on `problem` (148000, 150000, 200000), and its F∅IC applies no
  step. None runs on `af-synthesis` or `kemeny`. Both backends' regression
  suites pass unchanged.
- **CFN with the file's upper bound** (`--wcsp-ub`, tick budget 3·10⁹, all 268
  instances that load, 4 GB cap): identical bounds and iterations, and
  `root_closure_rounds` is 0 on every one. With the header bound, F∅IC fixes no
  column that the entry scan had not already fixed.

The loop costs nothing when it does not run. It is kept because it closes the
gap the old ordering left open: an F∅IC fixing whose forced consequences would
change a knapsack. No test so far exercises it with effect. A tight upper bound
(the optimum) on the PB corpus would be the next place to look, but the corpus
records no optima.

### A binary propagator for arity-2 tables (2026-09-22)

Step 8 of the propagator layer (ALGORITHM.md §7.5, derived liveness). Above the root, a cost function of arity 2 no
longer writes a tuple indicator to the trail when a value of its scope is
removed. Its sweep treats the tuple `(a,b)` as live for the row of `(u,a)` when
`y_ab` is not 0 on the trail (a seed or the root closure) and `x_{v,b}` is not
0, or is 0 through a blocked row. A pruned value's explanation adds the row of
each dead value `(v,b)` where the general table added the row that removed
`y_ab`. That is the same row, so the combination is the same. Step 4 (fix the one
tuple left) is not run. The root closure keeps the general algorithm.
`--no-binary-tables` selects the general algorithm for binary tables, for
measurement.

Bounds, tick budget 3·10⁹, all 36 CELAR and SPOT5 instances, step 7c against
step 8 (dyadic, 4 GB cap):

- **Converged runs, 32 instances:** the same bound on all but `scen06`, which
  goes from 3.004240 to 3.003590. That is a different fixpoint, reached in 110
  VAC iterations instead of 165. The trajectory changes on graph05 (22 → 10
  iterations), graph06 (33 → 12), 1401, 408, 412, 414 and 503–509. The order of
  fixings changes because step 4's deductions now arrive through the
  normalization rows, and the explanations change with it. No other cause was
  looked for.
- **Budget-limited runs, the four other CELAR instances:** every bound is higher
  at the same tick budget. graph11 goes from 2670.5 to 2737.2, graph13 from
  8878.3 to 9060.0, scen07 from 24915.9 to 27417.8, and scen08 from 17.08 to
  25.44. They run 134–244 VAC iterations instead of 30–73. The binary constants
  are uncalibrated, so this does not mean the solver is faster. It means the
  tick budget buys more iterations.

Cycles (`perf stat -e cycles -r 3`, `taskset -c 3`, load average below 1, both
runs reaching the same bound except scen06):

| instance | step 7c | step 8 | change |
|---|---:|---:|---:|
| scen06 | 8.22·10⁹ | 4.25·10⁹ | −48.3% |
| graph06 | 8.31·10⁹ | 5.00·10⁹ | −39.8% |
| graph05 | 3.89·10⁹ | 2.57·10⁹ | −33.9% |
| 1401 | 1.28·10⁹ | 1.14·10⁹ | −10.8% |
| 505 | 170·10⁶ | 154·10⁶ | −9.8% |
| 1407 | 2.86·10⁹ | 2.76·10⁹ | −3.5% |
| CELAR6-SUB4 | 828·10⁶ | 819·10⁶ | −1.1% |
| 509 | 1.075·10⁹ | 1.066·10⁹ | −0.8% |

On graph05, graph06 and scen06, part of the gain comes from needing fewer
iterations, not from cheaper ones. SPOT5 is the mixed case (ternary functions
stay on the general path), and its gain is smaller. Retained.

`vac-calibrate` on graph05, 1401 and 505 puts the three instances at 0.97,
1.25 and 1.18 ns/tick. It flags none of the new regions
(`table_bin_sweep`, `table_bin_support_search`, `table_bin_explain`), so no
constant is re-priced.

VeriPB (`--proof-opb`/`--proof-pbp`, then `veripb`) verifies every bound that
moved or took a different trajectory among those checked: SPOT5 503, 408, 505
and 412; CELAR scen06 (4), graph05 (221), and the budget-limited graph11
(2738), graph13 (9061), scen07 (27418) and scen08 (26). The CELAR proofs were
only checkable after the emitter fix in the next entry.

Tests: `local_polytope_bound_never_exceeds_the_optimum` now also runs the
general algorithm on binary tables (`set_binary_tables(false)`), with and
without the pure-LP per-iteration dual check. The regression corpus has no
tables and is unchanged.

### Two quadratic costs in the proof log (2026-09-22)

Certifying step 8 on CELAR exposed two costs that grow quadratically. Neither
had shown up on the PB and MaxSAT instances certified before.

- **Emitter.** `reduce_row` rewrites a row with the fixed columns substituted.
  Each call built a `PolBuilder` with one `BigInt` per column, looped over the
  whole assignment, and collected the result over every column. That is rows ×
  columns, and on a local polytope every tuple is a column. On scen08 (tick
  budget 3·10⁹), writing the proof took about 18 minutes against 5 s for the
  solve. Now `reduce_row` reuses one scratch builder, emptied after each row,
  and visits only the row's columns in increasing order. The proof text is
  unchanged (byte-identical on graph05), and scen08's proof is written in 7.9 s.
- **Checker.** The final bound's `pol` pushed every scaled row and then added
  them with a chain of `+`. VeriPB adds two constraints in time linear in their
  size, so the chain builds one growing sum and costs time quadratic in the
  number of terms. scen08's proof was still being checked after 41 minutes.
  `PolBuilder::finish` now sums the terms as a balanced tree. scen06 (415,721
  rows in the final bound) checks in 1.3 s, and scen08 in 4.9 s.

Still dense: the reduced-cost path builds a `PolBuilder::new(nv)` per fixing.
It runs only with an upper bound, and nothing measured has hit it yet.

### Ternary tables: the refactored layer against the old table (2026-09-22)

The ten Pedigree instances are almost entirely ternary, so step 8 leaves them on
the general table algorithm. Three builds were compared:

- `ec36e949`, the first table propagator: tuple indicators off the trail, no DAC.
- `0e99e781`, the table before the propagator layer: tuples on the trail,
  removal row by row, DAC.
- The current branch.

All runs are dyadic with tick budget 3·10⁹. Cycles are from
`perf stat -e cycles -r 3` under `taskset -c 3`, with load below 1 (σ ≤ 2%).

| instance | iterations (ec36 / 0e99 / now) | cycles `ec36e949` | cycles `0e99e781` | cycles now | now vs `0e99e781` | now vs `ec36e949` |
|---|---|---:|---:|---:|---:|---:|
| moissac1 | 0 / 0 / 0 | 15.7M | 16.4M | 16.7M | +1.8% | +6.3% |
| moissac4 | 0 / 0 / 0 | 14.9M | 15.9M | 16.3M | +2.8% | +9.5% |
| moissac3 | 0 / 0 / 0 | 47.2M | 52.6M | 54.3M | +3.4% | +15.0% |
| moissac2 | 0 / 0 / 0 | 2.13G | 2.22G | 2.28G | +2.3% | +6.9% |
| langladeM7 | 23 / 14 / 14 | 401M | 522M | 485M | −7.2% | +20.9% |
| langladeM2 | 94 / 45 / 51 | 1.82G | 2.27G | 2.07G | −8.7% | +13.7% |
| langladeM4 | 59 / 49 / 53 | 1.91G | 2.61G | 2.38G | −8.7% | +24.9% |
| langladeM9 | 26 / 17 / 18 | 3.10G | 3.82G | 3.55G | −6.9% | +14.7% |
| langlade3 | 43 / 33 / 46 | 3.51G | 4.37G | 4.28G | −2.0% | +22.1% |
| berrichon1 | 26 / 23 / 24 | 10.07G | 9.93G | 9.73G | −2.0% | −3.3% |

Every build reaches the same bound on every instance.

- **Against the old table (`0e99e781`).** Where the VAC loop runs, the current
  code is 2–9% faster. Where it does not run (moissac, 0 iterations), it is
  2–3% slower. Those runs are loading and preprocessing only. The likely
  cause is the setup the layer adds per solve (the watch index and the
  queue), but that was not profiled.
- **Against the first propagator (`ec36e949`).** On the langlade instances the
  current code is still 14–25% slower, although it needs fewer iterations on
  all of them but langlade3. That build is the one that never wrote
  tuple indicators to the trail. The cost that step 8 removed for binary tables
  is still paid here: step 2's row scans, and trail entries that replay and
  conflict analysis walk. berrichon1 is the exception at −3%.

This is the measurement the binary propagator left open for arity 3. Deriving liveness from
r − 1 value indicators would remove that cost here as well.

### Covering explanations, derived liveness at every arity, reason payloads (2026-09-22)

The last three steps of the propagator layer (ALGORITHM.md §7.4–7.5). Dyadic, tick budget 3·10⁹. Cycles are
from `perf stat -e cycles -r 3` under `taskset -c 3` with load below 1
(σ ≤ 3%). Bounds come from a 3-way parallel sweep over Pedigree (10), SPOT5
(20), CVPR/GeomSurf-3 and -7 (300 each) and MRF/Linkage (22).

**Step 1: the covering explanation (`--table-cover`), tuples on the trail.**
The explanation of a value removed for lack of support chooses its rows among
all the removed values that kill each charged tuple. Rows that are some tuple's
only candidate come first. The remaining tuples add what is left of their
charge to a candidate already chosen, or else to the candidate shared by the
most tuples. The baseline is the row that removed each tuple (`Removal`),
which is today's `explain_support`, unchanged. Counters from an instrumented
build (not committed), per explanation:

| family | rows, removal → cover | tuples left negative, removal → cover |
|---|---|---|
| Pedigree (langlade3) | 2.13 → 2.01 | 1.42 → 0.73 |
| GeomSurf-3 | 1.59 → 1.49 | 0.47 → 0.38 |
| GeomSurf-7 | 1.60 → 1.55 | 0.74 → 0.84 |
| Linkage | 1.33 → 1.34 | 0.78 → 0.78 |

SPOT5 never explains a table removal (0 explanations), so it cannot measure
this. Its tables fire at the root only. On GeomSurf-7, preferring a row that
is already chosen raises its weight and adds surplus on its other tuples. The
greedy trades literals for surplus there, and loses.

Bounds: identical on Pedigree, SPOT5 and GeomSurf-3. Different on 9 of 300
GeomSurf-7 instances (4 higher, 5 lower) and 7 of 22 Linkage (2 higher, 5
lower). Different fixpoints, not errors (VeriPB below). Pedigree cycles,
removal → cover: langlade3 −12.2%, langladeM2 −5.1%, langladeM9 −2.1%,
langladeM7 +0.2%, berrichon1 0%, langladeM4 +3.7%; −2.8% in total, following
the iteration counts. **Kept as an option, not the default.**

**Step 2: derived liveness at every arity.** The binary propagator's
liveness test generalizes: a tuple is live when its indicator is not 0 and the
value at every other position is not 0 (or is 0 through a blocked row). Above
the root no tuple is fixed to 0, and a removal is explained by the cover over
the value rows (with `Removal`, each tuple's earliest-removed value). Arity 2
keeps its one-lookup path and is bit-identical. Bounds against tuples on the
trail: identical on Pedigree, SPOT5 and GeomSurf-3. On GeomSurf-7, 8 higher and
1 lower of 300. On Linkage, 3 higher and 3 lower of 22. Pedigree cycles:

| instance | trail, removal | derived, removal | derived, cover |
|---|---:|---:|---:|
| langladeM7 | 497M | 450M (−9.4%) | 437M (−12.2%) |
| langladeM2 | 2.05G | 1.68G (−18.0%) | 1.62G (−21.2%) |
| langladeM4 | 2.36G | 1.98G (−16.0%) | 1.98G (−16.1%) |
| langladeM9 | 3.51G | 3.21G (−8.7%) | 3.19G (−9.1%) |
| langlade3 | 4.33G | 3.70G (−14.5%) | 3.52G (−18.7%) |
| berrichon1 | 9.73G | 9.08G (−6.6%) | 9.09G (−6.6%) |

Against `ec36e949`'s cycles in the previous entry, which were measured in
another session, derived + removal is between −10% (berrichon1) and +12%
(langladeM7); the previous entry had the current code 14–25% slower on the
langlade instances. So most of that gap is closed, not all. **Made the
default** (`--no-derived-tables` restores tuples on the trail). The default
therefore changes trajectories on tables of arity ≥ 3; the regression corpus
has no WCSP instance, so no fixture moves. VeriPB verifies derived + removal
and derived + cover on langlade3, langladeM2, langladeM9, berrichon1,
SPOT5/408, Linkage/pedigree44 and pedigree23. Trail + cover is verified on
langlade3, langladeM2, langladeM9, langladeM7 and berrichon1. (pedigree23 has an
objective offset of 72. The printed bound included it and the OPB objective did
not, so VeriPB certified 2183 for a printed 2254.32. The offset is now the OPB
objective's constant term, and VeriPB certifies 2255, with and without
`--wcsp-ub`.)

**Step 3: reason payloads.** `Group` and `GroupExplained` are merged into
`Family { rule, data }`. The family answers `explained(rule)` for conflict
analysis, and gets `data` back in `explain`. Tables write 0. `Reason` grows
from 12 to 16 bytes. Bit-identical: same bounds, iterations and ticks. Cycles
at tick budget 10⁹: CELAR scen06 −0.8%, graph11 −1.0%, SPOT5/1407 −0.3%,
langladeM2 +1.8%, langlade3 +1.7%. Neutral within noise.

### The propagator layer: what the design settled, and what it left out (2026-09-23)

The design document for the propagator layer (BOUND_QUALITY.md §3) is retired.
ALGORITHM.md §7.4–7.5 describes what was built, and the entries above record
each step's measurements. What is kept here is the reasoning that the code
does not show.

**Why the layer was rebuilt.** The first table propagator was one object that
owned every cost function (8858 on `berrichon1`) behind an interface that asked
every propagator about every fixing. So it carried its own queue, its own
variable-to-row index and its own per-function event lists. A second family
(alldifferent, flow) would have repeated all three. The layer inverts this: the
engine owns scheduling, and a family owns only its algorithm and its state.
The three queues of the old propagation loop (rows, groups, knapsack, an `if`
chain) became the levels of one queue.

**The steps, and whether each changed trajectories.**

| step | change | trajectory |
|---|---|---|
| 1 | `StampSet`; the table pass renamed DAC | bit-identical |
| 2 | one queue with priority levels | bit-identical |
| 3 | families and dispatch | bit-identical |
| 4 | watch index and group watches | bit-identical |
| 5 | one table algorithm at the root and above it, idempotence | changed |
| 6 | bound consistency split into two sides | changed |
| 7a | row F∅IC on the queue | order within later rounds only |
| 7b | DAC on the queue | dropped: a second pass never applied a step |
| 7c | root closure and F∅IC to a joint fixpoint | inert on everything measured |
| 8 | binary propagator | changed |
| 9–11 | covering explanation, derived liveness at every arity, reason payloads | changed (9: option only; 11: bit-identical) |

**Decisions that went against an earlier draft.**

- *The engine does not own event storage.* A draft had one engine-owned
  intrusive-chain arena for every family's delta. A family's `notify` decides
  what to store instead, and the table kept `Vec<Vec<u32>>` with a lazy
  generation clear. The headers cost about 213 KB on `berrichon1` (0.01% of its
  1.75 GB), and each delta element triggers a row scan of up to 784 entries, so
  the pushes are about 1% of the work they schedule. With derived liveness,
  above the root only the root closure and `--no-derived-tables` use the delta
  at all.
- *No per-instance flags.* Interest, priority and idempotence are answered by
  the family, per algorithm, so adding a family adds no per-instance byte. The
  engine stores a kind byte, a queue stamp and a stale count per instance.
- *No per-mode algorithm.* The root once ran bound consistency row by row on
  the member rows, and above the root a different support algorithm. With the
  normalization rows present, the support algorithm plus "one tuple left ⇒ fix
  it to 1" deduces everything row-by-row bound consistency does, case by case,
  and a debug assertion checks it after every root closure.
- *DAC, not F∅IC proper, for tables.* F∅IC proper would extend only up to the
  least projected cost and move it straight into the bound. DAC is stronger,
  because what it leaves on the target's values is cost a later function over
  the same variable can use.
- *The self-event rule is the idempotence flag.* Dropping a propagator's own
  events is sound exactly when it is idempotent. The linear rows' ad hoc
  "skip my own row" and the table's re-notification of its own removals both
  became this rule.
- *Each side of a row is its own propagator.* This removed the within-row
  fixpoint loop. The alternating-reason fixture was the hazard, and it is ruled
  out by chronological reasons (each call records its own cutoff), not by the
  split.

**The covering explanation, worked.** A ternary function over `(u,v,w)` with
domains `{0,1,2}` for `v` and `w`. The pivot is `x_{u,a}`. The trail removes
`v0` (position 3), `w0` (5), `w1` (6) and `v1` (8), then `x_{u,a}` (9). Tuples
`02` and `22` are dead by their seeds, and every other tuple has charge 1.
Tuples `12`, `20` and `21` have one killer each, `v1`, `w0` and `w1`, and
those three rows also cover `00` and `01`. The minimum cover is those three
rows, with surplus −1 on `10` and `11` (both unavoidable). The earliest-killer
rule, walking tuples in row order, takes `v0` for `00`, `w0` for `10`, `w1` for
`11` and `v1` for `12`: four rows, surplus −1 on `00`, `01`, `10` and `11`. On
real instances the difference is a few percent of rows, and on GeomSurf-7
(domain 7) the greedy's preference for an already chosen row raises that row's
weight and increases surplus (entry above). A better greedy would weigh the
surplus a row adds against the literal it saves. Not tried. Nor was the exact
minimum, a small integer program per explanation, run offline to see how far
either rule is from it.

**Left out, and what would need it.**

- *Reason annotations.* `Family { rule, data }` carries a `u32` that tables set
  to 0. The per-pass arena that alldifferent would index with it (a Hall set
  recorded at the time of the fixing) is not built.
- *Materializing derived zeros.* Derived liveness assumes no other constraint
  reads a table's tuple indicators, which the declaration guarantees. A
  constraint over tuple indicators would need the table to write the zeros it
  derives for the tuples that constraint watches, through the group watches
  that already exist.
- *Tables without a tuple per entry.* CFN Warehouse (13 instances) lists about
  two tuples per binary function and gives the rest a default cost; expanded,
  one tuple indicator per tuple, it needs 16–54 M indicators and does not load
  under a 4 GB cap (entry "Does DAC gain from a second round after F∅IC?").
- *Tick constants.* `TABLE_DERIVED_*` and `TABLE_COVER_ALPHA` are
  uncalibrated, and `vac-calibrate` has not been run at arity 3. The arity-2
  constants were checked in the band on graph05, 1401 and 505.

### Where the time goes on CFN tables: vac-lp against toulbar2 (2026-09-23)

toulbar2 19be2468 (built RelWithDebInfo with frame pointers) ran `-A -bt=0 -e=0
-dee=0`, and vac-lp ran on the dyadic backend. Both were pinned to one core and
sampled with `perf record --call-graph fp`. The wall times below are for
preprocessing. The machine showed about 80% iowait, which traced to i915 page-flip
waits rather than disk or swap.

| instance | toulbar2 `-C 1` | toulbar2 `-C 1e6` | vac-lp (time to toulbar2's bound, final) |
|---|---|---|---|
| graph06_r | 4123, 0.21 s | 4123, 0.23 s | 4123, 0.75 s |
| graph11_r | 2684, 0.58 s | 2827, 13.5 s | 2684 at 3.1 s, 2827 at 83 s; 2834.35 at 275 s |
| scen07_r | 28499, 2.24 s | 28885, 10.2 s | 28499 at 9.6 s, 28885 at 12.7 s; 29788.17 at 260 s |
| langlade3 | 34, 0.76 s | 34, 0.88 s | 39, 0.53 s |
| SPOT5/1407 | 165673, 0.85 s | 165676, 2.03 s | 162675.5, 0.33 s |

**toulbar2** (graph11, scen07 at `-C 1e6`): pass 1, the instrumented hard AC, is
66–69% inclusive, and `VACBinaryConstraint::revise` alone is 45–48% self, scanning
the d×d cost matrix. Pass 2 (killer counters) is 5–6% and pass 3 (the EPTs) is
about 2%. Soft AC re-propagation afterwards is 15–18%. VAC covers binary cost
functions only (`c->isBinary()`), which fits its weaker bounds on langlade3 and
1407. `INCREMENTALVAC` carries the pass-1 closure over when a θ level ends with no
conflict.

**vac-lp**, inclusive:

| | graph11_r | scen07_r |
|---|---:|---:|
| step size (`compute_step_size`) | 31% | 40% |
|  of which `refine_step_toward` (dyadic finest-step search) | 14% | 18% |
|  of which Rational breakpoint sweep and sort | ~9% | ~12% |
| all prechecks (nearly all under step size) | 21% | 26% |
| conflict analysis | 30% | 27% |
|  of which table `explain` | 5% | 5% |
| table `replay` | 16% | 7% |
| table `propagate` | 11% | 10% |
| `apply_ept` | 4% | 5% |
| parse + encode | <1% | 1.4% |

The two solvers are close to mirror images. toulbar2 spends about 70% in
propagation and about 8% producing and applying the dual step. vac-lp spends about
60% on conflict analysis and step size, and about 25% on table propagation, replay
and liveness. `TableGroups::live` alone is 12–17% self. The table layer is not
where the gap is. The gap is the per-step cost, about 15 ms on scen07, times the
number of steps: about 800 EPTs to reach 28885.

`refine_step_toward` binary-searches the precision of a step whose optimum is
non-dyadic (WCSP directions routinely give sevenths and thirds). Each probe is a
full precheck, so a step costs several prechecks. Capping the exponent reached the
same bounds in about the same time (scen07, 60 s):

| `--refine-max-exp` | 28885 at | steps | 29500 at |
|---:|---:|---:|---:|
| 30 (default) | 12.7 s | 805 | 30.1 s |
| 10 | 11.4 s | 767 | 26.8 s |
| 0 (coarsest) | 12.7 s | 1010 | 37.4 s |

The cap moves the time by 10–20%, not a factor. On the Rational oracle, 58% of
steps are non-dyadic, and the run blocks on denominators at 25639 after 30 s, so
it is no alternative. Directions for a real speed-up: fewer, larger steps per
analysis, as toulbar2 applies every EPT of one pass-2 walk at once; a precheck
cheaper than a full pass over the direction; and a native dyadic breakpoint sweep
instead of `Ratio<i64>`.

#### Try the exponent cap before binary-searching the step precision (2026-09-23)

`refine_step_toward` binary-searched p in [p_lo, E] for the finest candidate
`floor(k·2^p)/2^p` whose precheck passes. Instrumented on scen07_r and graph11_r,
all 1200 calls fit at the cap p = E = 30, so each spent about 5 full prechecks
climbing to an answer the first probe at the cap would have given. The cap is now
probed first, and the search runs below it only when the cap does not fit. Because
fitting is monotone in p (9453cc1b), the chosen step is the same, and the
trajectory is identical: bound by bound on scen07_r, graph11_r, graph06_r, 1407
and langlade3, and all 11 regression entries pass. Only the tick totals move,
because fewer prechecks run.

To reach the same trajectory point (single pinned runs, same line of `--verb`),
scen07_r took 33.5 s against 39.3 s (1.17×), and graph11_r 34.3 s against 38.8 s
(1.13×). Retained.

#### The breakpoint sweep without `Ratio<i64>` (2026-09-23)

On the CFN tables, the profile of the step-size sweep showed the running slope,
accumulated in `Ratio<i64>` (its adds and gcd reductions), at about 10% of the
run and the breakpoint sort at about 4%. Every breakpoint `rc/|c_j|` was divided
into a `Ratio` as it was formed.

The dyadic backend now keeps each breakpoint as the undivided pair
(`Scalar::Quotient`, `DyadicQuotient`), sums the slope natively (widening to
`Ratio` only from a sum that does not fit), and divides only the step the sweep
chooses. Pairs are compared exactly by cross-multiplication in `i128`
(`dyadic::cmp_products`, which cannot overflow). The `Ratio<i64>` backend still
divides when a breakpoint is formed, so the oracle is unchanged. The ordering
went through four versions, timed to the same trajectory point, alternating
pinned runs, scen07_r and graph11_r:

| ordering | sort share | against the previous commit |
|---|---:|---|
| exact comparison in the sort | 14% | scen07 about 8% slower |
| `f64` filter inside the comparator, exact when close | about 10% | — |
| sort by `f64` key, then an exact insertion pass | 2.3% | 1.05–1.08× |
| sort by `f64` key, sweep runs of close keys whole | 2.3% | **1.07–1.10×** |

The comparator-based filters lost because a branching comparator defeats the
standard sort's branch-free partition, and because each sorted element held two
dyadic pairs (56 bytes). Sorting 16-byte `(key, index)` pairs by an integer key
fixed both. The last step came from the observation that the sweep needs exact
order only where it stops: the slope after a run of close keys does not depend
on the order within it (ALGORITHM.md §10.1). A shortcut returning `Equal` for
identical pairs made no measurable difference and was dropped.

The trajectory is identical to the exact sort on all five instances and on both
regression suites; tick counts are unchanged, since the charges are the same.
It is not identical to the previous commit everywhere: on `scen08_r` the old
code discards iteration 458 (13 discarded iterations against 12), where one of
its `Ratio<i64>` divisions or slope sums overflowed, and the new sweep takes a
step there. The final bound moves from 31.44 to 34.13 (below).
The LP instances (problem.lp with `--upper-bound 200000`, af) are unchanged in
time. Retained. What is left of the sort (about 2%) could go to a weighted
selection of the stopping breakpoint, which needs no sort at all.

### toulbar2 after the step-size changes; protein design; scen08's fixpoint (2026-09-23)

Time for vac-lp (8a491b16, dyadic) to reach toulbar2's VAC bound (`-A -bt=0
-e=0 -dee=0`), pinned to one core, 120 s limit, with "old" the binary before
the two step-size changes above (53fc9e00). Costs are integers, so a bound
above b − 1 counts as b. Each tb2 cell is the bound and the preprocessing time.

| instance | tb2 `-C 1` | old / cur | tb2 `-C 1e6` | old / cur | final bound old / cur |
|---|---|---|---|---|---|
| graph05 | 221, 0.10 s | 0.25 / 0.25 | 221, 0.10 s | 0.25 / 0.25 | 221 / 221 |
| graph06 | 4123, 0.20 s | 0.62 / 0.61 | 4123, 0.22 s | 0.62 / 0.61 | 4123 / 4123 |
| scen06 | 0, 0.09 s | 0.10 / 0.10 | 2, 0.18 s | 0.26 / 0.26 | 3.0036 / 3.0036 |
| graph11 | 2684, 0.59 s | 2.04 / 1.84 | 2827, 13.5 s | 57.6 / 48.3 | 2833.0 / 2833.7 (limit) |
| scen08 | 11, 0.77 s | 1.17 / 1.12 | 38, 10.5 s | never / never | 31.44 / 34.13 |
| graph13 | 9176, 2.27 s | 7.8 / 7.1 | 9342, 29.9 s | never / never | 9329.4 / 9331.6 (limit) |
| scen07 | 28499, 2.10 s | 9.4 / 8.1 | 28885, 9.5 s | 12.3 / 10.7 | 29784.9 / 29787.3 |
| SPOT5 1407 | 165673, 0.84 s | never | 165676, 2.0 s | never | 162675.5 / 162675.5 |
| langlade3 | 34, 0.76 s | 0.35 / 0.35 | 34, 0.89 s | 0.35 / 0.35 | 39 / 39 |

Against unscaled toulbar2, vac-lp is now 2.6–3.8× slower on the CELAR graph
and scen instances (it was up to 10× in "Time to toulbar2's bound"), even on
scen06, faster on langlade3. Against the scaled run it is 1.12× on scen07 and
3.6× on graph11. graph13 is still climbing at the limit (9274 at 30 s, 9332 at
118 s; 9338.6 at 300 s), so "never" there is time, not a lower fixpoint.

**Protein design** (`evalgm/CFN/ProteinDesign`, binary tables over large
domains), same setup with a 300 s limit, taken while builds ran on the other
cores:

| instance | tb2 `-C 1` | cur | tb2 `-C 1e6` | cur | final bound, time |
|---|---|---|---|---|---|
| 2TRX.11p.8aa | 178435, 0.036 s | 0.090 | 178440, 0.042 s | 0.103 | 178440.0, 0.15 s |
| 1PGB.11p.9aa | 125303, 0.042 s | 0.127 | 125306, 0.044 s | 0.144 | 125306.0, 0.23 s |
| 1HZ5.12p.9aa | 150598, 0.041 s | 0.171 | 150598, 0.047 s | 0.171 | 150600.7, 0.28 s |
| 1UBI.13p.9aa | 159226, 0.061 s | 0.429 | 159237, 0.096 s | 0.456 | 159262.5, 1.5 s |
| 2PCY.18p.8aa | 307613, 0.092 s | 0.338 | 307639, 0.110 s | 0.491 | 307640.1, 0.89 s |
| 1PGB.11p.19aa | 285033, 0.71 s | 3.31 | 285016, 0.81 s | 3.15 | 285218.1, 10.5 s |
| 1HZ5.12p.19aa | 342252, 0.84 s | 5.43 | 342275, 1.04 s | 5.61 | 342401.9, 19.9 s |
| 1CM1.17p.19aa | 743645, 1.39 s | 5.85 | 743645, 2.06 s | 5.85 | 743645.0, 8.1 s |
| 1UBI.13p.19aa | 372956, 1.35 s | 28.8 | 372962, 1.80 s | 29.1 | 373263.0, 118 s |
| 2DHC.14p.19aa | 1408772, 3.27 s | 38.9 | 1408805, 3.39 s | 39.7 | 1408898.9, 109 s |

vac-lp converges on all ten, at or above toulbar2's scaled bound, but reaching
toulbar2's bound takes 2.5–7× as long on the small ones and 12–21× on 1UBI and
2DHC with 19 amino acids. There an iteration takes about 40 ms and a direction
has about 68000 variables (1UBI: 188 M direction variables over 2756
iterations); the domains are large, so almost every direction carries tuple
indicators by the thousand. Not yet profiled.

**scen08's lower fixpoint.** Final bound on every code-changing commit from
ec36e949 (all converged, `VAC-consistent`):

| commit | bound | iterations |
|---|---:|---:|
| ec36e949 tables | 38.18 | 4509 |
| 626761de tuple indicators on the trail | 31.02 | 1924 |
| f85d1e17 … 261b6df1 | 29.62 | 3196 |
| 0f95ddc9 … 98d68576 | 31.94 | 2867 |
| a43ce3e1 … 8939f4e6 | 31.44 | 3458 |
| 8a491b16 | 34.13 | 3401 |

The drop is 626761de, the half of that commit that changes the trajectory
(its commit message says the trait half is bit-identical). The other CELAR
instances did not drop there (NOTEBOOK "Record wall-clock timings": graph13 and
scen06 end higher at 626761de), and each later commit moves scen08 up or down
by a few units, so this reads as the loop landing in different VAC fixpoints
rather than as weaker propagation. It is not the stopping rule: without the
per-step tolerance stop 8a491b16 converges at 34.147 after 6942 iterations
(76 s), against 34.132. Whether ec36e949's 38.18 fixpoint is reachable again
by some choice of direction is open.


#### Profiles: graph13 and 1UBI.13p.19aa against toulbar2 (2026-09-23)

Same builds and method as "Where the time goes on CFN tables" (frame pointers,
one pinned core, quiet machine). vac-lp ran 60 s, toulbar2 to completion.

**graph13_r.** toulbar2 `-A` reaches 9176 in 2.3 s, `-A -C 1e6` 9342 in 31 s
(7092 iterations, about 4.4 ms each). As on graph11, 80% is pass 1 and
`VACBinaryConstraint::revise` alone is 55% self. vac-lp reaches 9176 at 6.7 s
and 9300 at 46 s (2574 iterations, about 19 ms each). Inclusive:

| | graph13_r |
|---|---:|
| conflict analysis | 37% |
|  of which the trail walk above the wall (coefficient test and literal decode per entry) | about 28% |
| table replay | 25% |
|  of which `TableGroups::live` | 24% |
| table propagation | 13% |
| step size (prechecks 7%) | 11% |

Three quarters of an iteration go to walking the trail and re-deriving tuple
liveness from it. Nearly every trail entry is a tuple indicator with a zero
coefficient in the direction, and `live` reads trail values tuple by tuple.
Both costs scale with the trail length, which tuple indicators set, not with
the direction.

**1UBI.13p.19aa.** toulbar2 without `-A` (EDAC only) reaches 371615 in 0.92 s,
of which about 0.4 s is decompression and parsing; `-A` adds 1341 in 0.4 s
more (372956 at 1.33 s). VAC is 5% of the `-A` profile; `findFullSupport`
under DAC and EAC is most of the rest. vac-lp's DAC and F∅IC give 367567 at
1.0 s, EDAC's 371615 takes 196 VAC iterations (6.7 s), and toulbar2's VAC
bound 577 iterations (17.3 s, 13×). About a third of the gap is VAC iterations
doing what EDAC does in one pass. An iteration costs about 26 ms:

| | 1UBI.13p.19aa |
|---|---:|
| conflict analysis (candidate scoring 11%) | 37% |
| step size | 32% |
|  of which prechecks | 28% |
| `apply_ept` | 10% |
| table replay, explain, propagate | about 15% |

Directions carry about 68000 variables here, and every precheck is a pass over
all of them with random reads of reduced costs and coefficients, so a step
costs about three passes before the one that applies it.

#### Stop the conflict-analysis walk at the seeds (2026-09-24)

Binary tables write no tuple indicator above the root, but a tuple indicator
whose reduced cost reaches θ is still a virtual seed, and the seeds are one
trail segment `[wall, virtual_end)` laid down before propagation. Conflict
analysis walked it entry by entry only to keep each seed as it is. The walk now
stops at `virtual_end` (`ConflictContext::seeds_end`; a debug build asserts the
segment holds only seeds), as it already stopped at the root closure.
`CA_TRAIL_SCAN_ALPHA` is charged for the entries walked, so tick counts drop.
The trajectory is otherwise unchanged (both regression suites pass, and the
`--verb` lines match to the cut-off). Iterations in 30 s, pinned:

| instance | before | after | |
|---|---:|---:|---:|
| graph13_r | 1662 | 2284 | 1.37× |
| 1UBI.13p.19aa | 1087 | 1288 | 1.18× |

Retained.

#### A dense value array on the trail (2026-09-24)

`Trail::value` read `position[j]` and then the literal at that position, two
dependent loads, and table support checks make one call per tuple (most of
`TableGroups::live`, 24% of graph13). `Trail` now also keeps one byte per
variable (unassigned, false, true), maintained by every mutator; `value` and
`is_fixed` read it alone. A debug build checks it against `position`. The
trajectory is unchanged. Iterations in 30 s, pinned, two alternating runs each,
against the previous commit:

| instance | before | after | |
|---|---:|---:|---:|
| graph13_r | 2227, 2207 | 2533, 2549 | 1.14–1.16× |
| 1UBI.13p.19aa | 1215, 1215 | 1317, 1313 | 1.08× |

Retained.

#### One precheck per step instead of three (2026-09-24)

A step prechecked its direction three times: the coarsest dyadic step, then the
finest one (`p = E` in `refine_step_toward`, which almost always fits), then the
chosen step again inside `apply_ept_with_buffers` before writing it. Now the
finest candidate is prechecked first (a finer step that fits implies the
coarser one does), and a passed precheck arms the buffers with its step; apply
writes the buffered updates when asked for that step, and a debug build
recomputes and compares them. Apply's tick charge also stopped counting the
direction through `Ratio` conversions. The trajectory, ticks included, is
unchanged. User-mode cycles to a fixed tick budget (about 1200 iterations),
pinned, three alternating runs:

| instance | before | after | |
|---|---:|---:|---:|
| graph13_r | 55.3 G | 50.6 G | 1.09× |
| scen07_r | 45.4 G | 39.5 G | 1.15× |
| 1UBI.13p.19aa | 108.6 G | 87.5 G | 1.24× |

Retained. The remaining pass could go to a sufficient O(1) test that every
update fits, with apply computing the updates itself and the full precheck as
the fallback.

#### Re-profile after the three changes (2026-09-24)

Same method as "Profiles: graph13 and 1UBI.13p.19aa against toulbar2", 60 s.
Time to toulbar2's bounds (toulbar2 `-A`: graph13 9176 at 2.3 s, 1UBI 372956 at
1.33 s):

| | before | after |
|---|---:|---:|
| graph13_r to 9176 | 6.7 s | 4.3 s |
| graph13_r at 60 s | 9306.8 | 9329.8 (still below toulbar2's scaled 9342) |
| 1UBI to EDAC's 371615 | 6.7 s | 4.8 s |
| 1UBI to 372956 | 17.3 s | 11.2 s |

Inclusive shares now:

| | graph13_r | 1UBI.13p.19aa |
|---|---:|---:|
| conflict analysis | 17% (was 37%) | 33% |
|  of which candidate scoring | 8% | 17% |
| step size | 17% | 40% |
|  of which precheck | 6% | 21% |
|  of which breakpoint sweep (sort 5%) | 5% | 10% |
| table replay | 33% | 6% |
|  of which `TableGroups::live` | 25% | – |
| table propagation | 16% | – |

graph13 is now mostly table support checks (replay and propagation, about
half), the same work as toulbar2's `revise`. On 1UBI, candidate scoring
(`candidate_proxy_score`) builds and sorts its own f64 breakpoint list, 5.5%
in the sort alone, and the chosen direction's breakpoints are then built and
sorted again by the exact sweep.

### The breakpoint sweep by selection, and one structural step per candidate (2026-09-24)

Three changes, following the re-profile above. Cycles are `perf stat -e
cycles:u`, pinned to one core, median of three, at the tick budgets the
previous entries used (graph13_r 12.8·10⁹, 1UBI.13p.19aa 23.8·10⁹, scen07_r
12.8·10⁹). The first two are bit-identical to the binary before them, step for
step.

| ×10⁹ cycles | graph13_r | scen07_r | 1UBI.13p.19aa |
|---|---:|---:|---:|
| before (acf062f3) | 47.93 | 37.77 | 82.13 |
| `Dyadic::to_f64` without `exp2` | 46.59 (−2.8%) | 35.54 (−5.9%) | 77.08 (−6.1%) |
| selection alone | 47.56 (−0.8%) | 36.57 (−3.2%) | 77.70 (−5.4%) |
| both (bb0f641b + 0e12a118) | 45.54 (−5.0%) | 34.11 (−9.7%) | 73.66 (−10.3%) |

- **`Dyadic::to_f64`** multiplied by `exp2(exp)`, a libm call that the profile
  showed as `scalbn` at 4% on 1UBI. It now builds the power of two from its
  exponent field, as `abs_upper_f64` already did. Retained.
- **Weighted selection instead of a sort** (the linear-time continuous
  knapsack), in both breakpoint sweeps. Three attempts:
  1. A hand-written three-way partition with exact dyadic sums per half was
     *slower* than the sort, 26% of 1UBI's cycles in scoring and step size
     against 22%. The partition branches on every element where pdqsort's does
     not, and summing every half exactly costs as many dyadic additions as
     there are breakpoints, where the sorted sweep adds only up to the stop.
  2. `select_nth_unstable` as the partition: the partitions fell to 3% (from
     8% in the sorts), but the exact sums still gave back 3.8%.
  3. Decisions on `f32` deltas, one exact sum over the prefix, and a fallback
     to the full sort if an approximate decision proves wrong. Retained.
  A proptest with up to 440 breakpoints, many equal and near-equal keys, checks
  the result against an exact sort.
- **One structural step per candidate.** Conflict analysis scored candidates
  with an `f64` copy of the sweep and the step computation then rebuilt and
  swept the winner's breakpoints exactly. Scoring now runs the exact structural
  step (`ept::structural_step`) and the selected candidate's result goes to
  the step computation (`step_size_from_structural`). The score is exact now,
  so a close choice between two candidates could go the other way; on these
  instances only one candidate is ever a direction (`both=0`), and the step
  sequences are identical. Wall time to the same step (two runs each):
  scen07_r 39.0 → 35.8 s (−8%), 1UBI 36.2 → 33.6 s (−7%), graph13_r unchanged
  (±1.5%). Retained.

Ticks: the n·log n sort charges (`EPT_BREAKPOINT_SORT_ALPHA`,
`CA_SCORE_SORT_ALPHA`) and `CA_SCORE_ALPHA` are gone. `EPT_BREAKPOINT_ALPHA`
now prices building and selecting, linear in n, at 30 (33.7 ns measured). The
precheck had no charge of its own and had been priced, silently, by the sort
charge in the same region; once that went it showed as a 1.1 s gap. It now has
`EPT_PRECHECK_ALPHA` = 29 (32.6 ns per entry), charged after the step
computation's prechecks and on apply's own precheck. `EPT_ALPHA` fell from 19
to 4 (4.4 ns): since apply writes buffered updates (f166e11c) it had read
0.18 ns/tick. After the change the three regions read 0.93–1.11 ns/tick against
an average of 1.15. The trajectory is unchanged; only where a tick budget stops
moves. The regression suites pass on both backends.

Left over: the building and selecting still costs 34 ns per breakpoint, and the
precheck 33 ns per entry. Conflict analysis also folds the effective RHS a third
time (`ca_final_rhs_check`) after scoring has established it is positive for
the winner.

### One gathered list per candidate, and the effective RHS computed once (2026-09-24)

The profile after the entry above (1UBI.13p.19aa, cycles): the precheck 17.6%,
41% of it on two loads, the direction's coefficient and the reduced cost, both
from dense arrays indexed by variable through the direction's dirty list; the
structural step 6.8%; and the effective RHS folded four times per selected
candidate — the conflict-analysis gate, its final `R ≤ 0` check, the structural
step and the end of every precheck — for 7.3% together, half of it on the
coefficient load.

The gate's pass now gathers the variables with a non-zero coefficient into one
contiguous list of `(j, c_j, s_j, fixed)` and stores `R_eff` with it
(`ept::DirectionVars`). The breakpoint build reads the reduced costs into the
list as it goes — only for candidates that pass the gate, which on 1UBI and
scen07 is never the first — and the prechecks, the final check and the bound
increment read the list and the stored value. Conflict analysis keeps two
lists, swapped with the candidate snapshot, and hands the winner's to the step
computation with its structural step. Paths without conflict analysis gather
their own. Debug builds check that the handed-over list matches a fresh gather.

Wall time to the same step (pinned, two runs each, step sequences identical):

| instance | before | after | |
|---|---:|---:|---:|
| graph13_r | 38.5 s | 35.3 s | −8% |
| 1UBI.13p.19aa | 30.3 s | 24.6 s | −19% |
| scen07_r | 39.3 s | 37.9 s | −4% |

Retained. On the rational backend the gate now folds with the i128 `_wide`
operations the step computation always used, rather than `Ratio<i64>`'s own
`checked_add`, which can overflow on an intermediate whose reduced result fits;
a candidate the old gate rejected on such an overflow can now be scored.
Neither regression suite moved.

Ticks: the precheck fell from 32.6 to 12.4 ns per entry and is now counted over
non-zero variables only; `EPT_PRECHECK_ALPHA` 29 → 12. The gate rose from 3.95
to 7.5 ns per entry, since it now also writes the list; `CA_RHS_GATE_ALPHA`
4 → 7. `CA_RHS_FINAL_ALPHA` is gone with the walk it priced. Afterwards the
gate, structural step, step size and apply regions read 0.83–1.19 ns/tick
against an average of 1.13.

### Stopping at the first breakpoint; replay on and off (2026-09-24)

toulbar2's VAC takes as its step the smallest `cost/k` over the killers it
walks back through, which is the first breakpoint of its direction. vac-lp
sweeps every breakpoint for the optimum. An instrumented build counted how
often the optimum lies past the first positive breakpoint: never, on graph11,
scen07, 1UBI.13p.19aa, kemeny, problem.lp and af-synthesis; on PB06 domset in
50–63% of the steps, where the first breakpoint gains 0.55–0.65 of the
optimum's increase. So on the weighted CSP instances the first breakpoint is
the optimum, and toulbar2's step is optimal for its directions. Where it is
not, the difference is real: `min x1 + 3x2 + 5x3` subject to
`x1 + x2 + x3 ≥ 2` gains 2 at the first breakpoint and 4 at the optimum.

The breakpoint build now finds the first positive breakpoint and the delta
sum of its ties exactly, and folds breakpoints at zero into the slope. If the
slope is not positive past the first breakpoint, the step is there (or at the
hard cap below it) and no sweep runs; otherwise only the breakpoints above the
first are swept (ALGORITHM.md §10.1). The result is the one the full sweep
gives. A breakpoint minimum over the fixed literals alone would not do: a
propagated literal's breakpoint can come first.

Wall time to the same step (pinned, two runs each, step sequences identical;
PB06 domset_13 also identical, too short to time):

| instance | ratio |
|---|---:|
| graph13_r | 0.97, 0.98 |
| 1UBI.13p.19aa | 0.95, 0.90 |
| scen07_r | 0.94, 0.98 |

Retained. Both regression suites unchanged.

Ticks: `EPT_BREAKPOINT_ALPHA` now prices the build alone, 21.6 ns per
breakpoint (30 → 20). The sweep has its own region and constant,
`EPT_SWEEP_ALPHA`, per breakpoint past the first. It is 12, the difference
from the constant it was split from, since no instance measured (58 sweeps
on domset) runs it enough to fit.

**Replay on and off.** `--no-replay` (`Solver::set_replay`) turns the guided
replay of §7.3 off. On graph11, graph13 and scen07 replay cuts propagation
time per iteration by 11–25%, and on those three and 1UBI.13p.19aa the bound
reached in the same time is higher with replay. It stays on.

### The knapsack's sort on the slow corpus instances (2026-09-24)

Asked whether the step computation's two ideas — select rather than sort, and
stop at the first breakpoint — carry over to the knapsack step of propagation
(§7.2), which sorts every row by ratio before its greedy scan. Measured on the
slowest instances of each corpus by process wall time (the corpus guide
artifact): six PB25, five MaxSAT 2024 and six MIPLIB 2017, each run once under
`perf record` (pinned, `-F 999`) and once under a build counting, per knapsack
call, the row length `n` and the number of variables the scan reads before it
stops.

| instance | solve (s) | process (s) | sort, % of solve | knapsack, % of solve | mean `n` | mean scanned |
|---|---:|---:|---:|---:|---:|---:|
| PB25 dobutsu-shogi | 0.55 | 6.9 | 2.4 | 12.0 | 2.8 | 1.8 |
| PB25 FoolSolitaire c24 | 0.41 | 3.8 | 1.0 | 10.7 | 4.4 | 3.4 |
| PB12 NG.dot luby | 0.39 | 2.3 | 3.1 | 18.3 | 5.7 | 3.1 |
| PB24 SMTI 25000 | 0.41 | 4.3 | 2.2 | 14.8 | 13.3 | 1.8 |
| PB06 simp-nonunif 02 | 0.45 | 2.3 | 0.0 | 10.1 | 1.0 | 0.9 |
| PB06 wnq mw99_5 | 0.94 | 1.7 | 2.4 | 9.5 | 2.0 | 2.0 |
| switchingactivity 80 | 0.68 | 5.0 | 0.5 | 11.5 | 1.7 | 1.6 |
| relational-inference rc-3 | 51.3 | 55.2 | 0.0 | 0.0 | 2.0 | 1.1 |
| haplotyping ped2 | 2.17 | 6.3 | 0.0 | 4.2 | 1.0 | 0.9 |
| correlation-clustering Vowel | 0.86 | 4.9 | 0.7 | 12.5 | 3.0 | 2.6 |
| CSG140-140-46 | 1.40 | 3.4 | 0.1 | 6.8 | 3.0 | 3.0 |
| a2864-99blp | 1.12 | 16.3 | 0.7 | 1.9 | 62.5 | 62.5 |
| **scpn2** | 3.65 | 18.3 | **37.1** | **53.1** | **2477** | **2.0** |
| rwth-timetable | 27.7 | 37.4 | 0.5 | 2.9 | 10.8 | 9.7 |
| tpl-tub-ws1617 | 2.04 | 11.5 | 8.4 | 24.6 | 7.2 | 4.0 |
| neos-2991472-kalu | 0.66 | 6.5 | 4.1 | 24.8 | 755 | 753 |
| graph40-80-1rand | 0.46 | 5.4 | 1.2 | 13.0 | 3.4 | 2.5 |

"Knapsack" is every symbol of the step: the sort, `solve_knapsack_with_buffers`,
and `fill_knapsack_vars`, `knapsack_solve_is_skippable` and the split
propagation in `propagation.rs`. Solve time is the solver's own; the rest of the
process is parsing and model construction, which dominates everywhere but
relational-inference and rwth-timetable. Shares of a sub-second solve rest on a
few hundred samples.

- **The sort is small except on long rows.** Rows average 1–13 variables on
  fifteen of seventeen instances, and there the sort is at most 3% of the solve.
  The rest of the step, 5–20%, is per-call work on short rows — the gather, a
  division per variable for its ratio, the forcing pass — which is the call
  volume the rejected knapsack-ordering experiments already pointed at.
- **scpn2 is the exception, and the first-breakpoint shape exactly.** Set
  covering with rows of about 2,500 unit-weight variables and a right-hand side
  of one: the scan stops after two variables, having sorted 2,477. The sort is
  37% of the solve; the whole step 53%. The dual it needs is the smallest ratio
  and, for the interval the fallback reconstructs, the next one — two minima,
  found in one pass. tpl-tub-ws1617 (8%) has the same shape more mildly.
- **kalu sorts long rows it then reads to the end** (755 variables, 753
  scanned), so there a stop-early shortcut saves nothing and only selection's
  linear bound could help, on 4%.
- **The first-item test on its own buys nothing measurable**: where the scan
  stops at the first variable most often (simp-nonunif 74%, relational-inference
  90%), rows have one or two variables.
- 97–100% of calls end in the fallback — an inequality row filled exactly,
  whose dual is then read from the interval between the chosen and unchosen
  ratios. That reconstruction depends on which variables are below and above
  the split, not on their order, so the greedy scan's whole result is a
  threshold partition. Selection can produce it.

Implemented in the next entry.

### The knapsack split by selection (2026-09-24)

The previous entry's scpn2 shape, implemented for the set-covering and
hitting-set rows that MaxSAT and BOUND_QUALITY direction 4 produce. A row of
more than 64 variables (`KNAPSACK_SELECT_MIN`) whose reduced right-hand side is
below 8 (`KNAPSACK_PREFIX_MIN`) no longer sorts up front: one pass keeps the 8
smallest ratios, sorted, at the front of the row, by comparing each variable
against the largest kept and inserting it when smaller. With integer weights
the fill ends within `residual` variables, so the scan almost always stops
inside that prefix; if it reads past it, the rest of the row is sorted then.
Short rows, and long rows with a larger right-hand side, sort whole as before,
so their trajectory and ticks are unchanged. The sort and the selection are
each charged where they happen (`knapsack_sort`, the new `knapsack_select`),
not together after the scan, so that `vac-calibrate` can tell them apart.

Timings, pinned, two runs each, bounds identical:

| instance | before (s) | after (s) | ticks before | ticks after |
|---|---:|---:|---:|---:|
| scpn2 | 3.05 / 3.23 | 2.06 / 2.12 | 2.58e9 | 6.66e8 |
| tpl-tub-ws1617 | 1.84 / 1.90 | 1.82 / 1.83 | 8.58e8 | 8.24e8 |
| neos-2991472-kalu | 0.61 / 0.62 | 0.615 / 0.621 | 1.112e9 | 1.112e9 |

A bound sweep over the 512 corpus instances with a row longer than 64 and a
recorded wall time under a minute (102 MaxSAT 2024, 162 PB25, 248 MIPLIB 2017;
3-way, 6 GB cap) gave identical bounds and stop reasons on 511; the 512th,
neos-5100895-inster, produced no bound on either binary within 300 s.

scpn2 loses a third of its process time. Its ticks fall by more than its time
because the whole sort had been overpriced there: `KNAPSACK_SORT_ALPHA`'s
`p·log₂p` term fits 3.1 ns per unit on these two instances against 7 ticks,
inside the band. `KNAPSACK_SELECT_ALPHA` = 5 is fitted at 4.5 ns per variable
(scpn2 and tpl-tub-ws1617, 3e8 ticks, quiet machine).

Rejected on the way:

- **Geometric prefixes** (select 8, then 16, 32, … as the scan reads on): kalu,
  whose 755-variable rows are read to the end, went from 0.61 to 0.93 s. The
  repeated selections cost more than the one sort they replace.
- **`select_nth_unstable_by` for the prefix**: about 18 ns per variable, four
  times the single-pass insertion, which rarely inserts after the first few
  variables.
- **No right-hand-side gate**: kalu +7%. Its rows are long but have a large
  right-hand side, so the prefix is always overrun and the selection is pure
  overhead.

**Tie order.** Ties at the split may fall in a different order than a whole
sort puts them, and which variables are forced can depend on it. That was
already so: a whole sort forces differently for a different input order when
ties at the split mix complemented and non-complemented variables. The dual
`y_c` is the same either way. So a unit test compares both orderings against
an exact oracle instead of against each other: random rows of 65–185 variables,
with and without negative coefficients, residual 0–7, an inequality or an
equality, each forcing checked to hold in every optimum of the row's LP (the
optimum with the variable fixed at the forced value equals the row's, and moving it
off costs more). Both orderings give equal `y_c` and valid forcings on both
backends.

**Open: the dyadic backend forces with a wrong dual when the split ratio is
not dyadic.** The oracle test first used arbitrary weights and failed, on both
orderings, on the dyadic backend only. When the split variable's ratio `c/w`
is not representable (`ratio_parts` returns `None`, e.g. −2/3), the scan
leaves `y_c` unset and the fallback, which skips variables without a ratio,
reads the dual from the interval between the remaining ratios — here −1/2. The
forcing pass then uses that dual: in a 66-variable row with residual 5 and
slack price 1, variable (a = 3, c = −2) was forced to 1 while the row's LP
optimum −17/3 has it fractional. The EPT takes its step from the reduced costs
and keeps dual feasibility, so the bound is probably safe and a false conflict
costs at most an unproductive direction, but the deduction itself is wrong and
this has not been checked with VeriPB. It predates this change. The test now uses
power-of-two weights. A likely fix is to decide the forcing signs with
`cmp_ratio` against the split's `(c, w)`, which needs no division, or to skip
forcing when the split's ratio is blocked; VeriPB is the check either way. Fixed in "The knapsack's dual as an exact fraction" below.

### The knapsack's dual as an exact fraction (2026-09-29)

The open finding above, checked and fixed. **VeriPB first.** A counting build
found the blocked split followed by forcings on 17 PB25 instances (PB06 domset
up to 2781 times in 3·10⁷ ticks, mitre, n3div36, the PB15 `hw` family) and
nowhere in MaxSAT 2024 or the regression corpus, whose weights are mostly 1.
Five of them, proof-logged at that budget, all verified: the wrong forcings
feed only θ-gated propagation inside a pass (the root closure runs bound
consistency alone), so the worst they do is a conflict that conflict analysis
turns into a direction, and the step is taken from the reduced costs.

**The fix.** The scan now keeps its dual as the fraction `(c, w)` of the split
literal (`Price` in `knapsack.rs`), with the materialized value alongside when
it exists: a price with a value compares and prices exactly as before, and
only a blocked one goes through cross-multiplication. The fallback interval
and the forcing pass read these prices, so a non-dyadic split is the exact
dual, and a forcing's sign is that of `c_k·w − c·w_k`. The returned `y_c` is
rounded down to the finest dyadic when it is not one; every reader takes it
from below (ALGORITHM.md §7.2). Rounding up instead gave identical results on
the four instances tried — at `2^-62` the difference is gone in F∅IC's step
coarsening. The oracle test is back to weights 1–5; it fails on the old code.

**Bounds.** On the 33 PB25 instances with any blocked split, the dyadic bound
moved on all 33; the rational oracle is identical on 32 and differs by 24
ticks (same bound) on one, where a ratio overflowed and is now compared
exactly. Against the oracle, the new dyadic bound is closer on the knapsack
and scheduling families (knapPI_14 −14.3M → −541k against −540k; BA_RDC4
fibo −2.83M → −359k against −358k; NG −4.26M → −297k against −296k) and on
lp4l (985 → 1609 against 1695). mitre moved −25478 → 2438 (oracle −9573) and
domset_13 95 → 100 (oracle 90), above the LP bound by bound-consistency
forcing; both verified by VeriPB, with n3div36, lp4l, opm2-z9-s14, knapPI_3_50
and hw32. It fell on the PB15 `hw` family (hw128-vm90p 114.4 → 106.1, oracle
114.4) and on two domset instances. MIPLIB 2017 at 5·10⁷ ticks and 90 s (415
of 1065 finish on both): 388 identical, 6 same bound with different ticks, 17
up (f2gap801600 26549 → 52079, cap6000 −13.0M → −2.96M, mitre, mik, opm2), 4
down (f2gap201600 −0.9%; n3div36 −18% and tpl-tub-ss16/ws1617 −0.7…−1.4%, all
three budget-limited). f2gap801600, cap6000, mod010 and mik-250-20-75-1
verified. Cycles on scpn2 and kalu (no blocked split): unchanged.

**Why hw fell: F∅IC's step, not the knapsack.** hw32 runs one VAC iteration,
so its bound is F∅IC's, and F∅IC reads only `y_c`. The old code read `y_c`
from the next ratio up, an overshoot; F∅IC then rounds `k = y_c − rc_slack`
down to the *coarsest* power of two below it (`coarsen_step_toward_zero`),
losing up to half the step, and the overshoot happened to compensate. With the
step rounded to `2^-30` instead (§10.2's finest-step policy, which F∅IC does
not use), hw32 and hw128 return exactly to the oracle's 26.9 and 114.4,
knapPI_3_50 reaches the oracle's −2255.24 (from −10997), mitre rises to 6157,
and domset_17 falls to 92.6 (oracle 92.1). Not retained here: it is a separate
change to the step policy and wants its own sweep (BOUND_QUALITY.md §7).


### The knapsack split by weighted selection (2026-09-29)

The prefix selection above covers long rows with a right-hand side below 8. A
long row with a larger one was still sorted whole, although the greedy fill's
result depends only on which variables lie below the split. The breakpoint
sweep solves the same problem — the point where a running sum, taken in order
of a ratio, crosses a threshold — by weighted selection (§10.1), so the
knapsack now uses the same algorithm, with two changes that the sizes and the
data forced.

**Where it applies.** A statistics build over PB25, MaxSAT 2024 and MIPLIB 2017
(60 s each, 6 GB cap) found 246 instances, all PB25 and MIPLIB, with rows of
more than 64 variables and a residual of at least 8: 282k calls over 76M
row-variables. Of these, the sweep's algorithm as ported left 23% unsorted
below the window and 17% above it, but sorted the other 60%, because ties are
everywhere: on kalu, a2864-99blp, splice1k1i and k1mushroom every row has a
single ratio, and the 16-ulp margin that makes the approximate order exact
pulled the whole row back into the window.

**Variants**, solve time (`time_secs`, pinned, median of five) relative to the
whole sort, bounds identical:

| instance | whole sort (s) | sweep's algorithm | exact 3-way | + all-equal check | retained |
|---|---:|---:|---:|---:|---:|
| pb-fit2d | 1.37–1.44 | −45% | −40% | −44% | −43% |
| PB11 n3div36 | 0.16 | −42% | −33% | −42% | −42% |
| PB24 KE_680_004 | 0.08 | −39% | −33% | −31% | −40% |
| PB24 KE_610_007 | 0.08 | −36% | −33% | −39% | −39% |
| PB25 bnn … norm_1 | 0.06 | −29% | −17% | −30% | −31% |
| supportcase19 | 2.9–3.2 | −22% | −18% | −19% | −21% |
| tpl-tub-ss16 | 1.9–2.0 | −5% | −12% | −1% | −12% |
| tpl-tub-ws1617 | 2.1–2.2 | +4% | 0% | +7% | −4% |
| PB25 bnn … norm_inf | 0.03 | +24% | 0% | 0% | 0% |
| splice1k1i | 0.10 | +23% | 0% | +1% | −1% |
| datt256 | 0.17 | +9% | −3% | +1% | +1% |
| neos-5052403-cygnet | 0.31 | +6% | −3% | +4% | 0% |
| neos-2991472-kalu | 0.64–0.66 | +30% | 0% | +8% | +2% |

The columns come from three sessions of the same binaries; between sessions
the tpl-tub rows move by up to ten points (the exact partition read −1% and
−12% on tpl-tub-ss16), the others by about three.

- **The sweep's algorithm as it stands** (approximate `f64` keys, exact integer
  weight sums, 16-ulp widening, the window sorted exactly) wins where ratios are
  many and the fill lands inside the row, and loses up to 30% where they are
  all equal: it computes a key per variable and partitions the row, then
  sorts all of it anyway.
- **An exact three-way partition** (less / equal / greater than a median-of-
  three pivot's exact ratio) handles ties by construction — a row of one ratio
  goes to the equal part in one pass, and when the fill ends among the equal
  variables they are a tie order and need no sort — but its exact comparisons
  cost a third of the gain on the rows with many ratios.
- **The sweep's algorithm with an all-equal check** in the key pass fixes the
  single-ratio rows but still pays the key pass's division per variable on
  kalu, and a window swollen by a long run of equal ratios at the split
  (tpl-tub, cygnet, two values per row) is still sorted.
- **Retained:** one exact pass first, which returns at once for a row of one
  ratio and otherwise stops at the first different ratio; then the sweep's
  algorithm; and a window left longer than 64 by the widening is finished by
  the exact three-way partition instead of a sort. The two costs the sweep
  avoids by approximating — exact sums and exact comparisons — are cheap here:
  the weights are integers, and a row's ratios are usually precomputed values.

Rows with a right-hand side below 8 keep the prefix pass: at 4.5 ns per variable
it beats any partitioning on scpn2 (the sweep's algorithm there was 37% more
ticks and no faster).

A bound sweep over 396 instances, the 246 and 150 others with long rows,
120 s each, against the whole sort: 395 identical in bound and stop reason. The
one that moved, PB12 NG.dot_luby_0null0mast…K192, falls from −3352 to −8196
(LP optimum −3183.8, HiGHS); VeriPB verifies −8196. It is a tie order: the whole
sort reaches −8196 too when each row is reversed before it is sorted, and the
new ordering reaches −3352 on reversed rows. The Rational backend gives the
same two values.

Ticks: `knapsack_partition` (`KNAPSACK_PARTITION_ALPHA` = 5) is charged per
variable partitioned, read by the margin pass, or checked by the all-equal
pass; `vac-calibrate` on pb-fit2d, n3div36, supportcase19 and KE_610_007 reads
5.4 ns per variable, 1.08 ns/tick against an average of 0.97. The exactly
sorted window keeps `knapsack_sort`.

### Where PB solve time goes, and RoundingSat's LPs (2026-09-29)

**PB25 corpus (413 `OPT-LIN` instances).** Solving is a third of the wall time
(84 s of 253 s at 3-way parallelism; parsing and decompression take the rest),
and 85 instances solve in over 0.1 s. 135 of the 222 that RoundingSat also
reaches take no VAC iteration: F∅IC and the root propagation already reach the
fixpoint. The trace regions of the 53 instances above 0.3 s (`vac-calibrate`,
self time as a share of `solve`):

| region | weighted | median |
|---|---:|---:|
| propagation loop (`propagation`, `replay`, `restart`, `enqueue_scan`, BC closure) | 70.8% | 70.8% |
| F∅IC (`foic_pass`) | 19.6% | 20.5% |
| conflict analysis | 0.5% | 0.0% |
| EPT step | 0.1% | 0.0% |
| other | 9.0% | 7.8% |

Inside it, a perf classification of the 85 slower instances (leaf-first, by
function) puts 13% of solve time in the knapsack, 27% in the bound scans and in
applying their fixings, and 16% in the row activity bounds kept on fixing and
undoing. The perf split undercounts the loop itself, which is inlined into
`vac_with_stats` without frames. Families differ: pebbling, cudf and the `j*`
scheduling instances spend 85–96% in the loop, with the knapsack at 2–15%; the
`mul_*_shg` multipliers spend 70–80% in F∅IC, most of it knapsack.

**RoundingSat's LPs.** RoundingSat (commit d4edbf7, in `../../roundingsat`) was
patched to write the LP just before each SoPlex call, with the bounds the
trail sets, at calls 0, 1, 4, 16, …, 1024 (`RS_DUMP_LP=<prefix>`,
`build-dump/`). It ran with its default LP configuration (LP on, Gomory and
learned-constraint cuts) for 30 s on 369 of the instances; 1335 LPs were
converted to integer LP files. The root LP is the corpus LP plus two
objective-bound rows. The later ones add learned constraints and cuts
(pebbling r22: 1.9k → 11k rows) and fix many variables. vac-lp solves them
fast: median 11 ms for the root, 5 ms at call 1 or later and 3 ms from call
256, with a 90th percentile of 58 ms. On the 101 later LPs above 20 ms, F∅IC is
the largest region (45% weighted), then the BC closure rebuild (14%), the
propagation loop (12%) and `build_csc` (7%). By ticks, F∅IC is 47% knapsack
solves, 35% per-row work and 18% waking rows.

Two cautions. SoPlex's LP writer is very slow on large LPs; four instances
(composed pebbling, dobutsu) stalled for minutes inside it and were killed.
RoundingSat's `total solve time` excludes part of the search (on
`matrix_5x3_9` its propagation time exceeds it), so rates use CPU time.

**Rates.** VAC iterations per second of solve time against RoundingSat's
conflicts per CPU second, over the 222 instances where both are non-zero:

| | p10 | p25 | p50 | p75 | p90 |
|---|---:|---:|---:|---:|---:|
| VAC iterations/s | 15 | 59 | 455 | 5.8k | 14.8k |
| RoundingSat conflicts/s | 57 | 163 | 437 | 1.4k | 3.6k |
| ratio | 0.06 | 0.25 | 0.87 | 5.5 | 18 |

The ratio spans 0.014 to 513 (a standard deviation of 0.94 in log10) and is
consistent within a family: frb 0.05, bnn 0.06, wnq 0.15, maxcut 0.16, `j*`
0.2; domset 8.9, linearized pebbling 10.6, factor 13.6, `s*` 20.

**A crash found on these LPs.** A learned constraint with weights near 2^42 made
the knapsack's ratio order intransitive: some cross-products overflowed and
were called equal while others ordered, and the sort panicked. Fixed by exact
comparison (`Scalar::cmp_scaled`, bb327a11); VeriPB verifies both backends'
bounds on the dump that crashed.

**Against SCIP and SoPlex (2026-09-30).** The same dumps, each solved cold by
SCIP 10.0.3 (presolve and LP), SoPlex 8.0.3 alone (SCIP's LP solver and
RoundingSat's) and vac-lp, one after another in the same job, 3 jobs at a time.
On the 946 LPs that all three solve (313 root, 633 later):

| | p50 | p90 | p99 | total |
|---|---:|---:|---:|---:|
| vac-lp | 4 ms | 65 ms | 1.5 s | 57 s |
| SoPlex | 40 ms | 3.3 s | 45 s | 1973 s |
| SCIP | 80 ms | 7.9 s | 55 s | 2814 s |

Where either takes 50 ms or more, vac-lp is faster than SoPlex on 95% of them
(median time ratio 0.05) and than SCIP on 99% (0.02). The two measure
different things: vac-lp stops at a VAC fixpoint, which equals the LP optimum
on 40% of these LPs, with a median relative gap of 3.4% (pebbling r22 at call
1: 1779 against 5742). No bound exceeds the optimum. A quarter of the dumps
(251) are infeasible, cut off by the objective-bound row, and vac-lp proves only
8 of them infeasible; the rest end with a finite bound. RoundingSat uses the LP
mainly for these Farkas certificates. RoundingSat also warm-starts SoPlex from
the previous basis and caps its pivots, so the cold SoPlex times overstate what
a call costs it.

### The Farkas oracle LP at the fixpoint, and the knapsack's dual as a step (2026-09-30)

**The oracle LP.** `vac-lp --write-oracle-lp <file>` writes the feasibility LP
of BOUND_QUALITY.md §1.3 at the final state, with θ set by `--oracle-theta`
(default 0). Columns with a positive reduced cost, and the crisp closure, are
fixed and substituted out. Rows with a multiplier above θ become equalities
(`tight_rows`). The objective is empty. Rows that the fixed columns alone
violate are counted (`violated_rows`, and `over_satisfied_rows` when a tight
row is over-satisfied) and either written with a `+ 0 x0` marker or dropped
(`--oracle-drop-violated`). `--write-dual` writes the multipliers and reduced
costs.

The sweep used the 179 RoundingSat dumps where SoPlex and SCIP each take at
least 1 s and vac-lp is at least 5× faster. The binary was the one before the
fix below. HiGHS 1.14 and SoPlex 8.0.3 solved the oracle cold, 120 s limit:

| oracle outcome | n | SoPlex p50 / p90 / max | HiGHS p50 / p90 | SoPlex time / original LP's, p50 / p90 |
|---|---:|---|---|---|
| infeasible | 117 | 0.09 / 2.15 / 58.6 s | 0.04 / 0.65 s | 0.3% / 13% |
| feasible | 54 | 1.5 / 18 s | 1.3 / 37 s | 31% / 104% |
| SoPlex timeout | 8 | | | |

The free support is large (2k–400k columns). Forty-three LPs had rows that the
fixed columns violated outright (maxcut 8k–61k per LP, opm2 7k–21k,
ss97 4.5k). Such a row is a conflict that VAC should have seen, and it led to
the bug below.

**The knapsack's dual is a step, and the callers read it as a total.** The row
knapsack prices its variables at `knapsack_cost`, which is net of every
multiplier, the row's own included. Its LP dual is therefore a *change* `t` to
the row's multiplier `p`, with `t ≥ −p`. Since the first F∅IC commit (a203c407)
the callers had read it as the new total:

- F∅IC stepped by `y_c − p`;
- propagation raised an LP-dual conflict only when `y_c > p`.

A row whose multiplier was already positive therefore never saw a second raise
unless it was worth more than the first. Separately, the exact-fill fallback
returned a value that depended on the order of tied ratios, because it skipped
complemented variables.

It had gone unseen for three reasons. The first F∅IC pass has `p = 0`, where
change and total coincide. Later misses need other rows to raise a row's costs.
Bound propagation at the θ level catches many of those anyway.

**The fix (both backends).** The knapsack now computes the exact interval
`[lo, hi]` of optimal steps. `lo` is the split ratio. `hi` is the next ratio
above it when the fill is exact, and the split ratio otherwise. For an
inequality, both are raised to `−p`. The knapsack returns the point of the
interval nearest zero: the least change that attains the row's optimum.

It forces `x' = 1` when `c − hi·w < 0` and `x' = 0` when `c − lo·w > 0`.
By strict complementarity these are exactly the variables that take one value
in every optimum, so the forcings are sound and maximal. The Phase-B complement
skip, the fallback and the forcing-suppression rules are gone.

The callers changed as follows:

- F∅IC steps by the returned value;
- a conflict needs a positive step, with the same θ gates as before;
- the warm-start check rejects a negative step.

`knapsack_fallback` became `knapsack_interval` (`KNAPSACK_INTERVAL_ALPHA`),
because the pass now always runs; it had run on 97.9% of calls anyway.

The property test `step_is_nearest_optimal_and_forcings_are_exact` checks the
step and the forcings against a breakpoint oracle and `forcing_holds` on
20,000 random rows, and requires the step not to depend on the input order.
The old code fails it on the first case.

**Effect.** The regression corpus is bit-identical on both backends, so no
manifest was re-pinned. The fixed test expectations were updated:
`tests/knapsack_tests.rs`, and in `tests/propagation_tests.rs` the old
`lp_rc_forcing_active_when_y_c_exceeds_theta` pinned the bug itself and became
`lp_dual_conflict_fires_below_the_current_multiplier`. A 5000-instance VeriPB
fuzz run found no failures.

On the 179 dumps, 44 bounds rise and none falls. The total solve time is
unchanged (51.4 s against 52.6 s, run 2-way parallel). Against the LP optimum:

| instance | old | new | LP optimum |
|---|---:|---:|---:|
| maxcut 6-partite n=87 | −3153 | −2241 | ≈ −2170 |
| ss97-2 | −1645 | 834 | 910 |
| BA_RDC4 unif cod3 | −14.67M | −222k | −57.9k |
| KE_610_007 | −9.57M | −84.7k | −26.9k |
| opm2-z9-s14 | −147.1k | −128.2k | −31.5k |
| PB06-30:70:0.5 | −519 | −456 | 8.1 |

Oracle LPs with violated rows fell from 43 to 21. In all but 4 of the remaining
LPs, and in all but one row of each of those 4, the violated rows are tight
rows that the fixed columns *over*-satisfy. Lowering such a row's multiplier
gains bound, and VAC never lowers a multiplier on an inequality row: its θ-level
system propagates only the `≥` side of each row. The oracle LP is that
system with each positively priced row made tight.

**Simplex iterations on the fixed binary's oracle LPs** (all 179; violated
rows dropped; 120 s limit; SoPlex needs 2.1k–91k, median 17k, on the original
LPs):

| HiGHS status | n | presolve | HiGHS iters (med, range) | ÷ original | SoPlex iters (med) | ÷ original |
|---|---:|---:|---|---:|---:|---:|
| infeasible | 133 | 106 | 1.6k, 29–35k | 0.10 | 3.6k | 0.21 |
| feasible | 38 | 0 | 4.8k, 151–87k | 0.61 | 7.2k | 0.86 |
| time limit | 8 | 0 | 46k, 21k–188k | 1.47 | — | — |

(Medians over LPs needing pivots; ratios are per LP against SoPlex on the
original.) SoPlex agrees on status wherever both finish; it timed out on 9 LPs,
HiGHS on 8, and they differ in which: 3 PB09 LPs time out in SoPlex and take
HiGHS 1.0k–3.3k, while g100x100 call 4 and a domset LP time out in HiGHS and
SoPlex finishes. The 8 HiGHS timeouts are mostly PB24 SMTI and Init root LPs.

Presolve deciding infeasibility means bound propagation over the reals, with
tight rows as equalities, already finds the contradiction. So most of what the
oracle adds is the `≤` side of positively priced rows. A feasible oracle LP
costs a cold phase 1 about as much as the whole LP; the dual we hold does not
help a solver that starts from the slack basis.

### The `≤` side of a priced inequality (2026-09-30)

**What.** The oracle study above found that most remaining violated rows are
tight rows that the fixed columns over-satisfy, and that VAC cannot lower a
multiplier because its θ-level system reads only the `≥` side of an
inequality. The slack `s` of `a x − s = b` has reduced cost `p`, the row's
multiplier. So it is thresholded like any variable: exceeding `b` by `u + 1`
units costs at least θ once `(u + 1) p ≥ θ`. Each inequality with `p > 0`
therefore gets a `≤` side `a x ≤ b + u`, `u = ceil(θ / p) − 1`. This is one
less than `floor(θ / p)` when `θ / p` is an integer, which matches a variable
being fixed at `rc ≥ θ`. The side is omitted when `u` reaches the row's span
`Σ max(a, 0) − b`, for rows a group propagator owns, and at the root.

The allowances live in `RootClosureCache` beside the virtual seeds. They are
rebuilt with them (`le_allowance_rebuild`) and patched for a step's dirty
slacks (`le_allowance_patch`), and a debug check compares them with a fresh
computation. Its tick charges were calibrated after the fact (below). Bound consistency tests the
`≤` side as it tests an equality's. Conflict analysis orients an overshoot
conflict, and a reason that a `≤` side forced, with `σ = −1`. The row's slack
coefficient is then positive and caps the step at `p / |λ|`, which is how the
multiplier comes down. The step is the ordinary LP step, computed from `b`.

**Integrality conflicts.** The `≤` side reads the slack as an integer. At
`u = 0` the row `2x2 + 2x4 ≥ 1` of `dyadic-to-r-overflow.lp` becomes `2x2 + 2x4 = 1`, which no 0/1
point satisfies but `x4 = ½` does. The resulting conflict has `R = −1`, and
conflict analysis aborts. The first version treated the abort as a blocked
level. The allowance only shrinks as θ falls, so the same conflict came back at
every level, and the solve ended early:

- `a_coarser_tolerance_stops_sooner_for_less_bound` failed: at tolerance
  `2^-40` the bound stopped where it stops at `2^-20`;
- on PB25, 22 bounds fell, for example Charlotte-06-2_c24 3749 → 3054.

The fix: when an analysis that read a `≤` side yields no direction or a zero
step, retry the level with every `≤` side off until θ changes. Switching off
only the sides that the conflict read was tried first and rejected. On maxcut
5-partite n=90 (470k rows) it made 268 retries, each a full propagation pass,
taking 9.4 s instead of 0.19 s, and the bound did not change. Capping it at
k targeted retries before switching off every side gave Charlotte 4292.5 (k=0),
4368 (k=1), 4090 (k=4) and 4102 (unlimited). The other instances checked were
identical for every k.

**Effect.** This is a deliberate trajectory change. It was checked as follows:

- **Soundness.** Prooflog fuzz with VeriPB found no failures (seeds 7 and 11,
  3000 instances each). The API fuzzer checked 24k programs and 222k proofs
  with no failures. `dyadic_regression.sh` passes, including its exact
  pure-LP dual checks.
- **Regression corpus.** Every change raises the bound except `vlr --ub 29600`,
  which still proves infeasibility, reported at 59139/2 instead of 59167/2.
  Examples: dyadic af 10.39 → 10.78; dyadic `vlr --ub 40000` 29527.9 → 30566;
  rational vlr 29855 → 30543; rational af ub 12 407/36 → 1811/140. Both
  manifests are re-pinned.
- **Fixtures.** covering5 now reaches its LP optimum, 5/2; the test is renamed
  `covering5_reaches_the_lp_optimum`. ept-overflow.lp falls from 45857/2 to
  22700 (LP 22956) on both backends and is re-pinned. That decrease is a
  different fixpoint, not an abort.

| corpus | up | down | same | total time, 3-way parallel |
|---|---:|---:|---:|---|
| RoundingSat dumps (179) | 50 | 0 | 129 | 31.9 → 204.7 s |
| PB25 OPT-LIN (413) | 112 | 7 | 294 | 73.8 → 174.0 s |

Dump examples:

- KE_610 −84698 → −26985.4, its LP optimum;
- KE_680 −89646 → −44485;
- mul_8_3 17 → 28;
- opm2-z7 −47937 → −35128.

PB25 examples:

- mul_8_9 16 → 32.0;
- m100_300 6 → 12.4;
- the KE family, about 3× closer to the LP optimum;
- Charlotte 3749 → 4292.5.

The 7 PB25 decreases are all different fixpoints with no abort, which the
counters show. They are randf794d2 2975 → 2200 (LP 4575) and five layered-fan
pebbling instances, for example r26 2860 → 2219 (LP 6695). The seventh,
dobutsu-shogi, falls by 1.5.

**Time.** The time goes on long runs of small improving steps: matrix_5x3_4
takes 7 → 398 iterations, 0.8 → 52 s, for 10 → 10.33, and hexgrid domset takes
0 → 8983 iterations. A tick or
iteration budget is the natural limit, and whether the tail is worth running
is a separate question.

**Calibration.** The rebuild was first charged at 6 ticks per row. On six
instances (Charlotte, m100_300, KE_450, matrix_5x3_2, hexgrid domset,
problem.lp; tick budget 3·10⁸) it ran at 0.36–0.71 ns/tick where the instance
averages were 1.2–2.8, up to 4.6× over-priced, and at 1.7 on KE_450, whose rows
are mostly priced. The rebuild does two kinds of work: a scan that returns at
once for an unpriced row, and the evaluation of `ceil(θ/p)` for a priced one.
It now charges `LE_ALLOWANCE_SCAN_ALPHA = 2` per row plus
`LE_ALLOWANCE_EVAL_ALPHA = 4` per priced row. The patch fitted 217–1419 ns per
call plus 18–19 ns per row (R² 0.96 on matrix_5x3_2), so it gained
`LE_ALLOWANCE_PATCH_BETA = 100` and `LE_ALLOWANCE_PATCH_ALPHA` went from 14 to
10. After the change both regions read 1.0–2.0 ns/tick against averages of
0.84–2.84. The one outlier is the KE_450 rebuild, at 2.75 against 0.84: it is
0.07 ms in total and dominated by per-call overhead.

### A direction's margin, not its right-hand side (2026-09-30, 5bc99fae)

Conflict analysis rejected a candidate `sum c_j x_j >= R` when `R <= 0`. A
conflict on a `≤` side resolves with `σ = −1` and puts negative coefficients on
the variables virtually fixed at 1, so `R` can be negative for a real
direction: `x + y + z >= 2` with all three fixed at 1 and no excess allowed
gives `-x - y - z >= -2`, `R = −2`. The test is now the margin
`R + Σ_{free, c_j<0} |c_j|` (ALGORITHM.md §9.4). PB06-30:30:0.5 −168 → −5.71
(LP 5); kemeny's regression bound 417 → 3373/8 on both backends. VeriPB
prooflog fuzz (seeds 7, 11, 13 × 3000) and the API fuzzer (seeds 5, 6) are
clean.

### The Farkas oracle after the `≤` side (2026-09-30)

The oracle LPs were rerun with the `≤` side and the margin fix. The question
was whether the LPs HiGHS refutes in presolve would drop to near zero. They do
not. Of the 179 LPs, 95 are refuted in presolve, where the previous run had
106. 5 LPs went from presolve-infeasible to feasible (the dual is optimal for
the oracle system) and 6 from presolve to simplex; no LP moved the other way.
The detailed classification below was made on the first 140 LPs (74 presolve
refutations); the remaining 21 are 16 tolerance stops (PB24 maxcut, domset,
opm2) and 5 fixpoints (PB24 KE and Init), so over all 95 the split is 45
tolerance stops, 48 fixpoints and 2 with no step.

**Speed.** An infeasible oracle LP costs HiGHS a median of 0.07 s (p90 0.98),
0.005 of its time on the original LP, and VAC a median 0.28 s. A feasible one
costs 0.80 of the original LP's time; the dual we hold does not help a cold
phase 1.

**Why presolve still refutes them.** Classifying the first 74 by how VAC stopped:

| stop | n | what refutes the oracle |
|---|---:|---|
| per-step tolerance stop, mid-level | 28 | plain propagation — VAC is not at a fixpoint |
| theta schedule exhausted (fixpoint) | 43 | see below |
| no improving step at all | 2 | g100x100: F∅IC only; aggregator needed |

The 28 tolerance stops (f1000, f20c10b, …) end at theta ≈ 2⁻¹⁹ with steps
gaining ~10⁻⁹ each; f1000 stops at 631.7 against an LP optimum of 665.7. Their
IIS at theta 2⁻²⁰ is a 5-row unit-propagation chain through rows priced at
~7.5·10⁻⁴. The issue there is step size collapse, not missing inference.

For the 43 fixpoints, HiGHS was rerun on each oracle LP with presolve rules
switched off:

- **14 need the aggregator (rule 12)**, basic rules alone do not refute: the
  PB06-30:30/30:70 family and PB06-mps-v2 cores. Minimal infeasible subsystems
  are 3–4 rows and involve no fixed variable at all: `x_a = 1`, a tight
  `Σ_12 x = 3` containing `x_a`, and `Σ_5 x >= 3` over a subset of the same
  row; or a tight `Σ_68 x = 1` whose support is partitioned by two `≥ 1` rows.
  Each is a linear combination of two or three rows with every coefficient
  cancelling. No single row propagates anything, so no conflict arises.
- **29 fall to the basic rules** (rules 0–5 cannot be switched off: singleton
  rows and columns, dominated columns, implied bounds): PB09 (19), PB10
  j-series (7), PB06-30:30:0.95:98 (2). PB09's IIS is 66 rows of AND
  linearisations `x_c = x_a + x_b − 1`. With a zero objective, dominated-column
  reductions are feasibility reasoning over columns, which row propagation
  does not do. Two PB10 LPs (j1202, j12042) are instead the `≤`-side retry: at
  every level below theta 75 a `≤`-side conflict yields a direction whose EPT
  step is 0 (free columns with `c_j < 0` and zero reduced cost), the level
  reruns without `≤` sides, and nothing conflicts.

**Tried and dropped: row thresholds in the theta schedule.** The next theta
comes from variable reduced costs only, so a row priced below theta never gets
its `≤` side at allowance 0 once the variables run out. Adding the multiples of
each row's multiplier as candidates gave 3 extra levels on PB06-30:30 and
30:70, and on j12042 cost 0.49 → 0.83 s. No bound moved on the four
fixpoint samples, so it was reverted.

### Restarting the θ schedule after a run (2026-10-01; implemented 2026-10-02)

When a run ends (tolerance stop or schedule exhausted) and gained at least a
minimum, reset θ to its initial value, clear the rounding, blocked and `≤`-side
flags, and run again (at the time env `VAC_RESTART=<min gain>`, a hack in `vac.rs`). Slurm
job 2128928: PB25 (413), MaxSAT 2024 (510) and 128 WCSP (SPOT5, CELAR,
Pedigree, Linkage, GeomSurf-3/7), `VAC_RESTART=1e-3`, 600 s per variant.
One MaxSAT instance timed out in both variants.

| corpus | n | bound up | down | same | ticks when same, p50 / p90 / max | ticks when up, p50 / p90 |
|---|---:|---:|---:|---:|---|---|
| PB25 | 413 | 72 | 0 | 341 | 1.00 / 1.25 / 1.88× | 1.19 / 2.92× |
| MaxSAT 2024 | 509 | 48 | 0 | 461 | 1.04 / 1.41 / 1.79× | 1.14 / 1.42× |
| WCSP | 128 | 7 | 0 | 121 | 1.35 / 1.45 / 1.64× | 1.15 / 6.91× |

The gains are concentrated. On PB they are large: Charlotte-mini-24-2
5712 → 14404, linearized pebbling +20–30% across the family, opm2-z7-s2
−16662 → −13061, opm2-z9-s14 −39581 → −31730 (but 24 → 82 s), dobutsu
368.5 → 396.5, domset +5%. Against the LP optimum (HiGHS, relaxation):
Charlotte goes from 33% to 84% of 17111, pebbling `down_r10_c19_a4` from 57% to
72% of 541.5, and opm2-z7-s2 closes 95% of its gap to −12880. On MaxSAT the median relative gain is 7e-8 and the
largest 1.3%. On WCSP, only `scen08_r` moves noticeably (34.13 → 36.40, at
6.9× the ticks).

**On the RoundingSat dumps** (job 2132663, all 1360 LPs of
`~/research/benchmarks/pb/rsdump-lp`, `--clamp`; one timed out in both
variants): 165 bounds rise, 67 of them by more than 1e-3 relative (28 of 380
root LPs, 39 of 979 later ones), and none falls. Tick costs match the corpus
LPs: 1.00 / 1.25 / 1.88× when nothing is gained, 1.31× median when something
is. The families are the same (domset, linearized pebbling, matrix, opm,
Charlotte), plus `fir`. The five gains above 50% (fir06 and fir09 at call 256,
fir06 at 64, opm2-z7-s2 at 4, KE_230_000 at 64) are all LPs HiGHS proves
infeasible. The base run stops at a finite VAC fixpoint, while the restarted
run climbs along the dual ray (fir06 call 256: 43194 → 2^31). It still does not
report infeasibility. For a caller like RoundingSat, which uses these LPs mainly
for Farkas certificates, a bound that diverges this way would serve as well,
provided it passes the caller's cutoff.

A restart that gains nothing is **not** free: it reruns the whole θ schedule
once, which costs a median 4% more ticks but 41% at p90 and up to 88% (the
`knapPI` family, `mpmcs`). It is cheap only when the first run itself gained
less than the minimum and no restart happens (287 instances). A cheaper
trigger is open: restart from a level below the initial θ, or only when the
last level of the run still gained.

**Abandoning a fruitless restart early does not pay.** Per-level `--verb` logs
of 194 instances whose restart gained and 150 whose restart did not
(`experiments/2026-10-directions/levels`, `VAC_RESTART=1e-3`) show where the
gain comes from. In a restarted run, 411 of 565 gaining runs gain at the very
first θ level, but the rest gain first at ordinal 7–19 (causal-discovery,
linearized pebbling, `fir`, `lp4l`), and those late levels carry 29% of the
mean gain. A fruitless restart, in turn, is short: 104 of its 132 runs reach
a first level at all. Abandoning a restart run whose first L levels gain
nothing:

| L | fruitless: restart ticks saved | gainers: aggregate gain lost | gainers losing >5% |
|---|---:|---:|---:|
| 1 | 39% | 77% | 34/192 |
| 2 | 35% | 77% | 33/192 |
| 4 | 27% | 36% | 25/192 |
| 6 | 19% | 0.4% | 19/192 |
| 8 | 13% | 0% | — |

"First couple of levels" loses most of the gain. Only L ≥ 6 keeps it, and it
then saves a fifth of a fruitless restart, about 5% of the whole run at the
median. Measuring the cutoff from the previous run's coarsest gaining level
θ_top, rather than from the initial θ, is worse at every L (27.6% mean
per-instance loss at θ_top, 7.3% at θ_top/2^6, for a fruitless-overhead median
of 0.11–0.21 against 0.25).

**A tick budget for the first gain works better.** Abandon a restart run, and
stop restarting, once it has spent p × (ticks used before it started) without
raising the bound (`levels/simT*.py`; the 109 instances where level-end ticks
could not decide were rerun with per-step lines). Fruitless restart overhead
saved, in units of the first run's ticks, against gaining instances that lose
more than 5% of their restart gain:

| p | fruitless saved p50 / p75 / p90 / max | gainers losing >5% |
|---|---|---:|
| 0.1 | 0.05 / 0.22 / 0.53 / 0.79 | 33/192 (fir, KE_230_000, domset, lp4l, n3div36, …) |
| 0.2 | 0 / 0.12 / 0.43 / 0.69 | 13 (n3div36 2.6, dobutsu 28, hw128 2) |
| 0.3 | 0 / 0.02 / 0.33 / 0.59 | 3 (knapPI ×2 at ~1e-8 relative, tcp_students_112_it_8 0.54) |
| 0.5 | 0 / 0 / 0.13 / 0.39 | 3 (same) |

At p = 0.3 essentially no gain is lost, and the expensive tail of fruitless
restarts is cut by a third of a first run at p90. The median fruitless restart
is already cheap, so nothing is saved there.

**Gaining chains need a cap of their own.** The budget only ends restarts that
gain nothing; a chain whose runs each gain a little continues until a run
gains no more than the minimum. Among gaining instances of job 2128928 the
total ticks were p50 1.17–1.31×, p99 17.5–28.5×, max 48.8× (KE_230_000
lp-64) the first run's. On the oracle backend `problem.lp --upper-bound
150000` restarted 45 times at 26× the ticks (230 s against 8.7 s) for +3.6.
Capping total ticks at K × the first run (`levels/simCap.py`, 344 logs):

| K | gainers losing >5% of restart gain | ticks saved |
|---|---:|---:|
| 1.5 | 56 | 18.1% |
| 2 | 27 | 15.5% |
| 3 | 16 | 11.6% |
| 5 | 8 | 8.4% |
| 10 | 2 | 5.5% |

At K = 5 the losers are fir06/fir09 lp-256 and KE_230_000 (Farkas rays whose
bound climbs without limit), BA_RDC4 fibo (−21%), lp4l lp-1 (−27%) and
dobutsu (−11%).

**Implemented** as `RestartOptions {min_gain, budget_percent, max_ratio}` in
`ScheduleOptions`, `Solver::set_restart`, the `SetRestart` trace record and
`--no-restart` / `--restart-min-gain q` / `--restart-budget p` /
`--restart-max-ratio k` (0 = no cap). Defaults: on, min gain = the
convergence tolerance, p = 30%, k = 5; provisional, to be revisited as the
other schedule changes land. The cap is measured from the ticks at the end of
the first run, F∅IC included, and stops mid-run like the simulation. On the
oracle regression rows the cap fires on all three `problem.lp` upper-bound
rows (5×) and keeps most of the gain: ub 150000 reaches 147904.46 against
147904.85 uncapped and 147901.21 without restart. `very-long-running` reaches
30566, the integer optimum, after 2 restarts (30543 without). The dyadic rows
never reach the cap; all four `problem.lp` rows rose (147921 → 147923 without
an upper bound). Both manifests re-pinned.

**The sweeps above ran with a bug.** A restart at the θ the run ended on did
not rebuild the propagation seed base (that happens on a θ change), so after
the `≤`-side suppression was cleared the allowances stayed switched off for
the first level of each restarted run. Release builds propagate less on that
level; debug builds assert (`le allowance drift`). Fixed with
`invalidate_virtual_base()` on restart. The measured gains are, if anything,
slightly understated; a sweep at the implemented defaults is still owed.

### Rows derived from nested supports (2026-10-02)

Built the family of ALGORITHM.md §7.6 (`src/nested/`). When one row's literal
support is contained in another's, the family propagates `Q·S − Σ P_i·T_i`
above the root. It is on by default; `--no-nested-rows` turns it off.
Detection runs over the closure-reduced supports, using signatures and literal
columns sorted by (support size, signature).

**PB25 sweep** (413 LPs, on against off, dyadic, 300 s; bounds only, since the
sweep ran two at a time). 139 instances have at least one nesting pair. 24
bounds rise, 1 falls and 388 are unchanged. VeriPB verifies all 25 bounds
(`--prooflog`).

| instance | off | on | pairs | forcings | conflicts |
|---|---:|---:|---:|---:|---:|
| PB06-mps-v2-20-10-core2536-691 | 533 | 553 | 1101 | 4533 | 6 |
| PB06-mps-v2-20-10-core4284-1064 | 832 | 873 | 1226 | 4242 | 9 |
| PB06-mps-v2-20-10-core4872-1529 | 1229.5 | 1257.5 | 668 | 5723 | 5 |
| PB06-mps-v2-20-10-core2586-950 | 770.5 | 786 | 255 | 747 | 2 |
| -BA_RDC4 fibo_10null50 | −342262.1 | −340076.8 | 5 | 1116 | 0 |
| PB06-cc | 1549.08 | 1554.66 | 36 | 12 | 0 |
| PB06-count.b | 21 | 23.5 | 49 | 41 | 0 |
| PB06-max1024.r | 230.58 | 233.5 | 53 | 35 | 0 |
| PB06-addm4.r | 151.5 | 153.5 | 258 | 108 | 0 |
| PB06-alu4.b | 43.92 | 45.13 | 1152 | 92 | 0 |
| PB10-randf794d2 | 2200.02 | 2201.06 | 25188 | 15 | 0 |
| PB25-dobutsu-shogi-master | 393.5 | 394.5 | 236 | 0 | 0 |
| PB06-30:30:4.5:0.95:100 | −30 | −29.5 | 1 | 0 | 3 |
| PB06-30:70:4.5:0.5:100 | −54.5 | −54 | 27 | 50 | 0 |
| PB24-KE_680_004 | −31277.18 | −31278.82 | 35 | 10 | 0 |

The other 10 that rise gain under 0.1% (matrix, hw*-vm*, opm2, BA/NG). On the
four `hw*-vm*p` instances the tolerance stop also comes 3–4× sooner. KE_680_004
falls by 1.6 with fewer θ levels (57 against 66). Its VAC fixpoint differs, and
the lower bound still verifies.

The 14 aggregator cases of "The Farkas oracle after the `≤` side" are mostly
*not* structural nesting. In PB06-30:30, only one pair of rows has the same
support. The `Σ_12 = 3` / `Σ_5 ≥ 3` pairs there nest only once a θ level has
fixed the variables of `T ∖ S`. They would need dynamic detection, the near-pair
counter of BOUND_QUALITY.md. PB06-mps-v2's cores, by contrast, nest
structurally and gain the most.

**Cost.** Detection is a full pass over the matrix: indexing, a signature
search and greedy chains. Each phase is capped at `work_per_entry = 8` row
entries read per matrix entry. Three problems turned up and were fixed in turn:

- **Re-detection on closure growth.** On the ub path of `problem.lp` (rational,
  ub 148000) the closure grows 799 times, and rerunning detection each time
  cost 8.5% more ticks for zero pairs. It also lifted the tick-relative restart
  cap and moved the bound (42 → 47 restarts). Detection now reruns only while
  it has used at most 1% of the solve's ticks (`redetect_percent`). That gives
  133 detections, +0.8% ticks and the pinned bound. Derived rows built over a
  smaller closure stay valid, because the scan reads the closure's fixings from
  the trail.
- **Same-size rows.** frb (94 k binary clauses) paid 2.4× the ticks for no
  pairs. Each 2-literal query scanned every 2-literal row sharing its rarest
  literal. A row of the same size contains `T` only with the same support, so
  the columns are sorted by (size, signature). Same-size candidates are now
  found by binary search on `T`'s signature, and only longer rows are scanned.
  Same-size pairs are still needed: PB06-30:30's gain comes from two rows with
  the same support and different coefficients.
- **Chain work.** On neos-544324 (732 rows of ~3600 entries, 680 pairs) the
  chains cost 5× the solve's ticks: each greedy step rescans all 32 candidates.
  The search and the chains now get separate budgets. A shared budget starved
  the chains on `-BA_RDC4 fibo_10null50`, which lost its gain.

After these, the median tick ratio on/off is 1.05. The worst instance where
detection gains nothing is 1.83× (neos-544324; market-split 1.7–1.8×,
protfold 1.6×). The worst overall is 2.77× on `-BA_RDC4 fibo_10null50`, but
there the extra ticks are VAC iterations (208 against 47) driven by 1116
forcings that raise the bound. Regression suites: the dyadic suite is
bit-identical. In the rational suite one row moves: `problem.lp` at ub 150000
rises by 1e-4. `problem.lp` has no pairs, so the detection ticks alone shift
the tick-relative restart cap. That row is re-pinned.

**Near pairs at the root** (`--count-near-nesting`, PB25). A near pair is
missing one or two of `T`'s literals from `S`, with most of `T` inside `S`.
100 of 413 instances have exact pairs, 168 have pairs one literal short and 71
two short. 98 have near pairs and no exact pair. The counts are concentrated:
the cudf family has 64 k–384 k near-one pairs, while comppebvc,
SameQueensKnights and clique-coloring have 15 k–22 k and no exact pair. The
PB06-30 aggregator family has few: 1–51 one-short pairs per instance. The
mps-v2 cores have 15–331 one-short pairs alongside 23–1226 exact ones.

**MaxSAT 2024 and WCSP** (sequential, on/off interleaved, 300 s). MaxSAT: 247
of 510 instances have pairs; 9 bounds rise, 2 fall, 497 are unchanged, and two
`RBAC_role_domino` time out both ways. The gains are spot5 1405.dir
163644 → 164895.5, 1405.log/1407.log +252, tcp_students_112_it_14
2800.5 → 2840, setcover rail516 145 → 148, upgradeability rand717_l2 +431.
The falls are upgradeability rand196_l2 (−150) and tcp_students_98_it_11
(−0.04). All 11 are VeriPB-verified. Ticks on/off are 1.02 / 1.20 / 1.64×
(p50 / p90 / max), the worst being the decision-tree family (up to 453 k
pairs, runs under a second). WCSP (128 instances): no instance has a pair and
no bound moves; ticks are 1.00×.

**Calibration** (`vac-calibrate` on rail516, mps-v2 core4284, BA_RDC4
fibo_10null50, randf794d2, neos-544324, decision-tree australian-credit, each
alone). Indexing was 3.9–5.0× underpriced on every instance with R² ≈ 1, a
scale error: `NESTED_INDEX_ALPHA` 3 → 12. The search read 0.22 ns/tick on BA
and 15 ns/tick on core4284 and rail516, a shape error: one constant priced
three kinds of work. It is now three charge points:

| charge point | items | α | cost |
|---|---|---:|---|
| `nested_lookup` | literals of a queried row | 24 | three binary searches into its column, mostly cache misses (~45 ns) |
| `nested_search` | column entries read | 1 | signature compare, streaming |
| `nested_contain` | superset support entries tested | 2 | 0.5 ns (BA, short rows over the query) to 5 ns (neos, 3600-literal rows) |

The containment cost follows the cache footprint, which no constant expresses;
2 splits the difference. Chains read about half the average rate:
`NESTED_CHAIN_ALPHA` 3 → 2. Afterwards each nested region sits within
0.8–1.6× of its instance's average ns/tick, except BA's search (0.13×,
0.8 ms). The regression suite is bit-identical.

**Which fixings complete the PB06-30 pairs.** These runs have no upper bound,
so there is no reduced-cost fixing and the closure never grows
(`root_closure_rounds` 0, one detection). The pairs are completed by the
virtual fixings of a θ level, which a restart resets. So detecting again on a
restart finds nothing new.

**Near pairs** (`--near-nesting <m>`, ALGORITHM.md §7.6). Instead of detecting
again under each level's fixings, keep the pairs `m` literals short at the
root and leave the extra literals in the derived row.

The first version searched and chained near pairs on the exact pairs'
budgets. The near search reads far more of each column, so on most instances
it used the budget up before the exact search reached the rows that have
exact pairs: spot5 1405.dir kept 0 of its 996 exact pairs and fell back to the
no-nested bound, and alu4.b and randf794d2 lost bound the same way. (An
earlier version of this entry put those two falls down to fixpoints; they
were not.) Exact pairs are now searched and chained exactly as with near
pairs off, and the near pairs get a second search pass and chain budget of
their own; within a head, near pairs are chained after the exact chain, so
they only add rows. Sequential sweeps:

| corpus | m | up | down | ticks p50 / p90 | wall p50 / p90 (> 1 s) | near budget hit |
|---|---:|---:|---:|---|---|---:|
| PB25 (413) | 1 | 22 | 1 | 1.10 / 1.32 | 1.01 / 1.07 | 186 |
| PB25 | 2 | 24 | 2 | 1.11 / 1.36 | 1.01 / 1.06 | 211 |
| MaxSAT 2024 (508) | 1 | 7 | 1 | 1.07 / 1.18 | 1.02 / 1.07 | 388 |
| MaxSAT 2024 | 2 | 10 | 0 | 1.06 / 1.18 | 1.02 / 1.06 | 430 |

| instance | exact | m = 1 | m = 2 |
|---|---:|---:|---:|
| PB06-30:70:4.5:0.95:98 | −70.33 | −53.08 | −52.58 |
| PB06-30:70:4.5:0.95:100 | −72 | −70 | −69 |
| PB06-10:10:4.5:0.5:100 | −5 | −5 | −3 |
| mps-v2 core2586-950 | 786 | 804.5 | 797 |
| mps-v2 core4872-1529 | 1257.5 | 1264.5 | 1272.5 |
| mps-v2 core2536-691 | 553 | 554 | 558.5 |
| max1024.r | 233.5 | 238.5 | 236.4 |
| addm4.r | 153.5 | 155.5 | 156.5 |
| planning mprime03c | 263.3 | 272.5 | 272.5 |
| planning logistics01cc | 1515.4 | 1547.8 | 1547.8 |
| setcover rail516 / rail507 | 148 / 132 | 151 / 132 | 153 / 135 |
| mpe random-net-100-2 network-1 | 12588.2 | 12734 | 12734 |
| PB06-30:70:4.5:0.5:100 | −54 | −54 | −56 |
| PB06-cc | 1554.66 | 1553.78 | 1553.78 |
| mps-v2 mod010 (MaxSAT) | 3749.97 | 3746.48 | 3757.46 |

The remaining falls (the last three rows) hit no budget; they are different
VAC fixpoints. Every changed bound is VeriPB-verified. The worst PB25 tick
ratio, aim-200-2_0-yes1-2 at 7.4×, is VAC iterations driven by its gain; the
worst MaxSAT ones (1.4×) are instances solved in 1–3 ms, where the near
search's fixed cost dominates. Ticks rise 6–10% at the median against 1–2% of
wall time, which suggests the near search is overpriced: it does one binary
search per literal where the lookup constant prices three. Near pairs stay off
by default.

Open: gating near pairs by the cost of fixing their extra literals false (the
θ at which a pair completes is the least such reduced cost), removing derived
rows that no explanation uses at the end of a θ level, and detection under a
level's virtual fixings within a tick budget.

**Near search priced on its own** (2026-10-03). The near pass now charges
`nested_near_lookup` / `_search` / `_contain` / `_chains` under a
`nested_near_search` region. Fitted on eight instances (rail516, core4284, BA
fibo_10null50, randf794d2, neos-544324, australian-credit, SameQueensKnights
b-35, comppebvc_opt_75): a near lookup costs 22–30 ns against the exact
search's 35–41 ns, since its one binary search pays the cache misses the
exact search's three share, so `NESTED_NEAR_LOOKUP_ALPHA` = 16; containment
runs 0.5–2 ns, so `NESTED_NEAR_CONTAIN_ALPHA` = 1. The near region then reads
0.7–1.0× its instance's average on rail516, core4284 and neos;
SameQueensKnights stays at 4.6× (2 ms), like BA's exact search.

**Detection at fixpoints** (`--fixpoint-nesting`, 2026-10-03). One instance at
a new lowest queue level (`FIXPOINT_LEVEL`), so it runs only once every other
propagator is at its fixpoint, and any fixing re-enqueues it. It finds the
exact nestings of the rows read through the root closure and then through the
pass's fixings, with no work limit, and keeps the combinations not found at
the root or earlier in the pass. Its rows fold the pass's fixings into their
constants, so they last for the pass; each detection's rows are a generation
(at most 127 per pass). Explanations are S and the T_i, as for the root rows.
A subset of 28 instances, sequential, against the default:

| instance | default | fixpoint | ticks × | fixpoint ticks share |
|---|---:|---:|---:|---:|
| mps-v2 core2586-950 | 786 | 907.01 | 125 | 79% |
| mps-v2 core2536-691 | 553 | 636.5 | 16.9 | 88% |
| mps-v2 core4872-1529 | 1257.5 | 1279 | 3.1 | 63% |
| setcover rail516 | 148 | 171 | 6.3 | 79% |
| setcover rail507 | 132 | 156.17 | 4.3 | 62% |
| PB06-30:70:4.5:0.95:98 | −70.33 | −43.83 | 2.1 | 40% |
| PB06-30:30:4.5:0.95:100 | −29.5 | −25.5 | 1.6 | 35% |
| PB06-10:10:4.5:0.5:100 | −5 | −3 | 2.3 | 55% |
| PB06-30:30:4.5:0.5:100 | −5.58 | −5.51 | 2.9 | 71% |
| addm4.r | 153.5 | 163.33 | 7.0 | 75% |
| max1024.r | 233.5 | 240.87 | 20.3 | 75% |
| alu4.b | 45.13 | 45.73 | 4.4 | 73% |
| aim-200-2_0-yes1-2 | 124.47 | 126.35 | 10.6 | 30% |
| planning logistics01cc | 1515.43 | 1568.93 | 2.1 | 49% |
| planning mprime03c | 263.33 | 272.5 | 2.7 | 64% |
| mpe random-net-100-2 network-1 | 12588.17 | 12734 | 3.2 | 69% |
| upgradeability rand196_l2 | 1805732 | 1812664 | 1.4 | 16% |
| PB06-30:70:4.5:0.5:100 | −54 | −60.25 | 1.7 | 42% |
| PB06-cc | 1554.66 | 1553.83 | 1.8 | 50% |
| mps-v2 mod010 (MaxSAT) | 3749.97 | 3748.67 | 0.97 | 5% |

Unchanged: three PB06-10, PB06-30:30:4.5:0.95:98, PB06-30:70:4.5:0.95:100,
core4284-1064, randf794d2, spot5 1405.dir. Every changed bound is
VeriPB-verified. Most gains are well beyond what near pairs reached
(core2586 804.5, rail516 153, PB06-30:70:0.95:98 −52.58). The cost is
detection: on core2586 2209 detections build 887 k rows (5.2 s against
0.03 s), on core2536 108 detections build 42 k. Nearly every detection finds
something new, so a pass does several. Three falls are different fixpoints.

`--fixpoint-nesting <p>` caps it: a fixpoint detection runs only while those
before it used at most p% of the ticks so far (the first always runs). Ticks ×
against the default at p = 5 / 10 / 25 / 100, and the bounds:

| instance | default | p = 5 | 10 | 25 | 100 | ticks × |
|---|---:|---:|---:|---:|---:|---|
| core2586-950 | 786 | 791 | 792.5 | 804 | 907.01 | 1.12 / 1.19 / 1.52 / 125 |
| core2536-691 | 553 | 553 | 553 | 553 | 636.5 | 1.20 / 1.20 / 1.38 / 16.9 |
| core4872-1529 | 1257.5 | 1257.5 | 1258.5 | 1264 | 1279 | 1.10 / 1.15 / 1.42 / 3.10 |
| rail516 | 148 | 148 | 148 | 148 | 171 | 1.37 / 1.37 / 1.37 / 6.27 |
| rail507 | 132 | 132 | 132 | 141 | 156.17 | 1.23 / 1.23 / 1.76 / 4.34 |
| PB06-30:70:4.5:0.95:98 | −70.33 | −48.33 | −44.11 | −43.83 | −43.83 | 1.11 / 1.26 / 1.69 / 2.11 |
| PB06-30:30:4.5:0.95:100 | −29.5 | −25.5 | −25.5 | −25.5 | −25.5 | 1.08 / 1.15 / 1.36 / 1.56 |
| addm4.r | 153.5 | 154.5 | 155.5 | 157.5 | 163.33 | 1.12 / 1.25 / 1.47 / 6.98 |
| max1024.r | 233.5 | 234.13 | 235.13 | 235.39 | 240.87 | 1.42 / 1.49 / 1.35 / 20.3 |
| logistics01cc | 1515.43 | 1515.43 | 1557.34 | 1568.93 | 1568.93 | 1.06 / 1.16 / 1.42 / 2.12 |
| rand196_l2 | 1805732 | 1807040 | 1808199 | 1812664 | 1812664 | 1.13 / 1.14 / 1.37 / 1.38 |
| mod010 (MaxSAT) | 3749.97 | 3787.15 | 3748.67 | 3748.67 | 3748.67 | 1.97 / 0.97 / 0.97 / 0.97 |

At p = 25 most of the small gains are kept for 1.2–1.8× ticks, but the large
ones (core2586, core2536, rail516) need nearly every detection. The ratio
against ticks so far front-loads the budget: the first detection is a large
share of a young solve, so the skips come early (rail516 skips 4 at every p
and keeps none of its gain). aim-200's 7.8–10.6× is VAC iterations driven by
its gain, as with near pairs. Every changed bound at every p is
VeriPB-verified.

**Keeping the rows found at fixpoints.** Each row found at a fixpoint is now
stored as the full combination over the variables the root closure leaves
free (no pass fixings folded in), so it stays valid; the next pass merges it
into a kept store, and a combination already kept is not added again. When θ
or the closure changes, kept rows that no explanation used in the last
`--fixpoint-gc-age` changes are removed (default 8; 0 keeps everything). The
budget is now p% of the ticks so far plus `--fixpoint-free` (default 4) times
the cost of the first fixpoint detection. Same 28 instances, sequential:

| p, age | up | down | ticks × median / max |
|---|---:|---:|---|
| 10, 2 | 17 | 3 | 1.64 / 19.5 |
| 10, 8 | 18 | 2 | 1.64 / 26.1 |
| 10, never | 18 | 2 | 1.64 / 42.4 |
| 25, 8 | 18 | 2 | 1.83 / 30.2 |
| 50, 8 | 18 | 2 | 2.02 / 30.2 |
| 100, 8 | 18 | 2 | 2.03 / 30.2 |

| instance | default | p = 10, age 8 | ticks × | p = 50, age 8 | ticks × |
|---|---:|---:|---:|---:|---:|
| core2586-950 | 786 | 899.14 | 14.6 | 907.43 | 16.4 |
| core2536-691 | 553 | 628 | 3.1 | 642.5 | 5.8 |
| core4872-1529 | 1257.5 | 1294 | 1.8 | 1294 | 1.9 |
| rail516 | 148 | 171 | 3.2 | 171 | 3.2 |
| rail507 | 132 | 169.28 | 26.1 | 169.28 | 30.2 |
| PB06-10:10:4.5:0.5:100 | −5 | −1 | 1.7 | −1 | 2.4 |
| max1024.r | 233.5 | 239.98 | 5.2 | 241.64 | 9.2 |
| addm4.r | 153.5 | 163.33 | 2.6 | 163.86 | 9.4 |
| mod010 (MaxSAT) | 3749.97 | 3765.23 | 1.2 | 3765.23 | 1.2 |
| rand196_l2 | 1805732 | 1812705 | 1.3 | 1812705 | 1.3 |

Kept rows make the large gains reachable at p = 10 (per-pass rows: core2586
792.5, rail516 148). The remaining tick growth is VAC iterations, not
detection: on rail507 iterations go from 9 to 468 and detection is 14% of the
ticks. p = 50 and p = 100 barely differ: with rows kept, detection seldom
reaches half the ticks. Age 2 removes rows that are then found again (it
loses mod010's gain and costs core2586 59× at p = 25); age 8 and never are
close, never costing more on rail507. The two falls (PB06-30:70:4.5:0.5:100,
cc) are different fixpoints. Every changed bound of p = 10, age 8 is
VeriPB-verified.

**Activity-based reduction of the kept store.** Age-based removal is replaced
by a reduction in the style of SAT clause-database cleaning. Each kept row
carries an activity: when an explanation uses a fixpoint row, the row is
recorded with its weight in the explanation, and when the resulting direction
is applied with step k the row's activity grows by k · min(weight, |dual
change on its base rows|). When the store would exceed `--fixpoint-cap`
(default 2000; 0 never reduces), the new rows and the most active old rows
are kept up to half the cap, all activities are halved, and the cap grows by
`--fixpoint-cap-growth` (default 300; the sweep used 15% of the cap). Same 28
instances, sequential, ticks relative to default:

| p, cap | up | down | ticks × median / p90 / max |
|---|---:|---:|---|
| 10, none | 18 | 2 | 1.64 / 8.4 / 42.4 |
| 10, 100 | 18 | 2 | 1.64 / 3.9 / 24.6 |
| 10, 500 | 18 | 2 | 1.64 / 8.4 / 29.1 |
| 10, 2000 | 18 | 2 | 1.64 / 8.4 / 42.4 |
| 50, none | 18 | 2 | 2.02 / 10.4 / 42.9 |
| 50, 100 | 18 | 2 | 2.05 / 10.4 / 29.7 |
| 50, 500 | 18 | 2 | 2.03 / 11.0 / 30.1 |
| 50, 2000 | 18 | 2 | 2.02 / 10.4 / 42.9 |

| instance | p10 none | p10 cap 100 | p10 cap 500 | p50 cap 100 | p50 cap 500 |
|---|---:|---:|---:|---:|---:|
| core2586-950 | 903.24 (14.5×) | 862.83 (3.9×) | 877.70 (10.5×) | 879.69 (7.0×) | 869.75 (5.1×) |
| core2536-691 | 628 (3.1×) | 619 (2.9×) | 619 (2.9×) | 640 (5.7×) | 625 (3.4×) |
| core4872-1529 | 1294 (1.8×) | 1388.25 (2.6×) | 1350 (2.2×) | 1446.82 (13.2×) | 1458.13 (11.0×) |
| max1024.r | 239.52 (2.3×) | 236.82 (2.3×) | 239.52 (2.3×) | 240.82 (9.1×) | 241.65 (12.7×) |
| addm4.r | 163.86 (5.6×) | 163.25 (2.3×) | 163.86 (5.6×) | 163.86 (7.1×) | 163.86 (9.1×) |
| rail507 | 169.30 (42.4×) | 169.20 (24.6×) | 169.28 (29.1×) | 169.20 (29.7×) | 169.28 (30.1×) |

Cap 2000 almost never triggers on this subset, so it reproduces no reduction.
A small cap cuts the tail (p = 10, cap 100: p90 8.4× → 3.9×) at a small loss
on core2586 and core2536, and it moves core4872 much higher: with fewer kept
rows VAC reaches a different, better fixpoint there (1294 → 1388–1458). Every
changed bound of p = 10, cap 100 and both p = 50 core4872 bounds are
VeriPB-verified.

**Full corpora, and the runaway at p = 50.** A cluster grid over PB25 + MaxSAT
2024 (923 instances; p in {5, 10, 25, 50} x cap in {0, 25, ..., 2000}) found
p matters and the cap barely does: about 70 up / 8 down at p = 5-10 (ticks
median 1.4x, p90 2.4x) against 72 up / 14 down at p = 50 (1.65x, 3.1x, max
400-1350x). The maximum is PB06-g100x100: 1700 at 6 M ticks with no VAC
iteration becomes 1730-1740 at 2.3-7.3 G ticks (34 k iterations, 282 θ
levels). Detection itself stayed at 7-11% of the ticks: the share is of all
ticks so far, including the VAC work its own rows set off, so it never binds
once that work exceeds D(1/p - 1) for a detection costing D (W >= D at
p = 50, W >= 3D at p = 25). The cap does not help either: removed rows are
found again (cap 25: 22 658 found, 22 043 removed).

Two changes. (1) Past the free detections, a fixpoint detects only while the
bound's relative gain since the last detection is at least e/1000 of the
ticks' relative growth (`--fixpoint-progress e`, default 10): the marginal
rate against the solve's average rate, which is scale-free and falls as the
solve goes on (a fixed pre-detection rate cannot tell core2586's slow useful
gains from g100x100's). (2) A reduction marks rows that no applied direction
ever used (activity exactly 0) and does not add them again; rows with some
activity can still be found again. Most rows found at fixpoints are of the
first kind (core4872: 6171 of 7062). At p = 50, cap 100:

| instance | e = 0 | e = 5 | e = 10 | e = 25 |
|---|---|---|---|---|
| g100x100 | 1714.3, 2.75 G | 1704.5, 15 M | same | same |
| core2586 | 899.2, 853 M | 890.6, 337 M | 890.5, 337 M | 879.8, 204 M |
| core4872 | 1440.6, 2.57 G | 1434.7, 1.36 G | 1420.5, 485 M | 1414.7, 313 M |
| setcover rail507 | 169.07, 1.55 G | 167.76, 195 M | 167.76, 187 M | same |
| neos-544324 | 8.33, 1.28 G | 8.20, 698 M | same | same |

On the full corpora (904 of 923 instances finished; ticks relative to off):

| p, e | up | down | ticks median / p90 / p99 / max | summed relative gain |
|---|---:|---:|---|---:|
| 10, 5 | 72 | 9 | 1.40 / 2.32 / 7.7 / 18.7 | 4.44 |
| 50, 10 | 70 | 9 | 1.44 / 2.33 / 7.9 / 34 | 4.71 |
| 100, 5 | 71 | 9 | 1.44 / 2.33 / 8.5 / 60 | 4.77 |
| 100, 10 | 70 | 9 | 1.44 / 2.35 / 7.9 / 34 | 4.75 |
| 50, 0 | 66 | 17 | 1.65 / 3.07 / 12.5 / 462 | 5.30 |
| 100, 0 | 67 | 17 | 1.65 / 3.23 / 20.2 / 1365 | 5.82 |

With e >= 5 the share of the ticks hardly matters any more: p = 100 costs what
p = 10 does and gains about 7% more. Not adding unused rows again was a
mistake: p = 10, e = 0 differs from the earlier p = 10, cap 100 only by it,
and falls from 72 up / 9 down to 67 / 12 (core2586 862.8 -> 817.5, mod010
3764.3 -> 3750.2, domset_430 2018.7 -> 1991.0, core2536 619 -> 613, and the
small css-refactoring gains). A row unused when a reduction removes it may
just not have been kept long enough to be used. Reverted; the count of rows
removed unused stays as a statistic.


**Chosen: p = 100, e = 5, cap 100, growth 15, free 4** (detection itself stays
off by default; `--fixpoint-nesting 100` turns it on with these). After the
revert (all 923 finished): p = 100, e = 5 moves 83 bounds, 75 up / 8 down,
ticks median 1.43x / p90 2.33x / max 43x of off, summed relative gain 4.88
(e = 10: 74 / 9). mod010 3750.0 -> 3794.0 at 1.3x the ticks, core2586
786 -> 910.35, core4872 1257.5 -> 1460.44, setcover rail507 132 -> 169.13.
VeriPB verifies all 83 moved bounds.

**Against HiGHS dual simplex** (single thread, LP relaxation, same node,
presolve on; wall time on shared nodes, so a sanity check only). HiGHS
reaches the LP optimum on 871 of 923. vac-lp is faster on 824 of 870 with
detection off and 813 of 871 at p = 100, e = 5. The ratio vac/HiGHS has
median 0.029 -> 0.037, p90 0.48 -> 0.66, max 5.9 -> 6.1. vac-lp is at the
LP optimum on about 480, above it on 2 and below it on about 390 (relative
gap median about 3.3%, p90 about 0.5). Most instances where vac-lp is slower
are slow with detection off too: judgment-aggregation / kemeny (13, up to
4.7x), relational-inference rc-2/3 (6x), upgradeability (2-5x),
PB07-matrix_5x3, css-refactoring github/youtube. Detection itself puts
vac-lp behind HiGHS on PB11-mul_8_*_shg (3-28 s -> 24-123 s against
10-57 s; the bound rises 36.3 -> 41.5 against an LP optimum of 44.7, so the
progress test does not stop it), on decision-tree-*-atleast (2-5 s ->
7-14 s against 7-13 s, bound 0 throughout), correlation-clustering
(21 -> 32 s against 18 s) and CSGNaive140 (59 -> 96 s against 92 s).

**A detection that finds nothing forfeits the free ones.** On the
decision-tree instances the progress test already skipped detection, but the
free detections (4 x the first) ran before it applied: 2-5 detections of
50-400 M ticks each, none finding a row, 70-90% of the solve. Now a detection
that finds no new row ends the free allowance, and the progress test decides
from the next fixpoint. p = 100, e = 5 against off, all 923:

| | up | down | summed relative gain | ticks median / p90 / p99 / max |
|---|---:|---:|---:|---|
| before | 75 | 8 | 4.88 | 1.43 / 2.33 / 8.5 / 43 |
| forfeit | 74 | 7 | 4.08 | 1.26 / 1.85 / 6.8 / 43 |

Against HiGHS (presolve on) vac-lp is faster on 827 of 869 (was 813 of 871),
median ratio 0.023 (was 0.037), p90 0.62 (0.66); decision-tree wall times
halve or better. 15 bounds moved against the previous p = 100, e = 5. Up:
n3div36 409.9 -> 486.25 (off 416.2), NG.dot_unif -73308 -> -72516 at 3x the
ticks (54 s; HiGHS 129 s), g7x7 11.26 -> 11.33, KE_450. Down: the two
MaxSATQueries heart instances (4 -> 3 and 3.33 -> 2, back to off; most of
the drop in summed gain), domset_430 back to off, and small losses on KE_610,
KE_680, KE_260, BA_RDC4 fibo, dalculus, 9symml. On the heart instances an
empty free detection came before a productive one. VeriPB verifies the four
new bounds.

### `vac-calibrate` streams its traces; the calibration at 3G ticks (2026-10-03)

The tick-calibration pass above (*Tick calibration*) had to stop at 500M ticks
because seven traces at 3G took 22.5 GB and were OOM-killed. Two things held
the trace in memory:

- **The tool** decoded every trace into a `Vec` of events with a `String` name
  each, cloned the charges to sort them, and kept a sample per region
  occurrence for the fits: ~210 bytes per event. It now reads one packet at a
  time and folds each event into running sums. The per-charge-point and
  per-region fits keep co-moments (Welford), and the joint work fit keeps
  `XᵀX`/`Xᵀy`, from which `‖y − Xβ‖²` follows. Memory depends on the number of
  charge points and region paths only. On the same three recorded traces
  (5.8 M events) the report is identical to the old tool's, at 4.3 MB instead
  of 1.24 GB and 1.2 s instead of 7.3 s; over the 5.1 GB of 3G traces below it
  peaks at 4.3 MB.
- **The solver's writer** grew one `Vec<TraceEvent>` (56 B per event, up to
  twice that in capacity) and then encoded the whole trace into a second
  buffer before writing it. It now stores events in 64 k-event chunks and
  encodes straight to a `BufWriter`, reusing its packet buffers rather than
  allocating five per event. Peak RSS for `problem.lp` at 400M ticks fell from
  903 MB to 432 MB; at 1.9 G ticks (22 M events) a traced solve takes 1.36 GB
  against 150 MB untraced, and 4.5 s against 8.6 s before the buffer reuse
  (1.7 s untraced). The chunks also remove a measurement artefact:
  each doubling of the single buffer copied the whole trace inside whichever
  region charged next, and the trace reported that copy as the region's time.

Also new: `--trace-dir` (the default temporary directory is a tmpfs here, so
the trace sat in RAM), `--keep-traces`, `.pftrace` inputs analysed without a
run, and per-trace breakdowns of each finding labelled by instance with its
self time.

**The calibration at 3G.** Same seven instances, `--tick-budget 3000000000`,
quiet machine (load < 2), solves capped at 10 GB. Two runs; `problem.lp`
completes at 1.89 G ticks and `505` at 22 M, the others stop at the budget.

| instance | ns/tick at 500M | 3G, run 1 | 3G, run 2 |
|---|---:|---:|---:|
| `problem.lp` | 1.110 | 1.151 | 1.200 |
| `505` | 1.598 | 1.555 | 1.510 |
| `graph06` | 1.036 | 1.008 | 1.023 |
| `scen06` | 1.046 | 0.976 | 0.945 |
| `graph11` | 1.147 | 1.329 | 1.252 |
| `scen08` | 1.286 | 1.614 | 1.414 |
| `scen07` | 1.152 | 1.259 | 1.208 |

The calibration holds: spread 1.7× / 1.6× against 1.54× at 500M, inside the
3× band, so no constant is re-priced. The longer runs read 5–25% higher on `graph11`,
`scen08` and `scen07`, but the two 3G runs differ by up to 12% from each other
on the same instance, so the drift is barely resolved. The coverage gap is 5.3–5.4%, down from 17.8%: the gap is mostly fixed
per-solve cost (`solve`, `vac`, `build_csc`), which a longer run amortises.

Four regions are flagged at 3G:

- **`propagation` DISPERSED** — 1.09× its trace average on `problem.lp`
  (980 ms self), 8–27× on every WCSP (90–118 ms self on `graph11`, `scen08`,
  `scen07`). On WCSP its self time is the loop around 717 k `table_propagate`
  entries on `graph11` (116 ms self, 11.6 M ticks): ~160 ns per child entry
  that nothing charges. Part of that is likely tracing itself — a closing
  slice's event is recorded after its timestamp, so its cost lands in the
  parent — and part per-group dispatch. **Not measured apart**; doing that
  needs a run with the child scope removed.
- **`nested_index` DISPERSED** — 1.16× on `problem.lp`, 11–16× on every WCSP
  (6–29 ms each). The nested-support family (bc37d7dd) postdates the last
  calibration.
- **`nested_search` DISPERSED** — two traces only, 11 ms in all.
- **`ca_resolution_loop` MISPRICED** 3.2× — under-priced on every trace
  (2.2–5.3×), so a constant, not a shape; 83 ms of 16.5 s.

None moves the per-instance spread out of the band. Recorded, not re-priced.

**What PB06-30 is missing (2026-10-03).** Detection at fixpoints is not
budget-limited there: unbudgeted (`p` 100000, no progress test, free 10^6, no
cap) it finds the same 4 / 27 / 11 rows and the same bounds on
30:30:0.95:100, 30:70:0.5:100 and 30:70:0.95:98. The oracle LP at the final
fixpoint (θ = 0, `--write-oracle-lp`) is still infeasible on both instances
checked. Its irreducible infeasible subsets
(`experiments/2026-10-directions/nested/pb06-30/iis.py`: Farkas support, then
a deletion filter) are combinations of 4-6 unit-coefficient rows that no
nesting describes:

- 30:70:0.5:100 (4 equalities): `A: a+b+e+f = 1`, `B: a+b+g+e+h+i = 3`,
  `C: j+f+k+l+m = 3`, `D: g+j+i+k+l+m = 3`. `A` is one literal short of
  nesting in `B` and `C` one short in `D`, both by `f`; `B−A` and `D−C` are
  `g+h+i−f = 2` and `g+i−f = 0`, and their difference is `h = 2`. Neither
  derived row propagates alone; `f` fails at both values only through the
  two together.
- 30:30:0.95:100: an equality `S` (10 literals, = 3) with three `≥ 3` rows
  each two or three literals short of nesting in it, plus an equality `= 2`
  over the extras of one of them and a two-variable equality `x = y` linking
  the extras of another. The sum is `T1+T2+T3 − E + (y − x) − S`, which
  reads `u+v+w − (three of S's literals) ≥ 4` over 0/1 literals.

Both are Gaussian-style eliminations over equalities, the presolve
aggregator's work (*The Farkas oracle after the `≤` side*), not nesting:
near pairs at `m ≤ 3` produce the pieces, but the conflict needs their
combination or a further equality. Of the remedies (combining near-pair
derived rows, probing at fixpoints, Gaussian elimination over the tight
equalities on the free columns), elimination is the principled one; it is
also the most expensive, so it would run less often than nesting detection.
Not pursued yet.

**Calibrating detection at fixpoints (2026-10-03).** `vac-calibrate` at 3G
ticks on nine instances (PB06, PB11, set cover, decision tree, BA; p 100,
e 5) found the fixpoint regions badly underpriced: the index build at
~32 ns/tick and the merge into the kept store at ~17, against an average of
3.3, and detection's binary-search lookups priced flat per lookup although
they cost per probe. Changes:

- the index build is two charge points, per (variable, row) pair
  (`NESTED_INDEX_PAIR_ALPHA` 10) and per variable (`NESTED_INDEX_VAR_ALPHA`
  1); the merge has its own region and constant (`NESTED_MERGE_ALPHA` 1); row
  building at fixpoints has its own (`NESTED_FIXPOINT_ROW_ALPHA` 3), split
  from the chain constant; enqueues are priced with `NESTED_PASS_ALPHA`;
- `NESTED_LOOKUP_ALPHA` 24 → 5, now per probe (⌊log₂ len⌋ + 1); the budget
  still counts lookups, so when detection runs is unchanged by this;
- the index buffer is reused (`index_pairs`) instead of allocated per run.

The fixpoint regions now read ~3-4 ns/tick against an average of 2.6-2.9, and
the per-trace rate of detection's search is 0.77-1.03× the average except
rail507 (2.33×, a few ms) and BA (0.16×). The spread of ns/tick across
instances went 5.1× → 3.2× (rail507 1.13, mul_8_11 3.64, was 5.97): mul_8_11
was the outlier, and rail507's low rate comes from regions outside detection.
Left there, by *Stop when the budget is a good enough proxy*.

Bounds: the dyadic regression is bit-identical; the rational one moves
`problem.lp --upper-bound 150000` by +3.5e-5 (re-pinned). On the cluster
(PB25 + MaxSAT 2024, 923 instances, run `vs-highs-calib`), off is unchanged;
p100-e5 against off is 74 up / 7 down, ticks median 1.26×, p90 1.87× (was
1.85×), the same as before calibration. Seven p100-e5 bounds moved, because
detection is now priced differently inside the tick-limited schedule: three
PB11-mul up slightly, BA and core4872 and rail582 down slightly. On PB11-mul the
ticks went up 1.4-2× (mul_8_11 20.7G → 31.1G, wall 193 s → 216 s; mul_8_13
8.0G → 14.4G but wall 104 s → 85 s): the same work is now priced higher
there; detection still costs PB11-mul minutes, for bounds well above off
(mul_8_11 36.3 → 41.6). Against HiGHS dual simplex (presolve on),
vac p100-e5 is faster on 824 of 869 (median wall ratio 0.018), off on 833 of
868.

### Why the Farkas oracle is still infeasible (2026-10-03)

The oracle LPs (`--write-oracle-lp`) were regenerated with the current binary
on the 186 RoundingSat dumps (`experiments/2026-10-directions/farkas-causes`)
and every infeasible one classified (`classify.py`): a row the fixings alone
violate; 0/1 bound propagation refutes it; otherwise the IIS, found from a
least-L1 Farkas certificate and a deletion filter, and reported as a global
argument when that certificate has more than 300 rows. The oracle now names
tight inequalities `t<id>`, and the JSON reports `tolerance_stops`.

At θ = 0, 134 of 184 are infeasible; with detection at fixpoints on
(p 100, e 5), 135. θ = 0 overstates the gap, since it fixes every column with
a positive reduced cost, so the classes below are at `--oracle-theta 2^-20`
(135 infeasible, detection off):

| class | n | |
|---|---:|---|
| run ended on a tolerance stop | 47 | 21 violated rows, 20 propagation, 6 other: step collapse, not missing inference |
| fixpoint, 0/1 propagation refutes | 12 | PB10 j-series (9), PB09-6000 (2), Init (1); see below |
| fixpoint, small core (≤ 8 rows) | 32 | |
| fixpoint, core 9-300 rows | 21 | PB09 (16), KE_610, 2club, pebbling |
| fixpoint, global (> 300 rows) | 21 | objective-cut rows, covering arguments |
| unclassified | 2 | |

**No core consists of model equalities.** Equality-only cores (7) are made
entirely of tight inequalities of 2-5 literals. Elimination over the
equalities of the model would refute none of these LPs, and elimination over
tight rows only feeds the reasoning below.

**The small cores**, by shape:

- Exact nestings and chains: `Σ_S x = 1` with disjoint `≥ 1` subsets (PB06
  mps-v2 core*, 8), or a nesting whose derived `Σ_{S∖T} x ≤ 0` fixes columns
  that then fail a third row (PB06-30:30, PB11 mul_8_3, KE). With detection
  on, the oracle at θ = 0 still keeps the mps-v2 chains: likely because their
  head is a tight inequality with a small multiplier, whose `≤` side
  (`b + ⌈θ/p⌉ − 1`) is not an equality at any level VAC reaches. Not checked
  yet.
- Literal equivalences: 24 of the 53 cores at fixpoints contain a two-literal
  equality `x = y` or `x = 1 − y` (PB09 AND chains, KE, libgnokii, PB06-10).
  Substituting them turns the rest into a nesting or a propagation conflict;
  e.g. PB06-10 `x219 = x218` makes `c392 ≥ 3` nest in `t381 = 2`.
- Near-nesting with one extra literal (PB06-30:70): `Σ_S x = 1`,
  `Σ_T x ≥ 3`, `|T ∖ S| = 1`.
- Combinations of 5-7 rows (rail507, neos, g100x100 overlapping covers,
  circ8).

**Propagation at a fixpoint.** The 0/1 bound propagation of the classifier is
integer reasoning on knapsacks, so it overstates what an LP direction can
find. Continuous bound propagation (`fbbt.py`, exact) refutes only 3 of the
12: PB09-6000 lp-0-root and lp-1-int, which need the `≤` sides of tight rows,
and Init lp-0-root, a 12-row chain of unit-coefficient tight rows. Init's
refutation exists only at oracle θ = 2^-20; at 2^-16 and above there is no
conflict, so it rests on prices between the tolerance and 2^-16.

The PB10 j-series is a global argument, not a missed propagation. On j3046
(VAC 45, HiGHS 45.615) the least-L1 certificate has 943 rows, 913 short
unit-coefficient rows and 30 knapsacks, and continuous propagation leaves all
9 oracles open. After the first step (+45) conflict analysis builds three
directions, through knapsacks C60322, C60600 and C60313. The oracle backend
completes them (R = −116/45, −71/5, −9/5) and EPT discards each with step 0:
free columns with negative coefficients and `rc0 = 0`, the family of the
j1202/j12042 zero-step directions in *The Farkas oracle after the `≤` side*.
The dyadic backend never gets that far: λ = 1/9 and 9/10 are not dyadic,
`checked_div_narrow` fails and conflict analysis aborts, counted neither as
discarded nor as blocked. Same bound either way here, but the abort is silent;
scaling the direction by the odd part of |a| would keep λ dyadic. The
other two have real gaps too: PB09-6000 lp-0-root ends at −281.79 against an
LP optimum of −273.71, and Init at 1031.02 against at least 1033.78 (HiGHS's
dual objective when it hit an 800 s limit). Init's refutation at 2^-20 is
therefore only the first step of a larger argument.

**Literal equivalences, measured** (`eqsub.py`, `eqsub3.tsv`). Two-literal
equalities `x = y` and `x = 1 − y` (model or tight rows) are merged by
union-find with parity and substituted into every row. Then each exact
nesting yields its derived rows, on both sides as in §7.6, and continuous
bound propagation runs over all of them. 120 of the 135 oracles finished; the
rest ran out of memory or time (PB07 matrix, opm2, vertexcover, NG).

| | n |
|---|---:|
| refuted with or without equivalences | 60 |
| refuted only with equivalences | 25 |
| refuted only without | 2 |
| open either way | 33 |

23 of the 25 come from runs that ended at a fixpoint: PB09 (16, the 9-300-row
class), PB06-30:70 (4), PB06-10 (1). The other 2 are PB06-30:30 tolerance
stops. The 2 apparent losses (PB07 matrix_5x3_6) are an artefact of the
test: the substituted rows alone are refuted, but substitution there turns
50 738 derived rows into 3.4 M, and propagation stopped at its round limit.
That growth is a cost warning for an implementation. The PB10
j-series stays open, as expected of a global argument.

**Merged rows in the solver (`--merge-equivalent`, 2026-10-04).** A first
implementation builds, at each pass, the equivalences stated by two-literal
rows (tight rows read on both sides, including longer rows shortened by the
pass's fixings), merges every row with two variables of one class along a
spanning forest, and propagates the merged rows as nested-family derived rows.
On PB09-1000, PB06-30:70 and PB06-10 no bound moves; it costs 5–20 % ticks.
Two reasons, the second decisive:

- Each of the last theta levels starts with the `≤` sides on, meets a conflict
  through one that conflict analysis cannot turn into a direction (abort or
  k = 0), and retries with every `≤` side off. That takes every equivalence
  stated by an inequality with it, so the merged rows ran about 50 times in
  the whole PB09 solve. Switching off only the sides the failed conflict read
  (a throwaway experiment, removed again) keeps them longer (171 forcings against
  13), but a level then meets a stream of such conflicts, each removing a few
  more sides, among them rows on the refutation below (223, 51681). No
  conflict through a merged row, and the same bound.
- The 0/1 refutation of the merged PB09 oracle (`jgap/reasons01.py`, the
  7-row chain t40291 … t61682) is **not an LP refutation**: those 7 rows with
  all 158 equivalence rows of the oracle, under its bounds, are LP-feasible
  (`jgap/chainlp.py`, HiGHS: optimal). The chain rounds, as `2x + z ≤ 1 ⇒
  x = 0` does where the LP has `x = y = ½`. Conflict analysis would reject it
  (R ≤ 0) like the other integrality conflicts. The refutation that is LP-valid
  is the continuous one (`eqsub.py`), which 0/1 propagation cannot express.

The refutation `eqsub.py` finds there (`jgap/fbbtwhy.py`) has 11 rows, all
tight: with `y = x74`, eight two-literal rows make x35, x44, x88, x94, x171,
x251 equal to `y` and x1695, x1959 equal to `1 − y`; then t341 (`x285 = 1`)
and t2780 give `2y = 1`, and t3109 gives `3y = 2`. HiGHS confirms the 11 rows
alone are LP-infeasible (`jgap/refut.lp`). 0/1 propagation also sees it, once
every row with newly equivalent literals is woken: merged t3109 reads
`3r = 1` over `r = x1959`, whose `≥` side forces `r = 1` and whose `≤` side
then fails. But that is an integer conflict, so a usable direction needs
integer reasoning in conflict analysis. `--merge-equivalent` stays in, off by
default, until there is some.

**Learned rows from integer conflicts (`--learn-cuts`, 2026-10-04,
ALGORITHM.md §9.5).** A conflict whose LP analysis gives no direction is
analysed again as cutting-planes conflict analysis (divide each reason by the
pivot's coefficient, round up; a `≤` side's surplus kept as an integer
variable) and the result is added as a row; the solve continues from its dual
state. Learned rows propagate ahead of the model's rows, or the next pass
forces the same literal through the same model row and meets the same integer
conflict (`3r + q ≥ 1`: learned `r + q ≥ 1` changes nothing until it is the
reason for `r = 1`). The unit fixture now reaches the integer optimum 1
(LP 2/3).

The 25 RoundingSat dumps that equivalences refute (`eqsub3.tsv`; 13 distinct
LPs, the `lp-0-root`/`lp-1-int` pairs are identical), in
`experiments/2026-10-directions/learn-cuts/eqwins.tsv`:

| | base | `--learn-cuts` | `--merge-equivalent --learn-cuts` |
|---|---|---|---|
| PB06 (4 LPs) | | identical: no integer conflict | same bound, +6–12 % ticks, 0 rows |
| PB09-250-1000 | −259.1667 | same | −259.1343 (3 rows, 1.7× ticks) |
| PB09-250-2000 | −262.2271 | same | −260.9215 (13, 3.9×) |
| PB09-250-3000 | −280.9437 | same | −280.5244 (12, 3.1×) |
| PB09-250-4000 | −254.6185 | same | −251.9921 (16, 4.6×) |
| PB09-250-5000 | −258.8889 | same | −253.3125 (21, 6.6×) |
| PB09-250-8000 | −270.0972 | same | −274.8333 (0; merging alone, another fixpoint) |
| PB09-750-2000 | −241.2833 | same | −241.4204 (2; merging alone −241.2833) |
| PB09-750-3000 | −252.8056 | same | −252.3734 (4, 1.9×) |
| PB09-750-8000 | −254.4259 | same | −250.6497 (13, 3.1×) |

Without merging no integer conflict arises on any of them, so learning alone
changes nothing; the conflicts come from the merged rows. With both, 7 of the
9 PB09 LPs gain, by up to 5.6. The PB06 LPs need nesting modulo equivalence.
The decrease on 750-2000 is another fixpoint, not unsoundness: see below.

**Learned rows in the proof log (2026-10-04).** Each learned row is derived in
the `.pbp` by `pol` steps over the model's rows and stated with `ia`. A `≤`-side
reason has no cutting-planes form unless the pivot's coefficient divides every
literal it keeps: substituting the surplus back merges each literal with the
same variable in the row's `≥` side before VeriPB's division rounds. So a `≤`
side now weakens a falsified non-divisible literal by its remainder. All nine
PB09 LPs above verify with `--merge-equivalent --learn-cuts --prooflog`
(`learn-cuts/proof/results.tsv`), the 750-2000 decrease included. The partial
weakening left every bound unchanged; three LPs learn a row or two fewer
(250-4000 16→15, 250-5000 21→19, 750-8000 13→12).

**RoundingSat-style analysis inside the conflict analysis (`--cut-mode`,
2026-10-05, ALGORITHM.md §9.5).** The restart design learns one row per VAC
run, with full weakening and no saturation. The new modes resolve as
RoundingSat's `genericResolve` does. At each step the reason is saturated,
weakened by the remainder only on non-falsified non-divisible literals, divided
(rounding up) and saturated again, and the resolvent is saturated. Every
intermediate resolvent is a learned constraint, used for the next step; only the
last joins the model, mid-run, and the pass propagates again at the same theta.
The re-propagation is needed: the learned row is not violated on the trail that
produced it, because the model row it replaces as a reason has already forced
its literals. So LP analysis started from it finds nothing (first attempt:
`3r + q ≥ 1` stayed at 2/3 in `retry`). Modes: `retry` (after LP analysis
aborts or gives a zero step), `level` (as `retry`, then first until theta
changes), `always` (first on every conflict).

Same nine PB09 LPs, `--merge-equivalent`, bound / learned rows / ticks
(`learn-cuts/modes/results.tsv`):

| | off | restart | retry | level | always |
|---|---|---|---|---|---|
| 250-1000 | −259.1667 | −259.1343 (3) | −259.1667 (3) | −259.1667 (3) | **−236.0000** (46, 1.08×) |
| 250-2000 | −262.2271 | −260.9215 (13) | −262.5181 (3) | −261.8896 (11) | **−237.0000** (47, 1.23×) |
| 250-3000 | −280.9437 | −280.5244 (12) | −280.8542 (4) | −280.8542 (4) | **−261.2396** (51, 1.46×) |
| 250-4000 | −254.6185 | −251.9921 (15) | −254.1096 (4) | −254.1096 (4) | **−222.5000** (49, 1.19×) |
| 250-5000 | −258.8889 | −253.3136 (19) | −256.1667 (8) | −255.8210 (16) | **−228.7384** (70, 1.85×) |
| 250-8000 | −274.8333 | same | same | same | **−245.5000** (50, 2.02×) |
| 750-2000 | −241.2833 | −241.4204 (2) | same | same | **−204.8750** (59, 1.55×) |
| 750-3000 | −252.8056 | −252.3734 (4) | −252.6681 (4) | −252.6681 (4) | **−210.3333** (64, 1.67×) |
| 750-8000 | −254.4259 | −250.6497 (12) | −254.1343 (7) | −253.9167 (12) | **−213.0000** (58, 1.33×) |

`always` ticks are against `off`; `restart` costs 1.25–4.9×. Every
`retry`/`level`/`always` bound verifies with `--prooflog` and VeriPB, 27 of 27
(`learn-cuts/modes/verify.tsv`). `always` needs no merging: without
`--merge-equivalent` it reaches the same bounds (250-3000 −261.5174) at
1.2–2.1× the ticks (`modes/nomerge.tsv`), where restart learns nothing. The gains
come from running the analysis on conflicts that do have an LP direction.
`retry` and `level` only reach the conflicts `restart` reaches, learn fewer rows
from them, and come out at or below `restart`. On 250-2000, `retry` ends below
`off`: another fixpoint.


### Integer conflict analysis on the corpora (2026-10-06, 36d02fc7)

> **Stale (2026-11-13):** every cuts result measured before the cut fixes of
> 2026-11-12/13 (f359965d onward) is stale; see "Cut fixes, rounds 1–4" at
> the end of this file.

**Sweep** (`experiments/2026-10-directions/learn-cuts/analysis`, runs
`cuts-lp`/`cuts-wcsp-20261006-*`). Each `--cut-mode` gets 600 s on PB25,
MaxSAT 2024 and `evalgm` without WPMS, beside HiGHS's dual simplex on the
same LP. Counts are instances; "up"/"down" are against `off`:

| | n with LP opt | `always` up | down | > LP opt (`off`) | time× | ticks× |
|---|---:|---:|---:|---:|---:|---:|
| MaxSAT | 465 | 251 | 42 | 204 (0) | 1.42 | 1.23 |
| PB | 372 | 89 | 97 | 46 (2) | 1.07 | 1.11 |
| WCSP (all families) | 2,128 | 0 | 0 | 0 (0) | ≈1.0 | 1.00 |

`restart`, `retry` and `level` move a few dozen instances either way. Only
`always` matters, which agrees with PB09. VeriPB checked the 252 PB and
MaxSAT instances where `always` ends above the LP optimum (job
`veripb-always-20261006-125800`, 3,600 s, 15 GB). It verifies 251. The other,
`-BA_RDC4…luby_0…binary`, ran out of memory, so it has no verdict either way.

- **WCSP: nothing, because no table conflict was analysed.** Every WCSP
  conflict is a propagator conflict (`ConflictKind::Family`), and integer
  analysis declined those outright, so `always` learned 0 rows on 2,512 runs.
  Fixed below.
- **Decreases are other fixpoints.** 97 PB and 42 MaxSAT instances end below
  `off`. On 15 PB and 16 MaxSAT of them, `off` reaches the LP optimum and
  `always` does not (worst: PB24-KE_260_007, −23.9; MaxSAT `warehouses_wt-cap*`).
  The learned rows are valid, but they move VAC to a worse fixpoint. See
  PB06-vtxcov below for an extreme case.

**How deep the learned rows cut** (`learn-cuts/depth`, 20 instances).
`cutdepth.py` reads the `ia` lines of the proof, keeps each distinct learned
row `a·x ≥ b`, and measures:
- its *depth*, `b − min{a·x : x ∈ LP}`, with one HiGHS LP per row (`≤ 0`:
  the row is implied by the LP, i.e. a nonnegative combination of model rows);
- its violation and efficacy at HiGHS's `x*`;
- the LP optimum with all rows added.

| | rows | implied | LP + rows gain | VAC `always` |
|---|---:|---:|---:|---|
| PB06-vtxcov_21 | 539 | 539 | 0 | 964.875, below LP 974.5 |
| PB09 (10 LPs) | 186–297 | 36–52 % | 17.5–41.1 | 60–90 % of that gain |
| MaxSAT (8) | 9–436 | 0–77 % | 0.875–5,097 | equal to LP + rows on every one |

- On vtxcov every learned row is a plain LP combination. They add nothing to
  the LP, and VAC ends at a worse fixpoint than without them.
- On MaxSAT, VAC with its rows reaches exactly the optimum of the LP with
  those rows. The gap to the integer optimum that remains is a gap in what is
  learned: propagation is still only bound consistency.
- The median row has efficacy 0 at `x*`: most rows do not cut off the vertex
  HiGHS returns, yet together they raise the LP bound.

**Strict rows** (`strict.py`). A row is *strict* if integer rounding made it
stronger than the linear combination it came from. That is the case if, in
its own derivation:
- some division left a remainder on the degree;
- some saturation lowered a coefficient; or
- it uses a strict learned row or a `rup` fact (bound-consistency forcing).

A row that is not strict is *plain*: an exact nonnegative combination of model
rows, so implied by the LP by construction. On the 20 instances, **no row is
plain and deep.** 31 of about 2,000 strict rows are still implied, because the
rounding was absorbed. 2–155 rows per instance are copies of a model row.
Strictness is free to compute during the analysis, so it can filter at
generation: drop a plain resolvent and keep the linear combination, which LP
analysis already uses. Not built yet.

**No threshold separates deep from shallow; the depths do.** The only
cut-off is the 1e-6 tolerance of the LP test. Non-implied rows, by family:

| | n | min depth | median | p90 | max | coefficient range | median nnz |
|---|---:|---:|---:|---:|---:|---:|---:|
| PB09 | 1,371 | 0.083 | 0.5 | 0.667 | 3 | ≤ 6 | 4 |
| MaxSAT | 461 | 0.333 | 0.6 | 0.826 | 1.67 | ≤ 2 | 18 |
| PB06-count.b | 5 | 0.455 | 0.455 | 0.455 | 0.455 | 1 | 98 |

No depth falls between 1e-6 and 1e-2. A row is either implied (depth ≤ 0) or
cuts by at least 1/12. These are Chvátal–Gomory cuts with small divisors
(the pivot's coefficient) on short, small-coefficient rows, derived from a
conflict, not from a fractional vertex. They show none of the near-parallel,
large-coefficient, minuscule-improvement behaviour that makes Gomory mixed-
integer cuts from a simplex tableau numerically delicate.

**Table conflicts by integer analysis (2026-10-06).** The analysis now
resolves a propagator's conflict and its propagations through the rows of the
explanation (ALGORITHM.md §9.5), with integer weights. Three points matter:
- The explanation is chosen against the resolvent after the previous division,
  not against the original conflict.
- On pure tables the pivot's weight is 1 (the value indicator has coefficient
  −1 in its row), so only saturation and the final gcd division strengthen
  anything.
- The explanation must see no wall. The first version kept the wall and
  learned almost nothing. After an explained step the resolvent was no longer
  violated (slack +1 to +3): tuples dead only by values below the wall stayed
  in as free literals, when they must be cancelled onto the value literals.

SPOT5 under `always` (LP optimum from HiGHS):

| | `off` | `always` | learned rows | LP opt |
|---|---:|---:|---:|---:|
| 1401 | 161,219.67 | 164,180.25 | 38 | 165,553 |
| 404 | 67 | 68 | | |

VeriPB verifies 1401, 404, 28 and 503. On 1401, 37 analyses still end with
nothing resolved and a violated resolvent, and 19 with one step resolved and
no violation. With no wall, a tuple that another row fixed at the root is
reachable: it now stays in as a false literal, where `explain_cover` and
`explain_removal` used to assert. The random-WCSP test
(`integer_analysis_of_tables_stays_below_the_optimum`) found that case. Its
bounds stay below brute force and VeriPB checks the proofs.

**toulbar2 for comparison.** toulbar2's VAC is integer VAC on costs scaled by
`-C` (here 10⁶): its root bound is not a fractional LP bound. Job
`tb2-wcsp-20261006-120835` runs `toulbar2 -A -C=1000000` for 3,600 s on the
same WCSPs (runner `scripts/slurm/runners/tb2.sh`). It records the root bounds
after preprocessing and the best dual and primal bounds, so most instances get
an integer optimum or a near one to measure the gap left above the LP.

**WCSP sweep with table conflicts analysed** (`always-wcsp-20261006-140615`,
600 s, against `off` from `cuts-wcsp-20261006-083420`, the LP optimum from
HiGHS and toulbar2 `-A -C=1000000` at 3,600 s; `analysis/wcsp2.py`,
`wcsp2.txt`). The new `always` is called `always2` here. Times are the
solver's `time_secs`, without reading the model:

| family | n | learn | up | down | > LP | at LP under `off`, below under `always2` | time× | ticks× | no bound |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CFN | 260 | 246 | 134 | 76 | 131 | 63 | 3.35 | 2.53 | 21 |
| CP | 23 | 12 | 4 | 8 | 3 | 3 | 2.47 | 1.44 | 2 |
| CVPR | 1,327 | 1,325 | 17 | 193 | 1 | 190 | 4.79 | 3.17 | 126 |
| MRF | 293 | 292 | 140 | 62 | 139 | 33 | 8.08 | 4.83 | 26 |
| MaxCSP | 503 | 0 | 0 | 0 | 0 | 0 | 1.27 | 1.00 | 0 |

- **Gains, and where they come from.** On CFN and MRF, `always2` passes the LP
  optimum on about half the instances. The gains come from a few families:
  - Auction (127 up, median +3 %);
  - DBN (105 up, +0.1 %);
  - Grid (21 up, median +16 %);
  - GeomSurf-7 (16 up, +17 %).
- **The LP-to-optimum gap.** Where toulbar2 proves an optimum above the LP, the
  share of that gap closed is small: median 2 % on CFN and MRF, and at most
  43 % and 75 %.
- **Soundness.** No bound, from `off` or `always2`, exceeds an optimum toulbar2
  proved.
- **Decreases, as on PB.** These are worse VAC fixpoints. Most are small, but
  some are not: ProteinFolding up to −39 %, CELAR −33 %, ObjectDetection −25 %.
  CVPR is the bad case: it learns rows on 1,325 instances and gains on 17. On
  190 of them, `off` reaches the LP optimum and `always2` does not; GeomSurf-7
  alone accounts for 138 decreases.
- **Cost.** 3–8× the time. 140 runs hit the 600 s limit, against 41 under `off`.
- **MaxCSP.** No rows are learned on any of the 503 instances. Not
  investigated.

**Depth and strictness at scale** (`cutdepth-20261006-140657`, complete: 923
PB25 and MaxSAT instances, at most 500 rows measured per instance, chosen in a
seeded random order; 18 instances rerun as `cutdepth-rerun-20261007-010007`;
aggregate by `learn-cuts/depth/scale.py`, output in `scale.txt`). The first
runner had no time limit for the per-row LPs, and an instance killed at the
task limit lost everything. The runner now writes each depth as it is measured
and stops in time; the 97 lost instances ran again.

| | instances measured | no rows learned | not measured | deep, strict | implied, plain (copies) | implied, strict |
|---|---:|---:|---:|---:|---:|---:|
| PB | 244 | 161 | 8 | 20,326 | 30,497 (3,473) | 2,923 |
| MaxSAT | 377 | 128 | 5 | 27,494 | 47,086 (653) | 2,051 |

Not measured: 6 memouts (15 GB) and 7 solves over 600 s. In the first run,
`cutdepth.py` also divided by zero on 18 instances, on a row with no terms. That
row is an intermediate resolvent of the analysis, written to the proof as
`0 >= 0`: its surpluses cancelled once substituted back. It is trivially true
and never joins the model (`finish_row` rejects a row the box satisfies), so it
counts as implied. With the script fixed, the rerun adds 1,095 deep rows from 4
of the 18 instances; the rest learn only implied rows.

- **No plain row is deep**, over 130,377 measured rows.
- **Plain rows are 60 % of all learned rows** (PB 57 %, MaxSAT 61 %). A filter
  at generation would drop them. 7–13 % of strict rows are implied anyway: the
  rounding was absorbed.
- **Depth.** No deep row has depth below 1e-2. The smallest are 0.029 (PB) and
  0.05 (MaxSAT); the median is 0.67 (PB) and 0.75 (MaxSAT).
- **Depth relative to the largest coefficient.** On MaxSAT the largest
  coefficient is 1 up to p90 (p99 28), and only 81 of 27,494 deep rows have
  depth/max|a| below 1e-2. On PB the tail is wide: max|a| p90 about 10⁴, p99
  2²⁰, max 2²³, and 3,294 of 20,326 deep rows (16 %) have depth/max|a| below 1e-2,
  down to 6e-8. These concentrate: 2,363 of the 2,461 rows below 1e-3 come from
  the 10 `linearized_pebbling` instances, the rest mostly from one
  `BA_RDC4` instance. So the small-coefficient claim holds for MaxSAT, PB09 and
  most of PB, but on instances with large coefficients a deep row can be
  shallow in relative terms.

**Not learning plain rows** (`--no-linear-cuts`, off by default; runs
`linear-lp-20261007-073521` and `linear-wcsp-20261007-073559`, both from
9f868f78 with the flag uncommitted; `always` and `always --no-linear-cuts` on
the same node, 600 s each; `learn-cuts/linear/compare.py`, `compare.txt`,
`diag.txt`). With the flag, a resolvent whose derivation rounds nothing is not
learned: it is a non-negative combination of the model's rows and bounds, and
the conflict goes to LP analysis instead. The cost is that a plain row can be a
stepping stone. A later conflict on its `≤` side can saturate it, and that
row is strict (the `HALF_GAP` fixture: 6 with plain rows, 11/2 without).

| corpus | n | rows learned | up | down | > LP | below LP | timeouts | total time |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| PB | 413 | 34,636 → 15,508 | 91 | 32 | 45 → 47 | 157 → 147 | 3 → 1 | 1,860 → 676 s |
| MaxSAT | 510 | 112,962 → 15,884 | 73 | 40 | 206 → 207 | 68 → 59 | 5 → 1 | 8,306 → 4,122 s |
| CFN | 281 | 24,962 → 0 | 76 | 135 | 131 → 0 | 73 → 12 | 6 → 3 | 1,959 → 792 s |
| CP | 25 | 1,081 → 0 | 8 | 4 | 3 → 0 | 5 → 5 | 0 → 0 | 147 → 375 s |
| CVPR | 1,452 | 238,949 → 0 | 189 | 17 | 1 → 0 | 201 → 23 | 110 → 29 | 6,259 → 2,140 s |
| MRF | 319 | 114,356 → 0 | 58 | 139 | 139 → 0 | 49 → 29 | 27 → 11 | 5,852 → 2,312 s |
| MaxCSP | 503 | 0 → 0 | 0 | 0 | 0 → 0 | 0 → 0 | 0 → 0 | 81 → 72 s |

Up and down compare the bound without plain rows against `always`. "> LP" and
"below LP" are against HiGHS's LP optimum. Times are summed over instances where
both runs converged. Where both runs do identical work (same ticks), the
second run's time is 0.97× the first's, so the order on the node costs little.

- **PB and MaxSAT: a modest win.** More bounds go up than down (PB 91/32,
  MaxSAT 73/40). Rises are larger than falls: median relative change +1.7 %
  against −0.4 % on PB, and +1.1 % against −0.5 % on MaxSAT. The number of
  instances above the LP is unchanged (PB 2 gained, MaxSAT 4 gained and 3
  lost), fewer end below it, and total time halves or better. 55 % (PB) and
  86 % (MaxSAT) of learned rows go.
- **Tables: no learning at all.** Without plain rows, no WCSP learns a row, as
  the random-WCSP test predicted: the first resolvent of a table conflict never
  rounds, so every later strengthening starts from a plain row. All 274
  instances above the LP fall back to it. In exchange, the worse fixpoints of
  `always` disappear: CVPR has 23 instances below the LP instead of 201, and
  GeomSurf-7 takes 138 of the 189 rises. The falls are in Auction, DBN and
  Grid, the families where `always` gained most.
- **Soundness not checked.** These bounds have not been through VeriPB.

So dropping plain rows helps on PB and MaxSAT and removes all of the
gain on tables. A rule that keeps a plain row only as a starting point for a
later rounding (learn it only if a later analysis rounds it) would serve both.

**Knapsack fixing with the slack bounded by the `≤` side (2026-10-07,
rejected before building; `learn-cuts/knap-probe/`, `probe.txt`,
`probe.diff`).** Bound consistency reads an inequality's `≤` side
`a x ≤ b + u` inside a theta level; knapsack fixing still treats its slack as
unbounded, with the dual step `t ≥ −p`. Bounding it is one more item in the row
LP: `s = u·σ`, coefficient `−u`, cost `p·u`, solved as an equality with `t`
free. The dual function changes only for `t < −p`, and today only a positive
step produces a conflict or a forcing, so the bound matters only together with
acting on negative steps. A probe solved both forms at every bound-consistency
visit of an inequality (under `off`, 9 PB09 root LPs, 12 PB25 and 8 MaxSAT
instances): of 498,452 visits with a `≤` side, the bounded step differs
from today's on 36, all in two `domset` instances. No negative step, bounded or
not, exceeds theta. Not built. Negative steps within `[−p, 0)`, where lowering
the multiplier gains bound and nothing acts on it, are also rare: 5,707
visits on the two `domset` instances, 27 elsewhere.

The corpus run (`knap-lp-20261007-112803`, probe in its `working-tree.diff`,
`off`, 600 s; `knap-probe/agg.py`, `cluster.txt`) confirms it. Of 3.46 billion
visits with a `≤` side (PB 1.46 G, MaxSAT 2.00 G), the bounded step differs
from today's on 8,518, in 35 instances (mostly `opm2`, `mitre` and
`causal-discovery`). Exactly one bounded step on all of PB25 and MaxSAT exceeds
theta in magnitude, and it forces nothing. Negative steps in `[−p, 0)` are more
common on the full corpora (22 M visits on PB, 3.2 M on MaxSAT) but never exceed
theta either.

**Which learned rows are violated when learned** (`kinds-lp-20261007-103532`,
`kinds-wcsp-20261007-103607`, `--cut-mode always`, 600 s; counters
`learned_kinds` and `conflicts_on_learned`, uncommitted; `learn-cuts/kinds/`,
`kinds.py`, `kinds.txt`). After a row is learned the pass is propagated again
with learned rows first. A row whose derivation never reads a slack's upper
bound (the `≤` side inside a theta level) is violated by the trail that produced
it, by construction. One that reads it substitutes the slack back, drops the
bound, and is usually satisfied there: it is a stronger reason for a literal a
model row already forced, and needs the new pass to become the conflict.
Timeouts print no counters (19 CFN, 124 CVPR, 25 MRF instances lost).

| corpus | rows | plain | read a slack bound | not violated | next conflict on the new row | on an older learned row |
|---|---:|---:|---:|---:|---:|---:|
| PB | 34,636 | 11,689 | 13,581 (39 %) | 10,665 (31 %) | 21,164 | 48,170 |
| MaxSAT | 112,962 | 88,913 | 10,451 (9 %) | 7,663 (7 %) | 102,852 | 20,893 |
| CFN | 24,096 | 9,705 | 2,016 (8 %) | 1,572 (7 %) | 21,436 | 9,683 |
| CVPR | 248,204 | 154,961 | 25,343 (10 %) | 17,027 (7 %) | 218,828 | 83,293 |
| MRF | 117,353 | 70,741 | 4,644 (4 %) | 3,725 (3 %) | 107,850 | 33,028 |

- Every row that reads no slack bound is violated when learned, as expected.
  Every non-violated row read one.
- Outside PB, 93–97 % of learned rows are violated, and the next conflict is on
  the row just learned for 85–95 % of rows: the new pass mostly finds the
  conflict the row already is. On PB a third of the rows need the new pass, and
  an older learned row fails first more often than the new one.
- No plain row on a WCSP reads a slack bound; rounded ones do (4–10 % of all rows).

**Analysing a violated learned row directly** (`direct-lp-20261007-115132`,
`direct-wcsp-20261007-115212`, against the `kinds-*` runs of the same code
without it; `--cut-mode always`, 600 s; `learn-cuts/direct/compare.txt`, made
by `learn-cuts/prio/cmp.py`). When the learned row is violated by the trail,
LP analysis starts from it at once instead of propagating the pass again.
Only a row that read a slack's upper bound still takes the new pass.

| corpus | up | down | same | ticks (geomean, both converge) | conflicts |
|---|---:|---:|---:|---:|---:|
| PB | 57 | 56 | 297 | 0.97 | 105,209 → 97,621 |
| MaxSAT | 57 | 66 | 382 | 0.95 | 229,571 → 133,967 |
| CFN | 85 | 72 | 101 | 1.10 | 49,202 → 42,533 |
| CVPR | 140 | 181 | 999 | 1.08 | 499,702 → 330,432 |
| MRF | 108 | 85 | 87 | 1.32 | 213,139 → 200,981 |

Fewer passes per learned row, more rows learned (MRF 100 k → 177 k), and bounds
move both ways at about the same rate. Above the LP optimum is unchanged on PB
(45) and MaxSAT (206 → 205). MRF/Grid gains 20 of 21 instances, up to 3× its LP
optimum; grid20x20.f10.wrap at 66,236 (LP 18,938.5) is VeriPB-verified
(`learn-cuts/direct/proof/`).

**The WCSP half of this comparison is confounded by the dyadic significand.**
Many runs end with `δ_∅`'s significand full (numerator ≥ 2^62): 316 WCSP
instances without the direct path, 377 with it, 12 and 18 on PB + MaxSAT. On
GeomSurf-7/gm269 the direct run stops at (2^63 − 43)/2^27 = 68,719,476,736,
24 % under the LP optimum, after a twentieth of the ticks. A step of 2·10^8/3
was rounded down to a 2^-27 grid, which put `δ_∅` on that grid at 6.7·10^10;
integer steps then filled the significand, and from 2^36 on every step is
rejected: theta cycles to the tolerance and the run reports VAC-consistent,
with `blocked_epts` 0. Of the WCSP instances whose bound moved, about half have a
full significand on one side or both, so the WCSP rows above are partly noise.
On PB + MaxSAT 236 of 260 moved instances have it on neither side.

**Learned rows after the model's rows** (`prio-lp-20261007-122714`,
`prio-wcsp-20261007-122751`, `always` against `always --learned-rows-last`,
same node, 600 s each; `learn-cuts/prio/compare.txt`, `cmp.py`). Built before
the step-precision cap (fd93193f), so the WCSP half carries the significand
stall; GeomSurf-7's largest changes are instances moving off or onto 2^36.

| corpus | up | down | below LP | conflicts on an older learned row | learned rows as reasons (LP, cuts) | ticks |
|---|---:|---:|---|---|---|---:|
| PB | 53 | 55 | 139 → 138 | 48,532 → 1,749 | 10,332, 27,004 → 6,462, 10,254 | 1.06 |
| MaxSAT | 71 | 59 | 38 → 31 | 11,921 → 9,329 | 16,699, 37,496 → 9,302, 15,828 | 0.98 |
| CFN | 149 | 61 | 87 → 6 | 13,781 → 145 | 9,672, 57,423 → 5,082, 18,192 | 1.26 |
| CVPR | 213 | 13 | 235 → 22 | 87,050 → 68 | 233,910, 446,626 → 896, 111 | 0.85 |
| MRF | 96 | 87 | 46 → 10 | 60,905 → 26 | 36,996, 347,306 → 19,227, 50,772 | 0.81 |

Run last, older learned rows almost never fail first, and are used as reasons
far less. On the graphical models nearly every instance that ended below the
LP optimum with learned rows first ends at or above it; above the LP goes up on
CFN (127 → 184) and MRF (136 → 147). MRF/Grid is the exception: 20 of 21 go
down (grid20x20.f10.wrap 66,236 → 28,536), so its gains came from older learned
rows propagating first. PB is neutral.

**Why MRF/Grid gains with learned rows first** (`learn-cuts/grid/`, `run.sh`,
three instances, `always`; probe `probe-rank.diff`, reverted). A learned row's
generation is one more than the highest generation among the learned rows it
was derived from (the conflicting row and the reasons), 1 when it uses none.

| instance | order | bound / LP | iterations | rows learned | learned reasons (cuts) | generation median / max | ticks |
|---|---|---:|---:|---:|---:|---|---:|
| 20x20.f10 | rerun, first | 2.01 | 773 | 362 | — | — | 68 M |
| 20x20.f10 | direct, first | 3.33 | 1,755 | 1,689 | 3,270 | 4 / 26 | 491 M |
| 20x20.f10 | direct, last | 1.13 | 34 | 11 | 28 | 1 / 3 | 6 M |
| 20x20.f10.wrap | direct, first | 3.58 | 1,753 | 1,677 | 2,867 | 4 / 23 | 476 M |
| 20x20.f10.wrap | direct, last | 1.51 | 226 | 120 | 235 | 2 / 6 | 27 M |
| 40x40.f10 | direct, first | 1.87 | 2,170 | 2,107 | 4,043 | 4 / 17 | 1,502 M |
| 40x40.f10 | direct, last | 1.17 | 135 | 84 | 98 | 2 / 4 | 64 M |

With learned rows first, the trail's reasons are learned rows, so each analysis
resolves through them and learns a row a generation deeper; nearly every
iteration learns a new row (1,689 of 1,755). Run last, the reasons are model
rows, the analysis soon rederives a row it already has, the conflict goes to LP
analysis, and the loop converges after a few dozen iterations. The direct path
lets each conflict yield a row instead of spending a pass on it. The gain is
bought with work: 20 to 80 times the ticks of the run with learned rows last.

**Minimizing conflicts, and the learned row that stops every θ level**
(2026-10-07, `learn-cuts/minimize/`, probe uncommitted). Sixteen instances that
end below the LP optimum with `--cut-mode always` but reach it without
learning. `--minimize-conflicts` records which propagator fixed each trail
entry, takes the conflict's cone (the reason rows walked back from the
conflict, through the rows a table supplies as its explanation), checks that
propagating the cone alone reproduces a conflict, then removes propagators one
at a time, learned rows first, while a conflict remains. Analysis then runs on
the trail of the minimal set.

The conflicts are already small. Between 6 and 1,200 propagators fire in a
pass (median per instance). The cone has a median of 1 to 13 propagators, and
deletion barely shrinks it (median 1 to 13). Its learned rows are seldom
removable: 122 of 130 remain on gm205, 52 of 64 on warehouse1. On most of these instances the cone is a single learned row: the row
is violated by the seeds of the pass alone.

The probe disables replay of the previous pass's productive propagators, and
that alone accounts for every gain seen with the cone or the minimal set:
`norep` (replay off, no masking) matches `cone` on all sixteen. Without replay,
GeomSurf gm205 and gm71, langladeM7 and PB06-factor reach the LP bound, but
the stuck instances do not move. Deletion moves three instances: factor up,
2012-03-19 and warehouse1 down.

The stuck instances share one pattern (Auction cat_paths_60_70_0000 with
`always`: 1 row learned, 9 conflicts, 8 discarded directions, 0 resolutions).
A learned row is violated by the seeds alone. Integer analysis of it yields
only rows already known, and its LP direction is the row itself with a zero
step. The θ level ends, every later level fails the same way, and the run
stops below the LP. The probe `PROBE_DROP_STALE` instead removes such a row
from propagation for the rest of the run and reruns the pass:

| instance | LP | always | no replay | min | stale rows removed | last |
|---|---:|---:|---:|---:|---:|---:|
| Segmentation 18_11_s | 7410 | 7404 | 7403.5 | 7403.5 | **7410** (1) | 7410 |
| SPOT5 29 | 7038.5 | 6532 | 6532 | 6532 | **7039.5** (2) | 7039.5 |
| SPOT5 54 | 24.5 | 24 | 24 | 24 | **24.75** (1) | 24.75 |
| Auction cat_paths_60_70_0000 | 31669.5 | 28521.5 | 28521.5 | 28521.5 | **38327.0** (4) | 38346.6 |
| Auction cat_paths_60_80_0001 | 28821 | 27448 | 27448 | 27448 | **33884.7** (2) | 34648.6 |
| Linkage pedigree31 | 4450 | 3554.5 | 3554.5 | 3554.5 | **4450** (2) | 4450 |
| Linkage pedigree50 | 946 | 932.5 | 932.5 | 932.5 | **946** (1) | 946 |
| DBN rus_20_40_0_2 | 689562 | 689308.5 | 689308.5 | 689308.5 | **690807.6** (1) | 691606.1 |
| PB06-factor-size=9 | 56.83 | 54.36 | 56.01 | 56.83 | 56.01 (1) | 56.83 |
| GeomSurf-3 gm205 | 1.8496e10 | 1.8003e10 | = LP | = LP | = LP (0) | = LP |
| GeomSurf-7 gm71 | 1.3252e10 | 1.2605e10 | 1.3704e10 | 1.3704e10 | 1.3704e10 (0) | 1.3704e10 |
| Pedigree langladeM7 | 23 | 22.5 | 23 | 23 | 23 (0) | 23 |
| AMaze 2012-03-19 | 187 | 159.3 | 159.3 | 146.2 | 159.3 (0) | 187 |
| PB06-count.b | 23.5 | 19.5 | 19 | 19 | 19 (0) | 19.5 |
| MaxSAT auctions cat_paths_60_70_0007 | 28258.5 | 28256.5 | 28256.5 | 28256.5 | 28256.5 (0) | 28258.5 |
| MaxSAT warehouse1 | 730567 | 729899.5 | 729899.5 | 728093.5 | 729899.5 (0) | 726955 |

One to four removed rows bring eight instances to the bound of learned rows
last, at about its ticks (cat_paths_60_70_0000: 28.6 M against 30.7 M). The
stale run has replay off, so it is compared with `no replay`. Five instances
still end below the LP with nothing removed: 2012-03-19, PB06-count.b, the two
MaxSAT instances and warehouse1. They stop for some other reason, not yet
identified. Not yet known: why a row violated by the seeds alone has a zero
LP step (a variable in it at a zero reduced cost), and whether removing the
row is right or the step should be fixed instead.

**The precision cap on the corpora** (2026-10-07, fd93193f's change run as
`cap-lp-…-c08d34dc-dirty` and `cap-wcsp-…-c08d34dc-dirty`; comparisons in
`learn-cuts/direct/cap/corpus-{off,always}.txt`). Against the runs before the
cap (`knap-lp`, `cuts-wcsp` for `off`; `direct-lp`, `direct-wcsp` for
`always`):

- `off`: bounds that stalled on a full significand now move. CVPR/GeomSurf-7
  has 18 up and none down (gm294 17,179,869,184 = 2^34 → 22,364,162,930), and
  below-LP instances on CVPR drop from 23 to 5. MRF/ObjectDetection is 13 up,
  14 down, the ups being former stalls at 2^22. Everywhere else it is nearly
  unchanged (MaxSAT 3 up, PB 10 up / 4 down, CFN 2 / 1). Ticks are 1.00–1.01×.
- `always`: up and down balance (CVPR 73 / 74, PB 8 / 8, CFN 19 / 15), and the
  number of instances above, at or below the LP is unchanged in every family.
  The significand stalls were therefore not what kept these instances below
  the LP with learning; the stale learned row above is. MRF is 75 up / 47 down
  (DBN 65 / 30), but learns 1.66× the rows at 1.42× the ticks.

**The stale learned row is an integrality conflict on its own sides**
(2026-10-07, SPOT5 29, `learn-cuts/spot5/debug.txt`). The first conflict
learns L = 2x24_0 − y133_2 + y243_2 − y263_2 + 2y361_2 ≥ 1, and the step
along it prices L at 500. Inside the θ levels that follow, L has a `≤` side
(§9.4): a x ≤ b + ⌈θ/p⌉ − 1 = 1. Once the three ±1 literals are fixed to 0,
the `≤` side forces x24_0 = 0 and y361_2 = 0, and the `≥` side,
2x24_0 + 2y361_2 ≥ 1, then fails. The row has no 0/1 point between its two
sides: an integrality conflict, which should retry the level with the `≤`
sides off. That retry is triggered when analysis resolves through a `≤`-side
propagation, but here both forced literals have the conflicting row as their
reason, and analysis skips such literals without recording the `≤` side. The
LP direction is L alone, its step is zero (both literals have reduced cost 0
on the side the direction needs), the level ends, and so does every later
one.

Fix (conflict.rs, the conflict-row skip): a literal the conflicting row forced
through its own `≤` side sets `read_le_side`. On the sample, with replay on:

| instance | LP | always | stale rows removed | fix | last |
|---|---:|---:|---:|---:|---:|
| Segmentation 18_11_s | 7410 | 7404 | 7410 | 7410 | 7410 |
| SPOT5 29 | 7038.5 | 6532 | 7039.5 | 7039.25 | 7039.5 |
| SPOT5 54 | 24.5 | 24 | 24.75 | 24.75 | 24.75 |
| Auction 60_70_0000 | 31669.5 | 28521.5 | 38327.0 | 37796.0 | 38346.6 |
| Auction 60_80_0001 | 28821 | 27448 | 33884.7 | 34159.8 | 34648.6 |
| pedigree31 / pedigree50 | 4450 / 946 | 3554.5 / 932.5 | LP | LP | LP |
| rus_20_40_0_2 | 689562 | 689308.5 | 690807.6 | 691049.7 | 691606.1 |
| gm205, gm71, langladeM7 | | below LP | LP or above | LP or above | LP or above |

Ticks are those of `last` (Auction 60_70_0000: 47.8 M against 30.7 M; the
others within 10%). The gains attributed above to running without replay on
gm205, gm71 and langladeM7 come with replay on too. SPOT5 29 and 54 certify
with VeriPB (7040 and 25). Still below the LP, unchanged: AMaze 2012-03-19,
PB06-count.b, PB06-factor-size=9 (54.36; 56.01 without replay), MaxSAT
auctions 0007 and warehouse1. Dyadic regression 11/11 and tests pass; the
rational backend is not yet run.

### toulbar2 VAC on the PB and MaxSAT LPs (2026-10-07)

Run `tb2-lp-20261007-145639` (`learn-cuts/tb2-lp/cmp.py`, `cmp.txt`): each LP
is written out as a weighted CSP by toulbar2's own reader (`-z`, linear rows as
`knapsackp` constraints), its forbidding cost lowered so that `-C=1000000` does
not overflow, then solved with `-A -C=1000000`, 1800 s CPU. Compared with
vac-lp `off` and `always` of `cap-lp-20261007-133410`. vac-lp's bound is
rounded up (integer objectives); toulbar2's root bound is the one printed
after preprocessing, which includes more than VAC (it exceeds ⌈LP⌉ on 16 PB
and 16 MaxSAT instances; logistics01c: root 6,677, LP 2,720.8, optimum 8,865).

The 107 instances with a negative objective coefficient are left out: the
written-out WCSP loses the objective's constant, and toulbar2's bounds there
are not bounds of the LP (maxcut nvert_69: 601 against an LP optimum of −1,322).

| | PB (303) | MaxSAT (507) |
|---|---:|---:|
| no root bound within 1800 s | 18 | 57 |
| vac-lp `off` above / equal / below toulbar2 | 74 / 178 / 33 | 131 / 232 / 86 |
| vac-lp `always` above / equal / below toulbar2 | 56 / 177 / 52 | 238 / 167 / 41 |
| at ⌈LP⌉: toulbar2 / vac-lp `off` | 136 / 167 | 217 / 275 |
| toulbar2 preprocessing ÷ vac-lp time, geomean (median) | 74× (90×) | 88× (108×) |
| toulbar2 slower | 274 / 285 | 447 / 449 |

`-C=1` is fast but coarse: on PB06-count.b toulbar2 reaches 17 in 0.34 s,
23 in 33.7 s with `-C=1000000`; vac-lp reaches 23.5 in 0.008 s.

**The `≤`-side fix on the corpora** (2026-10-07, `lefix-lp-20261007-162953`,
`lefix-wcsp-20261007-163031`; `learn-cuts/lefix/*.txt`). `off` is identical
everywhere (bounds, conflicts, ticks), so the fix only touches learned rows.
For `always`, with the fix against without (`cap-*`), instances below the LP:
CFN 89 → 30 (Auction 96 up / 22 down, SPOT5 20 / 0), CVPR 239 → 186, MRF
51 → 34, CP 5 → 4; PB and MaxSAT nearly unchanged (2 / 3 and 7 / 3). CFN
spends 2.16× the ticks, because runs that stopped early now continue.

`always` against `last`, both with the fix (instances where both converge):

| family | below LP: always → last | bounds up / down with last | ticks last ÷ always |
|---|---|---|---:|
| MaxSAT | 35 → 29 | 72 / 58 | 0.97 |
| PB | 139 → 138 | 53 / 55 | 1.06 |
| CFN | 28 → 6 | 84 / 118 (Auction 48 / 113) | 0.56 |
| CVPR | 184 → 1 | 184 / 2 | 0.93 |
| MRF | 29 → 9 | 77 / 94 (Grid 0 / 21, DBN 48 / 60) | 0.50 |
| CP | 4 → 5 | 4 / 4 | 1.28 |

`last` still reaches the LP more often and is cheaper on the graphical models;
`always` keeps the higher bounds above the LP on Auction, Grid and DBN, where
chains of learned rows pay off.

**Learned rows last is the default** (2026-10-07). `--learned-rows-last` is
gone; `--learned-rows-first` restores the old order. The restart mode
(`--cut-mode restart`) ends the run after learning a row, so it never reached
the promotion of the row just learned: with learned rows last its learned row
propagated after bound consistency, the conflict was forced through the
model's row again, and the C++ bridge example (3r + q = 1, objective 2r + q)
stayed at the LP optimum 2/3 instead of 1. The run that follows now promotes
the newest learned row in that mode. The probes of this investigation
(`--minimize-conflicts`, `PROBE_NO_MASK`, `PROBE_DROP_STALE`) are not
committed; their diff is in `learn-cuts/minimize/probes-and-fix.diff`.

**Pricing cut families: two-row MIR and Gurobi by cut class** (2026-10-08,
`experiments/2026-10-directions/two-row/` and `gurobi-cuts/`; BOUND_QUALITY
§8.1-§8.2). Two measurements, neither changing the solver, to decide which
cuts to build.

*Two-row MIR.* A probe (`two-row/probe.patch`, not committed) dumped every
resolution step of integer analysis (`--cut-mode always`, 60 s) on 35
instances where learned rows end above the LP: the aggregate `D`, the reason
side `E` with its `≤`-side allowance, the resolvent `R`, and reduced costs,
wall values and trail positions on their support. Offline (`analyze.py`, 300
steps sampled per instance), each step is scored by the LP bound of one row
alone under the current reduced costs, and compared with the two rows' LP and
integer minimum (LP2, IP2). The MIR candidates are the raw combination, and
the solver's own form (round `E`, add to `D`, saturate) with MIR in place of
division, over divisors from the coefficients, with and without complementing
by the two-row LP point and with and without the solver's weakening:

| family | steps | IP2 > LP2 | `≤`-side, unscored | CG reaches IP2 | MIR beats CG | gap CG closes | with MIR |
|---|---:|---:|---:|---:|---:|---:|---:|
| CFN/Auction | 764 | 132 | 29 | 31 | 5 | 0.62 | 0.64 |
| CFN/SPOT5 | 359 | 91 | 54 | 19 | 0 | 0.74 | 0.74 |
| MRF/DBN | 900 | 166 | 46 | 42 | 3 | 0.68 | 0.68 |
| MRF/Grid | 668 | 158 | 54 | 26 | 3 | 0.59 | 0.60 |
| MRF/Linkage | 618 | 67 | 12 | 14 | 7 | 0.46 | 0.54 |
| PB/PB25 | 1830 | 299 | 0 | 67 | 193 | 0.22 | 0.32 |
| MaxSAT 2024 | 1075 | 2 | 1 | 0 | 1 | - | - |

CVPR/SceneDecomp and MRF/ProteinFolding have no step with an integer gap.
Most steps have none: the two rows alone are satisfiable at zero cost, since
the literals the conflict fixed are free in the two-row system. Where there
is a gap, CG already closes most of it, and its strength comes from the
weakening: dropping the reason's true literals before dividing lowers the
degree so that division rounds in its favour; MIR on the unweakened reason is
much weaker. All 193 PB steps where MIR wins are on one instance
(`linearized_pebbling_..._layeredfan`, +16% of the gap); the other six PB
instances never. **MIR is not worth building.**

*Gurobi by cut class.* 87 instances (3 per evalgm subfamily, 10 each from PB25
and MaxSAT 2024, among those HiGHS solves in 30 s), the LP from
`--write-lp` with every variable declared binary. Gurobi 13, one thread,
presolve, heuristics and symmetry off, node limit 1 (0 skips the root cut
loop), 120 s, one cut class at a time. Instances where the class alone lifts
the root bound by at least 1 over no cuts, and the median share of the
default cuts' gain:

| family | n | default | MIR | zero-half | clique | Gomory |
|---|---:|---:|---|---|---|---|
| CFN/Auction | 3 | 3 | 0 | 3 · 0.94 | 3 · 1.06 | 3 · 0.53 |
| CFN/SPOT5 | 3 | 3 | 0 | 3 · 0.81 | 3 · 1.00 | 3 · 0.78 |
| CFN/ProteinDesign | 3 | 2 | 0 | 2 · 1.45 | 0 | 0 |
| CP/AMaze | 3 | 3 | 0 | 3 · 0.76 | 3 · 0.90 | 3 · 0.52 |
| MRF/DBN | 3 | 3 | 0 | 3 · 0.88 | 0 | 3 · 0.03 |
| MRF/Grid | 3 | 3 | 0 | 2 · 1.08 | 0 | 3 · 0.41 |
| MRF/Linkage | 3 | 3 | 0 | 3 · 1.00 | 0 | 3 · 0.94 |
| MRF/ProteinFolding | 3 | 3 | 0 | 3 · 1.82 | 0 | 3 · 1.82 |
| CVPR/Matching | 1 | 1 | 0 | 1 · 0.26 | 0 | 0 |
| MaxCSP/Coloring | 3 | 1 | 0 | 1 · 1.05 | 0 | 1 · 0.90 |
| MaxSAT 2024 | 8 | 5 | 1 · 0.00 | 5 · 1.00 | 3 · 0.76 | 4 · 0.94 |
| PB/PB25 | 10 | 4 | 4 · 0.55 | 3 · 0.67 | 2 · 0.19 | 4 · 0.96 |

No class moves Pedigree, Warehouse, CELAR, GeomSurf, SceneDecomp,
Segmentation, ImageAlignment, QCP, BlackHole, Langford or the other CP
families. 29 runs hit the time limit (bound at the limit); two MaxSAT protein
instances ran out of memory. A share above 1 means the class alone beat
Gurobi's default mix. Gurobi separates against the fractional optimum, so
these are upper estimates of what VAC can use. Zero-half is the broadest
family (every subfamily with a root gap); clique cuts pay on set-packing
structure (Auction 55k → 83k at the root, SPOT5, AMaze, some MaxSAT); MIR only
on PB, where Gomory matches it. Order adopted: clique rows, then zero-half
rows (or probing, BOUND_QUALITY §8.4), then the fixpoint experiments.

### Clique rows from probing; a learning loop; proof logging moved the bound (2026-10-09)

**Clique rows as preprocessing** (cluster run `cliques-20261008-201221-e5467c1e`,
345 instances; prototype `experiments/2026-10-directions/cliques/cliques.py`,
`summary-cluster.py`, `summary-cluster.txt`). Edges from single rows
(syntactic) or from probing every literal to bound consistency; cliques by a
greedy cover or by an edge cover (a budgeted Bron–Kerbosch in the common
neighbourhood of each uncovered edge). HiGHS's 120 s MIP gives the reference.

| family | best variant | median gap closed (LP / off / last) | bound × plain (LP / off / last) |
|---|---|---|---|
| CFN/Auction (99) | probe-edges | 1.00 / 1.00 / 0.99 | 1.79 / 1.77 / 1.63 |
| CFN/SPOT5 (12) | probe-edges | 0.97 / 0.95 / 0.66 | 1.61 / 1.46 / 1.27 |
| MaxSAT 2024 (99) | probe-* off, syn-drop last | — | 1.19 / 1.16 off; 1.06 last |
| PB25 (99) | probe-edges | — | 1.04 / 1.01 / 1.01 |

Syntactic edges find nothing on any WCSP family (exclusions come only through
the marginal rows); Grid, DBN, CELAR get no cliques. Dropping the covered
two-literal rows helps (syn-drop beats syn-keep). No bound above HiGHS's best
solution.

**`--cut-mode always` looped** (fixed 317c7bb1). Most "last" timeouts were not
slowness: every iteration learned a row and took no step, θ never fell. The
conflict was on a learned row's `≤` side; the analysis read its allowance, the
slack was substituted back, the row was satisfied, and the pass found the same
conflict again, deriving a weaker variant each time (degree +12 per row,
largest coefficient a sixth of it, so saturation never caps it). Workaround:
after such a pass, a conflict not on the new row goes to LP analysis directly.
On the sweep's 345 models (2e10 ticks): 32 bounds up, 5 down, runs ending at
the budget 16 → 2; all 37 moved bounds VeriPB-verified. The real fix is a slack
kept as a bounded integer variable, so the learned row stays falsified.

**Proof logging changed the bound** (fixed d6d2e513). The expansion of each
intermediate resolvent for the proof was charged to ticks; the restart cap and
the tick budget read them. PB24-lp4l: 2634.32585 without, 2634.33224 with.
After the fix, bound and ticks agree on all 345 models. A second divergence
remains: an overflowing expansion abandons the analysis only when recording.
The expansion itself is unnecessary for intermediate resolvents (the `pol`
steps suffice, as RoundingSat logs them); removing it removes both.

**Learned rows that read a `≤` side's allowance, after the loop fix** (sample
above, `kinds/results.tsv`, old binary e5467c1e against 317c7bb1). The old
counts are dominated by the loop, as the 2026-10-07 counts may have been:

| corpus | rows old → fixed | read a `≤` side | not violated |
|---|---:|---:|---:|
| MaxSAT 2024 | 162,039 → 9,284 | 97 % → 46 % | 97 % → 30 % |
| PB25 | 61,042 → 12,052 | 83 % → 17 % | 82 % → 10 % |
| Auction | 10,213 → 10,162 | 2 % → 1 % | 1 % → 1 % |

Other WCSP families: none. 43 of 61 PB and 50 of 77 MaxSAT instances that learn
rows learn some; two `judgment-aggregation` instances hold 3,470 of MaxSAT's
4,313.

### Slack variables in cutting-planes analysis (2026-10-09, stage C)

Stage C of `SLACK_VARIABLES_PLAN.md`: the resolvent keeps slacks as integers
in `[0, U]`, weakened, saturated and divided with the rows; the proof writes
each slack in binary. Sample of 345 models, `--cut-mode always`, 2e10 ticks,
against 6b213e3e (`slack-vars/results-c3.tsv`):

| family | n | up / down | mean |
|---|---:|---:|---:|
| Auction | 99 | 76 / 19 | +3.25 % |
| SPOT5 | 12 | 12 / 0 | +4.60 % |
| Grid | 10 | 4 / 6 | +3.95 % (worst −35.5 %) |
| MaxSAT 2024 | 99 | 40 / 3 | +3.37 % |
| PB25 | 99 | 22 / 8 | −0.00 % (worst −12.2 %) |

168 up, 36 down overall; learned rows 44,325 → 68,428. All 205 moved
instances (and `mpe_wt-random-net`) VeriPB-verified, each at ⌈δ_∅⌉.

Two defects found on the way:

- **A family's propagation with no explanation was not resolvable.** It is
  the row's own bound consistency, so the row alone is the reason. Treating it
  as unresolvable cost Auction 79 instances (early stops after repeated
  zero-step discards).
- **Division can lose a reason's propagation through a slack term.** For a
  0/1 literal one of weakening (unfalsified) and rounding up (falsified) is
  free. A slack the trail bounds strictly inside its range, `max < U`, pays
  `r·(U − max)` to weaken or `(p − r)·max` to round up, and either can exceed
  the margin: `2x + y + ŝ ≥ 4` with `ŝ ≤ 2` forces `x`, but weakened gives
  `2x ≥ 0` and rounded `x + ŝ ≥ 2`. The analysis then abandoned the conflict,
  the LP analysis took a zero step, and the θ level was blocked:
  grid20x20.f15 stopped at 21,363 (HEAD 45,346). Fix: leave that entry
  unresolved and continue. The resolvent is unchanged, so still violated.
  Multiplying the resolvent by `p` instead of dividing the reason
  (generalised resolution) does not help: the undivided reason's slack at the
  current assignment can match the resolvent's margin.

**Slack forms on learned rows pay on average, not on Grid.** Without them
(learned rows enter only substituted): Auction +0.52 %, SPOT5 +2.91 %, MaxSAT
+2.33 %, PB −0.40 %, but Grid +4.52 % with worst −8 %. On grid20x20.f15 a
form's slack bound sets up a conflict whose cut is already known; the LP
analysis then takes a zero step at each θ. That is stage D's question.

**Stage D: the guard from 317c7bb1 removed.** After a learned row that changed
nothing, a conflict elsewhere went straight to LP analysis, to break a loop of
ever-weaker variants. With slacks kept, the sample (cluster run
`slack-stageD`) shows no loop: runs ending at the budget stay at 1. Against
stage C: 29 up, 35 down (nearly all Auction, −10 % to +14.5 %); family means
move by at most 0.24 points (Auction +3.25 → +3.01 %, MaxSAT +3.37 → +3.44 %);
rows learned 68,428 → 67,621. All 68 moved bounds VeriPB-verified. Grid is
unchanged: its loss is the forms', not the guard's.

## The θ divisor and restarts on MaxSAT Evaluation 2018 (2026-10-14)

Next θ after a level that fixes nothing new is `min(θ/d, largest rc below θ)`;
`d` was hard-coded 2, now `--theta-divisor` (e7fec6a4, default unchanged). D&W
(JAIR 2024) divide by 10, toulbar2 uses at most ~20 thresholds from a histogram
of the cost values and then halves. The JSON now also reports `last_run_end`:
why the last run of the schedule ended. Slurm job 2397591, run
`vac-theta-20261014-180910-e7fec6a4-dirty`: the 1189 MSE18 instances that fit
in 24 GB (`experiments/2026-10-baselines/mse18-fits.txt`, converted by
`wcnf2lp.py`), default and `--pure-lp`, d ∈ {2, 4, 8, 16} with restarts and
d ∈ {2, 8} without, 900 s each. Summary:
`experiments/2026-10-baselines/theta-summary.py`.

| default mode | killed | =LP | Σ time (s) | median s | median levels |
|---|---:|---:|---:|---:|---:|
| d2 | 33 | 577 | 41,854 | 0.94 | 8 |
| d4 | 33 | 571 | 41,075 | 0.93 | 6 |
| d8 | 31 | 575 | 40,384 | 0.91 | 6 |
| d16 | 30 | 579 | 41,070 | 0.92 | 6 |
| d2, no restart | 31 | 577 | 39,180 | 0.90 | 5 |
| d8, no restart | 28 | 574 | 38,627 | 0.89 | 4 |

`--pure-lp` behaves the same way.

- **The divisor matters little here.** d8 against d2: wall time ×0.93
  (geometric mean over instances both finish), 2 fewer timeouts. The bound
  reaches a different fixpoint: 192 up, 152 down, median ±0.4–0.5 % of the LP
  optimum, up to ~20 %. d16 is no better than d8. The time is in the
  iterations within a level, not in the number of levels.
- **The timeouts are not restarts.** 28–33 of the 31–37 killed runs, depending
  on configuration, are still in the first run of the schedule (restarts
  counted from θ rising in the `--verb` trace). They are slow levels, ~1000
  iterations each on causal-discovery (causal_Voting).
- **Restarts cost ~11 % here and gain little.** No restart: time ×0.89; the
  bound falls on 56 instances, median 0.01 % of the LP, up to 32 %. This
  matches the MaxSAT 2024 result above (median relative gain 7e-8), while
  PB25, the RoundingSat dumps and WCSP showed real gains, so restarts stay on.
- How the last run ended (default, d2): no rc left below θ 668, θ below the
  tolerance 320, tolerance stop 122, abandoned restart 38 (3 at d8), cap 4.

**Open:** d8 is worth a measurement on the other corpora (PB25, RoundingSat
dumps, evalgm WCSP) before changing the default; MaxSAT alone cannot decide it.

### Default against `--pure-lp` on MSE18: queue order, not stranded cost (2026-10-14, resolved 2026-10-17)

Same run, d2, both finished: default is higher on 109 instances (median
+0.89 % of the LP optimum), pure LP on 90 (median 0.16 %). On aggregate default
wins, but pure LP reaches the LP optimum more often (593 against 577); the
largest family where it does is rna-alignment (pure = LP, default 2–5 % below).
On `rna-alignment-random-dif-10` (LP 300; `experiments/2026-10-baselines/default-vs-pure`):

| variant | bound, 6 row orders |
|---|---|
| pure LP, original | 300 every time |
| default, original (closure folded) | 288–295 |
| both modes, hard-clause unit propagation substituted (467 vars) | 297–299.5 |

Neither nested rows nor the pure-LP enqueue rule explains it.

**Resolved (2026-10-15): it is queue order, not lost cost.**

- The dual is exact. The default run's final multipliers, evaluated on the LP
  reduced by its closure (467 variables, all at 0), give exactly 292. The
  "69.5 units on the excluded side" were stale reduced costs on fixed
  columns: 127 of them do not satisfy dual feasibility, because a folded
  column's reduced cost is not maintained. They are not lost bound; that
  reading was wrong.
- 292 is a genuine fixpoint: solving again from it, with replay on or off,
  finds nothing.
- Substituting the closure outside the solver while keeping every row and
  column id (`experiments/2026-10-baselines/default-vs-pure`, scratch script
  `subst.py`) gives 297, not 292. The two runs agree for 32 steps, then the
  first conflict found differs.
- The cause is the enqueue scan: a row with crisp entries folded out and free
  entries left (`is_partial_crisp`) is enqueued on every pass, in id order,
  ahead of the seeded rows. This was inherited from the pre-fold scan, which
  enqueued any row with a fixed entry (c32c5762 kept it bit-identical). With
  that enqueue disabled, the original instance follows the substituted
  instance's trajectory step for step and reaches 297.
- On rna10 the forced enqueue costs bound in every row order tried: default
  288–295, without it 298.5–299.5, `--pure-lp` 300 (6 shuffles).
- But it is not a general loss. On 40 MSE18 instances where default and pure
  differ (sequential, local), disabling it raises 16 bounds (median 0.16 %)
  and lowers 12 (median 0.59 %); against `--pure-lp` it is higher on 23,
  lower on 13. It is an ordering heuristic.
- Open: the field's comment says the forced enqueue is needed because the
  knapsack's reduced-cost forcing "can fire from rc drift" with no seed. If
  so, a row with no crisp entries could miss the same forcing; if not, the
  enqueue is wasted work. Not yet checked. Also open: why `--pure-lp`, whose
  directions go through the hard rows, reaches the LP optimum more often.
- `--no-replay` also moves rna10 (default 299, pure 300), another order
  effect.

**Rows woken by reduced-cost change (2026-10-17).** The rule was wrong in both
directions. A row's knapsack can force with nothing fixed in it once its
reduced costs or theta move (`x+y+z ≥ 2` with every reduced cost in
`(θ/2, θ)`), so a row with no seed and no closure literal could be missed, while
a row with a closure literal was re-run every pass whether anything had changed
or not. The scan now schedules rows holding a seed plus rows not known quiet
(ALGORITHM.md §7.2): a row becomes quiet when it runs with only closure literals
fixed and deduces nothing; the last direction's variables and multipliers wake
their rows; theta, closure and fold changes wake all rows. `is_partial_crisp`
is gone. Experiments in `experiments/2026-10-quiet-rows`.

- rna10: original and id-preserving substituted copy now agree (299). Six row
  orders: default 299–300 (was 288–295); `--pure-lp` 298.5–300 (was always
  300), since pure LP now also checks rows without a seed.
- 40 MSE18 instances (above): default 20 up (median +0.70 %), 12 down
  (median −2.1 %), 8 equal; `--pure-lp` 17 up, 14 down, 9 equal.
- The large drops are row-order luck, not missed rows. causal-discovery
  `Meta_7_528` drops 1008 → 919 and tcp `students_91_it_3` 1596 → 1508, in
  both modes. Scheduling *every* row every pass does worse still (819, 1501),
  and `--no-knapsack` gives the same two bounds as with it, so it is the
  position of already-queued rows, not deductions. Over six row orders:
  causal 894–1162 (old) against 1026–1333 (new), tcp 1594.0–1596.4 against
  1593.7–1595.9.
- Regression: 7 of 11 rows move on each backend (af-synthesis 10.78 → 10.97,
  kemeny 421.63 → 422.33, problem.lp's `--upper-bound` rows by < 0.03 %);
  re-pinned. Oracle fixture `ept-overflow.lp` 22700 → 22200. VeriPB verifies
  all seven moved dyadic rows. The three problem.lp rows needed a fix to the
  proof first: the emitter wrote a `pol` per reduced-cost fixing, each
  flooring every other column (~210k terms, 3.5 MB), so `--upper-bound 148000`
  passed 68 GB unfinished. One `pol` per group plus a `rup` per fixing gives
  98 MB, checked in 254 s (5.7 GB); 150000 and 200000 give 54 MB and 21 MB.
- On the PB instance `-BA_RDC4…newVersion` the default run takes 161M ticks
  against 781M.
- Cluster, e63c5fd4 against e36eeb0c on the same node (wall time on runs
  ≥ 1 s where both finished; bounds up/down/equal):

  | corpus | mode | up | down | equal | time new/old (geomean) | ticks |
  |---|---|---:|---:|---:|---:|---:|
  | MSE18 (1189, 900 s) | default | 157 | 216 | 780 | 1.13 | 0.99 |
  | | pure-lp | 151 | 235 | 764 | 1.19 | 1.00 |
  | | cut | 134 | 127 | 897 | 1.07 | 0.98 |
  | PB25+MSE24 (923, 600 s) | default | 112 | 190 | 611 | 1.21 | 0.97 |
  | | pure-lp | 112 | 196 | 604 | 1.20 | 0.97 |
  | | cut | 104 | 143 | 655 | 1.12 | 0.97 |
  | evalgm (2581, 600 s) | default | 1 | 0 | 2504 | 0.97 | 1.00 |
  | | pure-lp | 1 | 1 | 2489 | 0.95 | 1.00 |
  | | cut | 98 | 54 | 2209 | 0.99 | 1.00 |

  Median moves are under 1 % each way; the largest are order luck again
  (mod008 57.65 → 0.20 in default, back to 57.02 after the fix below). The
  time ratio over the tick ratio was a systematic 1.14 (median, MSE18 and
  PB). Three costs, found by profiling hailfinder, cluster-expansion IS15 and
  mod008 against the old build and counting propagator calls per kind:
  1. A row woken by a reduced-cost change reran bound consistency on both
     sides before its knapsack, though bound consistency reads no reduced
     cost (IS15: 37.0M calls against 9.9M).
  2. A theta change emptied the quiet set, so every row was offered to the
     knapsack at every theta level, nearly all to be rejected by the witness
     pre-pass (hailfinder: 20.9M knapsack calls against 8.7K, no forcings).
  3. The scan walked each bound-quiet row for a seed with a `crisp_set` load
     per entry.
  Fix (39f1de20): bound-consistency quietness is a separate set that only a
  closure or fold change empties; a seedless row with quiet bound consistency
  goes to the knapsack level alone, and is marked quiet at the scan when its
  cached witness holds; seeded rows are stamped from the seeds' columns.
  Locally (`taskset`, one run each): IS15 9.0 → 5.7 s (old build 5.6),
  hailfinder 1.63 → 1.39 s (1.28), mod008 6.2 → 0.21 s (1.9). The seven
  regression rows moved again (af 10.80, kemeny 421.63, problem.lp ub rows
  within 0.003 %), all VeriPB-verified and re-pinned. Cluster rerun against
  the same old build: jobs 2452246 (MSE18), 2452332 (PB25+MSE24) and 2452420
  (evalgm).
- Rerun, 39f1de20 against e36eeb0c:

  | corpus | mode | up | down | equal | time | ticks |
  |---|---|---:|---:|---:|---:|---:|
  | MSE18 | default | 139 | 106 | 904 | 1.06 | 0.91 |
  | | pure-lp | 110 | 101 | 938 | 1.07 | 0.89 |
  | | cut | 133 | 112 | 918 | 1.04 | 0.98 |
  | PB25+MSE24 | default | 103 | 93 | 723 | 1.08 | 0.89 |
  | | pure-lp | 96 | 77 | 746 | 1.09 | 0.89 |
  | | cut | 91 | 142 | 666 | 1.13 | 0.99 |
  | evalgm | default | 2 | 1 | 2501 | 1.10 | 1.00 |
  | | pure-lp | 0 | 1 | 2489 | 1.07 | 1.00 |
  | | cut | 54 | 107 | 2198 | 1.01 | 1.02 |

  Why ticks missed it. Per instance, tick and time ratios correlate at
  0.95–0.99 in log space on MSE18 and PB, so the large blow-ups did show in
  ticks; they come with moved bounds in both directions and cancel in the
  geomean. What ticks miss is a uniform 1.10–1.25 in time over ticks, from
  three sources:
  1. The old build overcharged its row probe: on IS15 its scan reads 0.68
     ns/tick, and charged 2.06G ticks where the new one charges 0.91G for the
     same 1.4 s. Part of the ratio is the old build's overcharge, not new cost.
  2. evalgm (bounds unchanged, 1.10× time): the seed marking walked the whole
     trail above the closure, uncharged. On gm166 (GeomSurf-7) that is 330M
     seeds whose columns hold 3.8M row entries; most seeds are table
     indicators in no row. The scan went from 0.25 to 1.42 s on the same
     ticks.
  3. Cut mode: every learned row refolds and invalidates the virtual base,
     which 39f1de20 read as a closure change and so emptied `quiet.bc`; every
     row then reran bound consistency, none able to force. On synplicate
     (arity5, size 7) that is 104.7G instructions against 75.0G.
  Fix: choose per pass between marking from the seeds' columns (when seeds ≤
  folded nnz) and probing a bound-quiet row for a fixed entry; charge each
  for what it walks (`ENQUEUE_SEED_ALPHA`, `ENQUEUE_MARK_ALPHA`,
  `ENQUEUE_ROW_ALPHA`). Empty `quiet.bc` only when the closure grows: the closure
  is at a bound-consistency fixpoint, and an added row starts outside the
  set. A cross-check build asserting probe = marking on every row passed 21
  runs (WCSP, MaxSAT, PB, all three modes). `taskset` cycles, quiet machine:
  gm166 7.82G (old build) / 8.96G (39f1de20) / 7.5–7.7G (fix); 1HZ5 44.6G /
  51.5G / 43.2G; synplicate cut 22.3–22.6G / ~28G / 23.3–23.8G; IS15 17.1G /
  — / 17.8G. The rest on synplicate is the witness test at the scan: 13.3M
  tests at ~80 cycles, mostly cache misses. That is the cost of offering
  rows whose reduced costs moved, and is priced at about a third of it
  (`ENQUEUE_WITNESS_ALPHA` = 4). Dyadic regression unchanged; the three
  problem.lp ub rows moved on the oracle (147895.66 → 147895.78,
  147905.01 → 147904.20, 147924.86 → 147924.97), VeriPB-verified and
  re-pinned.
- Rerun, 7085cb38 against e36eeb0c (time / ticks; equal-bound time in
  brackets):

  | corpus | default | pure-lp | cut |
  |---|---|---|---|
  | MSE18 | 1.056 / 0.91 (1.066) | 1.053 / 0.90 (1.081) | 1.012 / 0.96 (1.013) |
  | PB25+MSE24 | 1.075 / 0.90 (1.071) | 1.084 / 0.89 (1.042) | 1.066 / 0.95 (1.039) |
  | evalgm | 0.951 / 1.00 | 0.944 / 1.00 | 0.987 / 1.01 |

  evalgm and MSE18 cut are fixed. What is left is systematic on instances
  whose bound did not move, so it is cost, not trajectory. Two causes:
  1. Pure-LP: there is no closure, so the literals unit rows force are
     forced again every pass, and every row holding one never runs with
     nothing fixed and never joins `quiet.bc`. All of them were scheduled
     every pass: on vpa-UAutomizer_invert_string 70M bound-consistency calls
     against 1.3M (8.74G cycles against 5.09G, same ticks). The pure-LP
     redundancy test is exact on the empty trail, so it now replaces
     `quiet.bc` in that mode: 5.58G.
  2. Default: the scan's witness test ran on every row offered to its
     knapsack alone, though most passes end in a conflict at bound
     consistency and never reach the knapsack level. Rows that never
     reached it have no witness, so they failed the test, stayed not quiet,
     and were tested again on the next pass (mancoosi i3000-73: 29K tests per
     pass, 98 % failed, 23.5M offers queued against 76K knapsack runs). The
     scan now only lists those rows; the test and the offer run once the
     queue drains without a conflict. mancoosi 11.42G (old build) / 12.07G
     / 11.60G. On correlation-clustering Protein2 (30.3G / 32.3G) passes do
     drain and the witness tests are 7.8 % of cycles: that is the cost of
     offering rows whose reduced costs moved.
  Regression unchanged on both backends.
- Rerun, 46693541 against e36eeb0c (time; equal-bound bounds now match in
  pure-LP almost everywhere): MSE18 1.058 / 1.059 / 1.020, PB25+MSE24 1.094 /
  1.092 / 1.062, evalgm 0.958 / 0.949 / 0.990 (default / pure-lp / cut). What
  is left is the scan's per-row cost: on mancoosi (98K rows) the knapsack
  offers cost about 2 ms, and the scan visits every row every pass. That cost
  is instructions, not memory: the extra 2.71G instructions took 0.58G cycles
  (IPC ≈ 4.7) over SOA arrays read in order, about 25 bytes a row. A row is
  skipped only when every test says so, so every row pays for all of them.
- Bitset scan (2026-10-18). The scan now walks, a word at a time, the union of
  three bitsets (`fixedbitset`): rows pending (a superset of those not quiet
  in both senses: a row enters on a wake, an emptied set or when added, and
  leaves when the scan finds it quiet), rows with a `≤` side inside the theta
  level, and the pass's seeded rows. Probe mode (seeds > folded nnz) still
  visits every row. A theta change no longer empties the knapsack quiet set:
  a row enters it only when its knapsack is inert at every theta (step zero,
  fully fixed, or the witness holds).

  Tried with it and rejected: a per-row activation threshold, `max(step,
  step·residual)`, below which theta would let the knapsack force or
  conflict, so a theta change would recheck only rows with a finite
  threshold. With the bitset scan it changed nothing: instructions equal to
  the any-theta set on 8 of 10 runs, +0.04G on the other two. Dropped.

  `taskset` on one P-core, G cycles / G instructions, bounds identical
  across the three new builds:

  | run | e36eeb0c | 46693541 | threshold, row scan | bitset + threshold | bitset |
  |---|---|---|---|---|---|
  | rbcl 00906 default | 11.63 / 30.30 | 12.20 / 33.01 | 12.29 / 33.54 | 12.52 / 32.88 | 12.91 / 32.88 |
  | mancoosi 00479 default | 31.43 / 59.20 | 31.26 / 61.48 | 32.54 / 62.44 | 30.70 / 51.00 | 30.73 / 51.00 |
  | 00588 default | 106.80 / 226.96 | 107.18 / 243.63 | 108.87 / 247.74 | 108.70 / 244.30 | 109.59 / 244.34 |
  | 00468 default | 6.59 / 17.51 | 8.40 / 23.47 | 8.49 / 22.51 | 7.75 / 19.10 | 7.69 / 19.10 |
  | 00468 pure-lp | 10.43 / 28.87 | 11.25 / 31.08 | 11.50 / 30.30 | 10.81 / 26.12 | 11.29 / 26.12 |
  | 00475 pure-lp | 10.18 / 36.55 | 10.46 / 38.08 | 10.84 / 38.10 | 10.59 / 35.58 | 10.51 / 35.58 |
  | 00644 pure-lp | 12.53 / 34.22 | 13.39 / 36.95 | 13.12 / 35.74 | 12.59 / 30.22 | 12.75 / 30.22 |
  | 00907 pure-lp | 12.56 / 32.48 | 12.99 / 34.39 | 12.73 / 34.96 | 13.36 / 34.32 | 13.18 / 34.32 |
  | vpa pure-lp | 5.11 / 22.80 | 4.71 / 21.82 | 4.89 / 22.47 | 4.85 / 21.25 | 4.82 / 21.25 |
  | 00866 cut | 48.99 / 170.18 | 50.50 / 168.53 | 50.42 / 168.99 | 48.35 / 154.03 | 48.38 / 154.04 |

  Instructions fall 2–19 % against 46693541 on 9 of 10 runs; cycles follow
  on most, and are within single-run noise (about ±3 %) on 00906 and 00907.
  Also fixed: the knapsack entry point did not reset the flag that marks a
  row inert, so a call could inherit the previous call's mark. Regression
  unchanged on both backends.
- Rerun, 144c0020 against e36eeb0c (time, runs ≥ 1 s; equal-bound time in
  brackets):

  | corpus | default | pure-lp | cut |
  |---|---|---|---|
  | MSE18 | 0.991 (1.022) | 1.025 (1.025) | 1.000 (1.008) |
  | PB25+MSE24 | 0.991 (1.031) | 1.026 (1.025) | 1.036 |
  | evalgm | 0.962 (0.961) | 0.946 (0.946) | 0.996 (1.007) |

  Most of the gap is gone. On PB11 mul_8_* and PB24 KE_* in pure-LP the
  bound is unchanged but the ticks are 2.6–4.5× (mul_8_13: 15.2G against
  3.3G), the same at 46693541. PB cut is driven by instances
  whose bound moved, with ticks moving alongside (PB09, hailfinder,
  Protein1).
- The pure-LP PB slowdowns were the seed marking (2026-10-18). KE_680_004
  runs the same 767 iterations on both builds; the enqueue scan took 227 ms
  against 4.8 ms. It has 83K columns and 615 rows: at each theta about 82K
  columns are fixed, so every pass walked 82K seeds and 243K column entries
  (nnz 247K) to mark all 615 rows. `seeds ≤ nnz` chose marking; probing
  would have read about one entry a row. Fix: keep a per-row seed count and
  the seeded-row set with the seed base, adjusted where a seed enters or
  leaves it (rebuild and projection patch, which already walk that column
  for the slack). The scan reads the set; the per-pass marking and the
  probe mode are gone. A cross-check build asserting the set equals the
  trail walk found no mismatch; debug builds check the counts every pass.

  `taskset` on one P-core, G cycles / G instructions (e36eeb0c / 144c0020 /
  seed counts): KE_680 pure-lp 2.03 / 3.18 / 2.23 (6.93 / 12.31 / 7.30);
  mul_8_13 pure-lp 32.3 / 45.2 / 31.9 (70.2 / 135.0 / 82.6); gm166 default
  7.74 / 7.66 / 7.11 (29.96 / 29.08 / 26.54). On the ten-run set it is at or
  below 144c0020 in instructions everywhere, and 00906, 00588 and 00907 now
  match or beat e36eeb0c in cycles. 00468 default remains 1.24× e36eeb0c
  (7.95G against 6.42G cycles), unchanged by this. That one is trajectory,
  not cost: with `--no-restart` both builds take the same cycles (6.44G /
  6.40G; instructions 15.51G / 13.75G), and the new one ends at a bound
  3.8 % higher (578.04M against 556.69M). The default run's extra time is a
  further restart (123 theta levels against 82, 301 passes against 234)
  that adds 10 to the bound.

  Bounds identical on dyadic. The oracle's three problem.lp ub rows moved:
  those runs end on the restart cap (5× the first run's ticks), and the
  repriced scan reaches it after 13 restarts instead of 16. VeriPB
  verified all three (147895.782 → 147895.782 with a different fraction,
  147904.198 → 147904.196, 147924.968 → 147924.889); re-pinned.
- Rerun, e88d54c6 (seed counts) against e36eeb0c, same layout as above:

  | corpus | default | pure-lp | cut |
  |---|---|---|---|
  | MSE18 | 0.973 (1.005) | 1.002 (1.001) | 1.002 (1.007) |
  | PB25+MSE24 | 0.967 (1.004) | 1.002 (1.003) | 1.040 (1.021) |
  | evalgm | 0.885 (0.884) | 0.876 (0.876) | 0.992 (1.003) |

  The pure-LP slowdown is gone on both MaxSAT and PB; KE_*, mul_8_* and
  optic-gen no longer head the list. evalgm gains another 8 % on default
  and pure-LP, with ticks at 0.93: the seeded-row set replaces per-pass
  marking there too. PB cut is still 1.04, mostly from moved bounds (1.084
  on those); equal-bound 1.021 against 1.011 at 144c0020, unmeasured
  locally. Bounds match 144c0020 apart from restart-capped runs (PB25
  dobutsu-shogi-master pure-LP 396.5 at e36eeb0c, 392.5 at 144c0020, 391.5
  now). Every task finished with zero status.
- Same work, slower? Restricting to runs with the same bound and identical
  iteration, conflict, learned-row, theta-level and restart counts on both
  builds, time is 1.007 / 1.000 / 1.011 (MSE18 default / pure-LP / cut) and
  1.014 / 1.003 / 1.022 (PB). The outliers are ParametricRBACMaintenance
  (1.09–1.14), PB06 wnq (1.05–1.11) and PB11 (1.12–1.13); the rest is
  noise. On RBAC 0.1_1 default, one P-core, G cycles / G instructions:
  e36eeb0c 222 / 603, e63c5fd4 231 / 637, 39f1de20 247 / 650, 7085cb38
  262 / 658, 46693541 252 / 654, 144c0020 254 / 645, ce3a7163 242 / 624
  (single runs, about ±4 %). All but e63c5fd4 run the same 753 iterations
  and 948M propagator calls, so it is per-call cost, about 20 instructions
  a call, and it arrived with the separate bound-consistency quiet set.
  Counting the post-call quiet check: 934M calls reach the root-slack
  comparison, 7.3M pass it, 2.1M add a mark. Two fixes tried and reverted,
  both bit-identical and no faster: testing for a missing mark before the
  comparison (277G cycles, 647G instructions) and testing `pending` first
  (253G / 626G). ~~The line profile that put 5 % on that comparison was skid
  from the call's return.~~ Wrong: a precise (`cycles:pp`) profile puts the
  cost on that comparison after all, and so does PEBS
  `mem_load_retired.l2_miss/pp`: reading `lhs_max` and `lhs_min` of the root
  slack, two cold constraint-indexed arrays, missed L2 about 190M times.
- Fix, retained: compare the activity range `lhs_max − lhs_min` (wrapping)
  with a snapshot of the root's. Fixing a variable only shrinks the range, so
  it is equal exactly when both sides are (`RootSlack::matches`, debug-checked
  against the two-sided test). One cold array instead of two. The snapshot is
  taken in full after a fresh root closure, extended for added rows, and
  patched per column entry when the closure grows (`ROOT_RANGE_ALPHA`,
  `ROOT_RANGE_PATCH_ALPHA`, uncalibrated); a refold leaves every range alone.
  The range load now misses about 14M times. Bit-identical: same trajectory
  and propagator calls everywhere measured, both regression manifests
  unchanged.
- Rejected on the way: (a) testing `pending` first, or the missing mark
  first (above); (b) checking only rows the enqueue scan scheduled (L2 1.80G
  on RBAC, the best) — inexact, since replay and slack-form rows call rows
  the scan did not schedule with the slack still at the root, and the debug
  check fired in `pure_lp_box_pinned_excess_dual_is_reconstructed`;
  (c) a first range build that hoisted the `!vbase_valid` test above
  `rebuild_virtual_base`. In the old code that test came after the rebuild,
  which sets the flag, so it was dead and only a grown closure cleared the
  knapsack quiet set; hoisting it cleared the set on every refold, one per
  learned row in cut mode, and 00866 cut's enqueue scan went from 25M to
  397M ticks (+16 % ticks, +11 % instructions). ALGORITHM.md §7.2 had
  described the dead behaviour ("a change of … the folded matrix makes every
  row not quiet") and is corrected.
- Result, single runs on one P-core against ce3a7163 (G cycles): neutral or
  better on the ten-run set (00866 cut 48.5 → 49.0, 154.0 → 154.1 G
  instructions, +0.05 % ticks). RBAC 0.1_1 default, three interleaved
  repeats, G cycles / G instructions / G L2 misses: e36eeb0c 224.6 / 602.6 /
  1.711, ce3a7163 245.3 / 624.1 / 1.978, now 244.1 / 618.1 / 1.965 —
  so +8.7 % against e36eeb0c remains. Re-taking the full range after each
  refold (one extra 2.08M-row pass on RBAC, identical work) gives 241 /
  618.1 / 1.857, but the 100M misses it saves are on the propagation
  queue's per-row word at pop, not on anything this change reads: memory
  placement, not work. Not adopted, since on 00866 cut it would cost 87
  full passes (4.5 % of ticks).
- The queue's stale counts. The misses that placement moved are
  `PropQueue::dequeue` reading `stale[index]`, a 4-byte word per propagator
  (5 per row on RBAC: 10.4M, 41.6 MB), at every pop. Few propagators have a
  stale count at a time (RBAC at most 153K, 1.5 %; 00588 2.9K; 00475
  pure-LP 77K, 4.4 %), but 33–97 % of pops happen while some do, so a
  global "none outstanding" gate is useless. Kept: one bit per propagator,
  set while its count is nonzero, read before `stale` (a 32nd of its size;
  `clear` zeroes only the words it set). LLVM keeps the bounds check on
  the bit load, so it is read unchecked — the solver's first `unsafe`,
  justified in place. RBAC, three interleaved repeats, G cycles / G
  instructions / G L2 misses: HEAD 250.1 / 618.1 / 1.951, `FixedBitSet`
  243.4 / 664.4 / 1.835, checked 244.5 / 664.2 / 1.829, unchecked 241.5 /
  660.2 / 1.792. Ten-run set with `FixedBitSet`: 0.966–1.033, geometric
  mean 0.997 (single runs, noise). Rejected: packing membership and the
  count into one `u32` per propagator (RBAC 257.4, 00479 default 1.255×):
  the 4-byte membership word costs `enqueue` and `contains` more than the
  shared line saves at pop. Roaring was not tried: at 0.2–4 % density it
  would be array containers, a binary search per pop.
- Rerun, e0903523 (range check + queue bitset) against e36eeb0c, same
  layout as above (2026-10-19). sbatch was down, so the tasks ran through
  `srun` from a driver on the login node (`QOSMaxMemoryPerUser` held it to
  about 50 at once); every task finished with zero status:

  | corpus | default | pure-lp | cut |
  |---|---|---|---|
  | MSE18 | 0.988 (1.016) | 1.025 (1.024) | 1.003 (1.016) |
  | PB25+MSE24 | 0.982 (1.011) | 1.017 (1.016) | 1.038 (1.019) |
  | evalgm | 0.875 (0.874) | 0.883 (0.876) | 0.969 (0.988) |

  Brackets: same-trajectory runs (bound and iteration, conflict,
  learned-row, theta-level and restart counts equal). Bounds and
  trajectories equal the e88d54c6 run apart from 1–14 runs per
  configuration, which end on a tick cap (the range upkeep is charged).
  Both builds ran 1.10–1.35× slower than in that run, so only ratios
  compare. Per instance, new/base rose by 1.008–1.014 on MSE18 and PB
  default and cut and by 1.018–1.025 on pure-LP, across most families and
  hosts; evalgm is unchanged (0.994–1.008). Locally, one P-core, on four
  of the MSE18 pure-LP instances whose ratio rose most, converted and run
  as the runner does (`cycles-20261019-mse18-*.txt`), G cycles, ce3a7163 /
  4733e871 / e0903523 (three runs each): cluster-expansion IS4 33.6 / 33.4
  / 33.4, bcp-fir08 34.5 / 35.5 / 35.3; and ce3a7163 / e0903523 (two runs):
  mul_8_13 32.4 / 32.4, vpa LeeJones 32.3 / 32.1. The bitset adds
  instructions (+1–6 %, bcp-fir 85.8 → 90.9 G) with no cycle cost;
  bcp-fir's +3 % at 4733e871 is in cycles only (instructions +0.3 %). No
  slowdown reproduces above single-run noise, so the cluster shift is not
  pinned on either change; the base runs come first in each task, up to
  15 minutes before the new ones, on nodes loaded differently from the
  e88d54c6 run.
- rna10 across the quiet-rows builds (original, then six row orders,
  `experiments/2026-10-baselines/default-vs-pure/shuf`): e36eeb0c default
  292, 288–295, pure LP 300 always; e63c5fd4 default 299, 299–300, pure LP
  298.5–300; 39f1de20 and every build since (through e0903523) default
  297, 298.5–299.5, pure LP 300 always. The separate bound-consistency
  quiet set (39f1de20) moved it from 299 to 297 on the original order and
  gave pure LP back its 300; nothing after it changed a bound. The copy
  with the hard-clause closure substituted gives 297 in both modes.
- **Run order on the cluster (2026-10-19).** The same e0903523 binary rerun
  with each configuration's new run first and base right after
  (`grid-quiet-pairs.tsv`): same-trajectory new/base MSE18 1.035 / 1.030 /
  1.031, PB+MSE24 1.040 / 1.024 / 1.035, evalgm 0.925 / 0.885 / 1.015
  (default / pure LP / cut), against 1.016 / 1.024 / 1.016, 1.011 / 1.016 /
  1.019 and 0.874 / 0.876 / 0.988 with base first. Bounds and trajectories
  identical to the earlier run. The second run of a pair gains 1–5 %;
  averaged over both orders e0903523 is ~2.5 % slower than e36eeb0c on
  MSE18 and PB. The local "no slowdown" above was too few runs: e36eeb0c
  itself varied 10–16 % between two runs. Twelve interleaved runs per build
  (`cycles-20261019-interleave.txt`, order rotated) give e0903523/e36eeb0c
  1.022 on aes-mul_8_13 and 1.045 on bcp-fir08, minima within 0.2 % of the
  medians.
- **Where the instructions went.** On aes-mul_8_13, +14 G instructions
  (70.2 → 84.2 G): +9.3 G in the seed-base rebuild, which since
  7085cb38/144c0020 walked every seeded column a second time to keep a
  per-row seed count; +1.5 G in `PropQueue::dequeue`, no longer inlined
  after the stale-count bitset. Fixed by finding the seeded rows from the
  activity ranges (a seed always narrows its rows' ranges, so a row is
  seeded iff its seed-base range is narrower than the root's; 96a42f6d) and
  by forcing the pop inline with the stale skip in a cold function
  (c324af25). Cycles against e36eeb0c, interleaved
  (`cycles-20261019-qinl.txt`): aes-mul_8_13 1.022 → 0.945, bcp-fir08 1.045
  → 1.034, ParametricRBAC 0.1_1 (default) 1.044 → 1.027 (instructions 603 /
  660 / 617 G). What remains on RBAC and bcp-fir is not yet located.
- **Restart wake (ea15f984, found by review).** A projection whose gain was
  within the tolerance ended the run before the seed-base update, which is
  where its rows leave the knapsack quiet set, and a restart keeps that
  set. On the 253 PB+MSE24 runs under 30 s that end a run this way, 251
  bounds are unchanged and 2 rise by 1e-4 (PB24-opm2-z7-s2).
- **Calibration (2026-10-19, 263804d4, 30G ticks, `calib/263804d4.txt`).**
  The solver used to hold its trace in memory (scen08 at 30G: 10 GB); it
  now writes it a chunk at a time (263804d4). Traced ns/tick: problem.lp
  1.197, 505 1.743, graph06 1.441, scen06 1.257, graph11 1.450, scen08
  1.575, scen07 1.321, aes-mul_8_13 2.534, bcp-fir08 4.625, RBAC 0.1_1
  4.509 — 3.9×. The traced rate overstates event-dense runs: RBAC writes
  0.05 events per tick, eight times the WCSPs. Untraced cycles per tick
  (`calib/rate-untraced.txt`), e36eeb0c → 263804d4: problem.lp 3.93 →
  4.24, the CELAR instances within ±2 %, aes-mul_8_13 9.28 → 8.52, bcp-fir08
  7.01 → 8.11, RBAC 6.03 → 9.40. The untraced spread is 2.2× (2.4× before),
  inside the 3× band, so no constant is re-priced. RBAC's rate rose 56 %
  because its ticks fell 28 % at nearly the same cycles: the rows the quiet
  sets skip were charged a full propagation each but cost little time, so
  e36eeb0c over-charged RBAC (6.0 against 4–5 elsewhere) more than
  263804d4 under-charges it.
- **RBAC's remaining 3 %** (cycles 231.2 → 238.5 G, `misses-rbac.sh`) is
  all in `propagate_bounds_side`: 7.5 G fewer instructions, 4.3 G more
  cycles, the same hot instructions. L1 load misses +11 % (4.39 → 4.89 G),
  L2 misses +5 %, branch misses +19 %. The queue, rebuild, witness and
  split changes net to zero in cycles (83.2 → 82.8 G). What remains is the
  cache footprint of the per-row quiet state, not a code path.
- **Both orders, 2b5af97a against e36eeb0c (2026-10-19).** Six jobs, each
  corpus once with new first and once with base first
  (`cluster/deploy-2b5af97a.sh`); every task finished with zero status.
  Same-trajectory new/base, geometric mean of the two orders (new first,
  base first in brackets):

  | corpus | default | pure-lp | cut |
  |---|---|---|---|
  | MSE18 | 1.000 (1.004, 0.995) | 1.009 (1.010, 1.008) | 1.007 (1.006, 1.009) |
  | PB25+MSE24 | 0.995 (1.009, 0.981) | 0.994 (0.993, 0.995) | 1.005 (1.006, 1.004) |
  | evalgm | 0.911 (0.931, 0.892) | 0.874 (0.869, 0.879) | 1.002 (1.005, 0.999) |

  The ~2.5 % slowdown of e0903523 on MSE18 and PB is gone; pure LP keeps
  about 1 % on MSE18. On the runs whose trajectory differs (any bound or
  counter unequal), bounds move both ways: PB+MSE24 default 106 up, 90
  down; cut 74 / 62; MSE18 default 139 / 107, cut 108 / 69; evalgm cut 87
  / 23; elsewhere under 10. Median relative change 2–10e-3 either way, the
  largest moves on the same families (dalculus, causal discovery). Where
  the bound falls the run ends early (time 0.80–0.87); where it rises,
  default takes the same time (1.00 both corpora, averaged over orders)
  and cut takes longer (PB 1.19, MSE18 1.22, evalgm 1.03). So on MaxSAT
  and PB the quiet sets do not reach higher bounds sooner; they reach
  different fixpoints. The longer cut runs are more iterations, not slower
  ones: on runs whose bound rose (over 0.05 s, both orders), time per
  iteration is 0.95 (PB), 1.00 (MSE18), 0.97 (evalgm) at 1.27 / 1.20 / 1.06×
  the iterations and up to 1.46× the conflicts; default 0.91–0.96.
- **The raised bounds are VeriPB-clean (2026-10-19).** All 524 (default 247,
  pure-lp 8, cut 269; `experiments/2026-10-quiet-rows/certify/`, runs
  `certify-raised-*` and `certify-rerun-*`) re-solved with `--prooflog` and
  checked: every one `s VERIFIED`, the verified bound ⌈δ_∅⌉, and δ_∅ equal to
  the sweep's (`check.py`). Five MSE18 instances first hit the 15 GB limit
  (cut, 17–21 GB needed) or the 1800 s check (pa-1 default, 2380 s) and
  passed on rerun with 32 GB / a 3 h check.
- **Tests, and what they found (2026-10-20, ad94c0b9;
  `experiments/2026-10-quiet-rows/test-search/`).**
  - A row woken by a reduced-cost change with no seed and nothing fixed in
    it deduces rarely: an instrumented build saw it on 1 of 160 small PB and
    MaxSAT instances (linearized pebbling, 35 times), and both builds reached
    the same bound there. A missed deduction returns one theta level lower,
    once the row's literals become seeds, so final bounds do not show it.
  - The fold/substitute agreement does show: a 4-row instance (in
    `integration_tests.rs`) stops at 9 folded and 10 substituted on
    e36eeb0c, 9 and 9 on e63c5fd4, 10 and 10 at HEAD.
  - "Ignoring the quiet sets changes only ticks" is false: 47 of 1500 random
    instances differ (bounds both ways). It is queue order, not a quiet row
    deducing: a shadow build that keeps the sets but ignores them found no
    quiet row deducing once `≤` sides (scheduled each pass anyway) and
    slack bounds on the trail (cutting-planes mode) are excluded. That check
    is now a debug assertion under `--no-quiet-rows`. It catches the
    projection wake removed (the test's 3-row instance; pebbling) but not
    the restart wake (ea15f984) removed: 0 of 12 000 random instances at
    four tolerances.
  - Found on the way: conflict analysis's count of nonzero row multipliers
    underflowed (a0fa80a5; a diagnostic only). The oracle backend with
    `--cut-mode always` on `ept-overflow.lp` tripped the EPT-abandon
    assertion ("did not newly block any introducing constraint"); fixed
    below.
- **Slack rows let blocked rows into directions (2026-10-20, b0ebeb42,
  594f10b6; `experiments/2026-10-quiet-rows/{ept-abandon,gneg}/`).**
  - The abandon: learned row C181's slack form reads the slacks of C178 and
    C119 at their `≤`-side allowance (0 inside the level), so its conflict
    is explained by `k·S − g·C178 − g·C119`. A projection abandoned for
    C178's columns blocked C178, but the instance checked only its own row,
    read the allowance again, rebuilt the identical direction, and nothing
    was left to block. A blocked row's slack is now read at the bound its
    literals imply. PB25 cut mode: bit-identical, ticks included.
  - Same reasoning, `g_i < 0`: the implied lower bound was clamped at 0, but
    `s_i ≥ 0` is row `i`'s own `≥` side, so reading 0 above what the literals
    imply used the row without putting it in the explanation (`k·S` alone
    need not be violated). Unclamped, the bit is set and the row added. Cut
    mode: PB25 412/413 identical, fir07_trarea_ac −0.15 (same ⌈δ_∅⌉); MaxSAT
    2024 508/510 identical, css-refactoring_wt-archlinux +53.7,
    upgradeability_wt-rand653_l2 +146. All three VeriPB-verified. The case
    is rare: slack forms with negative slack coefficients are few.
- **Random instances under debug assertions (2026-10-20, 7ff0f036).**
  `scripts/random_debug.py` with the `release-debug` profile, now a scheduled
  CI job. Its first 10 minutes (1467 instances × 9 flag sets × 2 backends)
  found, all under `--pure-lp`: an `i64` overflow in the representable-step
  search's midpoint (b0e04d63; release builds wrapped to a negative probe),
  and no termination on LP-infeasible instances. The latter is F∅IC:
  coordinate ascent on an unbounded dual. On a 4-column instance the dual
  cycles with period 4 rounds, the row multipliers advancing by the same
  `Δy` each cycle (δ_∅ +40), the column reduced costs repeating except one
  that grows; that `Δy` is a Farkas ray of the box-constrained LP
  (`Δyᵀb − Σ_j max((ΔyᵀA)_j, 0) > 0`). Default mode refutes these at the
  root by propagation, but LP infeasibility that propagation cannot refute
  has no stopping rule without an upper bound, so the script gives every run
  a tick budget and accepts exhausting it.
- **`expected-rational.tsv` re-pinned (2026-10-20).** The oracle's
  `problem.lp` bounds at `--upper-bound 148000` (147895.7824 → 147895.7819) and
  `200000` (147924.889 → 147924.912) moved with 96a42f6d's tick charges
  (restarts read ticks; bisected); both new bounds VeriPB-verified with the
  upper bound as an unchecked assumption. The dyadic manifest was unaffected.
- **Stopping at the objective's range (2026-10-20).** A bound above
  `U = Σ_j max(c_j, 0)` proves infeasibility (ALGORITHM.md §6.5); F∅IC and the
  VAC loop now stop there with `InfeasibilitySource::ObjectiveBox`, in every
  mode. Before building it, an experiment
  (`experiments/2026-10-quiet-rows/box-ub/`) generated 3477 LP-infeasible
  random instances. Default and cut mode never exhausted a 10^6-tick budget
  (propagation refutes them at the root). `--pure-lp` did on 169: 167 in F∅IC,
  2 in the VAC loop. The bound crossed `U` on 167 of them, at a median 1319
  ticks (p90 5830, max 59167). The other 2 approach a value below `U` (25.9
  against 27, 17.0 against 24) and still run to the budget. A snapshot test on
  F∅IC's period instead would only fire when the cycle lines up with the
  snapshots, and VAC's directions need not cycle at all, so the box test was
  preferred: the instances that matter here carry a non-trivial bound.
  With the check, all 167 stop as infeasible, and each refutation is
  VeriPB-verified (`BOUNDS INF INF`). The proof derives the lower bound as for
  a feasible run; its right-hand side exceeds its coefficient sum, so `rup >= 1`
  follows. Another 208 `--pure-lp` runs that had ended VAC-consistent, with a
  bound already above `U`, now report infeasible. On infeasible runs the
  reported bound changes when the box stops them earlier. On the rest, nothing
  moved: no VAC-consistent run changed its bound. The regression manifests
  are unchanged on both backends. One oracle fixture moved:
  `non-blocked-abandoned-ept.lp` (objective `2a`, LP-infeasible) had been
  pinned VAC-consistent at a bound converging on 4, twice its objective's
  range; it is now infeasible at 12/5.
- **The knapsack step on the cluster corpora (2026-10-20, b78b975a-dirty).**
  `default`, `--no-knapsack`, `--cut-mode always` and both together, 600 s each,
  on the LP corpus (PB + MaxSAT 2024, 923), MSE18 (1189) and evalgm WCSP
  (2581). Each corpus ran twice with the configurations in opposite orders,
  and times are the mean of the two. Converged bounds agreed between the two
  runs everywhere. Bounds are compared where all four runs finished; times
  only where one side took at least 1 s
  (`experiments/2026-10-knapsack-off/analyze.py`, `summary.txt`).

  | corpus, mode | n | bound same / on higher / off higher | ⌈bound⌉ on / off higher | time off/on (geomean) | ticks off/on |
  |---|---:|---|---|---:|---:|
  | LP, default | 920 | 899 / 17 / 4 | 10 / 2 | 0.891 | 0.966 |
  | LP, cut | 905 | 829 / 42 / 34 | 33 / 23 | 0.958 | 0.973 |
  | MSE18, default | 1150 | 1149 / 0 / 1 | 0 / 0 | 0.909 | 0.974 |
  | MSE18, cut | 1166 | 1097 / 28 / 41 | 23 / 23 | 0.962 | 0.983 |
  | WCSP, default | 2523 | 2523 / 0 / 0 | 0 / 0 | 0.989 | 1.000 |
  | WCSP, cut | 2365 | 2294 / 4 / 67 | 4 / 41 | 1.000 | 1.000 |

  In default mode the step costs about 10% of wall time on LP and MSE18 and buys
  bound only on LP. There it raises 17 bounds and lowers 4, and the largest
  gains are on PB24 pebbling (`layeredfan_up_r22_c44_a5` 1817.4 → 1956.5). On
  MSE18 it changes one bound by under 1e-4. On WCSP it is inert (ticks
  identical). In cut mode the trajectories diverge both ways, roughly evenly on
  LP and MSE18; on WCSP, turning the step off raises 67 bounds and lowers 4.
  Time ratios on single instances range from ×0.07 to ×7.6 there, which is a
  change of trajectory, not the step's own cost. Exit 134 runs (WCSP ~30 per
  config, MSE18 2) are allocation failures at the 15 GB cap, not panics.

  This contradicts "Two new corpora, and what they said about switching the
  step off" for MaxSAT 2024, which is part of the LP corpus here. On PB25 the
  two agree: 17 bounds higher with the step and 4 lower now, against 12 and 5
  then. On MaxSAT 2024 the step used to raise 43 bounds and now raises none
  (507 identical, 3 unfinished). The corpus is the same, so the code changed.
  On that section's four largest gains (af-synthesis stb_50_160_5, RBAC
  smallcomp_multiple_0.1_9, driverlog05cc, factor-size=9-P=83-Q=367), commit
  by commit (`experiments/2026-10-knapsack-off/then-and-now/`):
  - **ed3de2ec** (reading the knapsack's dual as a change to the row's
    multiplier) removes every gain: the bound with the step falls to the bound
    without it (driverlog05cc 695.8 → 657.1, factor 3.36 → 2.90, af-synthesis
    10.04 → 9.55). The 2026-09 gains came from the misread dual's trajectory,
    not from anything the knapsack deduces that bound consistency does not.
  - **e5a44635** (the `≤` side of a priced inequality) then raises both
    configurations past the old knapsack-on bound (driverlog05cc 775.8, RBAC
    60832 → 70640, factor 6.65), equal with and without the step.

  **The step is now off by default** (`--knapsack` turns it on; `--no-knapsack`
  is still accepted). The tests, the fixtures and both regression manifests
  are unchanged: no regression instance depends on the step.

  What switching it off left behind, and how it was closed:
  - Two quiet-row tests ran with the step off and so checked nothing: the
    projection-wake test now turns it on (and fails again with the wake
    removed), and the fixture sweep runs with it on and off.
  - With the step off a projection still woke the knapsack quiet set, paying
    a walk over every column it changed to schedule rows whose knapsack never
    runs. It now wakes nothing. Ticks drop; no bound in the tests or either
    manifest moved.
  - The API fuzzer never turned the step on (it was not in the API trace).
    `SetKnapsackPropagation` is now a trace action the generator emits; 10
    minutes per backend: about 88k runs, 3.0M solves, each with a
    VeriPB-checked proof, 0 failures, 15/15 action kinds.
  - No regression instance depends on the step: with `--knapsack` every row
    gives the same bound on both backends, ticks up 0.3–2 %. Added PB24
    pebbling `layeredfan_up_r22_c44_a5` (27 KB, ~1 s), pinned at 1817.4 by
    default and 1956.5 with `--knapsack` on both backends, both bounds
    VeriPB-verified.

  Untraced cycles per tick at 30G ticks on the calibration set, 4576850a
  against 263804d4 (`experiments/2026-10-knapsack-off/calib/`, one pinned
  core, load ~1): problem.lp 4.24 → 3.79, aes-mul_8_13 8.52 → 7.81,
  bcp-fir08 8.11 → 7.79, RBAC 0.1_1 9.40 → 9.90, the WCSPs within −6 %..+5 %.
  The spread is 2.6× (2.2× before), inside the 3× band, so nothing is
  re-priced.

  Guarding against the verdict flipping again: six more PB25 instances on
  which the settings disagree (three each way: domset mw19_18 / mw19_19,
  30:30:4.5, n3div36, layeredfan_down_r10, BA_RDC4 fibo 50null20) are pinned
  off and on in both manifests, all 24 bounds VeriPB-verified
  (`experiments/2026-10-knapsack-off/regression-pin2/`). The oracle cannot
  tell the settings apart on mw19_19 and BA_RDC4. Two negative bounds among
  them showed that `regression.sh` read a negative numerator as empty, so no
  negative-bound row could ever pass; fixed. The sweep is kept as a re-check
  in `recheck/` (PERF_FINDINGS item 9). The old `deploy.sh` must not be
  reused: its `-nk` side is the default now, so it would compare off with off.

## Against Dlask & Werner (JAIR 2024) on MaxSAT Evaluation 2018 (2026-10-14)

Baseline: Dlask & Werner, JAIR 80 (2024), §6, the Max-SAT instantiation,
reimplemented in f64 with no warm start (`ca-for-vac/dw-maxsat`; no authors'
code exists). The paper never says how it treated hard clauses, so two modes:
`--hard inf` (Remark 12: drop `y_c ≤ w_c`) and `--hard top` (weight `top`).
1200 MSE18 instances, cluster, one task per instance, 900 s per configuration,
24 GB. D&W and the HiGHS LP optimum: run `dw-mse18-20261014-123518-ee0cd11d-dirty`;
vac-lp: run `vac-mse18-20261014-163430-17da67f9-dirty` (after the `--pure-lp`
enqueue fix 72315244 and the parser fix 17da67f9). Summary:
`experiments/2026-10-baselines/mse18-compare.py DW_RUN VAC_RUN`.

| config | bound | at 900 s | =LP | <LP | median s | p90 s |
|---|---:|---:|---:|---:|---:|---:|
| dw-inf | 1200 | 24 | 586 | 503 | 0.61 | 20.6 |
| dw-top | 1200 | 1 | 557 | 532 | 0.36 | 6.7 |
| HiGHS (LP optimum) | 1089 | — | — | — | 12.3 | 197.6 |
| vac-lp default | 1191 | 33 | 577 | 512 | 0.92 | 24.5 |
| vac-lp `--pure-lp` | 1191 | 38 | 593 | 496 | 1.10 | 34.4 |

(=LP / <LP over instances where HiGHS finished; nobody is ever above the LP.
"At 900 s": D&W stops itself at the limit, vac-lp is killed and its bound read
from the trace.)

Pairwise, vac-lp default against dw-inf:

| outcome | count |
|---|---:|
| equal, both 0 | 243 |
| equal, nonzero | 464 |
| vac-lp higher (median 1.35 % of the LP, max 95 %) | 225 |
| dw-inf higher (median 1.11 %, max 48 %) | 259 |

- **About even.** Bounds split nearly evenly, by similar margins, because
  both stop at a VAC fixpoint, and fixpoints are not unique (the θ-divisor
  sweep above moves vac-lp's bound up or down by similar amounts). vac-lp
  wins most on bcp, af, spot5; D&W on tcp, drmx, rna, des, cluster.
  `--pure-lp` is the same (228 / 245).
- **vac-lp is a little slower:** ×1.24 wall time against dw-inf (geometric
  mean of per-instance ratios over all 1191, a run stopped at the limit
  counted at 900 s), ×1.40 for `--pure-lp`, ×3.1 against dw-top. Of vac-lp's
  33 timeouts, dw-inf also reaches the limit on 17 and converges on 16; dw-top
  converges on all 33 (median 5.5 s). vac-lp's timeouts are slow θ levels
  (see the θ divisor section). The two solvers ran in separate cluster
  jobs; the nodes are identical, so the times are comparable up to noise.
- **dw-top is faster but weaker:** 557 at the LP against 586 with `inf`;
  against vac-lp 301 lower / 215 higher. `inf` is the fair baseline.
- **Memory:** 9 instances of 17–27 M clauses run out of 24 GB in vac-lp
  (solver matrix copies); D&W does them in ~70 s.
- Integer reasoning (cuts) is where vac-lp should pull ahead; that data is
  to be collected separately.

## Against Schwing et al.'s ε-descent (dcBP) on evalgm WCSP (2026-10-15)

Baseline: Schwing et al., NIPS 2012, ε-descent on top of dcBP v1.1, with Gurobi
for the QP direction (`ca-for-vac/schwing-dcbp`; driver `dcbp-eps`). Local runs
(no Gurobi on the cluster), 300 s, one core, `ulimit -v` 12 GB, on a
115-instance sample of evalgm (`experiments/2026-10-baselines/schwing-sample.tsv`):
109 without hard tuples, 6 whose only hard costs are unary (a separate group,
capped at `top`). Instances with hard tuples of arity ≥ 2 are excluded; this
kind of solver handles them badly. vac-lp rows: `schwing-local/`
(e7fec6a4); dcBP rows: `schwing-epsrel/` (schwing-dcbp 2ed0934/6cca720).
Summary: `experiments/2026-10-baselines/schwing-aggregate.py schwing-local --dcbp schwing-epsrel`.

**ε must scale with the costs.** The paper's ε = 0.01 is effectively zero
for CVPR costs (up to 1e12 and beyond), so the first run (`schwing-local/`) was
handicapped. `--eps-rel 0.01` starts ε at 0.01·median |θ| (ε_min and the switch
gain stay absolute; scaling all three stops at a coarser precision). The median,
not the mean: CVPR Matching has 2,128 near-hard pair costs of 1e15. Against the
paper's ε it gains 3.6–5.3 % on Matching and 3.8 % on InPainting-4 (inverse),
and moves no other bound by more than 0.01 %.

No hard tuples, vac-lp default against dcBP:

| outcome | count |
|---|---:|
| equal, both 0 (57 MaxCSP, 2 CFN) | 59 |
| equal, nonzero, dcBP converged | 15 |
| equal, nonzero, dcBP at the time limit | 7 |
| vac-lp higher (median 0.27 %, max 14.4 %) | 10 |
| dcBP higher (matching1 +0.8 %, matching3 +3.6 %) | 2 |
| no comparison (a solver failed) | 16 |

- **Most ties say nothing.** 59 of the 81 ties are bound 0 on both sides; on 13
  of them dcBP was still at the time limit. Report them apart, or check whether
  the LP optimum is 0 there.
- **vac-lp is ~200× faster.** Where both converge on a nonzero bound (15
  instances), dcBP takes 210× longer (geometric mean); 532× on the bound-0 ones.
- **Where vac-lp is higher, dcBP ran out of time:** InPainting-4 inverse
  (14.4 %), CELAR graph11 (1.7 %), ObjectSeg, ProteinFolding (≤ 0.7 %).
- **dcBP wins on Matching** (matching1, matching3; matching3 within 0.13 % of
  the LP optimum 1,072,127). vac-lp is still 0.2 % higher on matching2.
- `--pure-lp` gives the same picture (82 equal, 10 higher, 2 lower).
- **Failures under 12 GB.** vac-lp aborts on 9 large CVPR instances
  (ColorSeg, PhotoMontage, MatchingStereo tsu-gm) at ~45 s. dcBP's Gurobi runs
  out of memory on 6 (BlackHole-13 ×3, ImageAlignment 350markers, family-gm,
  lake-small; deterministic on rerun) and gives no bound in 300 s on 3
  (colseg-cow3/4, pano-gm). Rerunning both solvers with a higher cap needs the
  machine quiet and sequential runs.

Hard unary group (6): equal 3; vac-lp default higher on 2 (1.2 %), lower on
giraffe K20 (−1.05 %); `--pure-lp` is higher on all three giraffes (up to
3.3 %) — the root-closure effect of the previous section.

Run history: in the first run, a laptop suspend and a lost USB Ethernet adapter
(Gurobi licence host ID) broke 16 dcBP runs, and `target/release` was rebuilt
mid-run (pure-LP rows rerun); `schwing-local/NOTES.txt` and
`schwing-epsrel/NOTES.txt` have the details.

## Queue order: seeds, random picks, and a switch on stall (2026-10-21)

BOUND_QUALITY.md §8.5, plan of 2026-10-20, item 1. Scripts, grids and summaries
in `ca-for-vac/experiments/2026-10-queue-seed/` (`FLAGS.md` there maps the old
flags to the current ones). Every comparison is against the default order (s0),
on the same binary.

**Modes.** `--queue-seed N` shuffles the rows a pass starts with, within each
queue level, per pass. `--queue-random-pick` pops a random pending row of the
lowest level instead (86081c9b). `--queue-adaptive` chooses the default or the
varied order pass by pass, by the bound each has gained per tick (decayed
average, one pass in eight explores). `--queue-vary-on-stall` runs the default
order until the restarts would end the solve, then grants one more run in the
varied order (68fd5939).

**113-instance sample, 120 s per configuration** (jobs 2604958, 2606831;
mean over instances of the change against s0, relative to max(1, |s0|), replay
on):

| mode | median seed | best seed | median above / below s0 |
|---|---:|---:|---|
| shuffle | +0.18 % | +0.56 % | 15 / 17 |
| random pick | +0.76 % | +2.17 % | 16 / 16 |
| adaptive | +0.01 % | +0.44 % | 14 / 15 |
| vary on stall | +0.21 % | +0.32 % | 11 / 0 |

- **Replay matters for the shuffle's gains.** On hailfinder s1 reaches 318 731
  with replay (20 932 iterations, 239 s) against 300 188 for s0 (2 351
  iterations, 22 s) and 274 866 without replay. The timeout is a long
  productive run, not a slower iteration (3.3 M against 3.8 M ticks per
  iteration). HiGHS: LP optimum 384 635.3 in 92 s.
- **Domset: the variation between passes helps, not a bad fixed order.** A
  fixed random row order (permuted LP file, default queue) gives 101–113, as s0
  (107); re-shuffling every pass 117–126. The default order stops after 2
  restarts, the seeded one makes up to 27. LP optimum 141.1.
- **GolombRuler a3v18-15**: 2 under every shuffle, 3–5 under random pick;
  5 is VeriPB-verified.
- **Adaptive fails where the shuffle helps most:** on domset the default
  order's early passes gain more per tick, so it keeps winning the vote.
- **Timing on the cluster is node-dependent.** CPU time is at least wall time
  (median 1.03–1.10), so the nodes are not oversubscribed, but the node types
  differ: the same instance runs at 3–21 ns/tick. Hence `deploy.sh
  --constraint` (72adb1b5) and tick budgets below.

**Full corpora, 3·10^10 ticks per configuration, one node type** (job 2608259;
seeds 1–4 per mode; only instances where some configuration moves the bound:
177 of 413 PB25, 283 of 510 MaxSAT 2024):

| corpus | mode | mean, median seed | mean, best seed | median above / below s0 | ceiling up / down |
|---|---|---:|---:|---|---|
| PB25 | shuffle | +0.54 % | +3.76 % | 63 / 89 | 52 / 54 |
| PB25 | random pick | +0.81 % | +4.37 % | 61 / 97 | 54 / 70 |
| PB25 | vary on stall (seed 1) | +0.76 % | | 48 / 0 | 19 / 0 |
| MSE24 | shuffle | +0.39 % | +1.48 % | 111 / 114 | 72 / 79 |
| MSE24 | random pick | −0.61 % | +0.92 % | 108 / 138 | 74 / 101 |
| MSE24 | vary on stall (seed 1) | +0.05 % | | 30 / 0 | 6 / 0 |

- The means are carried by a few families with small bounds: PB06 domset
  (10/10 up, median +14 %), causal (11/12 up, +6 %), lp4l (+30 %), n3div36
  (+15 %). Consistent losses under a varied order: drmx (0/15 up), PB24 maxcut
  (0/10), the factor instances, css, graphpart.
- **Random pick is worse than the shuffle** on the corpora: CSG falls by a
  third (50× the iterations of s0 and still on the budget), and it hits the
  budget most often (93 MaxSAT runs against 72 for the shuffle).
- **Vary on stall never loses** (by construction: it only adds a run after
  the default order's solve would end) and costs 12 % more ticks (geometric
  mean v1/s0; median 6–8 %, p90 25 %; 1.4–1.6× where it gains). Wall time could
  not resolve that (0.96–0.99).
- The best-of-4 means (+3.8 %, +1.5 %) say the order moves single instances a
  lot, but no order is better across the board: VAC fixpoints are not unique.

**Directions at the first divergence** (`--direction-log`, af9b47c6; 8
instances, s0–s4, `directions/` in the experiment directory). A seed changes
the very first conflict found, so the first steps are two alternatives from one
dual state.
- Their variable supports barely overlap (Jaccard 0–0.14, often disjoint), on
  instances where the seeds win and where s0 wins alike.
- The first step's gain does not predict the final bound: on factor149 the
  best first step ends worst, on charlotte a 172 against 130 first step ends
  lower; on domset s0 gains more over the first 10 steps than every seed.
- **Where the seeds win, mostly by not stopping.** After as many steps as s0
  applied in all, the seeds are level or below on domset (104.0–106.8 against
  107.4 after 18 steps; the seeds go on for 268–708 steps) and lp4l; only
  n3div36 is ahead early (441–483 against 418 after 40 steps). Where s0 wins
  (geffe, maxcut, graphpart, charlotte), the seeds are lower at every point.
- So disjoint alternative conflicts exist in one state (several per pass could
  be applied), but choosing by immediate gain is not supported by these.

**Retained:** vary on stall with seed 1 is the default (`--no-queue-seed` for
the default order throughout, `--no-queue-vary-on-stall` to vary every pass).
The switch is not granted after a run that applied no step: the dual state is
then the run's starting one, and whether a θ level has a conflict does not
depend on the order. Shuffle every pass, random pick and adaptive stay as
switches. Regression manifests re-pinned.

## Flat step optima and perturbation on stall (2026-10-21)

BOUND_QUALITY.md §8.5, the two directions after the queue-order study.
Experiment directories `ca-for-vac/experiments/2026-10-flat-optima/` and
`2026-10-perturb/` (`summary.txt`, `veripb/verify*.txt` in each).

**How often a step's optimum is an interval** (probe d98cff6a, job 2615133,
full PB25 413 + MaxSAT 2024 510, 3·10^10 ticks). Counts only.

| | PB25 | MSE24 |
|---|---:|---:|
| F∅IC: unique optimum | 84.3 % | 92.9 % |
| F∅IC: step to an end of a bounded interval | 0.0 % | 0.0 % |
| F∅IC: no step, multiplier at an end of an interval with interior | 15.7 % | 7.1 % |
| VAC sweeps: slope turns negative at the stop | 65.1 % | 72.9 % |
| VAC sweeps: slope exactly zero past the stop (bounded) | 28.7 % | 18.6 % |
| VAC sweeps: cap ends the step | 6.1 % | 8.5 % |

- The F∅IC shares are over every knapsack solved, and almost all of those
  (43 M on PB25, 161 M on MSE24) take no step. Among the knapsacks that do
  step (split out by 59771110), the optimum is a bounded interval in 8.9 %
  on PB25 (178k steps) and 94.9 % on MSE24 (41k), in 88 and 114
  instances: clause rows, where the weight meets the residual exactly. So
  the relative-interior rule has something to choose in F∅IC too. Its other
  flat cases are rows already at their optimum with the multiplier at an
  end, where moving inside gains nothing but changes the reduced costs (a
  loss-free perturbation). Families: tcp 96 %, PB24-linearized 98 %, PB06
  vertex cover / misc 42–47 %.
- VAC sweeps are flat often (the counts include sweeps that only score a
  candidate): PB10-j 100 %, mpmcs 93 %, warehouses 89 %, BTBNSL 84 %,
  upgradeability 59 %, PB07-fir 56 %, css 55 %, auctions 51 %.

**Perturbation on stall** (aacead11, `--perturb-on-stall K`). Where the
restarts would end the solve, keep the dual solution if it is the best so
far, move the best one off its fixpoint and run the schedule again, K times;
report the best. Moves, each an exact single-row projection that may lower the
bound: `random` halves row multipliers in random order until the bound has
fallen by 1000 ppm; `round` rounds every multiplier down to a multiple of
2^-10, which puts the reduced costs on the same grid (re-conditioning);
`both` rounds, then the random move. Abandoned and capped runs also reach the
perturbation point, and the restart cap is granted afresh after each. The
trajectory up to the first stall is the default's, so no instance can end
below the default.

With an upper bound, the perturbed runs fix variables by reduced cost from
duals worse than the best. Such a fixing holds whichever dual derived it
(its certificate group stores that dual's multipliers), so the kept best
dual stays valid: the restore fixes each later-fixed variable in it too, by
the unit row that projects the cost of its other value into the bound, which
can only raise it. The first version (aacead11) refused to restore after a
fixing instead, and left the reduced-cost scan's list of unfixed columns
stale after a perturbation fixed some (random_debug, new `--upper-bound
optimum+1` configurations: 54 debug-assertion failures; now 0 in 212k runs).

Job 2617349, same corpora and budget, one node type (epyc-9754). Against the
default; "moves" = instances where some configuration changes the bound;
relative change against max(1, |d|):

| corpus | cfg | up | ⌈bound⌉ up | mean (moves) | ticks gm | ticks gm (up) |
|---|---|---:|---:|---:|---:|---:|
| PB25 (122 move) | rand5 | 80 | 38 | +2.12 % | 1.72 | 1.90 |
| | round5 | 90 | 32 | +1.63 % | 1.46 | 2.95 |
| | both5 | 103 | 46 | +2.46 % | 2.02 | 2.91 |
| | both20 | 115 | 65 | +3.98 % | 3.90 | 6.34 |
| MSE24 (171 move) | rand5 | 68 | 16 | +0.19 % | 1.86 | 2.80 |
| | round5 | 147 | 29 | +0.24 % | 1.85 | 4.79 |
| | both5 | 156 | 44 | +0.34 % | 2.56 | 4.96 |
| | both20 | 169 | 64 | +0.92 % | 5.36 | 14.0 |

- Compare vary-on-stall (the default since 5e8eefcf): 48 up on PB25 and 30 on
  MSE24 at 1.12× ticks. Perturbation finds 2–5× as many, at 2–5× the ticks.
- The two moves help different instances: random wins on maxcut, linearized
  pebbling, graphpart, GolombRuler, correlation clustering (Pr); rounding wins
  on most MaxSAT families (synplicate, metro, mpe, causal, judgment, PB09,
  wnq), where it alone moves the bound. `both` is the steadiest.
- Large movers (both20): lp4l +36 %, mitre +45 %, GolombRuler 2 → 3,
  n3div36 +20 %, domset mw19 +5–17 %, PB06 random +11–50 %, correlation
  clustering Vowel +42 %, factor P=223 +31 %, causal Horse/Water +5–6 %, qcp
  +1–7 %.
- Runs ending on the budget grow (MSE24 9 → 39 under both20), so at this
  budget the extra tries are cut short on the largest instances.
- VeriPB: 14 of the new bounds verified (4 local dev instances, then the 10
  largest corpus movers: golomb, mitre, PB06 random ×2, factor223,
  correlation-clustering Vowel, causal Horse, qcp N8, domset mw19_17,
  timetabling comp16).

With an upper bound (VeriPB-verified, default against `both5`): problem.lp
ub 148000 147898.53 → 147898.58, ub 200000 147933.12 → 147933.16;
very-long-running ub 40000 and kemeny ub 426 unchanged (30566, 422); domset16
ub 135 124.87 → 129.30; lp4l ub 2400 1663.08 → 2237.33 (restored with later
fixings); n3div36 ub 560 420.43 → 511.96.

**Best-of-k queue seeds at equal ticks** (9021184e, job 2627433: the
default under 8 more queue seeds, 101–108; the default itself is
bit-identical across aacead11, 59771110 and 9021184e, 923/923 bounds and
ticks). Per instance, run d, then s1, s2, … while the ticks stay within
those the perturbation spent, and keep the best bound:

| corpus | against | seeds that fit | pert > seeds | seeds > pert | up: pert | up: seeds | up: all 8 seeds |
|---|---|---:|---:|---:|---:|---:|---:|
| PB25 (409) | both5 | 1.17 | 103 | 6 | 103 | 18 | 32 |
| | both20 | 3.34 | 115 | 5 | 115 | 27 | 32 |
| MSE24 (510) | both5 | 1.95 | 156 | 0 | 156 | 3 | 13 |
| | both20 | 4.17 | 169 | 0 | 169 | 4 | 13 |

The gain is the perturbation, not the ticks: the queue order reaches the
same fixpoint almost everywhere (all 8 seeds together raise 32 + 13
instances, mean +0.15 % / +0.00 %), where both5 raises 103 + 156 (+0.74 %
/ +0.54 % over all instances).

**Status:** retained as an option, off by default. Open: the choice of loss
budget and grid, perturbing from the best against from the current state.

## Step rules: interior of a flat optimum, first breakpoint (2026-10-21)

`--step-rule` (59771110, default `near`, unchanged). `interior` steps to
the midpoint of a bounded flat optimum: along a direction, the flat part
ends at the next breakpoint or the hard cap (one more pass over the
breakpoints, `EPT_FLAT_END_ALPHA`); in F∅IC, a row's interval of optimal
multipliers when it excludes zero (the relative-interior rule of
block-coordinate descent, Werner, Průša, Dlask, CVPR 2020).
`interior-directions` and `interior-rows` apply it to one only. `first`
stops a direction at its first breakpoint, the approximate line search of
Dlask's thesis (§2.4.2, §3.2.3; "first-hit"), which dw-maxsat follows; the
thesis uses the relative interior for block-coordinate descent only.
Experiment directory `ca-for-vac/experiments/2026-10-step-rule/`.

Locally (8 dev instances) interior looked strong: lp4l 1663 → 2074, n3div36
427 → 534 (from the rows), charlotte 4723 → 4732, domset16 125 → 122; all
four VeriPB-verified. Job 2626233, full corpora, 3·10^10 ticks:

| corpus | cfg | up | down | ⌈⌉ up | ⌈⌉ down | mean (moves) | ticks gm |
|---|---|---:|---:|---:|---:|---:|---:|
| PB25 | interior | 55 | 51 | 41 | 25 | −0.02 % | 1.12 |
| | interior-directions | 53 | 47 | 42 | 21 | +1.04 % | 1.10 |
| | interior-rows | 24 | 25 | 22 | 21 | +0.05 % | 1.02 |
| | first | 15 | 38 | 9 | 32 | −10.8 % | 0.98 |
| | interior + both5 | 101 | 37 | 68 | 17 | +2.08 % | 2.21 |
| MSE24 | interior | 59 | 64 | 49 | 45 | +0.09 % | 1.07 |
| | interior-directions | 40 | 60 | 36 | 40 | +0.01 % | 1.07 |
| | interior-rows | 24 | 17 | 20 | 14 | +0.08 % | 1.01 |
| | first | 12 | 8 | 9 | 6 | +0.00 % | 0.99 |
| | interior + both5 | 128 | 57 | 66 | 37 | +0.59 % | 2.81 |

- Interior moves as many bounds down as up: another fixpoint, not a better
  one. Steady by family: CSG +1.3–3.7 % (all), mpe and RBAC up to +4.5 %
  (rows), aim; synplicate 7 up / 19 down, PB06-wnq 3 / 7; domset −3 to +10 %.
- First is worse (domset −12 to −22 %, knapPI −148 %): the cheaper step,
  not the better one.
- With both5 it does no better than both5 alone (PB25 103 up, +2.46 %).
- WCSP (2 small instances of SPOT5, CELAR, Pedigree, GeomSurf-3/-7,
  Linkage; `wcsp/`): flat stops are rare (≤ 14 per instance), and interior
  changes no bound but SPOT5-54's, down 24.5 → 24.25. The table
  propagator's own steps (DAC extend/project) are not line searches and
  are not probed.
- random_debug: ~1.1 M runs on both backends, 0 failures.

**Status:** retained as an option, off by default; not worth porting.

## Perturbation at every theta level (2026-10-21)

`--perturb-each-level P` (9021184e): where a theta level ends, keep the
dual solution if it is the best so far, then the random move with every
row's multiplier moved by at most θ, until the bound has fallen by P % of
θ; the next level starts from there, and the solve reports the best dual.
The same commit charges ticks for perturbation (row scan, row moves, copy
of the best dual), which the on-stall version did not, and checks the
halving of a multiplier, which overflowed `Ratio<i64>` (random_debug).
Job 2627221, full corpora, 3·10^10 ticks, against the default:

| corpus | cfg | up | down | ⌈⌉ up | ⌈⌉ down | mean (moves) | ticks gm |
|---|---|---:|---:|---:|---:|---:|---:|
| PB25 | 25 % | 89 | 58 | 68 | 31 | +3.73 % | 1.58 |
| | 100 % | 94 | 59 | 72 | 35 | −4.13 % | 1.65 |
| | 400 % | 100 | 59 | 82 | 35 | −3.33 % | 1.99 |
| | interior + 100 % | 103 | 60 | 82 | 23 | +3.66 % | 1.98 |
| MSE24 | 25 % | 108 | 75 | 67 | 47 | +0.57 % | 1.80 |
| | 100 % | 117 | 79 | 78 | 47 | +1.16 % | 1.97 |
| | 400 % | 135 | 89 | 98 | 54 | +1.24 % | 2.53 |
| | interior + 100 % | 120 | 101 | 84 | 61 | +1.30 % | 2.25 |

- About as many ups as perturbation on stall at similar ticks, but with
  60–100 instances down: the trajectory leaves the default's at the first
  level, so nothing keeps the default's bound. On stall never ends below
  it (0 down), and wins at equal ticks.
- The kept best dual is reported in ~260 (PB25) and ~375 (MSE24) runs: the
  moves late in the schedule often end below a bound reached earlier.

**Status:** retained as an option, off by default; perturbation on stall
is the better form.

## Random step rule; step rules and perturbation on WCSP (2026-10-23)

`--step-rule random` (f822f12d): a step drawn between the first breakpoint
along a direction and the far end of its optimum (flat part included), the
largest of `--step-random-power` N uniform draws on a 1/256 grid, so it
leans toward the optimum; every such step improves the bound, the gain
being concave. Rows in F∅IC take the interior step. Experiment directory
`ca-for-vac/experiments/2026-10-random-step/` (`analyze.py`,
`corpus/summary.txt`, `wcsp/summary.txt`, `veripb/verify.txt`).

**PB25 and MaxSAT 2024** (job 2692841, 3·10^10 ticks; the default
trajectory is bit-identical to job 2626233's, 923/923). Mean relative change
scaled by max(|d|, |c|, 1) over all instances, so not comparable with the
"mean (moves)" columns above; interior and both5 re-read the same way:

| corpus | cfg | up | down | ⌈⌉ up | ⌈⌉ down | mean | ticks gm |
|---|---|---:|---:|---:|---:|---:|---:|
| PB25 | interior | 55 | 51 | 41 | 25 | −0.04 % | 1.12 |
| | random, N = 2 | 59 | 52 | 43 | 25 | +0.68 % | 1.17 |
| | random, N = 4 | 64 | 47 | 45 | 21 | +0.74 % | 1.17 |
| | random 2 + both5 | 105 | 34 | 70 | 14 | +1.29 % | 2.39 |
| | both5 | 103 | 0 | 46 | 0 | +0.65 % | 2.02 |
| MSE24 | interior | 59 | 64 | 50 | 45 | +0.03 % | 1.07 |
| | random, N = 2 | 65 | 57 | 54 | 43 | +0.04 % | 1.14 |
| | random, N = 4 | 63 | 55 | 52 | 40 | +0.05 % | 1.13 |
| | random 2 + both5 | 134 | 54 | 70 | 41 | +0.24 % | 3.07 |
| | both5 | 156 | 0 | 45 | 0 | +0.11 % | 2.56 |

- As many down as up, like interior, but a few large gains carry the mean:
  PB10-randf794d2.cudf 2201 → 3824 (N = 2) / 4416 (N = 4), interior 3136;
  the PB06-30:* family (e.g. −26.75 → −9.20, interior −26.50); lp4l 2075.
  VeriPB verified 5 of them (cudf N = 2 and 4, two PB06-30, lp4l).
- On top of both5 it raises fewer bounds than both5 alone and lowers 34–54.

**WCSP** (job 2693130, evalgm 2581, WPMS excluded; 17 instances, Warehouse
`cap*`, ColorSeg, VRP, run out of the 15 GB cap under every config; 147 of
the rest stop on the tick budget). Against the default, 2242 instances:

| cfg | up | down | ticks gm | converged up / down | budget-stopped up / down |
|---|---:|---:|---:|---:|---:|
| interior | 46 | 153 | 1.17 | 20 / 29 | 27 / 127 |
| first | 0 | 0 | 1.00 | | |
| random, N = 2 | 47 | 155 | 1.24 | 22 / 30 | 26 / 128 |
| random, N = 4 | 35 | 165 | 1.23 | 15 / 34 | 21 / 134 |
| perturb random 5 | 32 | 0 | 2.79 | | |
| perturb round 5 | 49 | 0 | 1.15 | | |
| perturb both5 | 49 | 0 | 2.87 | 29 / 0 | 20 / 0 |
| perturb both20 | 50 | 0 | 6.56 | | |
| per level 100 % | 66 | 133 | 1.45 | 40 / 15 | 26 / 122 |
| queue seeds 101–104 | 0 | 0 | 1.00 | | |

- The downs of interior and random are mostly runs stopped by the budget,
  at the 10^-5 relative level (all 100 CVPR/ChineseChars, ObjectSeg):
  slower progress per tick, not a different fixpoint. Among converged
  runs they are near neutral, with MRF/ObjectDetection 14 down.
- `first` changes nothing: on WCSP the optimum of a direction is at its
  first breakpoint.
- The queue seed changes nothing either: identical ticks on 2503 of 2547
  instances, identical bounds on all. So best-of-k seeds raises no bound,
  and perturbation on stall beats it everywhere it moves (both5: 49).
- Perturbation gains are tiny (+0.001 % mean): WCSP fixpoints are not where
  this corpus's gap is.
- random_debug with the random rule: 295 k runs, both backends, 0 failures.

**Status:** random retained as an option, off by default. Interior as the
default: neutral on bounds on all three corpora (converged runs), 7–17 %
more ticks, slightly behind at a budget stop on WCSP.

## Averaging two dual solutions on stall (2026-10-23)

`--perturb-average` (9a1f9bce), with `--perturb-on-stall`: from the second
stall on, instead of perturbing, move to the midpoint of the current dual
and the best one (fixings unified first), then rerun VAC. The midpoint is
dual-feasible; its bound is the mean plus min(|s_a|, |s_b|)/2 per free
column whose signed reduced cost changes sign. Falls back to perturbation
when the two coincide or a value does not fit. VeriPB verified 5 runs
(lp4l, domset16, charlotte, two with `--upper-bound`); random_debug 323 k
runs, 0 failures. Experiment directory
`ca-for-vac/experiments/2026-10-dual-average/`.

**PB25 and MaxSAT 2024** (job 2702459, 3·10^10 ticks; default trajectory
unchanged). Against d (mean scaled by max(|d|, |c|, 1)):

| corpus | cfg | up | down | ⌈⌉ up | mean | ticks gm |
|---|---|---:|---:|---:|---:|---:|
| PB25 | both5 | 103 | 0 | 46 | +0.65 % | 2.04 |
| | both20 | 115 | 0 | 65 | +1.07 % | 3.95 |
| | avg5 | 98 | 0 | 44 | +0.52 % | 1.79 |
| | avg20 | 106 | 0 | 49 | +0.63 % | 3.11 |
| | avgr5 (random perturbation) | 68 | 0 | 32 | +0.51 % | 1.68 |
| MSE24 | both5 | 156 | 0 | 45 | +0.11 % | 2.57 |
| | both20 | 169 | 0 | 65 | +0.27 % | 5.41 |
| | avg5 | 137 | 0 | 25 | +0.09 % | 2.01 |
| | avg20 | 145 | 0 | 31 | +0.09 % | 3.55 |
| | avgr5 | 54 | 0 | 10 | +0.06 % | 1.79 |

Head to head, averaging against perturbation (higher / lower):

| | PB25 | MSE24 |
|---|---:|---:|
| avg5 vs both5 | 11 / 78 | 8 / 123 |
| avg20 vs both20 | 11 / 93 | 6 / 146 |
| avg20 vs both5 (avg20 at 1.4–1.5× the ticks) | 29 / 63 | 18 / 111 |

- Averaging fires on almost every stall after the first (avg20: 19
  averages in 205 runs, ≥ 17 in most), so the comparison is fair.
- It loses to perturbation, even at four times the stalls. Every average
  is taken with the best dual and the next fixpoint starts from near it,
  so the search contracts onto the best dual: avg20 barely improves on
  avg5 (MSE24 +0.09 % both), where both20 keeps climbing.
- It wins where the first average joins two distant fixpoints: lp4l
  2255 → 2277, a pebbling instance 2278 → 2297, domset 129.5 → 130.0,
  causal-discovery 19387 → 19447. Worst losses: correlation-clustering
  1680 → 1184 (avg20 vs both20), PB06-30 family.

**Status:** retained as an option, off by default; not a replacement for
perturbation.

## Interior as the default; θ from free columns; targeted perturbation (2026-10-23)

**Interior is the default** (c26a015c; `--step-rule near` keeps the old
rule). The corpus runs above found it neutral on bounds, and it avoids
leaving reduced costs at exactly zero. Deliberately not bit-identical:
expected.tsv moved 11 rows up and 6 down (n3div36 426.5 → 533.6,
domset-mw19-18 `--knapsack` 111.2 → 127.5, problem.lp 147923 → 147897);
expected-rational.tsv moved mostly down (very-long-running 30566 →
29999, domset-mw19-19 99.9 → 88.7, problem.lp `--upper-bound 200000`
147925 → 147094). The rational drops were not investigated; midpoints
double denominators, so steps that no longer fit in `Ratio<i64>` are the
likely cause. The oracle backend is not where bounds are measured.
`floor_rational` now returns its argument when the backend represents it
exactly (the oracle was rounding midpoints to dyadics). VeriPB, all 25
regression rows on the cluster (job 2712689): verified, or verified under
assertions for the `--upper-bound` rows.

**Initial θ skipped no columns** (963f8d28): `initial_theta` took the
largest reduced cost over all columns, including those the root closure
fixes, so a crisp column set the first threshold. Found as an extra θ
level on the oracle (6 levels where the substituted form of the same
model had 5). Only four `--upper-bound` rows per backend moved.

**F∅IC step coarsening is load-bearing.** Rounding a row's step down to
a coarse dyadic (`coarsen_step_toward_zero`) looked like a candidate to
drop once interior picks the midpoint. Without it: domset-mw19-18 126.7
→ 22.6, domset-mw19-19 119.9 → 59.7, n3div36 426.5 → 378.3, ba-rdc4
−77592 → −77792; no row went up. Kept.

**Two perturbation variants** (branch `perturb-variants`, 9a49dd0a, not
merged), both with `--perturb-on-stall`:

- `--perturb-targeted`: the random move halves only the multipliers of
  rows with a nonzero coefficient in the directions applied during the
  last run that raised the bound (falling back to all rows). Conflict
  reasons cannot be the target: at a stall VAC is at its fixpoint and
  there is no conflict left.
- `--perturb-from-current`: perturb the dual the run stalled at, not the
  best one (which is still kept and reported).

Jobs 2712947 (PB25 + MSE24) and 2713193 (WCSP, 2270 of 2581 returned),
3·10^10 ticks, one node type. Head to head (higher / lower, mean scaled
by max(|a|, |b|, 1), ticks gm):

| | PB25 | MSE24 | WCSP |
|---|---|---|---|
| both5 vs d | 113 / 0, +0.69 %, 1.96 | 161 / 0, +0.18 %, 2.60 | 49 / 0, ≈0 |
| both20 vs both5 | 92 / 0, +0.32 %, 1.90 | 136 / 0, +0.14 %, 2.10 | — |
| targeted vs both5 | 43 / 62, −0.16 %, 1.00 | 87 / 55, +0.01 %, 1.02 | 27 / 32, ≈0 |
| from-current vs both5 | 18 / 12, −0.03 %, 1.01 | 25 / 19, ≈0, 1.02 | 2 / 2, ≈0 |
| both vs both5 | 47 / 59, −0.24 %, 1.00 | 86 / 58, ≈0, 1.04 | 27 / 32, ≈0 |
| targeted vs both20 (at 20) | 51 / 62, −0.18 %, 0.99 | 80 / 74, −0.01 %, 1.03 | — |

- Targeting changes the trajectory, not its quality. Large wins on
  linearized pebbling (2925 → 3206, 1622 → 1727 at 5; PB10-randf794d2
  3138 → 4172 at 20), correlation-clustering 1569 → 1694; losses on
  edgecross, graphpart, PB06 and normalized pseudoBoolean MaxSAT.
- Perturbing from the current dual is nearly the same run: at a stall the
  current dual is almost always the best one.
- More stalls remain the only lever that raises bounds without lowering
  any.
- Not VeriPB-checked, as neither is adopted.

**Status:** both variants rejected; branch left unmerged. Experiment
directory `ca-for-vac/experiments/2026-10-perturb-variants/`.

## vac-lp as a preprocessor for HiGHS and SCIP (2026-10-29) — rejected

**Outcome: no gain.** vac-lp's learned rows raise the MIP solver's first LP,
but the solver's own root cuts recover that bound, and the longer rows slow
the LP and the primal side. Solved counts are a wash with HiGHS and slightly
worse with SCIP; the lower bound at the end is no better once vac-lp's own
bound is not counted (below). Not pursued.

`--write-mip FILE` (f4d2565e) writes the 0/1 program vac-lp leaves: the
model rows, the learned rows still live (named `l<id>`), the root fixings and
a Binaries section. `--mip-cuts tight` keeps only learned rows with a nonzero
multiplier. Runner `scripts/slurm/runners/vac-mip.sh`; analysis and lists in
`ca-for-vac/experiments/2026-10-vac-mip/`. vac-lp: `--cut-mode always
--tolerance 1/128`, 3·10^10 ticks; HiGHS 1.14, one thread, gap 0, 600 s; both
programs written by the same code (`orig` with `--pure-lp`). epyc-9754 only.
HiGHS shares `Highs.log` in its working directory unless given `log_file`:
the first run (thousands of processes on one shared file) was discarded.

**Main run** (job 2867097, 3428 instances, 3322 with a known solution):

- Root: mean gap vac 0.308, HiGHS root 0.285, vac + HiGHS root 0.247
  (better on 426, worse on 191).
- Solved: 2198 HiGHS, 2199 vac + HiGHS. On the 2183 both solve, vac + HiGHS
  is slower on 1957 (sgm 4.94 s against 3.44 s); node counts are nearly
  equal, HiGHS on vac.lp alone is 4–12% slower.
- Anytime dual gap 0.35 against 0.75 at 1 s, 0.221 against 0.232 at 600 s.
  These count vac-lp's bound as the dual of vac + HiGHS (`summary.py`
  takes the larger). HiGHS's own final bound on the 1154 instances neither
  solves: higher with the learned rows on 190, equal on 812, lower on 152;
  mean gap 0.694 against 0.690. vac-lp's bound is above it on 88, mostly
  where HiGHS did not finish the root.
  Primal gap at 600 s worse: 0.045 against 0.027.
- Learned rows are few (median 5 PB, 16 MaxSAT, 116 evalgm) but long: 12–93
  nonzeros each against 2–9 for a model row; nonzero growth p90 42% PB, 9%
  MaxSAT, 49% evalgm, up to 44×. Slowdown and primal loss grow with it.
- `--mip-cuts tight` is no remedy: almost every learned row has a nonzero
  multiplier (0–26% dropped on 8 dense instances). No cluster run.

**Seed noise** (jobs 2880109 + 2880806, `vac-mip-noise.sh`): all 1139
instances not solved by both programs, HiGHS `random_seed` 1 and 2 on each
program, and vac.lp with learned rows first at seed 0. Selecting on a seed-0
loss biases seed 0; seeds 1 and 2 are the clean comparison.

- Seed to seed, the final primal gap of one program moves by 0.07–0.10 per
  instance on average, more than orig to vac at one seed (0.06–0.07).
- Selected losses regress: the 323 seed-0 losses went from +0.148 to +0.053
  / +0.048 at seeds 1 / 2; the 268 seed-0 wins from −0.112 to −0.027 /
  −0.012. Some instance-level effect survives in both directions.
- Overall, vac is worse by +0.007 / +0.009 mean gap at seeds 1 / 2 (worse on
  426 / 454, better on 383 / 343). By corpus: MaxSAT −0.005 / −0.018 (vac
  better), PB +0.001 / +0.018, evalgm +0.013 / +0.016 consistently.
- Learned rows first: like another seed (+0.005 against vac at seed 0).
- By nonzero growth of vac.lp (seeds 1 and 2 pooled, vac − orig): none
  (609) −0.001, under 1.1× (397) −0.003, 1.1–2× (78) +0.040 (worse 104,
  better 30), 2× or more (55) +0.142 (worse 85, better 24). The 133
  instances above 1.1× are mostly evalgm.

So the primal loss is seed noise except where the learned rows add more than
about 10% nonzeros; there it is real and grows with the density. Next: cap
the nonzeros exported (per row, or in total relative to the model) and rerun
the main comparison. (Not done: the SCIP run below settled the question.)

**SCIP** (job 2894961, `vac-mip-scip.sh`, SCIP 10.1.0 / SoPlex 8.1.0, static,
one thread, gap 0, 600 s; analysis `scip-extract.py`, `scip-summary.py`):

- Solved 2206 SCIP, 2183 vac + SCIP (8 gained, 31 lost); sgm on the 2175
  both solve 7.77 s against 8.67 s (9.74 s with vac-lp's time).
- First LP higher on 687, lower on 21 (mean gap 0.223 → 0.200), but the root
  bound is the same (0.156 → 0.155). Root LP iterations ×1.16.
- SCIP's own final bound on instances neither solves: higher on 166, lower
  on 138. Primal integral worse, 0.147 → 0.175.
- The loss is again where the learned rows add over 10% nonzeros (1177 →
  1157 solved, sgm 10.3 → 12.7 s); below 10% the two are even.
- Root bounds, SCIP against HiGHS on 3046 instances: about equal (mean gap
  0.241 against 0.235; SCIP higher on 268, lower on 313).

**SCIP LP reader bug.** SCIP reads one token past a row's right-hand side
before it creates the row, so a `User Cuts` (or `Lazy Constraints`) header
right after a row makes that row a user cut: not checked, not in the LP. The
first `--mip-user-cuts` run lost its last model row and solved a relaxation
(a PB instance reported a primal value far below the optimum). Fixed in
ae53014b with a vacuous `guard` row before the header.

**SCIP with the learned rows as user cuts** (job 2911512, rerun after the
fix; added to the LP only when violated): the best of the three, but still
no better than SCIP alone.

- Solved 2199 against 2206 (5 gained, 12 lost); sgm 7.80 s against 7.67 s
  (8.94 s with vac-lp's time). The loss with nonzero growth over 10% is
  mostly gone (1175 against 1177, LP iterations ×1.01–1.02).
- Root bound 0.152 against 0.155 (higher on 258, lower on 108). SCIP's own
  final bound where neither solves: higher on 181, lower on 103. Primal
  integral 0.166 against 0.147.

So cuts that enter only when violated remove the slowdown, and leave a
small lower-bound gain that does not turn into solved instances.

**Time for SCIP or HiGHS alone to reach vac-lp's final bound**
(`experiments/2026-10-vac-mip/time-to-bound.py`; vac-lp at wall time,
reading included, the solvers on their own clocks, so the comparison leans
towards the solvers). Of 3410 instances (SCIP) / 3417 (HiGHS):

| | no later than vac-lp | ≤2× | ≤10× | >10× | not in 600 s | sgm vac-lp | sgm solver | median ratio |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| SCIP | 342 | 163 | 878 | 1715 | 312 | 1.75 s | 12.7 s | 11.7× |
| HiGHS | 541 | 513 | 1314 | 862 | 187 | 1.70 s | 9.9 s | 3.2× |

By corpus, the median ratio is 4.8× / 2.7× (SCIP / HiGHS) on PB25, 4.7× /
4.7× on MaxSAT 2024, 13.8× / 3.1× on evalgm. SCIP is slower to get there
than HiGHS although its root ends about as high: it presolves longer before
its first LP. SCIP logs its bound only on node-table lines (median 4 per
run), but in the slow cases the previous line is at 87% of the reach time
(median), so that does not explain the ratio. So vac-lp reaches its bound
3–12× sooner than an ILP solver does, and on 5–9% of instances the solver
does not reach it in 600 s; it is the bound beyond that it cannot give.

## vac-lp as a preprocessor for toulbar2; dyadic aborts on knapsack resolution (2026-11-03)

Setup in `ca-for-vac/experiments/2026-11-vac-tb2/`. `tb2vac.py` turns a
Boolean `.wcsp` with `knapsack` globals and hard tables into a 0/1 program,
and turns vac-lp's dual (`--write-dual`, which now also lists learned rows'
multipliers as `l<id>`) back into a `.wcsp`. Each row with multiplier y
becomes a cost function equal to y (a·x − b) on its feasible tuples: a
knapsack gets toulbar2's new `deltacosts`/`lb`, a table gets the costs.
Costs are scaled by D = 2^K. On 72 KPCG instances (6 classes × 4 groups ×
3 densities, 30 s), every check held: optimum = D × original, toulbar2's
initial bound ≥ c0. Solved: toulbar2 alone 45, vac-lp without cuts 43,
with cuts 29. Learned rows reach toulbar2 as wide knapsacks with deltas,
and toulbar2 slows down sharply with several of them, more so as D grows
(examples in `toulbar2/vac-delta-slowdown/`).

The C classes (profit = weight + 10) exposed a dyadic-backend weakness:
at conflict density ≥ 0.5 vac-lp stopped far below the LP optimum (C1/4:
64614 against 69539). Minimized (`cfix/c1-min.lp`, 6 columns, 2 rows):
F∅IC prices the knapsack at y = 1, leaving rc0 = 2 on one column; at
θ = 2 the knapsack's `≤` side forces two columns that violate the conflict
row, and resolving through the knapsack needs λ = −c_j / a_{E,j} = 1/3,
which `checked_div_narrow` cannot represent. Conflict analysis aborts, the
retry without `≤` sides finds no conflict, and the θ schedule (next θ = the
largest reduced cost below θ) has nothing left, so the run ends at −12
against an LP of −10. The rational backend reaches the LP: over the 72, the
mean gap to the LP on the C classes goes from −1663.6 (dyadic) to −3.4; on
the R classes it is −29.5 against −29.7. Every resolution through a row
whose coefficient is not a power of two is exposed to this; MaxSAT and
WCSP rows have unit coefficients, PB rows do not.

## Dyadic rounding: λ in conflict analysis, F∅IC's step (2026-11-05)

Two commits answer the abort above.

**λ rounding** (a13b79c8). Instead of aborting, resolution rounds a
non-dyadic λ toward zero to 24 significant bits and leaves the residual
c_j + λ·a_{E,j} on column j (`rounded=` in the conflict diagnostics). The
direction is still a combination of rows; the gain function is concave
with initial slope the box margin, so the residual costs at most |ε| per
unit of step. Alone it moves little: KPCG C1 without cuts +13 %, the rest
near neutral, because the C classes were stuck earlier.

**F∅IC's step** (20d06076). F∅IC rounded each row's step to the coarsest
positive dyadic below it (11/10 → 1, 0.9 → 1/2). On C1 that lets the
conflict rows absorb every cost: all reduced costs 0, no θ levels, −5150
against an LP of −225. F∅IC now first tries the main loop's finest step
(`finest_step_candidate`, with the same ceilings on the denominator that
fixed the WCSP significand stall), and falls back to the coarse step.

Cluster run (job 3084194, `experiments/2026-11-dyadic-rounding/`, epyc-9754,
3·10^10 ticks, PB25 + KPCG converted to LP + every 6th GeomSurf-7 + SPOT5;
three builds: head 5db194c3, λ, λ + F∅IC; `analyze.py`, `summary.txt`).
Mean change scaled by max(|a|, |b|, 1) against head, λ + F∅IC:

| corpus | off: up / down, mean | cut: up / down, mean |
|---|---|---|
| KPCG C1 | 683 / 37, +48 % | 657 / 63, +32 % |
| KPCG C3 | 710 / 10, +43 % | 713 / 7, +42 % |
| KPCG C10 | 630 / 90, +23 % | 659 / 61, +23 % |
| KPCG C1000 | 162 / 76, +4.4 % | 176 / 64, +4.0 % |
| KPCG R1 | 531 / 182, +1.7 % | 412 / 306, +1.4 % |
| KPCG R3 | 410 / 309, +2.2 % | 228 / 492, −1.4 % |
| KPCG R10 | 206 / 514, −0.6 % | 63 / 657, −4.8 % |
| PB25 | 44 / 38, +2.8 % | 59 / 53, +1.2 % |
| GeomSurf-7, SPOT5 | neutral | neutral |

GeomSurf and SPOT5 show the WCSP stall did not return. The C classes take
more ticks where runs that used to stop early now continue (C10 with cuts:
54× the geometric mean). R10 and R3 with cuts lose: another fixpoint (see
the restart case below for one mechanism by which a finer step does that).

**VeriPB**: every bound λ + F∅IC moved, 9840 (instance, mode) pairs, was
proved with `--prooflog` and checked: all verified. Two needed 200 GB
nodes (PB24-opm2-z7-s2 and test_1000_2000_r0.02-0, peak RSS 28 and 18 GB).
The memory is the proofs' running sums, not big integers: 1.1–1.9 M `pol`
lines, no `del`, each sum built as `pol X; pol ACC -1 k * +`, so every
intermediate version of a dense sum of up to ~2000 literals stays in the
database; coefficients stay under 17 digits. Writing one `pol` per
certificate, or deleting the superseded sums, would fix it.

**Cluster file quota.** Two ~5k-instance deploys submitted together
exceeded the cluster's ~100k-file quota (≈ 4 files per instance per run);
the second job's tasks all failed within seconds and looked finished.
Submit large runs one at a time and compare fetch's count with sacct
before `--clean`.

**A loss in restart mode, seen and not fixed.** `min 2r + q`,
`3r + q ≥ 1`, `r + q ≤ 1` (LP 2/3, IP 1), learned row `r + q ≥ 1`. Dyadic
`--cut-mode restart` stops at 7/9; every other mode, and the rational
backend, reach 1. `tests/solver_tests.rs::learned_cut_non_dyadic_lp_optimum`
pins it; the other learned-row tests moved to `4r + q ≥ 1`, where the LP
optimum is dyadic.

- The fine F∅IC step can only approach 2/3 and leaves r a reduced cost of
  2^-29 (rational: exactly 0).
- After the restart, F∅IC on the learned row finds a flat optimum: every
  multiplier in [2^-29, 1/3] gains 2^-29. The interior rule takes the
  midpoint, ≈ 1/6, which splits q's cost evenly: r = 0 and q = 1 both cost
  1/6. (Rational skips the row: its gain is 0.)
- The next θ is 1/6, which fixes r = 1 and q = 0 from their reduced costs in
  the same pass. The newest learned row is promoted for one pass only
  (ALGORITHM.md §9.5); in that pass it has nothing left to force, so it is
  not r's reason, and the analysis builds a direction from the unary costs
  (+1/9).
- In the later passes r is free again, the learned row runs after the
  model's rows (learned rows last), `3r + q ≥ 1` forces r = 1 and is itself
  the conflict row, so the analysis has nothing to resolve and every
  direction gets step 0.
- Before the F∅IC change the same midpoint was coarsened to 1/8, so r = 0
  cost 1/8 and q = 1 cost 5/24; θ = 5/24 fixed q alone, the promoted row
  forced r, and analysis resolved through it. The tie in θ is structural
  (a near-zero residue puts the midpoint at half of q's cost); the coarse
  rounding broke it by accident.

Fix, tried and not kept: keep the newest learned row promoted until it has
propagated once, rather than for one pass (tried as "for the whole run" in
restart mode: the example reaches 1). `--learned-rows-first` and
`--step-rule near` / `first` also reach 1. Not kept because no measured path
uses restart mode (the default is `off`; sweeps use `off` and `always`).
`always` also promotes for one pass only, so the same mechanism may account
for some of the R10/R3 losses with cuts; the fix there would change the
default learning path and needs a corpus run.

## Keeping the newest learned row first until it propagates (2026-11-06) — not adopted

`--promote-until-propagated` (experimental, not merged; the patch is
`experiments/2026-11-learned-promotion/promote-until-propagated.patch`): under
`--cut-mode always`, the newest learned row stays at the head of the queue until
it is the conflict row or the reason of a fixing, instead of for one pass
(the mechanism of the restart-mode loss above). The default (`off`) is
bit-identical (221 runs).

Cluster run (job 3109878, `experiments/2026-11-learned-promotion/`,
`compare.py`): PB25, KPCG converted to LP (all classes), 70 WCSP; `off`,
`always`, `always` + promotion; 3·10^10 ticks. Five PB instances and one
always-promo run failed when a node died (node-local `/tmp` gone); they are
left out.

Promotion against `always`: up / down / same, and the mean change scaled by
max(|a|, |b|, 1):

| corpus | up | down | same | mean |
|---|---:|---:|---:|---:|
| KPCG C1 | 21 | 22 | 677 | −0.000 % |
| KPCG C3 | 87 | 81 | 552 | −0.001 % |
| KPCG C10 | 168 | 151 | 401 | +0.001 % |
| KPCG C1000 | 17 | 27 | 196 | −0.001 % |
| KPCG R1 | 107 | 93 | 520 | +0.010 % |
| KPCG R3 | 175 | 197 | 348 | +0.014 % |
| KPCG R10 | 239 | 241 | 236 | +0.039 % |
| KPCG R1000 | 33 | 19 | 188 | +0.004 % |
| PB25 | 15 | 11 | 381 | −0.006 % |
| WCSP | 0 | 1 | 69 | −0.037 % |

A different fixpoint, not a better one: moves are as often down as up, and
small. Ticks within ±3 % (geometric mean per corpus). Not adopted; VeriPB not
run on the moved bounds, since the flag is not kept.

`always` against `off` in the same run: KPCG R10 703 up / 13 down, R3 638 /
82, R1 623 / 70, C10 692 / 28, C3 571 / 111, C1 361 / 56, C1000 95 / 86,
R1000 151 / 83; PB25 108 / 98; WCSP 21 / 0. So cuts lose on R10 only on 13
instances (BPPC_5_0_3 0.5 among them). The "R10 657 of 720 down" in the
previous entry compares the F∅IC step change with λ rounding alone, both
with cuts, not cuts with no cuts.

### Farkas-oracle directions inside the loop, with HiGHS (2026-11-06)

Branch `farkas-oracle`. `--oracle-directions` (cargo feature `highs`, linked
statically to HiGHS 1.14) solves, at each θ-level fixpoint with
θ ≥ `--oracle-min-theta` (2^-10), the restricted feasibility LP: columns with a
reduced cost ≥ θ and the crisp closure fixed, inequalities two-sided where they
have a `≤` side. On infeasibility the dual ray is scaled to 2^20, rounded to
integer row weights, rebuilt exactly as a `Direction` and handed to the usual
step computation; nothing about the bound depends on HiGHS.

RoundingSat dumps (`lp-0-root`) whose oracle LP earlier had small cores
(*Why the Farkas oracle is still infeasible*); LP optimum from HiGHS IPM:

| instance | default | oracle | LP opt | gap closed | time default → oracle |
|---|---:|---:|---:|---:|---|
| mps-v2 core2536-691 | 604.42 | 679.75 | 688.48 | 90% | 0.32 → 77 s |
| mps-v2 rail507 | 147.50 | 172.04 | 172.15 | 99.6% | 0.88 → 15 s |
| PB06-30:30:4.5:0.95:98 | 2.82 | 3.93 | 4.00 | 94% | 2.4 → 61 s |
| PB06-10:10:4.5:0.5:100 | 1.00 | 3.00 | 3.00 | 100% | 0.03 → 0.17 s |
| PB09 …-1000opt | −259.79 | −253.46 | −251.04 | 72% | 0.21 → 105 s |
| g100x100 | 1700 | timeout (300 s) | 2022.3 | | |

On PB10-j3046_8 every oracle LP (54 k rows) is feasible and the bound stays 55.
VeriPB verifies the oracle runs' bounds on 10:10 (3) and rail507 (173).

**What the directions are.** Every one of them (478 over the five runs) lowers
the multiplier of some inequality (a negative weight on a tight row); none uses
an equality (these models have none). They are large: 5–300 rows mostly, and
14 of core2536's over 300. These are the "lowering a multiplier" directions of
`OPEN_THREADS.md`, not short chains. Up to a third are discarded by the step
computation (step 0).

**Cost.** HiGHS takes ~100% of the extra time: cold dual simplex, presolve off
(a presolve refutation carries no ray, and presolve-then-resolve was slower on
PB09; presolve on helped feasible LPs on j3046). Per call, time fits
iterations × (rows + columns) at 12–16 ns per unit (R² 0.96–0.99, PB09 and
rail507), which `ORACLE_SIMPLEX_ALPHA = 4` prices. Ticks with the oracle on are
a guess (`TICKS.md`).

**What the directions are made of** (`experiments/2026-11-farkas-oracle/classify_dirs.py`
on `--direction-log`, oracle steps only). Every ray is one connected
combination: no direction is two independent conflicts batched. All rows are
cardinality rows. By size:

| instance | steps | ≤ 12 rows | > 12 rows | share of the oracle's own gain from ≤ 12 rows |
|---|---:|---:|---:|---:|
| PB06-10:10 | 8 | 7 | 1 | 97% |
| PB06-30:30:…:98 | 186 | 99 | 87 | 51% |
| mps-v2 rail507 | 77 | 26 | 51 | 28% |
| mps-v2 core2536 | 70 | 25 | 45 | 11% |
| PB09 …-1000opt | 39 | 0 | 39 | 0% |

The small ones fall into two families:

- **Packing inside a tight row** (mps-v2): `k` tight rows `Σ_R x = 1` lowered
  and `k + 1` covering rows `Σ_A x ≥ 1` raised, unit weights, the covering rows'
  free supports inside the tight rows'. `k = 1`: two covering rows with
  disjoint free supports inside one tight row (12 of 70 on core2536); larger
  `k` is an alternating chain (2↓3↑, 3↓4↑, 4↓5↑).
- **Nesting through tight implications** (radar, PB06-10/30): one tight
  cardinality row lowered, one raised, plus 1–7 tight two-literal rows
  `x − y ≥ 0` lowered, i.e. the nesting holds once the equivalences `x = y`
  those rows force at this θ are substituted (50 of 186 on 30:30).

The large ones have fractional weights (1/3, 1/11, …) and no evident pattern.
PB09's (median 153 rows, 403 entries cancelling to 15 columns) are the AND
linearisation chains seen before.

**Sparser certificates do not exist, mostly** (`--oracle-certificate l1|iis`).
Two replacements for the simplex ray, on the same instances:

| instance | median rows: ray / least L1 / IIS | bound: ray / L1 / IIS | time: ray / L1 / IIS |
|---|---|---|---|
| PB06-10:10 | 6.5 / 6 / 8.5 | 3.00 / 3.00 / 3.00 | 0.17 / 0.15 / 1.6 s |
| rail507 | 23 / 195 / 11 | 172.04 / 172.14 / 170.11 | 15 / 28 / 668 s |
| PB06-30:30:…:98 | 11 / 10 / 11 (partial) | 3.93 / 3.96 / — | 61 / 262 / > 900 s |
| core2536 | 55 / — / — | 679.75 / — / — | 77 / > 600 / — s |
| PB09 …-1000opt | 153 / 47 (partial) / — | −253.46 / — / — | 105 / > 600 / — s |

Least L1 is not least support: it spreads weight over more rows wherever the
right-hand sides allow (rail507), and costs a second LP of the transposed size.
HiGHS's IIS (`iis_strategy` from the ray, then a deletion filter) halves
rail507's certificates but leaves the radar instances' unchanged, and its
filter costs one LP per row. So the simplex rays are already close to
irreducible: at these fixpoints the refutations need about ten rows, and the
size does not shrink at smaller θ. Small cores in *Why the Farkas oracle is
still infeasible* were found at θ ≤ 2^-20 at the end of the run, a different
LP.

**A cost model and a budget.** Timing 267 HiGHS calls on 21 RoundingSat dumps
(per-instance log error, geometric):

| model | error | fit |
|---|---:|---|
| iterations × (rows + columns) | 3.6× | 10.7 ns |
| iterations × entries | 4.1× | 2.9 ns |
| entries + iterations × (rows + columns) | 2.7× | 414 + 5.2 ns |
| (rows + columns) + iterations × entries | 2.7× | 2.1 µs + 1.2 ns |

Iterations × entries is the worse single term; a per-call loading cost is what
the first model lacked. Kept the third: `ORACLE_SETUP_ALPHA = 400` per entry,
`ORACLE_SIMPLEX_ALPHA = 5` per iteration and row or column. Iteration counts
do not tell feasible LPs from infeasible ones (PB09: infeasible median 2163
against 350 feasible; rail507: 359 against 777), so the limit cannot be set
per outcome.

`--oracle-budget q` caps the oracle's ticks at `q` × the rest of the solver's.
An LP is skipped if the budget cannot pay for loading it, otherwise it gets the
iteration limit the rest pays for. With these prices the five instances read
1.4–4.9 ns/tick unbudgeted, inside the solver's own spread. Unbudgeted, the
oracle spends 13× (rail507) to 935× (PB09) the solver's ticks.

| instance | default | q = 1 | q = 10 | q = 100 | none | LP opt |
|---|---:|---:|---:|---:|---:|---:|
| PB06-10:10 | 1 | 1 | 1 | 3 (0.4 s) | 3 (0.2 s) | 3 |
| rail507 | 147.5 | 147.5 | 149.5 | 172.04 (16 s) | 172.04 (18 s) | 172.15 |
| PB06-30:30:…:98 | 2.82 | 2.82 | 3.47 | 3.72 (33 s) | 3.93 (79 s) | 4 |
| core2536 | 604.4 | 604.4 | 630.7 | **688.01** (74 s) | 682.53 (254 s) | 688.48 |
| PB09 …-1000opt | −259.79 | −259.79 | −259.79 | −258.86 (11 s) | −253.46 (171 s) | −251.04 |

At q = 1 no LP is ever affordable. q = 100 is the default: it keeps the whole
gain on the small instances, and on core2536 does better than no limit,
because cutting off the long LPs leaves calls for later fixpoints (194 calls
against 70 steps unbudgeted). PB09 needs its long LPs.

### Nesting modulo equivalences at fixpoints (2026-11-06)

The Farkas oracle's directions on the radar instances (PB06-10, PB06-30) are
nestings that hold once the equivalences `x = y` stated by tight two-literal
rows `x − y ≥ 0` are substituted: e.g. on PB06-10:10:4.5:0.5:100, c375 and
c376 (both `≥ 3`) share six variables once c318 makes x348 = x349. "Literal
equivalences, measured" had concluded that the PB06 LPs need nesting modulo
equivalence; `--merge-equivalent` only merges a row with two variables of one
class.

`--fixpoint-nesting-equivalent` (ALGORITHM.md §7.6) reads the rows through the
classes at each detection at a fixpoint and adds the two-literal rows to each
derived row. All bounds below verify with `--prooflog` and VeriPB. At the
default tolerance (2^-20):

| instance | default | `--fixpoint-nesting 100` | + equivalences | rows with equivalences |
|---|---:|---:|---:|---:|
| PB06-10:10:4.5:0.5:100 | 0.9961 | 3.0 | 2.9987 | 10 of 14 |
| PB06-10:10:4.5:0.95:100 | −0.5917 | −0.1145 | −0.0002 | 27 of 35 |
| PB06-30:30:4.5:0.95:98 | 2.8226 | 3.1531 | **1.1874** | 275 of 304 |
| PB06-30:30:4.5:0.95:100 | −2.9103 | −1.5595 | 1.5390 | 354 of 385 |

The loss on 30:30:…:98 is a tolerance stop: the last run ends on a step gaining
no more than 2^-20, after 46 θ levels against 523. At tolerance 2^-24:

| instance | default | `--fixpoint-nesting 100` | + equivalences | Farkas oracle | LP optimum |
|---|---:|---:|---:|---:|---:|
| PB06-30:30:4.5:0.95:98 | 2.7759 | 3.1184 | **3.8633** (0.40× ticks) | 3.93 | 4 |
| PB06-30:30:4.5:0.95:100 | −2.6550 | −1.4322 | **1.5624** (0.35×) | | |
| PB06-10:10:4.5:0.95:100 | −0.5910 | −0.1145 | −0.0001 | | |

The equivalences survive to the end of these runs, unlike `--merge-equivalent`'s
on PB09: these derived rows are LP combinations, so their conflicts have LP
directions and no level falls back to having its `≤` sides off. Open: the
tolerance stop.

**Long rows.** The first version read only rows of at most four entries. A
long row that the fixings leave with two free variables states an equivalence
just as well; on the PB06 instances they add 6–8% more equivalences (12, 386
and 345 unit edges), none on PB09. Reading every row (`EQUIV_FIXPOINT_SCAN_ALPHA`
per entry read), at tolerance 2^-24, all VeriPB-verified:

| instance | short rows only | every row | rows with equivalences |
|---|---:|---:|---:|
| PB06-30:30:4.5:0.95:98 | 3.8633 | **3.8768** | 246 |
| PB06-30:30:4.5:0.95:100 | 1.5624 | **1.8826** | 332 |
| PB06-10:10:4.5:0.95:100 | −0.0001 | −0.00002 | 31 |

**Corpus sweep.** PB25 (413), MaxSAT 2024 (510) and the RoundingSat LP dumps
(336, `--clamp`), at 3·10^10 ticks; `nest` is `--fixpoint-nesting 100`, `eq`
adds equivalences from short rows (b79f507a), `eqL` from every row (51dbba72).
Bounds up / down, compared exactly:

| corpus | config | nest → eq | eq → eqL | nest → eqL |
|---|---|---:|---:|---:|
| PB25 | default | 39 / 19 | 37 / 23 | 53 / 24 |
| | `--cut-mode always` | 16 / 16 | 13 / 23 | 19 / 23 |
| | tolerance 2^-24 | 42 / 13 | 39 / 21 | 56 / 19 |
| MaxSAT 2024 | default | 64 / 21 | 11 / 10 | 61 / 24 |
| | `--cut-mode always` | 20 / 14 | 7 / 10 | 14 / 14 |
| | tolerance 2^-24 | 64 / 24 | 17 / 12 | 61 / 27 |
| RS dumps | default | 41 / 17 | 36 / 17 | 56 / 17 |
| | `--cut-mode always` | 18 / 14 | 15 / 21 | 18 / 21 |
| | tolerance 2^-24 | 42 / 15 | 38 / 15 | 58 / 16 |

The rest are equal. Equivalences move the fixpoint both ways (the largest
eq → eqL moves: causal_n6_i2_N500_uai13 1 905 248 → 2 025 164, PB07-11_22 RS
dump +73; PB24-lp4l 2008 → 1857, a ParametricRBAC instance −170), and under
`--cut-mode always` they lose more often than they gain. Every bound eqL raised
over eq (213 runs across the three configurations) verifies with VeriPB, at
the sweep's bound. Median tick count ×1.00 throughout.

Seventeen eqL runs first hit the 300 s per-configuration wall cap; they had
landed on two nodes running at 8–11 ns/tick against 4–5 on the others, and the
short-row runs had already needed up to 260 s on the same instances. Rerun with
900 s, they all stop on the tick budget. The scan's constant
(`EQUIV_FIXPOINT_SCAN_ALPHA = 2`, uncalibrated) does not hide work: both builds
back to back on one node, on 23 instances whose ns/tick had risen in the sweep,
give a median eqL/eq ns/tick ratio of 0.99 over 46 pairs (0.86–1.16, single
runs); `perf stat` cycles per tick on five of them locally agree within 2%.
The one outlier, PB24-SMTI_25000_5_0.75_3 (4–6× per tick), reaches its
fixpoint in 8–15% of the ticks and finishes in half the time.

**Integer equivalences are rare.** A two-literal row with unequal
coefficients and both sides states an equivalence only over integers (e.g.
`2 ≤ 3x + 2y ≤ 3` gives x = 1 − y). None occur on the four PB06/PB09 targets.
On every tenth PB25 instance (42), the fixpoint rows give 39 819 exact
equivalences and 8 integer ones, in two instances (graphpart_2pm-0088-0888: 2,
sporttournament18: 6). Not built: deriving them needs saturation and division
against the slack's θ-level bound, which loses propagation (the slack
variables' stage F problem), and there is almost nothing to gain.

## Fixpoint nesting by default? (2026-11-07) — no, not at this cost

Cluster sweep from main c488da4d (`experiments/2026-11-nesting-default`,
`analyze.py`): PB25 (413), MaxSAT 2024 (510), RoundingSat dumps (336,
`--clamp`); off, `--fixpoint-nesting 100` (nest) and the same with
`--fixpoint-nesting-equivalent` from every row (nesteqL), each under default
and `--cut-mode always`; 3·10^10 ticks; all six configurations of an instance
in one task on one node type after a warm-up, so wall times compare. Bounds
up / down / same (exact), and geometric means of the ratios, all 1 259
instances:

| A → B | up | down | same | ticks | wall time |
|---|---:|---:|---:|---:|---:|
| off → nest | 134 | 56 | 1064 | ×1.41 | ×1.31 |
| off → nesteqL | 225 | 63 | 968 | ×1.42 | ×1.34 |
| nest → nesteqL | 167 | 64 | 1023 | ×1.01 | ×1.02 |
| off-always → nest-always | 169 | 85 | 1001 | ×1.30 | ×1.21 |
| off-always → nesteqL-always | 171 | 98 | 987 | ×1.30 | ×1.22 |
| nest-always → nesteqL-always | 50 | 55 | 1150 | ×1.00 | ×1.00 |
| off → off-always | 498 | 223 | 533 | ×1.77 | ×1.91 |

off → nesteqL gains on every corpus (MaxSAT 2024 68 / 23, PB25 76 / 26, RS
dumps 81 / 14); under `always` it loses on MaxSAT 2024 (39 / 52). The gains
are small: median +0.56% where the bound rises, −0.06% where it falls.
Rounded up to the next integer, off → nesteqL moves 154 bounds up and 38
down; off-always → nesteqL-always 103 / 63; off → off-always 446 / 212.
Budget stops barely change (14 → 15 default, 50 → 48 `always`). Seven
instances hit the runner's 300 s cap in some configuration (two
causal-discovery, PB07-matrix_5x3_4, four PB11-mul_8_*_shg, mostly under
`always`).

The cost is detection itself: in nesteqL runs, detection at fixpoints takes a
median 20% of the ticks (p90 52%), and the ticks less detection are ×1.04 of
off. Half the instances (637 of 1 256) have a detection that finds a row.

Not made the default: a third more time for a gain that moves the integer
bound on one instance in eight. Follow-up: a smaller detection budget
(`experiments/2026-11-nesting-budget`, 100 / 25 / 10 / 5% and 5% with one
free detection). VeriPB not run on the moved bounds, since the default does
not change.

**A smaller detection budget** (same day, `experiments/2026-11-nesting-budget`,
same corpora and setup; nesteqL at several `--fixpoint-nesting` shares against
off, all 1 259 instances):

| share | up / down | rounded up: up / down | ticks | wall time |
|---|---:|---:|---:|---:|
| 100 % | 225 / 62 | 154 / 37 | ×1.42 | ×1.34 |
| 25 % | 224 / 61 | 152 / 35 | ×1.39 | ×1.30 |
| 10 % | 224 / 57 | 150 / 35 | ×1.37 | ×1.27 |
| 5 % | 215 / 58 | 147 / 36 | ×1.35 | ×1.25 |
| 5 %, `--fixpoint-free 1` | 193 / 49 | 131 / 26 | ×1.24 | ×1.16 |

The gain survives the smaller shares, and so does most of the cost: it is
spent in the first detections, which the free allowance runs whatever the
share. Still not a default; what would make one is a cheaper detection, not a
smaller share.

## Implications in cutting-planes analysis (2026-11-07) — replaced by clause minimization

`--cut-implications` (89750c11, since removed): after each resolution step of
the RoundingSat-style analysis, a false literal `ℓ` of the resolvent was
resolved against a row whose other literals were fixed before `ℓ` and `m`, so
that it states `ℓ → m`, for a false literal `m` the resolvent holds; `≥` sides
and equalities only. The row propagates `¬ℓ` once `m` is false, so it is a
reason for `ℓ` like the recorded one and the resolvent stays violated. The
intent was that `m`'s coefficients add up before saturation.

RoundingSat dumps of the equivalence history (`lp-0-root`, `--cut-mode always`
against `always` + implications, 3·10^10 ticks): all 9 PB09 LPs up by 10–34
(250-1000 −231.13 → −209.07, 750-2000 −194.38 → −163.50, 750-3000 −201.82 →
−168.00), PB06 1 up (10:10 −1.15 → −0.78) and 3 down (30:70:0.95 −50.20 →
−55.58). Five verified with VeriPB.

Corpus sweep (`experiments/2026-11-cut-implications`; PB25, MaxSAT 2024, RS
dumps; one node type, warm-up), `always` → `always` + implications:

| corpus | up | down | same | rounded up: up / down | ticks | wall time |
|---|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | 87 | 66 | 357 | 84 / 58 | ×1.10 | ×1.03 |
| PB25 | 47 | 74 | 292 | 34 / 59 | ×1.61 | ×1.14 |
| RS dumps | 42 | 70 | 224 | 35 / 59 | ×1.65 | ×1.18 |
| all | 176 | 210 | 873 | 153 / 176 | ×1.39 | ×1.11 |

By family: af-synthesis 15 / 0, css 11 / 0, PB09 20 / 0, causal-discovery 9 /
0 gain; PB06 34 / 68, judgment-aggregation 0 / 15, PB24 9 / 36 lose. Budget
stops double (52 → 102), so the same pairs were rerun on a wall-clock limit
instead (`--time-limit 110`, `experiments/2026-11-cut-implications-wall`): 191
up / 201 down, 166 / 166 rounded up, ×1.15 wall time, the same families either
way. Ticks overprice the merge a little; they do not cause the losses.

**What the gain is.** Instrumenting the merges on PB09 (all modes on the 9
LPs): nearly every merge has `m` already at the resolvent's degree, in a
resolvent that is a clause, with a reason row of 2–3 literals. Allowing only
merges with `m` at the degree keeps the whole gain; allowing only those with `m`
below it keeps almost none. So the gain is not coefficients adding up: it is
learned-clause minimization by self-subsuming resolution (`ℓ ∨ m ∨ …` against
`¬ℓ ∨ m` drops `ℓ`). Removing literals the walk would never resolve, and
removing a literal before the walk resolves it through its recorded (longer)
reason, each give part; together the most. Skipping merges with `m` at the
degree (a guard tried against the PB06 loss) removed the PB09 gain with it.

**`--cut-minimize`, which replaces it** (ALGORITHM.md §9.5 to follow).
MiniSat-style minimization generalised to PB resolvents. The clausal reason of
a literal is a greedy smallest set of its row's false literals, by decreasing
coefficient, that alone make the row propagate it, so a literal the
propagation did not need never enters. A false literal of the resolvent is
removed when every literal of its clausal reason is a false literal at the
resolvent's degree or is removable itself (recursively, along recorded
reasons). What the removal adds to literals at the degree, saturation takes off
again, so the resolvent only loses the literal. A second pass removes, one at a
time, a literal that any row through the variables the step touched implies
false from literals at the degree. That row need not be its trail reason, nor
precede it. Each removal is a weakening, division, and saturation of the row:
the proof log needs nothing new. `step` minimizes after each resolution step,
`final` the last resolvent only.

On the targets (bounds, 3·10^10 ticks):

| LP | always | implications | step | final |
|---|---:|---:|---:|---:|
| PB09 750-2000 | −194.38 | −163.50 | −147.18 | −159.18 |
| PB09 750-3000 | −201.82 | −168.00 | −163.43 | −187.50 |
| PB09 250-3000 | −248.63 | −226.54 | −223.66 | −229.13 |
| PB09 250-5000 | −216.18 | −206.42 | −209.89 | −211.53 |
| PB09 750-8000 | −168.77 | −150.57 | −163.88 | −164.89 |
| PB06 30:30:0.95 | −15.55 | −18.56 | −15.21 | −15.63 |
| PB06 30:70:0.5 | −36.43 | −37.88 | −38.79 | −38.38 |

Along recorded reasons alone, `final` removes nothing: by the end the walk has
resolved every propagated literal, which leaves θ-level fixings and root
literals. And minimizing only clauses removes nothing on PB06, whose resolvents
are never clauses. Twelve proofs (both modes, six LPs) verified with VeriPB.

Corpus sweep (`experiments/2026-11-clause-minimization`, same setup),
against `always`:

| | up | down | same | rounded up: up / down | ticks | wall time |
|---|---:|---:|---:|---:|---:|---:|
| step, MaxSAT 2024 | 91 | 60 | 352 | 83 / 49 | ×1.10 | ×1.06 |
| step, PB25 | 53 | 50 | 300 | 37 / 25 | ×1.27 | ×1.22 |
| step, RS dumps | 43 | 57 | 236 | 30 / 27 | ×1.20 | ×1.15 |
| step, all | 187 | 167 | 888 | 150 / 101 | ×1.18 | ×1.13 |
| final, all | 121 | 154 | 963 | 97 / 86 | ×1.04 | ×1.03 |

`step` is ahead where implications were behind (150 / 101 rounded up against
153 / 176), at less than half the extra ticks. By family it gains on PB09 19 /
1, af-synthesis 15 / 0, synplicate 12 / 6, spot5 9 / 0, upgradeability 5 / 0,
PB25 7 / 1, and still loses on PB06 33 / 55, PB24 12 / 27, judgment-aggregation
1 / 13, PB07 4 / 10, PB11 1 / 6, drmx 0 / 5. `final` is cheap but no better than
a different fixpoint. 14–21 runs per configuration (15 under `always` alone) hit
the 300 s per-configuration wall limit before the tick budget (causal-
discovery, CSG, css, PB11 mul, PB06 wnq); they are left out of the pairs.
The gains are larger than the losses (relative to `|always|`, `magnitude.py`):

| | gains: median, p90 | losses: median, p90 | changed by over 1 %: up / down |
|---|---:|---:|---:|
| step | 1.3 %, 15 % | 0.15 %, 5 % | 101 / 44 |
| final | 1.1 %, 12 % | 0.11 %, 4 % | 64 / 36 |
| implications | 1.8 %, 17 % | 1.0 %, 10 % | 105 / 106 |

Most of `step`'s losses are another fixpoint a fraction of a unit away (median
0.85); its largest are 25 % (MaxSAT 2024) and 15 % (PB25). Implications lost
as much as they gained. `step` kept as an experimental switch, off by default.

**Where the losses come from** (`experiments/2026-11-clause-minimization/losses`).
Each run's learned rows, read from its proof, added to the model; LP optimum
by HiGHS (`lprelax.py`), against the VAC bound:

| LP | LP optimum | + `always` rows | + `step` rows | VAC `always` | VAC `step` |
|---|---:|---:|---:|---:|---:|
| PB09 750-2000 (gains) | −234.59 | −192.36 | −141.69 | −194.38 | −147.18 |
| PB06 30:70:0.5 | 8.10 | 8.14 | 8.13 | −36.43 | −38.79 |
| PB06 factor 131·277 | 71.01 | 71.01 | 71.01 | 63.88 | 61.22 |
| PB24 mitre | 7 652.16 | 7 652.16 | 7 652.16 | −56 932.33 | −58 427.95 |

On PB09 the learned rows are what moves the bound: VAC stays within a few
units of the LP with its rows, and `step`'s rows raise that LP by 51 more
than `always`'s. On the PB06 and PB24 losses neither run's rows move the LP
(by 0.04 at most), and VAC ends far below the LP optimum, by 7–10 (factor),
45 (30:70) and 64 600 (mitre). The losses there are where VAC stops, not
weaker rows. Judgment-aggregation losses are all under 0.05 %, on runs that
mostly stop on the tick budget in both configurations: minimization's cost,
not its rows.

**Cost of minimization** (`perf record`, `step`, same tick budgets). The
recursion along recorded reasons is about 0.05 % of the profile, as in SAT;
the pass through any row of a touched variable was all of it (3–9 %). Two
changes to that pass, retained:

| instance | before | one scan per row side | + skip variables not in the resolvent |
|---|---:|---:|---:|
| judgment-aggregation 00049 | 3.13 % | 2.41 % | 1.58 % |
| PB06 30:70:0.5 | 9.38 % | 4.53 % | 3.56 % |
| PB09 250-1000 | 8.2 % | 4.09 % | 3.11 % |

The single scan is bit-identical (bounds and ticks, 3 targets). Skipping
candidates that are not false in the resolvent is not: on the 13 targets the
PB09 bounds are unchanged and PB06 moves up slightly (30:70:0.5 −38.79 →
−38.49, 30:70:0.95 −52.72 → −52.63); VeriPB verifies 3 proofs. An early exit
when no literal of the resolvent is at the degree was tried and dropped: it
misses literals a row forces on its own (33 fewer removals on PB09 250-4000).

**Rows reached through literals at the degree.** Counting what the pass
read showed that almost no row it scanned could remove anything: on
judgment-aggregation 00049, 24.7 M rows were read, 0.3 M of them held a
false literal of the resolvent at the degree, and none removed a literal
(PB06 30:70:0.5: 2.4 M, 9 k, 37). A row that removes a literal must hold
such a literal, with the resolvent's sign. So the pass now reaches rows only
through the resolvent's literals at the degree, all of them rather than the
variables the last step touched, and only on the side where the row's
literal is the resolvent's. Restricting the touched candidates to those
literals instead lost most removals (PB09 250-1000: 624 → 143, bound
−206.81 → −219.89): the touched variable is usually the literal removed,
not one at the degree. Rows that force a literal on their own, with nothing
at the degree, are no longer found.

| instance | profile share before | after |
|---|---:|---:|
| judgment-aggregation 00049 | 1.58 % | 0.21 % |
| PB06 30:70:0.5 | 3.56 % | 0.26 % |
| PB09 250-1000 | 3.11 % | 1.32 % |

It finds rows the touched-variable version missed, so trajectories change.
On the 13 targets, all VAC-consistent: PB09 5 up (250-8000 −210.53 →
−204.52), 1 down (250-1000 −206.81 → −208.18), 3 unchanged; PB06 30:70 up by
about 1, 30:30:0.95 down (−15.18 → −17.63, below `always`). VeriPB verifies
4 proofs. Corpus sweep against `always`: see below.

Corpus sweep (cluster jobs 3136916 and 3137009, `experiments/2026-11-clause-minimization/compare-deg.py`),
`step` against `always` in the same task, and against the first sweep's `step`
(bounds are deterministic; the `always` bounds of the two sweeps are identical):

| corpus | new `step` vs `always`: up / down | ceil up / down | ticks | wall | old `step` vs `always`: up / down | wall | new vs old `step`: up / down |
|---|---|---|---:|---:|---|---:|---|
| MaxSAT 2024 (503) | 95 / 55 | 87 / 45 | ×1.11 | ×1.07 | 91 / 60 | ×1.06 | 64 / 22 |
| PB25 (404) | 60 / 45 | 41 / 21 | ×1.24 | ×1.16 | 53 / 50 | ×1.22 | 58 / 13 |
| RoundingSat dumps (333) | 48 / 44 | 29 / 23 | ×1.14 | ×1.08 | 43 / 57 | ×1.15 | 48 / 14 |

Finding more rows is better as well as cheaper: 170 bounds up and 49 down
against the first version. What wall time `step` still costs is mostly not
minimization (0.2–1.3 % of the profile) but the different, longer trajectory
the learned rows lead to: the tick ratio is as large as the wall ratio.

**Shapes of the learned rows** (`learned_shapes`, `learned_shape_literals`
in the JSON; `experiments/2026-11-clause-minimization/shapes.sh`): 25 instances
per corpus that learn rows, `--cut-minimize step`, 10^10 ticks. A clause has
every coefficient at the degree; a cardinality row equal coefficients below it.

| corpus | rows | clauses | cardinality | general | mean length (clause / card. / general) | median per-instance clause share (q1–q3) |
|---|---:|---:|---:|---:|---|---|
| MaxSAT 2024 | 8 586 | 60 % | 15 % | 25 % | 9.0 / 18.6 / 33.2 | 65 % (39–100 %) |
| PB25 | 6 424 | 18 % | 13 % | 68 % | 73.5 / 24.3 / 178.8 | 21 % (3–100 %) |
| RoundingSat dumps | 14 961 | 7 % | 11 % | 82 % | 69.4 / 26.5 / 77.4 | 22 % (0–100 %) |

Bimodal: a quarter or more of the instances in every corpus learn only
clauses. The three targets first looked at (4–23 % clauses of 2–4
literals) are not representative; on the PB corpora the clauses are long.
Vivifying learned clauses would have material on MaxSAT and on the
clause-only PB instances; most PB learned rows remain general.

**Vivification of learned clauses: measured, not pursued.** A measurement
prototype (`experiments/2026-11-clause-minimization/vivify-measure.patch`,
removed) took each learned clause before it joined the matrix, set its
literals false one at a time from an empty assignment, and propagated bound
consistency over every other row, counting the literals vivification would
remove (found false, found true, or a conflict). Same sample as the shapes,
`--cut-minimize step`, 10^10 ticks:

| corpus | clauses | literals | shortened | literals removed |
|---|---:|---:|---:|---:|
| MaxSAT 2024 (25) | 5 134 | 46 163 | 79 | 100 (0.2 %) |
| PB25 (25) | 1 180 | 86 686 | 0 | 0 |
| RoundingSat dumps (25) | 1 020 | 70 813 | 10 | 24 |

Six instances of 75 gain anything, mostly upgradeability. The learned clauses
come from rounding, which propagation over the rows does not reproduce, and
step minimization has already removed what rows imply at the degree. Not
pursued.

### The oracle and the restart budget (2026-11-07)

Three instances lose bound with `--oracle-directions` (`--cut-mode always`,
3·10^10 ticks). The JSON of PB06 factor 131·277 shows why: the oracle's 27
calls are all feasible (no step), yet the run makes 1 restart instead of 8 and
ends `abandoned`. A restarted run gets 30 % of the ticks spent so far and is
abandoned if it has not raised the bound by then, and the restarts end at 5 ×
the first run's ticks; both counted the oracle's ticks, which here were 71 %
of the total. The oracle has its own budget (`--oracle-budget`), so restarts
are now budgeted on the solver's ticks less the oracle's (`runs.rs`,
`solver_ticks`). Without the oracle nothing changes.

| instance | without oracle | oracle, before | oracle, now | oracle, restarts uncapped |
|---|---:|---:|---:|---:|
| PB06 factor 131·277 | 63.44 | 60.52 | 63.44 (101 calls, no step) | 63.93 |
| PB24 mitre | −56 932 | −101 716 | −67 637 | 4 912 (LP optimum 7 652) |
| PB06-30:70:0.5 | −36.43 | −74.75 | −74.75 | −74.75 |
| domset-mw19-18 (3·10^9) | 117.53 | 100.80 | 117.53 | — |
| domset-mw19-19 (3·10^9) | 118.16 | 111.27 | 118.16 | — |
| n3div36 (3·10^9) | 410.03 | 527.95 | 553.47 | — |

The oracle manifest is re-pinned (domset and n3div36 VeriPB-verified); the
domset loss of "The Farkas oracle lowers bounds without taking a step" was
this. Left open: on mitre the cap still stops restarts that gain (uncapped,
9 restarts reach 4 912 in 2.4·10^10 ticks, 97 % of them the oracle's), and on
PB06-30:70 the oracle's budget of 100 × the solver's takes 99 % of the ticks
before the first run ends (the first run alone reaches −60.65 without it).

### Tuning the oracle: budget and minimum θ (2026-11-08)

Cluster grid (`experiments/2026-11-oracle-tuning`, commit 8236d760,
EPYC 9754 only, `--cut-mode always`, 3·10^10 ticks, 300 s per
configuration): no oracle against `--oracle-budget` 100 and 10, each with
`--oracle-min-theta` 2⁻¹⁰ (default) and 2⁻⁴. Bounds against no oracle; ticks
and wall time as ratios to the run without the oracle on the same instance
(same node), geometric mean and 90th percentile; "budget" counts runs that
stopped on the tick budget.

| corpus | config | up | down | ⌈⌉+ | ⌈⌉− | ticks gm | p90 | wall gm | p90 | wall sum (s) | budget | killed |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 (510) | none | | | | | 1 | 1 | 1 | 1 | 8 753 | 32 | 0 |
| | q100 | 74 | 120 | 73 | 115 | 29.0 | 101 | 4.14 | 25.1 | 9 081 | 163 | 2 |
| | q10 | 67 | 70 | 64 | 64 | 8.1 | 11.0 | 2.00 | 3.6 | 9 055 | 81 | 1 |
| | q100t4 | 74 | 120 | 73 | 114 | 28.7 | 101 | 4.07 | 23.9 | 9 333 | 163 | 2 |
| | q10t4 | 65 | 70 | 65 | 62 | 8.1 | 11.0 | 1.98 | 3.8 | 9 243 | 79 | 1 |
| PB25 (413) | none | | | | | 1 | 1 | 1 | 1 | 6 194 | 9 | 6 |
| | q100 | 120 | 23 | 116 | 17 | 16.4 | 102 | 4.59 | 43.6 | 9 518 | 65 | 25 |
| | q10 | 106 | 16 | 100 | 12 | 6.4 | 11.9 | 2.14 | 6.0 | 6 756 | 31 | 15 |
| | q100t4 | 121 | 19 | 117 | 15 | 15.2 | 101 | 4.27 | 37.4 | 8 697 | 58 | 27 |
| | q10t4 | 104 | 15 | 100 | 11 | 6.2 | 11.7 | 2.09 | 6.2 | 7 739 | 29 | 13 |
| RS dumps (336) | none | | | | | 1 | 1 | 1 | 1 | 3 109 | 6 | 2 |
| | q100 | 105 | 17 | 101 | 14 | 15.5 | 107 | 5.27 | 57.0 | 7 968 | 56 | 13 |
| | q10 | 86 | 17 | 81 | 11 | 6.4 | 12.7 | 2.41 | 11.3 | 5 107 | 30 | 7 |
| | q100t4 | 106 | 17 | 101 | 15 | 14.6 | 128 | 5.06 | 73.9 | 7 940 | 43 | 13 |
| | q10t4 | 85 | 15 | 81 | 8 | 6.2 | 12.3 | 2.36 | 10.8 | 5 388 | 23 | 7 |

- **The oracle takes almost all the ticks.** Its median share of a run's
  ticks is 0.99 / 0.95 / 0.94 at budget 100 and 0.90 at budget 10. Most
  losses are runs that the oracle drove into the tick budget (MaxSAT q100:
  80 of 120 downs; q10: 31 of 70).
- **Oracle ticks are overpriced about 5×.** Median 6.2 ns/tick for runs
  without the oracle, 1.2 ns/tick for runs where the oracle has over 90 % of
  the ticks. So the tick ratios (29× at q100) overstate the wall-time cost
  (4×), and the 3·10^10 budget cuts oracle runs short in wall time.
- **Budget 10 against 100.** On PB25 and the RS dumps it keeps 85–90 % of the
  gains (106 vs 120, 86 vs 105 up) with half the wall time at the geometric
  mean and a tail 6–7× shorter (p90 6.0 vs 43.6, 11.3 vs 57.0). On MaxSAT the
  oracle loses more than it gains at 100 (74 up, 120 down) and is even at 10.
- **Minimum θ 2⁻⁴ is a wash**: within a few instances of 2⁻¹⁰ on bounds,
  slightly fewer budget stops, no consistent change in time.
- **Killed runs** (300 s) are mostly at budget 100 on PB25 (25 against 6
  without the oracle).

Not adopted as a default (the oracle stays opt-in). If it is used,
`--oracle-budget 10` is the better setting. Recalibrating the oracle's tick
price would let the tick budget compare it fairly.

### Recalibrating the oracle's ticks (2026-11-08)

The tuning sweep above read 1.2 ns per oracle tick against 6.2 per solver tick.
Per instance, the gap is wider and uneven: taking the solver's ns/tick from the
same instance without the oracle and subtracting the solver's share from an
oracle run's wall time, HiGHS took 0.02× (p10), 0.14× (median) and 0.88× (p90)
of the time its ticks priced. A single factor would leave the spread, so the
oracle stats now count the two priced quantities separately (`lp_entries`,
`simplex_work`), and a cluster job (`experiments/2026-11-oracle-tuning/calib`,
eb6ab012, EPYC 9754, 3·10^10 ticks) ran 160 instances where the oracle had
taken over 30 % of the ticks, without it and at budget 100. On the 50 runs with
over 1 s of HiGHS time, HiGHS's time in solver ticks against what was charged:

| prices (per entry, per iteration × size) | p10 | median | p90 | error (geometric) |
|---|---:|---:|---:|---:|
| 400, 5 (before) | 0.015 | 0.11 | 0.59 | 11.1× |
| 60, ½ (now) | | 1.03 | | 3.4× |

The error is flat for 30–100 per entry at ½ per iteration × size; ½ is one
tick per two items (`ORACLE_SIMPLEX_ITEMS_PER_TICK`). A local `vac-calibrate`
on five instances read the old prices 2.3× high (median per trace), not 9×: the
ratio of HiGHS's speed to the solver's depends on the machine, and the
cluster's is the one the experiments run on. The 3.4× residual is about the
solver's own spread across instances.

Oracle manifest re-pinned: pb06-30-30-4.5 rises from −1.27 to 4.84
(VeriPB-verified), ba-rdc4-fibo from −79 453 to −78 204 (VeriPB-verified);
the other six are unchanged. Without the oracle nothing changes.

### The oracle at about 10 minutes (2026-11-08)

The tuning grid again at 1.2·10^11 ticks (3·10^10 took a median 160 s), with
the recalibrated prices (7367b9d5), 1 500 s per configuration
(`experiments/2026-11-oracle-tuning/deploy-long.sh`). "Killed" runs hit the
1 500 s limit and return no bound; they are not in the up/down counts.

| corpus | config | up | down | wall gm | p90 | budget | killed |
|---|---|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | none | | | 1 | 1 | 4 | 2 |
| | q100 | 84 | 21 | 16.5 | 276 | 14 | 73 |
| | q10 | 85 | 23 | 6.5 | 39 | 11 | 48 |
| PB25 | none | | | 1 | 1 | 10 | 0 |
| | q100 | 134 | 7 | 7.6 | 212 | 6 | 45 |
| | q10 | 124 | 7 | 5.5 | 45 | 9 | 33 |
| RS dumps | none | | | 1 | 1 | 4 | 0 |
| | q100 | 99 | 8 | 6.3 | 119 | 4 | 34 |
| | q10 | 102 | 5 | 6.0 | 82 | 2 | 26 |

The short budget did not flatter the oracle; it starved it. Without the
oracle nearly every run now converges inside the budget, and most of the
short run's losses go (MaxSAT at budget 100: 120 down → 21). Budget 10 gains
about as much as 100 at a shorter median and tail.

But the tick budget does not bound oracle runs: 104 (q10) and 149 (q100)
runs exceed 1 500 s, some on instances that take 0.1 s without the oracle.
PB07-matrix_5x3_6 at q10, locally: 10^9 ticks in 20 s and 4·10^9 in 123 s
(about 20–30 ns/tick, against about 1 locally for the solver), 80 LPs of
about 26 000 rows and columns, 3 100 iterations each, 0.5 ms per iteration:
about 40× what ½ tick per iteration × size charges. So the per-iteration
cost varies with something other than rows + columns, and the time per tick
grows as the run goes on (learned rows enlarge the LP). The fit's 3.4× error
was geometric; this is its tail.

### A cost model for HiGHS from its calls (2026-11-08)

`--oracle-call-log` (Tooling, 37b82cbd) writes one line per LP handed to
HiGHS: rows, columns, entries, iteration limit, iterations, outcome, and the
wall time of loading and of running. Cluster job
`experiments/2026-11-oracle-tuning/calib/deploy-calls.sh` (EPYC 9754,
3·10^10 ticks, budget 100): the 162 instances killed in the 10-minute run and
161 others where the oracle took over 30 % of the ticks; 17 045 calls. Loading
is negligible (PB07-matrix_5x3_6: 0.025 s of 20 s). HiGHS presolve is off, so
the logged sizes are the sizes it iterates on.

A fit per call is dominated by thousands of small calls and underprices the
large ones 20–40× per instance; what a budget needs is the total, so the
models are fitted to each instance's summed HiGHS time in its own solver
ticks, on log error (171 instances with over 10^6 ticks of HiGHS):

| model | prices | error (geometric) | p10 | p90 | worst under |
|---|---|---:|---:|---:|---:|
| entries + iterations × (rows + columns), as fitted before | 60, ½ | | | 13.5 | 83× |
| entries + iterations × (rows + columns), refitted | 140, 1.5 | 3.3× | 0.12 | 4.6 | 29× |
| entries + iterations × entries | 15, ½ | 2.8× | 0.13 | 3.7 | 7× |
| entries + iterations × entries^0.8 | 28, 7 | 2.7× | 0.13 | 3.9 | 5.9× |
| (call, iterations, rows and columns separately, √, ^1.5) | | 3.0–4.4× | | | 23–30× |

(ratio = HiGHS's time / charge). Kept iterations × entries at 15 per entry
and ½ per iteration × entry: the exponent buys little. Fitting nanoseconds
instead of ticks gives the same 2.8×, so the spread is HiGHS's own, not the
conversion. The overpriced end (up to 50×) is one or a few calls on LPs of
1.8–2.3 M rows and columns (switching-activity, synplicate, metro), where the
dual simplex is hyper-sparse; overpricing only stops the oracle sooner there.
The underpriced end (5–8×) is RS dumps and PB06-f1000 with hundreds of
mid-sized calls. These nodes ran the solver at 5–20 ns/tick (median 12).

Oracle manifest re-pinned: pb06-30-30-4.5 4.84 → 3.51, ba-rdc4-fibo
−78 204 → −78 630 (both VeriPB-verified; HiGHS now costs more of the same
budget). Without the oracle nothing changes.

### The oracle at about 10 minutes, with HiGHS priced per entry (2026-11-08)

The 10-minute grid of "The oracle at about 10 minutes" rerun with the prices
of "A cost model for HiGHS from its calls" (572fce6d), same corpora, nodes
(EPYC 9754) and 1 500 s per configuration
(`experiments/2026-11-oracle-tuning/results-long-v2.txt`; old prices in
brackets):

| corpus | config | up | down | wall gm | p90 | budget | killed |
|---|---|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | none | | | 1 | 1 | 3 | 3 (2) |
| | q100 | 87 (84) | 31 (21) | 13.4 (16.5) | 135 (276) | 34 | 51 (73) |
| | q10 | 93 (85) | 28 (23) | 5.6 (6.5) | 21 (39) | 22 | 28 (48) |
| PB25 | none | | | 1 | 1 | 9 | 1 (0) |
| | q100 | 136 (134) | 11 (7) | 7.2 (7.6) | 146 (212) | 14 | 35 (45) |
| | q10 | 126 (124) | 10 (7) | 4.7 (5.5) | 33 (45) | 10 | 18 (33) |
| RS dumps | none | | | 1 | 1 | 3 | 1 (0) |
| | q100 | 105 (99) | 9 (8) | 6.6 (6.3) | 101 (119) | 12 | 27 (34) |
| | q10 | 100 (102) | 7 (5) | 5.0 (6.0) | 46 (82) | 5 | 18 (26) |

Killed oracle runs: 104 → 64 at budget 10, 149 → 113 at budget 100; the
wall-time tails halve. More runs now stop on the budget, and the extra
losses are mostly among them (the oracle takes ticks VAC would have used).

How well the budget bounds HiGHS, read directly: an oracle run's ns/tick over
the `none` run's on the same instance and node (`rate.py`; runs over 10^8
ticks and 1 s; >1 means the oracle is underpriced):

| prices | config | gm | p90 | p99 | worst |
|---|---|---:|---:|---:|---:|
| old (7367b9d5) | q10 | 0.98 | 4.2 | 8.7 | 28 |
| | q100 | 1.06 | 4.3 | 11.8 | 18 |
| new (572fce6d) | q10 | 0.71 | 2.1 | 3.7 | 6.6 |
| | q100 | 0.58 | 2.0 | 4.1 | 5.0 |

So the tick budget now bounds oracle runs to within the solver's own
cross-instance spread (about 3×). Most of the remaining kills are not the
oracle's: these instances run at 9–22 ns/tick without it, so 1.2·10^11 ticks
would take 1 000–2 700 s and a run that uses its budget cannot fit in
1 500 s. 24 of the 58 killed q10 runs (on instances where `none` ran long
enough to give a rate) have a `none` rate that puts the full budget under
1 000 s; they are the tail of the 2–4× above (judgment-aggregation, RBAC,
PB24 maxcut). To compare configurations without kills, give the next grid
a wall limit of about 3 000 s per configuration or half the budget.

### HiGHS against vac-lp, with and without the oracle and cuts, on one node (2026-11-08)

Job `oracle-highs-20261108-194653-f2b36bc4` (`vac-highs.sh`, f2b36bc4 tree,
oracle binary 572fce6d): on each of the 923 MaxSAT 2024 and PB25 instances,
HiGHS dual simplex on the LP relaxation (presolve on and off, one thread),
then vac-lp with cuts off (`off`) or `--cut-mode always` (`none`), each with
and without the oracle at budget 10 (`q10off`, `q10`). Every run had
1.2·10^11 ticks or 1 800 s; all on EPYC 9754
(`experiments/2026-11-oracle-tuning/same-node.py`). The LP optimum is HiGHS's
objective; HiGHS's time is the faster presolve setting that reached it. HiGHS
reached it on 883 instances (no optimum on 40: 25 time-outs with presolve,
8 infeasible relaxations, the rest failures).

On the 883, bound against the LP optimum (above after rounding both up in
brackets) and wall time over HiGHS's:

| config | no bound | above | at | below | gap below, median | time median | p90 | p99 | max | faster |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| off | 0 | 2 (0) | 481 | 400 | 0.034 | 0.0017 | 0.082 | 0.80 | 5.7 | 875 |
| none | 0 | 343 (312) | 339 | 201 | 0.078 | 0.0030 | 0.22 | 3.9 | 28 | 851 |
| q10off | 10 | 2 (0) | 527 | 344 | 0.018 | 0.0067 | 0.68 | 8.8 | 31 | 817 |
| q10 | 30 | 389 (350) | 347 | 117 | 0.058 | 0.012 | 1.8 | 20 | 80 | 752 |

(Gap is relative to max(1, |LP optimum|). "No bound" is a run killed at
1 800 s.) By corpus, q10 is below the optimum on 14 of 481 MaxSAT instances
(30 for `none`) and on 103 of 402 PB25 (171).

- **Without the oracle vac-lp is far faster than HiGHS:** median 1/600 of its
  time without cuts, 1/330 with; slower on 8 instances without cuts (at worst
  5.7×). But without cuts it stops below the LP optimum on 400 of 883.
- **Without cuts the oracle rarely closes that gap.** `off` → `q10off`: 46 of
  the 400 reach the optimum (at a median 0.003 of HiGHS's time, at worst
  1.3×); 344 stay below, though the median gap halves (0.034 → 0.018); 10 are
  killed. The oracle runs that stay below take a median 0.027 of HiGHS's time
  but 2.7× at p90, so on these instances HiGHS gives the LP optimum sooner
  than the oracle gets near it.
- **With cuts it does more.** `none` → `q10`: of the 201 below the optimum, 52
  end above it and 10 at it (median 0.08 of HiGHS's time, p90 0.9); 115 stay
  below and 24 are killed. Of the 343 already above, 6 are killed and 2 drop
  below. Two `at` instances go above.
- **Cuts are what beats the LP relaxation:** 343 (`none`) and 389 (`q10`)
  bounds exceed the LP optimum, 312 and 350 after rounding up; HiGHS's LP
  solve cannot give those.

So against an LP solver: vac-lp without the oracle is two to three orders of
magnitude faster at the median but often below the optimum; the oracle at
budget 10 buys 46 optima without cuts and 62 with, and makes the slowest 10 %
of runs slower than HiGHS (0.7× → p90 1.8× with cuts). HiGHS's own LP is the
cheaper way to the LP optimum on the instances the oracle does not close.

### The bound against the LP optimum with the run's own learned rows (2026-11-09)

Job `oracle-lpcuts-20261108-232204-a3e1ee7f` (`experiments/2026-11-oracle-tuning/lp-cuts.sh`,
analysis `lp-cuts.py`): `none` and `q10` as above (same binary, budget and node
type; all 1 846 bounds identical to the previous job), each with
`--write-mip`, then HiGHS dual simplex on the LP relaxation of the written file:
the model plus the rows that run learned plus its root fixings. Each
configuration learns different rows, so each has its own reference. HiGHS
reached it on 871 (`none`) and 853 (`q10`); 46 and 31 timed out at 1 800 s, 35
`q10` runs were killed before writing, and the 4 instances vac-lp proves
infeasible give infeasible LPs.

No bound is above its own reference. Gap = (reference − bound) / max(1, |reference|),
on the 838 instances where both configurations and the plain LP have an optimum:

| | own rows lift the plain LP, median / p90 | at own reference | gap median | p90 | mean |
|---|---:|---:|---:|---:|---:|
| `none` all | 0 / 1.0 | 508 of 871 | 0 | 0.12 | 0.14 |
| `q10` all | 0.0001 / 1.0 | 540 of 853 | 0 | 0.057 | 0.062 |
| `none` MaxSAT | 0.009 / 1.7 | 316 of 474 | 0 | 0.040 | 0.015 |
| `q10` MaxSAT | 0.009 / 1.7 | 326 of 463 | 0 | 0.019 | 0.006 |
| `none` PB25 | 0 / 0.098 | 192 of 397 | 0.00001 | 0.60 | 0.28 |
| `q10` PB25 | 0 / 0.13 | 214 of 390 | 0 | 0.16 | 0.13 |

- **With cuts, vac-lp usually reaches the LP optimum of its own rows**: about
  60 % of runs are at it, and the median gap is 0 with or without the oracle.
- **The oracle halves the remaining gap** (mean 0.14 → 0.06, p90 0.12 → 0.06);
  on PB25 p90 drops from 0.60 to 0.16.
- **The oracle also learns stronger rows, but not often:** its reference is
  higher than `none`'s on 130 instances and lower on 45. Its bound is higher
  on 215 and lower on 34.
- The one local test before the job (PB09-50-250-false-45-90-4-1000opt at
  2·10^9 ticks: `q10` 8.4 below its reference, `none` 2.6) was not typical.

## Row loads and forcing scans by row kind (2026-11-10)

The measurement `PERF_FINDINGS.md` §8 asks for before choosing between watched
and counting propagation. A throwaway build counted every row touched by
`on_fix` / `on_unfix` and every call of the forcing scan, by the kind of the
row in the working matrix (root fixings removed): clause (unit coefficients,
degree 1), exactly-one (the same as an equality), other unit rows, general,
and rows added during the run. Default configuration, 10^10 ticks, dyadic
build; counts are deterministic. Time shares are from `perf` on the
uninstrumented build, one run each, as a share of the time in `solve`.

Row loads, as a share of all loads of the run:

| instance | rows | clausal | undo | literal made true | literal made false | at θ-level rebuild |
|---|---|---:|---:|---:|---:|---:|
| MaxSAT af-synthesis 50_100_4 | 237 k clauses, length 3.5 | 100% | 50% | 19% | 31% | 0% |
| MaxSAT metro 9_9_10 (2_1) | 739 k clauses, 2.7 | 99% | 39% | 28% | 33% | 0% |
| MaxSAT css-refactoring ebay | 88 k clauses, 2.4 | 82% | 50% | 27% | 23% | 0.3% |
| MaxSAT dalculus f49 B-3-1 | 36 k clauses, 2.4 | 86% | 49% | 29% | 22% | 0.4% |
| PB09 50-250-…-1000opt | 63 k clauses, 3.0 | 100% | 50% | 18% | 32% | 0.6% |
| the same, `--cut-mode always` | + 68 learned rows | 99.8% | 47% | 18% | 34% | 5.7% |
| PB25 dobutsu-shogi | 637 k clauses, 174 k general (4.7) | 55% | 3% | 41% | 56% | 72% |
| PB06 bogr_16 | 11 k general, 30.2 | 0% | 30% | 35% | 35% | 31% |
| CELAR graph13 | 458 exactly-one, 38.4 | 100% | 50% | 1% | 49% | 0.1% |
| 1UBI.13p.19aa | 13 exactly-one, 155 | 100% | 50% | 0.3% | 50% | 0.7% |

Forcing scans:

| instance, row kind | row visits | gate open | entries per scan | scans that force |
|---|---:|---:|---:|---:|
| af-synthesis, clause | 4.5 M | 14.5% | 2.0 | 63% |
| metro, clause | 29.5 M | 33% | 2.6 | 33% |
| css ebay, clause | 21.6 M | 27% | 2.2 | 71% |
| dalculus, clause | 1.4 M | 43% | 2.1 | 60% |
| PB09, clause | 0.66 M | 6% | 2.7 | 53% |
| dobutsu, clause | 13 M | 29% | 2.2 | 52% |
| dobutsu, general | 3.6 M | 89% | 4.7 | 100% |
| bogr_16, general | 90 k | 0.7% | 23.6 | 47% |
| graph13, exactly-one | 2.6 M | 24% | 37.5 | 50% |
| 1UBI, exactly-one | 174 k | 10% | 60 | 22% |

Share of the time in `solve`:

| instance | bound propagation of rows, with `on_fix` | `on_fix` | `on_unfix` | θ-level rebuild |
|---|---:|---:|---:|---:|
| css ebay | 50% | 14% | 14% | 3% |
| metro | 53% | 12% | 7% | 5% |
| af-synthesis | 46% | 12% | 12% | 3% |
| dobutsu | 21% | 13% | 0.5% | 18% |
| 1UBI | 0% | 1.7% | 0% | 21% |

- **On MaxSAT and clausal PB input, counting pays for work a watched clause
  does not do.** Half of the loads are the undo at the end of a pass, 18–29%
  a literal made true, and 57–94% of row visits find the gate closed.
  Propagation of rows with its undo is about 60% of solve time (58–64%).
- **The clauses are short**, so a watch is hit on most falsifications. The
  saving to expect is the undo, the satisfied-literal loads and the closed
  visits. The unit rows of other degree seen here (length 1–2, never forcing)
  are rows the root fixings have satisfied.
- **Weighted CSP input has nothing to gain**: 3·10^7 loads in 14 s on graph13.
- **The significant-literal gate**: no wasted scans on dobutsu's general rows,
  a few hundred on bogr_16. Three instances with spread coefficients are not
  enough to drop it.
- **θ-level rebuild.** On 1UBI its 19% of run time is the threshold test of
  every column (12 points), the table base (6) and the row-counter updates of
  the seeds (1). Watches remove at most the last; bucketing the columns by
  reduced cost ("Lowering θ by a patch", below) is unchanged. On dobutsu the rebuild is
  18% of solve time, 7 points of it row-counter updates, split between
  clausal and general rows.

Nothing retained in the code. The instrumentation was not committed.


## The gap to toulbar2 on weighted CSP input (2026-11-10)

Where vac-lp was slower than toulbar2's VAC on the `evalgm` corpus at commit
41e25180, what toulbar2 does differently, and which differences can be closed
while conflict analysis stays a resolution over rows and tuple indicators stay
ordinary variables on the trail. Four proposals came out of it:

- **A**, member rows in factored form during conflict analysis: tried,
  rejected ("Factored member rows in conflict analysis", below);
- **B**, bitset supports for binary tables: retained ("Bitset supports for
  binary tables", below);
- **C**, columns bucketed by reduced-cost magnitude: retained ("Lowering θ
  by a patch", below);
- **D**, tuple reduced costs computed from row multipliers: not pursued, with
  the second part of A ("Factored tuple coefficients: sized, not pursued",
  below).

**Method.** vac-lp with default options, built with frame pointers into
`target/perf-fp`, 60 s time limit, `perf record -F 499 --call-graph fp`.
toulbar2 (`ca-for-vac/toulbar2`, the build of the September comparison) with
`-A -bt=0 -e=0 -dee=0`, with and without `-C=1000000`; its time is the
preprocessing time it reports. One pinned core per run, 10 GB memory cap, two
instances at a time on separate physical cores, so the ratios are reliable and
the seconds are not. "Time to toulbar2's bound" is the first vac-lp iteration
whose bound exceeds toulbar2's minus 1 (costs are integers).

```bash
RUSTFLAGS="-C force-frame-pointers=yes -g" \
    cargo build --release -p vac-lp --bin vac-lp --target-dir target/perf-fp
I=evalgm/CFN/CELAR/graph13_r.wcsp.xz
( ulimit -v 10000000
  taskset -c 0 toulbar2 $I -A -bt=0 -e=0 -dee=0
  taskset -c 0 toulbar2 $I -A -bt=0 -e=0 -dee=0 -C=1000000
  taskset -c 0 perf record -F 499 --call-graph fp -o graph13.perf \
      target/perf-fp/release/vac-lp --time-limit 60 --verb $I > graph13.vac )
perf report -i graph13.perf --children --stdio -g none --percent-limit 4
```

**Where we stood** (before B; `--no-theta-buckets --no-table-bitsets` on a
later build, which follows the same trajectory), and **where we stand** after B
and C (default options). Both from the rerun of 2026-11-11: the two physical
performance cores of a hybrid machine, two repetitions, 60 s limit:

| instance | toulbar2 `-C 1` | before | ratio | now | ratio |
|---|---:|---:|---:|---:|---:|
| CELAR graph13_r | 9176, 2.66 s | 6.5–6.9 s | 2.5× | 3.8–4.5 s | 1.4–1.7× |
| CELAR scen07_r | 28499, 2.88 s | 5.5 s | 1.9× | 4.4–4.5 s | 1.5× |
| ProteinDesign 1UBI.13p.19aa | 372956, 1.60 s | 9.2–9.4 s | 5.8× | 8.5 s | 5.3× |

| instance | toulbar2 `-C 1e6` | before | ratio | now | ratio |
|---|---:|---:|---:|---:|---:|
| CELAR graph13_r | 9342, 32.6 s | not in 60 s | > 1.8× | 51.9–54.6 s | 1.6–1.7× |
| CELAR scen07_r | 28885, 13.3 s | 8.7–8.9 s | 0.66× | 7.1–7.2 s | 0.54× |
| ProteinDesign 1UBI.13p.19aa | 372962, 2.17 s | 9.2–9.4 s | 4.3× | 8.5 s | 3.9× |

Small instances show no gap worth pursuing (toulbar2 `-C 1`, then the whole
vac-lp run before and now): CVPR GeomSurf-7 gm100 0.057 s, 0.19 s, 0.13 s; MRF
Linkage pedigree44 0.018 s, 0.011 s, 0.009 s; CFN Pedigree moissac2 (bound 0 on
both) 0.91 s, 0.19 s, 0.19 s. vac-lp bounds at 60 s: graph13 9338.1–9339.5
before and 9347.4–9348.2 now, scen07 29787.0–29787.3 and 29788.2; 1UBI
converges to 373150.82 in 39.6 s before and 25 s now. On 1UBI the time to
toulbar2's bound hardly moved: it is spent before θ gets fine, in iterations
that EDAC saves toulbar2 (item 6 below).

A first version of these tables, from runs at load 1–4 that did not keep both
runs on performance cores, read 1.9×, 2.2× and 6.2× to `-C 1` and 1.45×, 0.57×
and 4.8× to `-C 1e6`.

**Where vac-lp's time went**, inclusive shares of the 60 s run, before B:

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

| per iteration | graph13 | scen07 | 1UBI |
|---|---:|---:|---:|
| iterations in the run | 6242 | 8958 | 2690 |
| θ levels | 28 | 42 | 372 (8 restarts) |
| time | 9.5 ms | 6.7 ms | 12 ms |
| direction columns | 28.7 k | 34.4 k | 61.6 k |
| direction rows | 866 | 986 | 430 |
| resolutions | 395 | 411 | 234 |

toulbar2 `-C 1e6` takes 5.6 ms per iteration on graph13 and 1.8 ms on scen07,
and its count includes passes that only lower the threshold. It spends 70–80%
of an iteration in pass 1 (arc consistency with killers recorded) and under
10% in passes 2 and 3 ("Where the time goes on CFN tables"). Splitting both by those
shares: propagation is ~4.4 ms against ~5.7 ms on graph13 and ~1.3 against
~2.6 ms on scen07, within 1.3–2×; the direction, step and its application are
~0.4 against ~3 ms and ~0.15 against ~3.5 ms, 10–20× more in vac-lp. The
toulbar2 figures come from shares of a different run: an order of magnitude.

**What toulbar2 does differently** (`core/tb2vac.cpp`, `core/tb2vacutils.cpp`,
`core/tb2binconstr.hpp`):

1. *Tuple costs are never written.* A binary cost is `costs[a,b] − δx[a] −
   δy[b]` (`BinaryConstraint::getCost`); `VACproject` and `VACextend` add to
   one `δ` entry, so a step costs O(1) per row. vac-lp rewrites the reduced
   cost of every tuple indicator the direction touches.
2. *The direction is one integer per value.* Pass 2 (`enforcePass2`) walks back
   from the wiped-out variable through one killer per removed value, keeping a
   counter `k` per value: the multiplier of the value's marginalization row. It
   never forms a coefficient on a tuple. vac-lp's resolution writes `d` tuple
   coefficients per row added and gathers them again.
3. *The step falls out of the same walk.* λ is the running minimum of
   `cost / k`, in integer arithmetic. No breakpoint list, precheck or search
   for a representable step; vac-lp makes three passes over the direction's
   columns (breakpoints, precheck, write).
4. *The threshold is a comparison, not state.* `getVACCost` returns 0 for a
   cost below it; nothing is rebuilt when θ changes or after a step. Variables
   are queued per level from buckets by cost magnitude (`getNCBucket`). vac-lp
   keeps the seeds as trail literals, re-evaluates every column at each θ level
   and every touched column after each step.
5. *Propagation reads less per test.* `revise` iterates over the live values of
   the other variable only, reads a contiguous `d×d` array, and a removal is a
   timestamp. B closed most of this.
6. *A stronger pass before VAC.* On 1UBI, EDAC reaches 371615 before VAC
   starts; vac-lp's DAC and F∅IC give 367567, and 216 VAC iterations (about
   2.5 s of 7.2 s) go to reaching 371615. EDAC is specific to cost function
   networks and was not proposed.

What toulbar2 gives up for this: VAC on binary cost functions only, the first
breakpoint as the step (the optimum on these instances; "Stopping at the first
breakpoint"), and integer division that loses precision, which is why it needs
`-C 1e6` for the stronger bounds. What vac-lp keeps whatever is done: one pass
per step over the tuple indicators of the direction's rows to find the step
(toulbar2 pays the same reads in pass 2), exact arithmetic with the fit check,
and the per-step update of the seeds of touched columns. The estimate with A–C
was 1.2–1.5× of toulbar2 on CELAR and 2–3× on protein design. A has since
failed; with B and C, vac-lp is at 1.4–1.7× on CELAR and 5.3× on 1UBI to
toulbar2's `-C 1` bound (table above).

**Tuple indicators on the trail.** The default does not write tuple indicators
to 0 above the root; their liveness is read from the value indicators.
Writing every one (`--no-binary-tables`) is about 4× slower to toulbar2's
bound: graph13 to 9176 in 21.5 s against 4.85 s, scen07 to 28499 in 18.0 s
against 5.3 s. If a later application reads tuple indicators from the trail,
the affordable form is the one left open in "Materializing derived zeros":
write the zeros only for the tuples another constraint watches.


## Bitset supports for binary tables (2026-11-10)

Proposal B of "The gap to toulbar2 on weighted CSP input", above. At arity 2 the support test of a cost
function that derives liveness went entry → tuple indicator on the trail →
other row → value indicator on the trail → blocked flag, for every tuple tested;
`TableGroups::live` alone was 26% self time on graph13. It is now the AND of a
bitset per member row (base state, kept with the supports) with a mask per
domain (pass state, built from the trail on first use in a pass, cleared by
`notify`) and an overlay of blocked rows (pass state, usually empty).
ALGORITHM.md §7.5, "Bitset supports". Retained, default on;
`--no-table-bitsets` keeps the old test for comparison.

Two designs were tried before this one, on the same build otherwise:

- **Masks per group and scope position**, cleared from `notify` per watch. The
  support tests fell from 60% to 7% of graph13's time, but `notify` rose from
  4% to 11% (inclusive): each removal touched the record of every member row
  over that value, one cache miss per watch. A mask per domain is cleared once
  per removal. `notify` is 5% now, and iterations in 30 s on graph13 went from
  2.2× to 2.4× the old path.
- **Domains as "positions with the same value indicators"** left every group
  with a value that has no member row (all its tuples forbidden) on the old
  path. On 1UBI that was 87 k support searches in a 3·10^9-tick run. Domains are
  now the classes of value indicators that share a position (union-find), so a
  position may cover part of its domain.

Dyadic, two runs at a time on the two physical performance cores (CPUs 0 and
2 of a hybrid machine), two repetitions, each against `--no-table-bitsets`. The
first block is the configuration of this commit (θ rebuilt at every level),
the second the default after "Lowering θ by a patch", below. "To iteration n"
is the time of the same iteration of the same trajectory:

| instance | measure | bitsets | old test | ratio |
|---|---|---:|---:|---:|
| *rebuild at every level* | | | | |
| CELAR graph13_r | to iteration 4837 | 36.2–37.5 s | 52.7–55.1 s | 1.47× |
| | to toulbar2 `-C 1` (9176) | 4.4–5.2 s | 6.5–6.9 s | 1.3–1.6× |
| CELAR scen07_r | to iteration 8125 | 42.6–43.0 s | 52.9–53.2 s | 1.24× |
| | to toulbar2 `-C 1` (28499) | 4.7 s | 5.5 s | 1.17× |
| | to toulbar2 `-C 1e6` (28885) | 7.4 s | 8.7–8.9 s | 1.19× |
| ProteinDesign 1UBI | whole run, converged | 43.1–43.3 s | 39.6–39.7 s | 0.92× (cycles 0.93–0.94×, below) |
| | to toulbar2 `-C 1` (372956) | 9.1 s | 9.2–9.4 s | 1.02× |
| CVPR GeomSurf-7 gm100 | whole run | 0.20–0.22 s | 0.19 s | 0.9× (cycles 0.97×, below) |
| CFN Pedigree moissac2 | whole run | 0.19 s | 0.19–0.20 s | 1.0× |
| *θ lowered by a patch* | | | | |
| CELAR graph13_r | to iteration 4837 | 34.9–36.6 s | 50.7–57.5 s | 1.4–1.6× |
| CELAR scen07_r | to iteration 8125 | 42.9–44.3 s | 49.5–58.1 s | 1.1–1.35× |
| ProteinDesign 1UBI | whole run, converged | 24.9–25.6 s | 28.4–30.2 s | 1.1–1.2× |
| CVPR GeomSurf-7 gm100 | whole run | 0.12–0.13 s | 0.12–0.13 s | 1.0× |
| CFN Pedigree moissac2 | whole run | 0.19 s | 0.19–0.20 s | 1.0× |

The bitsets pay on CELAR, where support tests dominate. On 1UBI they cost time
as long as the table base is rebuilt at each of its 372 θ levels; once θ is
lowered by a patch they gain there too. The second repetition of the old test
under the patch ran 13–17% slower than the first on CELAR, hence the wide
ranges. The seconds of this table depend on the clock, which depends on what
the other core runs and for how long ("Lowering θ by a patch", below); the
cycle counts that follow do not.

**Why the bitsets lose with θ rebuilt at every level** (measured 2026-11-11 at
ebc43f1c). Cycles of whole 1UBI runs, `perf stat -e cycles`, the two
configurations side by side on CPUs 0 and 2, swapped for the second round:

| 1UBI, whole run | bitsets | old test | ratio |
|---|---:|---:|---:|
| θ rebuilt (`--no-theta-buckets`) | 146.5 G, 145.1 G | 135.7 G, 137.1 G | 0.93×, 0.94× |
| default (θ lowered by a patch) | 90.2 G, 88.9 G | 96.6 G, 96.8 G | 1.07×, 1.09× |

Profiles of the first pair (`perf record -F 499 --call-graph fp`, the
frame-pointer build of "The gap to toulbar2", CPUs 0 and 2 side by side;
151.9 G against 140.9 G cycles sampled) put the whole loss, and more, in
`TableGroups::rebuild_base`: 28.5 G cycles inclusive (18.8%) against 9.5 G
(6.8%). Of the extra 19.0 G, `set_tuple_bits` is 14.9 G (9.8% of the run, self)
and the rest is `rebuild_base`'s own time, up from 9.4 G to 14.3 G, which is
the base test (`base_removed`: tuple indicator, seed, trail) that the bitset
rebuild makes on every tuple of a binary table. The run rebuilds the base 353
times over 2.05 M tuples, 722 M tuples written, about 26 cycles each: a
tuple's two bits sit in the bitsets of two rows, reached through the entry,
its row and its bit position, and the second row is a stride away. Against
that, the support tests fall by about 8 G: `TableGroups::live` (7.2 G self)
is gone, and table replay, its main caller, falls from 9.1 G to 1.9 G
inclusive. Net +11.0 G, 7.8%.
gm100 shows the same: `rebuild_base` 8.2% of 0.70 G cycles inclusive against
4.5% of 0.67 G. Its whole run measures 689–699 M cycles with bitsets against
670–682 M without (six runs each, θ rebuilt), 0.97×, not the 0.9× of the
table; in the default 477–486 M against 477–493 M, 1.0×.

In the default the rebuilds are rare (9 on 1UBI, at the restarts) and
`rebuild_base` is 0.6% of the cycles; all bitset writes together
(`set_tuple_bits`, from the patches of a lowered θ and of a step as well as
the rebuilds) are 1.2%. A cheaper rebuild of the bits, row by row with one
word assembled per 64 entries, or only for the tuples whose base status
changed, would save at most that 1% in the default. Not done.

A first measurement read 2.3× iterations in 30 s on graph13, 1.9–2.1× on
scen07, 1.5–1.7× on 1UBI, 1.7× on gm100 and 1.5× on moissac2, at load 1–4 and
without keeping both runs on performance cores. It is replaced by the table
above; the per-design comparisons below come from the same setting and give
only the direction.

- **Same trajectory.** Converged bounds and iteration counts are identical on
  1UBI, gm100 (GeomSurf-3 and -7), pedigree44 and moissac2. The `--verb`
  step lines of graph13 and scen07 are identical over the shorter run's length
  (1756 and 2767 lines). `wcsp_tests::binary_table_bitsets_follow_the_same_trajectory`
  checks bound, steps and θ levels on 200 random instances. Debug builds check
  every bitset test against the tuple-by-tuple one and every mask bit against
  the trail; no disagreement on the random instances or on the instances
  above. No run here blocked a row, so the overlay path is covered by a unit
  test instead (`table::tests::bitset_supports_count_blocked_rows_values_as_live`,
  added 2026-11-11): on two cost functions that share a 70-value domain, with
  random removals and blocked rows, the bitset test and the mask of removed
  values agree with the tuple-by-tuple test, including rows that only a
  blocked row keeps supported.
- **Ticks.** Four new constants. Their first values were set by hand. A
  `vac-calibrate` run at 3·10^9 ticks on graph13, scen07 and 1UBI gave
  1.17–1.36 ns/tick per instance and flagged no table region, but fitted none
  of the new constants: the table regions average about 0.5 µs per occurrence,
  under the tool's 10 µs floor. A new `vac-calibrate --pool n` option sums
  every `n` occurrences into one sample, and new `table_masked_sweep` and
  `table_mask_build` regions separate the constants from `table_propagate`.
  Fits at pools of 50, 200 and 800 (1.07 ns/tick on average):

  | constant | fitted (ns/item) | was | now |
  |---|---|---:|---:|
  | `TABLE_DERIVED_SWEEP_ALPHA` (masked sweep) | 3.9–4.1 | 4 | 4 |
  | `TABLE_MASK_TEST_ALPHA` | 2.0–2.8 | 2 | 2 |
  | `TABLE_MASK_BUILD_ALPHA` | 1.1–1.3 | 3 | 1 |
  | `TABLE_BASE_BITS_ALPHA` (unpooled) | 4.0–4.1 | 3 | 4 |

  `TABLE_BLOCKED_SYNC_ALPHA` stays unfitted, since no run blocked a row.
  `replay` stays withheld at every pool size, because `replay_batch` dominates
  it and moves with every other point. A first version closed pools on a
  duration (50 µs). That selects samples by the measured time and inflates R²;
  its fits happened to agree with the count-based ones here, but the option
  now closes pools on a count only (`docs/TICKS.md`). The tick count of a
  converged 1UBI run hardly moved (33.5 G against 34.0 G), and neither did its
  time on performance cores. On graph13 the ticks per iteration fell by 1.4×
  (15.6 G against 21.9 G at iteration 3022), in line with the time, so a
  tick-budgeted run on CELAR buys about 1.2–1.5× the work it did.
- **Where the time goes now** (graph13, `perf`): conflict analysis 23%, guided
  replay 22% (table replay 17%, of which the support test is small; the rest
  is `force` and its notifications), table propagation 11%, `bin_supported`
  3.5%. The next item is proposal A.


## Factored member rows in conflict analysis (2026-11-11) — rejected

Proposal A of "The gap to toulbar2 on weighted CSP input". A tuple indicator
occurs only in the marginalization rows of its cost function, so its
coefficient in a direction is the sum of the multipliers of those rows. The
first part of the proposal kept member rows factored during resolution:
`add_row` on a member row recorded the row's multiplier and the dense
coefficient of the value indicator only, a tuple indicator's coefficient was
read as its dense part plus the multipliers of its rows (`arity` loads), and the
tuple coefficients were expanded into the dense direction once per candidate,
before the step. Learned and nested-support rows that mention a tuple indicator
kept writing dense coefficients, and the two parts were summed wherever a
coefficient was read. Ablation flag `--no-factored-rows`; the expansion had its
own region and constant.

**Same trajectory**: the `--verb` step lines matched `--no-factored-rows` on
graph13, scen07 and 1UBI.

**2–3% slower.** Cycles over a full run, `perf stat -e cycles`, `taskset -c 2`,
two runs each:

| instance | factored | dense | ratio |
|---|---:|---:|---:|
| CELAR scen07_r | 534.0 G, 530.1 G | 516.5 G, 516.1 G | 1.034, 1.027 |
| CELAR graph13_r | 1564.4 G, 1565.3 G | 1532.9 G, 1539.8 G | 1.021, 1.017 |
| ProteinDesign 1UBI | 146.9 G, 147.8 G | 142.4 G, 143.9 G | 1.032, 1.027 |

The profile on scen07 shows why. `add_row`'s self time fell from 13.4% to
1.4%, but the expansion took 9.2% (inclusive), the factored part of coefficient
reads 4.8% and `ReasonRows::coeff` 6.6%, while `set_coeff_with_source` (3.6%),
`Direction::reset` (3.0%) and `gather` (5.3%) stayed. A member row enters a
resolution about once per analysis, so deferring its coefficients saves no
writes: the expansion writes every entry `add_row` used to, and each read of a
tuple coefficient during resolution pays the extra loads on top.

**What would be needed instead.** The gain is only there if the dense
direction is never formed: the step built from the factored rows directly
(breakpoints from `cost / multiplier sums` as toulbar2 does in its pass 2),
skipping the expansion, the reset and the gather. Every reader of the dense
direction would have to accept the factored form: the EPT gather and its users,
the variables a step introduces and the seed update of touched columns, the
Farkas oracle and the direction log. Estimated 5–10% on CELAR for an invasive
change; not attempted ("Factored tuple coefficients: sized, not pursued",
below).

Reverted; nothing retained in the code.


## Lowering θ by a patch (2026-11-11)

Proposal C of "The gap to toulbar2 on weighted CSP input". Each θ level began
with two passes over every column: `next_theta` for the largest reduced cost
below θ, and the rebuild of the seed base, which re-tests every column against
the threshold and rebuilds the table base (supports, bitsets, lists) from all
tuples. On 1UBI after B that was 45% of the run: `rebuild_virtual_base` 33%
(table base 20%, seed test 13%) and `next_theta` 10%, over 372 levels.

Lowering θ only adds seeds, so the base can follow θ down by the same patch a
step uses. Columns are bucketed by `⌊log2 |rc|⌋`; a step moves the columns it
changes, the largest reduced cost below θ is read downward from θ's bucket, and
the new seeds are the bucketed columns in `[θ_new, θ_old)` plus those the
rounding-zero flags kept out. ALGORITHM.md §6.3, "Lowering θ". Retained,
default on; `--no-theta-buckets` rebuilds at every level.

**Same trajectory, but only with the table lists in rebuild order.** The first
version patched the table base and diverged at the fifth level of 1UBI (one
more step at θ = 529.6). Patching appends to the per-group lists a pass starts
from (rows without support, tuples seeded to 1, rows seeded to 0), and their
order is the order of the first fixings of the pass. A full table rebuild after
the patch restored the trajectory; so does `relist_base`, which filters and
sorts only the listed groups' lists and orders the groups as a rebuild does.
The order of the virtual literals on the trail did not matter.
`wcsp_tests::theta_buckets_follow_the_same_trajectory` checks bound, steps,
levels and restarts on 1000 random instances (about a quarter lower θ). Debug
builds check the bucketed θ against the full scan and every bucket key at each
lowering; no disagreement in the tests or in 3·10^9-tick runs of graph13,
scen07 and 1UBI with the `release-debug` profile.

**Measurements.** Full runs to convergence, dyadic, on and off concurrently on
two physical P-cores (CPUs 0 and 2), swapped for the second round; P-core
cycles from `perf stat`:

| instance | levels (restarts) | on | off | off / on | ticks on | ticks off |
|---|---:|---:|---:|---:|---:|---:|
| ProteinDesign 1UBI | 372 (8) | 97.4 G, 89.8 G | 152.7 G, 146.3 G | 1.57, 1.63 | 18.3 G | 34.2 G |
| CELAR scen07_r | 1797 (55) | 336.5 G, 335.1 G | 516.7 G, 519.0 G | 1.54, 1.55 | 86.9 G | 134.8 G |
| CELAR graph13_r | 2835 (98) | 931.8 G, 922.6 G | 1537.6 G, 1544.3 G | 1.65, 1.67 | 205.5 G | 361.0 G |

Identical bounds (373150.815276, 29788.727720, 9356.342691) and iteration
counts. Wall time 24 s against 38 s on 1UBI, 110 s against 156 s on scen07, 300
s against 456 s on graph13. The gain on CELAR was not expected: the 60 s
profiles that sized C saw 28–42 levels, but a run to convergence restarts 55
and 98 times, and every restart goes through the levels again from the top.
A first measurement pinned the second run to CPU 4, an efficiency core, and
read 1.4–2.0×; the ratio above is from P-cores only. Over the first 60 s of
graph13 and scen07, C changes the time per iteration by less than 5% (the
rerun in "The gap to toulbar2", above): at 28–42 levels the rebuilds were a
small share, and the gain comes from the restarts of the convergence tail.

**Seconds depend on the partner run.** The 38 s above and the 43.1–43.3 s of
the bitsets table ("Bitset supports for binary tables", above) are the same
1UBI configuration (bitsets on, θ rebuilt at every level), and both are right
for their conditions. Remeasured 2026-11-11 at ebc43f1c, 1UBI to convergence,
the `Time:` line and `perf stat -e cycles`, two configurations at a time on
CPUs 0 and 2, swapped for the second round, or one alone on CPU 0:

| configuration | other core runs | wall | cycles |
|---|---|---:|---:|
| θ rebuilt | the default (24 s) | 38.0 s, 40.6 s | 151.2 G, 147.5 G |
| θ rebuilt | θ rebuilt, old support test (42.6–44.2 s) | 47.3 s, 44.7 s | 146.5 G, 145.1 G |
| θ rebuilt | nothing | 34.2 s | 141.5 G |
| default | θ rebuilt | 24.0 s, 24.8 s | 96.4 G, 91.1 G |
| default | default, old support test (27 s) | 25.9 s, 25.1 s | 90.2 G, 88.9 G |
| default | nothing | 18.2 s | 91.7 G |

Cycles move by under 9% across these conditions, wall time by up to 1.4×. The
cycles per second of the `Time:` line say the clock moves: 3.6–4.0 GHz for
the θ-rebuilt run beside the short default run and 3.1–3.2 GHz beside a run of
its own length.
Presumably (not measured further) the machine holds a higher clock with one
P-core busy than with two, and beside the default run the θ-rebuilt run is
alone for its last 14 s. So the 38 s comes from a pairing with the short run
and the 43 s from a pairing with a long one. Off against on by cycles: 1.57
and 1.62 side by side, 1.54 alone, as in the table above.

**Ticks.** Three new constants, each with its own region
(`theta_buckets_scan`, `theta_buckets_collect`, `theta_buckets_relist`,
`table_base_relist`). `vac-calibrate` at 3·10^9 ticks on graph13, scen07, 1UBI,
domset-mw19-19, ba-rdc4-fibo and problem.lp (1.18–2.77 ns/tick per instance,
1.33 on average) fitted them unpooled, the occurrences being long enough:

| constant | fitted (ns/item) | R² | was | now |
|---|---|---:|---:|---:|
| `BUCKET_READ_ALPHA` (scan, collect) | 9.2–9.8 | 0.95–1.00 | 10 | 10 |
| `BUCKET_RELIST_ALPHA` | 1.5 | 1.00 | 2 | 2 |
| `TABLE_RELIST_ALPHA` | 6.1 | 1.00 | 4 | 6 |

Off against on, the tick ratio matches the cycle ratio on scen07 (1.55
against 1.54–1.55) and is 6% over it on graph13 (1.76 against 1.65–1.67), but
15–20% over it on 1UBI (1.87 against 1.54–1.63). The patch path is not what is
underpriced there. `vac-calibrate` on 1UBI to convergence, alone on CPU 0,
traces kept, read 1.019 ns/tick for the run with buckets and 1.034 without
(18.65 s against 35.41 s traced, 1.90×), but the second run was at a lower
clock: regions doing identical work in both (`ept_step_size`,
`ept_structural_step`, `ca_resolve_group`, `ca_reset`, `ept_apply_step`, and
`table_dac` and `foic_pass` before the first θ level) ran 1.09–1.19× slower
in it. In the run with buckets, the regions on the patch path are at or
below the run's average of 1.004 ns/tick, except the small
`le_allowance_rebuild`: `theta_buckets_scan` 0.80, `theta_buckets_collect`
1.03, `virtual_base_lower` 0.91, its `table_base_patch` 0.76,
`table_base_relist` 0.92, `le_allowance_rebuild` 1.47 (32 ms in all),
`virtual_base_update` 0.95. What the run without buckets
has and the other does not is priced high: `theta_scan` (`next_theta`'s scan
of every column, 4.93 G ticks, 14% of that run) at 0.73 ns/tick against the
run's 1.025, and the rebuild (`virtual_base_rebuild` 1.09, `table_base_rebuild`
0.95; 11.6 G ticks, a third of the run) below the shared regions, which ran at
1.09–1.19× their rate in the other run. The `perf record` cycle profiles of
the two configurations (side by side, from "Bitset supports" above) agree:
`next_theta`'s scan takes 2.8 cycles per tick and the rebuild 4.1, against the
run's 4.4. A scan at 0.6–0.7× its run's rate over 14% of the ticks and a
rebuild at 0.8–0.9× over a third account for most of the gap. Both are on
the ablation path, and both are inside the 3× band.

The one piece of work with no charge is the bucket update of each dirty
column in `virtual_base_update`, which rides on `VSEED_PATCH_ALPHA`. Cycles
inclusive in `update_virtual_base_dirty`: 14.3 G with buckets and 10.7 G
without, over about 174 M dirty columns, so about 20 cycles a column, 3–4%
of the run with buckets. The fitted cost per dirty column says the same:
13.4–13.9 ns with buckets against 10.0–11.5 without on 1UBI, 8.3–9.6 against
6.6–9.5 on CELAR. `VSEED_PATCH_ALPHA` (14) is above every one of these fits,
so the region prices at its run's rate on 1UBI (0.95 against 1.00) and below
it on CELAR. A charge for the update alone would push the region further from
the average, and refitting it with `VSEED_PATCH_ALPHA` is a change of a few
percent. Left as it is.

Per-instance rates at 3·10^9 ticks (process ns/tick; charged-region average),
one at a time on CPU 0, with buckets and without: 1UBI 1.175 (1.108) and
1.115 (1.047); scen07 1.027 (0.982) and 0.992 (0.950); graph13 1.353 (1.256)
and 1.508 (1.397). At that budget the runs see 18–20 θ levels and no restart,
so the two configurations do almost the same work, and the gap between them
on graph13 is again the clock: the shared regions ran 1.1–1.35× slower in the
second run. With buckets, the patch path's regions against their run's
average: `virtual_base_update` 0.64–0.99, `table_base_patch` under it
1.23–1.95 (R² 0.46–0.60, and the same without buckets, 1.16–1.93), under
`virtual_base_lower` 0.50–0.88, `theta_buckets_scan` 0.78–1.05,
`theta_buckets_collect` 0.63–1.05, `table_base_relist` 1.09–1.41. The
largest departure is that `table_base_patch` on scen07, 1.95 against 0.98,
51 ms of 3.1 s, with or without buckets. No constant changed.

**Regression corpus re-pinned.** Three dyadic rows (domset-mw19-19,
ba-rdc4-fibo with and without `--knapsack`) and seven rational rows
(very-long-running, problem.lp unbounded and at `--upper-bound` 148000, 150000
and 200000, ba-rdc4-fibo twice) moved: 8 up, the two rational ba-rdc4-fibo
rows down by under 10^-7. All ten are VeriPB-verified. The reasoning did not
change: with `--no-restart` every one of them gives the same bound on and off.
They move because run control counts in ticks: each of these solves ends a run
at the restart's tick cap in at least one of the two settings, and with cheaper
θ levels more iterations fit under the cap (domset-mw19-19 continues from θ ≈
0.123, where the rebuilt run was capped, to 0.062). `docs/TICKS.md` said tick
constants could not move the corpus; corrected.


## Factored tuple coefficients: sized, not pursued (2026-11-11)

The two changes left from "The gap to toulbar2 on weighted CSP input", both
resting on a tuple indicator's coefficient being the sum of the multipliers of
its marginalization rows:

- **The step from the factored rows** (A, second part): never form the dense
  direction; read breakpoints from the factored rows, skipping the
  expansion, `Direction::reset` and `gather`. Every reader of the dense
  direction changes (the EPT gather and its users, the variables a step
  introduces, the seed update of touched columns, the Farkas oracle, the
  direction log).
- **Tuple reduced costs from row multipliers** (D): `ReducedCosts` returns a
  tuple indicator's reduced cost as its objective coefficient minus the
  multipliers of its rows, and a step writes the multipliers only.

**Ceiling.** Profiles of the default after C (`perf record -F 499 --call-graph
fp`, P-cores; graph13 and scen07 for 60 s, 1UBI to convergence), inclusive
shares of the work the two changes would remove at most:

| | graph13 | scen07 | 1UBI |
|---|---:|---:|---:|
| `add_row` | 8.3% | 13.2% | 13.6% |
| `Direction::reset` | 2.3% | 3.7% | 4.9% |
| `gather` | 4.1% | 7.4% | 7.3% |
| `write_prechecked` | 1.1% | 1.9% | 2.8% |
| total | 15.8% | 26.2% | 28.5% |
| speedup if all of it went | 1.19× | 1.35× | 1.40× |

That is a ceiling, not an estimate: `add_row` still writes the value
indicators' coefficients, and every tuple read gains `arity` loads, which is
what made A's first part 2–3% slower. What stays: the breakpoint pass
(`structural_step`, 9–16%, the reads toulbar2 pays too), the representability
check (`precheck_ept`, 5–10%) and the seed update of touched columns
(`update_virtual_base_dirty`, 7–14%), since a tuple's reduced cost still moves
at every step. Removing those as well needs toulbar2's threshold as a
comparison at read time (its difference 4), a third redesign; the ceiling with
it is 1.40×, 1.85× and 2.09×.

**Not pursued.** Both changes serve cost function networks only, and D puts a
branch or `arity` loads on every reduced-cost read the solver makes, on every
input. A realistic gain of perhaps half the ceiling on CELAR does not pay for
that, and on 1UBI the gap to toulbar2 is the iterations EDAC saves it, which
neither change touches.

## Bitsets and θ buckets on the corpora (2026-11-11)

Both switches were measured on three instances when they were committed. This
is the default against each one off on the whole `evalgm` corpus (3008
instances, `--no-table-bitsets`, `--no-theta-buckets`, and both; 3·10^10
ticks, one node type, all four runs of an instance in one task), and the
default against `--no-theta-buckets` on PB25, MaxSAT 2024 and the RoundingSat
dumps (1259 instances). `experiments/2026-11-wcsp-bitsets-buckets`, commit
ebc43f1c.

The switches change what a run is charged, so an equal budget is not equal
work. Times are compared where both runs converge; where a budget ends a run,
only the bound is, and it is read with the ns/tick of each run beside it.

**θ buckets, tables.** Where both converge (2500 instances), buckets off
takes 1.28× the time in total and 1.27× by geometric mean over the 376 runs
of at least 0.5 s: CFN 1.35×, MRF 1.37×, CVPR 1.28×, MaxCSP 0.97×. Bounds
differ on 181 instances, 103 better with buckets and 78 worse (149 of them in
CVPR/GeomSurf-7), which is another fixpoint reached through a different
sequence of restarts. On the 156 instances a budget ends, the bound with
buckets is higher on all of them, but that reading is unfair to the other
side: see ChineseChars below.

**θ buckets, LP input.** Time is flat: buckets off takes 0.99× on MaxSAT 2024
and PB25 and 0.97× on the RoundingSat dumps, for 3% more ticks. Bounds are
better with buckets on 26 converged instances and worse on 2, and better on 15
of the 17 a budget ends. The speed-up belongs to tables; on rows alone the
rebuild it replaces is a small part of a level.

**Two losses of the buckets, with different causes.**

- *CVPR/ChineseChars* (100 instances, none converges): 3·10^10 ticks take
  169 s with buckets and 106 s without (5.5 against 3.7 ns/tick), for the same
  number of levels and iterations. The time is in `table_begin_pass`: 13.3 ns
  per listed row against 5.5, and 77% of it is the load of the list itself.
  The per-group lists of seeded rows were one `Vec` per group. A rebuild fills
  them in row order, so their buffers are allocated in group order; the patch
  adds rows in order of reduced cost, so the buffers end up wherever the
  allocator put them and the scan over the groups misses the cache on each.
  **Fixed:** the three per-group lists are slices of one array each
  (`GroupLists`; a group lists a row at most once, so its slice is as long as
  its range of rows). Locally at 3·10^9 ticks the solve takes 8.2 s instead of
  10.6 s, against 8.0 s with buckets off; bounds and ticks are unchanged.
- *CP/VRP* (`P-n51-k10`: 114 s against 71 s, bound 387.8143 against
  387.8142). A restarted run is abandoned when it uses its tick allowance
  without raising the bound. Lowering θ by a patch costs fewer ticks, so the
  restarted runs now finish inside the allowance: 8 restarts and 280 levels
  against 1 abandoned restart and 65 levels. The flat lists do not change
  this. It is the restart rule that needs another look (`OPEN_THREADS.md`,
  "Restarts that gain almost nothing").

**Memory.** Buckets add 40 MB to 6.9 GB on `A-n33-k6` (0.6%). The default
lost 4 more instances than buckets-off to the memory cap, all of them within
that margin of it.

**Bitsets.** Where both converge the bounds are the same on 2511 of 2512
instances. Bitsets off takes 1.06× the time in total, from
MRF/ObjectDetection (1.19×) and CFN/ProteinDesign (1.06×), and 0.96× by
geometric mean, with MRF/DBN at 0.83×.

- *MRF/DBN*: domains of one or two values. A value's one or two tuples are
  tested directly in less time than its mask is built and kept: 2.31 G cycles
  with bitsets against 2.07 G without on `rus_100_200_1_1`, the difference in
  `propagate` and `ensure_domain`, with `bin_supported` no cheaper than the
  `live` it replaces. **Fixed:** a binary cost function gets bitsets only when
  the values of one of its variables have at least 3 tuples each on average
  (`BITSET_MIN_TUPLES_PER_ROW`). DBN then does the same work as with bitsets
  off (2.03 G cycles).
- *ChineseChars* (domain 2): at the budget the bound with bitsets is lower on
  95 of 100 instances. The time per iteration is the same (45.0 against
  45.4 ms); bitsets are charged about 15% more ticks for it. The rule above
  switches them off there too.
- *The 0.96 everywhere else* is not established as a cost of the bitsets.
  Every configuration that ran after the default was about 4% faster in every
  family (`neither` against `no-buckets` is 0.94 as well), which is what an
  effect of the order of the runs would look like, and no instance does the
  same work under both settings to tell them apart. Local cycle counts could
  not resolve it: two identical runs of 3–10 s differed by up to 15%.

**Second run, with both fixes** (`wcspbb2-20261111-204600-ebc43f1c-dirty`, the
code of b5b0dd36; order `no-bitsets`, `default`, `no-buckets`, `default` again).
Time ratios are against the first default run, over converged runs.

- *Order effect:* the second default run takes 0.98 of the first (sum and
  geometric mean, 2513 instances, identical bounds). So about 2% of the 4% in
  the first run was the order; the rest was the small-domain cost.
- *Bitsets are now a gain:* without them 1.07× (sum and geometric mean over
  362 runs ≥ 0.5 s), bounds the same on 2511 of 2512. By family: MRF 1.13
  (Segmentation 1.17, ObjectDetection 1.13, DBN 1.11, ProteinFolding 1.10),
  CFN 1.09 (Warehouse 1.11, ProteinDesign 1.09), CVPR/GeomSurf-7 1.05, WPMS
  1.01, CP 1.00, MaxCSP 0.96 (62 s in total, within the order effect). MRF/DBN
  went from 0.83 to 1.11. Of 145 runs that end on the budget, the bound is
  higher with bitsets on 36, lower on 6 and equal on 103 (the 100 ChineseChars
  instances no longer build bitsets). They stay on by default.
  *Caveat:* `no-bitsets` ran first here, and the order check above compares
  the second and fourth runs only. In the first run the configuration that
  ran first was about 4% slower than every later one, warm-up run or not. So
  part of the 1.07 may be the first position: read the gain as 3–7%, the
  families near 1.05 (GeomSurf-7) as possibly flat, and those at 1.10 and
  above as real. The same position favoured bitsets-off in the first run, so
  the two runs bracket the effect.
- *θ buckets:* without them 1.34× (geometric mean 1.37; CFN 1.60, MRF 1.57,
  CVPR 1.33, MaxCSP 1.00), and the bound is higher with them on all 157 runs
  that end on the budget. ChineseChars now takes 102 s for 3·10^10 ticks with
  buckets against 99 s without (169 s against 106 s before the flat lists).
- *CP/VRP is the one family that loses* (0.81): `P-n51-k10` takes 82.6 s with
  buckets against 61.5 s without for 387.8143 against 387.8142. That is the
  restart rule (docs/OPEN_THREADS.md, "Restarts that gain almost nothing").

**The 299 instances that exit with status 1** are all in WPMS (Haplotyping
100, Upgradeability 100, PackupWeighted 68, PlanningWithPref 22, TimeTabling 8,
MIPLib 1) and all stop in the reader: a cost function needs more than
`max_tuples_per_function` = 10⁷ tuple indicators. They are clauses of 24 to 127
Boolean variables written as a table with default cost 0 and one listed tuple,
so the full table has 2^24 to 2^127 tuples. This is the known limit of "`WPMS/*`
is skipped" above, not a defect. Reading a cost function with default cost 0
and few listed tuples as one row per listed tuple would admit them.

**Not looked at:** one MRF/ObjectDetection instance converges to different
bounds with and without bitsets.

## Watched clauses (2026-11-11)

`WATCHED_PROPAGATION_PLAN.md` (deleted; "The watched-propagation plan,
closed") stages A–C, branch `watched-propagation` (base b5b0dd36), behind `--watched-clauses` (`Solver::set_watched_clauses`,
*Experimental*, default off). A family (`src/clauses.rs`) owns every input
inequality with unit coefficients and degree 1 and propagates both its sides;
the rows are emptied in the working matrix, so the running sums no longer
touch them. `experiments/2026-11-watched-clauses`.

**Stage A: what reads a clause besides its `≥` side.** A throwaway
instrumented build, default configuration, 10^10 ticks:

| instance | `≥` visits | finite allowance | a true literal | gate open | `≤` visits (u = 0) | `≤` forcings |
|---|---:|---:|---:|---:|---:|---:|
| af-synthesis 50_100_4 | 4.47 M | 0.3% | 68% | 14.5% | 48 k (46 k) | 1049 |
| metro 9_9_10 | 29.4 M | 0.2% | 66% | 33% | 97 k | 257 |
| css-refactoring ebay | 14.25 M | 11.9% | 62% | 30% | 7.36 M (7.31 M) | 853 k |
| dalculus f49 | 1.27 M | 2.8% | 55% | — | 92 k | 4341 |
| PB09-50-250 | 634 k | 1.5% | — | — | 26 k | 1835 |

A slack bound on the trail, or a finite slack upper bound, is met on ≈0% of
visits; only `--cut-mode always` pushes slack bounds (PB09: 23 pushes, 11 on
clauses; 684 slack-form runs read 1217 slack terms, 995 of them on clauses).

**Ownership is static per solve,** so the plan's stage B (rows with a finite
allowance stay with running sums) cannot be built: the allowance changes with
every step. A slack form over an owned row is dropped (`cuts.rs`), and clause
minimization skips owned rows, so a zeroed running sum is never read. That is
a loss of slack-form reasoning under cuts, not a soundness risk.

**`≥` side only is not enough.** With the `≤` side of clauses switched off in
both builds the bounds agree (dalc 828.7 M either way), but the default
reaches 933.5 M: the `≤` side carries bound on MaxSAT. Stage C was built
before any measurement of B: at the start of a pass the clauses with a finite
allowance are indexed by literal and checked once, and each literal made true
re-checks the clauses that contain it (`1 + u` true literals force the others
false; more is a conflict). A `≤`-side forcing has kind `Bound`, which
conflict analysis reads on the forced side, and guided replay routes a `Bound`
entry on an owned row to the owning family.

**Checks.** `scripts/random_debug.py` gained `--flags` and `--clausal` (an
instance generator that is mostly clauses; the default random stream is
unchanged): 12,399 instances and 416 k runs over both generators and every
configuration with `--watched-clauses`, `release-debug`, with a check of
both sides of every clause at each quiet fixpoint (`VACLP_CHECK_GROUP_CLOSURE`,
debug builds only): no failure. VeriPB verifies four MaxSAT instances and PB09
with and without `--cut-mode always` locally, and every bound the sweep below
raised (194 on the cluster: 187 in one job, then the 7 largest one per task
with a longer limit, all "VERIFIED BOUNDS"). The regression suite (default configuration) is unchanged.

**Cycles,** CPU 2, 10^10 ticks; every run converges before the budget, two
repeats within 3%:

| instance | default | watched | ratio | iterations | bound |
|---|---:|---:|---:|---|---|
| af-synthesis 50_100_4 | 4.20 G | 2.08 G | 2.02× | 58 → 51 | 9.4435 → 9.5993 |
| metro 9_9_10 | 14.79 G | 7.89 G | 1.87× | 21 → 21 | 3.7851 → 3.7773 |
| css-refactoring ebay | 9.41 G | 5.64 G | 1.67× | 2664 → 2923 | 111901 → 111962 |
| dalculus f49 | 0.75 G | 0.55 G | 1.35× | 143 → 110 | 933.5 M → 881.8 M |
| PB09-50-250 | 0.59 G | 0.43 G | 1.37× | 95 → 67 | −259.79 → −260.79 |

The tick constants of the family were uncalibrated here (`CLAUSE_*` in
`ticks.rs`); af read 14 cycles/tick by default and 19 watched. Calibrated
below.

**Sweep,** PB25 OPT-LIN (413) and MaxSAT 2024 (510), 3·10^10 ticks,
`epyc-9754`, the default run before and after the watched run in each task
(`wclause-20261111-224308`). The two default runs agree on every bound and
differ by 0.97× in time, so the order effect is small.

| corpus | converged | same | higher watched | lower watched | time, sum | time, geo. mean (runs ≥ 0.5 s) |
|---|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | 492 | 289 | 125 | 78 | 0.26× | 0.43× (137) |
| PB25 | 410 | 273 | 53 | 84 | 0.58× | 0.57× (80) |

On the 21 instances where a budget ends at least one run, the watched bound is
higher on 16 and lower on 5. Moves beyond 1% of the bound: MaxSAT 56 up and 28
down, PB25 15 up and 36 down (many on PB06 instances whose bound is near 0).

**Why bounds move.** Most moves keep the run's end reason (99 up and 88 down
both end at the θ floor), and on the instances tried the default itself moves
as much under switches that leave inference unchanged: PB06-10:10 reaches
−0.59 by default, −0.0004 with `--no-replay` and −1.37 with
`--no-quiet-rows`; dalc reaches 830 M with `--no-quiet-rows`, and the watched
build reaches 933.5 M on dalc with `--no-replay` or `--no-theta-buckets`. The
`≤` side is closed at every quiet fixpoint (checked), so these are other
fixpoints (the VAC fixpoint is not unique), not lost
propagation. The family runs its queue to a fixpoint before the rows see its
fixings, unlike the rows' FIFO; processing one batch of literals per call does
not bring the bounds back (PB06-10:10 −0.69, PB10-randf794d2 2642 against 3136
by default), so the order is not the whole cause either.

One mechanism is identified. On PB11-mul_8_11 the watched run stops after 10
iterations at 29 (the default reaches 37.06 in 8841): every variable's
reduced cost is zero, and the θ schedule lowers θ from variable reduced costs
only, so the run ends (`no-reduced-cost`) while row multipliers are still
positive and their `≤` sides, which a lower θ would open, are never tried.
This is not specific to watched clauses; it ends 14 of the moved runs on one
side or the other. Recorded in `OPEN_THREADS.md`.

**Under `--cut-mode always` (2026-11-12).** 3·10^10 ticks; every run
converged except watched ebay before release (budget):

| instance | default | watched, forms dropped | watched, release |
|---|---:|---:|---:|
| dalc | 977.2 M (161 learned) | 933.5 M (55) | 933.5 M (55), 0 released |
| af | 32.44 (1431) | 31.50 (16) | 31.50 (16), 0 released |
| ebay | 117399 | 113114 | 118309, 2279 released |
| PB09 | −231.13 | −226.10 | −215.28 (909 learned), 190 released |
| metro | 6 | 6 | 6 |

A first count of "clauses whose slack enters a learned slack form" read the
grown matrix and so counted learned clauses too; on dalc every such slack is
on a learned row (row ≥ 59323), which the family never owns. Dropping forms
over every clause in the default build does give the watched dalc and af
bounds, but that drops forms over learned clauses, which the watched build
keeps, so it does not explain the watched loss. Neither does the early
`no-reduced-cost` stop (halving θ instead leaves af, dalc and metro
unchanged), nor the owned-row skips in clausal reasons and clause
minimization (removing them leaves the ticks identical). On dalc and af the
watched run settles at another fixpoint, as without cuts.

**Release** (built): when a learned row's slack form is adopted, each input
clause whose slack it reads is given back to the linear rows at the start of
the next pass (`PropagatorKind::release`, `RootClosureCache::release_row`:
the row is refolded into the working matrix, its slacks rebuilt, its `≤`
side scheduled by the rows). The family drops the clause's watchers when it
meets them. Released: PB09 190 of 62994 clauses, ebay 2279 of 135121
(1.7%), dalc and af none. PB09 rises from −226.10 to −215.28 (VeriPB:
verified), at 12× the default's ticks (909 learned rows against 68).

Checks of release: `random_debug.py`, `release-debug`, `--watched-clauses`,
`VACLP_CHECK_GROUP_CLOSURE=1`: seed 501 `--clausal` 17,036 instances and
584 k runs, seed 502 17,789 instances and 587 k runs, no failure.

**Where dalc and af part.** Both builds converge (VAC-consistent) on both
instances. On dalc (`--direction-log`) the two runs learn different rows
from the first iteration with equal gains; at iteration 10 the watched run
combines two learned rows at multiplier 0.5 and gains 51.7 M (879.7 → 931.4 M)
where the default gains 25.9 M, θ then falls to 89523, and the watched run
stalls at 933.5 M with gains of 1–7 while the default climbs to 977 M.
`--queue-seed` 1–8 does not move dalc. Switches that change only scheduling
spread the default as widely as the watched build: dalc by default 977.2 M,
`--no-replay` 977.3, `--no-quiet-rows` 933.5, `--learned-rows-first` 933.5;
watched 933.5 under each except `--learned-rows-first` 881.8. af by default
32.44 / 31.71 / 31.13 / 32.00 (none, `--no-quiet-rows`, `--no-replay`,
`--learned-rows-first`), watched 31.50 / 31.50 / 33.01 / 32.20. Another
fixpoint, selected by propagation order.

**Calibration** (`vac-calibrate`, CPU 2, 10^10 ticks, the five instances).
Watched `propagation` read 18.4 ns/tick, 4.8× the mean of 3.84 (MISPRICED).
A `trace_scope!("clause_run")` on `WatchedClauses::run` isolated it: 17.6
ns/tick, R² 0.94, so the right shape at the wrong scale. `CLAUSE_WATCH_ALPHA`
3 → 13, `CLAUSE_SEARCH_ALPHA` 2 → 9, `CLAUSE_LE_INDEX_ALPHA` 2 → 4
(`CLAUSE_BASE_ALPHA`, `CLAUSE_LE_ALPHA` stay 2). After: `clause_run` 4.97
ns/tick against a mean of 3.48 (1.4×, R² 0.95), `clause_le` 4.1,
`clause_le_index` 3.9, `clause_base` 4.0; per-instance spread watched
2.83–4.44 (1.57×), default 3.30–6.25 (1.9×). Still uncharged: the per-fixing
`notify` and the bit scan of `begin_le_pass`, both small. The cluster sweeps
below ran the binary before this change, so a budget gave watched runs more
work than its ticks said.

**Cycles under `--cut-mode always`** (CPU 2, after the calibration, 3·10^10
ticks): af 223.6 G → 3.0 G, metro 8.8 → 7.1 G, dalc 3.9 → 1.2 G, ebay
142.8 → 297.1 G, PB09 1.6 → 13.5 G (default → watched; ebay and PB09 reach
a higher bound watched). Cycles per tick agree across builds (9–18); with
cuts the time follows how much the run learns, that is the trajectory, more
than the propagation cost.

**Sweep under `--cut-mode always`** (`wccuts-20261112-140037`, same 923
instances, budget and node type as above; `cuts`, then watched with release,
then `cuts` again in each task). The two default runs agree on every
converged bound, at 0.97× in time. Watched against default:

| corpus | converged | same | higher default | higher watched | time, sum | time, geo. mean |
|---|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | 474 | 346 | 67 | 61 | 0.63× | 0.71× |
| PB25 | 399 | 277 | 69 | 53 | 0.72× | 0.75× |

Where a budget ends at least one run (50), the watched bound is higher on 32
and lower on 17. Release fires on 300 instances, 81,696 clauses in all.

The four configurations over both sweeps, against the default without cuts
(time over the 863 instances converged in all four; the two sweeps were
separate jobs, so time across them is rougher than within):

| configuration | converged | higher / lower than default | best of four | time, sum | time, geo. mean |
|---|---:|---:|---:|---:|---:|
| default | 907 | — | 473 | 1070 s | 1.00 |
| watched | 917 | 194 / 167 | 455 | 454 s | 0.55 |
| cuts | 879 | 403 / 137 | 703 | 4660 s | 3.16 |
| cuts, watched | 889 | 395 / 151 | 680 | 3073 s | 2.41 |

**Continuation: are the lower watched bounds fixpoints of the rows too?**
(2026-11-12, `wccont-20261112-154336`, control `wcsame-20261112-155208`.) A
throwaway hook in the binary (`VACLP_CONTINUE`; not committed, its diff is `continue-hook.diff` in the experiment directory) calls `solve()`
a second time from the endpoint, with the clauses on the rows (`0`) or with
the same inference (`same`). The propagation closure at a θ does not depend
on order, so if the rows gain nothing from the watched endpoint, that
endpoint is closed under their inference. It does not show that the path
there lost nothing: a propagation missed at some level can steer the run to
a fixpoint that is closed under both. A second solve also gains by itself
(below), so the rows' gain is compared with the watched continuation's.
Instances where the watched run converged below the default, 245 in all:

| | instances | rows gain nothing | rows gain no more than watched | rows gain more | more by ≥ 10% of the loss |
|---|---:|---:|---:|---:|---:|
| without cuts | 152 | 108 | 33 | 11 | 3 |
| `--cut-mode always` | 133 | 43 | 54 | 36 | 9 |

(13 more did not start below the default on this binary, whose re-priced
ticks move tick-driven decisions under cuts.) dalc and af are in the first
column both ways. Of the three without cuts, dobutsu-shogi ends at 512 in
both builds and every continuation gains (rows 1024, watched 795, default
634: restart budgets, below); Charlotte-mini-24-2 reaches 14100 by the rows
against 8959 watched, but the default's own continuation also climbs, 11047
→ 15157; Charlotte-06-2 reaches 4569 by the rows against 4414 watched and
4732 by default. Under cuts the rows' extra gain may come from learning
rather than propagation: with the rows every clause's slack can enter a
learned row from the start. All 245 go to the closure check
(`VACLP_CHECK_GROUP_CLOSURE` at every quiet fixpoint, `release-debug`): the
47 with an extra gain in `wcclos-20261112-160924`, the other 198 in
`wcclosr-20261112-161301`, since an endpoint the rows cannot improve may
still have been reached by a path that lost propagation. No failure in 490
runs (245 instances, without and with `--cut-mode always`; 480 converge, 10
end on the budget), each at the same bound as the release build, so the
same path: both sides of every watched clause are closed at every quiet
fixpoint. With the rows' running sums complete for a clause, the two
closures agree at each such fixpoint, and the bound moves come from the
order of propagation, the reasons it leaves to conflict analysis, and what
is learned from them, not from lost propagation.

**A second solve gains where the restarts stopped.** The `same` control
gains by ≥ 1% on 4 of the 245 instances by default without cuts and 26
under cuts (≥ 10%: 3 and 12), as much with watched clauses; examples and
the questions it raises are in `OPEN_THREADS.md`, "Restarts that gain almost
nothing".

A heavier check, not built: every propagator produces, for each value of
each unfixed variable, a witness that its constraint can be satisfied with
that value, and an independent routine checks the witnesses. It would catch
missed propagation anywhere along the path, at a cost in code and run time
that is not justified yet.

**Not done.** Whether `--watched-clauses` becomes the default.

## Cut fixes, rounds 1–4 (2026-11-12/13)

Integer (cutting-planes) conflict analysis, `--cut-mode always`, had bugs
that made it lose conflicts (an analysis ending with no learned row) or
learn weak rows. Four rounds of fixes, each measured on the cluster at
3·10^10 ticks per run, on one node type, after a warm-up: PB25 OPT-LIN
(413) and MaxSAT 2024 (510) for rounds 1–2, and 168 WCSP instances
(CFN/SPOT5, CELAR, Pedigree, MRF/Linkage, every sixth of CVPR/GeomSurf-3
and -7) for all four. Scripts and grids:
`experiments/2026-11-cut-fixes` (`deploy*.sh`, `grid*.tsv`, `analyze.py`).
Every cuts result before round 1 is stale. Counts below are instances
with a higher / lower bound.

**Round 1** (f359965d..76375f81; runs `cutfix-`, `cutfixw-20261112-1940*`).
Minimization skips a queued literal no longer false and reads owned rows
like any other; a slack bound is resolved only through a reason that still
implies it; a propagator's explanation is prepared as a reason (weakened,
divided by the pivot's coefficient) before it is added; a counter of lost
conflicts, `cut_lost_conflicts`. Against the code before (`c0`, 768b2329
plus the counter): MaxSAT/PB 58 / 56, lost conflicts 1 on 1 instance
against 46 on 15; WCSP 29 / 31, but lost conflicts *rose* to 472 on 37
instances (95 on 9 before): the table explanations were not reasons on
their own.

**Round 2** (48db7894..f3103f02; `cutfix2-`, `cutfixw2-20261112-2203*`).
A table explains a fixing through a tuple's values when no earlier row
removed it; slack bounds are read as they stood at each step of the walk; a
slack row whose literals violate it is reported as the conflict; the
`≤`-side feasibility test no longer shifts by the slack's lower bound
(isolated as `cle`: 1 / 3 on MaxSAT/PB, none on WCSP). Lost conflicts 0
everywhere. MaxSAT/PB: cuts against round 1 104 / 99; cuts against the
default 400 / 124 (36 runs hit the wall clock, no crash). WCSP: cuts
against round 1 25 / 68, cuts against the default 45 / 49 (round 1: 55 /
24). The cause was 8ecdf5da's reading of the table cover: it read the
explanation alone, so every tuple of the propagating row was cancelled
through value rows even where the resolvent already offset it. Learned rows
grew to ~18k literals and steps to almost nothing; CELAR scen06 went from
3.22 to about 0.

**Bitset fix** (c089b0b6): row bitsets follow tuples another row (a learned
row) fixes to 0 in a pass. Small on its own: 10 / 10, SPOT5 only.

**Round 3** (e07f3adc, c584e442; `cutfixw3-20261113-153405`). A table
explanation is read against the resolvent (resolvent plus explanation
sum), as non-cut analysis reads the direction: it is prepared as a reason
if that keeps the conflict, else added unchanged, else the entry is kept
(counters `cut_explained_prepared`, `cut_explained_unchanged`).
`PropagatorKind::explains_against_resolvent`, tables only. c584e442 then
charges the conflict check its ticks. Against the round-2 code with the
bitset fix (`cb`): 69 / 23. CELAR 7 / 0 (scen06 0 → 3.2, scen07 18,696 →
26,589, scen08 5.9 → 25.7); SPOT5 12 / 6 (about ±2% median, +13.5% /
−4.2% at the ends); Pedigree 6 / 0 and GeomSurf-7 38 / 5, all negligible;
Linkage 6 / 12 (median −1.7%, worst pedigree38 2717 → 2491). Cuts against
the default 56 / 23. Lost conflicts 0. Ticks c/cb geometric mean 0.78,
CELAR 1.41. CELAR runs that hit the budget fall back to adding the
explanation unchanged 288–736 times, and their learned rows stay ~27k
literals. Cluster ns/tick looked 10–25% higher for the new code, but
locally gm182 takes the same cycles in both builds (~2.61·10^9): a
run-order or node effect, so ticks are representative.
VeriPB on the cluster: CELAR scen06 at 3·10^8 and 10^9 ticks, and 24 grid
instances whose bound rose and that added an explanation unchanged (7
CELAR, 4 Pedigree, 11 GeomSurf-7, Linkage pedigree18 and 37): all
verified. Local soaks clean (WCSP debug build 154k runs, VeriPB 126k, WCSP
with VeriPB 95k of which 1,256 took the fallback, `random_debug` 368k).

**Round 4: observed tuples on the trail** (d09395b1, a10340aa;
`cutfixw4-20261113-173321`). A table that derives liveness leaves its dead
tuples off the trail above the root, so a learned row containing a tuple
literal could not propagate on it. Now each tuple a learned row contains is
listed under the member rows of its values (`PropagatorKind::row_learned`),
and a value fixed to 0 above the root fixes its listed tuples to 0
(ALGORITHM.md §7, "Derived liveness"). d09395b1 fixes a bug the change
exposed: a table fixing tuples to 0 wrote them to the trail alone, so a
learned row containing one kept a stale slack; reachable only with
`--no-binary-tables --no-derived-tables` (240 to 138k times per spot run),
never in the default configuration, with or without `--wcsp-ub`. Against
c584e442 (`cb`): CELAR 5 / 0 (scen06 3.22 → 4.94, scen08 24.8 → 28.0,
scen07 +0.9%); SPOT5 8 / 7 (gains +0.6% to +6.1%, on 1401/1405/1407 with
4–5× the learned rows and ticks; losses mostly tiny, 404 −2.8%, 54
−5.1%); Linkage 5 / 7 (pedigree40 +4.3%, pedigree19 −8.3%); Pedigree and
GeomSurf within ±0.15%. Lost conflicts 0; the default (`d`) identical to
round 3. CELAR graph13 observes 1.08 M tuples and pushes 20.4 M fixings.
Profile of CELAR scen08 (5·10^9 ticks, `perf`, one core): the walk over
observed tuples is 1.1% of samples, and the bitset clearing and restoring
it causes takes `set_tuple_bits` from 6.5% to 8.2%: about 3% in all. The
top symbol in both builds is `build_csc_into` (16–18%), which rebuilds the
column index for every learned row (PERF_FINDINGS.md, item 10). Soaks
clean: WCSP 168k runs, with VeriPB 74k, with tables fixing their tuples
171k, `random_debug` 408k.

**The Linkage losses are tolerance stops.** On pedigree19 a step of
non-dyadic length (16/3, 53/3) is rounded down and leaves residues of about
2^-31 in some reduced costs; a later direction bottlenecked by one gains
2^-31, 2^-33, 2^-35, and each such step counts as convergence and ends a
run. c584e442 takes two, then a step of 12 + 2^-31 + 2^-33 recovers them
and it goes on to 3582 in 140 steps; part 1 takes three, which uses up its
runs, and stops at 3285 after 32. Steps below 10^-6 occur on every Linkage
instance looked at, in both builds (pedigree39 0 → 3, ending 11174 →
11007; pedigree40 9 → 16 but ending 5759 → 6008). Tolerance 2^-30 changes
nothing on pedigree19; at 2^-40 both run ~4× longer and end at 3624
(c584e442) and 3671 (part 1). So these losses say when a residue was hit,
not that the bound converged lower. To rethink with the restart rule, without
paying 10× the run time for 0.1% of bound (OPEN_THREADS.md, "One small
step ends the solve" and "Restarts that gain almost nothing").

**Retained:** all four rounds. **Next:** implicit tuple literals in
analysis (OPEN_THREADS.md, "Tuple literals for learned rows and for
analysis", part 2), measured against a10340aa; it replaces the cover, the
against-resolvent reading, its fallback and the conflict check. Also to
revisit under the fixed analysis: nesting under cuts.

## Implicit tuple literals in analysis; learned rows added incrementally (2026-11-13)

Part 2 of OPEN_THREADS.md, "Tuple literals for learned rows and for
analysis", and the speed it needed. Three commits on top of 140795dd (part 1):
1dc1a763 (learned rows added incrementally), e1061ab0 (implicit zeros in
cutting-planes analysis), 485412a6 (guided replay and tuples at 1). Grid:
`experiments/2026-11-13-cut-tuples` (`deploy-wcsp.sh`, `grid-wcsp.tsv`,
`analyze.py`), run `cuttup-20261113-213523`, the same 168 WCSP instances as
the cut fixes, 3·10^10 ticks, one node type, after a warm-up. Baselines: B1 =
`--no-tables`, B2 = `--no-binary-tables --no-derived-tables`.

**Part 2.** A table that derives liveness leaves its dead tuples off the
trail; cutting-planes analysis now reads each as 0 from the first trail
position at which one of its values is 0 and resolves it through that value's
member row (ALGORITHM.md §9.5). The tuple index is shared through an `Arc`, not
copied (memory on the cluster). LP analysis keeps the cover and support
explanations. Also: observed tuples fixed to 1 when their row's value is 1 and
no other tuple of the row is live (`table_observed_ones`), including rows
whose value was seeded to 1 at the start of a pass (`seed_one_rows`; it never
fired on the spot instances, but a debug check of observed tuples,
`VACLP_CHECK_GROUP_CLOSURE=1`, now covers it). A variant resolved an
implicit zero through its row weakened to a clause instead
(`--cut-implicit-clause`, since removed; see below).

**The first build was slow per iteration.** All configurations took 40–58 ms
per iteration on CELAR scen06. The cause was the per-learned-row rebuilds
(PERF_FINDINGS.md item 10 of the earlier list): the column index, the working
matrix refold with its three slacks, and the propagator layout. 1dc1a763 adds
a row to each in place (ALGORITHM.md §9.5, end). It is exact: a build that
does the old rebuilds with the new charges reproduces the previous trajectory
bit for bit. Ticks fall 2–12× on the spot instances, and that alone moves the
trajectory, through the tick-based restart cap (on SPOT5 404 the old build was
capped after 2 restarts, the new one runs 5 to the θ floor) and the
tick-budgeted nested-row detection. Afterwards (ms per iteration, cuts on;
full row / B2 / B1 / clause): scen06 14.3 / 24.4 / 31.5 / 28.0, SPOT5 404
0.074 / 0.184 / 0.138 / 0.254, 28 1.51 / 1.90 / 1.01 / 6.58, 408 0.22 / 0.33 /
0.48 / 0.88, 5 2.64 / 2.82 / 4.96 / 7.81, Linkage pedigree33 0.56 / 0.85 /
0.41 / 0.69, pedigree30 0.35 / 0.40 / 0.71 / 0.46. What a learned row still
costs is PERF_FINDINGS.md item 10.

**Bugs found on the way** (debug builds on the seven spot instances, all four
configurations):
- `file_implicit` skipped a tuple on the trail, but analysis places a tuple at
  the earlier of its trail position and its cause's; a tuple fixed to 0 after
  its cause was never resolved and the resolvent lost the conflict.
- `substitute_at` substituted a slack only when its row contained the trail
  variable itself; an implicit zero that variable causes tightens the slack's
  range too.
- Guided replay could run a derived-support rule before the cost function
  had fixed the values of its tuples at 1 (seeded to 1 at the start of the
  pass). A tuple at 1 whose value another cost function had removed read as
  dead, so the rule acted on a trail already in conflict without reporting
  it, and analysis failed "resolution keeps the conflict" (pedigree30).
  Replay now skips such a cost function's rules until it has run. Not
  cut-specific: without cuts pedigree30 goes 6342.94 → 6342.88, the other spot
  instances are unchanged.
- In the incremental fold, after a large restart the working slack is a copy
  of the seed base, which already holds seed changes the trail has yet to
  receive; a new row took the trail's state and drifted (scen06, B1 and B2).

Checks: tests and clippy on both backends; debug runs of the spot set clean
in all four configurations; VeriPB verifies full-row proofs of SPOT5 404, 28,
5, 408 and Linkage pedigree30 (6842 ≤ obj), pedigree33, and the clause proof
of 404.

**Grid** (higher / lower bounds; time = geometric mean of the wall-time ratio
over runs of ≥ 0.5 s where both converge):

| pair | CELAR | Pedigree | SPOT5 | GS-3 | GS-7 | Linkage | all | time |
|---|---|---|---|---|---|---|---|---|
| full row vs part 1 (`c`/`cb`) | 3/3 | 2/1 | 7/8 | 0/0 | 21/17 | 9/4 | 42/33 | 0.21 |
| B2 vs B2 on part 1 | 4/1 | 2/0 | 5/6 | 0/0 | 8/20 | 5/5 | 24/32 | 0.41 |
| clause vs full row | 5/1 | 0/4 | 7/10 | 0/1 | 2/37 | 3/13 | 17/66 | 2.39 |
| full row vs B2 | 4/2 | 3/1 | 9/9 | 0/0 | 13/19 | 6/7 | 35/38 | 0.65 |
| full row vs B1 | 1/6 | 1/2 | 8/11 | 0/0 | 0/30 | 11/5 | 21/54 | 0.53 |
| full row vs cuts off | 1/5 | 2/1 | 20/0 | 1/0 | 14/19 | 17/0 | 55/25 | 2.37 |
| B1 cuts vs B1 off | 3/2 | 1/0 | 20/0 | 0/0 | 1/0 | 17/0 | 42/2 | 1.36 |
| tables vs B1, cuts off | 5/2 | 2/2 | 1/14 | 0/1 | 0/31 | 8/10 | 16/60 | 0.29 |

ms per iteration (geometric mean, runs of ≥ 20 iterations), cuts on, full row
/ part 1 / B2 / B1: CELAR 127 / 296 / 137 / 161, Pedigree 29 / 51 / 39 / 41,
SPOT5 1.7 / 5.0 / 2.9 / 3.1, GeomSurf-3 1.0 / 2.2 / 1.7 / 0.7, GeomSurf-7
2.0 / 10.1 / 3.4 / 2.4, Linkage 0.65 / 0.98 / 0.67 / 0.96. One run failed:
gm247 under the clause variant hit the 240 s per-configuration wall clock.

Reading: the full-row variant is 4.8× faster than part 1 and the fastest per
iteration except on GeomSurf-3. Its bounds are even against part 1 and B2.
Against B1 it loses, mostly on GeomSurf-7 (0 / 30), but tables lose there
without cuts too (0 / 31), so that is the table propagators, not part 2.
The clause variant is worse on bounds (17 / 66) and 5× slower on GeomSurf-7.

**Retained:** all three commits; the full-row resolution is the default in
cut mode.

**Clause variant removed (2026-11-14).** Its learned rows are much shorter
(SPOT5 404: 74 literals against 400; pedigree30: 5.3 k against 79 k), and it
won on CELAR (5 / 1; scen06 7.61 against 3.82), but it lost 17 / 66 overall
and was 5× slower on GeomSurf-7. The flag, the option and the clause branch
of the resolution are gone; full-row bounds are unchanged. Not tried: choosing
per row by length, clause where the full row is long.

**A tuple both 0 and 1 (2026-11-14).** The first WCSP soaks after part 2
failed the debug assertion "resolution keeps the conflict" on 15 of about
100 k random instances (98 runs; 472bd70a too, so part 2 itself), always with
binary tables. A tuple is an implicit zero from the position where its other
value is 0, but no propagator writes it on the trail, so a row that does not
see the zero may still propagate the tuple to 1. Past the later of the two,
the trail is contradictory, and reasons there read either value: the binary
table removed a value whose tuples were all 0, while a value row propagated
its value to 1 from the same tuple at 1. The analysis read the trail entry
alone, so the tuple was unassigned where the first kind of reason needed a 0.

A first fix placed the tuple at its zero everywhere. It cleared all 15, and
the next soak failed the same assertion on a new instance under
`--cut-minimize step`, where the 1 came first and a value row's propagation
needed it. The fix kept: where the resolvent's past holds both, the term
reads as the value that falsifies it; where it holds one, that one. The walk
resolves the later where it passes it: the trail entry as any other, the
zero at its cause (a tuple at 1 is filed as an implicit zero whatever the
order). Spot instances keep their bounds and learned rows; ticks rise by
under 0.01 % (tuples at 1 now read their causes). Test
`a_tuple_both_zero_and_one_reads_as_falsifying`, from the two smallest
instances, one for each order.

## Review of the watched-propagation branch (2026-11-13)

A review of f9302311..472bd70a plus the uncommitted removal of
`--cut-implicit-clause`: correctness, whether the performance claims above
were measured soundly, the missed-propagation bugs, and simpler options.
Nothing in the code was changed. Scripts:
`experiments/2026-11-watched-clauses/by-bound-move.py` and `per-iteration.py`
(`RUN_DIR BASE CONFIG`).

**Correctness: no bug found.** The watch invariants of `src/clauses.rs` hold
by reading at the root (a literal false at the root is watched only when the
clause has fewer than two literals not false there), under the seed base and
within a pass. Release, the routing of replay and the cuts are consistent:
only `slack_rows.rs` reads running sums, and only of released rows. The
soaks of rounds 3 and 4 and of part 2 did not pass `--watched-clauses`, so
the family had not run against 1dc1a763 (learned rows added incrementally).
Two `random_debug.py` soaks of 15 minutes on the `release-debug` build,
`--flags=--watched-clauses`, `VACLP_CHECK_GROUP_CLOSURE=1`, seeds 9101
(`--clausal`) and 9102: 16,660 instances, 610 k runs, no failure. Not done:
the test suite on the uncommitted removal, which reads as equivalent to the
former full-row branch. `--knapsack --watched-clauses` never offers an owned
clause to the knapsack level (the plan's open question), silently.

**The sweep's time ratios mix speed with trajectory.** `wclause-20261111-224308`
split by how the bound moved (converged runs; geometric means over runs of at
least 0.5 s in both configurations):

| corpus | bound | n | time, sum | iterations, sum | time per iteration, geo. mean |
|---|---|---:|---:|---:|---:|
| PB25 | same | 273 | 0.87× | 1.00× | 0.86× |
| PB25 | watched higher | 53 | 0.67× | 1.12× | 0.47× |
| PB25 | watched lower | 84 | 0.48× | 0.69× | 0.75× |
| MaxSAT 2024 | same | 289 | 0.39× | 0.99× | 0.64× |
| MaxSAT 2024 | watched higher | 125 | 0.22× | 1.40× | 0.30× |
| MaxSAT 2024 | watched lower | 78 | 0.20× | 0.57× | 0.40× |

On PB25 with an unchanged bound the gain is 13%; much of the 0.58× is runs
that end earlier at a lower bound (PB11-mul_8_11: 8841 → 10 iterations,
37.06 → 29, 24.9 → 6.7 s). On MaxSAT the gain per iteration is real (0.35×
over all converged runs, 0.64× at equal bounds), but the 0.26× sum is led by
trajectory changes (CSG150-150-55: 2294 → 62 iterations, 191 → 3.4 s). Under
`--cut-mode always` (`wccuts-20261112-140037`) the time at equal bounds is
0.83× on MaxSAT (n = 119) and 0.85× on PB25 (n = 47), against the 0.63× and
0.72× quoted. Report time per iteration and the equal-bound subset from now
on.

**The sweeps are of a binary that is not the committed one.** Both ran before
the `CLAUSE_*` calibration, which moves the tick-driven restart decisions, and
the cuts sweep ran before the cut fixes (stale by the note at the top of
"Watched clauses"). No sweep of `--watched-clauses` on the committed code
exists.

**The `≤` side of the family is rebuilt and rechecked at every pass.**
css-refactoring ebay, `--watched-clauses`, 10^10 ticks (`perf`, CPU 2, with
soaks running on other cores, so shares only): `begin_le_pass` 22% of
samples, `le_check` 11%, the family's `replay` 9%, `propagate` 9%. Counters:
`le_clauses` 13.7 M over 2923 iterations (about 4700 clauses indexed per
pass), `le_checks` 15.3 M, so 13.7 M of them are the check of every clause at
the start of a pass and 1.6 M follow a literal made true; watcher visits
6.7 M. On af-synthesis the family's `propagate` is 2.8% and the `≤` side
negligible (`le_clauses` 35 k). The allowance changes only on the rows a step
touches (`dirty_rows` in the base patch) and when θ moves, so the index can be
kept across passes and patched. Not built.

**Watched clauses were measured against counting as it stands.** Stage D of
the plan (the layout of the running sums) was skipped. In the default build a
fixing walks its column twice, once to update the sums and once to enqueue
every row, and the forcing test is made when the row is dequeued; 57–94% of
those visits find nothing to force ("Row loads and forcing scans by row
kind"). Profile of the default build, same conditions: af-synthesis
`propagate_bounds_side` 23%, `on_fix` 10%, `on_unfix` 10%; ebay 32%, 12%,
12%. The papers' point is that counting done carefully is level with watches.
See PERF_FINDINGS.md §8, "Counting, done carefully".

**Part 2's 4.8× is mostly 1dc1a763.** `cuttup-20261113-213523` has no
configuration that separates implicit zeros (e1061ab0) from learned rows
added incrementally. The one pair without implicit zeros on either side,
`cB2` against `cB2b`, is already 0.41×, against 0.21× for `c` against `cb`.
Part 2 also raises the fixings of observed tuples from 109 M (`cb`) to 366 M
(`c`) over the 168 instances (observed tuples 5.1 M → 7.3 M): resolving
through the whole row puts more tuples into learned rows.

**The round-3 fallback is dead.** In that grid `cut_explained_unchanged` is 0
in every current configuration (515 in `cb` only), and
`cut_explained_prepared` is 0 in `c` and positive only under
`--no-binary-tables --no-derived-tables` (970 k). The "added unchanged"
branch and its conflict check can be removed.

**Tables with cuts against rows with cuts.** `c` against `cB1` is 21 / 54 at
0.53× time; 30 of the 54 are GeomSurf-7, where tables lose 0 / 31 without
cuts too (sizes not checked here). Without GeomSurf-7 it is 21 / 24: the
table and tuple code under cuts buys about 1.9× in time and no bound.
Weakening tuple terms to value indicators, which would keep learned rows free
of tuples, is what the removed clause variant did (17 / 66), so it is not a
missed option.

**What the missed-propagation bugs share.** (1) State kept off the trail
(dead tuples, slack bounds, implicit zeros), which a reader of the trail
alone misses: d09395b1, a10340aa, `file_implicit`, `substitute_at`. (2)
Several copies of one state, each patched incrementally (three slacks, row
bitsets, base lists): c089b0b6, the fold drift after a large restart. (3)
Guided replay running a propagator before those it depends on: 485412a6.
Each was found through a moved bound or a lost conflict, not by a check. The
closure check runs only on passes that end without a conflict and covers the
families, not learned rows over tuple literals; the witness check described
under "Watched clauses" is the missing piece. Still open of this kind: the θ
schedule that stops on variable reduced costs alone (OPEN_THREADS.md).

**Not fetched:** `mpcuts-20261113-222145` (the MaxSAT/PB check of 1dc1a763)
and `mse18cuts-20261113-222225` have an `.env` and no outputs.

**Order proposed:** make the `≤` index persistent; build the enqueue test on
main as the baseline; rerun the watched sweep on the committed code; then
decide on the default.

## Near and watched clauses as the default (2026-11-14)

**Both defaults change:** `--step-rule near` again (interior since c26a015c,
"Interior as the default"), and watched clauses on (`--no-watched-clauses`
turns them off). Deliberately not bit-identical; manifests re-pinned below.
`experiments/2026-11-14-mse18-watched` (`compare.py`, `interior-gain.py`,
`summary.txt`).

**The long tail on MaxSAT 2018.** Against the October binary (ee0cd11d), 18
cluster-expansion instances (weights ≈10^13) took 10–44× the ticks and about
60× the iterations for a lower bound, and 10 more reached the 900 s limit. A
bisect on IS17 points at c26a015c. IS17 at 5b3c0d80, the interior rule split
between directions and rows (`--step-rule interior-directions` /
`interior-rows`):

| step rule | bound | ticks | iterations | θ levels | F∅IC passes | rows stopped at the interval's end |
|---|---|---:|---:|---:|---:|---:|
| near | 7.042e13 | 1.98·10^9 | 2342 | 43 | 1 | 125 |
| interior, directions | 7.001e13 | 4.1·10^9 | 7389 | 161 | 1 | 125 |
| interior, rows | 6.589e13 | 9.4·10^9 | 18887 | 122 | 35 | 51585 |
| interior (both) | 6.595e13 at 2·10^10 | 1.2·10^11 to converge | 32359 | 94 | 35 | — |

The bound is lost in F∅IC: a midpoint step on a single row leaves the row
short of its optimum, and F∅IC makes 35 passes of tiny steps to a lower
fixpoint. Interior along directions costs ticks (more θ levels) and 0.6% of
the bound.

**MaxSAT 2018, 1189 instances, one node type** (`epyc-9754`, 900 s), all at
5b3c0d80: jobs 3349187 (`mse18w`: D&W, the default and cuts with and
without watched clauses, and the October binary), 3350102 (`mse18sn`, near)
and 3350831 (`mse18snw`, near and watched). 1176 names match. Bounds as
higher / lower; time and ticks as geometric means.

| pair | bound | time | ticks | killed at 900 s |
|---|---|---:|---:|---|
| watched vs counting, default | 255 / 181 | 0.68 (sum 0.58) | 0.67 | 46 → 28 |
| watched vs counting, cuts | 204 / 186 | 0.82 (sum 0.77) | 0.81 | 22 → 13 |
| near vs interior, default | 108 / 128 | 0.95 (sum 0.61) | 0.91 | 46 → 37 |
| near vs interior, cuts | 99 / 161 | 0.78 (sum 0.64) | 0.80 | 22 → 14 |
| near + watched vs interior, default | 273 / 164 | 0.65 (sum 0.37) | 0.62 | 46 → 25 |
| near + watched vs interior, cuts | 186 / 222 | 0.63 (sum 0.49) | 0.65 | 22 → 9 |

Watched against counting split by how the bound moved (runs both finished;
time per iteration over runs of at least 0.5 s in both), as the review of the
branch asked:

| | bound | n | time, sum | iterations, sum | time per iteration |
|---|---|---:|---:|---:|---:|
| near, default | same | 739 | 0.71 | 0.99 | 0.68 |
| | watched higher | 254 | 0.40 | 0.62 | 0.58 |
| | watched lower | 146 | 0.27 | 0.31 | 0.97 |
| near, cuts | same | 804 | 0.68 | 0.99 | 0.76 |
| | watched higher | 194 | 0.64 | 1.45 | 0.63 |
| | watched lower | 161 | 0.86 | 1.06 | 0.76 |

At equal bounds an iteration costs 0.68× (0.76× under cuts) on the committed
code. Without cuts 593 instances reach the LP optimum with watched clauses,
565 without.

**What interior buys,** watched clauses on both sides, runs both finished;
gain relative to the bound, "integer" when the ceiling of the bound moves:

| | interior higher | median gain | integer | near higher | median gain | integer | interior ticks, geo (total) |
|---|---:|---:|---:|---:|---:|---:|---:|
| default | 94 | 0.07% | 48 | 82 | 0.16% | 52 | 1.10 (1.82) |
| cuts | 157 | 2.8% | 133 | 88 | 1.3% | 68 | 1.27 (1.51) |

Without cuts a wash, apart from cluster expansion (near higher on 19 of 20,
interior 11.8× the ticks). Under cuts interior's gains come from a few
families, at a multiple of the ticks: spot5 21 / 1 (7.0×), af 21 / 2 (4.3×),
auc 15 / 0 (5.7×), css 11 / 0 (4.5×), kbtree 8 / 0 (12×); near wins tcp
14 / 8, cluster 15 / 5, csg 5 / 1, mancoosi 5 / 1. The near runs converge,
so these are other fixpoints, not runs cut short. Open thread: "The interior
step rule under cuts".

**Against D&W** (dw-inf, same job and node type): the default with interior
227 / 252 at 1.89× time (sum 1.43); near + watched 266 / 204 at 1.24× (sum
0.61); cuts, near + watched, 560 / 121 at 1.32× (sum 0.41). `dw-top` against
`dw-inf`: 121 / 257, 0.37× time.

**The October binary against 5b3c0d80,** default, same nodes: 192 / 162 on
bounds, time 1.00× (sum 1.50, the cluster-expansion tail); with near, sum 0.96.

**Lowering θ by a patch put the seeds in another order.** With near the
default, `theta_buckets_follow_the_same_trajectory` failed on one random
WCSP of 1000 (same bound, 7 against 9 θ levels; with derived tables only).
The seed set was the same, but a rebuild pushes the virtual segment in
variable order and a patch appends (and swap-removes), so conflict analysis
read the seeds in another order and found another direction. Lowering θ by
a patch now puts the segment back in variable order (`Trail::sort_virtual`,
`VSEED_SORT_ALPHA`, uncalibrated), so the buckets keep the rebuild's
trajectory again. The order within a θ level, where both paths patch, is
unchanged.

**Tests.** On `min 2r + q`, `4r + q ≥ 1`, `r + q ≤ 1` with a learned row the
last direction's optimum is flat; near takes its end (the first row's
multiplier at 1/3), which the dyadic backend rounds, and the bound stops
2^-29 short of 1 (the rational backend reaches 1). Four tests re-pinned. The
same problem with `3r + q ≥ 1`, a recorded dyadic loss under interior
(7/9 in restart mode), now reaches 1 in every mode.

**Regression manifests,** both re-pinned. Dyadic, default configuration:
problem.lp 147908 → 147923, domset-mw19-18 117.53 → 119.90, -19 118.89 →
121.74, n3div36 410.03 → 461.68 (`--knapsack` 443.06 → 449.46), judgment
`--upper-bound 426` 421.59 → 422; down: af-synthesis-stb-50-200-5 10.80 →
9.47 (watched clauses; the closure check passes, and with `--upper-bound 12`
the run no longer ends infeasible, 11.64 → 9.88), pb06-30-30-4.5 −0.18 →
−6.25 (near alone −5.57; interior took 25× the ticks there), ba-rdc4-fibo
−77908.9 → −77980.3, judgment 421.643 → 421.625, domset `--knapsack` down
by 1.3 and 0.06. The oracle backend moved mostly up (domset-mw19-19 88.7
→ 99.9, very-long-running 30009 → 30564.5). VeriPB verifies all eight
raised dyadic rows (domset-mw19-18 120, -19 122, n3div36 462 and 450,
problem.lp 147923, `--upper-bound 148000` 147922 and `200000` 147914 under
the upper-bound axiom, judgment `--upper-bound 426` 422).

**Oracle manifest** (`expected-oracle.tsv`, `oracle_smoke.sh` on the HiGHS
build): domset-mw19-18/19 119.90 / 121.74 (as without the oracle; VeriPB
120 / 122), pb06-30-30-4.5 3.67 → 4 (VAC-consistent now; VeriPB 4),
n3div36 553.47 → 524.01. ba-rdc4-fibo took 449 s for 3·10^9 ticks against
73 s with `--no-watched-clauses` (62 s interior): about the same simplex
iterations (46 k), each 6× dearer, with the dual ratio test
(`HEkkDualRow::choosePossible`, `chooseFinal`) at about 40 % of samples.
Its row now runs at 1.5·10^9 ticks: −77689.99 in 55 s, 3 oracle steps,
VeriPB −77689.

The review's unfetched runs (`mpcuts-20261113-222145`,
`mse18cuts-20261113-222225`) were fetched and analysed the same day; the
runs above replace their MSE18 numbers.

## A check for missed propagation (2026-11-14)

The review of the watched-propagation branch asked for an independent check
after every missed-propagation bug of the cut fixes and the tuple literals
had been found through a moved bound or a lost conflict. Built in debug
builds (`src/vac/closure.rs`, `check_row_closure`): every unblocked row,
input or learned, whoever propagates it, is recomputed from scratch in i128
from the trail, the slack bounds and the `≤` allowances, and must be
satisfiable with no free variable forced. Variables a table keeps off the
trail take their value from their causes (0 once one value is 0, 1 once all
are 1). A row is skipped while its propagation is pending: a side queued,
the row a conflict cut short, a row of a family with an instance queued or
cut short, and under `--pure-lp` a row no fixing has touched (as the
`called_quiet` assertion already does). It runs at the end of every pass,
conflict or not, and of the root closure; `VACLP_CHECK_EVERY_RUN` also runs
it before every propagator run. Fault injection (dropping the `≥`-side
forcings of rows ≡ 0 mod 7) is caught on domset and pb06.

**What it found** (all fixed; four solver bugs, one check refinement):

1. *Learned rows and the root closure.* An incremental extension of the
   root closure woke only the rows of the new fixings, so learned rows
   folded in after the last rebuild were never run against the closure, and
   a rebuild and an extension reached different closures. The extension now
   also enqueues the rows added since the closure was last built or
   extended. Found under `--wcsp-ub --cut-mode always`.
2. *Pure LP with watched clauses.* Under `--pure-lp` the clause family's
   first run fell in a working pass, where its initial rewatch rebuilt the
   base from propagated literals: a clause unit at the base was lost for
   later passes. `rebuild_base` now resets the initial state.
3. *A learned row the fold empties.* A cut over closure literals only (here
   the parity refutation `x3 ≥ 2` with `x3` fixed by the closure) folds to
   `0 ≥ 1`, and the enqueue scan dropped empty folded rows unread, so under
   `--cut-mode retry` or `level` the conflict was never seen. An empty row
   the closure violates is now enqueued; the run stops infeasible, and
   VeriPB verifies the refutation in all three cut modes.
4. *Tables: the only tuple left in a row at 1.* Bound consistency on a
   member row whose value is 1 fixes its only remaining tuple to 1. Tables
   that do not derive liveness did so only when one tuple supported every
   value left (old step 4), and a value fixed to 1 woke a table only in the
   root closure, so `--no-binary-tables` missed it (the table family's own
   check, `VACLP_CHECK_GROUP_CLOSURE`, failed on the committed code too).
   The support sweep now tests, for a row at 1 whose support is free,
   whether a second support exists, and fixes the support to 1
   (`RULE_TUPLE_FIXED`, whose replay already did exactly this) then its
   values; it subsumes old step 4, which is removed. A value fixed to 1
   wakes its table, and a value seeded to 1 schedules it at the start of a
   pass. Tables that derive liveness are unchanged.
5. *Check refinement.* A table that derives liveness leaves the only tuple
   left in a row to the normalization rows, so between two propagator runs
   it is legitimately not yet implied; while row propagators are queued,
   the per-run check does not report a forcing of a variable kept off the
   trail.

The table family's own end-of-pass check, behind `VACLP_CHECK_GROUP_CLOSURE`
until now, runs in every debug build: the test suite passes with it.

**Validation.** `random_debug.py` now sets `VACLP_CHECK_EVERY_RUN` for every
run (`--no-check-every-run` to turn it off), so the scheduled soak runs the
per-run check. Seeds 7002 and 7003 (clausal), 900 s each: 377 938 and
375 262 runs, 0 failures. 2000 random WCSPs × 11 configurations with both
checks: 0 failures. VeriPB on 150 of them × 3 configurations: 450/450
verified (`RULE_TUPLE_FIXED` fires in 30 of the 150). Both test suites,
both regression manifests and the oracle smoke pass unchanged: no pinned
bound moved.

**Cost on WCSP:** cluster job 3355565
(`experiments/2026-11-14-table-last-tuple`, `analyze.py`): the 168
instances of 2026-11-13, 3·10^10 ticks, against 1c79902e on the same node.
The diff holds fixes 1–4: with cuts off only the table rule (4) can move a
bound or a tick count; with cuts on, fixes 1 and 3 (learned rows) can too,
so the table rule is judged from the cuts-off pairs. Ratios are geometric
means over instances where both converge.

| pair | bound up / down / same | ticks | iterations |
|---|---|---:|---:|
| default (`d`/`db`) | 0 / 0 / 168 | 1.000 | 1.000 |
| B2, no derived liveness (`dB2`/`dB2b`) | 5 / 5 / 158 | 1.022 | 1.018 |
| cuts (`c`/`cb`) | 0 / 0 / 167 | 1.000 | 1.000 |
| cuts, B2 (`cB2`/`cB2b`) | 12 / 14 / 142 | 1.010 | 1.004 |

In the default configuration every group derives liveness above the root,
so the rule changes nothing: same bounds, ticks and iterations on every
instance. Without derived liveness it moves 10 bounds (another fixpoint,
5 up and 5 down, 7 of them on Linkage, whose ticks follow its iterations,
1.13 and 1.14); ticks per iteration rise 0.4%. The cluster's wall-time
ratio read 1.14 in the default pair although the work was identical; on
three of its instances (berrichon1, gm144, SPOT5 1407) the two static
binaries take the same cycles locally (`perf stat`, pinned to a P-core,
±2%, either order), so that reading is the node, not the code. As the user
expected, the rule is rare enough to cost nothing measurable.

## The `≤` index of the watched clauses kept across passes (2026-11-15)

The review of 2026-11-13 found a third of the watched run on ebay in the `≤`
side: every pass rebuilt the literal index of the clauses with a finite
allowance (`begin_le_pass`) and checked every one of them. Re-profiled on
e15079f9 (css-refactoring ebay, `perf record`, CPU 2, flat: call graphs are
not available here): `begin_le_pass` 15.1% of cycles, `le_check` 10.6%.

**Change (retained).** The index outlives the pass. It is rebuilt when every
allowance may have moved (θ changes, the `≤` sides are suppressed) or the
base is rebuilt; otherwise it gains the clauses whose allowance a step
changed, which the root cache now records (`le_changed`, handed over as
`LeChanges`). A clause that lost its allowance stays indexed, and the check
skips it. The start check reads, in clause order as before, only the clauses
that can deduce something: those that may hold `1 + u` true literals under
the base (whose base did at the last check, blocked, allowance changed, or
given a true literal by a base patch), those holding a literal made true
since the base, and those given one by a check earlier in the order. Every
other clause holds as many true literals as under the base, and fewer than
`1 + u`. The family is queued at the start of a pass only when a clause has
an allowance, as before (a count of such clauses), since queuing it earlier
moves it in the queue.

**The trajectory is unchanged.** 151 instances (the regression corpus, 80
MaxSAT 2024 and 60 PB25 drawn from the smaller half; 4 regression files need
`--clamp` and failed on both sides), 10^9 ticks, default, `--no-restart`, and
`--no-restart --cut-mode always`: 444 of 453 pairs identical but for ticks
and the `≤` counters. The other nine: eight end on the budget, where the new
build runs more iterations and ends at an equal or higher bound; PB24-mitre
by default restarts 18 times instead of 19 (its restarts are capped by
ticks) and is identical under `--no-restart`.

**Cost.** ebay to convergence: same bound, 1525 iterations; ticks 526 M →
478 M; clauses read by the start check 4.97 M → 1.72 M; cycles (CPU 2, three
runs each, interleaved) 2.78 G → 2.52 G (−9%). af-synthesis 50_100_4, metro
9_9_10, dalculus f49 and PB09-50-250 are unchanged within noise (dalculus
307.5 M against 308.6 M over eight runs each).

**Calibration** (`vac-calibrate`, CPU 2, the same five, to convergence):
per-instance rates 2.06–3.03 ns/tick, mean 2.48; no clause region flagged.
The new charge `CLAUSE_LE_CANDIDATE_ALPHA` (index entries read to find the
clauses to check) fits at 26 ns per entry, about 10 ticks, but stays at 4:
nearly all of it is spent on ebay, already the lowest ns/tick of the five.

**Validation.** `release-debug` soaks with the per-run closure check (which
covers every row's `≤` side): seed 7101 clausal, both backends, 900 s,
416 996 runs; seed 7102, 900 s, 415 254 runs; 0 failures. Both test suites
and both clippy configurations pass.

**What remains, and a variant not retained.** Of the 1.72 M clauses the start
check reads on ebay, 1.56 M come from literals made true before the family
first runs (mostly the replay), and are checked again when the family visits
those literals. Reading only the clauses pending under the base, and leaving
the rest to those visits, cuts ebay to 384 M ticks but changes the
trajectory: the watched `≥` sides now force first what the start check used
to (`≤` forcings on ebay 1.07 M → 64 k). On the same 151 instances, 10^9
ticks: by default 6 bounds up, 22 down, 119 same (the four synplicate
instances 118.17 → 117; PB07 five down); under `--cut-mode always` 4 up,
3 down. Ticks per iteration 1.003 and 1.000 (geometric means): outside ebay
it saves nothing.

**The variant on the cluster: rejected.** Job 3357304
(`experiments/2026-11-15-le-pending`, `analyze.py`): PB25 OPT-LIN (413) and
MaxSAT 2024 (510), 3·10^10 ticks, the variant (uncommitted diff) against
90ac29aa on the same node. Ratios are geometric means over instances where
both converge; ticks per iteration over all.

| pair | bound up / down / same | integer bound up / down | ticks | iterations | ticks/iteration |
|---|---|---|---:|---:|---:|
| default, MaxSAT 2024 | 38 / 101 / 371 | 10 / 75 | 0.972 | 0.956 | 1.007 |
| default, PB25 | 29 / 57 / 327 | 13 / 28 | 0.981 | 0.988 | 0.982 |
| cuts, MaxSAT 2024 | 27 / 23 / 460 | 23 / 19 | 1.002 | 1.004 | 0.997 |
| cuts, PB25 | 21 / 19 / 373 | 9 / 12 | 1.003 | 0.996 | 1.010 |

Without cuts the variant ends lower far more often than higher, and across
families rather than in one: causal-discovery 0 up / 11 down (iterations
0.36: it stops early, lower), ParametricRBACMaintenance 3 / 11,
css-refactoring 1 / 10, PB06 8 / 17, PB07 2 / 15, mpe 0 / 5. The tick saving
is fewer iterations, not cheaper ones (ticks per iteration 0.997). Under
cuts the moves are even. So the order matters here: checking at the start of
a pass the `≤` sides the replayed literals tighten, before the watches see
those literals, reaches better fixpoints than leaving them to the literal
visits. Not retained; the committed start check keeps that order.

## Counted rows re-profiled; the restart's undo chosen by columns (2026-11-15)

`PERF_FINDINGS.md` §8 proposed testing a counted row at enqueue (one column
walk that updates the sums and enqueues only the rows whose test can fire),
or forcing on the spot during that walk. Its profile (`propagate_bounds_side`
23–32%, `on_fix` 10–12% on af-synthesis and ebay) predates watched clauses
as the default, which took the clausal rows out of the counted ones.

**Re-profile on 92861dc9** (`perf record`, cycles, CPU 2, 5·10^9 ticks; the
longest runs of the last cluster sweep). "Counted rows" sums `on_fix`,
`on_unfix`, `propagate_bounds_side`, `bound_consistency`, `apply_forcings`
and the enqueue.

| instance | counted rows | watched clauses | parsing |
|---|---:|---:|---:|
| PB15eval autocorr_bern60-45 | 67.9% | 3.6% | 1.1% |
| causal insurance_8_10000 | 7.7% | 61.1% | 2.6% |
| PB12-NG unif | 4.8% | 46.6% | 8.5% |
| PB12-NG fibo | 4.0% | 39.2% | 11.8% |
| drmx wolfram80_8 | 3.8% | 44.8% | 4.8% |
| PB11 opm2-z9-s14 | 3.5% | 56.7% | 0.8% |
| PB25 dobutsu-noopt | 1.1% | 28.2% | 21.6% |
| RBAC, PB07 matrix, rc-3, kemeny | ≤ 0.7% | 17–60% | 4–15% |

ebay, af-synthesis 50_100_4 (with and without cuts), bogr_16 and PB09 converge
quickly and are under 3% on counted rows. Only autocorr (2 of 413 PB25
instances; the other converges in 1.6 s) spends its time there: `on_unfix`
25.7%, `on_fix` 25.5%, `propagate_bounds_side` 14.6%. Testing at enqueue
removes the second walk and the closed-gate visits, at most 15–20% there, and
neither sum update. **Not built**; forcing on the spot would also reorder
propagation (depth-first along the trail, past the queue's levels) and scan a
long row once per literal that opens it.

**The undo (retained).** At a restart the working slack went back to the
start of the pass by undoing the propagated suffix column by column, unless
the suffix held over 2^16 literals, when it copied the seeded snapshot (three
dense arrays). The cutoff counted literals, not the column entries undone
(2026-07-17, above). Per restart, at 2·10^9 ticks:

| instance | restarts | suffix literals | column entries | rows |
|---|---:|---:|---:|---:|
| autocorr | 2969 | 55 | 93 386 | 87 258 |
| insurance | 302 | 66 384 | 10 448 | 425 575 |
| PB12-NG unif | 93 | 213 486 | 218 891 | 402 763 |
| opm2 | 2575 | 2068 | 16 541 | 100 680 |
| wolfram80_8 | 954 | 21 861 | 0 | 101 840 |

On autocorr 55 literals carry 93 k entries, more than there are rows. Clause
literals have no entries at all, since the owned rows are out of the folded
matrix. The restart now copies when `FIX_COLUMN_ALPHA` × entries exceeds
`SLACK_RESTORE_ALPHA` × rows. The entries come from a running count in
`ConstraintSlack` (`on_fix` adds the column's length, `on_unfix` subtracts
it, a copy carries it), read at the end of the virtual phase and at the
restart. A first version scanned the suffix for the degrees and cost 1.5% on
wolfram's 22 k degree-0 literals per restart. Either branch leaves the same
slack; the count only chooses. The copy branch now also charges the
truncation (`TRAIL_POP_ALPHA` per literal, `restart_truncate`), which unassigns
every literal as the pop does and was uncharged.

**Cycles** (CPU 2, 2·10^9 ticks, three interleaved runs each; per VAC
iteration, since the runs stop on the budget): autocorr 3.72 M → 3.08 M
(−17%), insurance 63.4 M → 60.2 M (−5%), opm2 −1.4%, ebay and wolfram within
±1.5% (wolfram takes the same branch throughout, and its profile moves across
unrelated functions: layout). PB12-NG unif +3.7% per iteration, at 82 against
89 iterations; it sits on the boundary (2 × 219 k entries against 403 k rows).

**Trajectory.** The bound is unchanged unless the ticks decide: 151 instances
× 3 configurations (as for the `≤` index above), 10^9 ticks: 446 of 453
identical, 6 that end on the budget, all higher (pebbling layeredfan
1728 → 1765 by default, 1370 → 1417 under cuts; the PB24 domset hexgrid
under cuts by 0.02), and domset-mw19-18, whose run ends at
the restart's tick cap one pass later. Per-pass fingerprints
(trail and slack after the virtual phase) agree pass for pass. The regression
manifests moved on four such rows (domset-mw19-18, by default and with the
oracle, which takes no step there; rational problem.lp `--upper-bound 150000`
and n3div36 `--knapsack`), all up, all unchanged under `--no-restart`, all
VeriPB-verified at the new bound.

**Validation.** Both test suites (586 and 650) and both clippy
configurations pass; regression and oracle manifests pass after the re-pins.
`release-debug` soaks, seed 7103, 900 s: dyadic 454 544 runs, rational
443 994 runs, 0 failures (the copy branch now runs on most small instances,
under the debug check that the working slack matches the trail).

**The replay of the watched clauses**, next on the list (7–23% of cycles in
`WatchedClauses::replay`): on wolfram80_8 each iteration re-derives about
21.9 k literals by replay, one clause call per literal and no conflict, and
the ordinary queue then finds the conflict in one call
(`replay_calls` 20.83 M over 951 iterations, `ordinary_propagator_calls`
952). The time is the propagation itself, not the replay's bookkeeping.

**How much of a pass survives the step** (temporary instrumentation at the
restart: the previous pass's propagated suffix against the current one,
10^9 ticks, mean per restart):

| instance | restarts | suffix literals | same prefix | reappear | seed changes |
|---|---:|---:|---:|---:|---:|
| wolfram80_8 | 457 | 22 424 | 0.7% | 99.8% | 2 |
| causal insurance | 144 | 66 991 | 2.4% | 94.7% | 11 |
| PB07 matrix_5x3_4 | 90 | 93 777 | 0.4% | 98.5% | 130 |
| PB12-NG unif | 35 | 242 244 | 15.9% | 93.3% | 2113 |
| RBAC 0.5_7 | 58 | 74 774 | 10.7% | 99.8% | 657 |
| ebay | 1562 | 2726 | 29.8% | 97.1% | 6 |
| opm2 | 1635 | 1763 | 53.7% | 98.5% | 9 |
| kemeny 00051-11 | 409 | 2960 | 79.0% | 99.1% | 14 |
| relational rc-3 | 1278 | 6433 | 99.5% | 99.9% | 396 |
| autocorr | 1670 | 56 | 9.3% | 88.2% | 3 |

Nearly every literal comes back, but the order breaks early wherever the
suffix is long, even after two seed changes (wolfram). Undoing to the first
change and keeping the rest would save little there; keeping the trail and
retracting the dependents of what changed would save most of the replay.
Recorded in `PERF_FINDINGS.md` §3.


## Watched clauses against counted rows, rerun on the committed code (2026-11-15)

PB25 OPT-LIN (413) and MaxSAT 2024 (510) at 4184df25 (calibrated `CLAUSE_*`,
the cut fixes, the `≤` index kept across passes, the restart's undo chosen
by columns): watched clauses (the default) against `--no-watched-clauses`,
by default and under `--cut-mode always`, 3·10^10 ticks or 240 s each, one
node type, after a warm-up. Job 3359417, `wrerun-20261115-135443-4184df25`;
`experiments/2026-11-15-watched-rerun` (`analyze.py`, `summary.txt`). All
3692 runs exited normally.

Bounds as higher / lower watched (integer bound in brackets); ratios
watched / counted; time sum over pairs that both converge; geometric
means of wall time over converged pairs of at least 0.5 s (all, and at
equal bounds) and of ticks per iteration over all pairs:

| corpus | mode | higher | lower | same | time, sum | time, geo. | time, geo. at equal bounds | ticks/iteration |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 | default | 135 (86) | 76 (47) | 299 | 0.26× | 0.43× | 0.65× | 0.59× |
| PB25 | default | 52 (31) | 77 (56) | 284 | 0.57× | 0.62× | 0.92× | 0.84× |
| MaxSAT 2024 | cuts | 71 (68) | 76 (73) | 363 | 0.32× | 0.55× | 0.75× | 0.61× |
| PB25 | cuts | 60 (50) | 70 (60) | 283 | 0.83× | 0.85× | 0.92× | 1.02× |

By default the picture is that of the first sweep (0.26× / 0.58× summed
time, "Watched clauses"): calibration and the later changes left it in
place. Under cuts the MaxSAT gain is larger than first measured, and PB25
is near even per iteration. Budget-ended runs, watched / counted: 6 / 8
(MaxSAT) and 2 / 3 (PB25) by default, 6 / 12 and 7 / 6 under cuts.

Summed over every pair, budget-ended runs included, PB25 under cuts reads
1.19× (wall time). That comes from trajectory, not speed: PB24 domset
hexgrid ncols 430 converges in 14 s and 12 392 iterations counted, and runs
to the budget at 37 364 iterations watched (bound 1987.22 → 1990.22);
dobutsu-shogi-master reaches the budget in both, at a higher bound watched
(3567 → 4853). The largest single moves by default are of the same kind in
both directions: causal n6_i2_N500 runs to the budget watched (215 s against
41 s, lower bound) while causal Water, hailfinder and Horse run to the budget
counted (141–156 s against 20–37 s); PB07 matrix_5x3_4 converges in 13 s
counted and runs 198 s to the budget watched, with a bound of 10.3875
against 10.3848.

**Retained:** watched clauses stay the default under both modes.

## One column walk per fixing (2026-11-15, rejected)

The idea is that of a PB solver's counting propagation. A fixing walks its
column once, updates each row's sums and tests at once whether the row can
force anything. Main walks the column twice (update the sums, then enqueue
every row) and tests at dequeue. Built on branch `single-walk` (stashed,
not committed: the trajectory changes and the regression manifests were
not re-pinned) on 1d62b62b. The diffs and the timing script are in
`experiments/2026-11-15-single-walk/`. Cycles are `cpu_core/cycles/u` on
CPU 2 at 10^9 ticks, two or three rounds each, against main.

**What was built.**
- Rows stored by decreasing `|a|` (`ConstraintMatrix::push_row`), and a
  bound-consistency scan that stops at the first coefficient the row's
  margin covers.
- A gate in the walk: a side is enqueued only if its scan could force a
  variable or find the row violated (`--no-row-gate` enqueues every row;
  the gate is always off with `--knapsack`, which offers every row).

**First form: the gate rebuilds each side's margin from separate arrays.**
After each update it read `residual`, `lhs_max`/`lhs_min`, `max_abs`, the
equality flag, the `≤` allowance and the slack bounds. On autocorr it cost
+34% cycles per iteration, and up to +8% elsewhere; a gated
`release-debug` soak (seed 7104, 900 s, 300 814 runs) found no failure.
Two side results:
- Updating the sums and enqueueing in one loop cost 1.85·10^9 more
  instructions on autocorr than two tight loops doing the same work
  (register spills).
- One 32-byte record per row instead of separate arrays cost +10% on
  autocorr, from larger snapshot copies and twice the last-level misses.
- On autocorr the early stop does remove the scan, but most of the old
  `propagate_bounds_side` time had been the enqueue walk inlined into it.

**Second form: the slack kept as margins.** The slack is stored as the
residual and the two margins, `ge = lhs_max − residual` and
`le = residual − lhs_min`. A fixing lowers exactly one of them, by `|a|`:
`ge` for `x = 0` with `a > 0` or `x = 1` with `a < 0`, `le` otherwise. Only
that side can open, so the test is one compare against `max_abs`, made on
the value just written. The `≤` side looks up its allowance only when its
margin is below `max_abs`; allowances are never negative. Same arrays, so
the snapshot copies cost the same. Cycles per iteration against main:

| instance | margin gate | no gate (sorted rows, early stop) |
|---|---:|---:|
| PB15eval autocorr | +16% | +0.5% |
| PB07 matrix_5x3_4 | +14% | +14% |
| dobutsu, ebay | +3% | +2–3% |
| opm2 | +1% | +4% |
| wolfram | 0% | +3% |
| causal insurance | −5% | −4% |
| kemeny | −3% | 0% |
| NG unif, relational rc-3 | +1% | +2–3% |
| RBAC 0.5_7 | −7% | −7% |

The rbac, insurance and matrix rows run a different number of iterations,
so part of their change is trajectory. Matrix is +14% with or without the
gate, so its cost is the sorting.

**Why the gate filters nothing.** (The explanation below is corrected in
the next entry: an exact gate passes as well, the rows are rarely dequeued,
and the count of scans attributed to RoundingSat does not hold.) Counted on
autocorr (temporary instrumentation, removed):
- Fixings visit 160.3 M (fixing, row) pairs. On every one, the margin the
  fixing lowered is below the row's largest coefficient, so the test
  passes.
- The queue's duplicate check collapses them to 31.6 M enqueues, so a row
  hit by many fixings is scanned once.
- Counting propagation as RoundingSat runs it applies the same test and
  scans the row on every passing visit: up to 160 M scans here.

The batching through the queue is what makes this solver cheap on the one
long run where counted rows dominate. A test that filters would need the
largest *unfixed* coefficient: a cursor into the sorted row, reset when the
restart undoes fixings. Alternatively, watched propagation for PB rows
visits only the rows where a watched literal is fixed. That is untested
(`PERF_FINDINGS.md` §8).

**Rejected.** Main is unchanged. The branch is kept as a stash for
reference.

## The single column walk reviewed; the trail that survives a step sized (2026-11-15)

A second reading of the entry above, and of the wider question it stood for:
what a propagation engine built as in a PB solver (RoundingSat) would gain
here. Nothing in the solver was changed. Probes and the profile script:
`experiments/2026-11-15-single-walk-eval/` (`gate-probe.diff` on branch
`single-walk`, `survive-probe.diff` and `prof.sh` on 1d62b62b). Twelve of
the long PB25 / MaxSAT 2024 runs, 2·10^9 ticks. Counts are deterministic.
The profiles are flat `perf` on CPU 2 with builds running on other cores,
so shares only.

**The rejection stands; its explanation does not.** The branch keeps the
row queue and the eager sum updates and adds a test against the row's
static largest coefficient, so it tests that gate and not a PB solver's
propagation. On autocorr (3643 iterations):

| per (fixing, row) visit | count | per pass |
|---|---:|---:|
| visits | 333.8 M | 91.6 k |
| the fixed literal is true in a row with no `≤` side | 167.7 M | 46.0 k |
| pass the static gate | 160.4 M | 44.0 k |
| pass an exact gate (an unfixed coefficient above the margin, or a violated row) | 153.7 M | 42.2 k |
| new enqueues | 71.0 M | 19.5 k |
| rows dequeued | 1.23 M | 338 |
| scans | 0.48 M | 132 |
| scans that force a variable | 0.089 M | 24 |

- The largest *unfixed* coefficient does not filter either: 96% of the
  visits that pass the static gate pass the exact one. The rows are
  `−k·z + Σ x_i ≥ 0` with `k ≤ 4`, each `x_i` is in about 1700 of them,
  and `x_i = 0` forces `z = 0` in every one where `z` is unfixed. The
  visits are real forcings. So neither a cursor into the sorted row nor
  significant literals would help here.
- The duplicate check is not what keeps the run cheap. Of 19.5 k rows
  enqueued in a pass, 338 are dequeued: the conflict is found first, and
  the rest of the queue is dropped. (The entry above counted 31.6 M
  enqueues; this probe counts 71.0 M, each side of a row separately. Either
  way they are not dequeued.)
- "Up to 160 M scans" for counting as RoundingSat runs it was wrong as a
  cost: its scan starts at a cursor and reads only coefficients above the
  slack. The real cost of forcing during the walk is that it carries out
  those forcings, up to 42 k per pass where the queue reaches 24 forcing
  scans. Forcing on the spot would probably lose on autocorr for that
  reason. Not measured.
- Half of the visits are a literal made true in a row with no `≤` side.
  They maintain the `≤` margin of a side that does not exist. A `≥` slack
  with a column list per literal polarity would not make them. That is the
  one saving a PB solver's counting has on this instance, about half of
  `on_fix` and `on_unfix`.

**Where the cycles are** (1d62b62b, share of cycles, the default and
`--cut-mode always`):

| instance | counted rows | watched clauses | counted, cuts | watched, cuts |
|---|---:|---:|---:|---:|
| PB15eval autocorr | 56.0% | 4.4% | 40.1% | 5.3% |
| causal insurance | 13.9% | 53.1% | 14.5% | 44.2% |
| PB12-NG unif | 8.1% | 26.1% | 8.1% | 22.6% |
| drmx wolfram80_8 | 6.5% | 38.4% | 4.9% | 29.2% |
| PB11 opm2 | 5.7% | 56.0% | 0.8% | 2.3% |
| PB07 matrix_5x3_4 | 4.6% | 60.2% | (5 iterations) | |
| css-refactoring ebay | 3.9% | 43.4% | 5.6% | 18.6% |
| PB24 domset hexgrid 430 | 3.5% | 66.1% | 22.7% | 8.9% |
| relational rc-3 | 2.2% | 39.3% | 1.4% | 29.3% |
| RBAC 0.5_7 | 1.3% | 33.8% | 2.3% | 28.5% |
| kemeny 00051-7 | 0.0% | 13.1% | 0.0% | 8.6% |

"Counted rows" is `ConstraintSlack`, `propagate_bounds_side` and
`Io::push`. The runs are short, so parsing is 4–25% of several; af-synthesis
50_100_4 converges in 0.26 s and is left out. Under cuts opm2 is 86% in the
cut code (`CutBuffers::known`, `cuts::placed`, `slack_range`, `saturate`)
and kemeny 18% in `le_owned_rows`; on kemeny by default the nested-row
detector is 39%. Neither is propagation.

- Counted rows are under 9% on nine of the eleven by default. Counting or
  watching general rows as a PB solver does can move a few percent of the
  solve outside autocorr (2 of 413 PB25 instances) and, under cuts,
  hexgrid.
- The clause family is already two watched literals. Its rate is that of a
  CDCL solver: wolfram makes 20.9 M clause forcings in 1.27 s of run time,
  parsing included, and insurance 19.6 M in 4.1 s. No multiple is left in
  the cost of one propagation.

**What a pass re-derives.** `WatchedClauses::replay` and `propagate`
together are 28–49% of cycles on insurance, wolfram, opm2 and hexgrid, and
each pass derives the previous trail again (94–99.9% of its literals
reappear, "Counted rows re-profiled"). The probe asks how much of that was
still valid. At the start of each pass it walks the previous pass's
propagated suffix in order. A literal survives if the `≥` side of its
reason row, read in the original matrix, still forces it from the new base
(root closure and new seeds) and the earlier survivors.

| instance | suffix literals per pass | survive | lost, clause or other family | lost, `Bound` |
|---|---:|---:|---:|---:|
| drmx wolfram80_8 | 21 931 | 100.0% | 0.0% | 0.0% |
| relational rc-3 | 7 539 | 100.0% | 0.0% | 0.0% |
| PB12-NG unif | 221 089 | 96.4% | 3.5% | 0.1% |
| kemeny 00051-7 | 2 580 | 93.4% | 2.1% | 4.4% |
| RBAC 0.5_7 | 81 668 | 84.5% | 8.6% | 6.9% |
| causal insurance | 67 226 | 80.4% | 18.9% | 0.7% |
| css-refactoring ebay | 2 764 | 71.8% | 2.9% | 25.3% |
| PB07 matrix_5x3_4 | 96 973 | 54.0% | 43.2% | 2.8% |
| PB11 opm2 | 2 066 | 52.1% | 12.0% | 35.9% |
| PB15eval autocorr | 55 | 51.3% | 16.0% | 30.9% |
| PB24 domset hexgrid 430 | 1 838 | 13.3% | 23.8% | 62.8% |

- This is a lower bound. A `≤`-side forcing has kind `Bound` and is counted
  as lost, since the probe does not read the allowance; so are the literals
  that depend on one. The `Bound` column is large exactly where the `≤` side
  forces much (ebay, opm2, hexgrid).
- On rc-3 the whole suffix survives in 2098 of 2451 passes. On wolfram all
  but a handful of 21 931 literals do, in every pass.
- The check reads 2.0–7.0 row entries per literal. That is itself a cost
  in proportion to the trail, though with no watch lists walked, nothing
  enqueued and no trail entry written. Retracting only the dependents of
  what changed would cost in proportion to the change.

**A ceiling for keeping the trail.** Propagation, replay, the queue and the
trail are 40–77% of cycles on these runs (kemeny 13%). If the surviving
share of that were free: about 2.3× on wolfram and insurance, 1.5–1.8× on
rc-3, NG unif, ebay, matrix and opm2, 1.1× on hexgrid. Those are ceilings.
Retraction is not free, guided replay already re-derives more cheaply than
the first derivation, and a kept trail changes which conflict is found
first, hence the bounds.

**Conclusions.**
- `single-walk` stays rejected.
- Watched or counted propagation of general rows as in a PB solver is not
  worth building for the present loop: a few percent outside autocorr, and
  a likely loss there if it forces during the walk.
- What a CDCL engine has and this solver lacks is the trail kept across a
  conflict. `PERF_FINDINGS.md` §3, "retract instead of replaying", now has
  a size, and the clause family on wolfram and rc-3 is where to try it
  first.
- All of this is for the loop that restarts every pass. Under search with
  backtracking the undo of the running sums weighs differently, and the
  question should be asked again.

## Retracting instead of replaying (2026-11-15) — retained, the default

A step no longer rolls the trail back to the seeds and replays it. The
previous pass's trail is kept, and only the propagations the step may have
invalidated come off: those whose variable's seed changed, and those whose
reason row holds a changed seed or a retracted variable, or had its `≤`
allowance changed. The pass then starts from that trail, and each family
rechecks what watched a retracted literal (`begin_kept_pass`). Propagations a
family explains itself (nested rows, table support rules) have no single
reason row and always come off. A pass falls back to the rollback and guided
replay when a family that cannot undo out of order is present (tables, the
knapsack level), when the base is rebuilt, when every allowance moved at once,
or when a slack bound is on the trail. `--no-retract` is the ablation.
`ALGORITHM.md` §7.3. Scripts: `experiments/2026-11-15-retract/` (first run),
`2026-11-15-retract-guard/` (guard, shuffles, VeriPB, WCSP),
`2026-11-15-retract-default/` (the final build).

**First run, without a guard.** PB25 OPT-LIN and MaxSAT 2024 (923), 3·10^10
ticks, against the replay: bounds 128 higher, 189 lower; wall time per
iteration 0.889× (geometric mean). Two problems: some passes cost much more
than a replay, and bounds drifted down.

**The cost guard.** Before anything changes, a read-only sweep classifies the
suffix and estimates the ticks that retracting and rechecking would take. It
stops once the estimate passes a moving average of the ticks of recent passes
from the base, and the step rolls back instead. The waste on an abandoned
sweep is the sweep and taint work done, never the recheck it priced, so an
abandoned pass costs under twice a replay, and that only where the recheck is
cheap. On rna k100-14-38 the overhead of abandoned sweeps is about 1% of ticks
(4.70·10^8 against 4.65·10^8). Abandoned sweeps are not counted separately.

**The drift is the order of conflicts, not stale state.** On maxcut nvert_90,
kept passes are complete (a temporary check found no stale entries) and both
runs end at genuine θ = 1 fixpoints. The default makes 263 steps there at
0.97 bound per step, retraction 162 at 0.75. In a kept pass the `≤` start
check runs before the retracted entries are derived again, so a different
conflict is found first: row 9019's literal on variable 165 is derived again
through clause 10257 in the default, not through its old reason 10256.
Orderings of a kept pass on maxcut (default −2191.4):

| variant | order | bound |
|---|---|---:|
| A (kept) | start check first | −2224.7 |
| B | recheck first | −2257.7 |
| C | falsified clauses held back | −2228.4 |
| D | A, then the retracted entries replayed through their reasons | −2220.2 |

D on the whole corpus against A: 119 higher, 106 lower, wall time per
iteration 0.999×. Rejected.

**Shuffles: luck, not a systematic loss.** 60 instances under 5 MB
(`shuffle-sample.txt`), each in its original order and in two random orders
(`shuffle_lp.py`: rows, terms and variable names permuted), retraction
against replay:

| order | bound higher / lower / equal | integer bound higher / lower |
|---|---|---|
| original | 15 / 5 / 40 | 10 / 4 |
| shuffle 1 | 8 / 12 / 40 | 5 / 8 |
| shuffle 2 | 9 / 10 / 41 | 7 / 6 |

The sign of the difference agrees between the original order and a shuffle
in 21 cases and is opposite in 14. Which way a bound moves depends on the
order. Neither propagation order has an advantage.

**With the guard** (run `retract-guard-20261115-190139`), retraction against
replay:

| | bounds h/l/e | integer h/l | ticks (converged) | time (converged) | iterations | ticks/it | time at = bound | total time | s/it |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| all 923 | 140/146/637 | 95/105 | 0.890 | 0.906 | 1.077 | 0.784 | 0.866 | 0.936 | 0.723 |

Wall time per iteration is 0.776× on MaxSAT 2024 and 0.640× on PB25. 284 k of
365 k eligible passes retracted; the 81 k fallbacks are all for cost, across
436 instances; 567 instances retract at least once. Of 163 runs long enough
to time, 134 are faster per iteration; the slower ones are short runs.

**Soundness.** VeriPB on 326 runs (job 3362514): the 286 instances where
retraction's bound differs from the replay's, and 40 random instances that
retract. All VERIFIED, each at least the ceiling of the claimed bound.

**WCSP** (`evalgm`, 168 instances, run `retract-wcsp-20261115-201352`). Tables
cannot undo out of order, so every eligible pass falls back (55 042, cause
`family`). Bounds are identical. Ticks are identical on 165 and differ by a
few 10^4 in 3·10^10 on graph11, graph13 and scen07, so the fallback is not
quite free. Unexplained. Under `--cut-mode always`: bounds identical, ticks
differ on 4, fallbacks 46 715 (closure 44 266, family 2 449). graph11_r times
out under cuts with and without retraction.

**Ticks.** `vac-calibrate` on nine instances (`target/calib-set.txt`):
- Retraction constants: `RETRACT_SWEEP_ALPHA` and `RETRACT_KEEP_ALPHA` went
  from 4 to 1. The `retract` region went from 1.20 to 2.15 ns/tick (average
  2.72), and its spread over five instances from 3.7× to 2.3×.
- What clauses read on a retraction is now charged where it happens
  (`charge_retracted`), not at the next pass.
- The `≤` start check now prices heap pops apart (`CLAUSE_LE_QUEUED_ALPHA` = 9,
  fitted at 19.2 ns per clause). `CLAUSE_LE_ALPHA` went from 2 to 6 (14.7 ns
  per literal) and `CLAUSE_LE_CANDIDATE_ALPHA` from 4 to 5 (10.6 ns per entry).
  The `clause_le` region went from 7.37 to 2.40 ns/tick by default (R² 0.88 to
  0.91, spread 2.9× to 2.2×). ebay's `clause_le` against its own average went
  from 3.0× to 1.13×.
- Wolfram still read `clause_le` at 10.3× its own average by default. Its start
  check walks the propagation queue, about 17 400 literals a pass after the
  replay, and looks up each one's `≤` list, nearly all empty. Only the entries
  read were charged. That walk is now priced (`CLAUSE_LE_SEED_ALPHA` = 2,
  about 3.4 ns per literal under tracing). Committed with the rest as
  a9b5ead0.
- `clause_begin_kept_pass` is an 11 ms uncharged gap (the queue drain).

**Rejected: start-check candidates from the index instead of the queue.**
When the index holds fewer literals than the queue (about 990 against 18 400
on wolfram), the start check can take the indexed literals made true since
the base instead of walking the queue. The candidates are the same: a
temporary assert held on 80 corpus instances, over 4 651 passes by default
and 517 with retraction. Cycles (P-core counter, CPU 2, median of 5,
interleaved), converged runs:

| instance | default | retraction |
|---|---:|---:|
| wolfram72_0 | −0.6% | −0.1% |
| RBAC role_domino 0.4_1 | −0.2% | +0.9% |
| rna k100-44-65 | +0.0% | +0.5% |
| correlation clustering Protein2 N120 | +0.6% | +0.5% |
| mancoosi i4000 | +0.2% | +0.5% |

All but wolfram's default are inside the run-to-run spread (1–6%). On
wolfram's first 2·10^9 ticks the saving is 23 µs per pass (4.27 M to 4.16 M
cycles per iteration). Under tracing it read 44 µs, since the calibration
traces inflate it. With retraction the start check rarely walks a long queue.
Not worth its code; the patch is
`experiments/2026-11-15-retract-default/le-seed-from-index.patch` (on a9b5ead0).

**The final build** (retraction the default, run
`retract-default-20261115-221912`, a9b5ead0 plus the default flip), 3·10^10
ticks. Both configurations were rerun, since the tick constants changed;
the new default (t) against `--no-retract` (r):

| | bounds h/l/e | integer h/l | ticks (converged) | time (converged) | iterations | ticks/it | time at = bound | total time | s/it |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| MaxSAT 2024 (509) | 66/84/359 | 36/56 | 0.865 | 0.925 | 1.039 | 0.792 | 0.877 | 0.949 | 0.774 |
| PB25 (413) | 69/69/275 | 52/52 | 0.863 | 0.879 | 1.124 | 0.703 | 0.842 | 0.732 | 0.671 |
| all (922) | 135/153/634 | 88/108 | 0.864 | 0.910 | 1.072 | 0.756 | 0.872 | 0.895 | 0.735 |

- causal_Diabetes_8_1000 is missing from the table. The deploy script gave
  the instance 360 s, where three runs at 240 s need 720 s, so t was killed
  after the warm-up and r. Run locally at the same budget, t ends at 8.29·10^6
  against r's 9.01·10^6: one more lower bound.
- 278 k of 346 k eligible passes retracted. The 69 k fallbacks are all for
  cost, on 424 instances; 568 instances retract at least once.
- Of the moved bounds, 22 rose by more than 5% and 15 fell by more than 5%.
  The median change is −0.003%.
  - Largest rises: dobutsu-shogi-master 512 → 1086, Charlotte-mini-24-2
    8730 → 16 909, and the PB06-30 family by 55–60%.
  - Largest falls: the opm2 instances (PB24 z7-s2 and PB11 z9-s14) by
    about 30%, causal Horse by 20%, a layered-fan pebbling instance by 20%,
    and causal Mildew by 16%.
- Agrees with the guard run: there, bounds 140/146 and 0.723 s/it.

The regression manifests were re-pinned: 16 dyadic rows (8 up, 8 down), 17
rational rows (10 up, 7 down) and 6 oracle rows (4 up, 2 down) moved, and
the rational `ept-overflow.lp` fixture went from 22 952 to 22 633. Every
moved row is VeriPB-verified. The `--knapsack` rows fall back to the replay
and do not move.

**Open.** Tables cannot take part: they would need out-of-order undo.
Explained propagations could be kept if their dependencies were computed
lazily, through `explain()` at sweep time, rather than recorded eagerly.
Abandoned sweeps have no backoff. The tick differences on WCSP fallbacks are
unexplained. `clause_begin_kept_pass` is uncharged.

## Slack terms that division cannot handle, by corpus (2026-11-16)

Stage M of `SLACK_VARIABLES_PLAN.md`. Counters only (uncommitted probe,
`experiments/2026-11-16-slack-probe/probe.diff`), b5f899b7, `--cut-mode
always`, 3·10^10 ticks, cluster run `slackprobe-20261116-212515`: PB25 (413),
MaxSAT 2024 (510) and the 147 WCSP instances of the 345-instance sample. All
1070 runs finished (1053 converged, 13 at the budget, 4 infeasible); 267
ran no integer analysis. `analyze.py` in the same directory prints the tables.

**Entries left unresolved.** Almost all at one site: the reason, divided, no
longer forces its pivot (`prepare_reason`). The resolvent reading a tighter
bound than the entry fired once in the whole run, and an explanation that
loses the conflict never. A slack bound as the pivot is 172 of 122,295.

| corpus | analyses | with an unresolved entry | entries | reason reads a virtual bound | all bounds have a reason |
|---|---:|---:|---:|---:|---:|
| MaxSAT 2024 | 262,584 | 39,902 (15 %) | 76,532 | 65,434 | 11,098 |
| PB25 | 213,748 | 3,805 (1.8 %) | 42,285 | 42,003 | 282 |
| Auction | 36,954 | 1,801 (4.9 %) | 2,067 | 1,352 | 715 |
| SPOT5 | 4,467 | 220 | 265 | 121 | 144 |
| AMaze | 1,725 | 247 | 497 | 469 | 28 |
| Grid | 5,891 | 388 | 389 | 8 | 381 |
| DBN | 7,478 | 247 | 260 | 21 | 239 |

A virtual bound is the `≤`-side bound `s ≤ ⌈θ/p⌉ − 1` of a θ level, which
has no reason. Grid and DBN are the exception, not the rule: on PB25 and
MaxSAT the bound is virtual in 99 % and 85 % of the entries. 97 % of the
analyses with an unresolved entry still learn a row. The entries are
concentrated: five instances hold 93 % of MaxSAT's virtual ones (one
`judgment-aggregation` instance 57,442 of 65,434) and 90 % of PB25's
(`opm2-z7-s2` 20,283, `BA_RDC4 fibo_10` 14,151).

**Literals a virtual bound would need.** Distinct (slack, bound) pairs among
slack terms whose division is not free: 2,413 on MaxSAT over 79 instances
(median 15, most 249 on 127 slacks), 1,809 on PB25 over 62 (median 14, most
150), 817 on Auction over 71 (most 108), under 50 in every other family. The
instance with 57,442 unresolved entries needs 2 literals. So one column and two
rows per pair would add at most a few hundred of each to an instance. Counted
on today's trajectory; rows that contain such literals would change it.

**Slack forms** (learned rows that read a slack bound and are propagated with
their slack terms): 45 % of learned rows on MaxSAT and PB25, 28 % on Auction,
14 % on Grid. Bound with forms against a build that keeps only the
substituted row (`VAC_PROBE_NO_FORMS`), higher / lower: MaxSAT 131 / 12 (mean
+1.0 %), PB25 89 / 36 (+2.1 %), Auction 72 / 19 (+2.5 %), SPOT5 7 / 2
(+1.9 %), Grid 6 / 4 (+6.5 %), DBN 9 / 1 (+0.05 %), AMaze 3 / 2, Pedigree
0 / 1. So a learned row the trail does not violate once substituted costs
most, per instance, on Auction and PB25, and on the most instances on MaxSAT.

**Watches.** The forms watch every literal of their slacks' rows: 24.8 M
watched variables for 62,420 forms on PB25 (about 400 a form), 5.9 M for
92,829 on MaxSAT. Their slacks are 31,466 and 35,921 distinct rows, which is
what two watch lists per slack would hold. A form's run found an implied
bound of one of its slacks moved once in 14 runs on PB25 and once in 8 on
MaxSAT (a lower estimate of the trail entries their rows would push, since it
sees a move only when a form runs).

## Columns added during a run (2026-11-16) — stage V0, retained

Stage V0 of docs/SLACK_VARIABLES_PLAN.md: a run can add a 0/1 column with
objective 0, and rows over it, and go on. The analysis that adds a column
adds it to the model state at once (matrix, reduced costs, direction and
analysis buffers, propagators) and ends its pass; there the loop's
per-column state (trail, closure, rc-fixing scan, root cache) takes it in,
so every per-column vector of the loop has one length outside that window,
and nothing reads the column inside it. A first version grew the loop's
state at the start of the next pass and made the trail's readers tolerate a
column past their end; review found a reader it had missed
(`RcFixScan::new`, after a level that ended before the next pass). The dual
snapshots that restarts and perturbation restore are given the new columns
with reduced cost 0, which their rows' multipliers of 0 make exact. After the
run the solver takes the columns into its model, tells a proof tracer of each
(`ProofTracer::variable_added`) before the first row that mentions it, and
sets each in the incumbent to the value its definition forces. The defining
rows are learned rows stated by their `red` line.

Tested through `--test-columns <n>` (*Tooling*), which adds `[s_e ≥ ⌈U/2⌉]`
for the conflicting model row after a learned row, used by nothing:

- VeriPB accepts the proofs on `pb06-30-30-4.5` and `n3div36`
  (`--cut-mode always`, up to 200 columns), and 78885 proofs of random LPs
  (6599 with columns) under eight cut configurations, three of them with an
  upper bound and perturbation
  (`experiments/2026-11-16-test-columns/proof_fuzz.py`).
- `random_debug.py --flags "--test-columns 6"`, both backends, about 2100
  instances, clean; again with `--cut-mode always` added to every
  configuration, which puts columns under the upper-bound and perturbation
  configurations, clean.
- With the hook off, bounds and ticks equal `main`'s on three instances in two
  modes, and `regression.sh` passes 25/25.

Two bugs on `main` turned up on the way. A logged solution (`soli`) was
rejected once the proof held a slack's binary definition, since it left the
slack bits unassigned; the line now gives each bit its value at the solution
(fixed here, with a test). And with `--upper-bound` and a negative objective
coefficient, `emit_prooflog`'s debug assertion `eff_obj <= obj` fails
(release builds skip it), with or without cuts; not fixed here.

`ADD_COLUMN_ALPHA` and `GROW_COLUMN_ALPHA` (16 each) are uncalibrated: no
default run adds a column.

## False alarms of the table closure check (2026-11-17) — check corrected

`random_debug.py --tables` failed the debug closure check in `closure.rs` on
about 5% of instances, in every configuration, on both backends. The
tables-plus-inequalities generator of `experiments/2026-11-17-table-closure/`
(built through the API, end-of-pass check only) failed it 12 times in 600 seeds.
Instances shrunk to 9–76 lines by deleting cost functions, tuples and
weights fall into four kinds. The table propagation was right in all of them;
the check demanded more than the table's design promises.

1. **A normalization row pending.** The table rules are complete only with the
   normalization rows `Σ_a x_{v,a} = 1`. Two tuples of one row seeded to 1 set
   two values of a variable to 1, a conflict their normalization row finds.
   The check read the table's rows while that row was queued, or was the
   conflict a pass stopped on. The largest group, with or without derived
   liveness.
2. **An off-trail tuple read as 1 too early.** The check took a tuple kept off
   the trail as 1 once all its values were 1. That holds only once the
   normalization rows have removed the other values.
3. **A zero through a blocked row.** The check took a tuple as 0 through a
   cause whose row was blocked; the table counts it live.
4. **A blocked row on the table's route.** The table makes each deduction
   through one row (a tuple's removal through its removed value's row, the
   last value through its normalization row). When that row is blocked, the
   deduction is lost, although another, unblocked, member row's bound
   consistency implies it. Both with derived liveness and without. A loss of
   inference only, and rare; accepted rather than given a second path.

A suspected fifth kind turned out to be kind 1. With derived liveness, a value
at 1 whose row has one live tuple, the others dead by a seed or never encoded,
does not fix that tuple's values directly. But the normalization row of its
position removes the position's other values, every other value of the
tuple's other positions is then left with no live tuple and removed, and the
normalization rows set the tuple's values to 1, as ALGORITHM.md §7.5 says.
The instances that showed it were all stopped on a conflict of that
normalization row.

The check now (`check_pass_closure`) skips the rows of a family that reaches
its fixpoint only with outside rows (`PropagatorKind::closed_with_outside_rows`,
true for tables) while a row outside the families is queued, cut short or in
conflict. It reads an off-trail tuple as 1 only when no row is queued, and
ignores causes through blocked rows. Both it and the table's own check
(`check_root_closure`, which now takes the matrix) skip every row of a cost
function with a blocked member row or a blocked normalization row over one of
its values (`TableGroups::groups_open_under_blocking`). The end-of-pass check
with no conflict, the queue empty, still checks every other row.

After: `random_debug.py --tables`, seed 3, 300 s, dyadic: 0 failures in 1430
instances, and 0 in 1540 with `--no-binary-tables --no-derived-tables`. The
API generator: 0 of 3000 seeds × 5 cut modes. Debug-only change: release
bounds and ticks are untouched.

## Restart mode learned rows without end (2026-11-17) — stall limit added

In the tables-plus-inequalities generator of
`experiments/2026-11-17-table-closure/`, about a dozen of 100000 solves ran
into a 5-second time limit (docs/OPEN_THREADS.md, "Tiny table models that run
to the time limit"). All were `--cut-mode restart`, and all charged ticks
(about 2·10^9 in the 5 s), so a tick budget stops them. Under `off`,
`retry`, `level` and `always` the same models finish in 2–9·10^4 ticks.

In the restart mode a run that learns a row ends, and `Solver::solve_impl`
solves again while each run learns a row not seen before (`seen` compares
rows syntactically). After a few rounds the bound stops moving (9.975, 8.0,
14.18, 8.31 on seeds 1074, 2803, 10202, 12095; `always` reaches 12, 9.5,
14.88, 10.99) and every round learns the previous row plus one fixed row R.
On seed 1074 the k-th row is `−x0 + 4k x1 − (16k−1) x3 + 20k x19 ≥ 8k+1`,
R = `4x1 − 16x3 + 20x19 ≥ 8`: the conflict at the stalled fixpoint takes the
newest row as a reason and resolves it against the same rows again. A ±1
coefficient keeps the gcd at 1, so nothing divides; the rows approach a
stronger limit row (on 10202, about `x2 + x3 + ~x4 + ~x5 ≥ 2`) and never get
there. Each is new, and none adds anything to what the solver has.

Fix: the solve ends after `RESTART_STALL_ROUNDS` = 50 runs in a row that
learn rows without raising the bound. Chosen on the generator, 20000 seeds in
the restart mode, budget 10^7 (`experiments/2026-11-17-endless-learning/`):

| stall limit | seeds below the unlimited bound | largest loss | budget exhausted | total ticks |
|---|---:|---:|---:|---:|
| none | — | — | 6 | 3.13·10^8 |
| 2 | 84 | 22.9 | 0 | 2.41·10^8 |
| 3 | 34 | 3.18 | 0 | 2.44·10^8 |
| 5 | 16 | 3.18 | 0 | 2.47·10^8 |
| 10 | 5 | 3.18 | 0 | 2.50·10^8 |
| 20 | 1 | 3.18 | 0 | 2.54·10^8 |
| 50 | 0 | — | 0 | 2.67·10^8 |

No limit raised a bound. Seed 6042 gains after a stall of 21–50 runs. The
default configuration (cuts off) and the other cut modes are untouched.

`random_debug.py` ran no `restart` configuration and did not count running
out of ticks, so it could not see this. It now runs `--cut-mode restart`, and
fails a run that exhausts the budget on a feasible instance and again with
ten times the budget (one instance finished at 1.03·10^7 ticks, just past the
default 10^7). With that, 240 s per generator (dyadic release, no per-run
check): 0 failures in 71003 LP and 70566 clausal runs; with `--tables`,
1 in 97536 runs (seed 3) and 8 in 88514 (seed 4), all under
`--cut-mode always`, on three instances. There, too, the learned rows grow
(730 → 2730 between 10^7 and 10^8 ticks) while the bound stays where it is,
inside a single run, where the stall limit does not reach (OPEN_THREADS.md,
"Endless learning in `--cut-mode always` on table models").



## One path for domain changes (2026-11-18) — retained; deferring the enqueue walk not worth building

Three pieces of code applied a fixing (linear rows, `Io::push`, the root
closure) and a fourth a slack bound. All now go through `DomainUpdate`
(`src/assign.rs`, 31b1b8d7). The remaining steps are in `OPEN_THREADS.md`, "One
event path for propagation".

**The change is bit-identical.** 37 instances (regression, PB25, MaxSAT 2024,
`evalgm`) under 7 configurations (default, `--knapsack`, `--no-retract`,
`--no-watched-clauses`, `--cut-mode restart`, `level`, `always`) at 3·10^8 ticks:
all 259 runs give the same JSON output as 463911cc, bounds and ticks included.
Slack bounds were pushed in 14 of them. `cpu_core/cycles/u` on CPU 2, best of 5,
new against old, on a machine that was not quiet: 0.991 to 1.001 on seven
instances. PB11-opm2-z9-s14 read 1.014, and 0.996 when rerun with 9 runs each.

**Deferring the enqueue walk (measured, not built).** A fixing would keep its
eager activity update, and its rows would be enqueued only when the queue
reaches that literal, skipping rows that have run since. The probe kept the
exact FIFO order and counted what this would skip. It ignores the per-row "last
run" stamp the idea needs, so the saving is an upper bound. Default configuration,
2·10^9 ticks, cycle shares from `perf` on a machine that was not quiet; bounds
equal to the unmodified binary on all 11.

| instance | walks skipped | visits skipped | enqueue walk, % of cycles | saving, % of cycles |
|---|---:|---:|---:|---:|
| matrix_5x3_4 | 50.4% | 55.9% | 4.4 | 2.5 |
| css ebay | 40.5% | 39.5% | 2.8 | 1.1 |
| autocorr_bern60-45 | 11.0% | 31.3% | 2.4 | 0.8 |
| causal insurance | 9.6% | 10.0% | 3.5 | 0.4 |
| PB12-NG unif | 9.3% | 9.6% | 3.2 | 0.3 |
| opm2-z9-s14 | 48.6% | 48.6% | 0.3 | 0.1 |
| RBAC 0.5_7 | 32.2% | 0% | 2.5 | 0 |
| hexgrid domset 430 | 1.2% | 0% | 1.7 | 0 |
| kemeny 00051-7 | 0.5% | 0% | 0.1 | 0 |
| wolfram80_8 | 0% | 0% | 0 | 0 |
| relational rc-3 | 0% | 0% | 0 | 0 |

At most 2.5%, before paying for the stamp, so it is not worth building. Cut modes
were not measured. Scripts: `experiments/2026-11-18-domain-update/`.

## Linearizing slack literals (2026-11-18) — retained

Each slack literal `ℓ = [s ≥ t]` now has the slack forms `s − t·ℓ ≥ 0` and
`(U−t+1)·ℓ − s ≥ −(t−1)`, propagated on explicit bounds only, so a true literal
under a virtual bound is a conflict rather than a contradiction nobody sees.
Measured with `--slack-literals --cut-mode always`, 3·10^10 ticks, PB25 and MaxSAT
2024 (923 instances), against cf93f36d (scripts and data:
`experiments/2026-11-18-literal-linearization`):

| | before | after |
|---|---:|---:|
| reasons unresolved under a virtual bound | 1697 | 432 |
| reasons unresolved, all | 5554 | 5340 |
| ticks | 9.14·10^11 | 8.88·10^11 |
| stopped by the tick budget | 14 | 11 |

Bounds: 780 equal, 64 up, 79 down (sign test z = −1.25), median change of those
that moved −2.3·10^-5, mean +2.2·10^-3. **The change does what it was for and does
not move the bound.** About 4900 unresolved reasons remain, none of them from a
virtual bound: those are the larger target.

Lesson: **do not read a corpus comparison's extremes as effects.** The largest
losses (up to −10.6%) and gains (up to +24.7%) were rerun under 60 queue seeds with
every pass varied. None differs (Mann-Whitney |z| ≤ 1.73; the largest gain, on
`GolombRuler-a3v18-15_c18`, gives P(after beats before) = 0.507). With eight seeds,
`network-7` seemed 6% lower; 300 seeds gave 0.490.

The sweep with VeriPB (4·10^6 small models, 300278 proofs, none rejected) and the
gain assertion found four defects, all fixed:

- A literal fixed to 1 at the root kept taking shares of a step, which only cost
  gain. Its slack is repriced before the pass.
- Shares applied out of row order shortened a step when one literal's row (A) was
  another priced literal's slack row.
- A learned form read a blocked row's slack below 0, and forced what its reason,
  read at 0, does not imply. The bound is now kept at 0.
- A form's explanation divided exactly by a coefficient that is rarely a power of
  2, which aborted LP analysis on the dyadic backend. It now rounds as row
  resolution does; on a slack, so that the remainder is never positive, since a
  positive one spends a multiplier that may be 0.

## Expanding slack terms in reasons (2026-11-18) — retained

Of the 5340 reasons `--slack-literals --cut-mode always` left unresolved, 432 were
under a virtual bound. To see what stopped the rest, every failure on five
instances (1172 entries, 22 %) was classified. All are learned rows, and every one
with a literal pivot (1155) propagated before the division by the pivot's
coefficient and not after it: a slack term rounded away what the pivot needed. Of
the 1345 terms that lost strength, 73 % were bounded by the literals of the slack's
own row, 26 % by a lower bound pushed on the trail (88 % of the terms on
`css-refactoring_wt-londonist`), and 1 % by the virtual bound. None had a literal
stating its bound.

A term of the first kind can go: `c·s` becomes `c·(a·x − b)`, by adding `c` times
the slack's definition. Its literals read the same bound, so the reason is as
strong, and a literal loses nothing in the division. It is a third preparation,
tried only when the first two leave the entry unresolved, so `--slack-literals` off
is unchanged. Against 4dc3f4b6, same corpus and budget (923 instances; scripts and
data: `experiments/2026-11-18-slack-expansion`):

| | before | after |
|---|---:|---:|
| reasons unresolved | 5340 | 1265 |
| under a virtual bound | 432 | 348 |
| instances with any | 120 | 92 |
| slack terms expanded | 0 | 2928 |
| learned rows | 359066 | 355304 |
| ticks | 8.88·10^11 | 8.80·10^11 |
| stopped by the tick budget | 11 | 10 |

Bounds: 832 equal, 42 up, 49 down (sign test z = −0.73), mean relative change
+1.1·10^-4. **Three quarters of the unresolved entries go, at no cost in ticks, and
the bound does not move**, as with the linearization. The extremes (+10.9 %, −5.0 %)
were not rerun under queue seeds. The sweep with VeriPB (4·10^6 small models, 300255
proofs, 123585 expansions) rejected none; its one failure is the budget spent in a
later solve by rational seed 112 #67132, as before the change.

What is left has not been reclassified. `css-refactoring` now has the most (401),
and terms under a pushed bound are not touched by this change.

## Literal forms ahead of the model's rows (2026-11-18) — retained

With learned rows running after the model's rows, the forms that state what a
slack literal means ran late too. A row then went on propagating under a virtual
bound that a literal fixed true already contradicted, and integer analysis could
not resolve what it propagated: of 94 such failures classified on 12 instances,
78 had the literal fixed true. The forms acting only on explicit bounds now run
at the first queue level.

`--slack-literals --cut-mode always`, 3·10^10 ticks, PB25 and MaxSAT 2024 (923
instances), against 96300abb (`experiments/2026-11-18-literal-form-order`):

| | before | after |
|---|---:|---:|
| reasons unresolved | 1265 | 1918 |
| under a virtual bound | 348 | 4 |
| slack terms expanded | 2928 | 2303 |
| learned rows | 355304 | 357759 |
| ticks | 8.80·10^11 | 8.49·10^11 |
| stopped by the tick budget | 10 | 10 |

Bounds: 791 equal, 72 up, 60 down (sign test z = 1.04). The virtual-bound failures
are gone, and the total rises: a 12-instance sample had suggested a fall (458 to
368), the corpus does not. The rise is in terms under a pushed bound. VeriPB
accepted all 300277 proofs of the sweep; two runs spent their budget in a later
solve (dyadic seed 110 #75285, rational seed 119 #41767), not diagnosed.

## Cancelling slack terms with the reasons of their bounds (2026-11-18) — retained

Of 454 unresolved entries classified on 12 instances, each had exactly one term
the division weakened, and 79 % of them had a lower bound pushed by a learned
row's slack form. `reduce_slack_terms` is a fourth preparation of such a reason
(stage F2 of `SLACK_VARIABLES_PLAN.md`): the reason `Q` of the bound is prepared
with the slack as its pivot, which gives it coefficient 1, and `c` times it is
added for the term `c·ŝ`. Terms `Q` brings are treated the same way, to depth 8,
at most 64 cancellations and 4096 literals per reason; none of these limits was
varied.

`--slack-literals --cut-mode always`, 3·10^10 ticks, 923 instances
(`experiments/2026-11-18-slack-reduction`, job 3426251; the middle column is the
run of the previous entry):

| | 96300abb | forms first | + reduction |
|---|---:|---:|---:|
| reasons unresolved | 1265 | 1918 | 69 |
| under a virtual bound | 348 | 4 | 10 |
| instances with any | 92 | 93 | 21 |
| terms cancelled | 0 | 0 | 1109 |
| ticks | 8.80·10^11 | 8.49·10^11 | 8.55·10^11 |
| stopped by the tick budget | 10 | 10 | 11 |
| learning stopped by the guard | 17 | 15 | 15 |

Bounds against forms first: 835 equal, 49 up, 39 down (z = 1.07). Against
96300abb: 785 equal, 76 up, 62 down (z = 1.19). On a 12-instance sample more went
down than up (6 to 3); the corpus does not bear that out. No queue seeds were run,
so the largest single changes (−14.7 %, +7.8 %) are not read as effects. Time
against 96300abb, same job, 202 instances of at least 1 s: geometric mean ratio
0.88, median 0.93, total 3149 s to 2808 s. A few instances cost far more ticks (5×
on `PB25-Charlotte-06-2_c24`, 3.8× on a `dalculus` instance).

Proofs: 300592 checked in the sweep, none rejected, none left unchecked, with
161541 reductions. One budget spent in a later solve (rational seed 119 #41767).
The sweep's solves stopped by the learning guard fell from 89 to 7.

The 69 entries left have not been classified, so F2's acceptance criterion is not
yet shown to hold.

## Integer learning against main (2026-11-18)

Branch at 96300abb against `main` at 90b519bd, 923 instances, 3·10^10 ticks, one
node type, all configurations of an instance in one job
(`experiments/2026-11-18-learning-vs-main`, job 3423692; before the two entries
above).

| | same | up | down | z | time ratio, geometric mean (≥ 1 s) |
|---|---:|---:|---:|---:|---:|
| no learning, branch vs main | 923 | 0 | 0 | 0 | 0.97 |
| `always`, branch vs main | 801 | 66 | 56 | 0.91 | 0.90 |
| `always` + literals vs main `always` | 777 | 69 | 77 | −0.66 | 1.07 |
| literals vs none, on the branch | 785 | 63 | 75 | −1.02 | 1.19 |

Literals do not yet pay on these corpora: 16 % more ticks than learning without
them and no bound gain. Learning against no learning raises 404 bounds and lowers
127, and 80 instances lose more than 1 %, mostly `PB06` and `PB24`; `main`'s
learning shows the same (78).

## A blocked row (A) takes its slack's virtual bound away (2026-11-19) — retained

In two models of the proof sweep (seed 102 #51490, seed 103 #95160) a row went
on reading its slack's virtual bound `s ≤ u` while a literal `ℓ = [s ≥ t]`,
`t > u`, was true: its row (A) `s − t·ℓ ≥ 0` would have reported the conflict
but was blocked, and the allowance of a priced literal with a blocked (A) falls
back to the plain virtual bound. Analysis explains `s ≤ u` by `ℓ` false, finds it
true, and leaves the entry unresolved; the run learned rows until the guard
stopped it (OPEN_THREADS.md, "Endless learning in `--cut-mode always` on table
models").

The rule: a row whose allowance is below the threshold of a literal on its slack
whose (A) is blocked has no virtual `≤` side (`RootClosureCache::allowance_of`),
and reads only its slack's explicit upper bound, which has a reason. The root
cache records every literal's (A), not only the priced one's; a step that blocks
an (A) recomputes its slack row's allowance, and a rounding abandon rebuilds them
all. Linear rows keep their `≤` side on an explicit bound (a new one wakes the
`≥` side, which schedules the `≤` side); clauses and nested combinations read
only the allowance, so they lose that side. Raising the read to `t` instead does
not work in general: `s ≤ t` has a reason only when `t` is the domain maximum or
`[s ≥ t+1]` is false. Blocking the whole row works too, but also drops its `≥`
side and its place in directions. A new tick constant,
`LE_ALLOWANCE_LITERAL_ALPHA`, prices each literal read; it was not calibrated.

The two models (release-debug, 10^8 ticks):

| model, solve | bound before | bound after | guard | unresolved (virtual) |
|---|---:|---:|---|---|
| #51490, 0 | 7.3196 | 7.3757 | 1 → 0 | 597 → 0 |
| #51490, 1 | 6.9118 | 6.9336 | 0 → 0 | 0 → 0 |
| #95160, 0 | 15.9926 | 15.9885 | 1 → 0 | 400 → 1 |
| #95160, 1 | 20.5814 | 20.2548 | 0 → 0 | 0 → 0 |

`--slack-literals --cut-mode always`, 3·10^10 ticks, 923 instances, before
c615c1d0 and after in one job on one node type
(`experiments/2026-11-19-blocked-literal-reads`, job 3436054):

| | before | after |
|---|---:|---:|
| reasons unresolved | 69 | 89 |
| under a virtual bound | 10 | 4 |
| ticks | 8.55·10^11 | 8.63·10^11 |
| stopped by the tick budget | 11 | 12 |
| instances where the guard stops learning | 5 | 3 |

Bounds: 820 equal, 49 up, 54 down (z = −0.49); 19 up and 22 down by more than
10^-3, 4 and 5 by more than 10^-2 (largest −4.6 % on an `mpe` instance, +6.0 % on
`correlation-clustering Protein4 N400`). No queue seeds were run. The rise in
unresolved entries is mostly one instance (`correlation-clustering Orl N300`, 1 →
46, none virtual). The guard no longer engages on `ParametricRBACMaintenance`
(22986.5 → 22953.9, budget spent both times) or on `judgment-aggregation-00049`
(497.768 → 497.754); on the three PB instances nothing changes.
`judgment-aggregation-00051-00000009` now spends the budget (611.844 → 611.858).
Time was not compared: the grid ran without a warm-up, so the first configuration
pays the first-run penalty.

The three table instances of `experiments/2026-11-17-endless-learning`, with and
without literals: no bound changes.

Proofs: 300609 checked in the sweep (`literals_across_solves`, job 3436431), none
rejected, none left unchecked, no failures; the guard engaged in 1 solve
(7 before). The test `slack_terms_are_expanded_and_proved` needed a new model: on
the rational backend its old one no longer expands any term.

## Pricing the slack literals: ablation (2026-11-19) — pricing removed (fab1aa2a)

Step 1 of OPEN_THREADS.md, "Slack terms in cutting-planes analysis: fewer special
cases": with the literals' forms running at the first queue level, is pricing (moving
part of a row's multiplier to a literal's row (A)) still needed? The option
`--no-slack-literal-pricing` (*Ablation*) makes `SlackLiterals::reprice` do nothing,
give-back included, so a row (A) holds only what steps put on it. Scripts and runs:
`experiments/2026-11-19-pricing-ablation/`.

923 PB25 and MaxSAT 2024 instances, `--slack-literals --cut-mode always`, 3·10^10
ticks, one binary (job 3440736), unpriced against priced:

| | priced | unpriced |
|---|---:|---:|
| bound up / down / equal | | 77 / 65 / 781 (z = 1.01) |
| ticks, geometric mean ratio | | 0.967 |
| unresolved entries (virtual) | 89 (4) | 107 (69) |
| rows learned | 354379 | 392754 |
| columns added | 14194 | 27407 |
| literal substitutions | 37730 | 55064 |
| instances where the guard engaged | 3 | 3 |
| budget spent | 12 | 9 |

The 69 virtual entries are spread over 37 instances, at most 5 each.

Proof sweep (`slack_literals_across_solves`, `VACLP_FUZZ_NO_PRICING=1`, job
3440738): 300767 proofs, none rejected, none left unchecked, the guard engaged in no
solve. 9 failures, all dyadic, where the priced sweep at the same commit has none: 7
budgets spent and 2 panics `slack bottleneck forces k=0` (seed 110 #64831 on C10,
seed 115 #2018 on C27). Both rows have literals on their own slack; C10 is also row
(A) of another literal. Not diagnosed. The debug soak without pricing (seed 31,
600 s, both backends, 524932 runs) is clean.

So the bound does not need pricing. The rest of this entry is how the code was
made not to need it either.

**The `k = 0` panics (2ff37de1).** Not pricing: a rounded resolution of a slack
bound left −1/2^26 on the row, which put it on `residual_slacks`; a later
explanation added +11/4 there and the upper bound it read was skipped, leaving a
positive slack coefficient on a row with multiplier 0. Fixed by skipping only the
leftover's sign. The grid priced is bit-identical to 976521ca; the panics are gone
unpriced, the 7 budget failures remain.

**The budget failures: literals on the slacks of literals' rows.** On `s120-5153`
unpriced, 684 of 1066 literals sit on the slack of another literal's row (A) (40 of
77 priced). With `ℓ = [s_e ≥ t]`, `s_A = s_e − t·ℓ`, a literal `[s_A ≥ k]` is
`[s_e ≥ t+k]` only for `k ≥ t`, and two intervals on `s_e` otherwise; at depth `d`
of a chain, up to `2^d`. Three rules, each run on the grid and both sweeps
(numbers in the experiments README):

- *No literal on the slack of a row (A) or (B)* (312207f0): all nine replays
  finish; unresolved entries 89 → 21972 priced (virtual, on 104 instances), the
  guard engaging in 463 sweep solves instead of 1. Bounds 59 up, 46 down.
- *Depth cap 1* (16775982): a literal may sit on the slack of a row (A) or (B) of
  a depth-0 literal, no deeper; a chain that wants depth 2 has its top row and
  the rows defining literals on it blocked (`set_blocked_constraint`), unless
  the bound rose by the next analysis. Unresolved 21972 → 5868, guard in 4
  solves. Bounds against 2ff37de1: 40 up, 41 down.
- *The rise test reads the level* (7e3a9fd9): a rise counts only above the
  tolerance and a quarter of the level's average step gain. Bounds 12 up, 11
  down against 16775982. Two experimental options: `--persistent-chain-blocks`
  (re-block after the reset at each θ change, restart and perturbation) and
  `--chains-through-learning` (a learned row that read a literal's row joins its
  chain). Neither moves the bound beyond noise (z from −1.84 to +1.59 over six
  configurations); persistent blocks cut unresolved entries by ~3.5×.

A sweep failure under `--chains-through-learning` (seed 103 #92881, "missed
propagation on row 29") was a blocked row marked quiet: it returned from bound
consistency having forced nothing, and after the block was cleared the mark kept
the scan from scheduling it. Fixed in f931b804; regression suite and exact-tick
tests unchanged.

**Pricing removed (fab1aa2a).** 1240 lines: `conflict::Splits`, repricing, the
literal's term in `allowance_of`, the give-back, the adoption. Chains through
learned rows went with it (the option was noise). Grid against f931b804
unpriced: default 5 up, 0 down, ticks ×1.000, unresolved 9849 → 9858;
persistent 7 up, 0 down. Against priced: 72 up, 70 down (z = 0.17), ticks
×0.963. Persistent against default: 25 up, 37 down (z = −1.52), unresolved
9858 → 2143. Sweeps: default 300781 proofs, none rejected, 2 failures (#47734,
seed 114, both backends, budget spent); persistent 300802 proofs, 0 failures.
Debug soak with literals, 600 s, both backends: 417516 runs, clean. The
regression set's bounds equal f931b804 unpriced except `domset-mw19-19`, equal
there too under `--no-replay --queue-seed 0`: the varied queue order and
replay read tick totals, and the removed charges lower them.

**#47734 is a θ ramp, not a cycle, and the persistent sweep's clean run is
trajectory.** At θ = 5.0·10^-4 each round puts a literal on the slack of the row
learned the round before, false at cost θ, and the step gains θ: 3.002·θ per
three rounds over 770 literals, bound 3.889 at the budget, integer optimum 4.
Persistent blocks diverge at the first θ change, show the same pattern in shorter
runs, and end at 3.346. Persistent blocks stay experimental.

On 37 traced instances (the 30 adding most columns, the 7 spending the budget),
steps within 3 % of θ are 5–8 % of steps where literals are many, in runs of 2–11.
Long runs come where literals play no part: dobutsu-shogi-master-noopt 2192 of
2519 steps at θ, run 735, with or without literals, and without cutting planes
238 of 2109, converging; the three RBAC instances that spend the budget, runs
59–95. Gain/θ across the 37: median 0.25–1.2, p10–p90 roughly 0.1–2;
dobutsu-shogi 0.75–1.00 with no θ change at all. A run at θ ends mostly on a step
of another size at the same θ. Open thread: "Long runs of steps of about θ at
one θ".

**Lessons.** A rule that fixes one sweep model under one option is one
trajectory; check it on the corpus before calling it a cause. Two debug soaks
with one seed share `target/random-debug-failures/current-<seed>.lp`: give each
its own seed.

## One source per slack bound in cutting-planes analysis (2026-11-21) — retained

Step 3 of "Slack terms in cutting-planes analysis: fewer special cases"
(OPEN_THREADS.md). Stage F1 of SLACK_VARIABLES_PLAN.md, lazily: a slack form
that reads a slack at the bound its row's literals imply, tighter than the
trail's, records that bound on the trail with the row itself as reason
(`PropagationKind::Bound`) before it reports a conflict or a deduction. The
entry wakes nothing, since every reader already takes the tighter of the
two, and cannot make the row itself propagate (`lhs_max − a_j ≥ lhs_min`).
Row `i` does not push eagerly and forms do not wake on bound events: no
watch is saved, and that half of F1 is not done.

Analysis then reads a slack's range on the trail (and the bounds it kept)
only, and cancels a term through the source of its bound: the slack's
definition when its own row recorded it, the learned row's form when a
family pushed it. Gone from `cuts.rs`: the reading of bounds at a past
position (`value_before`, `mark_slack_rows`, `substitute_at`), the literal
that states a bound (`asserting_literal`), `expand_slack_terms(_indexed)`,
`SlackTerms::Expanded`, and the substitutions after the last resolution.
`cuts.rs` −375 +133; the whole change −381 +247. A `Row` reason reads its
sides' bounds before its own implied entries
(`slack_bound_before_from_others`). LP analysis skips the new entries as it
skips every non-family bound entry.

Default configuration and `--slack-literals` without cuts: bit-identical
(bounds, ticks) on 5 regression instances. Cut modes are not: the new
entries change the trail, and retraction is refused while a slack bound is
on it.

Grid against fab1aa2a (`--slack-literals --cut-mode always`, 3·10^10 ticks,
923 instances, `experiments/2026-11-21-slack-sources`): bound up 77, down 69
(z = 0.66), ticks ×1.013 (geometric mean). Unresolved entries 9858 → 11244
(virtual 9812 → 10778); rows learned 378483 → 409584; cancellations through a
definition 1899 → 2586, through a bound's reason 792 → 7805; literal
substitutions 50080 → 43340; 1.05 M implied entries recorded. Budget spent on
10 instances against 7 (Mildew, two Kemeny, a hexgrid domset in; KE_610 out);
stalls on 6 against 3, 13 of the 19 on opm2-z9-s14.

Sweep (both backends, VeriPB): 300827 proofs checked, none rejected, none
unchecked; failures #47734 (seed 114, both backends, the known θ ramp) and,
new, seed 108 #11166 (dyadic, round 1): it spends 10^8 ticks in solve 1 at
13.99 without learning, where fab1aa2a converges at 14.48; with 10^9 it
converges at 14.49. It is "F∅IC does not end after a change, with literals"
(OPEN_THREADS.md), the feasible kind: the first F∅IC of solve 1 over the
336 rows takes 9.25·10^8 of the 9.32·10^8 ticks (99.9 % of traced time in
`foic_pass`), the bound rising 13.96 → 14.10 with gains per 10^8 ticks
decaying 0.023, 0.020, …, 0.005; the VAC loop after it (38 steps, 33 rows
learned, 14.10 → 14.49) takes under 10^7. Before the change solve 0 learns
272 rows rather than 332 and the creep does not happen: trajectory
(`replay_11166.rs`, `probe_11166.rs`).
Debug soak with `--slack-literals`, 600 s: 165901 runs dyadic (seed 37),
171777 rational (seed 38), clean.

**Lesson.** The seed-collision lesson above was not read before the soak: the
first attempt shared seed 37 across backends and reported 44497 bound
failures, all of them the other process's instance.

## The reason as read, then one pass (2026-11-21) — retained (variant B)

Step 4 of "Slack terms in cutting-planes analysis: fewer special cases".
`prepare_reason` prepared a reason up to three times (`SlackTerms::Kept`,
`Literals`, `Reduced`). Two readings, against step 3 (003e3e80) on the 923
instances (`--slack-literals --cut-mode always`, 3·10^10 ticks;
`experiments/2026-11-21-prepare-once`):

- **B, retained:** the reason as read; only if it loses the pivot, one pass in
  which virtual-bound terms become literals and trail-bounded terms are
  cancelled through their source (`Literals` merged into `Reduced`). The
  reduction's limits keep the remaining terms instead of failing the
  reason. 914 equal, 5 up, 4 down; ticks ×1.000; unresolved 11244 → 11841.
  Sweep 300827 proofs, none rejected, failures as at step 3 (#47734, #11166).
  Soak clean (187233 dyadic, 217540 rational). −28 +19 lines.
- **A, not kept:** one pass over every term the division would weaken, no
  attempt as read. 93 up, 87 down (z = 0.45), ticks ×1.004, but columns
  23271 → 59083, literal substitutions 43340 → 219474, stalls on 12
  instances against 6. A probe (`probe-A.diff`) shows the pass never loses a
  reason that resolved as read; on css-refactoring openstreetmap 80 % of its
  substitutions are in reasons that resolved as read. Where A adds 100 or
  more columns the bound gains (59 up, 29 down, ticks ×1.88); where it adds
  none it loses (10 up, 29 down): the learned rows hold literals where they
  held slack terms, and their forms stop pushing slack bounds (mul_8_11:
  2488 → 0 slack bounds, 3448 → 61 rows, 39.57 → 34.83).

**Lesson.** A slack term kept in a learned row is not only a weakening
waiting to be removed: through the row's form it propagates bounds onto other
rows' slacks, and that cascade is where much of the learning comes from.

## Allowances through literals after a satisfied learned row (2026-11-21) — retained (gated)

The learning stalls left on the corpus (19, on 6 instances, at 609b23c5) come
from learned rows violated only through slacks held at their allowance
(`s ≤ u`, a virtual bound without a reason): the trail satisfies the row, the
loop propagates again and finds the same conflict, and no EPT step is taken
in between. On KE_610_007 each such row has 42 allowance terms, none with a
literal; on KE_410_001 8, 4 of them with an existing false literal.

Fix: replace a term `c·s` whose allowance the violation needs by
`c(t−1) + c(U−t+1)·[s ≥ t]`, `t` the least threshold keeping the resolvent
violated (`literals_for_allowances`, `src/cuts.rs`). On the 923 instances
(`--slack-literals --cut-mode always`, 3·10^10 ticks;
`experiments/2026-11-21-allowance-literals`), against 609b23c5:

| | ungated (every analysis) | gated (retained) |
|---|---|---|
| bound up / down / equal | 71 / 283 / 569 (z = −11.27) | 63 / 77 / 783 (z = −1.18) |
| ticks (geometric mean) | ×1.37 | ×1.002 |
| columns added (23710 before) | 170256 | 50472 |
| rows learned (411057) | 733527 | 453538 |
| learning stalls, instances (19, 6) | 4, 4 | 3, 2 |
| budget spent (10) | 3 | 8 |

Ungated loses for the reason variant A did ("The reason as read, then one
pass"): learned rows lose their slack terms, and with them the slack forms
that pushed bounds onto other rows' slacks (z7-s2 −22853 → −44076 dyadic,
−48229 rational). Using only literals that already exist leaves the stalls.
Gated: literals only after a learned row left the trail satisfying it, until
the next EPT step. Largest gains opm2-z9-s14 (+4998), opm2-z7-s2 (+4145);
largest drops causal-discovery n7, dalculus, correlation-clustering Orl and
Protein4. Proof sweep: 301424 proofs, none rejected or unchecked, no failure
(#47734 and #11166 gone); its solves stopped by the guard 6 → 3. Debug soak:
dyadic clean; rational's 4 failures (`--step-rule interior`, budget, one
model) are the same at 609b23c5.

A first version double-counted the constant moved to the right-hand side in
the tracked maximum and asked for a threshold ≤ 0 (soak panic, "a threshold
inside the slack's range"); fixed before the runs above.

## Trail bounds on slacks through literals too (2026-11-21) — retained

The two instances still stalling after the previous change
(`experiments/2026-11-21-allowance-literals`, "The two stalls left"):

- `PB24-KE_410_001`: three slack terms under a bound `s ≤ 0` that a slack
  form pushed onto the trail. Not an allowance, so they were kept; the
  learned row, slacks substituted out, is satisfied by the assignment, since
  the bound constrains unassigned variables jointly.
- `judgment-aggregation-...-00049-00000405`: one term on a literal's row at
  depth 2 whose chain was blocked before the window; a blocked row still
  reads its allowance.

Stating every slack term with an upper bound below its range through a
literal (`literals_for_slack_bounds`) ends both (KE_410: −13242.064 →
−13242.257, ticks 6.8·10^9 → 7.9·10^8; kemeny 496.257 → 496.118). On the 923
instances against cec7808a: 30 up, 37 down, 856 equal (z = −0.86), ticks
×1.002, stalls 3 on 2 instances → 0. Also taking a blocked row's virtual `≤`
side away: 11 up, 13 down against this alone, and it changes allowances
without `--slack-literals`; not kept. VeriPB checks both instances' proofs;
debug soak clean (177568 dyadic, 209223 rational). Proof sweep: no proof
rejected or unchecked; three models still reach the guard (rational seed 107
#90404, seed 110 #31593, dyadic seed 119 #16601).

## A blocked row has no allowance (2026-11-21) — retained

After 81461177 the corpus reaches the learning-stall guard nowhere, but five
models of the proof sweep do (dyadic seeds 103 #99341, 118 #10325, 119
#16601; rational seeds 107 #90404, 110 #31593; found with a temporary edit
that reports a solve stopped by the guard as a failure, replayed with
`experiments/2026-11-21-allowance-literals/replay_sweep_stalls.rs`). All five
have one shape: the learned row keeps one slack term, on a literal's row at
depth 2 whose chain is blocked; the row still reads its allowance `s ≤ 0`
while the trail has `s ≥ 1`. A blocked row propagates nothing, so the
contradiction is never reported, and analysis reads it each time
(kemeny-00049 had the same shape). Fix: `allowance_of` gives a blocked row no
`≤`-side allowance, extending the fix of 2026-11-19 ("A blocked row (A) takes
its slack's virtual bound away") from the slack a literal is on to the
blocked row's own slack.

- The five models: no stall on either backend.
- Corpus (with 81461177, `--slack-literals --cut-mode always`): against
  81461177, 11 up, 13 down, 899 equal (z = −0.41), ticks ×0.998, no stall
  (the "both" column of `allowance-stalls-20261121-165920-34419f9a-dirty`).
- Proof sweep: 301429 proofs, none rejected or unchecked, no failure, no
  solve stopped by the guard (5 before).
- Regression suites (default configuration): 25/25 on both backends, no bound moved.
- Debug soak: 177532 dyadic, 215580 rational, clean.


## The learning-stall guard as an assertion (2026-11-21) — retained

With the three fixes above nothing on the corpus or in the proof sweep reaches
`LEARN_STALL_ROWS`, so debug builds now assert that no run with
`--slack-literals` does. The release guard stays: without literals
`always-4-755` still reaches it, and `main` has the same loop.

The first debug soak with the assertion (dyadic seed 51, 235862 runs) failed
on two random models, both under `--perturb-on-stall`:

- `51-3199` (7 variables, 4 rows, optimum 1): the assertion fired. It was the
  count, not the analysis. The count measured rows against the best bound of
  the run, and a perturbation can lower the bound (`perturb.rs`). After the
  best bound, each perturbation dropped the bound from 7.94 to about 5
  (internal objective, offset 7); the run climbed back to 7.6–7.8 with about
  50 rows learned and perturbed again. Four such climbs made 200 rows. Fix: a
  perturbation that moves the dual solution (`perturb_level`, `perturb_run`)
  starts the count again from the bound it leaves. The model then ends after
  its 6 perturbations, at 1.7·10^7 ticks, with no stall.
- `51-5961`: ran out of the soak's 10^8 ticks on a feasible model. Not the
  guard: its longest window without a gain is 150 rows. With literals it is
  slow: 1.03·10^8 ticks to 26.88 (`--perturb-on-stall 3 --cut-minimize
  step`), against 3.4·10^5 ticks to 27.0 without literals and 1.6·10^7 ticks
  to 26.846 at 609b23c5, before the three fixes. `51-3199` also ends lower
  than at 609b23c5 (0.944 against 0.99999). Not looked into; VAC fixpoints are
  not unique, and the corpus comparison of the fixes was neutral.

VeriPB accepts the proof of `51-3199` (≥ 1). Debug soak with both changes:
dyadic seed 53 (276207 runs), rational seed 54 (289655 runs), clean. The
default configuration does not perturb, so its bounds and ticks are unchanged.

## Why reason entries stay unresolved, and the bound's reason weakened (2026-11-21) — retained

Stage F2 of `SLACK_VARIABLES_PLAN.md` is accepted when every entry left
unresolved is past a limit. To see which are, each unresolved entry now
records why, as bits (`unresolved_cause`, `cuts.rs`), counted in
`cut_unresolved_causes` of the JSON output. On the 109 instances that left
an entry unresolved (`--slack-literals --cut-mode always`, 3·10^10 ticks;
`experiments/2026-11-21-unresolved-causes`), at 85dc42a7:

| cause | entries / instances |
|---|---|
| depth 2: a literal on the slack of a literal's row | 14289 / 101 |
| the literal is the pivot, with the other sign | 289 / 31 |
| the bound's reason not added (all traced: over 4096 literals) | 88 / 5 |
| the literal is not false before the entry | 55 / 36 |
| none recorded | 18 / 6 |
| the bound's reason fails | 2 / 1 |

Four changes:

- **The pivot with the other sign** (91c3e4ac). The literal for a slack term
  was refused whenever it was the pivot's variable. It is now refused only
  with the other sign, and a literal met with both signs is merged:
  `w·ℓ + w′·~ℓ = min(w, w′) + |w − w′|·ℓ′`.
- **The pivot as a literal** (91c3e4ac). The pivot was refused as "not false
  before the entry", which it never is; it is accepted.
- **Weaken the bound's reason first** (16f37e53). The entries with no cause
  were of two kinds. In OGR_19 and factor P=283, the bound's reason `Q` held
  the pivot negated, and adding `c·Q` cancelled the pivot. In
  Charlotte-mini-24-2, `Q` brought in true literals, whose slack the sum
  inherits. `Q` implies its bound with its literals that were not false at
  the bound counted at 1, so weakening them away first leaves that bound
  unchanged and adds none of their slack. In the proof it is a step of its
  own: `Q` plus literal axioms.
- **Substitute again after a reduction** (16f37e53). With `Q` weakened,
  Charlotte's reason still implied the pivot before division, but a slack
  term `Q` brought in under a virtual bound was rounded up by the division.
  The substitution by literals ran only before the reduction; it runs again
  after one.

On the 923 instances at 16f37e53, against the "both" column of
`allowance-stalls-20261121-165920-34419f9a-dirty` (05940d42): bounds 61 up,
61 down, 801 equal (z = 0.00); ticks ×1.010; unresolved 14449 → 13671;
reductions 7462 → 10207. What is left:

| cause | entries / instances |
|---|---|
| depth 2 | 13615 / 104 |
| over 4096 literals (KE_410_001, KE_610_007, KE_230_000, KE_680_004, n3div36) | 57 / 5 |
| the bound's reason fails | 6 / 5 |

All 6 of the last are the depth cap inside the bound's own reason (cause
`DEPTH | REASON_FAILED`, traced on each). So every unresolved entry is past a
limit. The not-false entries are gone as well; they came from bound reasons
that held literals true on a contradictory trail, now weakened away.

VeriPB accepts the proofs, at 3·10^9 ticks, on OGR_19 (≥ 19), factor P=283
(≥ 195), Charlotte-mini-24-2 (≥ 16049), mpe random-net-30-5 network-4 (≥ 7038),
PB06-30:70:4.5:0.5:100 (≥ −68), PB06-factor P=331 (≥ 246), PB07-6_12
(≥ 5856), PB06-cc (≥ 1567). Proof sweep (`slack_literals_across_solves`,
40 tasks, run `weakened-reasons-sweep-20261121-201644-16f37e53`): 303142
proofs checked, none left unchecked, no failure, no solve stopped by the
guard. Debug soak with `--slack-literals`, 600 s: dyadic
seed 57 (163279 runs), rational seed 58 (205897 runs), clean. Bounds change
with `--slack-literals` only.

**Tick rates with literals** (`experiments/2026-11-21-slack-ticks`):
vac-calibrate on 10 instances, `--cut-mode always`, with and without
`--slack-literals`, each pair on one node. ns/tick spread 2.42× with literals,
2.44× without, both inside the 3× band of `TICKS.md`; literals run at ×1.15
the ns/tick (geometric mean; at most ×1.97, PB06-domset). Nothing is
re-priced; the pricing constants went with pricing (fab1aa2a).

## Slack forms keep their literal sum (2026-11-21) — retained

PERF_FINDINGS item 11 ("Slack forms: wake on fewer of their own literals")
read the wake-up measurement of `experiments/2026-11-21-g-estimate` as "73 %
of the family's ticks are runs woken by the form's own literals". That
measurement counted a run as own-literal whenever an own literal was among its
wakes. Nearly every run is in fact the instance's first run of a pass (all
instances are queued at each pass start): 1.07 M of 1.23 M runs on PB07-fir09,
212 k of 257 k on PB24-KE_680_004, 128 k of 153 k on PB06-cc (`--slack-literals
--cut-mode always`, 3·10^9 ticks).

**Two gates rejected (temporary code, not kept; the first is
`experiments/2026-11-21-slack-sum/wake-gate.diff`).**
- *A room carried between runs.* After a run that propagated nothing, keep
  `max − rhs` and lower it by an upper bound on what each later fixing takes
  (its own term, the slack terms and feasibility margins of the slacks'
  rows); skip a run while the room covers the largest open `|c|` and the slack
  terms' need. Sound (a debug check ran every skipped run: none propagated),
  but it skipped about 1 % of runs and saved 0–0.8 % of ticks: a run seldom
  comes with a room from earlier in the same pass. Not enqueueing a skipped
  instance changed the queue order and the trajectory; skipping at dequeue
  does not.
- *A room carried across passes,* valid when the instance's base (seeds,
  allowances, slack bounds, blocking) is unchanged, with the slack need bounded
  statically by `|g|·min(allowance, U_i)`. Simulated: 1–1.7 % of the
  pass-start entries skippable. The forms whose base stays the same are the
  short ones.

**What the cost is.** The forms are long (about 2260 entries a run on
KE_680_004, 260 on fir09, at most 32 of them slack terms), and every run sums
all literals afresh, where a row keeps `lhs_max` incrementally. The row gate
`max − rhs ≥ max_abs` (static largest `|c|`, no sorting: sorted rows were
rejected in "One column walk per fixing") holds, together with the slack
terms' need, on 96 % (fir09), 83 % (KE_680_004) and 51 % (PB06-cc) of the
literal entries runs read, and never on a run that propagates.

**What was built.** Each form keeps its literals' part of `max R` at the base
(summed at the first pass after `rebuild_base` or a grown closure, patched in
`patch_base` per seed that changes, through per-variable occurrence lists) and
on the trail (reset to the base at `begin_pass`, moved by each fixing in
`notify` and in the family's own forcing loop, since the pushing family is not
notified). A run reads its slack terms, and its literals only when the room is
below the largest `|c|`; replay and newly added forms sum afresh. Charge
points: the scan now prices only what it reads; `SLACK_ROWS_BASE_ALPHA` (2,
uncalibrated) per term summed or (seed change, form) pair patched. Propagation
is unchanged; the trajectory moves only through choices that read ticks
(retraction weighs a pass's replay cost). Temporary debug self-checks
(incremental sum = full sum at every run; patched base sum = trail sum at every
pass) held on the three instances above and through the soaks, then were
removed.

**Measured.**
- Local, 3·10^9 ticks: fir09 ticks 1.83·10^9 → 1.08·10^9 (−41 %, same
  trajectory), user cycles (CPU 2, three rounds) 20.9·10^9 → 19.9·10^9 (−5 %);
  PB06-cc ticks −16 %, cycles −2.5 %; KE_680_004 spends the budget in both,
  learning 1091 rows instead of 924. On fir09, `SlackRows::run` falls from
  14.1 % to 3.5 % of cycles and `notify` takes 4.7 %.
- Corpus grid (923 PB25 and MaxSAT 2024 instances, 3·10^10 ticks,
  `epyc-9754`; run `slack-sum-20261121-222556-d2353b5c-dirty`):

  | | `--slack-literals` | without |
  |---|---|---|
  | bound up / down / equal | 60 / 7 / 856 (z = 6.47) | 42 / 4 / 877 (z = 5.60) |
  | ticks, geometric mean / total | ×0.989 / ×0.953 | ×0.993 / ×0.983 |
  | wall, geometric mean (≥ 1 s) | ×0.945 (211) | ×0.999 (191) |
  | stop reasons | unchanged | unchanged |

  KE_680_004 and KE_610_007 take 0.54–0.57× the ticks and 0.81–0.86× the wall
  time. Wall times are single cluster runs, with trajectories that differ.
- Why ticks overstate the gain: the tick model priced the scan far above its
  cycles, and the per-learned-row relayout (`Registry::finish`,
  `SlackRows::register`: 44–52 % of fir09's cycles) has no charge point.
  Without literals fir09 learns 2321 rows instead of 1857 at a higher bound
  (49075.1 against 49046.0), on 22 % fewer ticks and 1.47× the cycles, the
  relayout's share growing with the square of the rows. PERF_FINDINGS item 10
  now carries this.

Acceptance: lint and tests on both backends; debug soak `--flags=--slack-literals`
600 s, dyadic seed 55 (183 483 runs), rational seed 56 (238 561), clean;
regression suites 25/25 on both backends. No proof sweep: the propagation and
its explanations are unchanged.

**Retained.** Item 11 is removed from PERF_FINDINGS.

## Slack forms need no relayout (2026-11-21) — retained

PERF_FINDINGS item 10: every slack form added (one family instance per learned
row) laid every instance of every family out again and rebuilt the whole watch
index (`Registry::finish`, `SlackRows::register`, a `memset`), 44–52 % of
PB07-fir09's cycles, with no charge point.

**What was built.** The slack-form family keeps its own variable → watched-entry
lists and is notified of every fixing (`notified_of_every_fixing`, as the nested
family is), so it registers nothing in the shared index; its own forcings wake
its instances through the same lists. A family may now ask for spare PropIds at
layout (`spare_props`, allowed only to such families); the slack-form family
asks for an eighth of its instances, at least 64, as the rows already had. A new
form takes a spare slot, and the layout is redone only when the spares run out:
20 layouts on fir09 at 10^9 ticks, against one per form before.
The relayout has charge points now: `propagator_layout` (1 per variable and
family PropId) and `propagator_watches` (2 per registered watch; no family
registers any at present, so it reads 0). Propagation is unchanged.

**Measured.**
- Local, user cycles on CPU 2, same bounds and trajectory as beb1b2bb:

  | instance | `--slack-literals` | without |
  |---|---|---|
  | fir09 | 19.3·10^9 → 8.9·10^9 | 41.6·10^9 → 15.7·10^9 |
  | PB06-cc | 263·10^6 → 201·10^6 | 160·10^6 → 138·10^6 |

  fir09's ticks rise by 0.03 % (1 077 327 170 → 1 077 607 218), the new charges.
- Corpus grid (923 PB25 and MaxSAT 2024 instances, 3·10^10 ticks,
  `epyc-9754`, against beb1b2bb; run `layout-20261121-230339-beb1b2bb-dirty`,
  `experiments/2026-11-21-layout`):

  | | `--slack-literals` | without |
  |---|---|---|
  | bound up / down / equal | 22 / 6 / 895 (z = 3.02) | 8 / 6 / 909 (z = 0.53) |
  | ticks, geometric mean | ×1.006 | ×1.006 |
  | wall, geometric mean (> 0.05 s) / total | ×0.943 / ×0.891 | ×0.958 / ×0.909 |
  | stop reasons | unchanged | unchanged |

  The largest gains: KE_680_004 and mul_8_13 ×0.46–0.47, fir09 ×0.49–0.52,
  n3div36 ×0.36 (without literals). The bounds move only through ticks: the
  added layout ticks change which steps retraction prefers to a replay. With
  the two new constants at 0, the three moved regression rows (ba-rdc4-fibo
  dyadic; n3div36 and problem.lp `--upper-bound 148000` rational) reproduce
  their old bounds; all three moved up and are VeriPB-verified and re-pinned.
- Calibration (`vac-calibrate`, 13 instances, 10^9 ticks, `epyc-9754`; run
  `layout-calibrate-20261121-232055-beb1b2bb-dirty`): ns/tick per instance
  3.19–8.45 with literals, 2.80–7.41 without (2.65× both; 2.42× and 2.44×
  before), inside the 3× band, so no constant is re-priced.
  `propagator_layout` runs at 0.06–2.9 ns/tick, 0.1–0.7× each instance's
  average, and at most 2 ms a solve; 1 is the smallest integer price.
  `SLACK_ROWS_BASE_ALPHA` (2) fits 1.7–8 ns per term where the split is
  identified, about 0.5–1.2 ticks; `slack_rows_base_patch` fits 7–60 ns per
  item, but 120–260 ns on KE_680_004 and KE_610_007 (about 0.3 % of their
  time). Left as they are.
  The first submission of this job lost every run to a vac-calibrate segfault
  about 1 s in, on a node where runsolver reported `running on 0 cores` and
  `sched_setaffinity failed`; the resubmission ran on the same node, with the
  same report, and succeeded. Cause not found.

Acceptance: lint and tests on both backends; debug soak `--flags=--slack-literals`
600 s, dyadic seed 65 (176 518 runs), rational seed 66 (183 616), clean;
regression 25/25 on both backends after the re-pin; `oracle_smoke.sh` 8/8.

**Retained.** The relayout part of PERF_FINDINGS item 10 is removed; the
known-row hashing remains.

## Review of the integer-variables branch before the merge (2026-11-22) — fixes retained

A Codex review of `main...integer-variables` raised eight findings and two
suspicions. Each was checked against the code; all were real, and each was
fixed.

- **A caller's row over a column a solve added** (findings 1 and 4). A slack
  literal's column belongs to the solver: its defining rows are proof-introduced
  (`red`) and are retired when their source row changes, so a caller row that
  mentions it, or an incumbent that sets it, could refer to a variable with no
  meaning in the model. `add_constraint` and `modify_constraint` now reject such
  a row with `MisuseError::AddedColumn`, so the columns stay internal; an
  incumbent's value for one is still overwritten by its definition, which is now
  safe because no caller row constrains it.
- **MIP export dropped definitions** (finding 2). `--write-mip` filtered every
  learned row through `--tight-cuts-only` and wrote it under `User Cuts`, so a
  literal's defining rows could be lost or treated as optional. Definitions
  (`Solver::defined_column`) are now written under `Subject To` and never
  filtered; the other learned rows stay cuts.
- **A slack form returned early with a fixed literal** (finding 3). A form whose
  bounds are all implicit returned when no explicit bound was set, even if one
  of its literals was fixed, whose bound on the slack is not a unit consequence
  of the row over `x`. It now returns early only when no literal is fixed either.
  This changes `--slack-literals` trajectories; no regression row moved.
- **Dyadic division overflow** (finding 5). `checked_div_toward_zero` and
  `checked_div_away_from_zero` computed the quotient shift as `bits + 2` before
  clamping, which overflows for a precision near `i32::MAX`. The shift is now
  computed in `i64` and the precision capped at 61 bits (`quotient_shift`).
- **A blocked row charged an allowance evaluation** (finding 6). The allowance
  rebuild counted a blocked row as priced although `allowance_of` skips it. The
  count now excludes it. Ticks change; no regression row moved.
- **Proof-only records built without proof logging** (finding 7). The F2
  reduction and the saturation loops pushed reason references and rounding
  records whether or not the step was recorded; they are now guarded by
  `ctx.record`, so ordinary solving allocates nothing for them.
- **`columns_added` was a lifetime count** (finding 8); it is now per solve, as
  the other `SolveStats` counters are. (`learned_rows` is still a lifetime count,
  on main too.)
- **An unbounded divisor in the slack reason** (suspicion 2): `add_reason_slack`
  now checks its divisor with `bounded()` as the bound reason does.
- **`decompose_slack` kept the fixings** (suspicion 1). It dropped the learned
  rows that cite the decomposed row, but not the reduced-cost fixings and the
  certificate that may cite those rows; `modify_constraint` drops all three. Main
  has the same omission. A new sweep, `decompose_between_solves`
  (`tests/prooflog_fuzz.rs`: cuts, upper bound at the optimum, certificate, one
  row decomposed between two solves), had VeriPB reject 11 of 940 second-solve
  proofs in 3000 instances. `decompose_slack` now calls
  `invalidate_fixing_ledger` before dropping the rows; seed 7, 20 000 instances,
  6489 decompositions, 13 613 proofs checked, none rejected.

The same sweep found an older proof bug, on the first solve and on main too:
the final bound's `pol` bridges each column's effective objective coefficient
(lowered by the upper-bound ceiling) up to its real one, and then lifts each
column fixed by bound consistency from 0 to `d·obj_k`, because the reduced rows
substitute it out. A fixed column whose coefficient the ceiling had lowered was
priced twice (`obj + x_k ≥ L` instead of `obj ≥ L`), and VeriPB rejected the
conclusion. Seven variables, `--cut-mode always --upper-bound 6`, reproduce it.
The bridge now skips fixed columns.

Acceptance: lint and tests on both backends; regression 25/25 on both backends,
no row moved; `oracle_smoke.sh` 8/8; VeriPB sweeps, seed 7:
`prooflog_fuzz_sweep` 50 000 (18 378 ok, 31 622 refuted, no failure),
`slack_literals_across_solves` 5000 (404 proofs checked),
`decompose_between_solves` 20 000 as above; debug soak `--flags=--slack-literals`
600 s, dyadic seed 71 (183 433 runs), rational seed 72 (207 237), clean.

## The slack-variables plan, closed (2026-11-22)

`docs/SLACK_VARIABLES_PLAN.md` (16–21 November 2026) planned slacks as integer
variables up to a final state: slack columns in the matrix, every bound change a
trail entry with a reason, rows woken by bound events, division that never costs
propagation, and a proof over 0/1 variables only. It is deleted at the merge of
`integer-variables`; what it settled is in ALGORITHM.md §9.5–9.6 and VERIPB.md
("Slacks in binary", "Columns added during a solve"), what it left open is in
OPEN_THREADS.md ("Slack variables: what is left"), and this entry keeps the
stage record and the derivations ALGORITHM.md states only as results.

**Stages.**

- A–D, done: trail entries for slack bounds, rows reading them, learned rows
  keeping their slacks in a second form (`R`, `src/slack_rows.rs`), the
  repeated-row guard removed ("Slack variables in cutting-planes analysis").
- M, done (16 November): "Slack terms that division cannot handle, by corpus".
  One unresolved case mattered, the reason that, divided, no longer forces its
  pivot; the bound behind it was mostly virtual (65,434 of 76,532 entries on
  MaxSAT 2024, 42,003 of 42,285 on PB25), so the virtual-bound literal came
  before the reduction; keeping slack terms on learned rows raised the bound on
  131 MaxSAT instances and lowered it on 12 (PB25 89 and 36, Auction 72 and 19);
  watches per literal were the memory cost (about 400 watched variables per
  learned row with slack terms on PB25).
- V0, done (16 November): columns added during a run (`--test-columns`,
  *Tooling*), with the proof's variable names and the proof tracer growing too.
- V1, done (17 November): `--slack-literals`, the literal `[s ≥ u+1]` for a
  slack under a virtual bound, unpriced.
- V2, built (17–18 November) and removed (20 November, fab1aa2a): pricing the
  literal, a multiplier on its row (A). Once the slack forms of (A) and (B)
  propagate the literal from the virtual bound, pricing moved no bound ("Pricing
  the slack literals: ablation"). The registry kept across solves stayed.
- F1, done lazily (21 November): a form that reads the implied bound records it
  on the trail with its row as reason, and analysis reads the trail only ("One
  source per slack bound"). The eager push and the wake-ups on bound events were
  not built.
- F2, accepted (21 November, 16f37e53): the reduction below. On the
  923-instance corpus every entry left unresolved is past a limit ("Why reason
  entries stay unresolved").
- G, not done (decided 21 November): slack columns. The LP is the same either
  way, and what they would remove, the propagation of `S`, is 0.58 % of the
  ticks (`experiments/2026-11-21-g-estimate`). OPEN_THREADS.md keeps the
  decision and what would reopen it, with E (general integer variables).

The rest of this entry is the plan's design argument, kept for the derivations. It
speaks of the code of 16 November ("today"), when three places in `cuts.rs`
left a trail entry unresolved because of a slack term: `prepare_reason` (the
reason, divided, no longer forces its pivot), `resolve_entry` (the resolvent
reads a tighter slack bound than the entry pushed) and
`resolve_against_resolvent` (an explanation with slack terms no longer keeps
the conflict once prepared as a reason). "Virtual bound" is the `≤`-side
allowance `u_i = ⌈θ/p_i⌉ − 1` of ALGORITHM.md §7.1.

### Division without losing propagation (from the plan)

Over 0/1 literals, division never costs propagation: each literal is either
falsified (rounding it up is free) or not (weakening it is free). An integer
slack bounded strictly inside its range breaks this, because one coefficient
covers both its open units `1..max` and its falsified units `max+1..U`.
Weakening the whole term also throws the falsified units away. Rounding the
whole term up also rounds the open ones.

Example: `2x + y + ŝ ≥ 4` with `ŝ ∈ [0, 3]`, the trail bound `ŝ ≤ 2` and y
open. The row forces x. Weakened, it becomes `2x ≥ 0`; rounded, it becomes
`x + ŝ ≥ 2`. Neither forces x. In the unary encoding `ŝ = s₁ + s₂ + s₃`, with
s₃ falsified, weakening y, s₁ and s₂ and then dividing gives `x + s₃ ≥ 1`,
which does force x. That conclusion has a linear reading in ŝ, but not one
with the coefficients of the divided row: `x + ŝ ≥ 3` is not implied (x = 1,
y = 1, ŝ = 1). What is implied is `3x + ŝ ≥ 3`, from `s₃ ≤ ŝ/3`, and in
general a clause `C ∨ [ŝ ≥ t]` is `t·C + ŝ ≥ t`. That form is not a way
around the literal: when the literal `[ŝ ≥ t]` has a coefficient `c > 1`, the
row read at `ŝ ≤ t−1` is short of the row with the literal at 0 by
`c − ⌈c/t⌉`, and in every case the row again has a slack term bounded
strictly inside its range, so the next division on it meets the same loss.

**What the literature does.** Mexi et al., *Cut-based conflict analysis in
mixed integer programming* (INFORMS J. Computing, 2025):

- §6, Algorithm 3. In a mixed binary program, a continuous variable whose
  bound in the reason is not its global one is first eliminated from the
  reason with the reason for that bound. Continuous propagation is always
  tight, so the combination still propagates the pivot (their
  Proposition 4).
- §7, general integers. They show that from the reason and conflict
  constraints alone, a globally valid inequality violated under the trail
  bounds may not exist (their Figure 3). In practice they aggregate anyway,
  which succeeds 72% of the time. A heuristic cMIR rescues about 3% of the
  rest, and otherwise they fall back to graph-based analysis. Their bounds
  with no reason are branching decisions; ours are the virtual bounds.
- §4.2 is separate from this plan but relevant: complementing relaxable
  variables and applying MIR (cMIR) dominates RoundingSat's division.

**The reduction, for a bound with a reason.** Let `E` be the reason of the
pivot, with a term `r·ŝ` whose bound `ŝ ≤ m` is a trail entry pushed by a row
`Q` (row `i` itself, or a learned row). §6 extends to integer slacks once `Q`
is divided first:

1. Write `Q` as `rest − c·ŝ ≥ d`. Weaken its unfalsified non-divisible
   literals and divide by `c`. This is RoundingSat's reduction with `ŝ` as
   the pivot.
2. The result `Q′` has `ŝ` with coefficient 1 and implies exactly `ŝ ≤ m`,
   with zero slack at `ŝ = m`. Before division `m = ⌊σ/c⌋`, where
   `σ = rest_max − d` is the most `c·ŝ` can be under the trail. After it, the
   falsified and divisible terms give `rest′_max − d′ = ⌊σ/c⌋`. The floor is
   what made integer propagation non-tight, and the division removes it.
3. `E + r·Q′` eliminates `ŝ` and keeps `E`'s propagation of its pivot
   exactly. What remains is literals, so dividing by the pivot's coefficient
   loses nothing.

Details the implementation must cover:

- **Recursion.** If `Q` has an integer term bounded strictly inside its
  range, that term is eliminated from `Q` first, in the same way. Its bound
  is earlier on the trail, so the recursion ends. The same preparation
  applies when the pivot is itself a slack bound, which removes the first of
  the three unresolved cases.
- **Row `i` as the reason.** When row `i` pushed the bound, `Q` is the
  slack's definition, which has coefficient 1 on `ŝ`, and the step is the
  substitution of the slack.
- **The pivot in `Q′`.** If the pivot occurs in `Q′` with the opposite sign,
  part of its coefficient cancels. The combination then still forces the
  pivot, or, when the pivot cancels entirely, is violated by the trail before
  the pivot and takes the resolvent's place.
- **Limits.** The recursion has a cap on depth and on the length of the
  combined reason. Past the cap or on overflow the entry is left unresolved as
  today. A virtual bound the recursion reaches takes its literal.
- **Proof.** `Q′` is a divided row added to another row before a second
  division. A derivation step today divides once and adds its extra rows
  undivided, so the prepared reason is a short derivation of its own.

On the example, take `Q: 3w + v − 2ŝ ≥ −5` with w and v false, which pushes
`ŝ ≤ 2`. Dividing `Q` by 2 gives `2w + v − ŝ ≥ −2`. Then
`E + Q′ = 2x + y + 2w + v ≥ 2`, which forces x, and dividing by 2 gives
`x + w + v ≥ 1`, which still forces x.

This puts nothing new on the trail or in the matrix, and introduces no
literals.

**A virtual bound.** When `m` is the virtual bound `u`, there is no reason to
resolve with, and the literal `ℓ = [ŝ ≥ u+1]` cannot be avoided. Replacing
`ŝ` by its upper estimate `u + (U−u)·ℓ` turns the term into a constant and a
falsified literal, which the division rounds up for free. The learned row
then contains `ℓ`.

This is the main case, not the rare one: on PB25 and MaxSAT 2024 the bound
is virtual in 99 % and 85 % of the entries left unresolved (NOTEBOOK.md,
"Slack terms that division cannot handle, by corpus").

`ℓ` is a 0/1 column of the model, created when an analysis first divides on
that slack at that bound, with two rows that define it:

`ŝ ≤ u + (U−u)·ℓ`  and  `ŝ ≥ (u+1)·ℓ`,

and an ordering row to each neighbouring literal of the same slack.

- With `ŝ` written as `a·x − b`, both are rows over `x` and `ℓ`. They need no
  slack column and no special propagator, so this part does not wait for the
  slack columns.
- Inside the θ level `ℓ` is virtually fixed to 0 by the ordinary rule, on its
  reduced cost ("Pricing the literal" below), and analysis treats it as a
  seed.
- Thresholds come only from virtual bounds, and only where an analysis
  divides on the slack. `u` depends on θ and on the slack's reduced cost,
  which a step can change, so nothing bounds the literals of a slack by the
  number of θ levels; the count is a measurement. Distinct (slack, bound)
  pairs on today's trajectory: at most 249 on an instance, median 15 where
  any is needed, and 2 on the instance with the most unresolved entries.
- In the proof, `ℓ` is an extension variable and the two rows are introduced
  by `red` at first use. An ordering row `ℓ_t′ ≤ ℓ_t` (`t′ > t`) is not found
  by unit propagation from the two rows it follows from, which are opposite
  inequalities over the same `a·x`: it is derived as the sum of
  `ŝ ≥ t′·ℓ_t′` and `ŝ ≤ (t−1) + (U−t+1)·ℓ_t`, in which `ŝ` cancels, divided
  by `t′` and saturated.
- A learned row containing `ℓ` need not be violated in the LP under the
  virtual bound. It acts through propagation in the pass that follows, as a
  learned row that read a virtual bound does today.

**Pricing the literal.** *Removed (2026-11-20).* Since the linearization
the literal's form (A) forces `ℓ = 0` from the virtual bound, and the
ablation found that pricing moved no bound (`NOTEBOOK.md`, "Pricing the slack
literals: ablation"). The literal's multiplier is now only what steps put on
its row (A), and the allowance is the row's own. The paragraph is kept for
the derivations it records. Write `ℓ_t = [ŝ ≥ t]`, with its rows
(A) `ŝ ≥ t·ℓ_t` and (B) `ŝ ≤ (t−1) + (U−t+1)·ℓ_t`. The coefficient `t` in (A)
stands for the `t` units below the threshold, so no unary decomposition of
the slack is needed: a slack of any range costs two rows per literal it
actually gets.

A multiplier `λ` on (A) lowers `rc(ŝ)` by `λ` and gives `ℓ_t` the reduced cost
`t·λ`. Its right-hand side is 0, so the bound does not change. With slack
columns this is setting the multiplier of (A); today, where the reduced cost
of the slack is its row's multiplier and (A) is written over `x`, the same
step takes `λ` off row `i`.

Once literals hold cost, the virtual bound counts it. `ŝ ≥ t` forces
`ℓ_t = 1` through (B), so the value `v` costs
`v·rc(ŝ) + Σ_{t ≤ v} rc0(ℓ_t)`, where `rc0(ℓ_t)` is the cost of `ℓ_t = 1`,
and the virtual bound is the largest `v` whose cost is below θ. With no
literal priced this is `⌈θ/rc(ŝ)⌉ − 1`.

Which literal is priced is decided from the slack's whole cost
`c = rc(ŝ) + Σ_t min(λ_t, rc0(ℓ_t)/t)`, its reduced cost with every
multiplier that can be moved back counted in, and `u = ⌈θ/c⌉ − 1`. One
literal carries the cost:

- The lowest existing literal with `t ≥ u+1` gets `λ = θ/t`, the least that
  fixes it, and the rest stays on the slack. When `t = u+1` that is nearly all
  of `rc(ŝ)`, and `ŝ ≤ u` then follows from (B) by propagation, with `ℓ_t = 0`
  as its reason.
- A higher literal is 0 through the ordering row `ℓ_t′ ≤ ℓ_t` between
  neighbouring thresholds of the slack, as a propagation. The ordering rows
  carry no multiplier.
- A lower literal keeps reduced cost 0 and stays unfixed: reaching it costs
  less than θ. A learned row that needs it at 0 is not in conflict at this
  level, which is right, since it was derived under a tighter bound.
- When no literal sits at `u+1`, pricing the lowest above it loosens the
  slack's bound to `min(t−1, ⌈θ/(c − θ/t)⌉ − 1)`. The loss is a unit when `t`
  is `u+2` or far above, and more in between: with θ = 1 and `c = 0.3`,
  `u = 3`, and `t = 6` leaves the bound at 5. With slack columns no multiplier
  is needed there: (A) reads `ŝ ≤ u` and propagates `ℓ_t = 0`. Before them,
  the alternative is to leave the cost on the slack and treat such an `ℓ_t`
  as virtually false because `t·c ≥ θ` (left open; moot once pricing went).
- Where the slack has no literal at or above its bound, nothing changes: the
  virtual bound is a seed, as today.

The multipliers are set when the level's virtual bounds are, and reset when
the bound moves; both leave the bound unchanged. This is an argument on
paper, to be checked on instances in stage V. What it needs in detail:

- **At creation.** A literal created during an analysis has reduced cost 0,
  so the multiplier is moved when it is created, not at the next level:
  otherwise the learned row that contains it neither conflicts nor
  propagates for the rest of the level.
- **Representable steps.** `θ/t` is not dyadic unless `t` is a power of two,
  and rounding it down leaves `rc(ℓ_t) < θ`. The move is
  `λ = min(p_i, θ/t rounded up)`; `λ = p_i` still fixes `ℓ_t`, since
  `t ≥ u+1 = ⌈θ/p_i⌉` gives `t·p_i ≥ θ`.
- **The slack's bound before slack columns.** Moving `λ` off row `i` loosens
  the allowance computed from its multiplier. Row `i`'s `≤` side needs no
  correction: with `ℓ_t` at 0, (B) written over `x` is `a_i·x ≤ b_i + t − 1`,
  an ordinary row that propagates the same literals. The slack forms of other
  rows do need one, since until stage G nothing propagates a slack bound from
  (B): they read the virtual bound as defined above, which counts
  `rc0(ℓ_t)`, and `t−1` for the lowest `ℓ_t` that propagation made false. The
  value is kept per slack and updated when a literal of the slack is fixed or
  repriced, not recomputed at each read.
- **Analysis of that bound.** A bound `t−1` read from a false `ℓ_t` has the
  reason (B) with `ℓ_t`, in both analyses, and cutting-planes analysis
  replaces the reason's slack term through (B) as for a virtual bound. Where
  `ℓ_t` is virtually false, LP analysis must not take the step through (B)
  alone: its cap is `rc0(ℓ_t)/(U−t+1)`, against `p_i` for the step on row `i`
  it stands in for, shorter whenever `t < (U+1)/2`. The step lowers the
  multiplier of (A) as well, which changes the reduced costs of `x` as
  lowering row `i`'s does and lowers `rc(ℓ_t)` by `t` per unit, with
  capacity `E = min(λ_A, rc0(ℓ_t)/t)`. A step moves along one direction, so
  the two cannot be taken in turn: a candidate direction's weight `w` on row
  `i` is shared, `w·E/(E+p_i)` on (A) and the rest on row `i`, which keeps
  the cap `(E+p_i)/w` of the step before the move. The share is applied to
  each candidate as it is scored, after resolution, which cancels weights
  against the rows that carry them and would be redirected by a share
  applied as weights are added. A defining row blocked after a step through
  it failed to round takes no share. Without the step through (B), the
  slack's bound counts only `t·E` of `rc0(ℓ_t)`, the part (A) gives back:
  where other rows over `ℓ_t` have lowered its reduced cost, or (A)'s
  multiplier has gone, a bound read from the rest would have no step.
- **The reset.** The priced literal is the lowest with `t ≥ u+1`, for `u`
  computed from the whole cost `c` above, so the test does not read the
  multiplier the move itself reduced. Two events change it. A step that
  lowers `c` raises `u`: a literal with `t ≤ u` has its multiplier moved
  back. Lowering θ lowers `u`: a lower literal may become the one to price,
  and the one priced before holds more than `θ/t` and gives the excess back.
  (If θ is raised, as at the start of a later solve, `u` rises as after a
  step.) Steps on learned rows that contain `ℓ_t` change `rc(ℓ_t)`, and a
  step with (A) as a reason changes its multiplier, so a reset moves back
  `min(λ_A, rc0(ℓ_t)/t)`, not all of `λ`, and may leave the multiplier of (A)
  positive. That is sound and costs the slack that much of its bound.
- **Ordinary rows.** (A), (B) and the ordering rows are rows of the model like
  any other: knapsack fixing, F∅IC and reduced-cost fixing see them as they
  see a learned row, and so does LP analysis apart from the step above.

**The literal in the model.** It is added during the run that needs it,
without interrupting it: the solver's per-column state (reduced costs, trail,
column index, the caches of the VAC loop, the propagators, the names in the
proof log) grows during a run as its per-row state does when a row is
learned. It grows in two steps. The analysis that creates `ℓ` adds the
column to the model state at once (matrix, reduced costs, direction and
analysis buffers, propagators), with the rows over it. The loop's own
per-column state (the trail, the closure, the reduced-cost-fixing scan, the
root cache) takes it in where that pass ends, which is right after: a learned
row over `ℓ` acts through propagation in the next pass (above), so the
analysis that adds a column always ends its pass. Until then nothing but the
creating analysis reads `ℓ`, and it reads `ℓ`'s value (0 inside the level,
as a seed) from its own record of the literals it created, not from the
trail. Growing the trail in the middle of a pass is not needed for that and
would have to break the pass's borrow of it. The cost: a learned row
violated in the pass that learned it is analysed at once today, and takes one
more propagation pass when its analysis added a column. A row over `ℓ` is
rarely violated then, since `ℓ` is unassigned on that pass's trail and the
row must fail at both its values. To the user a literal and its rows are no
different from a learned row: the literal takes the next `VarId`, so a later
`add_variable` gets the one after, and its rows are learned rows. A proof
tracer is told of the column (`ProofTracer::variable_added`, and its
counterpart over the C++ bridge) before the first row that mentions it, and
the defining rows reach it as learned rows whose derivation is a `red` step
introducing that variable. They stay across solves. When a
model row changes and the learned rows are dropped, a literal's defining and
ordering rows are kept, with their multipliers moved back to row `i`: they
define the literal and follow from no other row. The exceptions are a change
to row `i` itself (`modify_constraint`, `decompose_slack`), where the rows over
the old `a_i·x − b_i` no longer describe the slack, and a row `i` that goes
with the learned rows, a learned row or a defining row of a literal retired in
turn, whose (A) `a_i·x − t·ℓ ≥ b_i` would still impose the dropped
`a_i·x ≥ b_i` at either value of `ℓ`. The literal is then retired. Its
rows are dropped with the learned rows, all of which go, its column stays as
an unused 0/1 column with objective 0, and its `VarId` is not reused. Removing
literals no row needs is a possible later garbage collection.

Constraint programming solvers usually keep such a literal implicit, as a
view of the variable's bounds, to keep the number of variables down. The
count above says that is not needed here; it stays the alternative if a
corpus shows otherwise.


## The watched-propagation plan, closed (2026-11-22)

`docs/WATCHED_PROPAGATION_PLAN.md` (10–14 November 2026) planned watched
propagation of rows after the measurements of "Row loads and forcing scans by
row kind". It is deleted; what it built is in ALGORITHM.md §7.1 ("Clauses"),
the measurements are in "Watched clauses" and the entries after it, and what
it left open is in PERF_FINDINGS.md §8 (the layout of the running sums, the
largest unfixed coefficient, watched PB rows, all parked) and OPEN_THREADS.md
("Watched clauses": the knapsack level on owned clauses). This entry keeps the
stage record, the reading of the literature and the design argument.

**Stages.**

- A, done (11 November): what reads a clause besides its `≥` side ("Watched
  clauses", stage A). Decided option 2 below.
- B and C, built together (11 November), the default since 14 November: the
  clause family with both sides. Stage B alone (`≥` side only) left the bound
  well below the default (dalc 828.7 M against 933.5 M), so C was built with it.
- D, not built: the running sums in the layout of SAT 2024 (below). Parked in
  PERF_FINDINGS.md §8: counted rows are under 9% of cycles on nine of eleven
  long runs.
- E, not built: the largest unfixed coefficient as the forcing bound. Parked in
  PERF_FINDINGS.md §8: on autocorr an exact gate still passes 96% of the
  visits that can open a side ("The single column walk reviewed").

The plan's three open questions: the knapsack requirement `residual − lhs_min`
is not read for owned clauses at all (the knapsack level does not see them;
OPEN_THREADS.md); the enqueue scan at the start of a pass became the start check
of the `≤` index; exactly-one rows on weighted CSP input stay with running sums
(under 2% of time).

### The literature (from the plan)

Notation: a row `Σ a_i l_i ≥ b` over literals, coefficients positive and sorted
in descending order; `slack = Σ_{l_i not false} a_i − b`. The row is violated
when `slack < 0` and forces `l_i` when `slack < a_i`.

- **Devriendt, CP 2020** (*Watched Propagation of 0-1 Integer Linear
  Constraints*; not read, as the papers below describe it). Keep a set `W` of
  non-false literals with `Σ_W a_i ≥ b + a_1`; while it holds the row neither
  fails nor forces. Only a watched literal made false triggers work: extend `W`,
  else check for violation, else scan for forced literals. `a_1` is the fixed
  largest coefficient: no maintenance, at the price of scans that force nothing.
  Scans restart where they stopped unless a backjump occurred; a failed search
  for watches is skipped until a backjump. Clauses and cardinality rows are
  handled apart, with `b + 1` watches.
- **Nieuwenhuis, Oliveras, Rodríguez-Carbonell, Zhao, SAT 2024**
  (*Speeding up Pseudo-Boolean Propagation*, LIPIcs.SAT.2024.22; the journal
  version, Artificial Intelligence, December 2025, not read). Variants replay
  one run's log of decisions, learned rows and restarts, so a few percent in
  propagation is measurable. For running sums, the occurrence entry holds the
  row's kind, the literal's index and its coefficient, and one contiguous array
  holds `slack − a_1` per row: the row is loaded on 6.3% of visits (median
  1.3%), and backtracking touches only the array. Watches gain less from the
  same layout. Circular search for a replacement watch helps. RoundingSat's
  hybrid takes the shortest sorted prefix whose watch slack reaches `a_1` and
  keeps running sums when the share outside it is below a threshold (0.9 on the
  improved code); after the improvements watches and running sums are
  comparable, and the hybrid beats the better of the two per instance.
- **Müßig and Johannsen, Pragmatics of SAT 2025** (*Improving Watched
  Pseudo-Boolean Propagation with Significant Literals*, CEUR-WS vol. 4008).
  `a_1` is replaced by the largest coefficient among literals that are
  unassigned or not significant (a pointer into the sorted row, reset on a
  backjump). Small gains on the 2024 competition (280 → 282, 213 → 214), larger
  on knapsack (314 → 319); best on input rows only, since learned rows have
  evenly spread coefficients. The skip-until-backjump optimization is unsound
  with a moving bound. The hybrid mode and the LP integration lost instances.
- **Müßig and Johannsen, arXiv 2511.21417** (*New Hybrid Heuristics for
  Pseudo-Boolean Propagation*). RoundingSat's hybrid rule (running sums when
  the watch set would hold at least 30% of the row) replaced by `a_1 > c` or
  `a_1 > c + a_2`; on the 206 PB25 instances with a coefficient of at least 100,
  `c = 500` and `1000` are clearly faster (solved 96–97 against 96; pure
  watches 91, pure running sums 92). With all coefficients under 100 the rules
  never fire.

### What carried over, and why

Three differences from a search solver decided it. The trail is rolled back at
the end of every pass, so a watched row saves the undo, which was half of the
row loads. Clauses hold 2.4–3.5 literals after the root fixings, so a watch is
hit on most falsifications: the saving is the undo, the literals made true and
the visits that force nothing. And the running sums have readers besides the
forcing test:

| reader | what it needs | where |
|---|---|---|
| `≤` side | the number of true literals against `1 + u_i` | `propagation.rs`, `SCAN_LE` |
| `≥` side with a raised `lb_i` | "at least `1 + lb_i`": `lb_i + 2` watches | `side_bounds` |
| implied bounds of `s_i` | `lhs_max − residual`, `lhs_min − residual` in O(1) | `slack_rows.rs`, `cuts.rs` |
| knapsack witness | `residual − lhs_min` | `knapsack_witness_holds` |

Three ways to serve them were considered: (1) watch only the clauses with no
finite allowance and no slack term in a learned row, (2) watch every clause's
`≥` side and count true literals where an allowance is finite, (3) a watched
cardinality row with a movable degree. Stage A found finite allowances on
0.2–11.9% of `≥` visits and slack bounds on ≈0%, so (2) was built. (1) cannot
work anyway: ownership is static per solve (an owned row is emptied in the
working matrix) while the allowance moves with every step. Slack forms over a
clause read its running sums, so the family releases such a clause to the
linear rows; rows with slack terms keep running sums, since a slack bounded
strictly inside its range is neither false nor free. General watched rows
(Devriendt) were not planned: the papers put them level with running sums once
both are done carefully, and every reader above would need an answer from them.
