//! A single selected file, with shared output controls below each category.
use super::*;
use crate::ui::panel::file::{clock, range};
use crate::ui::panel::resize;
use lighter_plugin_sdk::ParamValue;

impl Builder {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn file_block(
        &mut self,
        m: &mut Measure<'_>,
        input: &Input<'_>,
        h: &Header,
        mut cols: Vec<Column>,
        overrides: bool,
        pending: Option<u64>,
        status: Option<&str>,
        top: f32,
    ) {
        let rows = match input.what {
            What::Scope { rows, .. } | What::Filter { rows, .. } | What::Global { rows, .. } => rows,
        };
        let top = self.selection_tabs(m, h, top);
        let y = self.file_tabs(m, h, &cols, top);
        let output = cols.iter().position(|c| c.key == "output").map(|i| cols.remove(i)).filter(|_| !h.plan.copy);
        let y = if h.plan.lines.is_empty() { y } else { self.plan_controls(m, h, y) };
        if h.document_tab() {
            let footer = self.file_footer(m, h, output, overrides, pending, y);
            self.out.height = y + footer;
            self.out.h_min = self.out.height;
            if let Some(visible) = input.visible_h.filter(|&v| v < self.out.height && v > 70.) {
                self.file_pages(m, visible, input.page);
            }
            return;
        }
        if h.plan.image {
            cols.retain(|c| c.key != "streams");
        }
        if !h.allow_file_tabs {
            cols.retain(|c| !matches!(c.key, "trim_start" | "trim_end"));
        }
        cols.retain(|c| FileTab::for_key(c.key) == Some(h.tab));
        let y = if h.tab == FileTab::Resize { self.resolutions(m, h, rows, y) } else { y };
        let (dl, dv) = self.growth;
        let row = ROW + dl + dv;
        let (height, min) = if h.tab == FileTab::Convert && !cols.is_empty() {
            let height = self.destinations(m, &cols, rows, y, h.svg());
            (height, row + 19.)
        } else if h.tab == FileTab::Trim {
            let height = self.trim_row(m, h, &mut cols, rows, y);
            (height, height)
        } else {
            let sw = ScopeWidths {
                scope: plan::Scope::File,
                header: 0.,
                apply: None,
                params: widths(&cols[..primary_count(&cols)]),
            };
            let mut lay = plan::rung_layout(&sw, f64::from(self.wc), input.rung);
            arrange_groups(&mut lay, &cols, self.wc);
            self.out.rung = Some(lay.rung);
            if let Some(message) = status {
                let message = m.end(message, Face::Value, self.wc);
                self.push(message, Face::Value, PAD, y + 42. + dl + dv, Ink::Muted, Role::Plain, None, false, 1);
            }
            self.rows(m, input, &cols, &lay, y, PAD + self.wc, false);
            (lay.rows.len().max(1) as f32 * row + 19., row + 19.)
        };
        let footer = self.file_footer(m, h, output, overrides, pending, y + height);
        self.out.height = y + height + footer;
        self.out.h_min = y + min + footer;
        if let Some(visible) = input.visible_h.filter(|&v| v < self.out.height && v > 70.) {
            self.file_pages(m, visible, input.page);
        }
    }

