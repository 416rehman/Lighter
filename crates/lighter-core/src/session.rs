//! The engine and its sessions: the API the UI, CLI, shell extensions and server use
//! See `docs/CORE_API.md`.
//!
//! A [`Session`] is one batch: files from drops, paths and in-memory bytes, their per-file
//! state, packed cells for the canvas, the session/file tiers of the cascade, and the undo
//! journal. Nothing in the API blocks on compression: work runs on the engine's pools and
//! reports through cells (every frame) and [`SessionEvent`]s.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use lighter_plugin_sdk::common::{OutputMode, reserved};
use lighter_plugin_sdk::host::{HostServices, install_host, with_host};
use lighter_plugin_sdk::{
    CodecError, InputSource, OutputData, ParamValue, Preview, ProgressSink, ResolvedConfig, SNIFF_LEN,
};
use lighter_registry::{Registry, SchemaDoc};
use tokio::sync::broadcast;

use crate::cascade::{Cascade, CascadeError, Lookup, ParamIndex, Scope, Target, View};
use crate::cells::{
    Cell, CellBoard, CellState, FINAL_ERROR, FINAL_HIDDEN, FINAL_OPTIMAL, QUEUED_PAUSED, QUEUED_STOPPED,
    is_queued_paused, luma_hash, mean_luma, paused_cell_value,
};
use crate::config::{
    ConfigError, ConfigIssue, GlobalDefaults, OutputSettings, PerformanceSettings, ShellSettings, validate_suffix,
};
use crate::discovery::{self, DirName, DiscoveryOptions, DiscoveryReport, WalkFile, WalkSink};
use crate::files::{FileId, FileStatus, FileTable, NO_DIR, NewFile, TableFull, flags};
use crate::host::{CoreHost, ScratchRoot};
use crate::output::{self, TempFile};
use crate::paths::{self, Paths, PathsError};
use crate::pipeline::{self, Compressed, Services};
use crate::preview;
use crate::sandbox::WorkerPool;
use crate::scheduler::{BulkSource, Job, PoolSizes, Runner, Scheduler, SchedulerError};
use crate::tools::ToolLocator;
use crate::trash::{BIN_NAME, Trash, TrashRecord};
use crate::undo::{self, CommitEntry, CommitMode, Journal, JournalSummary, UndoError, UndoReport};

mod export;
mod run;
mod settings;
pub use export::{ExportFile, ExportJob, ExportPlan};
pub use run::RunState;
pub use settings::{SettingsDraft, SettingsUpdate};

/// A settings change touching fewer finished files than this re-runs them right away.
pub const LIVE_APPLY_LIMIT: usize = 50;
/// Quiet time before a live re-run starts (slider drags coalesce).
pub const LIVE_APPLY_DEBOUNCE: Duration = Duration::from_millis(150);
/// Events buffered per subscriber before it lags.
pub const EVENT_CAPACITY: usize = 65_536;
/// Memory kept for previews per session; the oldest are dropped first. RGBA previews sized by
/// [`preview::preview_edge`] take at most 32 MiB of it.
pub const PREVIEW_BUDGET: usize = 64 << 20;
/// Largest preview long edge a session asks codecs for and stores (2048).
pub const MAX_PREVIEW_EDGE: u32 = lighter_plugin_sdk::common::PREVIEW_EDGE_MAX;
/// Smallest preview long edge a session asks codecs for (64).
pub const MIN_PREVIEW_EDGE: u32 = lighter_plugin_sdk::common::PREVIEW_EDGE_MIN;
/// Undo journals older than this are deleted at startup.
pub const JOURNAL_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// Group of files whose extension no codec claims (until their header is read).
pub const NO_GROUP: u8 = u8::MAX;
const SNIFF_CHUNK: u32 = 256;
const EVENT_INTERVAL: Duration = Duration::from_millis(50);

// ------------------------------------------------------------------------------------------
// Engine
// ------------------------------------------------------------------------------------------

/// How to start an [`Engine`]. `Default` gives the installed configuration.
pub struct EngineOptions {
    /// Config, data and cache locations; `None` = the platform's (`Paths::system`).
    pub paths: Option<Paths>,
    /// Codecs and groups; `None` = everything linked into this executable.
    pub registry: Option<Registry>,
    /// Load `*.wasm` plugins from `<config>/plugins`, caching their compiled code in
    /// `<cache>/plugins` (needs the `wasm-plugins` feature; without it each plugin file is
    /// reported by [`Engine::plugin_errors`]).
    pub load_plugins: bool,
    /// Global defaults; `None` = load `config.toml`.
    pub global: Option<GlobalDefaults>,
    /// Pool sizes; `None` = sized for this machine.
    pub pools: Option<PoolSizes>,
    /// Bundled tool locations; `None` = discovered next to the executable.
    pub tools: Option<ToolLocator>,
    /// Also install this engine's codec host services process-wide (first engine wins), for
    /// codec work on threads the engine does not run: its own jobs always use its own services.
    pub install_host: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions {
            paths: None,
            registry: None,
            load_plugins: true,
            global: None,
            pools: None,
            tools: None,
            install_host: true,
        }
    }
}

impl std::fmt::Debug for EngineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineOptions").field("paths", &self.paths).field("load_plugins", &self.load_plugins).finish()
    }
}

/// The engine could not start.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    #[error("cannot create Lighter's scratch folder {}: {source}", path.display())]
    Scratch {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

struct EngineCore {
    paths: Paths,
    registry: Arc<Registry>,
    schema: SchemaDoc,
    index: Arc<ParamIndex>,
    global: RwLock<GlobalDefaults>,
    global_cascade: RwLock<Cascade>,
    config_issues: Vec<ConfigIssue>,
    plugin_errors: Vec<String>,
    scheduler: Arc<Scheduler>,
    services: Arc<Services>,
    /// This engine's codec host services, scoped to every job it runs (`host::with_host`).
    host: Arc<dyn HostServices>,
    trash: Arc<Trash>,
    /// Originals being replaced under their own name (Overwrite): between the move to the trash
    /// and the rename of the new file the name is free on disk, but no other output may take it.
    replacing: Mutex<HashSet<Vec<u8>>>,
    sessions: Mutex<HashMap<String, Weak<SessionCore>>>,
    video_group: Option<u8>,
    ext_groups: HashMap<Box<[u8]>, u8>,
    shutting_down: AtomicBool,
}

impl EngineCore {
    /// Provisional group from the extension (ASCII case-insensitive), before headers are read.
    fn provisional_group(&self, name: &OsStr) -> u8 {
        let bytes = name.as_encoded_bytes();
        let Some(dot) = bytes.iter().rposition(|&b| b == b'.').filter(|&i| i > 0) else { return NO_GROUP };
        let ext = &bytes[dot + 1..];
        let mut buf = [0u8; 16];
        if ext.is_empty() || ext.len() > buf.len() {
            return NO_GROUP;
        }
        for (d, s) in buf.iter_mut().zip(ext) {
            *d = s.to_ascii_lowercase();
        }
        self.ext_groups.get(&buf[..ext.len()]).copied().unwrap_or(NO_GROUP)
    }

    fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let sessions: Vec<Arc<SessionCore>> = {
            let mut map = lock(&self.sessions);
            map.retain(|_, w| w.strong_count() > 0);
            map.values().filter_map(Weak::upgrade).collect()
        };
        for session in sessions {
            for ctrl in lock(&session.inflight).values() {
                ctrl.cancel();
            }
        }
        self.scheduler.shutdown();
        self.services.workers.shutdown();
    }
}

impl Drop for EngineCore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Lighter's engine. Cheap to clone; one per process is the intended model.
#[derive(Clone)]
pub struct Engine(Arc<EngineCore>);

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").field("paths", &self.0.paths).finish()
    }
}

impl Engine {
    /// Loads the registry (and plugins), `config.toml`, and starts the pools. Problems in the
    /// configuration or plugins are reported by [`Engine::config_issues`] and
    /// [`Engine::plugin_errors`], never fatal.
    pub fn new(options: EngineOptions) -> Result<Engine, EngineError> {
        let paths = match options.paths {
            Some(p) => p,
            None => Paths::system()?,
        };
        let mut registry = options.registry.unwrap_or_else(Registry::builtin);
        let plugin_errors = if options.load_plugins {
            let plugin_options =
                lighter_registry::PluginOptions { cache_dir: Some(paths.plugin_cache_dir()), ..Default::default() };
            registry
                .load_plugins_with(&paths.plugins_dir(), &plugin_options)
                .into_iter()
                .map(|e| format!("{}: {}", e.path.display(), e.message))
                .collect()
        } else {
            Vec::new()
        };
        let schema = registry.schema();
        let index = Arc::new(ParamIndex::new(&registry));
        let (global, config_issues) = match options.global {
            Some(g) => (g, Vec::new()),
            None => GlobalDefaults::load(&paths.config_file(), &schema),
        };
        let perf = global.performance();
        let sizes = options.pools.unwrap_or_else(PoolSizes::for_this_machine);
        let scheduler = Scheduler::new(sizes, perf.workers, perf.hw_video_sessions as usize, perf.eco_on_battery)?;
        let tools = Arc::new(options.tools.unwrap_or_else(ToolLocator::discover));
        let workers = Arc::new(WorkerPool::new(Arc::clone(&tools), sizes.compute_threads));
        let scratch_parent = paths.scratch_root();
        let scratch = Arc::new(
            ScratchRoot::create(&scratch_parent)
                .map_err(|source| EngineError::Scratch { path: scratch_parent, source })?,
        );
        let registry = Arc::new(registry);
        let services = Arc::new(Services {
            registry: Arc::clone(&registry),
            workers,
            tools,
            scratch,
            hw: Arc::clone(scheduler.hw_video()),
        });
        let host: Arc<dyn HostServices> = Arc::new(CoreHost::new(Arc::clone(&services)));
        if options.install_host && install_host(Box::new(CoreHost::new(Arc::clone(&services)))).is_err() {
            tracing::debug!("codec host services already installed by an earlier engine");
        }
        let mut ext_groups: HashMap<Box<[u8]>, u8> = HashMap::new();
        for codec in registry.codecs() {
            for ext in codec.plugin.extensions() {
                ext_groups.entry(ext.to_ascii_lowercase().into_bytes().into_boxed_slice()).or_insert(codec.group);
            }
        }
        let video_group = registry.group_by_id("video").map(|g| g.index);
        let global_cascade = Cascade::new(Arc::clone(&index), &global);
        let maintenance = paths.clone();
        let _ = std::thread::Builder::new().name("lighter-maintenance".into()).spawn(move || {
            let n = undo::prune_journals(&maintenance, JOURNAL_MAX_AGE);
            if n > 0 {
                tracing::info!(removed = n, "pruned old undo journals");
            }
        });
        Ok(Engine(Arc::new(EngineCore {
            paths,
            registry,
            schema,
            index,
            global: RwLock::new(global),
            global_cascade: RwLock::new(global_cascade),
            config_issues,
            plugin_errors,
            scheduler,
            services,
            host,
            trash: Arc::new(Trash::new()),
            replacing: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashMap::new()),
            video_group,
            ext_groups,
            shutting_down: AtomicBool::new(false),
        })))
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.0.registry
    }

    /// This engine's codec host services (embedded media, sandboxed tools, scratch folders, the
    /// hardware video semaphore). The engine scopes them to every job it runs; use this to call
    /// codecs or the host outside a session (`lighter_plugin_sdk::host::with_host`).
    pub fn host_services(&self) -> Arc<dyn HostServices> {
        Arc::clone(&self.0.host)
    }

    /// Every parameter by scope (generates controls, flags and the web schema).
    pub fn schema(&self) -> &SchemaDoc {
        &self.0.schema
    }

    pub fn params(&self) -> &Arc<ParamIndex> {
        &self.0.index
    }

    pub fn paths(&self) -> &Paths {
        &self.0.paths
    }

    pub fn scheduler(&self) -> &Arc<Scheduler> {
        &self.0.scheduler
    }

    /// Problems found in `config.toml` at startup (invalid values are ignored, never fatal).
    pub fn config_issues(&self) -> &[ConfigIssue] {
        &self.0.config_issues
    }

    /// Plugins that failed to load, as `path: message`.
    pub fn plugin_errors(&self) -> &[String] {
        &self.0.plugin_errors
    }

    /// A copy of the global defaults.
    pub fn global(&self) -> GlobalDefaults {
        read(&self.0.global).clone()
    }

    /// The effective value in a Global Defaults tab.
    pub fn global_lookup(&self, scope: Scope, key: &str) -> Option<Lookup> {
        read(&self.0.global_cascade).lookup(View::Global(scope), key)
    }

    pub fn global_lookup_all(&self, scope: Scope) -> Vec<Lookup> {
        read(&self.0.global_cascade).lookup_all(View::Global(scope))
    }

    fn config_scope(&self, scope: Scope) -> Result<crate::config::ConfigScope, ConfigError> {
        self.0.index.config_scope(scope).ok_or_else(|| ConfigError::InvalidValue(format!("unknown scope {scope:?}")))
    }

    fn global_changed(&self) {
        let g = read(&self.0.global).clone();
        write(&self.0.global_cascade).set_global(&g);
        for session in self.live_sessions() {
            write(&session.cascade).set_global(&g);
        }
    }

    /// Sets a global default (validated and clamped). Live sessions see it for files that
    /// have not run yet; call [`Engine::save_global`] to persist.
    pub fn set_global(&self, scope: Scope, key: &str, value: ParamValue) -> Result<ParamValue, ConfigError> {
        let cs = self.config_scope(scope)?;
        let v = write(&self.0.global).set(&self.0.schema, &cs, key, value)?;
        self.global_changed();
        Ok(v)
    }

    /// [`Engine::set_global`] from user text (`2MB`, `aggressive`, `on`).
    pub fn set_global_text(&self, scope: Scope, key: &str, text: &str) -> Result<ParamValue, ConfigError> {
        let cs = self.config_scope(scope)?;
        let v = write(&self.0.global).set_text(&self.0.schema, &cs, key, text)?;
        self.global_changed();
        Ok(v)
    }

    /// Resets one key, or the whole scope when `key` is `None`. True if anything changed.
    pub fn reset_global(&self, scope: Scope, key: Option<&str>) -> bool {
        let Ok(cs) = self.config_scope(scope) else { return false };
        let changed = {
            let mut g = write(&self.0.global);
            match key {
                Some(k) => g.reset_key(&cs, k),
                None => g.reset_scope(&cs),
            }
        };
        if changed {
            self.global_changed();
        }
        changed
    }

    pub fn shell_settings(&self) -> ShellSettings {
        read(&self.0.global).shell()
    }

    pub fn set_shell_settings(&self, shell: ShellSettings) {
        write(&self.0.global).set_shell(shell);
    }

    pub fn output_settings(&self) -> OutputSettings {
        read(&self.0.global).output()
    }

    /// Validates and updates `[output]` settings globally and pushes `auto_start` to live sessions.
    pub fn set_output_settings(&self, mut out: OutputSettings) -> Result<(), ConfigError> {
        out.suffix = validate_suffix(&out.suffix).map_err(ConfigError::InvalidValue)?;
        let auto_start = out.auto_start;
        write(&self.0.global).set_output(out);
        for core in self.live_sessions() {
            Session(core).set_auto_start(auto_start);
        }
        Ok(())
    }

    pub fn performance(&self) -> PerformanceSettings {
        read(&self.0.global).performance()
    }

    /// Applies `[performance]` immediately (pool limit, Eco mode, video slots).
    pub fn set_performance(&self, p: PerformanceSettings) {
        let p = {
            let mut g = write(&self.0.global);
            g.set_performance(p);
            g.performance()
        };
        self.0.scheduler.configure(p.workers, p.hw_video_sessions as usize, p.eco_on_battery);
    }

    /// Writes `config.toml` atomically, keeping comments and unknown keys.
    pub fn save_global(&self) -> Result<(), ConfigError> {
        let path = self.0.paths.config_file();
        let mut g = write(&self.0.global);
        g.save(&path, &self.0.schema)?;
        g.mark_saved(&self.0.schema);
        Ok(())
    }

    fn live_sessions(&self) -> Vec<Arc<SessionCore>> {
        let mut map = lock(&self.0.sessions);
        map.retain(|_, w| w.strong_count() > 0);
        map.values().filter_map(Weak::upgrade).collect()
    }

    /// Starts an empty session.
    pub fn create_session(&self, options: SessionOptions) -> Session {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let global = read(&self.0.global).clone();
        let groups = self.0.registry.groups().len();
        let codecs = self.0.registry.codecs().len();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let core = Arc::new_cyclic(|me| SessionCore {
            id: id.clone(),
            engine: Arc::clone(&self.0),
            options,
            me: me.clone(),
            store: RwLock::new(Store {
                table: FileTable::new(),
                groups: vec![Totals::default(); groups + 1],
                codecs: vec![Count::default(); codecs],
                paused: 0,
                paused_active: 0,
                ready_results: 0,
                pause_new: false,
            }),
            cells: CellBoard::new(),
            cascade: RwLock::new(Cascade::new(Arc::clone(&self.0.index), &global)),
            events,
            run_queue: Mutex::new(VecDeque::new()),
            interactive_pending: AtomicUsize::new(0),
            registered: AtomicBool::new(false),
            held: AtomicBool::new(!(options.auto_start && global.output().auto_start)),
            inflight: Mutex::new(HashMap::new()),
            cancel_gen: AtomicU64::new(0),
            sniff_queue: Mutex::new(VecDeque::new()),
            sniffers: AtomicUsize::new(0),
            discoveries: Mutex::new(Vec::new()),
            walk_lock: Mutex::new(()),
            dedupe: Mutex::new(Dedupe::default()),
            extras: Mutex::new(Extras::default()),
            previews: Mutex::new(PreviewStore::default()),
            preview_area: AtomicU64::new(0),
            preview_edge: AtomicU32::new(0),
            journal: Mutex::new(None),
            disk_gate: RwLock::new(()),
            pending_apply: AtomicUsize::new(0),
            undone: AtomicUsize::new(0),
            live_gen: AtomicU64::new(0),
            idle_lock: Mutex::new(()),
            idle_cv: Condvar::new(),
            idle_emitted: AtomicBool::new(true),
        });
        lock(&self.0.sessions).insert(id, Arc::downgrade(&core));
        Session(core)
    }

    /// A session of this process by id.
    pub fn session(&self, id: &str) -> Option<Session> {
        lock(&self.0.sessions).get(id).and_then(Weak::upgrade).map(Session)
    }

    /// Undoes a session: in this process if it is live here, otherwise from its journal
    /// (`lighter://undo/<id>`, works after the original process exited).
    pub fn undo_session(&self, id: &str) -> Result<UndoReport, UndoError> {
        match self.session(id) {
            Some(s) => s.undo(),
            None => undo::undo_journal(&self.0.paths, &self.0.trash, id, false),
        }
    }

    /// Redoes an undone session (see [`Engine::undo_session`]).
    pub fn redo_session(&self, id: &str) -> Result<UndoReport, UndoError> {
        match self.session(id) {
            Some(s) => s.redo(),
            None => undo::undo_journal(&self.0.paths, &self.0.trash, id, true),
        }
    }

    /// Sessions with undo history on disk, newest first.
    pub fn journals(&self) -> Vec<JournalSummary> {
        undo::list_journals(&self.0.paths)
    }

    /// Stops dispatching new work and the sandbox workers. Running jobs see cancellation.
    pub fn shutdown(&self) {
        self.0.shutdown();
    }
}

