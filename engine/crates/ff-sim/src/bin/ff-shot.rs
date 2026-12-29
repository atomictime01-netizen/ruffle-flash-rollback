//! ff-shot: run ff-sim natively with a wgpu renderer and save chosen frames as PNG.
//!
//! Used to author input scripts (menu navigation) by looking at what the sim shows. The same
//! script then drives the WASM sim in tools/sim-runner. Native and WASM runs are not expected to
//! be bit-identical (host libm), but menu layout and input timing are.
//!
//! ```text
//! cargo run --release -p ff-sim --features shot --bin ff-shot -- \
//!     --game local/game --frames 400 --every 50 --out local/shots
//!     [--root SSF2Portable.swf] [--air] [--script scripts/ssf2-to-match.txt] [--at 120,180]
//!     [--trace] [--null | --soft] [--fp-every 30] [--fp-dump 1500] [--counts-csv local/counts.csv]
//! ```
//! `--null` swaps in NullRenderer (what the WASM sim uses; no screenshots) so the display-list
//! fingerprints of a wgpu run and a null run can be compared: any difference means gameplay
//! depends on rasterization (e.g. `BitmapData.draw` collision masks). `--soft` uses the sim's own
//! CPU renderer (SoftRenderer, what the WASM sim uses since Phase 1); it should match wgpu.

