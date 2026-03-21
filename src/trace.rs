//! Perfetto tracing support (§7.1).
//!
//! Enabled by the `tracing` Cargo feature. When disabled, `SpanGuard` is a
//! zero-sized type and `charge_span!` compiles to just `ticks.charge(amount)`.
//!
//! When `tracing` is enabled:
//! - `set_trace_output(path)` installs a thread-local `TraceWriter`.
//! - `charge_span!` records instant events to the thread-local writer.
//! - `finish_trace()` serialises the accumulated events to a `.pftrace` file
//!   and returns the number of events written.

// ── SpanGuard ────────────────────────────────────────────────────────────────

/// Zero-sized span guard.  Without the `tracing` feature this is a no-op
/// marker type used only so that `charge_span!` has a uniform return type.
#[cfg(not(feature = "tracing"))]
#[derive(Default)]
pub struct SpanGuard;

/// Span guard with tracing enabled.  Holds a reference counted handle to the
/// thread-local writer so the drop can emit a span-end event if needed.
#[cfg(feature = "tracing")]
pub struct SpanGuard {
    _name: &'static str,
}

#[cfg(feature = "tracing")]
impl SpanGuard {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { _name: name }
    }
}

// ── charge_span! macro ────────────────────────────────────────────────────────

/// Charge `$amount` ticks to `$ticks` and (with `tracing` feature) record an
/// instant trace event named `$name`.
///
/// ```no_run
/// use vac_lp::{charge_span, ticks::TickCounter};
/// let mut t = TickCounter::new(u64::MAX);
/// charge_span!(t, 42u64, "example");
/// ```
#[cfg(not(feature = "tracing"))]
#[macro_export]
macro_rules! charge_span {
    ($ticks:expr, $amount:expr, $name:literal) => {
        $ticks.charge($amount)
    };
}

#[cfg(feature = "tracing")]
#[macro_export]
macro_rules! charge_span {
    ($ticks:expr, $amount:expr, $name:literal) => {{
        let _amt: u64 = $amount;
        $ticks.charge(_amt);
        $crate::trace::record_charge($name, _amt, $ticks.elapsed());
    }};
}

// ── Tracing implementation (feature = "tracing") ─────────────────────────────

#[cfg(feature = "tracing")]
pub use tracing_impl::{finish_trace, record_charge, set_trace_output};

#[cfg(feature = "tracing")]
mod tracing_impl {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::time::Instant;

    // ── TraceEvent ────────────────────────────────────────────────────────────

    struct TraceEvent {
        name: &'static str,
        timestamp_ns: u64,
        tick_amount: u64,
        tick_total: u64,
    }

    // ── Thread-local state ────────────────────────────────────────────────────

    thread_local! {
        static WRITER: RefCell<Option<ThreadWriter>> = RefCell::new(None);
    }

    struct ThreadWriter {
        start: Instant,
        output_path: PathBuf,
        events: Vec<TraceEvent>,
    }

    /// Install a trace writer for the current thread. Overwrites any existing one.
    pub fn set_trace_output(path: PathBuf) {
        WRITER.with(|w| {
            *w.borrow_mut() = Some(ThreadWriter {
                start: Instant::now(),
                output_path: path,
                events: Vec::new(),
            });
        });
    }

    /// Record a charge event from the current thread's trace writer.
    pub fn record_charge(name: &'static str, amount: u64, total: u64) {
        WRITER.with(|w| {
            if let Some(ref mut tw) = *w.borrow_mut() {
                let timestamp_ns = tw.start.elapsed().as_nanos() as u64;
                tw.events.push(TraceEvent {
                    name,
                    timestamp_ns,
                    tick_amount: amount,
                    tick_total: total,
                });
            }
        });
    }

    /// Serialise all recorded events to the configured path and clear state.
    /// Returns the number of events written.
    pub fn finish_trace() -> usize {
        WRITER.with(|w| {
            let mut borrow = w.borrow_mut();
            if let Some(tw) = borrow.take() {
                let count = tw.events.len();
                let bytes = encode_trace(&tw.events);
                let _ = std::fs::write(&tw.output_path, bytes);
                count
            } else {
                0
            }
        })
    }

