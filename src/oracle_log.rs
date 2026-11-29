//! Diagnostic log of the oracle's calls, one line per call, for either
//! backend.
//!
//! Off unless [`set_output`] names a file (`vac-lp --oracle-log PATH`).
//! Each line is tab-separated: the solve's ticks when the call ended, the
//! ladder (stalls tried so far; 0 at a level's fixpoint), the rung within it
//! (0 at a fixpoint), θ, the bound, the columns θ fixes, the free columns,
//! rows and entries of the restricted problem, the rows whose bounds in it
//! differ from the previous call's (entering or leaving included), the
//! least-squares objective at the call's start and end, a
//! fingerprint of that problem
//! (equal fingerprints within a ladder: the same problem), least-squares
//! passes run, whether a direction came back, the call's ticks, and the
//! least-squares point sampled every few passes: `pass:objective:margin:ray_norm`
//! separated by `,` (`LeastSquares::sample`: the objective bounds the squared
//! distance from the rows' lower sides to the image of the box from above,
//! a positive margin over the ray norm bounds it from below). Lines
//! are flushed as written: the runs worth reading are often the ones cut
//! short.

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

thread_local! {
    static OUT: RefCell<Option<BufWriter<File>>> = const { RefCell::new(None) };
}

/// Log every oracle call to `path`, replacing the file.
pub fn set_output(path: &Path) -> std::io::Result<()> {
    let mut f = BufWriter::new(File::create(path)?);
    writeln!(
        f,
        "# ticks\tladder\trung\ttheta\tbound\tfixed_by_theta\tfree\trows\tentries\trows_changed\tobjective_start\tobjective_end\tfingerprint\tpasses\tdirection\tcall_ticks\tsamples"
    )?;
    OUT.with(|o| *o.borrow_mut() = Some(f));
    Ok(())
}

/// Whether a log is open: what only the log reads is computed only then.
pub fn enabled() -> bool {
    OUT.with(|o| o.borrow().is_some())
}

/// Flush and close the log.
pub fn finish() -> std::io::Result<()> {
    OUT.with(|o| o.borrow_mut().take().map_or(Ok(()), |mut f| f.flush()))
}

/// One sample of a least-squares solve for the oracle log
/// (`LeastSquares::sample` in `vac/lsq.rs`).
#[derive(Clone, Copy, Debug)]
pub struct LsqSample {
    /// Passes run in the oracle call so far.
    pub pass: u32,
    pub objective: f64,
    pub margin: f64,
    pub ray_norm: f64,
}

impl LsqSample {
    /// The lower bound on the distance over the upper bound, `margin /
    /// (ray_norm · ‖R‖)`: 1 at a converged certificate, towards −∞ as the
    /// residual vanishes. NaN when either norm is 0.
    pub fn q(&self) -> f64 {
        let r = self.objective.sqrt();
        if r == 0.0 || self.ray_norm == 0.0 {
            f64::NAN
        } else {
            self.margin / (self.ray_norm * r)
        }
    }
}

/// One oracle call.
pub struct OracleCall<'a> {
    pub ticks: u64,
    pub ladder: u32,
    pub rung: u32,
    pub theta: f64,
    pub bound: f64,
    pub fixed_by_theta: usize,
    pub free: usize,
    pub rows: usize,
    pub entries: usize,
    pub rows_changed: usize,
    /// The least-squares objective at the call's start and end (NaN for
    /// HiGHS, or a call that ran no pass).
    pub objective: (f64, f64),
    pub fingerprint: u64,
    pub passes: u32,
    pub direction: bool,
    pub call_ticks: u64,
    pub samples: &'a [LsqSample],
}

/// Record one call; without an output it returns after one thread-local
/// read.
pub fn record(c: &OracleCall<'_>) {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        let Some(f) = o.as_mut() else { return };
        let _ = write!(
            f,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:e}\t{:e}\t{:016x}\t{}\t{}\t{}\t",
            c.ticks,
            c.ladder,
            c.rung,
            c.theta,
            c.bound,
            c.fixed_by_theta,
            c.free,
            c.rows,
            c.entries,
            c.rows_changed,
            c.objective.0,
            c.objective.1,
            c.fingerprint,
            c.passes,
            u8::from(c.direction),
            c.call_ticks
        );
        for (i, s) in c.samples.iter().enumerate() {
            let sep = if i == 0 { "" } else { "," };
            let _ = write!(
                f,
                "{sep}{}:{:e}:{:e}:{:e}",
                s.pass, s.objective, s.margin, s.ray_norm
            );
        }
        let _ = writeln!(f);
        let _ = f.flush();
    });
}
