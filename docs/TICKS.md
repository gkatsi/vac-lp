# TICKS.md — the tick cost model and its calibration

The authoritative reference for `src/ticks.rs`, `charge_span!`, `trace_scope!`,
and `tools/calibrate`. Read it before adding a charge point, changing a cost
constant, or quoting a tick measurement.

`NOTEBOOK.md` holds the chronological evidence; this document holds the rules
those investigations produced. Sections below cite the notebook entry that
established each one.

## What ticks are for

Ticks are a **deterministic proxy for CPU time**. The load-bearing guarantee is
that the same binary, run twice with the same tick budget, stops at exactly the
same bound — something a CPU-time budget could never promise. Constants are
fitted so that **one tick ≈ one nanosecond** on `problem.lp`.

Two consequences bound every use of them:

- Ticks are proportional to work *within* a run. They are **not** a
  cross-instance wall-clock predictor. The same binary averages ~1 ns/tick on
  `problem.lp` and ~3.7 on `af-synthesis`, whose propagation is memory-bound;
  a per-nnz charge cannot express cache behaviour. **Do not chase this by
  re-fitting per instance** — fitting one instance only inverts the spread.
- If a change alters the work performed, the tick count is *expected* to change
  to match. Never re-insert work the new code does not do in order to preserve a
  prior total; re-pin the fixtures instead. See `CLAUDE.md`, "Determinism".

### Ticks with the HiGHS oracle are a guess

`--oracle-directions` with the `highs` backend hands LPs to HiGHS, whose work
we cannot meter. The run stays deterministic: HiGHS's simplex is deterministic
with one thread, and the oracle charges, per LP, `ORACLE_SETUP_ALPHA` per
matrix entry plus one tick per `ORACLE_SIMPLEX_ITEMS_PER_TICK` simplex
iterations × matrix entries, from the iteration count HiGHS reports. These
prices are fitted to HiGHS's wall time per call (`--oracle-call-log`) on 171
cluster instances, summed per instance and converted to ticks at each
instance's own ns/tick without the oracle (per-instance error 2.8×, geometric;
`NOTEBOOK.md`, "A cost model for HiGHS from its calls"), and HiGHS
dominates such runs. **With the oracle on,
ticks are not a realistic proxy for CPU time**: compare such runs by wall time,
and do not use them to calibrate anything else. The prices also set the
oracle's own budget (`--oracle-budget`), which turns them into iteration
limits.

**The least-squares backend is not a guess** (`--oracle-backend
least-squares`, ALGORITHM.md §6.6). It is our own code and is charged like
the rest of the solver, in three regions under `oracle_lsq`: setup, passes and
finish, each with its own constant and an `items =` count. So is the work
both backends share: the restriction and each certificate's rounding, exact
rebuild and margin test. They were
calibrated with `vac-calibrate` on traces where the oracle takes most of the
time (NOTEBOOK.md, "Calibrating the least-squares oracle's ticks"), so ticks
stay a proxy for time with it on. On a CPU where its dense floating-point
passes run faster than the rest of the solver, they are not: one cluster
CPU type ran such runs at 1.3–1.5 ns/tick against 3.3–3.7 for the rest.
Compare oracle runs by wall time there.

## The two instruments

| macro | records | what `vac-calibrate` does with it |
|---|---|---|
| `charge_span!(ticks, amount, "name", items = n)` | a **charge**: a Perfetto instant carrying the amount and the item count | fits ns/call and ns/item per charge point |
| `trace_scope!("name")` | a **region**: a duration slice closed by the guard's `Drop` | subtracts nested slices to get self time, attributes charges to the innermost enclosing region, fits duration against ticks charged inside |

A region whose self time charges no ticks is reported as a **gap**. A new solver
phase should get a `trace_scope!` even before it gets a charge point.

Tracing is always compiled in. With no trace installed a region costs two
relaxed atomic loads and a charge costs one TLS read plus a `RefCell` borrow,
~3–5 ns; measured end-to-end as within noise (*Tick coverage measurement*).

### Running it

`vac-calibrate` streams each trace and keeps only running sums, so its own
memory does not grow with the trace (4 MB over 5 GB of traces). What does grow
is the trace: about 90 bytes per event on disk, and ~56 bytes per event inside
the solver until it exits — 1.36 GB RSS for `problem.lp` at 1.9 G ticks,
against 150 MB untraced. So:

