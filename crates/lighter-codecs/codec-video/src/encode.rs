//! One `compress` call: probe, preview, then remux (Lossless), constant-quality encode, or
//! target-size encode, with hardware fallback, early exits for files that will not shrink, and
//! a finishing pass that restores rotation metadata.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::bytesize::{format_si, format_si_compact};
use lighter_plugin_sdk::host;
use lighter_plugin_sdk::resize::Request;
use lighter_plugin_sdk::trim::Trim;
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, ProgressSink, ResolvedConfig};

use crate::SourceKind;
use crate::ffmpeg::{self, Ended, Job, Run, SizeWatch, Span};
use crate::gate;
use crate::hardware::{self, Rate};
use crate::params::{AudioChoice, Extraction, Family, Output, Settings};
use crate::plan::{
    self, Action, AudioPolicy, Command, Container, Decisions, Encoder, Muxer, Pass, Sink, VideoMode, VideoSpec,
};
use crate::preview;
use crate::probe::{self, Chroma, MediaInfo, Transform, VideoProps};

mod gif;

/// Share of the target reserved for container overhead (indexes, headers, subtitles).
const OVERHEAD: f64 = 0.015;
/// Overshoot that triggers one corrected re-encode (retry once if more than 3% over).
const OVERSHOOT_RETRY: f64 = 1.03;
/// Below this share of the input size a constant-quality attempt almost never fits a target.
const QUALITY_ATTEMPT_MIN_RATIO: f64 = 0.15;
/// Lowest useful bits per pixel per frame; below it the picture falls apart, so downscale.
const FLOOR_BPP_MODERN: f64 = 0.02;
const FLOOR_BPP_H264: f64 = 0.035;
/// Downscaling stops at this long edge (240p widescreen).
const MIN_LONG_EDGE: f64 = 426.0;
const MIN_VIDEO_BPS: u64 = 32_000;
/// Long clips only: projecting a short clip's size saves too little to risk a wrong call.
const SHRINK_WATCH_MIN_MEDIA_US: u64 = 20_000_000;
const SHRINK_WATCH_FRACTION: f64 = 0.35;
const TARGET_WATCH_FRACTION: f64 = 0.2;
const TARGET_WATCH_MIN_MEDIA_US: u64 = 5_000_000;
/// The note every codec and the core's solver use when the output is larger than the target.
const TARGET_MISSED: &str = "target not reachable";
/// Command-line budget: Windows caps a command line at 32 767 UTF-16 units.
const MAX_COMMAND_LINE: usize = 30_000;
const DOLBY_VISION_DROPPED: &str = "Dolby Vision metadata dropped by the GPU encoder; the HDR base layer is kept";
/// ffmpeg's words for a failed input (demuxer or decoder): a software encode of the same input
/// fails the same way.
const INPUT_FAILURES: &[&str] = &[
    "invalid data found when processing input",
    "error while decoding stream",
    "decoding error",
    "decode error rate",
    "error submitting packet to decoder",
    "error during demuxing",
    "error retrieving a packet from demuxer",
    "error opening input",
];
/// ffmpeg's words for the video encoder itself failing to open or to encode.
const ENCODER_FAILURES: &[&str] = &[
    "error while opening encoder",
    "openencodesessionex failed",
    "encodepicture failed",
    "error submitting video frame to the encoder",
    "error encoding a frame",
];

pub(crate) fn compress(
    kind: SourceKind,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    let job = Job::new(sink);
    job.check()?;
    let settings = Settings::resolve(config);
    let scratch = input.scratch().to_path_buf();
    let source = input
        .materialize()
        .map_err(|e| CodecError::Io(format!("cannot place the input in the scratch directory: {e}")))?;
    let mut info = probe::probe(&source, kind, &job)?;
    info.validate()?;
    let trim = Trim::resolve(config, info.duration_us)?;
    let video = matches!(settings.format, Output::Auto | Output::Video(_));
    if !video && config.output_mode() == lighter_plugin_sdk::common::OutputMode::Overwrite {
        let action = if settings.format == Output::Gif { "save a GIF" } else { "extract audio" };
        return Err(CodecError::Unsupported(format!(
            "Choose Beside to {action} without replacing the original video."
        )));
    }
    if video && settings.audio == AudioChoice::Mute && info.primary_video().is_none() {
        return Err(CodecError::Unsupported("Cannot mute a file with no video track.".into()));
    }
    if video && settings.resize != Request::Off {
        if info.primary_video().is_none() {
            return Err(CodecError::Unsupported("Resize needs a video track.".into()));
        }
        for v in info.motion_video().filter_map(|s| s.video.as_ref()) {
            let Some(plan) = settings.resize.video_plan(v.display_size()) else { continue };
            if settings.lossless() {
                return Err(CodecError::Unsupported(
                    "Choose Balanced or Aggressive to resize video. Lossless copies whole streams.".into(),
                ));
            }
            if v.dovi_profile == Some(5) {
                return Err(CodecError::Unsupported("Dolby Vision profile 5 cannot be resized.".into()));
            }
            if plan.size.0.max(plan.size.1) > probe::MAX_DIMENSION {
                return Err(CodecError::LimitExceeded("Choose a video size up to 16384 px per side.".into()));
            }
        }
    }
    if video && trim.is_some() {
        if config.output_mode() == lighter_plugin_sdk::common::OutputMode::Overwrite
            && info.streams.iter().any(|s| s.kind == probe::StreamKind::Subtitle)
        {
            return Err(CodecError::Unsupported(
                "Trimming omits subtitles. Choose Beside to keep the original video and subtitle tracks.".into(),
            ));
        }
        // Copying from a keyframe can keep footage before the user's cut. Refuse modes that
        // promise stream copy instead of silently changing either the interval or the quality.
        if settings.lossless() {
            return Err(CodecError::Unsupported(
                "Choose Balanced or Aggressive to trim video. Lossless copies whole streams.".into(),
            ));
        }
        if settings.audio == AudioChoice::Copy && info.streams.iter().any(|s| s.kind == probe::StreamKind::Audio) {
            return Err(CodecError::Unsupported(
                "Choose Auto instead of Copy to trim the soundtrack with the video.".into(),
            ));
        }
        if info.motion_video().any(|s| s.video.as_ref().is_some_and(|v| v.dovi_profile == Some(5))) {
            return Err(CodecError::Unsupported(
                "Dolby Vision profile 5 requires stream copy and cannot be trimmed.".into(),
            ));
        }
    }
    job.report(1.0);
    if let Some(edge) = settings.preview_edge {
        preview::emit(&source, kind, &info, &job, edge, settings.threads)?;
    }
    job.report(2.0);
    if let Some(range) = trim {
        info.duration_us = Some(range.duration_us);
    }

    let ctx = Ctx {
        job: &job,
        kind,
        source: &source,
        scratch: &scratch,
        info: &info,
        settings: &settings,
        trim,
        input_len: input.len(),
        extension: input.extension(),
    };
    let mut produced = match settings.format {
        Output::Audio(format) => ctx.extract_audio(format)?,
        Output::Gif => ctx.animated_gif()?,
        _ if settings.lossless() => ctx.lossless()?,
        _ => ctx.optimize()?,
    };
    if let Some(target) = settings.target_bytes.filter(|t| *t < ctx.input_len)
        && !produced.notes.iter().any(|n| n.starts_with(TARGET_MISSED))
    {
        let written = file_len(&produced.path)?;
        if written > target {
            produced.notes.push(over_target(written, target));
        }
    }
    let mut meta = OutputMeta::file(produced.path, produced.extension);
    if let Some((w, h)) = produced.size {
        meta = meta.with_dimensions(w, h);
    }
    meta.duration_ms = info.duration_us.map(|us| us / 1000);
    meta.transformed = ctx.is_transformed(&meta.extension);
    meta.notes = produced.notes;
    job.report(100.0);
    Ok(meta)
}

