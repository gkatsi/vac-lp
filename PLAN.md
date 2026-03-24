# VAC-LP: Virtual Arc Consistency LP Solver — Design Plan

## 1. Overview

A Rust library (with C++ interop via `cxx`) that computes feasible dual
solutions for 0/1 linear programs with integer coefficients. The solving
algorithm is a variant of Virtual Arc Consistency (VAC) specialized for
linear constraints, using CDCL-style conflict analysis to extract
improving directions.

The solver is **not** a general-purpose LP solver. It targets LP
relaxations of integer programs arising in MaxSAT, WCSP, and similar
combinatorial optimization contexts. It sacrifices optimality for speed
and accuracy: the dual solution is always feasible, but may not be
optimal.

### Key properties

- **Input**: 0/1 LP with integer coefficients, objective, and RHS.
  Inequalities are internally converted to equalities with
  non-negative slack variables. Equality constraints are first-class.
- **Output**: A feasible dual solution (one multiplier per constraint),
  a lower bound (δ_∅), reduced costs for all variables, and the dual
  bound (δ_∅ plus the sum of minimum reduced costs, though with node
  consistency these are zero, so the dual bound equals δ_∅).
- **Arithmetic**: Exact rationals via `num_rational::Ratio<i64>`, with
  conservative rounding on overflow. A rounding-zero flag mechanism
  guarantees progress.
- **Incrementality**: Three incremental operations: `add_constraint`
  and `decompose_slack` guarantee warm start; `modify_constraint`
  does best-effort warm start (keeps current dual if feasible,
  resets affected state otherwise). All rebuild the sparse matrix
  indices (§4.1), which is O(nnz).
- **Performance**: Sparse data structures, compile-time tick costs for
  deterministic time budgets, optional perfetto tracing.
- **Interop**: Usable as a Rust library, a C++ library (via `cxx`), or
  a standalone binary.

### References

- Cooper et al., "Soft arc consistency revisited", AIJ 174 (2010)
  449–478. Defines VAC and the theta optimization (VAC_ε). **[VAC
  paper]**
- Montalbano, de Givry, Katsirelos, "Multiple-choice knapsack
  constraint in graphical models", CPAIOR 2022. Defines F∅IC for PB
  constraints, knapsack LP solving, and EPTs for linear constraints.
  **[MCKP paper]**
- Montalbano, de Givry, Katsirelos, "Virtual Arc Consistency for
  Linear Constraints in Cost Function Networks". *ICTAI* 2025 — VAC
  for linear constraints with a slightly more complicated
  algorithm. **[VAC-Lin paper]**
- Dlask & Werner, "Bounding linear programs by constraint
  propagation", CP 2020. BCA generalization of VAC for arbitrary LPs.
  **[DW paper]**

## 2. Algorithm

### 2.1 Problem representation

**Input LP** (minimization):

```
min  Σ_j  obj_j × x_j
s.t. Σ_j  a_{ij} × x_j  ≥  b_i     (inequality constraints)
     Σ_j  a_{ij} × x_j  =  b_i     (equality constraints)
     x_j ∈ {0, 1}                    (integrality, relaxed to [0,1])
```

All `obj_j`, `a_{ij}`, `b_i` are integers.

**Internal form** (after reformulation): Every inequality `Σ a_j x_j ≥
b` is converted to an equality `Σ a_j x_j - s_i = b` where `s_i ≥ 0`
is a continuous slack variable. The slack appears in exactly one
constraint with coefficient -1.

**State**:

- `rc[j][0]`, `rc[j][1]`: reduced cost of 0/1 variable `x_j` taking
  value 0 or 1. Node consistency invariant: `min(rc[j][0], rc[j][1])
  = 0`.
- `rc_slack[i]`: dual multiplier for constraint `i`. Dense, indexed
  by ConstraintId. Starts at 0, accumulates through EPTs. For
  inequality constraints: equals the reduced cost of the slack
  variable `s_i`, always ≥ 0. For equality constraints: tracks the
  accumulated resolution weight (can be any sign, no non-negativity
  requirement). See §2.4 for how resolution updates these.
- `δ_∅`: global lower bound (rational). The dual objective value.
- `rounding_zero[j]`: flag indicating this variable's rc should be
  treated as 0 due to arithmetic precision limits (see §3.2).
- `rounding_zero_slack[i]`: flag indicating this inequality slack's
  rc is a bottleneck at the current θ level (see §2.5).

The **equivalence invariant** — for any feasible assignment `x`:

```
original_objective(x) = δ_∅ + Σ_j [rc[j][0]×(1-x_j) + rc[j][1]×x_j]
                              + Σ_{ineq i} rc_slack[i] × s_i(x)
```

where `s_i(x) = Σ_j a_{ij} x_j - b_i ≥ 0` for inequality constraints.
For equality constraints, `rc_slack[i]` contributes via the dual:
`rc_slack[i] × (Σ_j a_{ij} x_j - b_i) = 0` for any feasible `x`
(the constraint holds with equality), so equality multipliers do not
affect the invariant but are tracked for API output. Maintained by all
EPTs.

**Notation vs implementation**: The algorithm sections use the
two-valued notation `rc[j][0]`, `rc[j][1]` for clarity. The
implementation stores a single signed value per variable (§4.3):
`rc[j] = rc[j][0] - rc[j][1]`. The mapping: `rc[j][0] = max(rc[j],
0)`, `rc[j][1] = max(-rc[j], 0)`. Updates and comparisons translate
directly (see §4.3).

### 2.2 VAC loop with theta schedule

The outer loop implements the VAC_ε heuristic from [VAC paper, §11.1].

```
// Auto theta: max over all j of max(rc[j][0], rc[j][1]), which after
// initialization equals max(obj_j). User can override via config.
θ ← initial_theta
ε ← configured minimum threshold  // default: 1/1000000

while θ ≥ ε and budget_remaining:
    improved ← false
    while budget_remaining:
        // Phase 1: Virtual phase — build Bool_θ(P)
        clear trail
        for each 0/1 variable j:
            if rc[j][0] ≥ θ and not rounding_zero[j]:
                fix x_j = 1 (the zero-rc value), push onto trail as decision
            else if rc[j][1] ≥ θ and not rounding_zero[j]:
                fix x_j = 0, push onto trail as decision
            // else: both rc < θ, or flagged → variable stays free

        // Phase 2: Propagate
        // Initialize queue: enqueue all constraints containing at
        // least one fixed variable.
        result ← propagate()  // returns Conflict(constraint_id) or Consistent

        if result == Consistent:
            break  // VAC-consistent at this θ

        // Phase 3: Conflict analysis
        (direction, rhs) ← analyze_conflict(result.constraint_id)

        // Phase 4: Compute step size and apply
        k ← compute_k(direction)

        if k == 0:  // due to rounding
            mark bottleneck variables as rounding_zero
            continue

        apply_epts(direction, k)
        δ_∅ ← δ_∅ + k × rhs
        improved ← true

    if not improved:
        θ ← θ / 2
        reset all rounding_zero flags
```

### 2.3 Propagation

Propagation processes constraints from a FIFO queue. For each equality
constraint `C: Σ a_j x_j - s = b`:

**Step 1: Substitute fixed variables.** Compute the residual:

```
residual = b - Σ_{fixed j} a_j × fixed_value(x_j)
```

The constraint over free variables becomes `Σ_{free j} a_j x_j - s =
residual`.

**Step 2: Basic feasibility check.** Compute bounds on the LHS over
free variables:

```
LHS_max = Σ_{free j} max(a_j, 0)
LHS_min = Σ_{free j} min(a_j, 0)
```

- If `LHS_max < residual`: the free variables cannot reach the RHS
  even without the slack → **conflict** (type: undershoot).
- If `LHS_min > residual`:
  - For inequality constraints (has slack): the slack absorbs the
    excess (`s > 0`). No conflict.
  - For equality constraints (no slack): the free variables overshoot
    the RHS → **conflict** (type: overshoot).