- Pass `--trace-dir` on a disk. The default is the system temporary directory,
  which on a tmpfs puts the whole trace in RAM.
- Keep a memory cap on the solves (`systemd-run --user --scope -p MemoryMax=10G
  -p MemorySwapMax=0`) and run nothing else alongside: rates are wall-clock.
- `--keep-traces` keeps each trace as `<instance>.pftrace`; a `.pftrace` given
  as an input is analysed without running anything, so a set of traces can be
  re-read, subset or analysed singly after one measured run.

## Adding a charge point

1. Pick cost constants in `ticks.rs` (`ALPHA` = per-item, `BETA` = fixed
   overhead). They are fitted so one tick ≈ one nanosecond on `problem.lp`; a
   new charge point should land there too. **One constant must price one kind of
   work** — if the same `ALPHA` would cover two call sites with different
   per-item costs, split it.
2. Charge via `charge_span!(ticks, n * ALPHA + BETA, "name", items = n)`. Prefer
   it to a bare `ticks.charge`: it charges identically and also records the
   amount in the trace, which is what `vac-calibrate` regresses. **Always pass
   `items =` unless the charge is a flat per-call cost** — without it the only
   way to recover `n` is `amount / ALPHA`, which decodes the data using the
   constant being fitted, and which breaks entirely once a region mixes charge
   points.
3. Update `ticks_tests.rs` to assert the new constants are non-zero.

Charges are indexed by **row** (`n` = non-zeros in a constraint) or by **column**
(`n` = `var_index.degree(j)`, the rows containing a variable). Fixing a variable
is column-shaped; leaving that unpriced put one instance's root closure 25× off.
A site that walks a column twice charges `2 · degree · α`: price a single pass,
so one constant keeps meaning one kind of work.

**A new propagator family** (ALGORITHM.md §7.4) charges inside its own regions:
one `trace_scope!` per phase of its algorithm (for tables: `table_propagate`,
the support sweeps and searches, the explanations, replay, DAC, the base
rebuild and patch), each with its own constant and an `items =` count of the
work that phase does. What the engine does for a family is not charged per
family. Enqueue, dequeue and the queue's clear are O(1). Delivering a fixing to
the watches on a variable costs a load per watch and is not charged: a family
whose `notify` does real work charges it there. A fixing made through the
shared path (`Io::push`) pays the two column walks every fixing pays
(`FIX_COLUMN_ALPHA`). A family that bypasses that path for its own variables, as
the table does for tuple indicators, which have no column, must not also pay
for it.

## Rules

### Charge for work actually performed

A charge placed before the test that can skip the work prices work not done.
`score_candidate` charged `CA_SCORE_ALPHA * scanned + CA_SCORE_SORT_ALPHA *
b log b` up front and only then tested the effective RHS; a rejected candidate
paid for a breakpoint build and sort that never ran. The gate now charges
separately (*The `score_candidate` over-charge*).

**The deliberate exceptions are cheap per-item charges on bounded loops that
normally run to completion.**
`CA_TRAIL_SCAN_ALPHA` is charged once up front for the whole trail walk even
though the loop can `return Abort` partway, because a per-entry charge would sit
on the hottest path in conflict analysis. The distinction is between
approximating a bounded loop that usually runs to completion, and billing for a
distinct expensive phase that is frequently skipped. When in doubt, give the
skippable phase its own charge point and its own scope.

`WARM_START_SIGN_ALPHA` is charged the same way for the same reason. The
counter-example was the warm-start knapsack loop (removed 2026-12-18): it
charged **per row**, because it returned on the first row the relaxation would
not price and on `problem.lp` reached 14 rows of 7033 — an up-front `nnz` charge
would have billed 500× the work performed (*Item 7: the three re-fits*).

**A charge that fits well can still be the wrong answer.** Pricing
`PropQueue::clear` per pending occurrence fit both instances at α = 1 and made it
plain the walk should not exist: retiring a generation resets the same state in
O(1). The constant was deleted with the walk. **A region that is now genuinely
O(1) carries no charge point but keeps its `trace_scope!`** — the clear's
amortised cost is 5/255 of a byte per constraint, below anything a constant could
express, and the scope is what would show a future change making it O(n) again.
This is the second deliberate exception to charging for work performed, after
`WARM_START_SIGN_ALPHA`'s integer floor.

