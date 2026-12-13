use crate::config::ResolvedConfig;
use crate::error::CodecError;
use crate::io::{InputSource, OutputMeta};
use crate::params::ParamDef;
use crate::progress::ProgressSink;

/// A family of formats that shares a canvas band, a tint and group-level settings.
pub trait FileGroup: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    /// Monochrome material tint.
    fn canvas_tint(&self) -> [f32; 3];
    /// Group-level parameters shown in the group's Global Defaults tab and SESSION compartment.
    fn default_schema(&self) -> &'static [ParamDef];
}

/// Where a codec's native code runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SandboxHost {
    /// Pure Rust with memory-safe parsers: runs in the calling process.
    InProcess,
    /// C/C++ engines compiled into `lighter-worker`: the whole compression runs there.
    Worker,
    /// GPL engines compiled into `lighter-worker-gpl`.
    WorkerGpl,
    /// Orchestration runs in-process; all native code is a bundled executable started
    /// through `host().run_tool`, which sandboxes it (FFmpeg, qpdf).
    ExternalTool,
}

/// One format family's compressor.
pub trait CodecPlugin: Send + Sync {
    /// Stable id, lowercase (`png`, `jpeg`, `pdf`, `mp4`).
    fn id(&self) -> &'static str;
    fn group_id(&self) -> &'static str;
    /// 0 = no match, 1..=255 = confidence. Receives at most 4 KiB.
    fn sniff(&self, header: &[u8]) -> u8;
    /// Require a matching extension for formats without a distinctive byte signature.
    fn requires_extension(&self) -> bool {
        false
    }
    fn config_schema(&self) -> &'static [ParamDef];
    /// True when native C/C++ code touches untrusted input.
    fn requires_sandbox(&self) -> bool {
        self.sandbox_host() != SandboxHost::InProcess
    }
    fn compress(
        &self,
        input: &InputSource,
        config: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError>;

    /// Short uppercase name for chips and labels (`PNG`, `MP4`).
    fn display_name(&self) -> &'static str {
        self.id()
    }
    /// Lowercase extensions without dots; the first is the default.
    fn extensions(&self) -> &'static [&'static str] {
        &[]
    }
    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::InProcess
    }
    /// False when this build does not contain the engine (e.g. the CLI binary for a worker
    /// codec). The core then routes to the worker named by `sandbox_host`.
    fn engine_available(&self) -> bool {
        true
    }
    /// True when the codec solves `max_size` itself from `__target_bytes` (video, audio).
    fn handles_target_size(&self) -> bool {
        false
    }
    /// True when the codec reads `__quality`/`__scale` so the generic solver can drive it.
    fn supports_quality_search(&self) -> bool {
        false
    }
}
