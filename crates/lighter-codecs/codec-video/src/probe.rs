//! What ffprobe reports about a file, reduced to the facts the encoder plans with.

use std::path::Path;

use lighter_plugin_sdk::CodecError;
use serde_json::Value;

use crate::SourceKind;
use crate::ffmpeg::{self, Job};

/// Largest frame the encoders and the memory budget are sized for.
pub(crate) const MAX_DIMENSION: u32 = 16_384;
/// More streams than any real file has; each costs a few dozen bytes of command line, which
/// Windows caps at 32 767 characters.
const MAX_STREAMS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Data,
    Attachment,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chroma {
    Yuv420,
    Yuv422,
    Yuv444,
    Rgb,
    Gray,
    Other,
}

/// Colour description as ffmpeg names it (`bt709`, `smpte2084`, `tv`); `None` when unspecified.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Color {
    pub range: Option<String>,
    pub primaries: Option<String>,
    pub transfer: Option<String>,
    pub matrix: Option<String>,
    pub chroma_location: Option<String>,
}

impl Color {
    pub(crate) fn is_pq(&self) -> bool {
        self.transfer.as_deref() == Some("smpte2084")
    }

    pub(crate) fn is_hdr(&self) -> bool {
        matches!(self.transfer.as_deref(), Some("smpte2084" | "arib-std-b67"))
    }
}

/// SMPTE ST 2086 mastering display, chromaticities as CIE xy and luminance in cd/m².
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Mastering {
    pub red: (f64, f64),
    pub green: (f64, f64),
    pub blue: (f64, f64),
    pub white: (f64, f64),
    pub max_luminance: f64,
    pub min_luminance: f64,
}

/// Rotation (counter-clockwise degrees, as `-display_rotation` takes it) and mirror from the
/// display matrix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Transform {
    pub rotation: f64,
    pub hflip: bool,
}

impl Transform {
    /// False for the identity matrix, which needs no handling.
    fn is_visible(&self) -> bool {
        self.hflip || self.rotation.abs() > 0.01
    }

