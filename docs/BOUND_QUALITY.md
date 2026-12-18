# Bound Quality: Directions Beyond VAC

Status: design discussion, 2026-09-08, updated 2026-10-08. Since it was
written, parts have been built: the Farkas oracle LP (§1.3, as a diagnostic),
the propagator layer and WCSP tables (§3), rows from nested supports (§7), and
integer conflict analysis with learned rows (§2.1; ALGORITHM.md §9.5). §8
records the directions discussed after learned rows landed, and supersedes
the order of §6. §9 (2026-12-18) asks what the least-squares oracle can say
about an infeasible LP relaxation. The purpose is to record what each direction would entail,
which questions decide its value, and the order in which to attack them.
`ALGORITHM.md` is the reference for the solver as it stands; this document
assumes it.

Four directions: a simplex-derived improving direction (§1), more integer
reasoning in conflict analysis (§2), propagators for structured row groups
(§3), and learned rows from element-wise max of Farkas rays, stored outside
the working model and activated lazily (§4). §5 is the measurement plan, §6
the order, §7 what is still open, §8 the directions of 2026-10. Two things
are taken as given: the solver being used as the bounding engine of a search,
and the validity of the element-wise max derivation.

## 0. Two facts that shape everything below

### 0.1 The projection step is already direction-agnostic and exact

The elementary projection step (`ALGORITHM.md` §10–11) takes a vector of row
multipliers, folds the fixed literals into the effective right-hand side, and
sweeps the reduced-cost breakpoints and slack caps exactly. That sweep is a
bound-flipping dual ratio test: it keeps moving past breakpoints while the
slope stays positive and stops at the maximal improving step. It does not care
where the multipliers came from. Conflict analysis happens to be the only
producer today, but any source of row multipliers — a simplex pivot row, a
Farkas ray from an external LP solver, a rounded aggregate, a cut — plugs into
the same contract with **no soundness exposure**: a useless proposal costs
work, never bound and never dual feasibility.

Consequence: floating point can do the *search* for a direction as long as
exact arithmetic does the *step*. Most of the tension between "use a real
simplex" and "keep the rational guarantees" disappears once the two roles are
separated this way.

### 0.2 What VAC-consistency certifies, and the gap it leaves

The solver's wipeout detector is per-row reasoning on the θ-crisp subproblem:
bound propagation plus a single-row knapsack relaxation priced by the row's
slack multiplier (§7). Convergence means no single row, given the propagated
bounds, exhibits a wipeout. The distance from `δ_∅` to the LP optimum is
therefore exactly the class of subproblems that are propagation-consistent but
LP-infeasible — the multi-row Farkas arguments propagation cannot construct —
plus whatever the tolerance forgoes.

That distance has never been measured on the corpus. `NOTEBOOK.md` records no
comparison of a converged `δ_∅` against `LP_opt`, and no decomposition of the
remaining gap into the LP part and the integrality part. All four directions are
sized by it, so measuring it comes first (§5).

Prior, to be tested rather than trusted: on clausal MaxSAT the LP relaxation is
itself weak (`x = ½` satisfies every clause of length ≥ 2), so VAC is probably
close to `LP_opt` there and the room is almost entirely LP → IP. Direction 1
matters on cardinality- and PB-heavy encodings and on MIPLIB-style rows;
direction 2 is where a MaxSAT bound has to come from.

## 1. Direction 1: a simplex step from the VAC dual

### 1.1 What "construct a basis for the current solution" actually entails

The dual point VAC converges to is generically not a vertex. Directions are
conic combinations of reason rows, not pivot rows, and no basis is maintained.
So the first step is not a pivot but a **crossover**: push the dual-feasible
point to a vertex without losing feasibility or objective. That is a sequence
of up to `m` null-space directions on the active set — each a linear solve —
before the first simplex iteration exists.

Dual simplex pricing then needs primal basic values `x_B = B⁻¹(b − N x_N)` to
pick the leaving variable. VAC has no primal point at all; it has a partial
0/1 assignment (the crisp closure) and a dual. So the primal side has to be
built from scratch as well.

After that come factorization and updates, on `m ≈ 10⁵–10⁶` for the larger
corpus instances. In exact arithmetic, in-house, this is not a realistic
target: SoPlex's exact mode and QSopt_ex both search in floating point and
rationalize only the final basis (one exact sparse LU, one exact solve), and
continue in rationals only for the handful of pivots the rounding cost them.

### 1.2 The dyadic backend is not the obstacle it looks like

A pivot-row direction has rational entries, but a direction is a ray: scaling
by `det(B)` makes it integer (Cramer), and scaling is free. The step is
already rounded down to a representable dyadic when necessary. So
representability of the *direction* is not the problem.

The actual tension is elsewhere. If the direction is computed in floating
point and rounded to a dyadic vector, its coefficients on the basic columns
are not exactly zero, those reduced costs move off zero after the step, and
basicness is lost. A true basis needs exact directions. A floating-point
direction gives a *simplex-flavoured proposal*, not a simplex iteration. One
can have exact linear algebra or floating-point search, not a maintained basis
with both.

### 1.3 The better cut of the same idea: a Farkas oracle, no basis of ours

What the solver lacks relative to `LP_opt` is a wipeout detector stronger than
propagation (§0.2). That does not require *our* dual to be basic. It requires
deciding LP feasibility of the crisp subproblem, and when infeasible,
obtaining the certificate.

Define the subproblem at threshold θ:

- variables with both reduced costs below θ are free in `[0, 1]`; all others
  are at their cheap bound;
- rows with a positive slack multiplier are treated as **tight** (their slack
  column has positive reduced cost, so its cheap value is 0);
- equality rows stay equalities; the root closure and reduced-cost fixings are
  folded as today.

Hand this feasibility LP to an external solver. Two outcomes:

- **Infeasible.** The Farkas ray is a vector of row multipliers whose
  aggregate is violated over the box — a direction with positive effective RHS
  by construction. Pass it to the exact sweep. It either yields a positive
  step (bound gained, dual updated, certificate intact) or, if the rounded ray
  is no longer improving in exact arithmetic, is discarded like any other
  candidate.
- **Feasible.** The feasible point is complementary to the current dual by
  construction of the subproblem, so at θ → 0 the current dual is optimal for
  the (reduced) LP and `δ_∅ = LP_opt` of the LP reduced by the fixings. This is
  a **proof of LP optimality**, which the solver has never been able to state.

This is the OSAC-by-LP formulation made incremental: the oracle warm-starts
between steps (only bounds and the tight-row set change), it works on the free
support rather than the whole instance, and nothing in the certificate depends
on it being right. It also answers the objection that we cannot match a
production simplex: we do not try. HiGHS (MIT, callable through the cxx bridge
already in the tree) or SoPlex would be the oracle; the projection machinery
stays the certifier, and the proof log is unchanged because the final `pol`
uses multipliers.

### 1.4 Open questions, in the order they should be answered

1. **Free-support size at convergence.** The oracle's cost is the size of the
   subproblem, not of the instance. Instrument the converged state: number of
   free variables and of rows touching them, per corpus instance.
2. **Ray density.** VAC directions are sparse by construction; Farkas rays need
   not be, and the projection cost is per support entry. Measure on the
   instances where the oracle finds infeasibility.
3. **Exact-test failure rate.** How often does the floating-point ray, once
   rounded, fail the exact positive-RHS test? Near-degenerate subproblems will
   return rays that certify nothing exactly; a tolerance-based stop is needed
   and its threshold has to be measured, not guessed.
4. **Schedule.** Finisher versus replacement. The recommendation is finisher:
   invoke when a θ level at `θ ≤ τ` yields nothing, for some `τ` above the
   tolerance. Replacing the VAC loop with the oracle throughout is a different
   solver and should be compared on certified bound per millisecond, not on
   gain per projection.
5. **Interaction with integer reasoning.** With BC-forced and rc-fixed
   literals folded, `δ_∅` can already exceed the LP optimum of the original
   problem. The oracle then certifies optimality of the *reduced* LP, which is
   the right object (the dual is a dual of the reduced LP — see `VERIPB.md`,
   "Integer Bounds and Folding"). Nothing new, but worth stating in the code.

### 1.5 Related work: leaving a coordinate-ascent fixpoint

Dual block-coordinate ascent for MAP inference (TRW-S, MPLP, max-sum
diffusion) has the same failure as VAC: it stops at points that are not
LP-optimal. The literature offers these remedies.

- **Switch to ε-descent at the fixpoint.** Schwing, Hazan, Pollefeys &
  Urtasun, *Globally Convergent Dual MAP LP Relaxation Solvers using
  Fenchel-Young Margins*, NIPS 2012. Coordinate ascent runs until its gain
  falls below a threshold, then the solver switches permanently to steepest
  ε-descent. The direction is the minimum-norm point of an approximated
  ε-subdifferential, found by a QP. Their ε plays the role of our θ. They
  report that coordinate ascent stalls on about 20% of spin-glass instances.
- **Constraint propagation over the reals.** Dlask & Werner, *Bounding Linear
  Programs by Constraint Propagation: Application to Max-SAT*, CP 2020. This
  is VAC with a threshold δ that is divided by 10 at each fixpoint, and it
  propagates over the reals rather than to integer bound consistency. They
  note that with δ = 0 the method can converge to a point that is not VAC.
  Results on 1855 MaxSAT-2018 instances: 802 exact, gap below 1e-6 on 1644,
  and 3.3× faster than Gurobi.
