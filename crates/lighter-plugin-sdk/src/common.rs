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
    "Target file size (e.g. 5 MB, 500 KB) or percentage of original (e.g. 50%). Leave Off for automatic compression. Results may exceed the target and can lower quality or dimensions.",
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

    pub const VIDEO_ACTION: ParamDef = ParamDef::new(
        "video_action",
        "VIDEO ACTION",
        ParamKind::Enum {
            options: &["Default", "Compress to GIF", "Aggressive", "Extract MP3", "Open in Lighter"],
            default_idx: 0,
        },
    )
    .with_help("Right-click action when only video files are selected");

    pub const IMAGE_ACTION: ParamDef = ParamDef::new(
        "image_action",
        "IMAGE ACTION",
        ParamKind::Enum {
            options: &[
                "Default",
                "Convert to WebP",
                "Convert to JPEG",
                "Convert to PNG",
                "Convert to PDF",
                "Combine to PDF",
                "Aggressive",
                "Open in Lighter",
            ],
            default_idx: 0,
        },
    )
    .with_help("Right-click action when only image files are selected");

    pub const DOC_ACTION: ParamDef = ParamDef::new(
        "doc_action",
        "DOC ACTION",
        ParamKind::Enum {
            options: &["Default", "PDF to PNG", "PDF to JPEG", "Aggressive", "Open in Lighter"],
            default_idx: 0,
        },
    )
    .with_help("Right-click action when only document files are selected");

    pub const AUDIO_ACTION: ParamDef = ParamDef::new(
        "audio_action",
        "AUDIO ACTION",
        ParamKind::Enum {
            options: &["Default", "Convert to MP3", "Convert to Opus", "Aggressive", "Open in Lighter"],
            default_idx: 0,
        },
    )
    .with_help("Right-click action when only audio files are selected");

    /// Per-type shell action chosen in Global Defaults -> Shell and dispatched from context menus.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub enum ShellAction {
        #[default]
        Default,
        Aggressive,
        Open,
        Gif,
        Mp3,
        Opus,
        Webp,
        Jpeg,
        Png,
        Pdf,
        CombinePdf,
        PdfPng,
        PdfJpeg,
    }

    pub const VIDEO_ACTIONS: [ShellAction; 5] =
        [ShellAction::Default, ShellAction::Gif, ShellAction::Aggressive, ShellAction::Mp3, ShellAction::Open];

    pub const IMAGE_ACTIONS: [ShellAction; 8] = [
        ShellAction::Default,
        ShellAction::Webp,
        ShellAction::Jpeg,
        ShellAction::Png,
        ShellAction::Pdf,
        ShellAction::CombinePdf,
        ShellAction::Aggressive,
        ShellAction::Open,
    ];

    pub const DOC_ACTIONS: [ShellAction; 5] =
        [ShellAction::Default, ShellAction::PdfPng, ShellAction::PdfJpeg, ShellAction::Aggressive, ShellAction::Open];

    pub const AUDIO_ACTIONS: [ShellAction; 5] =
        [ShellAction::Default, ShellAction::Mp3, ShellAction::Opus, ShellAction::Aggressive, ShellAction::Open];

    impl ShellAction {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Default => "default",
                Self::Aggressive => "aggressive",
                Self::Open => "open",
                Self::Gif => "gif",
                Self::Mp3 => "mp3",
                Self::Opus => "opus",
                Self::Webp => "webp",
                Self::Jpeg => "jpeg",
                Self::Png => "png",
                Self::Pdf => "pdf",
                Self::CombinePdf => "combine_pdf",
                Self::PdfPng => "pdf_png",
                Self::PdfJpeg => "pdf_jpeg",
            }
        }

        pub fn parse(raw: &str) -> Option<Self> {
            match raw.trim().to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
                "default" => Some(Self::Default),
                "aggressive" | "make_lighter_(aggressive)" => Some(Self::Aggressive),
                "open" | "open_in_lighter" | "openinlighter" => Some(Self::Open),
                "gif" | "compress_to_gif" | "compresstogif" => Some(Self::Gif),
                "mp3" | "extract_mp3" | "extractmp3" | "convert_to_mp3" | "converttomp3" => Some(Self::Mp3),
                "opus" | "convert_to_opus" | "converttoopus" => Some(Self::Opus),
                "webp" | "convert_to_webp" | "converttowebp" => Some(Self::Webp),
                "jpeg" | "jpg" | "convert_to_jpeg" | "converttojpeg" => Some(Self::Jpeg),
                "png" | "convert_to_png" | "converttopng" => Some(Self::Png),
                "pdf" | "convert_to_pdf" | "converttopdf" => Some(Self::Pdf),
                "combine_pdf" | "combinetopdf" | "combine_to_pdf" => Some(Self::CombinePdf),
                "pdf_png" | "pdftopng" | "pdf_to_png" => Some(Self::PdfPng),
                "pdf_jpeg" | "pdf_jpg" | "pdftojpeg" | "pdf_to_jpeg" => Some(Self::PdfJpeg),
                _ => None,
            }
        }

        pub fn parse_for(options: &[Self], raw: &str) -> Option<Self> {
            let parsed = Self::parse(raw)?;
            options.contains(&parsed).then_some(parsed)
        }

        pub fn from_enum_index(options: &[Self], idx: u16) -> Self {
            options.get(idx as usize).copied().unwrap_or(Self::Default)
        }

        pub fn enum_index_for(self, options: &[Self]) -> u16 {
            options.iter().position(|&a| a == self).unwrap_or(0) as u16
        }

        pub fn menu_title(self, audio_group: bool) -> &'static str {
            match self {
                Self::Default => "Make Lighter",
                Self::Aggressive => "Make Lighter (Aggressive)",
                Self::Open => "Open in Lighter\u{2026}",
                Self::Gif => "Compress to GIF",
                Self::Mp3 if audio_group => "Convert to MP3",
                Self::Mp3 => "Extract MP3",
                Self::Opus => "Convert to Opus",
                Self::Webp => "Convert to WebP",
                Self::Jpeg => "Convert to JPEG",
                Self::Png => "Convert to PNG",
                Self::Pdf => "Convert to PDF",
                Self::CombinePdf => "Combine to PDF",
                Self::PdfPng => "PDF to PNG",
                Self::PdfJpeg => "PDF to JPEG",
            }
        }
    }

    /// Shell parameters in compartment order.
    pub const SHELL: &[ParamDef] = &[MODE, SUBMENU, VIDEO_ACTION, IMAGE_ACTION, DOC_ACTION, AUDIO_ACTION];
}

/// Perceptual floors from default output must score ≥ 82 (perceptually lossless),
/// the target-size solver never accepts below 65.
pub const SSIMULACRA2_PERCEPTUAL: f32 = 82.0;
pub const SSIMULACRA2_FLOOR: f32 = 65.0;