### One constant, one kind of work

`REPLAY_ALPHA` priced both the replay batch (which re-runs propagators) and the
replay collection loop (which copies trail entries into a vec). Backing the blend
out put them at 29.3 and 4.0 ns/tick — a 7× spread under one constant
(*Tick re-fit*). `vac-calibrate` flags regions that mix charge points: their
aggregate rate fits no single constant, so read the per-charge-point split.

Splitting those two settled how wrong a blend can be. `ca_score_candidate`
reported `scanned` while its formula also carried the sort's `b log b`; under one
name it fitted 24.5 ns per scanned entry, and under two it fitted **13.8 ns for
the walk and 0.71 ns for the sort unit** — the blend was not between them, it was
outside them, because the pooled fit had to explain the sort's ticks using the
walk's item count.

**A charge point can borrow another's name, and nothing will say so.**
`compute_step_size` priced the EPT breakpoint sort with `KNAPSACK_SORT_ALPHA`
and emitted it as `"knapsack_sort"`. It is not the knapsack: it sorts exact
`Rational` step ratios where the knapsack sorts native keys. Every fit ever run
pooled the two, and no coverage, R², or rate check can detect it — to the tool
they are one charge point that happens to appear in several regions. It surfaced
only when the knapsack's own split gave `knapsack_sort` a different item count
and the name turned up in `ept_step_size` still carrying the old one. **Grep a
charge point's name before reusing its constant.**

