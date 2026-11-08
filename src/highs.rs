//! A minimal binding to the HiGHS C API (cargo feature `highs`), for feasibility
//! LPs whose infeasibility certificate (a Farkas ray over the rows) the solver
//! uses as a direction. Only what that needs is declared.
//!
//! The ray is floating point. Nothing in the solver trusts it: the caller
//! rounds it, rebuilds the direction exactly and checks it like any other.

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::sync::Mutex;
use std::time::Instant;

/// Tooling (`--oracle-call-log`): where to write one line per LP the oracle
/// hands to HiGHS, with the wall time HiGHS took, for fitting the oracle's
/// tick prices (`docs/TICKS.md`). Off unless the binary sets it; wall times
/// never reach the solver.
static CALL_LOG: Mutex<Option<BufWriter<File>>> = Mutex::new(None);

thread_local! {
    /// Wall time of the last `solve`, loading and running (ns), while the
    /// call log is on.
    static LAST_NS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Start the call log at `path`, with its header line.
pub fn set_call_log(path: &str) -> io::Result<()> {
    let mut w = BufWriter::new(File::create(path)?);
    writeln!(
        w,
        "solver_ticks\trows\tcols\tentries\titeration_limit\titerations\toutcome\tload_ns\trun_ns"
    )?;
    *CALL_LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
    Ok(())
}

/// Write the pending lines of the call log.
pub fn flush_call_log() {
    if let Some(w) = CALL_LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = w.flush();
    }
}

fn call_log_on() -> bool {
    CALL_LOG.lock().map(|g| g.is_some()).unwrap_or(false)
}

/// Append a line for the LP just solved, if the call log is on.
pub fn log_call(lp: &FeasibilityLp, solver_ticks: u64, iterations: u64, outcome: Outcome) {
    let mut guard = CALL_LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = guard.as_mut() else { return };
    let (load, run) = LAST_NS.with(Cell::get);
    let _ = writeln!(
        w,
        "{solver_ticks}\t{}\t{}\t{}\t{}\t{iterations}\t{outcome:?}\t{load}\t{run}",
        lp.row_lower.len(),
        lp.col_lower.len(),
        lp.value.len(),
        lp.iteration_limit.map_or(-1, |l| l as i64),
    );
    // Flushed per line: the runs worth logging are often the ones killed.
    let _ = w.flush();
}

type HighsInt = i32;

unsafe extern "C" {
    fn Highs_create() -> *mut c_void;
    fn Highs_destroy(highs: *mut c_void);
    fn Highs_run(highs: *mut c_void) -> HighsInt;
    #[allow(clippy::too_many_arguments)]
    fn Highs_passLp(
        highs: *mut c_void,
        num_col: HighsInt,
        num_row: HighsInt,
        num_nz: HighsInt,
        a_format: HighsInt,
        sense: HighsInt,
        offset: f64,
        col_cost: *const f64,
        col_lower: *const f64,
        col_upper: *const f64,
        row_lower: *const f64,
        row_upper: *const f64,
        a_start: *const HighsInt,
        a_index: *const HighsInt,
        a_value: *const f64,
    ) -> HighsInt;
    fn Highs_getModelStatus(highs: *const c_void) -> HighsInt;
    fn Highs_getSolution(
        highs: *const c_void,
        col_value: *mut f64,
        col_dual: *mut f64,
        row_value: *mut f64,
        row_dual: *mut f64,
    ) -> HighsInt;
    fn Highs_getDualRay(
        highs: *const c_void,
        has_dual_ray: *mut HighsInt,
        dual_ray_value: *mut f64,
    ) -> HighsInt;
    fn Highs_setBoolOptionValue(
        highs: *mut c_void,
        option: *const c_char,
        value: HighsInt,
    ) -> HighsInt;
    fn Highs_setIntOptionValue(
        highs: *mut c_void,
        option: *const c_char,
        value: HighsInt,
    ) -> HighsInt;
    fn Highs_setStringOptionValue(
        highs: *mut c_void,
        option: *const c_char,
        value: *const c_char,
    ) -> HighsInt;
    #[allow(clippy::too_many_arguments)]
    fn Highs_getIis(
        highs: *mut c_void,
        iis_num_col: *mut HighsInt,
        iis_num_row: *mut HighsInt,
        col_index: *mut HighsInt,
        row_index: *mut HighsInt,
        col_bound: *mut HighsInt,
        row_bound: *mut HighsInt,
        col_status: *mut HighsInt,
        row_status: *mut HighsInt,
    ) -> HighsInt;
    fn Highs_getIntInfoValue(
        highs: *const c_void,
        info: *const c_char,
        value: *mut HighsInt,
    ) -> HighsInt;
}

const MATRIX_COLWISE: HighsInt = 1;
const MATRIX_ROWWISE: HighsInt = 2;
const SENSE_MINIMIZE: HighsInt = 1;
const STATUS_OPTIMAL: HighsInt = 7;
const STATUS_ERROR: HighsInt = -1;
const STATUS_INFEASIBLE: HighsInt = 8;
const STATUS_ITERATION_LIMIT: HighsInt = 14;
const SIMPLEX_DUAL: HighsInt = 1;
/// `iis_strategy`: start from the dual ray, then drop rows while the rest
/// stays infeasible (a deletion filter), so the result is irreducible.
const IIS_FROM_RAY_IRREDUCIBLE: HighsInt = 1 + 4;

