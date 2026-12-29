//! The WASM module's interface: plain `extern "C"` exports and imports, no wasm-bindgen.
//!
//! A linear-memory snapshot is the whole sim only if no state lives outside linear memory, so
//! the module holds no JS objects, tables or callbacks (SNAPSHOT_RFC §4.12). The host sees:
//!
//! - **Imports** (module `ff`, see `host.rs`): `file_size`, `read_file`, `log`. Pure functions of
//!   the game folder; `log` must not influence the sim.
//! - **Exports**: `memory`, and the `ff_*` functions below. A sim is an opaque handle (a pointer
//!   into linear memory) from `ff_sim_new`.
//!
//! Strings in: the host calls `ff_alloc(len)`, writes UTF-8 there, passes `(ptr, len)`, then
//! `ff_free(ptr, len)`. Strings out: the function returns the byte length and the bytes sit at
//! `ff_out_ptr()` until the next string-returning call. Errors: `ff_sim_new` returns 0 and
//! `ff_sim_load_script` returns -1, with the message in the output buffer (`ff_out_len()`).
//! `tools/sim-runner/sim-abi.mjs` wraps all of this as a JS class.

use std::cell::RefCell;

use ruffle_render::backend::ViewportDimensions;

use crate::script::Input;
use crate::soft::SoftRenderer;
use crate::SimCore;

thread_local! {
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Put `s` in the output buffer and return its length.
fn out(s: &str) -> usize {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        o.clear();
        o.extend_from_slice(s.as_bytes());
        o.len()
    })
}

/// # Safety
/// `(ptr, len)` must be a live allocation from `ff_alloc` holding UTF-8 written by the host.
unsafe fn arg<'a>(ptr: *const u8, len: usize) -> &'a str {
    if len == 0 {
        return "";
    }
    // SAFETY: see above.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).unwrap_or("")
}

/// # Safety
/// `sim` must be a live handle from `ff_sim_new`.
unsafe fn sim<'a>(sim: *mut SimCore) -> &'a mut SimCore {
    // SAFETY: see above.
    unsafe { &mut *sim }
}

