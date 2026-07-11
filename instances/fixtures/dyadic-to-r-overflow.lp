\ Regression repro (2026-07-07): EPT used to commit the lower bound
\ 1537228672809129301 / 2^63 on the dyadic backend. The value fit {base, exp}
\ but not Ratio<i64>, so the following progress event panicked while widening
\ delta_zero in `src/vac.rs` `to_r`.
\
\ The exact-rational backend (--no-default-features) solves it cleanly: the LP
\ relaxation optimum is 1/6. The dyadic backend now stops at the last lower
\ bound representable by both scalar layers.
\
\ Covered by tests/integration_tests.rs and tests/dyadic_tests.rs.
\
\ From the proof-logging fuzz sweep, seed 2, instance #7035 (ub = None). The
\ objective lists all five variables (two with coefficient 0) only to pin the
\ parser's first-appearance variable order to the fuzz indices.
Minimize
  obj: 2 x1 + x2 + 2 x3 + 0 x4 + 0 x5

Subject To
  c1: 2 x2 + 2 x4 >= 1
  c2: -2 x1 - 2 x2 - 2 x3 + x4 + x5 = 0

Binary
  x1 x2 x3 x4 x5

End
