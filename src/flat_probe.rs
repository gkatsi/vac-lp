//! Probe: how often a step's optimal set is an interval rather than a point
//! (docs/BOUND_QUALITY.md §8.5, the relative-interior rule). Counts only; the
//! solver's choices are unchanged.
//!
//! F∅IC (per row, from the knapsack's interval `[lo, hi]` of optimal changes
//! to the multiplier):
//! - `foic_point`: `lo = hi`, the optimum is unique; `foic_point_step`
//!   when it is a non-zero step;
//! - `foic_end_bounded`: a non-zero step to an end of an interval whose other
//!   end is finite, so there is an interior to move to;
//! - `foic_end_unbounded`: the same with the other end infinite;
//! - `foic_zero_at_end`: no step, the row at its optimum, but the current
//!   multiplier at an end of an interval with a non-empty interior;
//! - `foic_zero_inside`: no step, the current multiplier inside the interval;
//! - `foic_none`: no interval (no feasible fill).
//!
//! VAC (per breakpoint sweep along a conflict direction, applied or scored):
//! - `vac_point`: the slope turns negative at the stop;
//! - `vac_flat_bounded`: the slope is exactly zero past the stop, and a
//!   later breakpoint or the cap bounds the flat part;
//! - `vac_flat_unbounded`: zero past the stop and nothing bounds it;
//! - `vac_cap`: the hard cap ends the step.

use std::cell::Cell;

pub const NAMES: [&str; 11] = [
    "foic_point",
    "foic_end_bounded",
    "foic_end_unbounded",
    "foic_zero_at_end",
    "foic_zero_inside",
    "foic_none",
    "vac_point",
    "vac_flat_bounded",
    "vac_flat_unbounded",
    "vac_cap",
    "foic_point_step",
];

pub const FOIC_POINT: usize = 0;
pub const FOIC_END_BOUNDED: usize = 1;
pub const FOIC_END_UNBOUNDED: usize = 2;
pub const FOIC_ZERO_AT_END: usize = 3;
pub const FOIC_ZERO_INSIDE: usize = 4;
pub const FOIC_NONE: usize = 5;
pub const VAC_POINT: usize = 6;
pub const VAC_FLAT_BOUNDED: usize = 7;
pub const VAC_FLAT_UNBOUNDED: usize = 8;
pub const VAC_CAP: usize = 9;
pub const FOIC_POINT_STEP: usize = 10;

thread_local! {
    static COUNTS: Cell<[u64; 11]> = const { Cell::new([0; 11]) };
}

#[inline]
pub fn count(class: usize) {
    COUNTS.with(|c| {
        let mut a = c.get();
        a[class] += 1;
        c.set(a);
    });
}

thread_local! {
    static LAST_KNAPSACK: Cell<usize> = const { Cell::new(FOIC_NONE) };
}

/// The interval class of the last knapsack solved, for the caller to count.
#[inline]
pub fn set_last_knapsack(class: usize) {
    LAST_KNAPSACK.with(|c| c.set(class));
}

#[inline]
pub fn last_knapsack() -> usize {
    LAST_KNAPSACK.with(|c| c.get())
}

/// The counts since the last call, which resets them.
pub fn take() -> [u64; 11] {
    COUNTS.with(|c| c.replace([0; 11]))
}
