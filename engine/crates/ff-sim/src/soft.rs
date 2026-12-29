//! `SoftRenderer`: the simulation's renderer.
//!
//! The sim never draws the stage (`submit_frame` is a no-op), but games read pixels back:
//! SSF2 runs `BitmapData.draw` about 2.6 times per match frame and its `enterFrame` loop throws if
//! the backend cannot draw offscreen (SNAPSHOT_RFC §4.3). So this backend keeps every bitmap as
//! premultiplied RGBA in ordinary memory, and rasterizes `render_offscreen` command lists on the
//! CPU with tiny-skia.
//!
//! Everything it owns lives in the WASM linear memory, so it is covered by memory snapshots, and
//! it is deterministic for a given WASM binary. It is not pixel-identical to Flash or to Ruffle's
//! GPU backends: anti-aliasing and filtering differ in detail. That is a parity concern, not a
//! netplay one, because every peer runs the same code.
//!
//! Coordinate conventions follow Ruffle's canvas backend: shape paths are in twips and are
//! scaled to pixels (1/20) in shape space, then the object matrix (`a b c d` plus `tx ty` in
//! pixels) maps them to the target.

use std::any::Any;
use std::borrow::Cow;
use std::cell::RefCell;
use std::num::NonZeroU32;
use std::sync::Arc;

use ruffle_core::swf::{
    self, BlendMode, Color, ColorTransform, FillStyle, GradientSpread, LineCapStyle,
    LineJoinStyle,
};
use ruffle_render::backend::{
    BitmapCacheEntry, Context3D, Context3DProfile, PixelBenderOutput, PixelBenderTarget,
    RenderBackend, ShapeHandle, ShapeHandleImpl, ViewportDimensions,
};
use ruffle_render::bitmap::{
    Bitmap, BitmapHandle, BitmapHandleImpl, BitmapSource, PixelRegion, RgbaBufRead, SyncHandle,
};
use ruffle_render::commands::{Command, CommandList, RenderBlendMode};
use ruffle_render::error::Error;
use ruffle_render::matrix::Matrix;
use ruffle_render::pixel_bender::{PixelBenderShader, PixelBenderShaderHandle};
use ruffle_render::pixel_bender_support::PixelBenderShaderArgument;
use ruffle_render::quality::StageQuality;
use ruffle_render::shape_utils::{DistilledShape, DrawCommand, DrawPath, FillRule as RuffleFillRule};
use tiny_skia::{
    FillRule, FilterQuality, GradientStop, IntSize, LineCap, LineJoin, LinearGradient, Mask,
    Paint, Path, PathBuilder, PathStroker, Pattern, Pixmap, PixmapPaint, PixmapRef, Point,
    RadialGradient, Rect, SpreadMode, Stroke, Transform,
};

/// Half-width of Flash's gradient square (±16384 twips), in pixels.
const GRADIENT_HALF: f32 = 16384.0 / 20.0;

// ---------------------------------------------------------------------------------------------
// Bitmaps

#[derive(Debug)]
struct SoftBitmap {
    /// `None` for zero-sized bitmaps, which tiny-skia cannot represent.
    pixmap: RefCell<Option<Pixmap>>,
}

impl BitmapHandleImpl for SoftBitmap {}

fn as_soft(handle: &BitmapHandle) -> &SoftBitmap {
    <dyn Any>::downcast_ref(&*handle.0).expect("bitmap handle is not from SoftRenderer")
}

fn pixmap_from_bitmap(bitmap: Bitmap<'_>) -> Option<Pixmap> {
    let bitmap = bitmap.to_rgba();
    let size = IntSize::from_wh(bitmap.width(), bitmap.height())?;
    Pixmap::from_vec(bitmap.data().to_vec(), size)
}

/// Copy a `w`×`h` block of RGBA pixels between two row-major buffers.
#[allow(clippy::too_many_arguments)]
fn copy_block(
    src: &[u8],
    src_width: u32,
    (sx, sy): (u32, u32),
    dst: &mut [u8],
    dst_width: u32,
    (dx, dy): (u32, u32),
    w: u32,
    h: u32,
) {
    let row = w as usize * 4;
    #[cfg(feature = "experimental-bitmap-copy")]
    if sx == 0 && dx == 0 && src_width == w && dst_width == w && h != 0 {
        let s = sy as usize * row;
        let d = dy as usize * row;
        let bytes = h as usize * row;
        dst[d..d + bytes].copy_from_slice(&src[s..s + bytes]);
        return;
    }
    for y in 0..h as usize {
        let s = ((sy as usize + y) * src_width as usize + sx as usize) * 4;
        let d = ((dy as usize + y) * dst_width as usize + dx as usize) * 4;
        dst[d..d + row].copy_from_slice(&src[s..s + row]);
    }
}

/// Clamp a region to a `width`×`height` bitmap.
fn clamp_region(r: PixelRegion, width: u32, height: u32) -> PixelRegion {
    PixelRegion {
        x_min: r.x_min.min(width),
        y_min: r.y_min.min(height),
        x_max: r.x_max.min(width).max(r.x_min.min(width)),
        y_max: r.y_max.min(height).max(r.y_min.min(height)),
    }
}

#[derive(Debug)]
struct SoftSync {
    handle: BitmapHandle,
    bounds: PixelRegion,
}

impl SyncHandle for SoftSync {}

// ---------------------------------------------------------------------------------------------
// Shapes

#[derive(Debug)]
struct Gradient {
    transform: Transform,
    spread: SpreadMode,
    stops: Vec<(f32, Color)>,
    /// `None` = linear; `Some(focal)` = radial with the focal point at `focal` (-1..1).
    focal: Option<f32>,
}

