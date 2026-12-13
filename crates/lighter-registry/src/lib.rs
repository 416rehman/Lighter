//! Codec and group registry: compile-time built-ins collected with `inventory`, external
//! Wasmtime component plugins, magic-byte routing, and the schema that generates CLI flags, the
//! web JSON schema and desktop controls.

use std::path::Path;
use std::sync::Arc;

use lighter_plugin_sdk::{CodecPlugin, FileGroup, ParamDef, SNIFF_LEN, common, groups};

pub use inventory;

mod builtin;
mod schema;
mod wasm;

pub use builtin::{BuiltinCodec, BuiltinGroup};
pub use schema::{CodecSchema, GroupSchema, SchemaDoc};
pub use wasm::{PluginLimits, PluginLoadError, PluginOptions};

/// A group as the rest of the system sees it. `index` is the cell `group_id`.
#[derive(Clone)]
pub struct GroupInfo {
    pub index: u8,
    pub id: &'static str,
    pub display_name: &'static str,
    pub tint: [f32; 3],
    pub schema: &'static [ParamDef],
}

impl std::fmt::Debug for GroupInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GroupInfo").field("index", &self.index).field("id", &self.id).finish()
    }
}

/// A codec as the rest of the system sees it.
#[derive(Clone)]
pub struct CodecInfo {
    pub index: u16,
    pub group: u8,
    pub plugin: Arc<dyn CodecPlugin>,
    /// True for Wasmtime component plugins.
    pub external: bool,
}

impl std::fmt::Debug for CodecInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodecInfo").field("index", &self.index).field("id", &self.plugin.id()).finish()
    }
}

/// All known groups and codecs.
#[derive(Clone, Debug)]
pub struct Registry {
    groups: Vec<GroupInfo>,
    codecs: Vec<CodecInfo>,
}

impl Registry {
    /// Built-in groups and every codec linked into this executable. Built-in groups keep the
    /// fixed order of [`groups::BUILTIN`] so their index is stable across executables.
    pub fn builtin() -> Self {
        let mut submitted: Vec<&'static dyn FileGroup> = inventory::iter::<BuiltinGroup>().map(|g| g.0).collect();
        submitted.sort_by_key(|g| groups::BUILTIN.iter().position(|id| *id == g.id()).unwrap_or(usize::MAX));
        submitted.dedup_by_key(|g| g.id());

        let mut registry = Registry { groups: Vec::new(), codecs: Vec::new() };
        for (i, id) in groups::BUILTIN.iter().enumerate() {
            let info = match submitted.iter().find(|g| g.id() == *id) {
                Some(g) => GroupInfo {
                    index: i as u8,
                    id: g.id(),
                    display_name: g.display_name(),
                    tint: g.canvas_tint(),
                    schema: g.default_schema(),
                },
                None => builtin::fallback_group(i as u8, id),
            };
            registry.groups.push(info);
        }
        for g in submitted.iter().filter(|g| !groups::BUILTIN.contains(&g.id())) {
            registry.push_group(g.id(), g.display_name(), g.canvas_tint(), g.default_schema());
        }

        let mut codecs: Vec<&'static dyn CodecPlugin> = inventory::iter::<BuiltinCodec>().map(|c| c.0).collect();
        codecs.sort_by_key(|c| (group_rank(c.group_id()), c.id()));
        codecs.dedup_by_key(|c| c.id());
        for codec in codecs {
            registry.push_codec(Arc::new(builtin::StaticCodec(codec)), false);
        }
        registry
    }

    /// Load Wasmtime component plugins (`*.wasm`) from `dir`. Plugins that fail to load are
    /// skipped and reported; a missing directory is not an error. Compiled code is cached in
    /// `$LIGHTER_PLUGIN_CACHE` or `<dir>/.cache`; apps pass their OS cache folder through
    /// [`Registry::load_plugins_with`] instead (`lighter-core` uses `<cache>/plugins`).
    ///
    /// Builds without the `wasm-plugins` feature (the sandbox workers) load nothing and report
    /// each `*.wasm` file as not supported by this build.
    pub fn load_plugins(&mut self, dir: &Path) -> Vec<PluginLoadError> {
        wasm::load_dir(self, dir, &PluginOptions::default())
    }

