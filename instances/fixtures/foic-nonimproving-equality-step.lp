\ Regression for a non-improving F0IC step that drove delta_zero NEGATIVE.
\
\ BC forces x0=0 and x3=1 from "2 x0 - x3 = -1" over [0,1]. F0IC then ran an
\ elementary projection on that equality with knapsack step k=3/2. The step is
\ node-consistent (k>0) but its net bound increment is k*rhs + sum(shift) =
\ 3/2*(-1) + 0 = -3/2: the only priced variable, x3, has objective 0, so there
\ is nothing to bank via shift, and the negative rhs is paid straight into the
\ bound. The old code only guarded k>0, so it committed the step and delta_zero
\ went 0 -> -3/2 -- BELOW the trivial obj>=0 floor and a monotonicity violation.
\ VAC then recovered only +1, stalling at the reported -1/2.
\
\ apply_constraint_ept now rejects any projection whose net increment is
\ negative. With the equality step skipped, VAC converges to the true optimum:
\ delta_zero = 1 (x0=0,x1=1,x2=0,x3=1), matching LP_opt = IP_opt = 1. The proof
\ log then certifies it with an ordinary LP-dual certificate (veripb-VERIFIED,
\ conclusion BOUNDS 1 INF) -- no BC-fold / integer-lift machinery needed.
\
\ The third row "- x2 >= -1" (x2 <= 1) is redundant, implied by the [0,1] box;
\ the solver drops it (reports constraints=2). Kept to reproduce fuzzer
\ instance #2520 (seed 1) verbatim. Bound checked by tests/integration_tests.rs
\ (regression_test_instances_match_expected_bounds).
Minimize
 3 x0 + x1 + 3 x2
Subject To
 -2 x0 + x1 + x2 - 2 x3 >= -1
 2 x0 - x3 = -1
 - x2 >= -1
End
