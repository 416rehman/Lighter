//! IDLE and DRAG_OVER: the reactive dot matrix, the title and the
//! hint, sized from the slab and the text scale.

use crate::layout::labels::{self, TitleSize};
use crate::layout::{Point, Rect, truncate_middle};
use crate::motion::{Fade, RollingText, Spring, SpringParams, Tween, duration, ease_out_quint};
use crate::scene::{FieldParams, KnockoutGrid, Layer, Scene};
use crate::text::{InkMask, TextSystem};
use crate::theme::{Family, Rgba, TextStyle, color, typo};

use super::label::Halo;

const BROWSE: &str = "Browse";
#[cfg(target_os = "macos")]
pub(super) const HINT: &str = "Browse, drop or paste (Cmd+V)";
#[cfg(not(target_os = "macos"))]
pub(super) const HINT: &str = "Browse, drop or paste (Ctrl+V)";
const SHORT_HINT: &str = "Browse, drop or paste";

/// Dot field fitted to render 01: pitch, dot radius and centre alpha.
pub const FIELD_PITCH: f32 = 14.0;
pub const FIELD_RADIUS: f32 = 1.0;
pub const FIELD_ALPHA: f32 = 0.16;
/// DRAG_OVER: the mask contracts 7 % and the dots brighten 2.2× (0.16 → 0.35) on the structure
/// spring; the lattice never moves.
pub const DRAG_RADII: f32 = 0.93;
pub const DRAG_GAIN: f32 = 2.2;
/// Lens around the pointer: radius, alpha and dot-radius boost.
const LENS_RADIUS: f32 = 150.0;
/// Under an open compartment the title and hint recede to 0.7 and the field to 0.9.
const RECEDE_TEXT: f32 = 0.7;
const RECEDE_FIELD: f32 = 0.9;
/// Knockout: dots fade in from `4k` to `6k` logical px away from the title and hint ink.
const KNOCKOUT_NEAR: f32 = 4.0;
const KNOCKOUT_FAR: f32 = 6.0;
/// Atlas region ids of the knockout multipliers: `KNOCKOUT_SLOT + entry`.
const KNOCKOUT_SLOT: u64 = 0x4b4e_4f43_4b4f_0000;
/// Knockout grids kept, one per title step and text met (the title takes at most 7 steps at a
/// text scale), so dragging an edge back and forth recomputes and uploads nothing.
const KNOCKOUT_ENTRIES: usize = 8;
const INTRO: f64 = 0.160;
const TITLE_DELAY: f64 = 0.060;
const LENS_RELAX: f64 = 0.400;
const COLLAPSE: f64 = 0.120;

/// Distance field of the title + hint ink (counters filled), logical px, cached per strings
/// and sizes.
#[derive(Debug, Default)]
struct InkField {
    key: Vec<u8>,
    /// Top-left of the grid relative to the title block's origin (logical px).
    origin: (f32, f32),
    width: usize,
    height: usize,
    dist: Vec<f32>,
}

impl InkField {
    /// The grid's box relative to the title block's origin (empty without ink).
    fn bounds(&self) -> Rect {
        Rect::new(self.origin.0, self.origin.1, self.width as f32, self.height as f32)
    }

    /// Distance at `(x, y)` relative to the block origin, bilinear; far away outside the grid.
    fn sample(&self, x: f32, y: f32) -> f32 {
        let fx = x - self.origin.0 - 0.5;
        let fy = y - self.origin.1 - 0.5;
        if self.width < 2 || self.height < 2 || fx < 0.0 || fy < 0.0 {
            return f32::INFINITY;
        }
        let (x0, y0) = (fx.floor() as usize, fy.floor() as usize);
        if x0 + 1 >= self.width || y0 + 1 >= self.height {
            return f32::INFINITY;
        }
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let at = |x: usize, y: usize| self.dist[y * self.width + x];
        let top = at(x0, y0) + (at(x0 + 1, y0) - at(x0, y0)) * tx;
        let bottom = at(x0, y0 + 1) + (at(x0 + 1, y0 + 1) - at(x0, y0 + 1)) * tx;
        top + (bottom - top) * ty
    }
}

