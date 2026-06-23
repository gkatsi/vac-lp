\ VAC reaches delta_0 = 3 (the true integer/LP optimum) via F0IC (delta_0 = 2)
\ plus one conflict-analysis EPT direction (+1). The *residual* dual left in
\ rc_slack, however, reconstructs only Sigma rc_slack*b - Sigma rc0 = 2: the
\ equality multiplier and x2's reduced cost cancel in that single-dual LP bound,
\ while the projection "shift" banked the extra unit. No overflow / rounding-zero
\ is involved. A valid single dual certifying 3 exists (y = (0, 1, 4)) but the
\ solver does not converge rc_slack to it, so --prooflog cannot certify the full
\ bound from the final dual state. See prooflog `BoundNotCertifiable`.
Minimize
  obj: 2 x1 + x3 + 3 x4

Subject To
  c1: x1 + x2 + x4 >= 2
  c2: - x1 + x2 + x3 + x4 = 1
  c3: x1 >= 1

Binary
  x1 x2 x3 x4

End
