//! Retained scene: a flat list of instanced SDF primitives in a few fixed layers, plus at most
//! one mosaic draw. The renderer turns a scene into two to four draw calls.
//!
//! Builders take logical coordinates; instances store physical pixels so the shaders work in
//! device space and hairlines stay whole device pixels (`max(1, floor(s + 0.25))`).

use bytemuck::{Pod, Zeroable};

use crate::backend::Preview;
use crate::layout::{Point, Rect};
use crate::theme::Rgba;

/// Primitive kinds understood by `shaders/prim.wgsl`. Keep in sync with the `K_*` constants.
pub mod kind {
    pub const RECT: u32 = 0;
    pub const CIRCLE: u32 = 1;
    pub const LINE: u32 = 2;
    pub const GLYPH: u32 = 3;
    pub const SHADOW: u32 = 4;
    pub const GEAR: u32 = 5;
    pub const IMAGE: u32 = 6;
    pub const DEVELOP: u32 = 7;
    pub const FIELD: u32 = 8;
    pub const DOT_GRID: u32 = 9;
    pub const COLOR_IMAGE: u32 = 10;
    pub const ACTIVITY: u32 = 11;
}

/// Keep these values in step with the shared activity shader. The movement
/// follows the UI clock, never an estimate of how much work remains.
pub(crate) const ACTIVITY_INK: Rgba = Rgba::hex(0x8C939D);
pub(crate) const ACTIVITY_MIN: f32 = 32.;

pub(crate) fn activity_phase(time: f32, index: u32) -> f32 {
    (time / 2.4 + (index % 61 * 37 % 61) as f32 / 61.).fract()
}

/// One instance; 128 bytes, read by the vertex shader from a storage buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Prim {
    /// Quad covered, physical px: x, y, w, h.
    pub rect: [f32; 4],
    /// Straight-alpha sRGB color (kinds use it as ink or tint).
    pub color: [f32; 4],
    pub p0: [f32; 4],
    pub p1: [f32; 4],
    pub p2: [f32; 4],
    /// Clip rectangle, physical px: x0, y0, x1, y1.
    pub clip: [f32; 4],
    /// Halftone entrance mask: progress 0..1 (1 = fully shown), pitch px, origin x, origin y.
    pub mask: [f32; 4],
    pub kind: u32,
    pub flags: u32,
    /// Kind-specific scalars (field: the mask ellipse radii, physical px).
    pub extra: [f32; 2],
}

/// Fill order bit packed into `MosaicBand::layout[0]` (`minor | order << 31`).
pub const MOSAIC_ROW_MAJOR: u32 = 1 << 31;

/// Draw order. The mosaic draw sits between `Surface` and `Content`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Layer {
    /// Canvas, tile surfaces, previews, the idle field.
    Surface = 0,
    /// Seams, fills, frames drawn over surfaces and the mosaic.
    Content = 1,
    /// Labels and their halos.
    Overlay = 2,
    /// The configuration compartment below the slab.
    Compartment = 3,
    /// SPLIT_LOUPE: full-bleed inspection above the slab content, below the chrome.
    Loupe = 4,
    /// Window controls, gear, rim, focus underline; topmost.
    Chrome = 5,
}

impl Layer {
    /// Back-to-front order used by the renderer.
    pub const ORDER: [Layer; LAYER_COUNT] =
        [Layer::Surface, Layer::Content, Layer::Overlay, Layer::Compartment, Layer::Loupe, Layer::Chrome];
}

pub const LAYER_COUNT: usize = 6;

/// Per-band parameters of the mosaic, consumed by `shaders/mosaic.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct MosaicBand {
    /// Grid origin and square size, physical px: origin x, origin y, pitch, cell.
    pub grid: [f32; 4],
    /// Band clip rect, physical px: x0, y0, x1, y1.
    pub clip: [f32; 4],
    /// Group tint (sRGB) and band opacity.
    pub tint: [f32; 4],
    /// `minor | order << 31` (squares per fill line; bit 31 set = row-major), first square
    /// (global), square count, files per square.
    pub layout: [u32; 4],
    /// first slot in the permutation buffer, file count, group id, flags.
    pub files: [u32; 4],
}

