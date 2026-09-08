//! Tick calibration tool (§7.3).
//!
//! Two independent analyses run over the same traces.
//!
//! **Correlation** — how well a charge point's tick amount predicts its wall
//! time:
//!   1. For each .lp instance, run `vac-lp --trace <tmp.pftrace> <instance>`.
//!   2. Parse the resulting pftrace files.
//!   3. Extract (wall_time_delta, tick_amount) pairs per charge point.
//!   4. Linear regression: wall_time_ns = α × tick_amount + β.
//!   5. Report R² and flag charge points below --threshold.
//!
//! **Coverage** — how much of the solve is charged at all. Correlation is blind
//! to this: it only ever sees the code that *does* charge, so a solver whose
//! charge points are individually perfect can still track wall time badly
//! because most of the run happens in code no charge point covers. The duration
//! slices the solver emits (`trace_scope!`) give every instrumented region a
//! width, so this pass can subtract child slices from their parent and attribute
//! the leftover self time to the region that actually spent it. Self time in a
//! region where no ticks were charged is a *gap*: real wall time the tick
//! counter never saw. Gaps are reported largest-first and flagged against
//! `--gap-threshold`.
//!
//! **Rate** — whether the ticks a region does charge are *scaled* right. This is
//! independent of both analyses above: a region can charge for all of its wall
//! time (no gap) with a formula that tracks its work perfectly (high R²) and
//! still be priced an order out, because nothing so far compared `ns/tick` — the
//! one number the constants are fitted to — against anything. Each region's rate
//! is checked against the run's average and, across several traces, against
//! itself; both are flagged at `--rate-threshold`.
//!
//! Usage:
//!   vac-calibrate [--binary <path>] [--threshold <f64>]
//!                 [--gap-threshold <f64>] [--min-gap-ms <f64>] <instances...>

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

// ── Data types ────────────────────────────────────────────────────────────────

/// Perfetto `TrackEvent.type` values the solver emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// A tick charge: carries `tick_amount`, has no duration.
    Instant,
    /// Opens a duration slice.
    SliceBegin,
    /// Closes the innermost open duration slice.
    SliceEnd,
}

/// A single event parsed from a pftrace file.
#[derive(Debug, Clone)]
pub struct CalibrationEvent {
    pub kind: EventKind,
    pub name: String,
    pub timestamp_ns: u64,
    /// Ticks charged here. Always zero for slice boundaries.
    pub tick_amount: u64,
    /// Work count the charge was computed from — row non-zeros, column degree,
    /// trail entries. Zero when the call site reports none (a flat per-call
    /// charge, or one not yet given an `items =` clause). This is what makes the
    /// per-charge-point fit a regression on observed work rather than an
    /// inversion of `tick_amount` by the constant being fitted.
    pub items: u64,
}

/// A region's measured cost, in nanoseconds, per charge call and per work item.
#[derive(Debug, Clone)]
pub struct WorkFit {
    pub per_call_ns: f64,
    /// Pooled `ns/item` over every charge point in the region — the blend. Kept
    /// for regions with a single charge point, where it *is* the constant.
    pub per_item_ns: f64,
    /// One `ns/item` per charge point, named, when the region's occurrences vary
    /// enough to tell them apart. A region mixing several charge points has no
    /// single per-item cost, and this is what replaces the pooled figure there.
    pub per_point_ns: Vec<(String, f64)>,
    pub r_squared: f64,
}

/// One occurrence of a region: what it cost, and the work its charge points
/// reported while it ran.
#[derive(Debug, Clone)]
pub struct WorkSample {
    pub calls: f64,
    /// Items pooled over every charge point — the regressor the single-point fit
    /// uses, and the blend the multi-point fit replaces.
    pub items: f64,
    pub self_ns: f64,
    pub items_by_point: Vec<(String, f64)>,
}

/// Per-charge-point statistics from regression.
#[derive(Debug)]
pub struct ChargePointStats {
    pub name: String,
    pub count: usize,
    pub total_ticks: u64,
    pub total_time_ns: u64,
    /// Regression slope: nanoseconds per tick.
    pub slope_ns_per_tick: f64,
    /// Coefficient of determination R².
    pub r_squared: f64,
    /// True if R² ≥ threshold.
    pub ok: bool,
}

/// Full calibration report.
#[derive(Debug)]
pub struct CalibrationReport {
    pub charge_points: Vec<ChargePointStats>,
    pub threshold: f64,
}

// ── pftrace parser ────────────────────────────────────────────────────────────

/// Parse a pftrace file and return all tick-charge events.
///
/// The pftrace format (Perfetto protobuf) is decoded with a minimal hand-rolled
/// reader that mirrors the encoder in `src/trace.rs`.
pub fn parse_pftrace(data: &[u8]) -> Vec<CalibrationEvent> {
    let mut events = Vec::new();
    let mut pos = 0;

    while pos < data.len() {
        // Outer Trace: repeated field 1 (TracePacket, length-delimited).
        let (field, wire_type, p) = match read_tag(data, pos) {
            Some(x) => x,
            None => break,
        };
        pos = p;

        if wire_type == 2 {
            let (pkt_data, p) = match read_length_delimited(data, pos) {
                Some(x) => x,
                None => break,
            };
            pos = p;

            if field == 1 {
                // TracePacket
                if let Some(ev) = parse_packet(pkt_data) {
                    events.push(ev);
                }
            }
        } else {
            // Skip unknown field.
            pos = match skip_field(data, pos, wire_type) {
                Some(p) => p,
                None => break,
            };
        }
    }

    events
}

/// Try to extract a `CalibrationEvent` from a TracePacket body.
fn parse_packet(data: &[u8]) -> Option<CalibrationEvent> {
    let mut timestamp_ns: Option<u64> = None;
    let mut track_event: Option<&[u8]> = None;
    let mut pos = 0;

    while pos < data.len() {
        let (field, wire_type, p) = read_tag(data, pos)?;
        pos = p;

        match (field, wire_type) {
            (8, 0) => {
                // timestamp_ns
                let (v, p) = read_varint(data, pos)?;
                timestamp_ns = Some(v);
                pos = p;
            }
            (11, 2) => {
                // TrackEvent
                let (te, p) = read_length_delimited(data, pos)?;
                track_event = Some(te);
                pos = p;
            }
            (_, wt) => {
                pos = skip_field(data, pos, wt)?;
            }
        }
    }

    let ts = timestamp_ns?;
    let te_data = track_event?;

    let (name, kind, tick_amount, items) = parse_track_event(te_data)?;
    let is_instant = kind == EventKind::Instant;
    Some(CalibrationEvent {
        kind,
        name,
        timestamp_ns: ts,
        // A slice boundary charges nothing; only an instant carries ticks.
        tick_amount: if is_instant { tick_amount } else { 0 },
        items: if is_instant { items } else { 0 },
    })
}

/// Extract (name, kind, tick_amount) from a TrackEvent body.
///
/// A packet with no recognised `type` is skipped rather than guessed at: the
/// span tree is built by matching begin/end pairs, and an event of unknown
/// polarity would corrupt the nesting for everything after it.
fn parse_track_event(data: &[u8]) -> Option<(String, EventKind, u64, u64)> {
    let mut name: Option<String> = None;
    let mut kind: Option<EventKind> = None;
    let mut tick_amount: u64 = 0;
    let mut items: u64 = 0;
    let mut pos = 0;

    while pos < data.len() {
        let (field, wire_type, p) = read_tag(data, pos)?;
        pos = p;

        match (field, wire_type) {
            (9, 0) => {
                // type
                let (v, p) = read_varint(data, pos)?;
                kind = match v {
                    1 => Some(EventKind::SliceBegin),
                    2 => Some(EventKind::SliceEnd),
                    3 => Some(EventKind::Instant),
                    _ => None,
                };
                pos = p;
            }
            (23, 2) => {
                // Event name (string)
                let (bytes, p) = read_length_delimited(data, pos)?;
                name = Some(String::from_utf8_lossy(bytes).into_owned());
                pos = p;
            }
            (4, 2) => {
                // DebugAnnotation
                let (da_data, p) = read_length_delimited(data, pos)?;
                if let Some(v) = parse_debug_annotation_named(da_data, "tick_amount") {
                    tick_amount = v;
                }
                if let Some(v) = parse_debug_annotation_named(da_data, "items") {
                    items = v;
                }
                pos = p;
            }
            (_, wt) => {
                pos = skip_field(data, pos, wt)?;
            }
        }
    }

    Some((name?, kind?, tick_amount, items))
}

/// Extract a named uint_value from a DebugAnnotation. Returns `None` when the
/// annotation carries a different name (e.g. "tick_total") or no value.
fn parse_debug_annotation_named(data: &[u8], want: &str) -> Option<u64> {
    let mut da_name: Option<String> = None;
    let mut da_value: Option<u64> = None;
    let mut pos = 0;

    while pos < data.len() {
        let (field, wire_type, p) = read_tag(data, pos)?;
        pos = p;

        match (field, wire_type) {
            (6, 2) => {
                // name
                let (bytes, p) = read_length_delimited(data, pos)?;
                da_name = Some(String::from_utf8_lossy(bytes).into_owned());
                pos = p;
            }
            (4, 0) => {
                // uint_value
                let (v, p) = read_varint(data, pos)?;
                da_value = Some(v);
                pos = p;
            }
            (_, wt) => {
                pos = skip_field(data, pos, wt)?;
            }
        }
    }

    if da_name.as_deref() == Some(want) {
        da_value
    } else {
        None
    }
}

// ── Protobuf decoding primitives ──────────────────────────────────────────────

fn read_varint(data: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    loop {
        let b = *data.get(pos)?;
        pos += 1;
        value |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
        if shift >= 64 {
            return None; // overflow
        }
    }
}

fn read_tag(data: &[u8], pos: usize) -> Option<(u32, u8, usize)> {
    let (raw, p) = read_varint(data, pos)?;
    let field = (raw >> 3) as u32;
    let wire_type = (raw & 0x7) as u8;
    Some((field, wire_type, p))
}

fn read_length_delimited(data: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let (len, p) = read_varint(data, pos)?;
    let end = p + len as usize;
    Some((data.get(p..end)?, end))
}

fn skip_field(data: &[u8], pos: usize, wire_type: u8) -> Option<usize> {
    match wire_type {
        0 => {
            // varint
            let (_, p) = read_varint(data, pos)?;
            Some(p)
        }
        1 => Some(pos + 8), // 64-bit
        2 => {
            // length-delimited
            let (_, p) = read_length_delimited(data, pos)?;
            Some(p)
        }
        5 => Some(pos + 4), // 32-bit
        _ => None,
    }
}

// ── Linear regression ─────────────────────────────────────────────────────────

/// Ordinary least-squares: returns (slope α, intercept β, R²).
/// `pairs` is `(x, y)` where x = tick_amount, y = wall_time_ns_delta.
/// Returns (0, 0, 0) for < 2 points.
pub fn linear_regression(pairs: &[(f64, f64)]) -> (f64, f64, f64) {
    let n = pairs.len();
    if n < 2 {
        return (0.0, 0.0, 0.0);
    }

    let n_f = n as f64;
    let mean_x = pairs.iter().map(|(x, _)| x).sum::<f64>() / n_f;
    let mean_y = pairs.iter().map(|(_, y)| y).sum::<f64>() / n_f;

    let ss_xx: f64 = pairs.iter().map(|(x, _)| (x - mean_x).powi(2)).sum();
    let ss_xy: f64 = pairs.iter().map(|(x, y)| (x - mean_x) * (y - mean_y)).sum();
    let ss_yy: f64 = pairs.iter().map(|(_, y)| (y - mean_y).powi(2)).sum();

    if ss_xx == 0.0 || ss_yy == 0.0 {
        return (0.0, mean_y, 0.0);
    }

    let slope = ss_xy / ss_xx;
    let intercept = mean_y - slope * mean_x;
    let r_squared = (ss_xy * ss_xy) / (ss_xx * ss_yy);

    (slope, intercept, r_squared)
}

// ── Calibration ───────────────────────────────────────────────────────────────

/// Analyse the charge points of a single trace (see `calibrate_traces`).
pub fn calibrate(events: &[CalibrationEvent], threshold: f64) -> CalibrationReport {
    calibrate_traces(std::slice::from_ref(&events.to_vec()), threshold)
}