// ------------------------------------------------------------------------------------------
// Session types
// ------------------------------------------------------------------------------------------

/// Which queue a session's files go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    /// Batches: round-robin with other sessions.
    #[default]
    Bulk,
    /// A single file or a clipboard paste: ahead of every batch.
    Interactive,
}

/// How a session behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionOptions {
    /// Start compressing as soon as files are identified (`false`: wait for [`Session::start`]).
    pub auto_start: bool,
    /// Reuse the last Beside result in a private scratch directory (e.g. web uploads).
    /// User-visible copies are independent exports by default.
    pub reuse_outputs: bool,
    pub priority: Priority,
    pub discovery: DiscoveryOptions,
}

impl Default for SessionOptions {
    fn default() -> Self {
        SessionOptions {
            auto_start: true,
            reuse_outputs: false,
            priority: Priority::Bulk,
            discovery: DiscoveryOptions::default(),
        }
    }
}

/// Counts and sizes of a session or one group. Unsupported files count only in `unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    pub files: u64,
    /// Found but not yet identified.
    pub discovered: u64,
    pub queued: u64,
    pub active: u64,
    pub done: u64,
    pub optimal: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub unsupported: u64,
    pub bytes_before: u64,
    /// Done files at their new size, every other file at its original size.
    pub bytes_after: u64,
}

impl Totals {
    pub fn saved(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }

    pub fn finished(&self) -> u64 {
        self.done + self.optimal + self.failed
    }

    /// Nothing left to run (cancelled and unsupported files do not count as pending).
    pub fn is_settled(&self) -> bool {
        self.discovered + self.queued + self.active == 0
    }

    fn merge(&mut self, o: &Totals) {
        self.files += o.files;
        self.discovered += o.discovered;
        self.queued += o.queued;
        self.active += o.active;
        self.done += o.done;
        self.optimal += o.optimal;
        self.failed += o.failed;
        self.cancelled += o.cancelled;
        self.unsupported += o.unsupported;
        self.bytes_before += o.bytes_before;
        self.bytes_after += o.bytes_after;
    }
}

/// Files and bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Count {
    pub files: u64,
    pub bytes: u64,
}

/// A codec's preview, as stored for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewData {
    Rgba { width: u32, height: u32, pixels: Arc<[u8]> },
    Waveform { peaks: Arc<[u8]> },
    PageAspect { width_pt: f32, height_pt: f32, pages: u32 },
}

impl PreviewData {
    fn bytes(&self) -> usize {
        match self {
            PreviewData::Rgba { pixels, .. } => pixels.len(),
            PreviewData::Waveform { peaks } => peaks.len(),
            PreviewData::PageAspect { .. } => 16,
        }
    }
}

/// Everything known about one file.
#[derive(Debug, Clone, PartialEq)]
pub struct FileInfo {
    pub id: FileId,
    pub name: OsString,
    /// `None` for in-memory inputs.
    pub path: Option<PathBuf>,
    /// `None` until identified (or when no codec claims it).
    pub group: Option<u8>,
    pub codec: Option<u16>,
    pub status: FileStatus,
    pub size_before: u64,
    pub size_after: u64,
    pub ssim: Option<f32>,
    /// Where the result was written (disk files).
    pub output: Option<PathBuf>,
    /// Output extension when the format changed.
    pub output_extension: Option<String>,
    pub error: Option<String>,
    /// Codec and solver notes (`target not reachable`, `downscaled to 71%`).
    pub notes: Vec<String>,
    pub has_override: bool,
    pub in_memory: bool,
    /// An in-place commit can change the extension as well as the contents.
    pub replaced_original: bool,
    /// True after undo (original restored).
    pub undone: bool,
}

/// What changed in a session. Per-frame state (progress, states) is in the cells instead.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Walking progress (throttled).
    Discovery {
        files: u64,
        bytes: u64,
    },
    /// New rows, ids `first..first + count`.
    FilesAdded {
        first: FileId,
        count: u32,
    },
    DiscoveryFinished(Arc<DiscoveryReport>),
    /// Headers were read: `supported` files were queued, `unsupported` will be skipped.
    CodecsAssigned {
        supported: u32,
        unsupported: u32,
    },
    FileFinished {
        file: FileId,
        status: FileStatus,
    },
    Preview(FileId),
    /// A settings change touches many finished files; [`Session::apply`] re-runs them.
    PendingApply {
        files: usize,
    },
    /// Files were re-queued after a settings change.
    Applied {
        files: usize,
        live: bool,
    },
    /// Nothing is running or queued.
    Idle(Totals),
    Undone(UndoReport),
    Redone(UndoReport),
}

/// How a settings change will be applied to files that already ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// No finished file is affected (queued files use the new value anyway).
    None,
    /// Re-runs after a short debounce, cancelling affected in-flight jobs.
    Live,
    /// Waits for [`Session::apply`] (the `Apply` button).
    Deferred,
}

/// Result of a settings change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyPlan {
    /// Finished or running files waiting to re-run with the new settings.
    pub affected: usize,
    pub mode: ApplyMode,
}

// ------------------------------------------------------------------------------------------
// Session internals
// ------------------------------------------------------------------------------------------

struct Store {
    table: FileTable,
    /// Held jobs, including those still being identified or cancelled.
    paused: u64,
    /// Active jobs currently suspended in place via pause.
    paused_active: u64,
    /// Imported results waiting for the user's next edit.
    ready_results: u64,
    /// Apply Pause all to subsequent files of the walk already in progress.
    pause_new: bool,
    /// Per group, plus one bucket for files without a group.
    groups: Vec<Totals>,
    codecs: Vec<Count>,
}

fn adj(v: &mut u64, n: u64, add: bool) {
    *v = if add { v.wrapping_add(n) } else { v.wrapping_sub(n) };
}

impl Store {
    fn bucket(&self, group: u8) -> usize {
        (group as usize).min(self.groups.len() - 1)
    }

    /// Adds or removes a file's contribution to the tallies.
    fn account(&mut self, id: FileId, add: bool) {
        let b = self.bucket(self.table.group(id));
        let Store { table, groups, codecs, paused, paused_active, ready_results, .. } = self;
        if table.has_flag(id, flags::REMOVED) {
            return;
        }
        let t = &mut groups[b];
        let status = table.status(id);
        if table.has_flag(id, flags::PAUSED) {
            adj(paused, 1, add);
            if status == FileStatus::Active {
                adj(paused_active, 1, add);
            } else if status == FileStatus::Queued && table.has_flag(id, flags::FROM_RESULT) {
                adj(ready_results, 1, add);
            }
        }
        if status == FileStatus::Unsupported {
            adj(&mut t.unsupported, 1, add);
            return;
        }
        adj(&mut t.files, 1, add);
        let counter = match status {
            FileStatus::Discovered => &mut t.discovered,
            FileStatus::Queued => &mut t.queued,
            FileStatus::Active => &mut t.active,
            FileStatus::Done => &mut t.done,
            FileStatus::Optimal => &mut t.optimal,
            FileStatus::Failed => &mut t.failed,
            FileStatus::Cancelled | FileStatus::Unsupported => &mut t.cancelled,
        };
        adj(counter, 1, add);
        let input = table.in_size(id);
        adj(&mut t.bytes_before, input, add);
        adj(&mut t.bytes_after, table.out_size(id), add);
        if let Some(c) = table.codec(id).and_then(|c| codecs.get_mut(c as usize)) {
            adj(&mut c.files, 1, add);
            adj(&mut c.bytes, input, add);
        }
    }

    fn mutate<R>(&mut self, id: FileId, f: impl FnOnce(&mut FileTable) -> R) -> R {
        self.account(id, false);
        let r = f(&mut self.table);
        self.account(id, true);
        r
    }

    fn add(&mut self, file: NewFile<'_>) -> Result<FileId, TableFull> {
        let id = self.table.push(file)?;
        self.account(id, true);
        Ok(id)
    }

    fn totals(&self) -> Totals {
        let mut t = Totals::default();
        for g in &self.groups {
            t.merge(g);
        }
        t
    }
}