    /// Keep the full height as the grow target. Only the visible page contributes
    /// hit targets or focus stops in a short, snapped or maximized window.
    pub(super) fn file_pages(&mut self, m: &mut Measure<'_>, visible: f32, page: usize) {
        let bar = self.min.max(self.size(Face::LabelCase) * 1.5) + 6.;
        let bottom = visible - bar;
        let overlap = (64. * self.t).min(bottom * 0.55);
        let last = self.out.height - bottom;
        let pages = (last / (bottom - overlap).max(1.)).ceil() as usize + 1;
        self.out.file_pages = pages;
        let page = page % pages;
        let offset = last * page as f32 / (pages - 1) as f32;
        let shift = |r: &mut Rect| {
            r.y -= offset;
            r.y >= -0.5 && r.bottom() <= bottom + 0.5
        };
        self.out.texts.retain_mut(|item| {
            item.baseline -= offset;
            let size = m.faces.style(item.face).size;
            item.baseline >= size * 0.8 && item.baseline + size * 0.23 <= bottom
        });
        self.out.stops.retain_mut(|(_, r)| shift(r));
        self.out.hits.retain_mut(|(_, r)| shift(r));
        self.out.labels.retain_mut(|(_, r)| shift(r));
        self.out.values.retain_mut(|(_, r, y)| {
            *y -= offset;
            shift(r)
        });
        self.out.rules.retain_mut(|(r, _)| {
            r[2] -= offset;
            (0.0..bottom).contains(&r[2])
        });
        self.out.separators.retain_mut(|s| {
            s[1] -= offset;
            s[2] -= offset;
            s[1] >= 0. && s[2] < bottom
        });
        self.out.tab_line.take_if(|r| !shift(r));
        self.out.timeline.take_if(|r| !shift(r));
        let (full, short) = if page + 1 == pages { ("Back to top", "Top") } else { ("More settings", "More") };
        let caption = |name: &str| format!("{name}  ·  {}/{}", page + 1, pages);
        let mut label = caption(full);
        if m.w(&label, Face::LabelCase) > self.wc {
            label = caption(short);
        }
        let w = m.w(&label, Face::LabelCase);
        let x = PAD + (self.wc - w) * 0.5;
        let y = bottom + bar * 0.5 + self.size(Face::LabelCase) * 0.36;
        self.out.rules.push(([PAD, PAD + self.wc, bottom], true));
        self.button(label, Face::LabelCase, x, w, y, true, Target::More, Stop::More, 0);
    }

    fn selection_tabs(&mut self, m: &mut Measure<'_>, h: &Header, top: f32) -> f32 {
        if h.group_tabs.is_empty() {
            return top;
        }
        let mut x = PAD;
        let face = Face::FileDetail;
        let size = self.size(face);
        let line = self.min.max((size * 1.4 + 12.).round());
        let right = PAD + self.wc;
        let mut y = top;
        for (i, (label, has_pending)) in h.group_tabs.iter().enumerate() {
            let text = if *has_pending { format!("{label} \u{2022}") } else { label.clone() };
            let active = i == h.group_tab;
            let raw_w = m.w(&text, face);
            let w = if active { m.bracketed(raw_w, face) } else { raw_w } + 16.;
            if x > PAD && x + w > right {
                x = PAD;
                y += line;
            }
            let target = Target::Tab(i);
            let ink = if active { Ink::Primary } else { Ink::Button { enabled: true } };
            let r = Rect::new(x, y, w, line);
            self.push(text, face, x + 8., r.center().y + size * 0.36, ink, Role::Plain, Some(target), active, 0);
            self.out.hits.push((target, r));
            if active {
                self.out.stops.push((Stop::Tabs, r));
            }
            x += w + 4.;
        }
        let end = y + line + 4.;
        self.out.rules.push(([PAD, right, end], false));
        end
    }

