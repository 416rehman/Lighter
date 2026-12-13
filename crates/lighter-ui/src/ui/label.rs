//! Label sizes, form cross-fades and the slab's bottom-left slot.
//!
//! Every label is measured at the active text scale. Each picks the roomiest form that fits
//! (a roomier one returns only with 8 px to spare) and changes cross-fade over 120 ms. The
//! bottom-left slot carries one of: a transient message, the hovered file, or the aggregate
//! label; per-tile, full and band labels that meet its box + 8 fade out while a message or a
//! file label shows.

use crate::layout::labels::{self, BandLabelForm};
use crate::layout::{Point, Rect, truncate_middle};
use crate::motion::{Fade, duration};
use crate::scene::{Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{
    MOSAIC_HALO_ALPHA, MOSAIC_HALO_GROW, MOSAIC_HALO_SIGMA, Rgba, TEXT_HALO_ALPHA, TEXT_HALO_SIGMA, TextStyle, color,
    typo,
};

/// Form changes and yielding cross-fade over 120 ms (80 ms under reduced motion).
pub const CROSSFADE: f64 = 0.120;
/// A yielding label keeps this far above and below the slot's box (sideways see
/// [`LabelMetrics::yield_x`]).
pub const YIELD_MARGIN: f32 = 8.0;
/// Warm ink for unsupported files, with sufficient contrast on charcoal.
pub const WARNING: Rgba = Rgba::hex(0xFFAAA6);

/// Mixed batches keep the output names, sizes and hover readout visible underneath.
pub fn skipped(scene: &mut Scene, text: &mut TextSystem, m: &LabelMetrics, area: Rect, message: &str, alpha: f32) {
    let y = area.y + 20.0 + m.body_cap;
    if y + m.block >= area.bottom() {
        return;
    }
    let message = truncate_middle(message, area.w - 40.0, |s| text.measure(s, &m.body));
    let width = text.measure(&message, &m.body);
    let x = area.center().x - width * 0.5;
    let ink = m.ink(x, y, width, &m.body);
    Halo::Mosaic.draw(scene, ink, alpha);
    text.draw(scene, Layer::Overlay, &message, &m.body, WARNING.fade(alpha), Point::new(x, y));
}

/// Label styles and distances at text scale `t`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LabelMetrics {
    pub t: f32,
    pub body: TextStyle,
    pub meta: TextStyle,
    /// Bottom baseline above the edge: `20 + 2t`.
    pub baseline: f32,
    /// Second line above the bottom one: `round(1.2 × body)`.
    pub second: f32,
    /// Two mono spaces at the meta size.
    pub gap: f32,
    /// Cap heights of the body and meta faces.
    pub body_cap: f32,
    pub meta_cap: f32,
    /// Tile heights the one- and two-line blocks need (43 / 61 at t = 1).
    pub line: f32,
    pub block: f32,
}

impl LabelMetrics {
    pub fn new(text: &mut TextSystem, t: f32) -> LabelMetrics {
        let t = t.clamp(1.0, labels::TEXT_SCALE_MAX as f32);
        let body = typo::BODY.scaled(t);
        let meta = typo::META.scaled(t);
        let body_cap = text.shape("H", &body).cap_height;
        let meta_cap = text.shape("0", &meta).cap_height;
        let (line, block) = labels::label_block_heights(f64::from(t), f64::from(body_cap));
        LabelMetrics {
            t,
            body,
            meta,
            baseline: labels::label_baseline(f64::from(t)) as f32,
            second: labels::second_line_gap(f64::from(t)) as f32,
            gap: text.measure("  ", &meta),
            body_cap,
            meta_cap,
            line: line as f32,
            block: block as f32,
        }
    }

    /// Sideways clearance of a yielding label from the slot's box: two two-space gaps (34 px at
    /// t = 1). A percent label on the slot's own baseline 8 px away read as part of the hovered
    /// file's line (`1.4 MB  −71%  −78%`); at twice the label's own gap it reads as another run.
    pub fn yield_x(&self) -> f32 {
        (2.0 * self.gap).max(YIELD_MARGIN)
    }

