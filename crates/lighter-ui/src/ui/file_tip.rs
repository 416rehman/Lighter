//! The source path, result and error details of the hovered file. One cached message, regardless of batch size.
use std::ops::Range;

use super::{FileIndex, Point, Rect, Scope, Ui, color, label};
use crate::cells::CellState;
use crate::scene::{Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{Family, TextStyle};

const PAD: f32 = 12.0;

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Browse,
    Tile(FileIndex, CellState),
    Row(FileIndex),
}

pub(super) struct FileTip {
    source: Source,
    message: String,
    error_start: usize,
    pub(super) show_at: f64,
    anchor: Point,
    painted: bool,
    width: f32,
    size: f32,
    lines: Vec<Range<usize>>,
    offset: usize,
    visible: usize,
    scroll: f64,
}

impl Ui {
    fn tip_source(&self, p: Point) -> Option<Source> {
        if self.loupe.is_some() || self.press.is_some() || self.drag.is_some() {
            return None;
        }
        if self.tier == crate::layout::Tier::Idle && !self.panel.is_open() && self.idle.over_browse(p) {
            return Some(Source::Browse);
        }
        if let Some(Scope::File(file)) = self.panel.scope()
            && let Some(local) = self.in_compartment(p)
            && self.panel.error_rect().is_some_and(|r| r.contains(local))
        {
            return Some(Source::Row(*file));
        }
        let file = if let Some(tile) = self.hovered_tile.and_then(|i| self.tiles.get(i)) {
            tile.index
        } else {
            let [file] = self.mosaic.hovered()?.files.as_slice() else { return None };
            *file
        };
        Some(Source::Tile(file, self.mirror.get(file)?.state()))
    }

    pub(super) fn sync_file_tip(&mut self) {
        let Some((anchor, source)) = self.pointer.and_then(|p| Some((p, self.tip_source(p)?))) else {
            self.file_tip = None;
            return;
        };
        if self.file_tip.as_ref().is_some_and(|tip| tip.source == source) {
            return;
        }
        let (message, error_start, delay) = match source {
            Source::Browse => {
                let key = if cfg!(target_os = "macos") { "Cmd+O" } else { "Ctrl+O" };
                (format!("Choose files ({key})"), usize::MAX, 0.8)
            }
            Source::Row(_) => (self.panel.error_text().unwrap_or_default().to_owned(), 0, 0.0),
            Source::Tile(file, _) => {
                let Some(info) = self.backend.file(file) else {
                    self.file_tip = None;
                    return;
                };
                let mut message = info.name;
                if let Some(dir) = info.path.as_deref().and_then(std::path::Path::parent) {
                    message.push_str(&format!("\n{}", lighter_core::paths::display_path(dir).display()));
                }
                if info.bytes_out.is_some()
                    && let Some(output) = self.backend.output_path(file)
                {
                    message
                        .push_str(&format!("\nResult · {}", output.file_name().unwrap_or_default().to_string_lossy()));
                }
                let error_start = message.len();
                if let Some(error) = info.error {
                    message.push('\n');
                    message.push_str(&error);
                }
                (message, error_start, 0.6)
            }
        };
        self.file_tip = (!message.is_empty()).then_some(FileTip {
            source,
            message,
            error_start,
            show_at: self.now + delay,
            anchor,
            painted: false,
            width: 0.0,
            size: 0.0,
            lines: Vec::new(),
            offset: 0,
            visible: 0,
            scroll: 0.0,
        });
    }

    pub fn scroll_file_controls(&mut self, lines: f64) -> bool {
        if self.scroll_file_tip(lines) {
            return true;
        }
        if self.pointer.is_some_and(|p| self.compartment_rect().is_some_and(|r| r.contains(p)))
            && self.panel.scroll_file(lines)
        {
            self.redraw = true;
            self.a11y_dirty = true;
            return true;
        }
        false
    }

    pub fn scroll_file_tip(&mut self, lines: f64) -> bool {
        let Some(tip) = self.file_tip.as_mut() else { return false };
        if tip.visible == 0 || tip.lines.len() <= tip.visible {
            return false;
        }
        tip.scroll -= lines * 3.0;
        let delta = tip.scroll.trunc() as isize;
        tip.scroll -= delta as f64;
        let offset = tip.offset.saturating_add_signed(delta).min(tip.lines.len().saturating_sub(tip.visible));
        self.redraw |= tip.offset != offset;
        tip.offset = offset;
        true
    }
}

impl FileTip {
    pub(super) fn needs_paint(&self) -> bool {
        !self.painted
    }

    pub(super) fn refers_to(&self, index: FileIndex) -> bool {
        match self.source {
            Source::Browse => false,
            Source::Tile(i, _) | Source::Row(i) => i == index,
        }
    }

    pub(super) fn in_panel(&self) -> bool {
        matches!(self.source, Source::Row(_))
    }

