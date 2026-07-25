# Dual multipliers on box-bound rows: how they arise, why they clash, and what we do about it

Status notes for offline thinking (2026-07-17). Everything here was verified
against the code and against measured ledger states; function names are given
instead of line numbers.

> **Update (2026-07-25). This document is now historical.** Post-analysis
> root-unit weakening — the last remaining source of box-row dual mass, per the
> 2026-07-21 note below — has been **removed**. Every column it targeted is in
> the root closure, so the step-size sweep already prices that column's
> coefficient at its fixed value while the box route prices it at `lb = 0` /
> `ub = 1`; the weakened direction's step is therefore never strictly larger and
> it was never once adopted, measured over 2500+ offers across the regression
> corpus and the external OLLLP instances. With no depositor left, **no dual
> mass can reach a box row at all**: the ledger states, clash projections and
> exit canonicalization described below are unreachable, and the two hidden rows
> per column are inert. What remains live is §1's ledger identity and the
> observation that a box-pinned column's dual price is not visible in its
> exported reduced cost.
>
> **Update (2026-07-21).** Conflict-analysis weakening — the original source of
> box-row dual mass described in §2 — has been **removed**. Reasons are now
> chronological, so the resolvent is the raw conic combination of the reason
> rows and is never weakened against the box rows (see `ALGORITHM.md` §9). The
> *remaining* source of box-row dual mass is **post-analysis root-unit
> weakening** (`weaken_direction_with_root_units`, `ALGORITHM.md` §10.3). The
> ledger and identities (§1), the clash states and projections (§3), why the
> fixpoint never self-harvests (§4), the export under-report fix (§6a), and the
> exit canonicalization all remain current and apply unchanged to root-unit
> deposits. The conflict-analysis narrative in §2 and the §5–§7 discussion are
> kept as background, re-attributed to root-unit weakening where the mechanism
> is the same; the specific per-resolution details (`weakened_bounds`, sibling
> weakening) no longer exist. §5's minimal instance is now infeasible under the
> raw resolvent — see the note there.

## 1. Setting: the hidden box rows and the ledger

Every variable carries the implicit Boolean domain `x ∈ [0, 1]`. Since commit
`861eda45`, `Solver::add_variable` synthesizes a **hidden** canonical pair of
matrix rows per column, with no public ID:

```
lower:   x_j >=  0        (a = +1, b =  0)
upper:  -x_j >= -1        (a = -1, b = -1)
```

The rows exist because the dual engine cites them **by `ConstraintId`**:
`weaken_direction_with_root_units` (`vac.rs`) adds multiples of these rows to a
resolvent. Deleting them from the matrix is not an option (tried; the engine
panics — `"missing lower bound row for var"`). (Conflict analysis also cited
them until weakening was removed there; see the 2026-07-21 note above.)

The dual ledger (checked by `verify_dual`, `vac.rs`) stores, per column `j`, a
single **signed** reduced cost `s_j` with `rc0(j) = max(s_j, 0)`,
`rc1(j) = max(-s_j, 0)` (so `min(rc0, rc1) = 0` always — node consistency),
plus a dual `y_i >= 0` per inequality row and a unit-row multiplier `u_j >= 0`
per fixed column. Two identities:

* **Column (dual feasibility).** For every `j`:
  `Σ_i y_i·a_{ij} + u_j·(±1) = s_j + obj_j`
  (`+1` for the fixed-true unit row `x_j >= 1`, `-1` for fixed-false
  `-x_j >= 0`).

* **Bound.**
  `δ_∅ = Σ_i y_i·b_i + Σ_{j fixed true} u_j − Σ_j rc0(j) − Σ_{obj_j<0} obj_j`.

Crucial property: `verify_dual` checks **consistency, not canonicality**. Many
different `(y, s, δ_∅)` triples satisfy both identities for the same LP; they
differ in how much of the provable bound is *materialized* in `δ_∅` versus
parked elsewhere. Every state discussed below passes `verify_dual`.

## 2. How mass arrives on the box rows: root-unit weakening

