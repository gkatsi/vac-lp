//! Conflict analysis and direction computation (§2.4).
//!
//! Extracts an improving direction from a conflicting constraint via
//! CDCL-style backward trail traversal and reason resolution.

#[allow(unused_imports)]
use crate::charge_span;
use crate::model::{ConstraintId, VarId};
use crate::propagation::ConflictKind;
use crate::reduced_costs::ReducedCosts;
use crate::scalar::{ActiveScalar, Scalar};
use crate::sparse::ConstraintMatrix;
use crate::ticks::{
    TickCounter,
    costs::{RESOLUTION_ALPHA, RESOLUTION_BETA},
};
use crate::trail::{Reason, Trail};

const NO_INTRODUCER: u32 = u32::MAX;

/// Dense direction representation (§4.6).
///
/// Stores `Σ_j c_j × x_j + Σ_i d_i × s_i = R`. Uses dirty lists so the
/// dense arrays can be reset in O(dirty) rather than O(all) time.
pub struct Direction {
    /// Dense coefficient array indexed by VarId.
    coeff: Vec<ActiveScalar>,
    /// Dense slack coefficient array indexed by ConstraintId.
    slack_coeff: Vec<ActiveScalar>,
    /// Dense equality resolution weight indexed by ConstraintId.
    eq_weight: Vec<ActiveScalar>,
    /// Right-hand side.
    pub rhs: ActiveScalar,
    /// Variables with non-zero (or recently non-zero) coeff.
    dirty_vars: Vec<VarId>,
    /// Constraints with non-zero (or recently non-zero) slack_coeff.
    dirty_slacks: Vec<ConstraintId>,
    /// Equality constraints with non-zero (or recently non-zero) eq_weight.
    dirty_eq_weights: Vec<ConstraintId>,
    /// Constraint that first introduced each currently-active variable into the
    /// direction during this conflict analysis.
    introduced_by: Vec<u32>,
}

impl Direction {
    /// Allocate a fresh direction buffer sized for `num_vars` variables and
    /// `num_constraints` constraints. Allocated once and reused via `reset`.
    pub fn new(num_vars: usize, num_constraints: usize) -> Self {
        let zero = ActiveScalar::zero();
        Self {
            coeff: vec![zero; num_vars],
            slack_coeff: vec![zero; num_constraints],
            eq_weight: vec![zero; num_constraints],
            rhs: zero,
            dirty_vars: Vec::new(),
            dirty_slacks: Vec::new(),
            dirty_eq_weights: Vec::new(),
            introduced_by: vec![NO_INTRODUCER; num_vars],
        }
    }

    /// Coefficient `c_j` of variable `j`.
    #[inline]
    pub fn coeff(&self, j: VarId) -> ActiveScalar {
        self.coeff[j.0 as usize]
    }

    /// Slack coefficient `d_i` for inequality constraint `i`.
    #[inline]
    pub fn slack_coeff(&self, i: ConstraintId) -> ActiveScalar {
        self.slack_coeff[i.0 as usize]
    }

    /// Equality resolution weight for constraint `i`.
    #[inline]
    pub fn eq_weight(&self, i: ConstraintId) -> ActiveScalar {
        self.eq_weight[i.0 as usize]
    }

    /// Variables with possibly non-zero coefficients (may contain duplicates
    /// or zero-valued entries; callers should filter).
    pub fn dirty_vars(&self) -> &[VarId] {
        &self.dirty_vars
    }

    /// Constraints with possibly non-zero slack coefficients.
    pub fn dirty_slacks(&self) -> &[ConstraintId] {
        &self.dirty_slacks
    }

    /// Equality constraints with possibly non-zero resolution weights.
    pub fn dirty_eq_weights(&self) -> &[ConstraintId] {
        &self.dirty_eq_weights
    }

    #[inline]
    pub fn introduced_by(&self, j: VarId) -> Option<ConstraintId> {
        let source = self.introduced_by[j.0 as usize];
        (source != NO_INTRODUCER).then_some(ConstraintId(source))
    }

    /// Reset the direction to zero, ready for the next conflict analysis.
    /// O(dirty) cost — does not clear the full dense arrays.
    pub fn reset(&mut self) {
        let zero = ActiveScalar::zero();
        for &j in &self.dirty_vars {
            self.coeff[j.0 as usize] = zero;
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
        }
        for &i in &self.dirty_slacks {
            self.slack_coeff[i.0 as usize] = zero;
        }
        for &i in &self.dirty_eq_weights {
            self.eq_weight[i.0 as usize] = zero;
        }
        self.dirty_vars.clear();
        self.dirty_slacks.clear();
        self.dirty_eq_weights.clear();
        self.rhs = zero;
    }

