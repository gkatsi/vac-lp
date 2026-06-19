//! Perfetto tracing support (§7.1).
//!
//! `set_trace_output(path)` installs a thread-local `TraceWriter`.
//! `charge_span!` records instant events to the thread-local writer.
//! `finish_trace()` serialises the accumulated events to a `.pftrace` file
//! and returns the number of events written.
//!
//! When no trace output has been installed (the common case), `charge_span!`
//! does a single thread-local check that short-circuits immediately.

pub use tracing_impl::{finish_trace, record_charge, set_trace_output};

// ── SpanGuard ────────────────────────────────────────────────────────────────

/// Span guard returned by `charge_span!`. Currently unused at drop time.
pub struct SpanGuard {
    _name: &'static str,
}

impl SpanGuard {
    #[allow(dead_code)]
    pub(crate) fn new(name: &'static str) -> Self {
        Self { _name: name }
    }
}

// ── charge_span! macro ────────────────────────────────────────────────────────

/// Charge `$amount` ticks to `$ticks` and record an instant trace event
/// named `$name` if a trace output has been installed on this thread.
///
/// ```no_run
/// use vac_lp::{charge_span, ticks::TickCounter};
/// let mut t = TickCounter::new(u64::MAX);
/// charge_span!(t, 42u64, "example");
/// ```
#[macro_export]
macro_rules! charge_span {
    ($ticks:expr, $amount:expr, $name:literal) => {{
        let _amt: u64 = $amount;
        $ticks.charge(_amt);
        $crate::trace::record_charge($name, _amt, $ticks.elapsed());
    }};
}

// ── Tracing implementation ────────────────────────────────────────────────────

mod tracing_impl {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    // Number of threads that currently hold a live `WRITER`. `record_charge` is
    // on every tick-charge hot path (per-constraint propagation, EPT, conflict);
    // in the common no-trace case the TLS `with` + `RefCell::borrow_mut` cost
    // ~4.7% of wall-clock on problem.lp. Gating on this count turns the
    // steady-state check into a single relaxed load + always-not-taken
    // (predicted) branch.
    //
    // A count (not a bool) so per-thread isolation survives: each tracing thread
    // contributes +1 for its whole lifetime, so it always observes count > 0 and
    // keeps recording even if another thread's `finish_trace` runs concurrently
    // (the test binary runs both trace tests on parallel threads). The per-thread
    // `WRITER` Option still owns correctness; the count is only a fast-path gate.
    static ACTIVE_WRITERS: AtomicUsize = AtomicUsize::new(0);

    // ── TraceEvent ────────────────────────────────────────────────────────────

    struct TraceEvent {
        name: &'static str,
        timestamp_ns: u64,
        tick_amount: u64,
        tick_total: u64,
    }

    // ── Thread-local state ────────────────────────────────────────────────────

    thread_local! {
        static WRITER: RefCell<Option<ThreadWriter>> = const { RefCell::new(None) };
    }

    struct ThreadWriter {
        start: Instant,
        output_path: PathBuf,
        events: Vec<TraceEvent>,
    }

    /// Install a trace writer for the current thread. Overwrites any existing one.
    pub fn set_trace_output(path: PathBuf) {
        let had_writer = WRITER.with(|w| {
            let mut b = w.borrow_mut();
            let had = b.is_some();
            *b = Some(ThreadWriter {
                start: Instant::now(),
                output_path: path,
                events: Vec::new(),
            });
            had
        });
        // Only count the first install on this thread; overwrites don't re-add.
        if !had_writer {
            ACTIVE_WRITERS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record a charge event from the current thread's trace writer.
    ///
    /// Fast path (no trace installed): one relaxed atomic load + predicted
    /// branch, then return. The TLS access only happens once tracing is active.
    #[inline]
    pub fn record_charge(name: &'static str, amount: u64, total: u64) {
        if ACTIVE_WRITERS.load(Ordering::Relaxed) == 0 {
            return;
        }
        record_charge_slow(name, amount, total);
    }

    #[cold]
    #[inline(never)]
    fn record_charge_slow(name: &'static str, amount: u64, total: u64) {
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
                // Drop this thread's contribution only when it actually had one.
                ACTIVE_WRITERS.fetch_sub(1, Ordering::Relaxed);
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