Conflict analysis produces a direction `Σ_j c_j·x_j + Σ_i d_i·s_i ≥ R` — a raw
conic combination of reason rows, no longer weakened (§9). After analysis,
`weaken_direction_with_root_units` may relax that direction against the box
rows: for a column `k` whose active reduced cost is zero and whose value is a
root-level unit consequence, it removes `k`'s contribution using `k`'s reason
row `E` (multiplier `λ`) together with the box row of matching orientation. The
eliminator is standard PB weakening:

(Historically this same deposit came from *per-resolution* conflict-analysis
weakening, where the eliminated `a_k·x_k` was a same-batch sibling assigned at
or after the propagation's entry state. That mechanism is gone; the algebra
below is identical for the root-unit case.)

```
to remove a_k > 0 :  add λ·a_k · (-x_k >= -1)      (upper row; rhs pays λ·a_k)
to remove a_k < 0 :  add λ·|a_k| · ( x_k >=  0)    (lower row; rhs unchanged)
```

The multiplier on the box row is nonnegative by construction (the combination
stays conic), so when the chosen step size `k > 0` is applied
(`apply_ept_with_buffers`: `rc_slack[i] -= k·d_i`, with `d_i < 0` for rows
being added), the box-row dual **only ever rises**: `y += k·λ·|a_k|`.