    /// Ink box of a run whose baseline is `baseline`, `w` wide, starting at `x`.
    pub fn ink(&self, x: f32, baseline: f32, w: f32, style: &TextStyle) -> Rect {
        let cap = if style.family == self.meta.family { self.meta_cap } else { self.body_cap };
        Rect::new(x, baseline - cap, w, cap + 0.3 * style.size)
    }
}

/// The shown form of a label and the one it is cross-fading from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FormFade<T: Copy + PartialEq> {
    current: Option<T>,
    previous: Option<T>,
    at: f64,
    length: f64,
}

impl<T: Copy + PartialEq> Default for FormFade<T> {
    fn default() -> Self {
        FormFade { current: None, previous: None, at: f64::NEG_INFINITY, length: CROSSFADE }
    }
}

impl<T: Copy + PartialEq> FormFade<T> {
    pub fn current(&self) -> Option<T> {
        self.current
    }

    /// Shows `form`; a change cross-fades unless `snap` (first layout, or a fresh label).
    pub fn set(&mut self, form: T, now: f64, reduced: bool, snap: bool) {
        if self.current == Some(form) {
            return;
        }
        self.previous = if snap { None } else { self.current };
        self.current = Some(form);
        self.at = if snap { f64::NEG_INFINITY } else { now };
        self.length = if reduced { duration::REDUCED_CROSSFADE } else { CROSSFADE };
    }

    /// Opacity of the current form and of the previous one.
    pub fn alphas(&self, now: f64) -> (f32, f32) {
        let t = ((now - self.at) / self.length).clamp(0.0, 1.0) as f32;
        (t, if self.previous.is_some() { 1.0 - t } else { 0.0 })
    }

    pub fn previous(&self, now: f64) -> Option<T> {
        self.previous.filter(|_| now < self.at + self.length)
    }

    pub fn is_animating(&self, now: f64) -> bool {
        now < self.at + self.length
    }
}

/// Fades a label out while it meets the slot's box (grown by [`LabelMetrics::yield_x`] sideways
/// and [`YIELD_MARGIN`] vertically) and back in after.
pub fn yield_to(
    fade: &mut Fade,
    ink: Option<Rect>,
    avoid: Option<Rect>,
    m: &LabelMetrics,
    now: f64,
    reduced: bool,
) -> f32 {
    let x = m.yield_x();
    let grown = |a: Rect| Rect::new(a.x - x, a.y - YIELD_MARGIN, a.w + 2.0 * x, a.h + 2.0 * YIELD_MARGIN);
    let meets = matches!((ink, avoid), (Some(i), Some(a)) if i.intersects(grown(a)));
    fade.set(if meets { 0.0 } else { 1.0 }, now, reduced);
    fade.value(now)
}

/// A new yield fade, fully shown.
pub fn yield_fade() -> Fade {
    Fade::with_durations(1.0, CROSSFADE, CROSSFADE)
}

/// What one label line pair says: `title` (body) over `sizes  pct` (meta).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lines {
    pub title: String,
    pub sizes: String,
    pub pct: String,
}

impl Lines {
    pub fn new(title: impl Into<String>, sizes: impl Into<String>, pct: impl Into<String>) -> Lines {
        Lines { title: title.into(), sizes: sizes.into(), pct: pct.into() }
    }

    pub fn has_second(&self) -> bool {
        !self.sizes.is_empty() || !self.pct.is_empty()
    }
}

/// Ink of a percent or savings run: `0%`, `Error` and the queued mark read muted, savings
/// in the accent, progress in primary ink.
pub fn status_ink(pct: &str) -> Rgba {
    if pct.starts_with('\u{2212}') {
        color::SAVINGS_ACCENT
    } else if pct.ends_with('%') && pct != "0%" {
        color::PRIMARY_INK
    } else {
        color::MUTED_TEXT
    }
}

/// Measured widths of a line pair.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineWidths {
    pub title: f32,
    pub sizes: f32,
    pub pct: f32,
    pub gap: f32,
}