#[cfg(feature = "memprof")]
mod memprof {
    //! Sampling heap profiler: every allocation of 256 KiB or more is recorded with its call
    //! stack; smaller ones are sampled once per 256 KiB allocated, each sample standing for
    //! 256 KiB. Samples are dropped when freed, so a report shows where the live heap was
    //! allocated. Build with debug line tables so call stacks resolve to names.
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::backtrace::Backtrace;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed};

    const INTERVAL: usize = 256 * 1024;
    pub static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub static PEAK: AtomicUsize = AtomicUsize::new(0);
    static COUNTDOWN: AtomicIsize = AtomicIsize::new(INTERVAL as isize);

    pub struct Sample {
        pub size: usize,
        pub weight: usize,
        pub stack: Backtrace,
    }
    pub static SAMPLES: Mutex<Option<HashMap<usize, Sample>>> = Mutex::new(None);

    thread_local! {
        static BUSY: Cell<bool> = const { Cell::new(false) };
    }

    fn guarded(f: impl FnOnce()) {
        BUSY.with(|busy| {
            if !busy.replace(true) {
                f();
                busy.set(false);
            }
        });
    }

    fn on_alloc(p: *mut u8, size: usize) {
        let live = LIVE.fetch_add(size, Relaxed) + size;
        PEAK.fetch_max(live, Relaxed);
        let weight = if size >= INTERVAL {
            size
        } else {
            let left = COUNTDOWN.fetch_sub(size as isize, Relaxed) - size as isize;
            if left > 0 {
                return;
            }
            COUNTDOWN.fetch_add(INTERVAL as isize, Relaxed);
            INTERVAL
        };
        guarded(|| {
            let stack = Backtrace::force_capture();
            if let Ok(mut map) = SAMPLES.lock() {
                map.get_or_insert_with(HashMap::new).insert(p as usize, Sample { size, weight, stack });
            }
        });
    }

    fn on_free(p: *mut u8, size: usize) {
        LIVE.fetch_sub(size, Relaxed);
        guarded(|| {
            if let Ok(mut map) = SAMPLES.lock() {
                if let Some(map) = map.as_mut() {
                    map.remove(&(p as usize));
                }
            }
        });
    }

    pub struct Prof;

    unsafe impl GlobalAlloc for Prof {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { System.alloc(layout) };
            if !p.is_null() {
                on_alloc(p, layout.size());
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let p = unsafe { System.alloc_zeroed(layout) };
            if !p.is_null() {
                on_alloc(p, layout.size());
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            on_free(ptr, layout.size());
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let p = unsafe { System.realloc(ptr, layout, new_size) };
            if !p.is_null() {
                on_free(ptr, layout.size());
                on_alloc(p, new_size);
            }
            p
        }
    }

    #[global_allocator]
    static GLOBAL: Prof = Prof;

    /// Frames that say nothing about who owns the memory.
    fn plumbing(name: &str) -> bool {
        const SKIP: &[&str] = &[
            "std::", "core::", "alloc::", "<alloc::", "<core::", "<std::", "hashbrown::", "<hashbrown::",
            "smallvec::", "<smallvec::", "ff_shot::memprof", "backtrace", "__rust", "RtlUserThread",
            "BaseThreadInitThunk", "indexmap::", "<indexmap::", "gc_arena::", "<gc_arena::", "fnv::",
        ];
        SKIP.iter().any(|s| name.starts_with(s)) || name.starts_with("<unknown")
    }

    /// Owner key: `[gc] ` if allocated through gc-arena, then the first three non-plumbing frames.
    fn owner(stack: &Backtrace) -> String {
        let text = stack.to_string();
        let mut gc = false;
        let mut names = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            let Some((idx, name)) = line.split_once(": ") else { continue };
            if idx.parse::<usize>().is_err() {
                continue;
            }
            if name.contains("gc_arena") {
                gc = true;
            }
            if plumbing(name) {
                continue;
            }
            let name = match name.rfind("::h") {
                Some(i) if name[i + 3..].chars().all(|c| c.is_ascii_hexdigit()) => &name[..i],
                _ => name,
            };
            names.push(name.to_string());
            if names.len() == 3 {
                break;
            }
        }
        format!("{}{}", if gc { "[gc] " } else { "" }, names.join(" < "))
    }

    /// Print live bytes by owner, largest first.
    pub fn report(label: &str, top: usize) {
        // Nothing allocated while reporting is sampled (and the samples lock is never re-entered).
        BUSY.with(|busy| busy.set(true));
        report_inner(label, top);
        BUSY.with(|busy| busy.set(false));
    }

    fn report_inner(label: &str, top: usize) {
        let live = LIVE.load(Relaxed);
        let peak = PEAK.load(Relaxed);
        let samples: Vec<(usize, usize, String)> = {
            let guard = SAMPLES.lock().unwrap();
            let Some(map) = guard.as_ref() else { return };
            map.values().map(|s| (s.size, s.weight, owner(&s.stack))).collect()
        };
        let mut by: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for (size, weight, o) in samples {
            let e = by.entry(o).or_default();
            e.0 += weight;
            e.1 += 1;
            e.2 = e.2.max(size);
        }
        let sampled: usize = by.values().map(|v| v.0).sum();
        let gc: usize = by.iter().filter(|(k, _)| k.starts_with("[gc]")).map(|(_, v)| v.0).sum();
        let mut rows: Vec<_> = by.into_iter().collect();
        rows.sort_by(|a, b| b.1.0.cmp(&a.1.0));
        let mb = |b: usize| b as f64 / (1 << 20) as f64;
        println!(
            "mem@{label}: live {:.1} MB (peak {:.1}), sampled {:.1} MB, of which gc-arena {:.1} MB",
            mb(live), mb(peak), mb(sampled), mb(gc)
        );
        println!("{:>9} {:>6} {:>8} {:>9}  owner", "MB", "%", "samples", "max_KB");
        for (o, (w, n, max)) in rows.iter().take(top) {
            println!("{:>9.1} {:>5.1}% {:>8} {:>9}  {}", mb(*w), 100.0 * *w as f64 / sampled as f64, n, max / 1024, o);
        }
    }
}

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use std::io::Write as _;

