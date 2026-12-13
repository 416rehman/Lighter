//! Parameters shared by every group, shown under Global Defaults → All, and the reserved
//! keys the target-size solver injects.

use crate::params::{ParamDef, ParamKind};

pub const INTENSITY: ParamDef = ParamDef::new(
    "intensity",
    "INTENSITY",
    ParamKind::Enum { options: &["Lossless", "Balanced", "Aggressive"], default_idx: 1 },
)
.with_help(
    "Lossless preserves image and audio quality. Balanced aims for similar quality. Aggressive favors smaller files.",
);

pub const MAX_SIZE: ParamDef = ParamDef::new("max_size", "MAX SIZE", ParamKind::ByteSize { default: None }).with_help(
    "Enter 2 MB or 60% of each original file’s size. Results can exceed the target. This can reduce quality or dimensions even with Lossless.",
);

pub const OUTPUT: ParamDef =
    ParamDef::new("output", "OUTPUT", ParamKind::Enum { options: &["Beside", "Overwrite"], default_idx: 0 }).with_help(
        "Beside saves a copy next to the original. Overwrite replaces it and moves the original to the trash.",
    );

pub const METADATA: ParamDef =
    ParamDef::new("metadata", "METADATA", ParamKind::Enum { options: &["Strip", "Keep"], default_idx: 0 })
        .with_help("Strip removes details such as GPS location, camera settings and comments. Keep retains supported metadata. Color profiles are preserved.");

/// Common parameters in compartment order.
pub const COMMON: &[ParamDef] = &[INTENSITY, MAX_SIZE, OUTPUT, METADATA];

/// Intensity preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Intensity {
    Lossless,
    Balanced,
    Aggressive,
}

impl Intensity {
    pub fn from_index(i: u16) -> Self {
        match i {
            0 => Intensity::Lossless,
            2 => Intensity::Aggressive,
            _ => Intensity::Balanced,
        }
    }
}

/// Where results go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputMode {
    Beside,
    Overwrite,
}

/// What happens to metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataMode {
    Strip,
    Keep,
}

/// Keys the core injects; codecs read them through the `ResolvedConfig` getters named below
/// and never declare them as parameters.
///
/// - Target-size solver: `__quality` overrides the preset quality (0-100, higher is
///   better), `__scale` downscales dimensions (0 < s ≤ 1), `__target_bytes` asks codecs that
///   declare `handles_target_size()` to aim for a size themselves.
/// - `__threads`: CPU threads this job may use; the core always sets it
///   (`ResolvedConfig::thread_budget`).
/// - `__preview_px`: long edge, in pixels, of the preview the UI wants from this job; unset when
///   nobody looks (`ResolvedConfig::preview_long_edge`).
/// - Embedded media (`host::EmbeddedRequest`): `__max_width`/`__max_height` bound the output
///   size (`ResolvedConfig::max_dimensions`), `__keep_orientation` keeps the EXIF orientation
///   tag and the stored pixel order (`ResolvedConfig::preserve_orientation_tag`).
pub mod reserved {
    pub const QUALITY: &str = "__quality";
    pub const SCALE: &str = "__scale";
    pub const TARGET_BYTES: &str = "__target_bytes";
    pub const THREADS: &str = "__threads";
    pub const PREVIEW_PX: &str = "__preview_px";
    pub const MAX_WIDTH: &str = "__max_width";
    pub const MAX_HEIGHT: &str = "__max_height";
    pub const KEEP_ORIENTATION: &str = "__keep_orientation";
}

/// Smallest preview long edge a codec is asked for (`ResolvedConfig::preview_long_edge`).
pub const PREVIEW_EDGE_MIN: u32 = 64;
/// Largest preview long edge a codec is asked for, and the largest the core stores or a worker
/// sends (the top of the preview ladder).
pub const PREVIEW_EDGE_MAX: u32 = 2048;

/// The `[shell]` settings of the global config (Global Defaults → Shell): what one click on
/// `Make Lighter` in a file manager does. Declared once here for everything that reads or shows
/// them: the core's config loader takes its keys and options from these definitions, and the
/// settings UI and the file-manager extensions use them for their controls and parsing.
pub mod shell {
    use crate::params::{ParamDef, ParamKind};

    pub const MODE: ParamDef =
        ParamDef::new("mode", "MODE", ParamKind::Enum { options: &["Instant", "Slab"], default_idx: 0 }).with_help(
            "Instant optimizes the selection in the background and shows one notification; Slab opens Lighter with the files",
        );

    pub const SUBMENU: ParamDef = ParamDef::new("submenu", "SUBMENU", ParamKind::Bool { default: false })
        .with_help("Group Make Lighter, Make Lighter (Aggressive) and Open in Lighter… under one Lighter entry");

    /// Shell parameters in compartment order.
    pub const SHELL: &[ParamDef] = &[MODE, SUBMENU];
}

/// Perceptual floors from default output must score ≥ 82 (perceptually lossless),
/// the target-size solver never accepts below 65.
pub const SSIMULACRA2_PERCEPTUAL: f32 = 82.0;
pub const SSIMULACRA2_FLOOR: f32 = 65.0;