#[unsafe(no_mangle)]
pub extern "C" fn ff_alloc(len: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(len.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// # Safety
/// `(ptr, len)` must come from `ff_alloc(len)` and not be freed yet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_free(ptr: *mut u8, len: usize) {
    // SAFETY: see above; capacity matches `ff_alloc`.
    drop(unsafe { Vec::from_raw_parts(ptr, 0, len.max(1)) });
}

#[unsafe(no_mangle)]
pub extern "C" fn ff_out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

/// Length of the output buffer: how errors report their message length.
#[unsafe(no_mangle)]
pub extern "C" fn ff_out_len() -> usize {
    OUT.with(|o| o.borrow().len())
}

/// One byte per 4 KiB page of the address space, set to 1 when the page is written. Only a build
/// rewritten by `tools/wasm-dirty` writes it; the host reads and clears it. Page-aligned, so the
/// map's own pages hold nothing else and can be left out of snapshots and dirty checks.
#[repr(C, align(4096))]
struct DirtyMap([u8; 1 << 20]);
static mut DIRTY_MAP: DirtyMap = DirtyMap([0; 1 << 20]);

/// Address of the dirty map. `tools/wasm-dirty` reads it from this function's body, which must
/// stay a single `i32.const`.
#[unsafe(no_mangle)]
pub extern "C" fn ff_dirty_map() -> *mut u8 {
    (&raw mut DIRTY_MAP).cast::<u8>()
}

/// Which function last wrote each 4 KiB page: a u32 id per page, written only by a build
/// rewritten with `wasm-dirty --writers` (diagnostics, SNAPSHOT_RFC §4.14).
#[cfg(feature = "writer-map")]
#[repr(C, align(4096))]
struct WriterMap([u32; 1 << 20]);
#[cfg(feature = "writer-map")]
static mut WRITER_MAP: WriterMap = WriterMap([0; 1 << 20]);

/// Address of the writer map (read by `wasm-dirty --writers`; must stay a single `i32.const`).
#[cfg(feature = "writer-map")]
#[unsafe(no_mangle)]
pub extern "C" fn ff_writer_map() -> *mut u32 {
    (&raw mut WRITER_MAP).cast::<u32>()
}

// ---- memory layout, for a host that snapshots linear memory ----
// Low to high: shadow stack `[0, ff_stack_top())`, then static data with the maps inside it, then
// the heap `[ff_heap_base(), ff_heap_end())`. Only the stack and the maps may be left out of a
// snapshot; statics lie on both sides of the maps and in the page that holds `ff_heap_base()`.

/// Start of the heap. Not page-aligned; see `arena::heap_base`.
#[unsafe(no_mangle)]
pub extern "C" fn ff_heap_base() -> usize {
    crate::arena::heap_base()
}

/// End of the shadow stack, which starts at address 0.
#[unsafe(no_mangle)]
pub extern "C" fn ff_stack_top() -> usize {
    crate::arena::stack_top()
}

/// Most linear memory the sim will ever use, in bytes. One dirty-map byte per 4 KiB of it is live.
#[unsafe(no_mangle)]
pub extern "C" fn ff_max_memory() -> usize {
    crate::arena::MAX_MEMORY
}

/// Bytes reserved at `ff_dirty_map()`.
#[unsafe(no_mangle)]
pub extern "C" fn ff_dirty_map_len() -> usize {
    core::mem::size_of::<DirtyMap>()
}

/// Bytes reserved at `ff_writer_map()`.
#[cfg(feature = "writer-map")]
#[unsafe(no_mangle)]
pub extern "C" fn ff_writer_map_len() -> usize {
    core::mem::size_of::<WriterMap>()
}

/// End of the sim's heap: a snapshot of linear memory `[0, ff_heap_end())` holds the whole sim
/// (see `arena.rs`).
#[unsafe(no_mangle)]
pub extern "C" fn ff_heap_end() -> usize {
    crate::arena::heap_end()
}

/// Restart the entropy stream behind `getrandom` (see `entropy.rs`).
#[unsafe(no_mangle)]
pub extern "C" fn ff_set_rng_seed(seed: u32) {
    crate::entropy::set_seed(seed);
}

/// Boot a sim (SoftRenderer). Returns its handle, or 0 with the error in the output buffer.
///
/// # Safety
/// String arguments as described in the module docs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_sim_new(
    base_ptr: *const u8,
    base_len: usize,
    root_ptr: *const u8,
    root_len: usize,
    air: u32,
    width: u32,
    height: u32,
) -> *mut SimCore {
    // SAFETY: caller contract.
    let (base, root) = unsafe { (arg(base_ptr, base_len), arg(root_ptr, root_len)) };
    let renderer = SoftRenderer::new(ViewportDimensions { width, height, scale_factor: 1.0 });
    match SimCore::new(base, root, air != 0, width, height, renderer) {
        Ok(core) => Box::into_raw(Box::new(core)),
        Err(e) => {
            out(&e);
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `sim` must be a live handle; it is invalid afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_sim_free(sim: *mut SimCore) {
    // SAFETY: caller contract.
    drop(unsafe { Box::from_raw(sim) });
}

/// Load an input script (see `script.rs`); returns its last frame, or -1 with the error in the
/// output buffer.
///
/// # Safety
/// Handle and string as described in the module docs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_sim_load_script(s: *mut SimCore, ptr: *const u8, len: usize) -> f64 {
    // SAFETY: caller contract.
    match unsafe { sim(s).load_script(arg(ptr, len)) } {
        Ok(f) => f as f64,
        Err(e) => {
            out(&e);
            -1.0
        }
    }
}

/// Queue a key event by DOM `code`; applied at the start of the next step.
///
/// # Safety
/// Handle and string as described in the module docs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_sim_key(s: *mut SimCore, down: u32, ptr: *const u8, len: usize) {
    // SAFETY: caller contract.
    let (core, code) = unsafe { (sim(s), arg(ptr, len).to_string()) };
    core.queue(&if down != 0 { Input::KeyDown(code) } else { Input::KeyUp(code) });
}

/// Queue a mouse event (kind: 0 = move, 1 = down, 2 = up) in stage pixels.
///
/// # Safety
/// `s` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ff_sim_mouse(s: *mut SimCore, kind: u32, x: f64, y: f64) {
    // SAFETY: caller contract.
    unsafe { sim(s) }.queue(&match kind {
        1 => Input::MouseDown(x, y),
        2 => Input::MouseUp(x, y),
        _ => Input::MouseMove(x, y),
    });
}