    /// Copy only the active entries from `other`, reusing the dense buffers.
    pub fn copy_from_active(&mut self, other: &Direction) {
        if std::ptr::eq(self, other) {
            return;
        }
        debug_assert_eq!(self.coeff.len(), other.coeff.len());
        debug_assert_eq!(self.slack_coeff.len(), other.slack_coeff.len());
        debug_assert_eq!(self.eq_weight.len(), other.eq_weight.len());

        self.reset();
        self.rhs = other.rhs;
        let zero = ActiveScalar::zero();

        for &j in &other.dirty_vars {
            let value = other.coeff[j.0 as usize];
            if value == zero || self.coeff[j.0 as usize] != zero {
                continue;
            }
            self.coeff[j.0 as usize] = value;
            self.introduced_by[j.0 as usize] = other.introduced_by[j.0 as usize];
            self.dirty_vars.push(j);
        }
        for &i in &other.dirty_slacks {
            let value = other.slack_coeff[i.0 as usize];
            if value == zero || self.slack_coeff[i.0 as usize] != zero {
                continue;
            }
            self.slack_coeff[i.0 as usize] = value;
            self.dirty_slacks.push(i);
        }
        for &i in &other.dirty_eq_weights {
            let value = other.eq_weight[i.0 as usize];
            if value == zero || self.eq_weight[i.0 as usize] != zero {
                continue;
            }
            self.eq_weight[i.0 as usize] = value;
            self.dirty_eq_weights.push(i);
        }
    }

    #[cfg(all(test, not(feature = "dyadic")))]
    pub(crate) fn set_slack_coeff_for_test(&mut self, i: ConstraintId, value: ActiveScalar) {
        if self.slack_coeff[i.0 as usize] == ActiveScalar::zero() && value != ActiveScalar::zero() {
            self.dirty_slacks.push(i);
        }
        self.slack_coeff[i.0 as usize] = value;
    }

    pub fn add_slack_coeff(
        &mut self,
        i: ConstraintId,
        delta: ActiveScalar,
    ) -> Result<(), crate::rational::Overflow> {
        let old = self.slack_coeff[i.0 as usize];
        let new_val = old
            .checked_add_narrow(delta)
            .ok_or(crate::rational::Overflow)?;
        if old == ActiveScalar::zero() && new_val != ActiveScalar::zero() {
            self.dirty_slacks.push(i);
        }
        self.slack_coeff[i.0 as usize] = new_val;
        Ok(())
    }

    pub fn add_eq_weight(
        &mut self,
        i: ConstraintId,
        delta: ActiveScalar,
    ) -> Result<(), crate::rational::Overflow> {
        let old = self.eq_weight[i.0 as usize];
        let new_val = old
            .checked_add_narrow(delta)
            .ok_or(crate::rational::Overflow)?;
        if old == ActiveScalar::zero() && new_val != ActiveScalar::zero() {
            self.dirty_eq_weights.push(i);
        }
        self.eq_weight[i.0 as usize] = new_val;
        Ok(())
    }

    pub fn set_coeff(&mut self, j: VarId, value: ActiveScalar) {
        if self.coeff[j.0 as usize] == ActiveScalar::zero() && value != ActiveScalar::zero() {
            self.dirty_vars.push(j);
        }
        self.coeff[j.0 as usize] = value;
        if value == ActiveScalar::zero() {
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
        }
    }

    pub fn set_coeff_with_source(
        &mut self,
        j: VarId,
        value: ActiveScalar,
        source: Option<ConstraintId>,
    ) {
        let old = self.coeff[j.0 as usize];
        if old == ActiveScalar::zero() && value != ActiveScalar::zero() {
            self.dirty_vars.push(j);
            self.introduced_by[j.0 as usize] = source.map_or(NO_INTRODUCER, |c| c.0);
        } else if value == ActiveScalar::zero() {
            self.introduced_by[j.0 as usize] = NO_INTRODUCER;
        }
        self.coeff[j.0 as usize] = value;
    }
}

/// Result of conflict analysis.
pub enum ConflictAnalysisResult {
    /// Direction was successfully computed; `dir.rhs > 0`.
    Ok,
    /// Analysis was aborted: arithmetic overflow or `R ≤ 0`.
    Abort,
}

/// Mark trail-fixed variables that are in the "clausal reason" for a conflict
/// or propagation on constraint `c_id`.
///
/// For undershoot/LP-dual (overshoot=false): marks variable j when
/// `max(a_j, 0) − a_j·val_j > 0` — the assignment decreases the LHS.
///
/// For overshoot (overshoot=true, equality only): marks variable j when
/// `a_j·val_j − min(a_j, 0) > 0` — the assignment increases the LHS beyond
/// the minimum.
///
/// `exclude` is skipped (the propagated variable in propagation reasons).
fn mark_reason(
    c_id: ConstraintId,
    overshoot: bool,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    marked: &mut [u32],
    mark_stamp: u32,
    propagation: Option<(VarId, u32)>,
) {
    for (j, a_j) in matrix.row(c_id) {
        if propagation.is_some_and(|(propagated, _)| j == propagated)
            || !trail.is_fixed(j)
            || propagation.is_some_and(|(_, end)| {
                trail
                    .position(j)
                    .is_some_and(|position| position >= end as usize)
            })
        {
            continue;
        }
        let val = if trail.value(j) == Some(true) {
            1i64
        } else {
            0i64
        };
        let damage = if overshoot {
            a_j * val - a_j.min(0)
        } else {
            a_j.max(0) - a_j * val
        };
        if damage > 0 {
            marked[j.0 as usize] = mark_stamp;
        }
    }
}