    fn file_tabs(&mut self, m: &mut Measure<'_>, h: &Header, cols: &[Column], top: f32) -> f32 {
        let tabs: Vec<_> = FileTab::ALL
            .into_iter()
            .filter(|&tab| tab.offered(h.name.as_deref(), h.allow_file_tabs, cols.iter().map(|c| c.key)))
            .collect();
        if tabs.is_empty() {
            return top;
        }
        let right = PAD + self.wc;
        let detail = self.size(Face::FileDetail);
        let plus = if h.saved_sources.is_empty() { 0. } else { icons::plus_target(detail, self.min) };
        let mut face = Face::Value;
        let mut gap = 28.;
        let tab_label = |tab: FileTab| -> String {
            if h.pending_tabs[tab as usize] { format!("{} \u{2022}", tab.label()) } else { tab.label().to_owned() }
        };
        let measure =
            |m: &mut Measure<'_>, face, gap| tabs.iter().map(|&tab| m.w(&tab_label(tab), face) + gap).sum::<f32>();
        if measure(m, face, gap) > self.wc - plus {
            gap = 14.;
            face = Face::FileDetail;
        }
        if measure(m, face, gap) > self.wc - plus {
            face = Face::LabelCase;
        }
        let size = self.size(face);
        let line = self.min.max((size * 1.4 + 16.).round());
        let mut x = PAD;
        let mut y = top;
        for &tab in &tabs {
            let label = tab_label(tab);
            let w = m.w(&label, face) + gap;
            if x > PAD && x + w > right - plus {
                x = PAD;
                y += line;
            }
            let r = Rect::new(x, y, w, line);
            let target = Target::FileTab(tab);
            let selected = tab == h.tab;
            let ink = if selected { Ink::Primary } else { Ink::Button { enabled: true } };
            self.push(label, face, x + gap * 0.5, r.center().y + size * 0.36, ink, Role::Plain, Some(target), false, 0);
            self.out.hits.push((target, r));
            self.out.stops.push((Stop::FileTab(tab), r));
            if selected {
                self.out.tab_line = Some(Rect::new(x + 2., r.bottom() - 2., w - 4., 2.));
            }
            x += w;
        }
        if plus > 0. {
            let action = crate::ui::ResultAction::UseResult;
            let mut label = if h.saved_count == 1 {
                "1 result".into()
            } else {
                format!("{} results", format_count_grouped(h.saved_count as u64))
            };
            let mut w = m.w(&label, Face::FileDetail) + icons::result_advance(detail);
            if x + w + 6. > right {
                label.clear();
                w = plus;
            }
            self.button(
                label,
                Face::FileDetail,
                right - w,
                w,
                y + line * 0.5 + detail * 0.36,
                true,
                Target::Result(action),
                Stop::Result(action),
                0,
            );
        }
        self.out.rules.push(([PAD, right, y + line], true));
        y + line
    }

    /// A compact preset strip above the existing pixel controls. Keep the hit boxes
    /// fixed as the selected brackets move or the source dimensions arrive.
    fn resolutions(&mut self, m: &mut Measure<'_>, header: &Header, rows: &[Setting], top: f32) -> f32 {
        let face = Face::FileDetail;
        let step = self.min.max(self.size(face) * 1.6) + 4.;
        let right = PAD + self.wc;
        let mut y = top + 8.;
        let mut x = PAD;
        if rows.iter().enumerate().any(|(i, r)| r.def.key == "resize" && controls::available(rows, i)) {
            let label = "RESOLUTION";
            let base = y + step * 0.5 + self.size(Face::Label) * 0.36;
            self.push(label.into(), Face::Label, x, base, Ink::Muted, Role::Plain, None, false, 0);
            x += m.w(label, Face::Label) + 14.;
            self.out.resize_selected = resize::selected(rows);
            self.out.resize_crop = resize::crop_aspect(header, rows);
            for (i, preset) in resize::PRESETS.iter().enumerate() {
                let word = m.w(preset.name, face);
                let width = (word + 20.).max(m.bracketed(word, face) + 6.).max(self.min).min(self.wc);
                if x + width > right {
                    x = PAD;
                    y += step;
                }
                let r = Rect::new(x, y, width, step);
                let on = self.out.resize_selected == Some(i);
                let ink = if on { Ink::Primary } else { Ink::Button { enabled: true } };
                let target = Target::Resolution(i);
                let left = r.center().x - if on { m.bracketed(word, face) } else { word } * 0.5;
                let base = r.center().y + self.size(face) * 0.36;
                self.push(preset.name.into(), face, left, base, ink, Role::Plain, Some(target), on, 0);
                self.out.hits.push((target, r));
                self.out.stops.push((Stop::Resolution(i), r));
                x += width;
            }
        }
        if let Some(summary) = resize::summary(header, rows) {
            let summary_face = if m.w(&summary, face) <= self.wc { face } else { Face::LabelCase };
            let width = m.w(&summary, summary_face).min(self.wc);
            if x > PAD && right - width < x + 12. {
                x = PAD;
                y += step;
            }
            let left = if x == PAD { PAD } else { right - width };
            let base = y + step * 0.5 + self.size(summary_face) * 0.36;
            self.push(
                m.end(&summary, summary_face, self.wc),
                summary_face,
                left,
                base,
                Ink::Detail,
                Role::Plain,
                None,
                false,
                0,
            );
            self.out.resize_summary = Some(summary);
        }
        y + step
    }