/// One-dimensional squared distance transform (Felzenszwalb & Huttenlocher).
fn dt_1d(f: &[f32], out: &mut [f32], v: &mut [usize], z: &mut [f32]) {
    let n = f.len();
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;
    for q in 1..n {
        let fq = f[q] + (q * q) as f32;
        let mut s;
        loop {
            let p = v[k];
            s = (fq - (f[p] + (p * p) as f32)) / (2.0 * (q as f32 - p as f32));
            if s <= z[k] && k > 0 {
                k -= 1;
            } else {
                break;
            }
        }
        if s <= z[k] {
            // k == 0 and the new parabola dominates everywhere.
            v[0] = q;
            z[0] = f32::NEG_INFINITY;
            z[1] = f32::INFINITY;
            continue;
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f32::INFINITY;
    }
    k = 0;
    for (q, o) in out.iter_mut().enumerate() {
        while z[k + 1] < q as f32 {
            k += 1;
        }
        let p = v[k];
        let d = q as f32 - p as f32;
        *o = d * d + f[p];
    }
}

/// Euclidean distance from every pixel to the nearest inside pixel.
fn distance_field(inside: &[bool], w: usize, h: usize) -> Vec<f32> {
    const FAR: f32 = 1e12;
    let mut g: Vec<f32> = inside.iter().map(|&i| if i { 0.0 } else { FAR }).collect();
    let n = w.max(h);
    let (mut f, mut out, mut v, mut z) = (vec![0.0; n], vec![0.0; n], vec![0usize; n], vec![0.0f32; n + 1]);
    for x in 0..w {
        for y in 0..h {
            f[y] = g[y * w + x];
        }
        dt_1d(&f[..h], &mut out[..h], &mut v[..h], &mut z[..h + 1]);
        for y in 0..h {
            g[y * w + x] = out[y];
        }
    }
    for y in 0..h {
        f[..w].copy_from_slice(&g[y * w..(y + 1) * w]);
        dt_1d(&f[..w], &mut out[..w], &mut v[..w], &mut z[..w + 1]);
        for x in 0..w {
            g[y * w + x] = out[x].sqrt();
        }
    }
    g
}

/// Ink (coverage ≥ 50 %) with enclosed counters filled: everything the outside cannot reach.
fn filled_ink(masks: &[&InkMask], x0: i32, y0: i32, w: usize, h: usize) -> Vec<bool> {
    let mut ink = vec![false; w * h];
    for m in masks {
        for row in 0..m.height as i32 {
            for col in 0..m.width as i32 {
                if m.data[(row * m.width as i32 + col) as usize] >= 128 {
                    let (x, y) = (m.x + col - x0, m.y + row - y0);
                    if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                        ink[y as usize * w + x as usize] = true;
                    }
                }
            }
        }
    }
    // Flood the outside from the border (the grid has a margin, so the border is outside).
    let mut outside = vec![false; w * h];
    let mut stack: Vec<usize> = Vec::new();
    for x in 0..w {
        stack.push(x);
        stack.push((h - 1) * w + x);
    }
    for y in 0..h {
        stack.push(y * w);
        stack.push(y * w + w - 1);
    }
    while let Some(i) = stack.pop() {
        if outside[i] || ink[i] {
            continue;
        }
        outside[i] = true;
        let (x, y) = (i % w, i / w);
        if x > 0 {
            stack.push(i - 1);
        }
        if x + 1 < w {
            stack.push(i + 1);
        }
        if y > 0 {
            stack.push(i - w);
        }
        if y + 1 < h {
            stack.push(i + w);
        }
    }
    outside.iter().map(|&o| !o).collect()
}

/// A knockout grid in its own atlas region, and what it was computed for.
#[derive(Debug)]
struct KnockoutEntry {
    /// The ink it keeps clear of, and that ink's field bounds relative to the title origin.
    ink_key: Vec<u8>,
    ink_bounds: Rect,
    /// The ink plus the lattice phase, pitch and the dots covered.
    key: Vec<u8>,
    data: Vec<u8>,
    n0: (i32, i32),
    cols: u32,
    rows: u32,
    slot: u64,
    /// Last use, for eviction.
    used: u64,
    uploaded: bool,
}

/// A logical coordinate `offset` from the slab centre `c`, on whole device pixels at a fixed
/// phase to the dot lattice (whose centre is the pixel centre at `floor(c·s)`): the title and
/// hint stay crisp, and their knockout never changes while the slab is resized.
fn centred(c: f32, offset: f32, s: f32) -> f32 {
    ((c * s).floor() + (offset * s).round()) / s
}

#[derive(Debug)]
pub struct IdleField {
    opened: f64,
    pointer: Option<Point>,
    browse: Option<Rect>,
    lens_x: Spring,
    lens_y: Spring,
    lens: Fade,
    /// DRAG_OVER on the structure spring: 0 at rest, 1 while hovering.
    drag_spring: Spring,
    /// Drop: the field collapses to the centre and fades.
    collapse: Option<Tween>,
    /// Visibility of the whole idle layer (cross-fades with the session).
    visible: Fade,
    drag: Fade,
    count: RollingText,
    size: RollingText,
    /// Title size hysteresis.
    title_win: Option<u32>,
    ink: InkField,
    knockouts: Vec<KnockoutEntry>,
    knockout_clock: u64,
}

/// What IDLE draws around: the slab, the text scale and how far the compartment is open.
#[derive(Clone, Copy, Debug)]
pub struct IdleFrame<'a> {
    pub area: Rect,
    pub text_scale: f32,
    /// 0..1 compartment presence (title and hint recede to 0.7, the field to 0.9).
    pub recede: f32,
    /// The import hint or a status message.
    pub hint: &'a str,
    pub hint_color: Rgba,
    pub message: bool,
    pub now: f64,
    pub reduced: bool,
}

