//! Resolution shortcuts, pixel estimates and the selected source frame.

use super::{Backend, FileTab, Header, Panel, ParamValue, Setting, Target, controls};
use crate::backend::{FileIndex, Preview, SurfaceData, SurfaceKind, Waker};
use crate::trim_media::SizeProbe;
use crate::ui::compare;
use lighter_plugin_sdk::ResolvedConfig;
use lighter_plugin_sdk::resize::Request;

#[derive(Clone, Copy)]
pub(crate) struct Preset {
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub help: &'static str,
}

pub(crate) const PRESETS: &[Preset] = &[
    Preset { name: "480p", width: 854, height: 480, help: "854 × 480 px · Standard definition" },
    Preset { name: "720p", width: 1280, height: 720, help: "1280 × 720 px · HD" },
    Preset { name: "1080p", width: 1920, height: 1080, help: "1920 × 1080 px · Full HD" },
    Preset { name: "1440p", width: 2560, height: 1440, help: "2560 × 1440 px · Quad HD" },
    Preset { name: "4K", width: 3840, height: 2160, help: "3840 × 2160 px · Ultra HD" },
    Preset { name: "Square", width: 1080, height: 1080, help: "1080 × 1080 px · Center crop to a square" },
    Preset { name: "Portrait", width: 1080, height: 1920, help: "1080 × 1920 px · Center crop to 9:16" },
];

/// Moving the crop guides reuses the original decoded frame.
pub(super) struct Source {
    pub probe: SizeProbe,
    pub image: Option<Preview>,
    loading: Option<compare::Job<(FileIndex, Preview)>>,
}

impl Source {
    pub fn start(backend: &dyn Backend, index: FileIndex, video: bool, visible: bool, wake: &Waker) -> Self {
        let probe = SizeProbe::start(backend, index, video, wake.clone());
        let (image, loading) = if !visible {
            (None, None)
        } else if let Some(SurfaceData::Image(image)) = backend.surface(index) {
            (Some(image), None)
        } else {
            (None, compare::thumbnails(backend, &[index], 1024, wake.clone()))
        };
        Self { probe, image, loading }
    }

    pub fn poll_image(&mut self) -> bool {
        let Some(job) = &self.loading else { return false };
        match job.receiver.try_recv() {
            Ok((_, image)) => self.image = Some(image),
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
        }
        self.loading = None;
        self.image.is_some()
    }
}

fn value(rows: &[Setting], key: &str) -> Option<ParamValue> {
    rows.iter().find(|r| !r.mixed && r.def.key == key).map(|r| r.value)
}

pub(super) fn selected(rows: &[Setting]) -> Option<usize> {
    if !matches!(value(rows, "resize"), Some(ParamValue::Enum(2 | 3))) {
        return None;
    }
    let ParamValue::Number(width) = value(rows, "resize_width")? else { return None };
    let ParamValue::Number(height) = value(rows, "resize_height")? else { return None };
    PRESETS.iter().position(|p| width == f64::from(p.width) && height == f64::from(p.height))
}

impl Panel {
    pub(super) fn choose_resolution(&mut self, index: usize, backend: &mut dyn Backend) {
        let Some(preset) = PRESETS.get(index) else { return };
        if self.file_tab() != FileTab::Resize || self.target_rect(Target::Resolution(index)).is_none() {
            return;
        }
        // Keep a chosen crop. Square and Portrait need a crop to guarantee their shape.
        let crop = preset.width <= preset.height || value(&self.rows, "resize") == Some(ParamValue::Enum(3));
        for (key, val) in [
            ("resize", ParamValue::Enum(if crop { 3 } else { 2 })),
            ("resize_width", ParamValue::Number(preset.width.into())),
            ("resize_height", ParamValue::Number(preset.height.into())),
        ] {
            if let Some(i) = self.rows.iter().position(|r| r.def.key == key) {
                self.set_value(i, val, backend);
            }
        }
    }

    pub(crate) fn resolution_selected(&self) -> Option<usize> {
        self.layout.resize_selected
    }

    pub(crate) fn resize_summary(&self) -> Option<&str> {
        self.layout.resize_summary.as_deref()
    }
}

