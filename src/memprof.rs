//! Heap accounting by region (*Tooling*, cargo feature `mem-profile`).
//!
//! A counting global allocator keeps the bytes live and their high-water mark.
//! Every `trace_scope!` region records, per name, the bytes it leaves
//! allocated when it ends (`retained`) and the highest the heap rose above its
//! entry while it ran (`peak`). [`note`] records the size of a named structure
//! where it is built. [`report`] prints both to stderr.
//!
//! Single-threaded attribution: regions nest on one thread, and the
//! high-water mark is saved on entry and restored, raised, on exit, so a
//! region's peak counts its nested regions too.
//!
//! The open regions are also kept on a stack of atomics (the allocator cannot
//! use the thread-local book), and each time the heap reaches a new peak the
//! stack is copied, with the live bytes at each region's entry: [`report`]
//! prints where the peak was reached and how much each enclosing region had
//! added by then.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::Relaxed};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static HIGH: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Deepest region nesting recorded; deeper regions are counted but not named.
const MAX_DEPTH: usize = 64;

/// A region on the stack: its name (pointer and length of a `&'static str`)
/// and the live bytes at its entry.
struct Frame {
    ptr: AtomicPtr<u8>,
    len: AtomicUsize,
    live: AtomicUsize,
}

#[allow(clippy::declare_interior_mutable_const)]
const FRAME: Frame = Frame {
    ptr: AtomicPtr::new(std::ptr::null_mut()),
    len: AtomicUsize::new(0),
    live: AtomicUsize::new(0),
};

/// Open regions, innermost last, and their number (may exceed `MAX_DEPTH`).
static STACK: [Frame; MAX_DEPTH] = [FRAME; MAX_DEPTH];
static DEPTH: AtomicUsize = AtomicUsize::new(0);
/// The stack when the heap last reached a new peak.
static PEAK_STACK: [Frame; MAX_DEPTH] = [FRAME; MAX_DEPTH];
static PEAK_DEPTH: AtomicUsize = AtomicUsize::new(0);
/// The region that ended last, and its copy when the heap reached its peak:
/// where the peak falls in code no inner region covers.
static LAST_EXIT: Frame = FRAME;
static PEAK_LAST_EXIT: Frame = FRAME;

fn copy_frame(from: &Frame, to: &Frame) {
    to.ptr.store(from.ptr.load(Relaxed), Relaxed);
    to.len.store(from.len.load(Relaxed), Relaxed);
    to.live.store(from.live.load(Relaxed), Relaxed);
}

/// Record the open regions as those of the peak.
#[cold]
fn snapshot_peak() {
    let depth = DEPTH.load(Relaxed);
    for i in 0..depth.min(MAX_DEPTH) {
        copy_frame(&STACK[i], &PEAK_STACK[i]);
    }
    PEAK_DEPTH.store(depth, Relaxed);
    copy_frame(&LAST_EXIT, &PEAK_LAST_EXIT);
}

fn frame_name(f: &Frame) -> &'static str {
    let ptr = f.ptr.load(Relaxed);
    if ptr.is_null() {
        return "?";
    }
    // SAFETY: `ptr`/`len` were stored together from a `&'static str`.
    unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, f.len.load(Relaxed))) }
}

pub struct Counting;

#[inline]
fn grow(n: usize) {
    let live = LIVE.fetch_add(n, Relaxed) + n;
    HIGH.fetch_max(live, Relaxed);
    if PEAK.fetch_max(live, Relaxed) < live {
        snapshot_peak();
    }
}

// SAFETY: forwards to `System` and only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            grow(layout.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            grow(layout.size());
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[derive(Default)]
struct Region {
    calls: u64,
    retained: i64,
    peak: usize,
}