/// Analyse events from one or more trace files and produce a calibration report.
///
/// For each charge point:
/// - Compute wall_time_delta[i] = timestamp[i] - timestamp[i-1] (per trace).
/// - Collect (tick_amount, wall_time_delta) per charge-point name.
/// - Run linear regression.
///
/// Traces stay separate for the delta computation: each trace's clock starts at
/// its own `set_trace_output`, so a delta taken across a file boundary would
/// measure the difference between two unrelated clocks.
pub fn calibrate_traces(traces: &[Vec<CalibrationEvent>], threshold: f64) -> CalibrationReport {
    // Only charge instants take part in the regression. Slice boundaries carry
    // no ticks, and letting them split the intervals would hand each charge a
    // wall time truncated at the nearest span boundary.
    let mut sorted: Vec<CalibrationEvent> = Vec::new();
    let mut deltas: Vec<(&CalibrationEvent, u64)> = Vec::new();
    for trace in traces {
        let mut charges: Vec<CalibrationEvent> = trace
            .iter()
            .filter(|e| e.kind == EventKind::Instant)
            .cloned()
            .collect();
        charges.sort_by_key(|e| e.timestamp_ns);
        sorted.append(&mut charges);
    }
    // Deltas are computed per trace, so restart the clock at each trace's first
    // event. `sorted` holds the traces back to back in input order.
    let mut offset = 0usize;
    for trace in traces {
        let n = trace
            .iter()
            .filter(|e| e.kind == EventKind::Instant)
            .count();
        let mut prev_ts = 0u64;
        for ev in &sorted[offset..offset + n] {
            deltas.push((ev, ev.timestamp_ns.saturating_sub(prev_ts)));
            prev_ts = ev.timestamp_ns;
        }
        offset += n;
    }

    // Group (tick_amount, wall_time_delta) pairs by charge-point name.
    let mut groups: HashMap<&str, Vec<(f64, f64)>> = HashMap::new();
    for (ev, delta) in &deltas {
        groups
            .entry(&ev.name)
            .or_default()
            .push((ev.tick_amount as f64, *delta as f64));
    }

    // Per-charge-point stats.
    let mut charge_points: Vec<ChargePointStats> = groups
        .iter()
        .map(|(&name, pairs)| {
            let (slope, _, r2) = linear_regression(pairs);
            let total_ticks: u64 = sorted
                .iter()
                .filter(|e| e.name == name)
                .map(|e| e.tick_amount)
                .sum();
            let total_time_ns: u64 = deltas
                .iter()
                .filter(|(e, _)| e.name == name)
                .map(|(_, dt)| *dt)
                .sum();
            ChargePointStats {
                name: name.to_string(),
                count: pairs.len(),
                total_ticks,
                total_time_ns,
                slope_ns_per_tick: slope,
                r_squared: r2,
                ok: r2 >= threshold,
            }
        })
        .collect();

    charge_points.sort_by(|a, b| a.name.cmp(&b.name));

    CalibrationReport {
        charge_points,
        threshold,
    }
}

// ── Span coverage / gap analysis ──────────────────────────────────────────────

/// Aggregated statistics for one span *path* (a span name qualified by its
/// chain of enclosing spans), summed over every occurrence in every trace.
#[derive(Debug, Clone)]
pub struct SpanStats {
    /// Enclosing span names, outermost first, ending with this span's own name.
    pub path: Vec<String>,
    /// Order in which this path was first entered — a pre-order walk of the tree.
    pub first_seen: usize,
    pub calls: usize,
    /// Wall time between this span's begin and end, summed over occurrences.
    pub total_ns: u64,
    /// Wall time inside nested child spans.
    pub child_ns: u64,
    /// Ticks charged directly in this span (not inside a nested child span).
    pub self_ticks: u64,
    /// Ticks charged anywhere in this span's subtree.
    pub subtree_ticks: u64,
    /// One `(subtree_ticks, duration_ns)` sample per occurrence, for the fit
    /// below. Regions are coarse, so this stays small — thousands of entries at
    /// most, against millions of charge instants.
    pub samples: Vec<(f64, f64)>,
    /// One `(charge_calls, items, duration_ns)` sample per occurrence. This is
    /// the *work* fit: regressing duration on counts the solver actually
    /// reported recovers a charge point's constants in nanoseconds directly,
    /// instead of dividing `tick_amount` by the constant under test.
    pub work_samples: Vec<WorkSample>,
    /// Charge instants recorded directly in this region, and the work counts
    /// they reported, summed over occurrences.
    pub self_charge_calls: u64,
    pub self_items: u64,
    /// Ticks charged directly in this region, split by charge point, as
    /// `(ticks, occurrences)`. A region that mixes several charge points cannot
    /// have any one of their constants fitted from its aggregate rate; this
    /// says which constants are in play and in what proportion. The occurrence
    /// count is what separates a fixed per-call cost from a per-item one:
    /// `ticks / count` recovers the mean charge, and hence the mean item count
    /// the region was charged for.
    pub ticks_by_charge: HashMap<String, (u64, u64)>,
    /// `(self_ns, self_ticks)` for this region in each input trace, indexed by
    /// the trace's position on the command line. The merged rate averages a
    /// region that is well-calibrated on one workload and an order out on
    /// another into something unremarkable; the two-term enqueue scan read
    /// 2.05 ns/tick where its row probe never fired and 0.89 where it did, and
    /// neither figure alone looks wrong. Keeping the traces apart is what makes
    /// that visible — and, when one workload switches a term off, what
    /// identifies the split.
    pub per_trace: Vec<(u64, u64)>,
}

impl SpanStats {
    /// Wall time spent in this span's own code, excluding nested child spans.
    /// This is what a charge point here would have to account for.
    pub fn self_ns(&self) -> u64 {
        self.total_ns.saturating_sub(self.child_ns)
    }

    /// True when this span's own code charges no ticks at all: its self time is
    /// wall time the tick counter never observed.
    pub fn is_gap(&self) -> bool {
        self.self_ticks == 0 && self.self_ns() > 0
    }

    pub fn name(&self) -> &str {
        self.path.last().map(String::as_str).unwrap_or("")
    }

    pub fn depth(&self) -> usize {
        self.path.len().saturating_sub(1)
    }

    /// Fit this region's duration against the ticks charged inside it, across
    /// its occurrences: `(ns_per_tick, R²)`.
    ///
    /// This is the question the per-charge-point regression cannot answer. That
    /// one pairs each charge instant with the interval since the previous
    /// instant — at millions of events a few nanoseconds apart, those intervals
    /// are mostly timer noise and unrelated code, which is why its R² values sit
    /// near zero for the busiest charge points. A region has a real measured
    /// duration, so the fit here says whether the charge *formula* has the right
    /// shape: a high R² with an off-average slope means the shape is right and
    /// only the constant is mis-scaled, while a low R² means the formula is
    /// missing a term and no constant will fix it.
    pub fn tick_fit(&self) -> Option<(f64, f64)> {
        if self.self_ticks == 0 || self.samples.len() < 2 || !self.fit_is_meaningful() {
            return None;
        }
        if !self.tick_regressor_varies() {
            return None;
        }
        let (slope, _, r2) = linear_regression(&self.samples);
        Some((slope, r2))
    }

    /// Relative spread of the ticks charged per occurrence — the regressor the
    /// fit above regresses duration on.
    ///
    /// A region that charges nearly the same amount every time carries almost no
    /// signal to fit: `R²` is a ratio of explained to total variation in the
    /// regressor, so when the regressor is constant it collapses to zero however
    /// well the formula describes the work. `rc_fix_columns` charges
    /// `unfixed.len()`, which moves only as columns get fixed — 126 of ~98,000
    /// across a whole upper-bound run — and reported `R² = 0.0004` for a charge
    /// that is not wrong at all.
    ///
    /// This is the same degeneracy [`work_fit`](Self::work_fit) already rejects
    /// through its determinant test; the rate fit needs it too, or it reports a
    /// missing term wherever the work per call is simply constant.
    pub fn tick_regressor_cv(&self) -> Option<f64> {
        if self.samples.len() < 2 {
            return None;
        }
        let n = self.samples.len() as f64;
        let mean = self.samples.iter().map(|&(x, _)| x).sum::<f64>() / n;
        if mean <= 0.0 {
            return None;
        }
        let var = self
            .samples
            .iter()
            .map(|&(x, _)| (x - mean) * (x - mean))
            .sum::<f64>()
            / n;
        Some(var.sqrt() / mean)
    }

    /// Whether the per-occurrence tick charge varies enough for a fit to mean
    /// anything. The threshold is deliberately loose: below a 1% coefficient of
    /// variation the regressor is constant for practical purposes, and any `R²`
    /// computed from it describes the timer, not the charge formula.
    pub fn tick_regressor_varies(&self) -> bool {
        const MIN_TICK_CV: f64 = 0.01;
        self.tick_regressor_cv().is_some_and(|cv| cv >= MIN_TICK_CV)
    }

    /// Least-squares fit of this region's self time onto the work its charge
    /// points reported: `self_ns ≈ per_call · calls + per_item · items`.
    ///
    /// The coefficients are nanoseconds, and they are what the tick constants
    /// should be proportional to — `BETA` tracks `per_call`, `ALPHA` tracks
    /// `per_item`. Unlike the ns/tick rate, this does not presuppose the current
    /// constants are right: it reads the counts the solver reported and asks
    /// what they cost. Returns `None` unless the region reports item counts and
    /// the two regressors are actually distinguishable — if every occurrence has
    /// the same items-per-call ratio the system is collinear and only their sum
    /// is identifiable, in which case reporting two coefficients would be
    /// inventing precision.
    pub fn work_fit(&self) -> Option<WorkFit> {
        if self.self_items == 0 || self.work_samples.len() < 3 || !self.fit_is_meaningful() {
            return None;
        }
        // Regressors: the call count, then one item count per charge point. A
        // region with a single charge point is the old two-regressor fit; a
        // region with several is what used to be reported as one pooled
        // `ns/item` that fitted no constant in it.
        let mut names: Vec<String> = self.ticks_by_charge.keys().cloned().collect();
        names.sort();
        let rows: Vec<(Vec<f64>, f64)> = self
            .work_samples
            .iter()
            .map(|s| {
                let mut x = Vec::with_capacity(names.len() + 1);
                x.push(s.calls);
                for name in &names {
                    x.push(
                        s.items_by_point
                            .iter()
                            .find(|(n, _)| n == name)
                            .map(|(_, v)| *v)
                            .unwrap_or(0.0),
                    );
                }
                (x, s.self_ns)
            })
            .collect();
        // No intercept: the region is entered many times, and a constant term
        // would just absorb the per-call cost.
        let beta = solve_normal_equations(&rows)?;

        let per_call = beta[0];
        let per_point: Vec<(String, f64)> = names
            .iter()
            .cloned()
            .zip(beta[1..].iter().copied())
            .collect();
        // The pooled per-item figure stays meaningful only where there is one
        // charge point to pool; with several it is the blend this fit exists to
        // replace, so it is reported as the weighted mean and the caller is
        // expected to read the per-point list instead.
        let per_item = if per_point.len() == 1 {
            per_point[0].1
        } else {
            let total: f64 = self.self_items as f64;
            if total > 0.0 {
                per_point
                    .iter()
                    .map(|(name, c)| {
                        let items: f64 = self
                            .work_samples
                            .iter()
                            .filter_map(|s| {
                                s.items_by_point
                                    .iter()
                                    .find(|(n, _)| n == name)
                                    .map(|(_, v)| *v)
                            })
                            .sum();
                        c * items / total
                    })
                    .sum()
            } else {
                0.0
            }
        };

        let sdd: f64 = rows.iter().map(|(_, d)| d * d).sum();
        let ss_res: f64 = rows
            .iter()
            .map(|(x, d)| {
                let e = d - x.iter().zip(&beta).map(|(xi, bi)| xi * bi).sum::<f64>();
                e * e
            })
            .sum();
        let r2 = if sdd > 0.0 { 1.0 - ss_res / sdd } else { 0.0 };
        Some(WorkFit {
            per_call_ns: per_call,
            per_item_ns: per_item,
            per_point_ns: per_point,
            r_squared: r2,
        })
    }

    /// Whether occurrences are long enough for a duration fit to mean anything.
    ///
    /// A region entered tens of thousands of times for a microsecond apiece is
    /// measured by a clock whose own granularity and read cost are a visible
    /// fraction of that. The resulting R² describes the timer, not the charge
    /// formula, so it is withheld rather than reported as a near-zero fit that
    /// invites the wrong conclusion.
    pub fn fit_is_meaningful(&self) -> bool {
        const MIN_MEAN_OCCURRENCE_NS: u64 = 10_000;
        self.calls > 0 && self.total_ns / self.calls as u64 >= MIN_MEAN_OCCURRENCE_NS
    }