impl IdleField {
    pub fn new(now: f64) -> IdleField {
        IdleField {
            opened: now,
            pointer: None,
            browse: None,
            lens_x: Spring::new(SpringParams::DIRECT, 0.0).with_precision(0.05),
            lens_y: Spring::new(SpringParams::DIRECT, 0.0).with_precision(0.05),
            lens: Fade::with_durations(0.0, duration::FADE_IN, LENS_RELAX),
            drag_spring: Spring::new(SpringParams::STRUCTURE, 0.0).with_precision(1e-3),
            collapse: None,
            visible: Fade::new(1.0),
            drag: Fade::with_durations(0.0, duration::HOVER, duration::FADE_IN),
            count: RollingText::new(""),
            size: RollingText::new(""),
            title_win: None,
            ink: InkField::default(),
            knockouts: Vec::new(),
            knockout_clock: 0,
        }
    }

    /// Restarts the radial intro (window shown, or back from a session).
    pub fn restart(&mut self, now: f64) {
        self.opened = now;
        self.collapse = None;
    }

    /// Ends the intro at `now`: dots and title fully shown, nothing animating.
    pub fn skip_intro(&mut self, now: f64) {
        self.opened = now - INTRO.max(TITLE_DELAY + duration::FADE_IN);
    }

    pub fn over_browse(&self, p: Point) -> bool {
        self.browse.is_some_and(|button| button.contains(p))
    }

    pub fn pointer(&mut self, p: Option<Point>, now: f64, reduced: bool) -> bool {
        let was_hot = self.pointer.is_some_and(|p| self.over_browse(p));
        self.pointer = p;
        match p {
            Some(p) => {
                if self.lens.value(now) <= 0.0 {
                    self.lens_x.snap(p.x);
                    self.lens_y.snap(p.y);
                }
                self.lens_x.set_target(p.x);
                self.lens_y.set_target(p.y);
                self.lens.set(1.0, now, reduced);
            }
            None => self.lens.set(0.0, now, reduced),
        }
        was_hot != p.is_some_and(|p| self.over_browse(p))
    }

    pub fn set_drag(&mut self, active: bool, now: f64, reduced: bool) {
        self.drag_spring.set_target(if active { 1.0 } else { 0.0 });
        self.drag.set(if active { 1.0 } else { 0.0 }, now, reduced);
    }

    /// Drag summary while hovering: rolls as the background walk counts.
    pub fn set_drag_summary(&mut self, count: &str, size: &str, now: f64, reduced: bool) {
        self.count.set(count, now, reduced);
        self.size.set(size, now, reduced);
    }

    pub fn reset_drag_summary(&mut self) {
        self.count.set_immediate("");
        self.size.set_immediate("");
    }

    pub fn collapse(&mut self, now: f64) {
        self.collapse = Some(Tween::new(now, COLLAPSE));
    }

    pub fn set_visible(&mut self, visible: bool, now: f64, reduced: bool) {
        self.visible.set(if visible { 1.0 } else { 0.0 }, now, reduced);
        if visible {
            self.collapse = None;
        }
    }

    pub fn is_visible(&self, now: f64) -> bool {
        self.visible.value(now) > 0.0
    }

    pub fn step(&mut self, dt: f32, reduced: bool) {
        self.lens_x.step_with(dt, reduced);
        self.lens_y.step_with(dt, reduced);
        self.drag_spring.step_with(dt, reduced);
    }

    pub fn is_animating(&self, now: f64) -> bool {
        now < self.opened + INTRO.max(TITLE_DELAY + duration::FADE_IN)
            || !self.lens_x.is_settled()
            || !self.lens_y.is_settled()
            || self.lens.is_animating(now)
            || !self.drag_spring.is_settled()
            || self.collapse.is_some_and(|c| !c.done(now))
            || self.visible.is_animating(now)
            || self.drag.is_animating(now)
            || self.count.is_animating(now)
            || self.size.is_animating(now)
    }

    /// Title and drag hint for the current drag state.
    fn texts(&self, now: f64) -> (&'static str, String) {
        if self.drag.target() > 0.5 || self.drag.value(now) > 0.5 {
            ("Release", self.drag_hint())
        } else {
            ("Lighter", String::new())
        }
    }

    /// `{count} files · {size}` as the background walk has counted so far.
    fn drag_hint(&self) -> String {
        let count = self.count.text();
        let size = self.size.text();
        match (count.is_empty(), size.is_empty()) {
            (true, _) => String::new(),
            (false, true) => count.to_owned(),
            (false, false) => format!("{count} · {size}"),
        }
    }

    /// The DRAG_OVER block over a session is fading or its summary is rolling.
    pub fn release_animating(&self, now: f64) -> bool {
        self.drag.is_animating(now)
            || (self.drag.target() > 0.0 && (self.count.is_animating(now) || self.size.is_animating(now)))
    }

