use lighter_plugin_sdk::{ParamDef, ParamKind, ResolvedConfig};

/// Target resolution for rasters inside documents. The label already names the unit, so the
/// value reads as a bare number in the compartment (visual 09: `DPI 150`).
pub const DPI: ParamDef =
    ParamDef::new("dpi", "DPI", ParamKind::Number { min: 36.0, max: 600.0, step: 1.0, default: 150.0, unit: "" })
        .with_help(
            "Sets the resolution of large images in documents, in dots per inch. Lower values save space but may soften printed images. Lossless keeps the original resolution.",
        );

/// How PDF streams are compressed.
pub const STREAMS: ParamDef =
    ParamDef::new("streams", "STREAMS", ParamKind::Enum { options: &["Flate", "Brotli"], default_idx: 0 }).with_help(
        "Controls compression of PDF text and drawings. Flate works in older readers. Brotli can save space but requires a reader with Brotli support.",
    );

pub(crate) const GROUP: &[ParamDef] = &[DPI];
pub(crate) const PDF: &[ParamDef] = &[STREAMS];

/// Effective DPI, honouring the solver's `__scale` by lowering the target resolution.
pub(crate) fn dpi(config: &ResolvedConfig) -> f64 {
    let base = config.number(&DPI);
    match config.scale_override() {
        Some(scale) => (base * scale).max(18.0),
        None => base,
    }
}

pub(crate) fn brotli_streams(config: &ResolvedConfig) -> bool {
    config.enum_index(&STREAMS) == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::ParamValue;

    #[test]
    fn dpi_defaults_and_display() {
        assert_eq!(DPI.default_value(), ParamValue::Number(150.0));
        assert_eq!(DPI.display(ParamValue::Number(150.0)), "150");
        assert_eq!(DPI.parse("72").unwrap(), ParamValue::Number(72.0));
        assert_eq!(DPI.parse("5000").unwrap(), ParamValue::Number(600.0));
        assert_eq!(dpi(&ResolvedConfig::new()), 150.0);
        let scaled = ResolvedConfig::new().with("__scale", ParamValue::Number(0.5));
        assert_eq!(dpi(&scaled), 75.0);
    }

    #[test]
    fn streams_default_to_flate() {
        assert!(!brotli_streams(&ResolvedConfig::new()));
        assert!(brotli_streams(&ResolvedConfig::new().with("streams", ParamValue::Enum(1))));
        assert_eq!(STREAMS.option_slugs(), vec!["flate", "brotli"]);
    }
}