    /// This region's measured cost of one charged tick. `None` when it charges
    /// nothing — there is no rate, only a gap.
    ///
    /// **This is the number the whole cost model is fitted to**, and until now
    /// nothing compared it to anything. R² asks whether the charge formula has
    /// the right *shape*; this asks whether it has the right *scale*, and the
    /// two fail independently: a region can track its own work perfectly and
    /// still be priced an order out.
    pub fn ns_per_tick(&self) -> Option<f64> {
        if self.self_ticks == 0 {
            return None;
        }
        Some(self.self_ns() as f64 / self.self_ticks as f64)
    }

    /// Per-trace rates for this region, as `(trace index, ns/tick)`, keeping
    /// only traces where it did at least `min_self_ns` of work. Traces below
    /// that are dropped rather than averaged in: a region that barely runs on
    /// one instance produces a rate made of timer noise, and comparing against
    /// it invents disagreement.
    pub fn trace_rates(&self, min_self_ns: u64) -> Vec<(usize, f64)> {
        self.per_trace
            .iter()
            .enumerate()
            .filter(|(_, (ns, ticks))| *ticks > 0 && *ns >= min_self_ns)
            .map(|(i, (ns, ticks))| (i, *ns as f64 / *ticks as f64))
            .collect()
    }

    /// How far the per-trace rates spread, as `(low, high)`, when at least two
    /// traces exercise this region enough to compare. Raw rates: see
    /// `SpanReport::normalized_trace_rates` for the comparison worth judging.
    pub fn rate_spread(&self, min_self_ns: u64) -> Option<(f64, f64)> {
        let rates = self.trace_rates(min_self_ns);
        if rates.len() < 2 {
            return None;
        }
        let low = rates.iter().map(|(_, r)| *r).fold(f64::INFINITY, f64::min);
        let high = rates
            .iter()
            .map(|(_, r)| *r)
            .fold(f64::NEG_INFINITY, f64::max);
        Some((low, high))
    }
}

/// What a region's measured rate says about its charge, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateFinding {
    /// The rate is so far above the others that the likely cause is not a
    /// mis-scaled constant but charges that never reach the solve's counter —
    /// a local `TickCounter`, or work outside every charge point in a region
    /// some *other* charge point makes look covered. Coverage cannot see this:
    /// `charge_span!` emits its trace event whether or not the counter it
    /// charges is ever read, so the region is counted as charged and reported
    /// with no gap.
    Unbilled,
    /// The rate departs from the average by more than the threshold. The charge
    /// formula's scale is wrong here, whatever its shape.
    Mispriced,
    /// The region's rate disagrees across input traces by more than the
    /// threshold. Neither figure need look wrong on its own; the disagreement
    /// is the finding, and a workload that switches one term off is what
    /// identifies a split.
    Dispersed,
}

impl RateFinding {
    pub fn label(self) -> &'static str {
        match self {
            RateFinding::Unbilled => "UNBILLED?",
            RateFinding::Mispriced => "MISPRICED",
            RateFinding::Dispersed => "DISPERSED",
        }
    }
}

/// Coverage report: where the traced wall time went, and how much of it no
/// charge point ever saw.
#[derive(Debug, Default)]
pub struct SpanReport {
    pub spans: Vec<SpanStats>,
    /// Wall time under the outermost spans (the traced region as a whole).
    pub root_ns: u64,
    /// Ticks charged outside any span. Instrumentation blind spot, not a gap in
    /// the solver: these ticks exist but cannot be attributed to a region.
    pub unattributed_ticks: u64,
    /// Spans still open when the trace ended (closed at the last timestamp).
    pub truncated_spans: usize,
    /// End events with no matching open span. A non-zero count means the tree
    /// below is unreliable.
    pub unmatched_ends: usize,
}

impl SpanReport {
    /// Wall time in regions whose own code charges ticks.
    pub fn charged_ns(&self) -> u64 {
        self.spans
            .iter()
            .filter(|s| s.self_ticks > 0)
            .map(|s| s.self_ns())
            .sum()
    }

    /// Wall time in regions whose own code charges nothing — the gap.
    pub fn gap_ns(&self) -> u64 {
        self.spans
            .iter()
            .filter(|s| s.is_gap())
            .map(SpanStats::self_ns)
            .sum()
    }

    /// Fraction of the traced wall time that no charge point accounts for.
    pub fn gap_fraction(&self) -> f64 {
        if self.root_ns == 0 {
            return 0.0;
        }
        self.gap_ns() as f64 / self.root_ns as f64
    }

    /// Nanoseconds per tick across all charging regions — the reference rate a
    /// per-region rate is compared against.
    pub fn global_ns_per_tick(&self) -> f64 {
        let ticks: u64 = self.spans.iter().map(|s| s.self_ticks).sum();
        if ticks == 0 {
            return 0.0;
        }
        self.charged_ns() as f64 / ticks as f64
    }

    /// One trace's charged nanoseconds and ticks, summed over every region.
    pub fn trace_charged(&self, idx: usize) -> (u64, u64) {
        let mut ns = 0u64;
        let mut ticks = 0u64;
        for st in &self.spans {
            if let Some((n, t)) = st.per_trace.get(idx) {
                ns += n;
                ticks += t;
            }
        }
        (ns, ticks)
    }

    /// Average ns/tick within one input trace, over every region that charges.
    pub fn trace_ns_per_tick(&self, idx: usize) -> Option<f64> {
        let (ns, ticks) = self.trace_charged(idx);
        (ticks > 0).then(|| ns as f64 / ticks as f64)
    }

    /// A region's per-trace rates, each divided by that trace's own average.
    ///
    /// **This, not the raw rate, is what a cross-trace comparison should judge.**
    /// Instances differ in absolute ns/tick for reasons no cost model can
    /// express — `af-synthesis` runs several times the nanoseconds per tick of
    /// `problem.lp` because its propagation is memory-bound — and that offset
    /// moves every region of the run together. Dividing it out leaves only
    /// regions that move *differently from their own trace*, which is the
    /// symptom of a formula whose terms the two workloads exercise in different
    /// proportion. Judging raw rates instead reports the whole span tree of the
    /// slower instance, and the real finding is lost in it.
    pub fn normalized_trace_rates(&self, st: &SpanStats, min_self_ns: u64) -> Vec<(usize, f64)> {
        st.trace_rates(min_self_ns)
            .into_iter()
            .filter_map(|(idx, rate)| {
                let base = self.trace_ns_per_tick(idx)?;
                (base > 0.0).then_some((idx, rate / base))
            })
            .collect()
    }

    /// Regions whose measured rate departs from the model, worst first.
    ///
    /// Only regions doing at least `min_self_ns` of their own work are judged.
    /// Below that a rate is a ratio of two small numbers and says nothing;
    /// flagging on it would bury the real findings, which is how the previous
    /// check — 16 of 19 charge points at `WARN` — came to be ignored.
    pub fn rate_findings(
        &self,
        factor: f64,
        min_self_ns: u64,
    ) -> Vec<(&SpanStats, RateFinding, f64)> {
        /// A rate this far above the average is more likely unbilled work than
        /// a mis-scaled constant: no plausible per-item cost is out by 20×
        /// while its formula still tracks the region's shape.
        const UNBILLED_FACTOR: f64 = 20.0;

        let average = self.global_ns_per_tick();
        if average <= 0.0 {
            return Vec::new();
        }
        let mut found: Vec<(&SpanStats, RateFinding, f64)> = Vec::new();
        for st in &self.spans {
            if st.self_ns() < min_self_ns {
                continue;
            }
            let Some(rate) = st.ns_per_tick() else {
                continue;
            };
            // Dispersion is tested first, and not only when the level passes.
            // The merged rate is one number over every trace's self time, so a
            // region the traces disagree about has a merged rate that is a
            // mass-weighted blend of their two answers — and mass follows
            // instance size, not fit quality. One large instance can drag the
            // blend past the threshold while the constant is correct on the
            // instance it was fitted to, and `MISPRICED` then sends you to
            // re-scale a constant that wants a term or nothing at all.
            // Disagreement is the finding whenever it is present.
            let rates = self.normalized_trace_rates(st, min_self_ns);
            let spread = if rates.len() >= 2 {
                let low = rates.iter().map(|(_, r)| *r).fold(f64::INFINITY, f64::min);
                let high = rates
                    .iter()
                    .map(|(_, r)| *r)
                    .fold(f64::NEG_INFINITY, f64::max);
                if low > 0.0 { Some(high / low) } else { None }
            } else {
                None
            };
            if spread.is_some_and(|spread| spread >= factor) {
                found.push((st, RateFinding::Dispersed, spread.unwrap_or_default()));
                continue;
            }
            let off = rate / average;
            let off = if off < 1.0 { 1.0 / off } else { off };
            if rate / average >= UNBILLED_FACTOR {
                found.push((st, RateFinding::Unbilled, rate / average));
            } else if off >= factor {
                found.push((st, RateFinding::Mispriced, off));
            }
        }
        found.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        found
    }

    /// How many traces this report merges. A region need not appear in all of
    /// them, so this is the denominator a per-region trace count is read
    /// against, not a count of anything measured.
    pub fn trace_count(&self) -> usize {
        self.spans
            .iter()
            .map(|s| s.per_trace.len())
            .max()
            .unwrap_or(0)
    }

    /// Gap regions, largest self time first.
    pub fn gaps(&self) -> Vec<&SpanStats> {
        let mut v: Vec<&SpanStats> = self.spans.iter().filter(|s| s.is_gap()).collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.self_ns()));
        v
    }
}

/// Least-squares solve of `X·β ≈ y` through the normal equations, by Gaussian
/// elimination with partial pivoting.
///
/// Returns `None` when the system is not identifiable — which for this tool is
/// the common case worth refusing rather than an edge case. Two charge points
/// whose item counts move together across every occurrence (a per-row cost and a
/// per-entry cost on rows of near-constant length, say) determine only their
/// combination, and solving anyway yields two confident numbers whose *sum* is
/// right and whose split is arbitrary. The pivot ratio below is a cheap proxy
/// for the conditioning of `XᵀX`: it generalises the `det / (scc·sii)` test the
/// two-regressor version used, which was exactly `1 − r²` between the two
/// columns.
fn solve_normal_equations(rows: &[(Vec<f64>, f64)]) -> Option<Vec<f64>> {
    /// Smallest tolerated ratio between the weakest and strongest pivot.
    const MIN_PIVOT_RATIO: f64 = 1e-6;

    let k = rows.first()?.0.len();
    if k == 0 || rows.len() < k + 1 {
        return None;
    }
    // Augmented normal matrix [XᵀX | Xᵀy].
    let mut m = vec![vec![0.0f64; k + 1]; k];
    for (x, d) in rows {
        for i in 0..k {
            for j in 0..k {
                m[i][j] += x[i] * x[j];
            }
            m[i][k] += x[i] * d;
        }
    }
    // A column that is all zeros carries no information: the charge point never
    // reported items here, so its coefficient is not merely ill-determined but
    // absent. Refuse rather than return a zero that reads as a measurement.
    if (0..k).any(|i| m[i][i] <= 0.0) {
        return None;
    }
    // Scale each row by its diagonal so the pivot ratio compares like with like;
    // the columns are counts with wildly different units (calls against millions
    // of items) and an unscaled pivot ratio would only measure that.
    let scale: Vec<f64> = (0..k).map(|i| m[i][i].sqrt()).collect();
    for i in 0..k {
        for j in 0..k {
            m[i][j] /= scale[i] * scale[j];
        }
        m[i][k] /= scale[i];
    }

    let mut max_pivot: f64 = 0.0;
    let mut min_pivot = f64::INFINITY;
    for col in 0..k {
        let (piv_row, piv) = (col..k)
            .map(|r| (r, m[r][col].abs()))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;
        if piv == 0.0 {
            return None;
        }
        m.swap(col, piv_row);
        max_pivot = max_pivot.max(piv);
        min_pivot = min_pivot.min(piv);
        for r in (col + 1)..k {
            let f = m[r][col] / m[col][col];
            if f == 0.0 {
                continue;
            }
            let (above, below) = m.split_at_mut(r);
            let pivot_row = &above[col];
            let row = &mut below[0];
            for (dst, src) in row[col..=k].iter_mut().zip(&pivot_row[col..=k]) {
                *dst -= f * src;
            }
        }
    }
    if max_pivot <= 0.0 || min_pivot / max_pivot < MIN_PIVOT_RATIO {
        return None;
    }

    let mut beta = vec![0.0f64; k];
    for i in (0..k).rev() {
        let mut acc = m[i][k];
        for j in (i + 1)..k {
            acc -= m[i][j] * beta[j];
        }
        beta[i] = acc / m[i][i];
    }
    // Undo the row scaling applied above.
    for i in 0..k {
        beta[i] /= scale[i];
    }
    Some(beta)
}