fn fill_domain_bound_rows(
    matrix: &ConstraintMatrix,
    lower: &mut [Option<ConstraintId>],
    upper: &mut [Option<ConstraintId>],
    row_buf: &mut Vec<(VarId, i64)>,
) {
    lower.fill(None);
    upper.fill(None);
    for c_idx in 0..matrix.num_constraints() {
        let c_id = ConstraintId(c_idx as u32);
        if matrix.is_equality(c_id) {
            continue;
        }
        row_buf.clear();
        row_buf.extend(matrix.row(c_id));
        if row_buf.len() != 1 {
            continue;
        }
        let (j, a_j) = row_buf[0];
        match (a_j, matrix.rhs(c_id)) {
            (1, 0) => lower[j.0 as usize] = Some(c_id),
            (-1, -1) => upper[j.0 as usize] = Some(c_id),
            _ => {}
        }
    }
}

fn damages_current_direction(trail: &Trail, j: VarId, c_j: ActiveScalar) -> bool {
    let zero = ActiveScalar::zero();
    match trail.value(j) {
        Some(false) => c_j > zero,
        Some(true) => c_j < zero,
        None => false,
    }
}

fn row_term_exactly_cancels(
    coefficient: ActiveScalar,
    lambda: ActiveScalar,
    row_coefficient: i64,
) -> bool {
    lambda
        .checked_mul_narrow(ActiveScalar::from(row_coefficient))
        .and_then(|term| coefficient.checked_add_narrow(term))
        .is_some_and(|coefficient| coefficient == ActiveScalar::zero())
}

fn effective_rhs_fixed(dir: &Direction, fixed_set: &[Option<bool>]) -> Option<ActiveScalar> {
    let mut rhs = dir.rhs;
    for &j in dir.dirty_vars() {
        let c_j = dir.coeff(j);
        if c_j == ActiveScalar::zero() {
            continue;
        }
        let Some(v) = fixed_set.get(j.0 as usize).copied().flatten() else {
            continue;
        };
        rhs = rhs.checked_add_narrow(-c_j * ActiveScalar::from(v as i64))?;
    }
    Some(rhs)
}

/// Approximate the exact candidate gain `effective_rhs * step` with a native
/// floating-point breakpoint sweep. This is used only to choose which candidate
/// conflict direction receives the exact step-size computation in the caller;
/// it never changes or certifies dual state.
fn candidate_proxy_score(
    dir: &Direction,
    rc: &ReducedCosts,
    rc_fixed_set: &[Option<bool>],
    breakpoints: &mut Vec<(f64, f64)>,
) -> Option<f64> {
    let rhs = effective_rhs_fixed(dir, rc_fixed_set)?.to_f64();

    let mut hard_cap: Option<f64> = None;
    for &i in dir.dirty_slacks() {
        let d_i = dir.slack_coeff(i).to_f64();
        if d_i > 0.0 {
            let cap = rc.rc_slack(i).to_f64() / d_i;
            hard_cap = Some(hard_cap.map_or(cap, |previous| previous.min(cap)));
        }
    }
    if hard_cap == Some(0.0) {
        return None;
    }

    breakpoints.clear();
    let mut slope = rhs;
    for &j in dir.dirty_vars() {
        let c_j = dir.coeff(j).to_f64();
        if c_j == 0.0 || rc_fixed_set.get(j.0 as usize).copied().flatten().is_some() {
            continue;
        }
        if c_j > 0.0 {
            breakpoints.push((rc.rc1(j).to_f64() / c_j, -c_j));
        } else {
            let abs_c = -c_j;
            slope += abs_c;
            breakpoints.push((rc.rc0(j).to_f64() / abs_c, -abs_c));
        }
    }
    breakpoints.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));

    for &(step, slope_delta) in breakpoints.iter() {
        if let Some(cap) = hard_cap
            && cap < step
        {
            return (cap > 0.0).then_some(rhs * cap);
        }
        slope += slope_delta;
        if slope <= 0.0 {
            return (step > 0.0).then_some(rhs * step);
        }
    }

    match hard_cap {
        Some(cap) if cap > 0.0 => Some(rhs * cap),
        _ => Some(f64::INFINITY),
    }
}

pub(crate) struct ConflictBuffers {
    best_dir: Direction,
    fallback_dir: Direction,
    fallback_available: bool,
    candidate_breakpoints: Vec<(f64, f64)>,
    lower_bounds: Vec<Option<ConstraintId>>,
    upper_bounds: Vec<Option<ConstraintId>>,
    marked: Vec<u32>,
    mark_generation: u32,
    weakened_stamp: Vec<u32>,
    weakened_generation: u32,
    e_row: Vec<(VarId, i64)>,
    row_scratch: Vec<(VarId, i64)>,
    weakened_bounds: Vec<(ConstraintId, ActiveScalar)>,
    diagnostics: ConflictDiagnostics,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConflictDiagnostics {
    pub(crate) resolutions: u64,
    pub(crate) cutoff_literals: u64,
    pub(crate) cutoff_cancellations: u64,
    pub(crate) cutoff_bound_rows: u64,
    pub(crate) selected_directions: u64,
    pub(crate) selected_direction_vars: u64,
    pub(crate) selected_direction_rows: u64,
}

impl ConflictBuffers {
    pub(crate) fn new(num_vars: usize, num_constraints: usize) -> Self {
        Self {
            best_dir: Direction::new(num_vars, num_constraints),
            fallback_dir: Direction::new(num_vars, num_constraints),
            fallback_available: false,
            candidate_breakpoints: Vec::new(),
            lower_bounds: Vec::new(),
            upper_bounds: Vec::new(),
            marked: vec![0; num_vars],
            mark_generation: 0,
            weakened_stamp: vec![0; num_vars],
            weakened_generation: 0,
            e_row: Vec::new(),
            row_scratch: Vec::new(),
            weakened_bounds: Vec::new(),
            diagnostics: ConflictDiagnostics::default(),
        }
    }

