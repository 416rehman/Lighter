//! FFmpeg command lines for a plan and running them through the host's sandboxed tool runner.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lighter_plugin_sdk::common::MetadataMode;
use lighter_plugin_sdk::host::{self, ToolInvocation, ToolProgress};
use lighter_plugin_sdk::trim::Trim;
use lighter_plugin_sdk::{CodecError, Preview, ProgressSink};

use crate::analysis::Analysis;
use crate::metadata::{self, Gains};
use crate::plan::{Encoder, Mp3Rate, Muxer, Plan, VorbisRate};
use crate::sniff::Container;

/// Audio encoders need little memory; this bounds hostile inputs inside the sandbox.
const MEMORY_LIMIT: u64 = 1 << 30;
/// swresample's message when it was built without the requested engine.
const NO_SOXR: &str = "Requested resampling engine is unavailable";

/// Set once an FFmpeg without libsoxr was seen (distribution builds under `system-codecs`);
/// later runs use FFmpeg's own resampler.
static SOXR_MISSING: AtomicBool = AtomicBool::new(false);

/// One FFmpeg run.
#[derive(Debug, Clone)]
pub struct Pass<'a> {
    pub input: &'a Path,
    /// Size of the input file; trailing tags after a FLAC stream are cut off with `subfile`.
    pub input_len: u64,
    pub output: &'a Path,
    pub plan: &'a Plan,
    pub analysis: &'a Analysis,
    pub metadata: MetadataMode,
    pub trim: Option<Trim>,
    /// `;FFMETADATA1` file carrying a `METADATA_BLOCK_PICTURE` comment (Ogg cover art).
    pub picture_comment: Option<&'a Path>,
    /// Copy attached pictures into the output.
    pub map_pictures: bool,
    /// `astats` side output for the waveform when the in-process decoder could not provide it.
    pub wave: Option<WaveOut<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct WaveOut<'a> {
    pub path: &'a Path,
    /// Samples per measurement; ≈ total / [`crate::waveform::BUCKETS`].
    pub samples: u64,
}

/// Full argument list for `pass`.
pub fn args(pass: &Pass<'_>) -> Vec<OsString> {
    let plan = pass.plan;
    let a = pass.analysis;
    let mut v: Vec<OsString> = Vec::with_capacity(64);
    let mut push = |items: &[&str]| v.extend(items.iter().map(OsString::from));
    push(&["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-y"]);
    // A lossless promise must not survive a damaged frame silently: fail instead.
    if plan.encoder.is_lossless_encode() {
        push(&["-xerror"]);
    }
    // One thread whatever the job's `__threads`: the decoders, the audio filters and the
    // encoders here (FLAC, Opus, AAC, MP3, ALAC) are single-threaded, so more would only queue.
    push(&["-filter_threads", "1", "-threads", "1", "-i"]);
    v.push(input_url(pass));
    if let Some(meta) = pass.picture_comment {
        v.extend(["-f".into(), "ffmetadata".into(), "-i".into(), meta.into()]);
    }
    if let Some(trim) = pass.trim {
        v.extend(trim.output_args());
    }

    let mut push = |items: &[&str]| v.extend(items.iter().map(OsString::from));
    push(&["-map", if plan.muxer.single_stream() { "0:a:0" } else { "0:a" }]);
    if pass.map_pictures {
        push(&["-map", "0:disp:attached_pic?", "-c:v", "copy", "-disposition:v", "attached_pic"]);
    }
    v.extend(encoder_args(plan));
    v.extend(metadata_args(pass));
    v.extend(muxer_args(plan.muxer, pass.metadata, &a.gains));
    v.extend(["-threads", "1", "-progress", "pipe:1", "-f", plan.muxer.ffmpeg_name()].map(OsString::from));
    v.push(pass.output.into());

    if let Some(wave) = pass.wave {
        let graph = format!(
            "asetnsamples=n={}:p=0,astats=metadata=1:reset=1:measure_perchannel=none:\
             measure_overall=RMS_level,ametadata=mode=print:file={}",
            wave.samples.max(1),
            filter_path(wave.path)
        );
        v.extend(["-map", "0:a:0", "-af", &graph, "-f", "null", "-"].map(OsString::from));
    }
    v
}