/// The mosaic part of a frame. `bands` index the permutation buffer the UI keeps in
/// [`crate::ui::mosaic::MosaicModel`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MosaicDraw {
    pub bands: Vec<MosaicBand>,
    pub total_squares: u32,
    /// Seconds of active shimmer. Paused while idle.
    pub time: f32,
    /// Overall opacity (cross-fade with tiles).
    pub alpha: f32,
}

/// How the slab's outline is produced.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowShape {
    /// The OS clips the corners and draws the border (Windows 11 DWM): opaque full-rect output.
    Os,
    /// The shader cuts the 10 px corners and draws the 1 px border over a transparent surface
    /// (macOS, Wayland/X11 compositors, headless captures).
    Shader { radius: f32 },
}

#[derive(Clone, Debug)]
pub struct Scene {
    pub scale: f32,
    pub size_px: (u32, u32),
    pub time: f32,
    pub shape: WindowShape,
    layers: [Vec<Prim>; LAYER_COUNT],
    /// Bit per layer: the layer holds an `IMAGE` or `DEVELOP` primitive (needs the full shader).
    media: u8,
    clip_stack: Vec<[f32; 4]>,
    mask: [f32; 4],
    pub mosaic: Option<MosaicDraw>,
    /// Original and result, shared with the loupe for the duration of the frame.
    pub images: [Option<Preview>; 2],
}

const NO_MASK: [f32; 4] = [1.0, 6.0, 0.0, 0.0];

impl Scene {
    pub fn new() -> Scene {
        Scene {
            scale: 1.0,
            size_px: (1, 1),
            time: 0.0,
            shape: WindowShape::Os,
            layers: Default::default(),
            media: 0,
            clip_stack: Vec::new(),
            mask: NO_MASK,
            mosaic: None,
            images: [None, None],
        }
    }

    /// Clears for a new frame, keeping allocations.
    pub fn begin(&mut self, size_px: (u32, u32), scale: f32, time: f32, shape: WindowShape) {
        self.size_px = size_px;
        self.scale = scale;
        self.time = time;
        self.shape = shape;
        for l in &mut self.layers {
            l.clear();
        }
        self.media = 0;
        self.clip_stack.clear();
        self.mask = NO_MASK;
        self.mosaic = None;
        self.images = [None, None];
    }

    pub fn layer(&self, layer: Layer) -> &[Prim] {
        &self.layers[layer as usize]
    }

    /// True if `layer` holds a primitive only the full shader draws (`IMAGE`, `DEVELOP`).
    pub fn has_media(&self, layer: Layer) -> bool {
        self.media & (1 << layer as u8) != 0
    }

    /// True if any layer other than `layer` holds a media primitive.
    pub fn has_media_outside(&self, layer: Layer) -> bool {
        self.media & !(1 << layer as u8) != 0
    }

    pub fn prim_count(&self) -> usize {
        self.layers.iter().map(Vec::len).sum()
    }

    /// Device pixels of a 1 px hairline at this scale: 1 up to 150 %, 2 at 175-250 %, 3 at 300 %.
    pub fn hairline_px(&self) -> f32 {
        crate::layout::labels::hairline_px(f64::from(self.scale)) as f32
    }

    /// A 1 px hairline in logical units.
    pub fn hairline(&self) -> f32 {
        self.hairline_px() / self.scale
    }

    fn px(&self, r: Rect) -> [f32; 4] {
        [r.x * self.scale, r.y * self.scale, r.w * self.scale, r.h * self.scale]
    }

    fn current_clip(&self) -> [f32; 4] {
        self.clip_stack.last().copied().unwrap_or([-1e6, -1e6, 1e6, 1e6])
    }

    /// Intersects the clip with `r` until [`Scene::pop_clip`].
    pub fn push_clip(&mut self, r: Rect) {
        let c = self.current_clip();
        let s = self.scale;
        let n = [(r.x * s).max(c[0]), (r.y * s).max(c[1]), (r.right() * s).min(c[2]), (r.bottom() * s).min(c[3])];
        self.clip_stack.push(n);
    }

    pub fn pop_clip(&mut self) {
        self.clip_stack.pop();
    }