- For each free variable `x_j`:
  - If `a_j > 0` and `LHS_max - a_j < residual`: removing `x_j`'s
    positive contribution makes the LHS too small → **force**
    `x_j = 1`.
  - If `a_j < 0` and `LHS_max + a_j < residual` (equivalently,
    `LHS_max - max(a_j, 0) + a_j < residual`): including `x_j`'s
    negative contribution makes the LHS too small → **force**
    `x_j = 0`.
  - For equality constraints, symmetric overshoot forcing:
    if `a_j > 0` and `LHS_min + a_j > residual` → force `x_j = 0`;
    if `a_j < 0` and `LHS_min - a_j > residual` → force `x_j = 1`.
  - Each forcing pushes onto trail with reason `C` and enqueues
    `x_j`'s other constraints.
  - If forcing contradicts an existing trail assignment (variable
    already fixed to the opposite value), this is a **conflict**.

**Step 3: Knapsack LP propagation.** Solve the continuous knapsack LP
over the free variables (and the slack, for inequality constraints):

For **inequality** constraints (has slack):
```
min  Σ_{free j} (rc[j][1] - rc[j][0]) × x_j  +  rc_slack[i] × s
s.t. Σ_{free j} a_j × x_j - s = residual
     0 ≤ x_j ≤ 1,  s ≥ 0
```

For **equality** constraints (no slack):
```
min  Σ_{free j} (rc[j][1] - rc[j][0]) × x_j
s.t. Σ_{free j} a_j × x_j = residual
     0 ≤ x_j ≤ 1
```

The equality case is equivalent to setting `rc_slack = +∞` in the
knapsack algorithm (§2.8): the slack "price" is infinite, so all
excess must be absorbed by the 0/1 variables. The dual multiplier
for the constraint is unconstrained in sign.

Each variable has its own reduced cost. For inequality constraints,
the slack is just another variable in the LP with cost `rc_slack[i]`
and coefficient -1.

The knapsack LP is solved by sorting variables by cost/coefficient
ratio and packing greedily (see §2.8). The dual solution gives a
multiplier for the constraint and per-variable reduced costs.

Variables with positive knapsack-rc are forced to 0; variables with
negative knapsack-rc are forced to 1. Each forcing is pushed onto the
trail with reason `C` (the constraint itself — no additional state
needs to be stored since conflict analysis uses the constraint
directly).

**Enqueuing**: When a variable is forced, all constraints containing
that variable (except the current one) are added to the propagation
queue. (Future work: investigate PB solver techniques for watch
literals and counters to reduce the number of constraint visits.)

### 2.3a F∅IC preprocessing

Before starting the VAC theta loop, we enforce Full ∅-Inverse
Consistency (F∅IC) as a preprocessing step. F∅IC applies the knapsack
LP propagator (§2.3, Step 3) to each constraint independently and
shifts reduced costs to the lower bound.

F∅IC is equivalent to running VAC with a single constraint: for each
constraint, solve the knapsack LP over all variables (none fixed),
then apply the resulting EPT. This is simpler and faster than full
VAC because there is no virtual phase, no trail, and no conflict
analysis — just one knapsack solve per constraint, repeated until no
constraint improves.

```
repeat:
    improved ← false
    for each constraint C:
        solve knapsack LP for C with current rc values
        if knapsack dual multiplier ≠ rc_slack[C]:
            apply EPT: shift reduced costs and update δ_∅
            improved ← true
until not improved
```

F∅IC has two advantages: (1) it may increase the lower bound more
quickly than full VAC for "easy" constraints, and (2) it ensures we
never get trivial single-constraint conflicts during VAC, since each
constraint is already individually consistent.

**Convergence**: F∅IC converges in finite iterations because each EPT
strictly increases `δ_∅`, which is bounded above by the LP optimum.
In practice, convergence is fast (typically 2–3 passes). The tick
budget (§6) applies to F∅IC iterations as well.

### 2.4 Conflict analysis

When propagation detects a conflict at constraint `C`, we extract an
improving direction using CDCL-style analysis.

**Direction representation**: A direction is a linear equality over
0/1 variables and slack variables:

```
Σ_j c_j × x_j  +  Σ_i d_i × s_i  =  R
```

The direction is derived entirely from constraint equalities and the
identity `x_j + (1-x_j) = 1`, so it holds with equality for any
feasible solution. The variable-form coefficient `c_j` can be
positive, negative, or zero. The implicit literal interpretation:
- `c_j > 0`: literal `x_{j=1}` is "active" with coefficient `c_j`
- `c_j < 0`: literal `x_{j=0}` is "active" with coefficient `|c_j|`

The step size computation (§2.5) charges the active literal's rc,
so we need to ensure that the active literal has sufficient rc. This
is maintained by complement substitution during analysis (see below).

**Algorithm**:

```
// Initial direction from conflicting constraint C (as equality).
// For undershoot conflicts (LHS_max < residual): use C as-is.
// For overshoot conflicts on equalities (LHS_min > residual):
//   negate the constraint (multiply by -1).
σ ← +1 if undershoot conflict, -1 if overshoot conflict
for each variable j in C:
    c_j ← σ × a_{C,j}
if C is inequality:
    d_C ← σ × (-1)     // slack coefficient
else:  // C is equality
    eq_weight[C] ← σ    // track C's own dual contribution
R ← σ × b_C

// Phase 1: Resolve trail variables with insufficient rc.
while exists variable j with |c_j| > 0 and rc on the active side < θ
      and not rounding_zero[j] and j is on the trail:

    (j) ← latest_in_trail(qualifying variables in direction)
    active_val ← 1 if c_j > 0, else 0
    // active_val is the value whose literal has positive coefficient

    if trail_reason[j] == Decision:
        // Complement substitution: x_j = 1 - (1-x_j).
        // This adds c_j × (x_j + (1-x_j) - 1) = 0 to the direction,
        // negating c_j and adjusting R.
        R -= c_j
        c_j ← -c_j
        // Now the active literal flips; rc on new active side is ≥ θ.
        continue

    // Propagated: resolve against explaining constraint E.
    E ← trail_reason[j].constraint
    // E is the equality: Σ_k a_{E,k} × x_k [- s_E] = b_E.
    // Multiply E by λ = -c_j / a_{E,j} and add to direction.
    // This eliminates x_j: c_j + λ × a_{E,j} = 0.
    λ ← -c_j / a_{E,j}
    for each variable k in E (k ≠ j):
        c_k ← c_k + λ × a_{E,k}
    c_j ← 0
    if E is inequality:
        d_E ← d_E + λ × (-1)  // slack of E has coefficient -1
    else:  // E is equality (no slack)
        eq_weight[E] ← eq_weight[E] + λ  // dual weight for equality E
    R ← R + λ × b_E
```

Resolution is simply adding `λ` times an equality constraint to the
direction. Since equalities hold with equality for all feasible
solutions, the direction remains a valid equality. The multiplier
`λ = -c_j / a_{E,j}` is the signed dual multiplier contribution for
constraint E — no need to think about "≥ direction" vs "≤ direction".

**Complement substitution** (for wrong-orientation decisions): This
occurs when a decision variable's active literal has zero rc. For
example: `x_j` was fixed to 1 by the virtual phase (meaning
`rc[j][0] ≥ θ`, `rc[j][1] = 0`), and the direction has `c_j > 0`
(active literal `x_{j=1}`, which has `rc[j][1] = 0 < θ`). After
resolution against other constraints, a variable can end up with a
coefficient sign that doesn't match the decision's orientation.
The substitution `x_j = 1 - (1-x_j)` negates `c_j`, flipping the
active literal to the side with `rc ≥ θ`. This is equivalent to
adding `c_j × (x_j + (1-x_j) - 1) = 0` to the direction, which
preserves the equality property.

**Strengthening**: In the variable form, `strengthen()` is a no-op.
There is a single coefficient `c_j` per variable, so the "two
literals with positive coefficient" situation from the literal form
cannot arise. The net effect is already captured by `c_j`.

**Termination**: The loop terminates when every variable with non-zero
`c_j` that is on the trail satisfies one of:
1. `rc` on the charged side is `≥ θ` (right-orientation decision or
   resolved via complement substitution). "Charged side": if `c_j > 0`,
   the EPT decreases `rc[j][1]`; if `c_j < 0`, it decreases `rc[j][0]`.
