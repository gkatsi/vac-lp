\ VAC reaches delta_0 = 3 (the true integer/LP optimum). Bound consistency forces
\ x1 = 1 from `c3: x1 >= 1`; that forcing's bound contribution is banked into
\ delta_0 by folding x1, while the forcing constraint's dual multiplier is left
\ at 0. Reconstructing the bound from the raw converged dual therefore yields
\ only Sigma rc_slack*b - Sigma rc0 = 2 during the solve. The termination sweep
\ (materialize_forcing_multipliers) sets rc_slack[c3] = rc1(x1) = 1 (the live
\ reduced cost of the forced literal), after which the converged dual
\ reconstructs the full bound 3 and --prooflog certifies it.
\
\ This is why `--verify-dual` cannot verify the full solve: c3's multiplier only
\ appears after the termination sweep, so no per-step LP-dual identity holds. It
\ requires `--pure-lp`, which builds no BC closure at all — c3 is then priced by
\ ordinary dual ascent and the solve stays on the raw LP relaxation, converging to
\ delta_0 = 5/2 <= LP_opt = 3 with an exact, verifiable dual. (The full solver
\ still banks 3 via forcing; --prooflog certifies that.) This was the lone
\ known-red case of the dyadic-soundness gate before --verify-dual required
\ --pure-lp.
Minimize
  obj: 2 x1 + x3 + 3 x4

Subject To
  c1: x1 + x2 + x4 >= 2
  c2: - x1 + x2 + x3 + x4 = 1
  c3: x1 >= 1

Binary
  x1 x2 x3 x4

End
