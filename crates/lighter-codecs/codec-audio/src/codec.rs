//! The eight registered audio codecs. They share one pipeline and differ only in id, extensions
//! and the sniffer that claims their files.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lighter_plugin_sdk::common::MetadataMode;
use lighter_plugin_sdk::host;
use lighter_plugin_sdk::trim::Trim;
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, Preview, ProgressSink, ResolvedConfig, SandboxHost,
    groups,
};

use crate::analysis::{self, Analysis, Decodable};
use crate::ffmpeg::{self, Pass, Phase, WaveOut};
use crate::metadata::{self, Cover};
use crate::params::{FormatChoice, Settings};
use crate::plan::{self, Encoder, Fit, Muxer, Plan, TARGET_MISSED};
use crate::sniff;
use crate::waveform;

/// Two corrective passes bring constrained VBR within a percent or two of MAX SIZE.
const MAX_CORRECTIVE_PASSES: usize = 2;
/// Aim this far under MAX SIZE on a corrective pass.
const CORRECTIVE_HEADROOM: f64 = 0.97;

/// One registered audio format.
pub struct AudioCodec {
    id: &'static str,
    display: &'static str,
    extensions: &'static [&'static str],
    sniffer: fn(&[u8]) -> u8,
}

impl std::fmt::Debug for AudioCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioCodec").field("id", &self.id).finish_non_exhaustive()
    }
}

pub static WAV: AudioCodec =
    AudioCodec { id: "wav", display: "WAV", extensions: &["wav", "wave", "bwf", "rf64"], sniffer: sniff::wav };
pub static AIFF: AudioCodec =
    AudioCodec { id: "aiff", display: "AIFF", extensions: &["aiff", "aif", "aifc"], sniffer: sniff::aiff };
pub static FLAC: AudioCodec = AudioCodec { id: "flac", display: "FLAC", extensions: &["flac"], sniffer: sniff::flac };
pub static MP3: AudioCodec =
    AudioCodec { id: "mp3", display: "MP3", extensions: &["mp3", "mp2", "mpa"], sniffer: sniff::mpa };
pub static AAC: AudioCodec =
    AudioCodec { id: "aac", display: "AAC", extensions: &["aac", "adts"], sniffer: sniff::adts };
pub static M4A: AudioCodec =
    AudioCodec { id: "m4a", display: "M4A", extensions: &["m4a", "m4b", "m4r"], sniffer: sniff::m4a };
pub static OGG: AudioCodec =
    AudioCodec { id: "ogg", display: "OGG", extensions: &["ogg", "oga", "spx"], sniffer: sniff::ogg_audio };
pub static OPUS: AudioCodec = AudioCodec { id: "opus", display: "OPUS", extensions: &["opus"], sniffer: sniff::opus };

impl CodecPlugin for AudioCodec {
    fn id(&self) -> &'static str {
        self.id
    }

    fn group_id(&self) -> &'static str {
        groups::AUDIO
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        (self.sniffer)(header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        compress(input, config, sink)
    }

    fn display_name(&self) -> &'static str {
        self.display
    }

    fn extensions(&self) -> &'static [&'static str] {
        self.extensions
    }

    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::ExternalTool
    }

    fn handles_target_size(&self) -> bool {
        true
    }
}

/// Distinguishes scratch files of concurrent jobs that share a scratch directory.
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// Files this job created in the scratch directory; all but the returned output are removed.
struct Scratch {
    dir: PathBuf,
    files: Vec<PathBuf>,
    keep: Option<PathBuf>,
}

impl Scratch {
    fn new(dir: &Path) -> Result<Self, CodecError> {
        std::fs::create_dir_all(dir)?;
        Ok(Scratch { dir: dir.to_path_buf(), files: Vec::new(), keep: None })
    }

    fn file(&mut self, suffix: &str) -> PathBuf {
        let n = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join(format!("lighter-audio-{}-{n}{suffix}", std::process::id()));
        self.files.push(path.clone());
        path
    }