impl LineWidths {
    pub fn measure(text: &mut TextSystem, m: &LabelMetrics, l: &Lines) -> LineWidths {
        LineWidths {
            title: text.measure(&l.title, &m.body),
            sizes: text.measure(&l.sizes, &m.meta),
            pct: text.measure(&l.pct, &m.meta),
            gap: m.gap,
        }
    }

    /// `sizes  pct` (either may be empty).
    pub fn second(&self) -> f32 {
        let gap = if self.sizes > 0.0 && self.pct > 0.0 { self.gap } else { 0.0 };
        self.sizes + gap + self.pct
    }

    /// `title  pct` on one line.
    pub fn one_line(&self) -> f32 {
        self.title + if self.pct > 0.0 { self.gap + self.pct } else { 0.0 }
    }

    pub fn as_band(&self) -> labels::BandLabelWidths {
        labels::BandLabelWidths {
            title: f64::from(self.title),
            pct: f64::from(self.pct),
            second: f64::from(self.second()),
            gap: f64::from(self.gap),
        }
    }
}

/// Where a line pair sits in `area` for a band-style form: L2 bottom-left, L1 on one line at
/// the vertical centre + cap/2. Returns the ink box.
pub fn block_ink(m: &LabelMetrics, area: Rect, w: &LineWidths, form: BandLabelForm) -> Option<Rect> {
    let x = area.x + labels::INSET as f32;
    match form {
        BandLabelForm::TwoLines => {
            let b2 = area.bottom() - m.baseline;
            let b1 = b2 - m.second;
            let top = if w.second() > 0.0 { b1 - m.body_cap } else { b2 - m.body_cap };
            Some(Rect::new(x, top, w.title.max(w.second()), b2 + 0.3 * m.meta.size - top))
        }
        BandLabelForm::OneLine => {
            let b = (area.center().y + m.body_cap * 0.5).round();
            Some(m.ink(x, b, w.one_line(), &m.body))
        }
        BandLabelForm::Hidden => None,
    }
}

/// The roomiest band-style form of a line pair in `area` that keeps clear of the chrome.
pub fn band_form(
    m: &LabelMetrics,
    area: Rect,
    w: &LineWidths,
    slab_w: f32,
    touch: bool,
    prev: Option<BandLabelForm>,
) -> BandLabelForm {
    labels::band_label_form_clear(
        f64::from(area.w),
        f64::from(area.h),
        &w.as_band(),
        f64::from(m.baseline),
        f64::from(m.second),
        f64::from(m.body_cap),
        prev,
        |f| block_ink(m, area, w, f).is_some_and(|ink| labels::meets_chrome(ink, slab_w, touch)),
    )
}

/// The dark halo behind a label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Halo {
    /// Plain surfaces: none.
    None,
    /// The label's own veiled preview: the text halo.
    Text,
    /// Unveiled mosaic squares, or a label that crosses many tiles.
    Mosaic,
}

impl Halo {
    /// Keep the secondary hierarchy on chromatic surfaces, where a single muted grey
    /// can disappear into the image. The plain canvas retains the original tokens.
    pub fn ink(self, ink: Rgba) -> Rgba {
        if self == Halo::None {
            ink
        } else if ink == color::MUTED_TEXT {
            ink.lerp(color::PRIMARY_INK, 0.52)
        } else if ink == color::SAVINGS_ACCENT {
            color::SAVINGS_ON_MEDIA
        } else {
            ink
        }
    }

    /// Draws the halo behind the ink box `ink` at `alpha`.
    pub fn draw(self, scene: &mut Scene, ink: Rect, alpha: f32) {
        match self {
            Halo::None => {}
            Halo::Text => {
                scene.shadow(
                    Layer::Overlay,
                    ink.outset(6.0),
                    TEXT_HALO_SIGMA,
                    color::CANVAS_BASE.fade(TEXT_HALO_ALPHA * alpha),
                );
            }
            Halo::Mosaic => scene.shadow(
                Layer::Overlay,
                ink.outset(MOSAIC_HALO_GROW),
                MOSAIC_HALO_SIGMA,
                color::CANVAS_BASE.fade(MOSAIC_HALO_ALPHA * alpha),
            ),
        }
    }
}

