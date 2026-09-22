# Propagators as first-class objects

Status: being implemented; §11 records what has landed. Revised four times
against review and once against an independent review of the whole document;
§10 says what moved. When the work is done this document goes, and what it
records moves into ALGORITHM.md, TICKS.md and NOTEBOOK.md.
It replaces the group-propagator layer of `src/group.rs` and the scheduling
half of `src/table.rs`; `BOUND_QUALITY.md` §3 describes what a table propagator
computes, this document describes how any propagator is scheduled.

Vocabulary. A propagator f is **idempotent** when f(f(D)) = f(D) (Schulte and
Stuckey): once it has run, its own inferences give it no new work. The flag
that declares it is `IDEMPOTENT` (§5). *Crisp* propagation is propagation of
fixings on the trail, as opposed to steps on the dual. *At the root* means on
the root trail, building the root closure; *above the root* means during
virtual propagation, on the root closure plus the seeds of a pass.

## 0. The problem with the present layer

`GroupPropagators` (`src/group.rs:176`) is a `Vec<Box<dyn GroupPropagator>>` in
which every entry is asked about every event:

- `notify_fix` (`src/group.rs:232`) loops over every propagator for every fixing;
- `propagate` (`src/group.rs:284`) finds work by `position(|g| !g.is_idle())`;
- `notify_others` (`src/group.rs:293`) is `O(#propagators)` per trail entry.

That is a layer built for a handful of propagators, so the one table propagator
that exists owns *all* cost functions at once (8858 on berrichon1: 154 binary,
8704 ternary) and re-implements inside itself what the engine would otherwise
provide: a propagator queue (`group_queue`), a variable-to-propagator index
(`value_rows` + `row_group`), and per-propagator event sets (`pending:
Vec<Vec<u32>>`). One object per cost function is not affordable under a layer
that asks every object about every event.

It also does not generalize. A propagator for alldifferent, gcc, a flow, a
cumulative or an automaton would each have to repeat the same three structures.
The right split is the opposite one: the engine owns scheduling for everything,
and a propagator family owns only its own filtering algorithm and state.

Two further defects the same rework fixes:

- The three queues of the propagation loop (`src/vac.rs:3520`–3590) are already
  a priority scheme — rows, then groups, then knapsack — written as an `if`
  chain over three separate queue objects.
- Self-events are suppressed ad hoc, where at all. Linear rows skip their own
  row when enqueueing the neighbours of a forced variable
  (`if other_c != c_id`, `src/propagation.rs:519`); owned rows cannot be
  re-enqueued because they are empty in the folded matrix. The table, however,
  is notified of its own fixings: `notify_fix` → `mark_pending` puts the rows
  of a value it just removed back into its own `pending`.

## 1. Identity, and polymorphism at the family level

`PropId(u32)` names a propagator *instance*. `PropKind(u8)` names a *family*.
The engine holds

```rust
kinds: Vec<Box<dyn PropagatorKind>>   // indexed by PropKind, not by PropId
```

so the dynamic dispatch is per family — under ten boxes — and one virtual call
is made per propagator *invocation*, not per fixing. Each family owns its
instances' state in its own SoA arenas, as `TableGroups` does today.

An instance is one filtering algorithm on one constraint, not the constraint
itself, so a constraint may have several:

| constraint | instances |
|---|---|
| linear row | BC on its ≥ side, BC on its ≤ side (§5.1), knapsack fixing, F∅IC step |
| cost function | support propagation (§6, at the root and above it), DAC step (§2) |

```rust
trait PropagatorKind {
    /// Which event kinds any instance of this family can want in `mode`; the
    /// engine skips `notify` for the rest.
    fn interest(&self, mode: Mode) -> EventMask;

    /// Deliver the events of one variable to the instances of this family, and
    /// enqueue what they wake at the levels the family chooses. One call per
    /// contiguous run of the variable's watch list.
    fn notify(&mut self, kind: EventKind, j: VarId, value: bool,
              watches: &[Watch], q: &mut PropQueue);

    /// Enqueue the instances that need running at the start of a pass.
    fn seed_pass(&mut self, mode: Mode, q: &mut PropQueue);

    /// Run instance `p`. Its delta, if it keeps one, is its own state.
    fn propagate(&mut self, p: PropId, io: &mut Io)
        -> Option<(ConstraintId, ConflictKind)>;

    /// Whether instance `p` is idempotent: its own inferences create no new
    /// work for itself.
    fn idempotent(&self, p: PropId) -> bool;

    fn replay(&mut self, c: ConstraintId, rule: u8, io: &mut Io)
        -> Option<(ConstraintId, ConflictKind)>;
    fn explain(&self, c: ConstraintId, rule: u8, pivot: Option<(VarId, ActiveScalar)>,
               end: u32, reason: &mut ReasonRows<'_>) -> Option<()>;
}

struct Watch { prop: PropId, data: u32 }   // stored as-is in the watch index
```

`idempotent` takes the instance, and the answer is per algorithm (one PropId
block). It needs no mode: since each instance runs one algorithm at the root
and above it (§5), the answer is the same in both.

### Allocation, and why PropIds are per solve

Each family allocates its PropIds in one contiguous block, so `kind[p]` is a
byte load, and lays out its instances inside the block as it likes. The linear
rows interleave theirs per row, `ROW_PROPS` to a row (`src/propagation.rs`), so
the family recovers `(row, algorithm)` by one division and needs no row count
to enqueue: today BC at `2c` and knapsack fixing at `2c + 1`; after the split
of §5.1, BC ≥ at `3c`, BC ≤ at `3c + 1` and knapsack at `3c + 2`, whether or
not the row is an equality. An inequality's unused side is never enqueued,
and costs 6 bytes.

PropIds are **rebuilt at every solve** and never stored across one: the trail,
replay and explanation name `(ConstraintId, rule)`, never a PropId. So
`add_constraint`, `decompose_slack` and `modify_constraint` between solves need
nothing from this layer — the blocks are re-laid out with the rest of the
per-solve structures, as table groups are already re-validated and re-indexed
at every solve (ALGORITHM.md §7.5).

### From a constraint back to its instances

Replay, `cancel` and explanation start from a `ConstraintId`. The engine keeps
the map it has today — `owner_index` (`src/group.rs:224`) generalized to a
`PropKind` per owned constraint, linear rows by default — and the family maps
`(c, rule)` to its instance:

- **Rules are namespaced per family.** A `rule: u8` means nothing outside its
  family, and dispatch is by the constraint's owner, so two families may reuse
  the same numbers.
- **BC records its side.** `PropagationKind::Bound` gains a side bit, so replay
  runs the right half and `cancel` removes the right PropId.
- **A replayed instance is running.** Replay calls `begin_run`/`end_run` around
  it (§5), so its own replayed fixings do not re-enqueue it.

### Per-instance engine state, in full

| array | bytes/instance | purpose |
|---|---:|---|
| `kind` | 1 | dispatch |
| `stamp` | 1 | queue membership, generation-stamped |
| `stale` | 4 | `O(1)` cancel, as `PropQueue` has today |

Interest, priority and `IDEMPOTENT` are answered by the family, so no
instance stores them, and adding a family adds a `PropKind` and no per-instance
bit. `stale` is the only fat column and exists only for replay's `cancel`; if
it is ever worth reclaiming, a side `HashMap<PropId, u32>` costs nothing in the
steady state, since cancel is rare.

## 2. Registration of interest, and the two event kinds

Two different things happen to a variable:

- **a fixing** — x_j takes 0 or 1 on the trail. Crisp propagation runs on these
  alone: the table's support loss, BC's forcing.
- **an rc change** — rc[j] moves under an EPT step. Crisp propagation ignores
  it; F∅IC is driven by it, and by fixings.

`EventMask` has one bit per kind. It is a family attribute: a family is called
only for the kinds it declares, and within the call it decides which of its
instances care. On an rc change of j, the linear family enqueues the F∅IC
instance of each row through j and none of its BC instances; on a fixing, both.
The value is passed along, because a table cares only about a value indicator
at 0 (`src/table.rs:430`) and a tuple indicator at either value (§6).

### F∅IC today

**F∅IC has no queue at all.** `foic_pass` (`src/vac.rs:4195`) sweeps every row
in index order, the table pass (`tighten`, `src/table.rs:1471`) sweeps every cost
function once in `foic_order`, and `foic_with_stats` repeats the row sweep
until one gains nothing. The fixpoint is *"a full sweep improved nothing"*, at
one knapsack solve per row per sweep.

**Row F∅IC.** An interest list replaces the sweep without moving that
fixpoint, because row i's step is a function of rc[j] and the fixed-ness of j
for j ∈ row i and nothing else. If none of those moved since row i last
returned k ≤ 0, it returns k ≤ 0 again. An EPT on row i moves rc on exactly row
i's variables, so a step wakes precisely its neighbours.

**The table pass is DAC.** The table pass is directional arc consistency
(DAC), not F∅IC. For cost function f with target τ, the variable of largest index in f's
scope, `tighten_group` (`src/table.rs:1286`) extends cost from the value
indicators of f's other positions into the tuples, just enough for them to
reach the per-value minimum over x_{τ,a}, and projects that minimum onto each
x_{τ,a}. Projecting from x_τ into the bound is left to the row F∅IC.

The alternative is F∅IC proper: extend only up to m = min_a project[a], and
move m straight through τ's normalization row into the bound, so no value
indicator gains cost. DAC is stronger — what it leaves on x_τ above m is cost
a later function on τ can use — so DAC is what goes on the queue.

