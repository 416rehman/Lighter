//! Per-file tiles for batches of 1 to 100 files, including previews, labels and override markers.

use std::sync::Arc;

use crate::measured::{format_change, format_size, format_transition};
use lighter_plugin_sdk::bytesize::savings_percent;

use crate::backend::{FileIndex, FileInfo, Preview, QUEUED_PAUSED, QUEUED_STOPPED, SurfaceKind};
use crate::cells::{Cell, CellMirror, CellState, DECAY_MAX, Outcome};
use crate::layout::labels::{self, FullLabelForm, FullLabelMetrics};
use crate::layout::{Point, Rect, Tier, truncate_middle, truncate_middle_chars};
use crate::motion::{Fade, RollingText, SpringParams, SpringRect, duration, ease_out_cubic, stagger_delay};
use crate::preview::{self, PreviewStore};
use crate::scene::{DevelopParams, ImageParams, Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{Rgba, color, geometry, group_tint};

use super::label::{self as slot, FormFade, Halo, LabelMetrics};

/// Entrance: a halftone of the surface resolving within 180 ms.
pub const ENTRANCE: f64 = 0.180;
/// Completion pulse strength (+18 %).
pub const PULSE: f32 = 0.18;
/// The adaptive veil follows the tile's aspect only once a resize has settled this long.
pub const VEIL_SETTLE: f64 = 0.150;
const QUEUED_MARK: &str = "\u{00B7}\u{00B7}\u{00B7}";

/// Paused and stopped jobs remain queued. The same packed values on a
/// settled cell have different meanings, so never inspect the value alone.
pub(super) fn held_status(cell: Cell) -> Option<&'static str> {
    match (cell.state(), cell.value()) {
        (CellState::Queued, crate::backend::QUEUED_READY) => Some("Ready"),
        (CellState::Queued, QUEUED_PAUSED) => Some("Paused"),
        (CellState::Queued, QUEUED_STOPPED) => Some("Stopped"),
        _ => None,
    }
}

/// Widest progress status: the running label is measured as this so the form never flips
/// while digits roll.
const PROGRESS_REFERENCE: &str = "100%";
/// Audio waveform half-height as a share of the tile height.
const WAVEFORM_HALF_HEIGHT: f32 = 0.36;
/// Clearance between a percent label's cap top and the surface drawing above it.
const PERCENT_CLEARANCE: f32 = 9.0;
/// Keep the error accent in the small status line. File names retain their normal ink.
const ERROR_INK: Rgba = Rgba::hex(0xDEA09E);

#[derive(Clone, Debug, PartialEq)]
struct CropCache {
    /// Tile aspect bits and the preview's size.
    key: (u32, u32, u32),
    crop: [f32; 4],
    /// `round(32·ln aspect)` the veil was measured for.
    veil_key: i32,
    veil: f32,
}

/// The name as drawn, memoised by string and room (logical px bits).
#[derive(Clone, Debug, Default, PartialEq)]
struct NameCache {
    source: String,
    room_bits: u32,
    size_bits: u32,
    min_chars: bool,
    wrap: bool,
    second: Option<(String, f32)>,
    name: String,
    width: f32,
}

#[derive(Debug)]
pub struct Tile {
    pub index: FileIndex,
    pub info: Option<FileInfo>,
    pub rect: SpringRect,
    /// Entrance start, stagger included.
    pub appear: f64,
    pub alpha: Fade,
    /// When the preview arrived (structure fades in over 180 ms).
    pub preview_at: Option<f64>,
    pub waveform: Option<Arc<[u8]>>,
    pub percent: RollingText,
    /// Count-up start for the savings label.
    pub done_at: Option<f64>,
    last_state: Option<CellState>,
    crop: Option<CropCache>,
    seed: f32,
    /// Full label form (N ≤ 2) and its cross-fade.
    form: FormFade<FullLabelForm>,
    /// The label's visibility: percent labels shown, clear of the chrome and of the slot.
    label: Fade,
    name: NameCache,
}

impl Tile {
    pub fn new(index: FileIndex, rect: Rect, appear: f64) -> Tile {
        Tile {
            index,
            info: None,
            rect: SpringRect::new(SpringParams::STRUCTURE, rect.to_array()),
            appear,
            alpha: Fade::new(1.0),
            preview_at: None,
            waveform: None,
            percent: RollingText::new(""),
            done_at: None,
            last_state: None,
            crop: None,
            seed: (index as f32 * 12.9898).sin().abs() * 437.585 % 97.0,
            form: FormFade::default(),
            label: slot::yield_fade(),
            name: NameCache::default(),
        }
    }

    pub fn current_rect(&self) -> Rect {
        Rect::from_array(self.rect.value())
    }

    pub fn is_animating(&self, now: f64) -> bool {
        let r = self.rect.value();
        let t = self.rect.target();
        r != t
            || now < self.appear + ENTRANCE
            || self.alpha.is_animating(now)
            || self.percent.is_animating(now)
            || self.preview_at.is_some_and(|p| now < p + duration::FADE_IN)
            || self.done_at.is_some_and(|d| now < d + duration::COUNT_UP)
            || self.form.is_animating(now)
            || self.label.is_animating(now)
    }

    /// Tracks state transitions for the count-up and the number roll.
    pub fn observe(&mut self, cell: Cell, now: f64, reduced: bool) {
        let state = cell.state();
        if self.last_state != Some(state) {
            if state == CellState::Done && self.last_state.is_some() {
                self.done_at = Some(now);
            }
            self.last_state = Some(state);
        }
        if let Outcome::Running { progress } = cell.outcome() {
            self.percent.set(&format!("{progress}%"), now, reduced);
        }
    }

    /// Height the tile's own label keeps clear at its bottom: the full label's line or block
    /// (N ≤ 2), the percent label's line (3-100 when shown), else nothing.
    fn label_height(&self, f: &TileFrame<'_>) -> f32 {
        let m = f.labels;
        match f.tier {
            Tier::Single | Tier::Dual => match self.form.current().map_or(1, FullLabelForm::lines) {
                0 => 0.0,
                1 => m.line,
                _ => m.block,
            },
            Tier::SingleRow | Tier::GridWrap if f.percent => {
                m.baseline + m.meta_cap + PERCENT_CLEARANCE + self.filename_lines(m) as f32 * m.second
            }
            _ => 0.0,
        }
    }

    fn halo(&self, store: &PreviewStore, cell: Cell) -> Halo {
        if store.contains(self.index)
            || (self.info.as_ref().is_some_and(|i| i.kind.is_visual())
                && matches!(cell.outcome(), Outcome::Running { .. }))
        {
            Halo::Text
        } else {
            Halo::None
        }
    }
}

