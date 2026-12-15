//! Parameter explanations shared by pointer, keyboard and screen reader users.

use super::{DrawFrame, Panel, ParamValue, Scope, Setting, Stop, Target, controls, file, resize};
use crate::layout::{Point, Rect};
use crate::scene::{Layer, Scene};
use crate::text::TextSystem;
use crate::theme::{Family, TextStyle, color};

pub(crate) fn explanation(key: &str) -> Option<&'static str> {
    match key {
        "intensity" => Some("Lossless preserves detail. Balanced favors quality. Aggressive favors smaller files."),
        "max_size" => Some(
            "Enter any size (for example 5 MB or 500 KB), any percentage (1% to 100% of each original), or Off. Results may be larger. A target can reduce quality or dimensions even with Lossless.",
        ),
        "resize" => Some(
            "Percent scales both sides. Fit keeps the whole image inside the box. Crop fills the box by trimming the edges around the center.",
        ),
        "resize_percent" => Some(
            "Scales both dimensions. At 60%, a 1000 × 500 image becomes 600 × 300. Use Max size to target file size.",
        ),
        "resize_width" => {
            Some("Width of the box in pixels. Fit keeps the entire image inside it. Crop trims the edges to fill it.")
        }
        "resize_height" => {
            Some("Height of the box in pixels. Fit keeps the entire image inside it. Crop trims the edges to fill it.")
        }
        "smaller_only" => Some(
            "Keeps images at or below their original pixel dimensions. Percent stops at 100%. Crop keeps the requested shape but may produce a smaller image.",
        ),
        _ => None,
    }
}