    /// DRAG_OVER over a session: `Release` and the drag summary, sized and placed as in
    /// IDLE, centred over the dimmed files on the text halo, with no dot field.
    pub fn build_release(&mut self, scene: &mut Scene, text: &mut TextSystem, f: IdleFrame<'_>) {
        let now = f.now;
        let recede = 1.0 - (1.0 - RECEDE_TEXT) * f.recede.clamp(0.0, 1.0);
        let alpha = self.drag.value(now) * recede;
        if alpha <= 0.0 {
            return;
        }
        let area = f.area;
        let center = area.center();
        let s = scene.scale;
        let tsize = self.title_size(text, area.w, area.h, f.text_scale);
        let (title_dy, hint_dy) = labels::title_baselines(tsize.k() * labels::TITLE_REF);
        if let Some(size) = tsize.size {
            let style = typo::TITLE.with_size(size as f32);
            let (l, r) = text.ink_span("Release", &style, s);
            let o = Point::new(centred(center.x, -0.5 * (l + r), s), centred(center.y, title_dy as f32, s));
            Halo::Text.draw(scene, text.bounds("Release", &style, o), alpha);
            text.draw(scene, Layer::Overlay, "Release", &style, color::PRIMARY_INK.fade(alpha), o);
        }
        let hint = self.drag_hint();
        let style = typo::HINT.scaled(f.text_scale);
        let width = text.measure(&hint, &style);
        let shown = !hint.is_empty()
            && f64::from(area.h) >= labels::LABELS_MIN_HEIGHT
            && width + labels::HINT_WIDTH_MARGIN as f32 <= area.w;
        if shown {
            let baseline = centred(center.y, hint_dy as f32, s);
            let o = Point::new(centred(center.x, -0.5 * width, s), baseline);
            Halo::Text.draw(scene, text.bounds(&hint, &style, o), alpha);
            self.draw_drag_hint(scene, text, &style, Point::new(center.x, baseline), alpha, f);
        }
    }

    /// The title for a `w × h` slab at text scale `t`, updating the size hysteresis.
    pub fn title_size(&mut self, text: &mut TextSystem, w: f32, h: f32, t: f32) -> TitleSize {
        let widest = |size: f64| {
            let style = typo::TITLE.with_size(size as f32);
            f64::from(text.measure("Lighter", &style).max(text.measure("Release", &style)))
        };
        let size = labels::title_size(f64::from(w), f64::from(h), f64::from(t), self.title_win, widest);
        self.title_win = Some(size.win);
        size
    }