    pub(super) fn draw(&mut self, scene: &mut Scene, text: &mut TextSystem, area: Rect, t: f32) {
        let style = TextStyle::new(Family::Sans, 13.0, 400).scaled(t);
        let step = (style.size * 1.35).ceil();
        let room = (area.w - PAD * 4.0).min(style.size * 38.0);
        let rows = ((area.h - 3.0 * PAD) / step).floor() as usize;
        // A long log should leave the surrounding files visible. Hover the
        // selected file's error text to use the full height of the preview.
        let rows = if self.in_panel() { rows } else { rows.min(8) };
        self.painted = true;
        if room < 40.0 || rows < 1 {
            self.visible = 0;
            return;
        }
        if self.width != room || self.size != style.size {
            self.width = room;
            self.size = style.size;
            self.lines = wrap(text, &self.message, &style, room);
            self.offset = 0;
        }
        let hint = self.lines.len() > rows && rows > 1;
        self.visible = self.lines.len().min(rows - usize::from(hint));
        self.offset = self.offset.min(self.lines.len() - self.visible);
        let lines = &self.lines[self.offset..self.offset + self.visible];
        let h = 2.0 * PAD + step * (self.visible + usize::from(hint)) as f32;
        let w = if hint {
            room
        } else {
            lines.iter().map(|r| text.measure(&self.message[r.clone()], &style)).fold(0.0f32, f32::max)
        } + 2.0 * PAD;
        let anchor = self.anchor;
        let x = if self.in_panel() {
            anchor.x - w * 0.5
        } else if anchor.x + w + 20.0 <= area.right() {
            anchor.x + PAD
        } else {
            anchor.x - w - PAD
        };
        let y = if matches!(self.source, Source::Row(_)) {
            area.bottom() - h - 6.0
        } else if anchor.y + h + 28.0 <= area.bottom() {
            anchor.y + 18.0
        } else {
            anchor.y - h - PAD
        };
        let r = Rect::new(
            x.clamp(area.x + 6.0, (area.right() - w - 6.0).max(area.x + 6.0)),
            y.clamp(area.y + 6.0, (area.bottom() - h - 6.0).max(area.y + 6.0)),
            w,
            h,
        );
        let layer = Layer::Compartment;
        let border = if self.error_start < self.message.len() { label::WARNING.fade(0.42) } else { color::HAIRLINE_3 };
        scene.shadow(layer, r, 8.0, color::BLACK.fade(0.40));
        scene.rect(layer, r, color::MATTE_FILL, 6.0);
        scene.stroke_rect(layer, r, border, scene.hairline_px(), 6.0);
        let mut at = Point::new(r.x + PAD, r.y + PAD + style.size);
        for range in lines {
            let ink = if range.start >= self.error_start { label::WARNING } else { color::PRIMARY_INK };
            text.draw(scene, layer, &self.message[range.clone()], &style, ink, at);
            at.y += step;
        }
        if hint {
            let page = format!("Scroll · {}–{} / {}", self.offset + 1, self.offset + self.visible, self.lines.len());
            let caption = if text.measure(&page, &style) <= room { &page } else { "Scroll" };
            text.draw(scene, layer, caption, &style, color::PRIMARY_INK.fade(0.8), at);
        }
    }
}

/// Prefer a word boundary. Long filenames, URLs and unbroken text still fit.
/// Bound each shaping request, including the first probe on a very long line.
fn wrap(text: &mut TextSystem, message: &str, style: &TextStyle, width: f32) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < message.len() {
        let end = message.floor_char_boundary((start + 512).min(message.len()));
        let rest = &message[start..end];
        let part = rest.split_once('\n').map_or(rest, |(s, _)| s);
        let mut take = part.len();
        if text.measure(part, style) > width {
            let mut lo = 0;
            let mut hi = take;
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if text.measure(&part[..part.floor_char_boundary(mid)], style) <= width {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let fit = part.floor_char_boundary(lo).max(part.chars().next().unwrap().len_utf8());
            take = part[..fit].rfind(char::is_whitespace).filter(|&i| i > 0).unwrap_or(fit);
        }
        let stop = start + take;
        lines.push(start..stop);
        start = stop + usize::from(message.as_bytes().get(stop) == Some(&b'\n'));
        while matches!(message.as_bytes().get(start), Some(b' ' | b'\t')) {
            start += 1;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_paths_and_multiline_errors_remain_readable() {
        let mut text = TextSystem::new();
        let style = TextStyle::new(Family::Sans, 13.0, 400);
        let s = format!("Encoder failed\n{}\nFinal detail", "café文件🦊".repeat(44));
        let lines = wrap(&mut text, &s, &style, 190.0);
        assert!(lines.len() > 4);
        for range in &lines {
            assert!(text.measure(&s[range.clone()], &style) <= 190.0);
        }
        let joined: String = lines.iter().map(|r| &s[r.clone()]).collect();
        assert_eq!(joined, s.replace('\n', ""));
    }
}