    fn trim_row(&mut self, m: &mut Measure<'_>, h: &Header, cols: &mut [Column], rows: &[Setting], top: f32) -> f32 {
        let video = h.visual_trim();
        let play = if video { self.min.max(36.) + 12. } else { 6. };
        let strip = Rect::new(PAD + play, top + 22., (self.wc - play - 6.).max(1.), self.min.max(44.));
        self.out.timeline = Some(strip);
        let [start, end] = range(rows, h.duration);
        if h.duration > 0 {
            if video && start < end {
                let hit = Rect::new(PAD, strip.y, play - 10., strip.h);
                self.out.hits.push((Target::PlayTrim, hit));
                self.out.stops.push((Stop::PlayTrim, hit));
            }
            self.out.hits.push((Target::Timeline, strip));
        }
        let time_base = strip.bottom() + 7. + self.size(Face::FileDetail);
        let total = if h.duration > 0 { clock(h.duration, false) } else { "—".into() };
        let x = strip.right() - m.w(&total, Face::FileDetail);
        for (label, x) in [("00:00".to_owned(), strip.x), (total, x)] {
            self.push(label, Face::FileDetail, x, time_base, Ink::Detail, Role::Plain, None, false, 0);
        }
        let field_face = if self.wc < 360. * self.t { Face::FileDetail } else { Face::Value };
        let mut w = (self.wc / 3.).min(142. * self.t);
        let wrap = w < m.w("00:00.00", field_face) + 8.;
        if wrap {
            w = self.wc / 2.;
        }
        let label_base = time_base + 20. + self.faces.label.size;
        let value_base = label_base + 8. + self.size(field_face);
        for c in cols {
            let first = c.key == "trim_start";
            let x = if first { PAD } else { PAD + w };
            c.label = if first { "START" } else { "END" }.into();
            c.label_w = m.w(&c.label, Face::Label);
            c.face = field_face;
            c.value = if first {
                clock(start, true)
            } else if end == 0 {
                "Full".to_owned()
            } else {
                clock(end, true)
            };
            c.marker = false;
            c.ink = if end > 0 && end <= start { Ink::Warning } else { Ink::Detail };
            self.column(m, c, x, w - 6., label_base, value_base, false, true, usize::from(!first));
        }
        let (x, dy) =
            if wrap { (PAD, value_base - label_base + self.faces.label.size + 20.) } else { (PAD + 2. * w, 0.) };
        let duration = if end > start { clock(end - start, false) } else { "—".into() };
        let label = m.end("DURATION", Face::Label, self.wc - (x - PAD));
        let duration = m.end(&duration, field_face, self.wc - (x - PAD));
        self.push(label, Face::Label, x, label_base + dy, Ink::Primary, Role::Plain, None, false, 3);
        self.push(duration, field_face, x, value_base + dy, Ink::Detail, Role::Plain, None, false, 3);
        value_base + dy + 26. - top
    }

    fn plan_controls(&mut self, m: &mut Measure<'_>, h: &Header, top: f32) -> f32 {
        use crate::ui::panel::{Tool, file::Line};
        let mut y = top + 8.;
        let face = Face::FileDetail;
        let size = self.size(face);
        let step = self.min.max(size * 1.7) + 8.;
        for line in &h.plan.lines {
            match line {
                Line::Note(message) => {
                    let mut label = String::new();
                    for word in message.split_whitespace() {
                        let add = if label.is_empty() { word.to_owned() } else { format!("{label} {word}") };
                        if m.w(&add, face) > self.wc && !label.is_empty() {
                            self.push(label, face, PAD, y + size, Ink::Detail, Role::Plain, None, false, 0);
                            y += size * 1.45;
                            label = word.to_owned();
                        } else {
                            label = add;
                        }
                        if m.w(&label, face) > self.wc {
                            label = m.middle(&label, face, self.wc);
                        }
                    }
                    self.push(label, face, PAD, y + size, Ink::Detail, Role::Plain, None, false, 0);
                    y += size * 1.45 + 7.;
                }
                Line::Choices(actions) => {
                    let mut x = PAD;
                    let right = PAD + self.wc;
                    for &(tool, ref label, selected, enabled) in actions {
                        let field = tool == Tool::Range;
                        let label = m.middle(label, face, (self.wc - 20.).max(1.));
                        let width = if field { self.wc } else { (m.w(&label, face) + 22.).min(self.wc) };
                        if x > PAD && x + width > right {
                            y += step;
                            x = PAD;
                        }
                        let rect = Rect::new(x, y, width, step);
                        let target = Target::Tool(tool);
                        let ink = if !enabled {
                            Ink::Unavailable
                        } else if selected || field {
                            Ink::Primary
                        } else {
                            Ink::Button { enabled: true }
                        };
                        self.push(
                            label,
                            face,
                            x + if field { 0. } else { 8. },
                            rect.center().y + size * 0.36,
                            ink,
                            Role::Plain,
                            Some(target),
                            selected,
                            0,
                        );
                        if field {
                            self.out.rules.push(([PAD, right, rect.bottom() - 3.], false));
                        }
                        if enabled {
                            self.out.stops.push((Stop::Tool(tool), rect));
                            self.out.hits.push((target, rect));
                        }
                        x += width;
                    }
                    y += step + 4.;
                }
            }
        }
        y + 8.
    }