/// Draws a line pair in `area` in `form` over `halo`. Returns the ink box.
#[allow(clippy::too_many_arguments)]
pub fn draw_block(
    scene: &mut Scene,
    text: &mut TextSystem,
    m: &LabelMetrics,
    area: Rect,
    lines: &Lines,
    form: BandLabelForm,
    alpha: f32,
    halo: Halo,
) -> Option<Rect> {
    if alpha <= 0.0 {
        return None;
    }
    let w = LineWidths::measure(text, m, lines);
    let ink = block_ink(m, area, &w, form)?;
    halo.draw(scene, ink, alpha);
    let x = area.x + labels::INSET as f32;
    match form {
        BandLabelForm::TwoLines => {
            let b2 = area.bottom() - m.baseline;
            let (title_y, second_y) = if lines.has_second() { (b2 - m.second, b2) } else { (b2, b2) };
            text.draw(
                scene,
                Layer::Overlay,
                &lines.title,
                &m.body,
                color::PRIMARY_INK.fade(alpha),
                Point::new(x, title_y),
            );
            if lines.has_second() {
                draw_second(scene, text, m, x, second_y, lines, &w, alpha, halo);
            }
        }
        BandLabelForm::OneLine => {
            let b = (area.center().y + m.body_cap * 0.5).round();
            text.draw(scene, Layer::Overlay, &lines.title, &m.body, color::PRIMARY_INK.fade(alpha), Point::new(x, b));
            if !lines.pct.is_empty() {
                let o = Point::new(x + w.title + w.gap, b);
                text.draw(scene, Layer::Overlay, &lines.pct, &m.meta, halo.ink(status_ink(&lines.pct)).fade(alpha), o);
            }
        }
        BandLabelForm::Hidden => {}
    }
    Some(ink)
}

/// `sizes  pct` at `(x, baseline)`.
#[allow(clippy::too_many_arguments)]
fn draw_second(
    scene: &mut Scene,
    text: &mut TextSystem,
    m: &LabelMetrics,
    x: f32,
    baseline: f32,
    lines: &Lines,
    w: &LineWidths,
    alpha: f32,
    halo: Halo,
) {
    let mut x2 = x;
    if !lines.sizes.is_empty() {
        text.draw(
            scene,
            Layer::Overlay,
            &lines.sizes,
            &m.meta,
            halo.ink(color::MUTED_TEXT).fade(alpha),
            Point::new(x2, baseline),
        );
        x2 += w.sizes + w.gap;
    }
    if !lines.pct.is_empty() {
        let ink = halo.ink(status_ink(&lines.pct)).fade(alpha);
        text.draw(scene, Layer::Overlay, &lines.pct, &m.meta, ink, Point::new(x2, baseline));
    }
}

/// What the bottom-left slot carries, by priority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlotKey {
    /// A transient message (its sequence number).
    Message(u64),
    /// A hovered file or mosaic square (band, rank or file index).
    File(u64),
    Aggregate,
}

impl SlotKey {
    /// Messages and files make other labels yield.
    pub fn claims(self) -> bool {
        !matches!(self, SlotKey::Aggregate)
    }
}

/// One cross-fading occupant of the slot.
#[derive(Clone, Debug)]
pub struct SlotContent {
    pub key: SlotKey,
    pub lines: Lines,
    /// The slab, or the hovered square's band in GROUPED.
    pub area: Rect,
}

/// A slot form: the band-style form, and whether the `before → after` run was dropped.
type SlotForm = (BandLabelForm, bool);

#[derive(Debug)]
struct SlotEntry {
    content: SlotContent,
    fade: Fade,
    form: FormFade<SlotForm>,
}

/// The slab's bottom-left label slot.
#[derive(Debug, Default)]
pub struct Slot {
    entries: Vec<SlotEntry>,
    /// A touch scrub runs near the label: it moves bottom-right (right-aligned, inset 20).
    right: bool,
}