    /// Applies a halftone entrance mask to subsequent primitives (`progress` 1 = no mask).
    pub fn set_develop_mask(&mut self, progress: f32, pitch: f32, origin: Point) {
        let pitch_px = (pitch * self.scale).round().max(1.0);
        self.mask = [progress.clamp(0.0, 1.0), pitch_px, origin.x * self.scale, origin.y * self.scale];
    }

    pub fn clear_develop_mask(&mut self) {
        self.mask = NO_MASK;
    }

    pub fn push(&mut self, layer: Layer, mut prim: Prim) {
        prim.clip = self.current_clip();
        prim.mask = self.mask;
        self.push_raw(layer, prim);
    }

    pub fn push_raw(&mut self, layer: Layer, prim: Prim) {
        if matches!(prim.kind, kind::IMAGE | kind::DEVELOP | kind::COLOR_IMAGE) {
            self.media |= 1 << layer as u8;
        }
        self.layers[layer as usize].push(prim);
    }

    fn base(&self, kind: u32, rect: [f32; 4], color: Rgba) -> Prim {
        Prim { rect, color: color.to_array(), kind, ..Prim::default() }
    }

    /// Both halves use an identical destination rectangle, clipped at the divider.
    pub fn color_image(&mut self, side: usize, image: &Preview, r: Rect, nearest: bool, alpha: f32) {
        self.color_image_on(Layer::Loupe, side, image, r, nearest, alpha);
    }

    pub(crate) fn color_image_on(
        &mut self,
        layer: Layer,
        side: usize,
        image: &Preview,
        r: Rect,
        nearest: bool,
        alpha: f32,
    ) {
        let Some(slot) = self.images.get_mut(side) else { return };
        *slot = Some(image.clone());
        let mut prim = Prim { kind: kind::COLOR_IMAGE, rect: self.px(r), ..Prim::default() };
        prim.flags = side as u32 | (u32::from(nearest) << 1);
        prim.color[3] = alpha;
        self.push(layer, prim);
    }

    /// Filled rectangle with optional corner radius (logical).
    pub fn rect(&mut self, layer: Layer, r: Rect, color: Rgba, radius: f32) {
        if color.a <= 0.0 || r.w <= 0.0 || r.h <= 0.0 {
            return;
        }
        let mut p = self.base(kind::RECT, self.px(r), color);
        p.p0 = [radius * self.scale, 0.0, 0.0, 0.0];
        self.push(layer, p);
    }

    /// Rectangle outline drawn inside `r`, `width_px` device pixels wide.
    pub fn stroke_rect(&mut self, layer: Layer, r: Rect, color: Rgba, width_px: f32, radius: f32) {
        if color.a <= 0.0 {
            return;
        }
        let mut p = self.base(kind::RECT, self.px(r), color);
        p.p0 = [radius * self.scale, width_px, 0.0, 0.0];
        self.push(layer, p);
    }

    /// Axis-aligned hairline of `width_px` device pixels from `a` to `b` (snapped to pixels).
    pub fn hline(&mut self, layer: Layer, x0: f32, x1: f32, y: f32, color: Rgba, width_px: f32) {
        let s = self.scale;
        let y_px = (y * s).round();
        let r = [(x0 * s).round(), y_px, ((x1 - x0) * s).round(), width_px];
        let mut p = self.base(kind::RECT, r, color);
        p.p0 = [0.0; 4];
        self.push(layer, p);
    }

    pub fn vline(&mut self, layer: Layer, x: f32, y0: f32, y1: f32, color: Rgba, width_px: f32) {
        let s = self.scale;
        let r = [(x * s).round(), (y0 * s).round(), width_px, ((y1 - y0) * s).round()];
        let p = self.base(kind::RECT, r, color);
        self.push(layer, p);
    }

    pub fn circle(&mut self, layer: Layer, c: Point, radius: f32, color: Rgba) {
        let r = Rect::new(c.x - radius, c.y - radius, radius * 2.0, radius * 2.0);
        let p = self.base(kind::CIRCLE, self.px(r), color);
        self.push(layer, p);
    }

