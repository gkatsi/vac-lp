\ Negative objective coefficient: -3x + 2y minimized s.t. x + y >= 1.
\ Optimum is -3 at x=1, y=0. Exercises the complement encoding (-a*x = -a + a*x_bar)
\ and the Sum(min(obj_j, 0)) offset folded back into the reported lower bound.
Minimize
 obj: -3 x + 2 y
Subject To
 c1: x + y >= 1
Binary
 x y
End
