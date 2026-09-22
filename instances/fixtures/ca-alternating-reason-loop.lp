\ Regression for the conflict-analysis alternating-reason non-termination
\ (fuzzer seed 1, #1563), found while making bound consistency complete.
\
\ When the within-row forcing FIXPOINT ran on the *working* trail, the
\ equality -x0 - x1 + 2 x2 = 0 (with x1 virtually seeded to 0) forced x2 = 0
\ from the min side and then, from the updated row state, x0 = 0 from the max
\ side — two literals of one row forced from OPPOSITE sides in a single call.
\ The subsequent conflict on x0 + x2 >= 1 made conflict analysis resolve x0
\ through the equality (introducing x2), then x2 through the same equality
\ (re-introducing x0), alternating with opposite-sign multipliers forever:
\ the direction grew unboundedly while the rhs never moved, and solve() hung.
\
\ The cause was a reason that used a literal forced after it: x2 was resolved
\ through the equality as though x0 were its premise, although x0 was forced
\ after x2. Conflict analysis has since been made chronological (resolution
\ marks only literals fixed before a reason's call), which rules this out, as
\ it does in ordinary pseudo-Boolean conflict analysis. The within-row scan is
\ gone: each side of an equality is now its own propagator call, so x2 = 0
\ (from the <= side) and x0 = 0 (from the >= side, run afterwards) each have
\ a cutoff past their own premises. This instance must converge (bound 5/3,
\ LP optimum) in bounded time.
\
\ Bound checked by tests/integration_tests.rs
\ (regression_test_instances_match_expected_bounds).
Minimize
 2 x0 + 3 x1 + x2 + 3 x3
Subject To
 x0 >= -1
 x0 + x2 >= 1
 - x0 - x1 + 2 x2 = 0
End
