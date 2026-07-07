# Prooflog ub-path emitter gaps

> **Status (Gap 1 fixed).** The BC-folding emitter panic — a co-variable forced by
> bound consistency floored instead of folded in an rc-fixing group `pol` — is
> **fixed** and veripb-verified. The fix records the BC-forced closure literals as
> an ordered solver fact (`CertLog::bc_forced`, each tagged with the rc-fixed
> prefix length at which it was forced) and the emitter/verifier **consume** it,
> interleaving a `rup` unit per BC literal between the rc-fixing groups — **no
> re-propagation on the proof path** (see VERIPB.md source-of-truth rule).
> Regressions: `instances/fixtures/prooflog-root-forced-bc-covariable.lp` and
> `prooflog-bc-forced-and-rc-fixed.lp`, checked by `tests/prooflog_tests.rs`.
>
> **Status (Infeasible-goal rc-fix panic also fixed).** The panic class (a) below
> — an **Infeasible-goal rc-fixing `pol`** that failed to propagate its own literal
> — is **fixed** and veripb-verified. The root cause was **lost provenance, not a
> missing dual**: the BC-forced closure log (`root_cache.bc_log`) is handed to the
> certificate (`cert.bc_forced`) only at the *tail* of `vac_with_stats`, which
> every `prepare_pass` conflict return skips (`return reason` before the transfer).
> So for **every** `BoundConsistency`-infeasible solve — exactly the set the
> Infeasible proof path serves — `bc_forced` reached the emitter **empty**, and the
> group `pol` had no root-closure literals to fold, leaving a vacuous constraint
> that failed the pol self-check ("fix x1=1 does not propagate"). The fix hands the
> BC log to the certificate **on the conflict path too** (both conflict returns in
> `vac_with_stats`); the existing `pol`-fold machinery and `prefix_len` interleave
> then emit a checkable proof unchanged. No emitter change, no `rup`-only shortcut.
> Regressions: `prooflog_infeasible_bc_forced_reaches_emitter` (bound-alone
> refutation, δ_∅≥ub) and `prooflog_infeasible_reduced_cost_fixing_pol` (genuine
> reduced-cost-magnitude fixing, δ_∅<ub-1) in `tests/prooflog_tests.rs`.
>
> One *distinct* panic class the fuzz still surfaces is **not** this gap and
> remains open: (b) a **dyadic `to_r` overflow** on the ub/rc-fixing path (a
> scalar-backend representability limit at `vac.rs:127`, not an emitter assert —
> reproduces only on the dyadic backend; the same instance emits fine on
> `--no-default-features`). **Gap 2** (below) is FIXED as of 2026-07-07 — see its
> status note.

Originally: two pre-existing `write_prooflog` limitations on the
**reduced-cost-fixing (upper bound) path**. Surfaced by the ub-path fuzz coverage
added alongside the constraint-fold-behind-the-wall work (`tests/prooflog_fuzz.rs`
now draws a random `set_upper_bound` ~half the time and forces `set_fold_min(1)`).

**Both are fold-INDEPENDENT.** They reproduce identically with the fold disabled
(`--fold-min 0` / `set_fold_min(usize::MAX)`) and with `set_fold_min(1)`, at the
same bound. The failing fuzz instances are tiny (2–5 vars), so the fold never even
fires on them (closure below any refold floor). These belong to the ongoing
prooflog emitter work, not to the fold change.

Reproduction (both backends):

```
for seed in 1 2 3 7 42; do
  VACLP_FUZZ_SEED=$seed VACLP_FUZZ_COUNT=20000 \
    cargo test --release --test prooflog_fuzz -- --ignored --nocapture
done
```

Typical per-20k-sweep yield: ~5–10 `not_certifiable`, ~2–7 `panic` (plus the
expected `refuted`/`infeasible`/`ok`). Set `VACLP_FUZZ_DUMP_DIR=<dir>` to dump each
failing instance as a ready-to-replay repro; `VACLP_FUZZ_FAIL=1` to stop on the
first `not_certifiable`.

---

## The common root: a sound bound *above* the LP relaxation optimum

