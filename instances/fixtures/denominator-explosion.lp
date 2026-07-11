\ Regression repro (2026-07-07): conflict analysis used to alternate forever
\ between x2 and x5. Resolving x2 through c1 reintroduced x5; resolving x5
\ through c2 reintroduced x2, and the next analysis pass resolved x2 again.
\ The direction coefficients grew without bound and solve() never returned.
\
\ Conflict analysis now resolves each variable at most once. This instance must
\ converge to the LP bound 2 on both backends.
\
\ From the proof-logging fuzz sweep, seed 3, instance #10487 (ub = None). The
\ objective lists all five variables (two with coefficient 0) only to pin the
\ parser's first-appearance variable order to the fuzz indices.
Minimize
  obj: x1 + 2 x2 + x3 + 0 x4 + 0 x5

Subject To
  c1: 2 x1 + x2 + x3 + 2 x5 = 2
  c2: x1 + x2 + 2 x5 = 2
  c3: x2 + 2 x3 >= 1

Binary
  x1 x2 x3 x4 x5

End
