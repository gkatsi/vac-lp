\ 5-variable set cover: each pair must be covered.
\ Optimal LP relaxation bound = 5/2.
Minimize
  obj: x1 + x2 + x3 + x4 + x5

Subject To
  c1: x1 + x2 >= 1
  c2: x2 + x3 >= 1
  c3: x3 + x4 >= 1
  c4: x4 + x5 >= 1
  c5: x5 + x1 >= 1

Binary
  x1 x2 x3 x4 x5

End