    /// Circle outline; `stroke_px` device pixels centred on `radius`.
    pub fn ring(&mut self, layer: Layer, c: Point, radius: f32, stroke_px: f32, color: Rgba) {
        let r = Rect::new(c.x - radius, c.y - radius, radius * 2.0, radius * 2.0);
        let mut p = self.base(kind::CIRCLE, self.px(r), color);
        p.p0 = [0.0, stroke_px, 0.0, 0.0];
        self.push(layer, p);
    }

    /// Anti-aliased segment (diagonals, glyphs of the window controls).
    pub fn line(&mut self, layer: Layer, a: Point, b: Point, width_px: f32, color: Rgba) {
        let s = self.scale;
        let pad = width_px + 2.0;
        let (ax, ay, bx, by) = (a.x * s, a.y * s, b.x * s, b.y * s);
        let rect = [ax.min(bx) - pad, ay.min(by) - pad, (ax - bx).abs() + 2.0 * pad, (ay - by).abs() + 2.0 * pad];
        let mut p = self.base(kind::LINE, rect, color);
        p.p0 = [ax, ay, bx, by];
        p.p1 = [width_px, 0.0, 0.0, 0.0];
        self.push(layer, p);
    }

    /// Gaussian-blurred box (text halos). `sigma` in logical px.
    pub fn shadow(&mut self, layer: Layer, r: Rect, sigma: f32, color: Rgba) {
        let s = self.scale;
        let spread = sigma * 3.0;
        let outer = Rect::new(r.x - spread, r.y - spread, r.w + 2.0 * spread, r.h + 2.0 * spread);
        let mut p = self.base(kind::SHADOW, self.px(outer), color);
        p.p0 = [r.x * s, r.y * s, r.right() * s, r.bottom() * s];
        p.p1 = [sigma * s, 0.0, 0.0, 0.0];
        self.push(layer, p);
    }

    /// The 6-tooth hairline gear, centred on its tooth circle, rotated by `degrees`.
    pub fn gear(&mut self, layer: Layer, center: Point, size: f32, degrees: f32, color: Rgba) {
        let half = size * 0.5 + 1.0;
        let r = Rect::new(center.x - half, center.y - half, half * 2.0, half * 2.0);
        let mut p = self.base(kind::GEAR, self.px(r), color);
        p.p0 = [degrees.to_radians(), self.scale, size * 0.5, 0.0];
        self.push(layer, p);
    }

    /// A glyph quad from the glyph atlas; `atlas_px` is the glyph's top-left in the atlas.
    pub fn glyph_px(&mut self, layer: Layer, rect_px: [f32; 4], atlas_px: [f32; 2], color: Rgba) {
        let mut p = self.base(kind::GLYPH, rect_px, color);
        p.p1 = [atlas_px[0], atlas_px[1], 0.0, 0.0];
        self.push(layer, p);
    }

    /// Sparse dot grid with a frame inset (misc surface).
    pub fn dot_grid(&mut self, layer: Layer, r: Rect, pitch: f32, radius: f32, color: Rgba) {
        let mut p = self.base(kind::DOT_GRID, self.px(r), color);
        p.p0 = [pitch * self.scale, radius * self.scale, 0.0, 0.0];
        self.push(layer, p);
    }

    /// A quiet sweep on the running file only. Store its phase on the primitive
    /// so the CPU renderer invalidates the right tile even if progress stalls.
    pub fn activity(&mut self, layer: Layer, r: Rect, index: u32, alpha: f32) {
        if r.w.min(r.h) < ACTIVITY_MIN || alpha <= 0. {
            return;
        }
        let mut p = self.base(kind::ACTIVITY, self.px(r), ACTIVITY_INK.fade(alpha));
        p.p0[0] = activity_phase(self.time, index);
        self.push(layer, p);
    }

    pub fn set_mosaic(&mut self, draw: MosaicDraw) {
        self.mosaic = Some(draw);
    }
}

impl Default for Scene {
    fn default() -> Self {
        Scene::new()
    }
}