    /// [`Registry::load_plugins`] with explicit limits and compile-cache location.
    pub fn load_plugins_with(&mut self, dir: &Path, options: &PluginOptions) -> Vec<PluginLoadError> {
        wasm::load_dir(self, dir, options)
    }
    pub fn groups(&self) -> &[GroupInfo] {
        &self.groups
    }

    pub fn codecs(&self) -> &[CodecInfo] {
        &self.codecs
    }

    pub fn group(&self, index: u8) -> Option<&GroupInfo> {
        self.groups.get(index as usize)
    }

    pub fn group_by_id(&self, id: &str) -> Option<&GroupInfo> {
        self.groups.iter().find(|g| g.id == id)
    }

    pub fn codec(&self, index: u16) -> Option<&CodecInfo> {
        self.codecs.get(index as usize)
    }

    pub fn codec_by_id(&self, id: &str) -> Option<&CodecInfo> {
        self.codecs.iter().find(|c| c.plugin.id() == id)
    }

    /// Route a file by its first ≤ 4 KiB. Highest confidence wins; ties go to the codec whose
    /// extensions include the file's, then to registration order.
    pub fn sniff(&self, header: &[u8], file_name: &str) -> Option<&CodecInfo> {
        let header = &header[..header.len().min(SNIFF_LEN)];
        let ext = extension(file_name);
        let mut best: Option<(&CodecInfo, u8, bool)> = None;
        for codec in &self.codecs {
            if codec.plugin.requires_extension() && !codec.plugin.extensions().contains(&ext.as_str()) {
                continue;
            }
            let confidence = codec.plugin.sniff(header);
            if confidence == 0 {
                continue;
            }
            let ext_match = !ext.is_empty() && codec.plugin.extensions().iter().any(|e| *e == ext);
            let better = match best {
                None => true,
                Some((_, c, m)) => confidence > c || (confidence == c && ext_match && !m),
            };
            if better {
                best = Some((codec, confidence, ext_match));
            }
        }
        best.map(|(c, _, _)| c)
    }

    /// Provisional group from the extension, used during discovery before headers are read.
    pub fn group_by_extension(&self, file_name: &str) -> Option<u8> {
        let ext = extension(file_name);
        if ext.is_empty() {
            return None;
        }
        self.codecs.iter().find(|c| c.plugin.extensions().iter().any(|e| *e == ext)).map(|c| c.group)
    }

    /// Codec for an extension (used by `--stdin --format`, clipboard and uploads without names).
    pub fn codec_by_extension(&self, ext: &str) -> Option<&CodecInfo> {
        let ext = ext.trim_start_matches('.').to_ascii_lowercase();
        self.codecs.iter().find(|c| c.plugin.extensions().iter().any(|e| *e == ext))
    }

    /// Everything that generates UI controls, CLI flags and the web JSON schema.
    pub fn schema(&self) -> SchemaDoc {
        SchemaDoc {
            common: common::COMMON.to_vec(),
            groups: self
                .groups
                .iter()
                .map(|g| GroupSchema { id: g.id, display_name: g.display_name, params: g.schema.to_vec() })
                .collect(),
            codecs: self
                .codecs
                .iter()
                .map(|c| CodecSchema {
                    id: c.plugin.id(),
                    display_name: c.plugin.display_name(),
                    group: self.groups[c.group as usize].id,
                    extensions: c.plugin.extensions().to_vec(),
                    params: c.plugin.config_schema().to_vec(),
                })
                .collect(),
        }
    }

    pub(crate) fn push_group(
        &mut self,
        id: &'static str,
        display_name: &'static str,
        tint: [f32; 3],
        schema: &'static [ParamDef],
    ) -> u8 {
        if let Some(existing) = self.groups.iter().find(|g| g.id == id) {
            return existing.index;
        }
        let index = u8::try_from(self.groups.len()).unwrap_or(u8::MAX);
        if self.groups.len() >= 256 {
            tracing::warn!(group = id, "more than 256 groups; folding into misc");
            return 4;
        }
        self.groups.push(GroupInfo { index, id, display_name, tint, schema });
        index
    }