#[derive(Default)]
struct Book {
    regions: HashMap<&'static str, Region>,
    notes: Vec<(&'static str, usize)>,
    counts: Vec<(&'static str, usize)>,
    /// Region bookkeeping allocates; this keeps it out of its own counts.
    busy: bool,
}

thread_local! {
    static BOOK: RefCell<Book> = RefCell::new(Book::default());
}

/// Taken when a region starts: the live bytes and the high-water mark then.
pub struct Entry {
    live: usize,
    high: usize,
}

pub fn enter(name: &'static str) -> Entry {
    let live = LIVE.load(Relaxed);
    let depth = DEPTH.fetch_add(1, Relaxed);
    if depth < MAX_DEPTH {
        let f = &STACK[depth];
        f.ptr.store(name.as_ptr() as *mut u8, Relaxed);
        f.len.store(name.len(), Relaxed);
        f.live.store(live, Relaxed);
    }
    Entry {
        live,
        high: HIGH.swap(live, Relaxed),
    }
}

pub fn exit(name: &'static str, e: Entry) {
    DEPTH.fetch_sub(1, Relaxed);
    let live = LIVE.load(Relaxed);
    LAST_EXIT.ptr.store(name.as_ptr() as *mut u8, Relaxed);
    LAST_EXIT.len.store(name.len(), Relaxed);
    LAST_EXIT.live.store(live, Relaxed);
    let high = HIGH.load(Relaxed);
    HIGH.fetch_max(e.high, Relaxed);
    BOOK.with(|b| {
        let Ok(mut b) = b.try_borrow_mut() else {
            return;
        };
        if b.busy {
            return;
        }
        b.busy = true;
        let r = b.regions.entry(name).or_default();
        r.calls += 1;
        r.retained += live as i64 - e.live as i64;
        r.peak = r.peak.max(high.saturating_sub(e.live));
        b.busy = false;
    });
}

/// Record the heap size of a named structure; the largest of each is kept.
/// Bytes live now.
pub fn live() -> usize {
    LIVE.load(Relaxed)
}

pub fn note(name: &'static str, bytes: usize) {
    BOOK.with(|b| {
        let mut b = b.borrow_mut();
        b.busy = true;
        match b.notes.iter_mut().find(|(n, _)| *n == name) {
            Some((_, v)) => *v = (*v).max(bytes),
            None => b.notes.push((name, bytes)),
        }
        b.busy = false;
    });
}

/// Record a count that goes with the named structures (entries, items); the
/// largest of each is kept.
pub fn note_count(name: &'static str, n: usize) {
    BOOK.with(|b| {
        let mut b = b.borrow_mut();
        b.busy = true;
        match b.counts.iter_mut().find(|(c, _)| *c == name) {
            Some((_, v)) => *v = (*v).max(n),
            None => b.counts.push((name, n)),
        }
        b.busy = false;
    });
}

/// Heap bytes of a `Vec`'s buffer.
pub fn vec_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * std::mem::size_of::<T>()
}

fn gib(x: f64) -> String {
    format!("{:8.3} GiB", x / (1u64 << 30) as f64)
}

/// Print the accounting to stderr.
pub fn report() {
    BOOK.with(|b| {
        let b = b.borrow();
        eprintln!(
            "memprof: peak heap {}, live at report {}",
            gib(PEAK.load(Relaxed) as f64),
            gib(LIVE.load(Relaxed) as f64)
        );
        let peak = PEAK.load(Relaxed);
        let depth = PEAK_DEPTH.load(Relaxed);
        eprintln!("memprof: regions open at the peak     live at entry    added by peak");
        for f in PEAK_STACK.iter().take(depth.min(MAX_DEPTH)) {
            let live = f.live.load(Relaxed);
            eprintln!(
                "memprof:   {:32} {} {}",
                frame_name(f),
                gib(live as f64),
                gib(peak.saturating_sub(live) as f64)
            );
        }
        if depth > MAX_DEPTH {
            eprintln!("memprof:   ({} deeper regions)", depth - MAX_DEPTH);
        }
        eprintln!(
            "memprof:   after {} ended, live then {}",
            frame_name(&PEAK_LAST_EXIT),
            gib(PEAK_LAST_EXIT.live.load(Relaxed) as f64)
        );
        eprintln!("memprof: structures (largest size recorded)");
        for (name, bytes) in &b.notes {
            eprintln!("memprof:   {:32} {}", name, gib(*bytes as f64));
        }
        if !b.counts.is_empty() {
            eprintln!("memprof: counts (largest recorded)");
            for (name, n) in &b.counts {
                eprintln!("memprof:   {:32} {:>12}", name, n);
            }
        }
        let mut rs: Vec<_> = b.regions.iter().collect();
        rs.sort_by_key(|(_, r)| std::cmp::Reverse(r.peak));
        eprintln!("memprof: regions by peak above entry      peak           retained    calls");
        for (name, r) in rs.iter().take(30) {
            if r.peak < 1 << 20 && r.retained.unsigned_abs() < 1 << 20 {
                continue;
            }
            eprintln!(
                "memprof:   {:32} {} {} {:8}",
                name,
                gib(r.peak as f64),
                gib(r.retained as f64),
                r.calls
            );
        }
    });
}