/// An LP `min cost·x`, `row_lower ≤ A x ≤ row_upper`, `col_lower ≤ x ≤
/// col_upper`. `A` is stored by rows (`start` indexes rows) unless `colwise`.
/// A feasibility LP leaves `cost` empty. The caller fills the vectors and
/// reuses them.
#[derive(Default)]
pub struct FeasibilityLp {
    pub colwise: bool,
    pub cost: Vec<f64>,
    pub col_lower: Vec<f64>,
    pub col_upper: Vec<f64>,
    pub row_lower: Vec<f64>,
    pub row_upper: Vec<f64>,
    pub row_start: Vec<HighsInt>,
    pub index: Vec<HighsInt>,
    pub value: Vec<f64>,
    /// Stop the simplex after this many iterations (`Outcome::IterationLimit`).
    pub iteration_limit: Option<u64>,
}

impl FeasibilityLp {
    pub fn clear(&mut self) {
        self.cost.clear();
        self.col_lower.clear();
        self.col_upper.clear();
        self.row_lower.clear();
        self.row_upper.clear();
        self.row_start.clear();
        self.index.clear();
        self.value.clear();
        self.iteration_limit = None;
    }
}

/// What HiGHS found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Feasible; with a cost, optimal.
    Feasible,
    /// Infeasible, with the ray written into the caller's buffer.
    Infeasible,
    /// The iteration limit stopped the simplex.
    IterationLimit,
    /// Infeasible without a ray, or any other status.
    Unknown,
}

/// Solve `lp` with the dual simplex, presolve off, one thread, no output.
/// Returns the outcome and the simplex iteration count. On `Infeasible`, `out`
/// holds the dual ray, one multiplier per row; on `Feasible`, the column
/// values. Presolve is off because a refutation found there has to be solved
/// again without it to give a ray, which only costs time; the ray comes from
/// the simplex either way.
///
/// With `iis`, an infeasible LP also gets an irreducible infeasible subset of
/// its rows, written into `iis` (empty if HiGHS finds none).
pub fn solve(lp: &FeasibilityLp, out: &mut Vec<f64>, iis: Option<&mut Vec<i32>>) -> (Outcome, u64) {
    let num_col = lp.col_lower.len();
    let num_row = lp.row_lower.len();
    let num_major = if lp.colwise { num_col } else { num_row };
    debug_assert_eq!(lp.row_start.len(), num_major);
    debug_assert!(lp.cost.is_empty() || lp.cost.len() == num_col);
    let zeros;
    let cost = if lp.cost.is_empty() {
        zeros = vec![0.0; num_col];
        &zeros
    } else {
        &lp.cost
    };
    let opt = |s: &CStr| s.as_ptr();
    unsafe {
        let h = Highs_create();
        Highs_setBoolOptionValue(h, opt(c"output_flag"), 0);
        Highs_setStringOptionValue(h, opt(c"presolve"), opt(c"off"));
        Highs_setStringOptionValue(h, opt(c"solver"), opt(c"simplex"));
        Highs_setIntOptionValue(h, opt(c"simplex_strategy"), SIMPLEX_DUAL);
        Highs_setIntOptionValue(h, opt(c"threads"), 1);
        if let Some(limit) = lp.iteration_limit {
            let limit = limit.min(HighsInt::MAX as u64) as HighsInt;
            Highs_setIntOptionValue(h, opt(c"simplex_iteration_limit"), limit);
        }
        let timing = call_log_on();
        let start = timing.then(Instant::now);
        Highs_passLp(
            h,
            num_col as HighsInt,
            num_row as HighsInt,
            lp.value.len() as HighsInt,
            if lp.colwise {
                MATRIX_COLWISE
            } else {
                MATRIX_ROWWISE
            },
            SENSE_MINIMIZE,
            0.0,
            cost.as_ptr(),
            lp.col_lower.as_ptr(),
            lp.col_upper.as_ptr(),
            lp.row_lower.as_ptr(),
            lp.row_upper.as_ptr(),
            lp.row_start.as_ptr(),
            lp.index.as_ptr(),
            lp.value.as_ptr(),
        );
        let loaded = timing.then(Instant::now);
        Highs_run(h);
        if let (Some(start), Some(loaded)) = (start, loaded) {
            let ns = |d: std::time::Duration| d.as_nanos() as u64;
            LAST_NS.with(|c| c.set((ns(loaded - start), ns(loaded.elapsed()))));
        }
        let mut iterations: HighsInt = 0;
        Highs_getIntInfoValue(h, opt(c"simplex_iteration_count"), &mut iterations);
        let outcome = match Highs_getModelStatus(h) {
            STATUS_OPTIMAL => {
                out.clear();
                out.resize(num_col, 0.0);
                Highs_getSolution(
                    h,
                    out.as_mut_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                Outcome::Feasible
            }
            STATUS_INFEASIBLE => {
                out.clear();
                out.resize(num_row, 0.0);
                let mut has: HighsInt = 0;
                Highs_getDualRay(h, &mut has, out.as_mut_ptr());
                if let Some(iis) = iis {
                    Highs_setIntOptionValue(h, opt(c"iis_strategy"), IIS_FROM_RAY_IRREDUCIBLE);
                    iis.clear();
                    iis.resize(num_row, 0);
                    let mut cols = vec![0; num_col];
                    let (mut num_iis_col, mut num_iis_row): (HighsInt, HighsInt) = (0, 0);
                    let status = Highs_getIis(
                        h,
                        &mut num_iis_col,
                        &mut num_iis_row,
                        cols.as_mut_ptr(),
                        iis.as_mut_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                    let found = if status == STATUS_ERROR {
                        0
                    } else {
                        num_iis_row
                    };
                    iis.truncate(found.max(0) as usize);
                }
                if has != 0 {
                    Outcome::Infeasible
                } else {
                    Outcome::Unknown
                }
            }
            STATUS_ITERATION_LIMIT => Outcome::IterationLimit,
            _ => Outcome::Unknown,
        };
        Highs_destroy(h);
        (outcome, iterations.max(0) as u64)
    }
}