    fn discard(&mut self, path: &Path) {
        let _ = std::fs::remove_file(path);
        self.files.retain(|f| f != path);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for f in &self.files {
            if self.keep.as_ref() != Some(f) {
                let _ = std::fs::remove_file(f);
            }
        }
    }
}

/// How cover art reaches one output.
#[derive(Debug, Default)]
struct Pictures {
    /// `;FFMETADATA1` file with a `METADATA_BLOCK_PICTURE` comment (Ogg outputs).
    comment: Option<PathBuf>,
    /// Map the attached-picture streams.
    map: bool,
    /// Why pictures were dropped, under METADATA = Keep.
    note: Option<String>,
}

/// Everything shared by the FFmpeg passes of one file.
struct Job<'a> {
    input: &'a InputSource,
    analysis: &'a Analysis,
    settings: &'a Settings,
    trim: Option<Trim>,
    source: &'a Path,
    scratch: Scratch,
    /// FFmpeg skipped undecodable frames (lossy outputs only; lossless runs fail instead).
    damaged: bool,
}

impl Job<'_> {
    /// Decides how cover art reaches `plan`'s container.
    fn pictures(&mut self, plan: &Plan, sink: &dyn ProgressSink) -> Result<Pictures, CodecError> {
        let a = self.analysis;
        let none = a.cover_streams == 0 && a.covers.is_empty();
        if self.settings.metadata == MetadataMode::Strip || none || !plan.muxer.holds_tags() {
            return Ok(Pictures::default());
        }
        let dropped =
            |why: String| Ok(Pictures { note: Some(format!("cover art dropped: {why}")), ..Pictures::default() });
        if plan.muxer.holds_pictures() {
            if matches!(plan.muxer, Muxer::Ipod | Muxer::Mp4) && !a.covers.iter().all(Cover::fits_mp4) {
                return dropped("M4A holds only JPEG or PNG pictures".into());
            }
            return Ok(Pictures { map: a.cover_streams > 0, ..Pictures::default() });
        }
        if !plan.muxer.picture_as_comment() {
            return dropped(format!("{} cannot hold pictures", plan.muxer.label()));
        }
        // An Ogg comment holds one picture; the front cover is the one players show.
        let front = a.covers.iter().find(|c| c.picture_type == 3).or_else(|| a.covers.first());
        let cover = match front {
            Some(c) if c.data.is_some() => c.clone(),
            _ if a.cover_streams > 0 => {
                let path = self.scratch.file(".cover");
                let data = ffmpeg::extract_picture(self.source, &path, sink);
                self.scratch.discard(&path);
                let data = data?;
                let mime = metadata::sniff_image_mime(&data).to_owned();
                Cover { mime, data: Some(data), width: 0, height: 0, depth: 0, picture_type: 3 }
            }
            _ => return Ok(Pictures::default()),
        };
        let Some(block) = metadata::picture_block_base64(&cover) else {
            return dropped("too large for an Ogg comment".into());
        };
        let path = self.scratch.file(".ffmeta");
        std::fs::write(&path, metadata::ffmetadata(&[("METADATA_BLOCK_PICTURE", &block)]))?;
        Ok(Pictures { comment: Some(path), ..Pictures::default() })
    }

    /// Runs one pass into a fresh scratch file; returns its path and size.
    fn run(
        &mut self,
        plan: &Plan,
        pictures: &Pictures,
        wave: Option<WaveOut<'_>>,
        sink: &dyn ProgressSink,
    ) -> Result<(PathBuf, u64), CodecError> {
        if sink.is_cancelled() {
            return Err(CodecError::Cancelled);
        }
        let output = self.scratch.file(&format!(".{}", plan.extension));
        let pass = Pass {
            input: self.source,
            input_len: self.input.len(),
            output: &output,
            plan,
            analysis: self.analysis,
            metadata: self.settings.metadata,
            trim: self.trim,
            picture_comment: pictures.comment.as_deref(),
            map_pictures: pictures.map,
            wave,
        };
        let report = ffmpeg::run(&pass, sink)?;
        if report.decode_errors > 0 {
            sink.log(&format!("FFmpeg reported {} decoder errors in {}", report.decode_errors, self.input.name()));
            self.damaged = true;
        }
        let size = std::fs::metadata(&output)?.len();
        Ok((output, size))
    }
}