/// A result on disk.
#[derive(Debug, Clone)]
struct CommitRecord {
    mode: CommitMode,
    output: PathBuf,
    out_len: u64,
    out_mtime: Option<SystemTime>,
    original_trash: Option<TrashRecord>,
}

impl CommitRecord {
    /// True while the output is exactly what Lighter wrote.
    fn output_unchanged(&self) -> bool {
        fs::symlink_metadata(&self.output)
            .is_ok_and(|m| m.len() == self.out_len && (self.out_mtime.is_none() || m.modified().ok() == self.out_mtime))
    }
}

#[derive(Default)]
struct Extras {
    errors: HashMap<u32, String>,
    notes: HashMap<u32, Vec<String>>,
    dimensions: HashMap<u32, (u32, u32)>,
    additional_outputs: HashMap<u32, Vec<PathBuf>>,
    commits: HashMap<u32, CommitRecord>,
    inputs: HashMap<u32, Arc<[u8]>>,
    outputs: HashMap<u32, (Arc<[u8]>, String)>,
}

#[derive(Default)]
struct Dedupe {
    /// Path keys of walked folders.
    roots: Vec<Vec<u8>>,
    /// Path keys of files named explicitly.
    explicit: HashSet<Vec<u8>>,
}

/// Previews by file, evicted oldest-first beyond [`PREVIEW_BUDGET`].
#[derive(Default)]
struct PreviewStore {
    /// The preview and the sequence number of its insertion.
    map: HashMap<u32, (PreviewData, u64)>,
    /// Insertion order; an entry whose sequence number no longer matches `map` is stale.
    order: VecDeque<(u32, u64)>,
    seq: u64,
    bytes: usize,
}

impl PreviewStore {
    fn insert(&mut self, id: u32, data: PreviewData) {
        self.seq += 1;
        self.bytes += data.bytes();
        if let Some((old, _)) = self.map.insert(id, (data, self.seq)) {
            self.bytes -= old.bytes();
        }
        self.order.push_back((id, self.seq));
        while self.bytes > PREVIEW_BUDGET {
            let Some((oldest, seq)) = self.order.pop_front() else { break };
            if self.map.get(&oldest).is_some_and(|(_, s)| *s == seq)
                && let Some((old, _)) = self.map.remove(&oldest)
            {
                self.bytes -= old.bytes();
            }
        }
        // Codecs that refresh a preview leave stale order entries; drop them once they dominate.
        if self.order.len() > 2 * self.map.len() + 64 {
            let map = &self.map;
            self.order.retain(|(id, seq)| map.get(id).is_some_and(|(_, s)| s == seq));
        }
    }

    fn get(&self, id: u32) -> Option<PreviewData> {
        self.map.get(&id).map(|(d, _)| d.clone())
    }

    fn remove(&mut self, id: u32) {
        if let Some((old, _)) = self.map.remove(&id) {
            self.bytes -= old.bytes();
        }
    }
}

struct SessionCore {
    id: String,
    engine: Arc<EngineCore>,
    options: SessionOptions,
    me: Weak<SessionCore>,
    store: RwLock<Store>,
    cells: CellBoard,
    cascade: RwLock<Cascade>,
    events: broadcast::Sender<SessionEvent>,
    run_queue: Mutex<VecDeque<u32>>,
    interactive_pending: AtomicUsize,
    registered: AtomicBool,
    held: AtomicBool,
    inflight: Mutex<HashMap<u32, Arc<InflightControl>>>,
    cancel_gen: AtomicU64,
    sniff_queue: Mutex<VecDeque<Range<u32>>>,
    sniffers: AtomicUsize,
    discoveries: Mutex<Vec<Arc<AtomicBool>>>,
    /// Held for a whole walk: walks of one session run one after another, so a folder dropped
    /// twice is deduplicated against a complete first walk.
    walk_lock: Mutex<()>,
    dedupe: Mutex<Dedupe>,
    extras: Mutex<Extras>,
    previews: Mutex<PreviewStore>,
    /// Monitor pixels of the slab showing this session, packed `w << 32 | h`; 0 when the edge is
    /// fixed or there is no viewer ([`Session::set_preview_work_area`]).
    preview_area: AtomicU64,
    /// Preview long edge passed to codecs as `__preview_px`; 0 = no previews. With a work area
    /// it only shrinks as files are added.
    preview_edge: AtomicU32,
    journal: Mutex<Option<Arc<Journal>>>,
    /// Commits share it; undo/redo take it exclusively.
    disk_gate: RwLock<()>,
    pending_apply: AtomicUsize,
    undone: AtomicUsize,
    live_gen: AtomicU64,
    idle_lock: Mutex<()>,
    idle_cv: Condvar,
    idle_emitted: AtomicBool,
}

fn pack_area(w: u32, h: u32) -> u64 {
    (u64::from(w.max(1)) << 32) | u64::from(h.max(1))
}

fn unpack_area(area: u64) -> (u32, u32) {
    ((area >> 32) as u32, area as u32)
}

/// Holds an original's name for its replacement while the original is in the trash; released
/// on drop, whatever the outcome.
struct Reservation<'a> {
    names: &'a Mutex<HashSet<Vec<u8>>>,
    key: Vec<u8>,
}

impl<'a> Reservation<'a> {
    fn new(names: &'a Mutex<HashSet<Vec<u8>>>, path: &Path) -> Reservation<'a> {
        let key = paths::path_key(path);
        lock(names).insert(key.clone());
        Reservation { names, key }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        lock(self.names).remove(&self.key);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

fn initial_cell(group: u8, name: &OsStr, size: u64, status: FileStatus) -> Cell {
    let luma = luma_hash(name.as_encoded_bytes());
    // The sniffer always skips empty files. Publishing them as queued even briefly
    // gives them permanent canvas slots if the UI reads the board during discovery.
    if size == 0 || group == NO_GROUP || status == FileStatus::Unsupported {
        Cell::pack(group, CellState::Final, false, FINAL_HIDDEN, luma, 0)
    } else {
        Cell::pack(group, CellState::Queued, false, 0, luma, 0)
    }
}

fn savings_percent(before: u64, after: u64) -> u8 {
    if before == 0 || after >= before {
        return 0;
    }
    (((before - after) as u128 * 100) / before as u128).min(100) as u8
}

/// Error text for a failed write, with the cases people can fix spelled out.
fn write_error(dir: &Path, e: &io::Error) -> CodecError {
    let where_ = paths::display_path(dir);
    let msg = match e.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            format!("can't write to {}: the folder is read-only or you don't have permission", where_.display())
        }
        io::ErrorKind::StorageFull => format!("can't write to {}: the disk is full", where_.display()),
        _ => format!("can't write to {}: {e}", where_.display()),
    };
    CodecError::Io(msg)
}

fn read_error(path: &Path, e: &io::Error) -> CodecError {
    let p = paths::display_path(path);
    CodecError::Io(match e.kind() {
        io::ErrorKind::NotFound => format!("{} no longer exists", p.display()),
        io::ErrorKind::PermissionDenied => format!("no permission to read {}", p.display()),
        _ => format!("can't read {}: {e}", p.display()),
    })
}

struct JobInfo {
    from_result: bool,
    path: Option<PathBuf>,
    name: OsString,
    group: u8,
    codec: Option<u16>,
}

enum Finish {
    Done { out_len: u64, ssim: Option<f32>, ext: Option<String>, notes: Vec<String> },
    Optimal,
}

struct InflightControl {
    cancel: AtomicBool,
    paused: AtomicBool,
    pause_epoch: AtomicU64,
    progress: AtomicU8,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
}

impl InflightControl {
    fn new() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pause_epoch: AtomicU64::new(0),
            progress: AtomicU8::new(0),
            wait_lock: Mutex::new(()),
            wait_cv: Condvar::new(),
        }
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        self.paused.store(false, Ordering::Release);
        let _g = lock(&self.wait_lock);
        self.wait_cv.notify_all();
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Release);
    }

    fn resume(&self) {
        self.pause_epoch.fetch_add(1, Ordering::AcqRel);
        self.paused.store(false, Ordering::Release);
        let _g = lock(&self.wait_lock);
        self.wait_cv.notify_all();
    }

    fn wait_if_paused(&self, is_cancelled: impl Fn() -> bool) {
        if !self.paused.load(Ordering::Acquire) || is_cancelled() {
            return;
        }
        let mut guard = lock(&self.wait_lock);
        while self.paused.load(Ordering::Acquire) && !is_cancelled() {
            let (g, _) = self.wait_cv.wait_timeout(guard, Duration::from_millis(25)).unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }
}

struct JobSink<'a> {
    core: &'a SessionCore,
    id: u32,
    ctrl: &'a InflightControl,
    generation: u64,
    last: AtomicU8,
    /// Long edge this job's previews are stored at; `None` when nobody looks.
    preview_edge: Option<u32>,
}

impl ProgressSink for JobSink<'_> {
    fn progress(&self, percent: u8) {
        // The codec can finish before the output has been verified and committed.
        let p = percent.min(99);
        self.ctrl.progress.store(p, Ordering::Relaxed);
        if self.last.swap(p, Ordering::Relaxed) != p {
            self.core.cells.update(self.id, |c| if c.state() == CellState::Active { c.with_value(p) } else { c });
        }
    }

    fn preview(&self, preview: Preview<'_>) {
        if let Some(edge) = self.preview_edge {
            self.core.store_preview(self.id, preview, edge);
        }
    }

    fn log(&self, message: &str) {
        tracing::debug!(session = %self.core.id, file = self.id, "{message}");
    }

    fn is_cancelled(&self) -> bool {
        self.ctrl.cancel.load(Ordering::Relaxed)
            || self.core.cancel_gen.load(Ordering::Relaxed) != self.generation
            || self.core.engine.shutting_down.load(Ordering::Relaxed)
    }

    fn is_paused(&self) -> bool {
        self.ctrl.paused.load(Ordering::Acquire)
    }

    fn pause_epoch(&self) -> u64 {
        self.ctrl.pause_epoch.load(Ordering::Acquire)
    }

    fn wait_if_paused(&self) {
        self.ctrl.wait_if_paused(|| self.is_cancelled());
    }
}

impl SessionCore {
    fn arc(&self) -> Option<Arc<SessionCore>> {
        self.me.upgrade()
    }

    fn emit(&self, event: SessionEvent) {
        let _ = self.events.send(event);
    }

    fn busy(&self) {
        self.idle_emitted.store(false, Ordering::Release);
    }

    fn is_idle(&self) -> bool {
        if !lock(&self.discoveries).is_empty()
            || self.sniffers.load(Ordering::Acquire) > 0
            || !lock(&self.sniff_queue).is_empty()
            || !lock(&self.run_queue).is_empty()
            || self.interactive_pending.load(Ordering::Acquire) > 0
            || !lock(&self.inflight).is_empty()
        {
            return false;
        }
        let store = read(&self.store);
        let t = store.totals();
        t.discovered == 0 && t.active == 0 && (t.queued == store.paused || self.held.load(Ordering::Acquire))
    }

    fn check_idle(&self) {
        if self.is_idle() {
            if !self.idle_emitted.swap(true, Ordering::AcqRel) {
                let totals = read(&self.store).totals();
                self.emit(SessionEvent::Idle(totals));
            }
            let _g = lock(&self.idle_lock);
            self.idle_cv.notify_all();
        }
    }

    fn is_video(&self, group: u8) -> bool {
        self.engine.video_group == Some(group)
    }

    // ---- queueing ----

    fn queue(&self, ids: &[u32], interactive: bool) {
        let Some(me) = self.arc() else { return };
        if ids.is_empty() {
            return;
        }
        self.busy();
        if interactive || self.options.priority == Priority::Interactive {
            let groups: Vec<u8> = {
                let s = read(&self.store);
                ids.iter().map(|&i| s.table.group(FileId(i))).collect()
            };
            self.interactive_pending.fetch_add(ids.len(), Ordering::AcqRel);
            self.engine.scheduler.push_interactive(ids.iter().zip(groups).map(|(&id, g)| {
                let runner: Arc<dyn Runner> =
                    Arc::new(InteractiveRunner(InteractiveJobGuard { core: Arc::clone(&me) }));
                Job { runner, file: FileId(id), video: self.is_video(g) }
            }));
        } else {
            lock(&self.run_queue).extend(ids.iter().copied());
            self.engine.scheduler.notify_bulk(me);
        }
    }

    // ---- discovery ----

    fn discover(self: &Arc<Self>, roots: Vec<PathBuf>, cancel: Arc<AtomicBool>) {
        let walk = lock(&self.walk_lock);
        let mut sink = SessionSink {
            core: self,
            cancel: &cancel,
            known: None,
            dir_files: HashMap::new(),
            rerun: Vec::new(),
            files: 0,
            bytes: 0,
            pending: None,
            last_event: Instant::now(),
        };
        let output_pattern = read(&self.engine.global).output().suffix.clone();
        let report = discovery::walk_with_pattern(
            self.engine.scheduler.io_pool(),
            &roots,
            self.options.discovery,
            &output_pattern,
            Arc::clone(&cancel),
            &mut sink,
        );
        sink.flush();
        drop(walk);
        {
            let mut walks = lock(&self.discoveries);
            walks.retain(|c| !Arc::ptr_eq(c, &cancel));
            if walks.is_empty() {
                write(&self.store).pause_new = false;
            }
        }
        self.emit(SessionEvent::DiscoveryFinished(Arc::new(report)));
        self.check_idle();
    }