/// The input as FFmpeg should open it. FFmpeg's FLAC decoder reads an ID3v1/APE tag appended to
/// the stream as a damaged frame (which `-xerror` turns into a failed lossless job), so a FLAC
/// with trailing tags is opened through the `subfile` protocol, ending where the audio ends.
fn input_url(pass: &Pass<'_>) -> OsString {
    let a = pass.analysis;
    let audio_end = pass.input_len.saturating_sub(a.trailing_tag_bytes);
    if a.container != Container::Flac || a.trailing_tag_bytes == 0 || audio_end == 0 {
        return pass.input.into();
    }
    let mut url = OsString::from(format!("subfile,,start,0,end,{audio_end},,:"));
    url.push(pass.input);
    url
}

fn encoder_args(plan: &Plan) -> Vec<OsString> {
    let mut v: Vec<String> = Vec::new();
    match plan.encoder {
        Encoder::Copy => v.extend(["-c:a".into(), "copy".into()]),
        Encoder::Pcm(codec) => v.extend(["-c:a".into(), codec.into()]),
        Encoder::Flac { search, bits32 } => {
            v.extend(["-c:a", "flac", "-compression_level", "8"].map(String::from));
            if search {
                v.extend(["-prediction_order_method", "search"].map(String::from));
            }
            if bits32 {
                v.extend(["-strict", "experimental"].map(String::from));
            }
        }
        Encoder::WavPack => v.extend(["-c:a", "wavpack", "-compression_level", "2"].map(String::from)),
        Encoder::Alac => v.extend(["-c:a", "alac"].map(String::from)),
        Encoder::Opus { kbps, constrained } => {
            v.extend(["-c:a", "libopus", "-application", "audio", "-compression_level", "10"].map(String::from));
            v.extend([
                "-b:a".into(),
                format!("{kbps}k"),
                "-vbr".into(),
                (if constrained { "constrained" } else { "on" }).into(),
            ]);
            if plan.discrete_channels {
                v.extend(["-mapping_family", "255"].map(String::from));
            }
        }
        Encoder::Aac { kbps } => v.extend(["-c:a".into(), "aac".into(), "-b:a".into(), format!("{kbps}k")]),
        Encoder::Mp3(Mp3Rate::Vbr(q)) => v.extend(["-c:a".into(), "libmp3lame".into(), "-q:a".into(), q.to_string()]),
        Encoder::Mp3(Mp3Rate::Abr(kbps)) => {
            v.extend(["-c:a".into(), "libmp3lame".into(), "-b:a".into(), format!("{kbps}k"), "-abr".into(), "1".into()])
        }
        Encoder::Vorbis(VorbisRate::Quality(q)) => {
            v.extend(["-c:a".into(), "libvorbis".into(), "-q:a".into(), q.to_string()])
        }
        Encoder::Vorbis(VorbisRate::Abr(kbps)) => {
            v.extend(["-c:a".into(), "libvorbis".into(), "-b:a".into(), format!("{kbps}k")])
        }
    }
    if plan.encoder != Encoder::Copy {
        let mut filters = Vec::new();
        if let Some(map) = &plan.channel_map {
            filters.push(map.clone());
        }
        if let Some(rate) = plan.sample_rate {
            if SOXR_MISSING.load(Ordering::Relaxed) {
                filters.push(format!("aresample={rate}"));
            } else {
                filters.push(format!("aresample={rate}:resampler=soxr"));
            }
        }
        if !filters.is_empty() {
            v.extend(["-af".into(), filters.join(",")]);
        }
        if let Some(rate) = plan.sample_rate {
            v.extend(["-ar".into(), rate.to_string()]);
        }
        if plan.downmix_stereo {
            v.extend(["-ac", "2"].map(String::from));
        }
    }
    v.into_iter().map(OsString::from).collect()
}