/// Generates the handle-only exports that forward to one `SimCore` method.
macro_rules! forward {
    ($( $(#[$m:meta])* fn $name:ident($($a:ident: $t:ty),*) $(-> $r:ty)? = |$c:ident| $body:expr; )*) => {$(
        $(#[$m])*
        ///
        /// # Safety
        /// `s` must be a live handle from `ff_sim_new`.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(s: *mut SimCore $(, $a: $t)*) $(-> $r)? {
            // SAFETY: caller contract.
            let $c = unsafe { sim(s) };
            $body
        }
    )*};
}

forward! {
    /// Advance one frame.
    fn ff_sim_step() = |c| c.step();
    /// See `SimCore::set_draw_display_list`.
    fn ff_sim_set_draw_display_list(on: u32) = |c| c.set_draw_display_list(on != 0);
    fn ff_sim_steps() -> f64 = |c| c.steps() as f64;
    fn ff_sim_frame_rate() -> f64 = |c| c.frame_rate();
    fn ff_sim_root_frame() -> i32 = |c| c.root_frame();
    fn ff_sim_time_ms() -> f64 = |c| c.sim_time_ms();
    /// GC pacing work factors (experiments; see `SimCore::set_gc_pacing`).
    fn ff_sim_set_gc_pacing(sleep: f64, min_sleep: u32, mark: f64, trace: f64, keep: f64, drop: f64, free: f64)
        = |c| c.set_gc_pacing(sleep, min_sleep as usize, mark, trace, keep, drop, free);
    /// AS3 `trace` lines since the last call (string result).
    fn ff_sim_take_trace() -> usize = |c| out(&c.take_trace());
    /// Fetches since the last call (string result).
    fn ff_sim_take_fetch_log() -> usize = |c| out(&c.take_fetch_log());
    /// Cumulative renderer usage as JSON (string result).
    fn ff_sim_render_counts() -> usize = |c| out(&c.render_counts_json());
    /// GC phase, live `Gc` count and (with `heapstats`) live-heap counters as JSON.
    fn ff_sim_mem_stats() -> usize = |c| out(&c.mem_stats_json());
    /// `loadBytes` / `uncompress` buffer counters as JSON (string result).
    fn ff_sim_bytearray_stats() -> usize = |_c| out(&crate::bytearray_stats_json());
    /// Display-list fingerprint hash, 16 hex digits (string result).
    fn ff_sim_display_fingerprint(max_depth: u32) -> usize
        = |c| out(&format!("{:016x}", c.display_fingerprint(max_depth as usize).0));
    /// TASK-008 Part B (feature `sim-audio`): enable/disable deterministic audio mixing.
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_set_mixing(on: u32) = |c| c.set_audio_mixing(on != 0);
    /// TASK-008 Part B (feature `sim-audio`): suppress host PCM emission during resimulation.
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_set_suppress(suppress: u32) = |c| c.set_audio_suppress_output(suppress != 0);
    /// TASK-008 Part B (feature `sim-audio`): JSON snapshot of deterministic mixer counters.
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_stats() -> usize = |c| out(&c.audio_stats_json());
    /// TASK-008 Part B (feature `sim-audio`): 16-hex FNV-1a hash of last mixed PCM frame.
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_pcm_hash() -> usize = |c| out(&c.audio_last_pcm_hash());
    /// TASK-008 Part B (feature `sim-audio`): number of f32 samples emitted on last step (0 if suppressed).
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_emitted_len() -> usize = |c| c.audio_emitted_pcm_len();
    /// TASK-008 Part B (feature `sim-audio`): pointer to emitted f32 PCM buffer in linear memory.
    #[cfg(feature = "sim-audio")]
    fn ff_sim_audio_emitted_ptr() -> *const f32 = |c| c.audio_emitted_pcm_ptr();
    /// TASK-009 (feature `gc-sidetable`): JSON snapshot of out-of-band GC side-table counters.
    #[cfg(feature = "gc-sidetable")]
    fn ff_sim_gc_sidetable_stats() -> usize = |_c| out(&crate::gc_sidetable_stats_json());
    /// TASK-010 (feature `gc-color-bitmap`): JSON snapshot of the sizes and counters of the GC color bitmap.
    #[cfg(feature = "gc-color-bitmap")]
    fn ff_sim_gc_color_bitmap_stats() -> usize = |_c| out(&crate::gc_color_bitmap_stats_json());
    /// TASK-010 (feature `gc-cycle-stats`): JSON snapshot of the counters of the running GC cycle.
    #[cfg(feature = "gc-cycle-stats")]
    fn ff_sim_gc_cycle_stats() -> usize = |_c| out(&crate::gc_cycle_stats_json());
    /// TASK-011 (feature `gc-weak-diag`): drain per-frame WhiteWeak transition & upgrade diagnostics as JSON.
    #[cfg(feature = "gc-weak-diag")]
    fn ff_sim_gc_weak_diag_take() -> usize = |_c| out(&crate::gc_weak_diag_take_json());
    /// TASK-011 (feature `avm2-profile`): set AVM2 profiler mode (0=off, 1=seen-only, 2=full timing).
    #[cfg(feature = "avm2-profile")]
    fn ff_sim_avm_prof_mode(mode: u32) = |_c| crate::avm_prof_set_mode(mode);
    /// TASK-011 (feature `avm2-profile`): drain AVM2 profiling window as JSON.
    #[cfg(feature = "avm2-profile")]
    fn ff_sim_avm_prof_take(commit_seen: u32) -> usize = |_c| out(&crate::avm_prof_take_json(commit_seen != 0));
    /// TASK-012B (feature `soft-present`): rasterize current stage into straight-RGBA framebuffer.
    #[cfg(feature = "soft-present")]
    fn ff_sim_present() = |c| c.present_frame();
    /// TASK-012B (feature `soft-present`): pointer to straight-RGBA framebuffer in linear memory.
    #[cfg(feature = "soft-present")]
    fn ff_sim_frame_ptr() -> *const u8 = |c| c.frame_rgba_ptr();
    /// TASK-012B (feature `soft-present`): byte length of straight-RGBA framebuffer.
    #[cfg(feature = "soft-present")]
    fn ff_sim_frame_len() -> usize = |c| c.frame_rgba_len();
    /// TASK-012B (feature `soft-present`): framebuffer width in pixels.
    #[cfg(feature = "soft-present")]
    fn ff_sim_frame_width() -> u32 = |c| c.frame_width();
    /// TASK-012B (feature `soft-present`): framebuffer height in pixels.
    #[cfg(feature = "soft-present")]
    fn ff_sim_frame_height() -> u32 = |c| c.frame_height();
    /// TASK-012B (feature `soft-present`): JSON stats + 64-bit FNV-1a pixel hash of presented frame.
    #[cfg(feature = "soft-present")]
    fn ff_sim_frame_stats() -> usize = |c| out(&c.frame_stats_json());
}