    /// Path keys of the session's files at or below `root_key` (one pass over the table).
    fn known_under(&self, root_key: &[u8]) -> HashSet<Vec<u8>> {
        let store = read(&self.store);
        let t = &store.table;
        let dirs: Vec<Option<PathBuf>> = (0..t.dir_count())
            .map(|d| t.dir_path(d).filter(|p| paths::is_same_or_ancestor(root_key, &paths::path_key(p))))
            .collect();
        let mut known = HashSet::new();
        for i in 0..t.len() {
            let id = FileId(i);
            if t.has_flag(id, flags::REMOVED) {
                continue;
            }
            if let Some(Some(dir)) = dirs.get(t.dir_of(id) as usize) {
                known.insert(paths::path_key(&dir.join(t.name(id))));
            }
        }
        known
    }

    /// Active inputs in any of the requested directories, indexed in one table scan.
    fn files_in_dirs(&self, include: impl Fn(&[u8]) -> bool) -> HashMap<Vec<u8>, FileId> {
        let store = read(&self.store);
        let t = &store.table;
        let dirs: HashMap<u32, PathBuf> = (0..t.dir_count())
            .filter_map(|d| t.dir_path(d).filter(|p| include(&paths::path_key(p))).map(|p| (d, p)))
            .collect();
        if dirs.is_empty() {
            return HashMap::new();
        }
        (0..t.len())
            .map(FileId)
            .filter(|&id| !t.has_flag(id, flags::REMOVED))
            .filter_map(|id| Some((paths::path_key(&dirs.get(&t.dir_of(id))?.join(t.name(id))), id)))
            .collect()
    }

    fn push_files(
        &self,
        dir: u32,
        files: &[WalkFile],
        skip: &dyn Fn(&OsStr) -> bool,
        cancel: &AtomicBool,
    ) -> Option<Range<u32>> {
        let mut store = write(&self.store);
        // Serialize the last cancellation check with Clear and Stop. A walk can
        // still be returning a directory batch while those commands run.
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let first = store.table.len();
        let mut cells = Vec::with_capacity(files.len());
        for f in files {
            if skip(&f.name) {
                continue;
            }
            let group = self.engine.provisional_group(&f.name);
            let flags = if store.pause_new { flags::PAUSED } else { 0 };
            let new = NewFile { dir, name: &f.name, size: f.size, group, codec: crate::files::NO_CODEC, flags };
            if store.add(new).is_err() {
                tracing::error!(session = %self.id, "file table full; remaining files ignored");
                break;
            }
            let cell = initial_cell(group, &f.name, f.size, FileStatus::Discovered);
            cells.push(if store.pause_new && !cell.is_hidden() { cell.with_value(QUEUED_PAUSED) } else { cell });
        }
        let last = store.table.len();
        if self.cells.extend(cells).is_err() {
            tracing::error!(session = %self.id, "cell board full");
        }
        drop(store);
        (last > first).then_some(first..last)
    }

    fn enqueue_sniff(&self, range: Range<u32>) {
        self.busy();
        {
            let mut q = lock(&self.sniff_queue);
            let mut start = range.start;
            while start < range.end {
                let end = (start + SNIFF_CHUNK).min(range.end);
                q.push_back(start..end);
                start = end;
            }
        }
        self.spawn_sniffers();
    }

    fn spawn_sniffers(&self) {
        let Some(me) = self.arc() else { return };
        let max = (self.engine.scheduler.sizes().io_threads / 2).max(1);
        loop {
            if lock(&self.sniff_queue).is_empty() {
                return;
            }
            let n = self.sniffers.load(Ordering::Acquire);
            if n >= max {
                return;
            }
            if self.sniffers.compare_exchange(n, n + 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                let me = Arc::clone(&me);
                self.engine.scheduler.io_pool().spawn(move || me.sniff_loop());
            }
        }
    }

    fn sniff_loop(self: Arc<Self>) {
        let mut buf = Vec::with_capacity(SNIFF_LEN);
        loop {
            let Some(range) = lock(&self.sniff_queue).pop_front() else { break };
            let mut results = Vec::with_capacity(range.len());
            for i in range {
                let id = FileId(i);
                let path = {
                    let s = read(&self.store);
                    if s.table.has_flag(id, flags::REMOVED) || s.table.status(id) != FileStatus::Discovered {
                        continue;
                    }
                    // Nothing in an empty file to compress; skip the open.
                    if s.table.in_size(id) == 0 {
                        results.push((id, Ok(None)));
                        continue;
                    }
                    s.table.path(id)
                };
                let Some(path) = path else { continue };
                let r = discovery::sniff_path(&self.engine.registry, &path, &mut buf)
                    .map_err(|e| read_error(&path, &e).to_string());
                results.push((id, r));
            }
            self.apply_sniff(results);
        }
        self.sniffers.fetch_sub(1, Ordering::AcqRel);
        if !lock(&self.sniff_queue).is_empty() {
            self.spawn_sniffers();
        }
        self.check_idle();
    }

    fn apply_sniff(&self, results: Vec<(FileId, Result<Option<u16>, String>)>) {
        let (mut supported, mut unsupported) = (0u32, 0u32);
        let mut ready = Vec::new();
        let mut start_ready = Vec::new();
        let mut failed = Vec::new();
        {
            let mut store = write(&self.store);
            for (id, r) in results {
                if store.table.has_flag(id, flags::REMOVED) || store.table.status(id) != FileStatus::Discovered {
                    continue;
                }
                match r {
                    Ok(Some(codec)) => {
                        let group = self.engine.registry.codec(codec).map_or(NO_GROUP, |c| c.group);
                        let start_now = store.table.has_flag(id, flags::REQUEUE);
                        store.mutate(id, |t| {
                            t.set_codec(id, Some(codec));
                            t.set_group(id, group);
                            t.set_status(id, FileStatus::Queued);
                            if start_now {
                                t.set_flag(id, flags::REQUEUE, false);
                            }
                        });
                        let paused = store.table.has_flag(id, flags::PAUSED);
                        let value = if paused { QUEUED_PAUSED } else { 0 };
                        self.cells.update(id.0, |c| c.with_group(group).with_state(CellState::Queued, value));
                        if !paused {
                            if start_now {
                                start_ready.push(id.0);
                            } else {
                                ready.push(id.0);
                            }
                        }
                        supported += 1;
                    }
                    Ok(None) => {
                        store.mutate(id, |t| {
                            t.set_flag(id, flags::PAUSED | flags::REQUEUE, false);
                            t.set_status(id, FileStatus::Unsupported);
                        });
                        self.cells.update(id.0, |c| c.with_state(CellState::Final, FINAL_HIDDEN));
                        unsupported += 1;
                    }
                    Err(message) => {
                        store.mutate(id, |t| {
                            t.set_flag(id, flags::PAUSED | flags::REQUEUE, false);
                            t.set_status(id, FileStatus::Failed);
                        });
                        self.cells.update(id.0, |c| c.with_state(CellState::Final, FINAL_ERROR));
                        failed.push((id.0, message));
                    }
                }
            }
        }
        if !failed.is_empty() {
            let mut x = lock(&self.extras);
            for (id, m) in failed {
                x.errors.insert(id, m);
            }
        }
        if supported + unsupported > 0 {
            self.emit(SessionEvent::CodecsAssigned { supported, unsupported });
        }
        if !self.held.load(Ordering::Acquire) {
            self.queue(&ready, false);
        }
        if !start_ready.is_empty() {
            self.queue(&start_ready, true);
        }
    }

    // ---- running one file ----

    fn run_job(self: &Arc<Self>, id: FileId, threads: usize) {
        let generation = self.cancel_gen.load(Ordering::Acquire);
        let ctrl = Arc::new(InflightControl::new());
        let info = {
            let mut store = write(&self.store);
            let t = &store.table;
            if id.0 >= t.len() || t.has_flag(id, flags::REMOVED | flags::PAUSED) || t.status(id) != FileStatus::Queued {
                None
            } else {
                let info = JobInfo {
                    path: t.path(id),
                    name: t.name(id),
                    group: t.group(id),
                    codec: t.codec(id),
                    from_result: t.has_flag(id, flags::FROM_RESULT),
                };
                store.mutate(id, |t| t.set_status(id, FileStatus::Active));
                // A controller observing Active must already be able to pause or cancel this job.
                lock(&self.inflight).insert(id.0, Arc::clone(&ctrl));
                self.cells.update(id.0, |c| c.with_state(CellState::Active, 0));
                Some(info)
            }
        };
        let Some(info) = info else {
            self.check_idle();
            return;
        };
        let result = self.execute(id, &info, &ctrl, generation, threads);
        self.finish(id, result);
    }