use ff_sim::counting::Counting;
use ff_sim::ruffle_render::backend::ViewportDimensions;
use ff_sim::ruffle_render::backend::null::NullRenderer;
use ff_sim::soft::SoftRenderer;
use ff_sim::{SimCore, host, movie_size};
use ruffle_render_wgpu::backend::{WgpuRenderBackend, create_wgpu_instance, request_adapter_and_device};
use ruffle_render_wgpu::descriptors::Descriptors;
use ruffle_render_wgpu::target::TextureTarget;
use ruffle_render_wgpu::wgpu;

struct Args {
    game: PathBuf,
    root: String,
    air: bool,
    frames: u64,
    every: u64,
    at: Vec<u64>,
    script: Option<PathBuf>,
    out: PathBuf,
    trace: bool,
    null: bool,
    soft: bool,
    fp_every: u64,
    fp_dump: Vec<u64>,
    counts_csv: Option<PathBuf>,
    orphans_at: Vec<u64>,
    draw_every_frame: bool,
    check_prune: bool,
    as3_profile_from: Option<u64>,
    mem_report: Vec<u64>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        game: PathBuf::from("local/game"),
        root: "SSF2Portable.swf".into(),
        air: false,
        frames: 300,
        every: 0,
        at: Vec::new(),
        script: None,
        out: PathBuf::from("local/shots"),
        trace: false,
        null: false,
        soft: false,
        fp_every: 0,
        fp_dump: Vec::new(),
        counts_csv: None,
        orphans_at: Vec::new(),
        draw_every_frame: false,
        check_prune: false,
        as3_profile_from: None,
        mem_report: Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--game" => a.game = val()?.into(),
            "--root" => a.root = val()?,
            "--air" => a.air = true,
            "--frames" => a.frames = val()?.parse().map_err(|_| "bad --frames")?,
            "--every" => a.every = val()?.parse().map_err(|_| "bad --every")?,
            "--at" => {
                a.at = val()?
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.trim().parse::<u64>().map_err(|_| format!("bad --at '{s}'")))
                    .collect::<Result<_, _>>()?
            }
            "--script" => a.script = Some(val()?.into()),
            "--out" => a.out = val()?.into(),
            "--trace" => a.trace = true,
            "--null" => a.null = true,
            "--soft" => a.soft = true,
            // Walk/draw the display list after every step, not only for screenshots.
            "--draw-every-frame" => a.draw_every_frame = true,
            // Audit every pruned frame-script walk for skipped work (slow).
            "--check-prune" => a.check_prune = true,
            // Per-method AS3 profile from this frame to the end (wall clock, native only).
            "--as3-profile" => a.as3_profile_from = Some(val()?.parse().map_err(|_| "bad --as3-profile")?),
            // Live-heap report by owner at these frames (needs `--features memprof`).
            "--mem-report" => {
                for f in val()?.split(',') {
                    a.mem_report.push(f.parse().map_err(|_| "bad --mem-report")?);
                }
            }
            "--fp-every" => a.fp_every = val()?.parse().map_err(|_| "bad --fp-every")?,
            "--fp-dump" => {
                a.fp_dump = val()?
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.trim().parse::<u64>().map_err(|_| format!("bad --fp-dump '{s}'")))
                    .collect::<Result<_, _>>()?
            }
            "--counts-csv" => a.counts_csv = Some(val()?.into()),
            // Diagnostic: orphan summary at these frames; after the last one, a full GC and
            // a recount (perturbs the run, so put it at the end).
            "--orphans-at" => {
                a.orphans_at = val()?
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.trim().parse::<u64>().map_err(|_| format!("bad --orphans-at '{s}'")))
                    .collect::<Result<_, _>>()?
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(a)
}

