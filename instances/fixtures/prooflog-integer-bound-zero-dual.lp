\ Integer bound delta_zero > LP_opt banked by BC-forcing with an ALL-ZERO
\ converged dual. LP optimum is 1 (x1 = 0.5); integrality rounds x1 up to 1,
\ banking delta_zero = 2 above the LP optimum. Neither the floored nor the
\ LP-fold reconstruction recovers it (the dual carries none of it), so this
\ stayed BoundNotCertifiable until the emitter learned to shift x1's objective
\ weight onto its derived unit x1 >= 1 (pol <unit> 2 * => 2*x1 >= 2).
\ Regression guard for --prooflog; see tests/prooflog_tests.rs
\ (prooflog_integer_bound_zero_dual_banks_from_unit).
Minimize
 0 x0 + 2 x1
Subject To
 - x0 + 2 x1 = 1
End
