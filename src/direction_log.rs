//! Diagnostic log of the directions the VAC loop applies, one line per step.
//!
//! Off unless [`set_output`] names a file (`vac-lp --direction-log PATH`).
//! Each line is tab-separated: step number, restarts so far, θ, step length,
//! bound after the step, the constraint whose conflict produced the
//! direction, and the direction's rows as `id:multiplier` (`e` before the id
//! for an equality's resolution weight), then its variables as
//! `id:coefficient`, both sorted by id. Meant for comparing
//! the directions two queue orders find on the same instance.

use crate::conflict::Direction;
use crate::model::ConstraintId;
use crate::scalar::Scalar;
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

thread_local! {
    static OUT: RefCell<Option<BufWriter<File>>> = const { RefCell::new(None) };
}

/// Log every applied direction to `path`, replacing the file.
pub fn set_output(path: &Path) -> std::io::Result<()> {
    let f = BufWriter::new(File::create(path)?);
    OUT.with(|o| *o.borrow_mut() = Some(f));
    Ok(())
}

/// Flush and close the log.
pub fn finish() -> std::io::Result<()> {
    OUT.with(|o| o.borrow_mut().take().map_or(Ok(()), |mut f| f.flush()))
}

/// One applied step. Called on every step; without an output it returns
/// after one thread-local read.
pub fn record(
    dir: &Direction,
    step: u64,
    restarts: u64,
    theta: f64,
    k: f64,
    bound: f64,
    conflict: ConstraintId,
) {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        let Some(f) = o.as_mut() else { return };
        let mut rows: Vec<(u32, bool, f64)> = dir
            .dirty_slacks()
            .iter()
            .filter(|&&i| !Scalar::is_zero(dir.slack_coeff(i)))
            .map(|&i| (i.0, false, Scalar::to_f64(dir.slack_coeff(i))))
            .chain(
                dir.dirty_eq_weights()
                    .iter()
                    .filter(|&&i| !Scalar::is_zero(dir.eq_weight(i)))
                    .map(|&i| (i.0, true, Scalar::to_f64(dir.eq_weight(i)))),
            )
            .collect();
        rows.sort_by_key(|r| (r.0, r.1));
        let rows: Vec<String> = rows
            .iter()
            .map(|&(i, eq, d)| format!("{}{i}:{d}", if eq { "e" } else { "" }))
            .collect();
        let mut vars: Vec<(u32, f64)> = dir
            .dirty_vars()
            .iter()
            .filter(|&&j| !Scalar::is_zero(dir.coeff(j)))
            .map(|&j| (j.0, Scalar::to_f64(dir.coeff(j))))
            .collect();
        vars.sort_by_key(|v| v.0);
        let vars: Vec<String> = vars.iter().map(|&(j, c)| format!("{j}:{c}")).collect();
        let _ = writeln!(
            f,
            "{step}\t{restarts}\t{theta}\t{k}\t{bound}\t{}\t{}\t{}",
            conflict.0,
            rows.join(","),
            vars.join(",")
        );
    });
}