fn metadata_args(pass: &Pass<'_>) -> Vec<OsString> {
    let mut v: Vec<OsString> = Vec::new();
    let opus_out = matches!(pass.plan.encoder, Encoder::Opus { .. })
        || pass.plan.encoder == Encoder::Copy && pass.analysis.codec == crate::analysis::SourceCodec::Opus;
    let gains = &pass.analysis.gains;
    match pass.metadata {
        // File and stream tags go; chapters and their titles stay (see the `metadata` module).
        MetadataMode::Strip => {
            v.extend(
                ["-map_metadata:g", "-1", "-map_metadata:s", "-1", "-fflags", "+bitexact", "-flags:a", "+bitexact"]
                    .map(OsString::from),
            );
        }
        MetadataMode::Keep => {
            // FFmpeg holds Ogg's Vorbis comments on the stream and every other container's tags
            // globally; each output container reads only one of the two levels.
            let from_ogg = pass.analysis.container == Container::Ogg;
            if pass.plan.muxer.picture_as_comment() {
                let from = if from_ogg { "0:s:a:0" } else { "0:g" };
                v.extend(["-map_metadata:s:a:0", from].map(OsString::from));
                if pass.picture_comment.is_some() {
                    v.extend(["-map_metadata:s:a:0", "1:g"].map(OsString::from));
                }
            } else if from_ogg {
                v.extend(["-map_metadata", "0:s:a:0"].map(OsString::from));
            }
            if !gains.is_empty() {
                for key in Gains::foreign_keys(opus_out) {
                    v.extend(metadata::set_tag_args(key, ""));
                }
            }
        }
    }
    if pass.plan.muxer != Muxer::Ipod && pass.plan.muxer != Muxer::Mp4 && pass.plan.muxer != Muxer::Wav {
        for (key, value) in gains.tags(opus_out) {
            v.extend(metadata::set_tag_args(key, &value));
        }
    }
    v
}

fn muxer_args(muxer: Muxer, mode: MetadataMode, gains: &Gains) -> Vec<OsString> {
    let keep = mode == MetadataMode::Keep;
    let args: &[&str] = match muxer {
        Muxer::Wav if keep => &["-rf64", "auto", "-write_bext", "1"],
        Muxer::Wav => &["-rf64", "auto"],
        Muxer::Aiff if keep || !gains.is_empty() => &["-write_id3v2", "1", "-id3v2_version", "3"],
        // The mp3 muxer writes an ID3v2 tag in every mode: it carries loudness and chapters
        // through Strip, and with neither it is 20 bytes of padding. v2.3 is what players read.
        Muxer::Mp3 => &["-id3v2_version", "3", "-write_id3v1", "0"],
        Muxer::Adts if keep || !gains.is_empty() => &["-write_id3v2", "1"],
        Muxer::Ipod | Muxer::Mp4 => &["-movflags", "+faststart"],
        _ => &[],
    };
    args.iter().map(OsString::from).collect()
}

/// Escapes a path for a filter option value inside a filtergraph (two escaping levels: option
/// value `\ ' :`, then graph `\ ' [ ] , ;`).
pub fn filter_path(path: &Path) -> String {
    let forward = path.to_string_lossy().replace('\\', "/");
    let mut level1 = String::with_capacity(forward.len() + 8);
    for c in forward.chars() {
        if matches!(c, '\\' | '\'' | ':') {
            level1.push('\\');
        }
        level1.push(c);
    }
    let mut level2 = String::with_capacity(level1.len() + 8);
    for c in level1.chars() {
        if matches!(c, '\\' | '\'' | '[' | ']' | ',' | ';') {
            level2.push('\\');
        }
        level2.push(c);
    }
    level2
}

/// What a successful run left behind worth telling the user.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Decoder complaints FFmpeg recovered from (damaged frames were skipped).
    pub decode_errors: usize,
}

/// Wall-clock limit for one pass: generous for the slowest encoder (FLAC's exhaustive search on
/// high-rate multichannel audio runs at a few times real time), so only a hung FFmpeg hits it;
/// the stall timeout catches one that stops reporting progress much sooner.
pub fn total_timeout(input_len: u64, duration_s: Option<f64>) -> Duration {
    let realtime = duration_s.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0);
    Duration::from_secs(120 + 2 * input_len / 1_000_000) + Duration::from_secs_f64(realtime.min(1e7))
}

/// Runs `pass`; `Ok` only when FFmpeg exited cleanly and wrote a non-empty output.
pub fn run(pass: &Pass<'_>, sink: &dyn ProgressSink) -> Result<Report, CodecError> {
    let mut read_paths = vec![pass.input.to_path_buf()];
    read_paths.extend(pass.picture_comment.map(Path::to_path_buf));
    let write_dir = pass.output.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let used_soxr =
        pass.plan.sample_rate.is_some() && pass.plan.encoder != Encoder::Copy && !SOXR_MISSING.load(Ordering::Relaxed);
    let invocation = ToolInvocation {
        read_paths,
        write_dirs: vec![write_dir],
        memory_limit: Some(MEMORY_LIMIT),
        stall_timeout: Duration::from_secs(60),
        total_timeout: Some(total_timeout(pass.input_len, pass.analysis.duration_s)),
        progress: ToolProgress::Ffmpeg { total_us: pass.analysis.duration_s.map_or(0, |d| (d * 1e6) as u64) },
        ..ToolInvocation::new("ffmpeg")
    }
    .args(args(pass));
    let out = host::host().run_tool(&invocation, sink, None)?;
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    if out.exit_code != 0 {
        if used_soxr && String::from_utf8_lossy(&out.stderr).contains(NO_SOXR) {
            tracing::info!("FFmpeg lacks libsoxr; resampling with swresample instead");
            SOXR_MISSING.store(true, Ordering::Relaxed);
            return run(pass, sink);
        }
        return Err(classify(&out.stderr));
    }
    match std::fs::metadata(pass.output) {
        Ok(m) if m.len() > 0 => {}
        _ => {
            return Err(CodecError::Tool(format!(
                "FFmpeg reported success but wrote no output: {}",
                stderr_summary(&out.stderr)
            )));
        }
    }
    let decode_errors = String::from_utf8_lossy(&out.stderr).lines().filter(|l| !l.trim().is_empty()).count();
    Ok(Report { decode_errors })
}

