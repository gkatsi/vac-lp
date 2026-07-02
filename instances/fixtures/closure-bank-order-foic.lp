\ Regression for the closure-banking / F0IC ordering interaction, found while
\ adding integer banking of BC-forced closure literals.
\
\ 4 x0 >= 1 BC-forces x0 = 1 in the root closure (integer rounding of
\ x0 >= 1/4). Banking that literal's reduced cost BEFORE F0IC mutates rc
\ without any constraint multiplier to attribute it to, which breaks the
\ unfolded dual identity F0IC's accounting verifies against: with
\ --verify-dual the F0IC pass panicked with "dual feasibility violated for
\ var 0" on this instance. Banking is therefore deferred until after F0IC
\ (matching where the priced path banked such literals historically).
\
\ The expected bound is 7/2: F0IC LP-prices the already-forced x0 first
\ (y = 10/4 banks 5/2, emptying rc1(x0), so the deferred closure bank adds 0)
\ and the x1 + x2 row contributes 1. The integer optimum is 11 — capturing the
\ remaining lift would need F0IC to fold crisp literals instead of pricing
\ them, which is future work; this fixture pins today's contract.
\
\ Bound checked by tests/integration_tests.rs
\ (regression_test_instances_match_expected_bounds); the verify-dual
\ interaction by tests/solver_tests.rs
\ (closure_banking_defers_to_after_foic_under_verification).
Minimize
 10 x0 + x1 + x2
Subject To
 4 x0 >= 1
 x1 + x2 >= 1
End
