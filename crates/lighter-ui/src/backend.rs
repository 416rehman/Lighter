//! The boundary between the slab and the compression engine.
//!
//! The UI owns one `Box<dyn Backend>` on its thread and calls it from the event loop. A backend
//! never blocks: `submit`, `set_override`, `apply`, `undo` and `cancel` enqueue work and return;
//! results come back through [`Backend::poll`] events and [`Backend::drain_cells`]. When new
//! data is ready the backend calls the [`Waker`] it received in [`Backend::connect`], which
//! schedules one frame; with nothing to report the UI renders nothing.
//!
//! `docs/UI_INTERNALS.md` documents the contract in prose; this file is the source of truth.
//!
//! The configuration compartment reads its rows from [`Backend::settings`] and
//! [`Backend::global_tabs`], writes with [`Backend::set_override`] / [`Backend::set_text`] /
//! [`Backend::reset`], offers Apply all and Discard from [`Backend::pending_apply`] and the About row
//! from [`Backend::about`]; it re-reads whenever [`Backend::settings_generation`] moves.

use std::path::PathBuf;
use std::sync::Arc;

pub use lighter_core::cells::{QUEUED_PAUSED, QUEUED_READY, QUEUED_STOPPED};
pub use lighter_core::session::RunState;
pub use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};

use crate::cells::CellMirror;
use crate::platform::transfer::ClipboardContent;

/// Explicit text paths and folders enter the same session as a drop. Copied files,
/// screenshots and documents return their compressed contents to the clipboard.
#[derive(Debug)]
pub enum PasteOutput {
    Paths(Vec<PathBuf>),
    Clipboard(ClipboardContent, String, u64),
}

pub type PasteResult = Result<PasteOutput, String>;
pub type ExportJob = std::sync::mpsc::Receiver<Result<Vec<PathBuf>, String>>;

/// Index of a file in the session; equal to its cell index.
pub type FileIndex = u32;

/// Wakes the UI event loop from any thread. Cheap to clone; coalesces with pending frames.
#[derive(Clone)]
pub struct Waker(Arc<dyn Fn() + Send + Sync>);

impl Waker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Waker {
        Waker(Arc::new(wake))
    }

    pub fn wake(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waker")
    }
}

/// Where a submission came from (the engine may treat a shell batch differently from a drop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitSource {
    Drop,
    Picker,
    CommandLine,
    Clipboard,
}

/// Work handed to the engine.
#[derive(Clone, Debug)]
pub enum Submission {
    /// Files and folders; folders are walked by the engine.
    Paths { paths: Vec<PathBuf>, source: SubmitSource },
    /// In-memory content for a clipboard round trip.
    Bytes { name: String, bytes: Arc<[u8]> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendStatus {
    Connected,
    /// No engine is linked into this build of the UI.
    NotConnected,
}

#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum BackendError {
    #[error("engine not connected")]
    NotConnected,
    #[error("{0}")]
    Rejected(String),
    #[error("nothing to undo")]
    NothingToUndo,
    #[error("nothing to redo")]
    NothingToRedo,
}

/// How a tile draws its surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceKind {
    Image,
    Video,
    Document,
    Audio,
    Other,
}

impl SurfaceKind {
    /// Visual files get previews, the develop effect and the loupe.
    pub fn is_visual(self) -> bool {
        matches!(self, SurfaceKind::Image | SurfaceKind::Video)
    }
}

/// What the UI shows for one file. Refetched only when [`BackendEvent::FileUpdated`] names it.
#[derive(Clone, Debug, PartialEq)]
pub struct FileInfo {
    pub name: String,
    /// Absolute path when the file came from disk (reveal in file manager, drag-out export).
    pub path: Option<PathBuf>,
    pub group: u8,
    pub kind: SurfaceKind,
    pub bytes_in: u64,
    /// Output size once finished (equal to `bytes_in` for AlreadyOptimal).
    pub bytes_out: Option<u64>,
    /// Page width / height for documents (PDF MediaBox, OOXML page size).
    pub page_aspect: Option<f32>,
    /// SSIMULACRA2 of the output when computed.
    pub ssim: Option<f32>,
    pub error: Option<String>,
}

/// An RGBA8 sRGB thumbnail decoded by the codec as part of its own work.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, straight alpha.
    pub rgba: Arc<[u8]>,
}