What DAC gives up is termination for free. Its steps move cost only from a
variable to one of larger index, so there is no cycle of steps that return
cost where it came from; but repeated passes can still take a number of steps
proportional to the upper bound divided by the smallest step, as (E)DAC does.
The remedy is the tolerance: a DAC step that moves less than the tolerance
wakes nobody. The row F∅IC needs the same rule, since `foic_with_stats` has
none today. ALGORITHM.md §7.5's sentence that the pass "is not repeated" then
changes with step 7 of §9.

**The code calls it DAC.** Today the code calls this pass F∅IC and does DAC,
which is the wrong name for what it computes. The renames, all bit-identical:

- `GroupPropagator::tighten` and `GroupPropagators::tighten` → `dac`
  (`src/group.rs:156`, `265`; `src/table.rs:1469`), `TableGroups::tighten_group`
  → `dac_group` (`src/table.rs:1286`);
- the scratch `foic_order`, `foic_tuple_cost`, `foic_rest`, `foic_project` and
  `foic_value_cost` → `dac_*` (`src/table.rs:96`–165, 1216);
- `TABLE_FOIC_ALPHA` → `TABLE_DAC_ALPHA`, trace regions `table_foic` and
  `group_foic` → `table_dac` and `group_dac` (`src/ticks.rs:322`,
  `src/table.rs:1311`, `src/vac.rs:3307`), and the `verify_dual` label
  "group F∅IC";
- the comments that call it F∅IC (`src/group.rs:155`, `src/vac.rs:3305`,
  `4116`, `src/table.rs:1211`, `1286`, `1467`), ALGORITHM.md §7.5 and the
  TICKS.md entry for the constant. NOTEBOOK.md's "Table F∅IC (2026-09-17)" is a
  record of what was measured and keeps its heading, with a note that the pass
  is DAC.

"F∅IC" is then only the row pass.

### F∅IC and BC at the root, with an upper bound

Today the two run in sequence, once each, and the loop between them is open.
`vac_with_stats` does:

1. the BC closure of the rc-fixings known so far (`rebuild_BC_closure`), and
   prices its forced literals (`bank_closure_forcings`, `src/vac.rs:3303`), or
   stops at once if the closure fixes every variable;
2. the table DAC pass, one sweep, then `rc_fix_scan` if any step was applied;
3. row F∅IC to its fixpoint. Each accepted step runs the targeted rc-fixing test
   on the columns it moved (inside `apply_constraint_ept`), and each improving
   sweep ends with a full `rc_fix_scan`;
4. the VAC loop. Its first `prepare_pass` extends the BC closure with the
   rc-fixings steps 2–3 made (`extend_BC_closure`, `src/vac.rs:1536`) and
   prices the new forced literals.

F∅IC reads the closure as a frozen `crisp_set`. An rc-fixing it makes goes into
`rc_fixed_set`, but its BC consequences are not computed until step 4, and they
never come back to F∅IC: a forced literal would have removed a column from
every knapsack it sits in, and none of those rows is solved again. So each
direction is applied once, BC → F∅IC → BC.

On one queue the loop closes:

| event | wakes |
|---|---|
| rc-fixing or BC forcing of j | BC and F∅IC instances on j |
| F∅IC step on row i | F∅IC instances on row i's columns; rc-fixing test on those columns |
| DAC step on f | row F∅IC instances on the value indicators it moved; DAC instances of the other functions on τ_f |

BC sits at a cheaper level than F∅IC (§3), so the closure is complete before any
knapsack is solved, and F∅IC never works on a stale `crisp_set`. The fixpoint
is joint: no forcing, no rc-fixing, no improving step. It contains today's —
with an upper bound it can be strictly stronger, since today's misses the
second round — and it is not bit-identical in any case (queue order ≠ index
order). Without an upper bound nothing is rc-fixed, and with `--pure-lp` there
is no BC closure, so both reduce to F∅IC on its own queue.

Things to settle before this lands:

- **Pricing a forced literal mid-F∅IC.** Forced literals are priced in bulk
  today, before F∅IC and in `prepare_pass`, and the comment at
  `src/vac.rs:1527` says pricing before F∅IC is what keeps the dual identity
  F∅IC's accounting relies on. Interleaved, each forcing is priced when it
  lands, and the row folds inside the knapsack must follow.
- **The full rc-fixing scan stays.** When δ_∅ rises, every column's test
  tightens, not only the columns the step moved, so the targeted test is not
  enough. Run the full scan (behind its existing gate) each time the F∅IC
  level drains, which is where today's per-sweep scan sits.
- **The closure grows mid-pass.** Every new root literal changes `crisp_set`,
  and the folded working matrix is built from it. Rebuild the fold once, after
  the joint fixpoint, not per literal; during the pass F∅IC reads `crisp_set`
  directly, as it does today.
- **"Per pass" loses its unit.** `verify_dual`, `VacEvent::Foic` and
  `stats.foic_passes` are per sweep today. Redefine them per drain of the F∅IC
  level.
- **The early exit stays**: if the closure fixes every variable, stop, as now.
- **Proof logging.** The certificate records rc-fixings in groups
  (`CertLog::record`) and BC-forced literals as an ordered log tagged by
  rc-fixed prefix (`log_bc_forced`). The interleaved order is still an
  alternation of the two, so the format should survive, but the fuzzer decides.
- **The step is maximal** (measured, 2026-09-22). Re-solving the row's
  knapsack straight after each accepted step gave k ≤ 0 on every step, on both
  backends: the regression corpus (all rows, with and without an upper bound)
  and the 923 PB25 and MaxSAT 2024 instances at a tick budget of 10⁸ (120,609
  dyadic steps, 119,759 rational, not one with a residue, above the tolerance
  or below it). `coarsen_step_toward_zero` never left one. A row F∅IC instance
  therefore does not reschedule itself.

### Blocked constraints