/// Copies the first attached picture out of `input` (used when only ffprobe could read the file
/// but the output needs the picture bytes for an Ogg comment).
pub fn extract_picture(input: &Path, out: &Path, sink: &dyn ProgressSink) -> Result<Vec<u8>, CodecError> {
    let invocation = ToolInvocation {
        read_paths: vec![input.to_path_buf()],
        write_dirs: vec![out.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf)],
        memory_limit: Some(MEMORY_LIMIT),
        stall_timeout: Duration::from_secs(30),
        total_timeout: Some(Duration::from_secs(60)),
        ..ToolInvocation::new("ffmpeg")
    }
    .args(["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-y", "-i"])
    .arg(input.as_os_str())
    .args(["-map", "0:disp:attached_pic", "-c", "copy", "-frames:v", "1", "-update", "1", "-f", "image2"])
    .arg(out.as_os_str());
    let result = host::host().run_tool(&invocation, sink, None)?;
    if result.exit_code != 0 {
        return Err(classify(&result.stderr));
    }
    std::fs::read(out).map_err(CodecError::from)
}

fn classify(stderr: &[u8]) -> CodecError {
    let text = String::from_utf8_lossy(stderr);
    let summary = stderr_summary(stderr);
    let lower = text.to_ascii_lowercase();
    if lower.contains("invalid data found")
        || lower.contains("error while decoding")
        || lower.contains("could not find codec parameters")
        || lower.contains("invalid frame")
        || lower.contains("header missing")
    {
        CodecError::Corrupt(format!("the audio stream is damaged ({summary})"))
    } else if lower.contains("not currently supported in container")
        || lower.contains("unsupported codec")
        || lower.contains("decoder not found")
        || lower.contains("unknown decoder")
        || lower.contains("invalid channel layout")
    {
        CodecError::Unsupported(format!("FFmpeg cannot convert this stream: {summary}"))
    } else {
        CodecError::Tool(format!("FFmpeg failed: {summary}"))
    }
}

/// The last few meaningful stderr lines, shortened for a one-line message.
pub fn stderr_summary(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut lines: Vec<&str> = text
        .lines()
        .map(strip_context)
        .filter(|l| !l.is_empty() && !l.starts_with("Task finished") && !l.starts_with("Terminating thread"))
        .collect();
    lines.dedup();
    let tail = lines[lines.len().saturating_sub(3)..].join(" / ");
    let mut out: String = tail.chars().take(400).collect();
    if out.is_empty() {
        out.push_str("no diagnostic output");
    }
    out
}

/// Drops FFmpeg's `[component @ 0x…]` prefixes.
fn strip_context(line: &str) -> &str {
    let mut rest = line.trim();
    while rest.starts_with('[') {
        match rest.find("] ") {
            Some(end) => rest = rest[end + 2..].trim_start(),
            None => break,
        }
    }
    rest
}

/// Maps a sub-task's 0-100 onto `lo..=hi` of the job.
pub struct Phase<'a> {
    pub inner: &'a dyn ProgressSink,
    pub lo: u8,
    pub hi: u8,
}

