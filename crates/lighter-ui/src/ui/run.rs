//! Batch controls share their symbols and actions with the selected file.
use super::{Focus, Hit, Ui, chrome, panel};
use crate::backend::{FileIndex, RunAction, RunState};
use crate::layout::{Point, Rect};
use crate::scene::{Layer, Scene};
use crate::theme::{Rgba, color};

#[derive(Clone, Copy)]
enum ToolbarHint {
    AddFiles,
    Batch(RunAction),
    RemoveSelected,
    GroupToggle,
}

impl ToolbarHint {
    fn text(self, ui: &Ui) -> &'static str {
        match self {
            ToolbarHint::AddFiles if cfg!(target_os = "macos") => "Add files · ⌘O",
            ToolbarHint::AddFiles => "Add files · Ctrl+O",
            ToolbarHint::Batch(action) => ui.batch_help(action),
            ToolbarHint::RemoveSelected => "Remove selected files from the batch. Files on disk stay unchanged.",
            ToolbarHint::GroupToggle => {
                if ui.grouped_tiles {
                    "Show flat grid without group sections."
                } else {
                    "Group files by type and show group filter chips."
                }
            }
        }
    }
}

pub(super) fn actions(state: Option<RunState>) -> &'static [RunAction] {
    use RunAction::*;
    match state {
        Some(RunState::Running | RunState::Queued) => &[Stop, Clear],
        Some(RunState::Paused | RunState::Ready | RunState::Stopped) => &[Start, Clear],
        Some(RunState::Finished) => &[Clear],
        None => &[],
    }
}

pub(super) fn help(action: RunAction, file: bool) -> &'static str {
    match (action, file) {
        (RunAction::Start, true) => "Start optimizing this file.",
        (RunAction::Start, false) => "Start pending or stopped files. Completed files stay unchanged.",
        (RunAction::Stop, true) => "Stop this file and keep it in the batch.",
        (RunAction::Stop, false) => "Stop all pending work and keep completed results.",
        (RunAction::Clear, true) => "Stop and remove this file from the batch. Files on disk stay unchanged.",
        (RunAction::Clear, false) => "Clear the batch and stop any remaining work. Files on disk stay unchanged.",
    }
}

/// A play or stop glyph, or a list with a cross for clearing.
pub(super) fn icon(scene: &mut Scene, layer: Layer, action: RunAction, center: Point, ink: Rgba) {
    let s = scene.scale;
    let snap = |v: f32| (v * s).round() / s;
    let x = snap(center.x);
    let y = snap(center.y);
    let mut block = |dx, dy, w, h| {
        let r = Rect::new(x + dx, y + dy, w, h).snapped(s);
        scene.rect(layer, r, ink, 0.7);
    };
    match action {
        RunAction::Stop => block(-5., -5., 10., 10.),
        RunAction::Start => {
            let left = Point::new(x - 4., y - 6.);
            let right = Point::new(x + 6., y);
            let bottom = Point::new(x - 4., y + 6.);
            for (a, b) in [(left, right), (right, bottom), (bottom, left)] {
                scene.line(layer, a, b, (1.6 * s).round(), ink);
            }
        }
        RunAction::Clear => {
            let line = (1.4 * s).round().max(1.);
            for (dy, len) in [(-5., 13.), (-1., 7.), (3., 5.)] {
                scene.hline(layer, x - 7., x - 7. + len, y + dy, ink, line);
            }
            for d in [-3., 3.] {
                scene.line(layer, Point::new(x + 4. - d, y), Point::new(x + 4. + d, y + 6.), line, ink);
            }
        }
    }
}

impl Ui {
    pub(super) fn has_pending_edits(&self) -> bool {
        self.panel.pending().is_some() || self.backend.has_pending_changes(&super::Scope::SessionAll)
    }

