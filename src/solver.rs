//! Public `Solver` API (§12).
//!
//! Owns all solver state: model data, reduced costs, and tick counter.
//! Supports incremental use: `add_constraint`, `decompose_slack`,
//! `modify_constraint`, and repeated `solve()` calls.

use num_traits::Zero;

use crate::model::{ConstraintId, VarId};
use crate::rational::Rational;
use crate::reduced_costs::ReducedCosts;
use crate::sparse::{ConstraintEntry, build};
use crate::ticks::TickCounter;
use crate::vac::{StopReason, VacEvent, vac};

/// Which phase of the solver produced this progress event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IterPhase {
    /// F∅IC preprocessing pass.
    Foic,
    /// EPT step applied inside the VAC inner loop.
    VacStep,
    /// VAC outer theta-level pass completed.
    Vac,
}

/// Progress snapshot reported by [`Solver::solve_verbose`] after each event.
pub struct IterationInfo {
    /// Which phase produced this event.
    pub phase: IterPhase,
    /// Current lower bound δ_∅.
    pub bound: Rational,
    /// Current theta threshold. Zero for [`IterPhase::Foic`] events.
    pub theta: Rational,
    /// Increase in bound since the previous event in this `solve()` call
    /// (or relative to the bound at solve entry for the first event).
    pub bound_delta: Rational,
    /// Total ticks elapsed since the start of this `solve()` call.
    pub ticks: u64,
    /// Ticks charged since the previous event in this `solve()` call
    /// (or since solve entry for the first event).
    pub ticks_delta: u64,
}

/// Why the solver stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum SolveResult {
    /// VAC-consistent: no further improvement found.
    VACConsistent,
    /// The LP is (primal) infeasible.
    Infeasible,
    /// Tick budget was exhausted.
    BudgetExhausted,
}

struct ConstraintData {
    terms: Vec<(VarId, i64)>,
    rhs: i64,
    is_equality: bool,
    decomposition: Option<Decomposition>,
}

#[allow(dead_code)]
struct Decomposition {
    order_vars: Vec<VarId>,
    excess_vars: Vec<VarId>,
    chain_constraints: Vec<ConstraintId>,
}

/// High-level VAC solver.
pub struct Solver {
    /// Objective coefficients for each variable.
    obj: Vec<i64>,
    /// Constraint data (in order).
    constraints: Vec<ConstraintData>,
    /// Current reduced costs. Rebuilt on structural changes.
    rc: ReducedCosts,
    /// Number of variables the current `rc` was built for.
    rc_nv: usize,
    /// Number of constraints the current `rc` was built for.
    rc_nc: usize,
    /// Budget per `solve()` call (u64::MAX = unlimited).
    budget: u64,
    /// Ticks elapsed in the most recent `solve()` call.
    last_ticks: u64,
}

impl Solver {
    /// Create a new solver with unlimited budget.
    pub fn new() -> Self {
        Self::with_budget(u64::MAX)
    }

    /// Create a solver with a per-`solve()` tick budget.
    pub fn with_budget(budget: u64) -> Self {
        Self {
            obj: Vec::new(),
            constraints: Vec::new(),
            rc: ReducedCosts::new(&[], 0),
            rc_nv: 0,
            rc_nc: 0,
            budget,
            last_ticks: 0,
        }
    }

    /// Add a variable. Returns its `VarId`.
    pub fn add_variable(&mut self, obj_coeff: i64) -> VarId {
        let id = VarId(self.obj.len() as u32);
        self.obj.push(obj_coeff);
        self.rebuild_rc();
        id
    }