/// A span opened but not yet closed.
struct OpenSpan {
    name: String,
    start_ns: u64,
    child_ns: u64,
    self_ticks: u64,
    subtree_ticks: u64,
    self_charge_calls: u64,
    self_items: u64,
    ticks_by_charge: HashMap<String, (u64, u64)>,
    /// Items reported by each charge point during *this* occurrence. The
    /// aggregate in `ticks_by_charge` cannot substitute: separating two charge
    /// points' costs needs their counts to vary against each other across
    /// occurrences, which only per-occurrence figures show.
    items_by_charge: HashMap<String, u64>,
}

/// Build the span tree from one or more traces and aggregate it by span path.
///
/// Each trace gets a fresh stack: slices never nest across files. Events are
/// consumed in file order, which is emission order — timestamps can tie at
/// clock granularity, so sorting by them could invert a begin/end pair.
pub fn analyze_spans(traces: &[Vec<CalibrationEvent>]) -> SpanReport {
    let mut report = SpanReport::default();
    let mut by_path: HashMap<Vec<String>, SpanStats> = HashMap::new();
    let mut next_ordinal = 0usize;

    for (trace_idx, trace) in traces.iter().enumerate() {
        let mut stack: Vec<OpenSpan> = Vec::new();
        let last_ts = trace.last().map(|e| e.timestamp_ns).unwrap_or(0);

        for ev in trace {
            match ev.kind {
                EventKind::Instant => match stack.last_mut() {
                    Some(top) => {
                        top.self_ticks += ev.tick_amount;
                        top.subtree_ticks += ev.tick_amount;
                        top.self_charge_calls += 1;
                        top.self_items += ev.items;
                        let slot = top.ticks_by_charge.entry(ev.name.clone()).or_default();
                        slot.0 += ev.tick_amount;
                        slot.1 += 1;
                        *top.items_by_charge.entry(ev.name.clone()).or_default() += ev.items;
                    }
                    None => report.unattributed_ticks += ev.tick_amount,
                },
                EventKind::SliceBegin => {
                    stack.push(OpenSpan {
                        name: ev.name.clone(),
                        start_ns: ev.timestamp_ns,
                        child_ns: 0,
                        self_ticks: 0,
                        subtree_ticks: 0,
                        self_charge_calls: 0,
                        self_items: 0,
                        ticks_by_charge: HashMap::new(),
                        items_by_charge: HashMap::new(),
                    });
                    // Reserve the ordinal on entry, so the report lists a parent
                    // before its children even though spans close innermost-first.
                    let path: Vec<String> = stack.iter().map(|o| o.name.clone()).collect();
                    by_path.entry(path.clone()).or_insert_with(|| {
                        let ord = next_ordinal;
                        next_ordinal += 1;
                        SpanStats {
                            path,
                            first_seen: ord,
                            calls: 0,
                            total_ns: 0,
                            child_ns: 0,
                            self_ticks: 0,
                            subtree_ticks: 0,
                            samples: Vec::new(),
                            work_samples: Vec::new(),
                            self_charge_calls: 0,
                            self_items: 0,
                            ticks_by_charge: HashMap::new(),
                            per_trace: Vec::new(),
                        }
                    });
                }
                EventKind::SliceEnd => {
                    // The name on the closing boundary must match the innermost
                    // open span. A mismatch means the writer's nesting broke;
                    // record it and drop the event rather than closing the wrong
                    // region and silently mis-attributing everything after it.
                    match stack.last() {
                        Some(top) if top.name == ev.name => {
                            let closed = stack.pop().expect("checked non-empty");
                            close_span(
                                &mut stack,
                                &mut by_path,
                                closed,
                                ev.timestamp_ns,
                                &mut report,
                                trace_idx,
                            );
                        }
                        _ => report.unmatched_ends += 1,
                    }
                }
            }
        }

        // A trace can end mid-span (the solver was killed, or the writer was
        // flushed inside a region). Close what is left at the last timestamp so
        // its time is still attributed, and say how many were affected.
        while let Some(closed) = stack.pop() {
            report.truncated_spans += 1;
            close_span(
                &mut stack,
                &mut by_path,
                closed,
                last_ts,
                &mut report,
                trace_idx,
            );
        }
    }

    // Order the tree as a depth-first walk: a span follows its parent, and
    // siblings keep the order they were first entered in. Sorting on a span's
    // own `first_seen` alone would not do this — a child discovered late (a
    // conflict only analysed at the third theta level, say) carries a higher
    // ordinal than its parent's later siblings and would be printed under the
    // wrong one.
    let ordinals: HashMap<Vec<String>, usize> = by_path
        .iter()
        .map(|(path, st)| (path.clone(), st.first_seen))
        .collect();
    let mut spans: Vec<SpanStats> = by_path.into_values().filter(|s| s.calls > 0).collect();
    spans.sort_by_cached_key(|s| {
        (1..=s.path.len())
            .map(|n| ordinals.get(&s.path[..n]).copied().unwrap_or(usize::MAX))
            .collect::<Vec<usize>>()
    });
    report.spans = spans;
    report
}

/// Fold a closed span into its aggregate and into its parent's child totals.
fn close_span(
    stack: &mut [OpenSpan],
    by_path: &mut HashMap<Vec<String>, SpanStats>,
    closed: OpenSpan,
    end_ns: u64,
    report: &mut SpanReport,
    trace_idx: usize,
) {
    let duration = end_ns.saturating_sub(closed.start_ns);
    let mut path: Vec<String> = stack.iter().map(|o| o.name.clone()).collect();
    path.push(closed.name.clone());

    let entry = by_path.entry(path).or_insert_with(|| SpanStats {
        path: Vec::new(),
        first_seen: usize::MAX,
        calls: 0,
        total_ns: 0,
        child_ns: 0,
        self_ticks: 0,
        subtree_ticks: 0,
        samples: Vec::new(),
        work_samples: Vec::new(),
        self_charge_calls: 0,
        self_items: 0,
        ticks_by_charge: HashMap::new(),
        per_trace: Vec::new(),
    });
    if entry.path.is_empty() {
        entry.path = stack.iter().map(|o| o.name.clone()).collect();
        entry.path.push(closed.name.clone());
    }
    entry.calls += 1;
    entry.total_ns += duration;
    entry.child_ns += closed.child_ns;
    entry.self_ticks += closed.self_ticks;
    entry.subtree_ticks += closed.subtree_ticks;
    entry
        .samples
        .push((closed.subtree_ticks as f64, duration as f64));
    entry.self_charge_calls += closed.self_charge_calls;
    entry.self_items += closed.self_items;
    // Self time, not total: the charge counts below are this region's own, so
    // regressing them on a duration that includes nested children would price
    // the children's work into this region's constants.
    let mut items_by_point: Vec<(String, f64)> = closed
        .items_by_charge
        .iter()
        .map(|(name, items)| (name.clone(), *items as f64))
        .collect();
    items_by_point.sort_by(|a, b| a.0.cmp(&b.0));
    entry.work_samples.push(WorkSample {
        calls: closed.self_charge_calls as f64,
        items: closed.self_items as f64,
        self_ns: duration.saturating_sub(closed.child_ns) as f64,
        items_by_point,
    });
    for (charge, (amount, count)) in closed.ticks_by_charge {
        let slot = entry.ticks_by_charge.entry(charge).or_default();
        slot.0 += amount;
        slot.1 += count;
    }
    if entry.per_trace.len() <= trace_idx {
        entry.per_trace.resize(trace_idx + 1, (0, 0));
    }
    let slot = &mut entry.per_trace[trace_idx];
    slot.0 += duration.saturating_sub(closed.child_ns);
    slot.1 += closed.self_ticks;

    match stack.last_mut() {
        Some(parent) => {
            parent.child_ns += duration;
            parent.subtree_ticks += closed.subtree_ticks;
        }
        // An outermost span: its duration is the traced region's wall time.
        None => report.root_ns += duration,
    }
}

// ── Report printer ────────────────────────────────────────────────────────────