/// A source or result shown at its own aspect ratio.
#[derive(Clone, Copy)]
pub struct SelectedPreview<'a> {
    pub file: FileIndex,
    pub image: &'a Preview,
    pub aspect: f32,
    pub crop_aspect: Option<f32>,
}

/// Inputs for drawing the tile set.
pub struct TileFrame<'a> {
    pub scene: &'a mut Scene,
    pub text: &'a mut TextSystem,
    pub previews: &'a mut PreviewStore,
    pub mirror: &'a CellMirror,
    pub now: f64,
    pub reduced: bool,
    pub tier: Tier,
    pub area: Rect,
    pub hovered: Option<usize>,
    pub focused: Option<usize>,
    pub labels: &'a LabelMetrics,
    /// Percent labels (tiers 3-100) are shown: one decision per layout.
    pub percent: bool,
    /// The bottom-left slot's box while a message or file label claims it.
    pub slot_claim: Option<Rect>,
    pub touch: bool,
    /// No resize within [`VEIL_SETTLE`]: the adaptive veil may follow the tile aspect.
    pub settled: bool,
    /// Labels take their forms without a cross-fade (first layout, reduced motion, snapping).
    pub snap_labels: bool,
    /// Opacity of the whole session: 0.35 while files are dragged over it, else 1.
    pub dim: f32,
    /// What the open compartment selects.
    pub selection: Option<TileSelection<'a>>,
    /// The selected file uses the same color slots as the split comparison.
    pub selected_preview: Option<SelectedPreview<'a>>,
}

/// What the open compartment highlights among the tiles.
#[derive(Clone, Copy, Debug)]
pub struct TileSelection<'a> {
    /// 0 → 1 as the highlight appears (180 ms), and back as it goes.
    pub amount: f32,
    /// Opacity of every tile not lit: 1, tweening to 0.35 while a scope is selected.
    pub rest: f32,
    /// Files that stay lit, ascending: the selected file, or a type's files.
    pub files: &'a [FileIndex],
    /// A type match (rim in `active_frontier`) rather than the FILE scope (`primary_ink`).
    pub matched: bool,
}

impl TileSelection<'_> {
    fn lit(&self, file: FileIndex) -> bool {
        self.files.binary_search(&file).is_ok()
    }
}

/// Surface colour of a group: canvas_base hue-shifted by the group tint, luminance kept.
pub fn tinted_surface(group: u8) -> Rgba {
    let t = group_tint(group);
    let mean = (t[0] + t[1] + t[2]) / 3.0;
    let c = color::CANVAS_BASE;
    Rgba::rgb(c.r * t[0] / mean, c.g * t[1] / mean, c.b * t[2] / mean)
}

fn hash01(seed: u32, i: u32) -> f32 {
    let mut x = seed.wrapping_mul(0x9E37_79B9) ^ i.wrapping_mul(0x85EB_CA6B);
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    (x & 0xFFFF) as f32 / 65535.0
}

fn name_hash(name: &str) -> u32 {
    name.bytes().fold(2_166_136_261u32, |h, b| (h ^ u32::from(b)).wrapping_mul(16_777_619))
}

/// Document preview drawn with thin strokes.
fn draw_document(scene: &mut Scene, r: Rect, page_aspect: f32, name: &str, alpha: f32) {
    let px = scene.hairline_px();
    let frame = color::HAIRLINE_2.fade(alpha);
    let construction = color::HAIRLINE_2.fade(alpha * 0.45);
    // Proportions measured on render 04 (right tile): page inset 10.5% / 20.8%, content box
    // = tile scaled 0.42 about its centre so the tile diagonals pass through its corners,
    // margin lines 14-16 px outside the frames, every frame edge extended across the tile.
    let avail = Rect::new(r.x + r.w * 0.105, r.y + r.h * 0.208, r.w * 0.79, r.h * 0.584);
    if avail.w < 12.0 || avail.h < 12.0 {
        return;
    }
    let aspect = page_aspect.clamp(0.2, 5.0);
    let (pw, ph) = if avail.w / avail.h > aspect { (avail.h * aspect, avail.h) } else { (avail.w, avail.w / aspect) };
    let c = r.center();
    let page = Rect::new(c.x - pw * 0.5, c.y - ph * 0.5, pw, ph).snapped(scene.scale);
    let k = 0.42f32.min(page.w * 0.84 / r.w).min(page.h * 0.84 / r.h);
    let content = Rect::new(c.x - r.w * k * 0.5, c.y - r.h * k * 0.5, r.w * k, r.h * k).snapped(scene.scale);
    let margin = (r.w.min(r.h) * 0.045).clamp(4.0, 16.0);

    for x in [page.x, page.right(), content.x, content.right(), content.x - margin, content.right() + margin] {
        scene.vline(Layer::Content, x, r.y, r.bottom(), construction, px);
    }
    for y in [page.y, page.bottom(), content.y, content.bottom(), page.y - margin, page.bottom() + margin] {
        scene.hline(Layer::Content, r.x, r.right(), y, construction, px);
    }
    scene.line(Layer::Content, Point::new(r.x, r.y), Point::new(r.right(), r.bottom()), px, construction);
    scene.line(Layer::Content, Point::new(r.right(), r.y), Point::new(r.x, r.bottom()), px, construction);
    scene.stroke_rect(Layer::Content, page, frame, px, 0.0);
    scene.stroke_rect(Layer::Content, content, frame.fade(0.9), px, 0.0);

    // Text rules from the file's hash, left-aligned in the content box.
    let h = name_hash(name);
    let rules = 3 + (h % 5);
    let inner = content.inset((content.w.min(content.h) * 0.12).max(2.0));
    if inner.h < 8.0 {
        return;
    }
    for i in 0..rules {
        let y = inner.y + inner.h * (i as f32 + 0.5) / rules as f32;
        let len = 0.45 + 0.5 * hash01(h, i);
        scene.hline(Layer::Content, inner.x, inner.x + inner.w * len, y, construction, px);
    }
}