    pub(crate) fn diagnostics(&self) -> ConflictDiagnostics {
        self.diagnostics
    }

    fn consider_candidate(
        &mut self,
        dir: &Direction,
        rc: &ReducedCosts,
        rc_fixed_set: &[Option<bool>],
        best_score: &mut Option<f64>,
        fallback_score: &mut Option<f64>,
    ) {
        let Some(score) =
            candidate_proxy_score(dir, rc, rc_fixed_set, &mut self.candidate_breakpoints)
        else {
            return;
        };
        if best_score.as_ref().is_none_or(|best| score > *best) {
            if best_score.is_some() {
                self.fallback_dir.copy_from_active(&self.best_dir);
                *fallback_score = *best_score;
            }
            *best_score = Some(score);
            self.best_dir.copy_from_active(dir);
        } else if fallback_score
            .as_ref()
            .is_none_or(|fallback| score > *fallback)
        {
            *fallback_score = Some(score);
            self.fallback_dir.copy_from_active(dir);
        }
    }

    /// Replace the proxy winner with the runner-up after exact validation has
    /// discarded the winner. Conflict analysis currently produces at most two
    /// candidates, so one reusable fallback direction is sufficient.
    pub(crate) fn select_fallback(&mut self, dir: &mut Direction) -> bool {
        if !std::mem::take(&mut self.fallback_available) {
            return false;
        }
        std::mem::swap(dir, &mut self.fallback_dir);
        true
    }

    fn prepare_for_conflict(&mut self, matrix: &ConstraintMatrix, nv: usize) {
        if self.lower_bounds.len() != nv {
            self.lower_bounds.resize(nv, None);
            self.upper_bounds.resize(nv, None);
            fill_domain_bound_rows(
                matrix,
                &mut self.lower_bounds,
                &mut self.upper_bounds,
                &mut self.row_scratch,
            );
        }
        if self.marked.len() != nv {
            self.marked.resize(nv, 0);
            self.mark_generation = 0;
        }
        if self.weakened_stamp.len() != nv {
            self.weakened_stamp.resize(nv, 0);
            self.weakened_generation = 0;
        }
    }

    fn next_mark_stamp(&mut self) -> u32 {
        if self.mark_generation == u32::MAX {
            self.marked.fill(0);
            self.mark_generation = 1;
        } else {
            self.mark_generation += 1;
        }
        self.mark_generation
    }

    fn next_weakened_stamp(&mut self) -> u32 {
        if self.weakened_generation == u32::MAX {
            self.weakened_stamp.fill(0);
            self.weakened_generation = 1;
        } else {
            self.weakened_generation += 1;
        }
        self.weakened_generation
    }
}

pub(crate) struct ConflictContext<'a> {
    pub(crate) matrix: &'a ConstraintMatrix,
    pub(crate) trail: &'a Trail,
    pub(crate) rc: &'a ReducedCosts,
    pub(crate) theta: ActiveScalar,
    /// Trail position of the wall: the contiguous prefix `[0, wall)` holds the
    /// rc/foic-fixed `Virtual` literals. Conflict analysis never traverses below
    /// this point (§2.4); below-wall fixed variables pulled into the direction by
    /// resolution stay as constants, folded into the effective RHS exactly as
    /// before.
    pub(crate) wall: usize,
    pub(crate) rc_fixed_set: &'a [Option<bool>],
    pub(crate) ticks: &'a mut TickCounter,
    pub(crate) var_names: &'a [String],
}

/// Analyse the conflict at `conflict_c` and fill `dir` with the resulting
/// direction. Internally resets `dir` before use.
///
/// `kind` determines σ: `Overshoot` → σ = −1, otherwise σ = +1.
#[allow(clippy::too_many_arguments)]
pub fn analyze_conflict(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    matrix: &ConstraintMatrix,
    trail: &Trail,
    rc: &ReducedCosts,
    theta: ActiveScalar,
    dir: &mut Direction,
    ticks: &mut TickCounter,
    var_names: &[String],
) -> ConflictAnalysisResult {
    let mut ctx = ConflictContext {
        matrix,
        trail,
        rc,
        theta,
        wall: 0,
        rc_fixed_set: &[],
        ticks,
        var_names,
    };
    let mut buffers = ConflictBuffers::new(dir.coeff.len(), dir.slack_coeff.len());
    analyze_conflict_with_buffers(conflict_c, kind, &mut ctx, dir, &mut buffers)
}

