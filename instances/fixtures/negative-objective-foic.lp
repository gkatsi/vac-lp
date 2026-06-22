\ Negative objective coefficients + an improving F0IC pass.
\
\ Regression for the verify_dual bound-identity bug: the dual-bound check
\ delta_zero == Σ rc_slack·b − Σ rc0 omitted the negative-objective offset
\ Σ min(obj,0), so any instance whose F0IC pass improved the bound panicked
\ under --verify-dual (on BOTH backends). The <= 3 capacity forces a fractional
\ LP optimum (x3=1, x2=1/2), so F0IC raises delta_zero above 0 and the verifier
\ runs. LP optimum = -(5 + 3/2) = -13/2.
Minimize
 obj: -2 x1 - 3 x2 - 5 x3
Subject To
 c1: 2 x1 + 2 x2 + 2 x3 <= 3
Binary
 x1 x2 x3
End
