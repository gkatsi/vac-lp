\ KNOWN OPEN BUG (2026-07-07): with `--upper-bound 3 --prooflog`, the proof
\ emitter declines with SelfCheckFailed("fix x1=0 does not propagate").
\
\ Without an upper bound the solve converges to the LP relaxation optimum 3/2.
\ With the incumbent bound 3 the solver's integer reasoning raises the lower
\ bound to 2 (the integer optimum), at which point x1 — a variable appearing
\ only in the objective, with cost 1 — is eliminated by reduced-cost fixing:
\ 2 + 1 reaches the incumbent bound, so x1 = 0. The cutting-planes derivation
\ emitted for that fixing (the fixing's stored dual multipliers combined with
\ the upper-bound assumption) yields a constraint that fails to unit-propagate
\ x1 = 0, so the emitter's internal consistency check rejects it before
\ writing an unverifiable proof. Both arithmetic backends are affected.
\
\ Shrunk (5 -> 3 variables) from the randomized proof-logging sweep, seed 2,
\ instance #4565.
Minimize
  obj: x1 + 2 x2 + 3 x3

Subject To
  c1: x2 + 2 x3 >= 1

Binary
  x1 x2 x3

End
