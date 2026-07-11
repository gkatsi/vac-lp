\ Known-defect repro (2026-07-07): solving this instance does not terminate on
\ either backend. An elementary-projection / knapsack step drives the exact
\ arithmetic into an unbounded i128-modulo denominator blowup, so each step gets
\ slower without ever converging (the proof-logging fuzz sweep only escapes it via
\ its per-instance wall-clock timeout). ub = None, so no reduced-cost fixing is
\ involved — the blowup is in the core EPT arithmetic, not the upper-bound path.
\
\ Excluded from the fixture solve corpus (it hangs on both backends); kept here as
\ a tracked repro. See PROOFLOG_UB_PATH_GAPS.md.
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
