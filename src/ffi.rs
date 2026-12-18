//! C++ interop bridge via `cxx` (§8.1).
//!
//! Exposes the Rust `Solver` to C++ under the `vac_lp` namespace.
//! Rationals cross the boundary as `(i64, i64)` numerator/denominator pairs
//! packed into `RationalFfi`. Rust panics are caught at the boundary and
//! converted to `Result` types so they never cross the FFI.

use crate::model::{ConstraintId, VarId};

/// Error type for FFI operations (implements `std::error::Error`).
#[derive(Debug)]
pub struct FfiError(String);

impl std::fmt::Display for FfiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FfiError {}

impl From<crate::solver::MisuseError> for FfiError {
    fn from(error: crate::solver::MisuseError) -> Self {
        FfiError(error.to_string())
    }
}

// ── cxx bridge ────────────────────────────────────────────────────────────────

#[cxx::bridge(namespace = "vac_lp")]
pub mod bridge {
    /// Solver configuration passed at construction time.
    struct Config {
        /// Tick budget per `solve()` call; `u64::MAX` = unlimited.
        tick_budget: u64,
        /// Path for Perfetto trace output; empty = no tracing.
        trace_path: String,
    }

    /// Why the solver stopped.
    #[derive(Debug)]
    #[repr(u8)]
    enum SolveStatus {
        VACConsistent = 0,
        BudgetExhausted = 1,
        Infeasible = 4,
        InvalidModel = 5,
    }

    /// Reason a variable was fixed.
    #[derive(Debug)]
    #[repr(u8)]
    enum FixingKind {
        BoundConsistency = 0,
        ReducedCost = 1,
    }

    /// Result returned by `solve()`.
    struct SolveResult {
        /// Numerator of the lower bound rational.
        lower_bound_num: i64,
        /// Denominator of the lower bound rational (always > 0).
        lower_bound_den: i64,
        /// Why the solver stopped.
        stop_reason: SolveStatus,
        /// Ticks used in this solve call.
        ticks_used: u64,
    }

    /// A rational number as a num/den pair (den > 0, fully reduced).
    struct RationalFfi {
        num: i64,
        den: i64,
    }

    /// One sparse matrix entry.
    struct LinearTermFfi {
        var: u32,
        coefficient: i64,
    }

    /// A reduced-cost fixing: variable `var` forced to `value`.
    struct Fixing {
        var: u32,
        value: bool,
    }

    /// A fixing and its proof provenance, in derivation order.
    struct FixingEvent {
        var: u32,
        value: bool,
        kind: FixingKind,
        /// Certificate group id, or `u32::MAX` for bound-consistency events.
        group: u32,
        /// Stable opaque id of the derived unit row.
        unit_row: u32,
    }

    /// A row a derivation cites: constraint `constraint`, or its chain
    /// equality `chain_index` when that is not `u32::MAX`; the `<=` side of an
    /// equality when `le_side`.
    struct RowRefFfi {
        constraint: u32,
        chain_index: u32,
        le_side: bool,
    }

    /// One resolved reason of a learned row's derivation (proof_tracer.h).
    struct DerivationStepFfi {
        row: RowRefFfi,
        saturate_row: bool,
        base: i64,
        pivot: i64,
        saturate: bool,
        times: i64,
        axioms_begin: u32,
        axioms_end: u32,
    }

    /// The literal axiom `x_var >= 0` (`positive`) or `~x_var >= 0`, times
    /// `multiplier`.
    struct LiteralAxiomFfi {
        var: u32,
        positive: bool,
        multiplier: i64,
    }

    /// A learned row `Σ terms >= rhs` under public id `id`, with the parts of
    /// its derivation that are not lists (proof_tracer.h).
    struct LearnedRowFfi {
        id: u32,
        /// Whether the row is stated (`terms`, `rhs`): false for a step of a
        /// later row's derivation, which is what its derivation derives.
        stated: bool,
        rhs: i64,
        has_conflict: bool,
        conflict: RowRefFfi,
        saturate_conflict: bool,
        saturate: bool,
        divisor: i64,
        /// Whether the derivation reads a slack, which the fields above cannot
        /// describe: only `veripb` does.
        slacks: bool,
        /// The VeriPB lines deriving the constraint, one per line, a cited row
        /// written `@c` (its `>=` side), `@c<` (an equality's `<=` side) or
        /// `@c#k` (chain equality `k` of decomposed row `c`).
        veripb: String,
    }

