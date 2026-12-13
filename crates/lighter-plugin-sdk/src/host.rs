//! Services the host process (`lighter-core`) offers to codecs: routing embedded media through
//! the registry, running bundled tools inside the sandbox, and the hardware-video semaphore.
//!
//! `lighter-core` installs the real implementation at startup with [`install_host`], and while
//! it runs a codec it also scopes that engine's services to the job's thread ([`with_host`]), so
//! several engines in one process (tests, servers) each route their codecs' calls to their own
//! services. Without either (unit tests of a codec crate) [`host`] returns [`NoHost`], which
//! keeps embedded media unchanged and reports tools as unavailable.

use std::any::Any;
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::config::ResolvedConfig;
use crate::error::CodecError;
use crate::progress::ProgressSink;

/// Bytes embedded in a container (an image inside a PDF or DOCX, a file inside a ZIP), for
/// [`HostServices::compress_embedded`].
///
/// Build it with struct update syntax so fields added later keep your code compiling:
/// `EmbeddedRequest { data, name_hint, config, ..Default::default() }`.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedRequest<'a> {
    pub data: &'a [u8],
    /// File name or extension hint (`image1.png`, `media/clip.mp4`). It breaks ties when the
    /// content could be several formats, and the result keeps its extension when the format
    /// does not change.
    pub name_hint: &'a str,
    /// The container's configuration, so the embedded item gets the same intensity, metadata and
    /// quality settings. The host adapts it before the embedded codec sees it: `max_size`,
    /// `output`, `__target_bytes`, `__scale` and `__preview_px` are dropped (the container decides
    /// size and placement, and nobody sees an embedded item's preview); `__threads` and every
    /// other key are kept; `format` is set from `allow_format_change` and `target_format`; and
    /// `__max_width`/`__max_height`/`__keep_orientation` are set from `max_dimensions` and
    /// `preserve_orientation_tag` (absent when not requested, whatever `config` held).
    pub config: &'a ResolvedConfig,
    /// Containers reference media by name, so they normally forbid format changes: the codec's
    /// (or its group's) `format` is forced to `Keep`, and a result in another format is dropped.
    pub allow_format_change: bool,
    /// Convert to this format: an option of the routed codec's (or its group's) `format`
    /// parameter, matched like CLI values (`"jpeg"`, `"webp"`; case and punctuation ignored).
    /// The result is used only when it is in that format. Takes precedence over
    /// `allow_format_change`. When the codec offers no such format the host returns `Ok(None)`
    /// and logs why.
    pub target_format: Option<&'a str>,
    /// Fit the result inside `width × height` pixels, aspect ratio kept, never upscaled. Codecs
    /// that resample (images) honour it; check [`EmbeddedResult::width`]/`height` for what was
    /// produced. Lets a container shrink a picture of any format through the images codec.
    pub max_dimensions: Option<(u32, u32)>,
    /// Keep the EXIF orientation tag and the pixels in stored order instead of rotating them
    /// upright. Office and ODF renderers apply the tag themselves, and rotating would swap the
    /// stored width and height, which the container's layout refers to.
    pub preserve_orientation_tag: bool,
}

/// An empty request: no bytes (which the host answers with `Ok(None)`), an empty configuration,
/// the format kept, no size bound. Meant for `..Default::default()`.
impl Default for EmbeddedRequest<'_> {
    fn default() -> Self {
        static EMPTY: ResolvedConfig = ResolvedConfig::empty();
        Self {
            data: &[],
            name_hint: "",
            config: &EMPTY,
            allow_format_change: false,
            target_format: None,
            max_dimensions: None,
            preserve_orientation_tag: false,
        }
    }
}

/// A smaller replacement for embedded bytes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmbeddedResult {
    pub data: Vec<u8>,
    /// Lowercase extension of `data`, without the leading dot: the name hint's when the format
    /// was kept, otherwise the new format's (`jpg`).
    pub extension: String,
    pub codec_id: String,
    /// Pixel size of the result when the codec reports one (images).
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// SSIMULACRA2 of the result against the input for lossy image output; 100 for lossless.
    pub ssimulacra2: Option<f32>,
}

