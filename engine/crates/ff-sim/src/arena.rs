//! The sim's heap: dlmalloc, fed from a region that grows by a bump pointer kept in linear
//! memory (WASM only). This makes heap addresses survive a rollback (SNAPSHOT_RFC §4.12).
//!
//! The standard WASM allocator (also dlmalloc) gets fresh memory with `memory.grow`, which
//! returns the current end of memory. A restore cannot shrink memory, so after rolling back past
//! a grow, the next grow returns a higher address than it did the first time, the replay
//! allocates at different addresses, and the state diverges. Here the next fresh address is
//! `TOP`, a static that a snapshot saves and a restore puts back, so a replay gets the same
//! addresses; `memory.grow` only makes sure the memory exists.
//!
//! The heap is capped at [`MAX_MEMORY`], so running out of memory happens at the same point on
//! every peer rather than wherever each browser refuses to grow.
//!
//! Fresh regions may hold bytes from an abandoned timeline (memory above a restored snapshot), so
//! the allocator never assumes they are zero.

use core::arch::wasm32;
use core::cell::UnsafeCell;
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use dlmalloc::{Allocator, Dlmalloc};

const WASM_PAGE: usize = 64 * 1024;

/// Most linear memory the sim may use. SSF2 peaks at 743 MB (the KO, frame ~1990,
/// SNAPSHOT_RFC §4.11); the cap leaves twice that.
pub const MAX_MEMORY: usize = 1536 << 20;

/// Next address the heap has not used yet; 0 until the first allocation.
static TOP: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    /// First byte after static data and the stack (set by the linker).
    static __heap_base: u8;
}

/// Where the heap starts: the linker's `__heap_base`, exactly. It is not page-aligned (statics
/// end in the same 4 KiB page), and it must never be rounded: a host that treated the rounded-up
/// address as the start of the heap would drop those statics from a snapshot.
pub(crate) fn heap_base() -> usize {
    &raw const __heap_base as usize
}

/// Top of the shadow stack, which the linker puts first: the stack is `[0, stack_top())`.
pub(crate) fn stack_top() -> usize {
    unsafe extern "C" {
        static __stack_high: u8;
    }
    &raw const __stack_high as usize
}

/// End of the heap: everything the sim's state can occupy lies below it, so a snapshot of
/// `[0, heap_end())` is complete.
pub fn heap_end() -> usize {
    match TOP.load(Relaxed) {
        0 => heap_base(),
        top => top,
    }
}

struct Region;

// SAFETY: hands out disjoint, never-reused regions of linear memory, and reports them as not
// zeroed, not releasable and not remappable.
unsafe impl Allocator for Region {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let fail = (core::ptr::null_mut(), 0, 0);
        let base = heap_end().next_multiple_of(16);
        let Some(end) = base.checked_add(size).filter(|&e| e <= MAX_MEMORY) else {
            return fail;
        };
        let have = wasm32::memory_size::<0>() * WASM_PAGE;
        if end > have && wasm32::memory_grow::<0>((end - have).div_ceil(WASM_PAGE)) == usize::MAX {
            return fail;
        }
        TOP.store(end, Relaxed);
        (base as *mut u8, size, 0)
    }

    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        core::ptr::null_mut()
    }

    fn free_part(&self, _ptr: *mut u8, _old: usize, _new: usize) -> bool {
        false
    }

    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        false
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        false
    }

    fn allocates_zeros(&self) -> bool {
        false
    }

    fn page_size(&self) -> usize {
        WASM_PAGE
    }
}

struct Heap(UnsafeCell<Dlmalloc<Region>>);

// SAFETY: the sim is single-threaded (wasm32 without threads), and the allocator never re-enters.
unsafe impl Sync for Heap {}

static HEAP: Heap = Heap(UnsafeCell::new(Dlmalloc::new_with_allocator(Region)));

/// The sim's global allocator (installed in lib.rs, or wrapped by `heapstats`).
pub struct SimAlloc;

// SAFETY: forwards to dlmalloc, whose contracts match `GlobalAlloc`'s; see `Heap` for exclusivity.
unsafe impl GlobalAlloc for SimAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { (*HEAP.0.get()).malloc(layout.size(), layout.align()) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { (*HEAP.0.get()).calloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { (*HEAP.0.get()).free(ptr, layout.size(), layout.align()) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { (*HEAP.0.get()).realloc(ptr, layout.size(), layout.align(), new_size) }
    }
}
