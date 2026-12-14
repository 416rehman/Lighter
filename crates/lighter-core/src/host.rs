//! `HostServices` for codecs: embedded media routed back through the
//! registry, bundled tools run in the sandbox, per-job scratch directories and the hardware
//! video semaphore.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use lighter_plugin_sdk::common::{MAX_SIZE, OUTPUT, reserved};
use lighter_plugin_sdk::host::{
    EmbeddedRequest, EmbeddedResult, HostServices, HwVideoPermit, ToolInvocation, ToolOutput,
};
use lighter_plugin_sdk::{CodecError, InputSource, OutputData, ParamValue, ProgressSink};

use crate::output;
use crate::pipeline::{self, Services};

/// Containers inside containers inside containers stop here (zip bombs of nested documents).
pub const MAX_EMBED_DEPTH: u32 = 4;
/// A scratch directory without a lock file is only abandoned once it is this old: another
/// process may have created it a moment ago and not yet taken its lock.
const LOCKLESS_GRACE: Duration = Duration::from_secs(60);

thread_local! {
    static JOB_DIRS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static EMBED_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// This process's scratch area: `<cache>/scratch/<pid>-<uuid>/`, removed on drop. A lock file
/// marks it as live so other processes clean up only abandoned ones.
#[derive(Debug)]
pub struct ScratchRoot {
    dir: PathBuf,
    counter: AtomicU64,
    _lock: Option<fs::File>,
}

impl ScratchRoot {
    /// Creates the process directory under `parent` and removes abandoned siblings.
    pub fn create(parent: &Path) -> std::io::Result<ScratchRoot> {
        fs::create_dir_all(parent)?;
        clean_abandoned(parent);
        let dir = parent.join(format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
        fs::create_dir(&dir)?;
        let lock = fs::File::create(dir.join(".lock")).ok().filter(|f| f.try_lock().is_ok());
        Ok(ScratchRoot { dir, counter: AtomicU64::new(0), _lock: lock })
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    fn fresh(&self, parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
        loop {
            let n = self.counter.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("{prefix}{n}"));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// A scratch directory for one job; it and everything in it is removed when the guard drops.
    /// While the guard lives, `scratch_dir()` calls on this thread return subdirectories of it.
    pub fn job(&self) -> std::io::Result<JobScratch> {
        let dir = self.fresh(&self.dir, "job-")?;
        JOB_DIRS.with(|d| d.borrow_mut().push(dir.clone()));
        Ok(JobScratch { dir })
    }

    fn scratch_dir(&self) -> PathBuf {
        let (parent, prefix) = match JOB_DIRS.with(|d| d.borrow().last().cloned()) {
            Some(job) => (job, "s"),
            None => (self.dir.clone(), "misc-"),
        };
        self.fresh(&parent, prefix).unwrap_or_else(|e| {
            // The caller's own writes into it will fail and report the cause.
            tracing::warn!(dir = %parent.display(), error = %e, "cannot create scratch directory");
            parent
        })
    }
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        self._lock.take();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn clean_abandoned(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() {
            continue;
        }
        let abandoned = match fs::OpenOptions::new().write(true).open(path.join(".lock")) {
            Ok(f) => f.try_lock().is_ok(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > LOCKLESS_GRACE),
            Err(_) => false,
        };
        if abandoned {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// One job's scratch directory (see [`ScratchRoot::job`]).
#[derive(Debug)]
pub struct JobScratch {
    dir: PathBuf,
}

impl JobScratch {
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for JobScratch {
    fn drop(&mut self) {
        JOB_DIRS.with(|d| {
            let mut d = d.borrow_mut();
            if let Some(pos) = d.iter().rposition(|p| *p == self.dir) {
                d.remove(pos);
            }
        });
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The host installed into the SDK at engine startup.
pub struct CoreHost {
    services: Arc<Services>,
}

impl CoreHost {
    pub(crate) fn new(services: Arc<Services>) -> CoreHost {
        CoreHost { services }
    }
}

struct DepthGuard;

impl DepthGuard {
    fn enter() -> Option<DepthGuard> {
        EMBED_DEPTH.with(|d| {
            if d.get() >= MAX_EMBED_DEPTH {
                return None;
            }
            d.set(d.get() + 1);
            Some(DepthGuard)
        })
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        EMBED_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Passes cancellation and logs through to the container's sink; the embedded item's own
/// progress and previews would make the container's progress jump around, so they stop here.
struct EmbeddedSink<'a>(&'a dyn ProgressSink);

impl ProgressSink for EmbeddedSink<'_> {
    fn progress(&self, _percent: u8) {}

    fn log(&self, message: &str) {
        self.0.log(message);
    }

    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    fn is_paused(&self) -> bool {
        self.0.is_paused()
    }

    fn pause_epoch(&self) -> u64 {
        self.0.pause_epoch()
    }

    fn wait_if_paused(&self) {
        self.0.wait_if_paused();
    }
}

/// Keys the container's configuration may not pass on: the container decides size and placement,
/// nobody sees an embedded item's preview, and the embedding hints come from the request alone.
const NOT_PASSED_ON: [&str; 8] = [
    MAX_SIZE.key,
    OUTPUT.key,
    reserved::TARGET_BYTES,
    reserved::SCALE,
    reserved::PREVIEW_PX,
    reserved::MAX_WIDTH,
    reserved::MAX_HEIGHT,
    reserved::KEEP_ORIENTATION,
];

/// Lowercase ASCII letters and digits only, so `"JPEG"`, `"jpeg"` and `"Jpeg "` compare equal.
fn normalize(name: &str) -> String {
    name.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect()
}

/// One spelling per format for the few with several common extensions.
fn canonical_format(name: &str) -> String {
    let n = normalize(name);
    match n.as_str() {
        "jpg" | "jpe" | "jfif" => "jpeg".to_owned(),
        "tif" => "tiff".to_owned(),
        _ => n,
    }
}

/// True when a file with `extension` (`jpg`, `tar.zst`) is in the format named `format`
/// (`"JPEG"`, `"zst"`).
fn is_format(extension: &str, format: &str) -> bool {
    let wanted = canonical_format(format);
    let last = extension.rsplit('.').next().unwrap_or(extension);
    !wanted.is_empty() && (canonical_format(extension) == wanted || canonical_format(last) == wanted)
}

/// What the request asks of the `format` parameter.
enum FormatRequest<'a> {
    Keep,
    Any,
    /// Convert to this option of the codec's `format` parameter.
    To(&'a str),
}

impl<'a> FormatRequest<'a> {
    fn of(request: &EmbeddedRequest<'a>) -> Self {
        match request.target_format.map(normalize).as_deref() {
            None | Some("") => {
                if request.allow_format_change {
                    FormatRequest::Any
                } else {
                    FormatRequest::Keep
                }
            }
            Some("keep") => FormatRequest::Keep,
            Some("auto") => FormatRequest::Any,
            Some(_) => FormatRequest::To(request.target_format.unwrap_or_default()),
        }
    }
}

impl HostServices for CoreHost {
    fn compress_embedded(
        &self,
        request: EmbeddedRequest<'_>,
        sink: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError> {
        if request.data.is_empty() {
            return Ok(None);
        }
        let Some(_depth) = DepthGuard::enter() else { return Ok(None) };
        let header = &request.data[..request.data.len().min(lighter_plugin_sdk::SNIFF_LEN)];
        let Some(codec) = self.services.registry.sniff(header, request.name_hint) else { return Ok(None) };
        let mut config = request.config.clone();
        for key in NOT_PASSED_ON {
            config.remove(key);
        }
        if let Some((w, h)) = request.max_dimensions {
            config.set(reserved::MAX_WIDTH, ParamValue::Number(f64::from(w.max(1))));
            config.set(reserved::MAX_HEIGHT, ParamValue::Number(f64::from(h.max(1))));
        }
        if request.preserve_orientation_tag {
            config.set(reserved::KEEP_ORIENTATION, ParamValue::Bool(true));
        }
        let format_request = FormatRequest::of(&request);
        // `format` may be the codec's own parameter or its group's (images).
        let group_schema = self.services.registry.group(codec.group).map_or(&[][..], |g| g.schema);
        let format_options = codec.plugin.config_schema().iter().chain(group_schema).find_map(|d| match &d.kind {
            lighter_plugin_sdk::ParamKind::Enum { options, .. } if d.key == "format" => Some(*options),
            _ => None,
        });
        let wanted = match &format_request {
            FormatRequest::Keep => format_options.and_then(|o| o.iter().position(|o| normalize(o) == "keep")),
            FormatRequest::Any => None,
            FormatRequest::To(target) => {
                let found =
                    format_options.and_then(|o| o.iter().position(|o| canonical_format(o) == canonical_format(target)));
                if found.is_none() {
                    sink.log(&format!(
                        "{} cannot write {target}; the embedded item was kept",
                        codec.plugin.display_name()
                    ));
                    return Ok(None);
                }
                found
            }
        };
        if let Some(index) = wanted {
            config.set("format", ParamValue::Enum(index as u16));
        }
        let job =
            self.services.scratch.job().map_err(|e| CodecError::Io(format!("cannot create a scratch folder: {e}")))?;
        let name = if request.name_hint.is_empty() { "embedded" } else { request.name_hint };
        let input = InputSource::from_bytes(name, request.data.to_vec(), job.path());
        let outcome = pipeline::compress(&self.services, codec, &input, &config, &EmbeddedSink(sink))?;
        let Some(out) = outcome else { return Ok(None) };
        let file_name = Path::new(name).file_name().unwrap_or(OsStr::new(name));
        let original_ext = output::extension_lowercase(file_name);
        let changed = out.format_changed(&original_ext);
        let acceptable = match &format_request {
            FormatRequest::Keep => !changed,
            FormatRequest::Any => true,
            // Only that format will do: a codec told to convert may fall back to another one
            // (JPEG asked for a picture with transparency), which the container cannot use.
            FormatRequest::To(target) => {
                let written = if changed { out.extension.as_str() } else { original_ext.as_str() };
                is_format(written, target)
            }
        };
        let fits = match (request.max_dimensions, out.output.width, out.output.height) {
            (Some((max_w, max_h)), Some(w), Some(h)) => w <= max_w.max(1) && h <= max_h.max(1),
            _ => true,
        };
        if !acceptable || !fits {
            tracing::debug!(codec = codec.plugin.id(), acceptable, fits, "embedded result does not meet the request");
            pipeline::discard(out.output);
            return Ok(None);
        }
        let extension = match output::output_extension(Some(OsStr::new(&original_ext)), &out.extension) {
            Some(e) => e.to_string_lossy().into_owned(),
            None => String::new(),
        };
        let (width, height, ssimulacra2) = (out.output.width, out.output.height, out.output.ssimulacra2);
        let data = match out.output.data {
            OutputData::Bytes(b) => b,
            OutputData::File(p) => {
                let bytes = fs::read(&p).map_err(|e| CodecError::Io(format!("cannot read embedded result: {e}")))?;
                let _ = fs::remove_file(&p);
                bytes
            }
        };
        Ok(Some(EmbeddedResult { data, extension, codec_id: codec.plugin.id().to_owned(), width, height, ssimulacra2 }))
    }

    fn run_tool(
        &self,
        invocation: &ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        crate::sandbox::run_tool(&self.services.tools, invocation, sink, on_line)
    }

    fn tool_path(&self, tool: &str) -> Option<PathBuf> {
        self.services.tools.path(tool)
    }

    fn scratch_dir(&self) -> PathBuf {
        self.services.scratch.scratch_dir()
    }

    fn acquire_hw_video(&self) -> HwVideoPermit {
        HwVideoPermit::new(Box::new(self.services.hw.acquire()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_dirs_are_scoped_and_cleaned() {
        let t = tempfile::tempdir().unwrap();
        let root = ScratchRoot::create(t.path()).unwrap();
        let job_path;
        {
            let job = root.job().unwrap();
            job_path = job.path().to_path_buf();
            let a = root.scratch_dir();
            let b = root.scratch_dir();
            assert_ne!(a, b);
            assert!(a.starts_with(&job_path) && a.is_dir());
            fs::write(a.join("big.tmp"), b"x").unwrap();
        }
        assert!(!job_path.exists(), "job scratch removed with its contents");
        let misc = root.scratch_dir();
        assert!(misc.starts_with(root.path()));
        let root_path = root.path().to_path_buf();
        drop(root);
        assert!(!root_path.exists());
    }

    #[test]
    fn abandoned_scratch_is_removed_live_is_kept() {
        let t = tempfile::tempdir().unwrap();
        let abandoned = t.path().join("123-dead");
        fs::create_dir_all(&abandoned).unwrap();
        fs::write(abandoned.join(".lock"), b"").unwrap();
        // Another process that has created its folder but not yet its lock.
        let starting = t.path().join("456-starting");
        fs::create_dir_all(&starting).unwrap();
        let live = ScratchRoot::create(t.path()).unwrap();
        assert!(!abandoned.exists());
        assert!(starting.exists(), "a folder without a lock is given time to take one");
        let other = ScratchRoot::create(t.path()).unwrap();
        assert!(live.path().exists(), "a live root survives another process starting");
        drop(other);
    }

    #[test]
    fn formats_match_by_extension_and_spelling() {
        assert!(is_format("jpg", "JPEG") && is_format("jpeg", "jpg") && is_format("tif", "TIFF"));
        assert!(is_format("webp", " WebP ") && is_format("tar.zst", "zst") && is_format("tar.zst", "tar.zst"));
        assert!(!is_format("png", "jpeg") && !is_format("webp", "jpeg") && !is_format("tar.zst", "tar"));
        assert!(!is_format("", "jpeg") && !is_format("png", ""));
    }

    #[test]
    fn embed_depth_is_bounded() {
        let mut guards = Vec::new();
        for _ in 0..MAX_EMBED_DEPTH {
            guards.push(DepthGuard::enter().expect("within limit"));
        }
        assert!(DepthGuard::enter().is_none());
        guards.pop();
        assert!(DepthGuard::enter().is_some());
    }
}