/// Tile surface data produced by the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceData {
    Image(Preview),
    /// 256 mirrored peak buckets, 0..=255 (audio).
    Waveform(Arc<[u8]>),
}

/// Per-group aggregate for bands and labels.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSummary {
    /// Cell `group_id` (band order).
    pub group: u8,
    pub name: String,
    pub files: u64,
    pub bytes_in: u64,
    /// Sum of outputs of finished files plus inputs of unfinished ones.
    pub bytes_out: u64,
    pub finished: u64,
}

/// Session aggregate for the MICRO_MOSAIC label and the accessibility live region.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Totals {
    pub files: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub finished: u64,
    pub failed: u64,
    /// Files with no codec (not on the canvas).
    pub skipped: u64,
    /// Discovery still walking folders.
    pub discovering: bool,
}

/// Configuration tier a value is read from or written to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Global defaults; `None` is the legacy All scope (hidden in Global UI, kept for cascade fallback).
    Global {
        group: Option<u8>,
    },
    /// The Global Defaults `Output` tab: `[output]` auto-start, file name pattern, folder, and dates.
    Output,
    /// The Global Defaults `Shell` tab: what one click on `Make Lighter` does (`[shell]`).
    Shell,
    /// `[performance]` of the global config: Eco on battery, video encoder slots, workers.
    Performance,
    /// The session compartment over every group (`Ctrl/⌘+A`): the common parameters.
    SessionAll,
    SessionGroup(u8),
    /// A codec chip of the filter row, by codec id (`png`, `pdf`).
    SessionCodec(String),
    File(FileIndex),
    /// Multi-selected files, optionally scoped to one media group tab.
    Selection {
        files: Vec<FileIndex>,
        group: Option<u8>,
    },
}

impl Scope {
    /// Global Defaults tabs (including Output, Shell and Performance) persist in `config.toml`; the
    /// others belong to the open session.
    pub fn is_global(&self) -> bool {
        matches!(self, Scope::Global { .. } | Scope::Output | Scope::Shell | Scope::Performance)
    }
}

/// One row of the compartment: the parameter's definition (key, label, control kind, enum
/// options, number range and unit, byte-size default, help sentence), its effective value and
/// where that value comes from. `def.display(value)` is the value text; `def.parse` reads
/// typed text the way [`Backend::set_text`] does.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub def: ParamDef,
    pub value: ParamValue,
    pub origin: Origin,
    /// The scope sets the value itself (primary ink + ` •`); otherwise it is inherited (muted).
    pub explicit: bool,
    /// True when multiple selected files do not share one value; UI shows `"Mixed"`.
    pub mixed: bool,
    /// Optional custom display value for text settings such as `FILE NAME` and `FOLDER`.
    pub display_override: Option<String>,
}

/// A Global Defaults tab, in display order: `All`, one per group, `Shell`, `About`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalTab {
    pub label: String,
    /// The settings shown, `None` for About ([`Backend::about`]).
    pub scope: Option<Scope>,
}

/// A codec present in the session, for the filter row's type chips (`PNG 4.2k`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecSummary {
    /// Codec id, the key of [`Scope::SessionCodec`].
    pub id: String,
    /// Display name (`PNG`).
    pub name: String,
    pub group: u8,
    pub files: u64,
    pub bytes: u64,
}

/// The result of an in-memory input (a clipboard paste), kept by the engine.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputBytes {
    pub bytes: Arc<[u8]>,
    /// Extension of the result's format, lowercase without the dot (`webp`).
    pub extension: String,
}

/// The About row: what this build is and where its files are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct About {
    /// `1.0.0`.
    pub version: String,
    /// Target triple this executable was built for (`x86_64-pc-windows-msvc`).
    pub target: String,
    /// Operating system and version (`Windows 11 26300`, `macOS 15.2`, `Ubuntu 24.04.1 LTS`).
    pub os: String,
    /// `MIT or Apache-2.0`.
    pub license: String,
    /// `THIRD_PARTY_NOTICES.txt` of this install; `None` in a development build without it
    /// (the row then leaves `NOTICES` out).
    pub notices: Option<PathBuf>,
    /// `config.toml`; `None` without an engine (the row then leaves `SETTINGS` out).
    pub settings_file: Option<PathBuf>,
    /// The GitHub Releases page, the only update channel.
    pub releases: String,
}