/// How a tool reports progress on stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProgress {
    /// The codec reports progress itself (from `on_line`, or not at all).
    None,
    /// FFmpeg `-progress pipe:1` `key=value` lines; `total_us` is the media duration. The host
    /// parses them and calls `sink.progress` itself: 0-99 from `out_time_us` against
    /// `total_us`, 100 only at `progress=end`. The lines still reach `on_line` and
    /// [`ToolOutput::stdout`].
    Ffmpeg { total_us: u64 },
}

/// A bundled executable run inside the OS sandbox ([`HostServices::run_tool`]).
#[derive(Debug, Clone)]
pub struct ToolInvocation {
    /// Tool name without extension: `ffmpeg`, `ffprobe`, `qpdf`.
    pub tool: String,
    pub args: Vec<OsString>,
    /// Files the tool may read (enforced on Linux and macOS; Windows tools keep the user's read
    /// access).
    pub read_paths: Vec<PathBuf>,
    /// Directories the tool may write into. The first is its working directory and temp folder.
    pub write_dirs: Vec<PathBuf>,
    /// Memory cap; `None` means 2 GiB. What is measured differs by platform, so leave headroom:
    /// Windows caps committed memory (Job Object); Linux caps address space (`RLIMIT_AS`, which
    /// counts reservations such as thread stacks and allocator arenas); macOS samples resident
    /// memory every 50 ms. With `hardware_access`, Linux samples resident memory too, because GPU
    /// drivers reserve far more address space than they use. Exceeding it kills the tool.
    pub memory_limit: Option<u64>,
    /// Kill the tool once it has gone this long without writing a byte to stdout or stderr and
    /// without taking a byte of `stdin`, counted from the start. Any output resets it, so a tool
    /// that reports regularly (FFmpeg with `-progress pipe:1` writes a block about every 0.5 s)
    /// never stalls however long it runs. Default 60 s.
    pub stall_timeout: Duration,
    /// Hard wall-clock limit from the start; `None` means none (the stall timeout still applies).
    pub total_timeout: Option<Duration>,
    /// Bytes written to the tool's standard input, which is then closed. `None`: stdin is at end
    /// of file from the start. A tool may stop reading early; that is not an error.
    pub stdin: Option<Vec<u8>>,
    pub progress: ToolProgress,
    /// Needs GPU/media driver access (hardware video encoders). The sandbox keeps the devices
    /// reachable; see `memory_limit` for how memory is enforced then.
    pub hardware_access: bool,
}

impl ToolInvocation {
    pub fn new(tool: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            args: Vec::new(),
            read_paths: Vec::new(),
            write_dirs: Vec::new(),
            memory_limit: None,
            stall_timeout: Duration::from_secs(60),
            total_timeout: None,
            stdin: None,
            progress: ToolProgress::None,
            hardware_access: false,
        }
    }

    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }
}

/// What a tool produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOutput {
    /// The tool's exit code. On Unix a tool killed by a signal it did not get from Lighter
    /// reports `128 + signal`; on Windows crash codes are NTSTATUS values (`0xC0000005`).
    pub exit_code: i32,
    /// Everything the tool wrote to stdout (also when `on_line` was given), at most 256 MiB.
    pub stdout: Vec<u8>,
    /// The last 4 MiB the tool wrote to stderr.
    pub stderr: Vec<u8>,
}

/// Holds one hardware video encoder slot until dropped.
pub struct HwVideoPermit {
    /// Released when the permit drops; never read.
    _slot: Option<Box<dyn Any + Send>>,
}

impl HwVideoPermit {
    pub fn new(inner: Box<dyn Any + Send>) -> Self {
        Self { _slot: Some(inner) }
    }

    pub fn unlimited() -> Self {
        Self { _slot: None }
    }
}

