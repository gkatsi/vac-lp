\ --prooflog OFF-BRANCH integer-lift banking: an integer bound
\ (delta_zero = 9 > LP_opt = 4.5) whose shortfall is banked onto a forced-to-1
\ variable that the converged dual left OFF the unit branch. veripb-VERIFIED.
\
\ The single equality -x0 + 2 x2 = 1 chains two forcings: x2 in [0,1] with
\ 2 x2 = 1 + x0 forces x2 = 1, and x2 = 1 then forces x0 = 1. The direct
\ equality x1 = 1 forces x1. All three end pinned to 1 (obj 3 each), banking
\ delta_zero = 9.
\
\ The converged dual is the "adversarial" one y(C0) = -3, y(x1=1) = +3, whose
\ multipliers cancel: recon = sum y*b = 0. Folding the two recorded forced-to-1
\ vars (x1, x2) at their LP minimum gives recon_fold = 3, so the integer lift
\ must bank a shortfall of 9 - 3 = 6 = obj(x1) + obj(x2).
\
\ Each forced-to-1 var can bank in the range [T_r, -d_s_k] (width obj_k) by
\ shifting up to obj_k of coefficient weight onto its derived unit x_k >= 1 --
\ regardless of the sign of T_r / lhs[k]:
\   * x2 is on the unit branch (lhs = -6 <= 0): banks obj 3.
\   * x1 is OFF the unit branch (lhs = +3 > 0): the dual spent y=+3 on the x1=1
\     row, yet x1 still absorbs its obj 3 -- extra shifts its trivial ~x1 >= 0
\     term toward the unit (here to exactly obj_k, contributing 0 net rhs while
\     freeing x2 to bank the full 9).
\ shortfall 6 = obj(x1) + obj(x2) -> distributes (extra x1=3, x2=3) -> certified.
\
\ x0 is NOT part of the shortfall: it is handled as a FREE column by the LP dual
\ (the y(C0) = -3 multiplier plus the b' reduction), with rc0(x0) = 0.
\
\ Earlier the emitter only topped up the unit branch (lhs <= 0) and left this
\ BoundNotCertifiable; distributing over all forced-to-1 vars closes it. Bound
\ (9) checked by tests/integration_tests.rs
\ (regression_test_instances_match_expected_bounds); the proof by
\ tests/prooflog_tests.rs (prooflog_chained_forcing_integer_bound_banks_off_branch).
Minimize
 3 x0 + 3 x1 + 3 x2
Subject To
 - x0 + 2 x2 = 1
 x1 = 1
End
