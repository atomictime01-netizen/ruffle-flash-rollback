//! Frame-local GPU geometry. Texture numbers never outlive a frame, so
//! a corrected frame is independent of all superseded resource uploads.
use super::*;
use tiny_skia::PathSegment;

/// Stops the presenter's shader has room for. SWF and ActionScript allow 15.
const MAX_STOPS: usize = 16;
/// Nested masks the presenter can count in its three stencil depth bits.
const MAX_MASKS: usize = 7;

struct Scene<'a> {
    buf: &'a mut Vec<u8>,
    textures: Vec<usize>,
    smooth: bool,
    aa: bool,
    size: (u32, u32),
}
impl Scene<'_> {
    fn u(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f(&mut self, v: f32) {
        self.u(v.to_bits());
    }
    fn matrix(&mut self, t: Transform) {
        for v in [t.sx, t.ky, t.kx, t.sy, t.tx, t.ty] {
            self.f(v);
        }
    }
    fn texture(&mut self, pm: &Pixmap, cache: bool) -> u32 {
        let k = pm.data().as_ptr() as usize;
        if cache {
            if let Some(i) = self.textures.iter().position(|p| *p == k) {
                return i as u32 + 1;
            }
        }
        let id = if cache {
            self.textures.push(k);
            self.textures.len() as u32
        } else {
            0
        };
        self.u(1);
        self.u(id);
        self.u(pm.width());
        self.u(pm.height());
        self.buf.extend_from_slice(pm.data());
        id
    }
    fn path(
        &mut self,
        path: &Path,
        ts: Transform,
        rule: FillRule,
        fill: &Fill,
        cx: &ColorTransform,
    ) {
        let (id, flags, uv) = match fill {
            Fill::Color(c) => {
                let c = cx * *c;
                (
                    u32::from_le_bytes([c.r, c.g, c.b, c.a]),
                    0,
                    Transform::identity(),
                )
            }
            Fill::Bitmap {
                handle,
                transform,
                smoothed,
                repeating,
            } => {
                let src = as_soft(handle).pixmap.borrow();
                let Some(pm) = src.as_ref() else { return };
                let Some(inv) = transform.invert() else {
                    return;
                };
                (
                    self.texture(pm, true),
                    1 | (u32::from(*smoothed && self.smooth) << 1) | (u32::from(*repeating) << 2),
                    inv,
                )
            }
            Fill::Gradient(g) => {
                // The same rules as `with_paint`: no stops or a degenerate matrix draws nothing,
                // and the color transform applies to each stop before interpolation.
                // One stop is a plain color whatever the matrix.
                let Some(last) = g.stops.last() else { return };
                if g.stops.len() == 1 {
                    let c = cx * last.1;
                    (u32::from_le_bytes([c.r, c.g, c.b, c.a]), 0, Transform::identity())
                } else {
                    let Some(inv) = g.transform.invert() else {
                        return;
                    };
                    self.u(7);
                    self.u(g.focal.is_some() as u32);
                    self.u(match g.spread {
                        SpreadMode::Pad => 0,
                        SpreadMode::Reflect => 1,
                        SpreadMode::Repeat => 2,
                    });
                    self.f(g.focal.unwrap_or(0.));
                    self.u(g.stops.len() as u32);
                    let mut at = 0f32;
                    for (pos, c) in &g.stops {
                        at = at.max(pos.clamp(0., 1.));
                        let c = cx * *c;
                        self.f(at);
                        self.u(u32::from_le_bytes([c.r, c.g, c.b, c.a]));
                    }
                    let unit = 1. / GRADIENT_HALF;
                    (0, 8, inv.post_scale(unit, unit))
                }
            }
        };
        self.u(2);
        self.u(flags);
        self.u(id);
        self.u(matches!(rule, FillRule::EvenOdd) as u32);
        self.matrix(ts);
        self.matrix(uv);
        for v in [cx.r_multiply, cx.g_multiply, cx.b_multiply, cx.a_multiply] {
            self.f(v.to_f32());
        }
        for v in [cx.r_add, cx.g_add, cx.b_add, cx.a_add] {
            self.f(v as f32 / 255.);
        }
        let start = self.buf.len();
        self.u(0);
        for seg in path.segments() {
            match seg {
                PathSegment::MoveTo(p) => {
                    self.u(1);
                    self.f(p.x);
                    self.f(p.y);
                }
                PathSegment::LineTo(p) => {
                    self.u(2);
                    self.f(p.x);
                    self.f(p.y);
                }
                PathSegment::QuadTo(a, b) => {
                    self.u(3);
                    for p in [a, b] {
                        self.f(p.x);
                        self.f(p.y);
                    }
                }
                PathSegment::CubicTo(a, b, c) => {
                    self.u(4);
                    for p in [a, b, c] {
                        self.f(p.x);
                        self.f(p.y);
                    }
                }
                PathSegment::Close => self.u(5),
            }
        }
        let len = (self.buf.len() - start - 4) as u32;
        self.buf[start..start + 4].copy_from_slice(&len.to_le_bytes());
    }
    fn supported(c: &Command) -> bool {
        match c {
            Command::RenderBitmap { .. } | Command::DrawRect { .. } => true,
            Command::RenderShape { shape, .. } => as_soft_shape(shape).0.iter().all(|p| match p {
                Part::Fill { fill, .. } | Part::Stroke { fill, .. } => {
                    !matches!(fill, Fill::Gradient(g) if g.stops.len() > MAX_STOPS)
                }
            }),
            Command::Blend(..) | Command::RenderAlphaMask { .. } => true,
            _ => false,
        }
    }
    /// Whether `c` can be part of a mask itself. Only geometry counts there, so it must not
    /// hold anything `emit` cannot reduce to paths.
    fn maskable(c: &Command) -> bool {
        match c {
            Command::Blend(list, _) => list.commands.iter().all(Self::maskable),
            Command::RenderAlphaMask {
                maskee_commands, ..
            } => maskee_commands.commands.iter().all(Self::maskable),
            c => Self::supported(c),
        }
    }
    /// The presenter's number for a blend that needs the picture below it; 0 is plain "over".
    fn blend_code(mode: &RenderBlendMode) -> u32 {
        use tiny_skia::BlendMode as B;
        match sk_blend(mode) {
            B::Multiply => 1,
            B::Screen => 2,
            B::Lighten => 3,
            B::Darken => 4,
            B::Difference => 5,
            B::Plus => 6,
            B::DestinationIn => 7,
            B::DestinationOut => 8,
            B::Overlay => 9,
            B::HardLight => 10,
            B::Exclusion => 11,
            _ => 0,
        }
    }
    /// Rasterize `commands` on their own, as `Raster` does, and let the presenter combine them
    /// with the real picture below. A software layer has only transparency below it.
    fn isolated(&mut self, commands: &[Command], code: u32) {
        let (w, h) = self.size;
        let Some(mut pm) = Pixmap::new(w, h) else { return };
        let mut r = Raster::new(w, h, Transform::identity(), StageQuality::High, None);
        r.aa = self.aa;
        r.smooth_ok = self.smooth;
        for c in commands {
            r.command(&mut pm, c);
        }
        // "Alpha" also clears what its layer does not cover, so it cannot be cropped.
        let bounds = if code == 7 {
            Some([0, 0, w as usize, h as usize])
        } else {
            Self::bounds(&pm)
        };
        if let Some(b) = bounds {
            self.image(&pm, b);
            if code == 0 {
                self.u(4);
            } else {
                self.u(11);
                self.u(code);
            }
            for v in b {
                self.u(v as u32);
            }
        }
    }
    /// The length of the mask group starting at `list[0]`, through its matching `PopMask`, if
    /// the presenter can draw all of it. Otherwise the whole group goes to a software layer.
    fn mask_group(list: &[Command]) -> Option<usize> {
        let mut mode = Mode::Draw;
        let mut outer = Vec::new();
        for (i, c) in list.iter().enumerate() {
            match c {
                Command::PushMask => {
                    outer.push(mode);
                    if outer.len() > MAX_MASKS {
                        return None;
                    }
                }
                Command::PopMask => {
                    mode = outer.pop()?;
                    if outer.is_empty() {
                        return Some(i + 1);
                    }
                    continue;
                }
                _ => {}
            }
            // The same steps as in `masked`.
            mode = match (c, mode) {
                (Command::PushMask, Mode::Draw) => Mode::Build,
                (Command::PushMask, _) => Mode::Ignore,
                (Command::ActivateMask, Mode::Build) => Mode::Draw,
                (Command::DeactivateMask, Mode::Draw) => Mode::Ignore,
                (Command::ActivateMask | Command::DeactivateMask, mode) => mode,
                (c, Mode::Draw) if !Self::supported(c) => return None,
                (c, Mode::Build) if !Self::maskable(c) => return None,
                (_, mode) => mode,
            };
        }
        None
    }
    /// Send one complete mask group. The modes follow `Raster::command` exactly, so ignored
    /// geometry never leaves the guest: 8 starts a mask, 9 clips to it, 10 drops it.
    fn masked(&mut self, group: &[Command]) {
        let mut mode = Mode::Draw;
        let mut outer = Vec::new();
        for c in group {
            match c {
                Command::PushMask => {
                    outer.push(mode);
                    mode = if mode == Mode::Draw {
                        self.u(8);
                        Mode::Build
                    } else {
                        Mode::Ignore
                    };
                }
                Command::ActivateMask if mode == Mode::Build => {
                    self.u(9);
                    mode = Mode::Draw;
                }
                Command::DeactivateMask if mode == Mode::Draw => mode = Mode::Ignore,
                Command::PopMask => {
                    mode = outer.pop().unwrap_or(Mode::Draw);
                    if mode == Mode::Draw {
                        self.u(10);
                    }
                }
                Command::ActivateMask | Command::DeactivateMask => {}
                _ if mode == Mode::Ignore => {}
                c => self.emit(c, mode == Mode::Build),
            }
        }
    }
    /// Draw `c`, or with `mask` only its geometry: a mask ignores paint, as `Dst::Mask` does.
    fn emit(&mut self, c: &Command, mask: bool) {
        const FLAT: Fill = Fill::Color(Color::WHITE);
        match c {
            Command::RenderShape { shape, transform } => {
                let t = render_transform(&transform.matrix);
                for p in &as_soft_shape(shape).0 {
                    match p {
                        Part::Fill { path, fill, rule } => {
                            self.path(
                                path,
                                t,
                                *rule,
                                if mask { &FLAT } else { fill },
                                &transform.color_transform,
                            )
                        }
                        Part::Stroke { path, fill, style } => {
                            if let Some(stroke) = stroke_for(style, &t) {
                                if let Some(outline) =
                                    path.stroke(&stroke, PathStroker::compute_resolution_scale(&t))
                                {
                                    self.path(
                                        &outline,
                                        t,
                                        FillRule::Winding,
                                        if mask { &FLAT } else { fill },
                                        &transform.color_transform,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Command::RenderBitmap {
                bitmap,
                transform,
                smoothing,
                pixel_snapping,
                region,
            } => {
                let mut m = transform.matrix;
                pixel_snapping.apply(&mut m);
                if let Some(r) = Rect::from_ltrb(
                    region.x_min as f32,
                    region.y_min as f32,
                    region.x_max as f32,
                    region.y_max as f32,
                ) {
                    let fill = Fill::Bitmap {
                        handle: bitmap.clone(),
                        transform: Transform::identity(),
                        smoothed: *smoothing,
                        repeating: false,
                    };
                    self.path(
                        &PathBuilder::from_rect(r),
                        render_transform(&m),
                        FillRule::Winding,
                        if mask { &FLAT } else { &fill },
                        &transform.color_transform,
                    );
                }
            }
            Command::DrawRect { color, matrix } => self.path(
                &PathBuilder::from_rect(Rect::from_xywh(0., 0., 1., 1.).unwrap()),
                render_transform(matrix),
                FillRule::Winding,
                &Fill::Color(*color),
                &ColorTransform::IDENTITY,
            ),
            Command::Blend(list, _) if mask => {
                for c in &list.commands {
                    self.emit(c, true);
                }
            }
            Command::Blend(list, mode) => {
                self.isolated(&list.commands, Self::blend_code(mode));
            }
            Command::RenderAlphaMask {
                maskee_commands, ..
            } if mask => {
                for c in &maskee_commands.commands {
                    self.emit(c, true);
                }
            }
            Command::RenderAlphaMask { .. } => self.isolated(std::slice::from_ref(c), 0),
            _ => unreachable!(),
        }
    }
    fn layer(&mut self, pm: &mut Pixmap) {
        if let Some(b) = Self::bounds(pm) {
            self.image(pm, b);
            self.u(4);
            for v in b {
                self.u(v as u32);
            }
        }
        pm.fill(tiny_skia::Color::TRANSPARENT);
    }
    /// Define texture 0 as the `bounds` part of `pm`.
    fn image(&mut self, pm: &Pixmap, [left, top, right, bottom]: [usize; 4]) {
        let w = pm.width() as usize;
        self.u(1);
        self.u(0);
        self.u((right - left) as u32);
        self.u((bottom - top) as u32);
        for y in top..bottom {
            self.buf
                .extend_from_slice(&pm.data()[(y * w + left) * 4..(y * w + right) * 4]);
        }
    }
    /// Left, top, right and bottom of the pixels that are not fully transparent.
    fn bounds(pm: &Pixmap) -> Option<[usize; 4]> {
        // Emit only nontransparent bounds. Compare chunks against zero to
        // skip transparent runs without inspecting each channel separately.
        let (w, h) = (pm.width() as usize, pm.height() as usize);
        let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
        for (y, row) in pm.data().chunks_exact(w * 4).enumerate() {
            let mut chunks = row.chunks_exact(32);
            let tail = chunks.remainder();
            let mut first = w;
            let mut last = 0;
            if let Some(i) = chunks.position(|c| c != [0u8; 32]) {
                first = i * 8;
                last = first + 8;
                if let Some(j) = chunks.rposition(|c| c != [0u8; 32]) {
                    last += (j + 1) * 8;
                }
            }
            if tail.iter().any(|v| *v != 0) {
                first = first.min(w - tail.len() / 4);
                last = w;
            }
            if last > first {
                top = top.min(y);
                bottom = y + 1;
                left = left.min(first);
                right = right.max(last);
            }
        }
        (right > left).then_some([left, top, right, bottom])
    }
}
pub(super) fn encode(
    buf: &mut Vec<u8>,
    pm: &mut Pixmap,
    list: &CommandList,
    clear: Color,
    q: StageQuality,
) {
    buf.clear();
    let mut r = Raster::new(pm.width(), pm.height(), Transform::identity(), q, None);
    let mut scene = Scene {
        buf,
        textures: Vec::new(),
        smooth: r.smooth_ok,
        aa: r.aa,
        size: (pm.width(), pm.height()),
    };
    scene.u(0x314e4353);
    scene.u(u32::from_le_bytes([clear.r, clear.g, clear.b, clear.a]));
    let mut pending = false;
    let mut rest = &list.commands[..];
    while let Some(cmd) = rest.first() {
        // Inside a software mask group every command stays in software.
        let gpu = if !r.frames.is_empty() {
            None
        } else if matches!(cmd, Command::PushMask) {
            Scene::mask_group(rest)
        } else {
            Scene::supported(cmd).then_some(1)
        };
        if let Some(n) = gpu {
            if pending {
                scene.layer(pm);
                pending = false;
            }
            if matches!(cmd, Command::PushMask) {
                scene.masked(&rest[..n]);
            } else {
                scene.emit(cmd, false);
            }
            rest = &rest[n..];
        } else {
            if !pending {
                pm.fill(tiny_skia::Color::TRANSPARENT);
            }
            r.command(pm, cmd);
            pending = true;
            rest = &rest[1..];
        }
    }
    if pending {
        scene.layer(pm);
    }
    scene.u(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use swf::BlendMode;

    fn rect() -> Command {
        Command::DrawRect {
            color: Color::WHITE,
            matrix: ruffle_render::matrix::Matrix::scale(4., 4.),
        }
    }
    fn list(commands: Vec<Command>) -> CommandList {
        let mut l = CommandList::new();
        l.commands = commands;
        l
    }
    fn masked(mut mask: Vec<Command>, drawn: Vec<Command>) -> Vec<Command> {
        mask.insert(0, Command::PushMask);
        mask.push(Command::ActivateMask);
        mask.extend(drawn);
        mask.extend([Command::DeactivateMask, Command::PopMask]);
        mask
    }
    fn blend(commands: Vec<Command>) -> Command {
        Command::Blend(
            list(commands),
            RenderBlendMode::Builtin(BlendMode::Multiply),
        )
    }
    fn alpha_mask() -> Command {
        Command::RenderAlphaMask {
            maskee_commands: list(vec![rect()]),
            mask_commands: list(vec![rect()]),
        }
    }
    /// The operations of the packet for `commands`, without texture definitions.
    fn ops(commands: Vec<Command>) -> Vec<u32> {
        let mut buf = Vec::new();
        let mut pm = Pixmap::new(8, 8).unwrap();
        encode(&mut buf, &mut pm, &list(commands), Color::WHITE, StageQuality::High);
        let u: Vec<u32> = buf
            .chunks(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let (mut i, mut out) = (2, Vec::new());
        while u[i] != 0 {
            let op = u[i];
            i += match op {
                1 => 4 + (u[i + 2] * u[i + 3]) as usize,
                2 => 25 + u[i + 24] as usize / 4,
                4 => 5,
                7 => 5 + 2 * u[i + 4] as usize,
                8..=10 => 1,
                11 => 6,
                _ => panic!("operation {op}"),
            };
            if op != 1 {
                out.push(op);
            }
        }
        assert_eq!(i + 1, u.len());
        out
    }

    #[test]
    fn masks_and_blends_reach_the_presenter() {
        assert_eq!(ops(masked(vec![rect()], vec![rect()])), [8, 2, 9, 2, 10]);
        // A blend with a mask of its own keeps its operator, alone or below another mask.
        let own = || blend(masked(vec![rect()], vec![rect()]));
        assert_eq!(ops(vec![rect(), own()]), [2, 11]);
        assert_eq!(ops(masked(vec![rect()], vec![own()])), [8, 2, 9, 11, 10]);
        // The same for a blend next to an alpha mask.
        assert_eq!(
            ops(masked(vec![rect()], vec![alpha_mask(), blend(vec![rect()])])),
            [8, 2, 9, 4, 11, 10]
        );
        // As the mask itself, both count by their geometry only.
        assert_eq!(
            ops(masked(vec![blend(vec![rect()]), alpha_mask()], vec![rect()])),
            [8, 2, 2, 9, 2, 10]
        );
    }

    #[test]
    fn what_the_presenter_cannot_do_stays_in_software() {
        // A mask inside a blend that is itself part of a mask (`Raster` ignores the inner one),
        // and an unclosed group.
        let nested = || blend(masked(vec![rect()], vec![rect()]));
        assert_eq!(ops(masked(vec![rect(), nested()], vec![rect()])), [4]);
        assert_eq!(ops(masked(vec![nested()], vec![rect()])), [0u32; 0]);
        assert_eq!(ops(vec![Command::PushMask, rect()]), [0u32; 0]);
        // Eight nested masks, one more than the stencil can count.
        let mut deep = vec![rect()];
        for _ in 0..7 {
            deep = masked(vec![rect()], deep);
        }
        assert_eq!(ops(deep.clone()).iter().filter(|op| **op == 8).count(), 7);
        assert_eq!(ops(masked(vec![rect()], deep)), [4]);
        // Whatever comes after a finished group is ignored geometry or a new group.
        let mut late = masked(vec![rect()], vec![rect()]);
        late.insert(late.len() - 1, alpha_mask());
        assert_eq!(ops(late), [8, 2, 9, 2, 10]);
    }
}