fn print_report(report: &CalibrationReport) {
    println!(
        "{:<24} {:>7} {:>14} {:>16} {:>7}  Status",
        "Charge Point", "Count", "Total Ticks", "Total Time(ms)", "R²"
    );
    println!("{}", "-".repeat(80));

    for s in &report.charge_points {
        let ms = s.total_time_ns as f64 / 1_000_000.0;
        let status = if s.ok { "OK" } else { "WARN" };
        println!(
            "{:<24} {:>7} {:>14} {:>16.3} {:>7.4}  {}",
            s.name, s.count, s.total_ticks, ms, s.r_squared, status
        );
    }

    let any_warn = report.charge_points.iter().any(|s| !s.ok);
    if any_warn {
        println!(
            "\nWARN: one or more charge points have R² < {:.2}",
            report.threshold
        );
    } else {
        println!("\nAll charge points OK (R² ≥ {:.2})", report.threshold);
    }
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

/// Print the span tree, then the gap summary.
///
/// `gap_threshold` is the fraction of traced wall time that may go uncharged
/// before the run is flagged; `min_gap_ms` suppresses gaps too small to chase.
fn print_span_report(
    report: &SpanReport,
    gap_threshold: f64,
    min_gap_ms: f64,
    rate_threshold: f64,
) {
    println!("\n\nSpan coverage — where the traced wall time went");
    println!("{}", "-".repeat(96));

    if report.spans.is_empty() {
        println!(
            "No duration slices in the trace. Coverage analysis needs `trace_scope!`\n\
             regions in the solver; charge instants alone have no width to compare."
        );
        return;
    }

    println!(
        "{:<40} {:>7} {:>12} {:>12} {:>14} {:>9} {:>7} {:>6}",
        "Span", "Calls", "Total(ms)", "Self(ms)", "Self ticks", "ns/tick", "R²", "workCV"
    );

    let global_rate = report.global_ns_per_tick();
    for st in &report.spans {
        let indent = "  ".repeat(st.depth());
        let label = format!("{indent}{}", st.name());
        let rate = if st.self_ticks > 0 {
            format!("{:.3}", st.self_ns() as f64 / st.self_ticks as f64)
        } else {
            // No charge here at all: there is no rate to report, only a gap.
            String::from("GAP")
        };
        let fit = match st.tick_fit() {
            Some((_, r2)) => format!("{r2:.4}"),
            // Distinguish "the work per call is constant, so there is nothing to
            // fit" from "not fitted" — otherwise a region with a perfectly good
            // charge formula reads the same as one that was never measured, and
            // a reader chasing a low R² goes looking for a term that is not
            // missing.
            None if st.self_ticks > 0 && st.fit_is_meaningful() && !st.tick_regressor_varies() => {
                String::from("const")
            }
            None => String::new(),
        };
        // How much the per-occurrence charge varies. Without it a low R² is
        // unreadable: it means "formula missing a term" only when the regressor
        // actually moved, and the two cases want opposite responses.
        let cv = match st.tick_regressor_cv() {
            Some(cv) if st.self_ticks > 0 => format!("{:.1}%", 100.0 * cv),
            _ => String::new(),
        };
        println!(
            "{:<40} {:>7} {:>12.3} {:>12.3} {:>14} {:>9} {:>7} {:>6}",
            truncate(&label, 40),
            st.calls,
            ms(st.total_ns),
            ms(st.self_ns()),
            st.self_ticks,
            rate,
            fit,
            cv,
        );
    }

    // ── Summary ──
    let root = report.root_ns;
    let charged = report.charged_ns();
    let gap = report.gap_ns();
    println!("\nTraced wall time (outermost spans): {:.3} ms", ms(root));
    println!(
        "  charged   {:>12.3} ms  ({:>5.1}%)  in regions that charge ticks",
        ms(charged),
        100.0 * charged as f64 / root.max(1) as f64,
    );
    println!(
        "  GAP       {:>12.3} ms  ({:>5.1}%)  in regions that charge nothing",
        ms(gap),
        100.0 * gap as f64 / root.max(1) as f64,
    );
    if global_rate > 0.0 {
        println!("  charged regions average {global_rate:.3} ns/tick");
        println!(
            "  R² fits each region's duration against the ticks charged in it, across its\n\
             \x20 occurrences. High R² with an off-average ns/tick means the charge formula has\n\
             \x20 the right shape and a mis-scaled constant; low R² means it is missing a term.\n\
             \x20 Read it against workCV, the relative spread of the per-occurrence charge: a low\n\
             \x20 R² is only evidence of a missing term when the regressor actually moved. Below\n\
             \x20 a 1% spread the charge is near-constant, the fit measures the timer, and the\n\
             \x20 R² column reads `const` instead."
        );
    }
    if report.unattributed_ticks > 0 {
        println!(
            "  note: {} ticks were charged outside any span (region unknown)",
            report.unattributed_ticks
        );
    }
    if report.truncated_spans > 0 {
        println!(
            "  note: {} span(s) were still open when the trace ended; closed at the last event",
            report.truncated_spans
        );
    }
    if report.unmatched_ends > 0 {
        println!(
            "  WARNING: {} unmatched slice-end event(s) — the tree above is unreliable",
            report.unmatched_ends
        );
    }

    let fitted: Vec<(&SpanStats, WorkFit)> = report
        .spans
        .iter()
        .filter_map(|s| s.work_fit().map(|f| (s, f)))
        .collect();
    if !fitted.is_empty() {
        println!(
            "\nMeasured cost of reported work — regression of self time on the counts\n\
             the charge points reported, independent of the current constants:"
        );
        println!(
            "  {:<28} {:>12} {:>12} {:>8}  charge points",
            "Region", "ns/call", "ns/item", "R²"
        );
        for (st, fit) in fitted {
            let single = fit.per_point_ns.len() == 1;
            // A negative per-item cost is not a small number, it is an
            // impossible one: no count saves time by being larger. It means the
            // joint fit put its weight on a difference between charge points
            // that nearly move together, and cleared the conditioning guard
            // only narrowly. One negative coefficient condemns the whole split
            // rather than its own term alone — the other costs come out of the
            // same solve, balanced against it.
            let identified = fit.per_point_ns.iter().all(|(_, ns)| *ns >= 0.0);
            println!(
                "  {:<28} {:>12.2} {:>12.3} {:>8.4}  {}",
                st.name(),
                fit.per_call_ns,
                fit.per_item_ns,
                fit.r_squared,
                if single {
                    fit.per_point_ns[0].0.clone()
                } else if identified {
                    format!("{} charge points, fitted below", fit.per_point_ns.len())
                } else {
                    format!(
                        "{} charge points, split NOT identified",
                        fit.per_point_ns.len()
                    )
                }
            );
            // Each charge point's own ns/item, which is the number its constant
            // should equal. Printed only where there is more than one, since with
            // one it is the pooled figure already in the row above.
            if !single {
                for (name, ns) in &fit.per_point_ns {
                    println!(
                        "  {:<28} {:>12} {:>12.3}{}",
                        format!("    {name}"),
                        "",
                        ns,
                        if identified { "" } else { "  ?" }
                    );
                }
            }
        }
        println!(
            "  ns/item is the cost of one item the charge point reported, so it is\n\
             \x20   what that point's ALPHA should equal at 1 tick ≈ 1 ns; ns/call is\n\
             \x20   the region's fixed cost per entry and tracks BETA.\n\
             \x20 A region's charge points are fitted jointly, each item count its own\n\
             \x20   regressor, so a region mixing several still yields one constant per\n\
             \x20   point rather than a blend. That needs their counts to move against\n\
             \x20   each other across occurrences: where they do not, the split is not\n\
             \x20   determined and the region is withheld from this table entirely\n\
             \x20   rather than shown with a confident arbitrary one.\n\
             \x20 A split marked NOT identified returned a negative cost for one of its\n\
             \x20   points, which no amount of work can have. Its counts move together\n\
             \x20   too closely for the guard to have caught; read none of that region's\n\
             \x20   per-point figures, not merely the negative one.\n\
             \x20 A negative ns/call means the fixed cost is not separately identified —\n\
             \x20   usually the call count barely varies across occurrences. The ns/item\n\
             \x20   figures are still usable; the ns/call one is not."
        );

        // Regions that report work but whose split is not determined. Listing
        // them matters: they used to appear above with a pooled `ns/item` that
        // fitted no constant, and dropping them silently would read as the tool
        // losing regions rather than declining to invent a number.
        let withheld: Vec<&SpanStats> = report
            .spans
            .iter()
            .filter(|s| {
                s.self_items > 0
                    && s.work_samples.len() >= 3
                    && s.fit_is_meaningful()
                    && s.work_fit().is_none()
            })
            .collect();
        if !withheld.is_empty() {
            println!(
                "  Not fitted — these report work, but their charge points' counts move\n\
                 \x20 together across every occurrence, so only a combination of their\n\
                 \x20 costs is determined. Separate them by finding a workload that\n\
                 \x20 drives one to zero, or by giving them their own regions:"
            );
            for st in withheld {
                let mut names: Vec<&str> = st.ticks_by_charge.keys().map(|n| n.as_str()).collect();
                names.sort_unstable();
                println!(
                    "  {:<28} {}",
                    format!("    {}", st.name()),
                    names.join(", ")
                );
            }
        }
    }

    let mixed: Vec<&SpanStats> = report
        .spans
        .iter()
        .filter(|s| s.ticks_by_charge.len() > 1)
        .collect();
    if !mixed.is_empty() {
        println!(
            "\nRegions mixing charge points — their ns/tick is a blend of several\n\
             constants; the table above fits each one separately:"
        );
        for st in mixed {
            let mut parts: Vec<(&String, &(u64, u64))> = st.ticks_by_charge.iter().collect();
            parts.sort_by_key(|(name, v)| (std::cmp::Reverse(v.0), (*name).clone()));
            println!("  {} ({:.3} ms self)", st.name(), st.self_ns() as f64 / 1e6);
            for (name, (amount, count)) in parts {
                println!(
                    "      {:<26} {:>5.1}%  ticks {:>14}  calls {:>12}  mean {:>9.2}",
                    name,
                    100.0 * *amount as f64 / st.self_ticks.max(1) as f64,
                    amount,
                    count,
                    *amount as f64 / (*count).max(1) as f64,
                );
            }
        }
    }

    let findings = report.rate_findings(rate_threshold, (min_gap_ms * 1e6) as u64);
    if !findings.is_empty() {
        println!(
            "\nRegions whose measured rate departs from the model — the number the\n\
             constants are fitted to, checked against the average rather than printed:"
        );
        println!(
            "  {:<32} {:>10} {:>10} {:>9}  finding",
            "Region", "self(ms)", "ns/tick", "vs avg"
        );
        let traces = report.trace_count();
        for (st, finding, off) in &findings {
            // Every finding carries its per-trace breakdown, not just the
            // dispersed ones. A level verdict is the merged rate, which is one
            // number over every trace's self time and so belongs to whichever
            // instance holds the region's mass: `MISPRICED` next to a per-trace
            // list reading `0.86 / 2.34` says at a glance that the constant is
            // right where it was fitted, which the verdict alone denies. Where
            // fewer traces timed the region than the report has, that is said
            // instead — the merged rate then describes those instances and not
            // the corpus, and the dispersion check had nothing to compare.
            let rates = report.normalized_trace_rates(st, (min_gap_ms * 1e6) as u64);
            let detail = if rates.len() >= 2 {
                let each: Vec<String> = rates.iter().map(|(_, r)| format!("{r:.2}")).collect();
                format!(
                    "{}  vs each trace's own average: {}",
                    finding.label(),
                    each.join(" / ")
                )
            } else if traces > 1 {
                format!(
                    "{}  on {} of {} traces; the rest spend too little here to time",
                    finding.label(),
                    rates.len(),
                    traces
                )
            } else {
                finding.label().to_string()
            };
            println!(
                "  {:<32} {:>10.3} {:>10.3} {:>8.1}x  {}",
                truncate(st.name(), 32),
                ms(st.self_ns()),
                st.ns_per_tick().unwrap_or(0.0),
                off,
                detail,
            );
        }
        println!(
            "  MISPRICED is a scale error: the formula may track the region's work\n\
             \x20  perfectly and still be priced {rate_threshold:.1}x off. R² will not show it.\n\
             \x20 UNBILLED? means check that the charges reach the solve's counter at all\n\
             \x20  before re-scaling anything — a discarded `TickCounter` still emits its\n\
             \x20  trace events, so coverage counts the region as charged and reports no gap.\n\
             \x20 DISPERSED is one region priced differently by different workloads, after\n\
             \x20  dividing out each trace's own average — instances differ in absolute\n\
             \x20  ns/tick for reasons no cost model expresses, and that offset moves every\n\
             \x20  region together. What is left is a region moving against its own run.\n\
             \x20  Look for a term one workload switches off: that identifies a split\n\
             \x20  exactly, where a single trace can only fit the blend."
        );
    }

    let gaps = report.gaps();
    let shown: Vec<_> = gaps
        .iter()
        .filter(|s| ms(s.self_ns()) >= min_gap_ms)
        .take(15)
        .collect();
    if !shown.is_empty() {
        println!("\nLargest uncharged regions (self time, at least {min_gap_ms} ms):");
        for st in shown {
            println!(
                "  {:>10.3} ms  ({:>5.1}%)  {}",
                ms(st.self_ns()),
                100.0 * st.self_ns() as f64 / root.max(1) as f64,
                st.path.join("/"),
            );
        }
    }

    if report.gap_fraction() > gap_threshold {
        println!(
            "\nWARN: {:.1}% of traced wall time is charged no ticks (threshold {:.1}%). \
             Tick totals will drift from wall time by roughly this much regardless of \
             how well the existing charge points correlate.",
            100.0 * report.gap_fraction(),
            100.0 * gap_threshold,
        );
    } else {
        println!(
            "\nCoverage OK: uncharged wall time {:.1}% within threshold {:.1}%",
            100.0 * report.gap_fraction(),
            100.0 * gap_threshold,
        );
    }

    // Coverage and rate are independent verdicts: a solve can charge for all of
    // its wall time and still price it wrongly, which is exactly the state the
    // 2026-09-08 profile was in when it reported `Coverage OK`.
    let judged = report
        .spans
        .iter()
        .filter(|s| s.self_ticks > 0 && s.self_ns() >= (min_gap_ms * 1e6) as u64)
        .count();
    if findings.is_empty() {
        println!(
            "Rate OK: {judged} region(s) over {min_gap_ms} ms priced within {rate_threshold:.1}x \
             of {:.3} ns/tick",
            report.global_ns_per_tick(),
        );
    } else {
        println!(
            "WARN: {} of {judged} region(s) over {min_gap_ms} ms are priced more than \
             {rate_threshold:.1}x off {:.3} ns/tick, or disagree across traces by more.",
            findings.len(),
            report.global_ns_per_tick(),
        );
    }
}

/// Print the per-instance wall time the trace does *not* cover: everything
/// outside the outermost span (parsing, model building, teardown).
fn print_process_coverage(rows: &[(String, u64, u64)], spans: &SpanReport, spread_threshold: f64) {
    if rows.is_empty() {
        return;
    }
    println!("\n\nProcess coverage — wall time outside the traced region");
    println!("{}", "-".repeat(96));
    println!(
        "{:<32} {:>13} {:>13} {:>13} {:>14} {:>9}",
        "Instance", "Process(ms)", "Traced(ms)", "Untraced(ms)", "Ticks", "ns/tick"
    );
    let mut rates: Vec<f64> = Vec::new();
    for (idx, (name, process_ns, traced_ns)) in rows.iter().enumerate() {
        let (_, ticks) = spans.trace_charged(idx);
        let rate = spans.trace_ns_per_tick(idx);
        if let Some(r) = rate {
            rates.push(r);
        }
        println!(
            "{:<32} {:>13.3} {:>13.3} {:>13.3} {:>14} {:>9}",
            truncate(name, 32),
            ms(*process_ns),
            ms(*traced_ns),
            ms(process_ns.saturating_sub(*traced_ns)),
            ticks,
            rate.map_or_else(|| "—".to_string(), |r| format!("{r:.3}")),
        );
    }

    // The standing question about the budget, and the only one that decides
    // whether the cost model is good enough: does a tick buy the same work
    // everywhere? A budget is a promise about how much work it authorizes, and
    // that promise is worth exactly the agreement of this column. Individual
    // constants can be several times off — and several are — without costing
    // anything as long as the errors do not pull different instances apart.
    let (Some(lo), Some(hi)) = (
        rates.iter().copied().reduce(f64::min),
        rates.iter().copied().reduce(f64::max),
    ) else {
        return;
    };
    if lo <= 0.0 || rates.len() < 2 {
        return;
    }
    let spread = hi / lo;
    println!(
        "\n  A tick budget authorizes the same work on two instances only so far as\n\
         \x20 their ns/tick agree. Here the same budget buys {spread:.1}x more work on one\n\
         \x20 than another ({lo:.3} to {hi:.3} ns/tick). Uncharged wall time, reported\n\
         \x20 above, pulls them apart further and independently."
    );
    if spread > spread_threshold {
        println!(
            "WARN: ns/tick varies {spread:.1}x across instances (threshold {spread_threshold:.1}x) \
             — the budget is a poor proxy for run time on this corpus."
        );
    }
}

/// Right-trim a label to `width`, marking the cut so a truncated span path is
/// never mistaken for a shorter one.
fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let keep: String = s.chars().take(width.saturating_sub(1)).collect();
    format!("{keep}…")
}