Note the column bookkeeping: for a weakened column `k`, row `E`'s dual rises
(contributing `+k·λ·a_k` to column `k`'s sum) and the box-row dual rises
(contributing exactly `−k·λ·a_k`). The two cancel **within the column**, so
`s_k` is not touched — which is precisely why weakened columns are *not* in
`dir.dirty_vars()`. The box row exists to cancel `E`'s column-`k`
contribution without touching `E`'s other columns.

### Worked micro-example

Row `E: x + z ≥ 1`, weakening multiplier `λ`, and `x` is the zero-cost root
literal being weakened out. Weakening adds `λ·(-x ≥ -1)`:

```
λ·(x + z ≥ 1)  +  λ·(-x ≥ -1)   =   λ·(z ≥ 0)
```

The direction records `d_E` and `d_upper(x)` (both to be *raised* at apply)
and its rhs drops by `λ` (the weakening pays). After an apply with step `k`:
`y_E += kλ`, `y_upper(x) += kλ`, and column `x` is unchanged.

Now suppose `obj_x = 1`, i.e. `s_x = -1`, `rc1(x) = 1`: the ledger pays for
`x = 1` through the column. After the step above the ledger simultaneously
holds `y_upper(x) = kλ > 0` — paying for `x`'s upper bound — **and**
`rc1(x) = 1`. These oppose each other (§3, case b).

Mass lands on **both** rows of one column when weakening removes the same
variable in opposite orientations (`a_k > 0` in one reason row → upper;
`a_k < 0` in another → lower).

## 3. The clash states and the three projections

Fix a column with box duals `y_l, y_u ≥ 0` and signed rc `s`. Three
elementary re-attributions are always available; each preserves both ledger
identities, dual signs, and — the key invariance — **`δ_∅ + rc_v` for every
value `v`** (so reduced-cost-fixing power is never lost):

1. **Pair waste.** `d = min(y_l, y_u)`: release `d` of both rows. The pair
   prices `d·(x ≥ 0) + d·(-x ≥ -1) = (0 ≥ -d)` — vacuous. Effect:
   `y_l -= d`, `y_u -= d`, `δ_∅ += d` (via `b_u = -1`). `s` untouched.

2. **Upper vs rc1.** If `y_u > 0` and `s < 0`: `d = min(y_u, -s)`;
   `y_u -= d`, `s += d`, `δ_∅ += d`. (Column: `-1·(-d) = +d` matches
   `s += d`. Bound: `+d` from `b_u`, `rc0` stays 0.)

3. **Lower vs rc0.** If `y_l > 0` and `s > 0`: `d = min(y_l, s)`;
   `y_l -= d`, `s -= d`, `δ_∅ += d`. (Column: `+1·(-d) = -d` matches
   `s -= d`. Bound: `b_l = 0`, but `rc0` drops by `d`.)

Applying 1 then 2/3 exhaustively yields, per column, a total `δ_∅` gain of

```
gap_j = y_u + max(0, s) − max(0, s + y_u − y_l)
```

(verified against the case split; see the measured examples below). After
canonicalization at most one of `{y_l, y_u}` is nonzero and it does not
oppose `s` — the remaining mass is *export-neutral* (same-sign pairs like
`y_l > 0, s < 0`; see §7, open question c).

There are also two export-neutral re-attributions (they move mass **between**
a box row and the rc without touching `δ_∅`): `y_l, s≤0 → rc1 += d` and
`y_u, s≥0 → rc0 += d`. These *increase* `δ_∅ + rc_v` for one value — i.e.
they are strictly stronger fixing certificates — and are currently performed
nowhere.

## 4. Why the fixpoint never harvests these itself

* Every EPT / F∅IC move **raises** some row dual by `k > 0` (monotone
  ascent; `foic_pass` skips `k ≤ 0`, and since `6a574445` net-δ_∅-decreasing
  projections are rejected). Projections 1–3 *lower* row duals — they are
  outside the move set by design.
* F∅IC does scan the box rows, but a singleton row with residual 0 always
  prices `y_c = 0` in the knapsack, so it never charges them.
* `verify_dual` passes on the wasteful states (§1), so nothing trips.

So once weakening parks opposing mass, it stays parked until something outside
the fixpoint removes it.

## 5. Measured examples

Both from the OLLLP regression instances that exposed the bug (final ledger
states, exact arithmetic; the whole-instance mismatch equals the sum of the
per-column `gap_j`). These were measured under the former conflict-analysis
weakening; the same clash states arise from root-unit weakening deposits, and
the projections that resolve them are unchanged:

* **red6, var 150:** `y_l = 262, y_u = 35, s = +35` (unfixed).
  Projection 1 harvests 35 (`y_l → 227, y_u → 0`), projection 3 harvests 35
  (`y_l → 192, s → 0`). `gap = 35 + 35 − max(0, 35+35−262) = 70` — the
  entire observed mismatch on that instance.
* **muser-amo-activation-conflict, var 1089:** `y_u = 21, s = −3`.
  Projection 2 harvests 3 (`y_u → 18, s → 0`).
  `gap = 21 + 0 − max(0, −3+21−0) = 3` — again the entire mismatch.

These states are enshrined as unit tests of `harvest_domain_pair` in
`tests/reduced_costs_tests.rs`.

The instance `instances/fixtures/eager-domain-dual-harvest.lp` used to exhibit
the pair-waste harvest under conflict-analysis weakening (lb = 9 with one eager
cancellation):

```
min  x0 + 2 x2 + 3 x3 + 3 x4
     2 x1 + 2 x2 - 2 x3 - 2 x4  = 2
     - x0 - 2 x1 - x2 + x3 + x4 = 0
```

It no longer does: it is in fact **infeasible** over `[0, 1]`
(`C0 + 2·C1 ⟹ x0 + x1 = −1`), and without weakening the raw resolvent keeps
that combination and refutes it. Weakening had relaxed the refutation away and
stopped at the vacuous finite bound 9. The instance is now a refutation guard
(`conflict_analysis_refutes_infeasible_box_combination`). To exercise the
pair-waste harvest itself, `harvest_domain_pair` is unit-tested directly in
`tests/reduced_costs_tests.rs`.

## 6. The two issues

### 6a. Export under-report (FIXED, commit `861eda45` / olllp `69f5436`)

The exported certificate consists of the row duals and the true objective;
the client-side `DualCertificateEvaluator` derives the *minimal* bound-row
completion — which performs the §3 cancellations implicitly. A non-canonical
ledger therefore **reconstructs more than the reported `δ_∅`**, and the olllp
adapter's strict `reconstructed == reported` check fired. Fix:
`canonicalize_domain_row_duals` runs the full per-column canonicalization
(projections 1–3, skipping 2/3 for fixed columns, whose retained-value cost
flows through the unit-multiplier ledger) at **every solve exit**.

### 6b. Mid-run invisibility, and a negative result on the obvious fix

Between the deposit and solve exit, the parked mass is invisible to the
mid-run consumers of `δ_∅`: the conflict test `δ_∅ ≥ ub`, the rc-fixing test
`δ_∅ + rc_v ≥ ub`, and (for mass consumed out of unary costs) other rows'
knapsack pricing, which reads `rc_signed` only. Hence "eager harvesting" —
running the projections right after each applied conflict direction, over
the columns it touched — looked like a pure win: `O(direction)` per step,
`δ_∅` only rises, `δ_∅ + rc_v` never falls.

**It is not.** The full eager harvest (projections 2/3 included) was
implemented and refuted empirically: on the fixture above the solve
trajectory changed from 12 resolutions / 4 selected directions / lb = 8 to
7 / 1 / **lb = 7**. Mechanism: several heuristics read **raw** rc, not
`δ_∅ + rc`:

* virtual-phase seeding (`virtual_seed_value`: seed iff `rc0 ≥ θ` or
  `rc1 ≥ θ`),
* the theta schedule (next θ from the largest rc below θ),
* knapsack pricing (`knapsack_cost = -rc_signed`).

Draining rc into `δ_∅` mid-run starves all three: fewer θ-seeds → fewer
conflicts found → convergence at a weaker fixpoint. The invariance argument
in §3 is about *certificate strength*, not about *search guidance*; the two
come apart exactly here.

**Shipped policy** (this working tree): eager = **projection 1 only**
(`ReducedCosts::cancel_domain_pair_waste`, called from
`cancel_direction_domain_waste` after every applied direction, sweeping the
box rows among `dir.dirty_slacks()` — the only place a new deposit can
land). Projection 1 touches no rc, so every rc-driven heuristic sees exactly
the state it would have seen without it; the pair mass it reclaims was
visible to nothing. Projections 2/3 remain exit-only. A/B evidence: fuzz
tallies over 4 seeds × 20k byte-identical to baseline, regression bound
manifests unchanged, fixture trajectory identical to baseline. (The full
implementation also needed seed-base patching for the weakened columns —
their rc changed while outside `dirty_vars()` — one more sign it cut against
the engine's grain.)

## 7. Open questions for a cleaner theory

a. **Two roles, one number.** `s_j` serves both as *certificate content*
   (`δ_∅ + rc_v` is the provable bound under `x_j = v`) and as *search
   heuristic fuel* (θ-seeding, pricing). The 6b failure is a role clash. Is
   the right fix to make the heuristics read canonical-invariant quantities
   (e.g. seed on `δ_∅`-relative thresholds, price against
   `rc + box-completions`), after which the ledger could be kept **fully
   canonical at all times** with no cost?

b. **Prevent at the source.** Root-unit weakening (the only remaining source)
   always pays from the box row. When the weakened column holds opposing rc
   (weaken `a_k > 0` while `rc1(k) > 0`), the deposit + later cancellation is a
   round-trip. Could the weakening pay **directly from the column's rc**
   (a "weaken against cost" step: consume `min(λ·a_k, rc1)` from `rc1`
   instead of depositing on the upper row), producing the canonical state
   outright? This changes the direction's slack bookkeeping but not its
   validity. (Removing conflict-analysis weakening already eliminated its share
   of these round-trips.)

c. **Export-neutral reclaims.** `y_l > 0, s ≤ 0 → y_l -= d, rc1 += d`
   strictly *increases* `δ_∅ + rc1` (a stronger fixing certificate) at zero
   export cost, and symmetric for `y_u, s ≥ 0`. Skipped at exit because the
   export doesn't see it; never done mid-run. It *adds* heuristic fuel
   rather than draining it — the opposite risk profile from 6b — but it
   still shifts rc-driven behavior and needs its own A/B.

d. **Do the box rows need explicit duals at all?** They now exist only so
   root-unit weakening can cancel one column of a shared row without touching
   the others (§2). Is there a ledger formulation where that cancellation is
   representable without a per-row multiplier — e.g. a per-(row, column)
   weakening record folded into the row's effective coefficients — making the
   wasteful states unrepresentable by construction? (Removing conflict-analysis
   weakening shrinks how much cites these rows, so this is more tractable now.)

e. **Gap formula as a potential.** `Σ_j gap_j` is exactly the invisible
   bound mass (verified on both instances in §5). Would tracking it as a
   cheap running diagnostic (or a termination-time assertion `gap = 0`)
   catch future regressions of this class earlier than the olllp strict
   check does?