- **Relative-interior rule.** Werner, Průša & Dlask, *Relative Interior Rule
  in Block-Coordinate Descent*, CVPR 2020. If each block update picks a point
  in the relative interior of the block's optimal set, then every fixpoint
  satisfies a local-consistency condition. VAC's termination test is already
  a consistency test, so the rule matters here only for pure block steps such
  as F∅IC.
- **Smoothing.** Savchynskyy, Schmidt, Kappes & Schnörr, *Efficient MRF
  Energy Minimization via Adaptive Diminishing Smoothing*, UAI 2012. The
  non-smooth dual is replaced by an entropy-smoothed dual, which gradient
  methods can optimize. The smoothing is reduced adaptively, and the method
  converges to the LP optimum.
- **Bundle methods.** Kappes, Savchynskyy & Schnörr, *A Bundle Approach to
  Efficient MAP-Inference by Lagrangian Relaxation*, CVPR 2012. A cutting-plane
  model of the non-smooth dual with a proximal term; the minimum-norm
  subproblem is Schwing's QP in another guise.
- **ADMM.** Meshi & Globerson, *An Alternating Direction Method for Dual MAP
  LP Relaxation*, ECML-PKDD 2011, and Martins et al., AD³ (ICML 2011 /
  JMLR 2015). These converge globally but approach the optimum slowly and give
  no certified intermediate bound unless the dual is repaired.
- **Frank-Wolfe.** Schwing, Hazan, Pollefeys & Urtasun, ICML 2014:
  Frank-Wolfe on a smoothed dual, with a block-coordinate variant.
- **Surveys.** Tourani, Shekhovtsov, Rother & Savchynskyy, *Taxonomy of Dual
  Block-Coordinate Ascent Methods for Discrete Energy Minimization*,
  AISTATS 2020, and MPLP++ (ECCV 2018).
- **First-order LP.** PDLP (Applegate et al., NeurIPS 2021) is restarted PDHG.
  It needs a well-specified primal-dual pair to start from, and we found no
  published warm-start results. Deferred: see the discussion of 2026-09.
- **Learned updates.** DOGE-Train (Abbas & Swoboda, CVPR 2022) learns
  non-parametric updates that preserve dual feasibility. It is a different
  research direction.

Effort: a Farkas-oracle finisher on HiGHS is weeks (FFI, subproblem
extraction with incremental bound updates, ray-to-direction adapter, tests). An
in-house exact dual simplex is months and would be slower than the oracle.

## 2. Direction 2: more integer reasoning

### 2.1 Direction 2a: saturation and division during conflict analysis

**Value.** Conflict analysis today returns the raw conic combination of the
reason rows (§9.1) — an LP object, implied by the relaxation, so the direction
it yields cannot push `δ_∅` past `LP_opt` except through the bound-consistency
forcing that happens around it. Ceiling division and saturation make the
aggregate integer-valid but LP-unimplied, and the step along it can bank bound
above `LP_opt`.

It also attacks the postponed problem of §9.4 directly. The observation at the
centre of RoundingSat is that pseudo-Boolean resolution without division can
lose the conflict — the resolvent is implied but satisfiable — and that
dividing the reason by the pivot coefficient (after weakening what must be
weakened) keeps the resolvent conflicting. The `R ≤ 0` vacuous resolvent that
§9.4 rejects is that phenomenon; the ceiling on the right-hand side is exactly
what lifts `R` back above zero. So 2a is a robustness change as well as a
bound change.

On pure clausal input the gain from saturation is limited to literals that
enter the aggregate twice (a variable introduced through two reasons, which
propagation-derived directions do produce: `Direction::in_dirty` exists because
of it). Division pays on cardinality and PB rows.

**First step: a counting diagnostic, before any machinery.** Instrument
conflict analysis to record, per resolution and per final aggregate, whether
saturation or division would strictly tighten the row, and what the exact
projection step would gain with the rounded row versus the raw one. Read-only,
zero risk, and it says whether the rest of this section is worth building on
the corpus we have.

**The two-row view (per resolution step).** At each resolution the analysis
holds exactly two constraints: the running aggregate `D` and the reason row
`E`, both over 0/1 variables with the root closure folded. That is a small
enough system to solve to *fractional* optimality under the current reduced
costs as objective — a two-row LP over a box, a one-parameter knapsack search
or a tiny simplex. The fractional optimum `x*` is what MIP separation needs and
what VAC otherwise lacks:

- it gives the LP bound of the two-row subsystem, so the difference to the
  two-row *integer* optimum is the room any strengthening of this resolvent can
  win — a per-step measurement that says whether a cut is worth deriving;
- it gives MIR the complementation choice. On a pure 0/1 row MIR is a
  Chvátal–Gomory cut after complementing a subset of variables chosen from
  `x*` and picking the divisor from a coefficient (Marchand–Wolsey); the pivot
  variable is typically fractional in `x*`, which is precisely what a conic
  combination cannot cut off and rounding can;
- with a small support, the two-row 0/1 knapsack polytope can be attacked
  directly (enumeration or DP) to find the strongest valid inequality violated
  by `x*` — an upper bound on what any cut family can achieve at that step.

What must hold for a strengthened resolvent to be *used*: it must stay
conflicting for the crisp closure (positive effective RHS, positive initial
slope), and it must have a derivation the proof log can emit. MIR-on-0/1 is
CG-derivable (literal axioms, multiplication, division: one `pol` line). More
general two-row cuts — those from lattice-free sets, Andersen–Louveaux–
Weismantel–Wolsey and successors — are aimed at tableau rows with continuous
nonbasic variables and do not obviously buy anything over CG on a pure 0/1
two-row system; they also lack a one-line derivation. Stay with CG/MIR.

**Where to round.** Two choices, both to be measured:

- *final aggregate only*: one derived row per projection, the simplest
  reification;
- *reason-side at each resolution*: RoundingSat's choice, keeps the conflict
  alive through the traversal, but every weakening gives something up.

**Reification — the design that the user's framing points at.** The dual state
already keeps derived unit rows as first-class certificate rows with their own
multipliers, kept out of the propagation matrix (`ALGORITHM.md` §5). A rounded
aggregate is the same object for a non-unit row: a **derived row** `D` with a
cutting-planes derivation from existing rows, its own slack multiplier, and
the invariant that `δ_∅` is exactly the value of the complete certificate. The
direction carries a coefficient on `D`; applying the step moves `D`'s
multiplier; the cost the direction stashes in `D`'s slack is then real dual
mass on a real row.

The design decision is whether `D` joins only the certificate or the **working
model**. It should join the working model:

- a row with a positive multiplier must take part in propagation with its
  slack price, or later conflict analysis can never build a direction that
  lowers that multiplier and the mass is stranded;
- the incremental `add_constraint` already preserves dual state, so the
  plumbing for "a row appears mid-solve" exists;
- a derived row in the propagation matrix is a *learned constraint*: later
  wipeouts are found with less propagation. That is a second benefit, and the
  reason to expect derived rows to pay even when their own step is small.

What this brings in:

- **Row lifecycle.** Every rounded analysis adds a row, so there is a pool.
  Rows with a zero multiplier can be deleted freely (subject to proof-log
  `del` bookkeeping if a kept row was derived from them). Rows with a positive
  multiplier cannot be deleted without losing bound. This is the cut-pool /
  learned-clause-deletion problem, with the multiplier as the activity score
  nature provides. Shared with 2b, so not wasted.
- **Proof log.** Native. Each kept row is one `pol` with `d`/`s`; the builder
  already performs literal-normalized division. The final bound `pol`
  references derived row IDs by their multipliers. This matches the principle
  that the emitter logs what the algorithm did and derives nothing itself.
  Stored per row: the `(row, multiplier)` list, the divisor, the saturation
  points. One subtlety: conflict analysis works on rows with the root closure
  folded into the RHS, so dividing the folded row is dividing *row + literal
  axioms*; the emitter adds those axioms before the `d`, as the row-reduction
  map already does for unit rows.
- **Validity scope.** A derived row is valid under the fixings in force when
  it was derived. Root fixings under a fixed upper bound are permanent
  because the API forbids relaxing the bound, so derived rows are permanent
  too. Adding constraints later keeps them valid. `modify_constraint` and
  `decompose_slack` on a *source* row of a derived row do not: the derived row
  must be dropped, or the modification refused. `modify_constraint` currently
  replaces a row arbitrarily (it may relax), so this needs a rule before
  derived rows exist.
- **Backend.** No issue. Derivations stay integer; division keeps coefficients
  small, which helps the `i64` base rather than hurting it.

### 2.2 Direction 2b: MIP cuts in conflict analysis

**The reframing that makes it tractable.** MIP separation is against a
fractional primal `x*`; VAC has none globally (§1.1), although 2a's two-row
view provides one locally. What VAC has globally is a dual state and a partial
0/1 assignment. The useful notion is **dual separation**: a valid inequality is
useful iff its single-row knapsack relaxation, priced by the current reduced
costs, cannot be satisfied at zero cost — iff the single-row projection
(F∅IC, §6.2) on it banks bound. So a cut integrates as:

1. derive a valid row (with a loggable derivation);
2. run the existing single-row projection on it;
3. keep it if its multiplier ended positive, otherwise drop it.

