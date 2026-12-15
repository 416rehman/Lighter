//! One file's compression: dispatch to the codec where its native code may
//! run, the target-size solver when `MAX SIZE` asks for it, and the zero-regression rule.
//!
//! Committing results to disk lives in [`crate::session`], which owns the file's state.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path};
use std::sync::Arc;

use lighter_plugin_sdk::common::reserved;
use lighter_plugin_sdk::{
    CodecError, InputSource, OutputData, OutputMeta, ParamValue, ProgressSink, ResolvedConfig, SandboxHost,
};
use lighter_registry::{CodecInfo, Registry};

use crate::host::ScratchRoot;
use crate::sandbox::{SandboxLimits, WorkerPool};
use crate::scheduler::HwSemaphore;
use crate::solver;
use crate::tools::ToolLocator;

/// What jobs need from the engine.
pub struct Services {
    pub registry: Arc<Registry>,
    pub workers: Arc<WorkerPool>,
    pub tools: Arc<ToolLocator>,
    pub scratch: Arc<ScratchRoot>,
    pub hw: Arc<HwSemaphore>,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services").field("scratch", &self.scratch.path()).finish()
    }
}

/// A result smaller than its input.
#[derive(Debug)]
pub struct Compressed {
    pub output: OutputMeta,
    pub len: u64,
    /// Lowercase, validated; empty when the codec kept the input's format.
    pub extension: String,
}

impl Compressed {
    /// True when the output's format differs from the input's extension `input_ext` (whole, as
    /// `output::split_name` finds it; see `output::format_changed`).
    pub fn format_changed(&self, input_ext: &str) -> bool {
        crate::output::format_changed(input_ext, &self.extension)
    }
}

/// Deletes a result's temp file, if it has one.
pub fn discard(meta: OutputMeta) {
    if let OutputData::File(p) = meta.data {
        let _ = std::fs::remove_file(p);
    }
}