    fn destinations(&mut self, m: &mut Measure<'_>, cols: &[Column], rows: &[Setting], top: f32, svg: bool) -> f32 {
        let mut y = top + 10.;
        let face = Face::FileDetail;
        let step = self.min.max(self.size(face) * 1.6) + 6.;
        let right = PAD + self.wc;
        for c in cols {
            let ColumnKind::Param(p) = c.kind else { continue };
            let def = &rows[p].def;
            let selected = controls::destination_selection(&rows[p], svg);
            let base = y + step * 0.5 + self.size(Face::Label) * 0.36;
            self.push(c.label.clone(), Face::Label, PAD, base, Ink::Muted, Role::Plain, None, false, 0);
            self.out.labels.push((p, text_box(PAD, c.label_w, base, self.size(Face::Label), self.min)));
            let left = PAD + (84. * self.t).max(c.label_w + 12.);
            if !c.enabled && matches!(def.key, "audio" | "codec") {
                let vf = rows.iter().find(|row| row.def.key == "video_format");
                let hint = if vf.is_some_and(|row| row.mixed) {
                    "Mixed"
                } else {
                    match (def.key, vf.map(|row| row.value)) {
                        ("codec", Some(ParamValue::Enum(9))) => "Looping GIF",
                        ("audio", Some(ParamValue::Enum(9))) => "Silent",
                        ("codec", Some(ParamValue::Enum(4))) => "AV1 for WebM",
                        ("codec", Some(ParamValue::Enum(5))) => "H.264 for AVI",
                        ("codec", _) => "No video",
                        _ => "First audio track only",
                    }
                };
                let hint = m.end(hint, face, (right - left - 10.).max(1.));
                self.push(
                    hint,
                    face,
                    left + 10.,
                    y + step * 0.5 + self.size(face) * 0.36,
                    Ink::Detail,
                    Role::Plain,
                    None,
                    false,
                    0,
                );
                y += step;
                continue;
            }
            let mut x = left;
            for (o, word) in controls::options(def).into_iter().enumerate() {
                if svg && def.key == "format" && !controls::SVG_FORMATS.contains(&o) {
                    continue;
                }
                let w = m.w(word, face) + 20.;
                if x + w > right {
                    x = if self.wc < 320. { PAD } else { left };
                    y += step;
                }
                let r = Rect::new(x, y, w, step);
                let on = selected == Some(o);
                let target = Target::Option(p, o);
                let ink = if !c.enabled {
                    Ink::Unavailable
                } else if on {
                    Ink::Primary
                } else {
                    Ink::Button { enabled: true }
                };
                let offset = if on { (w - m.bracketed(w - 20., face)) * 0.5 } else { 10. };
                self.push(
                    word.to_owned(),
                    face,
                    x + offset,
                    r.center().y + self.size(face) * 0.36,
                    ink,
                    Role::Plain,
                    Some(target),
                    on,
                    1,
                );
                if c.enabled {
                    self.out.hits.push((target, r));
                    if on {
                        self.out.stops.push((Stop::Param(p), r));
                    }
                }
                x += w;
            }
            y += step;
        }
        y - top + 10.
    }