/// A completed FFmpeg run can still require a retry or a different encode. Only
/// `compress` reports 100 after checking the chosen output.
fn remaining(job: &Job<'_>) -> Span {
    Span::new(job.reported(), 99.0)
}

/// Keep room for a software retry even if the GPU fails at the last frame.
fn encoder_span(span: Span, hardware: bool) -> Span {
    if hardware { span.split(0.9).0 } else { span }
}

/// A preset-quality attempt can finish in full and still exceed the size limit.
/// Keep half the remaining range for the bitrate passes in that case.
fn target_attempt(job: &Job<'_>) -> Span {
    remaining(job).split(0.5).0
}

struct Produced {
    path: PathBuf,
    extension: String,
    notes: Vec<String>,
    /// Display size of the primary video stream in the output.
    size: Option<(u32, u32)>,
}

struct Ctx<'a> {
    job: &'a Job<'a>,
    kind: SourceKind,
    source: &'a Path,
    scratch: &'a Path,
    info: &'a MediaInfo,
    settings: &'a Settings,
    trim: Option<Trim>,
    input_len: u64,
    extension: String,
}

impl Ctx<'_> {
    fn output_path(&self, extension: &str) -> PathBuf {
        self.scratch.join(format!("lighter-out.{extension}"))
    }

    fn stats_prefix(&self) -> PathBuf {
        self.scratch.join("lighter-2pass")
    }

    fn primary(&self) -> Option<&VideoProps> {
        self.info.primary_video().and_then(|s| s.video.as_ref())
    }

    /// Display size of the primary video when copied.
    fn source_size(&self) -> Option<(u32, u32)> {
        self.primary().map(VideoProps::display_size)
    }

    /// Display size of the primary video after an explicit edit or a size-target downscale.
    fn encoded_size(&self, scale: Option<f64>) -> Option<(u32, u32)> {
        self.primary().map(|v| {
            self.settings
                .resize
                .video_plan(v.display_size())
                .map_or_else(|| plan::encoded_display(v, scale), |p| p.size)
        })
    }

    fn resized(&self) -> bool {
        self.info
            .motion_video()
            .filter_map(|s| s.video.as_ref())
            .any(|v| self.settings.resize.video_plan(v.display_size()).is_some())
    }

    fn memory(&self, video: Option<&VideoSpec>) -> u64 {
        let (w, h) = self
            .info
            .motion_video()
            .filter_map(|s| s.video.as_ref())
            .flat_map(|v| [(v.width, v.height), plan::frame_size(v, self.settings.resize, None)])
            .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
            .unwrap_or((0, 0));
        plan::memory_limit(video, w, h)
    }

    fn rest(&self) -> Span {
        remaining(self.job)
    }

    fn format_changed(&self, extension: &str) -> bool {
        !extension.is_empty() && !extension.eq_ignore_ascii_case(&self.extension)
    }

    fn is_transformed(&self, extension: &str) -> bool {
        self.trim.is_some()
            || self.resized()
            || (self.settings.format != Output::Auto && self.format_changed(extension))
            || (self.settings.audio == AudioChoice::Mute
                && self.info.streams.iter().any(|s| s.kind == probe::StreamKind::Audio))
    }

    fn container(&self) -> Container {
        let settings = self.settings;
        if let Output::Video(target) = settings.format {
            return plan::selected_container(target, settings.family, settings.lossless());
        }
        plan::container(self.kind, &self.extension, settings.family, settings.lossless())
    }

    /// Extract the first audio track into a separate file. The output format takes precedence
    /// over video-specific audio settings, including an inherited Mute or Copy.
    fn extract_audio(&self, format: Extraction) -> Result<Produced, CodecError> {
        let audio = self
            .info
            .streams
            .iter()
            .find(|s| s.kind == probe::StreamKind::Audio)
            .ok_or_else(|| CodecError::Unsupported("This video has no audio track to extract.".into()))?;
        let extension = format.extension();
        let path = self.output_path(extension);
        let mut args = plan::audio_track(self.source, self.kind, audio.index, self.settings, self.trim);
        match format {
            Extraction::Mp3 if self.settings.lossless() => {
                if audio.codec != "mp3" || self.trim.is_some() {
                    return Err(CodecError::Unsupported(
                        "Choose WAV or FLAC for lossless audio, or use Balanced or Aggressive to encode MP3.".into(),
                    ));
                }
                args.extend(["-c:a", "copy"].map(OsString::from));
            }
            Extraction::Mp3 => {
                let preferred = if self.settings.thorough() { 128 } else { 192 };
                let rate = match (self.settings.target_bytes, self.info.duration_secs()) {
                    (Some(target), Some(duration)) => {
                        let budget = target as f64 * (1.0 - OVERHEAD) * 8.0 / duration / 1000.0;
                        [192, 160, 128, 112, 96, 80, 64]
                            .into_iter()
                            .find(|&kbps| kbps <= preferred && f64::from(kbps) <= budget)
                            .unwrap_or(64)
                    }
                    _ => preferred,
                };
                args.extend(["-c:a", "libmp3lame", "-b:a", &format!("{rate}k")].map(OsString::from));
                if audio.audio.as_ref().is_some_and(|a| a.channels > 2) {
                    args.extend(["-ac", "2"].map(OsString::from));
                }
            }
            Extraction::Wav => args.extend(["-c:a", "pcm_s24le", "-rf64", "auto"].map(OsString::from)),
            Extraction::Flac => args.extend(["-c:a", "flac"].map(OsString::from)),
        }
        args.extend(["-f", extension, "-progress", "pipe:1", "-stats_period", "0.5"].map(OsString::from));
        args.push(ffmpeg::input_arg(&path));
        self.run(args, None, vec![self.source.to_path_buf()], self.rest(), None, None)?;
        let notes = vec![format!("Extracted the first audio track as {}", extension.to_ascii_uppercase())];
        Ok(Produced { path, extension: extension.into(), notes, size: None })
    }

    /// Lossless copies each retained picture and soundtrack, or refuses an incompatible muxer.
    fn lossless(&self) -> Result<Produced, CodecError> {
        let c = self.container();
        let policy = if self.settings.audio == AudioChoice::Mute {
            self.audio_policy(None)
        } else {
            if c.muxer != self.kind.muxer()
                && self
                    .info
                    .streams
                    .iter()
                    .any(|s| s.kind == probe::StreamKind::Audio && !c.muxer.audio_copy_ok(&s.codec))
            {
                return Err(CodecError::Unsupported(format!(
                    "Choose Balanced or Aggressive to convert this soundtrack for {}.",
                    c.muxer.label()
                )));
            }
            AudioPolicy::CopyAll
        };
        let decisions = plan::decide(self.info, c.muxer, VideoMode::Copy, policy).map_err(CodecError::Unsupported)?;
        let out = self.output_path(&c.extension);
        self.produce(&decisions, c.muxer, None, &out, self.rest(), None)?;
        if !self.is_transformed(&c.extension) && file_len(&out)? >= self.input_len {
            let _ = fs::remove_file(&out);
            return Err(CodecError::AlreadyOptimal("remuxing did not reduce the file size".into()));
        }
        let mut notes = vec!["remuxed without re-encoding".to_owned()];
        notes.extend(decisions.notes);
        self.note_target(&out, &mut notes, "Lossless never re-encodes")?;
        Ok(Produced { path: out, extension: c.extension, notes, size: self.source_size() })
    }

    fn optimize(&self) -> Result<Produced, CodecError> {
        let mut c = self.container();
        let Some(primary) = self.info.primary_video().and_then(|s| s.video.as_ref()) else {
            return self.audio_only(c);
        };
        if primary.dovi_profile == Some(5) {
            // Profile 5 carries IPT-PQ-c2 with no backward-compatible base layer; a re-encode
            // that drops or misplaces its RPU turns colours green and purple.
            let mut produced =
                self.remux(&c, "Dolby Vision profile 5 has no compatible base layer; remuxed without re-encoding")?;
            produced.notes.splice(0..0, c.notes.drain(..));
            return Ok(produced);
        }

        let mut notes = std::mem::take(&mut c.notes);
        let ten_bit = self.bit_depth(c.family, &mut notes);
        self.source_notes(c.family, ten_bit, &mut notes);
        let mut encoder = self.choose_encoder(c.family, ten_bit)?;
        if encoder.is_hardware() && primary.dovi_profile.is_some() {
            notes.push(DOLBY_VISION_DROPPED.to_owned());
        }

        let target = self.settings.target_bytes.filter(|t| *t < self.input_len);
        let produced = match (target, self.info.duration_secs()) {
            (Some(target), Some(duration)) => {
                self.to_target(&c, &mut encoder, ten_bit, target, duration, &mut notes)?
            }
            (Some(_), None) => {
                notes.push("the file has no duration to plan a target size; encoded at constant quality".to_owned());
                self.constant_quality(&c, &mut encoder, ten_bit, &mut notes)?
            }
            (None, _) => self.constant_quality(&c, &mut encoder, ten_bit, &mut notes)?,
        };
        Ok(produced)
    }

    /// 10-bit output for sources above 8 bits. H.264 is the exception for SDR: High 10 decodes
    /// in software only on most phones, TVs and browsers, which defeats choosing H.264.
    fn bit_depth(&self, family: Family, notes: &mut Vec<String>) -> bool {
        let deep = || self.info.motion_video().filter_map(|s| s.video.as_ref()).filter(|v| v.bit_depth > 8);
        if deep().next().is_none() {
            return false;
        }
        if family == Family::H264 && !deep().any(|v| v.color.is_hdr()) {
            notes.push("10-bit SDR → 8-bit H.264: 10-bit H.264 plays on few devices".to_owned());
            return false;
        }
        true
    }

    fn choose_encoder(&self, family: Family, ten_bit: bool) -> Result<Encoder, CodecError> {
        let gpu_sized = self.info.motion_video().filter_map(|s| s.video.as_ref()).all(|v| {
            let (w, h) = plan::frame_size(v, self.settings.resize, None);
            hardware::fits(family, w, h)
        });
        if self.settings.hardware
            && gpu_sized
            && let Some(hw) = hardware::select(family, ten_bit, self.job)?
        {
            return Ok(Encoder::Hardware(hw));
        }
        Ok(Encoder::Software(family))
    }

    fn source_notes(&self, family: Family, ten_bit: bool, notes: &mut Vec<String>) {
        let Some(stream) = self.info.primary_video() else { return };
        let Some(v) = stream.video.as_ref() else { return };
        let depth = if ten_bit { " 10-bit" } else { "" };
        match v.chroma {
            Chroma::Yuv422 | Chroma::Yuv444 => {
                let sampling = if v.chroma == Chroma::Yuv422 { "4:2:2" } else { "4:4:4" };
                let source = if stream.codec == "prores" { format!("ProRes {sampling}") } else { sampling.to_owned() };
                notes.push(format!("{source} → {}{depth} 4:2:0 for playback everywhere", family.label()));
            }
            Chroma::Rgb => notes.push("RGB converted to BT.709 YUV".to_owned()),
            _ => {}
        }
        if v.alpha {
            notes.push("alpha channel dropped: H.265, AV1 and H.264 players ignore transparency".to_owned());
        }
        if self.info.motion_video().filter_map(|s| s.video.as_ref()).any(|v| v.interlaced) {
            notes.push("deinterlaced".to_owned());
        }
    }

    fn audio_policy(&self, budget: Option<u64>) -> AudioPolicy {
        AudioPolicy::Choice { choice: self.settings.audio, budget, trim: self.trim.is_some() }
    }

    /// No picture to encode: keep the container, treat audio per AUDIO.
    fn audio_only(&self, c: Container) -> Result<Produced, CodecError> {
        let budget = match (self.settings.target_bytes.filter(|t| *t < self.input_len), self.info.duration_secs()) {
            (Some(target), Some(duration)) => Some((target as f64 * (1.0 - OVERHEAD) * 8.0 / duration) as u64),
            _ => None,
        };
        let policy = self.audio_policy(budget);
        let decisions = plan::decide(self.info, c.muxer, VideoMode::Copy, policy).map_err(CodecError::Unsupported)?;
        let out = self.output_path(&c.extension);
        self.produce(&decisions, c.muxer, None, &out, self.rest(), None)?;
        if !self.is_transformed(&c.extension) && file_len(&out)? >= self.input_len {
            let _ = fs::remove_file(&out);
            return Err(CodecError::AlreadyOptimal("re-encoding did not reduce the file size".into()));
        }
        let mut notes = c.notes;
        notes.push("no video stream; audio only".to_owned());
        notes.extend(decisions.notes);
        Ok(Produced { path: out, extension: c.extension, notes, size: None })
    }

    /// Copy the video, apply the audio/subtitle/metadata rules.
    fn remux(&self, c: &Container, why: &str) -> Result<Produced, CodecError> {
        let policy = self.audio_policy(None);
        let decisions = plan::decide(self.info, c.muxer, VideoMode::Copy, policy).map_err(CodecError::Unsupported)?;
        let out = self.scratch.join(format!("lighter-remux.{}", c.extension));
        self.produce(&decisions, c.muxer, None, &out, self.rest(), None)?;
        let mut notes = vec![why.to_owned()];
        notes.extend(decisions.notes);
        Ok(Produced { path: out, extension: c.extension.clone(), notes, size: self.source_size() })
    }

    fn can_remux(&self, c: &Container) -> bool {
        // A requested conversion is still meaningful if the new encoding is larger.
        !self.format_changed(&c.extension)
            && self.trim.is_none()
            && !self.resized()
            && plan::decide(self.info, c.muxer, VideoMode::Copy, self.audio_policy(None)).is_ok()
    }

    fn spec(&self, encoder: &Encoder, rate: Rate, pass: Option<Pass>, ten_bit: bool, scale: Option<f64>) -> VideoSpec {
        VideoSpec {
            encoder: encoder.clone(),
            rate,
            pass,
            stats: self.stats_prefix(),
            ten_bit,
            resize: self.settings.resize,
            scale,
            threads: self.settings.threads,
            thorough: self.settings.thorough(),
        }
    }

    fn constant_quality(
        &self,
        c: &Container,
        encoder: &mut Encoder,
        ten_bit: bool,
        notes: &mut Vec<String>,
    ) -> Result<Produced, CodecError> {
        let remuxable = self.can_remux(c);
        let transformed = self.is_transformed(&c.extension);
        let watch =
            (remuxable && self.info.duration_us.is_some_and(|d| d >= SHRINK_WATCH_MIN_MEDIA_US)).then_some(SizeWatch {
                limit_bytes: self.input_len,
                min_fraction: SHRINK_WATCH_FRACTION,
                min_media_us: SHRINK_WATCH_MIN_MEDIA_US,
            });
        let span = if remuxable { self.rest().split(0.97).0 } else { self.rest() };
        let (ended, decisions, out) = self.quality_encode(c, encoder, ten_bit, watch, span, notes)?;
        match ended {
            Ended::OverLimit { projected } => {
                let why = format!(
                    "already compact: re-encoding projected {} for a {} file, so it was remuxed without re-encoding",
                    format_si(projected),
                    format_si(self.input_len)
                );
                let mut produced = self.remux(c, &why)?;
                if !self.is_transformed(&produced.extension) && file_len(&produced.path)? >= self.input_len {
                    let _ = fs::remove_file(&produced.path);
                    return Err(CodecError::AlreadyOptimal("already compact".into()));
                }
                produced.notes.splice(0..0, notes.drain(..));
                Ok(produced)
            }
            Ended::Done => {
                let size = file_len(&out)?;
                if size >= self.input_len && remuxable {
                    let _ = fs::remove_file(&out);
                    let mut produced =
                        self.remux(c, "re-encoding did not reduce the size, so it was remuxed without re-encoding")?;
                    if !self.is_transformed(&produced.extension) && file_len(&produced.path)? >= self.input_len {
                        let _ = fs::remove_file(&produced.path);
                        return Err(CodecError::AlreadyOptimal("re-encoding did not reduce the file size".into()));
                    }
                    produced.notes.splice(0..0, notes.drain(..));
                    return Ok(produced);
                }
                if size >= self.input_len && !transformed {
                    let _ = fs::remove_file(&out);
                    return Err(CodecError::AlreadyOptimal("re-encoding did not reduce the file size".into()));
                }
                notes.insert(0, encoder_note(encoder, ten_bit, Rate::Quality(self.settings.crf)));
                notes.extend(decisions.notes);
                Ok(Produced {
                    path: out,
                    extension: c.extension.clone(),
                    notes: std::mem::take(notes),
                    size: self.encoded_size(None),
                })
            }
        }
    }

    /// Constant-quality encode with a software retry when the GPU encoder fails mid-run.
    fn quality_encode(
        &self,
        c: &Container,
        encoder: &mut Encoder,
        ten_bit: bool,
        watch: Option<SizeWatch>,
        span: Span,
        notes: &mut Vec<String>,
    ) -> Result<(Ended, Decisions, PathBuf), CodecError> {
        let policy = self.audio_policy(None);
        let decisions = plan::decide(self.info, c.muxer, VideoMode::Encode, policy).map_err(CodecError::Unsupported)?;
        let out = self.output_path(&c.extension);
        let ended = with_fallback(encoder, ten_bit, notes, |encoder| {
            let spec = self.spec(encoder, Rate::Quality(self.settings.crf), None, ten_bit, None);
            // A fallback must stay within the original attempt's range.
            let span = encoder_span(Span::new(self.job.reported(), span.hi), encoder.is_hardware());
            self.produce(&decisions, c.muxer, Some(&spec), &out, span, watch)
        })?;
        Ok((ended, decisions, out))
    }

    fn to_target(
        &self,
        c: &Container,
        encoder: &mut Encoder,
        ten_bit: bool,
        target: u64,
        duration: f64,
        notes: &mut Vec<String>,
    ) -> Result<Produced, CodecError> {
        // The preset quality may already fit; a size watch stops the attempt early when not.
        if target as f64 >= self.input_len as f64 * QUALITY_ATTEMPT_MIN_RATIO {
            let watch = SizeWatch {
                limit_bytes: target,
                min_fraction: TARGET_WATCH_FRACTION,
                min_media_us: TARGET_WATCH_MIN_MEDIA_US.min(self.info.duration_us.unwrap_or(0) / 2),
            };
            let span = target_attempt(self.job);
            let (ended, decisions, out) = self.quality_encode(c, encoder, ten_bit, Some(watch), span, notes)?;
            if ended == Ended::Done {
                if file_len(&out)? <= target {
                    notes.insert(0, encoder_note(encoder, ten_bit, Rate::Quality(self.settings.crf)));
                    notes.extend(decisions.notes);
                    return Ok(Produced {
                        path: out,
                        extension: c.extension.clone(),
                        notes: std::mem::take(notes),
                        size: self.encoded_size(None),
                    });
                }
                let _ = fs::remove_file(&out);
            }
        }
        self.bitrate_encode(c, encoder, ten_bit, target, duration, notes)
    }

    /// Video_bps = target·8/duration − audio_bps, two-pass in software, constrained
    /// VBR on GPUs, one corrected retry on overshoot.
    fn bitrate_encode(
        &self,
        c: &Container,
        encoder: &mut Encoder,
        ten_bit: bool,
        target: u64,
        duration: f64,
        notes: &mut Vec<String>,
    ) -> Result<Produced, CodecError> {
        let attachments: u64 = if c.muxer == Muxer::Matroska {
            self.info
                .streams
                .iter()
                .filter(|s| s.kind == probe::StreamKind::Attachment)
                .filter_map(|s| s.extradata_size)
                .sum()
        } else {
            0
        };
        let usable = (target.saturating_sub(attachments) as f64) * (1.0 - OVERHEAD);
        let total_bps = usable * 8.0 / duration;
        let budget = (self.settings.audio == AudioChoice::Auto).then_some((total_bps * 0.2) as u64);
        let policy = self.audio_policy(budget);
        let decisions = plan::decide(self.info, c.muxer, VideoMode::Encode, policy).map_err(CodecError::Unsupported)?;
        let audio_bps = decisions.audio_bps(self.info) as f64;
        let mut video_bps = (total_bps - audio_bps).max(0.0) as u64;

        let mut scale = None;
        if self.settings.resize == Request::Off
            && let Some(v) = self.primary()
        {
            let fps = v.fps().unwrap_or(30.0);
            let bpp = if encoder.family() == Family::H264 { FLOOR_BPP_H264 } else { FLOOR_BPP_MODERN };
            let floor = f64::from(v.width) * f64::from(v.height) * fps * bpp;
            if (video_bps as f64) < floor {
                let long_edge = f64::from(v.width.max(v.height));
                let factor = (video_bps as f64 / floor).sqrt().max((MIN_LONG_EDGE / long_edge).min(1.0));
                if factor < 0.95 {
                    scale = Some(factor);
                    let (dw, dh) = plan::encoded_display(v, scale);
                    notes.push(format!("downscaled to {dw}×{dh} to fit the target size"));
                }
            }
        }
        let size = self.encoded_size(scale);
        if video_bps < MIN_VIDEO_BPS {
            notes.push(format!(
                "target too small for this duration; video encoded at the minimum {} kbps",
                MIN_VIDEO_BPS / 1000
            ));
            video_bps = MIN_VIDEO_BPS;
        }

        let out = self.output_path(&c.extension);
        let planned_bps = video_bps;
        let (mut main, mut verify) = encoder_span(self.rest(), encoder.is_hardware()).split(0.9);
        let mut stats_ready = false;
        let mut corrected = false;
        let written = loop {
            let span = if corrected { verify } else { main };
            let rate = constrained(video_bps);
            match self.bitrate_pass(c, encoder, &decisions, &out, rate, ten_bit, scale, span, stats_ready) {
                Err(e) if encoder.is_hardware() && gpu_failure(&e) => {
                    fall_back_to_software(encoder, ten_bit, &e, notes);
                    // Software starts over at the planned rate: a correction so far measured the
                    // GPU encoder's overshoot, not its own.
                    (main, verify) = self.rest().split(0.9);
                    video_bps = planned_bps;
                    stats_ready = false;
                    corrected = false;
                    continue;
                }
                result => result?,
            }
            stats_ready = encoder.two_pass();
            let written = file_len(&out)?;
            if corrected || written as f64 <= target as f64 * OVERSHOOT_RETRY {
                break written;
            }
            // One corrected re-encode. Attribute the whole overshoot to video: it also absorbs
            // misjudged audio rates.
            let excess_bps = (written - target) as f64 * 8.0 / duration * 1.02;
            video_bps = ((video_bps as f64 - excess_bps).max(MIN_VIDEO_BPS as f64)) as u64;
            corrected = true;
        };
        self.remove_stats();
        if !self.is_transformed(&c.extension) && written >= self.input_len {
            let _ = fs::remove_file(&out);
            return Err(CodecError::AlreadyOptimal("target size encode was not smaller than the input".into()));
        }
        if written > target {
            notes.push(over_target(written, target));
        }
        let rate = constrained(video_bps);
        notes.insert(0, encoder_note(encoder, ten_bit, rate));
        notes.extend(decisions.notes);
        Ok(Produced { path: out, extension: c.extension.clone(), notes: std::mem::take(notes), size })
    }

    /// One bitrate encode: both passes for two-pass encoders (pass 2 only when the first-pass
    /// statistics already exist), otherwise a single pass.
    #[allow(clippy::too_many_arguments)]
    fn bitrate_pass(
        &self,
        c: &Container,
        encoder: &Encoder,
        decisions: &Decisions,
        out: &Path,
        rate: Rate,
        ten_bit: bool,
        scale: Option<f64>,
        span: Span,
        stats_ready: bool,
    ) -> Result<(), CodecError> {
        let span = Span::new(self.job.reported().max(span.lo), span.hi);
        if !encoder.two_pass() {
            let spec = self.spec(encoder, rate, None, ten_bit, scale);
            return self.produce(decisions, c.muxer, Some(&spec), out, span, None).map(|_| ());
        }
        let (first, second) = if stats_ready { (None, span) } else { (Some(span.split(0.4).0), span.split(0.4).1) };
        if let Some(first) = first {
            let spec = self.spec(encoder, rate, Some(Pass::First), ten_bit, scale);
            let feed = self.feed_path();
            let command = Command {
                input: self.source,
                kind: self.kind,
                info: self.info,
                decisions,
                muxer: c.muxer,
                video: Some(&spec),
                metadata: self.settings.metadata,
                trim: self.trim,
                sink: Sink::Null,
                decoder_threads: spec.threads,
                feed: Some(&feed),
                stream_titles: true,
            };
            let args = command_line(command)?;
            self.run(args, Some(&spec), vec![self.source.to_path_buf()], first, None, Some(feed))?;
        }
        let spec = self.spec(encoder, rate, Some(Pass::Second), ten_bit, scale);
        self.produce(decisions, c.muxer, Some(&spec), out, second, None).map(|_| ())
    }

    fn remove_stats(&self) {
        let Ok(entries) = fs::read_dir(self.scratch) else { return };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("lighter-2pass") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Writes `output` with one ffmpeg run, plus a stream-copy finishing pass when encoded video
    /// carried a display rotation that encoding cannot preserve.
    fn produce(
        &self,
        decisions: &Decisions,
        muxer: Muxer,
        video: Option<&VideoSpec>,
        output: &Path,
        span: Span,
        watch: Option<SizeWatch>,
    ) -> Result<Ended, CodecError> {
        let transforms: Vec<(usize, Transform)> = if video.is_some() {
            decisions
                .streams
                .iter()
                .enumerate()
                .filter(|(_, d)| d.action == Action::EncodeVideo)
                .filter_map(|(j, d)| {
                    let s = self.info.streams.iter().find(|s| s.index == d.input)?;
                    Some((j, s.video.as_ref()?.transform?))
                })
                .collect()
        } else {
            Vec::new()
        };
        let finish = transforms.is_empty();
        let stage = if finish {
            output.to_path_buf()
        } else {
            let ext = output.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
            self.scratch.join(format!("lighter-stage.{ext}"))
        };
        let (encode_span, finish_span) = if finish { (span, span) } else { span.split(0.97) };
        let feed = video.map(|_| self.feed_path());
        let command = Command {
            input: self.source,
            kind: self.kind,
            info: self.info,
            decisions,
            muxer,
            video,
            metadata: self.settings.metadata,
            trim: self.trim,
            sink: Sink::File { path: stage.clone(), finish },
            decoder_threads: self.settings.threads,
            feed: feed.as_deref(),
            stream_titles: true,
        };
        let args = command_line(command)?;
        let ended = self.run(args, video, vec![self.source.to_path_buf()], encode_span, watch, feed);
        match ended {
            Ok(Ended::Done) => {}
            other => {
                let _ = fs::remove_file(&stage);
                return other;
            }
        }
        if !finish {
            let hevc: Vec<usize> = decisions
                .streams
                .iter()
                .enumerate()
                .filter(|(_, d)| {
                    let s = self.info.streams.iter().find(|s| s.index == d.input);
                    match d.action {
                        Action::EncodeVideo => video.is_some_and(|v| v.encoder.family() == Family::Hevc),
                        Action::Copy => s.is_some_and(|s| s.codec == "hevc" && s.is_motion_video()),
                        _ => false,
                    }
                })
                .map(|(j, _)| j)
                .collect();
            let args = plan::finishing(&stage, output, muxer, &transforms, &hevc, self.info, self.settings.metadata);
            let result = self.run(args, None, vec![stage.clone()], finish_span, None, None);
            let _ = fs::remove_file(&stage);
            result?;
        }
        Ok(Ended::Done)
    }

    /// Runs ffmpeg holding the resource the encoder needs: a GPU session permit or
    /// a software-encoder slot.
    fn run(
        &self,
        args: Vec<OsString>,
        video: Option<&VideoSpec>,
        read: Vec<PathBuf>,
        span: Span,
        watch: Option<SizeWatch>,
        feed: Option<PathBuf>,
    ) -> Result<Ended, CodecError> {
        let hardware = video.is_some_and(|v| v.encoder.is_hardware());
        let _gpu = hardware.then(|| host::host().acquire_hw_video());
        let _cpu = match video {
            Some(v) if !v.encoder.is_hardware() => Some(gate::software().acquire(self.job)?),
            _ => None,
        };
        let run = Run {
            args,
            read,
            write: vec![self.scratch.to_path_buf()],
            duration_us: self.info.duration_us,
            hardware,
            memory: self.memory(video),
            span,
            watch,
            feed,
        };
        ffmpeg::encode(self.job, &run)
    }

    fn feed_path(&self) -> PathBuf {
        self.scratch.join("lighter-feed.txt")
    }

    fn note_target(&self, out: &Path, notes: &mut Vec<String>, why: &str) -> Result<(), CodecError> {
        if let Some(target) = self.settings.target_bytes {
            let written = file_len(out)?;
            if written > target {
                notes.push(format!("{TARGET_MISSED}: {why} and the result is {}", format_si(written)));
            }
        }
        Ok(())
    }
}

