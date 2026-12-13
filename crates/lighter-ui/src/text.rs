//! Text: cosmic-text shaping with the bundled variable fonts, swash rasterization into an R8
//! glyph atlas, glyph quads in the primitive pass.
//!
//! - Only Inter and JetBrains Mono are parsed at startup (from `include_bytes!`). System fonts
//!   are loaded on a background thread the first time a string has a glyph neither font covers
//!   (CJK file names, emoji); the string is re-shaped when they arrive.
//! - Inter's `opsz` axis follows the font size (CSS `font-optical-sizing: auto`): glyphs are
//!   rasterized at `opsz = clamp(size, 14, 32)` and shaped advances are corrected by the
//!   difference in advance widths, so the title gets Inter Display spacing.
//! - Every string is shaped once per change and cached; glyphs are rasterized once per size and
//!   subpixel bin and cached in the atlas.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc;

use cosmic_text::{
    Attrs, Buffer, Family as CtFamily, FeatureTag, FontFeatures, FontSystem, Metrics, Shaping, Weight, Wrap, fontdb,
};
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Format, Vector};

use crate::layout::{Point, Rect};
use crate::motion::RollGlyph;
use crate::scene::{Layer, Scene};
use crate::theme::{Family, Rgba, TextStyle};

static INTER: &[u8] = include_bytes!("../../../assets/fonts/Inter-Variable.ttf");
static JETBRAINS_MONO: &[u8] = include_bytes!("../../../assets/fonts/JetBrainsMono-Variable.ttf");

/// Side of the square R8 glyph atlas.
pub const ATLAS_SIZE: u32 = 1024;
const SUBPIXEL_BINS: f32 = 4.0;
/// Entries kept by [`TextSystem::ink_span`] before it starts over.
const INK_SPAN_CACHE: usize = 64;
const OPSZ_MIN: f32 = 14.0;
const OPSZ_MAX: f32 = 32.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    pub font: fontdb::ID,
    pub glyph: u16,
    /// Pen position relative to the run origin (logical px; y positive = down).
    pub x: f32,
    pub y: f32,
    pub weight: u16,
    /// Optical size to rasterize at; `None` for fonts without an `opsz` axis.
    pub opsz: Option<f32>,
}