    fn file_footer(
        &mut self,
        m: &mut Measure<'_>,
        h: &Header,
        output: Option<Column>,
        overrides: bool,
        pending: Option<u64>,
        top: f32,
    ) -> f32 {
        let right = PAD + self.wc;
        self.out.rules.push(([PAD, right, top], true));
        let value_face = if self.wc < 400. * self.t { Face::FileDetail } else { Face::Value };
        let mut left = PAD;
        let base = top + 21. + self.growth.0;
        let value_base = base + 6. + self.size(value_face);
        if h.plan.copy {
            self.push("OUTPUT".into(), Face::Label, left, base, Ink::Primary, Role::Plain, None, false, 0);
            self.push("New copy".into(), value_face, left, value_base, Ink::Primary, Role::Plain, None, false, 0);
            left += m.w("New copy", value_face) + 12.;
        }
        if let Some(mut c) = output {
            c.face = value_face;
            c.ink = if c.value == "Mixed" {
                Ink::Muted
            } else if c.value == "Overwrite" {
                Ink::Warning
            } else {
                Ink::Primary
            };
            c.marker = false;
            c.value = match c.value.as_str() {
                "Beside" if h.output_folder.is_some() => "New copy".to_owned(),
                "Beside" => "Beside original".to_owned(),
                "Overwrite" => "Overwrite original".to_owned(),
                _ => c.value,
            };
            let w = m.w("Overwrite original", value_face).min(self.wc);
            self.column(m, &c, PAD, w, base, value_base, false, true, 0);
            if let Some((Target::Value(_), r)) = self.out.hits.last_mut() {
                // Click the label or the value. Keep the same hit box for either choice.
                let bottom = r.bottom();
                r.y = base - self.faces.label.size;
                r.h = bottom - r.y;
            }
            left += w + 12.;
        }
        let face = Face::FileDetail;
        let size = self.size(face);
        let icon = icons::advance(size);
        let dirty = pending.is_some();
        let primary_label = if dirty {
            match pending {
                Some(n) if n > 1 => format!("Apply \u{b7} {}", format_count_grouped(n)),
                _ => h.pending_action.clone().unwrap_or_else(|| "Apply".to_owned()),
            }
        } else {
            h.rerun_label.unwrap_or("Run again").to_owned()
        };
        let primary_enabled = !h.plan.blocked && (dirty || h.rerun_label.is_some());
        let mut buttons: Vec<(&str, Target, Stop, bool)> = Vec::with_capacity(4);
        if h.is_global {
            buttons.push(("Reset", Target::Reset, Stop::Reset, overrides));
        } else {
            if h.can_combine_pdf {
                buttons.push(("Combine to PDF", Target::CombinePdf, Stop::CombinePdf, true));
            }
            buttons.push((h.button, Target::Reset, Stop::Reset, overrides));
            buttons.push(("Discard", Target::Discard, Stop::Discard, dirty));
            buttons.push((primary_label.as_str(), Target::Apply, Stop::Apply, primary_enabled));
        }
        let gap = 14.;
        let total = |buttons: &[(&str, Target, Stop, bool)], m: &mut Measure<'_>| {
            let n = buttons.len().saturating_sub(1) as f32;
            buttons
                .iter()
                .map(|(s, _, _, _)| if s.is_empty() { self.min.max(32.) } else { icon + m.w(s, face) })
                .sum::<f32>()
                + gap * n
        };
        let mut width = total(&buttons, m);
        let wrap = width > right - left;
        for i in 0..buttons.len() {
            if width <= self.wc {
                break;
            }
            buttons[i].0 = "";
            width = total(&buttons, m);
        }
        let height = (value_base - top + 18.).max(self.min + 12.);
        let dy = if wrap { self.min.max(size * 1.25) + 8. } else { 0. };
        let cy = if wrap { top + height + dy * 0.5 - 8. } else { top + height * 0.5 };
        let mut x = right - width;
        for (s, target, stop, on) in buttons {
            let w = if s.is_empty() { self.min.max(32.) } else { icon + m.w(s, face) };
            self.button(s.into(), face, x, w, cy + size * 0.36, on, target, stop, 0);
            x += w + gap;
        }
        height + dy
    }
}