#[derive(Debug)]
enum Fill {
    Color(Color),
    Gradient(Gradient),
    Bitmap {
        handle: BitmapHandle,
        transform: Transform,
        smoothed: bool,
        repeating: bool,
    },
}

#[derive(Debug)]
struct StrokeStyle {
    /// Width in shape-space pixels.
    width: f32,
    scale_x: bool,
    scale_y: bool,
    cap: LineCap,
    join: LineJoin,
    miter_limit: f32,
}

#[derive(Debug)]
enum Part {
    Fill { path: Path, fill: Fill, rule: FillRule },
    Stroke { path: Path, fill: Fill, style: StrokeStyle },
}

#[derive(Debug)]
struct SoftShape(Vec<Part>);

impl ShapeHandleImpl for SoftShape {}

fn as_soft_shape(handle: &ShapeHandle) -> &SoftShape {
    <dyn Any>::downcast_ref(&*handle.0).expect("shape handle is not from SoftRenderer")
}

fn px(t: swf::Twips) -> f32 {
    t.to_pixels() as f32
}

fn build_path(commands: &[DrawCommand], close: bool) -> Option<Path> {
    let mut pb = PathBuilder::new();
    for c in commands {
        match c {
            DrawCommand::MoveTo(p) => pb.move_to(px(p.x), px(p.y)),
            DrawCommand::LineTo(p) => pb.line_to(px(p.x), px(p.y)),
            DrawCommand::QuadraticCurveTo { control, anchor } => {
                pb.quad_to(px(control.x), px(control.y), px(anchor.x), px(anchor.y))
            }
            DrawCommand::CubicCurveTo { control_a, control_b, anchor } => pb.cubic_to(
                px(control_a.x),
                px(control_a.y),
                px(control_b.x),
                px(control_b.y),
                px(anchor.x),
                px(anchor.y),
            ),
        }
    }
    if close {
        pb.close();
    }
    pb.finish()
}

fn swf_transform(m: &swf::Matrix, scale: f32) -> Transform {
    Transform::from_row(
        m.a.to_f32() / scale,
        m.b.to_f32() / scale,
        m.c.to_f32() / scale,
        m.d.to_f32() / scale,
        px(m.tx),
        px(m.ty),
    )
}

fn render_transform(m: &Matrix) -> Transform {
    Transform::from_row(m.a, m.b, m.c, m.d, px(m.tx), px(m.ty))
}

fn convert_fill(
    style: &FillStyle,
    bitmaps: &dyn BitmapSource,
    backend: &mut dyn RenderBackend,
) -> Option<Fill> {
    let gradient = |g: &swf::Gradient, focal: Option<f32>| {
        Fill::Gradient(Gradient {
            transform: swf_transform(&g.matrix, 1.0),
            spread: match g.spread {
                GradientSpread::Pad => SpreadMode::Pad,
                GradientSpread::Reflect => SpreadMode::Reflect,
                GradientSpread::Repeat => SpreadMode::Repeat,
            },
            stops: g.records.iter().map(|r| (f32::from(r.ratio) / 255.0, r.color)).collect(),
            focal,
        })
    };
    Some(match style {
        FillStyle::Color(c) => Fill::Color(*c),
        FillStyle::LinearGradient(g) => gradient(g, None),
        FillStyle::RadialGradient(g) => gradient(g, Some(0.0)),
        FillStyle::FocalGradient { gradient: g, focal_point } => {
            gradient(g, Some(focal_point.to_f32().clamp(-0.99, 0.99)))
        }
        FillStyle::Bitmap { id, matrix, is_smoothed, is_repeating } => Fill::Bitmap {
            handle: bitmaps.bitmap_handle(*id, backend)?,
            // Bitmap fill matrices map bitmap pixels to twips.
            transform: swf_transform(matrix, 20.0),
            smoothed: *is_smoothed,
            repeating: *is_repeating,
        },
    })
}

fn convert_shape(
    shape: &DistilledShape,
    bitmaps: &dyn BitmapSource,
    backend: &mut dyn RenderBackend,
) -> SoftShape {
    let mut parts = Vec::with_capacity(shape.paths.len());
    for path in &shape.paths {
        match path {
            DrawPath::Fill { style, commands, winding_rule } => {
                let (Some(path), Some(fill)) =
                    (build_path(commands, false), convert_fill(style, bitmaps, backend))
                else {
                    continue;
                };
                let rule = match winding_rule {
                    RuffleFillRule::EvenOdd => FillRule::EvenOdd,
                    RuffleFillRule::NonZero => FillRule::Winding,
                };
                parts.push(Part::Fill { path, fill, rule });
            }
            DrawPath::Stroke { style, is_closed, commands } => {
                let (Some(path), Some(fill)) = (
                    build_path(commands, *is_closed),
                    convert_fill(style.fill_style(), bitmaps, backend),
                ) else {
                    continue;
                };
                let (join, miter_limit) = match style.join_style() {
                    LineJoinStyle::Round => (LineJoin::Round, 4.0),
                    LineJoinStyle::Bevel => (LineJoin::Bevel, 4.0),
                    LineJoinStyle::Miter(limit) => (LineJoin::Miter, limit.to_f32().max(1.0)),
                };
                parts.push(Part::Stroke {
                    path,
                    fill,
                    style: StrokeStyle {
                        width: px(style.width()),
                        scale_x: style.allow_scale_x(),
                        scale_y: style.allow_scale_y(),
                        cap: match style.start_cap() {
                            LineCapStyle::Round => LineCap::Round,
                            LineCapStyle::None => LineCap::Butt,
                            LineCapStyle::Square => LineCap::Square,
                        },
                        join,
                        miter_limit,
                    },
                });
            }
        }
    }
    SoftShape(parts)
}