/// Audio: centred mirrored waveform, `hairline_3` strokes with `muted_ink` peaks. `label` is
/// the height the tile's own label keeps at its bottom: a waveform that would run into it is
/// centred in the space above it instead, at the same proportion, so strokes never cross the
/// label's text on short tiles.
fn draw_waveform(scene: &mut Scene, r: Rect, peaks: &[u8], alpha: f32, label: f32) {
    if peaks.is_empty() {
        return;
    }
    let px = scene.hairline_px();
    // One stroke every max(2, (w − 40)/256) px across w − 40.
    let span = r.w - 2.0 * geometry::CONTENT_INSET;
    let step = (2.0f32).max(span / peaks.len() as f32);
    let columns = (span / step).floor().max(1.0) as usize;
    let x0 = r.x + (r.w - columns as f32 * step) * 0.5;
    let (mut mid, mut max_h) = (r.center().y, r.h * WAVEFORM_HALF_HEIGHT);
    let clear = r.bottom() - label;
    if mid + max_h > clear {
        let room = (clear - r.y).max(0.0);
        mid = r.y + room * 0.5;
        max_h = max_h.min(room * WAVEFORM_HALF_HEIGHT);
    }
    let mid = (mid * scene.scale).round() / scene.scale;
    for c in 0..columns {
        let a = c * peaks.len() / columns;
        let b = ((c + 1) * peaks.len() / columns).max(a + 1);
        let peak = peaks[a..b.min(peaks.len())].iter().copied().max().unwrap_or(0);
        let h = (peak as f32 / 255.0 * max_h).max(0.5);
        let x = x0 + c as f32 * step;
        scene.vline(Layer::Content, x, mid - h, mid + h, color::HAIRLINE_3.fade(alpha), px);
        let tip = px / scene.scale * 2.0;
        scene.vline(Layer::Content, x, mid - h, mid - h + tip, color::MUTED_INK.fade(alpha), px);
        scene.vline(Layer::Content, x, mid + h - tip, mid + h, color::MUTED_INK.fade(alpha), px);
    }
}

/// Misc: sparse 22 px dot grid with a 1 px frame inset 14 px.
fn draw_generic(scene: &mut Scene, r: Rect, alpha: f32) {
    let inner = r.inset(14.0).snapped(scene.scale);
    if inner.w > 4.0 && inner.h > 4.0 {
        scene.stroke_rect(Layer::Content, inner, color::HAIRLINE_2.fade(alpha), scene.hairline_px(), 0.0);
    }
    scene.dot_grid(Layer::Surface, r, 22.0, 0.75, color::HAIRLINE_2.fade(alpha));
}

/// Show the whole source frame, including the edges the user is about to keep.
/// On very small tiles the filename has already yielded to the hover label.
fn preview_bounds(r: Rect, label: f32, aspect: f32) -> Rect {
    let room = if r.h >= label + 20.0 { r.h - label } else { r.h };
    let w = (room * aspect).min(r.w);
    let h = w / aspect;
    Rect::new(r.x + (r.w - w) * 0.5, r.y + (room - h) * 0.5, w, h)
}

/// The encoder trims an equal amount from opposite edges. Keep them visible
/// behind a veil so switching between Fit and Crop never moves the source.
fn shade_crop(scene: &mut Scene, frame: Rect, aspect: f32, alpha: f32) {
    let keep = preview_bounds(frame, 0., aspect).snapped(scene.scale);
    let shade = color::CONTROL_COMPARTMENT.fade(0.72 * alpha);
    if keep.w < frame.w {
        scene.rect(Layer::Content, Rect::new(frame.x, frame.y, keep.x - frame.x, frame.h), shade, 0.);
        scene.rect(Layer::Content, Rect::new(keep.right(), frame.y, frame.right() - keep.right(), frame.h), shade, 0.);
    } else if keep.h < frame.h {
        scene.rect(Layer::Content, Rect::new(frame.x, frame.y, frame.w, keep.y - frame.y), shade, 0.);
        scene.rect(
            Layer::Content,
            Rect::new(frame.x, keep.bottom(), frame.w, frame.bottom() - keep.bottom()),
            shade,
            0.,
        );
    } else {
        return;
    }
    scene.stroke_rect(Layer::Content, keep, color::PRIMARY_INK.fade(0.8 * alpha), scene.hairline_px(), 0.);
}

impl Tile {
    /// Cover crop for the tile's aspect, and the adaptive veil keyed by `round(32·ln aspect)`
    /// (re-measured only once a resize has settled).
    fn crop_for(&mut self, previews: &PreviewStore, r: Rect, settled: bool) -> Option<(f32, [f32; 4])> {
        let img = previews.get(self.index)?;
        let aspect = preview::aspect(r);
        let key = (aspect.to_bits(), img.width, img.height);
        let veil_key = (32.0 * aspect.max(1e-6).ln()).round() as i32;
        let cache = match self.crop.take() {
            Some(mut c) if c.key == key => {
                if c.veil_key != veil_key && settled {
                    c.veil = img.adaptive_veil(c.crop);
                    c.veil_key = veil_key;
                }
                c
            }
            previous => {
                let crop = img.cover_crop(aspect);
                let keep = previous.filter(|c| !settled && c.key.1 == img.width && c.key.2 == img.height);
                match keep {
                    Some(c) => CropCache { key, crop, veil_key: c.veil_key, veil: c.veil },
                    None => CropCache { key, crop, veil_key, veil: img.adaptive_veil(crop) },
                }
            }
        };
        let out = (cache.veil, cache.crop);
        self.crop = Some(cache);
        Some(out)
    }

    /// True while the veil waits for the resize to settle.
    pub fn veil_pending(&self, r: Rect) -> bool {
        let veil_key = (32.0 * preview::aspect(r).max(1e-6).ln()).round() as i32;
        self.crop.as_ref().is_some_and(|c| c.veil_key != veil_key)
    }