impl Panel {
    pub(crate) fn setting_help(&self, p: usize) -> &'static str {
        let row = &self.rows[p];
        if self.header.svg() {
            if row.def.key == "format" {
                return "Auto and Keep optimize the vector file. PNG and GIF render a still image with the selected Resize settings.";
            }
            if row.def.key == "resize" {
                return "Choose PNG, GIF or PDF in Convert to resize this SVG. Fit keeps the whole image. Crop trims the edges to fill the box.";
            }
        }
        if row.def.key == "output" && matches!(self.scope(), Some(Scope::File(_))) {
            return if row.value == super::ParamValue::Enum(1) {
                "Apply to replace the original. Click to save a separate copy instead."
            } else {
                "Each export saves a new copy. Matching names are numbered. Click to switch to Overwrite."
            };
        }
        explanation(row.def.key).unwrap_or(row.def.help)
    }
    pub(crate) fn reset_help(&self) -> &'static str {
        match (&self.scope, self.overrides) {
            (Scope::File(_), false) => {
                "This file already uses the batch settings. Change a setting here to customize it."
            }
            (Scope::File(_), true) => {
                "Clear this file’s custom settings and use the batch settings. Apply your changes to save."
            }
            (Scope::SessionAll, false) => "This batch already uses the global defaults.",
            (Scope::SessionAll, true) => "Restore the global defaults for this batch. Keep group and file overrides.",
            (_, false) => "This group already uses the batch settings.",
            (_, true) => "Clear custom settings for this group. Keep individual file settings.",
        }
    }

    /// The same description goes to the pointer, keyboard and screen reader.
    /// Compute once per layout so hovering never inspects files or walks a batch.
    pub(crate) fn save_hint(&self) -> &str {
        &self.save_hint
    }

    pub(super) fn describe_save(&self, rows: &[Setting]) -> String {
        if self.pending().is_none() && self.rerun_label().is_none() {
            return String::new();
        }
        let row = |key: &str| rows.iter().find(|r| r.def.key == key);
        let count = self.pending().filter(|&n| n > 0).unwrap_or(match &self.scope {
            Scope::Selection { files, .. } => files.len() as u64,
            _ => 1,
        });
        let n = lighter_plugin_sdk::bytesize::format_count_grouped(count);
        let single = matches!(self.scope, Scope::File(_));
        if single && self.pending.is_some() && !self.header.pending_here && self.edit.is_none() {
            return if count == 1 {
                "Apply pending changes to another file".into()
            } else {
                format!("Apply to {n} files · This file stays unchanged")
            };
        }
        let plural = count > 1 && !single;
        let mut steps = Vec::new();
        if count > 1 {
            steps.push(if single { format!("Apply to {n} files · This file") } else { format!("{n} files") });
        }
        if self.header.has_document_plan || self.header.document_tab() {
            steps.push(self.documents.summary(rows));
        } else {
            let [start, end] = file::range(rows, 0);
            if start > 0 || end > 0 {
                let to = if end > 0 { file::clock(end, false) } else { "end".into() };
                steps.push(format!("Trim {}–{to}", file::clock(start, false)));
            }
            let destination = row("video_format").or_else(|| row("format"));
            if let Some(format) = destination {
                if format.mixed {
                    steps.push("Mixed formats".into());
                } else if controls::is_destination(format.def.key, format.value) {
                    steps.push(controls::row_display(format));
                } else if format.value == ParamValue::Enum(1) {
                    steps.push("Keep format".into());
                }
            }
            if let Some(video) = row("video_format").filter(|r| !r.mixed) {
                match video.value {
                    ParamValue::Enum(9) => steps.push("Silent".into()),
                    ParamValue::Enum(6..=8) => steps.push("Audio only".into()),
                    _ => {
                        if let Some(audio) = row("audio").filter(|r| !r.mixed && r.value != ParamValue::Enum(0)) {
                            let label = controls::row_display(audio);
                            steps.push(if audio.value == ParamValue::Enum(4) {
                                "Mute audio".into()
                            } else {
                                format!("Audio {label}")
                            });
                        }
                    }
                }
            }
            if let Some(size) = resize::save_hint(&self.header, rows) {
                steps.push(size);
            }
            if let Some(intensity) = row("intensity").filter(|r| !r.mixed) {
                steps.push(controls::row_display(intensity));
            }
            if let Some(size) = row("max_size").filter(|r| !r.mixed && !controls::is_unset(r.value)) {
                let target = controls::row_display(size);
                steps.push(if plural { format!("Target {target} each") } else { format!("Target {target}") });
            }
        }
        let output = row("output").filter(|_| !self.header.plan.copy);
        if output.is_some_and(|r| r.mixed) {
            steps.push("Some originals will be replaced".into());
        } else if output.is_some_and(|r| r.value == ParamValue::Enum(1)) {
            steps.push(if plural { "Replace originals" } else { "Replace original" }.into());
        } else {
            let action = if plural { "New copies" } else { "New copy" };
            steps.push(match &self.header.output_folder {
                Some(folder) => format!("{action} in {folder}"),
                None => action.into(),
            });
        }
        steps.join(" · ")
    }

    fn action_help(&self, target: Target) -> Option<(&str, Rect)> {
        let message = match target {
            Target::Reset => return Some((self.reset_help(), self.stop_rect(Stop::Reset)?)),
            Target::PlayTrim if self.playing_trim() => "Pause silent preview.",
            Target::PlayTrim => "Play the selected range without sound.",
            Target::FileTab(tab) => tab.help(),
            Target::Tool(tool) => tool.help(),
            Target::Resolution(i) => super::resize::PRESETS.get(i)?.help,
            Target::Apply => self.save_hint(),
            Target::Discard => "Discard pending changes and keep the last applied settings.",
            Target::ResultMore => "More file actions",
            Target::About(super::AboutItem::Formats) => {
                "Show or hide the input extensions supported by this installation, grouped by type."
            }
            Target::Result(super::ResultAction::UseResult) if self.saved_count() > 1 => {
                "Edit all saved files in Lighter."
            }
            Target::Result(super::ResultAction::UseResult) => "Edit this copy in Lighter.",
            Target::Result(action) => action.label(),
            _ => return None,
        };
        Some((message, self.target_rect(target)?))
    }

    pub(super) fn help_target(&self, f: &DrawFrame) -> Option<(&str, Rect)> {
        if self.header.more {
            return None;
        }
        let focus = f.focus.filter(|_| f.focus_visible);
        if self.press.is_none()
            && let Some(target) = self.focused_target(focus).or(self.hover)
            && (self.edit.is_none() || target == Target::Apply)
            && let Some((message, mut anchor)) = self.action_help(target)
        {
            anchor.y += f.area.y;
            return Some((message, anchor));
        }
        let p = match (self.edit.as_ref(), self.hover, focus) {
            (Some(edit), _, _) => edit.param,
            (_, _, Some(Stop::Param(p))) => p,
            (_, Some(Target::Value(p) | Target::Option(p, _)), _) => p,
            _ => return None,
        };
        if self.header.tab == super::FileTab::Convert && self.press.is_none() && self.edit.is_none() {
            let mut anchor = match self.hover {
                Some(target @ Target::Option(idx, _)) if idx == p => self.target_rect(target)?,
                _ => self.stop_rect(Stop::Param(p))?,
            };
            anchor.y += f.area.y;
            let message = self.setting_help(p);
            return (!message.is_empty()).then_some((message, anchor));
        }
        let (_, label) = self.layout.labels.iter().find(|(i, _)| *i == p)?;
        let (_, value, _) = self.layout.values.iter().find(|(i, _, _)| *i == p)?;
        let mut anchor = label.union(*value);
        anchor.y += f.area.y;
        let def = self.rows.get(p)?.def;
        // Keep the codec's warning visible while entering a trim. The video
        // controls explain both re-encoding and the omission of timed subtitles.
        if matches!(def.key, "trim_start" | "trim_end") {
            return Some((def.help, anchor));
        }
        if self.press.is_some() || self.edit.is_some() {
            return None;
        }
        let message = self.setting_help(p);
        (!message.is_empty()).then_some((message, anchor))
    }

    /// Draw over the slab, outside the panel clip, so the explanation leaves the
    /// control itself available even in the one-line filter layout.
    pub(super) fn draw_help(&self, scene: &mut Scene, text: &mut TextSystem, f: &DrawFrame) {
        let Some((message, anchor)) = self.help_target(f) else { return };
        draw_tip(scene, text, message, anchor, f.area, f.t, Layer::Compartment);
    }
}

