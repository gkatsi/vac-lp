//! Tick calibration tool (§7.3).
//!
//! Pipeline:
//!   1. For each .lp instance, run `vac-lp --trace <tmp.pftrace> <instance>`.
//!   2. Parse the resulting pftrace files.
//!   3. Extract (wall_time_delta, tick_amount) pairs per charge point.
//!   4. Linear regression: wall_time_ns = α × tick_amount + β.
//!   5. Report R² and flag charge points below --threshold.
//!
//! Usage:
//!   vac-calibrate [--binary <path>] [--threshold <f64>] <instances...>

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

// ── Data types ────────────────────────────────────────────────────────────────

/// A single charge-point event parsed from a pftrace file.
#[derive(Debug, Clone)]
pub struct CalibrationEvent {
    pub name: String,
    pub timestamp_ns: u64,
    pub tick_amount: u64,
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

    let (name, tick_amount) = parse_track_event(te_data)?;
    Some(CalibrationEvent {
        name,
        timestamp_ns: ts,
        tick_amount,
    })
}

/// Extract (name, tick_amount) from a TrackEvent body.
fn parse_track_event(data: &[u8]) -> Option<(String, u64)> {
    let mut name: Option<String> = None;
    let mut tick_amount: Option<u64> = None;
    let mut pos = 0;

    while pos < data.len() {
        let (field, wire_type, p) = read_tag(data, pos)?;
        pos = p;

        match (field, wire_type) {
            (23, 2) => {
                // Event name (string)
                let (bytes, p) = read_length_delimited(data, pos)?;
                name = Some(String::from_utf8_lossy(bytes).into_owned());
                pos = p;
            }
            (4, 2) => {
                // DebugAnnotation
                let (da_data, p) = read_length_delimited(data, pos)?;
                if let Some(v) = parse_debug_annotation_tick_amount(da_data) {
                    tick_amount = Some(v);
                }
                pos = p;
            }
            (_, wt) => {
                pos = skip_field(data, pos, wt)?;
            }
        }
    }

    Some((name?, tick_amount?))
}

/// Extract the `tick_amount` uint_value from a DebugAnnotation if its name is
/// "tick_amount". Returns `None` for other annotations (e.g. "tick_total").
fn parse_debug_annotation_tick_amount(data: &[u8]) -> Option<u64> {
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

    if da_name.as_deref() == Some("tick_amount") {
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

/// Analyse events from one or more trace files and produce a calibration report.
///
/// For each charge point:
/// - Compute wall_time_delta[i] = timestamp[i] - timestamp[i-1] (global order).
/// - Collect (tick_amount, wall_time_delta) per charge-point name.
/// - Run linear regression.
pub fn calibrate(events: &[CalibrationEvent], threshold: f64) -> CalibrationReport {
    // Sort by timestamp (they should already be ordered, but be safe).
    let mut sorted = events.to_vec();
    sorted.sort_by_key(|e| e.timestamp_ns);

    // Compute wall-time deltas (time since previous event, globally ordered).
    let mut prev_ts = 0u64;
    let mut deltas: Vec<(&CalibrationEvent, u64)> = Vec::with_capacity(sorted.len());
    for ev in &sorted {
        let delta = ev.timestamp_ns.saturating_sub(prev_ts);
        deltas.push((ev, delta));
        prev_ts = ev.timestamp_ns;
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

// ── CLI / main ────────────────────────────────────────────────────────────────

fn usage() {
    eprintln!("Usage: vac-calibrate [--binary <path>] [--threshold <f64>] <instances...>");
    eprintln!("  --binary <path>     Path to vac-lp binary [default: vac-lp]");
    eprintln!("  --threshold <f>     R² threshold for WARN status [default: 0.85]");
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let mut binary = String::from("vac-lp");
    let mut threshold = 0.85f64;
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

    let tmp_dir = std::env::temp_dir();
    let mut all_events: Vec<CalibrationEvent> = Vec::new();

    for instance in &instances {
        let trace_path = tmp_dir.join(format!(
            "vac_calibrate_{}.pftrace",
            instance
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("trace")
        ));

        // Run vac-lp with tracing.
        let status = Command::new(&binary)
            .args(["--trace", trace_path.to_str().unwrap()])
            .arg(instance)
            .status();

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
                all_events.extend(events);
                let _ = std::fs::remove_file(&trace_path);
            }
            Err(e) => {
                eprintln!("Could not read trace {}: {}", trace_path.display(), e);
            }
        }
    }

    if all_events.is_empty() {
        eprintln!("No events collected. Check that vac-lp was built with --features tracing.");
        std::process::exit(1);
    }

    let report = calibrate(&all_events, threshold);
    print_report(&report);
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

    fn make_pftrace(events: &[(&str, u64, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        // track descriptor packet
        let mut pkt = Vec::new();
        write_uint32_t(&mut pkt, 10, 1);
        let mut td = Vec::new();
        write_uint64_t(&mut td, 1, TRACK_UUID);
        write_string_t(&mut td, 4, "VAC-LP");
        write_bytes_t(&mut pkt, 60, &td);
        write_bytes_t(&mut out, 1, &pkt);

        for &(name, ts, tick_amount) in events {
            let mut pkt = Vec::new();
            write_uint64_t(&mut pkt, 8, ts);
            write_uint32_t(&mut pkt, 10, 1);
            let mut te = Vec::new();
            write_uint32_t(&mut te, 9, 3);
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
            CalibrationEvent {
                name: "knapsack_sort".into(),
                timestamp_ns: 1_000,
                tick_amount: 10,
            },
            CalibrationEvent {
                name: "constraint_prop".into(),
                timestamp_ns: 2_000,
                tick_amount: 20,
            },
            CalibrationEvent {
                name: "knapsack_sort".into(),
                timestamp_ns: 3_000,
                tick_amount: 10,
            },
            CalibrationEvent {
                name: "constraint_prop".into(),
                timestamp_ns: 4_000,
                tick_amount: 20,
            },
            CalibrationEvent {
                name: "knapsack_sort".into(),
                timestamp_ns: 5_000,
                tick_amount: 10,
            },
            CalibrationEvent {
                name: "constraint_prop".into(),
                timestamp_ns: 6_000,
                tick_amount: 20,
            },
            CalibrationEvent {
                name: "knapsack_sort".into(),
                timestamp_ns: 7_000,
                tick_amount: 10,
            },
            CalibrationEvent {
                name: "constraint_prop".into(),
                timestamp_ns: 8_000,
                tick_amount: 20,
            },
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
            events.push(CalibrationEvent {
                name: "flaky_point".into(),
                timestamp_ns: t,
                tick_amount: 10, // constant ticks, varying wall time → low R²
            });
        }
        let report = calibrate(&events, 0.85);
        let stat = &report.charge_points[0];
        assert!(!stat.ok, "low R² should set ok=false");
    }

    #[test]
    fn calibrate_totals_are_correct() {
        let events = vec![
            CalibrationEvent {
                name: "ept_apply".into(),
                timestamp_ns: 1_000,
                tick_amount: 5,
            },
            CalibrationEvent {
                name: "ept_apply".into(),
                timestamp_ns: 3_000,
                tick_amount: 10,
            },
            CalibrationEvent {
                name: "ept_apply".into(),
                timestamp_ns: 7_000,
                tick_amount: 20,
            },
        ];
        let report = calibrate(&events, 0.85);
        let stat = &report.charge_points[0];
        assert_eq!(stat.total_ticks, 35);
        // Deltas: 1000, 2000, 4000 → total = 7000
        assert_eq!(stat.total_time_ns, 7_000);
    }
}
