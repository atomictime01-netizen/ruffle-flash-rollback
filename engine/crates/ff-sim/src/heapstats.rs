//! Live-heap counters for diagnostics (feature `heapstats`, WASM builds only).
//!
//! Wraps the sim allocator (`arena.rs`) and counts bytes currently allocated, the
//! peak, and bytes held by large (>= 1 MiB) allocations. Comparing these with `memory.size` tells
//! used heap apart from memory that the allocator holds but has free.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub static PEAK: AtomicUsize = AtomicUsize::new(0);
pub static LARGE: AtomicUsize = AtomicUsize::new(0);
pub static COUNT: AtomicUsize = AtomicUsize::new(0);
const LARGE_MIN: usize = 1 << 20;

pub struct Counted;

fn add(size: usize) {
    let live = LIVE.fetch_add(size, Relaxed) + size;
    PEAK.fetch_max(live, Relaxed);
    COUNT.fetch_add(1, Relaxed);
    if size >= LARGE_MIN {
        LARGE.fetch_add(size, Relaxed);
    }
}

fn sub(size: usize) {
    LIVE.fetch_sub(size, Relaxed);
    COUNT.fetch_sub(1, Relaxed);
    if size >= LARGE_MIN {
        LARGE.fetch_sub(size, Relaxed);
    }
}

unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { crate::arena::SimAlloc.alloc(layout) };
        if !p.is_null() {
            add(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { crate::arena::SimAlloc.alloc_zeroed(layout) };
        if !p.is_null() {
            add(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        sub(layout.size());
        unsafe { crate::arena::SimAlloc.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { crate::arena::SimAlloc.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            sub(layout.size());
            add(new_size);
        }
        p
    }
}

#[global_allocator]
static GLOBAL: Counted = Counted;

/// `{"live":…, "peak":…, "large":…, "count":…}` in bytes.
pub fn json() -> String {
    format!(
        "{{\"live\":{},\"peak\":{},\"large\":{},\"count\":{}}}",
        LIVE.load(Relaxed),
        PEAK.load(Relaxed),
        LARGE.load(Relaxed),
        COUNT.load(Relaxed)
    )
}
