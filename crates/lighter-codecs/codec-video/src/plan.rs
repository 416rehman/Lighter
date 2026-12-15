//! What happens to every stream, which container is written, and the ffmpeg command lines that
//! do it. Pure functions of the probe report and the settings, so they are unit-tested directly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::common::MetadataMode;
use lighter_plugin_sdk::resize::{Plan, Request};

use crate::SourceKind;
use crate::ffmpeg;
use crate::hardware::{HwEncoder, Rate};
use crate::params::{AudioChoice, Family, av1_crf, x264_crf};
use crate::probe::{Chroma, MediaInfo, Stream, StreamKind, Transform, VideoProps};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Muxer {
    Mp4,
    Mov,
    Matroska,
    WebM,
    Avi,
}

impl Muxer {
    pub(crate) fn format(self) -> &'static str {
        match self {
            Muxer::Mp4 => "mp4",
            Muxer::Mov => "mov",
            Muxer::Matroska => "matroska",
            Muxer::WebM => "webm",
            Muxer::Avi => "avi",
        }
    }

    /// Demuxer that reads this muxer's output back (finishing pass).
    pub(crate) fn demuxer(self) -> &'static str {
        match self {
            Muxer::Mp4 | Muxer::Mov => "mov",
            Muxer::Matroska | Muxer::WebM => "matroska",
            Muxer::Avi => "avi",
        }
    }

    pub(crate) fn is_iso(self) -> bool {
        matches!(self, Muxer::Mp4 | Muxer::Mov)
    }

    fn video_copy_ok(self, codec: &str) -> bool {
        match self {
            Muxer::Mp4 => matches!(
                codec,
                "h264" | "hevc" | "av1" | "vp9" | "mpeg4" | "mpeg2video" | "mpeg1video" | "mjpeg" | "png" | "vvc"
            ),
            Muxer::Mov => !matches!(codec, "av1" | "vp9" | "vp8" | "theora"),
            Muxer::WebM => matches!(codec, "vp8" | "vp9" | "av1"),
            Muxer::Matroska => true,
            Muxer::Avi => matches!(codec, "h264" | "mpeg4" | "mjpeg" | "mpeg2video" | "dvvideo"),
        }
    }

    fn cover_art_ok(self, codec: &str) -> bool {
        match self {
            Muxer::Mp4 | Muxer::Mov => matches!(codec, "mjpeg" | "png" | "bmp"),
            Muxer::Matroska => true,
            Muxer::WebM | Muxer::Avi => false,
        }
    }

    pub(crate) fn audio_copy_ok(self, codec: &str) -> bool {
        match self {
            Muxer::Mp4 => matches!(codec, "aac" | "mp3" | "mp2" | "ac3" | "eac3" | "opus" | "flac" | "alac" | "dts"),
            Muxer::Mov => {
                matches!(codec, "aac" | "mp3" | "mp2" | "ac3" | "eac3" | "alac" | "adpcm_ima_qt")
                    || codec.starts_with("pcm_")
            }
            Muxer::WebM => matches!(codec, "opus" | "vorbis"),
            Muxer::Matroska => true,
            Muxer::Avi => matches!(codec, "mp3" | "mp2" | "ac3") || codec.starts_with("pcm_"),
        }
    }

    fn carries(self, codec: AudioCodec) -> bool {
        match codec {
            AudioCodec::Opus => !matches!(self, Muxer::Mov | Muxer::Avi),
            AudioCodec::Aac => !matches!(self, Muxer::WebM | Muxer::Avi),
            AudioCodec::Mp3 => self == Muxer::Avi,
        }
    }

    fn preferred_audio(self) -> AudioCodec {
        match self {
            Muxer::Mp4 | Muxer::Mov => AudioCodec::Aac,
            Muxer::Avi => AudioCodec::Mp3,
            Muxer::Matroska | Muxer::WebM => AudioCodec::Opus,
        }
    }

    fn subtitle(self, codec: &str) -> SubtitlePlan {
        let text = TEXT_SUBTITLES.contains(&codec);
        match self {
            Muxer::Mp4 | Muxer::Mov if codec == "mov_text" => SubtitlePlan::Copy,
            Muxer::Mp4 if matches!(codec, "dvd_subtitle" | "ttml") => SubtitlePlan::Copy,
            Muxer::Mov if codec == "eia_608" => SubtitlePlan::Copy,
            Muxer::Mp4 | Muxer::Mov if text => SubtitlePlan::Convert("mov_text"),
            Muxer::Matroska
                if matches!(
                    codec,
                    "subrip"
                        | "ass"
                        | "ssa"
                        | "webvtt"
                        | "text"
                        | "hdmv_pgs_subtitle"
                        | "dvd_subtitle"
                        | "dvb_subtitle"
                        | "arib_caption"
                ) =>
            {
                SubtitlePlan::Copy
            }
            Muxer::Matroska if text => SubtitlePlan::Convert("srt"),
            Muxer::WebM if codec == "webvtt" => SubtitlePlan::Copy,
            Muxer::WebM if text => SubtitlePlan::Convert("webvtt"),
            Muxer::Avi if codec == "xsub" => SubtitlePlan::Copy,
            _ => SubtitlePlan::Drop,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Muxer::Mp4 => "MP4",
            Muxer::Mov => "MOV",
            Muxer::Matroska => "MKV",
            Muxer::WebM => "WebM",
            Muxer::Avi => "AVI",
        }
    }
}

/// Colour names `setparams` accepts, as ffprobe prints them; anything else is left untagged.
const PRIMARIES: &[&str] = &[
    "bt709",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "film",
    "bt2020",
    "smpte428",
    "smpte431",
    "smpte432",
    "jedec-p22",
    "ebu3213",
];
const TRANSFERS: &[&str] = &[
    "bt709",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "linear",
    "log100",
    "log316",
    "iec61966-2-4",
    "bt1361e",
    "iec61966-2-1",
    "bt2020-10",
    "bt2020-12",
    "smpte2084",
    "smpte428",
    "arib-std-b67",
];
const MATRICES: &[&str] = &[
    "bt709",
    "fcc",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "ycgco",
    "bt2020nc",
    "bt2020c",
    "smpte2085",
    "chroma-derived-nc",
    "chroma-derived-c",
    "ictcp",
];
const CHROMA_LOCATIONS: &[&str] = &["left", "center", "topleft", "top", "bottomleft", "bottom"];

/// Subtitle formats ffmpeg can decode to text and re-encode in another text format.
const TEXT_SUBTITLES: &[&str] = &[
    "subrip",
    "ass",
    "ssa",
    "webvtt",
    "mov_text",
    "text",
    "microdvd",
    "subviewer",
    "subviewer1",
    "sami",
    "realtext",
    "jacosub",
    "mpl2",
    "pjs",
    "vplayer",
    "stl",
    "eia_608",
];

/// Lossy codecs already efficient enough to keep.
const EFFICIENT_AUDIO: &[&str] = &["aac", "opus", "ac3", "eac3", "mp3", "vorbis"];
const EFFICIENT_BPS_PER_PAIR: u64 = 192_000;
const ENCODE_BPS_PER_CHANNEL: u64 = 64_000;

/// Stream titles longer than this are cut when re-added after stripping metadata.
const MAX_TITLE_CHARS: usize = 200;