No machinery beyond 2a's row lifecycle. The hierarchy this sits in:

    propagation  <  LP feasibility of the crisp subproblem  <  LP + cuts  <  IP feasibility
                    (direction 1's oracle)                      (2b)

with 2a being the orthogonal move of making the *explanation* of a wipeout
integer-strong rather than the *detector*.

**Cut families ranked by fit:**

1. **Chvátal–Gomory / division** — that is 2a.
2. **Lifted cover inequalities** on the aggregated row. The aggregate is a
   knapsack, the crisp closure hands over the cover, and sequential lifting is
   knapsack work the solver already has code for.
3. **Zero-half / odd-cycle cuts.** The classic strengthening of clausal LPs
   (odd cycles are what separates the Max-2-SAT LP from the integer hull).
   Separation against a 0/1 partial assignment among the free variables is a
   graph search. Highest expected value for MaxSAT specifically.
4. **Clique cuts** from the conflict graph of binary clauses. Better as
   preprocessing rows than inside conflict analysis; short CP derivation.
5. **MIR** in the global sense. Needs a fractional point and a continuous
   relaxation; least natural globally. Locally, in the two-row form of §2.1,
   it is the natural thing to try first, and conflict analysis hands it the
   row aggregation MIP solvers otherwise have to search for.

**Cheapest possible experiment, needing nothing new:** add clique and odd-cycle
rows as ordinary constraints *before* solving and see whether the converged
bound moves. That prices the cut families on this corpus before any design.

## 3. Direction 3: propagators for structured row groups

**Status (2026-09-23).** The propagator layer and species 2 (WCSP cost
functions) are implemented: ALGORITHM.md §7.4 describes the layer (families,
the priority queue, watches, idempotence, reasons that a family explains
itself), §7.5 the table propagator, and NOTEBOOK.md records the measurements
from "WCSP input through the local polytope" onward. Two design points below
came out differently from how they were first written, and are marked where
they stand. Species 1 (flows, alldifferent) is not started. Its explanation is
a combination of the normalization rows of a Hall set and the rows of its
values, known only to the propagator when it fixes a variable; the `data`
field of a family's reason exists to record it.

### 3.1 What a group propagator is, in this solver's terms

Conflict analysis produces a set of duals: multipliers over rows whose
aggregate is violated by the crisp closure, which the projection step then
turns into bound. A group propagator does the same job for one structured
subset of rows, faster and possibly stronger than row-by-row propagation, and
hands its output to the *global* analysis in the same currency. Concretely,
for a group `G` of rows it must, given the trail and the current multipliers
of `G`'s rows:

- report the literals `G` forces and whether `G` is wiped out;
- for each such deduction, supply a set of duals over `G`'s rows whose
  aggregate forces the literal (or is violated). The global analysis consumes
  that aggregate as a reason row — it needs a nonzero coefficient on the pivot,
  which an aggregate that forces the pivot has by construction — and
  everything below (elimination, step, certificate, proof log) is unchanged.

The Lagrangian-relaxation analogy holds with one difference: relaxation only
wants the substructure's optimum, whereas here the substructure has to yield
implications with duals, so that a wipeout spanning several substructures is
still resolved by the one global conflict analysis. That is what keeps our
conflict analysis rather than replacing it.

Two consequences of the reason contract in `ALGORITHM.md` §8, minor but
real: a reason is reconstructed at its `antecedent_end` cutoff only if
resolved, so the propagator must be able to re-derive its duals for a trail
*prefix*; and it must be resettable to the root closure cheaply, since each θ
iteration restarts propagation from there (§6.3) and guided replay re-executes
propagator calls in order (§7.3). A group is one propagator in that queue.

### 3.2 Three species of structure, worth different things

1. **Network submatrices, flows, alldifferent.** Totally unimodular, so the
   group's LP has integral vertices *and integral duals*. Min-cost flow
   (bipartite matching for alldifferent) is an exact Farkas oracle for the
   group — direction 1's oracle restricted to a substructure, but
   combinatorial, exact, and with integer potentials, so no rational
   arithmetic at all. Propagation is Hall-set strength, well beyond per-row
   knapsack reasoning; the duals are cut-based Farkas multipliers (0/±1
   potentials), LP-valid, so certificate and proof log are untouched. A win
   on both bound and speed wherever the structure exists. Detection: SCIP's
   network-matrix detection (Bixby–Cunningham style); user declaration first.
2. **WCSP cost functions in the local polytope encoding.** The rows are the
   marginalization equalities; their multipliers are the reparametrization
   messages of dual decomposition (Schlesinger's LP, MPLP, TRW-S).
   Propagating a cost function under the current multipliers is soft-arc-
   consistency reasoning priced by our dual — toulbar2's per-function
   reasoning as a propagator of the LP VAC, with the rows still in the
   certificate. It replaces knapsack reasoning over `O(d²)` rows per function
   with a `d × d` minimum scan. The LP ceiling is the same (the local
   polytope LP *is* what the rows say), the fixpoint may differ, the win is
   speed. The duals it supplies are dual arguments on the local polytope,
   hence LP-valid.
3. **Cardinality and PB encodings arriving as CNF** (totalizer, sequential
   counter). Relevant only for pre-encoded input; when the encoder is ours,
   the PB row goes in natively, which is already supported.

### 3.3 Design points

- **Explain only, or also move duals?** Explain only, at first: all dual
  motion through the global analysis and projection step. (Built: tables
  also make one directional arc consistency pass of single-row dual steps
  before F∅IC, which is what lifts the preprocessing bound from 0 on WCSP
  inputs; ALGORITHM.md §7.5.) The natural second
  step is a single-group projection — solve the group's LP exactly under the
  current reduced costs (min-cost flow, message passing) and bank its optimum
  — which is F∅IC (§6.2) over a structure instead of a row, and where the
  Lagrangian flavour actually lives. Backend caveat: network duals are
  integral, local-polytope duals are rational in general, so the dyadic
  backend may have to round such a step downward as it does today.
- **Group rows leave the ordinary queue.** Otherwise the work is done twice.
  The propagator must then subsume the row-by-row reasoning it displaces
  (bound propagation on each row), or it is weaker on the cases the rows
  caught alone.
- **Width of explanations.** A flow-cut explanation is sparse in rows and can
  be wide in variables. The projection cost is per support entry, as for any
  wide direction (see §4.4).
- **Working matrix interaction.** The folded working matrix and the enqueue
  scan need a group to expose cheaply which of its variables moved. Rows of a
  group with fixed variables folded out use the existing row-reduction map.
- **Annotation API and invalidation.** Structure is declared on constraint
  IDs. (Built differently: instead of dissolving a group when a member row is
  modified, every solve re-checks each declared group against its rows as they
  are and propagates a group that no longer fits row by row, so the group comes
  back if the rows do.) Detection, when it
  comes, is a presolve pass that produces the same annotations.

### 3.4 Measure before building

The detector alone gives the deciding number: the share of propagation time
spent in rows it would assign to a group, per corpus instance. For WCSP
inputs that share is near 100% by construction; for MaxSAT it is whatever
cardinality structure survives encoding; for MIPLIB it is the network share.

## 4. Direction 4: learned rows from element-wise max of Farkas rays

### 4.1 The object

The solver is used as the bounding engine of a search (assumed given). At a
failed node the Farkas ray of the failure is a row valid under the node's
path. For a node whose children failed under `x = 1` with `C₁ ≥ l₁` and under
`x = 0` with `C₂ ≥ l₂` — both in literal-normalized form, all coefficients
non-negative — the learned row is the **element-wise** combination

    max(C₁, C₂) ≥ min(l₁, l₂)     e.g.  x → 2y + 3z ≥ 2,  ¬x → 3y + 2z ≥ 3   ⇒   3y + 3z ≥ 2

valid unconditionally (whichever branch a solution lies in, its row holds and
the combination dominates it), and a **linear row** — so it can be a reason,
a direction component, and a certificate row like any other. It is not
LP-implied: the LP resolvent of the same two rays, with the tightest lifting
of the conditions (`C₁ − l₁x ≥ 0`, `C₂ + l₂x ≥ l₂`, combined to cancel `x`),
is `12y + 13z ≥ 6` here, and `3y + 3z ≥ 2` cuts off `(y, z) = (½, 0)`, which
the resolvent admits. A positive multiplier on a learned row therefore lifts
`δ_∅` above `LP_opt`, as bound-consistency forcing already does, and the
guarantee that remains is `δ_∅ ≤ IP_opt`. Certifying the derivation in VeriPB
is not straightforward; it is deferred, and taken as given here.

What a leaf ray looks like matters for everything below. A node fails when
`δ_∅ ≥ ub`, and the certificate of that is the node's converged dual: the
whole multiplier vector plus the rc-fixing groups and BC units. Expanded, it
is the **reduced-cost row**

    obj(x) ≥ δ_leaf + Σ_j rc_j ℓ_j        (under the node's path)

— the same row the rc-fixing predicate reads, with width = number of
variables with nonzero reduced cost at the node and, once the objective cut
is folded, right-hand side = the gap. Element-wise max over siblings takes
the coefficient-wise maximum and the minimum right-hand side. This is the
bound-exceeding conflict of MIP conflict analysis, with the disjunction
replaced by the element-wise max.

**The root row is the optimality certificate.** With `δ_leaf ≥ ub` at every
leaf, the max carried to the root is the unconditional

    obj(x) ≥ min_leaf δ_leaf + Σ_j rc'_j ℓ_j  ≥  IP_opt

where `rc'_j` is the smallest reduced cost the leaves place on the *same*
side of `x_j`, and 0 where they disagree on the side. It is a global,
integer-valid reduced-cost row at the IP optimum: it carries the bound
`obj ≥ IP_opt`, a reduced-cost vector to fix against, and it stays valid
under later added constraints and a tighter incumbent. Its derivation is a
tree — a case split at every internal node — which no conic combination of
the original rows can reproduce, since a conic combination proves at most
`LP_opt`. The maintained certificate can *use* the row (a row with a
multiplier, like a derived unit row) but cannot *derive* it; that is the
deferred VeriPB question. Internal rows are conditional strengthenings whose
value is reuse at nodes sharing their prefix; the root row's value is the
certificate and the warm bound.

**The max is representation-sensitive.** Two dead children `x → ȳ ≥ 2` and
`¬x → z̄ ≥ 2` (each unsatisfiable over the box) combine to `ȳ + z̄ ≥ 2`,
which is satisfiable: the infeasibility both carried is lost. Weakening each
to `0 ≥ 1` first gives `0 ≥ 1` at the root. So the rule is not monotone in
the strength of its inputs; it is strongest when the two rows are written
over a *common support*, and children must be canonicalized toward each
other — weakened, divided, saturated — before combining. The example above
shows the mild form: dividing both rows by 3 first yields `y + z ≥ 1`
directly rather than `3y + 3z ≥ 2`. Whether the root row actually reaches
`IP_opt` is decided by this canonicalization.

**Basis choice is a strength knob, not a validity requirement.** The
domination argument needs only `x_j ≥ 0`: for `x` in branch 1,
`Σ_j max(a₁ⱼ, a₂ⱼ) x_j ≥ Σ_j a₁ⱼ x_j ≥ l₁`, whatever the signs. So the
solver's signed-variable form works directly, with no complement machinery.
But per variable either row may be written over `x_j` or over `x̄_j`, the
choice changes the result, and where the two leaves put reduced cost on
opposite sides of `x_j` that variable contributes nothing to `rc'`.

### 4.2 The problem: width

Learned rows are wide (the union of nonzero-rc supports, tending toward all
variables up the tree) with a **small right-hand side** (the minimum gap).
That combination is what makes them expensive and hard to shrink:

- **Weakening cannot narrow them.** Dropping literal `j` costs `a_j` of
  right-hand side; with `l = min gap` and coefficients of the order of the
  reduced costs, a few drops make the row vacuous (`3y + 3z ≥ 2` loses both
  literals). Chvátal–Gomory division shrinks *coefficients* (`3y + 3z ≥ 2` →
  `y + z ≥ 1`), never width.
- **Width grows with height.** Coefficients are maxima, right-hand sides
  minima; the root row is the widest. It is also the certificate (§4.1), so
  width is the price of the strongest row, not a sign of a weak one. Which
  internal rows to keep for reuse is a choice, not "all".
- **Every cost in this solver is per support entry.** A row in the working
  model costs `O(w)` per propagation, `O(w log w)` per knapsack call, is
  enqueued whenever *any* support variable moves (for a dense row: always),
  and a direction through it has `O(w)` dirty variables for the step, the
  rc-fixing scan and the working-matrix update. With `k` such rows of width
  near `n`, `k·n` competes with the original `nnz`, and that is the LP
  grinding to a halt in our terms.

So the row is never in the LP in the MIP sense. In this solver it must be a
row whose participation is gated — which the architecture already
half-provides.

### 4.3 Storage: the trie is the search tree's prefix structure

A row learned at a node is conditional on that node's remaining path prefix
`p₁ … p_d` (the root's is unconditional). Lifted, it is the ordinary row
`C + l·Σ_i (1 − p_i) ≥ l`, usable at any node, whose "condition part" is
satisfied at zero cost as soon as one `p_i` is cheaply false. Storing rows
in a trie keyed by decision prefixes shares exactly that condition part: a
subtrie is dead, in one check, while any prefix literal can be falsified at
no cost. Merging isomorphic subtries into a diagram needs identical rows at
the merged nodes; after canonicalization (normalization, saturation,
division) that is plausible for the condition structure and unlikely for
bodies made of reduced-cost vectors. Bodies are stored explicitly — a max
row is no longer a combination of rows, so the sparse-over-rows
representation of a ray is lost at the first max.

### 4.4 Activation: not fixedness, but zero-cost cover

Bound propagation on a row fires only once enough of its literals are fixed,
so activating a row when its literals become crisp is exact for it. Knapsack
propagation is different: the row can force a literal, or show a wipeout,
when nothing is fixed — every literal slightly below θ, with the cheapest
completion still costing θ or more. A fixedness gate under-detects there.

The gate that is exact for both is the **zero-cost cover**: let `W₀` be the
weight of the row's literals whose true side has reduced cost exactly zero,
and `a_max` the largest such coefficient. If `W₀ − a_max ≥ l`, the row is
satisfiable at zero cost with any one literal removed, so it forces nothing
and is not violated, at any θ. Only when that fails can the knapsack fire,
and only then is it run. Three properties make this cheap:

- a reduced cost leaves zero only on a projection step's dirty variables, so
  the cover is re-checked incrementally, exactly where the enqueue scan
  already looks;
- the cover is a watched-weight scheme: keep enough zero-cost literals to
  reach `l + a_max` and re-check only when a *watched* one moves. Because
  `l` is the minimum gap, the watched set is small however wide the row —
  the same fact that makes the row hard to weaken makes it cheap to gate;
- for the lifted condition part the gate reduces to "some prefix literal is
  free at zero cost", which the trie walk answers per subtrie.

For an active row, the knapsack itself can stay far below `O(w log w)`: with
`l` small relative to the coefficients the cheapest completion is a few
literals, a selection by cost-to-coefficient ratio rather than a sort.

### 4.5 Traversal: which stored rows the knapsack fires on

After a projection step, and after every decision or backtrack of the search,
the question is whether the knapsack propagator (§7.2) would fire on some
stored row, and on which. The stored rows are outside the working model, so
their multipliers are zero; that fixes what "fire" means for them.

**What the knapsack does on a row with multiplier zero.** The LP-based
propagator on a row is the fractional covering knapsack over its free
literals, priced by the reduced costs, with the row's multiplier as the price
of surplus. Its dual value `y` is the marginal cost of covering the reduced
right-hand side with the cheapest free literals. Its forcings are gated on `y > θ`, and a
free literal costs less than θ with an integer coefficient of at least one,
so its ratio is below θ: a row whose multiplier is zero is never *forced* on
by the knapsack propagator during a θ level. Its conflict needs `y` to exceed
the row's own multiplier, and that does not happen either — across 414,765
knapsack solves inside θ levels on `af-synthesis-stb-50-200-5`, `y` never
once exceeded the multiplier, and in 414,728 of them both were zero because
literals costing nothing already covered the row's reduced right-hand side.
(The propagator
fires inside a θ level only through the slack price of a row whose multiplier
already exceeds θ: on `af-synthesis-stb-50-200-5`, 1,499 such forcings
against 377,223 bound forcings and no LP-dual conflict among 33 conflicts; on
`judgment-aggregation-kemeny-00043`, none against 26.4 million bound forcings
and 78 conflicts; on `problem.lp` with upper bound 200000, none against 15.4
million bound forcings and 1,712 conflicts — measured 2026-09-10 with
`--debug`.) Those figures are for the rows of the working model, not for
stored rows; what they establish is that the propagator's own criterion is
inert here, so the traversal needs its own. What a stored row *can* do is bank
bound through the single-row projection of §6.2: raising its multiplier
from 0 by `t` gains

    t·l' − Σ_ℓ max(t·a_ℓ − cost(ℓ), 0)

over its unfixed literals, with `l'` the right-hand side left after folding
the fixed ones. That expression is the Lagrangian of the covering knapsack in the
multiplier `t`; its maximum is at `t = y`, and by LP duality the maximum
*equals* the knapsack optimum

    V_r = min { Σ_ℓ cost(ℓ)·ℓ : Σ_ℓ a_ℓ·ℓ ≥ l',  0 ≤ ℓ ≤ 1 }.

So "the knapsack fires on stored row `r`" means `V_r > 0`, and `V_r` is the
bound that activating `r` banks at once. Afterwards the row has a positive
multiplier, sits in the working model, and propagates like any other; the
trie is no longer involved. `V_r = 0` iff the row is satisfiable at zero
cost, which is the `W₀ ≥ l'` half of the gate of §4.4 without the `a_max`
term: the knapsack criterion is the LP one, and it is decided by the
zero-cost weight alone.

**The lifted row's value along a path.** A row stored at node `v` with prefix
`p₁ … p_d` is, lifted, `C_r + l_r·Σ_i p̄_i ≥ l_r`. Every prefix negation
carries the coefficient `l_r`, so one of them covers the row by itself and a
fractional cover never uses two: only the cheapest matters. Write

    cost(p̄_i) = 0   if p̄_i is free at zero cost, or fixed true (p_i refuted)
               = ∞   if p_i is fixed true (decided, or forced)
               = the reduced cost of p_i's false side otherwise

and `c(v) = min_i cost(p̄_i)` over the path. `c` is non-increasing down the
trie, `c(root) = ∞`, and along the current search path `c = ∞`. The lifted
row's value is the fractional cover of `l'` by the body literals together
with one extra literal of cost `c(v)` and weight `l_r`:

    V_r(v) = min_{f ∈ [0,1]}  f·c(v) + V_r^body((1 − f)·l')

where `V_r^body(·)` is the body's knapsack value as a function of the
right-hand side — convex, piecewise linear, computed by the greedy in ratio
order, and `∞` where the free body literals cannot reach it. Two
consequences:

- `V_r(v) > 0`  ⟺  `c(v) > 0` and `V_r^body(l') > 0`. One prefix literal
  free at zero cost kills the row, whatever its body — the "one check" of
  §4.3, exact for this criterion.
- `V_r(v) ≤ min( c(v), V_r^body(l') )`, and `V_r(v) = ∞` — the stored row is
  violated under the current fixings, a conflict inherited from an earlier
  failure — iff both are `∞`.

**The recurrence.** Define per node the *bottleneck value*

    B(v) = max( max_{r at v} V_r^body(l'_r),  max_{c child of v} min( cost(p̄_c), B(c) ) )

the largest, over rows in the subtrie, of `min(V_r^body, c)` with `c` taken
over the prefix *below* `v`. It is path-independent, so it is a bottom-up
quantity with the structure of a widest-path computation: max over rows and
children, min over edges. With `c(v)` the top-down path minimum:

- the best value of any row in the subtrie of `v` is at most
  `min( c(v), B(v) )`;
- **some stored row fires iff `B(root) > 0`**, in `O(1)`;
- a stored row is violated at the current node iff `B(root) = ∞` along a
  path of `∞` edges, which the walk finds first.

**Pseudocode.** Per row, keep the right-hand side `l'` and the body's zero-cost
weight `W₀` (the watched set of §4.4 with the single threshold `l'`), and the
prefix of its ratio-ordered free literals that the greedy consumes; since
`l'` is the minimum gap and the coefficients are of the order of reduced
costs, that prefix is a few literals. Per variable keep an occurrence list:
the trie edges labelled with it or its negation, and the rows watching it.

    cost(ℓ):                                // price of making literal ℓ true
        if ℓ fixed true:  return 0
        if ℓ fixed false: return ∞
        return reduced cost of ℓ's variable on ℓ's side      // 0 on the cheap side

    cover(items, need):                     // fractional covering knapsack value
        V ← 0
        for (cost, a) in items by increasing cost / a:       // zero-cost first
            take ← min(a, need); V ← V + take · cost / a; need ← need − take
            if need = 0: return V
        return ∞                            // the free literals cannot reach `need`

    body_value(r):                          // V_r^body(l'), fixed literals folded
        l' ← l_r − Σ { a_j : j ∈ body(r), ℓ_j fixed true }
        if l' ≤ 0: return 0
        return cover({ (cost(ℓ_j), a_j) : j ∈ body(r), ℓ_j free }, l')

    lifted_value(r, c):                     // V_r(v) with path minimum c = c(v)
        return cover({ (cost(ℓ_j), a_j) : j ∈ body(r), ℓ_j free } ∪ { (c, l_r) }, l')

    recompute(v):
        return max( max_{r at v} val[r],  max_{c child of v} min( cost(p̄_c), B(c) ) )

    on_change(x):                           // reduced cost of x moved, or x got fixed/unfixed
        for each row r watching x:
            val[r] ← body_value(r); lift(node(r))
        for each edge (v → c) labelled x or x̄:
            lift(v)                                          // cost(p̄_c) is read, not stored

    lift(v):                                // propagate a changed value upward
        loop:
            new ← recompute(v)
            if new = B(v): return
            B(v) ← new
            if v = root: return
            v ← parent(v)

    any_fires():
        return B(root) > 0

    best_rows(τ, out):                      // rows with V_r(v) ≥ τ, best first
        heap ← { (min(∞, B(root)), root, ∞) }               // (upper bound, node, c(v))
        while heap not empty:
            (ub, v, c) ← pop max
            if ub < τ: return
            for each row r at v with min(c, val[r]) ≥ τ:
                V ← lifted_value(r, c)
                if V ≥ τ: push (r, V) to out
            for each child c' of v:
                c'' ← min(c, cost(p̄_{c'}))
                if min(c'', B(c')) ≥ τ: push (min(c'', B(c')), c', c'') to heap

`on_change` is the single entry point for every event that moves a literal
between costly, free at zero cost, and fixed: a projection step's dirty
variables, a reduced-cost or bound-consistency fixing, and a decision or its
undo in the search. `best_rows` is a best-first search under the bound
`min(c(v), B(v))`; with `τ` set to the current θ, or to the tolerance, it
returns the rows whose activation would gain at least that, largest gain
first, and visits a node only if its subtrie holds one. Activation itself is
the incremental `add_constraint` of the lifted row followed by the
single-row projection, which sets the multiplier to `y`.

**Cost.** The root answer is free. The walk is output-sensitive. The
maintenance is where the work is: per changed variable, its edge occurrences
and its *watched* row occurrences, then one `lift` per changed value. The
lift stops at the first node whose bottleneck value does not move, which is
common: a change below a subtrie whose value is set by a different branch
does not reach the root, and a change on an edge that is not the minimum of
its path is absorbed at the parent. `recompute` is linear in the node's rows
and children, or logarithmic with a heap per node; in a trie of decision
prefixes the branching is small.

**Example.** Take the two rows of §4.1: `2y + 3z ≥ 2` stored under the prefix
`x`, `3y + 2z ≥ 3` under `x̄`. Reduced costs: `y` free with cost 2 on its
true side, `z` costly at 4, `x` at 1 on its true side and 3 on its false
side. Bodies: the first covers 2 with `y` alone (ratio 1), value 2; the
second covers 3 with `y` alone (ratio ⅔), value 2. Edges: `cost(x̄) = 3` on
the edge `x`, `cost(x) = 1` on the edge `x̄`. Then `B(root) = max( min(3, 2),
min(1, 2) ) = 2 > 0`: something fires. The walk pops the root with bound `∞`,
pushes the `x` child with bound 2 and the `x̄` child with bound 1, and takes
them in that order: under `x` the body's `y` at ratio 1 beats the prefix
literal `x̄` at ratio 3/2, so `V = 2`; under `x̄` the prefix literal `x` at
ratio ⅓ beats the body's `y` at ⅔ and covers all three units for `V = 1`.
Activating the first banks 2. Now let `y`'s reduced cost drop to 0: both
bodies become satisfiable at zero cost (`W₀ = 2 ≥ 2` and `W₀ = 3 ≥ 3`), both
values fall to 0, `B(root) = 0`, and nothing fires — although the `x̄`-row,
with `W₀ − a_max = 0 < 3`, would still force `y` under bound propagation at
a small enough θ.

**The bound-propagation criterion, for contrast.** If a stored row were to
be activated whenever bound propagation could force one of its literals at
some θ — the full gate of §4.4, with the `a_max` term — the same structure
works with counts in place of costs: a row is inert once *two* prefix
negations are free at zero cost (or one is fixed true), rather than one, and
a row's requirement is a level in `{0, 1, 2}` instead of a value. That
criterion activates rows that can act only through multi-row conflict
analysis, never on their own; the knapsack criterion above activates a row
exactly when it banks bound by itself, and is the one taken here.

**Merged subtries.** `B(v)` depends only on the subgraph below `v`, so it is
well-defined on the diagram of §4.3 with shared nodes; `c(v)` is a property
of the path, and the walk enters a shared node from the path with the
largest `c`.

### 4.6 Rows that stop paying

A learned row acquires a positive multiplier through the global analysis or
a single-row projection on it. Then it is part of the certificate and cannot
be removed without losing bound. It can, however, be **demoted to
certificate-only**: kept in the dual with its multiplier frozen, removed
from the propagation matrix — the status derived unit rows already have
(`solver.rs`, certificate-only rows). The cost of demotion is that no later
direction can lower that multiplier; the bound stays valid. Rows with a zero
multiplier are deleted outright, by subtrie, with "propagated recently" as
the activity signal.

### 4.7 What the derivation needs from the solver

- **Common basis and canonicalization.** The max is valid in any common
  basis, including the solver's signed-variable form (§4.1), so no complement
  machinery is needed. What is needed is the canonicalization step before
  combining — weakening, division, saturation toward a common support — and
  a per-variable choice of side; both are strength decisions with no
  soundness exposure.
- **Integrality and magnitude.** Rays are rational (dyadic denominators of
  `2^45` occur on the corpus); the max of two rationals rows is rational.
  Scale to integers and shrink by Chvátal–Gomory division (round
  coefficients and right-hand side up), which keeps validity and fits `i64`;
  weakening is not available for the reason in §4.2.
- **Incumbent dependence.** Leaf rays use the objective cut `obj ≤ ub − 1`,
  so learned rows are valid relative to the incumbent. Tightening `ub` keeps
  them valid; relaxing it would not, and the API already forbids relaxing.
- **Cross-node validity.** A learned row is valid at every node whose path
  includes its prefix, and — lifted — everywhere. The dual state itself is a
  valid warm start at every child.

### 4.8 Measure before building

Two numbers are available today. The width of a leaf row is the number of
variables with nonzero reduced cost at convergence: print it on the corpus,
with and without an upper bound. The right-hand side is the gap `ub − δ_∅` at
the node, in units of the smallest coefficient — that ratio says how few
literals the watched cover needs. Both come from the existing state with no
search on top.

## 5. Measurement plan (do this first)

Goal: decompose the remaining gap per instance into `LP_opt − δ_∅` (direction
1's ceiling) and `IP − LP_opt` (direction 2's room), and size directions 3
and 4 from the converged state.

- Instances: the regression corpus (`instances/regression/`), both the raw
  rows and the upper-bound rows, plus a slice of MaxSAT-evaluation instances
  covering clausal, cardinality-encoded and PB inputs, plus the
  `miplib-2017-interesting.csv` set that completes VAC, plus WCSP instances
  in the local polytope encoding for direction 3.
- Reference values: `LP_opt` from HiGHS or SoPlex on the same `.lp` file
  (SoPlex exact where the rational value matters); IP optimum or best known
  from SCIP with a time limit, or the MaxSAT-evaluation reference results.
- For each instance record: converged `δ_∅` (dyadic and oracle backends),
  `LP_opt`, IP/best-known, wall time of each, and at convergence:
  - the size of the free support and the number of rows touching it
    (§1.4 item 1);
  - the number of variables with nonzero reduced cost and the gap in units of
    the smallest reduced cost (§4.8);
  - the share of propagation time in rows a structure detector would claim
    (§3.4), once a detector exists.
- From the same runs, the 2a counting diagnostic (§2.1) once it exists: how
  often rounding would tighten, and the gain delta.

Deliverable: one table, one entry in `NOTEBOOK.md`. It decides the order in
§6, so nothing there should be started before it exists.

## 6. Recommended order

1. **Measure** (§5). A day or two with HiGHS/SCIP, plus the two counters.
2. **2a**, starting with the counting diagnostic, then final-aggregate
   rounding with derived rows in the working model, then reason-side rounding
   and the two-row MIR experiment. Contained, has a playbook (RoundingSat),
   fixes §9.4, proof logging is native, and it builds the derived-row
   lifecycle that 2b, 3 and 4 all need.
3. **Direction 3**, network/flow species first: self-contained, exact in
   integers, pays on both axes. The WCSP species next if WCSP inputs are a
   target; it is pure speed.
4. **Direction 1 as a Farkas-oracle finisher** (§1.3). Engineering with a
   hard ceiling (`LP_opt`) and one genuine byproduct — a proof of LP
   optimality — sized by the §5 numbers.
5. **Direction 4**, once a search exists to feed it: the gate of §4.4 and
   the demotion of §4.6 are the parts to build first, on rows learned from
   the solver's own infeasibility ray, before any trie; the walk of §4.5
   comes with the trie.
6. **2b**, cuts-as-preprocessing-rows first to price the families, then in-CA
   derivation for whichever family paid.

Dependencies: 2a's derived-row lifecycle underlies 2b, 3 (integer-strength
group explanations, if any) and 4; direction 3's propagator interface is
the natural host for 4's stored rows. The one thing not to build: an
in-house simplex with a maintained basis. The projection contract makes an
external solver a safe oracle, and the certificate never depends on it.

## 7. Open points

Decisions that are still open, or that the discussion so far has not touched:

- **Certificate-only versus working-model rows.** Learned and derived rows
  can live in either. The rule proposed here — working model while they
  propagate, certificate-only once they stop, deleted while their multiplier
  is zero — needs the demotion path built and a policy for when to demote.
- **Trie keyed by decision prefixes, or by literal sequences?** §4.3 takes
  the search-tree reading (rows attached to prefixes, valid under them). A
  trie over the rows' own literal sequences would share bodies instead, and
  shares nothing unless bodies are canonicalized. The two are not exclusive.
- **Which internal rows to keep.** The root row is kept as the certificate;
  internal rows pay only through reuse (§4.1). The cheapest policy is "the
  rows whose watched cover has ever failed".
- **Canonicalization before the max.** §4.1 shows the rule is not monotone
  in its inputs' strength. What to weaken or divide each child toward, and
  how to pick each variable's side, is the open design question that
  decides whether the root reaches `IP_opt`; it has the same flavour as
  RoundingSat's reason-side rounding and should be measured the same way.
- **Learned rows in the θ schedule.** A wide row with a small right-hand
  side is exactly the kind of row that fires by knapsack rather than by
  fixedness (§4.4). Whether that interacts with the rounding-zero and
  tolerance rules of §6.4 — a learned row could make the final approach to
  the bound longer, not shorter — is unmeasured.
- **Explanations through learned rows in the proof log.** The row is a
  reason like any other once it exists, so the only proof-log question is
  its own introduction, which is deferred. Internally, the brute-force
  enumeration the fuzz harness already uses can validate learned rows on
  small instances, which is the check to have before VeriPB.
- **Group explanations that are not LP-valid.** Every species in §3.2 has
  LP-valid duals; a propagator that wants an integer-strength explanation
  (a Hall set expressed as a CG cut rather than a flow cut) is a derived row
  and follows 2a's path.
- **F∅IC's step on the dyadic backend.** Done 2026-11-05 (20d06076): F∅IC
  first tries the main loop's capped finest step and falls back to the coarse
  one (NOTEBOOK.md, "Dyadic rounding: λ in conflict analysis, F∅IC's step").
- **Search-side facts taken as given here:** node-local bounds and
  backtracking, the child's warm start from the parent's dual, and the
  policy for restarts. They are assumed easy and are not designed in this
  document.
- **Nested-support row pairs** (structural pairs built, ALGORITHM.md §7.6;
  NOTEBOOK.md, "Rows derived from nested supports"; the dynamic version below
  is still open). At a VAC fixpoint, HiGHS's aggregator refutes
  14 Farkas-oracle LPs (PB06-30, PB06-mps-v2) through a pair of rows whose
  supports nest: a tight `Σ_{j∈S} x_j = b_S` and `Σ_{j∈T} x_j ≥ b_T` with
  `T ⊂ S` imply `Σ_{j∈S∖T} x_j ≤ b_S − b_T`, which no single row propagates
  (NOTEBOOK.md, "The Farkas oracle after the `≤` side"). Those pairs nest
  structurally and can be found when the model is loaded. Fixings make more
  pairs: once the variables of `T ∖ S` are fixed, `T` nests in `S` on the
  free columns. The open question is the detection schedule. One option is to
  precompute the pairs that are within `k` columns of nesting, keep a counter
  of their unfixed difference, and report a pair when it reaches zero. Another
  is to rescan at each root-closure rebuild. Measure how many pairs appear
  only after fixing before building the dynamic version.
- **Equivalence sweeping for rows.** SAT solvers detect equivalent literals
  and gates by clausal equivalence sweeping. Whether it generalizes to
  pseudo-Boolean or linear rows, as a way to find implied rows that no single
  row propagates, is unexplored. Filed for later.

## 8. Directions after learned rows (2026-10-08)

Learned rows are in the solver (ALGORITHM.md §9.5): CG rounding during
conflict analysis, learned rows propagated after the model's rows, and a
conflict row's own `<=` side treated as an integrality conflict. What is left
is of two kinds: rows that raise the LP optimum further (§8.1-§8.4), and VAC
fixpoints that stop below the optimum of the LP the solver already has
(§8.5). The two are not independent: there is no guarantee how far below the
LP optimum VAC stops, but a higher LP optimum gives it a higher ceiling to
stop below.

### 8.1 MIR on the two-row system

For `Σ a_j x_j >= b` over 0/1 variables with integer coefficients and a
divisor `d`, CG rounding gives `Σ ⌈a_j/d⌉ x_j >= ⌈b/d⌉`. With `r = b mod d`
and `r_j = a_j mod d`, MIR gives

    Σ ( r·⌊a_j/d⌋ + min(r_j, r) ) x_j >= r·⌈b/d⌉.

A literal whose remainder is at least `r` keeps CG's coefficient; one with a
smaller remainder gets a proportionally smaller one. So MIR is never weaker
than CG with the same divisor, and strictly stronger when the remainders
differ. On 0/1 rows it is CG after complementing the literals of small
remainder, so it is one `pol` line. The choices are the divisor and the
complemented set; conflict analysis has already chosen the aggregation, which
is what a MIP solver spends its separation effort on.

The choice needs a fractional point, and §2.1's two-row view supplies one:
minimize the reduced costs over `D x >= α`, `E x >= β`, `0 <= x <= 1`. There is
no closed form as there is for the knapsack, but it is cheap:

- the dual is a maximization over two multipliers `(λ, μ) >= 0` of
  `λα + μβ + Σ_j min(0, c_j − λ a_j − μ b_j)`, concave and piecewise linear;
- for fixed `μ` the maximization over `λ` is the single-row knapsack LP with
  costs `c − μ b`, which the solver already has (§7.2);
- as a function of `μ` alone it is concave too, with derivative
  `β − b·x(μ)`, so bisection on `μ` costs a few dozen knapsack solves. Megiddo's
  prune-and-search makes it linear in the support; not worth the complexity;
- a basic optimum has at most two fractional variables, read off the knapsack
  solutions on either side of the optimal `μ`.

The supports are those of conflict rows, so the solve is small. Whether it
pays is the open question, and it has an offline answer first:

**Measured 2026-10-08: not worth building.** Where two rows have an integer
gap at all, the solver's CG step (weaken the reason's true literals, divide,
add, saturate) already closes 46-74% of it on the WCSP families, and MIR adds
almost nothing; its only gains are on one PB instance (NOTEBOOK.md, "Pricing
cut families"). The method, for the record:

**Measure the ceiling offline.** Dump `(D, E, reduced costs on their
support)` at each resolution, or only at the final aggregate. In Python,
compute per step: the two-row LP bound; the bound with the CG row we derive
now; with the best MIR row chosen from `x*`; and the integer hull bound of
the two rows by DP or enumeration. The gap between the hull bound and the LP
bound is what any cut on that pair can win. If CG already sits near the hull,
MIR is not worth building. Only the dump touches the solver.

### 8.2 Pricing cut families before building any

§2.2's cheapest experiment was to add cuts as preprocessing rows. Cheaper
still: Gurobi at the root (local, at most two processes), presolve off, node
limit 0, with one cut class enabled at a time (MIR, zero-half, clique,
Gomory). The root bound per class against the LP optimum says which family
can move which instance family. It overestimates what we can get, because
Gurobi separates against the fractional optimum, which VAC does not have.

Done 2026-10-08 (NOTEBOOK.md, "Pricing cut families"): zero-half moves every
subfamily that has a root gap (Auction, SPOT5, ProteinDesign, AMaze, DBN,
Grid, Linkage, ProteinFolding, Coloring, MaxSAT, PB); clique cuts move
Auction, SPOT5, AMaze and some MaxSAT, matching the default cuts there; MIR
moves only PB.

### 8.3 Clique rows

The conflict graph has an edge between two literals that cannot both be
true. Edges come from pairwise rows, and from any row that both literals at 1
already violate, which knapsack rows often allow. A clique gives `Σ x <= 1`,
which dominates its edge rows; the derivation is O(k) CG steps, so it is
loggable. Within a WCSP table the value indicators are already a clique; the
useful cliques span tables. Candidates: Auction (set packing), SPOT5, CELAR,
MaxSAT instances with at-most-one structure. Add them as preprocessing rows
first, not in conflict analysis. One clique row also replaces many pairwise
rows, so it may help speed. Propagating at-most-one and cardinality rows is
already complete row by row; what clique rows change is the LP, not
propagation.

### 8.4 Frustrated cycles and probing

In MAP inference (Sontag et al., UAI 2008 and 2012) a cycle is frustrated
when every edge has a zero-reduced-cost tuple but no assignment around the
cycle uses only zero-cost tuples. That is dual separation (§2.2), so it fits
VAC. For 0/1 rows it generalizes in two ways:

- as cuts: odd-cycle inequalities in the binary pairwise case, zero-half cuts
  (Caprara–Fischetti) on general rows;
- as reasoning on the crisp subproblem: a frustrated cycle is a 2-SAT core
  that unit propagation passes and that is unsatisfiable, and failed-literal
  probing decides 2-SAT.

Probing is the general mechanism and covers rows of any arity, but it
approaches §4. Keep it simple: a single failed literal needs no combination,
because conflict analysis on the failing branch already yields a learned row
that propagates the opposite literal. Combining the rows of two failed
branches is needed only when the crisp subproblem is infeasible, and is
deferred. Expected gains: Grid (Ising grids, the textbook frustrated case),
Max-2-SAT-like MaxSAT, CELAR and SPOT5. NOTEBOOK.md already lists probing at
fixpoints for PB06-30.

Division alone does not reach these cycles. On the local polytope every model
row is an equality, so propagation from 0/1 fixings is LP-implied and a
conflict is an LP conflict; a frustrated cycle passes arc consistency and
gives no conflict at all. On evalgm 92–100% of learned rows round nothing,
against 44% rounded on MaxSAT 2024, where clauses round through their
fractional `≤`-side allowance (NOTEBOOK.md, "Why division rarely fires on the
local polytope", 2026-11-23). Probing is what would supply the conflict.

### 8.5 Why VAC stops at poor fixpoints

What is known (NOTEBOOK.md, "Minimizing conflicts, and the learned row that
stops every θ level"): conflicts are already near-minimal (cone median 1-13
propagators) and minimizing them does not help. The gains seen came from
disabling replay, and from learned rows that the seeds of a pass alone
violate. So the question is whether poor fixpoints come from a sequence of
locally poor directions or from something global. Two experiments, both
needing a seed for propagation tie-breaks and reason choice:

1. **Graph features against the fixpoint.** Record the graph of every
   conflict (the reason rows and the variables they connect). Run each
   instance under several seeds and with learned rows first and last, to get
   different collections of graphs and different fixpoints. Look for a
   measure on the graphs that correlates with the bound reached. Compare runs
   of the same instance only, using the fraction of the gap closed,
   `(δ_∅ − F∅IC bound) / (LP − F∅IC bound)`. A run that sticks early has fewer
   conflicts, so compare over the same bound range or per unit of bound
   gained. Features: size, depth, width (most nodes on one level), share of
   learned rows, coefficient spread, the step and its bottleneck reduced
   cost, and overlap with the previous conflict's rows (repeated pressure on
   the same rows is the first suspect). Check first that the seed spreads the
   fixpoints at all; instances where off, always and last already differ are
   the candidates. One file per run.
2. **Best of k alternative conflicts.** At each conflict, mask a random row
   that took part in it and rerun the pass for a different conflict; repeat
   three or four times, and include learned rows first and last among the
   alternatives. Restore the masked rows, apply the alternative with the
   largest bound gain (`λ·R`, not the step, whose scale is arbitrary), and
   continue. A mask that leaves no conflict is a sample with zero gain. The
   control is a random pick among the same alternatives: best-of-k beating
   both it and the baseline means locally poor choices; random-of-k doing as
   well means diversity is what helps; neither means the cause is global. The
   per-propagator bookkeeping of the `--minimize-conflicts` probe
   (uncommitted, `learn-cuts/minimize/`) should carry over. Cost is k+1 passes per conflict, so it runs on the cluster.

A third measurement, after these: the capacity of a conflict's graph, the
best bound gain any direction over its rows and variables achieves under the
current reduced costs (a small LP), against the gain the direction the
solver builds actually gets. A low ratio, lower on wide graphs, would point at
choosing multipliers by that LP. Before any of it, sort the instances still
below the LP: crisp LP infeasible at θ = 0 with no propagation conflict; a
direction exists but its step is blocked by tolerance or representability;
stale learned rows. The remedy differs for each. §1.5 has the related work;
the relative-interior rule is the closest, and the Augmenting DAG algorithm
(Koval–Schlesinger; Werner, PAMI 2007) is the flow view of the same step.

**Plan of 2026-10-20.** Three concrete forms of the experiments above, in
order:

1. **A seed for the queue order.** Shuffle the rows within each queue level
   (never across levels: the families' order is deliberate), once per pass or
   only at each θ restart, never continuously. Order is known to matter: rna10
   ranges 288–300 and causal `Meta_7_528` 894–1333 over six row orders
   (NOTEBOOK.md, "Default against `--pure-lp` on MSE18"). It will not raise
   the average, since the default order is not systematically bad, but it is
   the instrument for everything else: the spread of bounds over seeds bounds
   what a trajectory heuristic can win on an instance, and experiment 1 needs
   it. A fresh seed per restart is also a randomized restart in the SAT sense,
   on a mechanism that already pays (θ restarts: 72 PB25 bounds up, 0 down).
   Report replay on and off: replay alone explained the gains of the
   minimize-conflicts probe.
2. **Flat optima in the step (relative-interior rule).** The breakpoint sweep
   stops at the first breakpoint past which the slope is no longer positive,
   so when a row's optimal multipliers form an interval, F∅IC takes its left
   end. The relative-interior rule (§1.5) takes a point inside it, e.g. the
   midpoint. It changes nothing where the optimum is unique, so count first
   how often F∅IC's sweep, and VAC's along a conflict direction (same sweep,
   same choice), ends on a zero-slope interval; ties are likeliest in
   unweighted MaxSAT and uniform-cost WCSP. Any point of the interval is
   optimal for the row, so a row still does not schedule itself and the
   proof is unchanged.
3. **Several conflicts per pass** (best-of-k in one pass). After a conflict,
   analyze it, mask every row in its cone, backtrack to where the first of
   them propagated, and repropagate; repeat for k conflicts. Masking only the
   failing row would give near-duplicates, since cones are 1–13 rows and the
   trail is unchanged. Keep the random-of-k control and rank by `λ·R`.
   Conflicts with disjoint rows and columns do not interact, so all of them
   could be applied rather than the best: more bound per pass, and the
   second independent conflict at the same θ that the vacuous-direction stop
   can lose today.

**Results to 2026-10-23** (NOTEBOOK.md, from "Queue order: seeds, random
picks, and a switch on stall" to "Interior as the default; θ from free
columns; targeted perturbation"). PB25, MaxSAT 2024 and evalgm WCSP, at
3·10^10 ticks.

- **Queue order** (item 1). The order reaches the same fixpoint almost
  everywhere: eight seeds together raise 32 PB25 and 13 MSE24 bounds. Seeds
  win mostly by not stopping, not by better directions. Kept: vary the
  order once on stall (the default).
- **Flat optima** (item 2). VAC's step lands on a bounded flat optimum in
  29 % (PB25) and 19 % (MSE24) of sweeps; F∅IC almost never steps to one.
  The interior rule moves as many bounds down as up: another fixpoint, not
  a better one. It is now the default, as a guard against cycling on
  reduced costs left at exactly zero. Taking the first breakpoint is worse;
  a random step between the two is no better than either. F∅IC's coarse
  dyadic step is load-bearing (domset 126.7 → 22.6 without it).
- **Perturbation on stall** is the only change that raises bounds without
  lowering any (5 tries: PB25 113 up, MSE24 161, WCSP 49; 0 down; 2–2.6×
  the ticks), and more tries keep raising them (20 against 5: 92 / 136 up,
  0 down). So the fixpoints are poor locally, and leaving one helps.
  Perturbing at every θ level is worse than on stall. Averaging the current
  and best duals contracts onto the best one and loses to perturbation.
  Halving only the rows that last moved, or perturbing the stalled dual
  rather than the best, changes the trajectory but not its quality. All
  off by default.
- **WCSP.** Perturbation raises 49 of 2270 bounds by a negligible amount:
  this corpus's gap is not in the fixpoint.
- Item 3 (several conflicts per pass) is not built. The seed study found
  disjoint alternative conflicts in one state, but no support for choosing
  among them by immediate gain.

What is open here: the choice of perturbation (which rows, by how much),
and the order of a perturbation's cost against a longer run. Pending as
future work:

- **The Farkas oracle (§1.3) as a direction source at a stall.** The oracle
  LP over the crisp subproblem gives a direction propagation did not find.
  Likely obstacles: it may return directions the solver has already
  discarded (a step that is not representable, or blocked by tolerance),
  and it is unclear how many such directions are needed before a new one
  pays. Applying it earlier than the final stall, while the bound still
  moves, may matter more than applying it at the end.

### 8.6 Other directions

- **Learned-row management.** Measure how much learned rows cost propagation
  before designing deletion. Rows with a zero multiplier can go; stale rows
  violated by the seeds alone already have an uncommitted probe
  (`PROBE_DROP_STALE`).
- **Primal solutions.** A rounding scheme or local search from the converged
  dual gives an upper bound, and with it reduced-cost fixing, which raises the
  bound without cuts. The WCSP `top` is the free version (`--wcsp-ub`).
- **Farkas oracle LPs solved by presolve.** Log which reductions HiGHS
  presolve applies on each and rank them by how often they appear in the
  refutations; each is a candidate inference the solver lacks. Separate
  primal reductions (implied bounds, doubleton rows) from dual ones
  (dominated columns): dual reductions are optimality arguments and would
  need more than the derivations the proof log has today.
- **Search.** The branch-and-bound in `../branchandbound` is a proof of
  concept only, so §4 and the search-side assumptions of §7 stay deferred.
- **Multiple-choice knapsack rows** (future work, noted 2026-11-03).
  toulbar2's knapsack propagator handles one linear row together with
  disjoint at-most-one or exactly-one groups over its literals: a
  multiple-choice knapsack (Montalbano, de Givry, Katsirelos, CPAIOR 2022).
  Its LP relaxation is still solved greedily, in `O(N log N)` (Pisinger). Our
  knapsack reasoning takes one row at a time. A linear row over the value
  indicators of a WCSP, such as a Hamming-distance row in diverse protein
  design, can then use fractions of several values of one variable, which
  that variable's exactly-one row forbids. A propagator for the row together
  with the exactly-one rows of the variables in its scope uses shared
  supports explicitly: all values of a variable share one unit of support.
  It is a group propagator in the sense of §3.

### 8.7 Order

1. ~~The two-row dump (§8.1) and Gurobi by cut class (§8.2)~~, done
   2026-10-08: MIR dropped.
2. Clique rows (§8.3).
3. Zero-half rows, or single failed-literal probing for the same reasoning
   (§8.4).
4. The fixpoint experiments (§8.5), in the order of the plan of 2026-10-20:
   ~~the queue-order seed, flat optima~~, done 2026-10-23 (with
   perturbation on stall); several conflicts per pass and the Farkas
   oracle at a stall remain.

Speed of propagation is in `PERF_FINDINGS.md`.

## 9. An infeasible LP relaxation and the least-squares oracle (2026-12-18)

Design discussion; nothing here is built. The least-squares oracle
(ALGORITHM.md §6.6) only ever sees the restricted LP at some `theta`. This
section asks what it can tell us about the original LP relaxation (the model's
rows, learned rows and the crisp closure, every free column in `[0, 1]`), and
in particular whether it can prove that relaxation infeasible, instead of
the bound climbing to the objective's range (ALGORITHM.md §6.5).

### 9.1 What infeasibility of the original LP implies

- **Every restricted LP is infeasible.** The restricted LP is the original
  plus constraints: the fixings at the cheap value and the allowance `<=`
  sides. So a certificate exists at every `theta`, and the distance the
  oracle minimises is bounded below at every `theta`: `d(theta) >= d0 > 0`,
  `d0` the weighted distance from `b` to `{A x - s : x in [0,1], s >= 0}`.
- **Better conditioned, not necessarily cheap.** The oracle never meets a
  residual heading for zero (q towards −∞); its projected residual becomes a
  certificate once the iterate is within about `d0` of the minimiser.
  Coordinate descent still converges linearly at a rate set by the
  conditioning, so a barely infeasible LP (small `d0`) takes many passes,
  and the `2^20` rounding can destroy a certificate with a thin margin. Both
  cost ticks, never soundness.
- **The bound climbs in capped steps.** The oracle returns the least-norm
  certificate of the *restricted* LP. It may rely on fixed columns or put
  negative weight on a `<=` side, and its step is then capped by those
  columns' reduced costs or by `p / |lambda|`. The dual is unbounded, but the
  solver climbs it one capped step at a time, as F∅IC cycles in §6.5 of
  ALGORITHM.md.

### 9.2 The exact test already exists

A row combination `y` proves the LP relaxation infeasible if its weights are
nonnegative on every inequality row (negative only on equalities; allowance
sides are not constraints of the original) and

    y·b − Σ_j max(0, y·a_j) > 0,

every column free in its box. That is the slope past the last breakpoint with
no hard cap, and the step computation already returns *infeasible* in exactly
that case (ALGORITHM.md §10). A direction from a Farkas certificate of the
original LP therefore already ends the solve; what is missing is a way to make
the oracle produce one.

**A call on the unrestricted LP.** One least-squares call with no `theta`
fixings and no `<=` sides, the crisp closure still fixed (it is sound integer
reasoning; the result still proves no 0/1 point feasible). It depends neither
on the dual state nor on `theta`, so one call, warm-started from call to
call, suffices; it could be a top rung of the stall ladder at `theta = ∞`.
If its residual survives the exact rebuild and margin test, the step returns
infeasible. If the LP is feasible, the residual heads for zero and the
least-squares stop ends the call at pass 30, about 30 passes over the whole
matrix. The test is one-sided: least squares in floating point can never
prove feasibility, and does not need to.

To check before relying on it: that the step's *infeasible* outcome is proof
logged (a weighted sum of rows and literal axioms whose right-hand side
exceeds the sum of its positive coefficients); and that the instances it
targets exist — many infeasible 0/1 problems (pigeonhole) have a feasible LP
relaxation, where the oracle cannot help with infeasibility at all.

### 9.3 Feasibility: the least-squares stop says more than it is used for

Every restricted LP is contained in the original, so a feasible restricted LP
at *any* `theta` makes the original LP (with the closure) feasible, and LP
feasibility of the original follows.

- **Static information.** Once any call of the solve heads for a zero
  residual, the unrestricted call cannot help, until the problem changes.
  Learned rows and growth of the closure are integer reasoning and can make
  the LP infeasible later, so the flag resets when a row is learned or the
  closure grows.
- **A heuristic, not a proof.** q compares a lower bound on the distance with
  an upper bound; a very negative q early can also come from slow
  convergence on a barely infeasible LP. A firmer floating-point test: a call
  that ends with `‖R‖` small relative to `‖b‖` leaves an `x` that, with the
  fixed columns at their values, is a near-feasible point of the original;
  its worst row violation costs O(entries).
- **An incumbent settles it.** Any 0/1 solution found during the solve makes
  the original LP feasible.

### 9.4 Signals of an infeasible original LP

**How much of a restricted certificate depends on the restriction.** For the
ray `y` of a restricted call, the margin on the original splits exactly:

    m_orig(y) = m_restr(y)
              − Σ_{fixed j} [ max(0, y·a_j) − (y·a_j)·v_j ]   (fixings against y)
              − Σ_{inequality r, y_r < 0} |y_r|·u_r            (allowance used)

Each term is nonnegative, and zero where the column is fixed at the value `y`
would choose anyway, or where the row takes no negative weight. `m_orig > 0`
is the case of §9.2. Otherwise the share `m_orig / m_restr`, and the number
of fixed columns with a nonzero term, measure how far `y` is from an original
certificate; when only a few fixings stand in the way, a call that frees just
those columns, warm-started from this one, is cheap. The step's breakpoints
are exactly the per-column terms, and the slope past the last one is `m_orig`
less any hard caps: it is the sum of the breakpoint deltas, available even
where the sweep stops early.

**The restriction moves towards the recession direction.** This is the
strongest signal. With an infeasible LP the dual is unbounded, and as the
bound climbs the multipliers grow along a recession direction `y*`, the
original's Farkas ray. Then `rc_j ≈ c_j − y·a_j` grows large for the columns
with `y*·a_j ≠ 0`, with the sign that fixes them at the value maximising
`y*·a_j·x_j`: the fixings that cost `y*` nothing. The restriction drifts
towards one in which `y*` is a restricted certificate, and the share above
rises towards 1 over successive stalls. Observable:

- `m_orig / m_restr` rising from stall to stall;
- rays at successive stalls pointing the same way (high cosine, stable
  support);
- the bound's gains per step not shrinking: near a finite optimum they decay,
  under an unbounded dual they stay roughly constant (the fixed gain per
  cycle of ALGORITHM.md §6.5);
- the multipliers growing roughly in proportion, the bound heading for the
  objective's range.

**Distance across the stall ladder.** With the dual state fixed, a larger
`theta` fixes fewer columns and widens the allowances, so the restricted
feasible set grows and `d(theta)` does not increase with `theta`. The top
rung (the largest reduced cost) is the ladder's closest approach to the
original. If even that rung converges fast (q towards 1) to a clearly
positive `‖R‖`, the original is likely infeasible; if its `‖R‖` heads for
zero, the rung is feasible, and so is the original (§9.3).

### 9.5 A policy, and the measurement that decides it

- Never run the unrestricted call after a call of the solve has headed for a
  zero residual, until a row is learned or the closure grows.
- Run it when the last ray's `m_orig / m_restr` is high or rising, or when
  successive rays are stable and the gains do not decay.
- Warm-start it from the restricted call's `x`, the newly freed columns at
  their fixed values: when the share is high it starts next to a
  certificate.

The measurement: the per-stall trace of `m_orig / m_restr` and of the ray
cosine, on instances whose LP relaxation is infeasible against feasible ones.
The oracle log may already hold most of the inputs.
