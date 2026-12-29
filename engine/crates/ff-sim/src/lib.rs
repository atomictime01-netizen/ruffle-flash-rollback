//! ff-sim: a headless Ruffle instance with only in-memory, frame-drained backends.
//!
//! [`SimCore`] is target-independent. The WASM build wraps it as the JS class `Sim` (the netplay
//! sim; [`soft::SoftRenderer`], which rasterizes `BitmapData.draw` on the CPU and never draws the
//! stage). The native build is used by `ff-shot` to render frames to PNG with wgpu,
//! so menu input scripts can be authored by looking at screenshots.
//!
//! Determinism status (Phase 0/1): fixed-step `Player::step_frame`, sim clock for `getTimer`,
//! fixed-date locale (seeds `Math.random`), loads drained once per step. Still open: audio clock,
//! EditText caret blink (chrono).
//! See docs/SNAPSHOT_RFC.md §2 and §4.

#[cfg(target_family = "wasm")]
pub mod arena;
#[cfg(all(target_family = "wasm", not(feature = "heapstats")))]
#[global_allocator]
static GLOBAL: arena::SimAlloc = arena::SimAlloc;
#[cfg(feature = "sim-audio")]
pub mod audio;
pub mod counting;
#[cfg(all(feature = "heapstats", target_family = "wasm"))]
pub mod heapstats;
#[cfg(target_family = "wasm")]
pub mod entropy;
pub mod host;
mod keys;
mod navigator;
pub mod script;
pub mod soft;

use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::executor::LocalPool;
#[cfg(not(feature = "sim-audio"))]
use ruffle_core::backend::audio::NullAudioBackend;
use ruffle_core::backend::locale::DeterministicLocaleBackend;
use ruffle_core::ff_clock::{self, ClockState};
use ruffle_core::backend::log::LogBackend;
use ruffle_core::backend::storage::MemoryStorageBackend;
use ruffle_core::backend::ui::NullUiBackend;
use ruffle_core::events::MouseButton;
use ruffle_core::limits::ExecutionLimit;
use ruffle_core::tag_utils::SwfMovieData;
use ruffle_core::{LoadBehavior, Player, PlayerBuilder, PlayerEvent, PlayerRuntime};
use ruffle_render::backend::RenderBackend;
use url::Url;

use counting::{Counting, RenderCounters, RenderCounts};
use navigator::{FetchLog, SimNavigator};
use script::{Input, Script};

pub use ruffle_core;
pub use ruffle_render;

struct SimLog {
    lines: Rc<RefCell<Vec<String>>>,
}

impl LogBackend for SimLog {
    fn avm_trace(&self, message: &str) {
        self.lines.borrow_mut().push(format!("trace: {message}"));
    }

    fn avm_warning(&self, message: &str) {
        self.lines.borrow_mut().push(format!("warning: {message}"));
    }
}

/// Routes Ruffle's internal `tracing` output (warn and above) to the host log.
struct HostWriter;

impl std::io::Write for HostWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let s = String::from_utf8_lossy(buf);
        let s = s.trim_end();
        if !s.is_empty() {
            host::log(s);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn install_hooks() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            host::log(&format!("PANIC: {info}"));
            default(info);
        }));
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .with_writer(|| HostWriter)
            .try_init();
    });
}

/// Movie stage size in pixels, read from the SWF header of a host file.
pub fn movie_size(root: &str) -> Result<(u32, u32), String> {
    let bytes = host::read_file(root).ok_or_else(|| format!("host has no file '{root}'"))?;
    let movie = SwfMovieData::from_data(&bytes, format!("file:///{root}"), None, None)
        .map_err(|e| format!("invalid SWF: {e}"))?;
    Ok((
        movie.width().to_pixels().round() as u32,
        movie.height().to_pixels().round() as u32,
    ))
}

