//! One status line for the whole session. Only format on state changes, independent of N.
use super::{Point, Rect, TextSystem, Totals, color, typo};
use crate::backend::RunState;
use crate::cells::{CellMirror, Outcome};
use crate::measured::format_size;
use crate::scene::{Layer, Scene};
use lighter_plugin_sdk::bytesize::format_count_grouped;

#[derive(Default)]
pub(super) struct Caption {
    state: (Totals, Option<u8>, Option<RunState>, u64, bool),
    started: Option<f64>,
    label: String,
    short: String,
}

pub(super) fn show_pending(t: Totals, state: Option<RunState>) -> bool {
    !t.discovering
        && t.failed == 0
        && t.files > 0
        && (t.finished >= t.files || (t.files == 1 && matches!(state, Some(RunState::Ready | RunState::Stopped))))
}

impl Caption {
    pub(super) fn update(&mut self, t: Totals, cells: &CellMirror, now: f64, batch: Option<RunState>, pending: bool) {
        let single = if t.files == 1
            && let Some(Outcome::Running { progress }) = cells.get(0).map(|c| c.outcome())
        {
            Some(progress.min(100))
        } else {
            None
        };
        let counts = cells.counts();
        let state = batch.or_else(|| (counts.queued + counts.active > 0).then_some(RunState::Running));
        // Long video jobs can spend minutes on one whole percent. Time the active
        // job only, without estimating its progress or allocating per-file timers.
        let elapsed = if single.is_some() {
            (now - *self.started.get_or_insert(now)) as u64
        } else {
            self.started = None;
            0
        };
        let key = (t, single, state, elapsed, pending);
        if self.state == key {
            return;
        }
        self.state = key;
        let n = format_count_grouped(t.files);
        let noun = if t.files == 1 { "file" } else { "files" };
        let done = t.finished.min(t.files);
        (self.label, self.short) = if pending && show_pending(t, state) {
            ("Unsaved changes".into(), "Unsaved".into())
        } else if matches!(state, Some(RunState::Paused | RunState::Stopped)) {
            let status = if state == Some(RunState::Paused) { "Paused" } else { "Stopped" };
            (format!("{status} · {} of {n} finished", format_count_grouped(done)), status.into())
        } else if t.discovering {
            (format!("Scanning · {n} {noun}"), "Scanning".into())
        } else if t.files == 0 {
            (String::new(), String::new())
        } else if state == Some(RunState::Ready) && done < t.files {
            let remaining = format_count_grouped(t.files - done);
            let ready = if done == 0 {
                format!("Ready · {n} {noun}")
            } else {
                format!("{remaining} ready · {} done", format_count_grouped(done))
            };
            (ready, "Ready".into())
        } else if done < t.files {
            let phase = match state {
                Some(RunState::Queued) => "Queued",
                Some(_) => "Optimizing",
                None => "Stopped",
            };
            if let Some(progress) = single {
                let base = format!("{phase} · {progress}%");
                if elapsed >= 2 {
                    let time = if elapsed >= 3600 {
                        format!("{}:{:02}:{:02}", elapsed / 3600, elapsed / 60 % 60, elapsed % 60)
                    } else {
                        format!("{}:{:02}", elapsed / 60, elapsed % 60)
                    };
                    (format!("{base} · {time} elapsed"), format!("{progress}% · {time}"))
                } else {
                    (base, format!("{progress}%"))
                }
            } else {
                let pct = 100 * done / t.files;
                (format!("{phase} · {} of {n} · {pct}%", format_count_grouped(done)), format!("{phase} · {pct}%"))
            }
        } else if t.failed > 0 {
            let failed = format!("{} failed", format_count_grouped(t.failed));
            (format!("{n} {noun} · {failed}"), failed)
        } else {
            let saved = t.bytes_in.saturating_sub(t.bytes_out);
            let mut label = if t.files == 1 { "Done".to_owned() } else { format!("Done · {n} {noun}") };
            if t.bytes_out > t.bytes_in {
                label.push_str(&format!(" · {} larger", format_size(t.bytes_out - t.bytes_in)));
            } else if saved > 0 {
                label.push_str(&format!(" · {} saved", format_size(saved)));
            } else if counts.settled == t.files {
                label.push_str(" · Unchanged");
            }
            (label, "Done".into())
        };
        if t.files > 0 && t.skipped > 0 {
            self.label.push_str(&format!(" · {} skipped", format_count_grouped(t.skipped)));
        }
    }