2. Variable is flagged as `rounding_zero`.

Free variables (not on trail) remain in the direction regardless of
their rc — they are handled by the step size computation (§2.5),
which treats the direction as a constraint and enforces F∅IC on it.

Inequality slacks with `d_i > 0` impose a hard constraint on the step
size (§2.5) but are not resolved.

### 2.5 Step size computation and EPT application

Given the final direction in variable form `Σ c_j × x_j + Σ d_i ×
s_i = R`:

**Key insight**: The direction is itself a constraint. We enforce
F∅IC on it: solve the knapsack LP for the direction with the current
reduced costs to find the optimal step size `k` (= the dual
multiplier of the direction constraint). This naturally handles
variables with zero or small rc by trading their projection cost
against the bound increase from R.

**Step size via knapsack LP on the direction**:

Solve the continuous knapsack LP:

```
max  k × R - Σ_j projection_cost_j(k) + Σ_j projection_gain_j(k)
s.t. k × d_i ≤ rc_slack[i]   for each inequality slack with d_i > 0
     k ≥ 0
```

where the per-variable projection terms are:

- If `c_j > 0`: cost = `max(0, k × c_j - rc[j][1])`, gain = 0.
  Breakpoint at `k = rc[j][1] / c_j`: below it, no cost; above it,
  slope decreases by `c_j`.
- If `c_j < 0`: cost = 0, gain = `min(rc[j][0], k × |c_j|)`.
  Breakpoint at `k = rc[j][0] / |c_j|`: below it, slope increases
  by `|c_j|`; above it, gain is capped (no further slope change).

The net bound increase `Δδ_∅(k)` is piecewise linear. Its slope
starts at `R + Σ_{c_j < 0} |c_j|` (the `c_j < 0` variables
contribute gain at rate `|c_j|` initially). The slope decreases by
`|c_j|` at breakpoint `rc[j][0] / |c_j|` for each `c_j < 0`
variable (gain caps out), and decreases by `c_j` at breakpoint
`rc[j][1] / c_j` for each `c_j > 0` variable (cost kicks in).

This is solved by the same greedy scan as §2.8: collect all
breakpoints (both types), sort by k-value, scan in order, stop when
the slope goes non-positive or a slack constraint is hit. If the
slope remains positive after all breakpoints and no slack constraint
bounds k, then k is limited only by the slack constraints `k ≤
rc_slack[i] / d_i` for `d_i > 0`. If no such constraint exists
(all slacks are from equality constraints or have `d_i ≤ 0`), k is
unbounded — the dual objective can increase without limit, which
means the primal LP is infeasible. This is not unexpected: in a
branch-and-bound context, adding bound constraints can make the LP
relaxation infeasible. The solver should detect this case (unbounded
step size) and return `StopReason::Infeasible` immediately, with
`δ_∅ = +∞`.

The hard constraints from inequality slacks (`k ≤ rc_slack[i] / d_i`
for `d_i > 0`) impose an upper bound on k. Equality constraint
slacks are unconstrained (no non-negativity requirement).

**Example**: Direction `10x + 10y + z - s = 10`, with `rc[x][1] =
rc[y][1] = 5`, `rc[z] = 0`:

- Breakpoints: `z` at `k = 0`, `x` at `k = 1/2`, `y` at `k = 1/2`
- Slope at `k = 0`: `R = 10`; after z's breakpoint: `10 - 1 = 9`
- Slope after x, y breakpoints: `9 - 10 - 10 = -11`
- Optimal k = 1/2. Net: `1/2 × 10 - 1/2 × 1 = 9/2`.
- Without this optimization (old min-ratio): k = 0, no progress.

**EPT update**:

```
for each 0/1 variable j in direction:
    rc[j][1] -= k × c_j
    // rc[j][1] may go negative — projection fixes it below.
for each inequality slack i in direction:
    rc_slack[i] -= k × d_i
for each equality constraint i with eq_weight[i] ≠ 0:
    rc_slack[i] += k × eq_weight[i]  // accumulate dual multiplier
    // Note: sign differs from inequality slacks above because
    // eq_weight tracks the net resolution multiplier (the dual
    // contribution from resolving against this equality), whereas
    // d_i is the slack's coefficient in the direction (involving
    // the -1 slack coefficient).
δ_∅ += k × R
```

**Node consistency projection**: After the EPT, restore
`min(rc[j][0], rc[j][1]) = 0` for all variables:

```
for each 0/1 variable j where min(rc[j][0], rc[j][1]) ≠ 0:
    shift = min(rc[j][0], rc[j][1])
    rc[j][0] -= shift
    rc[j][1] -= shift
    δ_∅ += shift
```

When `shift > 0` (both sides positive, from `c_j < 0` variables),
this gives additional bound increase. When `shift < 0` (one side
negative, from `c_j > 0` variables that exceeded their rc), this
restores dual feasibility at the cost of reducing `δ_∅`. The net
effect was already accounted for in the knapsack-optimal k.

**Slack feasibility**: For inequality constraints, `rc_slack[i] ≥ 0`
is enforced by the hard constraint `k × d_i ≤ rc_slack[i]`. For
equality constraints, `rc_slack[i]` is unconstrained.

**Rounding-zero handling**: If the optimal `k` from the knapsack is 0
(or rounds to 0 due to precision), there are two possible causes:

1. **Slack bottleneck**: An inequality slack with `rc_slack[i] = 0`
   and `d_i > 0`. Handle by setting `rounding_zero_slack[i] = true`.
   In future iterations at this θ level, directions with `d_i > 0`
   for a frozen slack have their k capped by that slack; if this
   forces k = 0, the direction is discarded.

2. **Variable bottleneck**: Free variables (not on the trail) with
   `c_j > 0` and `rc[j][1] = 0` create breakpoints at k = 0 that
   reduce the initial slope. If the slope at k = 0 (after all
   zero-breakpoints) is non-positive, k = 0 is optimal. In this case,
   the direction is discarded — it cannot yield progress. The inner
   loop continues, and the next conflict will produce a different
   direction (because the virtual phase is deterministic but
   propagation may vary).

When θ decreases, all `rounding_zero` and `rounding_zero_slack` flags
are reset.

Note: the rounding-zero mechanism for 0/1 variables (`rounding_zero[j]`)
is still needed in the virtual phase (§2.2) — it prevents variables
with small rc from being fixed and generating conflicts that cannot
lead to progress.

This guarantees progress: either the knapsack finds k > 0 (net bound
increase), or a bottleneck is identified (slack flagged or direction
discarded). Since the number of slacks is finite, the inner loop at
each θ level terminates.

### 2.6 Proof of correctness of the EPT

**Claim**: The update in §2.5 maintains the equivalence invariant and
increases the lower bound by `k × R`.

**Proof sketch**:

The direction `D: Σ c_j × x_j + Σ d_i × s_i = R` is a linear
combination of constraint equalities `(Σ a_{ij} x_j - s_i = b_i)`
and the variable identities `(x_j + (1-x_j) = 1)`. All of these
hold with equality for any feasible solution.

1. **The direction is an equality for all feasible solutions**.
   Each resolution step adds `λ × (equality)` to the direction;
   each complement substitution adds `c_j × (x_j + (1-x_j) - 1)
   = 0`. Since `0 + 0 = 0`, the direction holds with equality.

2. **Equivalence is preserved**: The EPT subtracts `k × D` from
   the per-variable/slack costs and adds `k × R` to `δ_∅`. For
   any feasible `x`:

   ```
   Δval(x) = -k × (Σ c_j × x_j + Σ d_i × s_i) + k × R
            = -k × (R - R) = 0
   ```

   since `D` holds with equality. □

3. **Dual feasibility is maintained**: For 0/1 variables, the raw EPT
   may make `rc[j][1]` negative, but node consistency projection
   (§2.5) restores `min(rc[0], rc[1]) = 0` and both `≥ 0`. For
   inequality slacks, `rc_slack[i] ≥ 0` is enforced by the hard
   constraint on k (§2.5).