/// The tiny-skia stroke for `style` drawn with `ts`, keeping Flash's rules: the width follows the
/// line's scale mode, and nothing is thinner than one device pixel.
fn stroke_for(style: &StrokeStyle, ts: &Transform) -> Option<Stroke> {
    let det = (ts.sx * ts.sy - ts.kx * ts.ky).abs();
    if !(det > 1e-12) || !det.is_finite() {
        return None;
    }
    let s = det.sqrt();
    let sx = (ts.sx * ts.sx + ts.ky * ts.ky).sqrt();
    let sy = (ts.kx * ts.kx + ts.sy * ts.sy).sqrt();
    let device = match (style.scale_x, style.scale_y) {
        (true, true) => style.width * s,
        (false, false) => style.width,
        (true, false) => style.width * sx,
        (false, true) => style.width * sy,
    };
    Some(Stroke {
        width: device.max(1.0) / s,
        miter_limit: style.miter_limit,
        line_cap: style.cap,
        line_join: style.join,
        dash: None,
    })
}

// ---------------------------------------------------------------------------------------------
// Paint resolution

fn sk_color(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a)
}

fn is_identity(cx: &ColorTransform) -> bool {
    *cx == ColorTransform::IDENTITY
}

/// `pm` with `cx` applied. Returns the pixmap to sample and an extra opacity. Only builds a
/// copy (in `slot`) when the transform does more than scale alpha.
fn tinted<'p>(
    pm: &'p Pixmap,
    cx: &ColorTransform,
    slot: &'p mut Option<Pixmap>,
) -> (PixmapRef<'p>, f32) {
    if is_identity(cx) {
        return (pm.as_ref(), 1.0);
    }
    let rgb_identity = cx.r_multiply.to_f32() == 1.0
        && cx.g_multiply.to_f32() == 1.0
        && cx.b_multiply.to_f32() == 1.0
        && cx.r_add == 0
        && cx.g_add == 0
        && cx.b_add == 0
        && cx.a_add == 0;
    if rgb_identity {
        return (pm.as_ref(), cx.a_multiply.to_f32().clamp(0.0, 1.0));
    }
    let mut copy = pm.clone();
    for p in copy.data_mut().chunks_exact_mut(4) {
        let a = p[3];
        #[cfg(feature = "experimental-bitmap-copy")]
        if a == 0 && cx.a_add == 0 {
            if p != [0, 0, 0, 0] {
                p.fill(0);
            }
            continue;
        }
        #[cfg(feature = "experimental-bitmap-copy")]
        let (r, g, b) = if a == 255 {
            (p[0], p[1], p[2])
        } else if a == 0 {
            (0, 0, 0)
        } else {
            let a32 = u32::from(a);
            let half = a32 / 2;
            (
                ((u32::from(p[0]) * 255 + half) / a32).min(255) as u8,
                ((u32::from(p[1]) * 255 + half) / a32).min(255) as u8,
                ((u32::from(p[2]) * 255 + half) / a32).min(255) as u8,
            )
        };
        #[cfg(not(feature = "experimental-bitmap-copy"))]
        let (r, g, b) = {
            let unmul = |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
            (unmul(p[0]), unmul(p[1]), unmul(p[2]))
        };
        let c = cx * Color { r, g, b, a };
        #[cfg(feature = "experimental-bitmap-copy")]
        if c.a == 255 {
            p[0] = c.r;
            p[1] = c.g;
            p[2] = c.b;
            p[3] = 255;
            continue;
        }
        let mul = |v: u8| ((u32::from(v) * u32::from(c.a) + 127) / 255) as u8;
        p[0] = mul(c.r);
        p[1] = mul(c.g);
        p[2] = mul(c.b);
        p[3] = c.a;
    }
    *slot = Some(copy);
    (slot.as_ref().unwrap().as_ref(), 1.0)
}

/// Resolve `fill` under `cx` into a tiny-skia paint and hand it to `draw`. Skips the draw if the
/// fill cannot be built (missing bitmap, degenerate gradient).
fn with_paint(
    fill: &Fill,
    cx: &ColorTransform,
    aa: bool,
    smooth_ok: bool,
    draw: impl FnOnce(&Paint),
) {
    let mut paint = Paint { anti_alias: aa, ..Paint::default() };
    match fill {
        Fill::Color(c) => {
            let c = cx * *c;
            paint.set_color_rgba8(c.r, c.g, c.b, c.a);
            draw(&paint);
        }
        Fill::Gradient(g) => {
            let stops = g
                .stops
                .iter()
                .map(|(pos, c)| GradientStop::new(*pos, sk_color(cx * *c)))
                .collect::<Vec<_>>();
            let shader = match g.focal {
                None => LinearGradient::new(
                    Point::from_xy(-GRADIENT_HALF, 0.0),
                    Point::from_xy(GRADIENT_HALF, 0.0),
                    stops,
                    g.spread,
                    g.transform,
                ),
                Some(focal) => RadialGradient::new(
                    Point::from_xy(focal * GRADIENT_HALF, 0.0),
                    0.0,
                    Point::from_xy(0.0, 0.0),
                    GRADIENT_HALF,
                    stops,
                    g.spread,
                    g.transform,
                ),
            };
            if let Some(shader) = shader {
                paint.shader = shader;
                draw(&paint);
            }
        }
        Fill::Bitmap { handle, transform, smoothed, repeating } => {
            let source = as_soft(handle).pixmap.borrow();
            let Some(pm) = source.as_ref() else { return };
            let mut slot = None;
            let (pixmap, opacity) = tinted(pm, cx, &mut slot);
            let quality = if *smoothed && smooth_ok { FilterQuality::Bilinear } else { FilterQuality::Nearest };
            let spread = if *repeating { SpreadMode::Repeat } else { SpreadMode::Pad };
            paint.shader = Pattern::new(pixmap, spread, quality, opacity, *transform);
            draw(&paint);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Command execution

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// Draw into the canvas, clipped by the active mask.
    Draw,
    /// Accumulate geometry into the mask being built.
    Build,
    /// Between `DeactivateMask` and `PopMask` (the GPU backends' "clear the stencil" pass), or
    /// inside a mask definition nested in another: draw nothing.
    Ignore,
}

/// Where geometry goes.
enum Dst<'a> {
    Canvas { pixmap: &'a mut Pixmap, clip: Option<&'a Mask> },
    Mask(&'a mut Mask),
}

impl Dst<'_> {
    fn fill_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        ts: Transform,
        aa: bool,
        fill: &Fill,
        cx: &ColorTransform,
        smooth_ok: bool,
    ) {
        match self {
            Dst::Mask(mask) => mask.fill_path(path, rule, aa, ts),
            Dst::Canvas { pixmap, clip } => {
                with_paint(fill, cx, aa, smooth_ok, |paint| pixmap.fill_path(path, paint, rule, ts, *clip))
            }
        }
    }

    fn stroke_path(
        &mut self,
        path: &Path,
        stroke: &Stroke,
        ts: Transform,
        aa: bool,
        fill: &Fill,
        cx: &ColorTransform,
        smooth_ok: bool,
    ) {
        match self {
            Dst::Mask(mask) => {
                let res = PathStroker::compute_resolution_scale(&ts);
                if let Some(outline) = path.stroke(stroke, res) {
                    mask.fill_path(&outline, FillRule::Winding, aa, ts);
                }
            }
            Dst::Canvas { pixmap, clip } => with_paint(fill, cx, aa, smooth_ok, |paint| {
                pixmap.stroke_path(path, paint, stroke, ts, *clip)
            }),
        }
    }
}

