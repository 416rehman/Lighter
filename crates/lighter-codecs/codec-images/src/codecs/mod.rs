//! The raster codec plugins and their registrations.

mod heic;

use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, ParamKind, ProgressSink, ResolvedConfig, SandboxHost,
    groups,
};

use crate::ImageFormat;

const GIF_SECONDS: ParamKind = ParamKind::Number { min: 0.0, max: 31_536_000.0, step: 0.01, default: 0.0, unit: "s" };
pub(crate) const GIF_TRIM: &[ParamDef] = &[
    ParamDef::new("trim_start", "TRIM START", GIF_SECONDS)
        .with_help("Start each GIF loop at this time in seconds. Zero starts at the first frame."),
    ParamDef::new("trim_end", "TRIM END", GIF_SECONDS)
        .with_help("Stop each GIF loop at this time in seconds. Zero keeps the rest of the animation."),
];

/// One raster format's plugin; the engines live in [`crate::engine`].
pub(crate) struct RasterCodec {
    format: ImageFormat,
    id: &'static str,
    display_name: &'static str,
    extensions: &'static [&'static str],
    host: SandboxHost,
}

impl CodecPlugin for RasterCodec {
    fn id(&self) -> &'static str {
        self.id
    }

    fn group_id(&self) -> &'static str {
        groups::IMAGES
    }

    fn sniff(&self, header: &[u8]) -> u8 {
        crate::sniff::confidence(self.format, header)
    }

    fn config_schema(&self) -> &'static [ParamDef] {
        // FORMAT is a group parameter; the common parameters come from the core.
        if self.format == ImageFormat::Gif { GIF_TRIM } else { &[] }
    }

    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        if self.format == ImageFormat::Heic {
            return heic::compress(input, config, sink);
        }
        if self.format == ImageFormat::Tiff && crate::sniff::CAMERA_RAW_EXTENSIONS.contains(&input.extension().as_str())
        {
            return Err(CodecError::Unsupported(
                "camera raw files are left as they are; re-encoding would discard the sensor data".into(),
            ));
        }
        #[cfg(feature = "engine-native")]
        if self.engine_available() {
            return crate::engine::compress(self.format, input, config, sink);
        }
        Err(CodecError::EngineUnavailable(format!(
            "this build has no {} engine; the file is compressed by the {} worker",
            self.display_name,
            if self.host == SandboxHost::WorkerGpl { "GPL" } else { "native" }
        )))
    }

    fn display_name(&self) -> &'static str {
        self.display_name
    }

    fn extensions(&self) -> &'static [&'static str] {
        self.extensions
    }

    fn sandbox_host(&self) -> SandboxHost {
        self.host
    }

    fn engine_available(&self) -> bool {
        match self.host {
            SandboxHost::ExternalTool | SandboxHost::InProcess => true,
            SandboxHost::Worker => cfg!(feature = "engine-native"),
            SandboxHost::WorkerGpl => cfg!(feature = "engine-gpl"),
        }
    }

    fn supports_quality_search(&self) -> bool {
        true
    }
}

macro_rules! raster_codec {
    ($name:ident, $format:ident, $id:literal, $display:literal, [$($ext:literal),+], $host:ident) => {
        pub(crate) static $name: RasterCodec = RasterCodec {
            format: ImageFormat::$format,
            id: $id,
            display_name: $display,
            extensions: &[$($ext),+],
            host: SandboxHost::$host,
        };
        lighter_registry::inventory::submit! { lighter_registry::BuiltinCodec(&$name) }
    };
}

// PNG and GIF run in the GPL worker because their lossy modes use libimagequant; everything
// else that links C (libdeflate, mozjpeg, libwebp, libjxl) or AV1 assembly runs in the
// permissive worker, which also holds every target encoder for conversions.
raster_codec!(PNG, Png, "png", "PNG", ["png", "apng"], WorkerGpl);
raster_codec!(JPEG, Jpeg, "jpeg", "JPEG", ["jpg", "jpeg", "jpe", "jfif"], Worker);
raster_codec!(WEBP, WebP, "webp", "WEBP", ["webp"], Worker);
raster_codec!(AVIF, Avif, "avif", "AVIF", ["avif"], Worker);
raster_codec!(JXL, Jxl, "jxl", "JXL", ["jxl"], Worker);
raster_codec!(GIF, Gif, "gif", "GIF", ["gif"], WorkerGpl);
raster_codec!(TIFF, Tiff, "tiff", "TIFF", ["tif", "tiff"], Worker);
raster_codec!(HEIC, Heic, "heic", "HEIC", ["heic", "heif", "hif"], ExternalTool);
raster_codec!(BMP, Bmp, "bmp", "BMP", ["bmp", "dib"], Worker);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_register_with_hosts_and_extensions() {
        let registry = lighter_registry::Registry::builtin();
        for (id, host, ext) in [
            ("png", SandboxHost::WorkerGpl, "png"),
            ("jpeg", SandboxHost::Worker, "jpg"),
            ("webp", SandboxHost::Worker, "webp"),
            ("avif", SandboxHost::Worker, "avif"),
            ("jxl", SandboxHost::Worker, "jxl"),
            ("gif", SandboxHost::WorkerGpl, "gif"),
            ("tiff", SandboxHost::Worker, "tif"),
            ("heic", SandboxHost::ExternalTool, "heic"),
            ("bmp", SandboxHost::Worker, "bmp"),
        ] {
            let codec = registry.codec_by_id(id).unwrap_or_else(|| panic!("{id} registered"));
            assert_eq!(codec.plugin.group_id(), "images");
            assert_eq!(codec.plugin.sandbox_host(), host, "{id}");
            assert_eq!(codec.plugin.extensions()[0], ext, "{id}");
            assert!(codec.plugin.supports_quality_search());
            if id == "gif" {
                let keys = codec.plugin.config_schema().iter().map(|p| p.key).collect::<Vec<_>>();
                assert_eq!(keys, ["trim_start", "trim_end"]);
            } else {
                assert!(codec.plugin.config_schema().is_empty());
            }
        }
    }

    #[test]
    fn engine_availability_follows_features() {
        assert!(HEIC.engine_available());
        assert_eq!(JPEG.engine_available(), cfg!(feature = "engine-native"));
        assert_eq!(PNG.engine_available(), cfg!(feature = "engine-gpl"));
    }

    #[test]
    fn camera_raw_is_never_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("shot.dng", b"II*\0\x08\0\0\0\0\0".to_vec(), dir.path());
        let err = TIFF.compress(&input, &ResolvedConfig::new(), &lighter_plugin_sdk::NullSink).unwrap_err();
        assert!(matches!(err, CodecError::Unsupported(_)), "{err:?}");
    }

    #[cfg(not(feature = "engine-gpl"))]
    #[test]
    fn missing_engine_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let input = InputSource::from_bytes("a.png", b"\x89PNG\r\n\x1a\n".to_vec(), dir.path());
        let err = PNG.compress(&input, &ResolvedConfig::new(), &lighter_plugin_sdk::NullSink).unwrap_err();
        assert!(matches!(err, CodecError::EngineUnavailable(_)), "{err:?}");
    }
}
