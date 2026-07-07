\ Regression (2026-07-07): with `--upper-bound 3 --prooflog` the proof is
\ veripb-VERIFIED (BOUNDS 3 INF). The fix-to-ONE sibling of
\ reduced-cost-fixing-not-propagating.lp.
\
\ Without an upper bound the solve converges to the LP relaxation optimum 5/2.
\ With the incumbent bound 3 the solver prunes to Infeasible via a chain of three
\ reduced-cost-fixing groups:
\   group 0: x4 = 0        (obj coeff 3 alone reaches the incumbent)
\   group 1: x1 = 0, x5 = 0
\   group 2: x2 = 1, x3 = 1
\
\ Each group's stored dual is a dual of the LP *reduced* by the already-fixed
\ variables. The emitter therefore applies those multipliers to the *reduced*
\ rows — each original row substituted by the prefix assignment and emitted as
\ its own `pol` step — rather than to the original rows. It used to instead
\ combine the original rows with the reduced dual and floor/fold the fixed
\ variables back out, then self-check the result; on this instance that produced
\ a too-weak constraint (rhs <= 0) for x2 = 1 and tripped
\ SelfCheckFailed("fix x2=1 does not propagate"). The reduced-row rewrite (emit
\ the reduction, trust the algorithm, let veripb verify) certifies it on both
\ backends. Checked by tests/prooflog_tests.rs
\ (prooflog_reduced_cost_fixing_to_one_reduced_row_verifies).
\
\ From the randomized proof-logging sweep, seed 3, instance #12097.
Minimize
  obj: 2 x1 + 0 x2 + 0 x3 + 3 x4 + x5

Subject To
  c1: - x2 + x5 >= -1
  c2: x1 + 2 x4 + x5 >= 2
  c3: x3 + x4 + 2 x5 >= 1

Binary
  x1 x2 x3 x4 x5

End
