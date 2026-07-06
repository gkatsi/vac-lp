\ --prooflog variable that is BOTH BC-forced and rc-fixed.
\ veripb-VERIFIED with an incumbent upper bound of 8 (set by the proof test;
\ this file carries no ub).
\
\ obj = [0,3,3,1], equality -x0 - 2 x1 + 2 x2 - x3 = 1, plus a trivial x0+x3>=0,
\ ub = 8. Bound consistency on the equality forces x1 = 0 (2 x1 <= 1 => x1 = 0)
\ and x2 = 1, banking delta_zero = 3. The initial reduced-cost scan ALSO fixes
\ x1 = 0, so x1 lands in the rc-fixing certificate group while being genuinely
\ root-BC-forced.
\
\ A variable in that overlap must be derived once, via the simpler BC `rup` unit
\ (rows force it), and its redundant reduced-cost `pol` skipped -- the group's
\ stored dual need not (and here does not) yield a propagating single-variable
\ pol for a fact the rows already force. The emitter keeps such a variable in the
\ recorded BC-forced set, emits its `rup`, and skips the group pol whose literal
\ is already established. Proof checked by
\ tests/prooflog_tests.rs (prooflog_bc_forced_and_rc_fixed_variable).
Minimize
 3 x1 + 3 x2 + x3
Subject To
 - x0 - 2 x1 + 2 x2 - x3 = 1
 x0 + x3 >= 0
End
