//! Selected-file masthead. The name is always the input. Disk actions are drawn only for
//! paths the backend can actually resolve, including unchanged and replaced originals.

use super::*;
use crate::backend::RunState;
use crate::measured::format_size;
use crate::ui::ResultAction;

impl Builder {
    pub(super) fn result_row(&mut self, m: &mut Measure<'_>, header: &Header, top: f32) -> f32 {
        let mut y = top;
        if let Some(file) = &header.file {
            y += self.file_summary(m, file, header, top);
        }
        if let Some(error) = header.visible_error() {
            let face = Face::Value;
            let size = self.size(face);
            let height = 12. + self.min.max(size * 1.25 + 8.);
            let baseline = y + height / 2. + size * 0.36;
            let first = error.lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or("Unknown error");
            // Bound shaping work. Copy and accessibility retain the full diagnostic.
            let short: String = first.chars().take(512).collect();
            let summary = m.end(&format!("Failed · {short}"), face, self.wc);
            let rect = text_box(PAD, m.w(&summary, face), baseline, size, self.min);
            self.push(summary, face, PAD, baseline, Ink::Warning, Role::Plain, Some(Target::CopyError), false, 0);
            self.out.hits.push((Target::CopyError, rect));
            self.out.stops.push((Stop::CopyError, rect));
            y += height;
        }
        if y > top {
            self.out.rules.push(([PAD, PAD + self.wc, y], false));
        }
        y - top
    }

    fn file_summary(&mut self, m: &mut Measure<'_>, file: &FileSummary, h: &Header, top: f32) -> f32 {
        let right = PAD + self.wc;
        let primary = h.result.as_ref().or(h.original.as_ref());
        let actions = primary.map(FileResult::actions);
        let open = actions.map_or("", |a| a[0].label());
        let button = self.size(Face::Value);
        let name_size = self.size(Face::FileName);
        let detail = self.size(Face::FileDetail);
        let hit = self.min.max(38.).max(icons::size(button) + 6.);
        let full_open = icons::advance(button) + m.w(open, Face::Value);
        let icon_w = icons::size(name_size) + 24.;
        let full = self.wc >= icon_w + 25. * detail + full_open + 2. * hit + 66.;
        let gap = if full { 16. } else { 3. };
        let open_w = if full { full_open } else { hit };
        let buttons = if primary.is_some() { open_w + 2. * (hit + gap) } else { 0. };
        let small = self.wc - buttons < icon_w + 10. * name_size;
        let icon_face = if small { Face::FileDetail } else { Face::FileName };
        let icon = self.size(icon_face);
        let inset = if small { icons::size(icon) + 10. } else { icon_w };
        let left = if self.wc - buttons >= inset + 2. * name_size { PAD + inset } else { PAD };
        let room = right - left - buttons - 8.;
        let stacked = !full && primary.is_some();
        let name_h = (1.3 * name_size).max(if stacked { self.min } else { 0. });
        let detail_h = 1.35 * detail;
        let height = (name_h + detail_h + if stacked { 16. } else { 28. }).max(72.);
        let center = top + height * 0.5;
        let name_center = center - detail_h * 0.5 - 1.;
        let action_center = if stacked { name_center } else { center };
        if left > PAD {
            self.push(
                String::new(),
                icon_face,
                PAD + if small { 0. } else { 6. },
                action_center + icon * 0.36,
                Ink::Primary,
                Role::FileIcon(file.kind),
                None,
                false,
                0,
            );
        }
        // A pending format change must never relabel an earlier export.
        let saved = h.result.as_ref().filter(|r| !r.original && h.original.is_some());
        let plus = icons::plus_target(detail, self.min);
        let show_name = saved.is_some() && room > 16. * detail + plus;
        let max_name = if show_name {
            room * 0.5
        } else if saved.is_some() {
            room - plus - 6.
        } else {
            room
        };
        let name = m.middle(&file.name, Face::FileName, max_name.max(0.));
        if let Some(result) = saved {
            let face = Face::FileDetail;
            let base = name_center + detail * 0.36;
            let mut x = left + m.w(&name, Face::FileName) + 6.;
            let (output, width) = if show_name {
                let arrow = "→";
                self.push(arrow.into(), face, x + 6., base, Ink::Detail, Role::Plain, None, false, 0);
                x += m.w(arrow, face) + 14.;
                let label = if result.count > 1 { format!("{} files", result.count) } else { result.name.clone() };
                let output = m.middle(&label, face, left + room - x - plus);
                let width = m.w(&output, face) + icons::result_advance(detail);
                (output, width)
            } else {
                (String::new(), plus)
            };
            let action = ResultAction::UseResult;
            self.button(output, face, x, width, base, true, Target::Result(action), Stop::Result(action), 0);
        }
        self.push(
            name,
            Face::FileName,
            left,
            name_center + name_size * 0.36,
            Ink::Primary,
            Role::Plain,
            None,
            false,
            0,
        );

        let x = if stacked { PAD } else { left };
        let available = if stacked { self.wc } else { room };
        let detail_center = center + name_h * 0.5 + 2.;
        let lines = self.file_sizes(m, file, h.result.as_ref(), Rect::new(x, detail_center, available, detail_h));
        let end = top + height + (lines - 1.) * detail_h;
        if let Some([open_action, reveal, _]) = actions {
            let y = action_center + button * 0.36;
            let label = if full { open } else { "" };
            self.button(
                label.to_owned(),
                Face::Value,
                right - buttons,
                open_w,
                y,
                true,
                Target::Result(open_action),
                Stop::Result(open_action),
                0,
            );
            self.button(
                String::new(),
                Face::Value,
                right - 2. * hit - gap,
                hit,
                y,
                true,
                Target::Result(reveal),
                Stop::Result(reveal),
                0,
            );
            self.button(String::new(), Face::Value, right - hit, hit, y, true, Target::ResultMore, Stop::ResultMore, 0);
        }
        end - top
    }

