//! A `RenderBackend` wrapper that counts what the movie asks the renderer to do.
//!
//! Used to measure how much SSF2's *simulation* depends on the renderer: `render_offscreen` is
//! `BitmapData.draw` of vectors (collision masks), `apply_filter` is `BitmapData.applyFilter`,
//! `resolve_sync_handle` is a GPU→CPU readback (e.g. `getPixel`/`hitTest` after a draw).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};

use ruffle_core::swf::Color;
use ruffle_render::backend::{
    BitmapCacheEntry, Context3D, Context3DProfile, PixelBenderOutput, PixelBenderTarget,
    RenderBackend, ShapeHandle, ViewportDimensions,
};
use ruffle_render::bitmap::{Bitmap, BitmapHandle, BitmapSource, PixelRegion, RgbaBufRead, SyncHandle};
use ruffle_render::commands::{Command, CommandList};
use ruffle_render::error::Error;
use ruffle_render::filters::Filter;
use ruffle_render::pixel_bender::{PixelBenderShader, PixelBenderShaderHandle};
use ruffle_render::pixel_bender_support::PixelBenderShaderArgument;
use ruffle_render::quality::StageQuality;
use ruffle_render::shape_utils::{DistilledShape, DrawPath};
use ruffle_render::transform::Transform;

#[derive(Default, Debug)]
pub struct RenderCounters {
    pub offscreen_draws: AtomicU64,
    pub offscreen_commands: AtomicU64,
    pub offscreen_pixels: AtomicU64,
    pub filters: AtomicU64,
    pub readbacks: AtomicU64,
    pub shapes_registered: AtomicU64,
    pub bitmaps_registered: AtomicU64,
    pub texture_updates: AtomicU64,
    pub frames_submitted: AtomicU64,
    /// Histogram of what offscreen draws (`BitmapData.draw`) contain, by feature name.
    pub offscreen_features: Mutex<BTreeMap<String, u64>>,
    /// Fill/stroke kinds of every registered shape, keyed by shape handle address.
    shapes: Mutex<HashMap<usize, Vec<&'static str>>>,
}

/// Plain snapshot of [`RenderCounters`].
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderCounts {
    pub offscreen_draws: u64,
    pub offscreen_commands: u64,
    pub offscreen_pixels: u64,
    pub filters: u64,
    pub readbacks: u64,
    pub shapes_registered: u64,
    pub bitmaps_registered: u64,
    pub texture_updates: u64,
    pub frames_submitted: u64,
}

impl RenderCounters {
    pub fn snapshot(&self) -> RenderCounts {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        RenderCounts {
            offscreen_draws: l(&self.offscreen_draws),
            offscreen_commands: l(&self.offscreen_commands),
            offscreen_pixels: l(&self.offscreen_pixels),
            filters: l(&self.filters),
            readbacks: l(&self.readbacks),
            shapes_registered: l(&self.shapes_registered),
            bitmaps_registered: l(&self.bitmaps_registered),
            texture_updates: l(&self.texture_updates),
            frames_submitted: l(&self.frames_submitted),
        }
    }
}

fn bump(a: &AtomicU64, by: u64) {
    a.fetch_add(by, Ordering::Relaxed);
}

fn shape_key(handle: &ShapeHandle) -> usize {
    Arc::as_ptr(&handle.0) as *const () as usize
}

fn shape_features(shape: &DistilledShape) -> Vec<&'static str> {
    use ruffle_core::swf::FillStyle;
    shape
        .paths
        .iter()
        .map(|p| match p {
            DrawPath::Stroke { .. } => "path:stroke",
            DrawPath::Fill { style, .. } => match style.as_ref() {
                FillStyle::Color(_) => "path:fill-color",
                FillStyle::LinearGradient(_) => "path:fill-linear",
                FillStyle::RadialGradient(_) => "path:fill-radial",
                FillStyle::FocalGradient { .. } => "path:fill-focal",
                FillStyle::Bitmap { .. } => "path:fill-bitmap",
            },
        })
        .collect()
}

impl RenderCounters {
    fn note(map: &mut BTreeMap<String, u64>, key: impl Into<String>) {
        *map.entry(key.into()).or_insert(0) += 1;
    }

    fn note_transform(map: &mut BTreeMap<String, u64>, t: &Transform) {
        let m = &t.matrix;
        if m.b != 0.0 || m.c != 0.0 {
            Self::note(map, "xform:rotate/skew");
        } else if m.a != 1.0 || m.d != 1.0 {
            Self::note(map, "xform:scale");
        }
        if t.color_transform != Default::default() {
            Self::note(map, "xform:color-transform");
        }
    }

    fn walk(&self, map: &mut BTreeMap<String, u64>, list: &CommandList) {
        for cmd in &list.commands {
            match cmd {
                Command::RenderBitmap { smoothing, transform, .. } => {
                    Self::note(map, if *smoothing { "cmd:RenderBitmap(smooth)" } else { "cmd:RenderBitmap" });
                    Self::note_transform(map, transform);
                }
                Command::RenderStage3D { .. } => Self::note(map, "cmd:RenderStage3D"),
                Command::RenderShape { shape, transform } => {
                    Self::note(map, "cmd:RenderShape");
                    Self::note_transform(map, transform);
                    let shapes = self.shapes.lock().unwrap();
                    match shapes.get(&shape_key(shape)) {
                        Some(features) => {
                            for f in features {
                                Self::note(map, *f);
                            }
                        }
                        None => Self::note(map, "path:unknown-shape"),
                    }
                }
                Command::RenderAlphaMask { maskee_commands, mask_commands } => {
                    Self::note(map, "cmd:RenderAlphaMask");
                    self.walk(map, maskee_commands);
                    self.walk(map, mask_commands);
                }
                Command::DrawRect { .. } => Self::note(map, "cmd:DrawRect"),
                Command::DrawLine { .. } => Self::note(map, "cmd:DrawLine"),
                Command::DrawLineRect { .. } => Self::note(map, "cmd:DrawLineRect"),
                Command::PushMask => Self::note(map, "cmd:PushMask"),
                Command::ActivateMask => Self::note(map, "cmd:ActivateMask"),
                Command::DeactivateMask => Self::note(map, "cmd:DeactivateMask"),
                Command::PopMask => Self::note(map, "cmd:PopMask"),
                Command::Blend(inner, mode) => {
                    Self::note(map, format!("blend:{mode:?}"));
                    self.walk(map, inner);
                }
            }
        }
    }