fn main() -> Result<(), String> {
    let args = parse_args()?;
    host::set_root(args.game.clone());
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;

    let (width, height) = movie_size(&args.root)?;
    println!("stage {width}x{height}, runtime {}", if args.air { "AIR" } else { "FlashPlayer" });

    let mut sim = if args.soft {
        println!("renderer: SoftRenderer (no screenshots)");
        let renderer = SoftRenderer::new(ViewportDimensions { width, height, scale_factor: 1.0 });
        SimCore::new("file:///ssf2/", &args.root, args.air, width, height, renderer)?
    } else if args.null {
        println!("renderer: NullRenderer (no screenshots)");
        let renderer = NullRenderer::new(ViewportDimensions { width, height, scale_factor: 1.0 });
        SimCore::new("file:///ssf2/", &args.root, args.air, width, height, renderer)?
    } else {
        let backends = wgpu::Backends::PRIMARY;
        let instance = create_wgpu_instance(backends, wgpu::BackendOptions::default(), None);
        let (adapter, device, queue) = futures::executor::block_on(request_adapter_and_device(
            backends,
            &instance,
            None,
            wgpu::PowerPreference::HighPerformance,
        ))
        .map_err(|e| e.to_string())?;
        println!("renderer: wgpu on {:?}", adapter.get_info().name);
        let descriptors = Arc::new(Descriptors::new(instance, adapter, device, queue));
        let target = TextureTarget::new(&descriptors.device, (width, height)).map_err(|e| e.to_string())?;
        let renderer = WgpuRenderBackend::new(descriptors, target).map_err(|e| e.to_string())?;
        SimCore::new("file:///ssf2/", &args.root, args.air, width, height, renderer)?
    };
    sim.set_draw_display_list(args.draw_every_frame);
    if let Some(path) = &args.script {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let last = sim.load_script(&text)?;
        println!("script {} (last input at frame {last})", path.display());
    }

    let mut counts_out = match &args.counts_csv {
        Some(p) => {
            let mut f = std::fs::File::create(p).map_err(|e| e.to_string())?;
            writeln!(f, "frame,step_ms,offscreen_draws,offscreen_commands,offscreen_kpixels,filters,readbacks,shapes_registered,texture_updates,inner_gotos,construct_frame_calls,frame_script_calls,orphan_visits")
                .map_err(|e| e.to_string())?;
            Some(f)
        }
        None => None,
    };

    let started = Instant::now();
    let mut prev = sim.render_counts();
    let mut prev_stats = ff_sim::ruffle_core::ff_stats::snapshot();
    use std::sync::atomic::Ordering::Relaxed;
    use ff_sim::ruffle_core::ff_stats::{CHECK_PRUNE, PRUNE_AUDITS, PRUNE_MISSES};
    CHECK_PRUNE.store(args.check_prune, Relaxed);
    let mut prev_misses = 0;
    for _ in 0..args.frames {
        let t = Instant::now();
        if args.as3_profile_from == Some(sim.steps() + 1) {
            ff_sim::ruffle_core::ff_stats::as3_reset();
            ff_sim::ruffle_core::ff_stats::AS3_PROFILE.store(true, Relaxed);
        }
        sim.step();
        if args.check_prune {
            let misses = PRUNE_MISSES.load(Relaxed);
            if misses != prev_misses {
                println!("prune-miss@{}: {} clip(s) with frame-script work outside the walk", sim.steps(), misses - prev_misses);
                prev_misses = misses;
            }
        }
        let step_ms = t.elapsed().as_secs_f64() * 1000.0;
        let f = sim.steps();
        let c = sim.render_counts();
        if let Some(out) = counts_out.as_mut() {
            writeln!(
                out,
                "{f},{step_ms:.3},{},{},{},{},{},{},{},{}",
                c.offscreen_draws - prev.offscreen_draws,
                c.offscreen_commands - prev.offscreen_commands,
                (c.offscreen_pixels - prev.offscreen_pixels) / 1000,
                c.filters - prev.filters,
                c.readbacks - prev.readbacks,
                c.shapes_registered - prev.shapes_registered,
                c.texture_updates - prev.texture_updates,
                {
                    let now = ff_sim::ruffle_core::ff_stats::snapshot();
                    let d = now.iter().zip(prev_stats.iter()).map(|(a, b)| (a.1 - b.1).to_string()).collect::<Vec<_>>().join(",");
                    prev_stats = now;
                    d
                },
            )
            .map_err(|e| e.to_string())?;
        }
        prev = c;
        if (args.fp_every > 0 && f % args.fp_every == 0) || args.fp_dump.contains(&f) {
            let (hash, lines) = sim.display_fingerprint(64);
            println!("fp@{f}: {hash:016x} ({} objects)", lines.len());
            if args.fp_dump.contains(&f) {
                let path = args.out.join(format!("fp{f:05}{}.txt", if args.null { "-null" } else if args.soft { "-soft" } else { "-wgpu" }));
                std::fs::write(&path, lines.join("\n")).map_err(|e| e.to_string())?;
            }
        }
        let trace = sim.take_trace();
        if args.trace && !trace.is_empty() {
            for line in trace.lines() {
                println!("  [{f:>5}] {line}");
            }
        }
        let _ = sim.take_fetch_log();
        if args.mem_report.contains(&f) {
            let (phase, objects) = sim.gc_stats();
            println!("gc@{f}: phase {phase}, {objects} live Gc objects");
            #[cfg(feature = "memprof")]
            memprof::report(&f.to_string(), 40);
            #[cfg(not(feature = "memprof"))]
            println!("mem@{f}: build with --features memprof for a heap report");
        }
        if args.orphans_at.contains(&f) {
            let mut player = sim.player().lock().unwrap();
            let summary = player.debug_orphan_summary();
            let total: usize = summary.iter().map(|l| l.split_whitespace().next().unwrap().parse::<usize>().unwrap()).sum();
            println!("orphans@{f}: {total} live orphans in {} groups", summary.len());
            for line in summary.iter().take(25) {
                println!("  {line}");
            }
            if Some(&f) == args.orphans_at.iter().max() {
                player.debug_finish_gc_cycle();
                player.debug_finish_gc_cycle();
                let after: usize = player.debug_orphan_summary().iter().map(|l| l.split_whitespace().next().unwrap().parse::<usize>().unwrap()).sum();
                println!("orphans@{f} after full GC: {after}");
            }
        }
        let wanted = args.at.contains(&f) || (args.every > 0 && f % args.every == 0) || f == args.frames;
        if wanted && !args.null && !args.soft {
            let mut player = sim.player().lock().unwrap();
            player.render();
            let renderer = <dyn Any>::downcast_mut::<Counting<WgpuRenderBackend<TextureTarget>>>(player.renderer_mut())
                .ok_or("renderer is not wgpu")?;
            let image = renderer.inner.capture_frame().ok_or("no frame captured")?;
            let path = args.out.join(format!("f{f:05}.png"));
            image.save(&path).map_err(|e| e.to_string())?;
            println!("frame {f}: saved {} (t={:.1}s)", path.display(), started.elapsed().as_secs_f64());
        }
    }
    let c = sim.render_counts();
    println!("totals: {c:?}");
    if let Some(from) = args.as3_profile_from {
        ff_sim::ruffle_core::ff_stats::AS3_PROFILE.store(false, Relaxed);
        let rep = ff_sim::ruffle_core::ff_stats::as3_report();
        let total_self: f64 = rep.iter().map(|r| r.2).sum();
        println!("as3 profile from frame {from}: {} methods, {total_self:.1} ms self in total", rep.len());
        println!("{:>8} {:>9} {:>7} {:>9}  method", "self_ms", "self_%", "calls", "total_ms");
        for (name, calls, self_ms, total_ms) in rep.iter().take(60) {
            println!("{self_ms:>8.1} {:>8.1}% {calls:>7} {total_ms:>9.1}  {name}", 100.0 * self_ms / total_self);
        }
    }
    if args.check_prune {
        println!("prune audit: {} walks audited, {} misses", PRUNE_AUDITS.load(Relaxed), PRUNE_MISSES.load(Relaxed));
    }
    println!("offscreen draw contents:\n{}", sim.offscreen_report());
    Ok(())
}