/// `area` moved so the block whose ink is `ink` ends at the area's right inset.
fn anchored(area: Rect, ink: Option<Rect>, right: bool) -> Rect {
    match ink {
        Some(ink) if right => {
            let dx = area.right() - labels::INSET as f32 - ink.right();
            Rect::new(area.x + dx, area.y, area.w, area.h)
        }
        _ => area,
    }
}

impl Slot {
    /// Shows `content` (or nothing), cross-fading from what is shown.
    pub fn show(&mut self, content: Option<SlotContent>, now: f64, reduced: bool) {
        let key = content.as_ref().map(|c| c.key);
        for e in &mut self.entries {
            if Some(e.content.key) != key {
                e.fade.set(0.0, now, reduced);
            }
        }
        if let Some(c) = content {
            match self.entries.iter_mut().find(|e| e.content.key == c.key) {
                Some(e) => {
                    e.content = c;
                    e.fade.set(1.0, now, reduced);
                }
                None => {
                    let mut fade = Fade::with_durations(0.0, CROSSFADE, CROSSFADE);
                    fade.set(1.0, now, reduced);
                    self.entries.push(SlotEntry { content: c, fade, form: FormFade::default() });
                }
            }
        }
        self.entries.retain(|e| e.fade.target() > 0.0 || e.fade.is_animating(now));
    }

    pub fn is_animating(&self, now: f64) -> bool {
        self.entries.iter().any(|e| e.fade.is_animating(now) || e.form.is_animating(now))
    }

    /// Moves the slot bottom-right while a touch scrub runs within 120 of its baseline, so the
    /// finger never covers the label it is reading.
    pub fn set_right(&mut self, right: bool) {
        self.right = right;
    }

    pub fn shows(&self, key: SlotKey) -> bool {
        self.entries.iter().any(|e| e.content.key == key && e.fade.target() > 0.0)
    }

    /// Lines with the title cut with `…` to fit `area` (messages are one body line).
    fn fitted(text: &mut TextSystem, m: &LabelMetrics, c: &SlotContent) -> Lines {
        let room = c.area.w - 2.0 * labels::INSET as f32;
        let mut lines = c.lines.clone();
        if text.measure(&lines.title, &m.body) > room {
            lines.title = truncate_middle(&lines.title, room, |s| text.measure(s, &m.body));
        }
        lines
    }

    /// The lines a slot form draws.
    fn lines_for(full: &Lines, (_, short): SlotForm) -> Lines {
        if short { Lines { sizes: String::new(), ..full.clone() } } else { full.clone() }
    }

    /// [`labels::slot_form`] drops the size transition first, then the second line,
    /// then the whole label as space runs out. A message takes one body line.
    fn form_for(text: &mut TextSystem, m: &LabelMetrics, e: &SlotEntry, slab_w: f32, touch: bool) -> (Lines, SlotForm) {
        let lines = Slot::fitted(text, m, &e.content);
        let w = LineWidths::measure(text, m, &lines);
        let area = e.content.area;
        let widths = labels::SlotWidths {
            title: f64::from(w.title),
            sizes: f64::from(w.sizes),
            pct: f64::from(w.pct),
            gap: f64::from(w.gap),
        };
        let short_w = LineWidths { sizes: 0.0, ..w };
        let form = labels::slot_form(
            f64::from(area.w),
            f64::from(area.h),
            &widths,
            f64::from(m.baseline),
            f64::from(m.second),
            f64::from(m.body_cap),
            f64::from(m.line),
            e.form.current(),
            |f, short| {
                let ink = block_ink(m, area, if short { &short_w } else { &w }, f);
                ink.is_some_and(|i| labels::meets_chrome(i, slab_w, touch))
            },
        );
        (Slot::lines_for(&lines, form), form)
    }

    /// The box other labels yield to: the claiming occupant's ink + nothing else.
    pub fn claim_box(&mut self, text: &mut TextSystem, m: &LabelMetrics, slab_w: f32, touch: bool) -> Option<Rect> {
        let e = self.entries.iter().find(|e| e.content.key.claims() && e.fade.target() > 0.0)?;
        let (lines, (form, _)) = Slot::form_for(text, m, e, slab_w, touch);
        let w = LineWidths::measure(text, m, &lines);
        let ink = block_ink(m, e.content.area, &w, form);
        block_ink(m, anchored(e.content.area, ink, self.right), &w, form)
    }

