//! Perfetto tracing support (§7.1).
//!
//! `set_trace_output(path)` installs a thread-local `TraceWriter`.
//! `charge_span!` records instant events to the thread-local writer;
//! `trace_scope!` records a nested duration slice covering a region of code.
//! `finish_trace()` serialises the accumulated events to a `.pftrace` file
//! and returns the number of events written.
//!
//! When no trace output has been installed (the common case), both macros do a
//! single relaxed atomic check that short-circuits immediately.
//!
//! The two event kinds answer different questions. A charge instant says "these
//! ticks were charged here"; a duration slice says "this region took this long".
//! Together they let `vac-calibrate` split the traced wall time into time spent
//! under a charge point and time spent in code that charges nothing — the
//! latter is invisible to any analysis built on instants alone, because an
//! instant has no width to compare a region's duration against.

pub use tracing_impl::{
    finish_trace, record_charge, record_charge_with_items, record_span_begin, record_span_end,
    set_trace_output,
};

// ── SpanGuard ────────────────────────────────────────────────────────────────

/// Guard returned by `trace_scope!`: opens a duration slice on construction and
/// closes it on drop, so every exit path (including `?`, `break`, and an early
/// `return`) leaves the trace's slice nesting balanced.
pub struct SpanGuard {
    name: &'static str,
}

impl SpanGuard {
    pub fn new(name: &'static str) -> Self {
        record_span_begin(name);
        Self { name }
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        record_span_end(self.name);
    }
}

// ── trace_scope! macro ────────────────────────────────────────────────────────

/// Open a duration slice named `$name` covering the rest of the enclosing block.
///
/// ```no_run
/// use vac_lp::trace_scope;
/// fn phase() {
///     trace_scope!("phase");
///     // ... work attributed to "phase" ...
/// }
/// ```
#[macro_export]
macro_rules! trace_scope {
    ($name:literal) => {
        let _vac_trace_scope = $crate::trace::SpanGuard::new($name);
    };
}

// ── charge_span! macro ────────────────────────────────────────────────────────

