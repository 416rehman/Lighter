//! Held, full-colour comparison. File decoding never runs in a frame. The zoom, divider,
//! responsive fit, labels and clipping are shared by both renderers.

use std::sync::mpsc::TryRecvError;

use crate::measured::format_size;
use lighter_core::format::{format_result, format_ssim};

use super::compare::{Comparison, Job};
use super::{Focus, Key, Scope, Ui};
use crate::layout::loupe::{self, Fit, LoupeLabelForm, LoupeLabelWidths};
use crate::layout::{Point, Rect};
use crate::motion::{Fade, Spring, SpringParams};
use crate::scene::{Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{TextStyle, color, typo};

pub(super) struct Loupe {
    job: Option<Job>,
    comparison: Option<Comparison>,
    before: u64,
    after: u64,
    output_dimensions: Option<(u32, u32)>,
    touch: bool,
    held: bool,
    fade: Fade,
    fit: Spring,
    divider: Spring,
    anchor: Point,
    zoom: f64,
    pinch_base: f64,
    form: Option<LoupeLabelForm>,
}

impl Ui {
    pub(super) fn open_loupe(&mut self, touch: bool) -> bool {
        if self.loupe.as_ref().is_some_and(|l| l.held) {
            return true;
        }
        let focused = match self.focus {
            Some(Focus::Tile(i)) => Some(i),
            Some(
                Focus::Control(_)
                | Focus::Gear
                | Focus::AddFiles
                | Focus::GroupToggle
                | Focus::RemoveSelected
                | Focus::Panel(_)
                | Focus::Batch(_),
            ) if self.focus_visible && !touch => {
                return false;
            }
            _ => None,
        };
        let index = self
            .hovered_tile
            .or(focused)
            .and_then(|i| self.tiles.get(i).map(|t| t.index))
            .or_else(|| self.mosaic.hovered().filter(|h| h.files.len() == 1).map(|h| h.files[0]))
            .or_else(|| match self.panel.scope() {
                Some(Scope::File(f)) => Some(*f),
                _ => None,
            })
            .or_else(|| (self.file_count() == 1).then_some(0));
        let Some(index) = index else { return false };
        let Some(info) = self.backend.file(index).filter(|f| f.kind.is_visual()) else { return false };
        let Some(after) = info.bytes_out else {
            self.show_notice("Compare when compression finishes".into());
            return true;
        };
        let job = match Job::start(&*self.backend, index, &info, self.waker.clone()) {
            Ok(job) => job,
            Err(e) => {
                self.show_notice(e);
                return true;
            }
        };
        let center = self.content_rect().center();
        self.loupe = Some(Loupe {
            job: Some(job),
            comparison: None,
            before: info.bytes_in,
            after,
            output_dimensions: self.backend.output_dimensions(index),
            touch,
            held: true,
            fade: Fade::with_durations(0.0, 0.1, 0.1),
            fit: Spring::new(SpringParams::STRUCTURE, 0.0).with_precision(0.001),
            divider: Spring::new(SpringParams::DIRECT, self.pointer.unwrap_or(center).x),
            anchor: center,
            zoom: 1.0,
            pinch_base: 1.0,
            form: None,
        });
        self.redraw = true;
        true
    }

    pub fn close_loupe(&mut self) -> bool {
        let reduced = self.reduced();
        let Some(loupe) = &mut self.loupe else { return false };
        if !loupe.held {
            return false;
        }
        loupe.held = false;
        loupe.job = None;
        loupe.fade.set(0.0, self.now, reduced);
        self.redraw = true;
        true
    }

    pub(super) fn loupe_key(&mut self, key: Key, pressed: bool) -> bool {
        if !self.loupe.as_ref().is_some_and(|l| l.held) {
            return false;
        }
        match (key, pressed) {
            (Key::Space, false) | (Key::Escape, true) => self.close_loupe(),
            (Key::Space, true) => true,
            (Key::Left | Key::Right, true) if !self.mods.alt && !self.mods.command() => {
                let w = self.content_rect().w;
                let dx = if key == Key::Left { -0.02 * w } else { 0.02 * w };
                if let Some(l) = &mut self.loupe {
                    l.divider.set_target((l.divider.target() + dx).clamp(0.0, w));
                    self.redraw = true;
                }
                true
            }
            _ => false,
        }
    }

    pub(super) fn loupe_pointer(&mut self, p: Point) -> bool {
        if let Some(l) = &mut self.loupe
            && l.held
        {
            l.divider.set_target(p.x);
            self.redraw = true;
            return true;
        }
        false
    }

    pub fn zoom_loupe(&mut self, factor: f64) {
        let anchor = self.pointer.unwrap_or_else(|| self.content_rect().center());
        if let Some(l) = &mut self.loupe
            && l.held
            && factor.is_finite()
        {
            l.zoom = (l.zoom * factor).clamp(1.0, loupe::ZOOM_MAX);
            l.anchor = anchor;
            self.redraw = true;
        }
    }

    pub(super) fn pinch_loupe(&mut self, scale: f32, centroid: Point) {
        if let Some(l) = &mut self.loupe
            && l.held
        {
            l.zoom = (l.pinch_base * f64::from(scale)).clamp(1.0, loupe::ZOOM_MAX);
            l.anchor = centroid;
            l.divider.set_target(centroid.x);
            self.redraw = true;
        }
    }

    pub(super) fn touch_loupe(&mut self) {
        if let Some(l) = &mut self.loupe
            && l.touch
        {
            if !self.gestures.is_active() {
                self.close_loupe();
            } else {
                l.pinch_base = l.zoom;
            }
        }
    }

    pub(super) fn step_loupe(&mut self, dt: f32) {
        let reduced = self.reduced();
        let Some(l) = &mut self.loupe else { return };
        if let Some(job) = &l.job {
            match job.receiver.try_recv() {
                Ok(Ok(comparison)) => {
                    l.comparison = Some(comparison);
                    l.job = None;
                    l.fit.set_target(1.0);
                    l.fade.set(1.0, self.now, reduced);
                }
                Err(TryRecvError::Empty) => return,
                failed => {
                    let message = match failed {
                        Ok(Err(reason)) => reason,
                        _ => "Comparison interrupted".into(),
                    };
                    self.loupe = None;
                    self.show_notice(message);
                    return;
                }
            }
        }
        l.fit.step_with(dt, reduced);
        l.divider.step_with(dt, reduced);
        if !l.held && !l.fade.is_animating(self.now) {
            self.loupe = None;
            self.redraw = true;
        } else if let Some(notice) = &mut self.notice {
            notice.until = self.now + super::NOTICE_DURATION;
        }
    }
}

impl Loupe {
    pub(super) fn needs_frame(&self, now: f64) -> bool {
        self.fade.is_animating(now) || !self.fit.is_settled() || !self.divider.is_settled()
    }

    pub(super) fn draw(&mut self, scene: &mut Scene, text: &mut TextSystem, slab: Rect, t: f32, now: f64) {
        let Some(comparison) = &self.comparison else { return };
        let alpha = self.fade.value(now);
        if alpha <= 0.0 {
            return;
        }
        let original = &comparison.images[0];
        let size = (f64::from(original.width), f64::from(original.height));
        let output = &comparison.images[1];
        let output_size = (f64::from(output.width), f64::from(output.height));
        let viewport = (f64::from(slab.w), f64::from(slab.h));
        let fit = if loupe::loupe_fit(output_size, viewport) == Fit::Contain {
            Fit::Contain
        } else {
            loupe::loupe_fit(size, viewport)
        };
        let anchor = (f64::from(self.anchor.x), f64::from(self.anchor.y));
        let rect = |fit| loupe::image_rect(size, slab, fit, self.zoom, anchor);
        let image = rect(Fit::Cover).lerp(rect(fit), self.fit.value().clamp(0.0, 1.0));
        // Keep a center crop aligned with the same region of the original.
        let result = loupe::image_rect(output_size, image, Fit::Contain, 1., anchor);
        let d = loupe::divider(image, slab, self.divider.value());
        scene.push_clip(slab);
        scene.rect(Layer::Loupe, slab, color::CANVAS_BASE.fade(alpha), 0.0);
        let split = (d.x * scene.scale).round() / scene.scale;
        for (side, (x0, x1, bounds)) in [(slab.x, split, image), (split, slab.right(), result)].into_iter().enumerate()
        {
            scene.push_clip(Rect::new(x0, slab.y, (x1 - x0).max(0.0), slab.h));
            scene.color_image(side, &comparison.images[side], bounds, self.zoom > 2.0, alpha);
            scene.pop_clip();
        }
        let detail = match (comparison.score, self.output_dimensions) {
            (None, Some((w, h))) => format!("{w} × {h} px"),
            (score, _) => format_ssim(score),
        };
        let labels = Labels::new(self.before, self.after, detail);
        let boxes = labels.draw(scene, text, slab, t, &mut self.form, alpha);
        let ink = color::PRIMARY_INK.fade(alpha);
        let stroke = scene.hairline_px();
        for (y0, y1) in loupe::divider_segments(&d, true, &boxes) {
            scene.vline(Layer::Loupe, d.x, y0, y1, ink, stroke);
        }
        scene.ring(Layer::Loupe, Point::new(d.x, d.node_y), 5.5, stroke, ink);
        scene.pop_clip();
    }
}

struct Labels {
    words: [String; 6],
}

impl Labels {
    fn new(before: u64, after: u64, detail: String) -> Self {
        Self {
            words: [
                "ORIGINAL".into(),
                format_size(before),
                "LIGHTER".into(),
                format_size(after),
                format_result(before, after),
                detail,
            ],
        }
    }

    fn draw(
        &self,
        scene: &mut Scene,
        text: &mut TextSystem,
        slab: Rect,
        t: f32,
        form: &mut Option<LoupeLabelForm>,
        alpha: f32,
    ) -> [Rect; 2] {
        let mut scale = t;
        let style = |i: usize, scale: f32| -> TextStyle {
            if matches!(i, 0 | 2) { typo::LABEL.scaled(scale) } else { typo::META.scaled(scale) }
        };
        let measure = |text: &mut TextSystem, scale| -> [f32; 6] {
            std::array::from_fn(|i| text.measure(&self.words[i], &style(i, scale)))
        };
        let mut widths = measure(text, scale);
        let mut gap = 14.0 * scale;
        let combined = |w: &[f32; 6], g: f32| w[0].max(w[1]) + w[2].max(w[3] + g + w[4]).max(w[5]);
        if combined(&widths, gap) + 70.0 > slab.w {
            scale = (scale * (slab.w - 72.0) / combined(&widths, gap)).max(0.85);
            gap = 14.0 * scale;
            widths = measure(text, scale);
        }
        let width = |line: &[usize]| line.iter().map(|&i| widths[i]).sum::<f32>() + gap * (line.len() - 1) as f32;
        let metrics = LoupeLabelWidths {
            left: width(&[0, 1]).into(),
            right: width(&[2, 3, 4, 5]).into(),
            left_line: widths[0].max(widths[1]).into(),
            right_line: widths[2].max(width(&[3, 4, 5])).into(),
        };
        let next = loupe::loupe_label_form(slab.w.into(), &metrics, *form);
        *form = Some(next);
        let rows: [&[&[usize]]; 2] = match next {
            LoupeLabelForm::Inline => [&[&[0, 1]], &[&[2, 3, 4, 5]]],
            LoupeLabelForm::TwoLines => [&[&[0], &[1]], &[&[2], &[3, 4, 5]]],
            LoupeLabelForm::ThreeLines => [&[&[0], &[1]], &[&[2], &[3, 4], &[5]]],
        };
        std::array::from_fn(|side| {
            let mut bounds = None::<Rect>;
            for (line, words) in rows[side].iter().rev().enumerate() {
                let y = slab.bottom() - 20.0 - scale * (2.0 + 18.0 * line as f32);
                let w = width(words);
                let mut x = if side == 0 { 20.0 } else { slab.right() - 20.0 - w };
                let rect = Rect::new(x, y - 12.0 * scale, w, 15.0 * scale);
                bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
                for &i in *words {
                    let ink = if i == 4 && self.words[i].starts_with('−') {
                        color::SAVINGS_ACCENT
                    } else {
                        color::PRIMARY_INK
                    };
                    let style = style(i, scale);
                    for (dy, color) in [(1.0, color::BLACK.fade(0.75)), (0.0, ink)] {
                        text.draw(
                            scene,
                            Layer::Loupe,
                            &self.words[i],
                            &style,
                            color.fade(alpha),
                            Point::new(x, y + dy),
                        );
                    }
                    x += widths[i] + gap;
                }
            }
            bounds.unwrap_or_default()
        })
    }
}