/// Use the encoder's geometry for the pixel estimate and crop guides.
struct Projection {
    source: (u32, u32),
    target: (u32, u32),
    limited: bool,
    crop: bool,
}

impl Projection {
    fn label(&self) -> String {
        let (w, h) = self.target;
        if self.limited { format!("{w} × {h} px · Smaller only") } else { format!("{w} × {h} px") }
    }
}

fn project(header: &Header, rows: &[Setting]) -> Option<Projection> {
    let file = header.file.as_ref()?;
    let (w, h) = file.original_size?;
    let mut config = ResolvedConfig::new();
    for row in rows {
        if controls::resize_control(row.def.key) || row.def.key == "intensity" {
            if row.mixed {
                return None;
            }
            config.set(row.def.key, row.value);
        }
    }
    let request = Request::read(&config);
    let plan = if value(rows, "video_format") == Some(ParamValue::Enum(9)) {
        Some(codec_video::gif_plan((w, h), config.intensity(), request))
    } else if file.kind == SurfaceKind::Video {
        request.video_plan((w, h))
    } else {
        request.plan((w, h))
    };
    let target = plan.map_or((w, h), |p| p.size);
    let limited = config.flag(&lighter_plugin_sdk::resize::SMALLER_ONLY) && request != Request::Off && {
        config.set("smaller_only", ParamValue::Bool(false));
        Request::read(&config).plan((w, h)).is_some_and(|p| p.size.0 > w || p.size.1 > h)
    };
    Some(Projection { source: (w, h), target, limited, crop: plan.is_some_and(|p| p.crop) })
}

pub(super) fn crop_aspect(header: &Header, rows: &[Setting]) -> Option<f32> {
    let p = project(header, rows)?;
    p.crop.then(|| p.target.0 as f32 / p.target.1 as f32)
}

pub(super) fn changes_size(header: &Header, rows: &[Setting]) -> bool {
    project(header, rows).is_some_and(|p| p.source != p.target)
}

pub(super) fn save_hint(header: &Header, rows: &[Setting]) -> Option<String> {
    let i = rows.iter().position(|r| r.def.key == "resize")?;
    if !controls::available(rows, i) {
        return None;
    }
    let number = |key| match value(rows, key) {
        Some(ParamValue::Number(n)) => Some(n),
        _ => None,
    };
    let projected = project(header, rows);
    let mut hint = match value(rows, "resize")? {
        ParamValue::Enum(1) => {
            let percent = number("resize_percent")?;
            if let Some(p) = projected {
                return Some(format!("Scale {percent}% → {}", p.label()));
            }
            format!("Scale {percent}%")
        }
        ParamValue::Enum(2 | 3) => {
            let mode = controls::row_display(&rows[i]);
            if let Some(p) = projected {
                return Some(format!("{mode} {}", p.label()));
            }
            format!("{mode} {} × {} px", number("resize_width")?, number("resize_height")?)
        }
        _ => return projected.filter(|p| p.source != p.target).map(|p| p.label()),
    };
    if value(rows, "smaller_only") == Some(ParamValue::Bool(true)) {
        hint.push_str(" · Smaller only");
    }
    Some(hint)
}

pub(super) fn summary(header: &Header, rows: &[Setting]) -> Option<String> {
    if !rows.iter().enumerate().any(|(p, r)| r.def.key == "resize" && controls::available(rows, p)) {
        return Some("Audio only · Choose a video format or GIF in Convert".into());
    }
    if header.svg() && !matches!(value(rows, "format"), Some(ParamValue::Enum(6..=8))) {
        return (!header.plan.blocked).then(|| "Choose PNG, GIF or PDF in Convert to resize".into());
    }
    if header.file.is_some()
        && let Some(invalid) = rows.iter().find(|r| controls::resize_control(r.def.key) && r.mixed)
    {
        return controls::parse_scalar(invalid, "").err();
    }
    let p = project(header, rows)?;
    let (w, h) = p.source;
    Some(if p.limited {
        p.label()
    } else if p.target != p.source {
        format!("{w} × {h} → {}", p.label())
    } else if value(rows, "resize") != Some(ParamValue::Enum(0)) {
        format!("{w} × {h} px · Same size")
    } else {
        format!("Original  {w} × {h} px")
    })
}