    unsafe extern "C++" {
        include!("vac-lp/proof_tracer.h");

        /// A C++ proof tracer (proof_tracer.h).
        type ProofTracer;

        fn learned(
            self: Pin<&mut ProofTracer>,
            row: &LearnedRowFfi,
            terms: &[LinearTermFfi],
            steps: &[DerivationStepFfi],
            axioms: &[LiteralAxiomFfi],
        ) -> Result<()>;
        fn deleted(self: Pin<&mut ProofTracer>, id: u32) -> Result<()>;
        fn variable_added(self: Pin<&mut ProofTracer>, var: u32) -> Result<()>;
    }

    extern "Rust" {
        /// Opaque solver handle.
        type Solver;

        /// Construct a new solver with the given configuration.
        fn new_solver(config: &Config) -> Box<Solver>;

        /// Parse an LP/MPS file with the Rust parser and construct a solver.
        fn load_solver(config: &Config, path: &str, clamp: bool) -> Result<Box<Solver>>;

        /// Start recording subsequent API calls as NDJSON. This must be called
        /// before adding variables or constraints.
        fn enable_api_trace(self: &mut Solver, path: &str) -> Result<()>;

        /// Flush and disable incremental API tracing.
        fn finish_api_trace(self: &mut Solver) -> Result<()>;

        /// Add a 0/1 variable with objective coefficient `obj_coeff` without
        /// adding constraints. Add explicit `x >= 0` and `-x >= -1` rows before
        /// solving. Returns the variable ID (usable in `add_constraint`).
        /// Throws on API misuse (a negative objective coefficient after
        /// reduced-cost fixing).
        fn add_variable(self: &mut Solver, obj_coeff: i64) -> Result<u32>;

        /// Add a linear constraint: `Σ coeffs[i]*vars[i] >= rhs`
        /// (or `= rhs` if `is_equality`). Warm start guaranteed.
        /// Returns the constraint ID. Throws on API misuse (an unknown or
        /// repeated variable in the terms).
        fn add_constraint(
            self: &mut Solver,
            vars: &[u32],
            coeffs: &[i64],
            rhs: i64,
            is_equality: bool,
        ) -> Result<u32>;

        /// Decompose the slack of inequality `constraint` into a unary
        /// encoding with `n` binary variables. Returns the ID of the
        /// first new order variable. Fails if `n < max_slack`.
        ///
        /// Keeps the bound, the duals and the fixings with their unit rows,
        /// unless the solver holds learned rows: those go, and the fixings
        /// with them.
        fn decompose_slack(self: &mut Solver, constraint: u32, n: u32) -> Result<u32>;

        /// Replace the coefficients/RHS/type of an existing constraint.
        /// Reverts any prior slack decomposition. Throws on API misuse (an
        /// unknown constraint, a derived unit row, or bad terms).
        fn modify_constraint(
            self: &mut Solver,
            constraint: u32,
            vars: &[u32],
            coeffs: &[i64],
            rhs: i64,
            is_equality: bool,
        ) -> Result<()>;

        /// Declare the marginalization rows of one cost function as a table,
        /// propagated as a group. `rows` lists the rows scope position by scope
        /// position; `position_sizes[k]` is how many belong to position `k`.
        /// Throws on API misuse (rows that do not form a table, or a row that
        /// already belongs to one).
        fn declare_table_group(
            self: &mut Solver,
            rows: &[u32],
            position_sizes: &[u32],
        ) -> Result<()>;

        /// Run the VAC algorithm from the current dual state.
        fn solve(self: &mut Solver) -> SolveResult;

        /// Learn rows from integer conflicts (docs/ALGORITHM.md §9.5), restarting
        /// with each; the same as `set_cut_mode("restart")`.
        fn set_learn_cuts(self: &mut Solver, enabled: bool);

        /// When to learn rows from integer conflicts: `off`, `restart`,
        /// `retry`, `level` or `always` (docs/ALGORITHM.md §9.5).
        fn set_cut_mode(self: &mut Solver, mode: &str) -> Result<()>;

        /// Connect `tracer`, replacing any connected before (proof_tracer.h).
        fn connect_proof_tracer(self: &mut Solver, tracer: UniquePtr<ProofTracer>);

        /// Disconnect the proof tracer.
        fn disconnect_proof_tracer(self: &mut Solver);

        /// The message of the exception that disconnected the proof tracer, or
        /// empty.
        fn proof_tracer_error(self: &Solver) -> String;

        /// Reduced cost of `var` taking `value`.
        fn reduced_cost(self: &Solver, var: u32, value: bool) -> RationalFfi;

        /// Dual multiplier for `constraint`. Box-bound rows report only their
        /// genuine slack dual; the residual column price belongs to the
        /// client, which reconstructs it from the row duals and the true
        /// objective.
        fn dual_multiplier(self: &Solver, constraint: u32) -> RationalFfi;

        /// Number of internal chain equalities created by `decompose_slack`
        /// for this public constraint.
        fn decomposition_num_chain_constraints(self: &Solver, constraint: u32) -> usize;

        /// Current dual multiplier for one decomposition-chain equality.
        /// Returns 0/1 if the constraint or chain index is out of range.
        fn decomposition_chain_multiplier(
            self: &Solver,
            constraint: u32,
            chain_index: usize,
        ) -> RationalFfi;

        /// Current lower bound δ_∅.
        fn lower_bound(self: &Solver) -> RationalFfi;

        /// Whether `lower_bound` (and a solve's reported bound) is the exact
        /// value of the dual the solver holds. It is not when that value
        /// does not fit the `i64` rational and was rounded down: the
        /// exported dual then proves a higher bound than the one reported.
        fn bound_is_exact(self: &Solver) -> bool;

        /// Read-only access to ordinary model rows. `constraint_id(index)` maps
        /// the dense enumeration index to the stable public ID consumed by all
        /// row accessors and `dual_multiplier`.
        fn num_variables(self: &Solver) -> usize;
        fn num_constraints(self: &Solver) -> usize;
        fn constraint_id(self: &Solver, index: usize) -> u32;
        fn objective_coefficient(self: &Solver, var: u32) -> i64;
        fn constraint_rhs(self: &Solver, constraint: u32) -> i64;
        fn constraint_is_equality(self: &Solver, constraint: u32) -> bool;
        fn constraint_num_terms(self: &Solver, constraint: u32) -> usize;
        fn constraint_term(self: &Solver, constraint: u32, index: usize) -> LinearTermFfi;

        /// Ticks elapsed in the last `solve()` call.
        fn ticks_elapsed(self: &Solver) -> u64;

        /// Set or tighten the incumbent cutoff used by reduced-cost fixing.
        fn set_upper_bound(self: &mut Solver, num: i64, den: i64) -> Result<()>;

        /// Set the cutoff and the solution it comes from: `incumbent` lists the
        /// variables that solution assigns 1, and its objective value must be
        /// exactly `num/den`. The emitted proof then derives the cutoff from the
        /// logged solution instead of asserting it unchecked.
        fn set_upper_bound_with_incumbent(
            self: &mut Solver,
            num: i64,
            den: i64,
            incumbent: &[u32],
        ) -> Result<()>;

        /// Reduced-cost fixings accumulated by this optimization session.
        fn num_fixed_literals(self: &Solver) -> usize;
        fn fixed_literal(self: &Solver, index: usize) -> Fixing;

        /// BC fixings from the last solve, in discovery order.
        fn num_bc_forced_literals(self: &Solver) -> usize;
        fn bc_forced_literal(self: &Solver, index: usize) -> Fixing;
        fn bc_forced_prefix_len(self: &Solver, index: usize) -> usize;

        /// Value in the final crisp closure: 0 = free, 1 = false, 2 = true.
        fn crisp_value(self: &Solver, var: u32) -> u8;
        fn fold_unit_multiplier(self: &Solver, var: u32) -> RationalFfi;

        /// New fixing events from the most recent solve, in derivation order.
        fn num_events(self: &Solver) -> usize;
        fn event(self: &Solver, index: usize) -> FixingEvent;

        /// Enable/disable collection of per-fixing dual certificates during
        /// `solve()`. Enabled by default for FFI solvers because the ordered
        /// event stream requires the same snapshots.
        fn set_collect_certificate(self: &mut Solver, enabled: bool);

        /// Number of reduced-cost-fixing certificate groups from the last
        /// `solve()` (0 unless certificate collection was enabled).
        fn certificate_num_groups(self: &Solver) -> usize;

        /// Number of dual multipliers in `group` (= number of constraints), or 0
        /// if `group` is out of range.
        fn certificate_group_num_multipliers(self: &Solver, group: usize) -> usize;

        /// Dual multiplier of `group` for constraint `constraint` — a `pol`-line
        /// coefficient that justifies this group's fixings. Returns 0/1 if `group`
        /// or `constraint` is out of range.
        fn certificate_group_multiplier(
            self: &Solver,
            group: usize,
            constraint: usize,
        ) -> RationalFfi;

        /// Multiplier for one decomposition-chain equality in a reduced-cost
        /// certificate group. Returns 0/1 for an invalid group, constraint, or
        /// chain index.
        fn certificate_group_decomposition_chain_multiplier(
            self: &Solver,
            group: usize,
            constraint: u32,
            chain_index: usize,
        ) -> RationalFfi;

        /// Number of fixings certified by `group`, or 0 if out of range.
        fn certificate_group_num_fixings(self: &Solver, group: usize) -> usize;

        /// The `index`-th fixing certified by `group`. Returns `{var: 0, value:
        /// false}` if `group` or `index` is out of range (guard with
        /// `certificate_group_num_fixings`).
        fn certificate_group_fixing(self: &Solver, group: usize, index: usize) -> Fixing;

        /// The rc-fixed prefix length whose BC closure is the folded LP `group`'s
        /// bound is stated over. 0 if `group` is out of range.
        fn certificate_group_prefix_len(self: &Solver, group: usize) -> usize;
        fn certificate_group_crisp_value(self: &Solver, group: usize, var: u32) -> u8;
        fn certificate_group_unit_multiplier(self: &Solver, group: usize, var: u32) -> RationalFfi;

        /// Set the absolute exponent ceiling E for the dyadic finest-step rule
        /// (clamped to `[0, 62]`). Process-global; affects subsequent solves on
        /// every solver. No effect on the exact rational backend. The default is
        /// 30 and need not be set for normal use.
        fn set_refine_max_exp(max_exp: u32);

        /// Current absolute exponent ceiling E for the dyadic finest-step rule.
        fn refine_max_exp() -> u32;
    }
}

