//! Selected-file navigation, range edits and an on-demand, silent video preview.
use super::{
    Backend, Header, Panel, ParamValue, RunState, Scope, Setting, SurfaceKind, Target, Tool, controls, gif, resize,
};
use crate::backend::Waker;
use crate::layout::{PER_FILE_MAX, Point, Rect};
use crate::scene::{Layer, Scene};
use crate::theme::color;
use crate::trim_media::TrimMedia;
use crate::ui::tiles::SelectedPreview;
use lighter_plugin_sdk::ParamKind;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Line {
    Note(String),
    Choices(Vec<(Tool, String, bool, bool)>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PlanView {
    pub lines: Vec<Line>,
    pub copy: bool,
    pub image: bool,
    pub blocked: bool,
}

impl PlanView {
    pub(super) fn check_media(&mut self, header: &Header, rows: &[Setting]) {
        if let Some(problem) = media_problem(header, rows) {
            self.lines.push(Line::Note(problem.into()));
            self.blocked = true;
        }
    }
}

/// Only block combinations known to be incompatible before reading the file.
/// Other limits (alpha, available audio tracks, etc.) depend on the encoder.
fn media_problem(header: &Header, rows: &[Setting]) -> Option<&'static str> {
    let file = header.file.as_ref()?;
    let value = |key: &str| rows.iter().find(|r| !r.mixed && r.def.key == key).map(|r| r.value);
    let lossless = value("intensity") == Some(ParamValue::Enum(0));
    let resizing = matches!(value("resize"), Some(ParamValue::Enum(1..)));
    if header.svg() && resizing && !matches!(value("format"), Some(ParamValue::Enum(6..=8))) {
        return Some("Choose PNG, GIF or PDF in Convert to resize this SVG.");
    }
    if !lossless {
        return None;
    }
    if matches!(value("video_format"), Some(ParamValue::Enum(0..=5))) {
        let [start, end] = range(rows, 0);
        if start > 0 || end > 0 || (resizing && resize::changes_size(header, rows)) {
            return Some("Choose Balanced or Aggressive in Compress to trim or resize video.");
        }
    }
    if file.kind == SurfaceKind::Image {
        let ext = file.name.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
        match value("format") {
            Some(ParamValue::Enum(5)) if !matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif" | "jxl") => {
                return Some("Choose Balanced or Aggressive in Compress for JPEG, or choose PNG in Convert.");
            }
            Some(ParamValue::Enum(3)) if ext != "avif" => {
                return Some("Choose Balanced or Aggressive in Compress for AVIF, or choose PNG in Convert.");
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Hash)]
pub enum FileTab {
    #[default]
    Compress,
    Convert,
    Pages,
    Resize,
    Trim,
    Advanced,
}

impl FileTab {
    pub const ALL: [Self; 6] = [Self::Compress, Self::Convert, Self::Pages, Self::Resize, Self::Trim, Self::Advanced];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compress => "Compress",
            Self::Convert => "Convert",
            Self::Pages => "Pages",
            Self::Resize => "Resize",
            Self::Trim => "Trim",
            Self::Advanced => "Advanced",
        }
    }

    pub(super) fn help(self) -> &'static str {
        match self {
            Self::Compress => "Choose how much to compress this file and set a size target.",
            Self::Convert => "Choose a destination format. Converted copies can be larger than the original.",
            Self::Pages => "Extract a selection, split a PDF or combine pages from several PDFs.",
            Self::Resize => "Choose a resolution or enter a percentage or pixel dimensions.",
            Self::Trim => "Choose the part of the original to keep. Enter seconds or minutes:seconds.",
            Self::Advanced => "Fine-tune the settings available for this file type.",
        }
    }

    pub(super) fn for_key(key: &str) -> Option<Self> {
        match key {
            "output" => None,
            "trim_start" | "trim_end" => Some(Self::Trim),
            key if controls::resize_control(key) => Some(Self::Resize),
            "format" | "video_format" | "codec" | "audio" => Some(Self::Convert),
            "intensity" | "max_size" | "quality" | "bitrate" | "dpi" => Some(Self::Compress),
            _ => Some(Self::Advanced),
        }
    }

    pub(super) fn offered(
        self,
        name: Option<&str>,
        allow_file_tabs: bool,
        mut keys: impl Iterator<Item = &'static str>,
    ) -> bool {
        if !allow_file_tabs && matches!(self, Self::Pages | Self::Trim) {
            return false;
        }
        let ext = name.and_then(|s| s.rsplit_once('.')).map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
        match self {
            _ if allow_file_tabs && ext == "txt" => self == Self::Convert,
            Self::Pages => allow_file_tabs && ext == "pdf",
            Self::Convert if allow_file_tabs && codec_docs::convert::FORMATS.contains(&ext.as_str()) => true,
            _ => keys.any(|k| Self::for_key(k) == Some(self)),
        }
    }

    fn available(self, rows: &[Setting], name: Option<&str>, allow_file_tabs: bool) -> bool {
        self.offered(name, allow_file_tabs, rows.iter().map(|r| r.def.key))
    }

    pub(super) fn valid(self, rows: &[Setting], name: Option<&str>, allow_file_tabs: bool) -> Self {
        if self.available(rows, name, allow_file_tabs) {
            self
        } else {
            Self::ALL.into_iter().find(|tab| tab.available(rows, name, allow_file_tabs)).unwrap_or_default()
        }
    }
}