/// Parameters of a preview image or develop primitive (see `prim.wgsl`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageParams {
    /// Preview position in the preview atlas, px: x0, y0, x1, y1 (already cover-fitted).
    pub uv_px: [f32; 4],
    /// Black veil alpha (0.38-0.62).
    pub veil: f32,
    /// Mild S-curve strength.
    pub curve: f32,
    /// Completion pulse, +0.18 → 0.
    pub pulse: f32,
}

/// Develop effect state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DevelopParams {
    /// The preview once the codec has produced one; before that only the noise aura shows.
    pub image: Option<ImageParams>,
    /// Height of the development front, 0 (bottom) .. 1 (top, finished).
    pub front: f32,
    /// 0 = noise aura only, 1 = structure from the preview.
    pub structure: f32,
    /// Halftone pitch, logical px (drawn at `round(pitch·s)` px).
    pub pitch: f32,
    /// Per-tile noise seed.
    pub seed: f32,
    /// Freeze drift (reduced motion).
    pub still: bool,
}

/// Per-dot knockout multipliers of the IDLE field: one R8 texel per lattice dot in the glyph
/// atlas, `cols × rows` dots starting at lattice index `n0` (relative to the field centre).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnockoutGrid {
    pub atlas: (u32, u32),
    pub n0: (i32, i32),
    pub cols: u32,
    pub rows: u32,
}

impl KnockoutGrid {
    /// Largest grid the prim flags can address (the field mask spans at most 83 pitches).
    pub const MAX_DIM: u32 = 127;
    pub const MAX_OFFSET: i32 = 127;
}

/// Idle dot field state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldParams {
    pub pitch: f32,
    pub radius: f32,
    /// Fraction of each dot's distance moved toward the centre (the drop collapse).
    pub contraction: f32,
    /// Alpha multiplier (2.2 on drag-over: 0.16 → 0.35).
    pub gain: f32,
    pub lens: Point,
    /// 0..1 lens presence.
    pub lens_strength: f32,
    /// 0..1 radial intro.
    pub intro: f32,
    /// Lattice and mask centre, logical (the slab centre).
    pub center: Point,
    /// Mask ellipse radii, logical.
    pub radii: (f32, f32),
    /// Glyph-hugging title and hint knockout.
    pub knockout: Option<KnockoutGrid>,
    /// Freeze breathing (reduced motion).
    pub still: bool,
}

impl FieldParams {
    /// Pitch in device pixels: `max(2, round(14·s))`.
    pub fn pitch_px(&self, scale: f32) -> f32 {
        (self.pitch * scale).round().max(2.0)
    }

    /// Lattice centre in device pixels (a pixel centre, so dots are crisp).
    pub fn center_px(&self, scale: f32) -> (f32, f32) {
        ((self.center.x * scale).floor() + 0.5, (self.center.y * scale).floor() + 0.5)
    }
}

impl Scene {
    pub fn image(&mut self, layer: Layer, r: Rect, params: ImageParams, alpha: f32) {
        let mut p = self.base(kind::IMAGE, self.px(r), Rgba::rgb(1.0, 1.0, 1.0).with_alpha(alpha));
        p.p0 = [params.veil, params.curve, params.pulse, 0.0];
        p.p1 = params.uv_px;
        self.push(layer, p);
    }

    pub fn develop(&mut self, layer: Layer, r: Rect, params: DevelopParams, ink: Rgba) {
        let mut p = self.base(kind::DEVELOP, self.px(r), ink);
        p.p0 = [params.front, params.structure, (params.pitch * self.scale).round().max(1.0), params.seed];
        if let Some(image) = params.image {
            p.p1 = image.uv_px;
            p.p2 = [image.veil, image.curve, image.pulse, 0.0];
        }
        p.flags = u32::from(params.still) | (u32::from(params.image.is_some()) << 1);
        self.push(layer, p);
    }

