//! The Video group's parameters and how a resolved config turns into encode settings.

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::resize::{RESIZE, RESIZE_HEIGHT, RESIZE_PERCENT, RESIZE_WIDTH, Request, SMALLER_ONLY};
use lighter_plugin_sdk::trim::{TRIM_END, TRIM_START};
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue, ResolvedConfig};

use crate::SourceKind;

pub const VIDEO_FORMAT: ParamDef = ParamDef::new(
    "video_format",
    "FORMAT",
    ParamKind::Enum {
        options: &["Auto", "MP4", "MOV", "MKV", "WebM", "AVI", "MP3", "WAV", "FLAC", "GIF"],
        default_idx: 0,
    },
)
.with_help(
    "Auto keeps a compatible container. WebM uses AV1 and AVI uses H.264. MP3, WAV and FLAC save the first audio track. GIF loops without sound. Choose Beside for audio or GIF.",
);

pub const CODEC: ParamDef =
    ParamDef::new("codec", "CODEC", ParamKind::Enum { options: &["H.265", "AV1", "H.264"], default_idx: 0 }).with_help(
        "H.264 works on older devices. H.265 usually makes smaller files. AV1 takes longer and needs a compatible player. WebM uses AV1.",
    );

pub const CRF: ParamDef = ParamDef::new(
    "crf",
    "CRF",
    ParamKind::Number { min: 18.0, max: 40.0, step: 1.0, default: BALANCED_CRF as f64, unit: "" },
)
.with_help(
    "CRF controls video quality. Lower values keep more detail and usually make larger files. Balanced uses 24 and Aggressive uses 28 until you choose a value.",
);

pub const HARDWARE: ParamDef =
    ParamDef::new("hardware", "HARDWARE", ParamKind::Enum { options: &["Auto", "Off"], default_idx: 0 }).with_help(
        "Auto tries the graphics processor for faster encoding and falls back to the CPU. Off always uses the CPU, which can produce smaller files.",
    );

pub const AUDIO: ParamDef = ParamDef::new(
    "audio",
    "AUDIO",
    ParamKind::Enum { options: &["Auto", "Copy", "Opus 128k", "AAC 128k", "Mute"], default_idx: 0 },
)
.with_help(
    "Auto keeps efficient audio when possible. Copy preserves compatible audio. Mute removes all audio tracks from the video.",
);

/// The Video group's parameters in compartment order.
pub const VIDEO_PARAMS: &[ParamDef] = &[
    VIDEO_FORMAT,
    CODEC,
    CRF,
    HARDWARE,
    AUDIO,
    RESIZE,
    RESIZE_PERCENT,
    RESIZE_WIDTH,
    RESIZE_HEIGHT,
    SMALLER_ONLY,
    TRIM_START.with_help("Start in seconds. Zero starts at the beginning. Trimming re-encodes video and audio and omits subtitles."),
    TRIM_END.with_help("End in seconds from the beginning. Zero keeps the rest. Trimming re-encodes video and audio and omits subtitles."),
];

const BALANCED_CRF: u8 = 24;
const AGGRESSIVE_CRF: u8 = 28;

/// Video codec family requested or used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Family {
    Hevc,
    Av1,
    H264,
}

