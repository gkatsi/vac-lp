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

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static HIGH: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

pub struct Counting;

#[inline]
fn grow(n: usize) {
    let live = LIVE.fetch_add(n, Relaxed) + n;
    HIGH.fetch_max(live, Relaxed);
    PEAK.fetch_max(live, Relaxed);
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

pub fn enter() -> Entry {
    let live = LIVE.load(Relaxed);
    Entry {
        live,
        high: HIGH.swap(live, Relaxed),
    }
}

pub fn exit(name: &'static str, e: Entry) {
    let live = LIVE.load(Relaxed);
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
        eprintln!("memprof: structures (largest size recorded)");
        for (name, bytes) in &b.notes {
            eprintln!("memprof:   {:32} {}", name, gib(*bytes as f64));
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