    /// The dot field over `r` (the part of the slab where dots can show: the mask ellipse's
    /// extent plus the lens box, never the whole slab).
    pub fn field(&mut self, layer: Layer, r: Rect, params: FieldParams, ink: Rgba) {
        if r.w <= 0.0 || r.h <= 0.0 {
            return;
        }
        let s = self.scale;
        let mut p = self.base(kind::FIELD, self.px(r), ink);
        let (cx, cy) = params.center_px(s);
        p.p0 = [params.pitch_px(s), params.radius * s, params.contraction, params.gain];
        p.p1 = [params.lens.x * s, params.lens.y * s, params.lens_strength, params.intro];
        p.p2 = [cx, cy, 0.0, 0.0];
        p.extra = [params.radii.0 * s, params.radii.1 * s];
        p.flags = u32::from(params.still);
        if let Some(k) = params.knockout.filter(|k| {
            k.cols > 0
                && k.rows > 0
                && k.cols <= KnockoutGrid::MAX_DIM
                && k.rows <= KnockoutGrid::MAX_DIM
                && k.n0.0.abs() <= KnockoutGrid::MAX_OFFSET
                && k.n0.1.abs() <= KnockoutGrid::MAX_OFFSET
        }) {
            p.p2[2] = k.atlas.0 as f32;
            p.p2[3] = k.atlas.1 as f32;
            let off = |v: i32| (v + 128) as u32 & 0xFF;
            p.flags |= (k.cols << 1) | (k.rows << 8) | (off(k.n0.0) << 15) | (off(k.n0.1) << 23) | (1 << 31);
        }
        self.push(layer, p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prim_is_128_bytes() {
        assert_eq!(std::mem::size_of::<Prim>(), 128);
        assert_eq!(std::mem::size_of::<MosaicBand>(), 80);
    }

    #[test]
    fn clip_and_layers() {
        let mut s = Scene::new();
        s.begin((1840, 672), 2.0, 0.0, WindowShape::Os);
        s.push_clip(Rect::new(10.0, 10.0, 100.0, 50.0));
        s.rect(Layer::Content, Rect::new(0.0, 0.0, 20.0, 20.0), Rgba::hex(0xFFFFFF), 0.0);
        s.pop_clip();
        s.rect(Layer::Chrome, Rect::new(0.0, 0.0, 20.0, 20.0), Rgba::hex(0xFFFFFF), 0.0);
        assert_eq!(s.layer(Layer::Content)[0].clip, [20.0, 20.0, 220.0, 120.0]);
        assert_eq!(s.layer(Layer::Content)[0].rect, [0.0, 0.0, 40.0, 40.0]);
        assert!(s.layer(Layer::Chrome)[0].clip[0] < -1000.0);
        assert_eq!(s.hairline_px(), 2.0);
        assert_eq!(s.prim_count(), 2);
        s.begin((1380, 504), 1.5, 0.0, WindowShape::Os);
        assert_eq!(s.hairline_px(), 1.0, "1 px up to 150 %");
        s.begin((1610, 588), 1.75, 0.0, WindowShape::Os);
        assert_eq!(s.hairline_px(), 2.0);
        s.begin((2760, 1008), 3.0, 0.0, WindowShape::Os);
        assert_eq!(s.hairline_px(), 3.0);
    }

    #[test]
    fn field_packs_knockout_grid() {
        let mut s = Scene::new();
        s.begin((920, 336), 1.0, 0.0, WindowShape::Os);
        let params = FieldParams {
            pitch: 14.0,
            radius: 1.0,
            contraction: 0.0,
            gain: 1.0,
            lens: Point::default(),
            lens_strength: 0.0,
            intro: 1.0,
            center: Point::new(460.0, 168.0),
            radii: (533.6, 174.72),
            knockout: Some(KnockoutGrid { atlas: (900, 12), n0: (-9, -3), cols: 19, rows: 6 }),
            still: false,
        };
        s.field(Layer::Surface, Rect::new(0.0, 0.0, 920.0, 336.0), params, Rgba::hex(0xFFFFFF));
        let p = s.layer(Layer::Surface)[0];
        assert_eq!(p.p2, [460.5, 168.5, 900.0, 12.0]);
        assert_eq!((p.flags >> 1) & 0x7F, 19);
        assert_eq!((p.flags >> 8) & 0x7F, 6);
        assert_eq!(((p.flags >> 15) & 0xFF) as i32 - 128, -9);
        assert_eq!(((p.flags >> 23) & 0xFF) as i32 - 128, -3);
        assert_eq!(p.flags >> 31, 1);
    }
}