    /// Surface + seams-free content of one tile.
    fn draw_surface(&mut self, f: &mut TileFrame<'_>, r: Rect, cell: Cell, alpha: f32, pitch: f32) {
        let kind = self.info.as_ref().map_or(SurfaceKind::Other, |i| i.kind);
        let state = cell.state();
        let now = f.now;
        let group = self.info.as_ref().map_or(cell.group(), |i| i.group);
        let base = if state == CellState::Queued { color::CONTROL_COMPARTMENT } else { tinted_surface(group) };
        f.scene.rect(Layer::Surface, r, base.fade(alpha), 0.0);
        if let Some(preview) = f.selected_preview
            && preview.file == self.index
        {
            let margin = (r.w.min(r.h) * 0.035).min(14.);
            let inner = r.inset(margin);
            let bounds = preview_bounds(inner, self.label_height(f), preview.aspect).snapped(f.scene.scale);
            f.scene.color_image_on(Layer::Surface, 1, preview.image, bounds, false, alpha);
            if let Some(crop) = preview.crop_aspect {
                shade_crop(f.scene, bounds, crop, alpha);
            }
            return;
        }
        let pulse = PULSE * f32::from(cell.decay()) / f32::from(DECAY_MAX);
        let visual = kind.is_visual() || (kind == SurfaceKind::Document && f.previews.contains(self.index));
        let image = if visual {
            match (self.crop_for(f.previews, r, f.settled), f.previews.resident(self.index)) {
                (Some((veil, crop)), Some(atlas)) => {
                    // Level-0 texels per device pixel picks the copy (≤ 2 texels/px).
                    let texels = (crop[2] - crop[0]) / (r.w * f.scene.scale).max(1.0);
                    Some(ImageParams { uv_px: atlas.uv(crop, texels), veil, curve: preview::S_CURVE, pulse })
                }
                _ => None,
            }
        } else {
            None
        };
        match (visual, state) {
            (_, CellState::Queued) if held_status(cell).is_none() => {}
            (true, CellState::Active) => {
                let progress = match cell.outcome() {
                    Outcome::Running { progress } => f32::from(progress) / 100.0,
                    _ => 0.0,
                };
                let structure = self.preview_at.map_or(0.0, |t| ((now - t) / duration::FADE_IN).clamp(0.0, 1.0) as f32);
                let params = DevelopParams {
                    image,
                    front: progress.clamp(0.001, 0.999),
                    structure: if image.is_some() { structure } else { 0.0 },
                    pitch,
                    seed: self.seed,
                    still: f.reduced,
                };
                f.scene.develop(Layer::Surface, r, params, color::PRIMARY_INK.with_alpha(alpha));
            }
            (true, _) => {
                if let Some(image) = image {
                    f.scene.image(Layer::Surface, r, image, alpha);
                }
            }
            (false, s) => {
                if s == CellState::Active
                    && let Outcome::Running { progress } = cell.outcome()
                {
                    let h = r.h * f32::from(progress) / 100.0;
                    let fill = Rect::new(r.x, r.bottom() - h, r.w, h).snapped(f.scene.scale);
                    f.scene.rect(Layer::Surface, fill, color::MATTE_FILL.fade(alpha), 0.0);
                }
                match kind {
                    SurfaceKind::Document => {
                        let aspect = self.info.as_ref().and_then(|i| i.page_aspect).unwrap_or(1.0 / 1.414);
                        let name = self.info.as_ref().map_or("", |i| i.name.as_str());
                        draw_document(f.scene, r, aspect, name, alpha);
                    }
                    SurfaceKind::Audio => {
                        if let Some(w) = self.waveform.clone() {
                            let label = self.label_height(f);
                            draw_waveform(f.scene, r, &w, alpha, label);
                        }
                    }
                    _ => draw_generic(f.scene, r, alpha),
                }
            }
        }
        if state == CellState::Active && !f.reduced {
            f.scene.activity(Layer::Content, r, self.index, alpha);
        }
        if cell.outcome() == Outcome::Error {
            draw_error(f.scene, r, alpha);
        }
        if cell.has_pip() {
            let s = geometry::OVERRIDE_PIP;
            let (dx, dy) = geometry::OVERRIDE_PIP_CENTER;
            let pip = Rect::new(r.right() - dx - s * 0.5, r.y + dy - s * 0.5, s, s);
            f.scene.rect(Layer::Content, pip.snapped(f.scene.scale), color::ACTIVE_FRONTIER.fade(alpha), 0.0);
        }
    }

    /// Status text and ink: `···`, `42%`, `−88%`, `0%` or `Error`.
    fn status(&self, cell: Cell, now: f64) -> (String, Rgba) {
        match cell.outcome() {
            Outcome::Pending => (held_status(cell).unwrap_or(QUEUED_MARK).to_owned(), color::MUTED_TEXT),
            Outcome::Running { .. } => (self.percent.text().to_owned(), color::PRIMARY_INK),
            Outcome::Saved { percent } => {
                let counting = self.done_at.is_some_and(|d| now < d + duration::COUNT_UP);
                if let Some((before, after)) = self.info.as_ref().and_then(|i| Some((i.bytes_in, i.bytes_out?))) {
                    if after >= before {
                        return (format_change(before, after), color::PRIMARY_INK);
                    }
                    if !counting {
                        return (format_change(before, after), color::SAVINGS_ACCENT);
                    }
                    return (self.counted_savings(savings_percent(before, after), now), color::SAVINGS_ACCENT);
                }
                (self.counted_savings(percent, now), color::SAVINGS_ACCENT)
            }
            Outcome::Optimal => ("0%".to_owned(), color::MUTED_TEXT),
            Outcome::Error => ("Error".to_owned(), ERROR_INK),
        }
    }

    /// The hovered file for the bottom-left slot: `name` over `before → after  status`.
    pub fn hover_lines(&self, cell: Cell, now: f64) -> Option<slot::Lines> {
        let info = self.info.as_ref()?;
        let (sizes, _) = Tile::sizes(info, cell);
        let status = match cell.outcome() {
            Outcome::Pending => held_status(cell).unwrap_or_default().to_owned(),
            _ => self.status(cell, now).0,
        };
        Some(slot::Lines::new(info.name.clone(), sizes, status))
    }

    /// Preserve the compact status-only layout if even a shortened name would
    /// crowd the preview. Tall portrait tiles can accommodate two lines.
    fn filename_lines(&self, m: &LabelMetrics) -> usize {
        let r = self.current_rect();
        if self.info.as_ref().is_none_or(|info| info.name.is_empty())
            || r.w < 24.0 + 7.0 * m.body.size
            || r.h < m.block + m.second
        {
            0
        } else if r.h >= (m.block + m.second) * 1.5 {
            2
        } else {
            1
        }
    }

    pub(super) fn shows_filename(&self, m: &LabelMetrics) -> bool {
        self.filename_lines(m) > 0
    }

    /// The tile name and status of tiers 3-100 (bottom-centre). Returns their ink box.
    fn draw_percent(&mut self, f: &mut TileFrame<'_>, r: Rect, cell: Cell, alpha: f32, halo: Halo) -> Option<Rect> {
        let m = f.labels;
        let baseline = r.bottom() - m.baseline;
        let (status, ink) = self.status(cell, f.now);
        let w = f.text.measure(&status, &m.meta);
        let o = Point::new(r.center().x - w * 0.5, baseline);
        let mut ink_box = m.ink(o.x, baseline, w, &m.meta);
        let show_name = f.percent && self.shows_filename(m);
        let mut name_y = baseline - m.second;
        if show_name {
            self.update_name(f.text, m, r.w - 24.0, false, self.filename_lines(m) == 2);
            let mut width = self.name.width;
            if let Some((_, second)) = &self.name.second {
                name_y -= m.second;
                width = width.max(*second);
            }
            ink_box = ink_box.union(m.ink(r.center().x - width * 0.5, name_y, width, &m.body));
        }
        let visible = f.percent && !labels::meets_chrome(ink_box, f.area.w, f.touch);
        let avoid = if visible { f.slot_claim } else { Some(ink_box) };
        let shown = slot::yield_to(&mut self.label, Some(ink_box), avoid, m, f.now, f.reduced);
        if f.snap_labels {
            self.label.snap(self.label.target());
        }
        let a = alpha * if f.snap_labels { self.label.target() } else { shown };
        if a <= 0.0 {
            return visible.then_some(ink_box);
        }
        halo.draw(f.scene, ink_box, a);
        if show_name {
            let mut draw = |name: &str, width: f32, y: f32| {
                let at = Point::new(r.center().x - width * 0.5, y);
                f.text.draw(f.scene, Layer::Overlay, name, &m.body, color::PRIMARY_INK.fade(a), at);
            };
            draw(&self.name.name, self.name.width, name_y);
            if let Some((second, width)) = &self.name.second {
                draw(second, *width, name_y + m.second);
            }
        }
        let ink = halo.ink(ink);
        if let Outcome::Running { .. } = cell.outcome() {
            let glyphs = self.percent.glyphs(f.now, f.reduced);
            f.text.draw_rolling(f.scene, Layer::Overlay, &glyphs, &m.meta, ink.fade(a), o);
        } else {
            f.text.draw(f.scene, Layer::Overlay, &status, &m.meta, ink.fade(a), o);
        }
        Some(ink_box)
    }