    pub(super) fn draw(&self, scene: &mut Scene, text: &mut TextSystem, bar: Rect, width: f32, scale: f32) {
        if self.label.is_empty() || bar.w <= 0.0 {
            return;
        }
        let style = typo::BODY.scaled(13.0 / 15.0 * scale.min(1.5));
        for label in [&self.label, &self.short] {
            let w = text.measure(label, &style);
            if w <= bar.w {
                let x = ((width - w) * 0.5).clamp(bar.x, (bar.right() - w).max(bar.x));
                let origin = Point::new(x, bar.center().y + style.size * 0.35);
                text.draw(scene, Layer::Chrome, label, &style, color::PRIMARY_INK.fade(0.78), origin);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cells::{Cell, CellState};

    #[test]
    fn caption_uses_totals_and_handles_enlarged_outputs() {
        let mut caption = Caption::default();
        let mut cells = CellMirror::new();
        let mut t = Totals { files: 1, bytes_in: 1000, bytes_out: 1100, finished: 1, ..Totals::default() };
        caption.update(t, &cells, 0., None, false);
        assert!(caption.label.contains("larger"));
        caption.update(t, &cells, 0., None, true);
        assert_eq!(caption.label, "Unsaved changes");
        caption.update(t, &cells, 0., None, false);
        assert!(caption.label.starts_with("Done"));
        t.files = 1_000_000;
        t.finished = 350_000;
        t.discovering = true;
        caption.update(t, &cells, 0., None, false);
        assert!(caption.label.starts_with("Scanning"));
        t.discovering = false;
        cells.apply(crate::cells::CellUpdate { index: 0, packed: Cell::pack(0, CellState::Active, false, 58, 0, 0).0 });
        caption.update(t, &cells, 0., None, false);
        assert_eq!(caption.label, "Optimizing · 350,000 of 1,000,000 · 35%");
        t.files = 1;
        t.finished = 0;
        caption.update(t, &cells, 1., None, false);
        assert_eq!(caption.label, "Optimizing · 58%");
        caption.update(t, &cells, 5., Some(RunState::Paused), false);
        assert_eq!(caption.short, "Paused");
        caption.update(t, &cells, 7., Some(RunState::Stopped), false);
        assert_eq!(caption.short, "Stopped");
        for state in [RunState::Stopped, RunState::Ready] {
            caption.update(t, &cells, 7., Some(state), true);
            assert_eq!(caption.label, "Unsaved changes");
        }
    }

    #[test]
    fn elapsed_time_tracks_one_active_run_without_advancing_progress() {
        let mut caption = Caption::default();
        let mut cells = CellMirror::new();
        let t = Totals { files: 1, ..Totals::default() };
        let mut step = |time, state, progress| {
            let packed = Cell::pack(0, state, false, progress, 0, 0).0;
            cells.apply(crate::cells::CellUpdate { index: 0, packed });
            caption.update(t, &cells, time, None, false);
            caption.label.clone()
        };
        assert_eq!(step(10., CellState::Active, 2), "Optimizing · 2%");
        assert_eq!(step(75., CellState::Active, 2), "Optimizing · 2% · 1:05 elapsed");
        assert_eq!(step(3680., CellState::Active, 3), "Optimizing · 3% · 1:01:10 elapsed");
        assert!(!step(3690., CellState::Done, 50).contains("elapsed"));
        assert_eq!(step(3700., CellState::Active, 1), "Optimizing · 1%");
    }
}
