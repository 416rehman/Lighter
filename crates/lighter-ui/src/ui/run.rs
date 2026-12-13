//! Batch controls share their symbols and actions with the selected file.
use super::{Focus, Hit, Ui, chrome, panel};
use crate::backend::{FileIndex, RunAction, RunState};
use crate::layout::{Point, Rect};
use crate::scene::{Layer, Scene};
use crate::theme::{Rgba, color};

pub(super) const ALL: [RunAction; 4] = [RunAction::Pause, RunAction::Resume, RunAction::Stop, RunAction::Clear];

pub(super) fn actions(state: Option<RunState>) -> &'static [RunAction] {
    use RunAction::*;
    match state {
        Some(RunState::Running | RunState::Queued) => &[Pause, Stop, Clear],
        Some(RunState::Paused) => &[Resume, Stop, Clear],
        Some(RunState::Stopped | RunState::Finished) => &[Clear],
        None => &[],
    }
}

pub(super) fn help(action: RunAction, file: bool) -> &'static str {
    match (action, file) {
        (RunAction::Pause, true) => "Pause this file. Resuming restarts its optimization.",
        (RunAction::Pause, false) => "Pause all. Resuming restarts unfinished files.",
        (RunAction::Resume, true) => "Resume this file from the beginning.",
        (RunAction::Resume, false) => "Resume all paused files. Completed files stay unchanged.",
        (RunAction::Stop, true) => "Stop this file and keep it in the batch.",
        (RunAction::Stop, false) => "Stop all pending work and keep completed results.",
        (RunAction::Clear, true) => "Stop and remove this file from the batch. Files on disk stay unchanged.",
        (RunAction::Clear, false) => "Clear the batch and stop any remaining work. Files on disk stay unchanged.",
    }
}

/// A filled pause, play or stop glyph, or a list with a cross for clearing.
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
        RunAction::Pause => {
            block(-5., -6., 3., 12.);
            block(2., -6., 3., 12.);
        }
        RunAction::Stop => block(-5., -5., 10., 10.),
        RunAction::Resume => {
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
    pub(super) fn run_action(&mut self, action: RunAction, file: Option<FileIndex>) {
        if !actions(self.backend.run_state(file)).contains(&action) {
            return;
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
        let mut hint = None;
        for (action, rect) in chrome::batch_targets(self.size, params) {
            if cfg!(windows) {
                caption.x = rect.right() + 6.;
                caption.w = (bar.right() - caption.x).max(0.);
            } else {
                caption.w = (rect.x - bar.x - 6.).max(0.);
            }
            let focused = self.focus_visible && self.focus == Some(Focus::Batch(action));
            let hover = self.hit == Hit::Batch(action);
            let pressed = self.press.is_some_and(|p| p.hit == Hit::Batch(action));
            let center = rect.center();
            let ink = color::PRIMARY_INK;
            if hover || focused {
                let bg = Rect::new(center.x - 13., center.y - 13., 26., 26.);
                scene.rect(Layer::Chrome, bg, ink.fade(if pressed { 0.16 } else { 0.08 }), 5.);
                if self.press.is_none() && (focused || hint.is_none()) {
                    hint = Some((action, rect));
                }
            }
            icon(scene, Layer::Chrome, action, center, ink.fade(if hover || focused { 1. } else { 0.7 }));
        }
        if let Some((action, rect)) = hint {
            let area = Rect::new(0., 0., self.size.0, self.size.1);
            panel::help::draw_tip(
                scene,
                &mut self.text,
                help(action, false),
                rect,
                area,
                self.text_scale,
                Layer::Chrome,
            );
        }
        caption
    }
}