    /// Draws every occupant. `alpha` dims the whole slot (the session's own fade).
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        &mut self,
        scene: &mut Scene,
        text: &mut TextSystem,
        m: &LabelMetrics,
        slab_w: f32,
        touch: bool,
        alpha: f32,
        halo: Halo,
        now: f64,
        reduced: bool,
    ) {
        for i in 0..self.entries.len() {
            let a = self.entries[i].fade.value(now) * alpha;
            let (lines, form) = Slot::form_for(text, m, &self.entries[i], slab_w, touch);
            let fresh = self.entries[i].form.current().is_none();
            self.entries[i].form.set(form, now, reduced, fresh);
            if a <= 0.0 {
                continue;
            }
            let e = &self.entries[i];
            let (cur, prev) = e.form.alphas(now);
            let area = e.content.area;
            let ink = block_ink(m, area, &LineWidths::measure(text, m, &lines), form.0);
            draw_block(scene, text, m, anchored(area, ink, self.right), &lines, form.0, a * cur, halo);
            if let Some(p) = e.form.previous(now) {
                let full = Slot::lines_for(&Slot::fitted(text, m, &e.content), p);
                let ink = block_ink(m, area, &LineWidths::measure(text, m, &full), p.0);
                draw_block(scene, text, m, anchored(area, ink, self.right), &full, p.0, a * prev, halo);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_follow_text_scale() {
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        assert_eq!((m.baseline, m.second, m.line, m.block), (22.0, 18.0, 43.0, 61.0));
        assert!((m.gap - 16.8).abs() < 0.3, "two mono spaces: {}", m.gap);
        let m2 = LabelMetrics::new(&mut text, 2.0);
        assert_eq!((m2.baseline, m2.second, m2.body.size, m2.meta.size), (24.0, 36.0, 30.0, 28.0));
    }

    #[test]
    fn form_fade_cross_fades_and_snaps() {
        let mut f: FormFade<u8> = FormFade::default();
        f.set(1, 0.0, false, true);
        assert_eq!(f.alphas(0.0), (1.0, 0.0));
        f.set(2, 1.0, false, false);
        let (a, b) = f.alphas(1.06);
        assert!((a - 0.5).abs() < 1e-3 && (b - 0.5).abs() < 1e-3);
        assert_eq!(f.previous(1.06), Some(1));
        assert_eq!(f.previous(1.2), None);
        assert!(!f.is_animating(1.2));
    }

    #[test]
    fn slot_cross_fades_between_occupants() {
        let mut slot = Slot::default();
        let area = Rect::new(0.0, 0.0, 920.0, 336.0);
        let agg = SlotContent { key: SlotKey::Aggregate, lines: Lines::new("1,000 files", "", ""), area };
        slot.show(Some(agg.clone()), 0.0, false);
        assert!(slot.shows(SlotKey::Aggregate));
        let file = SlotContent { key: SlotKey::File(7), lines: Lines::new("a.png", "1 MB", ""), area };
        slot.show(Some(file), 1.0, false);
        assert!(slot.shows(SlotKey::File(7)) && !slot.shows(SlotKey::Aggregate));
        assert!(slot.is_animating(1.05));
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let claim = slot.claim_box(&mut text, &m, 920.0, false).expect("a file claims the slot");
        assert!(claim.x == 20.0 && claim.bottom() > 300.0);
        slot.show(Some(agg), 2.0, false);
        assert!(slot.claim_box(&mut text, &m, 920.0, false).is_none());
        slot.show(None, 3.0, false);
        slot.show(None, 3.5, false);
        assert!(!slot.is_animating(3.5));
    }

    #[test]
    fn a_narrow_slab_drops_the_sizes_run_first() {
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let lines = Lines::new("50 files", "655.9 MB \u{2192} 343.4 MB", "\u{2212}48%");
        let mut slot = Slot::default();
        let mut form_at = |w: f32, now: f64| {
            let area = Rect::new(0.0, 0.0, w, 120.0);
            slot.show(Some(SlotContent { key: SlotKey::Aggregate, lines: lines.clone(), area }), now, true);
            slot.build(&mut Scene::new(), &mut text, &m, w, false, 1.0, Halo::None, now, true);
            slot.entries[0].form.current().expect("a form")
        };
        assert_eq!(form_at(400.0, 0.0), (BandLabelForm::TwoLines, false));
        assert_eq!(form_at(200.0, 1.0), (BandLabelForm::TwoLines, true), "title over the percentage");
        let full = 2.0 * labels::INSET as f32 + LineWidths::measure(&mut TextSystem::new(), &m, &lines).second();
        assert_eq!(form_at(full.ceil() + 1.0, 2.0), (BandLabelForm::TwoLines, true), "returns only with 8 px to spare");
        assert_eq!(form_at(full.ceil() + 9.0, 3.0), (BandLabelForm::TwoLines, false));
    }

    #[test]
    fn a_touch_scrub_moves_the_slot_bottom_right() {
        let mut text = TextSystem::new();
        let m = LabelMetrics::new(&mut text, 1.0);
        let area = Rect::new(0.0, 0.0, 920.0, 336.0);
        let mut slot = Slot::default();
        let file = SlotContent { key: SlotKey::File(3), lines: Lines::new("a.png", "1 MB", "\u{2212}40%"), area };
        slot.show(Some(file), 0.0, true);
        let left = slot.claim_box(&mut text, &m, 920.0, false).expect("claims");
        assert_eq!(left.x, 20.0);
        slot.set_right(true);
        let right = slot.claim_box(&mut text, &m, 920.0, false).expect("claims");
        assert!((right.right() - 900.0).abs() < 1e-3 && right.y == left.y && right.w == left.w, "{right:?}");
    }

    #[test]
    fn labels_yield_and_return() {
        let m = LabelMetrics::new(&mut TextSystem::new(), 1.0);
        let mut fade = yield_fade();
        let ink = Some(Rect::new(20.0, 290.0, 60.0, 14.0));
        let slot = Some(Rect::new(20.0, 300.0, 100.0, 20.0));
        yield_to(&mut fade, ink, slot, &m, 0.0, false);
        assert_eq!(yield_to(&mut fade, ink, slot, &m, 0.2, false), 0.0);
        let far = Some(Rect::new(400.0, 10.0, 60.0, 14.0));
        assert_eq!(yield_to(&mut fade, far, slot, &m, 0.3, false), 0.0);
        assert_eq!(yield_to(&mut fade, far, slot, &m, 0.5, false), 1.0);
        // On the slot's own line, a label 20 px past its end still reads as part of it and
        // yields; one 40 px past it is another run. Above it, 9 px clear is enough.
        let mut fade = yield_fade();
        let beside = Some(Rect::new(140.0, 304.0, 34.0, 10.0));
        yield_to(&mut fade, beside, slot, &m, 0.0, false);
        assert_eq!(yield_to(&mut fade, beside, slot, &m, 0.2, false), 0.0);
        let apart = Some(Rect::new(160.0, 304.0, 34.0, 10.0));
        yield_to(&mut fade, apart, slot, &m, 0.3, false);
        assert_eq!(yield_to(&mut fade, apart, slot, &m, 0.5, false), 1.0);
        let above = Some(Rect::new(60.0, 277.0, 34.0, 14.0));
        assert_eq!(yield_to(&mut fade, above, slot, &m, 0.6, false), 1.0);
    }

    #[test]
    fn status_inks() {
        assert_eq!(status_ink("\u{2212}88%"), color::SAVINGS_ACCENT);
        assert_eq!(status_ink("0%"), color::MUTED_TEXT);
        assert_eq!(status_ink("Error"), color::MUTED_TEXT);
        assert_eq!(status_ink("42%"), color::PRIMARY_INK);
        assert_eq!(status_ink("\u{00B7}\u{00B7}\u{00B7}"), color::MUTED_TEXT);
    }
}