/// Builds the command, dropping re-added stream titles when the line would be too long for the
/// OS. Only a file with hundreds of titled streams gets there.
fn command_line(mut command: Command<'_>) -> Result<Vec<OsString>, CodecError> {
    let args = plan::build(&command);
    if command_length(&args) <= MAX_COMMAND_LINE {
        return Ok(args);
    }
    command.stream_titles = false;
    let args = plan::build(&command);
    if command_length(&args) <= MAX_COMMAND_LINE {
        tracing::warn!("stream titles not carried over: the ffmpeg command line would be too long");
        return Ok(args);
    }
    Err(CodecError::LimitExceeded(format!(
        "the file has too many streams for one ffmpeg command ({} arguments)",
        args.len()
    )))
}

/// Upper bound of the quoted Windows command line: WTF-8 bytes are never fewer than UTF-16
/// units, and quotes or backslashes may each need an escape.
fn command_length(args: &[OsString]) -> usize {
    args.iter()
        .map(|a| {
            let bytes = a.as_encoded_bytes();
            bytes.len() + 3 + bytes.iter().filter(|b| matches!(b, b'"' | b'\\')).count()
        })
        .sum()
}

fn over_target(written: u64, target: u64) -> String {
    format!(
        "{TARGET_MISSED}: {} is {:.1}% over the {} target",
        format_si(written),
        (written as f64 / target as f64 - 1.0) * 100.0,
        format_si_compact(target)
    )
}