**Two passes over the same quantity cannot share a constant, even in
principle.** `conflict_analysis` walked the conflicting row twice — once to mark
the reason, once to seed the direction — under `CA_MARK_ALPHA` alone. Both scale
with the same `row_len`, so the blend is not merely wrong but *unidentifiable*:
no run varies one without the other, and no fit can recover either. Scoping them
apart made them measurable and they were 12.7 and 21.7 ns per entry. The hidden
pass had left the marking constant under-priced 4× on its own account for as long
as it existed (*The rate check's first findings*).

**A blend can hide an unbilled phase entirely.** Clause minimization added its
reads to integer conflict analysis's counter, priced at `CUT_ALPHA`, and the
region read 1.86 ns/tick against a 2.2 average: priced, apparently. Charged
apart, minimization was a little over-priced and the analysis outside it ran
at up to 1475× its run's average, because saturation, two passes over the
resolvent after every resolution step, charged nothing; minimization's
plentiful ticks had been covering its time (*Ticks of integer conflict
analysis*). **When work joins an existing counter, give it its own charge
point first**, at the old constant, so the split changes no tick and shows
what each side costs.

**Two sites running identical code can want different constants.** The same call
measures 5.51 ns reached by a sequential `0..nv` scan and 14.4 ns reached through
a scattered dirty list (`VSEED_EVAL_ALPHA` against `VSEED_PATCH_ALPHA`), and
the effective-RHS fold cost 2.0 ns per entry after the resolution loop had warmed
its variables against 3.9 ns from a colder candidate list (before the second
site was removed: the value is now computed once per candidate). Locality is a kind of
work. **The tell is equal time per call at different item counts** — that is a
per-item rate that changed, not a fixed cost, and adding a `BETA` will not fit it
(*Reading a low R²*).

### Region granularity: coverage is a lower bound, never an achievement

A region is credited as charged if it charges *anything at all*, so a coarse
region hides uncharged work inside itself. Splitting conflict analysis into
`ca_score_candidate` and `ca_resolution_loop` moved 88 ms into the gap and the
measured gap rose from 14.1% to 18.7%. **Read the gap as "at least this much"**
(*Tick coverage measurement*).

### Read the rate, not only R²

`vac-calibrate` checks three independent things, and a run can pass two while
failing the third:

| verdict | asks | fails when |
|---|---|---|
| coverage / `GAP` | is this region charged **at all**? | a region charges nothing |
| R² | does the formula have the right **shape**? | it is missing a term |
| ns/tick | does it have the right **scale**? | the constant is out |

Nothing compared `ns/tick` to anything until 2026-09-08, which is how a region
priced at 429 ns/tick sat in a run reporting `Coverage OK`. Each region's rate is
now checked against the run's average (`MISPRICED`, default 3×) and, across
several traces, against itself (`DISPERSED`); `--rate-threshold` moves the bar.

**Cross-trace comparison must divide out each trace's own average.** Instances
differ in absolute ns/tick for reasons no cost model expresses — `af-synthesis`
runs several times `problem.lp`'s rate because its propagation is memory-bound —
and that offset moves every region of the run together. Comparing raw rates
reports the whole span tree of the slower instance; comparing normalized ones
leaves only regions moving *against their own run*, which is what a constant can
fix.

**A rate 20× over reads as `UNBILLED?`, not `MISPRICED`.** No plausible per-item
cost is out by that much while its formula still tracks the region's shape; the
likelier cause is charges that never reach the solve's counter. See the rule
below.

### Read R² before touching a constant

The region fit — measured duration against ticks charged inside it, across the
region's occurrences — separates the two failure modes:

- **High R², off-average ns/tick** → right formula shape, mis-scaled constant.
- **Low R²** → the formula is missing a term. No value of the constant fixes it.

`ca_resolution_loop` sat at 26.33 ns/tick with R² = 0.69 because the loop walks
*every* trail entry above the wall and charged only for those it resolved: a
missing trail-length term, not a mis-scaled `RESOLUTION_ALPHA`.

**Read R² against `workCV`, the column beside it.** R² is the fraction of
variance explained, so a charge that barely varies scores ~0 however good the
formula is. `rc_fix_columns` charges `unfixed.len()`, which a whole upper-bound
run moves by 0.13%; its R² ≈ 0 was measuring the timer, not a missing term.
Below a 1% spread `vac-calibrate` prints `const` instead of a fit — read the
rate there and leave the formula alone (*Reading a low R²*).

Prefer the region fit to the per-charge-point one. The latter pairs each instant
with the interval since the previous instant, and at millions of events a few
nanoseconds apart those intervals are mostly timer noise — which is why a
well-formed charge like `constraint_prop` scores R² ≈ 0 there.

### Two paths that zero different terms identify a split exactly

A region charging `α·scanned + β·probed` cannot be fitted from one run: the fit
sees only the blend. The upper-bound path never reaches the enqueue scan's row
probe, so it prices `α` alone (2.05 ns per constraint); subtracting that from the
path that does probe recovers `β` (~3.1 ns). The confirmation is not a better R²
but the collapse of the **cross-path disagreement** — 2.053 against 0.891 ns/tick
before, 1.006 against 1.066 after. Look for a workload that switches a term off
before assuming a two-term formula is unidentifiable (*Item 7: the three re-fits*).

### Add a term and re-fit together, never separately

Adding the trail-scan term alone made the region's fit *worse* (R² 0.69 → 0.46):
at `ALPHA = 1` the scan took 92% of the region's ticks, over-weighting cheap
skipped entries against expensive resolutions. **A formula with the right terms
in the wrong proportion can fit worse than one missing a term outright.**

### Missing shapes first, constants second

Different instances are dominated by *different uncharged terms*, so re-pricing
one term cannot close a cross-instance gap. A three-constant fit against three
instances is exactly determined and therefore unfalsifiable; held out against
unlike instances it underpredicted by 2.0×, 3.0×, and 32.6×. Add the missing
shapes, then re-fit everything together (*Cross-instance tick error*).

### A rate an order off may mean unbilled, not mispriced

`warm_start_revalidate` read 429 ns/tick because the phase it covers ended with
`let mut ticks = TickCounter::unlimited();` — a local counter, constructed,
charged, and dropped. The work was never in any budget. **A discarded counter is
invisible to every check the tool runs**: `charge_span!` emits its trace event
regardless, so coverage counts the region as charged and reports no gap. Before
re-scaling a constant to close a rate an order off the others, check that the
charges reach the solve's counter at all (*Item 7: the three re-fits*).

The same reading came out of the table propagator the other way round. Its
working `table_propagate` read 5.9 ns/tick against a 1.38 average because every
removed tuple went through the generic fixing path, a column walk and a watch
lookup for a variable with no column and one watcher, and none of that was
charged. Pushing removed tuples straight onto the trail brought it to 1.6
against 1.17 without touching a constant (*One table algorithm at the root and
above it*). **Before re-pricing, ask whether the work should exist.**

### A merged rate belongs to whichever instance holds the region's mass

The rate a multi-instance run reports for a region is one number over every
trace's self time, so the largest instance sets it. `enqueue_scan` and
`bc_closure_rebuild` both read `MISPRICED` on a two-instance run and both were
*correct* on `problem.lp`, the instance the constants are fitted to —
`af-synthesis` holds 432,096 of the 439,129 constraints between them and so holds
the regions' rates. **Read the per-trace column before touching the constant**;
`vac-calibrate` now prints it on every finding, and says so when fewer traces
timed the region than the run has. Dispersion is tested before the level for the
same reason: when the traces disagree, "mispriced" is the wrong word for it.

### Some regions cannot be priced by a constant at all

When two instances disagree about a region, first look for a term one of them
switches off (*Two paths that zero different terms*). If none exists, solve the
measurements for the constants directly — a *negative* fitted cost proves no
constant pair fits. `enqueue_scan`'s per-probe cost comes out at −5.15 ns across
`problem.lp` and `af-synthesis`: the shape is identical and the cost is not,
because one probes a 25 k-variable `is_fixed` array that stays resident and the
other a 158 k one that does not. Working-set residency is not expressible in a
compile-time constant. **Record such a region and leave it alone** — re-scaling it
to flatter the merged number breaks the instance the constant was fitted on.

### The budget only has to be a good proxy — stop when it is

The model exists so a budget authorizes a reproducible amount of work. That
promise is worth exactly the agreement of **ns/tick across instances**, which
`vac-calibrate` prints per instance with the spread, and warns on past
`--rate-threshold`. Individual constants can be several times off at no cost so
long as the errors do not pull instances apart — measured 2026-09-08, the spread
is **3.0×** over MaxSAT clauses, set covering, set partitioning and a random
graph, which is serviceable. **Do not re-price constants while that holds.**
Re-fitting installs new scale errors as readily as it removes them: two runs of
the identical binary put `ca_score_scan` at 13.8 and 17.4 ns/entry, and `nw04`
puts the same constant at 0.99. Chase the shapes, which are structural and
stable; leave the values until an instance falls outside the band.

### More instances do not fix a collinearity inside a region

A region's charge points can be inseparable because of what the *region* does,
not what the workload does. One entry into `propagation` drains some number of
constraints off the queue, and that single quantity drives `constraint_prop`,
`constraint_prop_forcing`, `fix_column_update` and all four knapsack points in
proportion — on every instance, because it is a property of the code. Adding
`nw04`, `scpn2` and `graph40-80-1rand` to the corpus left the region withheld
exactly as before. **Ask whether one occurrence can vary the counts against each
other before reaching for more instances**; if it cannot, only splitting the
region will do it, and that costs run time on the hot path.

### Pool short occurrences by count, never by time

A region whose occurrences average under 10 µs is not fitted: at that length
the timer's granularity and read cost are a visible part of each sample. The
table propagator's regions run for a few hundred nanoseconds apiece and were
never fitted for that reason. `--pool n` sums every `n` consecutive occurrences
of a region into one sample (self time, ticks, and each charge point's items),
which makes the samples long enough to time, and the counts still vary against
each other from one sample to the next.

Close a pool on a count, never on a duration. A pool that closes when its time
reaches a threshold selects samples by the dependent variable: every sample
lasts about as long as the threshold, the time barely varies, and the
uncentred R² the tool reports comes out near 1 whatever the constants are. A
pooled fit is trusted when it agrees with itself at very different pool sizes.
The bitset constants (2026-11-10) moved by under 0.2 ns/item between `--pool`
50, 200 and 800.

Pooling does not separate points whose counts move together within each
occurrence: summing occurrences sums the collinearity too, and `replay` stays
withheld at every pool size. Give such work its own region instead. A
`trace_scope!` costs a few nanoseconds per entry, so put it where the work is
done, not around each row test. `table_masked_sweep` and `table_mask_build`
were added for this purpose. The fit also drops a charge point that reports no
items in a region, such as a flat per-call charge or work that the workload
never triggers, because it is an all-zero column and would make the system
singular.

### Fit a region's points jointly, and distrust a negative cost

`vac-calibrate` regresses a region's self time on one item count per charge
point, so a region mixing several yields a constant each rather than a blend.
That needs the counts to move *against* each other: where they do not, only a
combination is determined. The tool withholds those regions and names their
points, rather than printing an arbitrary split — `propagation`, `replay` and
`foic_pass` are all withheld, their points moving together on every occurrence.

The guard is a pivot-ratio conditioning test, and it is not airtight. When it
lets a near-collinear pair through, the tell is a **negative** per-item cost: no
count saves time by being larger. `ept_breakpoint_scan` fits at −59 ns beside a
sort term on the same `n`, because `n` and `n·log₂n` barely move apart over one
instance's range of `n`. Read no per-point figure from such a region, not merely
the negative one — the others come out of the same solve, balanced against it.

### Check the mean item count before believing a shape

`knapsack_sort` is the largest single charge point in the model: 42% of
`propagation`'s ticks, 5.4 M calls. Splitting the knapsack's passes apart showed
its mean call carries **~3 variables** — `knapsack_linear` averages 14.7 ticks at
5/item — and that the greedy scan reaches about **one** entry before breaking.
An `n·log₂n` term is nonetheless taking 82% of the knapsack's charge (94.4 of
115.6 ticks per call). Sorting three elements does not cost 94 ticks; what that
term is really pricing is the per-call cost of entering the knapsack at all,
for which the model has no flat constant. **A term whose shape is right can still
be carrying work of a different shape entirely, and only the item count says so.**
At `n ≈ 3` the flat, linear and `n log n` terms are near-collinear, so no fit
over this corpus can apportion them; identifying it needs a workload whose
knapsacks are wide.

### Diagnostics are counted, not charged

Statistics collection must not enter a user's budget. `conflict_direction_vars`/
`_rows` were three filtered scans per analysis; they became live counters
maintained inside branches the writers already take, guarded by a test that
checks them against the scan they replaced.

`CandidateStats` is the same shape: one branch and one `u64` increment per
conflict analysis, charging nothing.

## Measuring a change to the cost model

**Quote tick counts. They are deterministic.** Measured milliseconds at region
scale are not resolvable, and a single `vac-calibrate` run will mislead you: one
sample read 1.001 ns/tick before a change and 1.043 after, which looks like a
clean regression, but three runs of each measured the same region doing
identical work at 97/127/180 ms and 82/100/144 ms. A 4% shift inside a ±40%
spread is not a measurement (*The `score_candidate` over-charge*).

Before quoting any wall-clock number, **interleave the binaries** — one run of
each per round, so thermal drift and background load hit both equally — and take
a median of several rounds. Blocked A-then-B runs on a machine carrying a
persistent ~25% single-core load produced differences of up to 2× that
interleaving showed to be drift (*Memory footprint*), and single-direction
batches have disagreed with interleaved ones on a ~3% effect. Quiesce the
machine first; interleaving is what remains when you cannot.

**The regression corpus runs without a tick budget, but not without ticks.**
Run control counts in ticks: a run that has not raised the bound is abandoned,
and a restart is capped, after a number of ticks (`RunControl`,
`src/vac/runs.rs`). So a change to the constants, or code that charges less
for the same work, can move a pinned bound wherever a run ends `capped` or
`abandoned`: cheaper levels fit more iterations under the cap. Read the
`Restarts:` line before treating a moved bound as a change in reasoning;
`--no-restart` takes run control out and should leave the bound where it was.
Passing the corpus is *not* evidence that a budgeted run is unaffected.

## What a change to the constants breaks

- **Budgets buy proportionally different work.** The last re-fit made the same
  solve charge ~1.79 G ticks where it charged ~660 M — a 2.7× shift. If a
  rescale lands, do it **once, deliberately**, and re-derive the
  `probe_tick_budget` column in `instances/miplib-2017-interesting.csv`.
- **The C++ FFI driver compares tick counts** against the native run and fails
  loudly when built against different constants. Its test rebuilds it with
  `scripts/build_ffi_api_driver.sh` first; a driver run by hand
  (`--ffi-driver`, `VAC_LP_FFI_API_DRIVER`) must be rebuilt the same way.
- **Exact-tick assertions** in the test suite are computed from the constants
  rather than hardcoded, so they follow a re-fit automatically. If you add one,
  keep it that way.