impl Family {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Family::Hevc => "H.265",
            Family::Av1 => "AV1",
            Family::H264 => "H.264",
        }
    }

    /// ffprobe codec name of the family.
    pub(crate) fn codec_name(self) -> &'static str {
        match self {
            Family::Hevc => "hevc",
            Family::Av1 => "av1",
            Family::H264 => "h264",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioChoice {
    Auto,
    Copy,
    Opus,
    Aac,
    Mute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extraction {
    Mp3,
    Wav,
    Flac,
}

impl Extraction {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Auto,
    Video(SourceKind),
    Audio(Extraction),
    Gif,
}

/// Everything the encoder needs from the cascade.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settings {
    pub intensity: Intensity,
    pub format: Output,
    pub resize: Request,
    pub family: Family,
    /// Quality on the H.265 CRF scale.
    pub crf: u8,
    pub hardware: bool,
    pub audio: AudioChoice,
    pub metadata: MetadataMode,
    pub target_bytes: Option<u64>,
    /// `__threads`: CPU threads this job may use (decoder, filters and software encoder).
    pub threads: usize,
    /// `__preview_px`: the preview's long edge, `None` when nobody looks (no preview decode).
    pub preview_edge: Option<u32>,
}

impl Settings {
    pub(crate) fn resolve(config: &ResolvedConfig) -> Self {
        let intensity = config.intensity();
        let format = match config.enum_index(&VIDEO_FORMAT) {
            1 => Output::Video(SourceKind::Mp4),
            2 => Output::Video(SourceKind::Mov),
            3 => Output::Video(SourceKind::Matroska),
            4 => Output::Video(SourceKind::WebM),
            5 => Output::Video(SourceKind::Avi),
            6 => Output::Audio(Extraction::Mp3),
            7 => Output::Audio(Extraction::Wav),
            8 => Output::Audio(Extraction::Flac),
            9 => Output::Gif,
            _ => Output::Auto,
        };
        let family = match config.enum_index(&CODEC) {
            1 => Family::Av1,
            2 => Family::H264,
            _ => Family::Hevc,
        };
        let preset_crf = if intensity == Intensity::Aggressive { AGGRESSIVE_CRF } else { BALANCED_CRF };
        // CRF follows INTENSITY until some settings tier sets it, even to its default of 24; the
        // cascade's declared default alone does not count.
        let explicit_crf = config.get(CRF.key).filter(|_| config.is_explicit(CRF.key));
        let crf = match explicit_crf.and_then(|v| CRF.validate(v).ok()) {
            Some(ParamValue::Number(n)) => n.round() as u8,
            _ => preset_crf,
        };
        let audio = match config.enum_index(&AUDIO) {
            1 => AudioChoice::Copy,
            2 => AudioChoice::Opus,
            3 => AudioChoice::Aac,
            4 => AudioChoice::Mute,
            _ => AudioChoice::Auto,
        };
        Settings {
            intensity,
            format,
            resize: Request::read(config),
            family,
            crf,
            hardware: config.enum_index(&HARDWARE) == 0,
            audio,
            metadata: config.metadata(),
            target_bytes: config.target_bytes().or_else(|| config.max_size()),
            threads: config.thread_budget(),
            preview_edge: config.preview_long_edge(),
        }
    }

    pub(crate) fn lossless(&self) -> bool {
        self.intensity == Intensity::Lossless
    }

    /// Software presets: slower search buys a few percent when the user asked for small files.
    pub(crate) fn thorough(&self) -> bool {
        self.intensity == Intensity::Aggressive
    }
}

/// AV1 CRF (SVT-AV1 0-63 scale) that matches an H.265 CRF in perceived quality.
pub(crate) fn av1_crf(hevc_crf: u8) -> u8 {
    ((f64::from(hevc_crf) * 1.3).round() as u8).clamp(1, 63)
}

/// x264 CRF that matches an H.265 CRF in perceived quality.
pub(crate) fn x264_crf(hevc_crf: u8) -> u8 {
    hevc_crf.saturating_sub(4).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::common::reserved;

    #[test]
    fn crf_follows_intensity_until_set() {
        let balanced = Settings::resolve(&ResolvedConfig::new());
        assert_eq!(balanced.crf, 24);
        assert_eq!(balanced.family, Family::Hevc);
        assert!(balanced.hardware);
        assert_eq!(balanced.audio, AudioChoice::Auto);
        assert_eq!(balanced.metadata, MetadataMode::Strip);

        let aggressive = ResolvedConfig::new().with("intensity", ParamValue::Enum(2));
        assert_eq!(Settings::resolve(&aggressive).crf, 28);
        // A cascade that fills in the declared default still follows intensity.
        let mut filled = aggressive.clone();
        filled.set_default("crf", ParamValue::Number(24.0));
        assert_eq!(Settings::resolve(&filled).crf, 28);
        let mut filled_other = aggressive.clone();
        filled_other.set_default("crf", ParamValue::Number(31.0));
        assert_eq!(Settings::resolve(&filled_other).crf, 28, "only a chosen value counts");
        // A user who picks 24 under Aggressive gets 24, not the preset's 28.
        let chosen_default = aggressive.clone().with("crf", ParamValue::Number(24.0));
        assert_eq!(Settings::resolve(&chosen_default).crf, 24);
        let explicit = aggressive.with("crf", ParamValue::Number(31.4));
        assert_eq!(Settings::resolve(&explicit).crf, 31);
        // Through the worker protocol's encoding, which carries the declared-default mark.
        let mut wire = ResolvedConfig::new().with("intensity", ParamValue::Enum(2));
        wire.set_default("crf", ParamValue::Number(24.0));
        assert_eq!(Settings::resolve(&ResolvedConfig::decode(&wire.encode()).unwrap()).crf, 28);
        let clamped = ResolvedConfig::new().with("crf", ParamValue::Number(99.0));
        assert_eq!(Settings::resolve(&clamped).crf, 40);
    }

    #[test]
    fn enums_and_target() {
        let cfg = ResolvedConfig::new()
            .with("codec", ParamValue::Enum(1))
            .with("hardware", ParamValue::Enum(1))
            .with("audio", ParamValue::Enum(3))
            .with("metadata", ParamValue::Enum(1))
            .with("intensity", ParamValue::Enum(0))
            .with(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(5_000_000)));
        let s = Settings::resolve(&cfg);
        assert_eq!(s.family, Family::Av1);
        assert!(!s.hardware);
        assert_eq!(s.audio, AudioChoice::Aac);
        assert_eq!(s.metadata, MetadataMode::Keep);
        assert!(s.lossless());
        assert_eq!(s.target_bytes, Some(5_000_000));
        let by_max_size = ResolvedConfig::new().with("max_size", ParamValue::ByteSize(Some(7)));
        assert_eq!(Settings::resolve(&by_max_size).target_bytes, Some(7));
        assert_eq!((s.threads, s.preview_edge), (1, None), "one thread and no preview unless asked");
        let budget = ResolvedConfig::new()
            .with(reserved::THREADS, ParamValue::Number(6.0))
            .with(reserved::PREVIEW_PX, ParamValue::Number(512.0));
        let s = Settings::resolve(&budget);
        assert_eq!((s.threads, s.preview_edge), (6, Some(512)));
    }

    #[test]
    fn equivalent_quality_scales() {
        assert_eq!(av1_crf(24), 31);
        assert_eq!(av1_crf(28), 36);
        assert_eq!(av1_crf(40), 52);
        assert_eq!(x264_crf(24), 20);
        assert_eq!(x264_crf(18), 14);
    }

    #[test]
    fn params_parse_from_cli_spellings() {
        assert_eq!(VIDEO_FORMAT.parse("webm").unwrap(), ParamValue::Enum(4));
        assert_eq!(VIDEO_FORMAT.parse("avi").unwrap(), ParamValue::Enum(5));
        assert_eq!(VIDEO_FORMAT.parse("mp3").unwrap(), ParamValue::Enum(6));
        assert_eq!(AUDIO.parse("mute").unwrap(), ParamValue::Enum(4));
        assert_eq!(CODEC.parse("h265").unwrap(), ParamValue::Enum(0));
        assert_eq!(CODEC.parse("av1").unwrap(), ParamValue::Enum(1));
        assert_eq!(AUDIO.parse("opus128k").unwrap(), ParamValue::Enum(2));
        assert_eq!(AUDIO.parse("AAC 128k").unwrap(), ParamValue::Enum(3));
        assert_eq!(CRF.parse("26").unwrap(), ParamValue::Number(26.0));
        assert_eq!(CRF.parse("12").unwrap(), ParamValue::Number(18.0));
        assert_eq!(HARDWARE.parse("off").unwrap(), ParamValue::Enum(1));
    }
}