/// Runs `attempt` with `encoder`, and once more in software when a GPU encoder failed in a way
/// software does not ([`gpu_failure`]).
fn with_fallback<T>(
    encoder: &mut Encoder,
    ten_bit: bool,
    notes: &mut Vec<String>,
    mut attempt: impl FnMut(&Encoder) -> Result<T, CodecError>,
) -> Result<T, CodecError> {
    match attempt(encoder) {
        Err(e) if encoder.is_hardware() && gpu_failure(&e) => {
            fall_back_to_software(encoder, ten_bit, &e, notes);
            attempt(encoder)
        }
        result => result,
    }
}

/// Switches a job whose GPU encoder failed to software, and stops using that encoder for the
/// rest of the process. The note stays short; the driver's message goes to the log.
fn fall_back_to_software(encoder: &mut Encoder, ten_bit: bool, error: &CodecError, notes: &mut Vec<String>) {
    let Encoder::Hardware(hw) = &*encoder else { return };
    tracing::warn!("{} failed, encoding in software: {error}", hw.name());
    hardware::demote(hw, ten_bit);
    // Software keeps what the GPU encoder would have dropped.
    notes.retain(|n| n != DOLBY_VISION_DROPPED);
    notes.push(format!("{} failed; encoded in software", encoder.label()));
    *encoder = Encoder::Software(encoder.family());
}