    /// Swaps width and height on screen.
    pub(crate) fn is_quarter_turn(&self) -> bool {
        let r = self.rotation.rem_euclid(180.0);
        (r - 90.0).abs() < 1.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VideoProps {
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub bit_depth: u8,
    pub chroma: Chroma,
    pub alpha: bool,
    pub sar: Option<(u32, u32)>,
    pub frame_rate: Option<(u32, u32)>,
    pub interlaced: bool,
    pub color: Color,
    pub transform: Option<Transform>,
    pub mastering: Option<Mastering>,
    /// MaxCLL, MaxFALL.
    pub light: Option<(u32, u32)>,
    pub dovi_profile: Option<u8>,
}

impl VideoProps {
    /// Size on screen: sample aspect applied, quarter turns swapped.
    pub(crate) fn display_size(&self) -> (u32, u32) {
        let (mut w, h) = (f64::from(self.width), f64::from(self.height));
        if let Some((n, d)) = self.sar
            && n > 0
            && d > 0
            && n != d
        {
            w = w * f64::from(n) / f64::from(d);
        }
        let (w, h) = (w.round().max(1.0) as u32, h.max(1.0) as u32);
        if self.transform.is_some_and(|t| t.is_quarter_turn()) { (h, w) } else { (w, h) }
    }

    pub(crate) fn fps(&self) -> Option<f64> {
        self.frame_rate.map(|(n, d)| f64::from(n) / f64::from(d)).filter(|f| f.is_finite() && *f > 0.0 && *f < 1000.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioProps {
    pub channels: u32,
    pub layout: Option<String>,
    pub sample_rate: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Stream {
    pub index: u32,
    pub kind: StreamKind,
    pub codec: String,
    pub codec_tag: String,
    pub profile: String,
    pub attached_pic: bool,
    pub language: Option<String>,
    pub title: Option<String>,
    pub bit_rate: Option<u64>,
    /// Size of an attachment's data (fonts, cover art in Matroska).
    pub extradata_size: Option<u64>,
    pub video: Option<VideoProps>,
    pub audio: Option<AudioProps>,
}

impl Stream {
    /// A real picture track, not cover art.
    pub(crate) fn is_motion_video(&self) -> bool {
        self.kind == StreamKind::Video && !self.attached_pic && self.video.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MediaInfo {
    pub format_name: String,
    pub duration_us: Option<u64>,
    pub bit_rate: Option<u64>,
    pub streams: Vec<Stream>,
    pub chapters: usize,
    /// Global tags present (keys only), to decide how to keep metadata.
    pub tag_keys: Vec<String>,
}

impl MediaInfo {
    pub(crate) fn motion_video(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.is_motion_video())
    }

    /// The stream the preview, dimensions and target-size math follow.
    pub(crate) fn primary_video(&self) -> Option<&Stream> {
        self.motion_video().max_by_key(|s| {
            let v = s.video.as_ref().map_or(0, |v| u64::from(v.width) * u64::from(v.height));
            (v, std::cmp::Reverse(s.index))
        })
    }

    pub(crate) fn duration_secs(&self) -> Option<f64> {
        self.duration_us.map(|us| us as f64 / 1e6).filter(|d| *d > 0.0)
    }

    /// Rejects inputs the pipeline is not sized for.
    pub(crate) fn validate(&self) -> Result<(), CodecError> {
        if self.streams.len() > MAX_STREAMS {
            return Err(CodecError::LimitExceeded(format!(
                "the file has {} streams; Lighter processes at most {MAX_STREAMS}",
                self.streams.len()
            )));
        }
        for v in self.streams.iter().filter_map(|s| s.video.as_ref()) {
            if v.width > MAX_DIMENSION || v.height > MAX_DIMENSION {
                return Err(CodecError::LimitExceeded(format!(
                    "video is {}×{}; the largest supported frame is {MAX_DIMENSION}×{MAX_DIMENSION}",
                    v.width, v.height
                )));
            }
        }
        if !self.streams.iter().any(|s| matches!(s.kind, StreamKind::Video | StreamKind::Audio)) {
            return Err(CodecError::Corrupt("the file contains no video or audio stream".into()));
        }
        Ok(())
    }
}

/// Run ffprobe on `path` and parse its report. HDR mastering metadata that only exists in the
/// bitstream is read from the first frame of the primary video stream.
pub(crate) fn probe(path: &Path, kind: SourceKind, job: &Job<'_>) -> Result<MediaInfo, CodecError> {
    let input = ffmpeg::input_arg(path);
    let args: Vec<std::ffi::OsString> = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-print_format".into(),
        "json=compact=1".into(),
        "-show_format".into(),
        "-show_streams".into(),
        "-show_chapters".into(),
        "-f".into(),
        kind.demuxer().into(),
        "-i".into(),
        input.clone(),
    ];
    let out = ffmpeg::run_probe(args, path, job)?;
    let mut info = parse(&out).map_err(|e| CodecError::Tool(format!("ffprobe printed an unreadable report: {e}")))?;

    let needs_frame_probe = info
        .primary_video()
        .and_then(|s| s.video.as_ref())
        .is_some_and(|v| v.color.is_pq() && (v.mastering.is_none() || v.light.is_none()));
    if needs_frame_probe && let Some(index) = info.primary_video().map(|s| s.index) {
        let args: Vec<std::ffi::OsString> = vec![
            "-hide_banner".into(),
            "-v".into(),
            "error".into(),
            "-print_format".into(),
            "json=compact=1".into(),
            "-select_streams".into(),
            index.to_string().into(),
            "-read_intervals".into(),
            "%+#1".into(),
            "-show_frames".into(),
            // One frame: a single decoder thread, inside any job's budget.
            "-threads".into(),
            "1".into(),
            "-f".into(),
            kind.demuxer().into(),
            "-i".into(),
            input,
        ];
        // The stream-level report is already usable; a failing frame probe only costs the
        // bitstream-level HDR metadata, which the encoders also pass through on their own.
        match ffmpeg::run_probe(args, path, job) {
            Ok(frames) => merge_frame_side_data(&mut info, index, &frames),
            Err(CodecError::Cancelled) => return Err(CodecError::Cancelled),
            Err(e) => tracing::debug!("frame probe failed: {e}"),
        }
    }
    Ok(info)
}

fn merge_frame_side_data(info: &mut MediaInfo, index: u32, json: &[u8]) {
    let Ok(root) = serde_json::from_slice::<Value>(json) else { return };
    let Some(frame) = root.get("frames").and_then(Value::as_array).and_then(|f| f.first()) else { return };
    let Some(video) = info.streams.iter_mut().find(|s| s.index == index).and_then(|s| s.video.as_mut()) else {
        return;
    };
    apply_side_data(video, frame.get("side_data_list"));
}

pub(crate) fn parse(json: &[u8]) -> Result<MediaInfo, serde_json::Error> {
    let root: Value = serde_json::from_slice(json)?;
    let format = root.get("format");
    let streams: Vec<Stream> =
        root.get("streams").and_then(Value::as_array).map(|a| a.iter().map(parse_stream).collect()).unwrap_or_default();
    let format_duration = format.and_then(|f| num(f, "duration")).map(secs_to_us);
    let stream_duration = root
        .get("streams")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| num(s, "duration").map(secs_to_us).or_else(|| tag(s, "DURATION").and_then(|d| clock_to_us(&d))))
        .max();
    Ok(MediaInfo {
        format_name: format.and_then(|f| text(f, "format_name")).unwrap_or_default(),
        duration_us: format_duration.filter(|d| *d > 0).or(stream_duration),
        bit_rate: format.and_then(|f| num(f, "bit_rate")).map(|b| b as u64),
        streams,
        chapters: root.get("chapters").and_then(Value::as_array).map_or(0, Vec::len),
        tag_keys: format
            .and_then(|f| f.get("tags"))
            .and_then(Value::as_object)
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default(),
    })
}

fn parse_stream(s: &Value) -> Stream {
    let kind = match text(s, "codec_type").as_deref() {
        Some("video") => StreamKind::Video,
        Some("audio") => StreamKind::Audio,
        Some("subtitle") => StreamKind::Subtitle,
        Some("data") => StreamKind::Data,
        Some("attachment") => StreamKind::Attachment,
        _ => StreamKind::Other,
    };
    let disposition = |key: &str| s.get("disposition").and_then(|d| d.get(key)).and_then(Value::as_i64) == Some(1);
    let bit_rate = num(s, "bit_rate")
        .or_else(|| tag(s, "BPS").and_then(|b| b.trim().parse().ok()))
        .or_else(|| tag(s, "BPS-eng").and_then(|b| b.trim().parse().ok()))
        .filter(|b| *b > 0.0)
        .map(|b| b as u64);
    let video = (kind == StreamKind::Video).then(|| parse_video(s)).flatten();
    let audio = (kind == StreamKind::Audio).then(|| AudioProps {
        channels: num(s, "channels").map_or(0, |c| c as u32),
        layout: text(s, "channel_layout").filter(|l| !l.is_empty() && l != "unknown"),
        sample_rate: num(s, "sample_rate").map(|r| r as u32),
    });
    Stream {
        index: num(s, "index").map_or(0, |i| i as u32),
        kind,
        codec: text(s, "codec_name").unwrap_or_default(),
        codec_tag: text(s, "codec_tag_string").unwrap_or_default(),
        profile: text(s, "profile").unwrap_or_default(),
        attached_pic: disposition("attached_pic"),
        language: tag(s, "language").filter(|l| !l.is_empty() && l != "und"),
        title: tag(s, "title").or_else(|| tag(s, "name")).filter(|t| !t.is_empty()),
        bit_rate,
        extradata_size: num(s, "extradata_size").map(|n| n as u64),
        video,
        audio,
    }
}

fn parse_video(s: &Value) -> Option<VideoProps> {
    let width = num(s, "width")? as u32;
    let height = num(s, "height")? as u32;
    if width == 0 || height == 0 {
        return None;
    }
    let pix_fmt = text(s, "pix_fmt").unwrap_or_default();
    let raw_bits = text(s, "bits_per_raw_sample").and_then(|b| b.parse::<u8>().ok()).filter(|b| (8..=16).contains(b));
    let fmt_bits = pix_fmt_depth(&pix_fmt);
    let bit_depth = match (fmt_bits, raw_bits) {
        (Some(f), Some(r)) => f.min(r).max(8),
        (Some(f), None) => f,
        (None, Some(r)) => r,
        (None, None) => 8,
    };
    let rate = |key: &str| text(s, key).and_then(|r| ratio(&r)).filter(|(n, d)| *n > 0 && *d > 0);
    let field_order = text(s, "field_order").unwrap_or_default();
    let mut props = VideoProps {
        width,
        height,
        chroma: chroma(&pix_fmt),
        alpha: has_alpha(&pix_fmt),
        pix_fmt,
        bit_depth,
        sar: text(s, "sample_aspect_ratio").and_then(|r| ratio(&r)).filter(|(n, d)| *n > 0 && *d > 0),
        frame_rate: rate("avg_frame_rate").or_else(|| rate("r_frame_rate")),
        interlaced: matches!(field_order.as_str(), "tt" | "bb" | "tb" | "bt"),
        color: Color {
            range: known(text(s, "color_range")),
            primaries: known(text(s, "color_primaries")),
            transfer: known(text(s, "color_transfer")),
            matrix: known(text(s, "color_space")),
            chroma_location: known(text(s, "chroma_location")),
        },
        transform: None,
        mastering: None,
        light: None,
        dovi_profile: None,
    };
    apply_side_data(&mut props, s.get("side_data_list"));
    if props.transform.is_none()
        && let Some(r) = tag(s, "rotate").and_then(|r| r.trim().parse::<f64>().ok())
    {
        // Pre-display-matrix files: `rotate` is clockwise.
        props.transform = transform(-r, false);
    }
    Some(props)
}

fn apply_side_data(v: &mut VideoProps, list: Option<&Value>) {
    for sd in list.and_then(Value::as_array).into_iter().flatten() {
        match text(sd, "side_data_type").as_deref() {
            Some("Display Matrix") => {
                let from_matrix = text(sd, "displaymatrix").and_then(|m| matrix_transform(&m));
                let from_rotation = num(sd, "rotation").and_then(|r| transform(r, false));
                v.transform = from_matrix.or(from_rotation).filter(Transform::is_visible);
            }
            Some("Mastering display metadata") => {
                let xy = |x: &str, y: &str| Some((rational(sd, x)?, rational(sd, y)?));
                let parsed = (|| {
                    Some(Mastering {
                        red: xy("red_x", "red_y")?,
                        green: xy("green_x", "green_y")?,
                        blue: xy("blue_x", "blue_y")?,
                        white: xy("white_point_x", "white_point_y")?,
                        max_luminance: rational(sd, "max_luminance")?,
                        min_luminance: rational(sd, "min_luminance")?,
                    })
                })();
                if let Some(m) = parsed.filter(|m| m.max_luminance > 0.0) {
                    v.mastering = Some(m);
                }
            }
            Some("Content light level metadata") => {
                let cll = num(sd, "max_content").unwrap_or(0.0) as u32;
                let fall = num(sd, "max_average").unwrap_or(0.0) as u32;
                if cll > 0 {
                    v.light = Some((cll, fall));
                }
            }
            Some("DOVI configuration record") => {
                v.dovi_profile = num(sd, "dv_profile").map(|p| p as u8);
            }
            _ => {}
        }
    }
}

fn transform(rotation: f64, hflip: bool) -> Option<Transform> {
    if !rotation.is_finite() {
        return None;
    }
    // Keep the value in (-180, 180] like ffprobe does.
    let mut r = rotation % 360.0;
    if r <= -180.0 {
        r += 360.0;
    } else if r > 180.0 {
        r -= 360.0;
    }
    let r = (r * 100.0).round() / 100.0;
    Some(Transform { rotation: if r == -0.0 { 0.0 } else { r }, hflip })
}

/// Decompose ffprobe's printed display matrix (rows `00000000: a b u`) into rotation and an
/// optional horizontal mirror, the two things `-display_rotation`/`-display_hflip` can rebuild.
fn matrix_transform(printed: &str) -> Option<Transform> {
    let values: Vec<f64> = printed
        .lines()
        .filter_map(|l| l.split_once(':').map(|(_, rest)| rest))
        .flat_map(|rest| rest.split_whitespace().map(|v| v.parse::<f64>()))
        .collect::<Result<_, _>>()
        .ok()?;
    if values.len() != 9 {
        return None;
    }
    let fixed = |v: f64| v / 65_536.0;
    let (mut a, b, mut c, d) = (fixed(values[0]), fixed(values[1]), fixed(values[3]), fixed(values[4]));
    let hflip = a * d - b * c < 0.0;
    if hflip {
        a = -a;
        c = -c;
    }
    let scale0 = a.hypot(c);
    let scale1 = b.hypot(d);
    if scale0 == 0.0 || scale1 == 0.0 {
        return None;
    }
    let rotation = -(b / scale1).atan2(a / scale0).to_degrees();
    transform(rotation, hflip)
}

fn known(v: Option<String>) -> Option<String> {
    v.filter(|s| !matches!(s.as_str(), "" | "unknown" | "reserved" | "unspecified"))
}

fn text(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn num(v: &Value, key: &str) -> Option<f64> {
    match v.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

fn tag(v: &Value, key: &str) -> Option<String> {
    let tags = v.get("tags")?.as_object()?;
    tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).and_then(|(_, v)| v.as_str()).map(str::to_owned)
}

fn rational(v: &Value, key: &str) -> Option<f64> {
    let raw = text(v, key)?;
    let value = match raw.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
            if d == 0.0 {
                return None;
            }
            n / d
        }
        None => raw.trim().parse().ok()?,
    };
    value.is_finite().then_some(value)
}

fn ratio(s: &str) -> Option<(u32, u32)> {
    let (n, d) = s.split_once(['/', ':'])?;
    Some((n.trim().parse().ok()?, d.trim().parse().ok()?))
}

fn secs_to_us(s: f64) -> u64 {
    if s.is_finite() && s > 0.0 { (s * 1e6).round().min(u64::MAX as f64) as u64 } else { 0 }
}

/// Matroska `DURATION` tags: `00:01:02.500000000`.
fn clock_to_us(s: &str) -> Option<u64> {
    let mut parts = s.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(secs_to_us(h * 3600.0 + m * 60.0 + sec)).filter(|us| *us > 0)
}

/// Bits per component of an ffmpeg pixel format name.
pub(crate) fn pix_fmt_depth(name: &str) -> Option<u8> {
    let lower = name.to_ascii_lowercase();
    let base = lower.strip_suffix("le").or_else(|| lower.strip_suffix("be")).unwrap_or(&lower);
    let fixed = match base {
        "p010" | "p210" | "p410" | "y210" | "xv30" | "v30x" | "x2rgb10" | "x2bgr10" | "nv20" => Some(10),
        "p012" | "y212" | "xv36" => Some(12),
        "p016" | "p216" | "p416" | "y216" | "xv48" | "rgb48" | "bgr48" | "rgba64" | "bgra64" | "ayuv64" | "ya16" => {
            Some(16)
        }
        "rgbf16" | "rgbaf16" | "grayf16" => Some(16),
        "rgbf32" | "rgbaf32" | "grayf32" | "gbrpf32" | "gbrapf32" => Some(16),
        "" => None,
        _ => None,
    };
    if fixed.is_some() {
        return fixed;
    }
    if base.is_empty() {
        return None;
    }
    let digits_start = base.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let digits = &base[digits_start..];
    let head = &base[..digits_start];
    if !digits.is_empty() && (head.ends_with('p') || head.ends_with("gray") || head.ends_with("ya")) {
        return digits.parse::<u8>().ok().filter(|d| (1..=32).contains(d));
    }
    Some(8)
}

pub(crate) fn chroma(name: &str) -> Chroma {
    let n = name.to_ascii_lowercase();
    if n.starts_with("nv12") || n.starts_with("nv21") || n.starts_with("p01") || n.contains("420") {
        Chroma::Yuv420
    } else if n.starts_with("nv16")
        || n.starts_with("nv20")
        || n.starts_with("p21")
        || n.starts_with("y21")
        || n.contains("422")
    {
        Chroma::Yuv422
    } else if n.starts_with("nv24")
        || n.starts_with("nv42")
        || n.starts_with("p41")
        || n.starts_with("xv")
        || n.starts_with("ayuv")
        || n.starts_with("vuy")
        || n.contains("444")
    {
        Chroma::Yuv444
    } else if ["gbr", "rgb", "bgr", "argb", "abgr", "0rgb", "0bgr", "x2rgb", "x2bgr"].iter().any(|p| n.starts_with(p)) {
        Chroma::Rgb
    } else if n.starts_with("gray") || n.starts_with("ya") || n.starts_with("mono") {
        Chroma::Gray
    } else {
        Chroma::Other
    }
}

fn has_alpha(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["yuva", "gbrap", "rgba", "bgra", "argb", "abgr", "ayuv", "vuya"].iter().any(|p| n.contains(p))
        || n.starts_with("ya8")
        || n.starts_with("ya16")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "streams": [
        {"index": 0, "codec_name": "hevc", "codec_type": "video", "codec_tag_string": "hvc1", "profile": "Main 10",
         "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le", "sample_aspect_ratio": "1:1",
         "field_order": "progressive", "color_range": "tv", "color_space": "bt2020nc", "color_transfer": "smpte2084",
         "color_primaries": "bt2020", "chroma_location": "left", "r_frame_rate": "60000/1001", "avg_frame_rate": "60000/1001",
         "bits_per_raw_sample": "10", "disposition": {"default": 1, "attached_pic": 0},
         "tags": {"language": "und", "handler_name": "Core Media Video"},
         "side_data_list": [
           {"side_data_type": "Display Matrix", "displaymatrix": "\n00000000:            0       65536           0\n00000001:       -65536           0           0\n00000002:            0           0  1073741824\n", "rotation": -90},
           {"side_data_type": "Mastering display metadata", "red_x": "34000/50000", "red_y": "16000/50000",
            "green_x": "13250/50000", "green_y": "34500/50000", "blue_x": "7500/50000", "blue_y": "3000/50000",
            "white_point_x": "15635/50000", "white_point_y": "16450/50000", "min_luminance": "50/10000", "max_luminance": "10000000/10000"},
           {"side_data_type": "Content light level metadata", "max_content": 1000, "max_average": 400},
           {"side_data_type": "DOVI configuration record", "dv_version_major": 1, "dv_profile": 8, "dv_bl_signal_compatibility_id": 1}
         ]},
        {"index": 1, "codec_name": "aac", "codec_type": "audio", "channels": 2, "channel_layout": "stereo",
         "sample_rate": "48000", "bit_rate": "128000", "tags": {"language": "eng", "title": "Stereo"}},
        {"index": 2, "codec_name": "subrip", "codec_type": "subtitle", "tags": {"language": "fre", "BPS-eng": "88"}},
        {"index": 3, "codec_name": "mjpeg", "codec_type": "video", "width": 600, "height": 600, "pix_fmt": "yuvj420p",
         "disposition": {"attached_pic": 1}},
        {"index": 4, "codec_type": "attachment", "codec_name": "ttf", "extradata_size": 51234},
        {"index": 5, "codec_type": "data", "codec_name": "bin_data", "codec_tag_string": "text"}
      ],
      "chapters": [{"id": 0}, {"id": 1}],
      "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "12.345000", "bit_rate": "40000000",
                 "tags": {"major_brand": "qt  ", "com.apple.quicktime.location.ISO6709": "+40.7-074.0/"}}
    }"#;

    #[test]
    fn parses_streams_and_side_data() {
        let info = parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(info.duration_us, Some(12_345_000));
        assert_eq!(info.chapters, 2);
        assert_eq!(info.streams.len(), 6);
        assert!(info.tag_keys.iter().any(|k| k.starts_with("com.apple")));
        let video = info.primary_video().unwrap();
        assert_eq!(video.index, 0);
        let v = video.video.as_ref().unwrap();
        assert_eq!((v.width, v.height, v.bit_depth), (3840, 2160, 10));
        assert_eq!(v.chroma, Chroma::Yuv420);
        assert!(v.color.is_pq());
        assert_eq!(v.color.matrix.as_deref(), Some("bt2020nc"));
        assert_eq!(v.transform, Some(Transform { rotation: -90.0, hflip: false }));
        assert_eq!(v.display_size(), (2160, 3840));
        let m = v.mastering.unwrap();
        assert!((m.red.0 - 0.68).abs() < 1e-9 && (m.max_luminance - 1000.0).abs() < 1e-9);
        assert!((m.min_luminance - 0.005).abs() < 1e-9);
        assert_eq!(v.light, Some((1000, 400)));
        assert_eq!(v.dovi_profile, Some(8));
        assert!((v.fps().unwrap() - 59.94).abs() < 0.01);
        let audio = &info.streams[1];
        assert_eq!(audio.bit_rate, Some(128_000));
        assert_eq!(audio.language.as_deref(), Some("eng"));
        assert_eq!(audio.title.as_deref(), Some("Stereo"));
        assert_eq!(audio.audio.as_ref().unwrap().channels, 2);
        assert_eq!(info.streams[2].bit_rate, Some(88));
        assert!(info.streams[3].attached_pic);
        assert!(!info.streams[3].is_motion_video());
        assert_eq!(info.streams[4].extradata_size, Some(51_234));
        assert_eq!(info.streams[5].kind, StreamKind::Data);
        info.validate().unwrap();
    }

    #[test]
    fn display_matrix_with_mirror() {
        // rotation_set(90) then hflip negates column 0.
        let printed = "\n00000000:            0      -65536           0\n00000001:       -65536           0           0\n00000002:            0           0  1073741824\n";
        assert_eq!(matrix_transform(printed), Some(Transform { rotation: 90.0, hflip: true }));
        let identity = "00000000: 65536 0 0\n00000001: 0 65536 0\n00000002: 0 0 1073741824";
        assert!(!matrix_transform(identity).unwrap().is_visible());
        assert_eq!(matrix_transform("garbage"), None);
    }

    #[test]
    fn pixel_formats() {
        assert_eq!(pix_fmt_depth("yuv420p"), Some(8));
        assert_eq!(pix_fmt_depth("yuvj420p"), Some(8));
        assert_eq!(pix_fmt_depth("yuv420p10le"), Some(10));
        assert_eq!(pix_fmt_depth("yuv422p10le"), Some(10));
        assert_eq!(pix_fmt_depth("yuva444p12le"), Some(12));
        assert_eq!(pix_fmt_depth("p010le"), Some(10));
        assert_eq!(pix_fmt_depth("gray10le"), Some(10));
        assert_eq!(pix_fmt_depth("gbrp16le"), Some(16));
        assert_eq!(pix_fmt_depth("rgb24"), Some(8));
        assert_eq!(pix_fmt_depth("rgb48le"), Some(16));
        assert_eq!(pix_fmt_depth("nv12"), Some(8));
        assert_eq!(pix_fmt_depth(""), None);
        assert_eq!(chroma("yuv422p10le"), Chroma::Yuv422);
        assert_eq!(chroma("p010le"), Chroma::Yuv420);
        assert_eq!(chroma("yuv444p"), Chroma::Yuv444);
        assert_eq!(chroma("gbrp10le"), Chroma::Rgb);
        assert_eq!(chroma("gray"), Chroma::Gray);
        assert!(has_alpha("yuva444p10le"));
        assert!(!has_alpha("yuv444p10le"));
    }

    #[test]
    fn limits_and_garbage() {
        let huge = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":40000,"height":20}]}"#;
        assert!(matches!(parse(huge.as_bytes()).unwrap().validate(), Err(CodecError::LimitExceeded(_))));
        let empty = parse(br#"{"streams":[],"format":{}}"#).unwrap();
        assert!(matches!(empty.validate(), Err(CodecError::Corrupt(_))));
        assert!(parse(b"not json").is_err());
        // Wrong types are ignored rather than fatal.
        let odd = r#"{"streams":[{"index":"x","codec_type":5,"width":"wide"}],"format":{"duration":"N/A"}}"#;
        let info = parse(odd.as_bytes()).unwrap();
        assert_eq!(info.duration_us, None);
        assert_eq!(info.streams[0].kind, StreamKind::Other);
    }

    #[test]
    fn matroska_duration_tags() {
        let json = r#"{"streams":[{"index":0,"codec_type":"audio","codec_name":"opus","channels":2,
            "tags":{"DURATION":"00:01:02.500000000"}}],"format":{"format_name":"matroska,webm"}}"#;
        assert_eq!(parse(json.as_bytes()).unwrap().duration_us, Some(62_500_000));
    }
}