/// A shaped single-line string in logical pixels at its style's size.
#[derive(Clone, Debug, Default)]
pub struct ShapedText {
    pub glyphs: Vec<ShapedGlyph>,
    pub width: f32,
    /// Distance from the baseline to the top of capitals.
    pub cap_height: f32,
    pub ascent: f32,
    pub descent: f32,
    /// Some characters had no glyph in any loaded font.
    pub missing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ShapeKey {
    text: String,
    family: Family,
    size: u32,
    weight: u16,
    tracking: i32,
    uppercase: bool,
}

impl ShapeKey {
    fn new(text: &str, style: &TextStyle) -> ShapeKey {
        ShapeKey {
            text: text.to_owned(),
            family: style.family,
            size: style.size.to_bits(),
            weight: style.weight,
            tracking: (style.tracking * 10_000.0).round() as i32,
            uppercase: style.uppercase,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    font: fontdb::ID,
    glyph: u16,
    /// Physical size in 1/16 px.
    size: u32,
    weight: u16,
    opsz: u16,
    bin: u8,
}

#[derive(Clone, Copy, Debug)]
struct AtlasGlyph {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    left: i16,
    top: i16,
}

/// CPU coverage of a text run in device pixels: `width × height` texels whose top-left is
/// `(x, y)`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InkMask {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Pixels to copy into the GPU atlas.
#[derive(Clone, Debug)]
pub struct GlyphUpload {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// Shelf packer over the atlas.
#[derive(Debug)]
struct Shelves {
    size: u32,
    shelves: Vec<(u32, u32, u32)>, // y, height, next x
    next_y: u32,
}

impl Shelves {
    fn new(size: u32) -> Shelves {
        Shelves { size, shelves: Vec::new(), next_y: 0 }
    }

    fn clear(&mut self) {
        self.shelves.clear();
        self.next_y = 0;
    }

    fn alloc(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        let (w, h) = (w + 1, h + 1);
        if w > self.size || h > self.size {
            return None;
        }
        let mut best: Option<usize> = None;
        for (i, &(_, sh, x)) in self.shelves.iter().enumerate() {
            if sh >= h && sh <= h + h / 3 + 2 && x + w <= self.size && best.is_none_or(|b| self.shelves[b].1 > sh) {
                best = Some(i);
            }
        }
        if let Some(i) = best {
            let (y, _, x) = self.shelves[i];
            self.shelves[i].2 += w;
            return Some((x, y));
        }
        if self.next_y + h > self.size {
            return None;
        }
        let y = self.next_y;
        self.next_y += h;
        self.shelves.push((y, h, w));
        Some((0, y))
    }
}

enum SystemFonts {
    /// Only the bundled faces are loaded.
    Bundled,
    Loading(mpsc::Receiver<fontdb::Database>),
    Loaded,
}

pub struct TextSystem {
    fonts: FontSystem,
    sans_family: String,
    mono_family: String,
    sans_id: Option<fontdb::ID>,
    scaler: ScaleContext,
    shaped: HashMap<ShapeKey, (Arc<ShapedText>, u64)>,
    /// Horizontal ink extents by string, style and scale (see [`TextSystem::ink_span`]).
    ink_spans: HashMap<(ShapeKey, u32), (f32, f32)>,
    glyphs: HashMap<GlyphKey, Option<AtlasGlyph>>,
    /// Custom mask regions in the atlas: id → (top-left, w, h).
    masks: HashMap<u64, ((u32, u32), u32, u32)>,
    shelves: Shelves,
    uploads: Vec<GlyphUpload>,
    overflowed: bool,
    frame: u64,
    system: SystemFonts,
    on_fonts_loaded: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn bundled_db() -> fontdb::Database {
    let mut db = fontdb::Database::new();
    db.load_font_source(fontdb::Source::Binary(Arc::new(INTER)));
    db.load_font_source(fontdb::Source::Binary(Arc::new(JETBRAINS_MONO)));
    db
}

fn locale() -> String {
    sys_locale::get_locale().unwrap_or_else(|| "en-US".to_owned())
}

impl TextSystem {
    /// Parses only the two bundled fonts (a few milliseconds).
    pub fn new() -> TextSystem {
        let fonts = FontSystem::new_with_locale_and_db(locale(), bundled_db());
        let mut sys = TextSystem {
            fonts,
            sans_family: String::new(),
            mono_family: String::new(),
            sans_id: None,
            scaler: ScaleContext::new(),
            shaped: HashMap::new(),
            ink_spans: HashMap::new(),
            glyphs: HashMap::new(),
            masks: HashMap::new(),
            shelves: Shelves::new(ATLAS_SIZE),
            uploads: Vec::new(),
            overflowed: false,
            frame: 0,
            system: SystemFonts::Bundled,
            on_fonts_loaded: None,
        };
        sys.resolve_families();
        sys
    }

    /// Called (from a background thread) when system fallback fonts finish loading.
    pub fn set_fonts_loaded_callback(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.on_fonts_loaded = Some(wake);
    }

    fn resolve_families(&mut self) {
        let db = self.fonts.db();
        let mut sans = None;
        let mut mono = None;
        for face in db.faces() {
            let name = face.families.first().map(|f| f.0.clone()).unwrap_or_default();
            if face.post_script_name.starts_with("Inter") && sans.is_none() {
                sans = Some((name, face.id));
            } else if face.post_script_name.starts_with("JetBrainsMono") && mono.is_none() {
                mono = Some(name);
            }
        }
        let (sans_family, sans_id) = sans.map(|(n, id)| (n, Some(id))).unwrap_or_else(|| ("Inter".to_owned(), None));
        self.sans_family = sans_family;
        self.sans_id = sans_id;
        self.mono_family = mono.unwrap_or_else(|| "JetBrains Mono".to_owned());
    }

    /// Starts a new frame: ages caches and resets the overflow flag.
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        self.overflowed = false;
        if self.shaped.len() > 1024 {
            let frame = self.frame;
            self.shaped.retain(|_, (_, used)| frame - *used < 600);
        }
    }

    /// Forgets every rasterized glyph (the GPU atlas was recreated).
    pub fn reset_atlas(&mut self) {
        self.clear_atlas_contents();
        self.uploads.clear();
    }

    /// True if the atlas was cleared while this frame was being built; the caller rebuilds the
    /// scene once so no glyph points at evicted pixels.
    pub fn take_overflow(&mut self) -> bool {
        std::mem::take(&mut self.overflowed)
    }

    pub fn take_uploads(&mut self) -> Vec<GlyphUpload> {
        std::mem::take(&mut self.uploads)
    }

    pub fn has_uploads(&self) -> bool {
        !self.uploads.is_empty()
    }

    /// Polls the background system-font load. Returns true when fonts changed (redraw).
    pub fn poll_system_fonts(&mut self) -> bool {
        let SystemFonts::Loading(rx) = &self.system else { return false };
        match rx.try_recv() {
            Ok(db) => {
                self.fonts = FontSystem::new_with_locale_and_db(locale(), db);
                self.system = SystemFonts::Loaded;
                self.resolve_families();
                self.shaped.clear();
                self.ink_spans.clear();
                self.clear_atlas_contents();
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.system = SystemFonts::Loaded;
                false
            }
        }
    }

    pub fn system_fonts_loading(&self) -> bool {
        matches!(self.system, SystemFonts::Loading(_))
    }

    fn request_system_fonts(&mut self) {
        if !matches!(self.system, SystemFonts::Bundled) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = self.on_fonts_loaded.clone();
        let spawned = std::thread::Builder::new().name("lighter-fonts".into()).spawn(move || {
            let mut db = bundled_db();
            db.load_system_fonts();
            if tx.send(db).is_ok()
                && let Some(wake) = wake
            {
                wake();
            }
        });
        match spawned {
            Ok(_) => self.system = SystemFonts::Loading(rx),
            Err(err) => {
                tracing::warn!(%err, "cannot start the font loader thread");
                self.system = SystemFonts::Loaded;
            }
        }
    }

    /// Shapes `text` (cached).
    pub fn shape(&mut self, text: &str, style: &TextStyle) -> Arc<ShapedText> {
        let key = ShapeKey::new(text, style);
        if let Some((shaped, used)) = self.shaped.get_mut(&key) {
            *used = self.frame;
            return shaped.clone();
        }
        let shaped = Arc::new(self.shape_uncached(text, style));
        if shaped.missing {
            self.request_system_fonts();
        }
        self.shaped.insert(key, (shaped.clone(), self.frame));
        shaped
    }

    pub fn measure(&mut self, text: &str, style: &TextStyle) -> f32 {
        self.shape(text, style).width
    }

    /// Where `text`'s ink starts and ends relative to its pen origin (logical px, rasterized at
    /// `scale`). A display line centred on its advance sits off-centre by half the difference
    /// of its outer side bearings (≈ 4.5 px for the 44 px title "Lighter"); centring on this
    /// span puts the ink itself on the axis, as the renders do. Cached; an inkless string
    /// spans its advance.
    pub fn ink_span(&mut self, text: &str, style: &TextStyle, scale: f32) -> (f32, f32) {
        let key = (ShapeKey::new(text, style), scale.to_bits());
        if let Some(&span) = self.ink_spans.get(&key) {
            return span;
        }
        let ink = self.ink_mask(text, style, Point::new(0.0, 0.0), scale);
        let span = if ink.width == 0 {
            (0.0, self.measure(text, style))
        } else {
            (ink.x as f32 / scale, (ink.x + ink.width as i32) as f32 / scale)
        };
        // Only display lines ask; a bound keeps a stream of distinct strings from growing it.
        if self.ink_spans.len() >= INK_SPAN_CACHE {
            self.ink_spans.clear();
        }
        self.ink_spans.insert(key, span);
        span
    }

    fn shape_uncached(&mut self, text: &str, style: &TextStyle) -> ShapedText {
        let display = if style.uppercase { text.to_uppercase() } else { text.to_owned() };
        let family = match style.family {
            Family::Sans => self.sans_family.clone(),
            Family::Mono => self.mono_family.clone(),
        };
        let mut features = FontFeatures::new();
        features.enable(FeatureTag::new(b"tnum"));
        let attrs = Attrs::new()
            .family(CtFamily::Name(&family))
            .weight(Weight(style.weight))
            .letter_spacing(style.tracking)
            .font_features(features);
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(style.size, (style.size * 1.3).ceil()));
        buffer.set_wrap(Wrap::None);
        buffer.set_size(None, None);
        buffer.set_text(&display, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.fonts, false);

        let mut out = ShapedText::default();
        for run in buffer.layout_runs() {
            out.width = out.width.max(run.line_w);
            let mut shift = 0.0f32;
            for g in run.glyphs {
                if g.glyph_id == 0 {
                    out.missing = true;
                }
                let opsz = (Some(g.font_id) == self.sans_id).then(|| style.size.clamp(OPSZ_MIN, OPSZ_MAX));
                let x = g.x + g.font_size * g.x_offset;
                // `g.y` is already relative to the run's baseline (`run.line_y`).
                let y = g.y - g.font_size * g.y_offset;
                out.glyphs.push(ShapedGlyph {
                    font: g.font_id,
                    glyph: g.glyph_id,
                    x: x + shift,
                    y,
                    weight: g.font_weight.0,
                    opsz,
                });
                if let Some(opsz) = opsz.filter(|_| !run.rtl) {
                    shift += self.opsz_advance_delta(g.font_id, g.glyph_id, g.font_weight.0, opsz, g.font_size);
                }
            }
            out.width = out.width.max(run.line_w + shift);
        }
        let (ascent, descent, cap) = self.vertical_metrics(style);
        out.ascent = ascent;
        out.descent = descent;
        out.cap_height = cap;
        out
    }

    /// Advance difference between the size's optical instance and the default instance.
    fn opsz_advance_delta(&mut self, font: fontdb::ID, glyph: u16, weight: u16, opsz: f32, size: f32) -> f32 {
        let Some(f) = self.fonts.get_font(font, Weight(weight)) else { return 0.0 };
        let font_ref = f.as_swash();
        let vars = font_ref.variations();
        let Some(axis) = vars.clone().find(|v| v.tag() == swash::tag_from_bytes(b"opsz")) else { return 0.0 };
        let default_opsz = axis.default_value();
        if (opsz - default_opsz).abs() < 0.01 {
            return 0.0;
        }
        let wght = weight as f32;
        let target: Vec<_> = vars.normalized_coords([("wght", wght), ("opsz", opsz)]).collect();
        let base: Vec<_> = vars.normalized_coords([("wght", wght), ("opsz", default_opsz)]).collect();
        let a = font_ref.glyph_metrics(&target).scale(size).advance_width(glyph);
        let b = font_ref.glyph_metrics(&base).scale(size).advance_width(glyph);
        a - b
    }

    fn vertical_metrics(&mut self, style: &TextStyle) -> (f32, f32, f32) {
        let id = match style.family {
            Family::Sans => self.sans_id,
            Family::Mono => {
                self.fonts.db().faces().find(|f| f.post_script_name.starts_with("JetBrainsMono")).map(|f| f.id)
            }
        };
        let Some(font) = id.and_then(|id| self.fonts.get_font(id, Weight(style.weight))) else {
            return (style.size * 0.95, style.size * 0.25, style.size * 0.72);
        };
        let m = font.as_swash().metrics(&[]).scale(style.size);
        (m.ascent, m.descent, m.cap_height)
    }

    /// Renders one glyph's coverage with swash: (left, top, width, height, coverage).
    fn render_glyph(&mut self, key: GlyphKey) -> Option<(i32, i32, u32, u32, Vec<u8>)> {
        let font = self.fonts.get_font(key.font, Weight(key.weight))?;
        let font_ref = font.as_swash();
        let size = key.size as f32 / 16.0;
        let mut settings: Vec<(&str, f32)> = Vec::with_capacity(2);
        for v in font_ref.variations() {
            if v.tag() == swash::tag_from_bytes(b"wght") {
                settings.push(("wght", key.weight as f32));
            } else if v.tag() == swash::tag_from_bytes(b"opsz") && key.opsz > 0 {
                settings.push(("opsz", key.opsz as f32 / 10.0));
            }
        }
        let mut scaler = self.scaler.builder(font_ref).size(size).hint(false).variations(settings).build();
        let img = Render::new(&[Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline])
            .format(Format::Alpha)
            .offset(Vector::new(key.bin as f32 / SUBPIXEL_BINS, 0.0))
            .render(&mut scaler, key.glyph)?;
        let (w, h) = (img.placement.width, img.placement.height);
        if w == 0 || h == 0 {
            return None;
        }
        let coverage: Vec<u8> = match img.content {
            Content::Mask => img.data,
            // Closed palette: colour glyphs (emoji in file names) render as monochrome ink.
            Content::Color => img
                .data
                .chunks_exact(4)
                .map(|p| {
                    let l = 0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32;
                    ((l / 255.0) * p[3] as f32).round() as u8
                })
                .collect(),
            Content::SubpixelMask => img.data.chunks_exact(4).map(|p| p[1]).collect(),
        };
        Some((img.placement.left, img.placement.top, w, h, coverage))
    }

    fn rasterize(&mut self, key: GlyphKey) -> Option<AtlasGlyph> {
        if let Some(g) = self.glyphs.get(&key) {
            return *g;
        }
        let entry = self.render_glyph(key).and_then(|(left, top, w, h, coverage)| {
            let pos = match self.shelves.alloc(w, h) {
                Some(p) => p,
                None => {
                    self.clear_atlas_contents();
                    self.overflowed = true;
                    self.shelves.alloc(w, h)?
                }
            };
            self.uploads.push(GlyphUpload { x: pos.0, y: pos.1, w, h, data: coverage });
            Some(AtlasGlyph {
                x: pos.0 as u16,
                y: pos.1 as u16,
                w: w as u16,
                h: h as u16,
                left: left as i16,
                top: top as i16,
            })
        });
        self.glyphs.insert(key, entry);
        entry
    }

    fn clear_atlas_contents(&mut self) {
        self.shelves.clear();
        self.glyphs.clear();
        self.masks.clear();
    }

    /// A stable region of `w × h` texels in the glyph atlas for a custom R8 mask (the IDLE
    /// knockout), keyed by `id`. Returns its top-left and whether it was just allocated (then
    /// the caller writes its contents with [`TextSystem::write_mask`]). Regions live until the
    /// atlas is cleared, like glyphs.
    pub fn mask_slot(&mut self, id: u64, w: u32, h: u32) -> Option<((u32, u32), bool)> {
        if let Some(&(pos, sw, sh)) = self.masks.get(&id)
            && sw >= w
            && sh >= h
        {
            return Some((pos, false));
        }
        let pos = match self.shelves.alloc(w, h) {
            Some(p) => p,
            None => {
                self.clear_atlas_contents();
                self.overflowed = true;
                self.shelves.alloc(w, h)?
            }
        };
        self.masks.insert(id, (pos, w, h));
        Some((pos, true))
    }

    /// Uploads `data` (`w × h` R8 texels) at `pos` in the glyph atlas.
    pub fn write_mask(&mut self, pos: (u32, u32), w: u32, h: u32, data: Vec<u8>) {
        self.uploads.push(GlyphUpload { x: pos.0, y: pos.1, w, h, data });
    }

    /// Coverage of `text` drawn with its baseline at `origin` (logical) at `scale`, rendered on
    /// the CPU without touching the atlas: the ink the IDLE knockout keeps its distance from.
    pub fn ink_mask(&mut self, text: &str, style: &TextStyle, origin: Point, scale: f32) -> InkMask {
        let shaped = self.shape(text, style);
        let size_q = (style.size * scale * 16.0).round() as u32;
        let baseline_px = (origin.y * scale).round();
        let mut pieces = Vec::with_capacity(shaped.glyphs.len());
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for g in &shaped.glyphs {
            let x = (origin.x + g.x) * scale;
            let mut ix = x.floor();
            let mut bin = ((x - ix) * SUBPIXEL_BINS).round();
            if bin >= SUBPIXEL_BINS {
                bin = 0.0;
                ix += 1.0;
            }
            let key = GlyphKey {
                font: g.font,
                glyph: g.glyph,
                size: size_q,
                weight: g.weight,
                opsz: g.opsz.map_or(0, |o| (o * 10.0).round() as u16),
                bin: bin as u8,
            };
            let Some((left, top, w, h, cov)) = self.render_glyph(key) else { continue };
            let gx = ix as i32 + left;
            let gy = (baseline_px + (g.y * scale).round()) as i32 - top;
            x0 = x0.min(gx);
            y0 = y0.min(gy);
            x1 = x1.max(gx + w as i32);
            y1 = y1.max(gy + h as i32);
            pieces.push((gx, gy, w, h, cov));
        }
        if pieces.is_empty() {
            return InkMask::default();
        }
        let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let mut data = vec![0u8; (w * h) as usize];
        for (gx, gy, gw, gh, cov) in pieces {
            for row in 0..gh {
                let dst = ((gy - y0) as u32 + row) * w + (gx - x0) as u32;
                for col in 0..gw {
                    let d = &mut data[(dst + col) as usize];
                    *d = (*d).max(cov[(row * gw + col) as usize]);
                }
            }
        }
        InkMask { x: x0, y: y0, width: w, height: h, data }
    }
    /// Draws `text` with its left end at `origin.x` and baseline at `origin.y` (logical).
    /// Returns the advance width.
    pub fn draw(
        &mut self,
        scene: &mut Scene,
        layer: Layer,
        text: &str,
        style: &TextStyle,
        color: Rgba,
        origin: Point,
    ) -> f32 {
        let shaped = self.shape(text, style);
        self.draw_shaped(scene, layer, &shaped, style, color, origin);
        shaped.width
    }

    pub fn draw_shaped(
        &mut self,
        scene: &mut Scene,
        layer: Layer,
        shaped: &ShapedText,
        style: &TextStyle,
        color: Rgba,
        origin: Point,
    ) {
        if color.a <= 0.0 {
            return;
        }
        let s = scene.scale;
        let size_q = (style.size * s * 16.0).round() as u32;
        // Baselines snap to device pixels; x keeps subpixel precision in four bins.
        let baseline_px = (origin.y * s).round();
        for g in &shaped.glyphs {
            let x = (origin.x + g.x) * s;
            let mut ix = x.floor();
            let mut bin = ((x - ix) * SUBPIXEL_BINS).round();
            if bin >= SUBPIXEL_BINS {
                bin = 0.0;
                ix += 1.0;
            }
            let key = GlyphKey {
                font: g.font,
                glyph: g.glyph,
                size: size_q,
                weight: g.weight,
                opsz: g.opsz.map_or(0, |o| (o * 10.0).round() as u16),
                bin: bin as u8,
            };
            let Some(a) = self.rasterize(key) else { continue };
            let gy = baseline_px + (g.y * s).round() - a.top as f32;
            let gx = ix + a.left as f32;
            scene.glyph_px(layer, [gx, gy, a.w as f32, a.h as f32], [a.x as f32, a.y as f32], color);
        }
    }

    /// Each monospace column rolls with its own vertical offset and opacity.
    pub fn draw_rolling(
        &mut self,
        scene: &mut Scene,
        layer: Layer,
        glyphs: &[RollGlyph],
        style: &TextStyle,
        color: Rgba,
        origin: Point,
    ) {
        let advance = self.measure("0", style);
        let mut buf = [0u8; 4];
        for g in glyphs {
            let ch: &str = g.ch.encode_utf8(&mut buf);
            let shaped = self.shape(ch, style);
            let o = Point::new(origin.x + g.column as f32 * advance, origin.y);
            self.draw_shaped(scene, layer, &shaped, style, color.fade(g.alpha), Point::new(o.x, o.y + g.dy));
        }
    }

    /// Ink bounds of a run placed at `origin` (for halos and hit areas).
    pub fn bounds(&mut self, text: &str, style: &TextStyle, origin: Point) -> Rect {
        let shaped = self.shape(text, style);
        Rect::new(origin.x, origin.y - shaped.cap_height, shaped.width, shaped.cap_height + shaped.descent.abs() * 0.6)
    }
}

impl Default for TextSystem {
    fn default() -> Self {
        TextSystem::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::typo;

    #[test]
    fn bundled_fonts_shape_without_system_fonts() {
        let mut t = TextSystem::new();
        let shaped = t.shape("Lighter", &typo::TITLE);
        assert!(!shaped.missing);
        assert_eq!(shaped.glyphs.len(), 7);
        assert!(shaped.width > 100.0 && shaped.width < 180.0, "width {}", shaped.width);
        assert!(shaped.cap_height > 28.0 && shaped.cap_height < 34.0, "cap {}", shaped.cap_height);
        assert!(!t.system_fonts_loading());
    }

    #[test]
    fn mono_digits_are_tabular() {
        let mut t = TextSystem::new();
        let a = t.measure("111", &typo::META);
        let b = t.measure("888", &typo::META);
        assert!((a - b).abs() < 1e-3);
        assert!((t.measure("0", &typo::META) - 8.4).abs() < 0.2);
    }

    #[test]
    fn missing_glyph_requests_system_fonts_lazily() {
        let mut t = TextSystem::new();
        let shaped = t.shape("\u{4F60}\u{597D}.png", &typo::BODY);
        assert!(shaped.missing);
        assert!(t.system_fonts_loading());
    }

    #[test]
    fn title_uses_display_optical_size() {
        let mut t = TextSystem::new();
        let g = t.shape("Lighter", &typo::TITLE);
        assert_eq!(g.glyphs[0].opsz, Some(32.0));
        let b = t.shape("hero.png", &typo::BODY);
        assert_eq!(b.glyphs[0].opsz, Some(15.0));
        let m = t.shape("18.4 MB", &typo::META);
        assert_eq!(m.glyphs[0].opsz, None);
    }

    #[test]
    fn ink_masks_and_mask_slots() {
        let mut t = TextSystem::new();
        let m = t.ink_mask("Lighter", &typo::TITLE, Point::new(10.0, 50.0), 1.0);
        assert!(m.width > 100 && m.height > 30, "{}x{}", m.width, m.height);
        assert!(m.y < 50 && m.y + m.height as i32 > 50, "descender of g crosses the baseline");
        assert!(m.data.iter().filter(|&&c| c > 128).count() > 500);
        assert!(!t.has_uploads(), "the ink mask never touches the atlas");
        let (pos, fresh) = t.mask_slot(7, 20, 6).unwrap();
        assert!(fresh);
        assert_eq!(t.mask_slot(7, 20, 6), Some((pos, false)));
        t.write_mask(pos, 20, 6, vec![255; 120]);
        assert!(t.has_uploads());
        t.reset_atlas();
        assert!(t.mask_slot(7, 20, 6).unwrap().1, "slots go with the atlas");
    }

    #[test]
    fn ink_span_is_the_ink_not_the_advance() {
        let mut t = TextSystem::new();
        let advance = t.measure("Lighter", &typo::TITLE);
        for scale in [1.0, 2.0] {
            let (l, r) = t.ink_span("Lighter", &typo::TITLE, scale);
            let m = t.ink_mask("Lighter", &typo::TITLE, Point::new(0.0, 0.0), scale);
            assert_eq!((l * scale) as i32, m.x);
            assert_eq!((r * scale) as i32, m.x + m.width as i32);
            assert!(l > 0.0 && r < advance && r - l > 100.0, "{l}..{r} of {advance}");
            // The outer side bearings differ, so the advance centre is not the ink centre.
            assert!((0.5 * (l + r) - 0.5 * advance).abs() > 2.0, "{l}..{r} of {advance}");
        }
        assert_eq!(t.ink_span("Lighter", &typo::TITLE, 1.0), t.ink_span("Lighter", &typo::TITLE, 1.0));
        assert!(!t.has_uploads(), "measuring ink never touches the atlas");
        assert_eq!(t.ink_span(" ", &typo::TITLE, 1.0), (0.0, t.measure(" ", &typo::TITLE)));
    }

    #[test]
    fn shelves_pack_and_refuse_oversize() {
        let mut s = Shelves::new(64);
        let a = s.alloc(10, 10).unwrap();
        let b = s.alloc(10, 10).unwrap();
        assert_eq!(a, (0, 0));
        assert_eq!(b, (11, 0));
        assert!(s.alloc(100, 5).is_none());
    }
}
