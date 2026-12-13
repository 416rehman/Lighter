use lighter_plugin_sdk::{
    CodecError, CodecPlugin, FileGroup, InputSource, OutputMeta, ParamDef, ProgressSink, ResolvedConfig, SandboxHost,
};

use crate::GroupInfo;

/// Submit a built-in codec: `inventory::submit! { BuiltinCodec(&PNG) }`.
pub struct BuiltinCodec(pub &'static dyn CodecPlugin);

/// Submit a built-in group: `inventory::submit! { BuiltinGroup(&IMAGES) }`.
pub struct BuiltinGroup(pub &'static dyn FileGroup);

inventory::collect!(BuiltinCodec);
inventory::collect!(BuiltinGroup);

/// Default tints and display names, used when a group's crate is not linked into this binary.
pub(crate) fn fallback_group(index: u8, id: &'static str) -> GroupInfo {
    let (display_name, tint) = match id {
        "images" => ("Images", [0.16, 0.17, 0.19]),
        "docs" => ("Docs", [0.19, 0.17, 0.15]),
        "video" => ("Video", [0.15, 0.16, 0.16]),
        "audio" => ("Audio", [0.17, 0.17, 0.16]),
        _ => ("Misc", [0.14, 0.14, 0.15]),
    };
    GroupInfo { index, id, display_name, tint, schema: &[] }
}

/// Lets a `&'static dyn CodecPlugin` live in the registry's `Arc<dyn CodecPlugin>` list.
pub(crate) struct StaticCodec(pub &'static dyn CodecPlugin);

impl CodecPlugin for StaticCodec {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn group_id(&self) -> &'static str {
        self.0.group_id()
    }
    fn sniff(&self, header: &[u8]) -> u8 {
        self.0.sniff(header)
    }
    fn requires_extension(&self) -> bool {
        self.0.requires_extension()
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        self.0.config_schema()
    }
    fn requires_sandbox(&self) -> bool {
        self.0.requires_sandbox()
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        self.0.compress(input, config, sink)
    }
    fn display_name(&self) -> &'static str {
        self.0.display_name()
    }
    fn extensions(&self) -> &'static [&'static str] {
        self.0.extensions()
    }
    fn sandbox_host(&self) -> SandboxHost {
        self.0.sandbox_host()
    }
    fn engine_available(&self) -> bool {
        self.0.engine_available()
    }
    fn handles_target_size(&self) -> bool {
        self.0.handles_target_size()
    }
    fn supports_quality_search(&self) -> bool {
        self.0.supports_quality_search()
    }
}