pub struct SimCore {
    player: Arc<Mutex<Player>>,
    pool: LocalPool,
    trace: Rc<RefCell<Vec<String>>>,
    fetch_log: Rc<RefCell<FetchLog>>,
    pending: Vec<PlayerEvent>,
    script: Script,
    steps: u64,
    render_counters: Arc<RenderCounters>,
    draw_display_list: bool,
    /// This sim's clock (`ruffle_core::ff_clock`, which is process-global): installed around
    /// boot and every step, so several sims in one process each keep their own.
    clock: ClockState,
}

/// FNV-1a: a fixed, platform-independent hash for fingerprints (no RandomState).
pub fn fnv1a(bytes: &[u8], mut h: u64) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl SimCore {
    /// Boot a movie. `base_url` is the folder URL the movie believes it was loaded from
    /// (e.g. `file:///ssf2/`); `root` is the movie path relative to it (e.g. `SSF2Portable.swf`).
    pub fn new(
        base_url: &str,
        root: &str,
        air: bool,
        width: u32,
        height: u32,
        renderer: impl RenderBackend + 'static,
    ) -> Result<SimCore, String> {
        install_hooks();
        let base = Url::parse(base_url).map_err(|e| format!("bad base url: {e}"))?;
        let root_url = base.join(root).map_err(|e| format!("bad root: {e}"))?;
        let bytes = host::read_file(root).ok_or_else(|| format!("host has no file '{root}'"))?;
        let movie = SwfMovieData::from_data(&bytes, root_url.to_string(), None, None)
            .map_err(|e| format!("invalid SWF: {e}"))?;

        ff_clock::set_state(ClockState::default());
        let pool = LocalPool::new();
        let fetch_log = Rc::new(RefCell::new(FetchLog::default()));
        let trace = Rc::new(RefCell::new(Vec::new()));
        let navigator = SimNavigator::new(pool.spawner(), base, fetch_log.clone());

        let renderer = Counting::new(renderer);
        let render_counters = renderer.counters.clone();
        let builder = PlayerBuilder::new()
            .with_renderer(renderer);
        #[cfg(feature = "sim-audio")]
        let builder = builder.with_audio(audio::SimAudio::new());
        #[cfg(not(feature = "sim-audio"))]
        let builder = builder.with_audio(NullAudioBackend::new());
        let player = builder
            .with_navigator(navigator)
            .with_log(SimLog { lines: trace.clone() })
            .with_storage(Box::new(MemoryStorageBackend::new()))
            .with_ui(NullUiBackend::new())
            .with_locale(DeterministicLocaleBackend::default())
            .with_player_runtime(if air { PlayerRuntime::AIR } else { PlayerRuntime::FlashPlayer })
            .with_load_behavior(LoadBehavior::Blocking)
            .with_max_execution_duration(Duration::from_secs(60))
            .with_viewport_dimensions(width, height, 1.0)
            .with_autoplay(true)
            .with_movie(movie)
            .build();
        // ff/patches: getTimer() follows step_frame, not the wall clock.
        player.lock().unwrap().enable_sim_clock();

        Ok(SimCore {
            player,
            pool,
            trace,
            fetch_log,
            pending: Vec::new(),
            script: Script::default(),
            steps: 0,
            render_counters,
            draw_display_list: false,
            clock: ff_clock::state(),
        })
    }

    pub fn player(&self) -> &Arc<Mutex<Player>> {
        &self.player
    }

    pub fn load_script(&mut self, text: &str) -> Result<u64, String> {
        self.script = Script::parse(text)?;
        Ok(self.script.last_frame())
    }

    pub fn queue(&mut self, input: &Input) {
        let event = match input {
            Input::KeyDown(code) | Input::KeyUp(code) => {
                let key = keys::key_descriptor(
                    code,
                    &script::key_for_code(code),
                    script::location_for_code(code),
                );
                if matches!(input, Input::KeyDown(_)) {
                    PlayerEvent::KeyDown { key }
                } else {
                    PlayerEvent::KeyUp { key }
                }
            }
            Input::MouseMove(x, y) => PlayerEvent::MouseMove { x: *x, y: *y },
            Input::MouseDown(x, y) => PlayerEvent::MouseDown {
                x: *x,
                y: *y,
                button: MouseButton::Left,
                index: None,
            },
            Input::MouseUp(x, y) => PlayerEvent::MouseUp {
                x: *x,
                y: *y,
                button: MouseButton::Left,
            },
        };
        self.pending.push(event);
    }

    /// Also walk the display list after each step (`render_no_draw`), as Ruffle's own player
    /// does. Off by default: the sim only fires `Event.RENDER` (`run_render_event`), which is
    /// all gameplay depends on; drawing is for frames that are shown.
    pub fn set_draw_display_list(&mut self, on: bool) {
        self.draw_display_list = on;
    }

    /// Advance exactly one movie frame:
    /// script inputs → queued inputs → preload → step_frame → drain loads → RENDER.
    pub fn step(&mut self) {
        let frame = self.steps + 1;
        ff_clock::set_state(self.clock);
        let scripted: Vec<Input> = self.script.at(frame).to_vec();
        for input in &scripted {
            self.queue(input);
        }
        {
            let mut player = self.player.lock().unwrap();
            for event in self.pending.drain(..) {
                player.handle_event(event);
            }
            player.preload(&mut ExecutionLimit::none());
            // ff/patches: fixed-dt single frame (no accumulator, no audio skew).
            player.step_frame();
        }
        // Loader futures lock the player themselves, so the lock must be released here.
        self.pool.run_until_stalled();
        if self.draw_display_list {
            self.player.lock().unwrap().render_no_draw();
        } else {
            self.player.lock().unwrap().run_render_event();
        }
        // The clock reads the frame's end time until the next step (as the old JS shim did).
        let sim_ms = self.player.lock().unwrap().sim_time_ms().unwrap_or(0.0);
        ff_clock::set_sim_time_ms(sim_ms);
        self.clock = ff_clock::state();
        self.steps = frame;
    }

    /// GC collection phase (0 sleeping, 1 marking, 2 marked, 3 sweeping) and live `Gc` count.
    pub fn gc_stats(&self) -> (u8, usize) {
        self.player.lock().unwrap().debug_gc_stats()
    }

    /// GC pacing work factors (experiments in SNAPSHOT_RFC §4.11; upstream uses gc-arena's default).
    pub fn set_gc_pacing(&self, sleep: f64, min_sleep: usize, mark: f64, trace: f64, keep: f64, drop: f64, free: f64) {
        self.player.lock().unwrap().ff_set_gc_pacing(sleep, min_sleep, mark, trace, keep, drop, free);
    }

    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub fn frame_rate(&self) -> f64 {
        self.player.lock().unwrap().frame_rate()
    }

    pub fn root_frame(&self) -> i32 {
        self.player.lock().unwrap().current_frame().map_or(-1, i32::from)
    }

    pub fn sim_time_ms(&self) -> f64 {
        self.player.lock().unwrap().sim_time_ms().unwrap_or(-1.0)
    }

    /// Cumulative renderer usage (offscreen draws = `BitmapData.draw` of vectors, etc.).
    pub fn render_counts(&self) -> RenderCounts {
        self.render_counters.snapshot()
    }

    /// Histogram of what offscreen draws contained (commands, fills, blends, transforms).
    pub fn offscreen_report(&self) -> String {
        self.render_counters.offscreen_report()
    }

    /// Display-list fingerprint hash, 16 hex digits (string result).
    pub fn display_fingerprint(&self, max_depth: usize) -> (u64, Vec<String>) {
        let lines = self.player.lock().unwrap().debug_display_list(max_depth);
        let mut h = 0xcbf29ce484222325;
        for line in &lines {
            h = fnv1a(line.as_bytes(), h);
            h = fnv1a(b"\n", h);
        }
        (h, lines)
    }

    pub fn take_trace(&mut self) -> String {
        let lines: Vec<String> = self.trace.borrow_mut().drain(..).collect();
        lines.join("\n")
    }

    pub fn take_fetch_log(&mut self) -> String {
        let mut log = self.fetch_log.borrow_mut();
        let mut out = format!(
            "[fetches={} misses={} bytes={}]",
            log.fetches, log.misses, log.bytes
        );
        for line in log.entries.drain(..) {
            let _ = write!(out, "\n{line}");
        }
        out
    }
}