// Re-export bridge types at the `ffi` module level for Rust callers.
pub use bridge::{
    Config, DerivationStepFfi, Fixing, FixingEvent, FixingKind, LearnedRowFfi, LinearTermFfi,
    LiteralAxiomFfi, RationalFfi, RowRefFfi, SolveResult, SolveStatus,
};

/// Forwards a solver's proof events to a C++ `ProofTracer`. An exception from
/// it disconnects it: its message is kept, and later events are dropped.
struct CxxTracer {
    tracer: cxx::UniquePtr<bridge::ProofTracer>,
    error: std::rc::Rc<std::cell::RefCell<String>>,
}

impl CxxTracer {
    fn live(&self) -> bool {
        self.error.borrow().is_empty() && !self.tracer.is_null()
    }

    fn fail(&self, error: cxx::Exception) {
        *self.error.borrow_mut() = error.what().to_string();
    }
}

fn row_ref_ffi(row: crate::cuts::RowRef, le_side: bool) -> RowRefFfi {
    match row {
        crate::cuts::RowRef::Constraint(c) => RowRefFfi {
            constraint: c.0,
            chain_index: u32::MAX,
            le_side,
        },
        crate::cuts::RowRef::DecompositionChain { constraint, index } => RowRefFfi {
            constraint: constraint.0,
            chain_index: index as u32,
            le_side,
        },
    }
}

