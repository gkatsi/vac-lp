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
changed virtual status after an average projection. This result motivates the
persistent-trail idea in `PERF_FINDINGS.md`.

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

The current reason does not retain the propagation kind or forcing price. That
is deliberate scope control, not an assertion that the two kinds of
justification are identical. If later proof logging or validation needs the
full knapsack justification, the reason representation must be extended with
the actual price used for that fixing.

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

- Whether retaining the propagation kind improves diagnostics enough to justify
  the extra reason state.
- Whether a full knapsack forcing certificate is needed for future proof
  logging.
- Whether other nonzero but harmless post-cutoff coefficients can safely be
  retained. The current implementation intentionally accepts only exact zero,
  which keeps the single-pass invariant straightforward.
