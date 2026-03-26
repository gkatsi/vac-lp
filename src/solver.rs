//! Public `Solver` API (§12).
//!
//! Owns all solver state: model data, reduced costs, and tick counter.
//! Supports incremental use: `add_constraint`, `decompose_slack`,
//! `modify_constraint`, and repeated `solve()` calls.

use num_traits::Zero;

use crate::model::{ConstraintId, Problem, VarId};
use crate::rational::Rational;
use crate::reduced_costs::ReducedCosts;
use crate::sparse::{ConstraintMatrix, build_csc};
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
    /// Number of variables fixed by reduced-cost fixing so far in this `solve()` call.
    pub num_fixed_literals: usize,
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
    /// Objective coefficients for each internal variable.
    obj: Vec<i64>,
    /// Constraint data for both exposed and hidden internal constraints.
    constraints: Vec<ConstraintData>,
    /// CSR representation of the constraint matrix, kept up-to-date on every
    /// structural change. The CSC (`VariableIndex`) is derived from this at
    /// solve time when `csc_dirty` is true.
    matrix: ConstraintMatrix,
    /// True when the CSR has changed since the last CSC build.
    csc_dirty: bool,
    /// Current reduced costs. Grown incrementally alongside `obj`/`constraints`.
    rc: ReducedCosts,
    /// Upper bound on the optimum used for reduced-cost fixing (if set).
    upper_bound: Option<Rational>,
    /// Variables fixed by reduced-cost fixing in the most recent `solve()` call.
    fixed_literals: Vec<(VarId, bool)>,
    /// Budget per `solve()` call (u64::MAX = unlimited).
    budget: u64,
    /// Ticks elapsed in the most recent `solve()` call.
    last_ticks: u64,
    /// Public variable -> primary internal variable.
    public_to_internal_var: Vec<VarId>,
    /// Internal variable -> (public variable, is_complement).
    internal_to_public_var: Vec<(VarId, bool)>,
    /// Public constraint -> internal constraint.
    public_to_internal_constraint: Vec<ConstraintId>,
    /// Complement equality row for each internal variable.
    complement_rows: Vec<Option<ConstraintId>>,
    /// Complement variable for each internal variable.
    complement_vars: Vec<Option<VarId>>,
    /// Optional names for public variables (from LP parser).
    var_names: Vec<String>,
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
            matrix: ConstraintMatrix::empty(),
            csc_dirty: false,
            rc: ReducedCosts::new(&[], 0),
            upper_bound: None,
            fixed_literals: Vec::new(),
            budget,
            last_ticks: 0,
            public_to_internal_var: Vec::new(),
            internal_to_public_var: Vec::new(),
            public_to_internal_constraint: Vec::new(),
            complement_rows: Vec::new(),
            complement_vars: Vec::new(),
            var_names: Vec::new(),
        }
    }

    /// Set variable names for debug output (e.g. from the LP parser).
    /// `names[j]` is the name of `VarId(j as u32)`.
    pub fn set_var_names(&mut self, names: Vec<String>) {
        self.var_names = names;
    }

    /// Add a variable. Returns its `VarId`.
    pub fn add_variable(&mut self, obj_coeff: i64) -> VarId {
        let public = VarId(self.public_to_internal_var.len() as u32);
        let primary = VarId(self.obj.len() as u32);
        let complement = VarId(self.obj.len() as u32 + 1);

        self.obj.push(obj_coeff);
        self.obj.push(0);
        self.rc.push_variable(obj_coeff);
        self.rc.push_variable(0);
        self.public_to_internal_var.push(primary);
        self.internal_to_public_var.push((public, false));
        self.internal_to_public_var.push((public, true));
        self.complement_rows.push(None);
        self.complement_rows.push(None);
        self.complement_vars.push(Some(complement));
        self.complement_vars.push(Some(primary));

        let complement_c = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintData {
            terms: vec![(primary, 1), (complement, 1)],
            rhs: 1,
            is_equality: true,
            decomposition: None,
        });
        self.matrix
            .push_row(&[(primary, 1), (complement, 1)], 1, true);
        self.rc.push_constraint();
        self.complement_rows[primary.0 as usize] = Some(complement_c);
        self.complement_rows[complement.0 as usize] = Some(complement_c);
        self.csc_dirty = true;
        public
    }

    /// Add a constraint. Returns its `ConstraintId`.
    pub fn add_constraint(
        &mut self,
        terms: &[(VarId, i64)],
        rhs: i64,
        is_equality: bool,
    ) -> ConstraintId {
        let id = ConstraintId(self.public_to_internal_constraint.len() as u32);
        let internal_terms = self.translate_terms(terms);
        let internal_id = ConstraintId(self.constraints.len() as u32);
        self.constraints.push(ConstraintData {
            terms: internal_terms.clone(),
            rhs,
            is_equality,
            decomposition: None,
        });
        self.matrix.push_row(&internal_terms, rhs, is_equality);
        self.rc.push_constraint();
        self.public_to_internal_constraint.push(internal_id);
        self.csc_dirty = true;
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
        let var_index = build_csc(&self.matrix, self.obj.len());
        self.csc_dirty = false;
        let mut prev_bound = self.rc.delta_zero();
        let mut prev_ticks = 0u64;
        let mut rc_fixed: Vec<(VarId, bool)> = Vec::new();
        let var_names = self.internal_var_names();
        let problem = Problem {
            matrix: &self.matrix,
            var_index: &var_index,
            obj: &self.obj,
            var_names: &var_names,
            complement_rows: &self.complement_rows,
            complement_vars: &self.complement_vars,
        };
        let reason = vac(
            &problem,
            &mut self.rc,
            &mut ticks,
            &mut |event| {
                let (phase, bound, theta, total_ticks, num_fixed) = match event {
                    VacEvent::Foic {
                        bound,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::Foic, bound, Rational::zero(), t, num_fixed),
                    VacEvent::Step {
                        bound,
                        theta,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::VacStep, bound, theta, t, num_fixed),
                    VacEvent::Theta {
                        bound,
                        theta,
                        ticks: t,
                        num_fixed,
                    } => (IterPhase::Vac, bound, theta, t, num_fixed),
                };
                on_iter(IterationInfo {
                    phase,
                    bound,
                    theta,
                    bound_delta: bound - prev_bound,
                    ticks: total_ticks,
                    ticks_delta: total_ticks - prev_ticks,
                    num_fixed_literals: num_fixed,
                });
                prev_bound = bound;
                prev_ticks = total_ticks;
            },
            self.upper_bound,
            &mut rc_fixed,
        );
        self.rc.reset_rounding_zero_flags();
        self.last_ticks = ticks.elapsed();
        self.fixed_literals = self.project_fixed_literals(&rc_fixed);
        match reason {
            StopReason::VACConsistent => SolveResult::VACConsistent,
            StopReason::Infeasible => SolveResult::Infeasible,
            StopReason::BudgetExhausted => SolveResult::BudgetExhausted,
        }
    }

    // ── Upper bound / RC fixing ────────────────────────────────────────────────

    /// Set an upper bound on the optimum. After each EPT step in `solve()`,
    /// any variable whose reduced cost satisfies `delta_zero + rc[j][v] >= ub`
    /// is permanently fixed to `1-v`. The fixed literals are accessible via
    /// [`fixed_literals`](Self::fixed_literals) after the call returns.
    pub fn set_upper_bound(&mut self, ub: Rational) {
        self.upper_bound = Some(ub);
    }

    /// Clear the upper bound set by [`set_upper_bound`](Self::set_upper_bound).
    pub fn clear_upper_bound(&mut self) {
        self.upper_bound = None;
    }

    /// Variables fixed by reduced-cost fixing in the most recent `solve()` call.
    /// Each entry is `(VarId, value)` where `value` is the forced assignment.
    pub fn fixed_literals(&self) -> &[(VarId, bool)] {
        &self.fixed_literals
    }

    // ── Accessors ─────────────────────────────────────────────────────────────

    /// Reduced cost for `(var, value)`.
    pub fn reduced_cost(&self, var: VarId, value: bool) -> Rational {
        let var = self.public_to_internal_var[var.0 as usize];
        self.rc.assignment_cost(var, value, &self.complement_vars)
    }

    /// Dual multiplier (`rc_slack[i]`) for constraint `i`.
    pub fn dual_multiplier(&self, constraint: ConstraintId) -> Rational {
        self.rc
            .rc_slack(self.public_to_internal_constraint[constraint.0 as usize])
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
        self.rc
            .set_signed(self.public_to_internal_var[var.0 as usize], value);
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
            let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
            let cd = &self.constraints[internal_c.0 as usize];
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

        let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
        let old_rc_slack = self.rc.rc_slack(internal_c);

        // Allocate order + excess variables.
        let mut order_vars = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let v = self.add_variable(0);
            order_vars.push(v);
        }
        let mut excess_vars = Vec::with_capacity((n as usize).saturating_sub(1));
        for _ in 0..n.saturating_sub(1) {
            let v = self.add_variable(0);
            excess_vars.push(v);
        }

        // Modify original constraint: becomes equality, order vars replace slack.
        {
            let cd = &mut self.constraints[internal_c.0 as usize];
            cd.is_equality = true;
            for &ov in &order_vars {
                cd.terms
                    .push((self.public_to_internal_var[ov.0 as usize], -1));
            }
        }

        // Add chain constraints o_k - e_k = o_{k+1}.
        let mut chain_constraints = Vec::new();
        let chain_terms: Vec<_> = (0..(n as usize).saturating_sub(1))
            .map(|k| {
                vec![
                    (self.public_to_internal_var[order_vars[k].0 as usize], 1i64),
                    (
                        self.public_to_internal_var[excess_vars[k].0 as usize],
                        -1i64,
                    ),
                    (
                        self.public_to_internal_var[order_vars[k + 1].0 as usize],
                        -1i64,
                    ),
                ]
            })
            .collect();
        for terms in &chain_terms {
            let chain_id = ConstraintId(self.constraints.len() as u32);
            chain_constraints.push(chain_id);
            self.constraints.push(ConstraintData {
                terms: terms.clone(),
                rhs: 0,
                is_equality: true,
                decomposition: None,
            });
            self.rc.push_constraint();
        }

        // Record decomposition.
        self.constraints[internal_c.0 as usize].decomposition = Some(Decomposition {
            order_vars: order_vars.clone(),
            excess_vars: excess_vars.clone(),
            chain_constraints,
        });

        // Rebuild CSR (constraint data changed); set inherited dual on order vars.
        self.rebuild_matrix();
        for &ov in &order_vars {
            self.rc
                .set_signed(self.public_to_internal_var[ov.0 as usize], -old_rc_slack);
        }
        self.rc.set_rc_slack(internal_c, Rational::zero());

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
        let internal_c = self.public_to_internal_constraint[c_id.0 as usize];
        // If decomposed, revert: the order/excess vars are removed.
        // Full reset is conservative but safe.
        if self.constraints[internal_c.0 as usize]
            .decomposition
            .is_some()
        {
            // Remove vars added by decomposition (all vars after original count).
            // For simplicity, do a full reset of rc state.
            self.constraints[internal_c.0 as usize].decomposition = None;
            // Remove chain constraints (they were appended at the end).
            // Truncate back to the state before decomposition is complex;
            // for now we do a state reset. Structural cleanup of chain
            // constraints is left for future work.
            self.rc = ReducedCosts::new(&self.obj, self.constraints.len());
        }

        let translated = self.translate_terms(terms);
        let cd = &mut self.constraints[internal_c.0 as usize];
        cd.terms = translated;
        cd.rhs = rhs;
        cd.is_equality = is_equality;

        self.rebuild_matrix();
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Rebuild the CSR from `self.constraints` (used after modify/decompose).
    fn rebuild_matrix(&mut self) {
        self.matrix = ConstraintMatrix::empty();
        for cd in &self.constraints {
            self.matrix.push_row(&cd.terms, cd.rhs, cd.is_equality);
        }
        self.csc_dirty = true;
    }

    fn translate_terms(&self, terms: &[(VarId, i64)]) -> Vec<(VarId, i64)> {
        terms
            .iter()
            .map(|&(v, c)| (self.public_to_internal_var[v.0 as usize], c))
            .collect()
    }

    fn internal_var_names(&self) -> Vec<String> {
        let mut names = vec![String::new(); self.obj.len()];
        for (public_idx, &internal) in self.public_to_internal_var.iter().enumerate() {
            let base = self
                .var_names
                .get(public_idx)
                .cloned()
                .unwrap_or_else(|| format!("x{}", public_idx));
            names[internal.0 as usize] = base.clone();
            names[internal.0 as usize + 1] = format!("{base}__bar");
        }
        names
    }

    fn project_fixed_literals(&self, rc_fixed: &[(VarId, bool)]) -> Vec<(VarId, bool)> {
        let mut projected: Vec<Option<bool>> = vec![None; self.public_to_internal_var.len()];
        for &(internal, value) in rc_fixed {
            let (public, is_complement) = self.internal_to_public_var[internal.0 as usize];
            let public_value = if is_complement { !value } else { value };
            match &mut projected[public.0 as usize] {
                Some(prev) => debug_assert_eq!(*prev, public_value),
                slot @ None => *slot = Some(public_value),
            }
        }
        projected
            .into_iter()
            .enumerate()
            .filter_map(|(i, v)| v.map(|value| (VarId(i as u32), value)))
            .collect()
    }

    fn _reset_state(&mut self) {
        self.rc = ReducedCosts::new(&self.obj, self.constraints.len());
    }
}