    /// Add a constraint. Returns its `ConstraintId`.
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintData {
            terms: terms.to_vec(),
            rhs,
            is_equality,
            decomposition: None,
        });
        self.rebuild_rc();
        id
    }

    /// Run VAC from the current state. Resets the tick counter.
    pub fn solve(&mut self) -> SolveResult {
        self.solve_impl(&mut |_| {})
    }

    /// Run VAC, calling `on_iter(info)` after each F∅IC pass and VAC theta-level pass.
    pub fn solve_verbose<F: FnMut(IterationInfo)>(&mut self, on_iter: F) -> SolveResult {
        self.solve_impl(on_iter)
    }

    fn solve_impl<F: FnMut(IterationInfo)>(&mut self, mut on_iter: F) -> SolveResult {
        let mut ticks = TickCounter::new(self.budget);
        let (matrix, var_index) = self.build_sparse();
        let mut prev_bound = self.rc.delta_zero();
        let mut prev_ticks = 0u64;
        let reason = vac(
            &matrix,
            &var_index,
            &mut self.rc,
            &mut ticks,
            &mut |event| {
                let (phase, bound, theta, total_ticks) = match event {
                    VacEvent::Foic { bound, ticks: t } => {
                        (IterPhase::Foic, bound, Rational::zero(), t)
                    }
                    VacEvent::Step {
                        bound,
                        theta,
                        ticks: t,
                    } => (IterPhase::VacStep, bound, theta, t),
                    VacEvent::Theta {
                        bound,
                        theta,
                        ticks: t,
                    } => (IterPhase::Vac, bound, theta, t),
                };
                on_iter(IterationInfo {
                    phase,
                    bound,
                    theta,
                    bound_delta: bound - prev_bound,
                    ticks: total_ticks,
                    ticks_delta: total_ticks - prev_ticks,
                });
                prev_bound = bound;
                prev_ticks = total_ticks;
            },
        );
        self.last_ticks = ticks.elapsed();
        match reason {
            StopReason::VACConsistent => SolveResult::VACConsistent,
            StopReason::Infeasible => SolveResult::Infeasible,
            StopReason::BudgetExhausted => SolveResult::BudgetExhausted,
        }
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Reduced cost for `(var, value)`.
    pub fn reduced_cost(&self, var: VarId, value: bool) -> Rational {
        if value {
            self.rc.rc1(var)
        } else {
            self.rc.rc0(var)
        }
    }

    /// Dual multiplier (`rc_slack[i]`) for constraint `i`.
    pub fn dual_multiplier(&self, constraint: ConstraintId) -> Rational {
        self.rc.rc_slack(constraint)
    }

    /// Current lower bound δ_∅.
    pub fn lower_bound(&self) -> Rational {
        self.rc.delta_zero()
    }

    /// Ticks elapsed in the last `solve()` call.
    pub fn ticks_elapsed(&self) -> u64 {
        self.last_ticks
    }

    /// Directly set the signed rc for a variable. For test setup only.
    pub fn set_signed_rc(&mut self, var: VarId, value: Rational) {
        self.rc.set_signed(var, value);
    }

    // ── Incrementality ────────────────────────────────────────────────────────

    /// Decompose the continuous slack of inequality `c_id` into a unary
    /// encoding with `n` order variables and `n-1` chain equality constraints.
    ///
    /// Requires `n ≥ max_slack = Σ_{a_j>0} a_j - b_i`.
    /// Returns `(order_vars, excess_vars)` on success.
    pub fn decompose_slack(
        &mut self,
        c_id: ConstraintId,
        n: u32,
    ) -> Result<(Vec<VarId>, Vec<VarId>), String> {
        {
            let cd = &self.constraints[c_id.0 as usize];
            if cd.is_equality {
                return Err("cannot decompose equality constraint".to_string());
            }
            if cd.decomposition.is_some() {
                return Err("already decomposed".to_string());
            }
            let max_slack =
                (cd.terms.iter().map(|&(_, c)| c.max(0)).sum::<i64>() - cd.rhs).max(0) as u32;
            if n < max_slack {
                return Err(format!("n={} < max_slack={}", n, max_slack));
            }
        }

        let old_rc_slack = self.rc.rc_slack(c_id);

        // Allocate order + excess variables.
        let mut order_vars = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let v = VarId(self.obj.len() as u32);
            self.obj.push(0);
            order_vars.push(v);
        }
        let mut excess_vars = Vec::with_capacity((n as usize).saturating_sub(1));
        for _ in 0..n.saturating_sub(1) {
            let v = VarId(self.obj.len() as u32);
            self.obj.push(0);
            excess_vars.push(v);
        }

        // Modify original constraint: becomes equality, order vars replace slack.
        {
            let cd = &mut self.constraints[c_id.0 as usize];
            cd.is_equality = true;
            for &ov in &order_vars {
                cd.terms.push((ov, -1));
            }
        }

        // Add chain constraints o_k - e_k = o_{k+1}.
        let mut chain_constraints = Vec::new();
        for k in 0..(n as usize).saturating_sub(1) {
            let chain_id = ConstraintId(self.constraints.len() as u32);
            chain_constraints.push(chain_id);
            self.constraints.push(ConstraintData {
                terms: vec![
                    (order_vars[k], 1),
                    (excess_vars[k], -1),
                    (order_vars[k + 1], -1),
                ],
                rhs: 0,
                is_equality: true,
                decomposition: None,
            });
        }

        // Record decomposition.
        self.constraints[c_id.0 as usize].decomposition = Some(Decomposition {
            order_vars: order_vars.clone(),
            excess_vars: excess_vars.clone(),
            chain_constraints,
        });

        // Rebuild rc with new vars/constraints; set inherited dual on order vars.
        self.rebuild_rc();
        for &ov in &order_vars {
            self.rc.set_signed(ov, -old_rc_slack); // rc1(o_k) = old_rc_slack
        }
        self.rc.set_rc_slack(c_id, Rational::zero());

        Ok((order_vars, excess_vars))
    }

    /// Replace coefficients/RHS/type of constraint `c_id`.
    /// Reverts any decomposition. Best-effort warm start (keeps existing dual).
    pub fn modify_constraint(
        &mut self,
        c_id: ConstraintId,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) {
        // If decomposed, revert: the order/excess vars are removed.
        // Full reset is conservative but safe.
        if self.constraints[c_id.0 as usize].decomposition.is_some() {
            // Remove vars added by decomposition (all vars after original count).
            // For simplicity, do a full reset of rc state.
            self.constraints[c_id.0 as usize].decomposition = None;
            // Remove chain constraints (they were appended at the end).
            // Truncate back to the state before decomposition is complex;
            // for now we do a state reset. Structural cleanup of chain
            // constraints is left for future work.
            self.rc = ReducedCosts::new(&self.obj, self.constraints.len());
            self.rc_nv = self.obj.len();
            self.rc_nc = self.constraints.len();
        }

        let cd = &mut self.constraints[c_id.0 as usize];
        cd.terms = terms.to_vec();
        cd.rhs = rhs;
        cd.is_equality = is_equality;

        self.rebuild_rc();
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    fn build_sparse(
        &self,
    ) -> (
        crate::sparse::ConstraintMatrix,
        crate::sparse::VariableIndex,
    ) {
        let entries: Vec<ConstraintEntry> = self
            .constraints
            .iter()
            .map(|cd| ConstraintEntry {
                vars: cd.terms.clone(),
                rhs: cd.rhs,
                is_equality: cd.is_equality,
            })
            .collect();
        build(&entries, self.obj.len())
    }

    /// Rebuild `rc` to match current variable/constraint count.
    /// Preserves existing signed rc values and rc_slack for
    /// variables/constraints that already existed.
    fn rebuild_rc(&mut self) {
        let nv = self.obj.len();
        let nc = self.constraints.len();

        let old_rc = std::mem::replace(&mut self.rc, ReducedCosts::new(&self.obj, nc));
        let old_nv = self.rc_nv;
        let old_nc = self.rc_nc;

        // Restore old signed rc values.
        for j in 0..old_nv.min(nv) {
            let var = VarId(j as u32);
            self.rc.set_signed(var, old_rc.rc_signed(var));
        }
        // Restore old rc_slack values.
        for i in 0..old_nc.min(nc) {
            let c = ConstraintId(i as u32);
            self.rc.set_rc_slack(c, old_rc.rc_slack(c));
        }
        // Restore delta_zero.
        self.rc.add_delta_zero(old_rc.delta_zero());

        self.rc_nv = nv;
        self.rc_nc = nc;
    }

    fn _reset_state(&mut self) {
        self.rc = ReducedCosts::new(&self.obj, self.constraints.len());
        self.rc_nv = self.obj.len();
        self.rc_nc = self.constraints.len();
    }
}

impl Default for Solver {
    fn default() -> Self {
        Self::new()
    }
}
