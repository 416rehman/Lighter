//! Draws the compartment's content into `Layer::Compartment` with the existing primitives
//! (glyphs, hairlines), so the GPU and the CPU first frame render it alike.

use super::layout::{Faces, Ink, Role, Text};
use super::{COPIED, Panel, Stop, Target};
use crate::layout::{Point, Rect};
use crate::motion::{duration, ease_out_quint};
use crate::scene::{Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{Rgba, color};

/// Columns enter 24 ms apart.
const STAGGER: f64 = 0.024;
/// Content rises 6 px while it fades in.
const RISE: f32 = 6.0;
/// Columns that stagger; later ones enter with the last.
const STAGGER_COLUMNS: u16 = 8;
/// Time from a content change until every column has entered.
pub const CONTENT_IN: f64 = duration::FADE_IN + STAGGER * STAGGER_COLUMNS as f64;

/// Per-frame drawing inputs.
pub struct DrawFrame {
    /// The compartment below the divider (its shown part).
    pub area: Rect,
    pub t: f32,
    pub now: f64,
    pub reduced: bool,
    pub focus: Option<Stop>,
    pub focus_visible: bool,
}

impl Panel {
    /// Entrance of a stagger column: opacity and rise.
    fn entrance(&self, column: u16, now: f64, reduced: bool) -> (f32, f32) {
        let since = now - self.shown_at;
        if reduced {
            return (((since / duration::REDUCED_CROSSFADE).clamp(0.0, 1.0)) as f32, 0.0);
        }
        let delay = STAGGER * f64::from(column.min(STAGGER_COLUMNS));
        let p = ((since - delay) / duration::FADE_IN).clamp(0.0, 1.0) as f32;
        let e = ease_out_quint(p);
        (e, RISE * (1.0 - e))
    }

    pub(super) fn focused_target(&self, focus: Option<Stop>) -> Option<Target> {
        match focus? {
            Stop::Reset => Some(Target::Reset),
            Stop::Apply => Some(Target::Apply),
            Stop::Discard => Some(Target::Discard),
            Stop::CombinePdf => Some(Target::CombinePdf),
            Stop::About(i) => Some(Target::About(i)),
            Stop::Tool(tool) => Some(Target::Tool(tool)),
            Stop::Resolution(i) => Some(Target::Resolution(i)),
            Stop::Result(action) => Some(Target::Result(action)),
            Stop::ResultMore => Some(Target::ResultMore),
            Stop::FileTab(tab) => Some(Target::FileTab(tab)),
            Stop::PlayTrim => Some(Target::PlayTrim),
            Stop::CopyError => Some(Target::CopyError),
            Stop::More => Some(Target::More),
            Stop::Chips => self.layout.chip_order.get(self.chip_focus).map(|&i| Target::Chip(i)),
            _ => None,
        }
    }

    fn ink(&self, item: &Text, focused: Option<Target>) -> Rgba {
        let lit = item.target.is_some() && (item.target == self.hover || item.target == focused);
        match item.ink {
            Ink::Primary => color::PRIMARY_INK,
            Ink::Saved => color::SAVINGS_ON_MEDIA,
            Ink::Detail => color::PRIMARY_INK.fade(0.78),
            Ink::Button { enabled: true }
                if matches!(item.target, Some(Target::Result(_) | Target::ResultMore | Target::Apply)) =>
            {
                color::PRIMARY_INK.fade(if lit { 1. } else { 0.90 })
            }
            Ink::Warning => crate::ui::label::WARNING,
            Ink::Muted => color::MUTED_TEXT,
            Ink::Unavailable => color::MUTED_TEXT.fade(0.65),
            Ink::Button { enabled: false } => color::MUTED_TEXT.fade(0.3),
            Ink::Button { enabled: true } if lit => color::PRIMARY_INK,
            Ink::Button { enabled: true } => color::MUTED_TEXT,
        }
    }

    /// Draws the content clipped to `f.area`.
    pub fn build(&mut self, scene: &mut Scene, text: &mut TextSystem, f: DrawFrame) {
        if !self.is_open() || f.area.h <= 0.0 {
            return;
        }
        let faces = Faces::new(f.t);
        let top = f.area.y;
        let px = scene.hairline_px();
        let focused = self.focused_target(f.focus);
        scene.push_clip(f.area);
        for (rule, strong) in &self.layout.rules {
            let c = if *strong { color::HAIRLINE_3 } else { color::HAIRLINE_1 };
            let (a, _) = self.entrance(0, f.now, f.reduced);
            scene.hline(Layer::Compartment, rule[0], rule[1], top + rule[2], c.fade(a), px);
        }
        for s in &self.layout.separators {
            let (a, rise) = self.entrance(3, f.now, f.reduced);
            scene.vline(Layer::Compartment, s[0], top + s[1] + rise, top + s[2] + rise, color::HAIRLINE_3.fade(a), px);
        }
        let (alpha, _) = self.entrance(0, f.now, f.reduced);
        self.draw_file(scene, top, alpha);
        let copied = self.copied.value(f.now);
        let texts = std::mem::take(&mut self.layout.texts);
        for item in &texts {
            if item.role == Role::MenuItem {
                continue;
            }
            let (a, rise) = self.entrance(item.column, f.now, f.reduced);
            if a <= 0.0 {
                continue;
            }
            let style = *faces.style(item.face);
            let ink = self.ink(item, focused).fade(a);
            if let Some(target) = item.target
                && matches!(
                    target,
                    Target::Apply
                        | Target::Discard
                        | Target::Reset
                        | Target::CombinePdf
                        | Target::Result(_)
                        | Target::ResultMore
                        | Target::Tool(_)
                        | Target::Resolution(_)
                        | Target::PlayTrim
                        | Target::More
                        | Target::About(_)
                        | Target::Chip(_)
                        | Target::ChipMore
                )
                && (self.hover == Some(target) || focused == Some(target) && f.focus_visible)
                && !matches!(item.ink, Ink::Button { enabled: false } | Ink::Unavailable)
                && let Some(mut r) = self.target_rect(target)
            {
                r.y += top;
                // Buttons laid out tight to their text need side breathing room on hover.
                if !item.text.is_empty()
                    && target != Target::Result(crate::ui::ResultAction::UseResult)
                    && matches!(
                        target,
                        Target::Apply
                            | Target::Discard
                            | Target::Reset
                            | Target::CombinePdf
                            | Target::Result(_)
                            | Target::More
                            | Target::About(_)
                            | Target::ChipMore
                    )
                {
                    let pad = 7.0;
                    let left = (r.x - pad).max(f.area.x + 4.0);
                    let right = (r.right() + pad).min(f.area.right() - 4.0);
                    r.x = left;
                    r.w = (right - left).max(r.w);
                }
                let pressed = self.press.is_some_and(|p| !p.scrubbing && p.target == Some(target));
                let fill = if pressed { color::PRESS_FILL } else { color::HOVER_FILL };
                scene.rect(Layer::Compartment, r, fill.fade(a), 6.0);
            }
            let mut o = Point::new(item.x, top + item.baseline + rise);
            if let Role::FileIcon(kind) = item.role {
                super::icons::draw_file(scene, kind, o, style.size, ink);
                continue;
            }
            if let Some(
                target @ (Target::Result(_)
                | Target::ResultMore
                | Target::Apply
                | Target::Discard
                | Target::Reset
                | Target::CombinePdf),
            ) = item.target
            {
                if target == Target::Result(crate::ui::ResultAction::UseResult) && !item.text.is_empty() {
                    let baseline = (o.y * scene.scale).round() / scene.scale;
                    let after = Point::new(o.x + text.measure(&item.text, &style) + super::icons::RESULT_GAP, baseline);
                    super::icons::draw(scene, target, after, style.size, ink);
                } else {
                    super::icons::draw(scene, target, o, style.size, ink);
                    if item.text.is_empty() {
                        continue;
                    }
                    o.x += super::icons::advance(style.size);
                }
            }
            match item.role {
                Role::Value(p) if self.edit.as_ref().is_some_and(|e| e.param == p) => {
                    let e = self.edit.as_ref().expect("checked");
                    let width = text.measure(&e.text[..e.caret], &style);
                    if e.select_all && width > 0. {
                        let r = Rect::new(o.x - 1., o.y - style.size * 0.9, width + 2., style.size * 1.2);
                        scene.rect(Layer::Compartment, r, color::PRIMARY_INK.fade(a * 0.20), 2.);
                    } else {
                        caret(scene, o.x + width, o.y, style.size, a);
                    }
                    text.draw(scene, Layer::Compartment, &e.text, &style, color::PRIMARY_INK.fade(a), o);
                }
                Role::Version => {
                    if copied < 1.0 {
                        text.draw(scene, Layer::Compartment, &item.text, &style, ink.fade(1.0 - copied), o);
                    }
                    if copied > 0.0 {
                        text.draw(scene, Layer::Compartment, COPIED, &faces.value, ink.fade(copied), o);
                    }
                }
                Role::Input => {
                    text.draw(scene, Layer::Compartment, &item.text, &style, ink, o);
                    if f.focus == Some(Stop::Input)
                        && let Some(filter) = &self.filter
                    {
                        let before = &filter.query()[..filter.caret()];
                        let cx = o.x + text.measure(before, &style);
                        caret(scene, cx, o.y, style.size, a);
                    }
                }
                _ if item.bracket => {
                    let open = text.measure("[", &style);
                    let word = text.measure(&item.text, &style);
                    text.draw(scene, Layer::Compartment, "[", &style, ink, o);
                    let wx = o.x + open - 1.0;
                    text.draw(scene, Layer::Compartment, &item.text, &style, ink, Point::new(wx, o.y));
                    text.draw(scene, Layer::Compartment, "]", &style, ink, Point::new(wx + word - 1.0, o.y));
                }
                _ => {
                    text.draw(scene, Layer::Compartment, &item.text, &style, ink, o);
                    if item.target == Some(Target::CopyError)
                        && self.hover == item.target
                        && let Some(r) = self.error_rect()
                    {
                        scene.hline(Layer::Compartment, r.x, r.right(), o.y + 3., ink, px);
                    }
                }
            }
        }
        // The scrub track: a 1 px hairline_3 under the value while scrubbing.
        if let Some(press) = self.press
            && press.scrubbing
            && let Some(Target::Value(v)) = press.target
            && let Some((_, r, base)) = self.layout.values.iter().find(|x| x.0 == v)
        {
            let y = top + base + 6.0;
            scene.hline(Layer::Compartment, r.x, r.right(), y, color::HAIRLINE_3, px);
        }
        if f.focus_visible
            && let Some(stop) = f.focus
            && let Some(r) = self.focus_rect(stop)
        {
            let y = top + r.bottom();
            scene.hline(Layer::Compartment, r.x, r.right(), y, color::PRIMARY_INK, px);
        }
        if let Some(mut menu) = self.layout.menu {
            menu.y += top;
            scene.shadow(Layer::Compartment, menu, 8., color::BLACK.fade(0.4));
            scene.rect(Layer::Compartment, menu, color::MATTE_FILL, 6.);
            scene.stroke_rect(Layer::Compartment, menu, color::HAIRLINE_3, px, 6.);
            for item in texts.iter().filter(|t| t.role == Role::MenuItem) {
                let Some(target) = item.target else {
                    text.draw(
                        scene,
                        Layer::Compartment,
                        &item.text,
                        faces.style(item.face),
                        self.ink(item, None),
                        Point::new(item.x, top + item.baseline),
                    );
                    continue;
                };
                let danger = target == Target::Result(crate::ui::ResultAction::Remove);
                let hot = self.hover == Some(target) || focused == Some(target) && f.focus_visible;
                let pressed = self.press.is_some_and(|p| !p.scrubbing && p.target == Some(target));
                if hot && let Some(mut r) = self.target_rect(target) {
                    r.y += top;
                    let fill = match (danger, pressed) {
                        (true, true) => color::DANGER_PRESS_FILL,
                        (true, false) => color::DANGER_FILL,
                        (false, true) => color::PRESS_FILL,
                        (false, false) => color::HOVER_FILL,
                    };
                    scene.rect(Layer::Compartment, r, fill, 6.);
                }
                let style = faces.style(item.face);
                let ink = if danger && (hot || pressed) { color::DANGER_INK } else { color::PRIMARY_INK };
                let mut o = Point::new(item.x, top + item.baseline);
                super::icons::draw(scene, target, o, style.size, ink);
                o.x += super::icons::advance(style.size);
                text.draw(scene, Layer::Compartment, &item.text, style, ink, o);
            }
        }
        self.layout.texts = texts;
        scene.pop_clip();
        self.draw_help(scene, text, &f);
    }

    /// Where the focus underline goes for `stop` (relative to the compartment top).
    fn focus_rect(&self, stop: Stop) -> Option<Rect> {
        match stop {
            Stop::Chips => {
                let i = *self.layout.chip_order.get(self.chip_focus)?;
                let r = self.target_rect(Target::Chip(i))?;
                Some(Rect::new(r.x + 7.0, r.y, (r.w - 14.0).max(1.0), r.h))
            }
            _ => self.stop_rect(stop),
        }
    }
}

/// A 1 px text caret at `x` on `baseline`.
fn caret(scene: &mut Scene, x: f32, baseline: f32, size: f32, alpha: f32) {
    let px = scene.hairline_px();
    let x = (x * scene.scale).round() / scene.scale;
    scene.vline(
        Layer::Compartment,
        x,
        baseline - size * 0.8,
        baseline + size * 0.2,
        color::PRIMARY_INK.fade(alpha),
        px,
    );
}
