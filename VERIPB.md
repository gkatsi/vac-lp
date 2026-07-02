# VeriPB Proof Logging Notes

## Proof Logging Principles

The proof mirrors the algorithm. Do not add proof-mode shortcuts that
turn off a supported solver path just to make the proof easier to emit.
No code path may emit an unchecked `a`, and no proof path may fall back
from a certified claim to an unchecked assertion or weaker proof mode.
If required provenance is missing, abort with a diagnostic and fix the
transform that lost it.

Emit faithful claims and let VeriPB reject incorrect ones. The emitter
should not inspect proof-database contents to decide whether to emit a
claim, suppress it, or choose a fallback. A VeriPB rejection means either
the solver fact is wrong or proof mirroring is incomplete; both are bugs
to fix at the source.

Proof reasoning belongs in `ProofLog`. Solver-side code may expose solver
facts and provenance, such as literals, soft-clause numbers, `SRef`s,
CaDiCaL `(role,id)` pairs, LP row handles, and optimizer variables. It
should not reconstruct proof-state facts, search the proof database, or
choose proof fallbacks.

Keep non-proof runs cheap. Proof-only vectors, maps, rendered strings,
and canonicalization helpers should be allocated or populated only when
proof logging is active, unless the data is also needed for normal solver
behavior.

Keep solver algorithms readable. Put proof plumbing in focused helper
functions so preprocessing and solving routines still read as solver
algorithms. The helper boundary should pass solver facts, not proof
internals.

`ProofLit` is private proof identity owned by `ProofLog`. Public
solver-facing APIs should pass typed solver or input facts. Private
`ProofLog` workers convert those facts to `ProofLit` and render names
only at print sites.

Strings are output only. Literal and proof-variable names must not be
stored, compared, keyed on, or passed around as proof identity. Opaque
labels are acceptable only when generated from stable object identity and
declared at emission time.

Do not recover proof ids by content lookup. Clause literals, linear-row
terms, and rendered literal names are not stable proof identity. If a
past constraint must be cited, thread or hold its id through a real
solver-owned handle such as an `SRef`, LP row handle, CaDiCaL
`(role,id)`, soft clause number, input clause number, or another stable
owner.

Preserve proof-sensitive order explicitly. Re-keying from strings to
registry ids, maps, or unordered containers can change emitted `pol` and
`rup` order. If a proof step depends on order, store that order
deliberately.

Honor subsolver deletions. When CaDiCaL, MaxPRE, or another subsolver
deletes a clause, mirror that deletion into the proof by default. A proof
database that keeps everything alive hides stale citations and grows
without bound. Exceptions must be justified at the call site:

- Convert the proof id to reference-counted ownership when another live
  owner still needs it. Emit `del` only when the last reference drops.
- Keep a constraint alive only when a documented downstream step
  provably needs that specific id and there is no cheaper re-derivation.

A blanket "never delete" policy is not acceptable. If a deletion strands
a later citation, find the missing live reference or restoration path.

## Emit Claims, Not Pre-Checks

A proof line is the solver's *claim* about an operation it just performed,
written in VeriPB's language. Emit the certification the operation logically
warrants, on the assumption that the rest of the solver is correct, and let
VeriPB check it. The emitter's job is to state the claim faithfully; deciding
whether the claim holds is VeriPB's job.

When preprocessing fixes a pure literal, the certification is one line:

    red 1 ~x4 >= 1 : x4 -> 0 ;

That line *is* the meaning of "x4 is pure, so fix it false." If x4 really is
pure, VeriPB autoproves the redundancy proofgoals — under the witness, every
constraint holding the opposite literal `x4` reduces to something it can RUP.
We do not re-derive that fact in the emitter before writing the line.

If a faithfully-emitted certification is **rejected**, that is the proof
system doing its job — it has surfaced a bug, of one of two kinds:

- the solver is wrong (the "pure" literal was not actually pure): a real bug,
  fix it at its source; or
- proof emission is incomplete — usually the proof database has **drifted**
  from the solver's formula because a reduction the solver made was not
  mirrored into the proof (e.g. a clause the solver deleted still sits in
  VeriPB's database). Fix the mirroring so the database reflects solver state.

What you must **not** do is have the emitter inspect the proof database,
predict whether VeriPB will accept the step, and fall back to an unchecked
`a` assertion when it would not. That suppresses the exact signal the proof
exists to provide, and conflates "the solver might be buggy" (VeriPB's job to
catch) with "our emission is incomplete" (our job to fix). Such predictive
guards are at best transitional scaffolding around incomplete database
mirroring; the target state is faithful mirroring plus unconditional
emission, where a rejection always means a bug.