    /// Register a codec supplied by a host, preserving built-in precedence and group order.
    pub fn push_codec(&mut self, plugin: Arc<dyn CodecPlugin>, external: bool) -> Option<u16> {
        if self.codecs.iter().any(|c| c.plugin.id() == plugin.id()) {
            tracing::warn!(codec = plugin.id(), "duplicate codec id ignored");
            return None;
        }
        let group = match self.groups.iter().find(|g| g.id == plugin.group_id()) {
            Some(g) => g.index,
            None => {
                let id: &'static str = Box::leak(plugin.group_id().to_owned().into_boxed_str());
                let name = Box::leak(title_case(id).into_boxed_str());
                self.push_group(id, name, [0.14, 0.14, 0.15], &[])
            }
        };
        let index = u16::try_from(self.codecs.len()).ok()?;
        self.codecs.push(CodecInfo { index, group, plugin, external });
        Some(index)
    }
}

fn group_rank(id: &str) -> usize {
    groups::BUILTIN.iter().position(|g| *g == id).unwrap_or(groups::BUILTIN.len())
}

fn extension(file_name: &str) -> String {
    Path::new(file_name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

fn title_case(id: &str) -> String {
    let mut c = id.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, ProgressSink, ResolvedConfig};

    struct Magic(&'static str, &'static [u8], u8, &'static [&'static str]);
    impl CodecPlugin for Magic {
        fn id(&self) -> &'static str {
            self.0
        }
        fn group_id(&self) -> &'static str {
            groups::IMAGES
        }
        fn sniff(&self, header: &[u8]) -> u8 {
            if header.starts_with(self.1) { self.2 } else { 0 }
        }
        fn config_schema(&self) -> &'static [ParamDef] {
            &[]
        }
        fn compress(
            &self,
            _: &InputSource,
            _: &ResolvedConfig,
            _: &dyn ProgressSink,
        ) -> Result<OutputMeta, CodecError> {
            Err(CodecError::Unsupported("test".into()))
        }
        fn extensions(&self) -> &'static [&'static str] {
            self.3
        }
    }

    static A: Magic = Magic("alpha", b"AB", 100, &["a"]);
    static B: Magic = Magic("beta", b"AB", 100, &["b"]);
    static C: Magic = Magic("gamma", b"ABC", 200, &["c"]);

    fn registry() -> Registry {
        let mut r = Registry { groups: Vec::new(), codecs: Vec::new() };
        for (i, id) in groups::BUILTIN.iter().enumerate() {
            r.groups.push(builtin::fallback_group(i as u8, id));
        }
        for c in [&A as &'static dyn CodecPlugin, &B, &C] {
            r.push_codec(Arc::new(builtin::StaticCodec(c)), false);
        }
        r
    }

    #[test]
    fn highest_confidence_then_extension() {
        let r = registry();
        assert_eq!(r.sniff(b"ABCD", "x.bin").unwrap().plugin.id(), "gamma");
        assert_eq!(r.sniff(b"ABXX", "x.b").unwrap().plugin.id(), "beta");
        assert_eq!(r.sniff(b"ABXX", "x.a").unwrap().plugin.id(), "alpha");
        assert_eq!(r.sniff(b"ABXX", "x.zzz").unwrap().plugin.id(), "alpha");
        assert!(r.sniff(b"ZZ", "x.a").is_none());
        assert_eq!(r.group_by_extension("photo.B"), Some(0));
        assert_eq!(r.codec_by_extension(".c").unwrap().plugin.id(), "gamma");
    }

    #[test]
    fn builtin_groups_have_fixed_indices() {
        let r = Registry::builtin();
        for (i, id) in groups::BUILTIN.iter().enumerate() {
            assert_eq!(r.group(i as u8).unwrap().id, *id);
        }
        let schema = r.schema();
        assert_eq!(schema.common.len(), common::COMMON.len());
    }
}