/// JSON views of the sim's counters, for the host interface (`abi.rs`) and tools.
impl SimCore {
    /// Cumulative renderer usage.
    pub fn render_counts_json(&self) -> String {
        let c = self.render_counts();
        format!(
            "{{\"offscreen_draws\":{},\"offscreen_commands\":{},\"offscreen_pixels\":{},\"filters\":{},\"readbacks\":{},\"shapes_registered\":{},\"bitmaps_registered\":{},\"texture_updates\":{}}}",
            c.offscreen_draws, c.offscreen_commands, c.offscreen_pixels, c.filters, c.readbacks,
            c.shapes_registered, c.bitmaps_registered, c.texture_updates
        )
    }

    /// `{"phase":..., "objects":..., "heap":{...}}`: GC phase and live `Gc` count, plus live-heap
    /// counters when built with the `heapstats` feature (else `"heap":null`).
    pub fn mem_stats_json(&self) -> String {
        let (phase, objects) = self.gc_stats();
        #[cfg(all(feature = "heapstats", target_family = "wasm"))]
        let heap = crate::heapstats::json();
        #[cfg(not(all(feature = "heapstats", target_family = "wasm")))]
        let heap = "null";
        format!("{{\"phase\":{phase},\"objects\":{objects},\"heap\":{heap}}}")
    }

