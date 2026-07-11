\ Known-defect repro (2026-07-07): the dyadic {base, exp} backend panics while
\ solving this instance, converting a converged slack whose value does not fit
\ Ratio<i64> back to rational at `src/vac.rs` `to_r`
\ (.expect("active scalar value fits in Ratio<i64>")). This is a scalar-backend
\ representability limit, reproducible in a plain `solve()` with no `--prooflog`.
\
\ The exact-rational backend (--no-default-features) solves it cleanly: the LP
\ relaxation optimum is 1/6, VAC-consistent.
\
\ Excluded from the fixture solve corpus (it panics on the default backend) and
\ covered instead by tests/integration_tests.rs
\ (dyadic_to_r_overflow_panics / dyadic_to_r_overflow_solves_on_rational).
\ See PROOFLOG_UB_PATH_GAPS.md.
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