Both gaps arise on instances where a variable is pinned by **bound-consistency
propagation followed by integer rounding of its 0/1 bound** — bound consistency
gives `x ≥ 0.5`, and integrality rounds a Boolean up to `x = 1` (equivalently
`x ≤ 0.5 ⇒ x = 0`). Call this a *rounding fixing*. Its effect is a
**Chvátal–Gomory / rounding cut**, and it can bank `δ_∅` strictly **above the LP
relaxation optimum** `LP_opt`.

This is the load-bearing fact, and it is **LP duality, not a code limitation**: no
non-negative dual multiplier vector certifies a bound above `LP_opt`. So on these
instances the converged dual *cannot* reconstruct `δ_∅`, and any valid proof
**must** contain the rounding step explicitly. The emitter's intended instrument
for that is:

  1. emit each rounded literal (`x ≥ 1`, `x ≤ 0`) as a **RUP-derived unit** —
     VeriPB re-derives it by integer unit propagation over the original rows; and
  2. **fold** that literal into the final bound `pol` (substitute the fixed value
     into the RHS: `b'_i = b_i − a_{ij}·v_j`) rather than **floor** it (subtract
     its reduced cost as if the variable were still free at its LP bound).

The final-bound `pol` (`emit_prooflog`, `src/vac.rs:2426–2566`) already implements
fold + RUP. The two gaps below are places where that mechanism is *not reached* or
*not complete* — **not** places where a stronger LP dual is missing.

> **Terminology note.** Earlier notes framed both gaps as "multi-variable
> BC-forcing" needing `materialize_forcing_multipliers` extended to the
> co-variable case, i.e. as a *dual-materialization* problem. That framing is
> misleading. `materialize_forcing_multipliers` looks for non-negative LP
> multipliers that make the *floored* reconstruction hit `δ_∅`; for a bound above
> `LP_opt` no such multipliers exist (LP duality), so the sweep is not the fix for
> either gap. The correct instrument is the rounding-cut / RUP-unit fold described
> above. "Multi-variable" only means the propagating constraint has co-variables,
> so the fixing can't be rewritten as a single-row bound.

Both example bounds below are **sound and tight** (`δ_∅ = IP_opt`, verified by
enumeration); neither gap is an unsoundness. The emitter either declines cleanly
(Gap 2) or trips a self-check guard before emitting anything unsound (Gap 1).

---

## Gap 1 — emitter panic: an *ordering* bug (BC unit floored, not folded) — FIXED

**Where (before the fix):** `emit_prooflog`, `src/vac.rs:2344`
```
thread 'main' panicked at src/vac.rs:2344:17:
fix x1=0 does not propagate
```
(the sibling assert at `2342`, `fix x=1 does not propagate`, is the `v == true`
form of the same check.)

**Smallest repro** (`panic_009891`):
```rust
let obj = [2, 3, 1, 2, 3];
let ub  = Some(5);
// equality:  2·x2 − x3 − x4 = 1
s.add_constraint(&[(v[2], 2), (v[3], -1), (v[4], -1)], 1, /*is_eq=*/true);
```
`solve()` → `δ_∅ = 3` (`= IP_opt`; enumerate: `x2=1` forced, then `x3=1` cheapest).
`LP_opt = 0.5` (`x2=0.5`). `write_prooflog` panics at `vac.rs:2344`.

**What actually happens** (traced through the emitter for this instance):

1. The **precheck accepts the bound** as fold-certifiable. With the sole nonzero
   dual multiplier `y = −2` on the equality it computes `recon_floor = −2`,
   `recon_fold = 2`, residual `δ_∅ − recon_fold = 1`, which is exactly covered by
   `x2`'s objective capacity (`obj[x2] = 1`) → `fold_bc = true`. No
   `BoundNotCertifiable`. The bound is deemed provable.

2. The reduced-cost-fixing group fixes the two **free** variables `x0=0, x1=0`
   (`δ_∅ + obj = 3+2 = 5 ≥ ub` and `3+3 = 6 ≥ ub`). For each fixing the emitter
   builds a single-variable `pol` from `ub_axiom + group dual`, then zeroes every
   *other* variable (`vac.rs:2316–2327`).

3. **The bug:** the group loop runs with `closure_val` / `bc_unit_id` still
   all-`None` — the root-closure rounding unit `x2 ≥ 1` has not been emitted yet
   (root-closure facts are only folded in *after* the group, via
   `extend_BC_closure` at `vac.rs:2359`). So `x2` takes the `_ => prooflog_floor_var`
   arm and is **floored, not folded**.