    #[cfg(feature = "sim-audio")]
    pub fn set_audio_mixing(&self, on: bool) {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        if let Some(a) = any.downcast_mut::<audio::SimAudio>() {
            a.set_mixing_enabled(on);
        }
    }

    #[cfg(feature = "sim-audio")]
    pub fn set_audio_suppress_output(&self, suppress: bool) {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        if let Some(a) = any.downcast_mut::<audio::SimAudio>() {
            a.set_suppress_output(suppress);
        }
    }

    #[cfg(feature = "sim-audio")]
    pub fn audio_stats_json(&self) -> String {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        any.downcast_mut::<audio::SimAudio>()
            .map(|a| a.stats_json())
            .unwrap_or_else(|| "null".to_string())
    }

    #[cfg(feature = "sim-audio")]
    pub fn audio_last_pcm_hash(&self) -> String {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        let h = any
            .downcast_mut::<audio::SimAudio>()
            .map(|a| a.last_pcm_hash())
            .unwrap_or(0);
        format!("{h:016x}")
    }

    #[cfg(feature = "sim-audio")]
    pub fn audio_emitted_pcm_len(&self) -> usize {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        any.downcast_mut::<audio::SimAudio>()
            .map(|a| a.emitted_pcm_len())
            .unwrap_or(0)
    }

    #[cfg(feature = "sim-audio")]
    pub fn audio_emitted_pcm_ptr(&self) -> *const f32 {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.audio_mut();
        any.downcast_mut::<audio::SimAudio>()
            .map(|a| a.emitted_pcm_ptr())
            .unwrap_or(std::ptr::null())
    }

