\ Regression for the --prooflog INFEASIBILITY reporting path (fuzzer #15509,
\ seed 1). The 0/1 system has no integer solution, but is LP-feasible, so the
\ LP dual sees nothing wrong (LP_opt = 3/2):
\   "-2 x0 - x2 = -1"  (i.e. 2 x0 + x2 = 1)  forces x0 = 0, then x2 = 1;
\   "2 x1 + x2 = 2"    with x2 = 1           forces x1 = 1/2 -> no integer.
\ The solver detects this via an elementary-projection step, banking a stale
\ delta_zero = 3 first, then returning Infeasible.
\
\ write_prooflog emits a rup refutation only for a bound-consistency conflict --
\ a unit-propagation proof our BC actually derived. Here the within-equality
\ cascade (2 x0 + x2 = 1 => x0=0 => x2=1) is missed by our BC, so the conflict
\ surfaces via elementary projection (an LP/Farkas argument RUP cannot replay).
\ So write_prooflog DECLINES with ProofLogError::Infeasible rather than delegate
\ the proof to VeriPB. (A cross-constraint conflict our BC does reach is emitted
\ and veripb-verified instead -- see the prooflog_bc_infeasible_* unit tests.)
\
\ Stop reason (Infeasible) and the stale bound (3) checked by
\ tests/integration_tests.rs (regression_test_instances_match_expected_bounds);
\ the declined error by tests/prooflog_tests.rs
\ (prooflog_declines_ept_detected_infeasibility). x1 (objective 0) appears only
\ in the second equality; x3, x4 are free filler columns carrying the rest of
\ #15509's objective.
Minimize
 3 x0 + 3 x2 + 2 x3 + x4
Subject To
 -2 x0 - x2 = -1
 2 x1 + x2 = 2
End