The difference is one RHS term. For the `x0=0` fixing (`d_s[x2] = −5`):
   * fold `x2=1` adds `5·(x2 ≥ 1)` → RHS `+5`; final `pol` is `−2·x0 ≥ −1`
     (`x0 ≤ 0.5`), which **propagates** `x0=0` (`cj < rhs`: `−2 < −1` ✓);
   * floor `x2` adds `5·(x2 ≥ 0)` → RHS `+0`; final `pol` is `−2·x0 ≥ −6`
     (`x0 ≤ 3`), which does **not** propagate — the `cj < rhs` self-check
     (`−2 < −6`) fails → the `vac.rs:2344` panic.

The assert is a *guard*, not memory corruption: the reconstructed unit doesn't
actually propagate the literal, so the emitter refuses to write an unsound step.

**Fix (implemented):** not a missing dual — the bound is already fold-certifiable
by the precheck. The solver now records every BC-forced closure literal as it is
discovered (`RootClosureCache` → `CertLog::bc_forced`), tagged with the rc-fixed
prefix length at which it became forced (0 = forced by the rows alone); a one-time
empty-seed root-closure pass captures the prefix-0 set. The emitter (and
`verify_rc_fix_certificate`) **consume** this ordered fact — no re-propagation —
emitting a `rup` unit for each BC literal just before the first rc-fixing group
whose `prefix_len ≥` its tag, so the group `pol`s fold (not floor) it. VeriPB
re-derives the propagation; the tag only fixes the interleave. A variable that is
*both* BC-forced and rc-fixed is derived via its BC `rup` unit and its redundant
group `pol` is skipped.

**Regressions:** `instances/fixtures/prooflog-root-forced-bc-covariable.lp`
(this smallest repro) and `prooflog-bc-forced-and-rc-fixed.lp` (the overlap case),
both veripb-verified by `tests/prooflog_tests.rs`.

**Related repros — some fixed, some a different bug:**
- `[1,0,1,1,1]` ub 2 — `2·x1 − x2 − x3 = 1`: **fixed** (root-forced BC co-variable,
  same as the smallest repro).
- `[3,3,2,2,3]` ub 4 — `x0 + 2·x1 + x2 − 2·x3 + 2·x4 = -1`: **fixed** (was the
  Infeasible-goal rc-fix panic, now the regression
  `prooflog_infeasible_bc_forced_reaches_emitter`). It solves `Infeasible` (ub below
  `IP_opt`). The rows alone BC-force `x0=0, x2=1, x3=0`; F∅IC then banks δ_∅ to 4
  and the per-step scan rc-fixes every variable (a degenerate batch at δ_∅=ub), whose
  seeded closure is bound-inconsistent → conflict. The old `pol` looked vacuous only
  because the BC-forced literals never reached the emitter (`bc_forced` dropped on the
  conflict path — see the status note at the top). With them present, the group
  `pol`s fold the closure and the proof veripb-verifies. This was **lost provenance,
  not a missing dual**.

---

## Gap 2 — `BoundNotCertifiable`: fold-capacity accounting shortfall

> **STATUS: FIXED (2026-07-07).** Two changes, both trajectory-affecting by design:
>
> 1. **Single provenance for crisp literals (solver).** The rc-fixing scans
>    (`rc_fix_candidate`) now refuse to re-fix a literal the BC closure already
>    forced to the same value — previously such a variable carried *two*
>    provenances (an rc-fixing group *and* the BC log), and the precheck/emitter
>    bucketed it as rc-fixed, dropping its fold capacity. The *disagreeing*
>    fixing is still produced (it is the `δ_∅ ≥ ub` infeasibility signal,
>    surfaced as a closure conflict by `extend_BC_closure`).
> 2. **The final `pol` folds the whole crisp closure (emitter + precheck).**
>    Every rc-fixing's derived `rup` unit id is now recorded (`rc_unit_id`), and
>    the final bound folds rc-fixed literals exactly like BC-forced ones —
>    matching the `verify_dual` identity over the *fully folded* LP the
>    converged dual lives in. Flooring an rc-fixed variable whose column the
>    dual over-charges (`lhs > obj`, e.g. `y=2` on a `+2` column of an `obj=3`
>    variable) subtracted bound the solver never paid; that was the shortfall.
>    Group `pol`s still floor rc-fixed co-variables (the group-dual identity
>    `verify_rc_fix_certificate` checks is unchanged). The precheck's fold
>    classification (`forced_to`) mirrors this: the whole converged closure,
>    no rc-fixed exclusion.
>
> Both repro classes below now emit veripb-VERIFIED proofs, including the
> "degenerate incumbent" equality (`ub=4 < IP_opt=5`): it certifies `obj ≥ 5` as
> a Bound proof, which subsumes fix direction (a) — no Infeasible-goal routing
> was needed. Regression: `prooflog_folds_rc_fixed_unit_into_final_bound` in
> `tests/prooflog_tests.rs`. Sweeps: `VACLP_FUZZ_VERIPB=1` seeds 1+42 × 4000 →
> `not_certifiable=0` (was ≈1/4k), `other=0`, `panics=0`.