// ── CLI / main ────────────────────────────────────────────────────────────────

fn usage() {
    eprintln!(
        "Usage: vac-calibrate [--binary <path>] [--threshold <f64>] \
         [--gap-threshold <f64>] [--min-gap-ms <f64>] [--rate-threshold <f64>] \
         <instances...>"
    );
    eprintln!("  --binary <path>       Path to vac-lp binary [default: vac-lp]");
    eprintln!("  --threshold <f>       R² threshold for WARN status [default: 0.85]");
    eprintln!(
        "  --gap-threshold <f>   Fraction of traced wall time allowed to charge no\n\
         \x20                       ticks before WARN [default: 0.10]"
    );
    eprintln!(
        "  --min-gap-ms <f>      Hide uncharged regions below this self time\n\
         \x20                       [default: 1.0]"
    );
    eprintln!(
        "  --rate-threshold <f>  Factor a region's ns/tick may depart from the\n\
         \x20                       average, or disagree across traces, before WARN\n\
         \x20                       [default: 3.0]"
    );
    eprintln!(
        "  --solver-arg <arg>    Extra argument for vac-lp (repeatable), e.g.\n\
         \x20                       --solver-arg --clamp --solver-arg --budget=1e9"
    );
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let mut binary = String::from("vac-lp");
    let mut threshold = 0.85f64;
    let mut gap_threshold = 0.10f64;
    let mut min_gap_ms = 1.0f64;
    let mut rate_threshold = 3.0f64;
    let mut solver_args: Vec<String> = Vec::new();
    let mut instances: Vec<PathBuf> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--binary" => {
                binary = args.next().unwrap_or_else(|| {
                    eprintln!("--binary requires a value");
                    std::process::exit(1);
                });
            }
            "--threshold" => {
                let s = args.next().unwrap_or_else(|| {
                    eprintln!("--threshold requires a value");
                    std::process::exit(1);
                });
                threshold = s.parse().unwrap_or_else(|_| {
                    eprintln!("--threshold must be a float");
                    std::process::exit(1);
                });
            }
            "--gap-threshold" => {
                let v = args.next().unwrap_or_else(|| {
                    eprintln!("--gap-threshold requires a value");
                    std::process::exit(1);
                });
                gap_threshold = v.parse().unwrap_or_else(|_| {
                    eprintln!("--gap-threshold must be a float");
                    std::process::exit(1);
                });
            }
            "--min-gap-ms" => {
                let v = args.next().unwrap_or_else(|| {
                    eprintln!("--min-gap-ms requires a value");
                    std::process::exit(1);
                });
                min_gap_ms = v.parse().unwrap_or_else(|_| {
                    eprintln!("--min-gap-ms must be a float");
                    std::process::exit(1);
                });
            }
            "--rate-threshold" => {
                let v = args.next().unwrap_or_else(|| {
                    eprintln!("--rate-threshold requires a value");
                    std::process::exit(1);
                });
                rate_threshold = v.parse().unwrap_or_else(|_| {
                    eprintln!("--rate-threshold must be a float");
                    std::process::exit(1);
                });
            }
            "--solver-arg" => {
                solver_args.push(args.next().unwrap_or_else(|| {
                    eprintln!("--solver-arg requires a value");
                    std::process::exit(1);
                }));
            }
            "--help" | "-h" => {
                usage();
                return;
            }
            path => instances.push(PathBuf::from(path)),
        }
    }

    if instances.is_empty() {
        eprintln!("No instances specified.");
        usage();
        std::process::exit(1);
    }

    // Say which binary this is before spending minutes measuring it. The two
    // scalar backends produce different trajectories, different tick counts and
    // different rates from the same source, and nothing about a path says which
    // one built it — a `--no-default-features` build in a shared target
    // directory has repeatedly been profiled by mistake and read as a result.
    match Command::new(&binary).arg("--version").output() {
        Ok(out) if out.status.success() => {
            print!("Calibrating {}", String::from_utf8_lossy(&out.stdout));
        }
        _ => println!(
            "Calibrating {} (backend unknown: it does not answer --version)",
            binary
        ),
    }

    let tmp_dir = std::env::temp_dir();
    // One entry per instance: the traces stay separate so slice nesting and
    // wall-time deltas are never computed across two different clocks.
    let mut traces: Vec<Vec<CalibrationEvent>> = Vec::new();
    // (instance, process wall time, traced wall time) for the process-coverage table.
    let mut process_rows: Vec<(String, u64, u64)> = Vec::new();

    for instance in &instances {
        let trace_path = tmp_dir.join(format!(
            "vac_calibrate_{}.pftrace",
            instance
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("trace")
        ));

        // Run vac-lp with tracing. The process wall time brackets everything the
        // trace cannot see (argument parsing, LP reading, model building,
        // teardown), which the trace's own clock starts too late to measure.
        let started = Instant::now();
        let status = Command::new(&binary)
            .args(["--trace", trace_path.to_str().unwrap()])
            .args(&solver_args)
            .arg(instance)
            .status();
        let process_ns = started.elapsed().as_nanos() as u64;

        match status {
            Ok(s) if s.success() => {}
            Ok(s) => {
                eprintln!("vac-lp exited with {} on {}", s, instance.display());
                continue;
            }
            Err(e) => {
                eprintln!("Failed to run vac-lp on {}: {}", instance.display(), e);
                continue;
            }
        }

        match std::fs::read(&trace_path) {
            Ok(bytes) => {
                let events = parse_pftrace(&bytes);
                eprintln!("{}: {} events", instance.display(), events.len());
                let traced_ns = analyze_spans(std::slice::from_ref(&events)).root_ns;
                // The file name, not the whole path: the table has one row per
                // instance, and long shared directory prefixes are what would
                // get truncated away, leaving the rows indistinguishable.
                let label = instance
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| instance.display().to_string());
                process_rows.push((label, process_ns, traced_ns));
                traces.push(events);
                let _ = std::fs::remove_file(&trace_path);
            }
            Err(e) => {
                eprintln!("Could not read trace {}: {}", trace_path.display(), e);
            }
        }
    }

    if traces.iter().all(Vec::is_empty) {
        eprintln!("No events collected. Run vac-lp with --trace to enable tracing.");
        std::process::exit(1);
    }

    let report = calibrate_traces(&traces, threshold);
    print_report(&report);

    let spans = analyze_spans(&traces);
    print_span_report(&spans, gap_threshold, min_gap_ms, rate_threshold);
    print_process_coverage(&process_rows, &spans, rate_threshold);
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── pftrace encoding helpers (mirror of trace.rs, for test data) ──────────

    fn write_varint_t(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn write_tag_t(out: &mut Vec<u8>, field: u32, wire_type: u8) {
        write_varint_t(out, ((field as u64) << 3) | (wire_type as u64));
    }
    fn write_uint64_t(out: &mut Vec<u8>, field: u32, v: u64) {
        write_tag_t(out, field, 0);
        write_varint_t(out, v);
    }
    fn write_uint32_t(out: &mut Vec<u8>, field: u32, v: u32) {
        write_uint64_t(out, field, v as u64);
    }
    fn write_bytes_t(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        write_tag_t(out, field, 2);
        write_varint_t(out, data.len() as u64);
        out.extend_from_slice(data);
    }
    fn write_string_t(out: &mut Vec<u8>, field: u32, s: &str) {
        write_bytes_t(out, field, s.as_bytes());
    }

    const TRACK_UUID: u64 = 0x7661_636c_7000_0001;

    fn type_of(kind: EventKind) -> u32 {
        match kind {
            EventKind::SliceBegin => 1,
            EventKind::SliceEnd => 2,
            EventKind::Instant => 3,
        }
    }

    /// Build a pftrace from `(kind, name, timestamp, tick_amount)` tuples.
    fn make_pftrace_kinds(events: &[(EventKind, &str, u64, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        // track descriptor packet
        let mut pkt = Vec::new();
        write_uint32_t(&mut pkt, 10, 1);
        let mut td = Vec::new();
        write_uint64_t(&mut td, 1, TRACK_UUID);
        write_string_t(&mut td, 4, "VAC-LP");
        write_bytes_t(&mut pkt, 60, &td);
        write_bytes_t(&mut out, 1, &pkt);

        for &(kind, name, ts, tick_amount) in events {
            let mut pkt = Vec::new();
            write_uint64_t(&mut pkt, 8, ts);
            write_uint32_t(&mut pkt, 10, 1);
            let mut te = Vec::new();
            write_uint32_t(&mut te, 9, type_of(kind));
            write_uint64_t(&mut te, 11, TRACK_UUID);
            write_string_t(&mut te, 23, name);
            let mut da1 = Vec::new();
            write_string_t(&mut da1, 6, "tick_amount");
            write_uint64_t(&mut da1, 4, tick_amount);
            write_bytes_t(&mut te, 4, &da1);
            let mut da2 = Vec::new();
            write_string_t(&mut da2, 6, "tick_total");
            write_uint64_t(&mut da2, 4, tick_amount * 10); // dummy total
            write_bytes_t(&mut te, 4, &da2);
            write_bytes_t(&mut pkt, 11, &te);
            write_bytes_t(&mut out, 1, &pkt);
        }
        out
    }

    fn make_pftrace(events: &[(&str, u64, u64)]) -> Vec<u8> {
        let kinds: Vec<(EventKind, &str, u64, u64)> = events
            .iter()
            .map(|&(n, ts, amt)| (EventKind::Instant, n, ts, amt))
            .collect();
        make_pftrace_kinds(&kinds)
    }

    fn instant(name: &str, ts: u64, ticks: u64) -> CalibrationEvent {
        CalibrationEvent {
            kind: EventKind::Instant,
            name: name.into(),
            timestamp_ns: ts,
            tick_amount: ticks,
            items: 0,
        }
    }

    fn work(name: &str, ts: u64, ticks: u64, items: u64) -> CalibrationEvent {
        CalibrationEvent {
            kind: EventKind::Instant,
            name: name.into(),
            timestamp_ns: ts,
            tick_amount: ticks,
            items,
        }
    }

    fn begin(name: &str, ts: u64) -> CalibrationEvent {
        CalibrationEvent {
            kind: EventKind::SliceBegin,
            name: name.into(),
            timestamp_ns: ts,
            tick_amount: 0,
            items: 0,
        }
    }

    fn end(name: &str, ts: u64) -> CalibrationEvent {
        CalibrationEvent {
            kind: EventKind::SliceEnd,
            name: name.into(),
            timestamp_ns: ts,
            tick_amount: 0,
            items: 0,
        }
    }

    fn span<'a>(report: &'a SpanReport, path: &[&str]) -> &'a SpanStats {
        report
            .spans
            .iter()
            .find(|s| s.path == path)
            .unwrap_or_else(|| panic!("no span at {path:?}"))
    }

    // ── parse_pftrace ─────────────────────────────────────────────────────────

    #[test]
    fn parse_empty_trace_returns_no_events() {
        let data = make_pftrace(&[]);
        let events = parse_pftrace(&data);
        assert_eq!(events.len(), 0);
    }

    #[test]
    fn parse_single_event_fields() {
        let data = make_pftrace(&[("knapsack_sort", 1_000_000, 42)]);
        let events = parse_pftrace(&data);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].name, "knapsack_sort");
        assert_eq!(events[0].timestamp_ns, 1_000_000);
        assert_eq!(events[0].tick_amount, 42);
    }

    #[test]
    fn parse_multiple_events_in_order() {
        let raw = &[
            ("knapsack_sort", 1_000, 10),
            ("constraint_prop", 2_000, 20),
            ("knapsack_sort", 3_000, 30),
        ];
        let data = make_pftrace(raw);
        let events = parse_pftrace(&data);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].name, "knapsack_sort");
        assert_eq!(events[1].name, "constraint_prop");
        assert_eq!(events[2].tick_amount, 30);
    }

    // ── linear_regression ─────────────────────────────────────────────────────

    #[test]
    fn regression_perfect_linear_fit() {
        let pairs: Vec<(f64, f64)> = (1..=4).map(|x| (x as f64, 2.0 * x as f64 + 1.0)).collect();
        let (slope, _intercept, r2) = linear_regression(&pairs);
        assert!((slope - 2.0).abs() < 1e-9, "slope={slope}");
        assert!((r2 - 1.0).abs() < 1e-9, "r2={r2}");
    }

    #[test]
    fn regression_no_correlation() {
        let pairs: Vec<(f64, f64)> = (1..=4).map(|x| (x as f64, 5.0)).collect();
        let (_slope, _intercept, r2) = linear_regression(&pairs);
        assert!(r2.abs() < 1e-9, "r2={r2}");
    }

    #[test]
    fn regression_single_pair_returns_zero_r2() {
        let pairs = vec![(1.0f64, 2.0f64)];
        let (_, _, r2) = linear_regression(&pairs);
        assert_eq!(r2, 0.0);
    }

    // ── calibrate ─────────────────────────────────────────────────────────────

    #[test]
    fn calibrate_groups_by_charge_point() {
        let events = vec![
            instant("knapsack_sort", 1_000, 10),
            instant("constraint_prop", 2_000, 20),
            instant("knapsack_sort", 3_000, 10),
            instant("constraint_prop", 4_000, 20),
            instant("knapsack_sort", 5_000, 10),
            instant("constraint_prop", 6_000, 20),
            instant("knapsack_sort", 7_000, 10),
            instant("constraint_prop", 8_000, 20),
        ];
        let report = calibrate(&events, 0.85);
        assert_eq!(report.charge_points.len(), 2);
        let ks = report
            .charge_points
            .iter()
            .find(|s| s.name == "knapsack_sort")
            .unwrap();
        let cp = report
            .charge_points
            .iter()
            .find(|s| s.name == "constraint_prop")
            .unwrap();
        assert_eq!(ks.count, 4);
        assert_eq!(cp.count, 4);
    }

    #[test]
    fn calibrate_marks_low_r2_as_warn() {
        let times = [100u64, 500, 200, 800, 150, 600];
        let mut events = Vec::new();
        let mut t = 0u64;
        for &dt in &times {
            t += dt;
            // constant ticks, varying wall time → low R²
            events.push(instant("flaky_point", t, 10));
        }
        let report = calibrate(&events, 0.85);
        let stat = &report.charge_points[0];
        assert!(!stat.ok, "low R² should set ok=false");
    }

    // ── parse_pftrace: slice kinds ────────────────────────────────────────────

    #[test]
    fn parse_recovers_slice_begin_and_end() {
        let data = make_pftrace_kinds(&[
            (EventKind::SliceBegin, "solve", 1_000, 0),
            (EventKind::Instant, "ept_apply", 1_500, 7),
            (EventKind::SliceEnd, "solve", 2_000, 0),
        ]);
        let events = parse_pftrace(&data);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].kind, EventKind::SliceBegin);
        assert_eq!(events[0].name, "solve");
        assert_eq!(events[1].kind, EventKind::Instant);
        assert_eq!(events[1].tick_amount, 7);
        assert_eq!(events[2].kind, EventKind::SliceEnd);
    }

    // ── analyze_spans ─────────────────────────────────────────────────────────

    #[test]
    fn self_time_excludes_nested_children() {
        // solve spans 0..1000; child occupies 200..700 (500 ns), leaving 500 ns
        // of self time in solve itself.
        let trace = vec![
            begin("solve", 0),
            begin("child", 200),
            instant("charge", 300, 10),
            end("child", 700),
            end("solve", 1_000),
        ];
        let report = analyze_spans(&[trace]);
        assert_eq!(report.root_ns, 1_000);
        assert_eq!(span(&report, &["solve"]).total_ns, 1_000);
        assert_eq!(span(&report, &["solve"]).self_ns(), 500);
        assert_eq!(span(&report, &["solve", "child"]).self_ns(), 500);
    }

    #[test]
    fn ticks_attribute_to_the_innermost_open_span() {
        let trace = vec![
            begin("solve", 0),
            instant("outer_charge", 100, 3),
            begin("child", 200),
            instant("inner_charge", 300, 10),
            end("child", 700),
            end("solve", 1_000),
        ];
        let report = analyze_spans(&[trace]);
        let solve = span(&report, &["solve"]);
        assert_eq!(solve.self_ticks, 3, "only the charge outside `child`");
        assert_eq!(solve.subtree_ticks, 13, "both charges");
        assert_eq!(span(&report, &["solve", "child"]).self_ticks, 10);
    }

    #[test]
    fn uncharged_self_time_is_reported_as_a_gap() {
        // The user's case: solve takes 5 s, only 3 s of it is under a charge.
        let trace = vec![
            begin("solve", 0),
            begin("charged", 0),
            instant("work", 1_000, 100),
            end("charged", 3_000_000_000),
            begin("silent", 3_000_000_000),
            end("silent", 5_000_000_000),
            end("solve", 5_000_000_000),
        ];
        let report = analyze_spans(&[trace]);
        assert_eq!(report.root_ns, 5_000_000_000);
        assert_eq!(report.charged_ns(), 3_000_000_000);
        assert_eq!(report.gap_ns(), 2_000_000_000);
        assert!((report.gap_fraction() - 0.4).abs() < 1e-9);

        let gaps = report.gaps();
        assert_eq!(gaps[0].path, ["solve", "silent"]);
        assert!(!span(&report, &["solve", "charged"]).is_gap());
    }

    #[test]
    fn repeated_occurrences_of_a_path_accumulate() {
        let trace = vec![
            begin("solve", 0),
            begin("pass", 100),
            end("pass", 200),
            begin("pass", 300),
            end("pass", 700),
            end("solve", 1_000),
        ];
        let report = analyze_spans(&[trace]);
        let pass = span(&report, &["solve", "pass"]);
        assert_eq!(pass.calls, 2);
        assert_eq!(pass.total_ns, 500);
    }

    #[test]
    fn same_name_under_different_parents_stays_separate() {
        let trace = vec![
            begin("solve", 0),
            begin("foic", 0),
            begin("scan", 0),
            end("scan", 100),
            end("foic", 100),
            begin("vac", 100),
            begin("scan", 100),
            end("scan", 400),
            end("vac", 400),
            end("solve", 400),
        ];
        let report = analyze_spans(&[trace]);
        assert_eq!(span(&report, &["solve", "foic", "scan"]).total_ns, 100);
        assert_eq!(span(&report, &["solve", "vac", "scan"]).total_ns, 300);
    }

    #[test]
    fn a_late_discovered_child_still_sorts_under_its_parent() {
        // `b` is only entered on the second `a`, after `c` already exists, so
        // its own first-seen ordinal is higher than `c`'s.
        let trace = vec![
            begin("root", 0),
            begin("a", 0),
            end("a", 10),
            begin("c", 10),
            end("c", 20),
            begin("a", 20),
            begin("b", 20),
            end("b", 30),
            end("a", 30),
            end("root", 40),
        ];
        let report = analyze_spans(&[trace]);
        let names: Vec<&str> = report.spans.iter().map(|s| s.name()).collect();
        assert_eq!(
            names,
            ["root", "a", "b", "c"],
            "b belongs under a, not after c"
        );
    }

    #[test]
    fn parents_are_listed_before_their_children() {
        let trace = vec![
            begin("solve", 0),
            begin("child", 10),
            end("child", 20),
            end("solve", 30),
        ];
        let report = analyze_spans(&[trace]);
        let names: Vec<&str> = report.spans.iter().map(|s| s.name()).collect();
        assert_eq!(
            names,
            ["solve", "child"],
            "report order is a pre-order walk"
        );
    }

    #[test]
    fn unclosed_span_is_closed_at_the_last_event() {
        // The solve was cut short (budget exhausted, kill) inside `pass`.
        let trace = vec![
            begin("solve", 0),
            begin("pass", 100),
            instant("work", 900, 5),
            end("solve", 1_000),
        ];
        let report = analyze_spans(&[trace]);
        // `solve`'s end cannot close `pass`, so it is dropped as unmatched and
        // both spans are closed at the last timestamp.
        assert_eq!(report.unmatched_ends, 1);
        assert_eq!(report.truncated_spans, 2);
        assert_eq!(span(&report, &["solve", "pass"]).total_ns, 900);
        assert_eq!(report.root_ns, 1_000);
    }

    #[test]
    fn ticks_charged_outside_any_span_are_flagged_not_dropped() {
        let trace = vec![
            instant("orphan", 100, 42),
            begin("solve", 200),
            end("solve", 300),
        ];
        let report = analyze_spans(&[trace]);
        assert_eq!(report.unattributed_ticks, 42);
    }

    #[test]
    fn traces_do_not_nest_across_files() {
        // Two runs, each with its own clock starting at 0. Concatenating them
        // into one stack would make the second run's spans children of the first.
        let a = vec![begin("solve", 0), end("solve", 1_000)];
        let b = vec![begin("solve", 0), end("solve", 3_000)];
        let report = analyze_spans(&[a, b]);
        assert_eq!(report.spans.len(), 1);
        let solve = span(&report, &["solve"]);
        assert_eq!(solve.calls, 2);
        assert_eq!(solve.total_ns, 4_000);
        assert_eq!(report.root_ns, 4_000);
    }

    #[test]
    fn empty_trace_has_no_spans_and_no_gap() {
        let report = analyze_spans(&[vec![]]);
        assert!(report.spans.is_empty());
        assert_eq!(report.root_ns, 0);
        assert_eq!(report.gap_fraction(), 0.0);
    }

    #[test]
    fn slice_boundaries_do_not_enter_the_regression() {
        // The slices bracket the charges tightly; if a boundary were treated as
        // an interval start, each charge's wall time would collapse to zero.
        let trace = vec![
            begin("solve", 0),
            instant("work", 1_000, 10),
            instant("work", 3_000, 20),
            end("solve", 3_000),
        ];
        let report = calibrate_traces(&[trace], 0.85);
        let work = report
            .charge_points
            .iter()
            .find(|s| s.name == "work")
            .unwrap();
        assert_eq!(work.count, 2, "slice boundaries are not charge points");
        assert_eq!(work.total_time_ns, 3_000);
        assert_eq!(work.total_ticks, 30);
    }

    #[test]
    fn two_charge_points_in_one_region_are_fitted_to_their_own_costs() {
        // The knapsack shape: a sort charging one quantity and a linear pass
        // charging another, in the same region. Pooling their items fits one
        // number to two costs; regressing on each separately recovers both.
        // Here the sort costs 5 ns/item and the scan 2 ns/item, and the item
        // counts are deliberately not proportional across occurrences — that is
        // the variation the split is identified from.
        let mut trace = vec![begin("solve", 0)];
        let mut t = 0u64;
        // Occurrences are scaled into the tens of microseconds: below ~10 µs
        // apiece the fit is withheld as timer noise, and a test that tripped
        // that would pass for the wrong reason.
        for (sort_items, scan_items) in [
            (10_000u64, 1_000u64),
            (10_000, 90_000),
            (80_000, 5_000),
            (30_000, 30_000),
            (5_000, 100_000),
            (90_000, 10_000),
        ] {
            let dur = 5 * sort_items + 2 * scan_items;
            trace.push(begin("knapsack", t));
            trace.push(work("sort", t + 1, 1, sort_items));
            trace.push(work("scan", t + 2, 1, scan_items));
            t += dur;
            trace.push(end("knapsack", t));
        }
        trace.push(end("solve", t));

        let report = analyze_spans(&[trace]);
        let region = span(&report, &["solve", "knapsack"]);
        let fit = region.work_fit().expect("two counts that move apart");

        let by = |n: &str| {
            fit.per_point_ns
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, v)| *v)
                .expect("charge point fitted")
        };
        assert!((by("sort") - 5.0).abs() < 1e-6, "sort: {}", by("sort"));
        assert!((by("scan") - 2.0).abs() < 1e-6, "scan: {}", by("scan"));
    }

    #[test]
    fn charge_points_whose_counts_move_together_are_withheld_not_split_arbitrarily() {
        // Same two points, but every occurrence reports about twice as many scan
        // items as sort items. Only the combination is determined — 5·n + 2·2n
        // is indistinguishable from 1·n + 4·2n — so any split the solver
        // returned would be an artefact. The region is withheld instead.
        //
        // The ratio is perturbed rather than exact on purpose. Exactly
        // proportional columns make the normal matrix singular and a pivot lands
        // on zero, which any solver notices; real measurements are never that
        // tidy, and it is the *nearly* singular case the conditioning guard has
        // to catch. The jitter here is ~1e-4 of the count, which leaves the
        // system solvable and its answer meaningless.
        let mut trace = vec![begin("solve", 0)];
        let mut t = 0u64;
        for (round, sort_items) in [10_000u64, 25_000, 40_000, 70_000, 90_000, 130_000]
            .into_iter()
            .enumerate()
        {
            let scan_items = 2 * sort_items + round as u64 % 3;
            let dur = 5 * sort_items + 2 * scan_items;
            trace.push(begin("knapsack", t));
            trace.push(work("sort", t + 1, 1, sort_items));
            trace.push(work("scan", t + 2, 1, scan_items));
            t += dur;
            trace.push(end("knapsack", t));
        }
        trace.push(end("solve", t));

        let report = analyze_spans(&[trace]);
        let region = span(&report, &["solve", "knapsack"]);
        assert!(region.work_fit().is_none());
    }

    #[test]
    fn a_region_priced_far_off_the_average_is_flagged() {
        // `fair` carries the run and sets the average at 1 ns/tick. `costly`
        // charges 100 k ticks for 500 us of work — 5 ns each, a scale error
        // that no R² would say a word about, since both charges are constant.
        let trace = vec![
            begin("solve", 0),
            begin("fair", 0),
            instant("a", 1, 100_000_000),
            end("fair", 100_000_000),
            begin("costly", 100_000_000),
            instant("b", 100_000_001, 100_000),
            end("costly", 100_500_000),
            end("solve", 100_500_000),
        ];
        let report = analyze_spans(&[trace]);
        let findings = report.rate_findings(3.0, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].0.name(), "costly");
        assert_eq!(findings[0].1, RateFinding::Mispriced);
    }

    #[test]
    fn a_rate_an_order_out_reads_as_unbilled_rather_than_mispriced() {
        // The `warm_start_revalidate` shape: the region charges a token amount
        // because its real charges went to a counter nobody reads.
        let trace = vec![
            begin("solve", 0),
            begin("normal", 0),
            instant("a", 1, 1_000_000),
            end("normal", 1_000_000),
            begin("leaking", 1_000_000),
            instant("b", 1_000_001, 100),
            end("leaking", 11_000_000),
            end("solve", 11_000_000),
        ];
        let report = analyze_spans(&[trace]);
        let findings = report.rate_findings(3.0, 0);
        assert_eq!(findings[0].0.name(), "leaking");
        assert_eq!(findings[0].1, RateFinding::Unbilled);
    }

    #[test]
    fn a_region_the_traces_disagree_about_is_flagged_though_its_average_is_fine() {
        // The enqueue-scan shape. `baseline` carries each run and fixes what
        // "normal" costs there; `scan` matches it on the first trace and runs
        // four times dearer than its own run on the second. The merged rate
        // hides this — it lands within 15% of the merged average — so only the
        // per-trace comparison has anything to say.
        let fast = vec![
            begin("solve", 0),
            begin("baseline", 0),
            instant("a", 1, 1_000_000_000),
            end("baseline", 1_000_000_000),
            begin("scan", 1_000_000_000),
            instant("b", 1_000_000_001, 100_000_000),
            end("scan", 1_100_000_000),
            end("solve", 1_100_000_000),
        ];
        let slow = vec![
            begin("solve", 0),
            begin("baseline", 0),
            instant("a", 1, 10_000_000),
            end("baseline", 40_000_000),
            begin("scan", 40_000_000),
            instant("b", 40_000_001, 1_000_000),
            end("scan", 56_000_000),
            end("solve", 56_000_000),
        ];
        let report = analyze_spans(&[fast, slow]);
        let scan = span(&report, &["solve", "scan"]);

        // Raw: 1.0 against 16.0 ns/tick, but the second trace is four times
        // dearer everywhere, so most of that gap is the instance, not the charge.
        let (low, high) = scan.rate_spread(0).expect("two traces exercise it");
        assert!((low - 1.0).abs() < 1e-9 && (high - 16.0).abs() < 1e-9);

        // Against each trace's own average, 4× of the gap divides out and a
        // ~3.1× disagreement remains. That is the part a constant could fix.
        let norm = report.normalized_trace_rates(scan, 0);
        assert!((norm[0].1 - 1.0).abs() < 1e-6);
        assert!(norm[1].1 > 3.0 && norm[1].1 < 3.3);

        let findings = report.rate_findings(3.0, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].0.name(), "scan");
        assert_eq!(findings[0].1, RateFinding::Dispersed);
    }

    #[test]
    fn a_region_two_traces_disagree_about_is_dispersed_even_when_its_level_is_also_off() {
        // The real enqueue-scan shape, which is why the order of the two tests
        // matters. The merged rate is one number over every trace's self time,
        // so the trace holding the region's mass sets it: here the second trace
        // spends 40x the self time in `scan` and drags the merged rate far
        // enough below the average to clear the level threshold on its own.
        // The constant is nonetheless correct on the first trace, and a
        // `MISPRICED` verdict would send someone to re-scale it.
        let fitted = vec![
            begin("solve", 0),
            begin("baseline", 0),
            instant("a", 1, 1_000_000_000),
            end("baseline", 1_000_000_000),
            begin("scan", 1_000_000_000),
            instant("b", 1_000_000_001, 10_000_000),
            end("scan", 1_010_000_000),
            end("solve", 1_010_000_000),
        ];
        // Same charge shape, 100x the ticks for 10x the time: on this instance
        // the scan is priced an order high, and it owns the merged rate.
        let dominant = vec![
            begin("solve", 0),
            begin("baseline", 0),
            instant("a", 1, 1_000_000_000),
            end("baseline", 1_000_000_000),
            begin("scan", 1_000_000_000),
            instant("b", 1_000_000_001, 1_000_000_000),
            end("scan", 1_100_000_000),
            end("solve", 1_100_000_000),
        ];
        let report = analyze_spans(&[fitted, dominant]);
        let scan = span(&report, &["solve", "scan"]);

        // The level alone reads as a scale error well past the threshold.
        let average = report.global_ns_per_tick();
        let rate = scan.ns_per_tick().expect("scan charges ticks");
        assert!(average / rate > 3.0);

        // But the traces disagree by more, and that is the finding reported.
        let findings = report.rate_findings(3.0, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].0.name(), "scan");
        assert_eq!(findings[0].1, RateFinding::Dispersed);
    }

    #[test]
    fn an_instance_that_is_slower_everywhere_is_not_a_finding() {
        // `af-synthesis` runs several times the ns/tick of `problem.lp` because
        // its propagation is memory-bound. That is a documented property of the
        // instance, not a defect in any constant, and it moves every region
        // together — so nothing should flag.
        let fast = vec![
            begin("solve", 0),
            begin("a", 0),
            instant("x", 1, 1_000_000),
            end("a", 1_000_000),
            begin("b", 1_000_000),
            instant("y", 1_000_001, 1_000_000),
            end("b", 2_000_000),
            end("solve", 2_000_000),
        ];
        let slow = vec![
            begin("solve", 0),
            begin("a", 0),
            instant("x", 1, 1_000_000),
            end("a", 4_000_000),
            begin("b", 4_000_000),
            instant("y", 4_000_001, 1_000_000),
            end("b", 8_000_000),
            end("solve", 8_000_000),
        ];
        let report = analyze_spans(&[fast, slow]);
        let a = span(&report, &["solve", "a"]);
        assert_eq!(a.rate_spread(0), Some((1.0, 4.0)));
        for (_, r) in report.normalized_trace_rates(a, 0) {
            assert!((r - 1.0).abs() < 1e-9);
        }
        assert!(report.rate_findings(3.0, 0).is_empty());
    }

    #[test]
    fn a_region_too_small_to_time_is_not_judged() {
        // A rate built from a handful of nanoseconds is a ratio of noise.
        // Flagging on it is how a check comes to be ignored.
        let trace = vec![
            begin("solve", 0),
            begin("big", 0),
            instant("a", 1, 1000),
            end("big", 1_000_000),
            begin("tiny", 1_000_000),
            instant("b", 1_000_001, 1),
            end("tiny", 1_000_100),
            end("solve", 1_000_100),
        ];
        let report = analyze_spans(&[trace]);
        assert!(span(&report, &["solve", "tiny"]).ns_per_tick().unwrap() > 50.0);
        assert!(report.rate_findings(3.0, 1_000_000).is_empty());
    }

    #[test]
    fn a_trace_that_barely_exercises_a_region_does_not_invent_disagreement() {
        // The region runs properly in one trace and for 100 ns in the other.
        // Comparing the two would report a spread made of the short one's noise.
        let real = vec![
            begin("solve", 0),
            begin("scan", 0),
            instant("a", 1, 1_000_000),
            end("scan", 1_000_000),
            end("solve", 1_000_000),
        ];
        let sliver = vec![
            begin("solve", 0),
            begin("scan", 0),
            instant("a", 1, 1),
            end("scan", 100),
            end("solve", 100),
        ];
        let report = analyze_spans(&[real, sliver]);
        let scan = span(&report, &["solve", "scan"]);
        assert_eq!(scan.trace_rates(1_000).len(), 1);
        assert!(scan.rate_spread(1_000).is_none());
        assert!(report.rate_findings(3.0, 1_000).is_empty());
    }

    #[test]
    fn a_trace_charged_pair_agrees_with_the_rate_it_derives() {
        // The budget-fidelity column and the dispersion baseline must be the
        // same measurement: a per-instance rate printed as a headline while the
        // findings normalized against a different one would let the table and
        // the warnings disagree about which instance is the outlier.
        let a = vec![begin("solve", 0), instant("r", 1, 100), end("solve", 2_000)];
        let b = vec![begin("solve", 0), instant("r", 1, 50), end("solve", 3_000)];
        let spans = analyze_spans(&[a, b]);

        for idx in 0..2 {
            let (ns, ticks) = spans.trace_charged(idx);
            assert!(ticks > 0, "trace {idx} charged nothing");
            let rate = spans.trace_ns_per_tick(idx).expect("rate");
            assert!(
                (rate - ns as f64 / ticks as f64).abs() < 1e-9,
                "trace {idx}: {rate} from ({ns}, {ticks})"
            );
        }

        // 2 us over 100 ticks against 3 us over 50: 20 against 60 ns/tick, so a
        // tick buys three times the work on the first instance — the factor the
        // spread line reports.
        let lo = spans.trace_ns_per_tick(0).unwrap();
        let hi = spans.trace_ns_per_tick(1).unwrap();
        assert!((hi / lo - 3.0).abs() < 1e-6, "spread {}", hi / lo);
    }

    #[test]
    fn per_trace_totals_sum_to_the_merged_ones() {
        let a = vec![
            begin("solve", 0),
            instant("x", 1, 300),
            end("solve", 1_000_000),
        ];
        let b = vec![
            begin("solve", 0),
            instant("x", 1, 700),
            end("solve", 3_000_000),
        ];
        let report = analyze_spans(&[a, b]);
        let solve = span(&report, &["solve"]);
        assert_eq!(solve.per_trace, vec![(1_000_000, 300), (3_000_000, 700)]);
        let ns: u64 = solve.per_trace.iter().map(|(ns, _)| ns).sum();
        let ticks: u64 = solve.per_trace.iter().map(|(_, t)| t).sum();
        assert_eq!(ns, solve.self_ns());
        assert_eq!(ticks, solve.self_ticks);
    }

    #[test]
    fn calibrate_totals_are_correct() {
        let events = vec![
            instant("ept_apply", 1_000, 5),
            instant("ept_apply", 3_000, 10),
            instant("ept_apply", 7_000, 20),
        ];
        let report = calibrate(&events, 0.85);
        let stat = &report.charge_points[0];
        assert_eq!(stat.total_ticks, 35);
        // Deltas: 1000, 2000, 4000 → total = 7000
        assert_eq!(stat.total_time_ns, 7_000);
    }
}
