use std::borrow::Cow;
use std::fmt;

use crate::common::{self, Intensity, MetadataMode, OutputMode};
use crate::params::{ParamDef, ParamValue};

/// The effective parameters for one file after the 3-tier cascade.
///
/// Lookups fall back to the definition's default, so codecs can always ask for their own
/// params even when the cascade did not mention them.
///
/// Every entry remembers whether someone chose it (a file, session or Global Defaults value,
/// or a key the core injects) or whether the cascade only filled in the parameter's declared
/// default, so a codec can let an untouched setting follow another one
/// ([`ResolvedConfig::is_explicit`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedConfig {
    entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    key: Cow<'static, str>,
    value: ParamValue,
    /// False when the value is the parameter's declared default, filled in by the cascade.
    explicit: bool,
}

/// Encoding tag bit marking a declared default (see [`ResolvedConfig::encode`]).
const DEFAULT_TAG: u8 = 0x80;

impl ResolvedConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty configuration, usable in `static` and `const` items.
    pub const fn empty() -> Self {
        Self { entries: Vec::new() }
    }

    /// Insert or replace a value that someone chose (it counts as explicit).
    pub fn set(&mut self, key: impl Into<Cow<'static, str>>, value: ParamValue) {
        self.put(key.into(), value, true);
    }

    /// Insert or replace a parameter's declared default. The value reads like any other, but
    /// [`ResolvedConfig::is_explicit`] reports false for it. The cascade uses this for keys no
    /// tier sets.
    pub fn set_default(&mut self, key: impl Into<Cow<'static, str>>, value: ParamValue) {
        self.put(key.into(), value, false);
    }

    fn put(&mut self, key: Cow<'static, str>, value: ParamValue, explicit: bool) {
        match self.entries.iter_mut().find(|e| e.key == key) {
            Some(slot) => {
                slot.value = value;
                slot.explicit = explicit;
            }
            None => self.entries.push(Entry { key, value, explicit }),
        }
    }

    pub fn with(mut self, key: impl Into<Cow<'static, str>>, value: ParamValue) -> Self {
        self.set(key, value);
        self
    }

    pub fn remove(&mut self, key: &str) {
        self.entries.retain(|e| e.key != key);
    }

    pub fn get(&self, key: &str) -> Option<ParamValue> {
        self.entries.iter().find(|e| e.key == key).map(|e| e.value)
    }

    /// True when `key` holds a value someone chose: a file, session or Global Defaults setting,
    /// or a key the core injects. False when the key is absent or holds the parameter's declared
    /// default because no tier of the cascade sets it.
    ///
    /// Lets a setting whose default means "follow something else" stay automatic until the user
    /// picks a value, even one equal to the default (video CRF follows INTENSITY until set).
    pub fn is_explicit(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key && e.explicit)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, ParamValue)> {
        self.entries.iter().map(|e| (e.key.as_ref(), e.value))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The value for `def`, or its default.
    pub fn value(&self, def: &ParamDef) -> ParamValue {
        self.get(def.key).and_then(|v| def.validate(v).ok()).unwrap_or_else(|| def.default_value())
    }

    pub fn enum_index(&self, def: &ParamDef) -> u16 {
        match self.value(def) {
            ParamValue::Enum(i) => i,
            _ => 0,
        }
    }

    /// Display label of the selected enum option (`"Balanced"`).
    pub fn enum_label(&self, def: &ParamDef) -> &'static str {
        def.option_label(self.enum_index(def)).unwrap_or("")
    }

    pub fn number(&self, def: &ParamDef) -> f64 {
        match self.value(def) {
            ParamValue::Number(n) => n,
            _ => 0.0,
        }
    }

    pub fn byte_size(&self, def: &ParamDef) -> Option<u64> {
        match self.value(def) {
            ParamValue::ByteSize(b) => b,
            _ => None,
        }
    }

    pub fn flag(&self, def: &ParamDef) -> bool {
        matches!(self.value(def), ParamValue::Bool(true))
    }

    pub fn intensity(&self) -> Intensity {
        Intensity::from_index(self.enum_index(&common::INTENSITY))
    }

    pub fn max_size(&self) -> Option<u64> {
        self.byte_size(&common::MAX_SIZE)
    }

    /// Resolve the size budget for one original. Percentages are whole numbers.
    pub fn max_size_for(&self, original: u64) -> Option<u64> {
        match self.value(&common::MAX_SIZE) {
            ParamValue::Number(n) if (1.0..=100.0).contains(&n) && n.fract() == 0.0 => {
                Some(((u128::from(original) * n as u128 / 100) as u64).max(1))
            }
            _ => self.max_size(),
        }
    }

    pub fn output_mode(&self) -> OutputMode {
        if self.enum_index(&common::OUTPUT) == 1 { OutputMode::Overwrite } else { OutputMode::Beside }
    }

    pub fn metadata(&self) -> MetadataMode {
        if self.enum_index(&common::METADATA) == 1 { MetadataMode::Keep } else { MetadataMode::Strip }
    }

    /// Solver override of the preset quality (0-100).
    pub fn quality_override(&self) -> Option<f64> {
        match self.get(common::reserved::QUALITY) {
            Some(ParamValue::Number(q)) if q.is_finite() => Some(q.clamp(0.0, 100.0)),
            _ => None,
        }
    }

    /// Solver downscale factor (0 < s ≤ 1).
    pub fn scale_override(&self) -> Option<f64> {
        match self.get(common::reserved::SCALE) {
            Some(ParamValue::Number(s)) if s.is_finite() && s > 0.0 && s < 1.0 => Some(s),
            _ => None,
        }
    }

    /// Target size for codecs that solve `max_size` themselves.
    pub fn target_bytes(&self) -> Option<u64> {
        match self.get(common::reserved::TARGET_BYTES) {
            Some(ParamValue::ByteSize(b)) => b,
            _ => None,
        }
    }

    /// CPU threads this job may use, at least 1.
    ///
    /// The scheduler hands every job a share of the CPU budget: a lone large file gets the
    /// whole pool, a big batch gets one thread per file. Engines with internal threading
    /// (oxipng, rav1e, libjxl, libwebp, zstd, FFmpeg/x265/SVT-AV1) size their thread pools
    /// from this and never exceed it; single-threaded engines ignore it. Absent means 1.
    pub fn thread_budget(&self) -> usize {
        match self.get(common::reserved::THREADS) {
            Some(ParamValue::Number(n)) if n.is_finite() && n >= 1.0 => (n as usize).min(1024),
            _ => 1,
        }
    }

    /// Long edge in pixels for `ProgressSink::preview` images, clamped to
    /// [`common::PREVIEW_EDGE_MIN`]`..=`[`common::PREVIEW_EDGE_MAX`] (64-2048), or `None` when
    /// nobody will look at a preview (CLI, plain API calls, batches of more than 100 files) and
    /// codecs should skip previews entirely.
    ///
    /// The UI picks it from the file count and the monitor (a lone file
    /// on a large monitor wants far more than a tile in a 100-file grid). Codecs downscale the
    /// pixels they already decoded to this size; they never decode again to make a preview.
    pub fn preview_long_edge(&self) -> Option<u32> {
        match self.get(common::reserved::PREVIEW_PX) {
            Some(ParamValue::Number(n)) if n.is_finite() && n > 0.0 => {
                Some((n as u32).clamp(common::PREVIEW_EDGE_MIN, common::PREVIEW_EDGE_MAX))
            }
            _ => None,
        }
    }

    /// Largest output size, in pixels, a container asked for when it routed embedded media
    /// through the host (`EmbeddedRequest::max_dimensions`): the output must fit inside
    /// `width × height` with its aspect ratio kept. Codecs that resample (images) downscale to
    /// fit and never upscale; `None` means the codec keeps the dimensions it would choose.
    pub fn max_dimensions(&self) -> Option<(u32, u32)> {
        let side = |key| match self.get(key) {
            Some(ParamValue::Number(n)) if n.is_finite() && n >= 1.0 => Some(n.min(u32::MAX as f64) as u32),
            _ => None,
        };
        Some((side(common::reserved::MAX_WIDTH)?, side(common::reserved::MAX_HEIGHT)?))
    }

    /// True when the output must keep the input's orientation tag (EXIF `Orientation`) and its
    /// pixels in stored order, instead of rotating the pixels upright and dropping the tag.
    /// Containers ask for this because their renderers apply the tag themselves and reject a
    /// picture whose stored size changed (`EmbeddedRequest::preserve_orientation_tag`).
    pub fn preserve_orientation_tag(&self) -> bool {
        matches!(self.get(common::reserved::KEEP_ORIENTATION), Some(ParamValue::Bool(true)))
    }

    /// Stable binary encoding used by the worker protocol.
    ///
    /// Layout: `u16` entry count, then per entry `u16` key length, key bytes (UTF-8), `u8` tag
    /// (1 enum, 2 number, 3 byte size, 4 bool; the high bit `0x80` is set on a declared default,
    /// see [`ResolvedConfig::is_explicit`]) and the value (`u16` / `f64` / `u8 present + u64` /
    /// `u8`), all little-endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.entries.len() * 24);
        out.extend_from_slice(&(self.entries.len() as u16).to_le_bytes());
        for Entry { key, value, explicit } in &self.entries {
            out.extend_from_slice(&(key.len() as u16).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            let default = if *explicit { 0 } else { DEFAULT_TAG };
            match value {
                ParamValue::Enum(i) => {
                    out.push(1 | default);
                    out.extend_from_slice(&i.to_le_bytes());
                }
                ParamValue::Number(n) => {
                    out.push(2 | default);
                    out.extend_from_slice(&n.to_le_bytes());
                }
                ParamValue::ByteSize(b) => {
                    out.push(3 | default);
                    out.push(b.is_some() as u8);
                    out.extend_from_slice(&b.unwrap_or(0).to_le_bytes());
                }
                ParamValue::Bool(b) => {
                    out.push(4 | default);
                    out.push(*b as u8);
                }
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ConfigDecodeError> {
        let mut r = Reader { bytes, pos: 0 };
        let count = r.u16()?;
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let len = r.u16()? as usize;
            let key = std::str::from_utf8(r.take(len)?).map_err(|_| ConfigDecodeError("key is not UTF-8"))?;
            let tag = r.u8()?;
            let value = match tag & !DEFAULT_TAG {
                1 => ParamValue::Enum(r.u16()?),
                2 => ParamValue::Number(f64::from_le_bytes(r.take(8)?.try_into().expect("8 bytes"))),
                3 => {
                    let present = r.u8()? != 0;
                    let raw = u64::from_le_bytes(r.take(8)?.try_into().expect("8 bytes"));
                    ParamValue::ByteSize(present.then_some(raw))
                }
                4 => ParamValue::Bool(r.u8()? != 0),
                _ => return Err(ConfigDecodeError("unknown value tag")),
            };
            entries.push(Entry { key: Cow::Owned(key.to_owned()), value, explicit: tag & DEFAULT_TAG == 0 });
        }
        if r.pos != bytes.len() {
            return Err(ConfigDecodeError("trailing bytes"));
        }
        Ok(Self { entries })
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ConfigDecodeError> {
        let end = self.pos.checked_add(n).ok_or(ConfigDecodeError("length overflow"))?;
        let slice = self.bytes.get(self.pos..end).ok_or(ConfigDecodeError("truncated"))?;
        self.pos = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, ConfigDecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ConfigDecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2 bytes")))
    }
}

/// A malformed `ResolvedConfig` encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigDecodeError(pub &'static str);

impl fmt::Display for ConfigDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed config encoding: {}", self.0)
    }
}

