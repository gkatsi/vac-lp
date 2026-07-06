\ --prooflog root-closure BC co-variable folded into an rc-fixing pol.
\ veripb-VERIFIED with an incumbent upper bound of 5 (set by the proof test;
\ this file carries no ub, so the bound-regression solve below reports the
\ plain no-ub bound).
\
\ obj = [2,3,1,2,3], single equality 2 x2 - x3 - x4 = 1, ub = 5.
\ Bound consistency forces x2 >= 1 (2 x2 = 1 + x3 + x4 >= 1 => x2 >= 1/2, and
\ integrality rounds up), banking delta_zero = 3 (= IP_opt, above LP_opt = 1/2).
\ With ub = 5 the two FREE variables x0, x1 are then reduced-cost-fixed to 0
\ (3 + obj >= 5).
\
\ The emitter must derive x2 >= 1 as a root-closure `rup` unit BEFORE the
\ rc-fixing group's per-fixing `pol`s, so those pols FOLD x2 (substitute x2 = 1,
\ +5 to the rhs) instead of FLOORING it (charging its LP reduced cost as if
\ free). Flooring left the single-variable pol short of propagating x0 = 0 and
\ tripped the `fix x=0 does not propagate` self-check (Gap 1). Interleaving the
\ recorded BC-forced literal by its rc-fixed prefix (here prefix 0, the root
\ closure) fixes it. Proof checked by
\ tests/prooflog_tests.rs (prooflog_root_forced_bc_covariable_folds).
Minimize
 2 x0 + 3 x1 + x2 + 2 x3 + 3 x4
Subject To
 2 x2 - x3 - x4 = 1
End