struct Raster {
    width: u32,
    height: u32,
    /// Maps target pixels to canvas pixels (the canvas is just the draw's bounds).
    base: Transform,
    aa: bool,
    smooth_ok: bool,
    mode: Mode,
    clip: Option<Mask>,
    building: Option<Mask>,
    frames: Vec<(Option<Mask>, Mode)>,
}

fn intersect(mut a: Mask, b: Option<&Mask>) -> Mask {
    if let Some(b) = b {
        for (x, y) in a.data_mut().iter_mut().zip(b.data()) {
            *x = ((u16::from(*x) * u16::from(*y) + 127) / 255) as u8;
        }
    }
    a
}

fn sk_blend(mode: &RenderBlendMode) -> tiny_skia::BlendMode {
    use tiny_skia::BlendMode as B;
    match mode {
        RenderBlendMode::Builtin(mode) => match mode {
            BlendMode::Normal | BlendMode::Layer => B::SourceOver,
            BlendMode::Multiply => B::Multiply,
            BlendMode::Screen => B::Screen,
            BlendMode::Lighten => B::Lighten,
            BlendMode::Darken => B::Darken,
            BlendMode::Difference => B::Difference,
            BlendMode::Add => B::Plus,
            BlendMode::Alpha => B::DestinationIn,
            BlendMode::Erase => B::DestinationOut,
            BlendMode::Overlay => B::Overlay,
            BlendMode::HardLight => B::HardLight,
            // No direct equivalent; approximations (not used by SSF2, see SNAPSHOT_RFC §4.3).
            BlendMode::Subtract => B::Difference,
            BlendMode::Invert => B::Exclusion,
        },
        RenderBlendMode::Shader(_) => B::SourceOver,
    }
}

impl Raster {
    fn new(width: u32, height: u32, base: Transform, quality: StageQuality, clip: Option<Mask>) -> Self {
        let low = matches!(quality, StageQuality::Low);
        Self {
            width,
            height,
            base,
            aa: !low,
            smooth_ok: !low,
            mode: Mode::Draw,
            clip,
            building: None,
            frames: Vec::new(),
        }
    }

    fn layer(&self) -> Option<Pixmap> {
        Pixmap::new(self.width, self.height)
    }

    fn run(&mut self, canvas: &mut Pixmap, list: &CommandList) {
        for command in &list.commands {
            self.command(canvas, command);
        }
    }

    fn command(&mut self, canvas: &mut Pixmap, command: &Command) {
        match command {
            Command::PushMask => {
                self.frames.push((self.clip.clone(), self.mode));
                if self.mode == Mode::Draw {
                    self.building = Mask::new(self.width, self.height);
                    self.mode = Mode::Build;
                } else {
                    self.mode = Mode::Ignore;
                }
                return;
            }
            Command::ActivateMask => {
                if self.mode == Mode::Build {
                    if let Some(mask) = self.building.take() {
                        self.clip = Some(intersect(mask, self.clip.as_ref()));
                    }
                    self.mode = Mode::Draw;
                }
                return;
            }
            Command::DeactivateMask => {
                if self.mode == Mode::Draw && !self.frames.is_empty() {
                    self.mode = Mode::Ignore;
                }
                return;
            }
            Command::PopMask => {
                if let Some((clip, mode)) = self.frames.pop() {
                    self.clip = clip;
                    self.mode = mode;
                }
                return;
            }
            _ => {}
        }

        match (self.mode, command) {
            (Mode::Ignore, _) => {}
            (Mode::Draw, Command::Blend(inner, mode)) => {
                let Some(mut layer) = self.layer() else { return };
                let mut sub = Raster::new(self.width, self.height, self.base, StageQuality::High, self.clip.clone());
                sub.aa = self.aa;
                sub.smooth_ok = self.smooth_ok;
                sub.run(&mut layer, inner);
                let paint = PixmapPaint { blend_mode: sk_blend(mode), ..PixmapPaint::default() };
                canvas.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::identity(), None);
            }
            (Mode::Draw, Command::RenderAlphaMask { maskee_commands, mask_commands }) => {
                let (Some(mut maskee), Some(mut mask)) = (self.layer(), self.layer()) else { return };
                for (target, list) in [(&mut maskee, maskee_commands), (&mut mask, mask_commands)] {
                    let mut sub = Raster::new(self.width, self.height, self.base, StageQuality::High, None);
                    sub.aa = self.aa;
                    sub.smooth_ok = self.smooth_ok;
                    sub.run(target, list);
                }
                let keep = PixmapPaint { blend_mode: tiny_skia::BlendMode::DestinationIn, ..PixmapPaint::default() };
                maskee.draw_pixmap(0, 0, mask.as_ref(), &keep, Transform::identity(), None);
                canvas.draw_pixmap(0, 0, maskee.as_ref(), &PixmapPaint::default(), Transform::identity(), self.clip.as_ref());
            }
            (Mode::Build, Command::Blend(inner, _)) => {
                // Only geometry matters for a mask.
                for c in &inner.commands {
                    self.command(canvas, c);
                }
            }
            (Mode::Build, Command::RenderAlphaMask { maskee_commands, .. }) => {
                for c in &maskee_commands.commands {
                    self.command(canvas, c);
                }
            }
            _ => {
                let dst = match self.mode {
                    Mode::Draw => Dst::Canvas { pixmap: canvas, clip: self.clip.as_ref() },
                    Mode::Build => match self.building.as_mut() {
                        Some(mask) => Dst::Mask(mask),
                        None => return,
                    },
                    Mode::Ignore => return,
                };
                draw(dst, command, self.base, self.aa, self.smooth_ok);
            }
        }
    }
}