fn compress(input: &InputSource, config: &ResolvedConfig, sink: &dyn ProgressSink) -> Result<OutputMeta, CodecError> {
    if host::host().tool_path("ffmpeg").is_none() {
        return Err(CodecError::EngineUnavailable(
            "the bundled FFmpeg is missing, so audio cannot be compressed; reinstall Lighter to restore it".into(),
        ));
    }
    let settings = Settings::from_config(config);
    let input_ext = input.extension();
    // FFmpeg and ffprobe need a file; in-memory inputs are written to the scratch directory once.
    let source = input.materialize()?;
    let (mut analysis, decodable) = analysis::analyse(input, &source, sink)?;
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    let source_duration = analysis.duration_s;
    let trim = Trim::resolve(config, source_duration.map(|d| (d * 1e6).round() as u64))?;
    let mut plan = plan::decide(&analysis, &settings, &input_ext)?;
    if let Some(range) = trim {
        // Bitrate budgets and progress follow the selected interval, previews the original.
        analysis.duration_s = Some(range.duration_us as f64 / 1e6);
        if plan.encoder == Encoder::Copy {
            plan = plan::for_trim(&analysis, &settings, &input_ext)?;
        }
    }
    let mut constrained = None;
    if let Some(target) = settings.target_bytes {
        match plan::fit(plan, &analysis, &settings, target, &input_ext) {
            Fit::Keep(p) | Fit::Unreachable(p) => plan = p,
            Fit::Constrained { plan: p, kbps, at_floor } => {
                plan = p;
                constrained = Some((kbps, at_floor));
            }
        }
    }

    let mut job = Job {
        input,
        analysis: &analysis,
        settings: &settings,
        trim,
        source: &source,
        scratch: Scratch::new(input.scratch())?,
        damaged: false,
    };
    let mut pictures = job.pictures(&plan, sink)?;

    // The tile's waveform comes from Symphonia on a helper thread while FFmpeg encodes, so it
    // appears early; streams Symphonia cannot decode are measured by FFmpeg in the same pass.
    // A session nobody watches gets neither.
    let edge = config.preview_long_edge();
    let in_process_wave = edge.is_some() && decodable.as_ref().is_some_and(|d| waveform::can_sample(&d.params));
    let wave_path = (edge.is_some() && !in_process_wave).then(|| job.scratch.file(".wave"));
    let first = Phase { inner: sink, lo: 0, hi: if settings.target_bytes.is_some() { 85 } else { 100 } };
    let (mut output, mut size) = std::thread::scope(|scope| {
        if let (Some(d), Some(edge)) = (decodable.filter(|_| in_process_wave), edge) {
            scope.spawn(move || sample_waveform(d, source_duration, edge, sink));
        }
        let wave = wave_path.as_deref().map(|path| WaveOut { path, samples: astats_window(&analysis) });
        job.run(&plan, &pictures, wave, &first)
    })?;
    if let (Some(path), Some(edge)) = (&wave_path, edge) {
        if let Some(peaks) = std::fs::read_to_string(path).ok().as_deref().and_then(waveform::from_astats) {
            sink.preview(Preview::Waveform { peaks: &waveform::fit(&peaks, edge) });
        }
        job.scratch.discard(path);
    }

    let mut target_missed = false;
    if let Some(target) = settings.target_bytes.filter(|&t| size > t) {
        let late = Phase { inner: sink, lo: 85, hi: 99 };
        // MAX SIZE outranks Lossless intensity unless FORMAT pins a lossless format, and a remux
        // that came out larger than predicted (tags, pictures) is re-encoded.
        let retry = if plan.encoder.is_lossless_encode() && settings.format == FormatChoice::Auto {
            Some(plan::lossy_fallback(&analysis, &settings, target, &input_ext))
        } else if plan.encoder == Encoder::Copy {
            Some(plan::refit_copy(plan.clone(), &analysis, &settings, target, &input_ext))
        } else {
            None
        };
        let retry = match retry {
            Some(Fit::Keep(p)) => Some((p, None)),
            Some(Fit::Constrained { plan: p, kbps, at_floor }) => Some((p, Some((kbps, at_floor)))),
            Some(Fit::Unreachable(_)) | None => None,
        };
        if let Some((p, c)) = retry {
            let next_pictures = job.pictures(&p, sink)?;
            let (next, next_size) = job.run(&p, &next_pictures, None, &late)?;
            // A re-encode stuck at its bitrate floor can come out larger than the copy it replaces.
            if next_size < size {
                job.scratch.discard(&output);
                (output, size) = (next, next_size);
                (plan, constrained, pictures) = (p, c, next_pictures);
            } else {
                job.scratch.discard(&next);
            }
        }
        for _ in 0..MAX_CORRECTIVE_PASSES {
            let Some(codec) = plan::lossy_of(&plan).filter(|_| size > target) else { break };
            let kbps = match (constrained, analysis.duration_s) {
                (Some((_, true)), _) => break,
                (Some((kbps, false)), _) => kbps,
                // An unconstrained VBR pass overshot: start from what it actually produced.
                (None, Some(d)) if d > 0.0 => size as f64 * 8.0 / d / 1000.0,
                (None, _) => break,
            };
            let next = kbps * target as f64 / size as f64 * CORRECTIVE_HEADROOM;
            let Fit::Constrained { plan: p, kbps, at_floor } = plan::constrain(plan.clone(), &analysis, codec, next)
            else {
                break;
            };
            let previous = output;
            (output, size) = job.run(&p, &pictures, None, &late)?;
            job.scratch.discard(&previous);
            (plan, constrained) = (p, Some((kbps, at_floor)));
        }
        target_missed = size > target;
    }

    let mut notes = plan.notes;
    notes.extend(pictures.note);
    if job.damaged {
        notes.push("skipped damaged audio frames".into());
    }
    if !plan.muxer.holds_tags() {
        if settings.metadata == MetadataMode::Keep {
            notes.push("tags and cover art dropped: MP2 output carries no ID3 tag".into());
        } else if !analysis.gains.is_empty() {
            notes.push("ReplayGain dropped: MP2 output carries no ID3 tag".into());
        }
    } else if !analysis.gains.is_empty() && matches!(plan.muxer, Muxer::Ipod | Muxer::Mp4 | Muxer::Wav) {
        notes.push(format!("ReplayGain dropped: {} cannot hold it", plan.muxer.label()));
    }
    if target_missed && !notes.iter().any(|n| n == TARGET_MISSED) {
        notes.push(TARGET_MISSED.into());
    }
    sink.progress(100);
    job.scratch.keep = Some(output.clone());
    let mut meta = OutputMeta::file(output, plan.extension);
    meta.transformed = trim.is_some()
        || (!matches!(settings.format, FormatChoice::Auto | FormatChoice::Keep)
            && !meta.extension.eq_ignore_ascii_case(&input_ext));
    meta.duration_ms = analysis.duration_s.map(|d| (d * 1000.0).round() as u64);
    for note in notes {
        meta = meta.with_note(note);
    }
    Ok(meta)
}

/// Samples per `astats` measurement so the whole file yields about 256 of them.
fn astats_window(a: &Analysis) -> u64 {
    let rate = u64::from(a.sample_rate.max(1));
    match a.duration_s {
        Some(d) => ((d * rate as f64) / waveform::BUCKETS as f64).ceil().max(1.0) as u64,
        None => rate,
    }
}

fn sample_waveform(d: Decodable, duration_s: Option<f64>, edge: u32, sink: &dyn ProgressSink) {
    // Symphonia is pure Rust but not hardened against every hostile stream; a panic here must
    // cost the preview, never the job.
    if let Ok(Some(peaks)) = catch_unwind(AssertUnwindSafe(|| waveform::sample(d, duration_s, sink))) {
        sink.preview(Preview::Waveform { peaks: &waveform::fit(&peaks, edge) });
    }
}