4. **R > 0**: The direction `D` evaluates to `R` for any feasible
   solution (since it is a linear combination of equalities). At
   the virtual assignment `x^v` (which is infeasible), `D` evaluates
   to some value `V`. The conflict means the constraint is violated:
   for undershoot (`LHS_max < residual`), the initial direction has
   `V = Σ c_j × x^v_j + ... < R`; for overshoot (negated), same
   holds. Each resolution step replaces a term in V with the
   explaining constraint's contribution, maintaining `V < R` (since
   the resolved variable was forced to a value that satisfies the
   explaining constraint). Complement substitutions add zero
   (`x + (1-x) - 1 = 0`). Therefore at the end, `V < R` still
   holds. Since `V ≥ 0` (all literal coefficients are non-negative
   and `x^v_j ∈ {0,1}`), we need `R > V ≥ 0`, giving `R > 0`.
   As a defensive check, the implementation verifies R > 0 and
   discards the direction otherwise.

5. **The lower bound increases**: When `k > 0` (the EPT is applied),
   the net `Δδ_∅ = k × R + Σ projection_shifts > 0`. This holds
   because the knapsack LP (§2.5) chose k to maximize net bound
   increase, and R > 0 guarantees a positive solution exists. When
   `k = 0`, the bottleneck is either a slack (flagged via
   `rounding_zero_slack`) or free variables with zero rc (direction
   discarded). In both cases, the inner loop continues with a
   different direction or exhausts θ. Since the number of slacks is
   finite and discarded directions do not recur, the inner loop
   terminates. Since the equivalence invariant holds and all rc values
   are ≥ 0 after projection, `δ_∅` is a valid lower bound.

**Dual multiplier tracking**: The net multiplier change for constraint
`i` is `k × λ_i`, where `λ_i` is the sum of all resolution
multipliers `λ` used when resolving against constraint `i` during
conflict analysis.

### 2.7 Incrementality

Three operations support incremental use, all guaranteeing warm start:

**Adding a constraint** (`add_constraint`): A new constraint
`Σ a_j x_j ≥ b` is converted to equality with a fresh slack variable
(`rc_slack = 0`). Existing reduced costs and δ_∅ are unchanged —
the new constraint only adds a new slack dimension. The constraint
matrix indices are rebuilt (§4.1). Warm start is always valid.

**Decomposing a slack** (`decompose_slack`): Replaces the continuous
slack `s_i ≥ 0` of an inequality constraint with a one-hot (unary)
encoding using `n` binary "order" variables `o_1, ..., o_n ∈ {0,1}`
and `n-1` binary "excess" variables `e_1, ..., e_{n-1} ∈ {0,1}`.

The encoding represents `s_i = Σ_k o_k` with the constraint that
the `o_k` form a decreasing sequence: `o_1 ≥ o_2 ≥ ... ≥ o_n`.
This is enforced by adding `n-1` chain constraints:
```
o_k - e_k = o_{k+1}    for k = 1, ..., n-1
```
where `e_k ∈ {0,1}` is an excess variable. If `o_k = 1` and
`o_{k+1} = 1`, then `e_k = 0`; if `o_k = 1` and `o_{k+1} = 0`,
then `e_k = 1`. This ensures the unary ordering.

The solver verifies the decomposition is sound: `n ≥ max_slack`
where `max_slack = Σ_{a_j > 0} a_j - b_i` (the maximum value the
continuous slack can take). If `n < max_slack`, the call fails with
an error.

When valid: each order variable `o_k` gets coefficient -1 in the
original constraint (replacing the continuous slack) and `rc[o_k][0]
= 0`, `rc[o_k][1] = rc_slack[i]` (inheriting the old slack's dual
multiplier). Each chain constraint is an equality (no slack). The
constraint's continuous slack entry is removed. Warm start is
guaranteed.

The function returns two vectors: `(vec![o_1, ..., o_n], vec![e_1,
..., e_{n-1}])` as VarId vectors.


**Modifying a constraint** (`modify_constraint`): Replaces the
coefficients, RHS, and type (equality/inequality) of an existing
constraint. If the constraint had a decomposed slack, the
decomposition is reverted: binary slack variables are removed and
a fresh continuous slack is created (if the new constraint is an
inequality). Best-effort warm start: the solver checks whether the
current dual solution remains feasible under the new constraint
(i.e., the equivalence invariant still holds and all rc values are
≥ 0). If feasible, the solver continues from the current state. If
not, the solver performs a full reset: all reduced costs are set to
their initial values (from objective coefficients), all `rc_slack`
entries are set to 0, and `δ_∅` is set to 0. This is conservative
(loses all progress) but correct, since individual variable rcs
cannot be safely reset when variables are shared across constraints.

**Branching**: Adding a bound constraint `x_j = v` is a special case
of adding a constraint. It can be implemented more efficiently as
fixing the variable directly and propagating.

### 2.8 Knapsack LP solver

The subproblem for each inequality constraint `C: Σ a_j x_j - s = b`
is a continuous LP with the slack as an explicit variable:

```
min  Σ_{free j} c_j × x_j  +  rc_slack × s
s.t. Σ_{free j} a_j × x_j  -  s  =  residual
     0 ≤ x_j ≤ 1,   s ≥ 0
```

For equality constraints (no slack), the same algorithm applies with
`rc_slack = +∞`. The slack never "absorbs" excess, so the dual
multiplier `y_c` is unconstrained in sign (it equals the ratio at the
split point, which can be negative). This is a key difference from
inequality constraints, where `y_c ≥ 0` because `y_c ≤ rc_slack`.

where `c_j = rc[j][1] - rc[j][0]` and `residual = b - Σ_{fixed} a_j
× val_j`.

This is equivalent to a continuous knapsack (after noting that the
slack acts as an unbounded variable with known cost):

**Algorithm** (O(n log n)):

1. **Handle the slack**: The slack has coefficient -1 and cost
   `rc_slack`. Its cost/coefficient ratio is `rc_slack / (-1) =
   -rc_slack`. The slack effectively sets a "price" for excess:
   any unit of `Σ a_j x_j` beyond `residual` goes to the slack at
   cost `rc_slack` per unit.

2. **Sort** the free 0/1 variables by `c_j / a_j` ratio. Variables
   with `a_j > 0` that have ratio below `rc_slack` should be set to
   1 (they are cheaper than using slack). Variables with ratio above
   `rc_slack` should be set to 0.

3. At most one variable is fractional (the "split variable"). The
   dual multiplier `y_c` for the constraint equals the ratio at the
   split point, or `rc_slack` if the split is at the slack boundary.

4. Knapsack reduced cost for variable `x_j`:
   `rc_knapsack(x_j) = c_j - y_c × a_j`

5. Variables with `rc_knapsack > 0` are forced to 0; variables with
   `rc_knapsack < 0` are forced to 1.

**Negative coefficients**: Variables with `a_j < 0` contribute
negatively to the LHS when set to 1 (they "consume" capacity). They
are handled implicitly by adjusting the sort logic: the ratio `c_j /
a_j` reverses the ordering when `a_j < 0` (dividing by a negative
flips the inequality). Concretely, a variable with `a_j < 0` has its
"effective" contribution treated as: setting `x_j = 1` costs `c_j`
and decreases the LHS by `|a_j|`, equivalent to substituting `x_j' =
1 - x_j` with coefficient `|a_j|` and adjusted cost `-c_j` and
residual, but without materializing the substitution. The sort key is
`c_j / a_j` (which is negative when `c_j > 0` and `a_j < 0`),
placing such variables at the appropriate position in the sorted
order relative to the slack's "price" of `rc_slack`.

### 2.9 Worked example

**Problem**: `min x₁ + x₂ + x₃  s.t. x₁ + x₂ + x₃ ≥ 1`

**Internal form**: `C1: x₁ + x₂ + x₃ - s₁ = 1`, `s₁ ≥ 0`.

**Initial state**:
```
rc[x₁] = [0, 1]   rc[x₂] = [0, 1]   rc[x₃] = [0, 1]
rc_slack[C1] = 0   δ_∅ = 0
```