#[derive(Default)]
pub(super) struct Trim {
    media: TrimMedia,
    position: Option<u64>,
    // Wall-clock origin and the corresponding source time, in ms.
    playing: Option<(f64, u64)>,
}

impl Trim {
    pub(super) fn clear(&mut self) {
        self.media.clear();
        self.position = None;
        self.playing = None;
    }
    pub(super) fn duration(&self) -> u64 {
        self.media.preview().map_or(0, |p| p.duration_ms)
    }
}

pub(super) fn parse_time(key: &str, text: String) -> String {
    if !matches!(key, "trim_start" | "trim_end") || !text.contains(':') {
        return text;
    }
    let parts: Vec<_> = text.trim().split(':').collect();
    let seconds = match parts.as_slice() {
        [m, s] => clock_seconds("0", m, s),
        [h, m, s] => clock_seconds(h, m, s),
        _ => None,
    };
    seconds.map_or(text, |s| s.to_string())
}

fn clock_seconds(h: &str, m: &str, s: &str) -> Option<f64> {
    let h = h.parse::<u32>().ok()?;
    let m = m.parse::<u32>().ok()?;
    let s = s.parse::<f64>().ok()?;
    ((0.0..60.0).contains(&s) && (h == 0 || m < 60)).then_some(f64::from(h) * 3600. + f64::from(m) * 60. + s)
}

pub(super) fn clock(ms: u64, tenths: bool) -> String {
    let units = (ms + 5) / 10;
    let s = units / 100;
    let mut label = if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    };
    if !units.is_multiple_of(10) {
        label.push_str(&format!(".{:02}", units % 100));
    } else if tenths || !units.is_multiple_of(100) {
        label.push_str(&format!(".{}", units / 10 % 10));
    }
    label
}

pub(super) fn range(rows: &[Setting], duration: u64) -> [u64; 2] {
    let read = |key| {
        rows.iter()
            .find(|r| r.def.key == key)
            .and_then(|r| match r.value {
                ParamValue::Number(v) => Some((v * 1000.).round() as u64),
                _ => None,
            })
            .unwrap_or(0)
    };
    let end = read("trim_end");
    [
        read("trim_start"),
        if end == 0 {
            duration
        } else if duration > 0 {
            end.min(duration)
        } else {
            end
        },
    ]
}