    /// Human-readable histogram of offscreen draw contents.
    pub fn offscreen_report(&self) -> String {
        let map = self.offscreen_features.lock().unwrap();
        let mut out = String::new();
        for (k, v) in map.iter() {
            let _ = writeln!(out, "  {v:>8}  {k}");
        }
        out
    }
}

pub struct Counting<R> {
    pub inner: R,
    pub counters: Arc<RenderCounters>,
}

impl<R> Counting<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, counters: Arc::default() }
    }
}

impl<R: RenderBackend> RenderBackend for Counting<R> {
    fn viewport_dimensions(&self) -> ViewportDimensions {
        self.inner.viewport_dimensions()
    }

    fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.inner.set_viewport_dimensions(dimensions)
    }

    fn register_shape(&mut self, shape: DistilledShape, bitmap_source: &dyn BitmapSource) -> ShapeHandle {
        bump(&self.counters.shapes_registered, 1);
        let features = shape_features(&shape);
        let handle = self.inner.register_shape(shape, bitmap_source);
        self.counters.shapes.lock().unwrap().insert(shape_key(&handle), features);
        handle
    }

    fn register_shape_with_scale(
        &mut self,
        shape: DistilledShape,
        bitmap_source: &dyn BitmapSource,
        scale: f32,
    ) -> ShapeHandle {
        bump(&self.counters.shapes_registered, 1);
        let features = shape_features(&shape);
        let handle = self.inner.register_shape_with_scale(shape, bitmap_source, scale);
        self.counters.shapes.lock().unwrap().insert(shape_key(&handle), features);
        handle
    }

    fn render_offscreen(
        &mut self,
        handle: BitmapHandle,
        commands: CommandList,
        quality: StageQuality,
        bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        bump(&self.counters.offscreen_draws, 1);
        bump(&self.counters.offscreen_commands, commands.commands.len() as u64);
        bump(&self.counters.offscreen_pixels, bounds.width() as u64 * bounds.height() as u64);
        {
            let mut map = self.counters.offscreen_features.lock().unwrap();
            RenderCounters::note(&mut map, format!("quality:{quality:?}"));
            self.counters.walk(&mut map, &commands);
        }
        self.inner.render_offscreen(handle, commands, quality, bounds)
    }

    fn apply_filter(
        &mut self,
        source: BitmapHandle,
        source_point: (u32, u32),
        source_size: (u32, u32),
        destination: BitmapHandle,
        dest_point: (i32, i32),
        filter: Filter,
    ) -> Option<Box<dyn SyncHandle>> {
        bump(&self.counters.filters, 1);
        self.inner
            .apply_filter(source, source_point, source_size, destination, dest_point, filter)
    }

    fn is_filter_supported(&self, filter: &Filter) -> bool {
        self.inner.is_filter_supported(filter)
    }

    fn is_offscreen_supported(&self) -> bool {
        self.inner.is_offscreen_supported()
    }

    fn submit_frame(&mut self, clear: Color, commands: CommandList, cache_entries: Vec<BitmapCacheEntry>) {
        bump(&self.counters.frames_submitted, 1);
        self.inner.submit_frame(clear, commands, cache_entries)
    }

    fn create_empty_texture(&mut self, width: NonZeroU32, height: NonZeroU32) -> Result<BitmapHandle, Error> {
        self.inner.create_empty_texture(width, height)
    }

    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        bump(&self.counters.bitmaps_registered, 1);
        self.inner.register_bitmap(bitmap)
    }

    fn update_texture(&mut self, handle: &BitmapHandle, bitmap: Bitmap<'_>, region: PixelRegion) -> Result<(), Error> {
        bump(&self.counters.texture_updates, 1);
        self.inner.update_texture(handle, bitmap, region)
    }

    fn create_context3d(&mut self, profile: Context3DProfile) -> Result<Box<dyn Context3D>, Error> {
        self.inner.create_context3d(profile)
    }

    fn debug_info(&self) -> Cow<'static, str> {
        self.inner.debug_info()
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn set_quality(&mut self, quality: StageQuality) {
        self.inner.set_quality(quality)
    }

    fn compile_pixelbender_shader(&mut self, shader: PixelBenderShader) -> Result<PixelBenderShaderHandle, Error> {
        self.inner.compile_pixelbender_shader(shader)
    }

    fn run_pixelbender_shader(
        &mut self,
        handle: PixelBenderShaderHandle,
        arguments: &[PixelBenderShaderArgument],
        target: &PixelBenderTarget,
    ) -> Result<PixelBenderOutput, Error> {
        self.inner.run_pixelbender_shader(handle, arguments, target)
    }

    fn resolve_sync_handle(&mut self, handle: Box<dyn SyncHandle>, with_rgba: RgbaBufRead) -> Result<(), Error> {
        bump(&self.counters.readbacks, 1);
        self.inner.resolve_sync_handle(handle, with_rgba)
    }
}