/// Constrained VBR around `bps`: peaks of 1.5× within a two-second buffer.
fn constrained(bps: u64) -> Rate {
    Rate::Bitrate { average: bps, max: bps * 3 / 2, buffer: bps * 2 }
}

/// Errors of a GPU encode after which a software encode of the same input can still succeed:
/// the encoder would not open, or its driver failed mid-run. A failed input (corrupt, or failing
/// in the demuxer or decoder), a job limit, the disk or a cancellation would fail software the
/// same way, so it is not encoded twice.
fn gpu_failure(e: &CodecError) -> bool {
    let says = |message: &str, words: &[&str]| {
        let message = message.to_ascii_lowercase();
        words.iter().any(|w| message.contains(w))
    };
    match e {
        CodecError::Tool(m) | CodecError::Other(m) => !says(m, INPUT_FAILURES),
        // ffmpeg's "out of memory" reads as a job limit, but from an encoder that would not open
        // or encode it is the GPU's: NVENC reports a full session table that way.
        CodecError::LimitExceeded(m) => says(m, ENCODER_FAILURES) && !says(m, INPUT_FAILURES),
        CodecError::Corrupt(_)
        | CodecError::Unsupported(_)
        | CodecError::AlreadyOptimal(_)
        | CodecError::EngineUnavailable(_)
        | CodecError::Cancelled
        | CodecError::Io(_) => false,
    }
}