impl crate::cuts::ProofTracer for CxxTracer {
    fn learned(&mut self, row: &crate::cuts::LearnedConstraint<'_>) {
        if !self.live() {
            return;
        }
        let derivation = row.derivation;
        let terms: Vec<LinearTermFfi> = row
            .terms
            .iter()
            .map(|&(var, coefficient)| LinearTermFfi {
                var: var.0,
                coefficient,
            })
            .collect();
        let mut steps = Vec::with_capacity(derivation.steps.len());
        let mut axioms = Vec::new();
        for step in &derivation.steps {
            let axioms_begin = axioms.len() as u32;
            axioms.extend(
                step.axioms
                    .iter()
                    .map(|&(var, positive, multiplier)| LiteralAxiomFfi {
                        var: var.0,
                        positive,
                        multiplier,
                    }),
            );
            steps.push(DerivationStepFfi {
                row: row_ref_ffi(step.row, step.le_side),
                saturate_row: step.saturate_row,
                base: step.base,
                pivot: step.pivot,
                saturate: step.saturate,
                times: step.times,
                axioms_begin,
                axioms_end: axioms.len() as u32,
            });
        }
        let (has_conflict, conflict) = match derivation.conflict {
            Some((r, le)) => (true, row_ref_ffi(r, le)),
            None => (
                false,
                row_ref_ffi(
                    crate::cuts::RowRef::Constraint(ConstraintId(u32::MAX)),
                    false,
                ),
            ),
        };
        let learned = LearnedRowFfi {
            id: row.id.0,
            stated: row.stated,
            rhs: row.rhs,
            has_conflict,
            conflict,
            saturate_conflict: derivation.saturate_conflict,
            saturate: derivation.saturate,
            divisor: derivation.divisor,
            slacks: derivation.has_slacks(),
            veripb: row
                .veripb_lines(|r, le| {
                    Some(match r {
                        crate::cuts::RowRef::Constraint(c) if le => format!("@{}<", c.0),
                        crate::cuts::RowRef::Constraint(c) => format!("@{}", c.0),
                        crate::cuts::RowRef::DecompositionChain { constraint, index } => {
                            format!("@{}#{index}", constraint.0)
                        }
                    })
                })
                .map(|lines| lines.join("\n"))
                .unwrap_or_default(),
        };
        if let Err(error) = self
            .tracer
            .pin_mut()
            .learned(&learned, &terms, &steps, &axioms)
        {
            self.fail(error);
        }
    }