Verify: `val(x) = 1·x₁ + 1·x₂ + 1·x₃ + 0·s₁ + 0 = x₁+x₂+x₃` ✓

**VAC iteration 1** (θ = 1):

*Virtual phase*: `rc[xi][1] = 1 ≥ θ` for all i. Fix x₁=0, x₂=0,
x₃=0.

*Propagation on C1*: Substitute → `0+0+0-s₁ = 1`, so `s₁ = -1 < 0`.
**Conflict.**

*Conflict analysis*: Initialize direction from C1 (as equality):

```
direction: x₁ + x₂ + x₃ - s₁ = 1
```

All variables have `c_j > 0`, so active literal is `x_{j=1}` with
`rc[j][1] = 1 ≥ θ`. No resolution needed. **Terminate.**

*Step size (knapsack LP on direction)*: The direction is
`x₁ + x₂ + x₃ - s₁ = 1`. Breakpoints at `rc[xi][1]/1 = 1` for each
variable. Slope starts at R = 1, decreases by 1 at each breakpoint.
At `k = 1`, slope = `1 - 1 - 1 - 1 = -2`. Optimal at first breakpoint:
`k = 1`. Net: `1 × 1 = 1` (no projection cost since all rc[xi][1] ≥ k).
Slack has `d = -1 < 0`, no constraint on k.

*Apply EPT*:
```
rc[x₁][1] -= 1×(+1) = 0     rc[x₂][1] -= 1×(+1) = 0
rc[x₃][1] -= 1×(+1) = 0     rc_slack[C1] -= 1×(-1) = 0+1 = 1
δ_∅ += 1 × 1 = 1
```

*Verify equivalence*:
```
val(x) = 0 + 0 + 0 + 1·s₁ + 1 = 1 + (x₁+x₂+x₃-1) = x₁+x₂+x₃  ✓
```

**VAC iteration 2** (θ = 1): All 0/1 rc = 0. Nothing fixed.
Propagation: knapsack on C1 with all free. Effective costs:
`c_j = 0` for each `x_j`, slack cost = 1. Knapsack optimum = 0
(set any `x_j = 1`, `s = 0`). F∅IC satisfied. **VAC-consistent.**

**Result**: `δ_∅ = 1` (optimal). `rc_slack[C1] = 1` = dual multiplier
for C1.

## 3. Arithmetic

### 3.1 Rational type

We use `num_rational::Ratio<i64>` from the `num-rational` crate.
This provides exact rational arithmetic with i64 numerator and
denominator, always in lowest terms, with correct GCD normalization
and comparison. The crate is well-tested and widely used.

```rust
use num_rational::Ratio;

pub type Rational = Ratio<i64>;
```

`Ratio<i64>` panics on overflow. We wrap operations that may overflow
in a thin `CheckedRational` helper that catches panics (or uses the
`checked_*` methods from the `num-traits` crate) and returns
`Result<Rational, Overflow>`:

**Overflow handling**:

1. For the **k computation** (§2.5): round k **down** (toward zero).
   This is conservative — the bound increase is smaller but dual
   feasibility is maintained.
2. For **direction accumulation**: the weighted sums during conflict
   analysis multiply coefficients by potentially large weights. If
   overflow occurs, abort this VAC iteration, flag the bottleneck
   variables, continue.
3. For **rc updates**: `rc -= k * c` where both `k` and `c` are known
   to fit. The subtraction should not overflow if k was computed
   correctly. If it does (defensive), saturate to 0.

### 3.2 Rounding-zero flag mechanism

When `k` computes to 0 (or a value that, after rounding, doesn't
change any rc):

1. The bottleneck is the variable `(j, v)` that minimized `rc(v) /
   c_v`. Its rc is too small relative to its direction coefficient
   to make progress at the current precision.
2. Set `rounding_zero[j] = true`.
3. Effect: in future virtual phases, `x_j` is treated as having rc = 0
   — it is not fixed, even if `rc[j][v] > 0`. This removes it from
   the set of variables that can cause conflicts involving precision
   bottlenecks.
4. When θ decreases (moving to a new theta level), all
   `rounding_zero` flags are **reset**. The new theta level may find
   different improving directions where these variables participate
   without precision issues.

This guarantees progress: either we find an improving direction (k >
0) or we remove at least one variable from consideration. Since the
number of variables is finite, the inner loop at each θ level
terminates.

## 4. Data structures

### 4.1 Sparse constraint matrix

CSR (Compressed Sparse Row) format for the constraint matrix:

```rust
pub struct ConstraintMatrix {
    /// For each constraint i, row_start[i]..row_start[i+1] indexes
    /// into col_idx and coeff.
    row_start: Vec<u32>,
    col_idx: Vec<u32>,    // variable indices
    coeff: Vec<i64>,      // integer coefficients
    rhs: Vec<i64>,        // right-hand side
    is_equality: Vec<bool>, // true if original equality (no slack)
}
```

Additionally, a CSC (Compressed Sparse Column) transposition for
"which constraints does variable j appear in?" — needed for
propagation enqueuing.

```rust
pub struct VariableIndex {
    /// For each variable j, col_start[j]..col_start[j+1] indexes
    /// into row_idx.
    col_start: Vec<u32>,
    row_idx: Vec<u32>,    // constraint indices
}
```

**Incrementality**: CSR/CSC are immutable once built. Structural
changes (adding constraints, adding variables via slack decomposition)
require a full rebuild of both indices. This is O(nnz) and acceptable
because structural changes are infrequent relative to VAC iterations.
The reduced costs, δ_∅, and dual multipliers are preserved across
rebuilds; only the matrix indices are reconstructed.

### 4.2 Variable and constraint IDs

```rust
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct VarId(u32);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConstraintId(u32);
```

Variables 0..n-1 are the original 0/1 variables. Slack variables are
not given VarIds; they are identified by their ConstraintId.

### 4.3 Reduced costs

```rust
pub struct ReducedCosts {
    /// Signed reduced cost for 0/1 variables.
    /// rc[j] = rc[j][0] - rc[j][1]  (the difference).
    /// rc[j] > 0  ⟹  rc[j][0] = rc[j], rc[j][1] = 0
    /// rc[j] < 0  ⟹  rc[j][0] = 0, rc[j][1] = -rc[j]
    /// rc[j] = 0  ⟹  both are zero
    /// This exploits the node consistency invariant min(rc[0],rc[1]) = 0.
    ///
    /// Common operations in signed form:
    ///   rc[j][1] = max(0, -rc[j])
    ///   rc[j][0] = max(0,  rc[j])
    ///   Virtual phase: if rc[j] ≤ -θ → fix x_j=0; if rc[j] ≥ θ → fix x_j=1
    ///   Knapsack cost: c_j = rc[j][1] - rc[j][0] = -rc[j]
    ///   EPT update: rc[j] += k × c_j  (then project if needed)
    rc: Vec<Rational>,
    /// Dual multiplier for each constraint. Dense, indexed by
    /// ConstraintId. For inequality constraints: equals the reduced
    /// cost of the slack variable (always ≥ 0). For equality
    /// constraints: accumulated resolution weight (any sign).
    /// Updated during EPT application: rc_slack[i] -= k × d_i.
    rc_slack: Vec<Rational>,
    /// Global lower bound.
    delta_zero: Rational,
    /// Rounding-zero flags for 0/1 variables (§2.2, §2.5).
    /// Set when a variable's rc is too small for progress at the
    /// current θ; prevents it from being fixed in the virtual phase.
    /// Reset when θ decreases.
    rounding_zero: Vec<bool>,
    /// Rounding-zero flags for inequality slacks (§2.5).
    /// Set when a slack with rc_slack = 0 bottlenecks the step size.
    /// Reset when θ decreases.
    rounding_zero_slack: Vec<bool>,
}
```

### 4.4 Trail

