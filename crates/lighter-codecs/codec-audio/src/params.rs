//! The audio group's parameters and the per-file settings derived from the resolved config.

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::trim::{TRIM_END, TRIM_START};
use lighter_plugin_sdk::{ParamDef, ParamKind, ResolvedConfig};

pub const FORMAT: ParamDef = ParamDef::new(
    "format",
    "FORMAT",
    ParamKind::Enum { options: &["Auto", "Keep", "Opus", "AAC", "FLAC", "MP3", "WAV"], default_idx: 0 },
)
.with_help(
    "Auto optimizes for size. Keep retains the source format. Choose Opus, AAC (M4A), FLAC, MP3 or WAV to convert. FLAC and WAV can be larger and cannot restore lost detail.",
);

pub const BITRATE: ParamDef = ParamDef::new(
    "bitrate",
    "BITRATE",
    ParamKind::Number { min: 48.0, max: 320.0, step: 8.0, default: 160.0, unit: "kbps" },
)
.with_help("Sets the data used per second of stereo audio. Higher rates usually preserve more detail and take more space. Mono and surround rates adjust automatically.");

pub const SCHEMA: &[ParamDef] = &[FORMAT, BITRATE, TRIM_START, TRIM_END];

/// Aggressive never targets more than this (128-160 kbps).
pub const AGGRESSIVE_CAP_KBPS: f64 = 128.0;

/// The FORMAT choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatChoice {
    Auto,
    Keep,
    Opus,
    Aac,
    Flac,
    Mp3,
    Wav,
}

impl FormatChoice {
    fn from_index(i: u16) -> Self {
        match i {
            1 => FormatChoice::Keep,
            2 => FormatChoice::Opus,
            3 => FormatChoice::Aac,
            4 => FormatChoice::Flac,
            5 => FormatChoice::Mp3,
            6 => FormatChoice::Wav,
            _ => FormatChoice::Auto,
        }
    }
}

/// Everything the policy needs from the resolved config.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub intensity: Intensity,
    pub format: FormatChoice,
    /// Stereo-equivalent target for lossy output, already capped for Aggressive.
    pub stereo_kbps: f64,
    pub metadata: MetadataMode,
    pub target_bytes: Option<u64>,
}

impl Settings {
    pub fn from_config(config: &ResolvedConfig) -> Self {
        let intensity = config.intensity();
        let bitrate = config.number(&BITRATE);
        let stereo_kbps = match intensity {
            Intensity::Aggressive => bitrate.min(AGGRESSIVE_CAP_KBPS),
            Intensity::Lossless | Intensity::Balanced => bitrate,
        };
        Settings {
            intensity,
            format: FormatChoice::from_index(config.enum_index(&FORMAT)),
            stereo_kbps,
            metadata: config.metadata(),
            // The core passes `__target_bytes` to codecs that solve MAX SIZE themselves; a direct
            // caller that only set MAX SIZE means the same thing.
            target_bytes: config.target_bytes().or_else(|| config.max_size()).filter(|&b| b > 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::ParamValue;
    use lighter_plugin_sdk::common::reserved;

    #[test]
    fn defaults() {
        let s = Settings::from_config(&ResolvedConfig::new());
        assert_eq!(s.intensity, Intensity::Balanced);
        assert_eq!(s.format, FormatChoice::Auto);
        assert_eq!(s.stereo_kbps, 160.0);
        assert_eq!(s.metadata, MetadataMode::Strip);
        assert_eq!(s.target_bytes, None);
    }

    #[test]
    fn aggressive_caps_bitrate_and_values_snap() {
        let cfg = ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(2))
            .with("bitrate", ParamValue::Number(250.0))
            .with("format", ParamValue::Enum(5));
        let s = Settings::from_config(&cfg);
        assert_eq!(s.stereo_kbps, 128.0);
        assert_eq!(s.format, FormatChoice::Mp3);

        let cfg = ResolvedConfig::new().with("bitrate", ParamValue::Number(99.0));
        assert_eq!(Settings::from_config(&cfg).stereo_kbps, 96.0);
        let cfg = ResolvedConfig::new().with("bitrate", ParamValue::Number(10.0));
        assert_eq!(Settings::from_config(&cfg).stereo_kbps, 48.0);
    }

    #[test]
    fn target_prefers_solver_key() {
        let cfg = ResolvedConfig::new()
            .with("max_size", ParamValue::ByteSize(Some(5_000_000)))
            .with(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(1_000_000)));
        assert_eq!(Settings::from_config(&cfg).target_bytes, Some(1_000_000));
        let cfg = ResolvedConfig::new().with("max_size", ParamValue::ByteSize(Some(5_000_000)));
        assert_eq!(Settings::from_config(&cfg).target_bytes, Some(5_000_000));
    }

    #[test]
    fn schema_is_valid() {
        assert_eq!(FORMAT.parse("aac").unwrap(), ParamValue::Enum(3));
        assert_eq!(FORMAT.parse("keep").unwrap(), ParamValue::Enum(1));
        assert_eq!(BITRATE.display(ParamValue::Number(160.0)), "160 kbps");
        assert_eq!(BITRATE.flag_key(), "bitrate");
    }
}