/// An output extension is used in a file name, so only short dot-separated ASCII alphanumerics
/// pass (`webp`, `tar.zst`).
pub fn valid_extension(ext: &str) -> bool {
    (1..=16).contains(&ext.len())
        && ext.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

/// True when `path` lies inside `root` without climbing out through `..`.
fn is_inside(root: &Path, path: &Path) -> bool {
    path.starts_with(root) && !path.components().any(|c| matches!(c, Component::ParentDir))
}

/// Runs the codec once where it belongs: sandboxed workers for C/C++ engines, in-process (under
/// `catch_unwind`) for memory-safe and tool-orchestrating codecs.
///
/// A result written to a file must lie in Lighter's scratch area: everything downstream moves or
/// deletes that file, which must never be the user's input or anything else of theirs.
pub fn run_codec(
    services: &Services,
    codec: &CodecInfo,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    let meta = run_codec_unchecked(services, codec, input, config, sink)?;
    if let OutputData::File(p) = &meta.data
        && !is_inside(services.scratch.path(), p)
    {
        tracing::error!(codec = codec.plugin.id(), path = %p.display(), "codec result outside the scratch area");
        return Err(CodecError::Other(format!(
            "the {} encoder put its result outside Lighter's scratch folder; it was not used",
            codec.plugin.display_name()
        )));
    }
    Ok(meta)
}

fn run_codec_unchecked(
    services: &Services,
    codec: &CodecInfo,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    if sink.is_paused() {
        sink.wait_if_paused();
        if sink.is_cancelled() {
            return Err(CodecError::Cancelled);
        }
    }
    let plugin = &codec.plugin;
    match plugin.sandbox_host() {
        host @ (SandboxHost::Worker | SandboxHost::WorkerGpl) => {
            let mut limits = SandboxLimits::for_input(input.len());
            // A long video encode legitimately runs for hours; only a stalled one is killed.
            if plugin.group_id() == "video" {
                limits = SandboxLimits::streaming(limits.memory_bytes);
            }
            services.workers.run(host, plugin.id(), input, config, sink, &limits)
        }
        SandboxHost::InProcess | SandboxHost::ExternalTool => {
            if !plugin.engine_available() {
                return Err(CodecError::EngineUnavailable(format!(
                    "{} support is not part of this build",
                    plugin.display_name()
                )));
            }
            match catch_unwind(AssertUnwindSafe(|| plugin.compress(input, config, sink))) {
                Ok(result) => result,
                Err(payload) => {
                    let msg = panic_message(payload.as_ref());
                    tracing::error!(codec = plugin.id(), panic = %msg, "codec panicked");
                    Err(CodecError::Other(format!(
                        "the {} encoder crashed ({msg}); the file was left unchanged",
                        plugin.display_name()
                    )))
                }
            }
        }
    }
}

fn measure(meta: &OutputMeta) -> Result<u64, CodecError> {
    meta.len().map_err(|e| CodecError::Io(format!("cannot read the encoder's output: {e}")))
}

/// A worker cannot unilaterally relax the smaller-output rule. The user must have
/// enabled an edit in the matching built-in codec, and the codec must have applied it.
fn edit_requested(group: &str, codec: &str, config: &ResolvedConfig, format_changed: bool) -> bool {
    let trimmed = || {
        ["trim_start", "trim_end"]
            .iter()
            .any(|key| matches!(config.get(key), Some(ParamValue::Number(seconds)) if seconds > 0.0))
    };
    let format = config.get("format");
    match group {
        "images" => {
            matches!(config.get("resize"), Some(ParamValue::Enum(1..=3)))
                || (format_changed && matches!(format, Some(ParamValue::Enum(2..=8))))
                || (codec == "gif" && trimmed())
        }
        "audio" => trimmed() || (format_changed && matches!(format, Some(ParamValue::Enum(2..=6)))),
        "video" => {
            trimmed()
                || matches!(config.get("resize"), Some(ParamValue::Enum(1..=3)))
                || (format_changed && matches!(config.get("video_format"), Some(ParamValue::Enum(1..=9))))
                || matches!(config.get("audio"), Some(ParamValue::Enum(4)))
        }
        "misc" => format_changed && matches!(format, Some(ParamValue::Enum(2..=4))),
        _ => false,
    }
}

/// Compresses `input`, keeping smaller outputs and deliberate content edits.
pub fn compress(
    services: &Services,
    codec: &CodecInfo,
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<Option<Compressed>, CodecError> {
    let in_len = input.len();
    if in_len == 0 {
        return Ok(None);
    }
    let plugin = &codec.plugin;
    // Resolve a relative budget before dispatch. The same session setting can
    // therefore feed differently sized inputs, including sandboxed encoders.
    let effective;
    let config = if matches!(config.get("max_size"), Some(ParamValue::Number(_))) {
        effective = config.clone().with("max_size", ParamValue::ByteSize(config.max_size_for(in_len)));
        &effective
    } else {
        config
    };
    // A conversion can be larger than the input. In particular, a rendered PDF
    // page may fit as a temporary PNG but exceed the user's limit as a JPEG.
    let budget = config.max_size().filter(|&target| {
        in_len > target || (!codec.external && edit_requested(plugin.group_id(), plugin.id(), config, true))
    });
    let run = || match budget {
        Some(target) if plugin.handles_target_size() => {
            let cfg = config.clone().with(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(target)));
            let mut meta = run_codec(services, codec, input, &cfg, sink)?;
            let len = measure(&meta)?;
            if len > target && !meta.notes.iter().any(|n| n == solver::NOTE_UNREACHABLE) {
                meta.notes.push(solver::NOTE_UNREACHABLE.to_owned());
            }
            Ok((meta, len))
        }
        Some(target) => {
            let outcome =
                solver::solve(target, config, plugin.supports_quality_search(), &|| sink.is_cancelled(), &mut |cfg| {
                    run_codec(services, codec, input, cfg, sink)
                })?;
            Ok((outcome.output, outcome.len))
        }
        _ => {
            let meta = run_codec(services, codec, input, config, sink)?;
            let len = measure(&meta)?;
            Ok((meta, len))
        }
    };
    let (output, len) = match run() {
        Ok(result) => result,
        // Whatever a codec reports once its job is cancelled (a stopped tool's exit code, a closed
        // pipe), the file was cancelled, not failed.
        Err(_) if sink.is_cancelled() => return Err(CodecError::Cancelled),
        // The codec found nothing to gain without writing a copy: the same as a larger output.
        Err(CodecError::AlreadyOptimal(why)) => {
            tracing::debug!(codec = plugin.id(), reason = %why, "already optimal");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if sink.is_cancelled() {
        discard(output);
        return Err(CodecError::Cancelled);
    }
    if len == 0 {
        discard(output);
        return Err(CodecError::Other(format!("the {} encoder produced an empty file", plugin.display_name())));
    }
    let extension = output.extension.trim_start_matches('.').to_ascii_lowercase();
    if !extension.is_empty() && !valid_extension(&extension) {
        discard(output);
        return Err(CodecError::Other(format!(
            "the {} encoder reported an invalid file extension",
            plugin.display_name()
        )));
    }
    let format_changed = crate::output::format_changed(&input.extension(), &extension);
    let edited =
        output.transformed && !codec.external && edit_requested(plugin.group_id(), plugin.id(), config, format_changed);
    if len >= in_len && !edited {
        discard(output);
        return Ok(None);
    }
    Ok(Some(Compressed { output, len, extension }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_are_opt_in_and_specific_to_the_codec_group() {
        let off = ResolvedConfig::new().with("resize", ParamValue::Enum(0)).with("trim_start", ParamValue::Number(0.0));
        let requested = |group, config: &ResolvedConfig| edit_requested(group, "", config, true);
        let same_format = |group, config: &ResolvedConfig| edit_requested(group, "", config, false);
        assert!(!requested("images", &off));
        assert!(!requested("audio", &off));
        let crop = off.clone().with("resize", ParamValue::Enum(3));
        assert!(requested("images", &crop));
        assert!(same_format("video", &crop));
        assert!(!requested("audio", &crop));
        let trim = off.with("trim_end", ParamValue::Number(1.0));
        assert!(requested("audio", &trim) && requested("video", &trim));
        assert!(edit_requested("images", "gif", &trim, true));
        assert!(!edit_requested("images", "png", &trim, true));
        for (group, last) in [("images", 8), ("audio", 6), ("misc", 4)] {
            for choice in 0..=last + 1 {
                let config = ResolvedConfig::new().with("format", ParamValue::Enum(choice));
                assert_eq!(requested(group, &config), (2..=last).contains(&choice));
                assert!(!same_format(group, &config));
                assert!(!requested("video", &config));
            }
        }
        for (key, choice) in [("video_format", 5), ("video_format", 9), ("audio", 4)] {
            let config = ResolvedConfig::new().with(key, ParamValue::Enum(choice));
            assert!(requested("video", &config));
            assert!(!requested("audio", &config));
        }
        let same_mp4 = ResolvedConfig::new().with("video_format", ParamValue::Enum(1));
        assert!(!same_format("video", &same_mp4));
    }

    #[test]
    fn larger_outputs_require_an_edit_and_still_respect_the_destination_budget() {
        use lighter_plugin_sdk::{CodecPlugin, ParamDef, SandboxHost};
        use tempfile::tempdir;

        #[derive(Debug)]
        struct BloatingStub;

        impl CodecPlugin for BloatingStub {
            fn id(&self) -> &'static str {
                "png"
            }
            fn group_id(&self) -> &'static str {
                "images"
            }
            fn sniff(&self, _: &[u8]) -> u8 {
                100
            }
            fn config_schema(&self) -> &'static [ParamDef] {
                &[]
            }
            fn supports_quality_search(&self) -> bool {
                true
            }
            fn compress(
                &self,
                input: &InputSource,
                config: &ResolvedConfig,
                _: &dyn ProgressSink,
            ) -> Result<OutputMeta, CodecError> {
                let ext = if config.get("format") == Some(ParamValue::Enum(5)) { "jpg" } else { "png" };
                let len = if config.quality_override().is_some() { 42 } else { input.len() as usize + 64 };
                let mut meta = OutputMeta::bytes(vec![0u8; len], ext);
                meta.transformed = true;
                Ok(meta)
            }
        }

        let dir = tempdir().unwrap();
        let src_path = dir.path().join("photo.png");
        std::fs::write(&src_path, [1u8; 32]).unwrap();
        let input = InputSource::from_path(&src_path, dir.path()).unwrap();
        let registry = Arc::new(Registry::builtin());
        let tools = Arc::new(ToolLocator::discover());
        let scratch = Arc::new(ScratchRoot::create(dir.path()).unwrap());
        let services = Services {
            workers: Arc::new(WorkerPool::new(Arc::clone(&tools), 1)),
            registry,
            tools,
            scratch,
            hw: HwSemaphore::new(1),
        };
        let codec = CodecInfo { index: 0, group: 0, plugin: Arc::new(BloatingStub), external: false };
        assert_eq!(codec.plugin.sandbox_host(), SandboxHost::InProcess);
        let cfg = ResolvedConfig::new().with("format", ParamValue::Enum(6));
        let sink = lighter_plugin_sdk::NullSink;
        assert!(compress(&services, &codec, &input, &cfg, &sink).unwrap().is_none());

        // 32 input bytes → 96 at the preset quality → 42 with a target of 50.
        let cfg = cfg.with("format", ParamValue::Enum(5)).with("max_size", ParamValue::ByteSize(Some(50)));
        let result = compress(&services, &codec, &input, &cfg, &sink).unwrap().unwrap();
        assert_eq!(result.extension, "jpg");
        assert_eq!(result.len, 42);
        assert!(result.output.notes.is_empty());
    }

    #[test]
    fn extensions_are_validated() {
        for ok in ["png", "webp", "mp4", "7z", "JPEG", "tar.zst", "tar.gz"] {
            assert!(valid_extension(ok), "{ok}");
        }
        for bad in ["", "../x", "a/b", "p ng", ".gz", "tar.", "tar..gz", "averyveryverylongextension", "é"] {
            assert!(!valid_extension(bad), "{bad}");
        }
    }

    #[test]
    fn format_change_detection() {
        let c = Compressed { output: OutputMeta::bytes(vec![1], "webp"), len: 1, extension: "webp".into() };
        assert!(c.format_changed("png"));
        assert!(!c.format_changed("WEBP"));
        let same = Compressed { output: OutputMeta::bytes(vec![1], ""), len: 1, extension: String::new() };
        assert!(!same.format_changed("png"));
        let zst = Compressed { output: OutputMeta::bytes(vec![1], "zst"), len: 1, extension: "zst".into() };
        assert!(zst.format_changed("tar.gz") && !zst.format_changed("tar.zst"));
    }

    #[test]
    fn results_must_stay_in_the_scratch_area() {
        let root = Path::new("/cache/scratch/1-abc");
        assert!(is_inside(root, &root.join("job-3/out.png")));
        assert!(!is_inside(root, Path::new("/home/me/photo.png")));
        assert!(!is_inside(root, &root.join("job-3/../../../../home/me/photo.png")));
        assert!(!is_inside(root, Path::new("/cache/scratch/1-abcd/out.png")), "component-wise, not textual");
    }

    #[test]
    fn panic_payloads_become_messages() {
        let p = catch_unwind(|| panic!("boom {}", 1)).unwrap_err();
        assert_eq!(panic_message(p.as_ref()), "boom 1");
        let p = catch_unwind(|| std::panic::panic_any(7u8)).unwrap_err();
        assert_eq!(panic_message(p.as_ref()), "unknown panic");
    }
}