```rust
pub struct Trail {
    /// Literals in chronological order of fixing.
    /// Encoding: (1 + var) * (2*value - 1)
    ///   (var, true)  →  (var + 1)
    ///   (var, false)  → -(var + 1)
    literals: Vec<i32>,
    /// Position of each variable in the trail (or NOT_ON_TRAIL).
    /// Indexed by VarId. Used to find "latest in trail" during
    /// conflict analysis.
    position: Vec<u32>,
    /// Reason each variable was fixed. Indexed by VarId (not trail
    /// position) — each variable appears at most once on the trail.
    reason: Vec<Reason>,
}

pub enum Reason {
    /// Fixed in the virtual phase (rc ≥ θ)
    Decision,
    /// Forced by propagation on this constraint
    Propagated(ConstraintId),
}
```

### 4.5 Propagation queue

```rust
pub struct PropQueue {
    queue: VecDeque<ConstraintId>,
    in_queue: Vec<bool>,  // to avoid duplicates
}
```

### 4.6 Direction (during conflict analysis)

The direction is stored in **variable form** as a dense array,
analogous to the "seen" / "activity" arrays used in SAT-solver
conflict analysis. This allows O(1) coefficient lookup and update
during backward trail traversal.

```rust
pub struct Direction {
    /// Coefficient c_j of x_j for each 0/1 variable.
    /// Dense, indexed by VarId. Zero for variables not in the
    /// direction. Allocated once, cleared between analyses.
    /// c_j > 0: active literal is x_{j=1}, rc[j][1] is charged.
    /// c_j < 0: active literal is x_{j=0}, rc[j][0] is charged.
    coeff: Vec<Rational>,
    /// Coefficient d_i for slack variable s_i (inequality constraints only).
    /// Dense, indexed by ConstraintId.
    slack_coeff: Vec<Rational>,
    /// Accumulated resolution weight for equality constraints only.
    /// Dense, indexed by ConstraintId. Non-zero only for equality
    /// constraints resolved against during this conflict analysis.
    /// After EPT: rc_slack[i] += k × eq_weight[i]. For inequality
    /// constraints, the multiplier is tracked via slack_coeff instead.
    eq_weight: Vec<Rational>,
    /// Right-hand side.
    rhs: Rational,
    /// List of variables with non-zero coefficients (for sparse
    /// iteration during k computation and EPT application).
    dirty_vars: Vec<VarId>,
    dirty_slacks: Vec<ConstraintId>,
    dirty_eq_weights: Vec<ConstraintId>,
}
```

After conflict analysis, the direction is applied (§2.5), then all
dirty entries are reset to zero for the next iteration. This avoids
clearing the entire dense array each time.

**Complement substitution** in terms of the data structure: negating
`coeff[j]` and adjusting `rhs -= coeff[j]` (before negation). This
is O(1).

## 5. Module structure

```
vac-lp/
├── Cargo.toml
├── src/
│   ├── lib.rs              // Public API
│   ├── rational.rs          // §3.1: Rational arithmetic
│   ├── model.rs             // Problem representation, builder API
│   ├── sparse.rs            // CSR/CSC matrix types
│   ├── lp_parser.rs         // CPLEX .lp format parser
│   ├── knapsack.rs          // §2.8: Continuous knapsack LP solver
│   ├── trail.rs             // §4.4: Implication trail
│   ├── propagation.rs       // §2.3: Constraint propagation
│   ├── conflict.rs          // §2.4: Conflict analysis
│   ├── vac.rs               // §2.2: Main VAC loop + theta schedule
│   ├── ticks.rs             // §6: Deterministic time
│   ├── trace.rs             // §7: Perfetto trace emission
│   └── ffi.rs               // §8: cxx bridge
├── src/bin/
│   └── vac-lp.rs            // Standalone binary
├── tools/
│   └── calibrate/
│       ├── Cargo.toml
│       └── src/main.rs       // §7.3: Tick calibration tool
├── tests/
│   ├── rational_tests.rs
│   ├── knapsack_tests.rs
│   ├── propagation_tests.rs
│   ├── conflict_tests.rs
│   ├── vac_tests.rs
│   ├── lp_parser_tests.rs
│   └── integration/
│       ├── small_instances.rs
│       └── regression.rs
├── benches/
│   ├── knapsack_bench.rs
│   ├── propagation_bench.rs
│   └── vac_bench.rs
├── instances/                // Test LP files
│   ├── tiny/
│   ├── small/
│   └── medium/
└── cxx/                      // C++ bridge headers
    ├── include/
    │   └── vac_lp.h
    └── src/
        └── bridge.cc
```

## 6. Deterministic time (ticks)

### 6.1 Compile-time tick costs

```rust
// src/ticks.rs

/// Tick cost model constants. Each charge point has a complexity
/// model (e.g., α·n·log(n) + β·n for sorting). Constants are
/// compile-time; adjusted via the calibration tool (§7.3).
pub mod costs {
    /// Knapsack sort: α·n·log(n) + β·n where n = free variables
    pub const KNAPSACK_SORT_ALPHA: u64 = 1;
    pub const KNAPSACK_SORT_BETA: u64 = 1;
    /// Constraint propagation: α·nnz + β  (nnz = non-zeros in row)
    pub const PROP_ALPHA: u64 = 2;
    pub const PROP_BETA: u64 = 5;
    /// Resolution step: α·nnz + β  (nnz = non-zeros in explaining constraint)
    pub const RESOLUTION_ALPHA: u64 = 3;
    pub const RESOLUTION_BETA: u64 = 5;
    /// EPT application: α·n  (n = dirty variables in direction)
    pub const EPT_ALPHA: u64 = 2;
    /// F∅IC: per-constraint overhead during preprocessing.
    /// The knapsack solve itself uses KNAPSACK_SORT_ALPHA/BETA.
    pub const F0IC_CONSTRAINT_BETA: u64 = 5;
    /// VAC iteration fixed overhead
    pub const VAC_ITERATION: u64 = 100;
}

pub struct TickCounter {
    elapsed: u64,
    budget: u64,  // u64::MAX = unlimited
}

impl TickCounter {
    pub fn new(budget: u64) -> Self {
        Self { elapsed: 0, budget }
    }

    pub fn unlimited() -> Self {
        Self { elapsed: 0, budget: u64::MAX }
    }

    #[inline(always)]
    pub fn charge(&mut self, amount: u64) {
        self.elapsed += amount;
    }

    #[inline(always)]
    pub fn budget_exceeded(&self) -> bool {
        self.elapsed >= self.budget
    }

    pub fn elapsed(&self) -> u64 {
        self.elapsed
    }
}
```


### 6.2 Charge macro with tracing

RAII-style scoped charge: a guard is created at the start of a block,
charges ticks on construction, and when tracing is enabled, emits a
duration event (with start/end timestamps and metadata) on drop.

```rust
/// Creates a scoped charge guard. Charges ticks immediately.
/// When tracing is enabled, records the start time on creation
/// and emits a duration event with metadata on drop.
/// Returns a SpanGuard in both cases (no-op when tracing disabled)
/// so that `let _guard = charge_span!(...)` works uniformly.
macro_rules! charge_span {
    ($counter:expr, $name:literal, $amount:expr) => {{
        let amount = $amount;
        $counter.charge(amount);
        $crate::trace::SpanGuard::new($name, amount, $counter.elapsed())
    }};
}
```

`SpanGuard` has two implementations selected at compile time:
- With `tracing` feature: records `Instant::now()` on creation, emits
  a perfetto duration event on drop.
- Without `tracing` feature: zero-sized type, no-op `Drop`. The
  compiler eliminates it entirely.

When tracing is enabled, `SpanGuard` records `Instant::now()` on
creation and emits a perfetto duration event on drop, with the tick
amount and any additional metadata as event arguments.

**Charge points**:

| Location | Name | Amount |
|----------|------|--------|
| `knapsack.rs`: sort | `"knapsack_sort"` | `α·n·log(n) + β·n` |
| `propagation.rs`: visit constraint | `"constraint_prop"` | `α·nnz + β` |
| `conflict.rs`: resolution step | `"conflict_resolution"` | `α·nnz + β` |
| `vac.rs`: apply EPT | `"ept_apply"` | `α·n_dirty` |
| `vac.rs`: iteration overhead | `"vac_iteration"` | `VAC_ITERATION` |
| `vac.rs`: F∅IC constraint | `"f0ic_constraint"` | knapsack cost + `F0IC_CONSTRAINT_BETA` |