impl Default for Solver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rational::r;

    #[test]
    fn decompose_slack_chain_rows_use_internal_ids() {
        let mut s = Solver::new();
        let x0 = s.add_variable(1);
        let x1 = s.add_variable(1);
        let c0 = s.add_constraint(&[(x0, 1), (x1, 1)], 1, false);

        let (order_vars, excess_vars) = s.decompose_slack(c0, 2).unwrap();
        let internal_c = s.public_to_internal_constraint[c0.0 as usize];
        let decomp = s.constraints[internal_c.0 as usize]
            .decomposition
            .as_ref()
            .unwrap();
        let chain = decomp.chain_constraints[0];
        let terms = &s.constraints[chain.0 as usize].terms;

        assert_eq!(
            terms,
            &vec![
                (s.public_to_internal_var[order_vars[0].0 as usize], 1),
                (s.public_to_internal_var[excess_vars[0].0 as usize], -1),
                (s.public_to_internal_var[order_vars[1].0 as usize], -1),
            ]
        );
    }

    #[test]
    fn reduced_cost_reports_full_public_assignment_cost() {
        let mut s = Solver::new();
        let x = s.add_variable(0);
        let internal = s.public_to_internal_var[x.0 as usize];
        let complement = VarId(internal.0 + 1);

        s.rc.set_signed(internal, r(3));
        s.rc.set_signed(complement, r(-5));

        assert_eq!(s.reduced_cost(x, false), r(8));
        assert_eq!(s.reduced_cost(x, true), r(0));
    }
}