impl std::error::Error for ConfigDecodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_budgets_follow_each_original_and_round_down() {
        let def = common::MAX_SIZE;
        let pct = def.parse("60%").unwrap();
        assert_eq!(def.display(pct), "60%");
        let cfg = ResolvedConfig::new().with(def.key, pct);
        assert_eq!(cfg.max_size_for(1), Some(1));
        assert_eq!(cfg.max_size_for(101), Some(60));
        assert_eq!(cfg.max_size_for(2_000_000), Some(1_200_000));
        assert_eq!(
            ResolvedConfig::new().with(def.key, def.parse("100%").unwrap()).max_size_for(u64::MAX),
            Some(u64::MAX)
        );
        assert_eq!(ResolvedConfig::new().with(def.key, def.parse("2MB").unwrap()).max_size_for(100), Some(2_000_000));
        assert_eq!(ResolvedConfig::new().max_size_for(101), None);
        for s in ["0%", "101%", "10.5%", "NaN%", "-1%", "1%%", "%"] {
            assert!(def.parse(s).is_err(), "{s}");
        }
        for n in [f64::NAN, f64::INFINITY, 0.0, 0.5, 100.1, 101.0] {
            assert!(def.validate(ParamValue::Number(n)).is_err());
        }
    }
    use crate::common::{INTENSITY, MAX_SIZE, OUTPUT};

    #[test]
    fn preview_long_edge_defaults_and_clamps() {
        let mut cfg = ResolvedConfig::default();
        assert_eq!(cfg.preview_long_edge(), None);
        cfg.set(crate::common::reserved::PREVIEW_PX, ParamValue::Number(100_000.0));
        assert_eq!(cfg.preview_long_edge(), Some(crate::common::PREVIEW_EDGE_MAX));
        cfg.set(crate::common::reserved::PREVIEW_PX, ParamValue::Number(3.0));
        assert_eq!(cfg.preview_long_edge(), Some(crate::common::PREVIEW_EDGE_MIN));
        cfg.set(crate::common::reserved::PREVIEW_PX, ParamValue::Number(1536.0));
        assert_eq!(ResolvedConfig::decode(&cfg.encode()).unwrap().preview_long_edge(), Some(1536));
    }

    #[test]
    fn explicit_values_are_told_apart_from_declared_defaults() {
        let mut cfg = ResolvedConfig::new();
        cfg.set_default("crf", ParamValue::Number(24.0));
        cfg.set("intensity", ParamValue::Enum(1));
        assert_eq!(cfg.get("crf"), Some(ParamValue::Number(24.0)), "a default reads like any value");
        assert!(!cfg.is_explicit("crf"));
        assert!(cfg.is_explicit("intensity"), "a chosen value counts even when it equals the default");
        assert!(!cfg.is_explicit("absent"));

        let back = ResolvedConfig::decode(&cfg.encode()).unwrap();
        assert_eq!(back, cfg, "the flag survives the worker encoding");
        assert!(!back.is_explicit("crf") && back.is_explicit("intensity"));

        cfg.set("crf", ParamValue::Number(24.0));
        assert!(cfg.is_explicit("crf"), "setting a value makes it explicit");
        cfg.set_default("crf", ParamValue::Number(24.0));
        assert!(!cfg.is_explicit("crf"));
        cfg.remove("crf");
        assert!(!cfg.is_explicit("crf") && cfg.get("crf").is_none());
    }

    #[test]
    fn embedding_hints_read_from_reserved_keys() {
        use crate::common::reserved::{KEEP_ORIENTATION, MAX_HEIGHT, MAX_WIDTH};
        let cfg = ResolvedConfig::new();
        assert_eq!((cfg.max_dimensions(), cfg.preserve_orientation_tag()), (None, false));
        let cfg = cfg
            .with(MAX_WIDTH, ParamValue::Number(640.0))
            .with(MAX_HEIGHT, ParamValue::Number(480.0))
            .with(KEEP_ORIENTATION, ParamValue::Bool(true));
        let back = ResolvedConfig::decode(&cfg.encode()).unwrap();
        assert_eq!(back.max_dimensions(), Some((640, 480)));
        assert!(back.preserve_orientation_tag());
        assert_eq!(cfg.clone().with(MAX_HEIGHT, ParamValue::Number(0.0)).max_dimensions(), None, "both sides needed");
        assert_eq!(cfg.with(MAX_WIDTH, ParamValue::Number(f64::NAN)).max_dimensions(), None);
    }

    #[test]
    fn thread_budget_defaults_to_one_and_survives_encoding() {
        let mut cfg = ResolvedConfig::default();
        assert_eq!(cfg.thread_budget(), 1);
        cfg.set(crate::common::reserved::THREADS, ParamValue::Number(0.0));
        assert_eq!(cfg.thread_budget(), 1);
        cfg.set(crate::common::reserved::THREADS, ParamValue::Number(12.0));
        let decoded = ResolvedConfig::decode(&cfg.encode()).unwrap();
        assert_eq!(decoded.thread_budget(), 12);
    }

    #[test]
    fn roundtrip_and_defaults() {
        let cfg = ResolvedConfig::new()
            .with("intensity", ParamValue::Enum(2))
            .with("max_size", ParamValue::ByteSize(Some(1_000_000)))
            .with("dpi", ParamValue::Number(150.0))
            .with("progressive", ParamValue::Bool(true))
            .with("svg.precision", ParamValue::ByteSize(None));
        let back = ResolvedConfig::decode(&cfg.encode()).unwrap();
        assert_eq!(back, cfg);
        assert_eq!(back.intensity(), Intensity::Aggressive);
        assert_eq!(back.max_size(), Some(1_000_000));
        assert_eq!(back.output_mode(), OutputMode::Beside);
        assert_eq!(ResolvedConfig::new().enum_label(&INTENSITY), "Balanced");
        assert_eq!(ResolvedConfig::new().byte_size(&MAX_SIZE), None);
        assert_eq!(ResolvedConfig::new().with("output", ParamValue::Enum(1)).enum_label(&OUTPUT), "Overwrite");
    }

    #[test]
    fn rejects_garbage() {
        assert!(ResolvedConfig::decode(&[1, 0, 5, 0, b'a']).is_err());
        assert!(ResolvedConfig::decode(&[0, 0, 9]).is_err());
        assert!(ResolvedConfig::decode(&[1, 0, 1, 0, b'k', 9]).is_err());
        assert!(ResolvedConfig::decode(&[1, 0, 1, 0, b'k', 0x89]).is_err(), "default bit on an unknown tag");
    }

    #[test]
    fn invalid_values_fall_back_to_default() {
        let cfg = ResolvedConfig::new().with("intensity", ParamValue::Number(3.0));
        assert_eq!(cfg.intensity(), Intensity::Balanced);
    }
}