    fn execute(
        &self,
        id: FileId,
        info: &JobInfo,
        ctrl: &InflightControl,
        generation: u64,
        threads: usize,
    ) -> Result<Finish, CodecError> {
        let services = &self.engine.services;
        let codec_index = info.codec.ok_or_else(|| CodecError::Unsupported("no codec handles this file".into()))?;
        let codec =
            services.registry.codec(codec_index).ok_or_else(|| CodecError::Unsupported("codec not loaded".into()))?;
        let (mut config, export) = {
            let settings = read(&self.cascade);
            (
                ResolvedConfig::clone(&settings.resolve(id, info.group, Some(codec_index))),
                settings.exports.get(&id).cloned(),
            )
        };
        if info.from_result || export.is_some() {
            config.set("output", ParamValue::Enum(0));
        }
        config.set(reserved::THREADS, ParamValue::Number(threads.max(1) as f64));
        let preview_edge = self.dispatch_preview_edge();
        if let Some(edge) = preview_edge {
            config.set(reserved::PREVIEW_PX, ParamValue::Number(f64::from(edge)));
        }
        let job = services.scratch.job().map_err(|e| {
            CodecError::Io(format!(
                "can't create a scratch folder in {}: {e}",
                paths::display_path(services.scratch.path()).display()
            ))
        })?;
        let prev = lock(&self.extras).commits.get(&id.0).cloned();
        let memory = lock(&self.extras).inputs.get(&id.0).cloned();
        let name = info.name.to_string_lossy().into_owned();

        let (input, source_meta) = match (&memory, &info.path) {
            (Some(bytes), _) => (InputSource::from_bytes(name.clone(), Arc::clone(bytes), job.path()), None),
            (None, Some(path)) => {
                let source = match prev.as_ref().and_then(|p| p.original_trash.as_ref()) {
                    // Re-running an overwritten file: start again from the untouched original.
                    Some(record) => self.original_in_trash(id, record)?,
                    None => path.clone(),
                };
                let meta = fs::metadata(&source).map_err(|e| read_error(&source, &e))?;
                if prev.is_none() && meta.len() != read(&self.store).table.in_size(id) {
                    write(&self.store).mutate(id, |t| t.set_in_size(id, meta.len()));
                }
                let input = InputSource::from_path(&source, job.path()).map_err(|e| read_error(&source, &e))?;
                (input, Some(meta))
            }
            (None, None) => return Err(CodecError::Other("the file's location is unknown".into())),
        };
        let sink = JobSink { core: self, id: id.0, ctrl, generation, last: AtomicU8::new(0), preview_edge };
        if let Some(plan) = export {
            let export = ExportJob::new(self, &input, &config, &sink);
            return with_host(Arc::clone(&self.engine.host), || {
                let files = plan.prepare(&export)?;
                self.publish_export(id, info, prev.as_ref(), files, &export)
            });
        }
        let outcome =
            with_host(Arc::clone(&self.engine.host), || pipeline::compress(services, codec, &input, &config, &sink))?;
        if sink.is_cancelled() || read(&self.store).table.has_flag(id, flags::REMOVED) {
            if let Some(c) = outcome {
                pipeline::discard(c.output);
            }
            return Err(CodecError::Cancelled);
        }
        let in_ext = output::extension_lowercase(&info.name);
        let Some(out) = outcome else {
            if let Some(prev) = prev {
                self.uncommit(id, info, &prev)?;
            }
            if memory.is_some() {
                lock(&self.extras).outputs.remove(&id.0);
            }
            return Ok(Finish::Optimal);
        };
        // The extension the result ends up with, when it differs from the input's (`tar.zst`).
        let ext = out.format_changed(&in_ext).then(|| {
            output::output_extension(Some(OsStr::new(&in_ext)), &out.extension)
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        let ssim = out.output.ssimulacra2;
        let dimensions = out.output.width.zip(out.output.height);
        let notes = out.output.notes.clone();
        let out_len = out.len;
        if memory.is_some() {
            let bytes: Arc<[u8]> = match out.output.data {
                OutputData::Bytes(b) => b.into(),
                OutputData::File(p) => {
                    let b = fs::read(&p).map_err(|e| read_error(&p, &e))?;
                    let _ = fs::remove_file(&p);
                    b.into()
                }
            };
            let ext_out = ext.clone().unwrap_or(in_ext);
            lock(&self.extras).outputs.insert(id.0, (bytes, ext_out));
        } else {
            self.commit(id, info, prev, out, config.output_mode(), source_meta.as_ref())?;
        }
        // Keep full-resolution result metadata only for viewers, independently of the
        // downsampled preview texture (which may be evicted or show the original).
        if preview_edge.is_some() {
            let mut x = lock(&self.extras);
            if let Some(size) = dimensions {
                x.dimensions.insert(id.0, size);
            } else {
                x.dimensions.remove(&id.0);
            }
        }
        Ok(Finish::Done { out_len, ssim, ext, notes })
    }

    /// Where an overwritten original sits in the trash; the lookup is cached because listing
    /// the trash costs time proportional to its size.
    fn original_in_trash(&self, id: FileId, record: &TrashRecord) -> Result<PathBuf, CodecError> {
        if let Some(p) = record.location.as_ref().filter(|p| p.is_file()) {
            return Ok(p.clone());
        }
        let p = self.engine.trash.locate(record).map_err(|_| {
            CodecError::Other(format!(
                "the original is no longer in the {BIN_NAME}, so it can't be compressed again without losing quality"
            ))
        })?;
        if let Some(t) = lock(&self.extras).commits.get_mut(&id.0).and_then(|c| c.original_trash.as_mut()) {
            t.location = Some(p.clone());
        }
        Ok(p)
    }

    fn journal(&self) -> Result<Arc<Journal>, io::Error> {
        let mut j = lock(&self.journal);
        if let Some(j) = j.as_ref() {
            return Ok(Arc::clone(j));
        }
        let journal = Arc::new(Journal::create(&self.engine.paths, &self.id)?);
        *j = Some(Arc::clone(&journal));
        Ok(journal)
    }

    fn record(&self, id: FileId, original: &Path, in_len: u64, rec: CommitRecord, journal: Option<&Journal>) {
        if let Some(j) = journal {
            let entry = CommitEntry {
                mode: rec.mode,
                original: paths::display_path(original),
                output: paths::display_path(&rec.output),
                original_size: in_len,
                output_size: rec.out_len,
                original_trash: rec.original_trash.clone(),
            };
            if let Err(e) = j.commit(id.0, &entry) {
                tracing::warn!(error = %e, "cannot append to the undo journal");
            }
        }
        let mut x = lock(&self.extras);
        x.dimensions.remove(&id.0);
        x.additional_outputs.remove(&id.0);
        x.commits.insert(id.0, rec);
    }

    /// Publish a new copy unless the user chose Overwrite or the caller owns temporary outputs.
    fn commit(
        &self,
        id: FileId,
        info: &JobInfo,
        prev: Option<CommitRecord>,
        out: Compressed,
        mode: OutputMode,
        source_meta: Option<&fs::Metadata>,
    ) -> Result<(), CodecError> {
        let _gate = read(&self.disk_gate);
        let original = info.path.clone().ok_or_else(|| CodecError::Other("no path".into()))?;
        let dir = original.parent().map(Path::to_path_buf).unwrap_or_default();
        let (stem, in_ext_os) = output::split_name(&info.name);
        let in_ext = in_ext_os.map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        let format_changed = out.format_changed(&in_ext);
        let ext: Option<OsString> = output::output_extension(in_ext_os, &out.extension);
        let in_len = read(&self.store).table.in_size(id);
        let out_len = out.len;

        let out_cfg = read(&self.engine.global).output();
        let target_dir = export::output_directory(&original, mode, &out_cfg.folder, info.from_result)?;
        let suffix = if mode == OutputMode::Beside { out_cfg.suffix.as_str() } else { crate::output::DEFAULT_SUFFIX };
        let (stem, suffix) = if mode == OutputMode::Beside
            && (info.from_result || suffix == output::DEFAULT_SUFFIX)
            && let Some(base) = output::chained_stem(stem, suffix)
        {
            (base.to_owned(), "")
        } else {
            (stem.to_owned(), suffix)
        };

        let mut temp = match out.output.data {
            OutputData::Bytes(b) => {
                let mut t = TempFile::create_in(&target_dir).map_err(|e| write_error(&target_dir, &e))?;
                t.write_all(&b).map_err(|e| write_error(&target_dir, &e))?;
                t
            }
            OutputData::File(p) => TempFile::adopt(&p, &target_dir).map_err(|e| write_error(&target_dir, &e))?,
        };
        if let Some(m) = source_meta {
            let meta_res =
                if out_cfg.preserve_timestamps { temp.copy_metadata_from(m) } else { temp.copy_permissions_from(m) };
            if let Err(e) = meta_res {
                tracing::debug!(error = %e, "could not apply output metadata");
            }
        }
        temp.finish().map_err(|e| write_error(&target_dir, &e))?;
        let commit_mode = match mode {
            OutputMode::Beside => CommitMode::Beside,
            OutputMode::Overwrite => CommitMode::Overwrite,
        };
        let journal = match commit_mode {
            CommitMode::Overwrite => Some(self.journal().map_err(|e| {
                CodecError::Io(format!("can't record undo history ({e}); the original was left unchanged"))
            })?),
            CommitMode::Beside => {
                self.journal().map_err(|e| tracing::warn!(error = %e, "undo journal unavailable")).ok()
            }
        };
        let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        let taken = |p: &Path| lock(&self.engine.replacing).contains(&paths::path_key(p));

        // User-visible copies stay on disk even when the requested name is unchanged.
        if let Some(prev) = prev.as_ref().filter(|p| {
            p.mode == commit_mode
                && match commit_mode {
                    CommitMode::Beside => self.options.reuse_outputs,
                    CommitMode::Overwrite => {
                        !format_changed || paths::path_key(&p.output) != paths::path_key(&original)
                    }
                }
        }) {
            let ours = prev.output_unchanged();
            let prev_name = prev.output.file_name().unwrap_or_default();
            let same_ext = output::written_extension(prev_name)
                == ext.as_ref().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            let same_target =
                prev_matches_target(&prev.output, &target_dir, &stem, ext.as_deref(), commit_mode, suffix);
            let in_place = paths::path_key(&prev.output) == paths::path_key(&original);
            let output = if ours && same_ext && same_target && (in_place || self.options.reuse_outputs) {
                temp.persist(&prev.output, true).map_err(|e| write_error(&target_dir, &e.error))?;
                prev.output.clone()
            } else {
                let p = output::publish_noclobber_with_suffix(
                    temp,
                    &target_dir,
                    &stem,
                    ext.as_deref(),
                    mode,
                    suffix,
                    &taken,
                )
                .map_err(|e| write_error(&target_dir, &e))?;
                if ours && self.options.reuse_outputs {
                    let _ = fs::remove_file(&prev.output);
                }
                p
            };
            let rec = CommitRecord {
                mode: commit_mode,
                out_mtime: mtime(&output),
                output,
                out_len,
                original_trash: prev.original_trash.clone(),
            };
            self.record(id, &original, in_len, rec, journal.as_deref());
            return Ok(());
        }
        // Keep the previous copy undoable until its successor is published.
        if let Some(prev) = &prev
            && prev.mode == CommitMode::Overwrite
        {
            self.uncommit(id, info, prev)?;
        }
        match commit_mode {
            CommitMode::Beside => {
                let output = output::publish_noclobber_with_suffix(
                    temp,
                    &target_dir,
                    &stem,
                    ext.as_deref(),
                    mode,
                    suffix,
                    &taken,
                )
                .map_err(|e| write_error(&target_dir, &e))?;
                let rec = CommitRecord {
                    mode: commit_mode,
                    out_mtime: mtime(&output),
                    output,
                    out_len,
                    original_trash: None,
                };
                self.record(id, &original, in_len, rec, journal.as_deref());
            }
            CommitMode::Overwrite => {
                if let Some(before) = source_meta {
                    let now = fs::metadata(&original).map_err(|e| read_error(&original, &e))?;
                    if now.len() != before.len() || now.modified().ok() != before.modified().ok() {
                        return Err(CodecError::Other(
                            "the file changed while it was being compressed; left as is".into(),
                        ));
                    }
                }
                let journal = journal.as_deref();
                if !format_changed {
                    let _reserved = Reservation::new(&self.engine.replacing, &original);
                    let record = self.engine.trash.delete(&original).map_err(|e| CodecError::Io(e.to_string()))?;
                    // Journal first: a crash before the rename still lets undo put the original back.
                    let mut rec = CommitRecord {
                        mode: commit_mode,
                        output: original.clone(),
                        out_len,
                        out_mtime: None,
                        original_trash: Some(record.clone()),
                    };
                    self.record(id, &original, in_len, rec.clone(), journal);
                    let output = match temp.persist(&original, false) {
                        Ok(()) => original.clone(),
                        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                            output::publish_noclobber_with_suffix(
                                e.temp,
                                &dir,
                                &stem,
                                ext.as_deref(),
                                mode,
                                suffix,
                                &taken,
                            )
                            .map_err(|e| write_error(&dir, &e))?
                        }
                        Err(e) => {
                            drop(e.temp);
                            if let Err(re) = self.engine.trash.restore(&record) {
                                tracing::error!(error = %re, "could not put the original back after a failed write");
                            }
                            if let Some(j) = journal {
                                let _ = j.revert(id.0);
                            }
                            lock(&self.extras).commits.remove(&id.0);
                            return Err(write_error(&dir, &e.error));
                        }
                    };
                    rec.out_mtime = mtime(&output);
                    rec.output = output;
                    self.record(id, &original, in_len, rec, journal);
                } else {
                    let output =
                        output::publish_noclobber_with_suffix(temp, &dir, &stem, ext.as_deref(), mode, suffix, &taken)
                            .map_err(|e| write_error(&dir, &e))?;
                    match self.engine.trash.delete(&original) {
                        Ok(record) => {
                            let rec = CommitRecord {
                                mode: commit_mode,
                                out_mtime: mtime(&output),
                                output,
                                out_len,
                                original_trash: Some(record),
                            };
                            self.record(id, &original, in_len, rec, journal);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&output);
                            return Err(CodecError::Io(e.to_string()));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Detach the previous result and restore an overwritten original if necessary.
    fn uncommit(&self, id: FileId, info: &JobInfo, prev: &CommitRecord) -> Result<(), CodecError> {
        let original = info.path.clone().unwrap_or_default();
        match prev.mode {
            CommitMode::Beside => {
                if self.options.reuse_outputs && prev.output_unchanged() {
                    let _ = fs::remove_file(&prev.output);
                }
            }
            CommitMode::Overwrite => {
                let record =
                    prev.original_trash.as_ref().ok_or_else(|| CodecError::Other("missing trash record".into()))?;
                let exists = fs::symlink_metadata(&prev.output).is_ok();
                if paths::path_key(&prev.output) == paths::path_key(&original) && exists {
                    if !prev.output_unchanged() {
                        return Err(CodecError::Other("the file was edited after Lighter wrote it; left as is".into()));
                    }
                    // Give the previous result a copy name so the original can take its name back.
                    let dir = original.parent().unwrap_or(Path::new("."));
                    let _reserved = Reservation::new(&self.engine.replacing, &original);
                    let taken = |p: &Path| lock(&self.engine.replacing).contains(&paths::path_key(p));
                    let parked = output::keep_as_copy(&prev.output, &taken).map_err(|e| write_error(dir, &e))?;
                    if let Err(e) = self.engine.trash.restore(record) {
                        let _ = output::rename_noreplace(&parked, &prev.output);
                        return Err(CodecError::Io(e.to_string()));
                    }
                } else {
                    self.engine.trash.restore(record).map_err(|e| CodecError::Io(e.to_string()))?;
                }
            }
        }
        if let Some(j) = lock(&self.journal).as_ref() {
            let _ = j.revert(id.0);
        }
        let mut x = lock(&self.extras);
        x.commits.remove(&id.0);
        x.additional_outputs.remove(&id.0);
        x.dimensions.remove(&id.0);
        Ok(())
    }

    fn finish(self: &Arc<Self>, id: FileId, result: Result<Finish, CodecError>) {
        let (status, mut error, notes) = match &result {
            Ok(Finish::Done { notes, .. }) => (FileStatus::Done, None, notes.clone()),
            Ok(Finish::Optimal) => (FileStatus::Optimal, None, Vec::new()),
            Err(CodecError::Cancelled) => (FileStatus::Cancelled, None, Vec::new()),
            Err(e) => (FileStatus::Failed, Some(e.to_string()), Vec::new()),
        };
        let (requeue, final_status) = {
            let mut store = write(&self.store);
            let ctrl_progress = lock(&self.inflight).remove(&id.0).map_or(0, |c| c.progress.load(Ordering::Relaxed));
            let removed = store.table.has_flag(id, flags::REMOVED);
            // A commit that already succeeded wins a race with the user command.
            let paused = result.is_err() && store.table.has_flag(id, flags::PAUSED);
            let stopped = result.is_err() && store.table.has_flag(id, flags::STOPPING);
            let resume = result.is_err() && store.table.has_flag(id, flags::RESUMING);
            let requeue = !removed && !paused && !stopped && (resume || store.table.has_flag(id, flags::REQUEUE));
            if paused || stopped || resume {
                error = None;
            }
            let before = store.table.in_size(id);
            store.mutate(id, |t| {
                if let Ok(Finish::Done { out_len, ssim, ext, .. }) = &result
                    && !t.set_result(id, *out_len, ext.as_deref(), *ssim)
                {
                    tracing::warn!("too many output extensions in one session; extension not recorded");
                }
                t.set_flag(id, flags::REQUEUE | flags::RESUMING | flags::STOPPING, false);
                t.set_flag(id, flags::PAUSED, paused);
                t.set_status(
                    id,
                    if requeue || paused {
                        FileStatus::Queued
                    } else if stopped {
                        FileStatus::Cancelled
                    } else {
                        status
                    },
                );
            });
            let final_status = store.table.status(id);
            let cell = match final_status {
                FileStatus::Done => (CellState::Done, savings_percent(before, store.table.out_size(id))),
                FileStatus::Optimal => (CellState::Final, FINAL_OPTIMAL),
                FileStatus::Failed => (CellState::Final, FINAL_ERROR),
                FileStatus::Cancelled => (CellState::Queued, QUEUED_STOPPED),
                _ if paused => (CellState::Queued, paused_cell_value(ctrl_progress)),
                _ => (CellState::Queued, 0),
            };
            if !removed {
                self.cells.update(id.0, |c| c.with_state(cell.0, cell.1));
            }
            (requeue, final_status)
        };
        {
            let mut x = lock(&self.extras);
            match error {
                Some(e) => x.errors.insert(id.0, e),
                None => x.errors.remove(&id.0),
            };
            if notes.is_empty() {
                x.notes.remove(&id.0);
            } else {
                x.notes.insert(id.0, notes);
            }
        }
        if requeue {
            self.queue(&[id.0], true);
        } else if final_status != FileStatus::Queued {
            self.emit(SessionEvent::FileFinished { file: id, status: final_status });
        }
        self.check_idle();
    }

    /// The preview edge for a job starting now: the fixed edge, or the edge for the
    /// session's file count on its work area, kept if smaller than any used before.
    fn dispatch_preview_edge(&self) -> Option<u32> {
        let area = self.preview_area.load(Ordering::Acquire);
        if area != 0 {
            let files = read(&self.store).totals().files.max(1);
            let edge = preview::preview_edge(files, unpack_area(area)).unwrap_or(0);
            let before = self.preview_edge.fetch_min(edge, Ordering::AcqRel);
            return Some(before.min(edge)).filter(|&e| e > 0);
        }
        Some(self.preview_edge.load(Ordering::Acquire)).filter(|&e| e > 0)
    }

    /// Keeps a codec's preview for the UI. RGBA larger than `edge` is area-averaged down to it
    /// (a codec that ignored `__preview_px`, or one that started before the edge shrank).
    fn store_preview(&self, id: u32, preview: Preview<'_>, edge: u32) {
        let data = match preview {
            Preview::Rgba { width, height, pixels } => {
                let Some((width, height, pixels)) = crate::sandbox::fit_preview(width, height, pixels, edge) else {
                    return;
                };
                if let Some(l) = mean_luma(&pixels) {
                    self.cells.update(id, |c| c.with_luma(l));
                }
                PreviewData::Rgba { width: u32::from(width), height: u32::from(height), pixels: Arc::from(pixels) }
            }
            Preview::Waveform { peaks } => {
                if peaks.is_empty() || peaks.len() > 4096 {
                    return;
                }
                PreviewData::Waveform { peaks: Arc::from(peaks) }
            }
            Preview::PageAspect { width_pt, height_pt, pages } => {
                if !(width_pt.is_finite() && height_pt.is_finite() && width_pt > 0.0 && height_pt > 0.0) {
                    return;
                }
                PreviewData::PageAspect { width_pt, height_pt, pages }
            }
        };
        lock(&self.previews).insert(id, data);
        self.emit(SessionEvent::Preview(FileId(id)));
    }

    // ---- settings ----

    fn in_scope(t: &FileTable, id: FileId, target: Target) -> bool {
        match target {
            Target::File { file, .. } => file == id,
            Target::Session(Scope::All) => t.codec(id).is_some(),
            Target::Session(Scope::Group(g)) => t.group(id) == g,
            Target::Session(Scope::Codec(c)) => t.codec(id) == Some(c),
        }
    }

    fn set_dirty(&self, t: &mut FileTable, id: FileId, on: bool) {
        if t.has_flag(id, flags::DIRTY) != on {
            t.set_flag(id, flags::DIRTY, on);
            if on {
                self.pending_apply.fetch_add(1, Ordering::AcqRel);
            } else {
                self.pending_apply.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn plan_apply(&self, target: Target) -> ApplyPlan {
        {
            let mut store = write(&self.store);
            let ids: Vec<FileId> = match target {
                Target::File { file, .. } if file.0 < store.table.len() => vec![file],
                Target::File { .. } => Vec::new(),
                _ => (0..store.table.len()).map(FileId).collect(),
            };
            for id in ids {
                let t = &store.table;
                if t.has_flag(id, flags::REMOVED) || !Self::in_scope(t, id, target) {
                    continue;
                }
                if matches!(
                    t.status(id),
                    FileStatus::Active
                        | FileStatus::Done
                        | FileStatus::Optimal
                        | FileStatus::Failed
                        | FileStatus::Cancelled
                ) {
                    self.set_dirty(&mut store.table, id, true);
                }
            }
        }
        let ticket = self.live_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let affected = self.pending_apply.load(Ordering::Acquire);
        if affected == 0 {
            return ApplyPlan { affected, mode: ApplyMode::None };
        }
        if affected >= LIVE_APPLY_LIMIT {
            self.emit(SessionEvent::PendingApply { files: affected });
            return ApplyPlan { affected, mode: ApplyMode::Deferred };
        }
        let me = self.me.clone();
        self.engine.scheduler.runtime().spawn(async move {
            tokio::time::sleep(LIVE_APPLY_DEBOUNCE).await;
            let Some(core) = me.upgrade() else { return };
            if core.live_gen.load(Ordering::Acquire) == ticket {
                let _ = tokio::task::spawn_blocking(move || core.apply_now(true)).await;
            }
        });
        ApplyPlan { affected, mode: ApplyMode::Live }
    }

    fn apply_now(&self, live: bool) -> usize {
        let mut ready = Vec::new();
        let mut running = Vec::new();
        {
            let mut store = write(&self.store);
            for i in 0..store.table.len() {
                let id = FileId(i);
                if !store.table.has_flag(id, flags::DIRTY) {
                    continue;
                }
                self.set_dirty(&mut store.table, id, false);
                if store.table.has_flag(id, flags::REMOVED) {
                    continue;
                }
                match store.table.status(id) {
                    FileStatus::Active => {
                        store.mutate(id, |t| {
                            t.set_flag(id, flags::PAUSED | flags::STOPPING | flags::RESUMING, false);
                            t.set_flag(id, flags::REQUEUE, true);
                        });
                        running.push(i);
                    }
                    FileStatus::Done | FileStatus::Optimal | FileStatus::Failed | FileStatus::Cancelled => {
                        if store.table.has_flag(id, flags::UNDONE) {
                            self.undone.fetch_sub(1, Ordering::AcqRel);
                        }
                        store.mutate(id, |t| {
                            t.set_flag(id, flags::UNDONE | flags::PAUSED | flags::STOPPING | flags::RESUMING, false);
                            t.set_status(id, FileStatus::Queued);
                        });
                        ready.push(i);
                    }
                    _ => {}
                }
            }
        }
        {
            let inflight = lock(&self.inflight);
            for i in &running {
                if let Some(ctrl) = inflight.get(i) {
                    ctrl.cancel();
                }
            }
        }
        for &i in &ready {
            self.cells.update(i, |c| c.with_state(CellState::Queued, 0));
        }
        {
            let ready_set: HashSet<u32> = ready.iter().copied().collect();
            lock(&self.extras).errors.retain(|k, _| !ready_set.contains(k));
        }
        let n = ready.len() + running.len();
        self.queue(&ready, live);
        if n > 0 {
            self.emit(SessionEvent::Applied { files: n, live });
        }
        n
    }

    pub(super) fn rerun_ids(&self, ids: &[FileId], interactive: bool) {
        if ids.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        let mut unsniffed = Vec::new();
        let mut resumed = Vec::new();
        {
            let mut store = write(&self.store);
            let inflight = lock(&self.inflight);
            let mut seen = HashSet::with_capacity(ids.len());
            for &id in ids {
                if !seen.insert(id.0) || id.0 >= store.table.len() || store.table.has_flag(id, flags::REMOVED) {
                    continue;
                }
                if store.table.codec(id).is_none() {
                    if store.table.status(id) == FileStatus::Cancelled {
                        store.mutate(id, |t| t.set_status(id, FileStatus::Discovered));
                        unsniffed.push(id.0);
                    }
                    continue;
                }
                match store.table.status(id) {
                    FileStatus::Active => {
                        if store.table.has_flag(id, flags::PAUSED) {
                            store.mutate(id, |t| t.set_flag(id, flags::PAUSED, false));
                            if let Some(ctrl) = inflight.get(&id.0) {
                                ctrl.resume();
                                resumed.push((id.0, ctrl.progress.load(Ordering::Relaxed)));
                            }
                        }
                    }
                    FileStatus::Done
                    | FileStatus::Optimal
                    | FileStatus::Failed
                    | FileStatus::Cancelled
                    | FileStatus::Queued => {
                        if store.table.has_flag(id, flags::UNDONE) {
                            self.undone.fetch_sub(1, Ordering::AcqRel);
                        }
                        self.set_dirty(&mut store.table, id, false);
                        store.mutate(id, |t| {
                            t.set_flag(
                                id,
                                flags::PAUSED | flags::STOPPING | flags::RESUMING | flags::REQUEUE | flags::UNDONE,
                                false,
                            );
                            t.set_status(id, FileStatus::Queued);
                        });
                        ready.push(id.0);
                    }
                    _ => {}
                }
            }
        }
        for (i, progress) in resumed {
            self.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Active, progress) });
        }
        for &i in &ready {
            self.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, 0) });
        }
        if !ready.is_empty() {
            let ready_set: HashSet<u32> = ready.iter().copied().collect();
            lock(&self.extras).errors.retain(|k, _| !ready_set.contains(k));
            self.queue(&ready, interactive);
        }
        let mut run: Option<Range<u32>> = None;
        for i in unsniffed {
            run = match run {
                Some(r) if r.end == i => Some(r.start..i + 1),
                Some(r) => {
                    self.enqueue_sniff(r);
                    Some(i..i + 1)
                }
                None => Some(i..i + 1),
            };
        }
        if let Some(r) = run {
            self.enqueue_sniff(r);
        }
        self.check_idle();
    }

    fn set_pip(&self, target: Target) {
        if let Target::File { file, .. } = target {
            let has = read(&self.cascade).has_file_overrides(file);
            write(&self.store).table.set_flag(file, flags::FILE_OVERRIDE, has);
            self.cells.update(file.0, |c| c.with_pip(has));
        }
    }

    fn wait_inflight(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        while !lock(&self.inflight).is_empty() {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return false;
            }
            let g = lock(&self.idle_lock);
            let _ = self.idle_cv.wait_timeout(g, Duration::from_millis(20));
        }
        true
    }
}

struct InteractiveJobGuard {
    core: Arc<SessionCore>,
}

impl Drop for InteractiveJobGuard {
    fn drop(&mut self) {
        self.core.interactive_pending.fetch_sub(1, Ordering::AcqRel);
        self.core.check_idle();
    }
}

struct InteractiveRunner(InteractiveJobGuard);

impl Runner for InteractiveRunner {
    fn run(&self, file: FileId, threads: usize) {
        self.0.core.run_job(file, threads);
    }
}

impl Runner for SessionCore {
    fn run(&self, file: FileId, threads: usize) {
        if let Some(me) = self.arc() {
            me.run_job(file, threads);
        }
    }
}

impl BulkSource for SessionCore {
    fn pop_bulk(&self) -> Option<(FileId, bool)> {
        let mut q = lock(&self.run_queue);
        let store = read(&self.store);
        while let Some(i) = q.pop_front() {
            let id = FileId(i);
            if i < store.table.len()
                && !store.table.has_flag(id, flags::REMOVED | flags::PAUSED)
                && store.table.status(id) == FileStatus::Queued
            {
                return Some((id, self.is_video(store.table.group(id))));
            }
        }
        None
    }

    fn queued(&self) -> usize {
        lock(&self.run_queue).len()
    }

    fn as_runner(self: Arc<Self>) -> Arc<dyn Runner> {
        self
    }

    fn registered(&self) -> &AtomicBool {
        &self.registered
    }
}

struct SessionSink<'a> {
    core: &'a Arc<SessionCore>,
    cancel: &'a AtomicBool,
    /// Path keys of files already in the session under the current root, when it overlaps
    /// something added before (dropping the same folder again adds only new files).
    known: Option<HashSet<Vec<u8>>>,
    /// Existing session files per folder (by folder path key), built on the first explicitly named
    /// file of that folder that may already be in the session.
    dir_files: HashMap<Vec<u8>, HashMap<Vec<u8>, FileId>>,
    /// Existing files re-dropped explicitly after settling/stopping/pausing; rerun in place on flush.
    rerun: Vec<FileId>,
    files: u64,
    bytes: u64,
    pending: Option<Range<u32>>,
    last_event: Instant,
}

impl SessionSink<'_> {
    fn added(&mut self, range: Range<u32>) {
        self.pending = match self.pending.take() {
            Some(p) if p.end == range.start => Some(p.start..range.end),
            Some(p) => {
                self.core.emit(SessionEvent::FilesAdded { first: FileId(p.start), count: p.end - p.start });
                Some(range.clone())
            }
            None => Some(range.clone()),
        };
        self.core.enqueue_sniff(range);
        if self.last_event.elapsed() >= EVENT_INTERVAL {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(p) = self.pending.take() {
            self.core.emit(SessionEvent::FilesAdded { first: FileId(p.start), count: p.end - p.start });
        }
        if !self.rerun.is_empty() {
            let rerun = std::mem::take(&mut self.rerun);
            self.core.rerun_ids(&rerun, true);
        }
        self.core.emit(SessionEvent::Discovery { files: self.files, bytes: self.bytes });
        self.last_event = Instant::now();
    }
}

impl WalkSink for SessionSink<'_> {
    fn directory(&mut self, dir: DirName<'_>) -> Option<u32> {
        match dir {
            DirName::Root(path) => {
                let key = paths::path_key(path);
                let overlaps = {
                    let mut d = lock(&self.core.dedupe);
                    let overlaps = d
                        .roots
                        .iter()
                        .any(|r| paths::is_same_or_ancestor(r, &key) || paths::is_same_or_ancestor(&key, r))
                        || d.explicit.iter().any(|e| paths::is_same_or_ancestor(&key, e));
                    if !d.roots.contains(&key) {
                        d.roots.push(key.clone());
                    }
                    overlaps
                };
                self.known = overlaps.then(|| self.core.known_under(&key));
                write(&self.core.store).table.intern_root_dir(path).ok()
            }
            DirName::Child { parent, name } => write(&self.core.store).table.add_subdir(parent, name).ok(),
        }
    }

