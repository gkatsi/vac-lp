\ VAC reaches delta_0 = 3 (the true integer/LP optimum). Bound consistency forces
\ x1 = 1 from `c3: x1 >= 1`; that forcing's bound contribution is banked into
\ delta_0 by folding x1, while the forcing constraint's dual multiplier is left
\ at 0. Reconstructing the bound from the raw converged dual therefore yields
\ only Sigma rc_slack*b - Sigma rc0 = 2. The termination sweep
\ (materialize_forcing_multipliers) sets rc_slack[c3] = rc1(x1) = 1 (the live
\ reduced cost of the forced literal), after which the converged dual
\ reconstructs the full bound 3 and --prooflog certifies it. This is the
\ single-variable forcing case; multi-variable BC-forcing is not yet materialized.
Minimize
  obj: 2 x1 + x3 + 3 x4

Subject To
  c1: x1 + x2 + x4 >= 2
  c2: - x1 + x2 + x3 + x4 = 1
  c3: x1 >= 1

Binary
  x1 x2 x3 x4

End