    fn counted_savings(&self, percent: u8, now: f64) -> String {
        let t = self.done_at.map_or(1.0, |d| ease_out_cubic(((now - d) / duration::COUNT_UP).clamp(0.0, 1.0) as f32));
        let shown = (f32::from(percent) * t).round() as u8;
        if shown == 0 { "0%".to_owned() } else { format!("\u{2212}{shown}%") }
    }

    /// `before → after` once finished, else the input size; and the `after` size alone.
    fn sizes(info: &FileInfo, cell: Cell) -> (String, String) {
        match (cell.outcome(), info.bytes_out) {
            (Outcome::Saved { .. } | Outcome::Optimal, Some(out)) => {
                (format_transition(info.bytes_in, out), format_size(out))
            }
            _ => (format_size(info.bytes_in), format_size(info.bytes_in)),
        }
    }

    /// The name cut to `room` (memoised by string, room and size).
    fn fitted_name(&mut self, text: &mut TextSystem, m: &LabelMetrics, room: f32, min_chars: bool) -> (String, f32) {
        self.update_name(text, m, room, min_chars, false);
        (self.name.name.clone(), self.name.width)
    }

    fn update_name(&mut self, text: &mut TextSystem, m: &LabelMetrics, room: f32, min_chars: bool, wrap: bool) {
        let Some(info) = self.info.as_ref() else { return };
        let c = &self.name;
        let key = (room.to_bits(), m.body.size.to_bits(), min_chars, wrap);
        if (c.room_bits, c.size_bits, c.min_chars, c.wrap) == key && c.source == info.name {
            return;
        }
        let mut name = truncate_middle(&info.name, room, |s| text.measure(s, &m.body));
        let mut second = None;
        if wrap && name != info.name {
            // Fit the suffix by measured width, not UTF-8 length. Keep the
            // identifying timestamp and extension intact before shortening the head.
            let boundaries: Vec<_> = info.name.char_indices().skip(1).map(|(i, _)| i).collect();
            let first = boundaries.partition_point(|&i| text.measure(&info.name[i..], &m.body) > room);
            if let Some(&split) = boundaries.get(first) {
                // Prefer whole words when both lines fit, especially the space
                // between a recording's date and time. Otherwise keep the suffix.
                let words = info
                    .name
                    .match_indices(char::is_whitespace)
                    .find(|(i, space)| i + space.len() >= split)
                    .map(|(i, _)| (info.name[..i].trim_end(), info.name[i..].trim_start()))
                    .filter(|(head, tail)| !head.is_empty() && !tail.is_empty() && text.measure(head, &m.body) <= room);
                let (head, tail) = words.unwrap_or_else(|| info.name.split_at(split));
                name = truncate_middle(head, room, |s| text.measure(s, &m.body));
                second = Some((tail.to_owned(), text.measure(tail, &m.body)));
            }
        }
        if min_chars && name.chars().count() < 11 {
            name = truncate_middle_chars(&info.name, 10);
        }
        let width = text.measure(&name, &m.body);
        self.name = NameCache {
            source: info.name.clone(),
            room_bits: key.0,
            size_bits: key.1,
            min_chars,
            wrap,
            name,
            width,
            second,
        };
    }

    /// Measured inputs of the full label.
    fn full_metrics(&self, text: &mut TextSystem, m: &LabelMetrics, r: Rect, cell: Cell, now: f64) -> FullLabelMetrics {
        let info = self.info.as_ref();
        let name = info.map_or(0.0, |i| text.measure(&i.name, &m.body));
        let name10 = info.map_or(0.0, |i| text.measure(&truncate_middle_chars(&i.name, 10), &m.body));
        let (sizes, after) = info.map_or((String::new(), String::new()), |i| Tile::sizes(i, cell));
        let status = match cell.outcome() {
            Outcome::Running { .. } => PROGRESS_REFERENCE.to_owned(),
            _ => self.status(cell, now).0,
        };
        FullLabelMetrics {
            w: f64::from(r.w),
            h: f64::from(r.h),
            name: f64::from(name),
            name10: f64::from(name10),
            sizes: f64::from(text.measure(&sizes, &m.meta)),
            after: f64::from(text.measure(&after, &m.meta)),
            pct: f64::from(text.measure(&status, &m.meta)),
            gap: f64::from(m.gap),
            line: f64::from(m.line),
            block: f64::from(m.block),
        }
    }

    /// Ink box of the full label in `form` (bottom-left of the tile).
    fn full_ink(m: &LabelMetrics, r: Rect, fm: &FullLabelMetrics, form: FullLabelForm) -> Option<Rect> {
        let x = r.x + labels::INSET as f32;
        let b2 = r.bottom() - m.baseline;
        let (w1, w2) = match form {
            FullLabelForm::OneLine => (fm.name + fm.gap + fm.sizes + fm.gap + fm.pct, 0.0),
            FullLabelForm::TwoLines => (fm.name, fm.sizes + fm.gap + fm.pct),
            FullLabelForm::After => (fm.name, fm.after + fm.gap + fm.pct),
            FullLabelForm::Truncated => {
                (fm.name10.min(f64::from(r.w) - 2.0 * labels::INSET), fm.after + fm.gap + fm.pct)
            }
            FullLabelForm::Status => (fm.pct, 0.0),
            FullLabelForm::Hidden => return None,
        };
        let top = if form.lines() == 2 { b2 - m.second - m.body_cap } else { b2 - m.body_cap };
        Some(Rect::new(x, top, w1.max(w2) as f32, b2 + 0.3 * m.meta.size - top))
    }

    /// The roomiest full-label form that fits and keeps clear of the chrome.
    fn full_form(&self, m: &LabelMetrics, r: Rect, fm: &FullLabelMetrics, slab_w: f32, touch: bool) -> FullLabelForm {
        labels::full_label_form_clear(fm, self.form.current(), |form| {
            Tile::full_ink(m, r, fm, form).is_some_and(|ink| labels::meets_chrome(ink, slab_w, touch))
        })
    }

