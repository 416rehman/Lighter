//! Routing embedded media through the host (`compress_embedded`), which picks the codec by
//! sniffing and runs it in the sandbox when that codec needs one.

use lighter_plugin_sdk::common::{self, Intensity, MetadataMode, reserved};
use lighter_plugin_sdk::host::{EmbeddedRequest, EmbeddedResult, host};
use lighter_plugin_sdk::{CodecError, ParamValue, Preview, ProgressSink, ResolvedConfig};

/// The settings an embedded item is compressed with. Container params (max size, output mode)
/// never leak into embedded items.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EmbeddedSettings {
    pub intensity: Intensity,
    pub metadata: MetadataMode,
    /// Solver quality for this attempt (0-100), if lowered.
    pub quality: Option<f64>,
    /// The document's thread budget (`__threads`), which its embedded items share.
    pub threads: usize,
}

impl EmbeddedSettings {
    pub(crate) fn from_config(config: &ResolvedConfig) -> Self {
        Self {
            intensity: config.intensity(),
            metadata: config.metadata(),
            quality: config.quality_override(),
            threads: config.thread_budget(),
        }
    }

    /// The embedded item's config: the document's intensity, metadata mode, solver quality and
    /// thread budget. Sizes and formats are asked for with [`Changes`].
    pub(crate) fn config(&self) -> ResolvedConfig {
        let intensity = match self.intensity {
            Intensity::Lossless => 0,
            Intensity::Balanced => 1,
            Intensity::Aggressive => 2,
        };
        let metadata = match self.metadata {
            MetadataMode::Strip => 0,
            MetadataMode::Keep => 1,
        };
        let mut config = ResolvedConfig::new()
            .with(common::INTENSITY.key, ParamValue::Enum(intensity))
            .with(common::METADATA.key, ParamValue::Enum(metadata))
            .with(reserved::THREADS, ParamValue::Number(self.threads as f64));
        if let Some(q) = self.quality {
            config.set(reserved::QUALITY, ParamValue::Number(q));
        }
        config
    }
}

/// What an embedded item may become besides a smaller encoding of itself.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Changes<'a> {
    /// Convert to this format, named as the images codec's `format` option (`"jpeg"`).
    pub target_format: Option<&'a str>,
    /// Fit inside this many pixels as displayed (EXIF orientation applied), aspect ratio kept,
    /// never upscaled.
    pub max_dimensions: Option<(u32, u32)>,
}

/// Forwards cancellation to the document's sink; the embedded item's own progress and previews
/// are not the document's.
struct QuietSink<'a>(&'a dyn ProgressSink);

impl ProgressSink for QuietSink<'_> {
    fn progress(&self, _percent: u8) {}
    fn preview(&self, _preview: Preview<'_>) {}
    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Compress one embedded item, in its own format unless `changes` names another. The result
/// keeps the stored pixel order and orientation tag: layouts refer to the stored width and
/// height, and the renderer (never a PDF reader) applies the tag. A failure of the item leaves
/// it unchanged; only cancellation aborts the document.
pub(crate) fn compress(
    data: &[u8],
    name_hint: &str,
    config: &ResolvedConfig,
    changes: Changes<'_>,
    sink: &dyn ProgressSink,
) -> Result<Option<EmbeddedResult>, CodecError> {
    let request = EmbeddedRequest {
        data,
        name_hint,
        config,
        allow_format_change: false,
        target_format: changes.target_format,
        max_dimensions: changes.max_dimensions,
        preserve_orientation_tag: true,
    };
    match host().compress_embedded(request, &QuietSink(sink)) {
        Ok(Some(result)) if !result.data.is_empty() && result.data.len() < data.len() => Ok(Some(result)),
        Ok(_) => Ok(None),
        Err(CodecError::Cancelled) => Err(CodecError::Cancelled),
        Err(e) => {
            tracing::debug!(name = name_hint, error = %e, "embedded item left unchanged");
            sink.log(&format!("{name_hint}: kept original ({e})"));
            Ok(None)
        }
    }
}

/// `jpg` and `jpeg` (and `tif`/`tiff`) name the same format.
pub(crate) fn same_format(a: &str, b: &str) -> bool {
    fn canon(e: &str) -> String {
        match e.to_ascii_lowercase().as_str() {
            "jpeg" | "jpe" | "jfif" => "jpg".into(),
            "tiff" => "tif".into(),
            "htm" => "html".into(),
            other => other.into(),
        }
    }
    canon(a) == canon(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_carries_only_embedded_keys() {
        let doc = ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(2))
            .with("max_size", ParamValue::ByteSize(Some(1000)))
            .with(reserved::SCALE, ParamValue::Number(0.5))
            .with(reserved::PREVIEW_PX, ParamValue::Number(512.0))
            .with(reserved::THREADS, ParamValue::Number(6.0))
            .with("__quality", ParamValue::Number(55.0));
        let c = EmbeddedSettings::from_config(&doc).config();
        assert_eq!(c.intensity(), Intensity::Aggressive);
        assert_eq!(c.max_size(), None);
        assert_eq!(c.scale_override(), None);
        assert_eq!(c.preview_long_edge(), None);
        assert_eq!(c.quality_override(), Some(55.0));
        assert_eq!(c.thread_budget(), 6, "the document's thread budget reaches its pictures");
        assert_eq!(c.get("format"), None, "formats are asked for by name, not by option index");
        let single = EmbeddedSettings::from_config(&ResolvedConfig::new()).config();
        assert_eq!(single.thread_budget(), 1);
    }

    #[test]
    fn format_aliases() {
        assert!(same_format("jpg", "JPEG"));
        assert!(same_format("tif", "tiff"));
        assert!(!same_format("png", "jpg"));
    }
}