**Where:** `write_prooflog` returns
`Err(ProofLogError::BoundNotCertifiable { reported, certifiable })` (clean error,
no panic), decided in the precheck (`src/solver.rs:707–804`).

**Smallest repro** (`not_certifiable_006834`, `reported=5, certifiable=1`):
```rust
let obj = [2, 3];
let ub  = Some(4);
// equality:  −x0 + 2·x1 = 1
s.add_constraint(&[(a, -1), (b, 2)], 1, /*is_eq=*/true);
```
`solve()` → `δ_∅ = 5` (`= IP_opt`; the only feasible point is `x0=x1=1`).
`LP_opt = 1.5`. `write_prooflog(...) => Err(BoundNotCertifiable { reported: 5, certifiable: 1 })`.

**What actually happens:**

* There is no free variable to reduced-cost-fix, so this never reaches a group;
  it is decided entirely in the precheck.
* Both variables are pinned by *coupled* rounding in one constraint: `x1 ≥ 0.5 ⇒
  x1 = 1`, then `x0 = 1`. The precheck's fold path banks the residual above the LP
  dual only up to the **summed objective of variables it classifies as
  forced-to-1**. It computes `recon_fold = −1`, `shortfall = δ_∅ − recon_fold =
  6`, but capacity `= obj[x1] = 3` (only `x1`), `6 > 3` → decline, with
  `certifiable = recon_floor = 1`.
* `x0`'s capacity (`obj = 2`) is dropped because the dump shows `x0` carrying a
  stale reduced-cost-fixing to **0** (`fixed = [(x0,false)]`) while the converged
  closure has `x0 = 1`. So `x0` is bucketed as rc-fixed, not forced-to-1, and its
  fold capacity is excluded.

Two distinct soft spots here, neither an unsoundness:
1. **Degenerate incumbent.** This instance has `ub = 4 < IP_opt = 5` — an
   *infeasible* upper bound. `x0` rc-fixed-to-0 while bound-consistency forces
   `x0=1` is a genuine conflict (setting `x0=0` makes the residual
   integer-infeasible), which morally should surface as a **refutation of `ub`**
   (an Infeasible proof goal concluding `obj ≥ ub`) rather than a Bound goal that
   declines. The Bound-vs-Infeasible classification for a below-optimum `ub` is the
   real weak point.
2. **Fold-capacity heuristic.** Even setting the classification aside, banking
   `≤ Σ obj` over folded-to-1 variables undercounts *coupled* rounding: the true
   banked amount (6) exceeds any single folded variable's objective.

**Fix direction (Gap 2):** (a) route below-optimum-`ub` conflicts through the
Infeasible goal (RUP contradiction → `obj ≥ ub`) rather than the Bound goal; and
(b) fold *all* rounded literals via their derived units in the bound
reconstruction, so coupled forcing banks each variable's contribution rather than
capping at a per-variable objective. Both are RUP/fold work on the emit path, not
LP-dual materialization.

**More repros:**
- `[1,3,0,2,0]` ub 3 — `−2·x0 + 2·x1 + x3 + x4 ≥ 2` (reported 2, certifiable 1)
- `[1,2,2,3,1]` ub 3 — `x1 + x2 + 2·x3 ≥ 1` (reported 2, certifiable 1)

---

## Summary