    fn files(&mut self, dir: u32, files: &[WalkFile]) {
        self.files += files.len() as u64;
        self.bytes += files.iter().map(|f| f.size).sum::<u64>();
        let dir_path = if self.known.is_some() { read(&self.core.store).table.dir_path(dir) } else { None };
        let known = self.known.as_ref();
        let skip = |name: &OsStr| match (known, &dir_path) {
            (Some(set), Some(d)) => set.contains(&paths::path_key(&d.join(name))),
            _ => false,
        };
        if let Some(range) = self.core.push_files(dir, files, &skip, self.cancel) {
            self.added(range);
        }
    }

    fn explicit_file(&mut self, path: &Path, size: u64) {
        let key = paths::path_key(path);
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return };
        let seen = {
            let mut d = lock(&self.core.dedupe);
            let seen = d.explicit.contains(&key) || d.roots.iter().any(|r| paths::is_same_or_ancestor(r, &key));
            d.explicit.insert(key.clone());
            seen
        };
        let parent_key = paths::path_key(parent);
        // Only a path seen before can be in the session (a removed file comes back when dropped
        // again). The folder's files are listed once per walk, so re-dropping a multi-selection
        // of n files costs O(n + table), not O(n × table).
        if seen {
            let core = self.core;
            let known =
                self.dir_files.entry(parent_key.clone()).or_insert_with(|| core.files_in_dirs(|key| key == parent_key));
            if let Some(&existing_id) = known.get(&key) {
                let should_rerun = {
                    let store = read(&core.store);
                    !store.table.has_flag(existing_id, flags::REMOVED)
                        && (store.table.has_flag(existing_id, flags::PAUSED)
                            || matches!(
                                store.table.status(existing_id),
                                FileStatus::Done | FileStatus::Optimal | FileStatus::Failed | FileStatus::Cancelled
                            ))
                };
                if should_rerun {
                    self.rerun.push(existing_id);
                }
                return;
            }
        }
        self.files += 1;
        self.bytes += size;
        let Ok(dir) = write(&self.core.store).table.intern_root_dir(parent) else { return };
        let file = WalkFile { name: name.to_os_string(), size };
        if let Some(range) = self.core.push_files(dir, std::slice::from_ref(&file), &|_| false, self.cancel) {
            let first = FileId(range.start);
            write(&self.core.store).table.set_flag(first, flags::EXPLICIT, true);
            if let Some(known) = self.dir_files.get_mut(&parent_key) {
                known.insert(key, first);
            }
            self.added(range);
        }
    }
}

