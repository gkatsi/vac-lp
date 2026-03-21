\ Chain of 4 pairwise constraints: x1+x2>=1, x2+x3>=1, x3+x4>=1, x4+x1>=1.
\ Optimal LP relaxation bound = 2.
Minimize
  obj: x1 + x2 + x3 + x4

Subject To
  c1: x1 + x2 >= 1
  c2: x2 + x3 >= 1
  c3: x3 + x4 >= 1
  c4: x4 + x1 >= 1

Binary
  x1 x2 x3 x4

End