impl ProgressSink for Phase<'_> {
    fn progress(&self, percent: u8) {
        let span = u32::from(self.hi.saturating_sub(self.lo));
        self.inner.progress(self.lo + (span * u32::from(percent.min(100)) / 100) as u8);
    }

    fn preview(&self, preview: Preview<'_>) {
        self.inner.preview(preview);
    }

    fn log(&self, message: &str) {
        self.inner.log(message);
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::SourceCodec;
    use crate::sniff::Container;
    use std::sync::Mutex;

    fn analysis(codec: SourceCodec, channels: u16) -> Analysis {
        Analysis {
            container: Container::Wav,
            codec,
            sample_rate: 44_100,
            channels,
            lfe: false,
            speakers: None,
            bits: Some(16),
            duration_s: Some(10.0),
            bitrate_bps: Some(1_411_200),
            audio_bytes: 1_764_000,
            trailing_tag_bytes: 0,
            audio_streams: 1,
            video_streams: 0,
            covers: Vec::new(),
            cover_streams: 0,
            gains: Gains::default(),
            protected: false,
        }
    }

    fn strings(v: Vec<OsString>) -> Vec<String> {
        v.into_iter().map(|s| s.to_string_lossy().into_owned()).collect()
    }

    fn plan(encoder: Encoder, muxer: Muxer) -> Plan {
        Plan {
            encoder,
            muxer,
            extension: "x".into(),
            sample_rate: None,
            downmix_stereo: false,
            channel_map: None,
            discrete_channels: false,
            notes: Vec::new(),
        }
    }

    #[test]
    fn opus_strip_with_replaygain_and_waveform() {
        let mut a = analysis(SourceCodec::Flac, 2);
        a.gains.absorb("REPLAYGAIN_TRACK_GAIN", "-6.5 dB");
        let mut p = plan(Encoder::Opus { kbps: 160, constrained: false }, Muxer::Opus);
        p.sample_rate = Some(48_000);
        let pass = Pass {
            input: Path::new("in.flac"),
            input_len: 1_000_000,
            output: Path::new("out/o.opus"),
            plan: &p,
            analysis: &a,
            metadata: MetadataMode::Strip,
            trim: None,
            picture_comment: None,
            map_pictures: false,
            wave: Some(WaveOut { path: Path::new("C:\\s p\\w.txt"), samples: 1723 }),
        };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-i in.flac -map 0:a "), "{s}");
        assert!(s.contains("-c:a libopus -application audio -compression_level 10 -b:a 160k -vbr on"), "{s}");
        assert!(s.contains("-af aresample=48000:resampler=soxr -ar 48000"), "{s}");
        assert!(s.contains("-map_metadata:g -1 -map_metadata:s -1"), "{s}");
        assert!(s.contains("-metadata R128_TRACK_GAIN=-2944 -metadata:s:a:0 R128_TRACK_GAIN=-2944"), "{s}");
        assert!(!s.contains("-xerror"));
        assert!(s.contains("-progress pipe:1 -f opus out/o.opus -map 0:a:0 -af asetnsamples=n=1723:p=0,"), "{s}");
        assert!(s.ends_with("file=C\\\\:/s p/w.txt -f null -"), "{s}");
    }

    #[test]
    fn flac_keep_with_pictures() {
        let a = analysis(SourceCodec::Pcm { float: false, bits: 24 }, 2);
        let p = plan(Encoder::Flac { search: true, bits32: false }, Muxer::Flac);
        let pass = Pass {
            input: Path::new("a.wav"),
            input_len: 1_000_000,
            output: Path::new("o.flac"),
            plan: &p,
            analysis: &a,
            metadata: MetadataMode::Keep,
            trim: None,
            picture_comment: None,
            map_pictures: true,
            wave: None,
        };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-xerror"));
        assert!(s.contains("-map 0:a:0 -map 0:disp:attached_pic? -c:v copy -disposition:v attached_pic"), "{s}");
        assert!(s.contains("-c:a flac -compression_level 8 -prediction_order_method search"), "{s}");
        assert!(!s.contains("map_metadata"), "Keep relies on FFmpeg's default mapping: {s}");
    }

    #[test]
    fn mp3_and_copy_variants() {
        let a = analysis(SourceCodec::Mp3, 6);
        let mut p = plan(Encoder::Mp3(Mp3Rate::Vbr(4)), Muxer::Mp3);
        p.downmix_stereo = true;
        let pass = Pass {
            input: Path::new("i"),
            input_len: 1_000_000,
            output: Path::new("o"),
            plan: &p,
            analysis: &a,
            metadata: MetadataMode::Strip,
            trim: None,
            picture_comment: None,
            map_pictures: false,
            wave: None,
        };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-c:a libmp3lame -q:a 4 -ac 2"), "{s}");
        assert!(s.contains("-id3v2_version 3 -write_id3v1 0"), "{s}");

        let copy = plan(Encoder::Copy, Muxer::Opus);
        let pass =
            Pass { plan: &copy, metadata: MetadataMode::Keep, picture_comment: Some(Path::new("m.txt")), ..pass };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-f ffmetadata -i m.txt -map 0:a -c:a copy"), "{s}");
        assert!(s.contains("-map_metadata:s:a:0 0:g -map_metadata:s:a:0 1:g"), "{s}");

        let mut ogg = analysis(SourceCodec::Vorbis, 2);
        ogg.container = Container::Ogg;
        let m4a = plan(Encoder::Aac { kbps: 160 }, Muxer::Ipod);
        let pass = Pass { plan: &m4a, analysis: &ogg, picture_comment: None, ..pass };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-map_metadata 0:s:a:0"), "Ogg stream tags become M4A global tags: {s}");
        assert!(s.contains("-movflags +faststart"), "{s}");
    }

    #[test]
    fn flac_with_trailing_tags_is_read_up_to_the_audio() {
        let mut a = analysis(SourceCodec::Flac, 6);
        a.container = Container::Flac;
        a.trailing_tag_bytes = 128;
        let mut p = plan(Encoder::Opus { kbps: 344, constrained: false }, Muxer::Opus);
        p.channel_map = Some("channelmap=map=SL-BL:channel_layout=5.1".into());
        let pass = Pass {
            input: Path::new("E:\\m\\a.flac"),
            input_len: 10_128,
            output: Path::new("o"),
            plan: &p,
            analysis: &a,
            metadata: MetadataMode::Strip,
            trim: None,
            picture_comment: None,
            map_pictures: false,
            wave: None,
        };
        let s = strings(args(&pass)).join(" ");
        assert!(s.contains("-i subfile,,start,0,end,10000,,:E:\\m\\a.flac -map"), "{s}");
        assert!(s.contains("-af channelmap=map=SL-BL:channel_layout=5.1 "), "{s}");
        // MPEG and ADTS demuxers skip trailing tags themselves.
        let mut mpa = a.clone();
        mpa.container = Container::Mpa;
        let s = strings(args(&Pass { analysis: &mpa, ..pass })).join(" ");
        assert!(s.contains("-i E:\\m\\a.flac -map"), "{s}");
    }

    #[test]
    fn timeout_scales_with_duration() {
        assert_eq!(total_timeout(0, None), Duration::from_secs(120));
        // A day-long 32 kbps audiobook (346 MB) must not be cut off by a size-only budget.
        assert!(total_timeout(345_600_000, Some(86_400.0)) > Duration::from_secs(86_400));
        assert_eq!(total_timeout(1, Some(f64::NAN)), Duration::from_secs(120));
    }

    #[test]
    fn filter_path_escaping() {
        assert_eq!(filter_path(Path::new("E:\\a b\\c,d;e'f[g]")), "E\\\\:/a b/c\\,d\\;e\\\\\\'f\\[g\\]");
    }

    #[test]
    fn error_classification() {
        assert!(matches!(classify(b"x.mp3: Invalid data found when processing input\n"), CodecError::Corrupt(_)));
        assert!(matches!(classify(b"[opus] Invalid channel layout 7.1 for mapping\n"), CodecError::Unsupported(_)));
        assert!(matches!(classify(b"something else\n"), CodecError::Tool(_)));
        assert_eq!(stderr_summary(b""), "no diagnostic output");
        assert_eq!(stderr_summary(b"a\n\nb\nc\nd\n"), "b / c / d");
        let real = b"[flac @ 0000011575d4ef80] invalid sync code\n\
                     [aist#0:0/flac @ 01] [dec:flac @ 02] Decoding error: Invalid data found when processing input\n\
                     [aist#0:0/flac @ 01] [dec:flac @ 02] Task finished with error code: -1094995529\n";
        assert_eq!(
            stderr_summary(real),
            "invalid sync code / Decoding error: Invalid data found when processing input"
        );
    }

    #[test]
    fn phase_scales_progress() {
        struct Rec(Mutex<Vec<u8>>);
        impl ProgressSink for Rec {
            fn progress(&self, p: u8) {
                self.0.lock().unwrap().push(p);
            }
        }
        let rec = Rec(Mutex::new(Vec::new()));
        let phase = Phase { inner: &rec, lo: 70, hi: 95 };
        phase.progress(0);
        phase.progress(50);
        phase.progress(200);
        assert_eq!(*rec.0.lock().unwrap(), vec![70, 82, 95]);
    }
}