/// Charge `$amount` ticks to `$ticks` and record an instant trace event
/// named `$name` if a trace output has been installed on this thread.
///
/// The `items = $n` form additionally records the *work count* the charge was
/// computed from. Prefer it wherever the charge is not a flat per-call cost:
/// without it, `vac-calibrate` can only recover `n` by dividing the amount by
/// the very constant it is trying to fit, which is circular and breaks entirely
/// once a charge point mixes two constants. With it, the calibration regresses
/// duration on observed work and the constants fall out as coefficients.
///
/// ```no_run
/// use vac_lp::{charge_span, ticks::TickCounter};
/// let mut t = TickCounter::new(u64::MAX);
/// charge_span!(t, 42u64, "example");
/// charge_span!(t, 7u64 * 6, "per_item_example", items = 7u64);
/// ```
#[macro_export]
macro_rules! charge_span {
    ($ticks:expr, $amount:expr, $name:literal, items = $items:expr) => {{
        let _amt: u64 = $amount;
        let _items: u64 = $items;
        $ticks.charge(_amt);
        $crate::trace::record_charge_with_items($name, _amt, _items, $ticks.elapsed());
    }};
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

    /// Perfetto `TrackEvent.type` values we emit.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EventKind {
        SliceBegin = 1,
        SliceEnd = 2,
        Instant = 3,
    }

    struct TraceEvent {
        kind: EventKind,
        name: &'static str,
        timestamp_ns: u64,
        /// Ticks charged by this event. Zero for slice boundaries, which charge
        /// nothing themselves — a slice's ticks are the instants nested in it.
        tick_amount: u64,
        /// Work count the charge was computed from (row non-zeros, column
        /// degree, trail entries, ...). Zero means "not reported": either a flat
        /// per-call charge, or a call site that has not been given an `items =`
        /// clause yet. Calibration regresses duration on this rather than
        /// back-solving it out of `tick_amount`.
        items: u64,
        tick_total: u64,
    }

    // ── Thread-local state ────────────────────────────────────────────────────

    thread_local! {
        static WRITER: RefCell<Option<ThreadWriter>> = const { RefCell::new(None) };
    }

    struct ThreadWriter {
        start: Instant,
        output_path: PathBuf,
        /// Events in fixed-size chunks rather than one growing `Vec`. Growing
        /// a single buffer copies the whole trace on each doubling — a
        /// gigabyte `memcpy` inside whatever region happens to charge next,
        /// which the trace then reports as that region's time — and leaves up
        /// to half its capacity unused at the end.
        events: Vec<Vec<TraceEvent>>,
    }

    /// Events per chunk of `ThreadWriter::events` (a few MB).
    const CHUNK_EVENTS: usize = 1 << 16;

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
        record_charge_slow(name, amount, 0, total);
    }

    /// As [`record_charge`], additionally recording the work count the charge
    /// was computed from. See `charge_span!`'s `items =` form.
    #[inline]
    pub fn record_charge_with_items(name: &'static str, amount: u64, items: u64, total: u64) {
        if ACTIVE_WRITERS.load(Ordering::Relaxed) == 0 {
            return;
        }
        record_charge_slow(name, amount, items, total);
    }

    /// Open a duration slice on the current thread's track. Prefer the
    /// `trace_scope!` macro, whose guard cannot leave a slice unclosed.
    #[inline]
    pub fn record_span_begin(name: &'static str) {
        if ACTIVE_WRITERS.load(Ordering::Relaxed) == 0 {
            return;
        }
        record_slice_slow(EventKind::SliceBegin, name);
    }

    /// Close the innermost open duration slice on the current thread's track.
    #[inline]
    pub fn record_span_end(name: &'static str) {
        if ACTIVE_WRITERS.load(Ordering::Relaxed) == 0 {
            return;
        }
        record_slice_slow(EventKind::SliceEnd, name);
    }

    #[cold]
    #[inline(never)]
    fn record_charge_slow(name: &'static str, amount: u64, items: u64, total: u64) {
        push_event(EventKind::Instant, name, amount, items, total);
    }

    #[cold]
    #[inline(never)]
    fn record_slice_slow(kind: EventKind, name: &'static str) {
        // A slice boundary charges nothing; `tick_total` carries the running
        // total so far, which lets a reader bracket a region's tick spend
        // without re-summing the instants inside it.
        let total = last_total();
        push_event(kind, name, 0, 0, total);
    }

    fn last_total() -> u64 {
        WRITER.with(|w| {
            w.borrow()
                .as_ref()
                .and_then(|tw| tw.events.last().and_then(|c| c.last()))
                .map(|e| e.tick_total)
                .unwrap_or(0)
        })
    }

    fn push_event(kind: EventKind, name: &'static str, amount: u64, items: u64, total: u64) {
        WRITER.with(|w| {
            if let Some(ref mut tw) = *w.borrow_mut() {
                let timestamp_ns = tw.start.elapsed().as_nanos() as u64;
                if tw.events.last().is_none_or(|c| c.len() == CHUNK_EVENTS) {
                    tw.events.push(Vec::with_capacity(CHUNK_EVENTS));
                }
                let chunk = tw.events.last_mut().expect("a chunk with room");
                chunk.push(TraceEvent {
                    kind,
                    name,
                    timestamp_ns,
                    tick_amount: amount,
                    items,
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
                write_trace(tw).unwrap_or(0)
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
    //   field  9 = type: 1 = TYPE_SLICE_BEGIN, 2 = TYPE_SLICE_END, 3 = TYPE_INSTANT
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

    /// Encode the trace straight to its file, one packet at a time, releasing
    /// each chunk of events once it is written. Encoding into one buffer first
    /// held the trace twice over — the events and their encoding, which is
    /// larger — at the moment the run was already at its largest.
    fn write_trace(tw: ThreadWriter) -> std::io::Result<usize> {
        use std::io::Write;
        let file = std::fs::File::create(&tw.output_path)?;
        let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
        let mut buf = Vec::new();
        emit_track_descriptor_packet(&mut buf);
        let mut scratch = PacketScratch::default();
        let mut count = 0;
        for chunk in tw.events {
            for ev in &chunk {
                emit_tick_event_packet(&mut buf, ev, &mut scratch);
                out.write_all(&buf)?;
                buf.clear();
            }
            count += chunk.len();
        }
        out.write_all(&buf)?;
        out.flush()?;
        Ok(count)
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

    /// Buffers for the nested messages of one packet, reused across packets:
    /// allocating them afresh cost five allocations per event, which at tens
    /// of millions of events made writing the trace take several times as
    /// long as the solve it recorded.
    #[derive(Default)]
    struct PacketScratch {
        pkt: Vec<u8>,
        te: Vec<u8>,
        da: Vec<u8>,
    }

    fn emit_tick_event_packet(out: &mut Vec<u8>, ev: &TraceEvent, s: &mut PacketScratch) {
        s.pkt.clear();
        write_uint64(&mut s.pkt, 8, ev.timestamp_ns);
        write_uint32(&mut s.pkt, 10, 1);
        // TrackEvent (field 11)
        s.te.clear();
        write_uint32(&mut s.te, 9, ev.kind as u32);
        write_uint64(&mut s.te, 11, TRACK_UUID);
        // The name rides on the closing boundary too: it is redundant for
        // perfetto (which pairs by nesting) but lets a reader detect a
        // mismatched pair rather than silently mis-attributing a region.
        write_string(&mut s.te, 23, ev.name);
        // DebugAnnotation: tick_amount
        s.da.clear();
        write_string(&mut s.da, 6, "tick_amount");
        write_uint64(&mut s.da, 4, ev.tick_amount);
        write_bytes(&mut s.te, 4, &s.da);
        // DebugAnnotation: tick_total
        s.da.clear();
        write_string(&mut s.da, 6, "tick_total");
        write_uint64(&mut s.da, 4, ev.tick_total);
        write_bytes(&mut s.te, 4, &s.da);
        // DebugAnnotation: items. Omitted when zero — "not reported" and "zero
        // items" are the same thing for a fit, and skipping it keeps the trace
        // the same size for the charge points that have no natural item count.
        if ev.items != 0 {
            s.da.clear();
            write_string(&mut s.da, 6, "items");
            write_uint64(&mut s.da, 4, ev.items);
            write_bytes(&mut s.te, 4, &s.da);
        }
        write_bytes(&mut s.pkt, 11, &s.te);
        write_bytes(out, 1, &s.pkt);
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