    /// The full label for SINGLE / DUAL (bottom-left). Returns its ink box.
    fn draw_full_label(&mut self, f: &mut TileFrame<'_>, r: Rect, cell: Cell, alpha: f32, halo: Halo) -> Option<Rect> {
        self.info.as_ref()?;
        let m = f.labels;
        let fm = self.full_metrics(f.text, m, r, cell, f.now);
        let form = self.full_form(m, r, &fm, f.area.w, f.touch);
        let fresh = self.form.current().is_none();
        self.form.set(form, f.now, f.reduced, fresh || f.snap_labels);
        let ink = Tile::full_ink(m, r, &fm, form);
        let shown = slot::yield_to(&mut self.label, ink, f.slot_claim, m, f.now, f.reduced);
        let a = alpha * shown;
        let (cur, prev) = self.form.alphas(f.now);
        if let Some(p) = self.form.previous(f.now) {
            let prev_ink = Tile::full_ink(m, r, &fm, p);
            self.draw_full_form(f, r, cell, p, prev_ink, a * prev, halo);
        }
        self.draw_full_form(f, r, cell, form, ink, a * cur, halo);
        ink
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_full_form(
        &mut self,
        f: &mut TileFrame<'_>,
        r: Rect,
        cell: Cell,
        form: FullLabelForm,
        ink: Option<Rect>,
        alpha: f32,
        halo: Halo,
    ) {
        let (Some(ink_box), Some(info)) = (ink, self.info.as_ref()) else { return };
        if alpha <= 0.0 {
            return;
        }
        let m = f.labels;
        let (sizes, after) = Tile::sizes(info, cell);
        let (status, status_ink) = self.status(cell, f.now);
        let room = r.w - 2.0 * labels::INSET as f32;
        halo.draw(f.scene, ink_box, alpha);
        let status_ink = halo.ink(status_ink);
        let x0 = r.x + labels::INSET as f32;
        let b2 = r.bottom() - m.baseline;
        let b1 = b2 - m.second;
        f.scene.push_clip(r);
        let running = matches!(cell.outcome(), Outcome::Running { .. });
        let draw_status = |s: &mut Self, f: &mut TileFrame<'_>, x: f32, y: f32| {
            if running {
                let glyphs = s.percent.glyphs(f.now, f.reduced);
                f.text.draw_rolling(
                    f.scene,
                    Layer::Overlay,
                    &glyphs,
                    &m.meta,
                    status_ink.fade(alpha),
                    Point::new(x, y),
                );
            } else {
                f.text.draw(f.scene, Layer::Overlay, &status, &m.meta, status_ink.fade(alpha), Point::new(x, y));
            }
        };
        let primary = color::PRIMARY_INK.fade(alpha);
        let muted = halo.ink(color::MUTED_TEXT).fade(alpha);
        match form {
            FullLabelForm::OneLine => {
                let (name, name_w) = self.fitted_name(f.text, m, room, false);
                f.text.draw(f.scene, Layer::Overlay, &name, &m.body, primary, Point::new(x0, b2));
                let x = x0 + name_w + m.gap;
                f.text.draw(f.scene, Layer::Overlay, &sizes, &m.meta, muted, Point::new(x, b2));
                let x = x + f.text.measure(&sizes, &m.meta) + m.gap;
                draw_status(self, f, x, b2);
            }
            FullLabelForm::TwoLines | FullLabelForm::After | FullLabelForm::Truncated => {
                let (name, _) = self.fitted_name(f.text, m, room, form == FullLabelForm::Truncated);
                f.text.draw(f.scene, Layer::Overlay, &name, &m.body, primary, Point::new(x0, b1));
                let second = if form == FullLabelForm::TwoLines { &sizes } else { &after };
                f.text.draw(f.scene, Layer::Overlay, second, &m.meta, muted, Point::new(x0, b2));
                let x = x0 + f.text.measure(second, &m.meta) + m.gap;
                draw_status(self, f, x, b2);
            }
            FullLabelForm::Status => draw_status(self, f, x0, b2),
            FullLabelForm::Hidden => {}
        }
        f.scene.pop_clip();
    }
}

/// Keep the graphite surface and any preview intact under a faint warm wash.
fn draw_error(scene: &mut Scene, r: Rect, alpha: f32) {
    scene.rect(Layer::Content, r, ERROR_INK.fade(0.04 * alpha), 0.0);
}

/// A neutral wash lightens graphite and darkens white. Keep both the preview
/// and any selection hairline visible. Tiny cells have room for an outer edge.
pub(super) fn hover_shade(scene: &mut Scene, cell: Rect, alpha: f32) {
    let scale = scene.scale;
    let side = (cell.w.min(cell.h) * scale).round();
    if side < 1. || alpha <= 0. {
        return;
    }
    let tone = Rgba::hex(0x919AA6);
    let px = scene.hairline_px();
    let small = side < 12. * px;
    let inset = if side < 5. * px {
        -px
    } else if small {
        0.
    } else {
        2. * px
    };
    let frame = cell.inset(inset / scale).snapped(scale);
    let wash = if small { 0.22 } else { 0.12 };
    scene.rect(Layer::Overlay, cell, tone.fade(alpha * wash), 0.);
    scene.stroke_rect(Layer::Overlay, frame, tone.fade(alpha * 0.25), px, 0.);
}

/// Keyboard focus keeps the high-contrast frame and leaves the selection visible.
fn focus_outline(scene: &mut Scene, cell: Rect, alpha: f32) {
    let scale = scene.scale;
    let side = (cell.w.min(cell.h) * scale).round();
    if side < 1.0 || alpha <= 0.0 {
        return;
    }
    let key = scene.hairline_px();
    let ink = if side >= 12.0 * key { (2.0 * scale).round().max(2.0) } else { key };
    let total = ink + 2.0 * key;
    let inset = if side >= 28.0 * key {
        3.0 * key
    } else {
        // Keep two pixels of the source if available, even at fractional DPI.
        ((side - 2.0).max(0.0) * 0.5).floor().min(total) - total
    };
    let outer = cell.inset(inset / scale).snapped(scale);
    let inner = outer.inset(key / scale).snapped(scale);
    scene.stroke_rect(Layer::Overlay, outer, color::BLACK.fade(alpha), total, 0.0);
    scene.stroke_rect(Layer::Overlay, inner, color::ACTIVE_FRONTIER.fade(alpha), ink, 0.0);
}