/// Draw one leaf command (shape, bitmap, rect, line).
fn draw(mut dst: Dst<'_>, command: &Command, base: Transform, aa: bool, smooth_ok: bool) {
    match command {
        Command::RenderShape { shape, transform } => {
            let ts = base.pre_concat(render_transform(&transform.matrix));
            let cx = &transform.color_transform;
            for part in &as_soft_shape(shape).0 {
                match part {
                    Part::Fill { path, fill, rule } => {
                        dst.fill_path(path, *rule, ts, aa, fill, cx, smooth_ok)
                    }
                    Part::Stroke { path, fill, style } => {
                        if let Some(stroke) = stroke_for(style, &ts) {
                            dst.stroke_path(path, &stroke, ts, aa, fill, cx, smooth_ok)
                        }
                    }
                }
            }
        }
        Command::RenderBitmap { bitmap, transform, smoothing, pixel_snapping, region } => {
            let mut matrix = transform.matrix;
            pixel_snapping.apply(&mut matrix);
            let ts = base.pre_concat(render_transform(&matrix));
            let Some(rect) = Rect::from_ltrb(
                region.x_min as f32,
                region.y_min as f32,
                region.x_max as f32,
                region.y_max as f32,
            ) else {
                return;
            };
            match &mut dst {
                Dst::Mask(mask) => mask.fill_path(&PathBuilder::from_rect(rect), FillRule::Winding, aa, ts),
                Dst::Canvas { pixmap, clip } => {
                    let source = as_soft(bitmap).pixmap.borrow();
                    let Some(pm) = source.as_ref() else { return };
                    let mut slot = None;
                    let (src, opacity) = tinted(pm, &transform.color_transform, &mut slot);
                    let quality = if *smoothing && smooth_ok { FilterQuality::Bilinear } else { FilterQuality::Nearest };
                    let paint = Paint {
                        shader: Pattern::new(src, SpreadMode::Pad, quality, opacity, Transform::identity()),
                        anti_alias: aa,
                        ..Paint::default()
                    };
                    pixmap.fill_rect(rect, &paint, ts, *clip);
                }
            }
        }
        Command::DrawRect { color, matrix } => {
            let ts = base.pre_concat(render_transform(matrix));
            let rect = PathBuilder::from_rect(Rect::from_ltrb(0.0, 0.0, 1.0, 1.0).unwrap());
            dst.fill_path(&rect, FillRule::Winding, ts, aa, &Fill::Color(*color), &ColorTransform::IDENTITY, smooth_ok);
        }
        Command::DrawLine { color, matrix } | Command::DrawLineRect { color, matrix } => {
            // Unit line / unit square, offset half a pixel, 1px wide whatever the transform.
            let mut m = *matrix;
            m.tx += swf::Twips::HALF_PX;
            m.ty += swf::Twips::HALF_PX;
            let ts = base.pre_concat(render_transform(&m));
            let mut pb = PathBuilder::new();
            pb.move_to(0.0, 0.0);
            if matches!(command, Command::DrawLineRect { .. }) {
                pb.line_to(1.0, 0.0);
                pb.line_to(1.0, 1.0);
                pb.line_to(0.0, 1.0);
                pb.close();
            } else {
                pb.line_to(1.0, 1.0);
            }
            let Some(path) = pb.finish().and_then(|p| p.transform(ts)) else { return };
            let stroke = Stroke { width: 1.0, ..Stroke::default() };
            dst.stroke_path(&path, &stroke, Transform::identity(), aa, &Fill::Color(*color), &ColorTransform::IDENTITY, smooth_ok);
        }
        Command::RenderStage3D { .. } => {}
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// The backend
#[cfg(feature = "gpu-scene")]
#[path = "scene.rs"]
mod scene;

pub struct SoftRenderer {
    dimensions: ViewportDimensions,
    #[cfg(feature = "soft-present")]
    quality: StageQuality,
    #[cfg(feature = "soft-present")]
    frame: Option<Pixmap>,
    #[cfg(feature = "soft-present")]
    rgba_out: Vec<u8>,
    #[cfg(feature = "soft-present")]
    last_frame_commands: u32,
    #[cfg(feature = "soft-present")]
    last_cache_entries: u32,
}

impl SoftRenderer {
    pub fn new(dimensions: ViewportDimensions) -> Self {
        Self {
            dimensions,
            #[cfg(feature = "soft-present")]
            quality: StageQuality::Medium,
            #[cfg(feature = "soft-present")]
            frame: None,
            #[cfg(feature = "soft-present")]
            rgba_out: Vec::new(),
            #[cfg(feature = "soft-present")]
            last_frame_commands: 0,
            #[cfg(feature = "soft-present")]
            last_cache_entries: 0,
        }
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_rgba(&self) -> &[u8] {
        &self.rgba_out
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_dimensions(&self) -> (u32, u32) {
        (self.dimensions.width, self.dimensions.height)
    }

    #[cfg(feature = "soft-present")]
    pub fn frame_stats(&self) -> (u32, u32, u32, u32) {
        (
            self.dimensions.width,
            self.dimensions.height,
            self.last_frame_commands,
            self.last_cache_entries,
        )
    }
}

#[cfg(feature = "experimental-bitmap-copy")]
fn commands_reference_handle(list: &CommandList, target: &BitmapHandle) -> bool {
    for cmd in &list.commands {
        match cmd {
            Command::RenderBitmap { bitmap, .. } | Command::RenderStage3D { bitmap, .. } => {
                if Arc::ptr_eq(&bitmap.0, &target.0) {
                    return true;
                }
            }
            Command::RenderShape { shape, .. } => {
                for part in &as_soft_shape(shape).0 {
                    let fill = match part {
                        Part::Fill { fill, .. } | Part::Stroke { fill, .. } => fill,
                    };
                    if let Fill::Bitmap { handle, .. } = fill
                        && Arc::ptr_eq(&handle.0, &target.0)
                    {
                        return true;
                    }
                }
            }
            Command::Blend(inner, _) => {
                if commands_reference_handle(inner, target) {
                    return true;
                }
            }
            Command::RenderAlphaMask { maskee_commands, mask_commands } => {
                if commands_reference_handle(maskee_commands, target)
                    || commands_reference_handle(mask_commands, target)
                {
                    return true;
                }
            }
            Command::DrawRect { .. }
            | Command::DrawLine { .. }
            | Command::DrawLineRect { .. }
            | Command::PushMask
            | Command::ActivateMask
            | Command::DeactivateMask
            | Command::PopMask => {}
        }
    }
    false
}

impl RenderBackend for SoftRenderer {
    fn viewport_dimensions(&self) -> ViewportDimensions {
        self.dimensions
    }

    fn set_viewport_dimensions(&mut self, dimensions: ViewportDimensions) {
        self.dimensions = dimensions;
    }

    fn register_shape(&mut self, shape: DistilledShape, bitmap_source: &dyn BitmapSource) -> ShapeHandle {
        ShapeHandle(Arc::new(convert_shape(&shape, bitmap_source, self)))
    }

    fn render_offscreen(
        &mut self,
        handle: BitmapHandle,
        commands: CommandList,
        quality: StageQuality,
        bounds: PixelRegion,
    ) -> Option<Box<dyn SyncHandle>> {
        let target = as_soft(&handle);
        #[cfg(feature = "experimental-bitmap-copy")]
        {
            if commands.commands.is_empty() {
                let bounds = {
                    let guard = target.pixmap.borrow();
                    match guard.as_ref() {
                        Some(pm) => clamp_region(bounds, pm.width(), pm.height()),
                        None => bounds,
                    }
                };
                return Some(Box::new(SoftSync { handle, bounds }));
            }
            if !commands_reference_handle(&commands, &handle) {
                let mut guard = target.pixmap.borrow_mut();
                let Some(pm) = guard.as_mut() else {
                    return Some(Box::new(SoftSync { handle: handle.clone(), bounds }));
                };
                let bounds = clamp_region(bounds, pm.width(), pm.height());
                if bounds.width() == 0 || bounds.height() == 0 {
                    return Some(Box::new(SoftSync { handle: handle.clone(), bounds }));
                }
                if bounds.x_min == 0
                    && bounds.y_min == 0
                    && bounds.x_max == pm.width()
                    && bounds.y_max == pm.height()
                {
                    let (w, h) = (pm.width(), pm.height());
                    Raster::new(w, h, Transform::identity(), quality, None).run(pm, &commands);
                    drop(guard);
                    return Some(Box::new(SoftSync { handle, bounds }));
                }
            }
        }
        let (mut canvas, bounds) = {
            let guard = target.pixmap.borrow();
            let Some(pm) = guard.as_ref() else {
                return Some(Box::new(SoftSync { handle: handle.clone(), bounds }));
            };
            let bounds = clamp_region(bounds, pm.width(), pm.height());
            let Some(mut canvas) = Pixmap::new(bounds.width(), bounds.height()) else {
                return Some(Box::new(SoftSync { handle: handle.clone(), bounds }));
            };
            let cw = canvas.width();
            copy_block(pm.data(), pm.width(), (bounds.x_min, bounds.y_min), canvas.data_mut(), cw, (0, 0), bounds.width(), bounds.height());
            (canvas, bounds)
        };
        let base = Transform::from_translate(-(bounds.x_min as f32), -(bounds.y_min as f32));
        Raster::new(canvas.width(), canvas.height(), base, quality, None).run(&mut canvas, &commands);
        {
            let mut guard = target.pixmap.borrow_mut();
            let pm = guard.as_mut().expect("target pixmap disappeared");
            let pw = pm.width();
            copy_block(canvas.data(), canvas.width(), (0, 0), pm.data_mut(), pw, (bounds.x_min, bounds.y_min), bounds.width(), bounds.height());
        }
        Some(Box::new(SoftSync { handle, bounds }))
    }

    fn submit_frame(&mut self, clear: Color, commands: CommandList, cache_entries: Vec<BitmapCacheEntry>) {
        #[cfg(not(feature = "soft-present"))]
        {
            let _ = (clear, commands, cache_entries);
        }
        #[cfg(feature = "soft-present")]
        {
            self.last_cache_entries = cache_entries.len() as u32;
            self.last_frame_commands = commands.commands.len() as u32;

            // Update any dirty cacheAsBitmap surfaces before compositing the stage.
            for entry in cache_entries {
                let target = as_soft(&entry.handle);
                let mut guard = target.pixmap.borrow_mut();
                if let Some(pm) = guard.as_mut() {
                    let c = tiny_skia::Color::from_rgba8(
                        entry.clear.r,
                        entry.clear.g,
                        entry.clear.b,
                        entry.clear.a,
                    );
                    pm.fill(c);
                    let (cw, ch) = (pm.width(), pm.height());
                    Raster::new(cw, ch, Transform::identity(), self.quality, None)
                        .run(pm, &entry.commands);
                }
            }

            let w = self.dimensions.width;
            let h = self.dimensions.height;
            if w == 0 || h == 0 {
                self.rgba_out.clear();
                return;
            }
            let need_realloc = match self.frame.as_ref() {
                Some(pm) => pm.width() != w || pm.height() != h,
                None => true,
            };
            if need_realloc {
                self.frame = Pixmap::new(w, h);
            }
            let Some(pm) = self.frame.as_mut() else {
                self.rgba_out.clear();
                return;
            };
            #[cfg(feature = "gpu-scene")]
            {
                scene::encode(&mut self.rgba_out, pm, &commands, clear, self.quality);
                return;
            }
            #[cfg(not(feature = "gpu-scene"))]
            {
                pm.fill(tiny_skia::Color::from_rgba8(clear.r, clear.g, clear.b, clear.a));
                Raster::new(w, h, Transform::identity(), self.quality, None).run(pm, &commands);

                // Convert premultiplied RGBA -> straight RGBA for browser canvas ImageData.
                let src = pm.data();
                self.rgba_out.resize(src.len(), 0);
                for (s, d) in src.chunks_exact(4).zip(self.rgba_out.chunks_exact_mut(4)) {
                    let a = s[3];
                    if a == 255 {
                        d.copy_from_slice(s);
                    } else if a == 0 {
                        d[0] = 0;
                        d[1] = 0;
                        d[2] = 0;
                        d[3] = 0;
                    } else {
                        let a32 = a as u32;
                        let half = a32 >> 1;
                        d[0] = ((s[0] as u32 * 255 + half) / a32).min(255) as u8;
                        d[1] = ((s[1] as u32 * 255 + half) / a32).min(255) as u8;
                        d[2] = ((s[2] as u32 * 255 + half) / a32).min(255) as u8;
                        d[3] = a;
                    }
                }
            }
        }
    }

    fn create_empty_texture(&mut self, width: NonZeroU32, height: NonZeroU32) -> Result<BitmapHandle, Error> {
        Ok(BitmapHandle(Arc::new(SoftBitmap {
            pixmap: RefCell::new(Pixmap::new(width.get(), height.get())),
        })))
    }

    fn register_bitmap(&mut self, bitmap: Bitmap<'_>) -> Result<BitmapHandle, Error> {
        Ok(BitmapHandle(Arc::new(SoftBitmap { pixmap: RefCell::new(pixmap_from_bitmap(bitmap)) })))
    }

    fn update_texture(&mut self, handle: &BitmapHandle, bitmap: Bitmap<'_>, region: PixelRegion) -> Result<(), Error> {
        let soft = as_soft(handle);
        let mut guard = soft.pixmap.borrow_mut();
        match guard.as_mut() {
            Some(pm) if pm.width() == bitmap.width() && pm.height() == bitmap.height() => {
                let bitmap = bitmap.to_rgba();
                let r = clamp_region(region, pm.width(), pm.height());
                let pw = pm.width();
                copy_block(bitmap.data(), bitmap.width(), (r.x_min, r.y_min), pm.data_mut(), pw, (r.x_min, r.y_min), r.width(), r.height());
            }
            _ => *guard = pixmap_from_bitmap(bitmap),
        }
        Ok(())
    }

    fn resolve_sync_handle(&mut self, handle: Box<dyn SyncHandle>, with_rgba: RgbaBufRead) -> Result<(), Error> {
        let any: Box<dyn Any> = handle;
        let sync = any
            .downcast::<SoftSync>()
            .map_err(|_| Error::Unimplemented("foreign sync handle".into()))?;
        let guard = as_soft(&sync.handle).pixmap.borrow();
        match guard.as_ref() {
            Some(pm) => {
                let offset = (sync.bounds.y_min as usize * pm.width() as usize + sync.bounds.x_min as usize) * 4;
                with_rgba(&pm.data()[offset..], pm.width() * 4);
            }
            None => with_rgba(&[], 0),
        }
        Ok(())
    }

    fn create_context3d(&mut self, _profile: Context3DProfile) -> Result<Box<dyn Context3D>, Error> {
        Err(Error::Unimplemented("createContext3D".into()))
    }

    fn debug_info(&self) -> Cow<'static, str> {
        Cow::Borrowed("Renderer: ff-sim soft (tiny-skia, offscreen only)")
    }

    fn name(&self) -> &'static str {
        "ff-sim-soft"
    }

    fn set_quality(&mut self, quality: StageQuality) {
        #[cfg(feature = "soft-present")]
        {
            self.quality = quality;
        }
        #[cfg(not(feature = "soft-present"))]
        {
            let _ = quality;
        }
    }

    fn compile_pixelbender_shader(&mut self, _shader: PixelBenderShader) -> Result<PixelBenderShaderHandle, Error> {
        Err(Error::Unimplemented("Pixel Bender shaders".into()))
    }

    fn run_pixelbender_shader(
        &mut self,
        _shader: PixelBenderShaderHandle,
        _arguments: &[PixelBenderShaderArgument],
        _target: &PixelBenderTarget,
    ) -> Result<PixelBenderOutput, Error> {
        Err(Error::Unimplemented("Pixel Bender shaders".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swf::Twips;

    fn rect(color: Color, x: f32, y: f32, w: f32, h: f32) -> Command {
        Command::DrawRect {
            color,
            matrix: Matrix { a: w, b: 0.0, c: 0.0, d: h, tx: Twips::from_pixels(x.into()), ty: Twips::from_pixels(y.into()) },
        }
    }

    /// Draw `commands` into a fresh 8x8 bitmap over `bounds` and read the pixels back the way
    /// core does (`resolve_sync_handle`).
    fn draw(commands: Vec<Command>, bounds: PixelRegion) -> Vec<[u8; 4]> {
        let mut r = SoftRenderer::new(ViewportDimensions { width: 8, height: 8, scale_factor: 1.0 });
        let n = NonZeroU32::new(8).unwrap();
        let handle = r.create_empty_texture(n, n).unwrap();
        let mut list = CommandList::new();
        list.commands = commands;
        let sync = r.render_offscreen(handle.clone(), list, StageQuality::High, bounds).unwrap();
        let mut out = vec![[0u8; 4]; 64];
        r.resolve_sync_handle(
            sync,
            Box::new(|buf, stride| {
                for y in bounds.y_min..bounds.y_max {
                    for x in bounds.x_min..bounds.x_max {
                        let i = ((x - bounds.x_min) * 4 + (y - bounds.y_min) * stride) as usize;
                        out[(y * 8 + x) as usize].copy_from_slice(&buf[i..i + 4]);
                    }
                }
            }),
        )
        .unwrap();
        out
    }

    const FULL: PixelRegion = PixelRegion { x_min: 0, y_min: 0, x_max: 8, y_max: 8 };

    #[test]
    fn rect_lands_on_pixels() {
        let px = draw(vec![rect(Color::RED, 2.0, 2.0, 3.0, 3.0)], FULL);
        assert_eq!(px[2 * 8 + 2], [255, 0, 0, 255]);
        assert_eq!(px[4 * 8 + 4], [255, 0, 0, 255]);
        assert_eq!(px[5 * 8 + 5], [0, 0, 0, 0]);
        assert_eq!(px[1 * 8 + 1], [0, 0, 0, 0]);
    }

    #[test]
    fn partial_bounds_use_target_coordinates() {
        let bounds = PixelRegion { x_min: 4, y_min: 4, x_max: 8, y_max: 8 };
        let px = draw(vec![rect(Color::BLUE, 0.0, 0.0, 8.0, 8.0)], bounds);
        assert_eq!(px[5 * 8 + 5], [0, 0, 255, 255]);
        assert_eq!(px[0], [0, 0, 0, 0], "outside the bounds stays untouched");
    }

    #[test]
    fn rect_clip_mask_limits_drawing() {
        // What `BitmapData.draw(src, m, ct, blend, clipRect)` produces.
        let px = draw(
            vec![
                Command::PushMask,
                rect(Color::WHITE, 0.0, 0.0, 2.0, 2.0),
                Command::ActivateMask,
                rect(Color::GREEN, 0.0, 0.0, 8.0, 8.0),
                Command::DeactivateMask,
                rect(Color::WHITE, 0.0, 0.0, 2.0, 2.0),
                Command::PopMask,
            ],
            FULL,
        );
        assert_eq!(px[1 * 8 + 1], [0, 255, 0, 255]);
        assert_eq!(px[3 * 8 + 3], [0, 0, 0, 0]);
    }

    #[test]
    fn self_referencing_offscreen_draw_preserves_pixels() {
        let mut r = SoftRenderer::new(ViewportDimensions { width: 8, height: 8, scale_factor: 1.0 });
        let n = NonZeroU32::new(8).unwrap();
        let handle = r.create_empty_texture(n, n).unwrap();
        let mut first = CommandList::new();
        first.commands.push(rect(Color::RED, 0.0, 0.0, 2.0, 2.0));
        let _ = r.render_offscreen(handle.clone(), first, StageQuality::High, FULL).unwrap();

        let mut copy_self = CommandList::new();
        copy_self.commands.push(Command::RenderBitmap {
            bitmap: handle.clone(),
            transform: ruffle_render::transform::Transform {
                matrix: Matrix {
                    a: 1.0,
                    b: 0.0,
                    c: 0.0,
                    d: 1.0,
                    tx: Twips::from_pixels(4.0),
                    ty: Twips::from_pixels(4.0),
                },
                color_transform: ColorTransform::IDENTITY,
                ..Default::default()
            },
            smoothing: false,
            pixel_snapping: ruffle_render::bitmap::PixelSnapping::Never,
            region: FULL,
        });
        let sync = r.render_offscreen(handle.clone(), copy_self, StageQuality::High, FULL).unwrap();
        let mut out = vec![[0u8; 4]; 64];
        r.resolve_sync_handle(
            sync,
            Box::new(|buf, stride| {
                for y in 0..8 {
                    for x in 0..8 {
                        let i = (x * 4 + y * stride) as usize;
                        out[(y * 8 + x) as usize].copy_from_slice(&buf[i..i + 4]);
                    }
                }
            }),
        )
        .unwrap();
        assert_eq!(out[0], [255, 0, 0, 255]);
        assert_eq!(out[4 * 8 + 4], [255, 0, 0, 255]);
        assert_eq!(out[6 * 8 + 6], [0, 0, 0, 0]);
    }
}