impl Panel {
    pub(in crate::ui) fn scroll_file(&mut self, lines: f64) -> bool {
        if self.layout.file_pages < 2 || !self.is_open() || self.edit.is_some() || self.press.is_some() {
            return false;
        }
        let last = self.layout.file_pages - 1;
        let page = self.page % self.layout.file_pages;
        self.page = if lines > 0. { page.saturating_sub(1) } else { (page + 1).min(last) };
        self.set_more(false);
        true
    }
    pub fn file_tab(&self) -> FileTab {
        self.header.tab
    }
    pub fn playing_trim(&self) -> bool {
        self.trim.playing.is_some()
    }
    pub(crate) fn more_open(&self) -> bool {
        self.header.more
    }

    pub(super) fn set_more(&mut self, open: bool) {
        self.header.more = open;
        self.hover = None;
        self.stale = true;
        self.redraw = true;
    }

    pub(super) fn cycle_file_tab(&mut self, dir: i32, now: f64) {
        let tabs: Vec<_> = FileTab::ALL
            .into_iter()
            .filter(|tab| tab.available(&self.rows, self.header.name.as_deref(), self.header.allow_file_tabs))
            .collect();
        if let Some(i) = tabs.iter().position(|&tab| tab == self.file_tab()) {
            self.select_file_tab(tabs[(i as i32 + dir).rem_euclid(tabs.len() as i32) as usize], now);
        }
    }

    pub(super) fn select_file_tab(&mut self, tab: FileTab, _now: f64) {
        if self.file_tab() == tab
            || !tab.available(&self.rows, self.header.name.as_deref(), self.header.allow_file_tabs)
            || !self.header.categorized
        {
            return;
        }
        self.header.tab = tab;
        self.editing_range = false;
        self.header.duration = 0;
        self.trim.clear();
        self.set_more(false);
        self.page = 0;
        self.rung = None;
        self.press = None;
    }

    fn show_source(&self) -> bool {
        // Imported copies already have a thumbnail from the batch loader.
        self.file_tab() == FileTab::Resize
            || (self.files <= PER_FILE_MAX
                && !self.header.copy_only
                && self.header.file.as_ref().is_some_and(|f| {
                    f.kind.is_visual()
                        && matches!(f.state, Some(RunState::Ready | RunState::Stopped | RunState::Paused))
                }))
    }