### 6.3 Budget checking

Budget is checked at two points only:

- Top of VAC outer loop (including F∅IC iterations)
- After applying EPTs (or after rejecting a direction due to
  precision limits)

Not inside inner loops (propagation, knapsack sort, etc.).
Overshooting the budget by one full VAC iteration is acceptable.

## 7. Perfetto tracing

### 7.1 Trace emission

The solver emits its own `.pftrace` file using the perfetto trace
format (protobuf). This is independent of any parent application
trace and can be merged in the perfetto UI.

When the `tracing` Cargo feature is enabled:

```rust
// src/trace.rs

use std::time::Instant;

pub struct TraceWriter {
    start: Instant,
    events: Vec<TraceEvent>,
    // ... protobuf encoding state
}

pub struct TraceEvent {
    name: &'static str,
    timestamp_ns: u64,
    category: &'static str,  // "ticks", "vac", "propagation", etc.
    args: TraceArgs,
}

pub enum TraceArgs {
    Tick { amount: u64, total: u64 },
    VacIteration { theta: f64, delta: f64 },
    Conflict { direction_size: u32, k: f64 },
    // ...
}
```

**Event types**:

- **Tick events** (instant, category `"ticks"`): emitted at every
  charge point. Args: `tick_amount`, `tick_total`.
- **VAC iteration** (duration, category `"vac"`): spans one full
  virtual-phase + propagation + conflict analysis cycle.
- **Propagation** (duration, category `"propagation"`): spans
  processing of the propagation queue.
- **Conflict analysis** (duration, category `"conflict"`): spans one
  conflict analysis invocation.
- **Knapsack solve** (duration, category `"knapsack"`): spans one
  knapsack LP solve.
- **Theta change** (instant, category `"vac"`): marks θ decreases.

### 7.2 Integration with parent application

When used as a library from C++, the parent application may have its
own perfetto trace session. The solver writes to a separate trace file
(configured via API). The perfetto UI can load multiple trace files
and align them by wall-clock timestamps.

Alternatively, the C++ bridge can accept a trace file path or file
descriptor, allowing the parent to control where the trace is written.

### 7.3 Tick calibration tool

Separate binary: `tools/calibrate/`.

```
vac-calibrate --instances benchmarks/*.lp --threshold 0.85
```

**Pipeline**:

1. For each instance, run `vac-lp --trace trace_output.pftrace
   instance.lp`
2. Parse the resulting `.pftrace` files (protobuf).
3. Extract all tick events: `(charge_point_name, wall_time_ns,
   tick_amount)`.
4. For each charge point type, collect `(wall_time_delta,
   tick_amount)` pairs where `wall_time_delta` is the time from the
   previous event to this one.
5. Compute per charge point:
   - Linear regression: `wall_time = α × tick_amount + β`
   - R² (coefficient of determination)
   - Suggested tick cost: `round(α / α_baseline)` where `α_baseline`
     is the regression slope for the lowest-cost charge point
6. Compute overall correlation between cumulative ticks and cumulative
   wall time.
7. Flag charge points with R² < threshold.
8. Output report and optionally a suggested `costs` module.

**Note**: It is possible for each charge point to have good R² but
overall correlation to be poor — this happens when the operation mix
varies significantly across instances (e.g., one is propagation-heavy,
another is conflict-heavy). The calibration tool reports both and
flags this case. The user must decide which workload to optimize for
(or accept an average). Not worth automating for v1.

**Output format**:

```
Charge Point            Count    Total Ticks  Total Time(ms)  R²     Status
knapsack_sort           12847    385410       142.3           0.94   OK
constraint_visit        45023    450230       178.5           0.91   OK
conflict_resolution     3201     64020        31.2            0.72   WARN
ept_apply               28104    56208        19.8            0.88   OK

Overall correlation (Pearson): 0.96

Suggested cost adjustments:
  CONFLICT_RESOLUTION_STEP: 20 -> 18
```

## 8. C++ interop (cxx)

### 8.1 Bridge definition

```rust
// src/ffi.rs

#[cxx::bridge(namespace = "vac_lp")]
mod ffi {
    /// Solver configuration
    struct Config {
        tick_budget: u64,
        theta_initial_num: i64,
        theta_initial_den: i64,
        theta_min_num: i64,
        theta_min_den: i64,
        max_iterations: u64,
        trace_path: String,  // empty = no tracing
    }

    /// Result of a solve
    struct SolveResult {
        lower_bound_num: i64,
        lower_bound_den: i64,
        /// Stop reason (mapped to u8 for FFI):
        ///   0 = VACConsistent (converged at θ = ε)
        ///   1 = BudgetExhausted (tick budget reached)
        ///   2 = MaxIterations (iteration limit reached)
        ///   3 = Overflow (arithmetic overflow, partial result)
        ///   4 = Infeasible (unbounded dual → primal LP infeasible)
        stop_reason: u8,
        ticks_used: u64,
        iterations: u64,
    }

    extern "Rust" {
        type Solver;

        fn new_solver(config: &Config) -> Box<Solver>;

        /// Add a 0/1 variable with the given objective coefficient.
        /// Returns the variable ID.
        fn add_variable(self: &mut Solver, obj_coeff: i64) -> u32;

        /// Add a constraint: sum of (coeff[i] * var[i]) >= rhs
        /// or = rhs depending on is_equality. Warm start guaranteed.
        fn add_constraint(
            self: &mut Solver,
            vars: &[u32],
            coeffs: &[i64],
            rhs: i64,
            is_equality: bool,
        ) -> u32;

        /// Replace the continuous slack of inequality constraint `id`
        /// with a one-hot (unary) encoding using `n` order variables
        /// and `n-1` chain equality constraints. Returns the VarId of
        /// the first new variable (order vars are contiguous, then
        /// excess vars are contiguous).
        /// Returns error if n < max possible slack value, or if
        /// the constraint is an equality or already decomposed.
        /// Warm start guaranteed on success.
        fn decompose_slack(
            self: &mut Solver,
            constraint: u32,
            n: u32,
        ) -> Result<u32>;

        /// Replace coefficients/RHS/type of an existing constraint.
        /// Best-effort warm start: keeps current dual if feasible,
        /// otherwise resets affected state. If the constraint had
        /// a decomposed slack, the decomposition is reverted (binary
        /// slack variables are removed, a fresh continuous slack is
        /// created if is_equality=false).
        fn modify_constraint(
            self: &mut Solver,
            constraint: u32,
            vars: &[u32],
            coeffs: &[i64],
            rhs: i64,
            is_equality: bool,
        );

        /// Run VAC to improve the dual bound. Can be called
        /// repeatedly: continues from the current dual state,
        /// resets theta to initial_theta, and resets the tick
        /// counter for this invocation.
        fn solve(self: &mut Solver) -> SolveResult;

        /// Get the reduced cost of variable j taking value v.
        fn reduced_cost(self: &Solver, var: u32, value: bool)
            -> (i64, i64);  // num, den

        /// Get the dual multiplier for constraint i.
        /// For inequalities: rc of slack (≥ 0). For equalities:
        /// accumulated resolution weight (any sign).
        fn dual_multiplier(self: &Solver, constraint: u32)
            -> (i64, i64);  // num, den

        /// Get the current lower bound.
        fn lower_bound(self: &Solver) -> (i64, i64);

        /// Get elapsed ticks.
        fn ticks_elapsed(self: &Solver) -> u64;
    }
}
```

### 8.2 Build integration

The `cxx` crate generates C++ headers and source files. The C++
project includes `vac_lp.h` and links against the Rust static
library.

```cmake
# CMakeLists.txt snippet for the C++ project
add_library(vac_lp STATIC IMPORTED)
set_target_properties(vac_lp PROPERTIES
    IMPORTED_LOCATION ${VAC_LP_LIB_PATH}/libvac_lp.a
    INTERFACE_INCLUDE_DIRECTORIES ${VAC_LP_INCLUDE_PATH}
)
target_link_libraries(my_solver PRIVATE vac_lp)
```