impl About {
    /// This build and install; `settings_file` is the engine's `config.toml`.
    pub fn current(settings_file: Option<PathBuf>) -> About {
        let repository = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
        About {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            target: crate::engine::about::target_triple(),
            os: crate::engine::about::os_name(),
            license: env!("CARGO_PKG_LICENSE").replace(" OR ", " or "),
            notices: crate::engine::about::notices_file(),
            settings_file,
            releases: format!("{repository}/releases"),
        }
    }

    /// The line `VERSION` copies for bug reports:
    /// `Lighter 1.0.0 · x86_64-pc-windows-msvc · Windows 11 26300 · GPU`. `renderer` is `CPU`
    /// when the CPU renderer draws, `GPU` and the adapter name otherwise.
    pub fn version_line(&self, renderer: &str) -> String {
        format!("Lighter {} \u{b7} {} \u{b7} {} \u{b7} {renderer}", self.version, self.target, self.os)
    }
}

/// Which tier supplied an effective value (inherited values are muted, explicit ones primary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    Global,
    Session,
    File,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CancelTarget {
    All,
    Files(Vec<FileIndex>),
}

/// Start pending/stopped files, stop remaining work, or clear (remove one file or the whole batch).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunAction {
    Start,
    Stop,
    Clear,
}

/// Structural changes reported by [`Backend::poll`]. Per-file progress travels through cells.
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    /// Files `first .. first + count` exist; their cells are already sized by `drain_cells`.
    FilesAdded { first: FileIndex, count: u32 },
    /// A completed export was opened for further edits. Its cells are ready.
    ResultsImported(Vec<FileIndex>),
    /// Name, sizes, result or error of a file changed.
    FileUpdated(FileIndex),
    /// A preview or waveform became available.
    SurfaceReady(FileIndex),
    /// Group counts or sizes changed.
    GroupsChanged,
    /// The session ended or was cleared (back to IDLE).
    SessionCleared,
    /// A transient sentence for the label slot ("Moved 12 originals back").
    Notice(String),
    /// Files the last submission skipped because their types are unsupported.
    Unsupported(u64),
}

/// What the slab needs from the engine. `lighter-app` runs [`crate::engine::EngineBackend`];
/// [`NoBackend`] stands in where no engine runs (headless tests). Every method is called on
/// the UI thread and must return without blocking.
pub trait Backend {
    /// Called once with a waker for the event loop.
    fn connect(&mut self, waker: Waker);

    fn status(&self) -> BackendStatus;

    /// Starts compressing paths or bytes using the effective configuration.
    fn submit(&mut self, submission: Submission) -> Result<(), BackendError>;

    /// Appends structural events since the last call.
    fn poll(&mut self, events: &mut Vec<BackendEvent>);

    /// Applies pending `CellUpdate`s to `mirror` (or replaces it after a ring overflow).
    fn drain_cells(&mut self, mirror: &mut CellMirror);

    fn file(&self, index: FileIndex) -> Option<FileInfo>;

    /// Preview/waveform for files of sessions with ≤ 100 files.
    fn surface(&self, index: FileIndex) -> Option<SurfaceData>;

    /// Non-empty groups in band order. Called after `GroupsChanged`; keep it O(groups).
    fn groups(&self) -> Vec<GroupSummary>;

    /// Session totals. Called whenever cells changed (up to once per frame), so it must be a
    /// cached O(1) answer, never a walk over the files.
    fn totals(&self) -> Totals;

    /// Effective value and its origin for `key` at `scope`.
    fn value(&self, scope: &Scope, key: &str) -> Option<(ParamValue, Origin)>;

    fn set_override(&mut self, scope: Scope, key: &str, value: ParamValue) -> Result<(), BackendError>;

    /// Clears every override at `scope` (Reset / Inherit).
    fn reset(&mut self, scope: Scope) -> Result<(), BackendError>;

    /// Commit all staged session edits together, regardless of batch size.
    fn apply(&mut self, scope: Scope) -> Result<(), BackendError>;

    /// Abandon the session draft without disturbing existing results or defaults.
    fn discard(&mut self, _scope: Scope) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn undo(&mut self) -> Result<(), BackendError>;

    fn redo(&mut self) -> Result<(), BackendError>;

    fn cancel(&mut self, target: CancelTarget) -> Result<(), BackendError>;