    fn deleted(&mut self, id: ConstraintId) {
        if !self.live() {
            return;
        }
        if let Err(error) = self.tracer.pin_mut().deleted(id.0) {
            self.fail(error);
        }
    }

    fn variable_added(&mut self, var: VarId) {
        if !self.live() {
            return;
        }
        if let Err(error) = self.tracer.pin_mut().variable_added(var.0) {
            self.fail(error);
        }
    }
}

// ── FFI solver wrapper ────────────────────────────────────────────────────────

/// Opaque solver handle exposed to C++ via the cxx bridge.
pub struct Solver {
    inner: crate::solver::Solver,
    /// Path to write Perfetto trace after each `solve()`. Empty = disabled.
    trace_path: String,
    /// Non-empty for solvers imported from a file, allowing API tracing to
    /// reproduce the import before recording later incremental calls.
    api_trace_setup: Option<crate::api_trace::TraceSetup>,
    /// Whether the imported model still exactly matches `api_trace_setup`.
    api_trace_setup_pristine: bool,
    /// The message of the exception that disconnected the proof tracer.
    proof_tracer_error: std::rc::Rc<std::cell::RefCell<String>>,
}

impl Solver {
    pub fn set_learn_cuts(&mut self, enabled: bool) {
        self.inner.set_learn_cuts(enabled);
    }

    pub fn set_cut_mode(&mut self, mode: &str) -> Result<(), FfiError> {
        self.inner.set_cut_mode(mode.parse().map_err(FfiError)?);
        Ok(())
    }

    pub fn connect_proof_tracer(&mut self, tracer: cxx::UniquePtr<bridge::ProofTracer>) {
        self.proof_tracer_error = Default::default();
        self.inner.connect_proof_tracer(Box::new(CxxTracer {
            tracer,
            error: self.proof_tracer_error.clone(),
        }));
    }

    pub fn disconnect_proof_tracer(&mut self) {
        self.inner.disconnect_proof_tracer();
    }

    pub fn proof_tracer_error(&self) -> String {
        self.proof_tracer_error.borrow().clone()
    }

    pub fn enable_api_trace(&mut self, path: &str) -> Result<(), FfiError> {
        if self.api_trace_setup.is_some() && !self.api_trace_setup_pristine {
            return Err(FfiError(
                "API tracing must be enabled before modifying or solving a loaded model".into(),
            ));
        }
        let result = match &self.api_trace_setup {
            Some(setup) => self.inner.enable_api_trace_with_setup(path, setup.clone()),
            None => self.inner.enable_api_trace(path),
        };
        result.map_err(|error| FfiError(error.to_string()))
    }

    pub fn finish_api_trace(&mut self) -> Result<(), FfiError> {
        self.inner
            .finish_api_trace()
            .map_err(|error| FfiError(error.to_string()))
    }

    fn mark_loaded_setup_used(&mut self) {
        if self.api_trace_setup.is_some() {
            self.api_trace_setup_pristine = false;
        }
    }

    pub fn add_variable(&mut self, obj_coeff: i64) -> Result<u32, FfiError> {
        self.mark_loaded_setup_used();
        Ok(self.inner.add_variable(obj_coeff)?.0)
    }

