//! Image codecs for Lighter: PNG, JPEG, WebP, AVIF, JPEG XL, GIF, TIFF, HEIC, BMP and SVG.
//!
//! Every codec registers itself with `lighter_registry` so all executables agree on sniffing,
//! schemas and sandbox routing. The compression engines are compiled in only with the
//! `engine-native` (permissive C/C++ engines, `lighter-worker`) and `engine-gpl` (adds
//! libimagequant, `lighter-worker-gpl`) features; builds without them report
//! `CodecError::EngineUnavailable` and the core routes the file to the right worker.
//!
//! Two helpers are public for other crates: [`quality::ssimulacra2`] (the perceptual metric the
//! codecs optimise against) and [`display::decode_for_display`] (pure-Rust decoding for the
//! desktop loupe).

pub mod display;
pub mod quality;
pub mod svg;

mod codecs;
// Container, decoding and metadata helpers serve the engines; builds without them (the app and
// CLI) use only the parts needed for sniffing, HEIC orchestration and display decoding.
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod container;
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod decode;
#[cfg(feature = "engine-native")]
mod engine;
mod gif_export;
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod limits;
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod meta;
mod orient;
mod pdf_export;
mod preview;
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod raster;
#[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
mod resize;
mod sniff;

use lighter_plugin_sdk::{FileGroup, ParamDef, ParamKind, groups};

pub use image::RgbaImage;

/// Referenced by executables so the linker keeps this crate's `inventory` registrations.
pub fn link() {}

/// True when this build links GPL-3.0-or-later engines (libimagequant, the `engine-gpl`
/// feature). Only `lighter-worker-gpl` may; `lighter-worker` asserts it is false at compile time,
/// which catches Cargo feature unification building both workers together.
pub const GPL_ENGINES: bool = cfg!(feature = "engine-gpl");

/// The images group's `FORMAT` parameter.
pub const FORMAT: ParamDef = ParamDef::new(
    "format",
    "FORMAT",
    ParamKind::Enum { options: &["Auto", "Keep", "WebP", "AVIF", "JXL", "JPEG", "PNG", "GIF", "PDF"], default_idx: 0 },
)
.with_help(
    "Auto keeps each format except BMP to PNG and HEIC to AVIF. Keep preserves the format. \
     Choosing a different format can increase size. JPEG replaces transparency with white. \
     GIF uses up to 256 colors per frame and on/off transparency. PNG, GIF and PDF can also convert vector SVG.",
);

/// Raster geometry is opt-in. The same definitions drive the CLI, desktop, and web controls.
pub const RESIZE: ParamDef =
    ParamDef::new("resize", "RESIZE", ParamKind::Enum { options: &["Off", "Percent", "Fit", "Crop"], default_idx: 0 })
        .with_help(
            "Percent scales both sides. Fit keeps the whole image inside the box. Crop fills the box from the center.",
        );

pub const RESIZE_PERCENT: ParamDef = ParamDef::new(
    "resize_percent",
    "SCALE",
    ParamKind::Number { min: 1.0, max: 400.0, step: 1.0, default: 60.0, unit: "%" },
)
.with_help("Percentage of the original width and height, from 1 to 400.");

pub const RESIZE_WIDTH: ParamDef = side("resize_width", "WIDTH", 1920.0);
pub const RESIZE_HEIGHT: ParamDef = side("resize_height", "HEIGHT", 1080.0);

const fn side(key: &'static str, label: &'static str, default: f64) -> ParamDef {
    ParamDef::new(key, label, ParamKind::Number { min: 1.0, max: 16_384.0, step: 1.0, default, unit: "px" })
        .with_help("Box size in pixels for Fit or Crop.")
}

pub const SMALLER_ONLY: ParamDef = ParamDef::new("smaller_only", "SMALLER ONLY", ParamKind::Bool { default: true })
    .with_help("Prevents enlargement. Crop can still trim the edges to the requested shape.");

const IMAGES_SCHEMA: &[ParamDef] = &[FORMAT, RESIZE, RESIZE_PERCENT, RESIZE_WIDTH, RESIZE_HEIGHT, SMALLER_ONLY];

/// The `images` file group (cool slate).
pub struct ImagesGroup;

impl FileGroup for ImagesGroup {
    fn id(&self) -> &'static str {
        groups::IMAGES
    }
    fn display_name(&self) -> &'static str {
        "Images"
    }
    fn canvas_tint(&self) -> [f32; 3] {
        [0.16, 0.17, 0.19]
    }
    fn default_schema(&self) -> &'static [ParamDef] {
        IMAGES_SCHEMA
    }
}

pub static IMAGES: ImagesGroup = ImagesGroup;

lighter_registry::inventory::submit! { lighter_registry::BuiltinGroup(&IMAGES) }

/// The format choice of [`FORMAT`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FormatChoice {
    Auto,
    Keep,
    WebP,
    Avif,
    Jxl,
    Jpeg,
    Png,
    Gif,
    Pdf,
}

impl FormatChoice {
    fn explicit(self) -> bool {
        !matches!(self, Self::Auto | Self::Keep)
    }