pub(in crate::ui) fn draw_tip(
    scene: &mut Scene,
    text: &mut TextSystem,
    message: &str,
    anchor: Rect,
    area: Rect,
    scale: f32,
    layer: Layer,
) {
    let style = TextStyle::new(Family::Sans, 13.0, 400).scaled(scale);
    let (bounds, lines, step) = wrap(text, &style, message, anchor, area);
    scene.shadow(layer, bounds, 6.0, color::BLACK.fade(0.36));
    scene.rect(layer, bounds, color::MATTE_FILL, 5.0);
    scene.stroke_rect(layer, bounds, color::HAIRLINE_3, scene.hairline_px(), 5.0);
    let mut at = Point::new(bounds.x + PAD, bounds.y + PAD + style.size);
    for line in lines {
        text.draw(scene, layer, line, &style, color::PRIMARY_INK, at);
        at.y += step;
    }
}

const PAD: f32 = 10.0;
const GAP: f32 = 6.0;

fn wrap<'a>(
    text: &mut TextSystem,
    style: &TextStyle,
    message: &'a str,
    anchor: Rect,
    area: Rect,
) -> (Rect, Vec<&'a str>, f32) {
    let room = (area.w - 4.0 * PAD).clamp(1.0, 28.0 * style.size);
    let mut lines = Vec::new();
    let mut width = 0.0f32;
    let mut start = 0;
    let mut previous = 0;
    for end in message.match_indices(' ').map(|(i, _)| i).chain([message.len()]) {
        if previous > start && text.measure(&message[start..end], style) > room {
            lines.push(&message[start..previous]);
            start = previous + 1;
        }
        previous = end;
    }
    lines.push(&message[start..]);
    for line in &lines {
        width = width.max(text.measure(line, style));
    }
    let step = (style.size * 1.35).ceil();
    let h = lines.len() as f32 * step + 2.0 * PAD;
    let w = width + 2.0 * PAD;
    let x = (anchor.x - PAD).min(area.right() - w - PAD).max(area.x + PAD);
    let above = anchor.y - h - GAP;
    let below = anchor.bottom() + GAP;
    let y = if above < PAD && below + h + PAD <= area.bottom() { below } else { above.max(PAD) };
    (Rect::new(x, y, w, h), lines, step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_space_below_the_control_near_the_top() {
        let mut text = TextSystem::new();
        let area = Rect::new(0.0, 36.0, 480.0, 390.0);
        let anchor = Rect::new(20.0, 46.0, 140.0, 36.0);
        let style = TextStyle::new(Family::Sans, 13.0, 400);
        let (r, _, _) = wrap(&mut text, &style, explanation("intensity").unwrap(), anchor, area);
        assert_eq!(r.y, anchor.bottom() + GAP);
    }

    #[test]
    fn explanations_wrap_without_clipping_at_either_edge() {
        let mut text = TextSystem::new();
        for key in ["intensity", "max_size"] {
            let message = explanation(key).unwrap();
            for w in [320.0, 920.0] {
                let area = Rect::new(0.0, 600.0, w, 128.0);
                for x in [0.0, w - 2.0] {
                    for t in [1.0, 1.5, 2.0] {
                        let anchor = Rect::new(x, area.y + 54.0, 72.0, 38.0);
                        let style = TextStyle::new(Family::Sans, 13.0, 400).scaled(t);
                        let (bounds, lines, _) = wrap(&mut text, &style, message, anchor, area);
                        assert_eq!(lines.join(" "), message);
                        assert!(bounds.x >= 0.0 && bounds.right() <= w, "{bounds:?}");
                        assert_eq!(bounds.bottom(), anchor.y - GAP);
                    }
                }
            }
        }
    }
}