    // ── Minimal hand-rolled protobuf for perfetto ─────────────────────────────
    //
    // A `.pftrace` file is a serialised `perfetto.protos.Trace` message:
    //   message Trace { repeated TracePacket packet = 1; }
    //
    // Each TracePacket (field 1, length-delimited in the outer Trace):
    //   field  8 = timestamp (uint64 nanoseconds)
    //   field 10 = trusted_packet_sequence_id (uint32) = 1
    //   field 11 = TrackEvent (length-delimited)
    //
    // TrackEvent:
    //   field  9 = type: 3 = TYPE_INSTANT
    //   field 11 = track_uuid (uint64)
    //   field 23 = name (string)
    //   field  4 = repeated DebugAnnotation
    //
    // DebugAnnotation:
    //   field  6 = name (string)
    //   field  4 = uint_value (uint64)
    //
    // Plus a track descriptor packet (emitted first):
    //   field 60 = TrackDescriptor (length-delimited)
    //     field  1 = uuid (uint64)
    //     field  4 = name (string)

    const TRACK_UUID: u64 = 0x7661_636c_7000_0001; // "vaclp\x00\x00\x01"

    fn encode_trace(events: &[TraceEvent]) -> Vec<u8> {
        let mut out = Vec::new();
        emit_track_descriptor_packet(&mut out);
        for ev in events {
            emit_tick_event_packet(&mut out, ev);
        }
        out
    }

    fn emit_track_descriptor_packet(out: &mut Vec<u8>) {
        let mut pkt = Vec::new();
        // trusted_packet_sequence_id = 1 (field 10)
        write_uint32(&mut pkt, 10, 1);
        // TrackDescriptor (field 60)
        let mut td = Vec::new();
        write_uint64(&mut td, 1, TRACK_UUID); // uuid
        write_string(&mut td, 4, "VAC-LP"); // name
        write_bytes(&mut pkt, 60, &td);
        write_bytes(out, 1, &pkt);
    }

    fn emit_tick_event_packet(out: &mut Vec<u8>, ev: &TraceEvent) {
        let mut pkt = Vec::new();
        write_uint64(&mut pkt, 8, ev.timestamp_ns);
        write_uint32(&mut pkt, 10, 1);
        // TrackEvent (field 11)
        let mut te = Vec::new();
        write_uint32(&mut te, 9, 3); // TYPE_INSTANT
        write_uint64(&mut te, 11, TRACK_UUID);
        write_string(&mut te, 23, ev.name);
        // DebugAnnotation: tick_amount
        let mut da1 = Vec::new();
        write_string(&mut da1, 6, "tick_amount");
        write_uint64(&mut da1, 4, ev.tick_amount);
        write_bytes(&mut te, 4, &da1);
        // DebugAnnotation: tick_total
        let mut da2 = Vec::new();
        write_string(&mut da2, 6, "tick_total");
        write_uint64(&mut da2, 4, ev.tick_total);
        write_bytes(&mut te, 4, &da2);
        write_bytes(&mut pkt, 11, &te);
        write_bytes(out, 1, &pkt);
    }

    // ── Protobuf wire encoding primitives ────────────────────────────────────

    fn write_varint(out: &mut Vec<u8>, mut v: u64) {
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

    fn write_tag(out: &mut Vec<u8>, field: u32, wire_type: u8) {
        write_varint(out, ((field as u64) << 3) | (wire_type as u64));
    }

    fn write_uint64(out: &mut Vec<u8>, field: u32, v: u64) {
        write_tag(out, field, 0); // varint
        write_varint(out, v);
    }

    fn write_uint32(out: &mut Vec<u8>, field: u32, v: u32) {
        write_uint64(out, field, v as u64);
    }

    fn write_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        write_tag(out, field, 2); // length-delimited
        write_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    fn write_string(out: &mut Vec<u8>, field: u32, s: &str) {
        write_bytes(out, field, s.as_bytes());
    }
}