    pub(crate) fn from_config(config: &lighter_plugin_sdk::ResolvedConfig) -> Self {
        match config.enum_index(&FORMAT) {
            1 => FormatChoice::Keep,
            2 => FormatChoice::WebP,
            3 => FormatChoice::Avif,
            4 => FormatChoice::Jxl,
            5 => FormatChoice::Jpeg,
            6 => FormatChoice::Png,
            7 => FormatChoice::Gif,
            8 => FormatChoice::Pdf,
            _ => FormatChoice::Auto,
        }
    }

    pub(crate) fn option_index(self) -> u16 {
        match self {
            FormatChoice::Auto => 0,
            FormatChoice::Keep => 1,
            FormatChoice::WebP => 2,
            FormatChoice::Avif => 3,
            FormatChoice::Jxl => 4,
            FormatChoice::Jpeg => 5,
            FormatChoice::Png => 6,
            FormatChoice::Gif => 7,
            FormatChoice::Pdf => 8,
        }
    }
}

/// Every raster format this crate reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Avif,
    Jxl,
    Gif,
    Tiff,
    Heic,
    Bmp,
}

impl ImageFormat {
    #[cfg_attr(not(feature = "engine-native"), allow(dead_code))]
    pub(crate) fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::WebP => "webp",
            ImageFormat::Avif => "avif",
            ImageFormat::Jxl => "jxl",
            ImageFormat::Gif => "gif",
            ImageFormat::Tiff => "tif",
            ImageFormat::Heic => "heic",
            ImageFormat::Bmp => "bmp",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            ImageFormat::Png => "PNG",
            ImageFormat::Jpeg => "JPEG",
            ImageFormat::WebP => "WebP",
            ImageFormat::Avif => "AVIF",
            ImageFormat::Jxl => "JPEG XL",
            ImageFormat::Gif => "GIF",
            ImageFormat::Tiff => "TIFF",
            ImageFormat::Heic => "HEIC",
            ImageFormat::Bmp => "BMP",
        }
    }

    /// The format a file extension (lowercase, no dot) names.
    pub(crate) fn from_extension(ext: &str) -> Option<ImageFormat> {
        Some(match ext {
            "png" | "apng" => ImageFormat::Png,
            "jpg" | "jpeg" | "jpe" | "jfif" => ImageFormat::Jpeg,
            "webp" => ImageFormat::WebP,
            "avif" => ImageFormat::Avif,
            "jxl" => ImageFormat::Jxl,
            "gif" => ImageFormat::Gif,
            "tif" | "tiff" => ImageFormat::Tiff,
            "heic" | "heif" | "hif" => ImageFormat::Heic,
            "bmp" | "dib" => ImageFormat::Bmp,
            _ => return None,
        })
    }

    /// The format a source is written as for a FORMAT choice.
    pub(crate) fn target(self, choice: FormatChoice) -> ImageFormat {
        match choice {
            FormatChoice::Keep => self,
            FormatChoice::Auto => match self {
                ImageFormat::Bmp => ImageFormat::Png,
                ImageFormat::Heic => ImageFormat::Avif,
                other => other,
            },
            FormatChoice::WebP => ImageFormat::WebP,
            FormatChoice::Avif => ImageFormat::Avif,
            FormatChoice::Jxl => ImageFormat::Jxl,
            FormatChoice::Jpeg => ImageFormat::Jpeg,
            FormatChoice::Png => ImageFormat::Png,
            FormatChoice::Gif => ImageFormat::Gif,
            FormatChoice::Pdf => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::{ParamValue, ResolvedConfig};

    #[test]
    fn group_registers_with_spec_tint_and_format_param() {
        let registry = lighter_registry::Registry::builtin();
        let images = registry.group_by_id("images").expect("images group registered");
        assert_eq!(images.index, 0);
        assert_eq!(images.display_name, "Images");
        assert_eq!(images.tint, [0.16, 0.17, 0.19]);
        assert_eq!(images.schema[0].key, "format");
        assert_eq!(FORMAT.option_slugs(), ["auto", "keep", "webp", "avif", "jxl", "jpeg", "png", "gif", "pdf"]);
    }

    #[test]
    fn format_choice_resolves_targets() {
        let cfg = |i| ResolvedConfig::new().with("format", ParamValue::Enum(i));
        assert_eq!(FormatChoice::from_config(&ResolvedConfig::new()), FormatChoice::Auto);
        for i in 0..9 {
            assert_eq!(FormatChoice::from_config(&cfg(i)).option_index(), i);
        }
        assert_eq!(ImageFormat::Bmp.target(FormatChoice::Auto), ImageFormat::Png);
        assert_eq!(ImageFormat::Bmp.target(FormatChoice::Keep), ImageFormat::Bmp);
        assert_eq!(ImageFormat::Heic.target(FormatChoice::Auto), ImageFormat::Avif);
        assert_eq!(ImageFormat::Tiff.target(FormatChoice::Auto), ImageFormat::Tiff);
        assert_eq!(ImageFormat::Gif.target(FormatChoice::WebP), ImageFormat::WebP);
        assert_eq!(ImageFormat::Jpeg.target(FormatChoice::Gif), ImageFormat::Gif);
    }
}
