\ Conflict-analysis weakening deposits dual mass on both hidden box-bound
\ rows of a column; the pair prices the vacuous 0 >= -1, so min(y_l, y_u)
\ is pure waste that no EPT/F0IC move can reclaim (their moves only ever
\ raise row duals). The eager post-step cancellation banks it into delta_0
\ mid-run (stats.eager_domain_harvests > 0); before the cancellation
\ existed, the waste stayed parked until the solve-exit canonicalization
\ pass. Found by random sweep (prooflog_fuzz generator, seed 1, #38000).
Minimize
 x0 + 2 x2 + 3 x3 + 3 x4
Subject To
 2 x1 + 2 x2 - 2 x3 - 2 x4 = 2
 - x0 - 2 x1 - x2 + x3 + x4 = 0
End