    /// Keep completion and file sizes readable at high text zoom by wrapping detail runs.
    fn file_sizes(&mut self, m: &mut Measure<'_>, file: &FileSummary, result: Option<&FileResult>, row: Rect) -> f32 {
        let face = Face::FileDetail;
        let size = self.size(face);
        let mut base = row.y + size * 0.36;
        let input = format_size(file.bytes_in);
        let Some(output) = file.bytes_out else {
            let phase = match file.state {
                Some(RunState::Running) => "Processing…",
                Some(RunState::Queued) => "Queued",
                Some(RunState::Ready) => "Ready",
                Some(RunState::Paused) => "Paused",
                Some(RunState::Stopped) => "Stopped",
                _ => "Original",
            };
            self.push(
                m.end(&format!("{phase} · {input}"), face, row.w),
                face,
                row.x,
                base,
                Ink::Detail,
                Role::Plain,
                None,
                false,
                0,
            );
            return 1.;
        };
        let output_size = format_size(output);
        if result.is_some_and(|r| r.original) {
            let text = format!("Done · Unchanged   {input}");
            self.push(m.end(&text, face, row.w), face, row.x, base, Ink::Detail, Role::Plain, None, false, 0);
            return 1.;
        }
        let (change, ink) = if file.bytes_in == 0 || file.bytes_in == output {
            (String::new(), Ink::Detail)
        } else {
            let pct = crate::measured::change_percent(file.bytes_in, output);
            if output < file.bytes_in {
                (format!("{pct}% smaller"), Ink::Saved)
            } else {
                (format!("{pct}% larger"), Ink::Detail)
            }
        };
        let status = match result {
            Some(r) if r.count > 1 => format!("Saved {} files", r.count),
            Some(r) => match std::path::Path::new(&r.name).extension().and_then(|s| s.to_str()) {
                Some(ext) if ext.eq_ignore_ascii_case("jpg") => "Saved JPEG".into(),
                Some(ext) if !ext.is_empty() && ext.len() <= 8 => format!("Saved {}", ext.to_ascii_uppercase()),
                _ => "Saved".into(),
            },
            None => "Done".into(),
        };
        let gap = size;
        let dims = file.saved_size.map_or_else(String::new, |(w, h)| format!("{w} × {h} px"));
        let mut x = row.x;
        let mut lines = 1.;
        let notice = result.and_then(|r| r.size.split_once(" · ")).map_or("", |(_, note)| note);
        for (value, ink, before) in [
            (status, Ink::Primary, 0.),
            (format!("{input} →"), Ink::Detail, gap),
            (output_size, Ink::Primary, 5.),
            (change, ink, gap),
            (dims, Ink::Detail, gap),
            (notice.to_owned(), Ink::Detail, gap),
        ] {
            if value.is_empty() {
                continue;
            }
            let width = m.w(&value, face);
            if x > row.x && x + before + width > row.right() {
                x = row.x;
                base += row.h;
                lines += 1.;
            } else {
                x += before;
            }
            let text = m.end(&value, face, row.w);
            self.push(text, face, x, base, ink, Role::Plain, None, false, 0);
            x += width;
        }
        lines
    }