A constraint is blocked when a direction through it would make something — a
multiplier, a reduced cost, the bound — unrepresentable in the active scalar
type. The flag lives in `ReducedCosts`, is keyed by `ConstraintId`, and is
cleared on θ decrease. A blocked constraint is skipped by F∅IC (`src/vac.rs:4219`),
refused by the group dual steps (`:4164`), not propagated (BC and knapsack,
`src/propagation.rs:580`, `710`, `773`; the table's root rows,
`src/table.rs:597`; the table's removals, `src/table.rs:953`), and not
resolved through by conflict analysis (`src/conflict.rs:1141`, `1208`).

What this layer needs is only that **every family can be blocked**. Blocking
stays per `ConstraintId`, since the rows are what carry multipliers; for a
table that means per member row, which is already implemented — the table
skips blocked rows at the root, in removals, in the support sweep and in its
reasons (`src/table.rs:597`, `884`, `905`, `953`, `999`, `1063`, `1113`), and
the DAC step through a blocked row is refused. It needs no stress test of its
own. Each family checks the flag where
it uses a row: at the top of `propagate` for single-row instances, per row
inside a table's sweep (a removal through a blocked row kills no tuple), and
in `explain`. The check stays inside `propagate` rather than becoming "do not
enqueue", since an instance can already be queued when its row becomes blocked.

(The field comment, `src/reduced_costs.rs:37`, names only the conflict
analysis origin; it should name all three — conflict analysis, the step
overflow check `src/vac.rs:4360`, EPT headroom capping `src/ept.rs:1158` — and
say that a blocked row is neither propagated nor resolved through.)

### The index itself

A CSC over variables, built once per solve with the other per-solve structures:

```
watch_start: Vec<u32>     // nv + 1
watches:     Vec<Watch>   // (PropId, family payload), sorted by PropKind per variable
```

8 bytes per (variable, instance) incidence. The payload is whatever the
propagator wants handed back: for a table, the member row index — `value_rows`
generalized, so an event becomes one contiguous scan instead of `value_rows`
followed by a `row_group` lookup. Storing `Watch` records rather than two
parallel arrays is what lets a run be handed to `notify` as a slice. Each
variable's list is sorted by `PropKind`, so delivery is one `notify` call per
(variable, family) run rather than per incidence.

On berrichon1 the tables contribute one incidence per member row: Σ_f Σ_k d_k =
264,200, about 2.1 MB.

Linear rows are not in it. Above the root they use the folded CSC (`fcsc`,
`src/vac.rs:3426`), which already carries the coefficient and whose payload is
the row; at the root, `VariableIndex`. The watch index is for families whose
payload is something else, and folding does not touch it: a cost function's
incidences do not change when a column is folded.

### Group watches: tuple indicators

A fixing of j wakes two sets of watchers: those of j in the watch index, and
those of **j's group**, if j belongs to one. Tuple indicators are never in the
watch index; they reach their watchers through the group:

```
group_of_var: y_t ↦ its cost function f   (tuple_of_var + tuple_group today)
group_watch:  f   ↦ instances watching any fixing inside f
```

- **f's own support propagator** watches its group for fixings it did not
  make; its own are dropped by §5. The others are an rc-fixing of y_t at the
  root and BC on a non-table linear row over y_t. They reach f through
  `group_of_var`, which exists today as `tuple_of_var` + `tuple_group`
  (`src/table.rs:110`, `120`), and go into a tuple-level delta beside the
  value-level one: a tuple at 0 is removed (step 2 of §6), a tuple at 1 goes
  to step 1.
- **A constraint over many y_t of one group** registers once on the group
  rather than once per y_t, and is handed the tuple as payload.

Cost: one lookup in a per-variable array on each fixing of a tuple indicator.

**The root closure uses both indexes.** A full root closure (`begin_root(true)`)
schedules every instance through `seed_pass`; an extension of the closure by
new rc-fixings (`begin_root(false)`) is event-driven, and goes through the
watch index and the group watches like any other pass.

## 3. The queue

One FIFO per priority level. Dequeue takes from the lowest non-empty level, and
a bitmask finds it without scanning:

```rust
struct PropQueue {
    levels: Vec<Level>,        // any number of levels, up to 64
    nonempty: u64,             // bit l set iff levels[l] may hold an entry
    member: StampSet<u8>,      // membership, §4.1
    stale: Vec<u32>,
    queued: usize,
}
struct Level { fifo: Vec<PropId>, head: usize }

fn enqueue(&mut self, p: PropId, level: usize) {
    if self.member.insert(p) {
        self.levels[level].fifo.push(p);
        self.nonempty |= 1 << level;
    }
}

fn dequeue(&mut self) -> Option<PropId> {
    while self.nonempty != 0 {
        let l = self.nonempty.trailing_zeros() as usize;
        if let Some(p) = self.levels[l].pop_front() {  // skips stale entries
            return Some(p);
        }
        self.levels[l].reset();                        // clear, keep capacity
        self.nonempty &= !(1 << l);
    }
    None
}
```

So if an expensive propagator is queued and then a cheap one, the cheap one runs
first; the expensive one runs only once every cheaper level is empty, that is,
once the cheaper propagators are at their joint fixpoint. Anything a propagator
enqueues at a cheaper level preempts the rest of its own level. No loop over
the queue looks for work.

The level is chosen by the family at `enqueue`, per algorithm, not stored per
instance. The present `if` chain is this with three levels: rows, groups,
knapsack. A plausible assignment: 0 BC, 1 table support, 2 knapsack fixing and
F∅IC steps, 3 global propagators (alldifferent, flow, cumulative — run last and
least often). `TableGroups::group_queue` disappears.

## 4. Events: the engine delivers, the family stores

The engine's job stops at delivery. It does **not** own a `pending` array.
`notify` hands a family a contiguous batch, and the family decides what to keep
and what to enqueue.

This is the C++ shape — an object per constraint that optionally stores its own
pending set — minus the per-instance vtable and the per-instance allocation: the
family *is* the object, its arenas are the fields, and `local` is the `this`. A
family that needs no delta keeps none. The binary propagator of §6.2 calls
`q.enqueue` and drops `data`: it allocates nothing, and there are no empty
`Vec`s to account for, because the engine never had a claim on that storage.

**So `pending: Vec<Vec<u32>>` stays as the table family's baseline.** Two rules
govern it:

- **`propagate` consumes its delta.** It truncates `pending[g]` on exit, so
  events that arrive later in the same pass are never appended to entries
  already processed.
- **A pass boundary clears it lazily.** A conflict abandons the pass with
  events still pending; instead of walking them, the first push of the next
  pass clears:

```rust
if self.pending_seen.insert(g) {   // first push into g in this pass
    self.pending[g].clear();
}
self.pending[g].push(row);
```

`reset_events`' walk over `group_queue` disappears. Row-level dedup
(`row_pending: Vec<bool>`) becomes a second `StampSet` over rows; a row is
removed from it before it runs, as `root_group` clears `row_pending` today, so
a later fixing can schedule it again.

**Self-events and the delta.** Suppression (§5) must reach the delta, not only
the queue: when an idempotent instance is running, `notify` for that
instance neither enqueues it nor pushes into its `pending`. The family asks the
queue (`q.is_running(p)`), which reads the sentinel in `stamp[p]`. For an
instance that is not idempotent, the push is kept and `end_run` re-enqueues
it once.

The intrusive-chain arena an earlier draft proposed here is **not** in the plan.
8858 `Vec` headers are about 213 KB on berrichon1, 0.01% of its 1.75 GB, and
each delta element kicks off a row scan (784 entries on moissac2), so a chain
walk is ~1% of the work it schedules. If a profile ever shows the pushes, the
arena goes in behind `notify` as a measured experiment → `PERF_FINDINGS.md`.

### 4.1 `StampSet`: a dense index set with O(1) clear

The pattern is in the code three times already, each with its own wraparound:

| where | what it is | stamp | wrap handling |
|---|---|---|---|
| `marked` (`src/conflict.rs:443`) | set: insert, contains | `u32` | at `u32::MAX`: fill 0, restart at 1 |
| `PropQueue::stamp` (`src/trail.rs:291`) | set: insert, contains, remove | `u8` | at `u8::MAX`: fill 0, restart at 1 |
| `forcing_stamp` (`src/propagation.rs:59`) | stamp validating a parallel payload (`forcing_data`) | `u32` | `wrapping_add`, fill on 0 |

and this document adds queue membership in its new form, the lazy reset of
`pending`, and row dedup. They are two shapes:

- **a set** — `marked`, the queue, row dedup;
- **the same set guarding a parallel payload** — `forcing_data` is valid only
  for members; `pending[g]` is reset on first insertion.

The second is the first plus a `Vec` the owner already has, so one type
suffices:

```rust
/// A set over 0..n with O(1) clear. A Vec of generation stamps: i is a member
/// iff stamp[i] == current. 0 means "never" under every generation, so clear
/// abandons the array; it is filled only when `current` wraps.
pub struct StampSet<T: Stamp> { stamp: Vec<T>, current: T }

impl<T: Stamp> StampSet<T> {
    pub fn insert(&mut self, i: usize) -> bool;  // true if i was not a member
    pub fn contains(&self, i: usize) -> bool;
    pub fn remove(&mut self, i: usize);           // stamp[i] = 0
    pub fn clear(&mut self);                      // amortized O(1)
    pub fn resize(&mut self, n: usize);
}
```

and the payload cases are one line at the call site:

```rust
if self.pending_seen.insert(g) { self.pending[g].clear(); }   // lazy reset
self.forcing_seen.contains(j).then(|| self.forcing_data[j])   // guarded payload
```

A generic map type would buy nothing over that pairing, and it would hide the
one thing that differs between the two: whether a stale payload is cleared or
simply overwritten.

A bit vector is the other way to get the set, but its clear is O(n/64) unless
it also keeps a list of touched indices: `marked` on berrichon1 would cost a
36 KB fill per conflict. The stamp width is a real parameter. `marked` is
`u32` per variable, 9 MB on berrichon1; at `u8` it would be 2.3 MB, filled once
per 255 clears, as `PropQueue` does. The queue needs one more reserved value
for its running sentinel (§5), so its `u8` generations cycle over 1..=254.

`PropQueue::stale`'s generation-tagged count is a third shape — a counter that
reads as zero when its tag is old — and stays inside `PropQueue`.

Where to document it: the type's doc comment for the mechanics, and one line
in CLAUDE.md's coding conventions beside the no-allocation rule, since that is
where the hot-path idioms are and it is what someone writing a new propagator
reads: *"to clear a per-item flag or buffer in bulk, use `StampSet` rather than
a `Vec<bool>` and a list of what to reset."* Migrating the three existing
copies is a separate, bit-identical commit (§9, step 1).

## 5. Self-events and `IDEMPOTENT`

The flag asserts that an instance is idempotent: *its own inferences create no
new work for itself*. That is what licenses dropping self-enqueues.

```rust
while let Some(p) = queue.dequeue() {
    let fam = &mut kinds[kind[p]];
    let idem = fam.idempotent(p);
    queue.begin_run(p, idem);        // a sentinel in stamp[p]: enqueue(p) and
                                     // notifications to p are dropped
    let conflict = fam.propagate(p, io);
    queue.end_run(p);                // if !idem and p fired during the run,
                                     // re-enqueue it exactly once
    ...
}
```

`begin_run` writes a sentinel into `stamp[p]`, so suppression costs one
comparison on a path that already compares the stamp. Events for *other*
propagators are unaffected in both cases.

The flag is static. Gecode also lets a propagator report per call that it
reached its own fixpoint although it is not idempotent in general; nothing
here needs that yet, and `end_run` is where it would go.

Which instances are idempotent:

| instance | where it runs | idempotent |
|---|---|:--:|
| BC, one side (§5.1) | root and above | ✓ |
| table support propagation (§6) | root and above | ✓ |
| knapsack fixing | above the root | ✗ until argued |
| row F∅IC step | root | ✓ if the experiment of §2 agrees |
| DAC step | root | ✓ |

### One table algorithm, at the root and above it

Today the table runs two algorithms: §6's support propagation above the root,
and bound consistency on each member row separately at the root (`root_row`,
`src/table.rs:595`). Per-row BC is not idempotent — a tuple indicator sits in
one row per position, so a forcing in one row is new work for its siblings,
and `root_group` re-schedules them on purpose (`src/table.rs:583`).

Nothing in the code says why the root needs a different algorithm. The likely
reason: the root closure must be as strong as BC on the rows, because its
forced literals are priced into the bound and logged for the certificate
(`CertLog::bc_forced`), and the propagator above the root never fixes a tuple
to 1 (ALGORITHM.md §7.5). §6.1 removes that difference. With the normalization
rows Σ_a x_{k,a} = 1 present, §6 reaches the per-row BC fixpoint, case by case
on member row (k,a), Σ_{t: t[k]=a} y_t − x_{k,a} = 0:

| per-row BC | §6 |
|---|---|
| x_{k,a} = 0 ⇒ every y_t := 0 | step 2 |
| every y_t = 0 ⇒ x_{k,a} := 0 | step 3 |
| y_t = 1 ⇒ x_{k,a} := 1 | step 1 |
| y_t = 1 ⇒ every other y_{t'} := 0 | step 1 sets x_{k',t[k']} := 1 for every k'; normalization sets the other values to 0; t' differs from t at some k', so step 2 removes it |
| x_{k,a} = 1, one tuple left ⇒ y_t := 1 | step 4: normalization has removed every tuple with t[k] ≠ a, so one tuple left in the row is one left in the table |
| conflicts | Overshoot (steps 1, 2), NO_SUPPORT (step 3), two tuples at 1 by normalization |

Every inference is still unit propagation on one member row, so the
certificate is unaffected. Without the normalization rows §6 deduces less
than per-row BC; a group whose normalization rows are absent keeps being
propagated row by row at the root, as a group that fails re-validation is
today.

So one algorithm serves both, `root_row` and `root_group` go, and there is no
per-mode flag. Before `root_row` is deleted, a `debug_assert` that compares
the two closures on the regression corpus and the WCSP fixtures checks the
table above.

### 5.1 Splitting the linear propagator into ≥ and ≤

A one-sided row is idempotent already. For Σ a_j x_j ≥ b over 0/1 variables,
the forcing test for j is "maxLHS − |a_j| < b", and the forcing puts x_j at the
bound that *achieves* maxLHS — so maxLHS does not move, and no other j's test
moves with it. One pass over the row forces everything the row can force. The
alternation that `bound_consistency::<true>` loops over lives entirely between
the two sides of a two-sided row: a forcing from the ≥ side raises minLHS, which
is what the ≤ side tests, and vice versa.

So: one BC instance per side, both idempotent; the alternation becomes an
ordinary engine requeue of the sibling, and the `WITHIN_ROW_FIXPOINT` const
generic (`src/propagation.rs:963`) disappears. That is where the known hazard
is, and it needs care.

**What the within-row fixpoint is kept away from.** Above the root, BC today
does *not* run an equality to its fixpoint; `forcing_scan_fixpoint`
(`src/propagation.rs:1040`) is used only for the root closure. The history is
in the fixture `instances/fixtures/ca-alternating-reason-loop.lp`:

```
minimize 2 x0 + 3 x1 + x2 + 3 x3
  C:  x0 + x2 ≥ 1
  E:  −x0 − x1 + 2 x2 = 0           (x1 seeded to 0)
```

1. With x1 = 0, E reads 2 x2 = x0. Its ≤ side, 2 x2 − x0 − x1 ≤ 0, cannot hold
   with x2 = 1 (minLHS would be 1), so **x2 := 0**, reason E.
2. Its ≥ side, 2 x2 − x0 − x1 ≥ 0, now has maxLHS = −x0 at best, so
   **x0 := 0**, reason E.
3. C is violated: x0 + x2 = 0 < 1.

When the fixture was found (2026-07-02), conflict analysis resolved:

- x0 through E, multiplier +1: C + E gives −x1 + 3 x2 ≥ 1.
- x2 through E, multiplier −3/2: gives (3/2) x0 + (1/2) x1 ≥ 1. **x0 is back.**
- x0 through E, +3/2: −x1 + 3 x2 ≥ 1 again, and so on.

The second resolution is the error: it treats x0 as a premise of x2, although
x0 was forced after x2. Conflict analysis was made chronological afterwards
(742f9a63): each propagation records `antecedent_end`, the trail length when
its propagator was called, and resolution marks only literals fixed before it
(`src/conflict.rs:1262`–1290). That is ordinary pseudo-Boolean conflict
analysis — every reason uses only earlier literals, so resolution walks the
trail backwards and terminates — and it rules the loop out.

What remains is a weaker problem. In one call, both forcings share the call's
cutoff, and x0's forcing depends on x2, which is past it. So x0's reason does
not imply x0 under the literals resolution may use: the direction is still
valid, but weaker than it should be. Under the split the two forcings come
from two calls, x2 from E≤ and then x0 from E≥ with a cutoff past x2, so each
has a proper reason. The fixture stays as a regression test and runs with the
split before step 6 lands. The comments at `src/propagation.rs:956`, `1003`
and `1053` and the fixture header now tell it this way.

**It adds inferences.** Above the root, BC today scans an equality from its
entry state and leaves the second side's consequences to the knapsack step. The
split reaches the row's BC fixpoint there, so it forces more, and the
directions change. Step 6 re-pins.

Cost: one extra queue slot per equality row (6 bytes), and an alternating row is
dequeued a few more times than it is looped over today.

## 6. The table propagator under this layer

One support instance per cost function, of any arity, at the root and above
it. `propagate(f, io)` is one pass over f's own delta Δ_f, which holds the
values removed and the tuples fixed by others since f last ran:

```
# 1. tuples at 1: seeded, in the root closure, or fixed by another propagator.
#    First, because a tuple at 1 can meet a value indicator at 0 at pass start.
for t in one_tuples(f) ∪ tuples of Δ_f at 1:
  for k in scope(f):
    x_{k,t[k]} = 0:  conflict Overshoot, reason row (k,t[k])
    x_{k,t[k]} free: x_{k,t[k]} := 1, reason (row (k,t[k]), TUPLE)

# 2. values removed since the last run of f, plus, at pass start, the values
#    seeded to 0. A blocked row removes nothing. Tuples of Δ_f at 0 need no
#    step: the sweep reads them.
for (k,a) in Δ_f, row (k,a) not blocked:
  for t in row(k,a):
    y_t free: y_t := 0, reason (row (k,a), REMOVE)
    y_t = 1:  conflict Overshoot, reason row (k,a)

# 3. one support sweep over the whole scope, noting whether a single tuple
#    supports everything (§6.1)
last := NONE; single := true
for k in scope(f), a in D(k):
  if x_{k,a} = 0: continue
  if y_{support[k,a]} = 0:
    s := circular search from support[k,a]
    if s:                  support[k,a] := s
    else if x_{k,a} free:  x_{k,a} := 0, reason (row (k,a), SUPPORT); continue
    else:                  conflict NO_SUPPORT, reason row (k,a)
  if last != NONE and support[k,a] != last: single := false
  last := support[k,a]

# 4. §6.1, then step 1 for the new tuple, in the same run
if last != NONE and single and y_last free and x_{k,last[k]} = 1 for some k:
  y_last := 1, reason (row (k,last[k]), TUPLE_FIXED)
  step 1 on last
```

The conflict of steps 1 and 2 is **Overshoot**: row Σ y_t − x = 0 with a tuple
at 1 and the value at 0 has left-hand side 1 > 0, as today
(`src/table.rs:914`, `969`).

One pass is f's fixpoint, hence idempotent (§5): step 3 prunes a value only
when every tuple through it is already 0, so it kills no tuple that was live
and creates no support loss in f — by multidirectionality. Steps 1 and 4 kill
no tuple either; step 4's tuple is taken through step 1 in the same run, and
the value indicators step 1 sets to 1 are not events f reacts to (their
consequences come back through the normalization rows, as removals). This is
why the
suppression of §5 is load-bearing rather than an optimization: without it the
engine re-notifies f of its own prunings and buys a second, useless sweep.

Consequences for the base lists of `src/table.rs`:

- `zero_rows` disappears. A row with no support over the base is found by the
  sweep; the list exists only to wake the group at pass start, which becomes a
  per-instance flag consulted by `seed_pass`.
- `one_tuples` and `seed_rows` stay: they carry data the sweep cannot recover
  cheaply (which tuples are 1, and Δ_f's initial content).

Cost, for scale: on moissac2 (ternary, d = 28) step 2 scans 784 entries per
removed value, while the entire sweep of step 3 is 84 support checks. The sweep
is noise beside the work that the delta forces anyway.

**Arity.** Nothing above, nor anything in `src/table.rs` or the encoder
(`src/wcsp.rs:437`), depends on r. The limit is table size: the encoding has
one y_t per non-hard tuple, so a function with a finite default cost costs
Π_k d_k indicators, and the encoder refuses a function above
`max_tuples_per_function` = 10⁷ (`src/wcsp.rs:313`). In evalgm, the arity ≥ 4
instances are `WPMS/*` (d = 2), `MRF/Linkage` (d ≤ 7) and a few `CP/*` (d up to
100). The WPMS ones are MaxSAT instances written as tables: a clause of length
r becomes 2^r tuple indicators where the MaxSAT LP has one row, so for them the
question is the encoding, not the propagator. They are skipped: MaxSAT is
already covered by `maxsat-2024-lp/` in its natural encoding.

### 6.1 Fixing y_t = 1 when one tuple is left

The missing converse of step 1: row (k,a) reads Σ_{t: t[k]=a} y_t = x_{k,a},
so when x_{k,a} = 1 and exactly one t of that row is still free, y_t := 1.
Above the root nothing does this today — owned rows are emptied out of the
working matrix (`src/vac.rs:866`, `:1641`), so BC never sees them, and
ALGORITHM.md §7.5 states it outright ("a tuple is never fixed to 1 above the
root"). That sentence changes with this section.

Step 3 detects it for free. `single` stays true iff every live value has the
same support t. Then t is f's only live tuple: each live value (k,a) has
t[k] = a, so each position has one live value, and any other free tuple would
have to take a live value at every position — t itself — because step 2 has
already zeroed every tuple through a removed value. Conversely, if t is the
only live tuple it supports every live value. Two locals, one comparison per
live value, no storage. The argument assumes no position lost all its values;
if one did, step 3 has already returned a conflict.

The condition that some x_{k,t[k]} is already 1 is what makes the reason
valid: row (k,t[k]) with every other tuple 0 on the trail gives
y_t = x_{k,t[k]}. If none is fixed yet, the sum-to-one row of each position
will force it, since every other value is 0, and that fixing wakes f again.

Above the root it changes no value: every value the y_t = 1 would imply is
already forced by the sum-to-one rows, and step 3 has already pruned
everything else. What it adds there is the *name* for that state, which
matters once anything other than f constrains y_t (§2, group watches). At the
root it is load-bearing: it is the inference that makes §6 as strong as
per-row BC (§5), whose y_t := 1 the root closure has today.

### 6.2 A binary propagator

The tuple indicators stay. They are LP columns, they carry the cost of the
cost function, EPT moves their reduced costs, and a direction may move them;
in the VAC setting (unlike a CSP or SAT solver) they cannot be dropped, and
nothing here drops them. What changes is narrower: which of their *crisp*
values are written to the trail.

A y_ab can be 0 in the current pass for two kinds of reason:

- **a seed or the root closure** — rc1(y_ab) ≥ θ (`virtual_seed_value`,
  `src/vac.rs:1973`), a root rc-fixing, or BC at the root. This is how the
  tuple's cost enters the pass, and these stay exactly as they are: seeded
  literals, and the sources a direction is built from.
- **propagation** — step 2 of §6, y_ab := 0 because x_{u,a} or x_{v,b} was
  removed. For r = 2 this literal carries no information of its own: it is a
  function of two value indicators.

So for r = 2, and while f is the only constraint that reads its y's, liveness
of (a,b) *as seen from (u,a)* is

    live_u(a,b)  ⇔  y_ab not 0 by seed or root
                    ∧ (x_{v,b} ≠ 0 ∨ row (v,b) blocked)

— two loads and one bit of the pass's seed base, where the table reads a trail
literal that step 2 had to write first. The blocked clause mirrors step 2: a
removal through a blocked row kills no tuple. Step 2 disappears, and with it
the delta. Step 1 (tuples seeded to 1) is unchanged.

```
# f over (u, v); allowed(a) = the b with (a,b) not hard, in row (u,a)'s order
for (k, k') in [(u, v), (v, u)]:
  for a in D(k):
    if x_{k,a} = 0: continue
    b := res[k,a]                                       # a value of k'
    if b != NONE and live_k(a,b): continue
    b := circular search of allowed(a) from b for a live_k (a,b)
    if b:                  res[k,a] := b
    else if x_{k,a} free:  x_{k,a} := 0, reason (row (k,a), BIN_SUPPORT)
    else:                  conflict NO_SUPPORT, reason row (k,a)
```

It is idempotent by the same argument as the table: (u,a) is pruned only
when every (a,b) is already dead, so no value of v loses a live tuple, and the
second half of the loop needs no rerun of the first. No `pending`, no delta,
interest FIX only, level 1. It does not do §6.1: the reason y_t = x_{k,t[k]}
needs the other tuples of the row at 0 *on the trail*, and here they are not.

What it gains over the table, beyond `pending`:

- **No propagated tuple-indicator trail entries.** This is the large one. The
  graph11 profile (NOTEBOOK.md, "Where tuple indicators on the trail cost time
  on `graph11`") compares the version that kept tuples off the trail
  (`ec36e949`) with the one that trails them (`626761de`): 23.5 → 61 ms per VAC
  iteration. Table propagation goes from 10.4 ms (`propagate`/`tuple_alive`) to
  29 ms (`remove_row_tuples`), replay's copy of trail entries from 0.6 to
  6.2 ms, and the CA trail scan from 0.3 to 5.7 ms. The CELAR instances are
  entirely binary, so all of it is in scope, and SPOT5's 14854 binary functions
  are the mixed case.
- **No row scan per removal.** Step 2 visits every entry of row (k,a) through
  four chained loads each, and most of those tuples are already 0. The sweep
  here is 2 · d residue checks per wake, each two loads.
- **The residue is a value, not an entry,** so it indexes x_{k'} directly.

What it costs: `explain` for BIN_SUPPORT must build the combination of rows
that `explain_support` builds today (`src/table.rs:1175`–1205), with the
removed value indicators in place of the removed tuples. Today, for a pivot
x_{u,a} and cutoff `end`, it walks row (u,a)'s tuples and, for each y_ab with a
positive direction coefficient d, adds the row that removed it with weight −d.
The binary version walks allowed(a) and, for each b, adds row (v,b) with weight
−d_ab, under the same filters:

- only b whose x_{v,b} = 0 was fixed **above the wall and before `end`** — a
  removal after the pivot is not one of its premises, and reading "x_{v,b} = 0"
  at explanation time would bring it in;
- not through a blocked row (v,b) — `live_u` never counted those as removals;
- tuples dead by seed or at the root contribute no row: they stay in row (u,a)
  as seeded literals, and root facts fold behind the wall, as today;
- marking as `explain_support` marks (`add_row(row, −d, true)`).

The direction is then the one today's code builds, with each tuple's removing
row identified by its dead value rather than read off the trail.

**When another constraint reads the y's**, the derived zeros must be
materialized: a linear row over y_ab, or anything registered on the group (§2),
reads trail literals and would not see a tuple that is dead only by
derivation. Then f writes y_ab := 0 for the shared tuples (all of them, if the
other constraint is group-level), and reads y_ab's literal rather than the seed
bit. This is a per-function switch, set at registration: the binary propagator
is the fast path for the case every current WCSP instance is in, not a reason
to stop representing the y's.

Whether the same holds at r = 3 is the obvious next question: liveness is still
derived, at r − 1 loads per tuple instead of one trail read, and the reason
becomes a cover of row (u,a)'s dead tuples by removed values' rows. That is a
measurement on Pedigree and GeomSurf, not a design question, and it waits for
the binary result.

## 7. Ticks

Every new region needs a `trace_scope!`, and every charge an `items =` count
(TICKS.md). The charge points this design introduces or reshapes:

| region | charge | items |
|---|---|---|
| queue: enqueue / dequeue | none — O(1), below what a constant can express, as `PropQueue::clear` today | — |
| `notify` delivery | per incidence delivered | watches in the run |
| group-watch lookup | folded into delivery | — |
| table support sweep (§6 step 3) | per value visited | live values |
| table removal (§6 step 2) | per row entry | entries scanned (today's `TABLE_*`, new shape) |
| DAC step | per tuple entry, as `TABLE_DAC_ALPHA` (today's `TABLE_FOIC_ALPHA`) | entries |
| binary sweep (§6.2) | per residue check and per searched candidate | checks + candidates |
| binary `explain` | per row added | rows |
| joint root pass | the existing BC, knapsack and dual-step charges | unchanged |

The `TABLE_*` constants change shape — one sweep per wake instead of a search
per disturbed row, and `TABLE_ROOT_ALPHA` goes with `root_row` — so they are
recalibrated with `vac-calibrate` per TICKS.md
after step 5, and the binary constants after step 8. As long as ns/tick stays
inside the band across instances, a constant being off costs nothing.

## 8. What this gives the propagators not yet written

Each new family needs a slot in `kinds`, its own arenas, a payload convention
for `Watch::data`, and reasons expressed as `(ConstraintId, rule)` in its own
rule namespace. Nothing else in the engine moves.

- **alldifferent, gcc**: interest FIX, keeps a delta (which values died),
  idempotent for the matching-based filter, by the same argument as the
  table. Payload: the scope position and value.
- **cumulative, automata**: coarse events, no delta, level 3, and families that
  are not idempotent.
- **flows**: incremental state across calls lives in the family's arenas, which
  is not the engine's concern.
- **anything over tuple indicators**: registers on the group (§2), and is what
  makes §6.1's y_t = 1 observable.

Every one of them must honour the blocked flag of the rows it propagates and
explains through (§2).

## 9. Order of work

1. Add `StampSet` and move the three existing stamp copies onto it; rename
   the table pass to DAC in the code (§2). Both bit-identical.
2. Generalize `PropQueue` to `PropId` with per-level FIFOs; fold the three
   queues of the propagation loop into it.
3. Add `kinds` and the dispatch; register linear rows as family 0 and the tables
   as family 1, instances still being whole cost functions. `GroupPropagators`
   is deleted here.
4. Add the watch index, the group watches and `notify`.
   `TableGroups::notify_fix` and `group_queue` are replaced by them; `pending`
   and `row_pending` stay but become generation-cleared (§4).
5. Add `IDEMPOTENT` and switch the table to §6, with §6.1, above the root and
   then at the root. These land together: the single sweep is only a win with
   the suppression. `root_row` goes once the closure comparison of §5 agrees.
6. Split the linear propagator into ≥ and ≤ (§5.1), after running the
   alternating-reason fixture with the split; drop `WITHIN_ROW_FIXPOINT`.
7. Put the row F∅IC and DAC steps on the queue with the rc event kind,
   jointly with BC at the root, with the tolerance rule (§2), after the
   `debug_assert` experiment on step maximality.
8. The binary propagator (§6.2), measured on CELAR and SPOT5 against step 5.

Steps 1–4 aim to be bit-identical: FIFO order within a level reproduces the
order each of today's three queues has, and the levels reproduce the `if`
chain. That is checked, not assumed — run the regression suite after each, and
re-pin if order does change. Step 5 changes the inference order outright; 6
adds inferences above the root; 7 changes which dual is computed and can raise
the bound; 8 changes the trail's content. Re-pin `expected*.tsv` and the
exact-tick fixtures after 5, 6, 7 and 8, and re-derive the regression manifest
each time.

## 10. What review moved

First round:

- §2 rewritten around the two event kinds, with what F∅IC does today.
- §4 reversed: the engine-owned delta arena is out, event storage belongs to the
  family, and `Vec<Vec<u32>>` with a generation clear is the baseline. The
  arena survives only as a `PERF_FINDINGS.md` entry.
- §5.1 added: the ≥/≤ split.
- §6.1 added: y_t := 1 when one tuple is left.

Second round:

- §1, §2: interest, priority and the self-event flag are family attributes reached
  through dispatch; no per-instance `flags` byte. An instance is one algorithm
  on one constraint.
- §2: BC and F∅IC at the root — today each runs once, in sequence; on one
  queue the loop closes.
- §2: group watches for tuple indicators.
- §3: the queue spelled out — one FIFO per level, any number of levels.
- §4.1 added.
- §6: the arity limit is table size, not arity.
- §6.1: the single-support test from review replaces per-position counters.
- §6.2 added: the binary propagator.

Third round:

- §2: blocking is load-bearing for conflict analysis and stays inside
  `propagate`.
- §4.1: renamed.
- §6: WPMS instances are skipped from evalgm.
- §6.2: tuple indicators stay as LP columns and seeded literals; only
  *propagated* zeros leave the trail, and only while no other constraint reads
  the y's.
- §9: F∅IC on the queue before the binary propagator.

Independent review, and answers to it:

- §2: table F∅IC on the queue, with a tolerance (revised again in the fifth
  round).
- §2: the root-pass hazards completed (full rc-fixing scan, fold rebuild, the
  unit of "per pass", early exit).
- §2: blocked constraints reduced to what the layer needs — every family can
  be blocked, per row — and the overstated invariant withdrawn.
- §2: the root closure is event-driven when it is extended, through both
  indexes; linear rows use the folded CSC above the root.
- §1, §5: the self-event flag is per instance (and, in that round, per mode:
  superseded in the fifth); the knapsack propagator is not idempotent until
  argued.
- §1: instances per constraint listed; PropIds per solve; replay, `cancel` and
  rules per family; BC records its side.
- §4: `propagate` truncates its delta; suppression reaches the delta.
- §4.1: `StampSet` with `remove`; the payload shape is a set plus the owner's
  `Vec`; the queue's `u8` generations run to 254.
- §5.1: the alternating-reason loop worked through, and why chronological
  reasons keep it away under the split; the split adds inferences above the
  root, so step 6 re-pins.
- §6: tuples at 1 first; the conflict is Overshoot, and it is a legitimate
  conflict at pass start, not an assertion.
- §6.2: liveness respects blocked rows; `explain` mirrors `explain_support`
  (weights from the direction, the cutoff, marking); no §6.1 in the binary
  propagator.
- §7 added: tick charge points.
- §9: steps 1–4 checked for bit-identity rather than assumed.
- Numbers corrected: 8858 tables on berrichon1 (the 18875 included unary
  functions), 264,200 watch incidences (≈ 2.1 MB), ≈ 213 KB of `pending`
  headers; the graph11 comparison attributed to the right functions.

Fifth round:

- Vocabulary: "idempotent" and `IDEMPOTENT`, the standard term, replace
  "self-fixpointy" and `SELF_FIXPOINT`; "at the root" and "above the root"
  replace "root mode" and "working mode".
- §2: the table pass is DAC, stronger than F∅IC proper (values → tuples →
  bound, no unary cost), and stays DAC on the queue. Repeated DAC takes up to
  upper bound / smallest step steps, so it needs the tolerance rule.
- §5: one table algorithm at the root and above it. §6 with §6.1 reaches the
  per-row BC fixpoint when the normalization rows are present; `root_row`
  and the per-mode flag go.
- §5.1: the loop predates chronological conflict analysis, which rules it out
  as it does in ordinary PB conflict analysis; the remaining problem with a
  within-call fixpoint is a weak reason, not a loop. The source comments and
  the fixture header are updated to match.
- §2: blocking tables is already implemented, per member row; not stressed
  separately.
- §2: the table pass is called DAC in the code, not F∅IC (§9, step 1).

## 11. Implementation log

**Step 1** (bit-identical: regression corpus on both backends, test suite).

- `StampSet<T>` in `src/stamp.rs`, with `clear` returning whether the
  generation wrapped, for an owner that tags other state with the generation
  (the queue's stale counts). Conflict analysis's `marked`, the queue's
  membership and BC's `forcing_seen` use it; the stamp widths are unchanged
  (`u32`, `u8`, `u32`). The CLAUDE.md line is in.
- The table pass is called DAC in the code: `GroupPropagator::dac`,
  `TableGroups::dac_group`, `dac_*` scratch, `TABLE_DAC_ALPHA`, trace regions
  `table_dac` and `group_dac`, ALGORITHM.md §7.5's heading. `VacEvent::Foic` is
  still emitted after the DAC pass: it reports the bound after a preprocessing
  pass, and renaming it is an API change left for step 7, where the passes
  merge.

**Step 2.**

- `PropQueue` moves to `src/queue.rs`, over `PropId` with up to 64 levels, a
  `nonempty` bitmask and one FIFO per level. The propagation loop's two row
  queues are one queue: BC at level 0, knapsack fixing at level 2. The groups
  are not on it until step 3; until then the loop takes level 0
  (`dequeue_below(GROUP_LEVEL)`), then the groups, then the rest, which is the
  old `if` chain.
- The root closure's queue is the same type and holds only BC instances.

**Step 3.**

- `src/group.rs` becomes `src/propagator.rs`: `GroupPropagator` is
  `PropagatorKind`, `GroupIo` is `Io`, `GroupPropagators` is `Propagators`.
  A family reports `num_props` and is told its first PropId once per solve
  (`Propagators::layout`, before the first queue is built); the linear rows'
  `ROW_PROPS · nc` instances come first. `propagate` takes the PropId to run;
  `is_idle` is gone, since the engine queue is the only schedule.
- The linear rows are *not* a boxed family. They are most of the calls, and
  dispatching them by PropId range (`Propagators::is_row_prop`) keeps the
  virtual call off them; they are "family 0" in the layout only. The boxed
  kinds are the families after them.
- The table's group FIFO (`group_queue`, `queue_head`, `group_queued`) is
  replaced by engine entries at `GROUP_LEVEL`, one per group. Two details
  carry the old behaviour exactly:
  - A group is not re-enqueued while it runs (`running`): its own events land
    in the `pending` list it is walking, as when `group_queued` stayed set
    during its run.
  - `pending`, `row_pending` and `pass_start` are generation-cleared, which
    §9 had scheduled for step 4: `reset_events` no longer knows which groups
    had work, so it cannot walk them. A `pending` list is emptied lazily when
    its group first gets work in a pass (`pending_valid`).
- `apply_forcings` takes the queue rather than an enqueue closure, since every
  closure was `enqueue_bc`, and passes it to `notify_fix`.
- The VAC loop and the root closure are one `dequeue` loop each; the queue is
  cleared before `begin_pass`, which now enqueues. `dequeue_below` is gone.

**Step 4** (bit-identical: the same twelve WCSP instances).

- `WatchIndex` in `src/propagator.rs`: a CSC of `Watch { prop, data }` per
  variable, and group watches (`group_of_var` plus a CSC per group). Families
  fill it through a `Registry` at `layout`, which is now
  `layout(num_rows, num_vars)`; registering in family order makes every list
  sorted by family, so delivery is one `notify` per (list, family) run, found
  through a byte per non-row PropId (`Families::kind`).
- `PropagatorKind::notify_fix` is replaced by `register` and
  `notify(j, value, watches, queue)`. The table registers a watch on each
  member row's value indicator with the row as payload, and one group per
  cost function over its tuple indicators with the payload `TUPLE_WATCH`; its
  `notify` is the old `notify_fix` driven by the slice.
- A family delivers its own fixings to itself as it makes them, so the
  running family needs the index while the engine holds it mutably. The
  engine splits into `Families` and the index (`Propagators::split`), and
  `Io` carries `watches`; a family finds its run with `WatchIndex::run`.
- `value_rows` stays in the table: the seed patch and the DAC normalization
  row read it. The index duplicates it at 8 bytes per member row.
- No `EventMask`/`interest` yet: there is one event kind until the rc event
  of step 7, and the table filters by value and mode inside `notify`.

**Step 5** (not bit-identical; bounds equal or higher on all twelve WCSP
instances, NOTEBOOK.md "One table algorithm at the root and above it").

- `PropQueue::begin_run`/`end_run`/`is_running`: an idempotent instance is
  marked queued while it runs, so its own `enqueue` is a no-op; the engine
  wraps `propagate` in them when `PropagatorKind::idempotent(p)`. The table
  also drops its own events in `notify` (`queue.is_running(w.prop)`), so its
  delta does not grow while it walks it.
- The table's `propagate` is §6 steps 1–4 at both levels; `root_group`,
  `root_row`, `working_group`, `remove_row_tuples`, the `running` field and
  `row_pending` are gone. The delta is one list per group, rows plain and
  tuples tagged with `TUPLE_BIT`; a replayed fixing is not suppressed, so it
  lands in the delta and wakes the group. In the root closure the fixings are
  `Bound` and a support conflict is an `Undershoot` of its row.
- `notify` events: tuple at 1 → delta; tuple at 0 → wake only (the sweep
  reads it); value at 0 → delta; value at 1 → wake, root closure only.
- A full root closure (`begin_root(true)`) marks every group `pass_start` and
  reads its tuples at 1 and values at 0 off the trail.
- `RULE_TUPLE_FIXED` with `replay_tuple_fixed`. §6.1's reason is checked by a
  `debug_assert` (the reason row's other tuples are 0).
- A group without a normalization row per position is propagated row by row,
  checked at solve time only (`Solver::has_normalization_rows`), so the
  declaration API and the fuzzer's mirror are unchanged.
  `the_root_closure_revisits_a_row_…` had none; it gains them and is renamed
  `the_root_closure_fixes_the_only_tuple_left_and_its_values`.
- `PropagatorKind::check_root_closure`: in debug builds, after a root closure
  with no conflict, no unblocked member row admits a bound-consistency
  deduction. This is §9's "delete `root_row` once the closure check agrees";
  the check stays as the permanent debug assertion.
- Ticks: `TABLE_KILL_ALPHA` and `TABLE_ROOT_ALPHA` are gone;
  `TABLE_SWEEP_ALPHA` (per row swept) and `TABLE_TUPLE_ALPHA` (per value of a
  tuple at 1) are new and uncalibrated; the full root pass charges
  `TABLE_PASS_ALPHA` per tuple and row scanned.
- `zero_rows` stays as the pass-start wake list, as §6 planned; it is not
  consulted otherwise.
- A removed tuple is pushed straight onto the trail, not through `Io::push`
  and `notify_own`: it has no column, and its one watcher is the running
  group. Through the generic path the working propagation ran at 5.9 ns/tick
  (average 1.38); pushed directly, 1.6 against 1.17. A fixed value indicator
  keeps `notify_own` during the run: it wakes the other groups over the same
  variable.
- The `vac-calibrate` check §7 asked for after this step: in the band; no
  constant re-priced.

**Step 6** (not bit-identical; NOTEBOOK.md "Bound consistency split into its
two sides").

- `ROW_PROPS = 3`: `bc_prop(c, Side::Ge) = 3c`, `bc_prop(c, Side::Le) = 3c+1`,
  `knapsack_prop(c) = 3c+2`; `row_prop` returns `(c, RowPart)`. `enqueue_bc`
  enqueues the `≥` side; `cancel_bc` cancels both.
- `propagate_bounds_side(c, side)` is one idempotent scan of one side. The `≥`
  side of an equality enqueues its `≤` side after it runs; a `≤` side that
  forced something enqueues the `≥` side. An inequality has only its `≥` side.
- `bound_consistency::<SIDES>` with `SCAN_GE`, `SCAN_LE`, `SCAN_BOTH`; the
  combined knapsack step keeps its entry-state scan of both sides.
  `forcing_scan_fixpoint` and `WITHIN_ROW_FIXPOINT` are gone.
- `forcing_scan_redundant` becomes `max_side_redundant` and
  `min_side_redundant`, one per side.
- The root closure dequeues sides like any other instance. Replay of a `Bound`
  batch runs `≥` then, for an equality, `≤`: the trail does not record which
  side made the batch.
- `ca-alternating-reason-loop.lp` converges as before (5/3), now with each
  forcing's reason from its own call.
- Bounds move on the regression corpus, in both directions; re-pinned. The
  moved rows are VeriPB-certified except the three `problem` upper-bound rows,
  whose proofs exceed 12 GB. `ept-overflow.lp` (rational fixture) 22651 →
  45857/2.

**Step 7a**: row F∅IC on the queue. Bit-identical in bounds on the regression
corpus and CFN; see NOTEBOOK.md, "Row F∅IC on the propagation queue".

- `ROW_PROPS = 4`: `foic_prop(c) = 4c+3`, `RowPart::Foic`, `FOIC_LEVEL = 3`,
  `NUM_LEVELS = 4`. `enqueue_foic` schedules a row, and `PropQueue::len`
  counts what is queued.
- `foic_with_stats` drains the queue that the θ loop uses afterwards, which it
  receives together with the column index and the tolerance. `foic_pass` is
  now `foic_row`, one row's step. The public `foic` builds its own queue and
  column index and uses `DEFAULT_TOLERANCE`.
- Rounds replace sweeps. The first round is every row in index order. Each
  later round is the set of rows scheduled when the previous round ended.
  `rc_fix_scan`, `verify_dual`, `VacEvent::Foic` and `stats.foic_passes` run
  after each improving round. The budget is checked between rounds, as it was
  between sweeps.
- A step gaining more than the tolerance schedules the rows that share a
  non-fixed column with it, except itself. `F0IC_WAKE_ALPHA` is charged per
  column entry visited and is uncalibrated.
- Cycles fall 0.4–5.1% on the eight instances measured.
- On PB/MaxSAT, runs that converge under both binaries can move either way.
  The cause is order alone: later rounds run in the order rows were woken, not
  index order. A sweep emulation that solves only the woken rows reproduces
  step 6 exactly. The moved bounds that went up are VeriPB-certified (NOTEBOOK).

**Step 7b: dropped.** Before DAC went on the queue, a throwaway build ran DAC
and F∅IC alternately after F∅IC's fixpoint. On the 268 CFN instances that
load, the second DAC pass applied zero steps. At the root without an upper
bound, one DAC pass followed by F∅IC is already the joint fixpoint, so waking
DAC on reduced-cost events would only add overhead. In step 7c, DAC reruns
only for the groups over variables that bound consistency fixes. See
NOTEBOOK.md, "Does DAC gain from a second round after F∅IC?".

**Step 7c**: the root closure and F∅IC to a joint fixpoint, with an upper
bound. See NOTEBOOK.md, "Bound consistency and F∅IC to a joint fixpoint".

- Not one queue with bound consistency at a cheaper level, as §2 planned.
  After each F∅IC drain, if F∅IC's steps fixed new columns by reduced cost,
  `prepare_pass` extends the closure with them. It already prices the forced
  literals, logs them for the certificate under the new fixed prefix, and
  refolds geometrically. Every new closure literal schedules F∅IC on the rows
  over its column, and the drain resumes (`foic_with_stats` with
  `schedule_all = false`). This is the alternation BC → F∅IC → BC … of §2,
  closed. The proof log's prefix-tagged BC log needs no change, and the
  proof-log tests pass.
- DAC is not rerun. On the instances tested no round forced a literal in a
  table's scope, since no round ran on a table instance at all.
- `root_closure_rounds` counts the extensions (`SolveStats`, JSON).
- Inert on everything measured. On the regression corpus's upper-bound rows,
  one round runs on five rows and applies no step. On all 268 loadable CFN
  instances with `--wcsp-ub`, no round runs.

**Step 8**: the binary propagator (§6.2). Not bit-identical. See NOTEBOOK.md,
"A binary propagator for arity-2 tables".

- `TableGroups::build` takes `binary`, and `group_binary` marks the groups of
  arity 2. The switch is `Solver::set_binary_tables` (`--no-binary-tables`),
  per model rather than per function. The declaration guarantees that no other
  constraint reads a group's tuple indicators, so no group needs its derived
  zeros materialized yet.
- Per entry: `entry_var` (the tuple indicator) and `entry_other_row` (the row of
  the tuple's value at the other position). The residue stays an entry of row
  `(u,a)`, which indexes the other value in one load.
- `run_binary` above the root does step 1, then one sweep with `bin_live`.
  There is no step 2 or §6.1, and `notify` records no row for a binary group.
  The rule is `RULE_BIN_SUPPORT` (conflict: `GroupExplained`), with
  `replay_bin_support` and `explain_bin_support`. `replay_remove` does nothing
  on a binary group above the root.
- Ticks: `TABLE_BIN_SWEEP_ALPHA`, `TABLE_BIN_SUPPORT_ALPHA` and
  `TABLE_BIN_EXPLAIN_ALPHA`, uncalibrated.
- Cycles fall 1–48% on CELAR and SPOT5 at the same bounds. Every
  budget-limited CELAR bound rises.

## 12. Explanations as covering problems, and reason payloads

Agreed after step 8. Implemented with the steps of §12.7, measured in
NOTEBOOK.md ("Covering explanations, derived liveness at every arity, reason
payloads"). The cover is an option (`--table-cover`); derived liveness at every
arity is the default. Two changes:

- **§12.1:** reasons that carry a family's own annotation, with no central list
  of rules.
- **§12.2–12.6:** explanations built as a weighted covering of the pivot row's
  tuples. This one mechanism serves binary tables, larger tables and
  alldifferent.

### 12.1 Reason payloads

A trail reason is `Propagated { constraint, kind, antecedent_end }`. A family's
fixing has kind `Group { rule: u8 }` or `GroupExplained { rule: u8 }`. `rule`
is already the family's own tag, returned to it by `replay` and `explain`. So
adding a family adds no variant, but a `u8` and a row are all the family can
record. That suffices for a table, whose explanation can be recomputed from the
row and the trail. It does not for alldifferent, whose explanation depends on
a Hall set or on the matching at the time of the fixing. Recomputing those at
analysis time costs more and need not give the same set.

The change:

- `Group` and `GroupExplained` merge into one kind, `Family { rule: u8,
  data: u32 }`. Whether the row alone implies the fixing is the family's
  business, answered by `explain`, and is not encoded centrally.
- `data` is opaque to the engine. A family that needs more than the row appends
  an annotation to an arena it owns (rows, a Hall set, anything) and stores the
  index. A family that needs nothing leaves it unused.
- The arena lives for one pass and is cleared in O(1) at `begin_pass`, like the
  other generation-cleared state (§4). Replay makes the fixing again and
  records a new annotation.
- Cost: `reason[j]` grows from about 12 to about 16 bytes per variable, plus
  one append per annotated fixing. No boxing.

### 12.2 What an explanation must do

Conflict analysis resolves a pivot `x_{k,a}`, fixed to 0 because the row `R_{k,a}`
has no live tuple left:

    R_{k,a}:  Σ_{t : t_k = a} y_t − x_{k,a} = 0

The direction holds `x_{k,a}` with a coefficient `c > 0`. The explanation first
adds `c · R_{k,a}`, which cancels the pivot and puts `+c` on every tuple of the
row. Call `d_t` the coefficient of `y_t` after that (it is `c` plus whatever `y_t`
had before). The rows added next must leave no positive coefficient on a tuple
that is not itself a fact the analysis may keep. The facts it may keep are:

- a tuple dead by a seed or by the root closure (`y_t` = 0 on the trail below
  the pass's propagation, or behind the wall);
- a value indicator fixed to 0 before the pivot's cutoff, which the analysis
  keeps or resolves in turn.

Every other tuple of `R_{k,a}` is dead only because some other position `j` of
it has its value removed: `x_{j,t_j} = 0`, fixed above the wall, before the
cutoff, through an unblocked row. Call that set of removed values the tuple's
**killers**:

    K(t) = { (j, t_j) : j ≠ k, x_{j,t_j} = 0 before the cutoff, above the wall,
                        row (j, t_j) not blocked }

Every such tuple has at least one killer. Otherwise it was live, and `x_{k,a}`
would not have been removed.

Subtracting `w · R_{j,b}` moves `w` of charge from the tuples of `R_{j,b}` onto
`x_{j,b}`. The row contains `−x_{j,b}`, so `x_{j,b}` gains `+w`, and every tuple
with `t_j = b` loses `w`. The explanation is a choice of killer rows `S` and
weights `w_r ≥ 0` such that every tuple that needs cancelling is covered:

    for each tuple t of R_{k,a} with d_t > 0 that is not dead by seed or root:
        Σ_{r ∈ S, r ∈ K(t)} w_r  ≥  d_t

This is a weighted covering problem. For weights all equal it is a hitting set,
which for arity 3 (two killers per tuple at most) is vertex cover.

### 12.3 What to minimize

Two things cost, and both come from over-covering:

- **Surplus.** A tuple covered with more than `d_t` ends at a negative
  coefficient. So do the tuples of each chosen row outside `R_{k,a}`, those
  with `t_k ≠ a`: they receive `−w_r` whatever the choice. That part belongs to
  the resolution itself, and resolving `x_{j,b}` through its own reason puts it
  back. The surplus *inside* `R_{k,a}` is waste. ALGORITHM.md §7.5 and
  NOTEBOOK.md ("Table propagation for WCSP cost functions") record the cost:
  surplus weight on tuples cut the step to almost nothing.
- **Rows.** Each row in `S` charges one more value indicator `x_{j,b}`. The
  analysis then resolves that literal through its own reason, or keeps it in
  the conflict. Fewer rows mean a shorter analysis and a smaller combination.

### 12.4 A worked example

A ternary cost function over `(u, v, w)`. The pivot is `x_{u,a}`, with
`v ∈ {0,1,2}` and `w ∈ {0,1,2}`. Write the tuples of `R_{u,a}` by their
`(v, w)` values: `00, 01, …, 22`. Four removals, in trail order, and then the
pivot:

| trail position | fixing |
|---:|---|
| 3 | `x_{v,0} = 0` |
| 5 | `x_{w,0} = 0` |
| 6 | `x_{w,1} = 0` |
| 8 | `x_{v,1} = 0` |
| 9 | `x_{u,a} = 0`, no live tuple left |

Tuples `02` and `22` are dead by their seeds (`rc1 ≥ θ`). Take `c = 1` and no
earlier charge on the tuples, so `d_t = 1` for each. The killers:

| tuple | killers `K(t)` | first killer on the trail |
|---|---|---|
| 00 | v0, w0 | v0 (3) |
| 01 | v0, w1 | v0 (3) |
| 02 | — (seed) | — |
| 10 | w0, v1 | w0 (5) |
| 11 | w1, v1 | w1 (6) |
| 12 | v1 | v1 (8) |
| 20 | w0 | w0 (5) |
| 21 | w1 | w1 (6) |
| 22 | — (seed) | — |

Each killer row covers these tuples of `R_{u,a}`:

    R_{v,0} ∋ 00, 01, 02      R_{w,0} ∋ 00, 10, 20
    R_{v,1} ∋ 10, 11, 12      R_{w,1} ∋ 01, 11, 21

**Today's explanation (`explain_support`).** A tuple removed on the trail
records the row that removed it, and that is the row of its first killer. The
function walks the tuples in row order and cancels each one still positive with
its recorded row, reading coefficients as the direction stands:

| step | tuple | coefficient before | row subtracted | effect inside `R_{u,a}` |
|---:|---|---:|---|---|
| 1 | 00 | 1 | `R_{v,0}` | 00, 01, 02 → 0 |
| 2 | 01 | 0 | — | already cancelled |
| 3 | 10 | 1 | `R_{w,0}` | 10, 20 → 0; 00 → −1 |
| 4 | 11 | 1 | `R_{w,1}` | 11, 21 → 0; 01 → −1 |
| 5 | 12 | 1 | `R_{v,1}` | 12 → 0; 10, 11 → −1 |
| 6 | 20, 21 | 0 | — | already cancelled |

The result uses four rows, charges `x_{v,0}`, `x_{w,0}`, `x_{w,1}` and
`x_{v,1}`, and leaves a surplus of −1 on `00`, `01`, `10` and `11`.

**The minimum cover.** Tuples `12`, `20` and `21` have one killer each, so `v1`,
`w0` and `w1` are forced. Those three rows already cover `00` (by `w0`) and `01`
(by `w1`), so `v0` is not needed:

    S = { R_{w,0}, R_{w,1}, R_{v,1} },  each with weight 1

| tuple | 00 | 01 | 10 | 11 | 12 | 20 | 21 |
|---|---:|---:|---:|---:|---:|---:|---:|
| covered by | w0 | w1 | w0, v1 | w1, v1 | v1 | w0 | w1 |
| final coefficient | 0 | 0 | −1 | −1 | 0 | 0 | 0 |

The result uses three rows. `x_{v,0}` is not charged, so the analysis never
resolves it. The surplus is −1 on `10` and `11` only. That surplus is
unavoidable: `v1` and `w0` are both forced and both cover `10`.

**The unweighted 2-approximation** (for an uncovered tuple, add all its
killers) walks in row order. `00` is uncovered, so it adds `v0` and `w0`. `11`
is uncovered, so it adds `w1` and `v1`. That is four rows, the same set as
today's. The order matters more than the approximation bound here.

### 12.5 A greedy that finds it

The heuristic that finds the minimum above, with weights:

1. **Forced rows first.** For each tuple with one killer, raise that row's
   weight to at least the tuple's `d_t`.
2. **Then the rest, against the direction as it stands.** Walk the remaining
   tuples. A tuple whose coefficient is already ≤ 0 is covered. Otherwise add
   its remaining coefficient to one of its killers:
   - prefer a row already in `S`;
   - otherwise take the killer that covers the most tuples still positive.
3. Tuples dead by seed or root are never covered. They stay in the combination
   as literals the analysis keeps, as today.

The weights come out of the walk: a row's weight is the largest remaining
coefficient it was asked to cancel. Step 1 before step 2 is what beats the
first-killer rule in the example. On a sparse instance each killer covers one
or two tuples of the row, and the walk is linear in the row.

**Today's behaviour, reproduced.** For every tuple, take its earliest killer
(by trail position) as its only candidate, and cancel in row order. That is
exactly what `explain_support` does now, without the tuples on the trail. It is
the baseline for measuring the heuristic.

An exact minimum is a small integer program per explanation. It is worth
running offline once, to see how far the greedy is from it, but not in the
solver.

### 12.6 Special cases

- **Arity 2 (the binary propagator, step 8).** A tuple `(a,b)` of `R_{u,a}` has
  one killer, `(v,b)`, and `R_{v,b}` contains one tuple of `R_{u,a}`. Every row
  is forced and nothing can be over-covered, so `BIN_SUPPORT` is the covering
  explanation with no choice left.
- **Arity r.** A tuple has up to `r − 1` killers. The walk is unchanged.
  Liveness above the root is derived from `r − 1` value indicators per tuple
  (end of §6.2), and the tuples need not be on the trail at all.
- **Tuples on the trail** (a group that another constraint observes). The
  covering is computed the same way, from the value indicators. The trail's
  record of which row removed a tuple is then just one candidate, the one the
  earliest-killer rule picks.
- **alldifferent.** No single row implies the fixing. The explanation is the
  combination of the normalization rows of a Hall set and the value rows of its
  values, and only the propagator knows the Hall set. It is recorded in the
  arena of §12.1 when the propagator fixes the variable, and read back in
  `explain`.

### 12.7 Order of work

1. The covering explanation for the general table, with tuples still on the
   trail. Compare the earliest-killer rule (bit-identical to today) against the
   greedy of §12.5, on Pedigree and SPOT5: bounds, iterations and cycles. This
   measures explanation quality alone.
2. Derive liveness at arity 3, which removes the trail cost measured on
   Pedigree (NOTEBOOK.md, "Ternary tables: the refactored layer against the old
   table"). Materialize the zeros only for the groups another constraint
   observes.
3. Reason payloads (§12.1). They are independent of steps 1 and 2, and needed
   before alldifferent.
