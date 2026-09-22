\ Regression for the --prooflog INFEASIBILITY reporting path (fuzzer #15509,
\ seed 1). The 0/1 system has no integer solution, but is LP-feasible, so the
\ LP dual sees nothing wrong (LP_opt = 3/2):
\   "-2 x0 - x2 = -1"  (i.e. 2 x0 + x2 = 1)  forces x0 = 0, then x2 = 1;
\   "2 x1 + x2 = 2"    with x2 = 1           forces x1 = 1/2 -> no integer.
\
\ Historically the within-equality cascade (x0=0 => x2=1) was missed by BC --
\ the forcing scan read only the row's entry state -- so the conflict surfaced
\ via an elementary-projection step (an LP/Farkas argument RUP cannot replay)
\ and write_prooflog DECLINED with ProofLogError::Infeasible. Bound
\ consistency to each row's fixpoint now reaches the cascade at the first closure build: the
\ conflict is a bound-consistency conflict, write_prooflog emits a rup
\ refutation (veripb-verified), and the stale delta_zero reported alongside
\ Infeasible is 0 (detection happens before F0IC banks anything; it was 3).
\
\ Stop reason (Infeasible) and the stale bound (0) checked by
\ tests/integration_tests.rs (regression_test_instances_match_expected_bounds);
\ the emitted refutation by tests/prooflog_tests.rs
\ (prooflog_within_equality_cascade_infeasibility_emits_refutation). x1
\ (objective 0) appears only in the second equality; x3, x4 are free filler
\ columns carrying the rest of #15509's objective.
Minimize
 3 x0 + 3 x2 + 2 x3 + x4
Subject To
 -2 x0 - x2 = -1
 2 x1 + x2 = 2
End
