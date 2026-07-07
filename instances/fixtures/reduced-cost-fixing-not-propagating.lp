\ Regression (2026-07-07): with `--upper-bound 3 --prooflog` the proof is
\ veripb-VERIFIED (BOUNDS 2 INF).
\
\ Without an upper bound the solve converges to the LP relaxation optimum 3/2.
\ With the incumbent bound 3 the solver's integer reasoning raises the lower
\ bound to 2 (the integer optimum), at which point x1 — a variable appearing
\ only in the objective, with cost 1 — is eliminated by reduced-cost fixing:
\ 2 + 1 reaches the incumbent bound, so x1 = 0. The fixing's stored dual is a
\ dual of the LP *reduced* by the fixed variables, so the emitter combines it
\ with the *reduced* rows (each original row substituted by the prefix
\ assignment, emitted as its own `pol`) rather than the original rows. It used
\ to combine the original rows with the reduced dual and self-check the result,
\ which tripped SelfCheckFailed("fix x1=0 does not propagate"). Checked by
\ tests/prooflog_tests.rs
\ (prooflog_reduced_cost_fixing_to_zero_reduced_row_verifies).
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