/// The first note: what was encoded, how, and at which quality or rate ("H.265 10-bit · x265 · CRF 24").
fn encoder_note(encoder: &Encoder, ten_bit: bool, rate: Rate) -> String {
    let depth = if ten_bit { " 10-bit" } else { "" };
    let rate = match rate {
        Rate::Quality(q) if encoder.is_hardware() => format!("quality {q}"),
        Rate::Quality(q) => format!("CRF {q}"),
        Rate::Bitrate { average, .. } if encoder.two_pass() => format!("2-pass {} kbps", average / 1000),
        Rate::Bitrate { average, .. } => format!("VBR {} kbps", average / 1000),
    };
    format!("{}{depth} · {} · {rate}", encoder.family().label(), encoder.label())
}

fn file_len(path: &Path) -> Result<u64, CodecError> {
    fs::metadata(path).map(|m| m.len()).map_err(|e| CodecError::Io(format!("cannot read the encoded file: {e}")))
}

/// The process-spawning test host of the integration tests, with its stand-in GPU encoder.
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_host;

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, MutexGuard};

    use lighter_plugin_sdk::ParamValue;
    use lighter_plugin_sdk::host::ToolOutput;

    use super::test_host::{self as common, CommandHost, Config, Gpu, Recorder};
    use super::*;

    #[test]
    fn video_progress_has_room_after_a_full_quality_attempt() {
        let sink = Recorder::default();
        let job = Job::new(&sink);
        job.report(2.0);
        job.report(target_attempt(&job).hi);
        let (main, correction) = remaining(&job).split(0.9);
        let (first, second) = main.split(0.4);
        for span in [first, second, correction] {
            let before = job.reported();
            job.report(span.hi);
            assert!(job.reported() > before && job.reported() < 100.0);
        }
        job.report(100.0);
        let values = sink.progress.lock().unwrap();
        assert_eq!(values.last(), Some(&100));
        assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn video_progress_reserves_a_retry_after_late_gpu_failure() {
        let sink = Recorder::default();
        let job = Job::new(&sink);
        let attempt = target_attempt(&job);
        job.report(encoder_span(attempt, true).hi);
        let gpu_end = job.reported();
        job.report(encoder_span(Span::new(gpu_end, attempt.hi), false).hi);
        assert!(job.reported() > gpu_end && job.reported() < 99.0);
        let gpu = encoder_span(remaining(&job), true);
        job.report(gpu.hi);
        let retry = remaining(&job);
        assert!(retry.hi > retry.lo && retry.hi < 100.0);
    }
    use crate::hardware::{HwEncoder, Vendor};

    #[test]
    fn command_length_counts_quoting() {
        let args: Vec<OsString> = ["-i", "a b", "say \"hi\"", "C:\\dir"].map(OsString::from).to_vec();
        assert_eq!(command_length(&args), (2 + 3) + (3 + 3) + (8 + 3 + 2) + (6 + 3 + 1));
        assert_eq!(over_target(10_400_000, 10_000_000), "target not reachable: 10.4 MB is 4.0% over the 10 MB target");
    }

    #[test]
    fn encoder_notes() {
        let x265 = Encoder::Software(Family::Hevc);
        assert_eq!(encoder_note(&x265, true, Rate::Quality(24)), "H.265 10-bit · x265 · CRF 24");
        let nv = Encoder::Hardware(HwEncoder { vendor: Vendor::Nvenc, family: Family::Hevc, variant: 0, device: None });
        assert_eq!(encoder_note(&nv, false, Rate::Quality(24)), "H.265 · NVENC · quality 24");
        let rate = Rate::Bitrate { average: 900_000, max: 0, buffer: 0 };
        assert_eq!(encoder_note(&Encoder::Software(Family::Av1), false, rate), "AV1 · SVT-AV1 · VBR 900 kbps");
        assert_eq!(encoder_note(&x265, false, rate), "H.265 · x265 · 2-pass 900 kbps");
    }

    fn classified(stderr: &str, exit_code: i32) -> CodecError {
        let out = ToolOutput { exit_code, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() };
        ffmpeg::classify(ffmpeg::FFMPEG, &out)
    }

    #[test]
    fn only_gpu_failures_retry_in_software() {
        // Drivers failing mid-encode and encoders that will not open, as ffmpeg 8 prints them.
        let mid_encode = classified(
            "[hevc_nvenc @ 0x1] EncodePicture failed!: generic error (20): (no details)\n\
             [vost#0:0/hevc_nvenc @ 0x2] Error submitting video frame to the encoder\n\
             [vost#0:0/hevc_nvenc @ 0x2] Error encoding a frame: Unknown error occurred\n\
             [vost#0:0/hevc_nvenc @ 0x2] Task finished with error code: -1313558101 (Unknown error occurred)\n",
            -1_313_558_101,
        );
        let media_foundation = classified(
            "[hevc_mf @ 0x1] failed processing input: 80004005\n\
             [vost#0:0/hevc_mf @ 0x2] [enc:hevc_mf @ 0x3] Error submitting video frame to the encoder\n\
             [vost#0:0/hevc_mf @ 0x2] [enc:hevc_mf @ 0x3] Error encoding a frame: Generic error in an external library\n",
            -542_398_533,
        );
        let no_device = classified(
            "[hevc_nvenc @ 0x1] dl_fn->cuda_dl->cuInit(0) failed -> CUDA_ERROR_NO_DEVICE: no CUDA-capable device is \
             detected\n[vost#0:0/hevc_nvenc @ 0x2] [enc:hevc_nvenc @ 0x3] Error while opening encoder - maybe \
             incorrect parameters such as bit_rate, rate, width or height.\n\
             [vf#0:0 @ 0x4] Error sending frames to consumers: Unknown error occurred\n",
            -22,
        );
        let sessions_full = classified(
            "[hevc_nvenc @ 0x1] OpenEncodeSessionEx failed: out of memory (10): (no details)\n\
             [vost#0:0/hevc_nvenc @ 0x2] [enc:hevc_nvenc @ 0x3] Error while opening encoder - maybe incorrect \
             parameters such as bit_rate, rate, width or height.\n\
             [vf#0:0 @ 0x4] Error sending frames to consumers: Cannot allocate memory\n",
            -12,
        );
        assert!(matches!(sessions_full, CodecError::LimitExceeded(_)), "{sessions_full:?}");
        for e in [&mid_encode, &media_foundation, &no_device, &sessions_full] {
            assert!(gpu_failure(e), "{e:?}");
        }

        // The input failed: software would fail the same way.
        let corrupt = classified(
            "[h264 @ 0x1] Invalid NAL unit size (-544861787 > 7207).\n\
             [vist#0:0/h264 @ 0x2] [dec:h264 @ 0x3] Decoding error: Invalid data found when processing input\n\
             [vist#0:0/h264 @ 0x2] [dec:h264 @ 0x3] Decode error rate 0.991667 exceeds maximum 0.666667\n",
            69,
        );
        assert!(matches!(corrupt, CodecError::Corrupt(_)), "{corrupt:?}");
        let undecodable = classified(
            "[vist#0:0/prores @ 0x2] [dec:prores @ 0x3] Decoding error: Not yet implemented in FFmpeg, patches welcome\n\
             [vist#0:0/prores @ 0x2] [dec:prores @ 0x3] Decode error rate 1 exceeds maximum 0.666667\n",
            69,
        );
        assert!(matches!(undecodable, CodecError::Tool(_)), "{undecodable:?}");
        let decoder_memory = classified(
            "[vist#0:0/hevc @ 0x2] [dec:hevc @ 0x3] Error submitting packet to decoder: Cannot allocate memory\n",
            -12,
        );
        let old_ffmpeg =
            CodecError::Tool("ffmpeg exited with code 1: Error while decoding stream #0:0: Invalid argument".into());
        for e in [corrupt, undecodable, decoder_memory, old_ffmpeg] {
            assert!(!gpu_failure(&e), "{e:?}");
        }

        // Job limits, the format, the engine, the user and the disk never retry.
        for e in [
            CodecError::LimitExceeded("ffmpeg made no progress for 60 s and was stopped".into()),
            CodecError::Unsupported("no stream to encode".into()),
            CodecError::AlreadyOptimal("already compact".into()),
            CodecError::EngineUnavailable("ffmpeg is not bundled".into()),
            CodecError::Cancelled,
            CodecError::Io("the disk is full".into()),
        ] {
            assert!(!gpu_failure(&e), "{e:?}");
        }
    }

    #[test]
    fn falling_back_drops_what_only_the_gpu_dropped() {
        let _serial = hardware::exclusive();
        hardware::forget(HashSet::new());
        let nvenc = HwEncoder { vendor: Vendor::Nvenc, family: Family::Hevc, variant: 0, device: None };
        let mut encoder = Encoder::Hardware(nvenc);
        let mut notes = vec!["deinterlaced".to_owned(), DOLBY_VISION_DROPPED.to_owned()];
        fall_back_to_software(&mut encoder, true, &CodecError::Tool("EncodePicture failed!".into()), &mut notes);
        assert_eq!(encoder, Encoder::Software(Family::Hevc));
        assert_eq!(notes, ["deinterlaced", "NVENC failed; encoded in software"]);

        // A software encoder has nothing to fall back from.
        fall_back_to_software(&mut encoder, true, &CodecError::Tool("x265 failed".into()), &mut notes);
        assert_eq!(notes.len(), 2);
        let mut tries = 0;
        let result: Result<(), CodecError> = with_fallback(&mut encoder, true, &mut notes, |_| {
            tries += 1;
            Err(CodecError::Tool("x265 failed".into()))
        });
        assert!(result.is_err());
        assert_eq!(tries, 1, "software failures are final");
    }

    fn fallback_note(gpu: &HwEncoder) -> String {
        format!("{} failed; encoded in software", gpu.vendor.label())
    }

    /// The encoder this OS tries first for `family`, if it has GPU encoders at all.
    fn first_gpu_encoder(family: Family) -> Option<HwEncoder> {
        let vendor = *hardware::platform_vendors().first()?;
        Some(HwEncoder { vendor, family, variant: 0, device: None })
    }

    /// The test host with a GPU encoder `gpu` that fails after `frames` frames, the detection state
    /// reset and held for this test, and the bundled tools; `None` (skipped) without them.
    fn failing_gpu(frames: u64) -> Option<(MutexGuard<'static, ()>, Arc<CommandHost>, HwEncoder, PathBuf)> {
        let (Some(tools), Some(gpu)) = (common::tools_dir(), first_gpu_encoder(Family::Hevc)) else {
            eprintln!("skipped: set LIGHTER_TOOLS_DIR to the bundled tools directory");
            return None;
        };
        let serial = hardware::exclusive();
        hardware::forget(HashSet::new());
        common::clear_invocations();
        let host = Arc::new(CommandHost::new(tools.clone(), Gpu::FailsAfter { encoder: gpu.name(), frames }));
        Some((serial, host, gpu, tools))
    }

    /// Compresses `src` as an MP4 on `host` with HARDWARE=Auto and four threads.
    fn compress_on(
        host: &Arc<CommandHost>,
        src: &Path,
        config: Config,
        sink: &Recorder,
    ) -> (tempfile::TempDir, Result<OutputMeta, CodecError>) {
        let config = config.set("hardware", ParamValue::Enum(0)).set("__threads", ParamValue::Number(4.0));
        host::with_host(host.clone(), || common::compress(&crate::MP4, src, &config, sink))
    }

    /// 320×240, 30 fps, 3 s (90 frames) of high-quality H.264 with AAC and the index up front.
    fn clip(tools: &Path, dir: &Path) -> PathBuf {
        let src = dir.join("clip.mp4");
        common::make(
            tools,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30:duration=3",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=3",
                "-c:v",
                "libx264",
                "-crf",
                "6",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ],
            &src,
        );
        src
    }

    #[test]
    fn a_gpu_failing_mid_encode_hands_the_file_to_software_and_is_not_used_again() {
        let Some((_serial, host, gpu, tools)) = failing_gpu(30) else { return };
        let dir = common::fixtures();
        let src = clip(&tools, dir.path());

        let sink = Recorder::default();
        let (_scratch, result) = compress_on(&host, &src, Config::new(), &sink);
        let meta = result.unwrap();
        assert_eq!(meta.notes[0], "H.265 · x265 · CRF 24", "{:?}", meta.notes);
        assert!(meta.notes.contains(&fallback_note(&gpu)), "{:?}", meta.notes);
        // The self-test passed, the file's GPU run failed after 30 frames, then x265 ran.
        assert_eq!(common::video_encoders(), [gpu.name(), gpu.name(), "libx265".to_owned()]);
        let progress = sink.progress.lock().unwrap().clone();
        assert!(progress.windows(2).all(|w| w[0] <= w[1]), "progress never goes back: {progress:?}");
        assert_eq!(progress.last(), Some(&100));
        let after = common::probe(&tools, &common::output_path(&meta));
        let video = common::streams(&after, "video");
        assert_eq!(video[0]["codec_name"], "hevc");
        assert_eq!(video[0]["nb_frames"], "90", "the whole clip, not the GPU's partial run");
        assert_eq!(common::streams(&after, "audio").len(), 1);

        // The next file starts in software: no self-test, no GPU run, no failure note.
        common::clear_invocations();
        let (_scratch, result) = compress_on(&host, &src, Config::new(), &Recorder::default());
        let meta = result.unwrap();
        assert_eq!(meta.notes[0], "H.265 · x265 · CRF 24", "{:?}", meta.notes);
        assert!(!meta.notes.iter().any(|n| n.contains("failed")), "{:?}", meta.notes);
        assert_eq!(common::video_encoders(), ["libx265"]);
    }

    #[test]
    fn a_gpu_that_cannot_open_hands_a_target_size_job_to_two_pass_software() {
        let Some((_serial, host, gpu, tools)) = failing_gpu(0) else { return };
        let dir = common::fixtures();
        let src = dir.path().join("noisy.mp4");
        common::make(
            &tools,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30:duration=4,noise=alls=24:allf=t",
                "-c:v",
                "libx264",
                "-crf",
                "16",
                "-preset",
                "veryfast",
            ],
            &src,
        );
        // Far below the share at which a constant-quality attempt comes first.
        let target = fs::metadata(&src).unwrap().len() / 10;
        let config = Config::new().set("__target_bytes", ParamValue::ByteSize(Some(target)));
        let (_scratch, result) = compress_on(&host, &src, config, &Recorder::default());
        let meta = result.unwrap();
        assert!(meta.notes[0].starts_with("H.265 · x265 · 2-pass"), "{:?}", meta.notes);
        assert!(meta.notes.contains(&fallback_note(&gpu)), "{:?}", meta.notes);
        let written = fs::metadata(common::output_path(&meta)).unwrap().len();
        assert!(written as f64 <= target as f64 * OVERSHOOT_RETRY, "{written} bytes for a {target} target");
        // Self-test, the GPU run that would not open, then both x265 passes (and at most one
        // corrected second pass).
        let encoders = common::video_encoders();
        assert_eq!(encoders[..2], [gpu.name(), gpu.name()], "{encoders:?}");
        assert!(matches!(encoders.len(), 4 | 5) && encoders[2..].iter().all(|e| e == "libx265"), "{encoders:?}");
    }

    #[test]
    fn corrupt_input_on_the_gpu_fails_once_and_keeps_the_gpu() {
        let Some((_serial, host, gpu, tools)) = failing_gpu(1_000_000) else { return };
        let dir = common::fixtures();
        let good = clip(&tools, dir.path());
        // The index up front stays readable; every frame after the first ones is noise.
        let mut bytes = fs::read(&good).unwrap();
        let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap() + 4;
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for b in &mut bytes[mdat + 2000..] {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let corrupt = dir.path().join("corrupt.mp4");
        fs::write(&corrupt, &bytes).unwrap();

        let (_scratch, result) = compress_on(&host, &corrupt, Config::new(), &Recorder::default());
        assert!(matches!(result, Err(CodecError::Corrupt(_))), "{result:?}");
        assert_eq!(
            common::video_encoders(),
            [gpu.name(), gpu.name()],
            "the self-test and one encode, no software retry"
        );

        // The GPU encoder stays in use.
        common::clear_invocations();
        let (_scratch, result) = compress_on(&host, &good, Config::new(), &Recorder::default());
        let meta = result.unwrap();
        assert_eq!(meta.notes[0], format!("H.265 · {} · quality 24", gpu.vendor.label()), "{:?}", meta.notes);
        assert_eq!(common::video_encoders(), [gpu.name()]);
    }
}