| | Gap 1 (BC folding) | Infeasible-goal rc-fix | Gap 2 |
|---|---|---|---|
| Surface | emitter panic (was `vac.rs:2344`) | emitter panic (same guard) | clean `BoundNotCertifiable` |
| Precheck verdict | **accepts** (`fold_bc`) | n/a (Infeasible goal) | declines |
| Real cause | rounding unit **floored not folded** in the rc-fix group `pol` (emitted before the unit existed) | root-closure BC literals **dropped on the conflict path**: `bc_log → cert.bc_forced` transfer sits at the tail of `vac_with_stats`, past every conflict return, so the group `pol` had no closure to fold | fold-capacity undercounts coupled rounding; below-optimum `ub` mis-routed to Bound goal |
| Bound sound? | yes | yes | yes |
| Status | **FIXED** — record BC-forced literals as an ordered fact, interleave `rup` units by prefix, fold; no re-propagation | **FIXED** — hand `bc_log` to the certificate on the conflict path too (both `prepare_pass` conflict returns); existing `pol`-fold + `prefix_len` interleave unchanged | **FIXED** — rc-fixing refuses BC-fixed literals (single provenance) + final `pol` folds the whole crisp closure incl. rc-fixed units |

The fixed gap needed no stronger LP dual: the bound is above `LP_opt`, so the
instrument is the rounding-cut / RUP-unit fold — now driven by a *consumed* solver
fact (`CertLog::bc_forced`), not by `materialize_forcing_multipliers` and not by
re-propagation on the proof path. See VERIPB.md and memories `[[prooflog-veripb]]`,
`[[prooflog-integer-bound-crisp-set]]`.

---

## Gap 3 (NEW, distinct) — Bound-goal proof *emitted but veripb-rejected* — FIXED

> **Status (FIXED).** Root cause was a VeriPB constraint-id accounting drift in
> `emit_prooflog`: each rc-fixing emits **two** database-extending lines (the
> reduced-cost `pol` and the `rup` unit) but `next_id` was incremented only
> once per fixing. Every id assigned *after* the first rc-fixing group —
> i.e. the interleaved/converged BC `rup` units — was therefore short by the
> number of `pol` lines emitted so far, and the later group/final `pol`s folded
> the *wrong* database constraints (in the smallest repro, the final `pol`
> referenced `~x4 >= 1` where it meant `x2 >= 1`), which veripb rejects at the
> conclusion. The emitter's in-memory self-checks passed because `PolBuilder`
> tracks the *intended* terms, not the file ids. Fix: `next_id += 2` per emitted
> fixing (`src/vac.rs`). The smallest repro below now veripb-verifies
> (`s VERIFIED BOUNDS 2 <= obj <= INF`), and `VACLP_FUZZ_VERIPB=1` sweeps
> (seeds 1 and 42, 4000 instances each) show `veripb_fail=0` where the prior
> yield was ≈1 per 4k.

Surfaced by the `VACLP_FUZZ_VERIPB=1` sweep while validating the Infeasible-goal
fix. On some feasible instances the **Bound** path emits a full `.pbp` (tag `ok`,
`conclusion BOUNDS <lb> INF`) that **veripb rejects** — an *invalid emitted proof*,
strictly worse than Gap 2's clean `BoundNotCertifiable` decline. **Pre-existing**
(reproduces identically with the Infeasible fix stashed) and on the **dyadic**
default backend.

Smallest repro (`veripb_fail_000174`, `δ_∅ = 2`, `VACConsistent`):
```rust
let obj = [1, 2, 2, 2];
let ub  = Some(3);
s.add_constraint(&[(v0, -2), (v1, 1), (v2, 2), (v3, -1)], 0, false);
s.add_constraint(&[(v1, 1)], 0, false);
s.add_constraint(&[(v0, 2), (v1, 2)], 2, false);
```
The precheck **accepts** (it reconstructs the bound arithmetically), but the
emitted final `pol` (with rc-fixings + a `2 d` division) does not check. More
repros: `[0,2,1,1] ub 2`, `[2,1,2,3,2] ub 5`. Yield ≈ 1 per 4k-instance sweep.
Rate on `--no-default-features` (rational) not yet measured. This is a real
emitter-faithfulness bug (VERIPB.md: "a veripb rejection … is a bug to fix at its
source"), separate from every gap above — the emitter should either produce a
checking `pol` or decline, never emit an unverifiable one.