// ------------------------------------------------------------------------------------------
// Session API
// ------------------------------------------------------------------------------------------

/// One batch of files. Cheap to clone; all methods are safe to call from any thread and none
/// waits for compression.
#[derive(Clone)]
pub struct Session(Arc<SessionCore>);

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("id", &self.0.id).finish()
    }
}

impl Session {
    /// Stable id (`lighter://undo/<id>`, journal file name).
    pub fn id(&self) -> &str {
        &self.0.id
    }

    pub fn options(&self) -> SessionOptions {
        self.0.options
    }

    /// Adds files and folders. Returns immediately; walking, identification and compression
    /// continue in the background ([`SessionEvent::FilesAdded`], [`SessionEvent::DiscoveryFinished`]).
    /// Paths already in the session are not added twice.
    pub fn add_paths<I, P>(&self, paths: I)
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        let roots: Vec<PathBuf> = paths.into_iter().map(Into::into).collect();
        if roots.is_empty() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        lock(&self.0.discoveries).push(Arc::clone(&cancel));
        self.0.busy();
        let core = Arc::clone(&self.0);
        let spawned = std::thread::Builder::new().name("lighter-discovery".into()).spawn({
            let core = Arc::clone(&core);
            let roots = roots.clone();
            let cancel = Arc::clone(&cancel);
            move || core.discover(roots, cancel)
        });
        if spawned.is_err() {
            core.discover(roots, cancel);
        }
    }

    /// Adds an in-memory file (clipboard, stdin, upload). Identified immediately and queued
    /// ahead of batch work; the result is kept in memory ([`Session::output_bytes`]).
    pub fn add_bytes(&self, name: &str, bytes: impl Into<Arc<[u8]>>) -> Result<FileId, TableFull> {
        let bytes: Arc<[u8]> = bytes.into();
        let name = Path::new(name).file_name().map(OsStr::to_os_string).unwrap_or_else(|| OsString::from("pasted"));
        let header = &bytes[..bytes.len().min(SNIFF_LEN)];
        let codec = if bytes.is_empty() {
            None
        } else {
            self.0.engine.registry.sniff(header, &name.to_string_lossy()).map(|c| (c.index, c.group))
        };
        let (group, codec_index, status) = match codec {
            Some((c, g)) => (g, c, FileStatus::Queued),
            None => (self.0.engine.provisional_group(&name), crate::files::NO_CODEC, FileStatus::Unsupported),
        };
        let id = {
            let mut store = write(&self.0.store);
            let new = NewFile {
                dir: NO_DIR,
                name: &name,
                size: bytes.len() as u64,
                group,
                codec: codec_index,
                flags: flags::IN_MEMORY | flags::EXPLICIT | status as u16,
            };
            let id = store.add(new)?;
            self.0.cells.extend([initial_cell(group, &name, bytes.len() as u64, status)]).map_err(|_| TableFull)?;
            id
        };
        lock(&self.0.extras).inputs.insert(id.0, bytes);
        self.0.emit(SessionEvent::FilesAdded { first: id, count: 1 });
        if status == FileStatus::Queued && !self.0.held.load(Ordering::Acquire) {
            self.0.queue(&[id.0], true);
        } else {
            self.0.check_idle();
        }
        Ok(id)
    }

    /// Changes whether newly added or held files start compressing automatically.
    pub fn set_auto_start(&self, auto_start: bool) {
        let was_held = self.0.held.swap(!auto_start, Ordering::AcqRel);
        if auto_start && was_held {
            self.start();
        } else {
            self.0.check_idle();
        }
    }

    /// Starts (or resumes after [`Session::cancel`]) a session created with `auto_start: false`.
    pub fn start(&self) {
        self.0.held.store(false, Ordering::Release);
        let mut ready = Vec::new();
        let mut unsniffed = Vec::new();
        {
            let mut store = write(&self.0.store);
            for i in 0..store.table.len() {
                let id = FileId(i);
                if store.table.has_flag(id, flags::REMOVED | flags::UNDONE | flags::PAUSED) {
                    continue;
                }
                match store.table.status(id) {
                    FileStatus::Queued => ready.push(i),
                    FileStatus::Cancelled if store.table.codec(id).is_some() => {
                        store.mutate(id, |t| t.set_status(id, FileStatus::Queued));
                        self.0.cells.update(i, |c| c.with_state(CellState::Queued, 0));
                        ready.push(i);
                    }
                    FileStatus::Cancelled => {
                        store.mutate(id, |t| t.set_status(id, FileStatus::Discovered));
                        unsniffed.push(i);
                    }
                    _ => {}
                }
            }
        }
        lock(&self.0.run_queue).clear();
        self.0.queue(&ready, false);
        let mut run: Option<Range<u32>> = None;
        for i in unsniffed {
            run = match run {
                Some(r) if r.end == i => Some(r.start..i + 1),
                Some(r) => {
                    self.0.enqueue_sniff(r);
                    Some(i..i + 1)
                }
                None => Some(i..i + 1),
            };
        }
        if let Some(r) = run {
            self.0.enqueue_sniff(r);
        }
        self.0.check_idle();
    }

    pub fn len(&self) -> u32 {
        read(&self.0.store).table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn totals(&self) -> Totals {
        read(&self.0.store).totals()
    }

    /// Totals of one group ([`NO_GROUP`] for files not yet identified).
    pub fn group_totals(&self, group: u8) -> Totals {
        let s = read(&self.0.store);
        s.groups[s.bucket(group)]
    }

    /// Files and bytes per codec (index = registry codec index), for the codec chips.
    pub fn codec_counts(&self) -> Vec<(u16, Count)> {
        read(&self.0.store)
            .codecs
            .iter()
            .enumerate()
            .filter(|(_, c)| c.files > 0)
            .map(|(i, c)| (i as u16, *c))
            .collect()
    }

    /// Everything about one file.
    pub fn file(&self, id: FileId) -> Option<FileInfo> {
        let store = read(&self.0.store);
        let t = &store.table;
        if id.0 >= t.len() || t.has_flag(id, flags::REMOVED) {
            return None;
        }
        let x = lock(&self.0.extras);
        let group = t.group(id);
        Some(FileInfo {
            id,
            name: t.name(id),
            path: t.path(id),
            group: (group != NO_GROUP).then_some(group),
            codec: t.codec(id),
            status: t.status(id),
            size_before: t.in_size(id),
            size_after: t.out_size(id),
            ssim: t.ssim(id),
            output: x.commits.get(&id.0).map(|c| c.output.clone()),
            output_extension: t.out_extension(id).map(|e| e.to_string_lossy().into_owned()),
            error: x.errors.get(&id.0).cloned(),
            notes: x.notes.get(&id.0).cloned().unwrap_or_default(),
            has_override: t.has_flag(id, flags::FILE_OVERRIDE),
            in_memory: t.has_flag(id, flags::IN_MEMORY),
            replaced_original: x.commits.get(&id.0).is_some_and(|c| c.mode == CommitMode::Overwrite),
            undone: t.has_flag(id, flags::UNDONE),
        })
    }

    /// Files in `range` (removed ones skipped).
    pub fn files(&self, range: Range<u32>) -> Vec<FileInfo> {
        let end = range.end.min(self.len());
        (range.start..end).filter_map(|i| self.file(FileId(i))).collect()
    }

    pub fn name(&self, id: FileId) -> Option<OsString> {
        let s = read(&self.0.store);
        (id.0 < s.table.len()).then(|| s.table.name(id))
    }

    pub fn path(&self, id: FileId) -> Option<PathBuf> {
        let s = read(&self.0.store);
        if id.0 < s.table.len() { s.table.path(id) } else { None }
    }

    /// Files that failed, with their messages (files removed from the session excluded).
    pub fn errors(&self) -> Vec<(FileId, String)> {
        let store = read(&self.0.store);
        let mut v: Vec<_> = lock(&self.0.extras)
            .errors
            .iter()
            .filter(|(k, _)| **k < store.table.len() && !store.table.has_flag(FileId(**k), flags::REMOVED))
            .map(|(k, m)| (FileId(*k), m.clone()))
            .collect();
        v.sort_by_key(|(id, _)| id.0);
        v
    }

    /// Display dimensions reported by the completed encoder for a viewed file.
    pub fn output_dimensions(&self, id: FileId) -> Option<(u32, u32)> {
        let store = read(&self.0.store);
        let table = &store.table;
        if id.0 >= table.len() || table.status(id) != FileStatus::Done || table.has_flag(id, flags::REMOVED) {
            return None;
        }
        lock(&self.0.extras).dimensions.get(&id.0).copied()
    }

    /// Result of an in-memory file: bytes and extension.
    pub fn output_bytes(&self, id: FileId) -> Option<(Arc<[u8]>, String)> {
        lock(&self.0.extras).outputs.get(&id.0).cloned()
    }

    /// Original of an in-memory file, shared for a clipboard export or split comparison.
    pub fn input_bytes(&self, id: FileId) -> Option<Arc<[u8]>> {
        lock(&self.0.extras).inputs.get(&id.0).cloned()
    }

    /// The input for a read-only comparison after a commit. Looking in the Recycle Bin can
    /// block, so call from a worker. Never substitute an overwritten result for the original.
    pub fn original_path(&self, id: FileId) -> Option<PathBuf> {
        let info = self.file(id)?;
        let record = lock(&self.0.extras).commits.get(&id.0).and_then(|c| c.original_trash.clone());
        match record {
            Some(r) if !info.undone => self.0.original_in_trash(id, &r).ok(),
            _ => info.path,
        }
    }

    /// The latest preview a codec delivered for the file.
    pub fn preview(&self, id: FileId) -> Option<PreviewData> {
        lock(&self.0.previews).get(id.0)
    }

    /// Tells the session it is shown on a monitor whose work area is `width × height` physical
    /// pixels (the browser mirror: screen size times device pixel ratio), so it sizes previews
    /// using [`preview::preview_edge`]: each job asks its codec for the edge
    /// that suits the session's file count at that moment, which only shrinks as files are
    /// added, and none beyond 100 files. Call it once when the session is created; window
    /// resizes and monitor moves do not change it. `None` (the default: CLI, API) means nobody
    /// looks, and codecs skip previews entirely.
    pub fn set_preview_work_area(&self, work_area: Option<(u32, u32)>) {
        let core = &self.0;
        match work_area {
            Some((w, h)) => {
                core.preview_edge.store(MAX_PREVIEW_EDGE, Ordering::Release);
                core.preview_area.store(pack_area(w, h), Ordering::Release);
            }
            None => {
                core.preview_area.store(0, Ordering::Release);
                core.preview_edge.store(0, Ordering::Release);
            }
        }
    }

    /// Asks every job for previews of exactly this long edge (clamped to 64-2048) instead of
    /// sizing them from a work area: a client that draws all files at one size. `None` turns
    /// previews off. Applies to jobs that start afterwards.
    pub fn set_preview_long_edge(&self, px: Option<u32>) {
        let core = &self.0;
        core.preview_area.store(0, Ordering::Release);
        let v = px.map_or(0, |p| p.clamp(MIN_PREVIEW_EDGE, MAX_PREVIEW_EDGE));
        core.preview_edge.store(v, Ordering::Release);
    }

    /// The long edge the next job asks its codec for (`__preview_px`), `None` for no previews.
    pub fn preview_long_edge(&self) -> Option<u32> {
        let core = &self.0;
        let edge = core.preview_edge.load(Ordering::Acquire);
        let area = core.preview_area.load(Ordering::Acquire);
        let edge = if area == 0 {
            edge
        } else {
            let files = read(&core.store).totals().files.max(1);
            edge.min(preview::preview_edge(files, unpack_area(area)).unwrap_or(0))
        };
        (edge > 0).then_some(edge)
    }

    /// The packed cells (snapshot, subscribe, memory).
    pub fn cells(&self) -> &CellBoard {
        &self.0.cells
    }

    /// Session events. A receiver that falls more than [`EVENT_CAPACITY`] behind gets
    /// `Lagged` and should re-read state through the queries.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.0.events.subscribe()
    }

    /// The effective value of a setting in a compartment.
    pub fn lookup(&self, view: View, key: &str) -> Option<Lookup> {
        read(&self.0.cascade).lookup(view, key)
    }

    pub fn lookup_all(&self, view: View) -> Vec<Lookup> {
        read(&self.0.cascade).lookup_all(view)
    }

    /// The configuration a file will run with.
    pub fn resolved(&self, id: FileId) -> Option<Arc<lighter_plugin_sdk::ResolvedConfig>> {
        let (group, codec, from_result) = {
            let s = read(&self.0.store);
            if id.0 >= s.table.len() {
                return None;
            }
            (s.table.group(id), s.table.codec(id), s.table.has_flag(id, flags::FROM_RESULT))
        };
        let cascade = read(&self.0.cascade);
        let mut config = cascade.resolve(id, group, codec);
        if from_result || cascade.exports.contains_key(&id) {
            Arc::make_mut(&mut config).set("output", ParamValue::Enum(0));
        }
        Some(config)
    }

    /// Sets a session or file override. Files that already ran are re-run live (fewer than
    /// [`LIVE_APPLY_LIMIT`]) or on [`Session::apply`].
    pub fn set_override(&self, target: Target, key: &str, value: ParamValue) -> Result<ApplyPlan, CascadeError> {
        write(&self.0.cascade).set(target, key, value)?;
        self.0.set_pip(target);
        Ok(self.0.plan_apply(target))
    }

    /// [`Session::set_override`] from user text (`2MB`, `aggressive`).
    pub fn set_override_text(&self, target: Target, key: &str, text: &str) -> Result<ApplyPlan, CascadeError> {
        write(&self.0.cascade).set_text(target, key, text)?;
        self.0.set_pip(target);
        Ok(self.0.plan_apply(target))
    }

    /// Removes one override (`Some(key)`) or every override of the target (`None`).
    pub fn reset_override(&self, target: Target, key: Option<&str>) -> ApplyPlan {
        let changed = {
            let mut c = write(&self.0.cascade);
            match key {
                Some(k) => c.reset_key(target, k),
                None => c.reset(target),
            }
        };
        self.0.set_pip(target);
        if changed { self.0.plan_apply(target) } else { ApplyPlan { affected: 0, mode: ApplyMode::None } }
    }

    /// Finished files waiting to re-run after settings changes.
    pub fn pending_apply(&self) -> usize {
        self.0.pending_apply.load(Ordering::Acquire)
    }

    /// Re-runs every file waiting for new settings (the `Apply` button). Returns how many.
    pub fn apply(&self) -> usize {
        self.0.apply_now(false)
    }

    /// Stops everything: discovery, identification, queued and running jobs. Finished results
    /// stay. [`Session::start`] resumes.
    pub fn cancel(&self) {
        let core = &self.0;
        core.cancel_gen.fetch_add(1, Ordering::AcqRel);
        for c in lock(&core.discoveries).iter() {
            c.store(true, Ordering::Release);
        }
        lock(&core.sniff_queue).clear();
        core.drop_queued();
        {
            let mut store = write(&core.store);
            store.pause_new = false;
            for i in 0..store.table.len() {
                let id = FileId(i);
                core.set_dirty(&mut store.table, id, false);
                core.stop_job(&mut store, id);
            }
        }
        core.check_idle();
    }

    /// Cancels one file (queued or running).
    pub fn cancel_file(&self, id: FileId) {
        {
            let mut store = write(&self.0.store);
            if id.0 >= store.table.len() {
                return;
            }
            self.0.stop_job(&mut store, id);
        }
        self.0.check_idle();
    }

    /// Takes files out of the session. Files on disk are never touched.
    pub fn remove_files(&self, ids: &[FileId]) -> usize {
        let mut removed = 0;
        {
            let mut store = write(&self.0.store);
            for &id in ids {
                if id.0 >= store.table.len() || store.table.has_flag(id, flags::REMOVED) {
                    continue;
                }
                self.0.set_dirty(&mut store.table, id, false);
                if store.table.has_flag(id, flags::UNDONE) {
                    self.0.undone.fetch_sub(1, Ordering::AcqRel);
                }
                store.mutate(id, |t| t.set_flag(id, flags::REMOVED, true));
                removed += 1;
            }
        }
        {
            let mut cascade = write(&self.0.cascade);
            let inflight = lock(&self.0.inflight);
            let mut previews = lock(&self.0.previews);
            for &id in ids {
                cascade.forget_file(id);
                previews.remove(id.0);
                if let Some(ctrl) = inflight.get(&id.0) {
                    ctrl.cancel();
                }
                self.0.cells.update(id.0, |c| c.with_state(CellState::Final, FINAL_HIDDEN));
            }
        }
        self.0.check_idle();
        removed
    }

    /// True when nothing runs or waits.
    pub fn is_idle(&self) -> bool {
        self.0.is_idle()
    }

    /// Blocks until idle or `timeout`. For CLIs and tests; UIs use events.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        // `None`: a timeout too large to represent waits forever.
        let deadline = Instant::now().checked_add(timeout);
        loop {
            if self.0.is_idle() {
                return true;
            }
            let left = match deadline {
                Some(d) => match d.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => return false,
                },
                None => Duration::MAX,
            };
            let g = lock(&self.0.idle_lock);
            let _ = self.0.idle_cv.wait_timeout(g, left.min(Duration::from_millis(25)));
        }
    }

    /// Undo history on disk, once anything was written.
    pub fn journal_path(&self) -> Option<PathBuf> {
        lock(&self.0.journal).as_ref().map(|j| j.path().to_path_buf())
    }

    pub fn can_undo(&self) -> bool {
        !lock(&self.0.extras).commits.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        self.0.undone.load(Ordering::Acquire) > 0
    }

    /// Reverts the session's written results: originals come back from the trash, outputs go
    /// to it. Stops running work first.
    pub fn undo(&self) -> Result<UndoReport, UndoError> {
        self.cancel();
        self.0.wait_inflight(Duration::from_secs(120));
        let core = &self.0;
        let journal = lock(&core.journal).clone().ok_or(UndoError::Nothing("undo"))?;
        journal.sync().map_err(|source| UndoError::Io { path: journal.path().to_path_buf(), source })?;
        let mut state = undo::read_state(journal.path())
            .map_err(|source| UndoError::Io { path: journal.path().to_path_buf(), source })?;
        if state.applied() == 0 {
            return Err(UndoError::Nothing("undo"));
        }
        let report = {
            let _gate = write(&core.disk_gate);
            undo::undo(&core.engine.trash, Some(&journal), &mut state.files)
        };
        let mut changed = Vec::new();
        {
            let mut store = write(&core.store);
            let mut x = lock(&core.extras);
            for &key in state.files.keys() {
                let Ok(fid) = u32::try_from(key) else { continue };
                let id = FileId(fid);
                if fid >= store.table.len()
                    || store.table.has_flag(id, flags::UNDONE)
                    || !state.parts(fid).any(|p| p.undone)
                {
                    continue;
                }
                store.mutate(id, |t| {
                    t.set_status(id, FileStatus::Cancelled);
                    t.set_flag(id, flags::UNDONE, true);
                });
                x.commits.remove(&fid);
                core.undone.fetch_add(1, Ordering::AcqRel);
                changed.push(fid);
            }
        }
        for fid in changed {
            core.cells.update(fid, |c| c.with_state(CellState::Queued, 0));
        }
        core.emit(SessionEvent::Undone(report.clone()));
        core.check_idle();
        Ok(report)
    }

    /// Re-applies what [`Session::undo`] reverted.
    pub fn redo(&self) -> Result<UndoReport, UndoError> {
        let core = &self.0;
        let journal = lock(&core.journal).clone().ok_or(UndoError::Nothing("redo"))?;
        journal.sync().map_err(|source| UndoError::Io { path: journal.path().to_path_buf(), source })?;
        let mut state = undo::read_state(journal.path())
            .map_err(|source| UndoError::Io { path: journal.path().to_path_buf(), source })?;
        if state.undone() == 0 {
            return Err(UndoError::Nothing("redo"));
        }
        let report = {
            let _gate = write(&core.disk_gate);
            undo::redo(&core.engine.trash, Some(&journal), &mut state.files)
        };
        let mut changed = Vec::new();
        {
            let mut store = write(&core.store);
            let mut x = lock(&core.extras);
            for (&key, jf) in &state.files {
                let Ok(fid) = u32::try_from(key) else { continue };
                let id = FileId(fid);
                if fid >= store.table.len()
                    || !store.table.has_flag(id, flags::UNDONE)
                    || state.parts(fid).any(|p| p.undone)
                {
                    continue;
                }
                let total = state.parts(fid).map(|p| p.entry.output_size).sum::<u64>();
                let original_ext = output::extension_lowercase(jf.entry.original.file_name().unwrap_or_default());
                let out_ext = output::written_extension(jf.entry.output.file_name().unwrap_or_default());
                let ext = (out_ext != original_ext && !out_ext.is_empty()).then_some(out_ext);
                let ssim = store.table.ssim(id);
                store.mutate(id, |t| {
                    t.set_flag(id, flags::UNDONE, false);
                    t.set_result(id, total, ext.as_deref(), ssim);
                    t.set_status(id, FileStatus::Done);
                });
                x.commits.insert(
                    fid,
                    CommitRecord {
                        mode: jf.entry.mode,
                        output: jf.entry.output.clone(),
                        out_len: jf.entry.output_size,
                        out_mtime: fs::metadata(&jf.entry.output).and_then(|m| m.modified()).ok(),
                        original_trash: jf.entry.original_trash.clone(),
                    },
                );
                core.undone.fetch_sub(1, Ordering::AcqRel);
                changed.push((fid, savings_percent(jf.entry.original_size, total)));
            }
        }
        for (fid, pct) in changed {
            core.cells.update(fid, |c| c.with_state(CellState::Done, pct));
        }
        core.emit(SessionEvent::Redone(report.clone()));
        Ok(report)
    }
}