    pub fn add_constraint(
        &mut self,
        vars: &[u32],
        coeffs: &[i64],
        rhs: i64,
        is_equality: bool,
    ) -> Result<u32, FfiError> {
        self.mark_loaded_setup_used();
        let terms: Vec<(VarId, i64)> = vars
            .iter()
            .zip(coeffs)
            .map(|(&v, &c)| (VarId(v), c))
            .collect();
        Ok(self.inner.add_constraint(&terms, rhs, is_equality)?.0)
    }

    pub fn decompose_slack(&mut self, constraint: u32, n: u32) -> Result<u32, FfiError> {
        self.mark_loaded_setup_used();
        let (order_vars, _) = self
            .inner
            .decompose_slack(ConstraintId(constraint), n)
            .map_err(FfiError::from)?;
        order_vars
            .first()
            .map(|v| v.0)
            .ok_or_else(|| FfiError("decompose_slack produced no order variables".into()))
    }

    pub fn modify_constraint(
        &mut self,
        constraint: u32,
        vars: &[u32],
        coeffs: &[i64],
        rhs: i64,
        is_equality: bool,
    ) -> Result<(), FfiError> {
        self.mark_loaded_setup_used();
        let terms: Vec<(VarId, i64)> = vars
            .iter()
            .zip(coeffs)
            .map(|(&v, &c)| (VarId(v), c))
            .collect();
        self.inner
            .modify_constraint(ConstraintId(constraint), &terms, rhs, is_equality)?;
        Ok(())
    }

    pub fn declare_table_group(
        &mut self,
        rows: &[u32],
        position_sizes: &[u32],
    ) -> Result<(), FfiError> {
        self.mark_loaded_setup_used();
        let total: u64 = position_sizes.iter().map(|&n| u64::from(n)).sum();
        if total != rows.len() as u64 {
            return Err(FfiError(format!(
                "declare_table_group: position sizes sum to {total}, but {} rows were given",
                rows.len()
            )));
        }
        let mut rest = rows;
        let positions: Vec<Vec<ConstraintId>> = position_sizes
            .iter()
            .map(|&n| {
                let (position, tail) = rest.split_at(n as usize);
                rest = tail;
                position.iter().map(|&c| ConstraintId(c)).collect()
            })
            .collect();
        self.inner.declare_table_group(&positions)?;
        Ok(())
    }

    pub fn solve(&mut self) -> SolveResult {
        use crate::solver::SolveResult as SR;

        self.mark_loaded_setup_used();
        if !self.trace_path.is_empty() {
            crate::trace::set_trace_output(std::path::PathBuf::from(&self.trace_path));
        }

        let r = self.inner.solve();

        if !self.trace_path.is_empty() {
            crate::trace::finish_trace();
        }

        let lb = self.inner.lower_bound();
        let stop_reason = match r {
            SR::VACConsistent => SolveStatus::VACConsistent,
            SR::BudgetExhausted => SolveStatus::BudgetExhausted,
            SR::Infeasible => SolveStatus::Infeasible,
            SR::InvalidModel => SolveStatus::InvalidModel,
        };
        SolveResult {
            lower_bound_num: *lb.numer(),
            lower_bound_den: *lb.denom(),
            stop_reason,
            ticks_used: self.inner.ticks_elapsed(),
        }
    }