/// Draws every tile, seams and labels. Returns the focused tile's label rect (focus underline).
pub fn build_tiles(tiles: &mut [Tile], f: &mut TileFrame<'_>) -> Option<Rect> {
    let mut focus_rect = None;
    let scale = f.scene.scale;
    let sel = f.selection;
    let dimmed = sel.map_or(1.0, |s| s.rest);
    for (i, tile) in tiles.iter_mut().enumerate() {
        let lit = sel.is_some_and(|s| s.lit(tile.index));
        let alpha = tile.alpha.value(f.now) * f.dim * if lit { 1.0 } else { dimmed };
        if alpha <= 0.0 {
            continue;
        }
        let r = tile.current_rect().snapped(scale);
        if r.w < 0.5 || r.h < 0.5 {
            continue;
        }
        let cell = f.mirror.get(tile.index).unwrap_or_default();
        let entrance = if f.reduced { 1.0 } else { ((f.now - tile.appear) / ENTRANCE).clamp(0.0, 1.0) as f32 };
        if entrance <= 0.0 {
            continue;
        }
        let pitch = labels::halftone_pitch(f64::from(r.w), f64::from(r.h)) as f32;
        f.scene.push_clip(r);
        if entrance < 1.0 {
            f.scene.set_develop_mask(entrance, pitch, Point::new(r.x, r.y));
        }
        tile.draw_surface(f, r, cell, alpha, pitch);
        f.scene.clear_develop_mask();
        f.scene.pop_clip();
        if let Some(s) = sel.filter(|_| lit) {
            let rim = if s.matched { color::ACTIVE_FRONTIER } else { color::PRIMARY_INK };
            let px = f.scene.hairline_px();
            f.scene.stroke_rect(Layer::Content, r.inset(px / scale), rim.fade(alpha * s.amount), px, 0.0);
        }
        if Some(i) == f.focused {
            focus_outline(f.scene, r, tile.alpha.value(f.now) * f.dim);
        } else if Some(i) == f.hovered {
            hover_shade(f.scene, r, tile.alpha.value(f.now) * f.dim);
        }
        let halo = tile.halo(f.previews, cell);
        let label_alpha = alpha * entrance;
        let label = match f.tier {
            Tier::Single | Tier::Dual => tile.draw_full_label(f, r, cell, label_alpha, halo),
            _ => tile.draw_percent(f, r, cell, label_alpha, halo),
        };
        if Some(i) == f.focused {
            let fallback = Rect::new(r.x + 20.0, r.bottom() - f.labels.baseline - 8.0, (r.w - 40.0).max(8.0), 14.0);
            focus_rect = Some(label.unwrap_or(fallback));
        }
    }
    // Seams on shared edges, drawn once per edge.
    let px = f.scene.hairline_px();
    let seam = color::HAIRLINE_1;
    for tile in tiles.iter() {
        let alpha = tile.alpha.value(f.now) * f.dim * if sel.is_some_and(|s| s.lit(tile.index)) { 1.0 } else { dimmed };
        if alpha <= 0.0 {
            continue;
        }
        let r = tile.current_rect().snapped(scale);
        if r.right() < f.area.right() - 0.5 {
            f.scene.vline(Layer::Content, r.right(), r.y, r.bottom(), seam.fade(alpha), px);
        }
        if r.bottom() < f.area.bottom() - 0.5 {
            f.scene.hline(Layer::Content, r.x, r.right(), r.bottom(), seam.fade(alpha), px);
        }
    }
    focus_rect
}

/// Entrance start times for `count` tiles arriving together (8 ms stagger, capped at 200 ms).
pub fn entrance_times(count: usize, start: f64, reduced: bool) -> impl Iterator<Item = f64> {
    (0..count).map(move |k| start + stagger_delay(k, reduced))
}