    /// The entire drop area opens the same picker, with one keyboard focus stop.
    pub fn build(&mut self, scene: &mut Scene, text: &mut TextSystem, f: IdleFrame<'_>) -> Option<Rect> {
        self.browse = None;
        let now = f.now;
        let vis = self.visible.value(now);
        if vis <= 0.0 {
            return None;
        }
        let area = f.area;
        let collapse = self.collapse.map_or(0.0, |c| c.quint(now));
        let (title, drag_hint) = self.texts(now);
        let drag = self.drag.value(now);
        let center = area.center();
        let tsize = self.title_size(text, area.w, area.h, f.text_scale);
        let k = tsize.k() as f32;
        let (title_dy, hint_dy) = labels::title_baselines(f64::from(k) * labels::TITLE_REF);
        let title_style = tsize.size.map(|s| typo::TITLE.with_size(s as f32));
        let s = scene.scale;
        let centre_x = |w: f32| centred(center.x, -0.5 * w, s);
        let hint_style = typo::BODY.scaled(f.text_scale);
        let title_baseline = centred(center.y, title_dy as f32, s);
        let hint_baseline = centred(center.y, hint_dy as f32, s);

        // The hint line: a message is cut with `…` at W − 40; a hint that does not fit hides.
        let room = area.w - 2.0 * labels::INSET as f32;
        let fits =
            |text: &mut TextSystem, s: &str| text.measure(s, &hint_style) + labels::HINT_WIDTH_MARGIN as f32 <= area.w;
        let idle_hint = if f.message {
            truncate_middle(f.hint, room, |s| text.measure(s, &hint_style))
        } else if fits(text, f.hint) {
            f.hint.to_owned()
        } else if f.hint == HINT && fits(text, SHORT_HINT) {
            SHORT_HINT.to_owned()
        } else if f.hint == HINT && fits(text, BROWSE) {
            BROWSE.to_owned()
        } else {
            String::new()
        };
        // The rolling count positions each digit with the same advance.
        let drag_style = typo::HINT.scaled(f.text_scale);
        let show_count = !drag_hint.is_empty() && text.measure(&drag_hint, &drag_style) <= room;
        let (hint_line, active_style) = if drag > 0.5 {
            (if show_count { drag_hint.as_str() } else { "" }, drag_style)
        } else {
            (idle_hint.as_str(), hint_style)
        };

        let drag_amount = self.drag_spring.value().clamp(0.0, 1.0);
        let (rx, ry) = labels::field_radii(f64::from(area.w), f64::from(area.h));
        let shrink = 1.0 - (1.0 - DRAG_RADII) * drag_amount;
        let radii = (rx as f32 * shrink, ry as f32 * shrink);
        let lens_strength = self.lens.value(now) * (1.0 - drag);
        let lens = Point::new(self.lens_x.value(), self.lens_y.value());
        let intro = if f.reduced { 1.0 } else { ((now - self.opened) / INTRO).clamp(0.0, 1.0) as f32 };
        let scale = scene.scale;
        let mut field = FieldParams {
            pitch: FIELD_PITCH,
            radius: FIELD_RADIUS,
            contraction: 0.95 * collapse,
            gain: 1.0 + (DRAG_GAIN - 1.0) * drag_amount,
            lens,
            lens_strength,
            intro: ease_out_quint(intro),
            center,
            radii,
            knockout: None,
            still: f.reduced,
        };
        // The primitive covers the mask's extent plus the lens box, clipped to the slab.
        let pad = FIELD_PITCH + 2.0;
        let extent = Rect::new(
            center.x - radii.0 * labels::FIELD_EXTENT as f32 - pad,
            center.y - radii.1 * labels::FIELD_EXTENT as f32 - pad,
            2.0 * (radii.0 * labels::FIELD_EXTENT as f32 + pad),
            2.0 * (radii.1 * labels::FIELD_EXTENT as f32 + pad),
        );
        let mut cover = extent;
        if lens_strength > 0.0 {
            let l = LENS_RADIUS + pad;
            cover = cover.union(Rect::new(lens.x - l, lens.y - l, 2.0 * l, 2.0 * l));
        }
        let cover = cover.intersection(area);

        // The title centres on its ink, not its advance (the outer side bearings differ).
        let title_x = |text: &mut TextSystem, t: &str, st: &TextStyle| {
            let (l, r) = text.ink_span(t, st, s);
            centred(center.x, -0.5 * (l + r), s)
        };
        let title_origin = title_style.map(|st| Point::new(title_x(text, title, &st), title_baseline));
        let hint_origin = (!hint_line.is_empty())
            .then(|| Point::new(centre_x(text.measure(hint_line, &active_style)), hint_baseline));
        field.knockout = self.knockout(
            text,
            KnockoutInput {
                title: title_style.zip(title_origin).map(|(st, o)| (title, st, o)),
                hint: hint_origin.map(|o| (hint_line, active_style, o)),
                k,
                scale,
                params: &field,
                extent: extent.intersection(area),
            },
        );

        let recede_text = 1.0 - (1.0 - RECEDE_TEXT) * f.recede.clamp(0.0, 1.0);
        let recede_field = 1.0 - (1.0 - RECEDE_FIELD) * f.recede.clamp(0.0, 1.0);
        let alpha = FIELD_ALPHA * vis * (1.0 - collapse) * recede_field;
        if alpha > 0.0 {
            scene.field(Layer::Surface, cover, field, color::PRIMARY_INK.with_alpha(alpha));
        }

        let title_t = if f.reduced {
            1.0
        } else {
            ((now - self.opened - TITLE_DELAY) / duration::FADE_IN).clamp(0.0, 1.0) as f32
        };
        let text_alpha = ease_out_quint(title_t) * vis * (1.0 - collapse) * recede_text;
        let title_box = title_style.zip(title_origin).map(|(st, o)| text.bounds(title, &st, o));
        let hint_box = hint_origin.map(|o| text.bounds(hint_line, &active_style, o));
        if text_alpha > 0.0
            && let (Some(st), Some(o)) = (title_style, title_origin)
        {
            if drag > 0.0 && drag < 1.0 {
                // Cross-fade "Lighter" ↔ "Release".
                let other = if title == "Release" { "Lighter" } else { "Release" };
                let oo = Point::new(title_x(text, other, &st), title_baseline);
                let a_other = if title == "Release" { 1.0 - drag } else { drag };
                text.draw(scene, Layer::Overlay, other, &st, color::PRIMARY_INK.fade(text_alpha * a_other), oo);
                let a_main = if title == "Release" { drag } else { 1.0 - drag };
                text.draw(scene, Layer::Overlay, title, &st, color::PRIMARY_INK.fade(text_alpha * a_main), o);
            } else {
                text.draw(scene, Layer::Overlay, title, &st, color::PRIMARY_INK.fade(text_alpha), o);
            }
        }
        if text_alpha > 0.0 {
            if drag > 0.0 && show_count {
                let at = Point::new(center.x, hint_baseline);
                self.draw_drag_hint(scene, text, &drag_style, at, text_alpha * drag, f);
            }
            if drag < 1.0 && !idle_hint.is_empty() {
                let w = text.measure(&idle_hint, &hint_style);
                let mut at = Point::new(centre_x(w), hint_baseline);
                let alpha = text_alpha * (1. - drag);
                let mut rest = idle_hint.as_str();
                if !f.message
                    && f.recede == 0.
                    && let Some(tail) = rest.strip_prefix(BROWSE)
                {
                    // One line and one hit area. Hover changes ink only, so the text never moves.
                    let row = Rect::new(at.x - 6., at.y - hint_style.size - 6., w + 12., hint_style.size + 16.);
                    self.browse = Some(row);
                    let hot = self.pointer.is_some_and(|p| row.contains(p));
                    let ink = if hot { color::PRIMARY_INK } else { Rgba::hex(0xDBDBE0) }.fade(alpha);
                    text.draw(scene, Layer::Overlay, BROWSE, &hint_style, ink, at);
                    let end = at.x + text.measure(BROWSE, &hint_style);
                    if hot {
                        scene.hline(Layer::Overlay, at.x, end, at.y + 3., ink.fade(0.7), scene.hairline_px());
                    }
                    at.x = end;
                    rest = tail;
                }
                text.draw(scene, Layer::Overlay, rest, &hint_style, f.hint_color.fade(alpha), at);
            }
        }
        self.browse.or(hint_box).or(title_box)
    }