    pub fn reduced_cost(&self, var: u32, value: bool) -> RationalFfi {
        let r = self.inner.reduced_cost(VarId(var), value);
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn dual_multiplier(&self, constraint: u32) -> RationalFfi {
        let r = self.inner.dual_multiplier(ConstraintId(constraint));
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn decomposition_num_chain_constraints(&self, constraint: u32) -> usize {
        self.inner
            .decomposition_num_chain_constraints(ConstraintId(constraint))
    }

    pub fn decomposition_chain_multiplier(
        &self,
        constraint: u32,
        chain_index: usize,
    ) -> RationalFfi {
        let r = self
            .inner
            .decomposition_chain_multiplier(ConstraintId(constraint), chain_index)
            .unwrap_or_else(|| crate::rational::Rational::from(0));
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn lower_bound(&self) -> RationalFfi {
        let r = self.inner.lower_bound();
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn bound_is_exact(&self) -> bool {
        self.inner.bound_is_exact()
    }

    pub fn num_variables(&self) -> usize {
        self.inner.num_variables()
    }

    pub fn num_constraints(&self) -> usize {
        self.inner.num_constraints()
    }

    pub fn constraint_id(&self, index: usize) -> u32 {
        self.inner.constraint_id(index).0
    }

    pub fn objective_coefficient(&self, var: u32) -> i64 {
        self.inner.objective_coefficient(VarId(var))
    }

    pub fn constraint_rhs(&self, constraint: u32) -> i64 {
        self.inner.constraint_metadata(ConstraintId(constraint)).0
    }

    pub fn constraint_is_equality(&self, constraint: u32) -> bool {
        self.inner.constraint_metadata(ConstraintId(constraint)).1
    }

    pub fn constraint_num_terms(&self, constraint: u32) -> usize {
        self.inner.constraint_num_terms(ConstraintId(constraint))
    }

    pub fn constraint_term(&self, constraint: u32, index: usize) -> LinearTermFfi {
        let (var, coefficient) = self.inner.constraint_term(ConstraintId(constraint), index);
        LinearTermFfi {
            var: var.0,
            coefficient,
        }
    }

    pub fn ticks_elapsed(&self) -> u64 {
        self.inner.ticks_elapsed()
    }

    pub fn set_upper_bound(&mut self, num: i64, den: i64) -> Result<(), FfiError> {
        self.mark_loaded_setup_used();
        if den <= 0 {
            return Err(FfiError("upper-bound denominator must be positive".into()));
        }
        self.inner
            .try_set_upper_bound(crate::rational::Rational::new(num, den))
            .map_err(FfiError::from)
    }

    pub fn set_upper_bound_with_incumbent(
        &mut self,
        num: i64,
        den: i64,
        incumbent: &[u32],
    ) -> Result<(), FfiError> {
        self.mark_loaded_setup_used();
        if den <= 0 {
            return Err(FfiError("upper-bound denominator must be positive".into()));
        }
        let incumbent: Vec<VarId> = incumbent.iter().copied().map(VarId).collect();
        self.inner
            .try_set_upper_bound_with_incumbent(
                crate::rational::Rational::new(num, den),
                &incumbent,
            )
            .map_err(FfiError::from)
    }

    pub fn num_fixed_literals(&self) -> usize {
        self.inner.fixed_literals().len()
    }

    pub fn fixed_literal(&self, index: usize) -> Fixing {
        self.inner.fixed_literals().get(index).map_or(
            Fixing {
                var: 0,
                value: false,
            },
            |&(var, value)| Fixing { var: var.0, value },
        )
    }

    pub fn num_bc_forced_literals(&self) -> usize {
        self.inner.bc_forced_literals().len()
    }

    pub fn bc_forced_literal(&self, index: usize) -> Fixing {
        self.inner.bc_forced_literals().get(index).map_or(
            Fixing {
                var: 0,
                value: false,
            },
            |&(var, value, _)| Fixing { var: var.0, value },
        )
    }

    pub fn bc_forced_prefix_len(&self, index: usize) -> usize {
        self.inner
            .bc_forced_literals()
            .get(index)
            .map_or(0, |&(_, _, prefix)| prefix)
    }

    pub fn crisp_value(&self, var: u32) -> u8 {
        match self
            .inner
            .crisp_closure()
            .get(var as usize)
            .copied()
            .flatten()
        {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        }
    }

    pub fn fold_unit_multiplier(&self, var: u32) -> RationalFfi {
        let value = self
            .inner
            .fold_unit_multiplier(VarId(var))
            .unwrap_or_else(|| crate::rational::Rational::from(0));
        RationalFfi {
            num: *value.numer(),
            den: *value.denom(),
        }
    }

    pub fn num_events(&self) -> usize {
        self.inner.fixing_events().len()
    }

    pub fn event(&self, index: usize) -> FixingEvent {
        self.inner.fixing_events().get(index).map_or(
            FixingEvent {
                var: 0,
                value: false,
                kind: FixingKind::BoundConsistency,
                group: u32::MAX,
                unit_row: u32::MAX,
            },
            |event| FixingEvent {
                var: event.var.0,
                value: event.value,
                kind: match event.kind {
                    crate::solver::FixingKind::BoundConsistency => FixingKind::BoundConsistency,
                    crate::solver::FixingKind::ReducedCost => FixingKind::ReducedCost,
                },
                group: event.group.unwrap_or(u32::MAX),
                unit_row: event.unit_row.0,
            },
        )
    }

    pub fn set_collect_certificate(&mut self, enabled: bool) {
        self.mark_loaded_setup_used();
        self.inner.set_collect_certificate(enabled);
    }

    pub fn certificate_num_groups(&self) -> usize {
        self.inner.certificate_groups().len()
    }

    pub fn certificate_group_num_multipliers(&self, group: usize) -> usize {
        self.inner
            .certificate_groups()
            .get(group)
            .map_or(0, |g| g.num_multipliers())
    }

    pub fn certificate_group_multiplier(&self, group: usize, constraint: usize) -> RationalFfi {
        let r = self
            .inner
            .certificate_group_multiplier(group, ConstraintId(constraint as u32))
            .unwrap_or_else(|| crate::rational::Rational::from(0));
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn certificate_group_decomposition_chain_multiplier(
        &self,
        group: usize,
        constraint: u32,
        chain_index: usize,
    ) -> RationalFfi {
        let r = self
            .inner
            .certificate_group_decomposition_chain_multiplier(
                group,
                ConstraintId(constraint),
                chain_index,
            )
            .unwrap_or_else(|| crate::rational::Rational::from(0));
        RationalFfi {
            num: *r.numer(),
            den: *r.denom(),
        }
    }

    pub fn certificate_group_num_fixings(&self, group: usize) -> usize {
        self.inner
            .certificate_groups()
            .get(group)
            .map_or(0, |g| g.fixings().len())
    }

    pub fn certificate_group_fixing(&self, group: usize, index: usize) -> Fixing {
        self.inner
            .certificate_groups()
            .get(group)
            .and_then(|g| g.fixings().get(index))
            .map_or(
                Fixing {
                    var: 0,
                    value: false,
                },
                |&(var, value)| Fixing { var: var.0, value },
            )
    }

    pub fn certificate_group_prefix_len(&self, group: usize) -> usize {
        self.inner
            .certificate_groups()
            .get(group)
            .map_or(0, |g| g.prefix_len())
    }

    pub fn certificate_group_crisp_value(&self, group: usize, var: u32) -> u8 {
        match self.inner.certificate_group_crisp_value(group, VarId(var)) {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        }
    }

    pub fn certificate_group_unit_multiplier(&self, group: usize, var: u32) -> RationalFfi {
        let value = self
            .inner
            .certificate_group_unit_multiplier(group, VarId(var))
            .unwrap_or_else(|| crate::rational::Rational::from(0));
        RationalFfi {
            num: *value.numer(),
            den: *value.denom(),
        }
    }
}

// ── Free functions ─────────────────────────────────────────────────────────────

/// Construct a new solver with the given configuration.
pub fn new_solver(config: &Config) -> Box<Solver> {
    let mut inner = crate::solver::Solver::with_budget(config.tick_budget);
    inner.set_collect_certificate(true);
    Box::new(Solver {
        inner,
        trace_path: config.trace_path.clone(),
        api_trace_setup: None,
        api_trace_setup_pristine: true,
        proof_tracer_error: Default::default(),
    })
}

/// Parse a model through the same Rust parser as the main command-line driver.
pub fn load_solver(config: &Config, path: &str, clamp: bool) -> Result<Box<Solver>, FfiError> {
    let content =
        crate::lp_parser::read_lp_file(path).map_err(|error| FfiError(error.to_string()))?;
    let format = crate::lp_parser::detect_input_format(std::path::Path::new(path));
    let (model, _) = crate::lp_parser::parse_cli_input(&content, format, clamp)
        .map_err(|error| FfiError(error.to_string()))?;
    let mut inner = crate::solver::Solver::from_model_with_budget(model, config.tick_budget);
    inner.set_collect_certificate(true);
    Ok(Box::new(Solver {
        inner,
        trace_path: config.trace_path.clone(),
        api_trace_setup: Some(crate::api_trace::TraceSetup::Load {
            budget: config.tick_budget,
            path: std::fs::canonicalize(path)
                .unwrap_or_else(|_| std::path::PathBuf::from(path))
                .to_string_lossy()
                .into_owned(),
            clamp,
        }),
        api_trace_setup_pristine: true,
        proof_tracer_error: Default::default(),
    }))
}

/// Set the absolute exponent ceiling E for the dyadic finest-step rule.
/// Thin FFI wrapper over [`crate::ept::set_refine_max_exp`].
pub fn set_refine_max_exp(max_exp: u32) {
    crate::ept::set_refine_max_exp(max_exp);
}

/// Current absolute exponent ceiling E for the dyadic finest-step rule.
/// Thin FFI wrapper over [`crate::ept::refine_max_exp`].
pub fn refine_max_exp() -> u32 {
    crate::ept::refine_max_exp()
}