const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtitlePlan {
    Copy,
    Convert(&'static str),
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioCodec {
    Opus,
    Aac,
    Mp3,
}

impl AudioCodec {
    fn encoder(self) -> &'static str {
        match self {
            AudioCodec::Opus => "libopus",
            AudioCodec::Aac => "aac",
            AudioCodec::Mp3 => "libmp3lame",
        }
    }

    fn label(self) -> &'static str {
        match self {
            AudioCodec::Opus => "Opus",
            AudioCodec::Aac => "AAC",
            AudioCodec::Mp3 => "MP3",
        }
    }

    fn codec_name(self) -> &'static str {
        match self {
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "aac",
            AudioCodec::Mp3 => "mp3",
        }
    }

    /// Lowest rate per stereo pair that still sounds acceptable.
    fn floor_per_pair(self) -> u64 {
        match self {
            AudioCodec::Opus => 32_000,
            AudioCodec::Aac => 48_000,
            AudioCodec::Mp3 => 64_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    EncodeVideo,
    Copy,
    /// `capped` holds the rate to a target-size budget: Opus VBR otherwise spends 50% more on
    /// tonal music than asked.
    EncodeAudio {
        codec: AudioCodec,
        bitrate: u64,
        channels: u32,
        capped: bool,
    },
    ConvertSubtitle(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub input: u32,
    pub action: Action,
}

/// Output streams in source order, plus notes for the user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Decisions {
    pub streams: Vec<Decision>,
    pub notes: Vec<String>,
}

impl Decisions {
    pub(crate) fn encodes_video(&self) -> bool {
        self.streams.iter().any(|d| d.action == Action::EncodeVideo)
    }

    /// Bits per second of all audio as it will be written; copied streams of unknown rate count
    /// as the efficient ceiling per stereo pair.
    pub(crate) fn audio_bps(&self, info: &MediaInfo) -> u64 {
        self.streams
            .iter()
            .map(|d| match &d.action {
                Action::EncodeAudio { bitrate, .. } => *bitrate,
                Action::Copy => stream(info, d.input)
                    .filter(|s| s.kind == StreamKind::Audio)
                    .map_or(0, |s| s.bit_rate.unwrap_or_else(|| EFFICIENT_BPS_PER_PAIR * pairs(s))),
                _ => 0,
            })
            .sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoMode {
    Encode,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioPolicy {
    /// Lossless: every audio stream is copied.
    CopyAll,
    Choice {
        choice: AudioChoice,
        /// Re-encode even efficient audio so its cut matches the video frame boundary.
        trim: bool,
        /// Target-size budget for all audio together, bits per second.
        budget: Option<u64>,
    },
}

fn stream(info: &MediaInfo, index: u32) -> Option<&Stream> {
    info.streams.iter().find(|s| s.index == index)
}

fn pairs(s: &Stream) -> u64 {
    let channels = s.audio.as_ref().map_or(2, |a| a.channels.max(1));
    u64::from(channels.div_ceil(2))
}

/// Decide every stream's fate. `Err` names why a stream copy into `muxer` is impossible.
pub(crate) fn decide(
    info: &MediaInfo,
    muxer: Muxer,
    video: VideoMode,
    audio: AudioPolicy,
) -> Result<Decisions, String> {
    let mut out = Decisions::default();
    let mut dropped_subs: Vec<&str> = Vec::new();
    let mut trimmed_subs = false;
    let mut dropped_data = 0usize;
    let mut dropped_covers = 0usize;
    let mut dropped_attachments = 0usize;
    let mut styled_to_plain = false;

    let audio_streams: Vec<&Stream> = info.streams.iter().filter(|s| s.kind == StreamKind::Audio).collect();
    let per_stream_budget = match audio {
        AudioPolicy::Choice { budget: Some(b), .. } if !audio_streams.is_empty() => {
            Some(b / audio_streams.len() as u64)
        }
        _ => None,
    };

    for s in &info.streams {
        let action = match s.kind {
            StreamKind::Video if s.attached_pic => {
                if muxer.cover_art_ok(&s.codec) {
                    Some(Action::Copy)
                } else {
                    dropped_covers += 1;
                    None
                }
            }
            StreamKind::Video if s.video.is_none() => None,
            StreamKind::Video => match video {
                VideoMode::Encode => Some(Action::EncodeVideo),
                VideoMode::Copy if muxer.video_copy_ok(&s.codec) => Some(Action::Copy),
                VideoMode::Copy => {
                    return Err(format!("{} cannot hold {} video without re-encoding", muxer.label(), s.codec));
                }
            },
            StreamKind::Audio => decide_audio(s, muxer, audio, per_stream_budget).map(|(action, note)| {
                out.notes.extend(note);
                action
            }),
            // FFmpeg copies full subtitle packets, even ones crossing the end of an output
            // interval. They can expose dialogue after the cut and extend the playable file.
            StreamKind::Subtitle if matches!(audio, AudioPolicy::Choice { trim: true, .. }) => {
                trimmed_subs = true;
                None
            }
            StreamKind::Subtitle => match muxer.subtitle(&s.codec) {
                SubtitlePlan::Copy => Some(Action::Copy),
                SubtitlePlan::Convert(to) => {
                    styled_to_plain |= matches!(s.codec.as_str(), "ass" | "ssa") && to != "ass";
                    Some(Action::ConvertSubtitle(to))
                }
                SubtitlePlan::Drop => {
                    dropped_subs.push(subtitle_label(&s.codec));
                    None
                }
            },
            StreamKind::Attachment if muxer == Muxer::Matroska => Some(Action::Copy),
            StreamKind::Attachment => {
                dropped_attachments += 1;
                None
            }
            // MP4 chapter text tracks and QuickTime timecode tracks are rebuilt by the muxer from
            // the chapters and the timecode tag, so dropping them loses nothing.
            StreamKind::Data if s.codec_tag == "text" || s.codec_tag == "tmcd" => None,
            StreamKind::Data | StreamKind::Other => {
                dropped_data += 1;
                None
            }
        };
        if let Some(action) = action {
            out.streams.push(Decision { input: s.index, action });
        }
    }

    if !audio_streams.is_empty() && matches!(audio, AudioPolicy::Choice { choice: AudioChoice::Mute, .. }) {
        out.notes.push("Removed all audio tracks".into());
    }
    if trimmed_subs {
        out.notes.push("Subtitles omitted because cues can extend beyond the trimmed clip".into());
    }
    if !dropped_subs.is_empty() {
        let count = dropped_subs.len();
        dropped_subs.sort_unstable();
        dropped_subs.dedup();
        out.notes.push(format!(
            "{count} subtitle track{} dropped: {} cannot hold {} subtitles",
            if count == 1 { "" } else { "s" },
            muxer.label(),
            dropped_subs.join(" or ")
        ));
    }
    if styled_to_plain {
        out.notes.push(format!("styled ASS subtitles became plain text ({} has no styled subtitles)", muxer.label()));
    }
    if dropped_covers > 0 {
        out.notes.push(format!("cover art dropped: {} cannot hold it", muxer.label()));
    }
    if dropped_attachments > 0 {
        out.notes
            .push(format!("{dropped_attachments} attachment(s) dropped: {} cannot hold attachments", muxer.label()));
    }
    if dropped_data > 0 {
        out.notes.push(format!("{dropped_data} data track(s) (telemetry or private data) not carried over"));
    }
    Ok(out)
}

fn subtitle_label(codec: &str) -> &str {
    match codec {
        "hdmv_pgs_subtitle" => "PGS",
        "dvd_subtitle" => "VobSub",
        "dvb_subtitle" => "DVB",
        "dvb_teletext" => "teletext",
        "xsub" => "XSUB",
        other => other,
    }
}

fn decide_audio(
    s: &Stream,
    muxer: Muxer,
    policy: AudioPolicy,
    budget: Option<u64>,
) -> Option<(Action, Option<String>)> {
    let (choice, target_mode) = match policy {
        AudioPolicy::CopyAll => return Some((Action::Copy, None)),
        AudioPolicy::Choice { choice, budget, .. } => (choice, budget.is_some()),
    };
    let limit = if muxer == Muxer::Avi { 2 } else { 8 };
    let channels = s.audio.as_ref().map_or(2, |a| if a.channels == 0 { 2 } else { a.channels.min(limit) });
    let pairs = u64::from(channels.div_ceil(2));
    let copyable = !matches!(policy, AudioPolicy::Choice { trim: true, .. }) && muxer.audio_copy_ok(&s.codec);
    let default_rate = (ENCODE_BPS_PER_CHANNEL * u64::from(channels)).clamp(64_000, 512_000);
    let encode = |codec: AudioCodec| {
        let mut bitrate = default_rate;
        if let Some(b) = budget {
            bitrate = bitrate.min(b).max(codec.floor_per_pair() * pairs);
        }
        Action::EncodeAudio { codec, bitrate: bitrate / 1000 * 1000, channels, capped: budget.is_some() }
    };
    // Re-encoding a stream that already is the requested codec at or below the requested rate
    // only loses quality.
    let already = |codec: AudioCodec, rate: u64| {
        copyable && s.codec == codec.codec_name() && s.bit_rate.is_some_and(|b| b <= rate + rate / 20)
    };
    let source = audio_label(&s.codec);
    Some(match choice {
        AudioChoice::Mute => return None,
        AudioChoice::Auto => {
            let efficient = EFFICIENT_AUDIO.contains(&s.codec.as_str())
                && s.bit_rate.is_none_or(|b| b <= EFFICIENT_BPS_PER_PAIR * pairs);
            let fits_budget = match budget {
                Some(b) => s.bit_rate.is_some_and(|rate| rate <= b),
                None => true,
            };
            if copyable && efficient && fits_budget {
                (Action::Copy, None)
            } else {
                let codec = muxer.preferred_audio();
                let action = encode(codec);
                let reason = if target_mode && copyable && efficient { " to fit the target size" } else { "" };
                let note = format!("audio {source} → {} {}{reason}", codec.label(), rate_label(&action));
                (action, Some(note))
            }
        }
        AudioChoice::Copy if copyable => (Action::Copy, None),
        AudioChoice::Copy => {
            let codec = muxer.preferred_audio();
            let action = encode(codec);
            let note = format!(
                "{} cannot hold {source} audio; encoded {} {}",
                muxer.label(),
                codec.label(),
                rate_label(&action)
            );
            (action, Some(note))
        }
        AudioChoice::Opus | AudioChoice::Aac => {
            let wanted = if choice == AudioChoice::Opus { AudioCodec::Opus } else { AudioCodec::Aac };
            let codec = if muxer.carries(wanted) { wanted } else { muxer.preferred_audio() };
            let action = encode(codec);
            if let Action::EncodeAudio { bitrate, .. } = action
                && already(codec, bitrate)
            {
                return Some((Action::Copy, None));
            }
            let note = if codec == wanted {
                format!("audio {source} → {} {}", codec.label(), rate_label(&action))
            } else {
                format!(
                    "{} cannot hold {}; audio {source} → {} {}",
                    muxer.label(),
                    wanted.label(),
                    codec.label(),
                    rate_label(&action)
                )
            };
            (action, Some(note))
        }
    })
}

fn rate_label(action: &Action) -> String {
    match action {
        Action::EncodeAudio { bitrate, .. } => format!("{}k", bitrate / 1000),
        _ => String::new(),
    }
}

fn audio_label(codec: &str) -> String {
    match codec {
        "aac" => "AAC".into(),
        "opus" => "Opus".into(),
        "ac3" => "AC-3".into(),
        "eac3" => "E-AC-3".into(),
        "mp3" => "MP3".into(),
        "vorbis" => "Vorbis".into(),
        "flac" => "FLAC".into(),
        "alac" => "ALAC".into(),
        "truehd" => "TrueHD".into(),
        "dts" => "DTS".into(),
        c if c.starts_with("pcm_") => "PCM".into(),
        c => c.to_ascii_uppercase(),
    }
}

/// Container written for a source and the codec family encoded into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Container {
    pub muxer: Muxer,
    pub extension: String,
    pub family: Family,
    pub notes: Vec<String>,
}

/// An explicit format takes precedence over a codec that its container cannot play.
/// Lossless copies streams, so it checks their actual codecs separately.
pub(crate) fn selected_container(target: SourceKind, requested: Family, lossless: bool) -> Container {
    let muxer = target.muxer();
    let family = match (muxer, requested) {
        (Muxer::WebM, _) => Family::Av1,
        (Muxer::Avi, _) => Family::H264,
        (Muxer::Mov, Family::Av1) => Family::Hevc,
        _ => requested,
    };
    let mut notes = Vec::new();
    if !lossless && family != requested {
        notes.push(format!("Encoded {} for {} compatibility", family.label(), muxer.label()));
    }
    Container { muxer, extension: target.extensions()[0].into(), family, notes }
}

/// Keeps the container type, with the exceptions forced by what each container can hold.
pub(crate) fn container(kind: SourceKind, input_ext: &str, requested: Family, lossless: bool) -> Container {
    let ext = input_ext.to_ascii_lowercase();
    let mut notes = Vec::new();
    if lossless {
        // A remux keeps the name whenever the extension belongs to the same container family
        // (a Matroska file named .webm stays .webm).
        let known = SourceKind::ALL
            .iter()
            .filter(|k| k.demuxer() == kind.demuxer())
            .any(|k| k.extensions().contains(&ext.as_str()));
        let extension = if known { ext } else { kind.extensions()[0].to_owned() };
        return Container { muxer: kind.muxer(), extension, family: requested, notes };
    }
    let (mut muxer, mut extension) = match kind {
        SourceKind::Mp4 | SourceKind::Mov => match ext.as_str() {
            "mov" | "qt" => (Muxer::Mov, ext),
            "mp4" | "m4v" => (Muxer::Mp4, ext),
            "3gp" | "3g2" => {
                notes.push("3GP → MP4: 3GP cannot hold modern codecs".to_owned());
                (Muxer::Mp4, "mp4".to_owned())
            }
            _ if kind == SourceKind::Mov => (Muxer::Mov, "mov".to_owned()),
            _ => (Muxer::Mp4, "mp4".to_owned()),
        },
        SourceKind::Matroska | SourceKind::WebM => match ext.as_str() {
            "webm" => (Muxer::WebM, ext),
            "mkv" | "mk3d" | "mka" => (Muxer::Matroska, ext),
            _ if kind == SourceKind::WebM => (Muxer::WebM, "webm".to_owned()),
            _ => (Muxer::Matroska, "mkv".to_owned()),
        },
        SourceKind::Avi => {
            notes.push("AVI → MP4: AVI cannot hold modern codecs reliably".to_owned());
            (Muxer::Mp4, "mp4".to_owned())
        }
    };
    let mut family = requested;
    if muxer == Muxer::WebM && family != Family::Av1 {
        notes.push(format!("WebM holds AV1 but not {}; encoded AV1", family.label()));
        family = Family::Av1;
    }
    if muxer == Muxer::Mov && family == Family::Av1 {
        notes.push("MOV cannot hold AV1; wrote MP4".to_owned());
        muxer = Muxer::Mp4;
        extension = "mp4".to_owned();
    }
    Container { muxer, extension, family, notes }
}

/// Which encoder produces the video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Encoder {
    Software(Family),
    Hardware(HwEncoder),
}

impl Encoder {
    pub(crate) fn family(&self) -> Family {
        match self {
            Encoder::Software(f) => *f,
            Encoder::Hardware(h) => h.family,
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self {
            Encoder::Software(Family::Hevc) => "x265",
            Encoder::Software(Family::Av1) => "SVT-AV1",
            Encoder::Software(Family::H264) => "x264",
            Encoder::Hardware(h) => h.vendor.label(),
        }
    }

    pub(crate) fn is_hardware(&self) -> bool {
        matches!(self, Encoder::Hardware(_))
    }

    /// Two-pass rate control through ffmpeg's `-pass` (SVT-AV1 has none in ffmpeg).
    pub(crate) fn two_pass(&self) -> bool {
        matches!(self, Encoder::Software(Family::Hevc | Family::H264))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    First,
    Second,
}

/// How the video streams are encoded.
#[derive(Debug, Clone)]
pub(crate) struct VideoSpec {
    pub encoder: Encoder,
    pub rate: Rate,
    pub pass: Option<Pass>,
    /// Prefix for two-pass statistics files in the scratch directory.
    pub stats: PathBuf,
    pub ten_bit: bool,
    pub resize: Request,
    /// Uniform downscale factor (0 < f < 1) for target sizes out of reach at full size.
    pub scale: Option<f64>,
    pub threads: usize,
    pub thorough: bool,
}

impl VideoSpec {
    pub(crate) fn stats_file(&self, out_index: usize) -> PathBuf {
        let mut name = self.stats.clone().into_os_string();
        name.push(format!("-{out_index}.log"));
        PathBuf::from(name)
    }
}

/// Where the command writes.
#[derive(Debug, Clone)]
pub(crate) enum Sink {
    File {
        path: PathBuf,
        finish: bool,
    },
    /// First pass of a two-pass encode.
    Null,
}

pub(crate) struct Command<'a> {
    pub input: &'a Path,
    pub kind: SourceKind,
    pub info: &'a MediaInfo,
    pub decisions: &'a Decisions,
    pub muxer: Muxer,
    pub video: Option<&'a VideoSpec>,
    pub metadata: MetadataMode,
    pub trim: Option<lighter_plugin_sdk::trim::Trim>,
    pub sink: Sink,
    /// The job's thread budget for the decoders and the filter graph (`-threads`,
    /// `-filter_threads`); the encoder's own threads come from [`VideoSpec::threads`].
    pub decoder_threads: usize,
    /// File that grows by one line per frame entering the video encoder: progress the stall
    /// detector can see while the encoder fills its lookahead and emits nothing yet.
    pub feed: Option<&'a Path>,
    /// Re-add stream titles after stripping metadata. Off when the command line would be too long.
    pub stream_titles: bool,
}

fn push<S: Into<OsString>>(args: &mut Vec<OsString>, items: impl IntoIterator<Item = S>) {
    args.extend(items.into_iter().map(Into::into));
}

pub(crate) fn base_args() -> Vec<OsString> {
    ["-hide_banner", "-nostdin", "-nostats", "-v", "error", "-y"].map(OsString::from).to_vec()
}

/// Audio-only output never auto-selects a cover, subtitle, data track or chapter.
pub(crate) fn audio_track(
    source: &Path,
    kind: SourceKind,
    index: u32,
    settings: &crate::params::Settings,
    trim: Option<lighter_plugin_sdk::trim::Trim>,
) -> Vec<OsString> {
    let threads = settings.threads.max(1).to_string();
    let mut args = base_args();
    push(&mut args, ["-filter_threads", &threads, "-threads", &threads, "-f", kind.demuxer(), "-i"]);
    args.push(ffmpeg::input_arg(source));
    if let Some(range) = trim {
        args.extend(range.output_args());
    }
    push(&mut args, ["-map", &format!("0:{index}"), "-vn", "-sn", "-dn", "-map_chapters", "-1", "-threads", &threads]);
    if settings.metadata == MetadataMode::Strip {
        push(&mut args, ["-map_metadata:g", "-1", "-map_metadata:s", "-1", "-fflags", "+bitexact"]);
    }
    args
}

/// Keep Apple `mdta` keys (location, make, model) only when asked to keep metadata and the
/// source has them; otherwise the flag would dump every global tag as an `mdta` key.
fn wants_metadata_tags(info: &MediaInfo, muxer: Muxer, metadata: MetadataMode) -> bool {
    metadata == MetadataMode::Keep && muxer.is_iso() && info.tag_keys.iter().any(|k| k.starts_with("com."))
}

/// The full ffmpeg command for an encode, a remux or a first pass.
pub(crate) fn build(c: &Command<'_>) -> Vec<OsString> {
    let mut args = base_args();
    let video = c.video.filter(|_| c.decisions.encodes_video());
    if let Some(Encoder::Hardware(hw)) = video.map(|v| &v.encoder) {
        args.extend(hw.input_args());
    }
    // The job's thread budget (`__threads`) bounds the decoders and the filter graph as well as
    // the encoder; ffmpeg would otherwise start a thread per core for each.
    let threads = c.decoder_threads.max(1).to_string();
    push(&mut args, ["-filter_threads", &threads]);
    if video.is_some() {
        // Rotation is restored as display metadata after encoding (finishing pass), so frames
        // must stay as stored.
        push(&mut args, ["-noautorotate"]);
    }
    push(&mut args, ["-threads", &threads]);
    push(&mut args, ["-f", c.kind.demuxer(), "-i"]);
    args.push(ffmpeg::input_arg(c.input));
    if let Some(trim) = c.trim {
        args.extend(trim.output_args());
    }

    let first_pass = matches!(c.sink, Sink::Null);
    let streams: Vec<&Decision> =
        c.decisions.streams.iter().filter(|d| !first_pass || d.action == Action::EncodeVideo).collect();
    for d in &streams {
        push(&mut args, ["-map".to_owned(), format!("0:{}", d.input)]);
    }
    let mut feed = c.feed;
    for (j, d) in streams.iter().enumerate() {
        let Some(s) = stream(c.info, d.input) else { continue };
        match &d.action {
            Action::EncodeVideo => {
                if let (Some(spec), Some(props)) = (video, s.video.as_ref()) {
                    video_args(&mut args, j, props, spec, c.muxer, c.metadata);
                    if c.muxer == Muxer::Avi {
                        // AVI has no presentation timestamps for out-of-order pictures.
                        push(&mut args, [format!("-bf:{j}"), "0".to_owned()]);
                    }
                    if let Some(path) = feed.take() {
                        push(&mut args, [format!("-stats_enc_pre:{j}")]);
                        args.push(ffmpeg::input_arg(path));
                        push(&mut args, [format!("-stats_enc_pre_fmt:{j}"), ".".to_owned()]);
                    }
                }
            }
            Action::Copy => {
                push(&mut args, [format!("-c:{j}"), "copy".to_owned()]);
                if s.kind == StreamKind::Video && s.codec == "mpeg4" && c.muxer != Muxer::Avi {
                    push(&mut args, [format!("-bsf:{j}"), "mpeg4_unpack_bframes".to_owned()]);
                }
                if s.kind == StreamKind::Video && s.codec == "hevc" && c.muxer.is_iso() && !s.attached_pic {
                    push(&mut args, [format!("-tag:{j}"), "hvc1".to_owned()]);
                }
            }
            Action::EncodeAudio { codec, bitrate, channels, capped } => {
                push(
                    &mut args,
                    [format!("-c:{j}"), codec.encoder().to_owned(), format!("-b:{j}"), bitrate.to_string()],
                );
                if *codec == AudioCodec::Mp3 {
                    push(&mut args, [format!("-ac:{j}"), channels.to_string()]);
                }
                if *capped && *codec == AudioCodec::Opus {
                    push(&mut args, [format!("-vbr:{j}"), "constrained".to_owned()]);
                }
                if let Some(filter) = channel_filter(*channels, s) {
                    push(&mut args, [format!("-filter:{j}"), filter]);
                }
            }
            Action::ConvertSubtitle(to) => push(&mut args, [format!("-c:{j}"), (*to).to_owned()]),
        }
        if !first_pass && c.metadata == MetadataMode::Strip {
            if let Some(lang) = s.language.as_deref().filter(|l| is_language_tag(l)) {
                push(&mut args, [format!("-metadata:s:{j}"), format!("language={lang}")]);
            }
            if c.stream_titles
                && let Some(title) = s.title.as_deref().map(clean_title).filter(|t| !t.is_empty())
            {
                push(&mut args, [format!("-metadata:s:{j}"), format!("title={title}")]);
            }
        }
    }

    match &c.sink {
        Sink::Null => push(&mut args, ["-f", "null", "-progress", "pipe:1", "-stats_period", "0.5", "-"]),
        Sink::File { path, finish } => {
            if c.metadata == MetadataMode::Strip {
                push(&mut args, ["-map_metadata:g", "-1", "-map_metadata:s", "-1", "-fflags", "+bitexact"]);
            }
            if c.info.chapters > 0 {
                push(&mut args, ["-map_chapters", "0"]);
            }
            container_flags(&mut args, c.muxer, *finish, wants_metadata_tags(c.info, c.muxer, c.metadata));
            push(&mut args, ["-max_muxing_queue_size", "4096", "-progress", "pipe:1", "-stats_period", "0.5"]);
            args.push(ffmpeg::input_arg(path));
        }
    }
    args
}

fn container_flags(args: &mut Vec<OsString>, muxer: Muxer, finish: bool, metadata_tags: bool) {
    push(args, ["-f", muxer.format()]);
    let mut movflags = String::new();
    if muxer.is_iso() && finish {
        movflags.push_str("+faststart");
    }
    if metadata_tags {
        movflags.push_str("+use_metadata_tags");
    }
    if !movflags.is_empty() {
        push(args, ["-movflags".to_owned(), movflags]);
    }
    if matches!(muxer, Muxer::Matroska | Muxer::WebM) && finish {
        // The Matroska equivalent of faststart: the seek index up front for streaming players.
        push(args, ["-cues_to_front", "1"]);
    }
}

/// libopus and the AAC encoder accept only standard layouts per channel count; relabel the
/// common variants (5.1(side) → 5.1) and fold anything wider than 7.1.
fn channel_filter(channels: u32, s: &Stream) -> Option<String> {
    let source_channels = s.audio.as_ref().map_or(0, |a| a.channels);
    let layout = match channels {
        3 => "3.0",
        4 => "quad",
        5 => "5.0",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => return None,
    };
    if source_channels > 8 {
        Some(format!("aformat=channel_layouts={layout}"))
    } else if s.audio.as_ref().and_then(|a| a.layout.as_deref()) == Some(layout) {
        None
    } else {
        Some(format!("channelmap=channel_layout={layout}"))
    }
}

fn video_args(
    args: &mut Vec<OsString>,
    j: usize,
    v: &VideoProps,
    spec: &VideoSpec,
    muxer: Muxer,
    metadata: MetadataMode,
) {
    let family = spec.encoder.family();
    let pix_fmt = match &spec.encoder {
        Encoder::Hardware(hw) => hw.pix_fmt(spec.ten_bit),
        Encoder::Software(_) if spec.ten_bit => "yuv420p10le",
        Encoder::Software(_) => "yuv420p",
    };
    let mut filters = Vec::new();
    // Encoders take colour tags from the frames (ffmpeg ignores -color_* options when frames
    // carry their own), so the probed description is stamped onto the frames.
    let rgb = v.chroma == Chroma::Rgb;
    let color = &v.color;
    let mut tags: Vec<String> = Vec::new();
    let mut tag = |key: &str, value: &Option<String>, allowed: &[&str]| {
        if let Some(value) = value.as_deref().filter(|x| allowed.contains(x)) {
            tags.push(format!("{key}={value}"));
        }
    };
    tag("color_primaries", &color.primaries, PRIMARIES);
    tag("color_trc", &color.transfer, TRANSFERS);
    if !rgb {
        tag("colorspace", &color.matrix, MATRICES);
        tag("range", &color.range, &["tv", "pc"]);
    }
    if v.chroma == Chroma::Yuv420 {
        tag("chroma_location", &color.chroma_location, CHROMA_LOCATIONS);
    }
    if !tags.is_empty() {
        filters.push(format!("setparams={}", tags.join(":")));
    }
    if v.interlaced {
        filters.push("bwdif=mode=send_frame:parity=auto:deint=interlaced".to_owned());
    }
    let mut scale = Vec::new();
    let resize = frame_plan(v, spec.resize);
    if let Some(plan) = resize {
        let (w, h) = plan.size;
        if plan.crop {
            filters.push(crop_filter(v, plan.size, false));
        }
        scale.push(format!("{w}:{h}:flags=lanczos"));
    } else if let Some(f) = spec.scale {
        let (w, h) = scaled(v.width, v.height, f);
        scale.push(format!("{w}:{h}:flags=lanczos"));
    }
    if rgb {
        scale.push("out_color_matrix=bt709:out_range=tv".to_owned());
    }
    if !scale.is_empty() {
        filters.push(format!("scale={}", scale.join(":")));
    }
    if resize.is_some() {
        filters.push("setsar=1".into());
    }
    filters.push(format!("format={pix_fmt}"));
    if rgb {
        filters.push("setparams=colorspace=bt709:range=tv".to_owned());
    }
    if let Encoder::Hardware(hw) = &spec.encoder
        && let Some(upload) = hw.upload_filter()
    {
        filters.push(upload.to_owned());
    }
    push(args, [format!("-filter:{j}"), filters.join(",")]);
    push(args, [format!("-fps_mode:{j}"), "vfr".to_owned()]);

    let gop = v.fps().map_or(250, |fps| (fps * 5.0).round().clamp(12.0, 600.0) as u32);
    match &spec.encoder {
        Encoder::Hardware(hw) => {
            for (key, value) in hw.options(spec.ten_bit, spec.rate, gop) {
                push(args, [format!("-{key}:{j}"), value]);
            }
        }
        Encoder::Software(family) => software_args(args, j, *family, v, spec, metadata),
    }
    if family == Family::Hevc && muxer.is_iso() {
        push(args, [format!("-tag:{j}"), "hvc1".to_owned()]);
    }
}

fn software_args(
    args: &mut Vec<OsString>,
    j: usize,
    family: Family,
    v: &VideoProps,
    spec: &VideoSpec,
    metadata: MetadataMode,
) {
    let threads = spec.threads.max(1);
    match family {
        Family::Hevc => {
            push(args, [format!("-c:{j}"), "libx265".to_owned()]);
            push(args, [format!("-preset:{j}"), if spec.thorough { "slow" } else { "medium" }.to_owned()]);
            let mut params = vec!["log-level=error".to_owned(), format!("pools={threads}")];
            if metadata == MetadataMode::Strip {
                params.push("info=0".to_owned());
            }
            if v.color.is_pq() {
                if let Some(m) = v.mastering {
                    params.push(format!(
                        "master-display=G({},{})B({},{})R({},{})WP({},{})L({},{})",
                        chroma_units(m.green.0),
                        chroma_units(m.green.1),
                        chroma_units(m.blue.0),
                        chroma_units(m.blue.1),
                        chroma_units(m.red.0),
                        chroma_units(m.red.1),
                        chroma_units(m.white.0),
                        chroma_units(m.white.1),
                        (m.max_luminance * 10_000.0).round() as u64,
                        (m.min_luminance * 10_000.0).round() as u64,
                    ));
                }
                if let Some((cll, fall)) = v.light {
                    params.push(format!("max-cll={cll},{fall}"));
                }
                if spec.ten_bit {
                    params.push("hdr10-opt=1".to_owned());
                }
            }
            if spec.pass == Some(Pass::First) {
                params.push("slow-firstpass=0".to_owned());
            }
            rate_args(args, j, spec.rate, |crf| crf.to_string());
            if let Some(pass) = spec.pass {
                push(args, [format!("-pass:{j}"), pass_number(pass).to_owned()]);
                args.push(format!("-x265-stats:{j}").into());
                args.push(spec.stats_file(j).into_os_string());
            }
            push(args, [format!("-x265-params:{j}"), params.join(":")]);
        }
        Family::Av1 => {
            push(args, [format!("-c:{j}"), "libsvtav1".to_owned()]);
            push(args, [format!("-preset:{j}"), if spec.thorough { "6" } else { "8" }.to_owned()]);
            rate_args(args, j, spec.rate, |crf| av1_crf(crf).to_string());
            let (w, h) = frame_size(v, spec.resize, spec.scale);
            let level = svt_parallelism(threads, u64::from(w) * u64::from(h));
            push(args, [format!("-svtav1-params:{j}"), format!("lp={level}")]);
        }
        Family::H264 => {
            push(args, [format!("-c:{j}"), "libx264".to_owned()]);
            push(args, [format!("-preset:{j}"), if spec.thorough { "slow" } else { "medium" }.to_owned()]);
            push(args, [format!("-threads:{j}"), threads.to_string()]);
            rate_args(args, j, spec.rate, |crf| x264_crf(crf).to_string());
            if let Some(pass) = spec.pass {
                push(args, [format!("-pass:{j}"), pass_number(pass).to_owned()]);
                args.push(format!("-passlogfile:{j}").into());
                args.push(spec.stats.clone().into_os_string());
            }
        }
    }
}

/// Software encoders reach a size with an unconstrained average (two-pass for x265/x264): a
/// file target needs no peak limit, and SVT-AV1 rejects one outside capped CRF.
fn rate_args(args: &mut Vec<OsString>, j: usize, rate: Rate, crf: impl Fn(u8) -> String) {
    match rate {
        Rate::Quality(q) => push(args, [format!("-crf:{j}"), crf(q)]),
        Rate::Bitrate { average, .. } => push(args, [format!("-b:{j}"), average.to_string()]),
    }
}

/// SVT-AV1's `lp` is a 0-6 parallelism level rather than a thread count; pick the level whose
/// thread use best matches the slot's share of the cores. Every level also keeps more frames in
/// flight: at 4K, level 5 peaks near 10 GB against 5.7 GB at level 3 for 10% less time, so large
/// frames get a lower ceiling.
pub(crate) fn svt_parallelism(threads: usize, pixels: u64) -> u8 {
    let by_threads = match threads {
        0..=1 => 1,
        2..=3 => 2,
        4..=7 => 3,
        8..=11 => 4,
        12..=23 => 5,
        _ => 6,
    };
    let by_frame = match pixels {
        0..=2_500_000 => 6,
        2_500_001..=4_200_000 => 4,
        4_200_001..=9_500_000 => 3,
        _ => 2,
    };
    by_threads.min(by_frame)
}

/// Memory ceiling for one ffmpeg run, so a legitimate encode always fits and a decoder fed
/// hostile data is still stopped. Peak use measured with ffmpeg 8.1 decoding HEVC on 15
/// threads: x265 slow 1.4 GB at 1080p and 4.4 GB at 4K, x264 slow 1.7 GB at 1080p, NVENC 1.5 /
/// 4.8 GB, SVT-AV1 preset 6 about 460 (level 1) to 1250 (level 5) bytes per pixel.
pub(crate) fn memory_limit(spec: Option<&VideoSpec>, width: u32, height: u32) -> u64 {
    let pixels = u64::from(width) * u64::from(height);
    let per_pixel: u64 = match spec.map(|s| (&s.encoder, s)) {
        None => return (2 * GIB + 256 * pixels).clamp(4 * GIB, 16 * GIB),
        Some((Encoder::Hardware(_), _)) => 560,
        Some((Encoder::Software(Family::Av1), s)) => match svt_parallelism(s.threads, pixels) {
            1 => 460,
            2 => 600,
            3 => 720,
            4 => 990,
            5 => 1250,
            _ => 1550,
        },
        Some((Encoder::Software(_), _)) => 520,
    };
    let estimate = GIB / 2 + per_pixel * pixels;
    // Linux caps address space rather than commit: thread stacks and malloc arenas need room.
    (estimate / 2 * 3 + 2 * GIB).clamp(4 * GIB, 64 * GIB)
}

/// Encoding preserves the display matrix. Translate the requested display size back to
/// storage axes and use square pixels for an explicit resize.
fn frame_plan(v: &VideoProps, resize: Request) -> Option<Plan> {
    let mut plan = resize.video_plan(v.display_size())?;
    if v.transform.is_some_and(|t| t.is_quarter_turn()) {
        plan.size = (plan.size.1, plan.size.0);
    }
    Some(plan)
}

pub(crate) fn frame_size(v: &VideoProps, resize: Request, scale: Option<f64>) -> (u32, u32) {
    frame_plan(v, resize).map_or_else(|| encoded_dimensions(v, scale), |plan| plan.size)
}

/// Center-crop before scaling to avoid a large intermediate frame. GIF decodes with
/// auto-rotation, while video keeps the original axes until the finishing pass.
pub(crate) fn crop_filter(v: &VideoProps, (w, h): (u32, u32), autorotate: bool) -> String {
    let (mut sw, mut sh) = v.display_size();
    let (mut iw, mut ih) = (v.width, v.height);
    if v.transform.is_some_and(|t| t.is_quarter_turn()) {
        if autorotate {
            (iw, ih) = (ih, iw);
        } else {
            (sw, sh) = (sh, sw);
        }
    }
    let ratio = (f64::from(w) / f64::from(h)) / (f64::from(sw) / f64::from(sh));
    let cw = ((f64::from(iw) * ratio.min(1.)).round() as u32).max(1);
    let ch = ((f64::from(ih) / ratio.max(1.)).round() as u32).max(1);
    format!("crop={cw}:{ch}:exact=1")
}

/// Size of the encoded frames: 4:2:0 needs even dimensions, so ffmpeg drops an odd last row or
/// column; a target-size downscale is already even.
pub(crate) fn encoded_dimensions(v: &VideoProps, scale: Option<f64>) -> (u32, u32) {
    match scale {
        Some(f) => scaled(v.width, v.height, f),
        None => ((v.width & !1).max(2), (v.height & !1).max(2)),
    }
}

/// Display size once encoded: [`encoded_dimensions`] with the display aspect and a quarter-turn
/// rotation applied, as players show it.
pub(crate) fn encoded_display(v: &VideoProps, scale: Option<f64>) -> (u32, u32) {
    let (w, h) = encoded_dimensions(v, scale);
    let width = match v.sar {
        // The scaler keeps the display aspect, so the display width follows the height.
        Some((n, d)) if n > 0 && d > 0 && n != d => {
            let aspect = f64::from(v.width) * f64::from(n) / f64::from(d) / f64::from(v.height.max(1));
            ((f64::from(h) * aspect).round() as u32).max(1)
        }
        _ => w,
    };
    if v.transform.is_some_and(|t| t.is_quarter_turn()) { (h, width) } else { (width, h) }
}

/// ISO 639 / BCP 47 tags only; anything else in a hostile file is not worth carrying.
fn is_language_tag(tag: &str) -> bool {
    (2..=16).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn clean_title(title: &str) -> String {
    title.chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect::<String>().trim().to_owned()
}

fn pass_number(pass: Pass) -> &'static str {
    match pass {
        Pass::First => "1",
        Pass::Second => "2",
    }
}

/// x265 `master-display` units: chromaticity in 0.00002 steps.
fn chroma_units(v: f64) -> u64 {
    (v * 50_000.0).round().max(0.0) as u64
}

/// Even dimensions after scaling by `f`, at least 2×2.
pub(crate) fn scaled(width: u32, height: u32, f: f64) -> (u32, u32) {
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    (even(f64::from(width) * f), even(f64::from(height) * f))
}

/// Restores rotation as display metadata (stream copy keeps it, encoding cannot) and moves the
/// index to the front.
pub(crate) fn finishing(
    stage: &Path,
    output: &Path,
    muxer: Muxer,
    transforms: &[(usize, Transform)],
    hevc_streams: &[usize],
    info: &MediaInfo,
    metadata: MetadataMode,
) -> Vec<OsString> {
    let mut args = base_args();
    for (j, t) in transforms {
        push(&mut args, [format!("-display_rotation:{j}"), format!("{}", t.rotation)]);
        if t.hflip {
            args.push(format!("-display_hflip:{j}").into());
        }
    }
    push(&mut args, ["-f", muxer.demuxer(), "-i"]);
    args.push(ffmpeg::input_arg(stage));
    // The stage file's own chapter text track is a data stream the muxer rebuilds.
    push(&mut args, ["-map", "0", "-map", "-0:d?", "-c", "copy"]);
    for j in hevc_streams {
        push(&mut args, [format!("-tag:{j}"), "hvc1".to_owned()]);
    }
    if metadata == MetadataMode::Strip {
        push(&mut args, ["-fflags", "+bitexact"]);
    }
    container_flags(&mut args, muxer, true, wants_metadata_tags(info, muxer, metadata));
    push(&mut args, ["-progress", "pipe:1", "-stats_period", "0.5"]);
    args.push(ffmpeg::input_arg(output));
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::Vendor;
    use crate::probe::{AudioProps, Color};

    fn video(index: u32, codec: &str) -> Stream {
        Stream {
            index,
            kind: StreamKind::Video,
            codec: codec.into(),
            codec_tag: String::new(),
            profile: String::new(),
            attached_pic: false,
            language: None,
            title: None,
            bit_rate: None,
            extradata_size: None,
            video: Some(VideoProps {
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p".into(),
                bit_depth: 8,
                chroma: Chroma::Yuv420,
                alpha: false,
                sar: None,
                frame_rate: Some((30, 1)),
                interlaced: false,
                color: Color {
                    primaries: Some("bt709".into()),
                    transfer: Some("bt709".into()),
                    matrix: Some("bt709".into()),
                    range: Some("tv".into()),
                    chroma_location: Some("left".into()),
                },
                transform: None,
                mastering: None,
                light: None,
                dovi_profile: None,
            }),
            audio: None,
        }
    }

    fn audio(index: u32, codec: &str, bit_rate: Option<u64>, channels: u32) -> Stream {
        Stream {
            index,
            kind: StreamKind::Audio,
            codec: codec.into(),
            codec_tag: String::new(),
            profile: String::new(),
            attached_pic: false,
            language: Some("eng".into()),
            title: None,
            bit_rate,
            extradata_size: None,
            video: None,
            audio: Some(AudioProps { channels, layout: None, sample_rate: Some(48_000) }),
        }
    }

    fn sub(index: u32, codec: &str) -> Stream {
        Stream { kind: StreamKind::Subtitle, video: None, ..audio(index, codec, None, 0) }
    }

    fn info(streams: Vec<Stream>) -> MediaInfo {
        MediaInfo {
            format_name: "mov,mp4".into(),
            duration_us: Some(10_000_000),
            bit_rate: None,
            streams,
            chapters: 0,
            tag_keys: vec![],
        }
    }

    const AUTO: AudioPolicy = AudioPolicy::Choice { choice: AudioChoice::Auto, budget: None, trim: false };

    fn action(d: &Decisions, input: u32) -> Option<&Action> {
        d.streams.iter().find(|x| x.input == input).map(|x| &x.action)
    }

    #[test]
    fn auto_audio_copies_efficient_and_encodes_the_rest() {
        let i = info(vec![
            video(0, "h264"),
            audio(1, "aac", Some(128_000), 2),
            audio(2, "aac", Some(320_000), 2),
            audio(3, "pcm_s16le", Some(1_536_000), 2),
            audio(4, "ac3", Some(448_000), 6),
            audio(5, "ac3", Some(640_000), 6),
            audio(6, "mp3", None, 2),
        ]);
        let d = decide(&i, Muxer::Mp4, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&d, 0), Some(&Action::EncodeVideo));
        assert_eq!(action(&d, 1), Some(&Action::Copy));
        assert_eq!(
            action(&d, 2),
            Some(&Action::EncodeAudio { codec: AudioCodec::Aac, bitrate: 128_000, channels: 2, capped: false })
        );
        assert_eq!(
            action(&d, 3),
            Some(&Action::EncodeAudio { codec: AudioCodec::Aac, bitrate: 128_000, channels: 2, capped: false })
        );
        assert_eq!(action(&d, 4), Some(&Action::Copy));
        assert_eq!(
            action(&d, 5),
            Some(&Action::EncodeAudio { codec: AudioCodec::Aac, bitrate: 384_000, channels: 6, capped: false })
        );
        assert_eq!(action(&d, 6), Some(&Action::Copy));
        let mkv = decide(&i, Muxer::Matroska, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(
            action(&mkv, 3),
            Some(&Action::EncodeAudio { codec: AudioCodec::Opus, bitrate: 128_000, channels: 2, capped: false })
        );
    }

    #[test]
    fn explicit_audio_wins_unless_the_container_cannot_hold_it() {
        let i = info(vec![video(0, "h264"), audio(1, "aac", Some(128_000), 2), audio(2, "opus", Some(96_000), 2)]);
        let opus = AudioPolicy::Choice { choice: AudioChoice::Opus, budget: None, trim: false };
        let d = decide(&i, Muxer::Mp4, VideoMode::Encode, opus).unwrap();
        assert_eq!(
            action(&d, 1),
            Some(&Action::EncodeAudio { codec: AudioCodec::Opus, bitrate: 128_000, channels: 2, capped: false })
        );
        // Already Opus below the requested rate: kept as is.
        assert_eq!(action(&d, 2), Some(&Action::Copy));
        let d = decide(&i, Muxer::Mov, VideoMode::Encode, opus).unwrap();
        assert_eq!(action(&d, 1), Some(&Action::Copy), "AAC 128k already matches the AAC fallback");
        assert!(d.notes.iter().any(|n| n.contains("MOV cannot hold Opus")));
        let aac = AudioPolicy::Choice { choice: AudioChoice::Aac, budget: None, trim: false };
        let d = decide(&i, Muxer::WebM, VideoMode::Encode, aac).unwrap();
        assert_eq!(
            action(&d, 1),
            Some(&Action::EncodeAudio { codec: AudioCodec::Opus, bitrate: 128_000, channels: 2, capped: false })
        );
        let copy = AudioPolicy::Choice { choice: AudioChoice::Copy, budget: None, trim: false };
        let d = decide(&i, Muxer::WebM, VideoMode::Encode, copy).unwrap();
        assert!(matches!(action(&d, 1), Some(Action::EncodeAudio { codec: AudioCodec::Opus, .. })));
        assert_eq!(action(&d, 2), Some(&Action::Copy));
    }

    #[test]
    fn target_budget_reencodes_unknown_or_expensive_audio() {
        let i = info(vec![video(0, "h264"), audio(1, "aac", Some(256_000), 2), audio(2, "aac", None, 2)]);
        let policy = AudioPolicy::Choice { choice: AudioChoice::Auto, budget: Some(120_000), trim: false };
        let d = decide(&i, Muxer::Mp4, VideoMode::Encode, policy).unwrap();
        assert_eq!(
            action(&d, 1),
            Some(&Action::EncodeAudio { codec: AudioCodec::Aac, bitrate: 60_000, channels: 2, capped: true })
        );
        assert_eq!(
            action(&d, 2),
            Some(&Action::EncodeAudio { codec: AudioCodec::Aac, bitrate: 60_000, channels: 2, capped: true })
        );
        assert_eq!(d.audio_bps(&i), 120_000);

        let opus = |budget| {
            let policy = AudioPolicy::Choice { choice: AudioChoice::Opus, budget, trim: false };
            let d = decide(&i, Muxer::Matroska, VideoMode::Copy, policy).unwrap();
            let cmd = Command {
                input: Path::new("a.mkv"),
                kind: SourceKind::Matroska,
                info: &i,
                decisions: &d,
                muxer: Muxer::Matroska,
                video: None,
                metadata: MetadataMode::Keep,
                trim: None,
                sink: Sink::File { path: PathBuf::from("o.mkv"), finish: true },
                decoder_threads: 2,
                feed: None,
                stream_titles: true,
            };
            text(&build(&cmd))
        };
        assert!(opus(Some(120_000)).contains("-c:1 libopus -b:1 60000 -vbr:1 constrained"), "{}", opus(Some(120_000)));
        assert!(!opus(None).contains("-vbr"));
    }

    #[test]
    fn subtitles_follow_the_container() {
        let i = info(vec![
            video(0, "h264"),
            sub(1, "subrip"),
            sub(2, "ass"),
            sub(3, "hdmv_pgs_subtitle"),
            sub(4, "mov_text"),
            sub(5, "webvtt"),
        ]);
        let mp4 = decide(&i, Muxer::Mp4, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&mp4, 1), Some(&Action::ConvertSubtitle("mov_text")));
        assert_eq!(action(&mp4, 2), Some(&Action::ConvertSubtitle("mov_text")));
        assert_eq!(action(&mp4, 3), None);
        assert_eq!(action(&mp4, 4), Some(&Action::Copy));
        assert!(mp4.notes.iter().any(|n| n.contains("PGS")), "{:?}", mp4.notes);
        assert!(mp4.notes.iter().any(|n| n.contains("styled ASS")));
        let mkv = decide(&i, Muxer::Matroska, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&mkv, 1), Some(&Action::Copy));
        assert_eq!(action(&mkv, 3), Some(&Action::Copy));
        assert_eq!(action(&mkv, 4), Some(&Action::ConvertSubtitle("srt")));
        let webm = decide(&i, Muxer::WebM, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&webm, 1), Some(&Action::ConvertSubtitle("webvtt")));
        assert_eq!(action(&webm, 5), Some(&Action::Copy));
        assert_eq!(action(&webm, 3), None);
    }

    #[test]
    fn data_covers_and_attachments() {
        let mut cover = video(3, "mjpeg");
        cover.attached_pic = true;
        let data = |index, tag: &str| Stream {
            kind: StreamKind::Data,
            codec: "bin_data".into(),
            codec_tag: tag.into(),
            video: None,
            ..audio(index, "", None, 0)
        };
        let attachment = Stream { kind: StreamKind::Attachment, video: None, ..audio(4, "ttf", None, 0) };
        let i = info(vec![video(0, "h264"), data(1, "text"), data(2, "gpmd"), cover, attachment]);
        let mp4 = decide(&i, Muxer::Mp4, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&mp4, 1), None);
        assert_eq!(action(&mp4, 2), None);
        assert_eq!(action(&mp4, 3), Some(&Action::Copy));
        assert_eq!(action(&mp4, 4), None);
        assert!(mp4.notes.iter().any(|n| n.contains("1 data track")));
        let mkv = decide(&i, Muxer::Matroska, VideoMode::Encode, AUTO).unwrap();
        assert_eq!(action(&mkv, 4), Some(&Action::Copy));
    }

    #[test]
    fn remux_refuses_incompatible_video() {
        let i = info(vec![video(0, "huffyuv")]);
        assert!(decide(&i, Muxer::Mp4, VideoMode::Copy, AUTO).is_err());
        assert!(decide(&i, Muxer::Matroska, VideoMode::Copy, AUTO).is_ok());
        let lossless = decide(
            &info(vec![video(0, "h264"), audio(1, "pcm_s24le", None, 2)]),
            Muxer::Mov,
            VideoMode::Copy,
            AudioPolicy::CopyAll,
        )
        .unwrap();
        assert!(lossless.streams.iter().all(|d| d.action == Action::Copy));
    }

    #[test]
    fn containers() {
        let c = container(SourceKind::Mp4, "MP4", Family::Hevc, false);
        assert_eq!((c.muxer, c.extension.as_str(), c.family), (Muxer::Mp4, "mp4", Family::Hevc));
        let c = container(SourceKind::Mp4, "m4v", Family::Hevc, false);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Mp4, "m4v"));
        let c = container(SourceKind::Mov, "mov", Family::Av1, false);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Mp4, "mp4"));
        let c = container(SourceKind::Mov, "mp4", Family::Hevc, false);
        assert_eq!(c.muxer, Muxer::Mp4);
        let c = container(SourceKind::WebM, "webm", Family::Hevc, false);
        assert_eq!((c.muxer, c.family), (Muxer::WebM, Family::Av1));
        let c = container(SourceKind::Avi, "avi", Family::Hevc, false);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Mp4, "mp4"));
        let c = container(SourceKind::Avi, "avi", Family::Hevc, true);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Avi, "avi"));
        let c = container(SourceKind::Matroska, "webm", Family::Hevc, true);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Matroska, "webm"));
        let c = container(SourceKind::Mp4, "3gp", Family::H264, false);
        assert_eq!((c.muxer, c.extension.as_str()), (Muxer::Mp4, "mp4"));
    }

    fn text(args: &[OsString]) -> String {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn encode_command() {
        let mut i = info(vec![video(0, "h264"), audio(1, "pcm_s16le", Some(1_536_000), 2), sub(2, "subrip")]);
        i.chapters = 2;
        let d = decide(&i, Muxer::Mp4, VideoMode::Encode, AUTO).unwrap();
        let spec = VideoSpec {
            encoder: Encoder::Software(Family::Hevc),
            rate: Rate::Quality(24),
            pass: None,
            stats: PathBuf::from("/scratch/2pass"),
            ten_bit: false,
            resize: Request::Off,
            scale: None,
            threads: 15,
            thorough: false,
        };
        let cmd = Command {
            input: Path::new("/in/a.mp4"),
            kind: SourceKind::Mp4,
            info: &i,
            decisions: &d,
            muxer: Muxer::Mp4,
            video: Some(&spec),
            metadata: MetadataMode::Strip,
            trim: None,
            sink: Sink::File { path: PathBuf::from("/scratch/out.mp4"), finish: true },
            decoder_threads: 15,
            feed: Some(Path::new("/scratch/feed.txt")),
            stream_titles: true,
        };
        let t = text(&build(&cmd));
        for needle in [
            "-noautorotate",
            "-f mov -i file:",
            "-map 0:0 -map 0:1 -map 0:2",
            "-c:0 libx265",
            "-preset:0 medium",
            "-crf:0 24",
            "-x265-params:0 log-level=error:pools=15:info=0",
            "-tag:0 hvc1",
            "-filter:0 setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv:chroma_location=left,format=yuv420p",
            "-c:1 aac -b:1 128000",
            "-c:2 mov_text",
            "-metadata:s:1 language=eng",
            "-map_metadata:g -1 -map_metadata:s -1 -fflags +bitexact",
            "-map_chapters 0",
            "-f mp4 -movflags +faststart",
            "-progress pipe:1",
            "-stats_enc_pre:0 file:",
            "-stats_enc_pre_fmt:0 .",
        ] {
            assert!(t.contains(needle), "missing {needle:?} in {t}");
        }
        assert!(t.ends_with("out.mp4"));
        assert_eq!(t.matches("-stats_enc_pre:").count(), 1, "one feed file for the first encoded stream");

        let first = VideoSpec {
            pass: Some(Pass::First),
            rate: Rate::Bitrate { average: 1_000_000, max: 1_500_000, buffer: 2_000_000 },
            ..spec.clone()
        };
        let cmd = Command { video: Some(&first), sink: Sink::Null, ..cmd };
        let t = text(&build(&cmd));
        assert!(t.contains("-map 0:0 -filter:0 setparams="), "{t}");
        assert!(!t.contains("-map 0:1"));
        assert!(t.contains("-pass:0 1 -x265-stats:0 "));
        assert!(t.contains("slow-firstpass=0"));
        assert!(t.contains("-b:0 1000000 -pass:0 1"), "{t}");
        assert!(!t.contains("-maxrate"));
        assert!(t.contains("-f null"));
        assert!(!t.contains("-map_metadata"));
    }

    #[test]
    fn hardware_and_hdr_command() {
        let mut v = video(0, "hevc");
        if let Some(p) = v.video.as_mut() {
            p.bit_depth = 10;
            p.interlaced = true;
            p.color.transfer = Some("smpte2084".into());
            p.mastering = Some(crate::probe::Mastering {
                red: (0.68, 0.32),
                green: (0.265, 0.69),
                blue: (0.15, 0.06),
                white: (0.3127, 0.329),
                max_luminance: 1000.0,
                min_luminance: 0.0001,
            });
            p.light = Some((1000, 400));
        }
        let i = info(vec![v]);
        let d = decide(&i, Muxer::Matroska, VideoMode::Encode, AUTO).unwrap();
        let sw = VideoSpec {
            encoder: Encoder::Software(Family::Hevc),
            rate: Rate::Quality(24),
            pass: None,
            stats: PathBuf::from("s"),
            ten_bit: true,
            resize: Request::Off,
            scale: Some(0.5),
            threads: 4,
            thorough: true,
        };
        let cmd = Command {
            input: Path::new("a.mkv"),
            kind: SourceKind::Matroska,
            info: &i,
            decisions: &d,
            muxer: Muxer::Matroska,
            video: Some(&sw),
            metadata: MetadataMode::Keep,
            trim: None,
            sink: Sink::File { path: PathBuf::from("o.mkv"), finish: true },
            decoder_threads: 4,
            feed: None,
            stream_titles: true,
        };
        let t = text(&build(&cmd));
        assert!(
            t.contains("master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)"),
            "{t}"
        );
        assert!(t.contains("max-cll=1000,400"));
        assert!(t.contains(
            "bwdif=mode=send_frame:parity=auto:deint=interlaced,scale=960:540:flags=lanczos,format=yuv420p10le"
        ));
        assert!(t.contains("-preset:0 slow"));
        assert!(t.contains("-cues_to_front 1"));
        assert!(!t.contains("-stats_enc_pre"));
        assert!(!t.contains("-tag:0 hvc1"));
        assert!(!t.contains("info=0"));
        assert!(!t.contains("-map_metadata"));

        let hw = VideoSpec {
            encoder: Encoder::Hardware(HwEncoder {
                vendor: Vendor::Nvenc,
                family: Family::Hevc,
                variant: 0,
                device: None,
            }),
            ..sw.clone()
        };
        let cmd = Command { video: Some(&hw), muxer: Muxer::Mp4, ..cmd };
        let t = text(&build(&cmd));
        assert!(t.contains("-c:0 hevc_nvenc"), "{t}");
        assert!(t.contains("format=p010le"));
        assert!(t.contains("-profile:0 main10"));
        assert!(t.contains("-g:0 150"));
        assert!(t.contains("-tag:0 hvc1"));
    }

    #[test]
    fn finishing_restores_rotation() {
        let i = info(vec![video(0, "hevc")]);
        let args = finishing(
            Path::new("stage.mp4"),
            Path::new("out.mp4"),
            Muxer::Mp4,
            &[(0, Transform { rotation: -90.0, hflip: true })],
            &[0],
            &i,
            MetadataMode::Strip,
        );
        let t = text(&args);
        assert!(t.contains("-display_rotation:0 -90 -display_hflip:0 -f mov -i file:"), "{t}");
        assert!(t.contains("-map 0 -map -0:d? -c copy -tag:0 hvc1 -fflags +bitexact -f mp4 -movflags +faststart"));
    }

    #[test]
    fn channel_layouts() {
        let mut s = audio(1, "dts", None, 6);
        assert_eq!(channel_filter(6, &s).as_deref(), Some("channelmap=channel_layout=5.1"));
        if let Some(a) = s.audio.as_mut() {
            a.layout = Some("5.1".into());
        }
        assert_eq!(channel_filter(6, &s), None);
        assert_eq!(channel_filter(2, &s), None);
        let wide = audio(1, "pcm_s24le", None, 12);
        assert_eq!(channel_filter(8, &wide).as_deref(), Some("aformat=channel_layouts=7.1"));
        assert_eq!(scaled(1920, 1080, 0.5), (960, 540));
        assert_eq!(scaled(3, 3, 0.1), (2, 2));
    }

    #[test]
    fn hostile_stream_tags_are_cleaned() {
        let mut a = audio(1, "aac", Some(128_000), 2);
        a.language = Some("en\" -y".into());
        a.title = Some(format!("{}\nX", "t".repeat(500)));
        let i = info(vec![video(0, "h264"), a]);
        let d = decide(&i, Muxer::Mp4, VideoMode::Copy, AUTO).unwrap();
        let cmd = Command {
            input: Path::new("a.mp4"),
            kind: SourceKind::Mp4,
            info: &i,
            decisions: &d,
            muxer: Muxer::Mp4,
            video: None,
            metadata: MetadataMode::Strip,
            trim: None,
            sink: Sink::File { path: PathBuf::from("o.mp4"), finish: true },
            decoder_threads: 2,
            feed: None,
            stream_titles: true,
        };
        let tagged = |args: Vec<OsString>, key: &str| -> Vec<String> {
            args.iter().map(|a| a.to_string_lossy().into_owned()).filter(|a| a.starts_with(key)).collect()
        };
        assert_eq!(tagged(build(&cmd), "title="), vec![format!("title={}", "t".repeat(MAX_TITLE_CHARS))]);
        assert!(tagged(build(&cmd), "language=").is_empty());
        assert!(tagged(build(&Command { stream_titles: false, ..cmd }), "title=").is_empty());
        assert!(is_language_tag("eng") && is_language_tag("pt-BR") && !is_language_tag("x"));
    }

    #[test]
    fn svt_parallelism_follows_threads_and_frame_size() {
        assert_eq!(svt_parallelism(1, 640 * 360), 1);
        assert_eq!(svt_parallelism(15, 1920 * 1080), 5);
        assert_eq!(svt_parallelism(40, 1280 * 720), 6);
        assert_eq!(svt_parallelism(15, 3840 * 2160), 3);
        assert_eq!(svt_parallelism(15, 2560 * 1440), 4);
        assert_eq!(svt_parallelism(31, 7680 * 4320), 2);
    }

    #[test]
    fn memory_limits_cover_measured_peaks() {
        // Peak commit measured with ffmpeg 8.1 on Windows, 15 threads, decoding 10-bit HEVC.
        let spec = |encoder: Encoder| VideoSpec {
            encoder,
            rate: Rate::Quality(24),
            pass: None,
            stats: PathBuf::new(),
            ten_bit: true,
            resize: Request::Off,
            scale: None,
            threads: 15,
            thorough: true,
        };
        let nvenc = HwEncoder { vendor: Vendor::Nvenc, family: Family::Hevc, variant: 0, device: None };
        let measured = [
            (spec(Encoder::Software(Family::Hevc)), 3840, 2160, 4_470_000_000u64),
            (spec(Encoder::Software(Family::Hevc)), 1920, 1080, 1_400_000_000),
            (spec(Encoder::Software(Family::H264)), 1920, 1080, 1_720_000_000),
            (spec(Encoder::Hardware(nvenc.clone())), 3840, 2160, 4_890_000_000),
            (spec(Encoder::Software(Family::Av1)), 3840, 2160, 5_860_000_000),
            (spec(Encoder::Software(Family::Av1)), 1920, 1080, 3_040_000_000),
        ];
        for (spec, w, h, peak) in &measured {
            let limit = memory_limit(Some(spec), *w, *h);
            assert!(limit as f64 >= *peak as f64 * 1.4, "{:?} {w}×{h}: {limit} for a {peak} peak", spec.encoder);
        }
        assert!(memory_limit(None, 1920, 1080) >= 4 * GIB);
        assert_eq!(memory_limit(Some(&spec(Encoder::Software(Family::Hevc))), 16_384, 16_384), 64 * GIB);
    }

    #[test]
    fn encoded_frames_are_even() {
        let mut v = video(0, "h264").video.unwrap();
        (v.width, v.height) = (321, 241);
        assert_eq!(encoded_dimensions(&v, None), (320, 240));
        (v.width, v.height) = (1920, 1080);
        assert_eq!(encoded_dimensions(&v, None), (1920, 1080));
        assert_eq!(encoded_dimensions(&v, Some(0.5)), (960, 540));
        (v.width, v.height) = (1, 1);
        assert_eq!(encoded_dimensions(&v, None), (2, 2));

        (v.width, v.height) = (321, 241);
        assert_eq!(encoded_display(&v, None), (320, 240));
        // Anamorphic PAL widescreen.
        (v.width, v.height, v.sar) = (720, 576, Some((64, 45)));
        assert_eq!(encoded_display(&v, None), (1024, 576));
        assert_eq!(encoded_display(&v, Some(0.5)), (512, 288));
        v.transform = Some(Transform { rotation: 90.0, hflip: false });
        assert_eq!(encoded_display(&v, None), (576, 1024));
    }
}