pub(crate) fn analyze_conflict_with_buffers(
    conflict_c: ConstraintId,
    kind: ConflictKind,
    ctx: &mut ConflictContext<'_>,
    dir: &mut Direction,
    buffers: &mut ConflictBuffers,
) -> ConflictAnalysisResult {
    let ConflictContext {
        matrix,
        trail,
        rc,
        theta,
        wall,
        rc_fixed_set,
        ticks,
        var_names,
    } = ctx;
    dir.reset();

    let vname = |j: VarId| -> String {
        var_names
            .get(j.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("x{}", j.0))
    };
    let format_direction = |dir: &Direction| -> String {
        let mut parts: Vec<String> = dir
            .dirty_vars()
            .iter()
            .filter(|&&j| dir.coeff(j) != ActiveScalar::zero())
            .map(|&j| format!("{}={}", vname(j), dir.coeff(j)))
            .collect();
        parts.extend(
            dir.dirty_slacks()
                .iter()
                .filter(|&&i| dir.slack_coeff(i) != ActiveScalar::zero())
                .map(|&i| format!("slack(C{})={}", i.0, dir.slack_coeff(i))),
        );
        parts.join(" ")
    };

    let zero = ActiveScalar::zero();
    let sigma: ActiveScalar = if kind.overshoot() {
        ActiveScalar::from(-1i64)
    } else {
        ActiveScalar::from(1i64)
    };

    // ── Initialise direction from conflicting constraint ───────────────────

    dir.rhs = sigma * ActiveScalar::from(matrix.rhs(conflict_c));

    for (j, a_j) in matrix.row(conflict_c) {
        let c_j = sigma * ActiveScalar::from(a_j);
        if c_j == zero {
            continue;
        }
        dir.set_coeff_with_source(j, c_j, Some(conflict_c));
    }

    if matrix.is_equality(conflict_c) {
        dir.eq_weight[conflict_c.0 as usize] = sigma;
        dir.dirty_eq_weights.push(conflict_c);
    } else {
        dir.slack_coeff[conflict_c.0 as usize] = -sigma;
        dir.dirty_slacks.push(conflict_c);
    }

    if crate::debug::debug_output_enabled() {
        let lhs = matrix
            .row(conflict_c)
            .map(|(k, a)| {
                let val = match trail.value(k) {
                    Some(true) => "1",
                    Some(false) => "0",
                    None => "U",
                };
                if a == 1 {
                    format!("{}[{}]", vname(k), val)
                } else if a == -1 {
                    format!("-{}[{}]", vname(k), val)
                } else {
                    format!("{}{}[{}]", a, vname(k), val)
                }
            })
            .collect::<Vec<_>>()
            .join("+")
            .replace("+-", "-");
        let rel = if matrix.is_equality(conflict_c) {
            "="
        } else {
            "≥"
        };
        crate::debug_eprintln!(
            "[CA] init: conflict C{} ({}{}{}) {} rhs={}",
            conflict_c.0,
            lhs,
            rel,
            matrix.rhs(conflict_c),
            match kind {
                ConflictKind::Undershoot => "undershoot",
                ConflictKind::Overshoot => "overshoot",
                ConflictKind::LpDual => "LP-dual",
            },
            dir.rhs,
        );

        // Print reduced costs of variables in the conflict constraint.
        if kind == ConflictKind::LpDual {
            // Collect unfixed variables with their knapsack ratio c_j/a_j, sorted.
            let mut vars: Vec<(VarId, i64, ActiveScalar)> = matrix
                .row(conflict_c)
                .filter(|&(k, _)| !trail.is_fixed(k))
                .map(|(k, a)| (k, a, rc.knapsack_cost(k)))
                .collect();
            vars.sort_by(|a, b| {
                let ra = if a.1 != 0 {
                    a.2 / ActiveScalar::from(a.1)
                } else {
                    ActiveScalar::from(i64::MAX)
                };
                let rb = if b.1 != 0 {
                    b.2 / ActiveScalar::from(b.1)
                } else {
                    ActiveScalar::from(i64::MAX)
                };
                ra.cmp(&rb)
            });
            // Greedy scan to find the split variable (same logic as knapsack solver).
            let mut residual = ActiveScalar::from(matrix.rhs(conflict_c));
            for &(k, a_k, _) in &vars {
                if trail.is_fixed(k) && trail.value(k) == Some(true) {
                    residual -= ActiveScalar::from(a_k);
                }
            }
            let mut remaining = residual;
            let mut split_id: Option<VarId> = None;
            for &(k, a_k, _) in &vars {
                let contribution = ActiveScalar::from(a_k);
                if remaining > zero {
                    if a_k > 0 {
                        if contribution >= remaining {
                            split_id = Some(k);
                            break;
                        }
                        remaining -= contribution;
                    }
                } else if remaining < zero {
                    if a_k < 0 {
                        if contribution <= remaining {
                            split_id = Some(k);
                            break;
                        }
                        remaining -= contribution;
                    }
                } else if a_k > 0 {
                    split_id = Some(k);
                    break;
                }
            }
            let parts: Vec<String> = vars
                .iter()
                .map(|&(k, a, c)| {
                    let ratio = if a != 0 {
                        format!("{}", c / ActiveScalar::from(a))
                    } else {
                        "∞".to_string()
                    };
                    let marker = if split_id == Some(k) { ">>" } else { "  " };
                    format!(
                        "{}{}(a={} rc0={} rc1={} ratio={})",
                        marker,
                        vname(k),
                        a,
                        rc.rc0(k),
                        rc.rc1(k),
                        ratio,
                    )
                })
                .collect();
            crate::debug_eprintln!(
                "[CA] LP-dual vars (sorted by ratio): rc_slack={}",
                rc.rc_slack(conflict_c),
            );
            for p in &parts {
                crate::debug_eprintln!("[CA]   {}", p);
            }
        } else {
            let parts: Vec<String> = matrix
                .row(conflict_c)
                .map(|(k, _)| format!("{}(rc0={} rc1={})", vname(k), rc.rc0(k), rc.rc1(k),))
                .collect();
            crate::debug_eprintln!("[CA] rcs: {}", parts.join(" "));
        }
    }

    // ── Single-pass chronological resolution ────────────────────────────────
    let nv = dir.coeff.len();
    buffers.prepare_for_conflict(matrix, nv);
    let mark_stamp = buffers.next_mark_stamp();
    mark_reason(
        conflict_c,
        kind.overshoot(),
        matrix,
        trail,
        &mut buffers.marked,
        mark_stamp,
        None,
    );
    crate::debug_eprintln!(
        "[CA] reason: {}",
        buffers
            .marked
            .iter()
            .enumerate()
            .filter(|&(_, &m)| m == mark_stamp)
            .map(|(i, _)| vname(VarId(i as u32)))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut best_score: Option<f64> = None;
    let mut fallback_score: Option<f64> = None;
    buffers.fallback_available = false;
    buffers.consider_candidate(dir, rc, rc_fixed_set, &mut best_score, &mut fallback_score);

    let _ = theta;
    let mut resolution_progress = false;
    for j in trail.iter_rev_above(*wall) {
        let c_j = dir.coeff[j.0 as usize];
        if c_j == zero {
            continue;
        }
        if rc.rounding_zero(j) {
            crate::debug_eprintln!("[CA] {}: skip (rounding_zero)", vname(j));
            continue;
        }
        if !damages_current_direction(trail, j, c_j) {
            crate::debug_eprintln!(
                "[CA] {}: skip (assignment no longer damages c_j={})",
                vname(j),
                c_j
            );
            continue;
        }
        match trail.reason(j) {
            Reason::Virtual => {
                crate::debug_eprintln!("[CA] {}: keep virtual literal c_j={}", vname(j), c_j);
            }
            Reason::Propagated {
                constraint: e_id,
                antecedent_end,
                ..
            } => {
                let Some(_pos) = trail.position(j) else {
                    crate::debug_eprintln!("[CA] {}: skip (missing trail position)", vname(j));
                    continue;
                };
                // Only resolve variables that are in the clausal reason.
                // This prevents resolution from pulling in zero-breakpoint
                // variables through equality constraints that don't contribute
                // to the conflict.
                if buffers.marked[j.0 as usize] != mark_stamp {
                    crate::debug_eprintln!("[CA] {}: skip (not in clausal reason)", vname(j));
                    continue;
                }
                if e_id == conflict_c {
                    crate::debug_eprintln!(
                        "[CA] {}: skip (C{} is the conflict row)",
                        vname(j),
                        e_id.0
                    );
                    continue;
                }
                if rc.blocked_constraint(e_id) {
                    crate::debug_eprintln!("[CA] {}: skip (C{} blocked)", vname(j), e_id.0);
                    continue;
                }
                let active_rc = if c_j > zero { rc.rc1(j) } else { rc.rc0(j) };
                // Collect E's row into reusable scratch (used for tick charge and iteration).
                let mut e_row = std::mem::take(&mut buffers.e_row);
                e_row.clear();
                e_row.extend(matrix.row(e_id));
                crate::debug_eprintln!(
                    "[CA] {}: resolve via C{} ({}{}) c_j={} active_rc={}",
                    vname(j),
                    e_id.0,
                    e_row
                        .iter()
                        .map(|(k, a)| format!(
                            "{}{}",
                            if *a == 1 {
                                "".to_string()
                            } else if *a == -1 {
                                "-".to_string()
                            } else {
                                a.to_string()
                            },
                            vname(*k)
                        ))
                        .collect::<Vec<_>>()
                        .join("+")
                        .replace("+-", "-"),
                    if matrix.is_equality(e_id) {
                        format!("={}", matrix.rhs(e_id))
                    } else {
                        format!(">={}", matrix.rhs(e_id))
                    },
                    c_j,
                    active_rc,
                );
                let nnz = e_row.len() as u64;
                charge_span!(
                    ticks,
                    RESOLUTION_ALPHA * nnz + RESOLUTION_BETA,
                    "conflict_resolution"
                );

                // Find a_{E,j}.
                let a_e_j = e_row
                    .iter()
                    .find(|(k, _)| *k == j)
                    .map(|(_, a)| *a)
                    .expect("explaining constraint must contain resolved variable");

                // Mark the clausal reason for this propagation: which other
                // fixed variables contributed to forcing j?
                // Undershoot forcing: (a_e_j > 0 && val=true) or (a_e_j < 0 && val=false)
                // Overshoot forcing (equality only): the opposite sign case.
                let val_j = trail.value(j).unwrap_or(false);
                let prop_overshoot = matrix.is_equality(e_id) && ((a_e_j > 0) != val_j);
                mark_reason(
                    e_id,
                    prop_overshoot,
                    matrix,
                    trail,
                    &mut buffers.marked,
                    mark_stamp,
                    Some((j, antecedent_end)),
                );

                // λ = -c_j / a_{E,j}
                let lambda = match (-c_j).checked_div_narrow(ActiveScalar::from(a_e_j)) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };

                // Weaken away every row variable fixed at or after the entry
                // state used to compute this propagation unless its row term
                // exactly cancels the coefficient already in the direction.
                // Resolution can then introduce only earlier trail assignments.
                let sigma = if prop_overshoot { -1i64 } else { 1i64 };
                let weakened_stamp = buffers.next_weakened_stamp();
                buffers.weakened_bounds.clear();
                let mut weakened_rhs_delta = zero;
                for &(k, a_k) in &e_row {
                    if k == j
                        || trail
                            .position(k)
                            .is_none_or(|position| position < antecedent_end as usize)
                    {
                        continue;
                    }
                    buffers.diagnostics.cutoff_literals += 1;
                    if row_term_exactly_cancels(dir.coeff[k.0 as usize], lambda, a_k) {
                        buffers.diagnostics.cutoff_cancellations += 1;
                        continue;
                    }
                    let oriented = sigma * a_k;
                    let bound = if oriented < 0 {
                        buffers.lower_bounds[k.0 as usize]
                            .map(|row| (row, ActiveScalar::from(-a_k), zero))
                    } else if oriented > 0 {
                        buffers.upper_bounds[k.0 as usize]
                            .map(|row| (row, ActiveScalar::from(a_k), ActiveScalar::from(-1i64)))
                    } else {
                        None
                    };
                    let Some((bound_row, beta, bound_rhs)) = bound else {
                        continue;
                    };
                    buffers.diagnostics.cutoff_bound_rows += 1;
                    buffers.weakened_stamp[k.0 as usize] = weakened_stamp;
                    buffers.weakened_bounds.push((bound_row, beta));
                    weakened_rhs_delta = match beta
                        .checked_mul_narrow(bound_rhs)
                        .and_then(|term| weakened_rhs_delta.checked_add_narrow(term))
                    {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                }

                // Update other variables in E.
                for &(k, a_k) in &e_row {
                    if k == j || buffers.weakened_stamp[k.0 as usize] == weakened_stamp {
                        continue;
                    }
                    debug_assert!(
                        trail.position(k).is_none_or(|position| {
                            position < trail.position(j).expect("resolved variable is fixed")
                        }),
                        "chronological resolution introduced a later fixed assignment"
                    );
                    let term = match lambda.checked_mul_narrow(ActiveScalar::from(a_k)) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    let old = dir.coeff[k.0 as usize];
                    let new_val = match old.checked_add_narrow(term) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    dir.set_coeff_with_source(k, new_val, Some(e_id));
                }

                // Zero out resolved variable.
                dir.set_coeff_with_source(j, zero, None);

                // Update slack or eq_weight for E.
                if matrix.is_equality(e_id) {
                    let old_ew = dir.eq_weight[e_id.0 as usize];
                    let new_ew = match old_ew.checked_add_narrow(lambda) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    if old_ew == zero && new_ew != zero {
                        dir.dirty_eq_weights.push(e_id);
                    }
                    dir.eq_weight[e_id.0 as usize] = new_ew;
                } else {
                    // d_E += λ × (−1)
                    let old_sc = dir.slack_coeff[e_id.0 as usize];
                    let new_sc = match old_sc.checked_add_narrow(-lambda) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    if old_sc == zero && new_sc != zero {
                        dir.dirty_slacks.push(e_id);
                    }
                    dir.slack_coeff[e_id.0 as usize] = new_sc;
                }

                for &(bound_row, beta) in &buffers.weakened_bounds {
                    let delta = match (-lambda).checked_mul_narrow(beta) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    let old_sc = dir.slack_coeff[bound_row.0 as usize];
                    let new_sc = match old_sc.checked_add_narrow(delta) {
                        Some(v) => v,
                        None => return ConflictAnalysisResult::Abort,
                    };
                    if old_sc == zero && new_sc != zero {
                        dir.dirty_slacks.push(bound_row);
                    }
                    dir.slack_coeff[bound_row.0 as usize] = new_sc;
                }

                // Update RHS: R += λ × (b_E + weakening rhs delta).
                let b_e = ActiveScalar::from(matrix.rhs(e_id));
                let weakened_rhs = match b_e.checked_add_narrow(weakened_rhs_delta) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                let rhs_delta = match lambda.checked_mul_narrow(weakened_rhs) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                let old_rhs = dir.rhs;
                dir.rhs = match dir.rhs.checked_add_narrow(rhs_delta) {
                    Some(v) => v,
                    None => return ConflictAnalysisResult::Abort,
                };
                buffers.e_row = e_row;
                buffers.diagnostics.resolutions += 1;
                resolution_progress = true;
                crate::debug_eprintln!(
                    "[CA]   λ={} rhs: {}→{}  dir: {}",
                    lambda,
                    old_rhs,
                    dir.rhs,
                    format_direction(dir),
                );
            }
        }
    }

    if resolution_progress {
        buffers.consider_candidate(dir, rc, rc_fixed_set, &mut best_score, &mut fallback_score);
    }

    buffers.fallback_available = fallback_score.is_some();
    if best_score.is_some() {
        std::mem::swap(dir, &mut buffers.best_dir);
    }

    // Defensive check: discard direction if R ≤ 0. Use the *effective* RHS —
    // the raw `dir.rhs` with every crisp closure fact (rc-fixed and BC-forced)
    // folded in. Those facts are not resolved into `dir.rhs` (the wall sits
    // above them, so CA folds rather than resolves them), so the raw `dir.rhs`
    // understates the true RHS; comparing it to zero would wrongly abort an
    // otherwise valid direction. `consider_candidate` scores with the same
    // effective RHS.
    let effective_rhs = effective_rhs_fixed(dir, rc_fixed_set);
    if effective_rhs.is_none_or(|r| r <= zero) {
        crate::debug_eprintln!("[CA] abort: effective R <= 0 (raw rhs={})", dir.rhs);
        return ConflictAnalysisResult::Abort;
    }

    let selected_vars = dir
        .dirty_vars()
        .iter()
        .filter(|&&j| dir.coeff(j) != zero)
        .count() as u64;
    let selected_rows = dir
        .dirty_slacks()
        .iter()
        .filter(|&&i| dir.slack_coeff(i) != zero)
        .count() as u64
        + dir
            .dirty_eq_weights()
            .iter()
            .filter(|&&i| dir.eq_weight(i) != zero)
            .count() as u64;
    buffers.diagnostics.selected_direction_vars += selected_vars;
    buffers.diagnostics.selected_direction_rows += selected_rows;
    buffers.diagnostics.selected_directions += 1;
    crate::debug_eprintln!(
        "[CA-DIAG] score={} vars={} rows={}",
        best_score
            .as_ref()
            .map_or_else(|| "none".to_owned(), ToString::to_string),
        selected_vars,
        selected_rows,
    );

    crate::debug_eprintln!("[CA] done: rhs={} dir: {}", dir.rhs, format_direction(dir),);
    ConflictAnalysisResult::Ok
}

#[cfg(test)]
mod tests {
    use super::{Direction, candidate_proxy_score, row_term_exactly_cancels};
    use crate::model::VarId;
    use crate::reduced_costs::ReducedCosts;
    use crate::scalar::a as r;

    #[test]
    fn detects_exact_row_term_cancellation() {
        assert!(row_term_exactly_cancels(r(-6), r(2), 3));
        assert!(!row_term_exactly_cancels(r(-5), r(2), 3));
    }

    #[cfg(not(feature = "dyadic"))]
    #[test]
    fn cancellation_probe_overflow_falls_back_to_weakening() {
        assert!(!row_term_exactly_cancels(r(i64::MAX), r(2), 2));
    }

    #[test]
    fn candidate_proxy_scores_structural_gain() {
        let rc = ReducedCosts::new(&[2], 0);
        let mut breakpoints = Vec::new();

        let mut dir = Direction::new(1, 0);
        dir.rhs = r(1);
        dir.set_coeff_with_source(VarId(0), r(1), None);
        assert_eq!(
            candidate_proxy_score(&dir, &rc, &[None], &mut breakpoints),
            Some(2.0)
        );

        dir.set_coeff_with_source(VarId(0), r(2), None);
        assert_eq!(
            candidate_proxy_score(&dir, &rc, &[None], &mut breakpoints),
            Some(1.0)
        );
    }

    #[test]
    fn candidate_proxy_retains_runner_up() {
        let rc = ReducedCosts::new(&[2], 0);
        let mut buffers = super::ConflictBuffers::new(1, 0);
        let mut best_score = None;
        let mut fallback_score = None;

        let mut winner = Direction::new(1, 0);
        winner.rhs = r(1);
        winner.set_coeff_with_source(VarId(0), r(1), None);
        buffers.consider_candidate(&winner, &rc, &[None], &mut best_score, &mut fallback_score);

        let mut runner_up = Direction::new(1, 0);
        runner_up.rhs = r(1);
        runner_up.set_coeff_with_source(VarId(0), r(2), None);
        buffers.consider_candidate(
            &runner_up,
            &rc,
            &[None],
            &mut best_score,
            &mut fallback_score,
        );

        buffers.fallback_available = fallback_score.is_some();
        let mut selected = Direction::new(1, 0);
        std::mem::swap(&mut selected, &mut buffers.best_dir);
        assert_eq!(selected.coeff(VarId(0)), r(1));
        assert!(buffers.select_fallback(&mut selected));
        assert_eq!(selected.coeff(VarId(0)), r(2));
        assert!(!buffers.select_fallback(&mut selected));
    }
}