    fn show_gif(&self) -> bool {
        if self.files > PER_FILE_MAX || self.file_tab() == FileTab::Trim || self.header.pending_here {
            return false;
        }
        let Some(file) = &self.header.file else { return false };
        if !matches!(file.state, Some(RunState::Ready | RunState::Finished | RunState::Stopped | RunState::Paused)) {
            return false;
        }
        let name = match &self.header.result {
            Some(result) if result.count == 1 => &result.name,
            Some(_) => return false,
            None => &file.name,
        };
        name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("gif"))
    }

    pub(in crate::ui) fn sync_preview(&mut self, backend: &dyn Backend, wake: &Waker, now: f64, reduced: bool) {
        let Some(&Scope::File(index)) = self.scope() else { return };
        if self.show_gif() {
            if self.gif.as_ref().is_none_or(|g| g.reduced != reduced) {
                let path = if self.header.result.as_ref().is_some_and(|r| !r.original) {
                    backend.output_path(index)
                } else {
                    backend.source_path(index)
                };
                self.gif = path.map(|path| gif::Playback::start(path, reduced, wake.clone()));
            }
            if let Some(gif) = &mut self.gif {
                self.redraw |= gif.advance(now);
            }
        } else {
            self.gif = None;
        }
        if !self.show_source() || (self.gif.is_some() && self.file_tab() != FileTab::Resize) {
            return;
        }
        let visible = self.files <= PER_FILE_MAX;
        let Some(file) = self.header.file.as_mut() else { return };
        let video = file.kind == SurfaceKind::Video;
        let source =
            self.resize_source.get_or_insert_with(|| resize::Source::start(backend, index, video, visible, wake));
        self.redraw |= source.poll_image();
        if let Some(size) = source.probe.poll() {
            file.original_size = Some(size);
            self.stale = true;
            self.redraw = true;
        }
    }

    pub(in crate::ui) fn sync_trim(&mut self, backend: &dyn Backend, wake: &Waker, now: f64) {
        if !self.is_open() || self.file_tab() != FileTab::Trim {
            return;
        }
        let Some(&Scope::File(file)) = self.scope() else { return };
        let video = self.header.visual_trim();
        let [start, end] = range(&self.rows, self.header.duration);
        if let Some((origin, base)) = self.trim.playing {
            let time = base + ((now - origin).max(0.) * 1000.) as u64;
            self.trim.position = Some(time.max(start).min(end));
            if time >= end || start >= end {
                self.trim.playing = None;
            }
            self.redraw = true;
        }
        let before = self.trim.media.busy();
        let frame = self.trim.media.preview().and_then(|p| p.position.as_ref().map(|(ts, _)| *ts));
        self.trim.media.request(backend, file, video, self.trim.position, wake);
        let duration = self.trim.duration();
        if duration != self.header.duration {
            self.header.duration = duration;
            self.stale = true;
            self.redraw = true;
        }
        self.redraw |= before != self.trim.media.busy()
            || self.trim.media.preview().and_then(|p| p.position.as_ref().map(|(ts, _)| *ts)) != frame;
    }

    pub(in crate::ui) fn selected_preview(&self) -> Option<SelectedPreview<'_>> {
        let &Scope::File(file) = self.scope()? else { return None };
        let mut crop_aspect = None;
        let mut source = None;
        let image = if let Some(frame) = self.gif.as_ref().and_then(|g| g.image.as_ref()) {
            frame
        } else if let Some(image) = &self.documents.preview {
            image
        } else if let Some((_, frame)) = self.trim.media.preview().and_then(|p| p.position.as_ref()) {
            frame
        } else {
            if !self.show_source() {
                return None;
            }
            let media = self.resize_source.as_ref()?;
            if self.file_tab() == FileTab::Resize {
                crop_aspect = self.layout.resize_crop;
            }
            source = media.probe.size;
            media.image.as_ref()?
        };
        let (w, h) = source.unwrap_or((image.width, image.height));
        Some(SelectedPreview { file, image, aspect: w as f32 / h.max(1) as f32, crop_aspect })
    }

    pub(super) fn toggle_play(&mut self, now: f64) {
        if self.trim.playing.take().is_some() {
            return;
        }
        let [start, end] = range(&self.rows, self.header.duration);
        if start >= end || self.header.duration == 0 {
            return;
        }
        let time = self.trim.position.filter(|t| (start..end).contains(t)).unwrap_or(start);
        self.trim.position = Some(time);
        self.trim.playing = Some((now, time));
    }

    fn handles(&self, r: Rect) -> [f32; 2] {
        let duration = self.header.duration.max(1);
        range(&self.rows, duration).map(|ms| r.x + r.w * (ms.min(duration) as f32 / duration as f32))
    }

    pub(super) fn trim_handle_at(&self, p: Point) -> Option<usize> {
        let r = self.layout.timeline?;
        if self.header.duration == 0 || !(r.y - 3. ..=r.bottom() + 3.).contains(&p.y) {
            return None;
        }
        let [a, b] = self.handles(r);
        let da = (p.x - a).abs();
        let db = (p.x - b).abs();
        if da.min(db) > 11. {
            return None;
        }
        let key = if da <= db { "trim_start" } else { "trim_end" };
        self.rows.iter().position(|r| r.def.key == key)
    }

    pub(super) fn seek_trim(&mut self, x: f32, param: Option<usize>, backend: &mut dyn Backend) {
        let Some(r) = self.layout.timeline else { return };
        let duration = self.header.duration;
        if duration == 0 {
            return;
        }
        let pos = ((x - r.x) / r.w).clamp(0., 1.);
        let mut time = (f64::from(pos) * duration as f64).round() as u64;
        self.trim.playing = None;
        if let Some(i) = param {
            let [start, end] = range(&self.rows, duration);
            let left = self.rows[i].def.key == "trim_start";
            let ParamKind::Number { step, .. } = self.rows[i].def.kind else { return };
            let tick = ((step * 1000.).round() as u64).max(1);
            time = ((time + tick / 2) / tick) * tick;
            time = if left {
                time.min(end.saturating_sub(tick))
            } else if x >= r.right() {
                duration
            } else {
                time.max(start + tick).min(duration)
            };
            let value = if !left && time == duration { 0. } else { time as f64 / 1000. };
            self.set_value(i, ParamValue::Number(value), backend);
        }
        self.trim.position = Some(time);
        self.redraw = true;
    }

    pub(super) fn draw_file(&self, scene: &mut Scene, top: f32, alpha: f32) {
        let ink = color::PRIMARY_INK.fade(alpha);
        let layer = Layer::Compartment;
        if let Some(mut r) = self.layout.tab_line {
            r.y += top;
            scene.rect(layer, r, ink, 0.);
        }
        let Some(mut r) = self.layout.timeline else { return };
        r.y += top;
        scene.rect(layer, r, color::PRIMARY_INK.fade(0.045 * alpha), 5.);
        if let Some(media) = self.trim.media.preview() {
            if let Some(strip) = &media.filmstrip {
                scene.color_image_on(layer, 0, strip, r, false, alpha * 0.88);
            } else if !media.waveform.is_empty() {
                let bars = ((r.w / 3.) as usize).min(media.waveform.len());
                for i in 0..bars {
                    let peak = media.waveform[i * media.waveform.len() / bars];
                    let h = (r.h * 0.85 * peak).max(1.);
                    scene.rect(
                        layer,
                        Rect::new(r.x + i as f32 * r.w / bars as f32, r.center().y - h * 0.5, 2., h),
                        ink.fade(0.65),
                        1.,
                    );
                }
            }
        }
        scene.stroke_rect(layer, r, ink.fade(0.32), scene.hairline_px(), 5.);
        if self.header.duration == 0 {
            return;
        }
        let [a, b] = self.handles(r);
        let black = color::BLACK.fade(0.6 * alpha);
        scene.rect(layer, Rect::new(r.x, r.y, a - r.x, r.h), black, 3.);
        scene.rect(layer, Rect::new(b, r.y, r.right() - b, r.h), black, 3.);
        if b > a {
            scene.stroke_rect(layer, Rect::new(a, r.y, b - a, r.h), ink, 2. * scene.scale, 4.);
        }
        let pos = self.trim.position.map_or(a, |ms| r.x + r.w * ms as f32 / self.header.duration as f32);
        scene.vline(layer, pos, r.y - 6., r.bottom(), ink, 2. * scene.scale);
        scene.rect(layer, Rect::new(pos - 3., r.y - 9., 6., 6.), ink, 1.5);
        for x in [a, b] {
            let cy = r.center().y;
            scene.rect(layer, Rect::new(x - 6., cy - 13., 12., 26.), ink, 3.5);
            for dx in [-1.5, 1.5] {
                scene.vline(layer, x + dx, cy - 6., cy + 6., black, scene.scale.max(1.));
            }
        }
        if let Some(play) = self.target_rect(Target::PlayTrim) {
            let c = play.center();
            let y = c.y + top;
            if self.playing_trim() {
                for dx in [-5., 2.] {
                    scene.rect(layer, Rect::new(c.x + dx, y - 7., 3., 14.), ink, 0.75);
                }
            } else {
                for i in 0..12 {
                    let h = (12 - i) as f32 * 1.15;
                    scene.rect(layer, Rect::new(c.x - 5. + i as f32, y - h * 0.5, 1., h), ink, 0.);
                }
            }
        }
    }
}