    /// Work controls for a file or the whole batch. Pause releases an active
    /// worker; Resume starts that file over. Clear never removes disk outputs.
    fn run_action(&mut self, _action: RunAction, _file: Option<FileIndex>) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    /// None for an empty selection or a backend without work controls.
    fn run_state(&self, _file: Option<FileIndex>) -> Option<RunState> {
        None
    }

    /// Removes files from the session (never deletes from disk).
    fn remove(&mut self, files: &[FileIndex]) -> Result<(), BackendError>;

    // ---------------------------------------------------------------------------------------
    // Configuration compartment, About, drag-out and clipboard. Defaults answer like a UI built
    // without the engine.

    /// Moves whenever anything [`Backend::settings`], [`Backend::global_tabs`],
    /// [`Backend::has_overrides`] or [`Backend::pending_apply`] answer may have changed (the
    /// engine finished loading, a value was written or reset, files were identified, the Apply
    /// count changed). Compare it each frame the compartment is open; re-read when it moves.
    fn settings_generation(&self) -> u64 {
        0
    }

    /// Global Defaults tabs: `All`, one per group (plugins may add groups), `Shell`, `About`.
    /// Empty until the engine has loaded (the first call starts it).
    fn global_tabs(&self) -> Vec<GlobalTab> {
        Vec::new()
    }

    /// Every parameter of `scope` with its effective value, in compartment order. Empty until
    /// the engine has loaded (the first call starts it) and for files not on the canvas.
    fn settings(&self, _scope: &Scope) -> Vec<Setting> {
        Vec::new()
    }

    /// True when `scope` itself sets a value: enables `Reset` / `Inherit`.
    fn has_overrides(&self, _scope: &Scope) -> bool {
        false
    }

    /// Typed entry (`500k`, `1.5 MB`, `off`, `aggressive`, `150`): parses `text` against the
    /// parameter, then sets it like [`Backend::set_override`]. Returns the value stored
    /// (clamped and snapped to the parameter's range and step); `Rejected` names what the
    /// parameter accepts.
    fn set_text(&mut self, _scope: Scope, _key: &str, _text: &str) -> Result<ParamValue, BackendError> {
        Err(BackendError::NotConnected)
    }

    /// Number of files whose effective configuration would change across all
    /// staged scopes. Global Defaults are saved independently.
    fn pending_apply(&self, _scope: &Scope) -> u64 {
        0
    }

    /// An inheritance change may need saving even if no file needs re-running.
    fn has_pending_changes(&self, scope: &Scope) -> bool {
        self.pending_apply(scope) > 0
    }

    /// True when `key` in `scope` differs from the committed session settings.
    fn is_key_pending(&self, _scope: &Scope, _key: &str) -> bool {
        false
    }

    /// Re-runs finished, stopped, failed, or ready files immediately without altering overrides.
    fn rerun(&mut self, _files: &[FileIndex]) -> Result<(), BackendError> {
        Ok(())
    }

    /// Codecs in the session with their counts, most files first (filter-row chips).
    fn codecs(&self) -> Vec<CodecSummary> {
        Vec::new()
    }

    /// Names of files `first..first + count` (fewer at the end), for the filter row's filename
    /// matches. Ask in chunks of a few thousand per frame for very large sessions.
    fn file_names(&self, _first: FileIndex, _count: u32) -> Vec<String> {
        Vec::new()
    }

    /// Which of files `first..first + count` belong to codec `codec` (a [`CodecSummary::id`]),
    /// ascending: the filter row's type match lights exactly those files. Ask in chunks, like
    /// [`Backend::file_names`].
    fn codec_members(&self, _codec: &str, _first: FileIndex, _count: u32) -> Vec<FileIndex> {
        Vec::new()
    }

    /// The About row's data.
    fn supported_formats(&self) -> Vec<(String, Vec<String>)> {
        Vec::new()
    }

    fn about(&self) -> About {
        About::current(None)
    }