## 9. Standalone binary

```
vac-lp [OPTIONS] <input.lp>

Options:
  --tick-budget <N>     Tick budget (0 = unlimited)
  --max-iterations <N>  Maximum VAC iterations (0 = unlimited)
  --theta-initial <R>   Initial theta (default: auto)
  --theta-min <R>       Minimum theta / epsilon (default: 1e-6)
  --trace <path>        Write perfetto trace to <path>
  --output-format <fmt> Output format: text (default), json
  -q, --quiet           Only output the bound value
```

**Output** (text format):

```
Lower bound: 42/1
Ticks: 1234567
Iterations: 89
Stop reason: VAC-consistent

Dual solution:
  constraint 0: 3/2
  constraint 1: 1/1
  ...

Reduced costs:
  x0: rc[0]=0 rc[1]=5/2
  x1: rc[0]=3/1 rc[1]=0
  ...
```

## 10. CPLEX LP format parser

Parses the subset of CPLEX `.lp` format relevant to 0/1 IPs with
integer data:

```
Minimize
  obj: 3 x1 + 5 x2 - 2 x3

Subject To
  c1: x1 + 2 x2 + x3 >= 3
  c2: x1 + x2 = 1

Bounds
  (all variables implicitly 0/1)

Binary
  x1 x2 x3

End
```

**Supported sections**: `Minimize`/`Maximize`, `Subject To`,
`Bounds` (validated but 0/1 enforced), `Binary`/`Generals`, `End`.
`Maximize` objectives are converted to minimization by negating all
objective coefficients; the reported bound is negated back on output.

**Not supported**: Floating-point coefficients (error), SOS
constraints, quadratic objectives, semi-continuous variables.

**Validation**: All coefficients, objective terms, and RHS values must
be integers. Non-integer values produce a parse error.

**ILP vs LP warning**: The `.lp` format defines integer programs (the
`Binary` / `Generals` sections declare integrality). We accept these
files but solve the LP relaxation, not the ILP. The parser emits a
prominent warning: "Solving LP relaxation — integrality constraints
are relaxed to [0,1] bounds."

## 11. Testing strategy

### 11.1 Unit tests

- **Rational arithmetic**: Overflow edge cases, GCD correctness,
  comparison, all operations with positive/negative/zero values.
  Property-based testing with `proptest` (a op b produces correct
  result verified against f64 or big-integer reference).
- **Knapsack solver**: Known small instances with hand-computed
  solutions. Edge cases: all variables forced, empty constraint,
  single variable, all same ratio.
- **Propagation**: Small hand-crafted constraint systems. Verify
  trail contents, forced variables, conflict detection.
- **Conflict analysis**: Trace through known conflict scenarios,
  verify direction coefficients, RHS, and weighted resolution.
- **LP parser**: Valid and invalid .lp files, edge cases in
  formatting.

**Mutation testing**: Consider using `cargo-mutants` (the most
actively maintained Rust mutation testing tool) to evaluate test
suite quality. It modifies code (e.g., replacing `+` with `-`,
removing statements) and checks if tests catch the mutations.
Particularly valuable for the arithmetic and conflict analysis
modules where subtle sign errors are plausible. Run as part of
nightly CI, not on every PR (slow).

### 11.2 Integration tests

- **Known-optimal instances**: Small LPs where the optimal dual is
  known. Verify that VAC finds a feasible dual and the bound is
  within expected range. Verify equivalence invariant after each EPT.
- **Incrementality**: Add constraints one at a time, verify
  monotonically non-decreasing bound. Compare against solving from
  scratch.
- **Determinism**: Run same instance twice, verify identical tick
  count and output.
- **Regression suite**: Instances that previously triggered bugs or
  edge cases.
- **C++ interface tests**: Hard-coded LP instances solved via the
  `cxx` bridge, verifying that `add_variable`, `add_constraint`,
  `solve`, `reduced_cost`, `dual_multiplier`, and `lower_bound`
  work correctly end-to-end. At minimum: the §2.9 worked example
  (`x₁ + x₂ + x₃ ≥ 1`, expected bound 1), a two-constraint
  instance, and an equality-constraint instance. These are compiled
  as C++ test binaries linked against the Rust static library.

### 11.3 Reference comparison

For small instances, compare the dual bound against SoPlex (exact
rational mode) via subprocess. The VAC bound should be ≤ the optimal
LP bound (feasible dual) and ideally close.

**Dual feasibility verification**: We can ask SoPlex to verify that
our dual solution is feasible by providing the dual multipliers.
`rc_slack[i]` stores the multiplier for all constraints: for
inequality constraints it equals the slack's reduced cost (≥ 0);
for equality constraints it is the accumulated resolution weight
(any sign). The FFI's `dual_multiplier(i)` returns `rc_slack[i]`
directly.

**VeriPB proofs** (future work): Emit a VeriPB proof that certifies
the integer lower bound implied by the dual bound. For example, if the
dual bound is 8/3, VeriPB should verify an integer lower bound of 3.
The proof would be a single `pol` line (a linear combination of
constraints).


### 11.4 Performance benchmarks

Using `criterion` crate:

- Knapsack solver: various sizes (100, 1K, 10K variables per
  constraint).
- Full VAC solve: small, medium instances. Track regression.
- Rational arithmetic: operation throughput.

## 12. CI pipeline

### 12.1 On every PR

1. `cargo fmt --check` — formatting
2. `cargo clippy -- -D warnings` — lint
3. `cargo test` — all unit and integration tests
4. `cargo test --features tracing` — tests with tracing enabled
5. Build the standalone binary and verify it runs on a test instance

### 12.2 Nightly / weekly

1. Full benchmark suite with `criterion` — compare against baseline,
   flag regressions > 5%
2. Run tick calibration on benchmark instances, flag R² drops
3. Reference comparison against exact LP solver on test suite
4. Miri run (`cargo +nightly miri test`) for undefined behavior
   detection

### 12.3 Release

1. All of the above
2. Build C++ interop, compile and run C++ test program
3. Build documentation (`cargo doc`)
4. Tag version, publish crate (if applicable)

## 13. v1 scope vs future work

### v1 (this plan)

- F∅IC preprocessing
- Core VAC algorithm with theta schedule
- Exact rational arithmetic (`num_rational::Ratio<i64>`) with rounding-zero flags
- Sparse CSR/CSC constraint matrix
- Knapsack LP solver (O(n log n)) with slack as explicit variable
- CDCL-style conflict analysis with weighted resolution
- Incremental constraint addition (warm start guaranteed)
- Slack decomposition with soundness check (warm start guaranteed)
- Constraint modification with best-effort warm start
- CPLEX .lp parser
- Standalone binary
- C++ interop via cxx
- Perfetto tracing
- Deterministic time with tick calibration tool
- Unit tests, integration tests, benchmarks, CI

### Future work

- **Specialized subproblem solvers**: Allow the user to register
  custom propagators for subsets of constraints (e.g., network flow,
  cardinality). Interface: a trait that, given reduced costs, returns
  forced variables and explanations.
- **Primal solutions**: Extract a primal feasible solution from the
  VAC state (heuristic rounding or exact).
- **Warm-started knapsack**: Exploit incremental changes to the
  knapsack LP between VAC iterations (sorted order changes little).
- **Smarter trail management**: Instead of clearing the full trail
  after each EPT application, backjump to an appropriate level.
- **Parallel propagation**: Process independent constraints in
  parallel (requires careful trail management).
- **Fixed-point arithmetic mode**: Optional compile-time switch to
  use scaled integers instead of rationals, with toulbar2-style
  tricks, for maximum performance.
- **Branch-and-bound integration**: Full integration requires
  removing constraints (at least bound constraints added during
  branching), and either allowing the user to provide dual multipliers
  for warm starting after backtracking, or making the solver's dual
  state (reduced costs, `rc_slack`, `δ_∅`) backtrackable via a
  trailing mechanism. Currently only `add_constraint` and
  `modify_constraint` are supported; `remove_constraint` and
  backtrackable state are deferred to future work.