    /// The glyph atlas caches dot masking around the title and hint. A resize reuses it
    /// while the strings, sizes, scale and grid phase stay the same.
    fn knockout(&mut self, text: &mut TextSystem, input: KnockoutInput<'_>) -> Option<KnockoutGrid> {
        if input.title.is_none() && input.hint.is_none() {
            return None;
        }
        let s = input.scale;
        let pitch_px = input.params.pitch_px(s);
        let (cx, cy) = input.params.center_px(s);
        let pitch = pitch_px / s;
        // Distance field of the ink, relative to the title block's origin.
        let anchor = input.title.map(|t| t.2).or(input.hint.map(|h| h.2)).unwrap_or_default();
        let mut ink_key: Vec<u8> = Vec::new();
        for (txt, st, o) in input.title.into_iter().chain(input.hint) {
            ink_key.extend_from_slice(txt.as_bytes());
            ink_key.push(0);
            ink_key.extend_from_slice(&st.size.to_bits().to_le_bytes());
            ink_key.extend_from_slice(&u32::from(st.family == Family::Mono).to_le_bytes());
            ink_key.extend_from_slice(&(o.x - anchor.x).to_bits().to_le_bytes());
            ink_key.extend_from_slice(&(o.y - anchor.y).to_bits().to_le_bytes());
        }
        ink_key.extend_from_slice(&input.k.to_bits().to_le_bytes());
        let bounds = match self.knockouts.iter().find(|e| e.ink_key == ink_key) {
            Some(e) => e.ink_bounds,
            None => {
                self.ensure_ink(text, &input, &ink_key, anchor);
                self.ink.bounds()
            }
        };
        if bounds.w <= 0.0 {
            return None;
        }
        // Dots whose centres can fall within the knockout, clipped to the visible mask extent.
        let ink_rect =
            Rect::new(anchor.x + bounds.x, anchor.y + bounds.y, bounds.w, bounds.h).intersection(input.extent);
        if ink_rect.w <= 0.0 || ink_rect.h <= 0.0 {
            return None;
        }
        let (lc_x, lc_y) = (cx / s, cy / s);
        let n0 = (((ink_rect.x - lc_x) / pitch).floor() as i32, ((ink_rect.y - lc_y) / pitch).floor() as i32);
        let n1 =
            (((ink_rect.right() - lc_x) / pitch).ceil() as i32, ((ink_rect.bottom() - lc_y) / pitch).ceil() as i32);
        let cols = (n1.0 - n0.0 + 1).clamp(1, KnockoutGrid::MAX_DIM as i32) as u32;
        let rows = (n1.1 - n0.1 + 1).clamp(1, KnockoutGrid::MAX_DIM as i32) as u32;
        if n0.0.abs() > KnockoutGrid::MAX_OFFSET || n0.1.abs() > KnockoutGrid::MAX_OFFSET {
            return None;
        }
        let mut key = ink_key.clone();
        for v in [anchor.x - lc_x, anchor.y - lc_y, pitch] {
            key.extend_from_slice(&v.to_bits().to_le_bytes());
        }
        for v in [n0.0, n0.1, cols as i32, rows as i32] {
            key.extend_from_slice(&v.to_le_bytes());
        }
        self.knockout_clock += 1;
        let i = match self.knockouts.iter().position(|e| e.key == key) {
            Some(i) => i,
            None => {
                self.ensure_ink(text, &input, &ink_key, anchor);
                let mut data = vec![255u8; (cols * rows) as usize];
                for j in 0..rows {
                    for i in 0..cols {
                        let dx = lc_x + (n0.0 + i as i32) as f32 * pitch - anchor.x;
                        let dy = lc_y + (n0.1 + j as i32) as f32 * pitch - anchor.y;
                        let d = self.ink.sample(dx, dy);
                        let m = crate::motion::smoothstep(KNOCKOUT_NEAR * input.k, KNOCKOUT_FAR * input.k, d);
                        data[(j * cols + i) as usize] = (m * 255.0).round() as u8;
                    }
                }
                let entry = KnockoutEntry {
                    ink_key,
                    ink_bounds: bounds,
                    key,
                    data,
                    n0,
                    cols,
                    rows,
                    slot: 0,
                    used: 0,
                    uploaded: false,
                };
                if self.knockouts.len() < KNOCKOUT_ENTRIES {
                    let slot = KNOCKOUT_SLOT + self.knockouts.len() as u64;
                    self.knockouts.push(KnockoutEntry { slot, ..entry });
                    self.knockouts.len() - 1
                } else {
                    let i = (0..self.knockouts.len()).min_by_key(|&i| self.knockouts[i].used).expect("entries");
                    self.knockouts[i] = KnockoutEntry { slot: self.knockouts[i].slot, ..entry };
                    i
                }
            }
        };
        let e = &mut self.knockouts[i];
        e.used = self.knockout_clock;
        let (pos, fresh_slot) = text.mask_slot(e.slot, e.cols, e.rows)?;
        if fresh_slot || !e.uploaded {
            text.write_mask(pos, e.cols, e.rows, e.data.clone());
            e.uploaded = true;
        }
        Some(KnockoutGrid { atlas: pos, n0: e.n0, cols: e.cols, rows: e.rows })
    }