    /// Writes `config.toml` now (Global Defaults are also saved by themselves shortly after
    /// each change and when the window closes).
    fn save_settings(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    /// `SETTINGS Show file`: reveals `config.toml` in the file manager, writing the defaults
    /// first if there is no file yet. Runs off the UI thread.
    fn reveal_settings_file(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    /// Where a finished file's result was written (drag-out, reveal); `None` until it is done,
    /// for files already optimal (the original stays the result) and for in-memory inputs.
    fn output_path(&self, _index: FileIndex) -> Option<PathBuf> {
        None
    }

    /// Pending page selection and target format for a document.
    fn document_plan(&self, _index: FileIndex) -> Option<crate::engine::documents::DocumentPlan> {
        None
    }

    fn document_pending(&self, _index: FileIndex) -> bool {
        false
    }

    fn set_document_plan(
        &mut self,
        _index: FileIndex,
        _plan: Option<crate::engine::documents::DocumentPlan>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    /// Bring all saved files from the requested inputs into one ready selection.
    fn import_results(&mut self, _indices: &[FileIndex]) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn is_result_input(&self, _index: FileIndex) -> bool {
        false
    }

    fn output_count(&self, index: FileIndex) -> usize {
        usize::from(self.output_path(index).is_some())
    }

    /// Actual display pixels of a completed result, independently of the preview texture.
    fn output_dimensions(&self, _index: FileIndex) -> Option<(u32, u32)> {
        None
    }

    /// The original only when it is still separately available, never the replacement.
    fn source_path(&self, index: FileIndex) -> Option<PathBuf> {
        let input = self.file(index)?.path?;
        (self.output_path(index).as_ref() != Some(&input)).then_some(input)
    }

    /// The completed result exceeded the per-file target, independent of any pending edits.
    fn target_missed(&self, _index: FileIndex) -> bool {
        false
    }

    /// The result of an in-memory input (clipboard round-trip), once it is done.
    fn output_bytes(&self, _index: FileIndex) -> Option<OutputBytes> {
        None
    }

    /// The file of the latest [`Submission::Bytes`] once it is on the canvas; with
    /// [`Backend::output_bytes`] it completes the clipboard round-trip.
    fn last_pasted(&self) -> Option<FileIndex> {
        None
    }

    /// Decode the original and result off-thread, including sandboxed media decoders.
    fn host_services(&self) -> Option<Arc<dyn lighter_plugin_sdk::host::HostServices>> {
        None
    }

    fn input_bytes(&self, _index: FileIndex) -> Option<Arc<[u8]>> {
        None
    }

    /// Resolve the original in the worker. An overwrite may require a Trash lookup.
    fn original_path(&self, index: FileIndex) -> Box<dyn FnOnce() -> Option<PathBuf> + Send> {
        let path = self.file(index).and_then(|info| info.path);
        Box::new(move || path)
    }

    /// Run the clipboard batch off the UI thread. The receiver is polled on engine wakes.
    fn paste(&self, _content: ClipboardContent) -> Result<std::sync::mpsc::Receiver<PasteResult>, BackendError> {
        Err(BackendError::NotConnected)
    }

    /// Prepare a large selection or an in-memory result without doing I/O on the event loop.
    fn prepare_export(&self, _scope: Scope) -> Result<Option<ExportJob>, BackendError> {
        Ok(None)
    }
}

/// The backend of a UI without the engine. It does not compress, fake progress, or invent
/// files or settings: every command reports [`BackendError::NotConnected`], which debug builds
/// show in the hint line, and every query is empty (About still describes this build).
#[derive(Debug, Default)]
pub struct NoBackend;

impl Backend for NoBackend {
    fn connect(&mut self, _waker: Waker) {}

    fn status(&self) -> BackendStatus {
        BackendStatus::NotConnected
    }

    fn submit(&mut self, _submission: Submission) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn poll(&mut self, _events: &mut Vec<BackendEvent>) {}

    fn drain_cells(&mut self, _mirror: &mut CellMirror) {}

    fn file(&self, _index: FileIndex) -> Option<FileInfo> {
        None
    }

    fn surface(&self, _index: FileIndex) -> Option<SurfaceData> {
        None
    }

    fn groups(&self) -> Vec<GroupSummary> {
        Vec::new()
    }

    fn totals(&self) -> Totals {
        Totals::default()
    }

    fn value(&self, _scope: &Scope, _key: &str) -> Option<(ParamValue, Origin)> {
        None
    }

    fn set_override(&mut self, _scope: Scope, _key: &str, _value: ParamValue) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn reset(&mut self, _scope: Scope) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn apply(&mut self, _scope: Scope) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn undo(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn redo(&mut self) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn cancel(&mut self, _target: CancelTarget) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }

    fn remove(&mut self, _files: &[FileIndex]) -> Result<(), BackendError> {
        Err(BackendError::NotConnected)
    }
}