    /// Added after all ordinary controls so reverse-order hit testing prioritizes the popup.
    pub(super) fn file_menu(&mut self, m: &mut Measure<'_>, h: &Header, visible_h: Option<f32>) {
        let Some((_, anchor)) = self.out.hits.iter().find(|(t, _)| *t == Target::ResultMore) else { return };
        let Some(primary) = h.result.as_ref().or(h.original.as_ref()) else { return };
        let mut actions = vec![primary.actions()[2]];
        if h.result.is_some() && h.original.is_some() {
            actions.extend(ResultAction::ORIGINAL);
        }
        if h.rerun_label.is_some() {
            actions.push(ResultAction::Rerun);
        }
        actions.push(ResultAction::Remove);
        let available = visible_h.unwrap_or(self.out.height);
        let face = if self.size(Face::FileDetail) * 14. + 34. <= self.wc { Face::FileDetail } else { Face::LabelCase };
        let size = self.size(face);
        let icon = icons::advance(size);
        let max_label = actions.iter().map(|a| m.w(a.label(), face)).fold(0., f32::max);
        let count = actions.len();
        let min_row = self.min.max(size * 1.25);
        let two_cols =
            count > 2 && available < (count as f32 * min_row + anchor.bottom() + 14.) && self.wc > 2. * (icon + 84.);
        let columns = if two_cols { 2 } else { 1 };
        let rows = count.div_ceil(columns) as f32;
        let show_name = !primary.original && available >= anchor.bottom() + 14. + min_row * rows + size * 1.6;
        let name_h = if show_name { size * 1.6 } else { 0. };
        let row_h = ((available - anchor.bottom() - name_h - 14.) / rows).clamp(min_row, min_row.max(34.));
        let w = (columns as f32 * (icon + max_label + 22.) + 8.).min(self.wc);
        let height = row_h * rows + name_h + 8.;
        let left = PAD + self.wc - w;
        let top = (anchor.bottom() + 4.).min(available - height - 2.).max(0.);
        self.out.menu = Some(Rect::new(left, top, w, height));
        if show_name {
            let name = m.middle(&primary.name, face, w - 26.);
            self.push(
                name,
                face,
                left + 13.,
                top + 4. + name_h * 0.5 + size * 0.36,
                Ink::Detail,
                Role::MenuItem,
                None,
                false,
                0,
            );
        }
        let cell = (w - 8.) / columns as f32;
        for (i, action) in actions.into_iter().enumerate() {
            let x = left + 4. + cell * (i % columns) as f32;
            let y = top + 4. + name_h + row_h * (i / columns) as f32;
            let rect = Rect::new(x, y, cell, row_h);
            let target = Target::Result(action);
            let label = m.end(action.label(), face, (cell - icon - 18.).max(0.));
            self.push(
                label,
                face,
                x + 9.,
                rect.center().y + 0.36 * size,
                Ink::Primary,
                Role::MenuItem,
                Some(target),
                false,
                0,
            );
            self.out.hits.push((target, rect));
            self.out.stops.push((Stop::Result(action), rect));
        }
    }
}