    pub(super) fn batch_help(&self, action: RunAction) -> &'static str {
        if action == RunAction::Start && self.has_pending_edits() {
            "Apply pending edits and start all waiting or stopped files."
        } else {
            help(action, false)
        }
    }

    pub(super) fn run_action(&mut self, action: RunAction, file: Option<FileIndex>) {
        if !actions(self.backend.run_state(file)).contains(&action) {
            return;
        }
        // The engine queue commits pending edits before releasing the waiting files.
        if action == RunAction::Start && file.is_none() {
            if !self.panel.finish_edit(&mut *self.backend) {
                return;
            }
            if self.backend.has_pending_changes(&super::Scope::SessionAll) {
                if self.panel.save_blocked() {
                    self.show_notice("Check the selected file's settings before starting.".into());
                    return;
                }
                if let Err(e) = self.backend.apply(super::Scope::SessionAll) {
                    self.report(Err(e));
                    return;
                }
            }
        }
        if action == RunAction::Clear && file.is_none() {
            let remaining = self.totals.files.saturating_sub(self.totals.finished);
            if remaining > 0
                || matches!(self.batch, Some(RunState::Running | RunState::Queued | RunState::Paused | RunState::Ready))
            {
                self.actions.push(super::UiAction::ConfirmClearBatch { remaining: remaining.max(1) });
                return;
            }
            self.selected.clear();
            self.selection_anchor = None;
            self.grouped_tiles = false;
            if let Some(p) = self.pointer {
                self.hit = self.hit_test_at(p);
            }
        }
        let result = self.backend.run_action(action, file);
        if result.is_ok() && action == RunAction::Clear {
            self.file_tip = None;
            self.press = None;
        }
        self.report(result);
        self.redraw = true;
        self.a11y_dirty = true;
    }

    pub(super) fn draw_batch(&mut self, scene: &mut Scene, bar: Rect) -> Rect {
        let params = self.hit_params();
        let mut caption = bar;
        let mut hint: Option<(ToolbarHint, Rect)> = None;
        for (item, rect) in chrome::toolbar_targets(self.size, params) {
            if cfg!(windows) {
                caption.x = rect.right() + 6.;
                caption.w = (bar.right() - caption.x).max(0.);
            } else {
                caption.w = (rect.x - bar.x - 6.).max(0.);
            }
            let center = rect.center();
            let s = scene.scale;
            let (focused, hover, pressed, danger, active, hint_kind) = match item {
                chrome::ToolbarItem::AddFiles => (
                    self.focus_visible && self.focus == Some(Focus::AddFiles),
                    self.hit == Hit::AddFiles,
                    self.press.is_some_and(|p| p.hit == Hit::AddFiles),
                    false,
                    false,
                    ToolbarHint::AddFiles,
                ),
                chrome::ToolbarItem::Batch(action) => (
                    self.focus_visible && self.focus == Some(Focus::Batch(action)),
                    self.hit == Hit::Batch(action),
                    self.press.is_some_and(|p| p.hit == Hit::Batch(action)),
                    action == RunAction::Clear,
                    false,
                    ToolbarHint::Batch(action),
                ),
                chrome::ToolbarItem::RemoveSelected => (
                    self.focus_visible && self.focus == Some(Focus::RemoveSelected),
                    self.hit == Hit::RemoveSelected,
                    self.press.is_some_and(|p| p.hit == Hit::RemoveSelected),
                    true,
                    false,
                    ToolbarHint::RemoveSelected,
                ),
                chrome::ToolbarItem::GroupToggle => (
                    self.focus_visible && self.focus == Some(Focus::GroupToggle),
                    self.hit == Hit::GroupToggle,
                    self.press.is_some_and(|p| p.hit == Hit::GroupToggle),
                    false,
                    self.grouped_tiles,
                    ToolbarHint::GroupToggle,
                ),
            };
            let ink = if danger && (hover || pressed || focused) { color::DANGER_INK } else { color::PRIMARY_INK };
            if hover || pressed || focused || active {
                let bg = Rect::new(center.x - 13., center.y - 13., 26., 26.);
                let fill = if danger && (hover || pressed || focused) {
                    if pressed { color::DANGER_PRESS_FILL } else { color::DANGER_FILL }
                } else if pressed {
                    color::PRESS_FILL
                } else {
                    color::HOVER_FILL
                };
                scene.rect(Layer::Chrome, bg, fill, 6.);
            }
            if (hover || pressed || focused) && self.press.is_none() && (focused || hint.is_none()) {
                hint = Some((hint_kind, rect));
            }
            let alpha = if hover || pressed || focused || active { 1. } else { 0.7 };
            match item {
                chrome::ToolbarItem::AddFiles => {
                    let line = (1.25 * s).round().max(1.);
                    let snap = |v: f32| ((v * s - line * 0.5).round() + line * 0.5) / s;
                    let point = |dx: f32, dy: f32| Point::new(snap(center.x + dx), snap(center.y + dy));
                    let path = [(0., 5.), (-8., 5.), (-8., -6.), (-3., -6.), (-1., -4.), (7., -4.), (7., 0.)];
                    for pair in path.windows(2) {
                        let [(x, y), (u, v)] = [pair[0], pair[1]];
                        scene.line(Layer::Chrome, point(x, y), point(u, v), line, ink.fade(alpha));
                    }
                    chrome::draw_plus(scene, Layer::Chrome, point(5., 4.), 7., ink.fade(alpha));
                }
                chrome::ToolbarItem::Batch(action) => icon(scene, Layer::Chrome, action, center, ink.fade(alpha)),
                chrome::ToolbarItem::RemoveSelected => {
                    let line = (1.4 * s).round().max(1.);
                    let snap = |v: f32| (v * s).round() / s;
                    let cx = snap(center.x);
                    let cy = snap(center.y);
                    scene.stroke_rect(
                        Layer::Chrome,
                        Rect::new(cx - 5.5, cy - 5.5, 11., 11.),
                        ink.fade(alpha),
                        line,
                        2.,
                    );
                    for d in [-2.8, 2.8] {
                        scene.line(
                            Layer::Chrome,
                            Point::new(cx - d, cy - 2.8),
                            Point::new(cx + d, cy + 2.8),
                            line,
                            ink.fade(alpha),
                        );
                    }
                }
                chrome::ToolbarItem::GroupToggle => {
                    let line = (1.4 * s).round().max(1.);
                    let snap = |v: f32| (v * s).round() / s;
                    let cx = snap(center.x);
                    let cy = snap(center.y);
                    let c = ink.fade(alpha);
                    for dy in [-5.5, 1.0] {
                        scene.stroke_rect(Layer::Chrome, Rect::new(cx - 6.0, cy + dy, 5.0, 4.5), c, line, 1.0);
                        scene.stroke_rect(Layer::Chrome, Rect::new(cx + 1.0, cy + dy, 5.0, 4.5), c, line, 1.0);
                    }
                }
            }
        }
        if let Some((kind, rect)) = hint {
            let area = Rect::new(0., 0., self.size.0, self.size.1);
            let message = kind.text(self);
            panel::help::draw_tip(scene, &mut self.text, message, rect, area, self.text_scale, Layer::Chrome);
        }
        caption
    }
}