/// One-line accessible name: "hero_a.png, 18.4 MB → 2.1 MB, −89%".
pub fn accessible_name(info: &FileInfo, cell: Cell) -> String {
    match (cell.outcome(), info.bytes_out) {
        (Outcome::Saved { .. } | Outcome::Optimal, Some(out)) => {
            format!("{}, {}, {}", info.name, format_transition(info.bytes_in, out), format_change(info.bytes_in, out))
        }
        (Outcome::Running { progress }, _) => {
            format!("{}, {}, compressing {progress}%", info.name, format_size(info.bytes_in))
        }
        (Outcome::Error, _) => format!("{}, {}, error", info.name, format_size(info.bytes_in)),
        _ => format!("{}, {}, {}", info.name, format_size(info.bytes_in), held_status(cell).unwrap_or("queued")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str) -> FileInfo {
        FileInfo {
            name: name.into(),
            path: None,
            group: 0,
            kind: SurfaceKind::Image,
            bytes_in: 18_400_000,
            bytes_out: Some(2_100_000),
            page_aspect: None,
            ssim: None,
            error: None,
        }
    }

    #[test]
    fn hover_shades_both_light_and_dark_tiles_without_a_bright_frame() {
        let mut scene = Scene::new();
        for scale in [1., 1.25, 1.5, 2.] {
            scene.begin((960, 640), scale, 0., crate::scene::WindowShape::Os);
            let cell = Rect::new(40., 40., 160., 240.).snapped(scale);
            hover_shade(&mut scene, cell, 1.);
            let [wash, frame] = scene.layer(Layer::Overlay) else { panic!("expected wash and hairline") };
            assert_eq!(wash.color[3], 0.12);
            assert_eq!(frame.color[3], 0.25);
            assert_eq!(frame.p0[1], scene.hairline_px());
            assert!(frame.rect[0] >= wash.rect[0] + 2., "clear of the selection rim");
            for channel in &wash.color[..3] {
                assert!((*channel - 0.08) * wash.color[3] > 0.05);
                assert!((0.98 - *channel) * wash.color[3] > 0.03);
            }
        }
    }

    #[test]
    fn focus_outline_preserves_the_center_and_has_contrast_on_both_sides() {
        let mut scene = Scene::new();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for size in [1.0, 2.0, 5.0, 12.0, 48.0, 160.0] {
                scene.begin((960, 640), scale, 0.0, crate::scene::WindowShape::Os);
                let cell = Rect::new(40.0, 40.0, size, size).snapped(scale);
                focus_outline(&mut scene, cell, 1.0);
                let [outer, inner] = scene.layer(Layer::Overlay) else { panic!("exactly two focus strokes") };
                assert_eq!(outer.color[0], 0.0);
                assert!(inner.color[0] > 0.9 && inner.color[3] == 1.0);
                assert!(outer.rect[0] < inner.rect[0]);
                assert!(outer.rect[0] + outer.p0[1] > inner.rect[0] + inner.p0[1]);
                assert!(outer.rect[2] > 2.0 * outer.p0[1], "center at {size}px, {scale}x");
                if size >= 48.0 {
                    assert!(outer.rect[0] >= cell.x * scale + 2.0, "selection stays visible");
                }
            }
        }
    }

    #[test]
    fn tile_names_wrap_and_keep_identifying_digits_on_portrait_tiles() {
        let mut tile = Tile::new(0, Rect::new(0., 42., 167., 340.), 0.);
        tile.info = Some(info("Recording-2026-12-12-172534.mp4"));
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        assert_eq!(tile.filename_lines(&m), 2);
        tile.update_name(&mut text, &m, 143., false, true);
        let (tail, width) = tile.name.second.as_ref().unwrap();
        assert!(tile.name.name.starts_with("Rec") && tail.ends_with("172534.mp4"));
        assert!(tile.name.width <= 143. && *width <= 143.);
        // At 143 px the head may need an ellipsis. When both pieces fit,
        // wrapping must preserve the entire name, including the punctuation.
        let room = text.measure("Recording-2026-12", &m.body).max(text.measure("-12-172534.mp4", &m.body));
        tile.update_name(&mut text, &m, room, false, true);
        let (tail, width) = tile.name.second.as_ref().unwrap();
        assert_eq!(format!("{}{tail}", tile.name.name), tile.info.as_ref().unwrap().name);
        assert!(tile.name.width <= room && *width <= room);
        tile.update_name(&mut text, &m, 143., false, false);
        assert!(tile.name.second.is_none() && tile.name.name.ends_with("34.mp4"));
        let mut compact = Tile::new(1, Rect::new(0., 42., 92., 310.), 0.);
        compact.info = tile.info.take();
        assert!(!compact.shows_filename(&m));
    }

    #[test]
    fn recording_date_and_time_wrap_at_the_space_when_they_fit() {
        let mut tile = Tile::new(0, Rect::new(0., 42., 167., 340.), 0.);
        tile.info = Some(info("2026-10-05 22-53-00.mp4"));
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let room = text.measure("05 22-53-00.mp4", &m.body);
        tile.update_name(&mut text, &m, room, false, true);
        assert_eq!(tile.name.name, "2026-10-05");
        assert_eq!(tile.name.second.as_ref().unwrap().0, "22-53-00.mp4");
        tile.update_name(&mut text, &m, 400., false, true);
        assert_eq!(tile.name.name, "2026-10-05 22-53-00.mp4");
        assert!(tile.name.second.is_none());
    }

    #[test]
    fn trim_preview_fits_the_tile_and_leaves_label_space() {
        for (w, h, label) in [(920., 320., 58.), (94., 300., 64.), (60., 45., 0.)] {
            let r = Rect::new(21., 42., w, h);
            let fitted = preview_bounds(r, label, 16. / 9.);
            assert_eq!(fitted.center().x, r.center().x);
            assert!(fitted.x >= r.x && fitted.right() <= r.right());
            assert!(fitted.y >= r.y && fitted.bottom() <= r.bottom() - label);
            assert!((fitted.w / fitted.h - 16. / 9.).abs() < 0.001);
        }
    }

    #[test]
    fn failed_tiles_keep_the_preview_clear_without_borders_or_badges() {
        let mut scene = Scene::new();
        for (w, h) in [(5., 8.), (90., 68.), (167., 340.)] {
            scene.begin((400, 400), 1.0, 0.0, crate::scene::WindowShape::Os);
            draw_error(&mut scene, Rect::new(0., 0., w, h), 1.0);
            let [wash] = scene.layer(Layer::Content) else { panic!("expected only a wash") };
            assert_eq!(wash.rect, [0., 0., w, h]);
            assert!(wash.color[0] > wash.color[1] && (0.03..=0.05).contains(&wash.color[3]));
            assert!(scene.layer(Layer::Overlay).is_empty());
        }
    }

    #[test]
    fn a_larger_conversion_is_not_painted_as_zero_savings() {
        let mut tile = Tile::new(0, Rect::new(0., 0., 168., 300.), 0.);
        let mut file = info("animation.mp4");
        file.bytes_in = 1000;
        file.bytes_out = Some(1510);
        let done = Cell::pack(0, CellState::Done, false, 0, 0, 0);
        assert!(accessible_name(&file, done).ends_with("+51%"));
        tile.info = Some(file);
        assert_eq!(tile.status(done, 0.), ("+51%".into(), color::PRIMARY_INK));
    }

    #[test]
    fn paused_and_stopped_are_named_without_changing_ordinary_queue_or_error_labels() {
        let mut tile = Tile::new(0, Rect::new(0., 0., 168., 300.), 0.);
        let file = info("clip.mp4");
        tile.info = Some(file.clone());
        for (value, label) in [(QUEUED_PAUSED, "Paused"), (QUEUED_STOPPED, "Stopped")] {
            let cell = Cell::pack(0, CellState::Queued, false, value, 0, 0);
            assert_eq!(tile.status(cell, 0.).0, label);
            assert_eq!(tile.hover_lines(cell, 0.).unwrap().pct, label);
            assert!(accessible_name(&file, cell).ends_with(label));
            assert_eq!(held_status(Cell::pack(0, CellState::Settled, false, value, 0, 0)), None);
        }
        let queued = Cell::default();
        assert_eq!(tile.status(queued, 0.).0, QUEUED_MARK);
        assert!(accessible_name(&file, queued).ends_with("queued"));
        let failed = Cell::pack(0, CellState::Settled, false, 255, 0, 0);
        assert_eq!(tile.status(failed, 0.).0, "Error");
    }

    #[test]
    fn accessible_names_follow_design() {
        let done = Cell::pack(0, CellState::Done, false, 89, 0, 0);
        let (before, after) = if cfg!(windows) { ("17.5 MB", "2.00 MB") } else { ("18.4 MB", "2.1 MB") };
        assert_eq!(accessible_name(&info("hero_a.png"), done), format!("hero_a.png, {before} → {after}, −89%"));
        let active = Cell::pack(0, CellState::Active, false, 42, 0, 0);
        assert_eq!(accessible_name(&info("a.png"), active), format!("a.png, {before}, compressing 42%"));
    }

    #[test]
    fn group_surfaces_keep_canvas_luminance() {
        for g in 0..6 {
            let c = tinted_surface(g);
            let l = (c.r + c.g + c.b) / 3.0;
            let base = color::CANVAS_BASE;
            assert!((l - (base.r + base.g + base.b) / 3.0).abs() < 0.004, "group {g}");
        }
    }

    #[test]
    fn count_up_reaches_the_final_value() {
        let mut t = Tile::new(0, Rect::new(0.0, 0.0, 100.0, 100.0), 0.0);
        t.done_at = Some(1.0);
        assert_eq!(t.counted_savings(88, 1.0), "0%");
        assert_eq!(t.counted_savings(88, 1.0 + duration::COUNT_UP), "\u{2212}88%");
        let mid = t.counted_savings(88, 1.0 + duration::COUNT_UP * 0.5);
        assert_ne!(mid, "\u{2212}88%");
    }

    #[test]
    fn stagger_is_eight_ms_and_capped() {
        let t: Vec<f64> = entrance_times(40, 10.0, false).collect();
        assert!((t[1] - t[0] - 0.008).abs() < 1e-9);
        assert!(t[39] - t[0] <= 0.2 + 1e-9);
    }
}