    /// The ink distance field for `ink_key`, computed unless it is the one held.
    fn ensure_ink(&mut self, text: &mut TextSystem, input: &KnockoutInput<'_>, ink_key: &[u8], anchor: Point) {
        if self.ink.key == ink_key {
            return;
        }
        let margin = (KNOCKOUT_FAR * input.k).ceil() + 2.0;
        let runs: Vec<(&str, TextStyle, Point)> = input.title.into_iter().chain(input.hint).collect();
        let masks: Vec<InkMask> = runs
            .iter()
            .map(|&(t, st, o)| text.ink_mask(t, &st, Point::new(o.x - anchor.x, o.y - anchor.y), 1.0))
            .filter(|m| m.width > 0)
            .collect();
        if masks.is_empty() {
            self.ink = InkField { key: ink_key.to_vec(), ..InkField::default() };
            return;
        }
        let m = margin as i32;
        let x0 = masks.iter().map(|k| k.x).min().unwrap_or(0) - m;
        let y0 = masks.iter().map(|k| k.y).min().unwrap_or(0) - m;
        let x1 = masks.iter().map(|k| k.x + k.width as i32).max().unwrap_or(0) + m;
        let y1 = masks.iter().map(|k| k.y + k.height as i32).max().unwrap_or(0) + m;
        let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let refs: Vec<&InkMask> = masks.iter().collect();
        let inside = filled_ink(&refs, x0, y0, w, h);
        self.ink = InkField {
            key: ink_key.to_vec(),
            origin: (x0 as f32, y0 as f32),
            width: w,
            height: h,
            dist: distance_field(&inside, w, h),
        };
    }

    fn draw_drag_hint(
        &self,
        scene: &mut Scene,
        text: &mut TextSystem,
        style: &TextStyle,
        at: Point,
        alpha: f32,
        f: IdleFrame<'_>,
    ) {
        let (cx, baseline) = (at.x, at.y);
        let advance = text.measure("0", style);
        let count = self.count.text();
        let size = self.size.text();
        let sep = if size.is_empty() { "" } else { " · " };
        let total_chars = count.chars().count() + sep.chars().count() + size.chars().count();
        let w = advance * total_chars as f32;
        let mut x = cx - w * 0.5;
        let ink = color::MUTED_TEXT.fade(alpha);
        text.draw_rolling(
            scene,
            Layer::Overlay,
            &self.count.glyphs(f.now, f.reduced),
            style,
            ink,
            Point::new(x, baseline),
        );
        x += advance * count.chars().count() as f32;
        if !sep.is_empty() {
            text.draw(scene, Layer::Overlay, sep, style, ink, Point::new(x, baseline));
            x += advance * sep.chars().count() as f32;
            text.draw_rolling(
                scene,
                Layer::Overlay,
                &self.size.glyphs(f.now, f.reduced),
                style,
                ink,
                Point::new(x, baseline),
            );
        }
    }
}