    /// TASK-012B (feature `soft-present`): rasterize the current stage display list into SoftRenderer's
    /// straight-RGBA framebuffer. Never call during intermediate rollback replay steps.
    #[cfg(feature = "soft-present")]
    pub fn present_frame(&mut self) {
        ff_clock::set_state(self.clock);
        self.player.lock().unwrap().render();
        self.clock = ff_clock::state();
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_rgba_ptr(&self) -> *const u8 {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.renderer_mut();
        any.downcast_mut::<Counting<soft::SoftRenderer>>()
            .map(|c| c.inner.frame_rgba().as_ptr())
            .unwrap_or(std::ptr::null())
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_rgba_len(&self) -> usize {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.renderer_mut();
        any.downcast_mut::<Counting<soft::SoftRenderer>>()
            .map(|c| c.inner.frame_rgba().len())
            .unwrap_or(0)
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_width(&self) -> u32 {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.renderer_mut();
        any.downcast_mut::<Counting<soft::SoftRenderer>>()
            .map(|c| c.inner.frame_dimensions().0)
            .unwrap_or(0)
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_height(&self) -> u32 {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.renderer_mut();
        any.downcast_mut::<Counting<soft::SoftRenderer>>()
            .map(|c| c.inner.frame_dimensions().1)
            .unwrap_or(0)
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_stats_json(&self) -> String {
        let mut p = self.player.lock().unwrap();
        let any: &mut dyn std::any::Any = p.renderer_mut();
        if let Some(c) = any.downcast_mut::<Counting<soft::SoftRenderer>>() {
            let (w, h, cmds, caches) = c.inner.frame_stats();
            let hash = fnv1a(c.inner.frame_rgba(), 0xcbf29ce484222325);
            format!(
                "{{\"width\":{w},\"height\":{h},\"commands\":{cmds},\"cache_entries\":{caches},\"rgba_hash\":\"{hash:016x}\"}}"
            )
        } else {
            "null".to_string()
        }
    }
}

/// `loadBytes` / `uncompress` buffer counters (process-wide).
pub fn bytearray_stats_json() -> String {
    let parts: Vec<String> = ruffle_core::ff_stats::bytearray_snapshot()
        .iter()
        .map(|(k, v)| format!("\"{k}\":{v}"))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// TASK-009 (feature `gc-sidetable`): exact side-table diagnostics from `gc-arena`.
#[cfg(feature = "gc-sidetable")]
pub fn gc_sidetable_stats_json() -> String {
    let s = gc_arena::last_sidetable_stats();
    format!(
        "{{\"header_size\":{},\"header_align\":{},\"slot_entry_size\":{},\"colors_len_bytes\":{},\"colors_cap_bytes\":{},\"links_len\":{},\"links_cap\":{},\"live_slots\":{},\"free_list_len\":{},\"peak_slots\":{},\"total_allocs\":{},\"reused_slots\":{},\"total_frees\":{},\"colors_grows\":{},\"links_grows\":{},\"weak_only_drops\":{},\"total_gc_count\":{},\"allocation_debt\":{:.3}}}",
        s.header_size,
        s.header_align,
        s.slot_entry_size,
        s.colors_len_bytes,
        s.colors_cap_bytes,
        s.links_len,
        s.links_cap,
        s.live_slots,
        s.free_list_len,
        s.peak_slots,
        s.total_allocs,
        s.reused_slots,
        s.total_frees,
        s.colors_grows,
        s.links_grows,
        s.weak_only_drops,
        s.total_gc_count,
        s.allocation_debt,
    )
}

/// TASK-010 (feature `gc-color-bitmap`): sizes and counters of the GC color bitmap.
#[cfg(feature = "gc-color-bitmap")]
pub fn gc_color_bitmap_stats_json() -> String {
    let s = gc_arena::last_color_bitmap_stats();
    let mut json = String::from("{");
    for (key, value) in [
        ("header_size", s.header_size as u64),
        ("header_align", s.header_align as u64),
        ("granularity_bytes", s.granularity_bytes as u64),
        ("chunk_bytes", s.chunk_bytes as u64),
        ("block_bytes", s.block_bytes as u64),
        ("dir_len", s.dir_len as u64),
        ("dir_cap", s.dir_cap as u64),
        ("dir_bytes_committed", s.dir_bytes_committed as u64),
        ("active_chunks", s.active_chunks as u64),
        ("blocks_len_bytes", s.blocks_len_bytes as u64),
        ("blocks_cap_bytes", s.blocks_cap_bytes as u64),
        ("total_reserved_bytes", s.total_reserved_bytes as u64),
        ("total_committed_bytes", s.total_committed_bytes as u64),
        ("dir_addr", s.dir_addr as u64),
        ("blocks_addr", s.blocks_addr as u64),
        ("min_gc_addr", s.min_gc_addr as u64),
        ("max_gc_addr", s.max_gc_addr as u64),
        ("addr_span_bytes", s.addr_span_bytes as u64),
        ("dir_grows", s.dir_grows as u64),
        ("blocks_grows", s.blocks_grows as u64),
        ("alloc_count", s.alloc_count as u64),
        ("free_count", s.free_count as u64),
        ("weak_only_drops", s.weak_only_drops as u64),
        ("collisions", s.collisions as u64),
        ("total_gc_count", s.total_gc_count as u64),
    ] {
        let _ = write!(json, "\"{key}\":{value},");
    }
    let _ = write!(json, "\"allocation_debt\":{:.3}}}", s.allocation_debt);
    json
}

/// TASK-010 (feature `gc-cycle-stats`): counters of the running GC cycle.
#[cfg(feature = "gc-cycle-stats")]
pub fn gc_cycle_stats_json() -> String {
    let s = gc_arena::last_cycle_stats();
    let mut json = String::from("{");
    for (key, value) in [
        ("allocated", s.allocated as u64),
        ("dropped", s.dropped as u64),
        ("freed", s.freed as u64),
        ("marked", s.marked as u64),
        ("traced", s.traced as u64),
        ("remembered", s.remembered as u64),
        ("gray_again", s.gray_again as u64),
        ("cycles", s.cycles as u64),
    ] {
        let _ = write!(json, "\"{key}\":{value},");
    }
    let _ = write!(json, "\"debt\":{:.3}}}", s.debt);
    json
}

/// TASK-011 (feature `gc-weak-diag`): WhiteWeak transition & sweep-upgrade diagnostics (takes/resets per-frame accumulator).
#[cfg(feature = "gc-weak-diag")]
pub fn gc_weak_diag_take_json() -> String {
    let s = gc_arena::take_weak_diag_frame();
    let mut json = String::from("{");
    for (k, v) in [
        ("entries", s.entries),
        ("exits_strong", s.exits_strong),
        ("exits_resurrect", s.exits_resurrect),
        ("exits_sweep_live", s.exits_sweep_live),
        ("exits_sweep_dead", s.exits_sweep_dead),
        ("distinct_objects", s.distinct_objects),
        ("mark_to_sweep_events", s.mark_to_sweep_events),
        ("mark_to_sweep_ww_total", s.mark_to_sweep_ww_total),
        ("mark_to_sweep_ww_live", s.mark_to_sweep_ww_live),
        ("sweep_upgrades_total", s.sweep_upgrades_total),
        ("sweep_upgrades_live_ok", s.sweep_upgrades_live_ok),
        ("sweep_upgrades_rejected_ww", s.sweep_upgrades_rejected_ww),
        ("sweep_upgrades_rejected_dead", s.sweep_upgrades_rejected_dead),
        ("other_phase_upgrades", s.other_phase_upgrades),
    ] {
        let _ = write!(json, "\"{k}\":{v},");
    }
    let write_vec = |out: &mut String, name: &str, v: &[u32], comma: bool| {
        let _ = write!(out, "\"{name}\":[");
        for (i, &p) in v.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{p}");
        }
        out.push(']');
        if comma {
            out.push(',');
        }
    };
    write_vec(&mut json, "header_pages", &s.header_pages, true);
    write_vec(&mut json, "entry_header_pages", &s.entry_header_pages, true);
    write_vec(&mut json, "exit_strong_header_pages", &s.exit_strong_header_pages, true);
    write_vec(&mut json, "mark_to_sweep_live_pages", &s.mark_to_sweep_live_pages, false);
    json.push('}');
    json
}

/// TASK-011 (feature `avm2-profile`): control AVM2 method profiler mode (0=off, 1=seen-only, 2=full timing).
#[cfg(feature = "avm2-profile")]
pub fn avm_prof_set_mode(mode: u32) {
    tracy_client::set_mode(mode);
}

/// TASK-011 (feature `avm2-profile`): drain current AVM2 profiling window as JSON.
#[cfg(feature = "avm2-profile")]
pub fn avm_prof_take_json(commit_seen: bool) -> String {
    tracy_client::take_window_json(commit_seen)
}

#[cfg(target_family = "wasm")]
pub mod abi;