fn prev_matches_target(
    prev: &Path,
    target_dir: &Path,
    stem: &OsStr,
    ext: Option<&OsStr>,
    mode: CommitMode,
    suffix: &str,
) -> bool {
    let Some(parent) = prev.parent() else { return false };
    if paths::path_key(parent) != paths::path_key(target_dir) {
        return false;
    }
    if mode != CommitMode::Beside {
        return true;
    }
    let Some(prev_name) = prev.file_name() else { return false };
    let expected1 = output::candidate_name_with_suffix(stem, ext, OutputMode::Beside, suffix, 1);
    let expected_stem = output::split_name(&expected1).0.as_encoded_bytes();
    let prev_stem = output::split_name(prev_name).0.as_encoded_bytes();
    prev_stem == expected_stem
        || prev_stem
            .strip_prefix(expected_stem)
            .and_then(|rest| rest.strip_prefix(b" ("))
            .and_then(|rest| rest.strip_suffix(b")"))
            .is_some_and(|digits| !digits.is_empty() && digits.iter().all(u8::is_ascii_digit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn savings_and_cells() {
        assert_eq!(savings_percent(100, 15), 85);
        assert_eq!(savings_percent(0, 0), 0);
        assert_eq!(savings_percent(100, 100), 0);
        assert_eq!(savings_percent(u64::MAX, 1), 99);
        let c = initial_cell(2, OsStr::new("a.png"), 1, FileStatus::Discovered);
        assert_eq!((c.group(), c.state()), (2, CellState::Queued));
        assert!(initial_cell(2, OsStr::new("a.png"), 0, FileStatus::Discovered).is_hidden());
        assert!(initial_cell(NO_GROUP, OsStr::new("x"), 1, FileStatus::Discovered).is_hidden());
        assert!(initial_cell(1, OsStr::new("x"), 1, FileStatus::Unsupported).is_hidden());
    }

    #[test]
    fn preview_budget_evicts_oldest() {
        let mut s = PreviewStore::default();
        let big = || PreviewData::Rgba { width: 256, height: 256, pixels: Arc::from(vec![0u8; 256 * 256 * 4]) };
        let n = PREVIEW_BUDGET / (256 * 256 * 4) + 3;
        for i in 0..n as u32 {
            s.insert(i, big());
        }
        assert!(s.bytes <= PREVIEW_BUDGET);
        assert!(!s.map.contains_key(&0));
        assert!(s.map.contains_key(&(n as u32 - 1)));
    }

    #[test]
    fn refreshed_previews_keep_the_order_bounded() {
        let mut s = PreviewStore::default();
        let small = || PreviewData::Waveform { peaks: Arc::from(vec![1u8; 256]) };
        for round in 0..10_000u32 {
            s.insert(round % 3, small());
        }
        assert_eq!(s.map.len(), 3);
        assert!(s.order.len() <= 2 * 3 + 65, "{}", s.order.len());
        assert_eq!(s.bytes, 3 * 256);
        s.remove(1);
        assert_eq!((s.bytes, s.get(1)), (2 * 256, None));
        assert!(s.get(2).is_some());
    }

    #[test]
    fn work_areas_pack_losslessly() {
        for (w, h) in [(1, 1), (1920, 1080), (7680, 4320), (u32::MAX, u32::MAX)] {
            assert_eq!(unpack_area(pack_area(w, h)), (w, h));
        }
        assert_eq!(unpack_area(pack_area(0, 0)), (1, 1), "never 0, which means no work area");
        assert_ne!(pack_area(0, 0), 0);
    }
}