/// What the knockout keeps its distance from.
struct KnockoutInput<'a> {
    title: Option<(&'a str, TextStyle, Point)>,
    hint: Option<(&'a str, TextStyle, Point)>,
    k: f32,
    scale: f32,
    params: &'a FieldParams,
    /// Where dots can show (the mask extent within the slab).
    extent: Rect,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_field_is_euclidean() {
        let (w, h) = (9, 7);
        let mut inside = vec![false; w * h];
        inside[3 * w + 4] = true;
        let d = distance_field(&inside, w, h);
        assert_eq!(d[3 * w + 4], 0.0);
        assert!((d[3 * w + 7] - 3.0).abs() < 1e-5);
        assert!((d[w + 4 + 2] - 8.0f32.sqrt()).abs() < 1e-5);
        assert!((d[0] - (16.0f32 + 9.0).sqrt()).abs() < 1e-5);
    }

    #[test]
    fn counters_are_filled() {
        // A ring: its hole is not reachable from the outside.
        let (w, h) = (7usize, 7usize);
        let mut data = vec![0u8; 25];
        for y in 0..5 {
            for x in 0..5 {
                if x == 0 || y == 0 || x == 4 || y == 4 {
                    data[y * 5 + x] = 255;
                }
            }
        }
        let ring = InkMask { x: 1, y: 1, width: 5, height: 5, data };
        let inside = filled_ink(&[&ring], 0, 0, w, h);
        assert!(inside[3 * w + 3], "the counter counts as ink");
        assert!(!inside[0]);
    }

    #[test]
    fn knockout_hugs_the_title() {
        let mut text = TextSystem::new();
        let mut scene = Scene::new();
        scene.begin((920, 336), 1.0, 0.0, crate::scene::WindowShape::Os);
        let mut idle = IdleField::new(0.0);
        let frame = IdleFrame {
            area: Rect::new(0.0, 0.0, 920.0, 336.0),
            text_scale: 1.0,
            recede: 0.0,
            hint: HINT,
            hint_color: color::MUTED_TEXT,
            message: false,
            now: 5.0,
            reduced: true,
        };
        idle.build(&mut scene, &mut text, frame);
        let field = scene.layer(Layer::Surface)[0];
        assert!(field.flags >> 31 == 1, "knockout grid attached");
        let c = &idle.knockouts[0];
        assert!(c.data.contains(&0), "dots on the ink are knocked out");
        assert!(c.data.contains(&255), "dots away from the ink stay");
        // The field primitive never covers more than the mask's extent.
        assert!(field.rect[2] <= 920.0 && field.rect[3] <= 336.0);
        // Same inputs: no new upload.
        let _ = text.take_uploads();
        scene.begin((920, 336), 1.0, 0.0, crate::scene::WindowShape::Os);
        idle.build(&mut scene, &mut text, frame);
        assert!(!text.has_uploads(), "a repeat frame neither rasterises nor uploads");
        // Dragging an edge 1 px at a time keeps the lattice phase: nothing is recomputed.
        for (w, h) in [(921.0, 336.0), (922.0, 337.0), (923.0, 339.0), (920.0, 336.0)] {
            let px = (w as u32, h as u32);
            scene.begin(px, 1.0, 0.0, crate::scene::WindowShape::Os);
            idle.build(&mut scene, &mut text, IdleFrame { area: Rect::new(0.0, 0.0, w, h), ..frame });
            assert!(!text.has_uploads(), "{w}×{h}: a resize uploads nothing");
            assert_eq!(idle.knockouts.len(), 1, "{w}×{h}: one grid serves every size of a title step");
        }
        // The same at 125 %, where the slab centre takes eight sub-pixel phases.
        for w in 920..928 {
            let px = ((w as f32 * 1.25).round() as u32, 420);
            scene.begin(px, 1.25, 0.0, crate::scene::WindowShape::Os);
            idle.build(&mut scene, &mut text, IdleFrame { area: Rect::new(0.0, 0.0, w as f32, 336.0), ..frame });
        }
        let _ = text.take_uploads();
        for w in 920..928 {
            let px = ((w as f32 * 1.25).round() as u32, 420);
            scene.begin(px, 1.25, 0.0, crate::scene::WindowShape::Os);
            idle.build(&mut scene, &mut text, IdleFrame { area: Rect::new(0.0, 0.0, w as f32, 336.0), ..frame });
            assert!(!text.has_uploads(), "{w} at 125 %: a resize uploads nothing");
        }
    }

    #[test]
    fn a_skipped_intro_draws_the_settled_composition_at_once() {
        let mut text = TextSystem::new();
        let frame = |now: f64| IdleFrame {
            area: Rect::new(0.0, 0.0, 920.0, 336.0),
            text_scale: 1.0,
            recede: 0.0,
            hint: HINT,
            hint_color: color::MUTED_TEXT,
            message: false,
            now,
            reduced: false,
        };
        let draw = |idle: &mut IdleField, text: &mut TextSystem, now: f64| {
            let mut scene = Scene::new();
            scene.begin((920, 336), 1.0, now as f32, crate::scene::WindowShape::Os);
            idle.build(&mut scene, text, frame(now));
            scene
        };
        let mut idle = IdleField::new(2.0);
        idle.skip_intro(2.0);
        assert!(!idle.is_animating(2.0), "nothing left to animate");
        let skipped = draw(&mut idle, &mut text, 2.0);
        let mut settled = IdleField::new(0.0);
        let later = draw(&mut settled, &mut text, 2.0);
        assert_eq!(skipped.layer(Layer::Surface)[0].p1[3], 1.0, "dots fully revealed");
        assert_eq!(skipped.layer(Layer::Overlay), later.layer(Layer::Overlay), "title and hint at full ink");
        // The intro still plays when IDLE comes back.
        idle.restart(3.0);
        assert!(idle.is_animating(3.05));
    }

    #[test]
    fn title_follows_the_slab() {
        let mut text = TextSystem::new();
        let mut idle = IdleField::new(0.0);
        assert_eq!(idle.title_size(&mut text, 920.0, 336.0, 1.0).size, Some(44.0));
        assert_eq!(idle.title_size(&mut text, 1920.0, 1080.0, 1.0).size, Some(56.0));
        let mut idle = IdleField::new(0.0);
        assert_eq!(idle.title_size(&mut text, 360.0, 200.0, 1.0).size, Some(36.0));
        let mut idle = IdleField::new(0.0);
        assert_eq!(idle.title_size(&mut text, 150.0, 336.0, 1.0).size, None, "even 32 px fails the width guard");
    }
}