impl std::fmt::Debug for HwVideoPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HwVideoPermit")
    }
}

/// Services provided by the host process.
pub trait HostServices: Send + Sync {
    /// Compress embedded bytes with whichever codec sniffs them, through the sandbox when that
    /// codec requires it. The result is always smaller than `request.data` and honours the
    /// request's format, size and orientation constraints. `Ok(None)` when nothing smaller was
    /// produced, no codec applies, or the routed codec cannot meet `target_format`.
    /// `Err(Cancelled)` when `sink` is cancelled; other errors of the embedded codec come back
    /// as they are, and the container decides whether to keep the original bytes instead.
    fn compress_embedded(
        &self,
        request: EmbeddedRequest<'_>,
        sink: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError>;

    /// Runs a bundled tool in the sandbox and waits for it.
    ///
    /// - **Output**: `on_line` receives each stdout line as it arrives, on the calling thread,
    ///   without its line ending (`\n` or `\r\n`) and with invalid UTF-8 replaced. Stdout is
    ///   collected into [`ToolOutput::stdout`] as well; a panic in `on_line` kills the tool and
    ///   propagates.
    /// - **Exit**: every exit the tool chose itself, zero or not, is `Ok` with
    ///   [`ToolOutput::exit_code`]; the codec decides what a non-zero code means.
    /// - **Cancellation**: `sink.is_cancelled()` is checked before the tool starts, every 50 ms
    ///   while it runs, and once more after it ends. As soon as it is true the tool is killed and
    ///   the call returns `Err(CodecError::Cancelled)`, even when the tool had already finished.
    /// - **Limits**: [`ToolInvocation::stall_timeout`], `total_timeout` and `memory_limit` kill
    ///   the tool and return `Err(CodecError::LimitExceeded)` naming the limit. Stdout beyond
    ///   256 MiB does too.
    /// - **Other errors**: `EngineUnavailable` when the tool is not bundled (or no host is
    ///   installed), `Tool` when it could not be started or watched.
    fn run_tool(
        &self,
        invocation: &ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError>;

    /// Absolute path of a bundled tool, if present.
    fn tool_path(&self, tool: &str) -> Option<PathBuf>;

    /// A fresh private scratch directory, removed by the host when the job ends.
    fn scratch_dir(&self) -> PathBuf;

    /// Block until a hardware video encoder slot is free.
    fn acquire_hw_video(&self) -> HwVideoPermit;
}

/// Host used when none is installed.
#[derive(Debug, Default)]
pub struct NoHost;

impl HostServices for NoHost {
    fn compress_embedded(
        &self,
        _: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError> {
        Ok(None)
    }

    fn run_tool(
        &self,
        invocation: &ToolInvocation,
        _: &dyn ProgressSink,
        _: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        Err(CodecError::EngineUnavailable(format!("{} is not available: no host services installed", invocation.tool)))
    }

    fn tool_path(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn scratch_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> HwVideoPermit {
        HwVideoPermit::unlimited()
    }
}

static HOST: OnceLock<Arc<dyn HostServices>> = OnceLock::new();
/// Makes "check, then install" one step, so the loser of a race gets its host back.
static INSTALL: Mutex<()> = Mutex::new(());
static NO_HOST: OnceLock<Arc<dyn HostServices>> = OnceLock::new();

thread_local! {
    /// Hosts scoped to this thread by [`with_host`], innermost last.
    static SCOPED: RefCell<Vec<Arc<dyn HostServices>>> = const { RefCell::new(Vec::new()) };
}

/// Installs the process-wide host. The first one stays; a later call gets its value back.
pub fn install_host(host: Box<dyn HostServices>) -> Result<(), Box<dyn HostServices>> {
    let _install = INSTALL.lock().unwrap_or_else(|e| e.into_inner());
    if HOST.get().is_some() {
        return Err(host);
    }
    let _ = HOST.set(Arc::from(host));
    Ok(())
}

/// Runs `f` with `host` as [`host`] on this thread (scopes nest; the outer one returns when `f`
/// ends, also by panic). The core wraps every codec call in it, so a codec reaches the services
/// of the engine that runs it. Work a codec moves to other threads (its own, or a thread pool's)
/// sees whatever those threads see, normally the process-wide host; with one engine per process,
/// as in the apps, that is the same engine.
pub fn with_host<R>(host: Arc<dyn HostServices>, f: impl FnOnce() -> R) -> R {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            let _ = SCOPED.try_with(|s| s.borrow_mut().pop());
        }
    }
    SCOPED.with(|s| s.borrow_mut().push(host));
    let _pop = Pop;
    f()
}

/// The host scoped to this thread ([`with_host`]), else the installed one, else [`NoHost`].
pub fn host() -> Arc<dyn HostServices> {
    if let Ok(Some(scoped)) = SCOPED.try_with(|s| s.borrow().last().cloned()) {
        return scoped;
    }
    match HOST.get() {
        Some(h) => Arc::clone(h),
        None => Arc::clone(NO_HOST.get_or_init(|| Arc::new(NoHost))),
    }
}

/// True when [`host`] returns real services on this thread: one is installed or scoped.
pub fn host_installed() -> bool {
    HOST.get().is_some() || SCOPED.try_with(|s| !s.borrow().is_empty()).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::NullSink;

    struct Named(&'static str);

    impl HostServices for Named {
        fn compress_embedded(
            &self,
            _: EmbeddedRequest<'_>,
            _: &dyn ProgressSink,
        ) -> Result<Option<EmbeddedResult>, CodecError> {
            Ok(None)
        }
        fn run_tool(
            &self,
            _: &ToolInvocation,
            _: &dyn ProgressSink,
            _: Option<&(dyn Fn(&str) + Sync)>,
        ) -> Result<ToolOutput, CodecError> {
            Ok(ToolOutput { exit_code: 0, stdout: self.0.as_bytes().to_vec(), stderr: Vec::new() })
        }
        fn tool_path(&self, _: &str) -> Option<PathBuf> {
            None
        }
        fn scratch_dir(&self) -> PathBuf {
            PathBuf::from(self.0)
        }
        fn acquire_hw_video(&self) -> HwVideoPermit {
            HwVideoPermit::unlimited()
        }
    }

    fn name() -> String {
        host().scratch_dir().to_string_lossy().into_owned()
    }

    #[test]
    fn scoped_hosts_nest_and_unwind() {
        // Run on a fresh thread: other tests may install a process-wide host.
        std::thread::spawn(|| {
            let outer: Arc<dyn HostServices> = Arc::new(Named("outer"));
            let inner: Arc<dyn HostServices> = Arc::new(Named("inner"));
            with_host(Arc::clone(&outer), || {
                assert!(host_installed());
                assert_eq!(name(), "outer");
                with_host(Arc::clone(&inner), || assert_eq!(name(), "inner"));
                assert_eq!(name(), "outer");
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    with_host(Arc::clone(&inner), || panic!("codec panicked"))
                }));
                assert!(caught.is_err());
                assert_eq!(name(), "outer", "a panic leaves the scope");
                let out = host().run_tool(&ToolInvocation::new("x"), &NullSink, None).unwrap();
                assert_eq!(out.stdout, b"outer");
            });
            let elsewhere = std::thread::spawn(name);
            assert_ne!(elsewhere.join().unwrap(), "outer", "scopes are per thread");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn default_request_is_empty_and_keeps_the_format() {
        let r = EmbeddedRequest::default();
        assert!(r.data.is_empty() && r.config.is_empty());
        assert!(!r.allow_format_change && !r.preserve_orientation_tag);
        assert_eq!((r.target_format, r.max_dimensions), (None, None));
        let cfg = ResolvedConfig::new();
        let r = EmbeddedRequest { data: b"x", name_hint: "a.png", config: &cfg, ..Default::default() };
        assert_eq!(r.name_hint, "a.png");
    }
}
