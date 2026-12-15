//! The engine adapter: [`EngineBackend`] implements [`Backend`] over `lighter_core`'s
//! [`Engine`] and one [`Session`] per window (drops, picks, pastes and files opened from other
//! processes all join it).
//!
//! Threads:
//! - the UI thread calls the [`Backend`] methods; they read caches and atomics and queue work,
//!   never waiting on the engine;
//! - `lighter-engine-init` creates the engine the first time something needs it ([`host`]);
//! - `lighter-engine` runs queued commands one at a time ([`control`]): submissions, settings
//!   changes that walk every file, undo (which first waits for running jobs), removal;
//! - the pump, a task on the engine's async runtime ([`pump`]), turns session events and cell
//!   updates into the UI's index space ([`pipe`]) and calls the [`Waker`]. While compressing it
//!   looks every 8 ms; once the session is idle it sleeps until an event or a command, so an idle
//!   window draws no frames.

pub mod about;
mod catalog;
mod clipboard;
mod control;
pub mod documents;
mod host;
mod pipe;
mod pump;
pub(crate) mod settings;
mod shell_menu;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use lighter_core::cascade::{Target, View};
use lighter_core::config::{OutputSettings, ShellMode, normalize_name_pattern};
use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{Engine, PreviewData, Session, SettingsDraft};
use lighter_plugin_sdk::{ParamDef, ParamValue};

use self::catalog::Catalog;
use self::control::{Command, Control};
pub use self::host::Config;
use self::host::Host;
use self::pipe::Pipe;
use self::settings::Resolved;
use self::shell_menu::ShellMenu;
use crate::backend::{
    About, Backend, BackendError, BackendEvent, BackendStatus, CancelTarget, CodecSummary, FileIndex, FileInfo,
    GlobalTab, GroupSummary, Origin, OutputBytes, Preview, RunAction, RunState, Scope, Setting, Submission,
    SurfaceData, Totals, Waker,
};
use crate::cells::CellMirror;

/// Preview sizing when the window has not reported its monitor yet.
const FALLBACK_WORK_AREA: (u32, u32) = (1920, 1080);
/// What a drawn file without a codec says in its FILE compartment.
const NO_CODEC: &str = "No codec for this file's type";
/// No paste yet.
const NO_PASTE: u32 = u32::MAX;

/// A full Clear retires this session and its pump. A later submission gets
/// fresh indices, a new undo history and an empty file table.
#[derive(Default)]
struct SessionSlot(Mutex<Option<(Session, tokio::task::JoinHandle<()>)>>);

impl SessionSlot {
    fn get(&self) -> Option<Session> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(s, _)| s.clone())
    }

    fn get_or_init(&self, init: impl FnOnce() -> (Session, tokio::task::JoinHandle<()>)) -> Session {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert_with(init).0.clone()
    }

    fn retire(&self) {
        if let Some((_, task)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            task.abort();
        }
    }
}

/// State shared by the UI thread, the engine threads and the pump.
pub(crate) struct Shared {
    host: Arc<Host>,
    /// Where `config.toml` is, known without starting the engine (the About row).
    settings_file: OnceLock<Option<PathBuf>>,
    paths: Option<lighter_core::paths::Paths>,
    catalog: OnceLock<Arc<Catalog>>,
    session: SessionSlot,
    pipe: Mutex<Pipe>,
    waker: OnceLock<Waker>,
    control: Control,
    shell_menu: ShellMenu,
    /// [`Backend::settings_generation`].
    generation: AtomicU64,
    /// Folder walks still running (`Totals::discovering`).
    walks: AtomicUsize,
    /// Physical work area of the window's monitor, `w << 32 | h`; 0 until known.
    work_area: AtomicU64,
    /// Core file of the latest paste.
    last_pasted: AtomicU32,
    /// Wakes the pump (a command changed cells without an event, or shutdown).
    nudge: tokio::sync::Notify,
    stopping: AtomicBool,
}

impl Shared {
    fn pipe(&self) -> MutexGuard<'_, Pipe> {
        self.pipe.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self) {
        if let Some(w) = self.waker.get() {
            w.wake();
        }
    }

    /// Asks for a frame if the pipe has news the UI has not been woken for.
    fn wake_if_news(&self) {
        if self.pipe().take_wake() {
            self.wake();
        }
    }

    /// Something the compartment shows changed.
    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pipe().poke();
        self.wake_if_news();
    }

    fn notice(&self, text: impl Into<String>) {
        self.pipe().push_event(BackendEvent::Notice(sentence(&text.into())));
        self.wake_if_news();
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    fn catalog(&self) -> Option<&Arc<Catalog>> {
        self.catalog.get()
    }

    fn ensure_shell_menu_queried(self: &Arc<Self>) {
        if self.shell_menu.take_query_needed() {
            self.control.push(self, Command::QueryShellMenu);
        }
    }

    /// The engine if it is ready; otherwise starts creating it.
    fn engine(self: &Arc<Self>) -> Option<Engine> {
        let weak = Arc::downgrade(self);
        let engine = self.host.get_or_start(move || {
            if let Some(shared) = weak.upgrade() {
                shared.engine_ready();
            }
        })?;
        self.catalog.get_or_init(|| Arc::new(Catalog::new(&engine)));
        Some(engine)
    }

    /// The engine, waiting for it (off the UI thread only).
    fn engine_blocking(self: &Arc<Self>) -> Result<Engine, String> {
        let weak = Arc::downgrade(self);
        let engine = self.host.wait(move || {
            if let Some(shared) = weak.upgrade() {
                shared.engine_ready();
            }
        })?;
        self.catalog.get_or_init(|| Arc::new(Catalog::new(&engine)));
        Ok(engine)
    }

    fn engine_ready(&self) {
        if let Some(engine) = self.host.ready() {
            self.catalog.get_or_init(|| Arc::new(Catalog::new(&engine)));
        } else if let Some(e) = self.host.failure() {
            self.walks.store(0, Ordering::Release);
            self.notice(format!("Cannot start Lighter: {e}"));
        }
        self.bump();
    }

    /// The session, created (with its pump) on first use. Off the UI thread only.
    fn session_blocking(self: &Arc<Self>) -> Result<(Engine, Session), String> {
        let engine = self.engine_blocking()?;
        let catalog = Arc::clone(self.catalog.get().ok_or("the engine has no registry")?);
        let session = self.session.get_or_init(|| {
            let session = engine.create_session(Default::default());
            let packed = self.work_area.load(Ordering::Acquire);
            let area = if packed == 0 { FALLBACK_WORK_AREA } else { ((packed >> 32) as u32, packed as u32) };
            session.set_preview_work_area(Some(area));
            // Subscribed before any file is added, so nothing is missed.
            let events = session.subscribe();
            let tap = session.cells().subscribe();
            let task = pump::run(Arc::clone(self), session.clone(), catalog, events, tap);
            (session, engine.scheduler().runtime().spawn(task))
        });
        Ok((engine, session))
    }

    fn rejected_if_failed(&self) -> Result<(), BackendError> {
        match self.host.failure() {
            Some(e) => Err(BackendError::Rejected(format!("Lighter could not start: {e}"))),
            None => Ok(()),
        }
    }

    /// A UI scope against the session (file scopes need the file on the canvas).
    fn resolve(&self, scope: &Scope) -> Option<Resolved> {
        let catalog = self.catalog()?;
        Resolved::new(scope, catalog, |ui| {
            let core = self.pipe().core_of(ui)?;
            let info = self.session.get()?.file(FileId(core))?;
            Some((info.id, catalog.ui_group(info.group), info.codec))
        })
    }
}

/// The [`Backend`] `lighter-app` runs.
pub struct EngineBackend {
    shared: Arc<Shared>,
    /// Events taken with the cells in `drain_cells`, handed out by `poll`.
    inbox: Vec<BackendEvent>,
    /// One draft across all session, group, codec and file compartments.
    draft: Option<SettingsDraft>,
    /// Another frame is due after this one (renumbering in two steps).
    again: bool,
    /// `has_overrides` answers for the current settings generation.
    overrides: RefCell<(u64, HashMap<Scope, bool>)>,
    /// Avoid comparing a whole batch of overrides on every caption redraw.
    pending: Cell<Option<(u64, bool)>>,
}

/// What the window and the single-instance server need from the adapter, from any thread.
#[derive(Clone)]
pub struct EngineHandle(Arc<Shared>);

impl EngineHandle {
    /// New sessions size their previews from the latest monitor work area in physical pixels.
    pub fn set_work_area(&self, width: u32, height: u32) {
        let packed = (u64::from(width.max(1)) << 32) | u64::from(height.max(1));
        self.0.work_area.store(packed, Ordering::Release);
    }

    /// Starts creating the engine in the background now (files are known to be coming).
    pub fn prepare(&self) {
        self.0.engine();
    }

    /// The `[shell] mode` Global Default, what a click means when the file manager does not
    /// say. Waits for the engine; `None` if it cannot start.
    pub fn shell_mode(&self) -> Option<ShellMode> {
        self.0.engine_blocking().ok().map(|e| e.shell_settings().mode)
    }
}

impl EngineBackend {
    /// An adapter whose engine starts when first needed.
    pub fn new(config: Config) -> EngineBackend {
        let isolated = config.paths.is_some();
        let shared = Arc::new(Shared {
            settings_file: OnceLock::new(),
            paths: config.paths.clone(),
            host: Arc::new(Host::new(config)),
            catalog: OnceLock::new(),
            session: SessionSlot::default(),
            pipe: Mutex::new(Pipe::default()),
            waker: OnceLock::new(),
            control: Control::default(),
            shell_menu: ShellMenu::discover(isolated),
            generation: AtomicU64::new(0),
            walks: AtomicUsize::new(0),
            work_area: AtomicU64::new(0),
            last_pasted: AtomicU32::new(NO_PASTE),
            nudge: tokio::sync::Notify::new(),
            stopping: AtomicBool::new(false),
        });
        EngineBackend {
            shared,
            draft: None,
            inbox: Vec::new(),
            again: false,
            overrides: RefCell::new((u64::MAX, HashMap::new())),
            pending: Cell::new(None),
        }
    }

    pub fn handle(&self) -> EngineHandle {
        EngineHandle(Arc::clone(&self.shared))
    }

    /// Core file behind a UI index.
    fn core(&self, index: FileIndex) -> Option<FileId> {
        self.shared.pipe().core_of(index).map(FileId)
    }

    fn push(&self, command: Command) {
        self.shared.control.push(&self.shared, command);
    }

    /// The engine for a settings call, starting it if needed.
    fn engine(&self) -> Result<Engine, BackendError> {
        self.shared.rejected_if_failed()?;
        self.shared.engine().ok_or_else(|| BackendError::Rejected("Settings are still loading".into()))
    }

    fn resolve(&self, scope: &Scope) -> Result<Resolved, BackendError> {
        self.shared.resolve(scope).ok_or_else(|| BackendError::Rejected(format!("No settings for {scope:?}")))
    }

    fn selection_targets(&self, files: &[FileIndex], group: Option<u8>) -> Vec<(FileId, u8, Option<u16>)> {
        files
            .iter()
            .filter_map(|&i| match self.shared.resolve(&Scope::File(i))? {
                Resolved::File { file, group: file_group, codec } if group.is_none_or(|g| g == file_group) => {
                    Some((file, file_group, codec))
                }
                _ => None,
            })
            .collect()
    }

    fn write_selection(
        &mut self,
        files: &[FileIndex],
        group: Option<u8>,
        key: &str,
        value: ParamValue,
    ) -> Result<(), BackendError> {
        let engine = self.engine()?;
        let targets = self.selection_targets(files, group);
        let Some(first_def) =
            targets.iter().find_map(|&(file, g, codec)| Resolved::File { file, group: g, codec }.def(&engine, key))
        else {
            return Err(BackendError::Rejected(format!("{key:?} is not a setting of this selection")));
        };
        let validated = first_def.validate(value).map_err(|e| BackendError::Rejected(e.to_string()))?;
        let matching: Vec<_> = targets
            .into_iter()
            .filter(|&(file, g, codec)| Resolved::File { file, group: g, codec }.def(&engine, key).is_some())
            .collect();
        let draft = self.draft()?;
        for (file, g, codec) in matching {
            draft
                .set(Target::File { file, group: g, codec }, key, validated)
                .map_err(|e| BackendError::Rejected(e.to_string()))?;
        }
        self.shared.bump();
        Ok(())
    }

    fn definition(&self, engine: &Engine, at: Resolved, key: &str) -> Result<ParamDef, BackendError> {
        at.def(engine, key).ok_or_else(|| BackendError::Rejected(format!("{key:?} is not a setting here")))
    }

    fn draft(&mut self) -> Result<&mut SettingsDraft, BackendError> {
        let session = self.shared.session.get().ok_or_else(|| BackendError::Rejected("No open session".into()))?;
        Ok(self.draft.get_or_insert_with(|| session.settings_draft()))
    }

    /// Defaults persist. Other changes are visible in every compartment but never
    /// reach a worker until the user applies the draft.
    fn write(&mut self, engine: &Engine, at: Resolved, def: ParamDef, value: ParamValue) -> Result<(), BackendError> {
        let rejected = |e: &dyn std::fmt::Display| BackendError::Rejected(e.to_string());
        match at {
            Resolved::Global(s) => {
                engine.set_global(s, def.key, value).map_err(|e| rejected(&e))?;
                if let Some(draft) = &mut self.draft {
                    draft.refresh_defaults();
                }
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Output => {
                let out = settings::with_output(engine.output_settings(), def.key, value)
                    .ok_or_else(|| BackendError::Rejected(format!("{:?} is not an output setting", def.key)))?;
                engine.set_output_settings(out).map_err(|e| rejected(&e))?;
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Shell if def.key == settings::CONTEXT_MENU.key => {
                let ParamValue::Bool(enable) = value else {
                    return Err(BackendError::Rejected(format!("{:?} takes Off or On", def.key)));
                };
                if self.shared.shell_menu.begin_change(enable).map_err(|e| BackendError::Rejected(e.into()))? {
                    self.push(Command::SetShellMenu(enable));
                    self.shared.bump();
                }
                return Ok(());
            }
            Resolved::Shell => {
                let shell = settings::with_shell(engine.shell_settings(), def.key, value)
                    .ok_or_else(|| BackendError::Rejected(format!("{:?} is not a shell setting", def.key)))?;
                engine.set_shell_settings(shell);
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Performance => {
                let perf = settings::with_performance(engine.performance(), def.key, value)
                    .ok_or_else(|| BackendError::Rejected(format!("{:?} is not a performance setting", def.key)))?;
                engine.set_performance(perf);
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Session(_) | Resolved::File { .. } => {
                let target = at.target().ok_or(BackendError::NotConnected)?;
                self.draft()?.set(target, def.key, value).map_err(|e| rejected(&e))?;
            }
        }
        self.shared.bump();
        Ok(())
    }
}

impl Drop for EngineBackend {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.nudge.notify_one();
        // Running jobs stop (finished results stay); a pending save of the Global Defaults is
        // written before the window goes.
        if let Some(session) = self.shared.session.get() {
            session.cancel();
        }
        self.shared.control.stop(std::time::Duration::from_secs(3));
        if let Some(session) = self.shared.session.get() {
            session.cancel();
        }
        self.shared.host.shutdown();
    }
}

impl Backend for EngineBackend {
    fn connect(&mut self, waker: Waker) {
        let _ = self.shared.waker.set(waker);
    }

    fn status(&self) -> BackendStatus {
        if self.shared.host.failure().is_some() { BackendStatus::NotConnected } else { BackendStatus::Connected }
    }

    fn submit(&mut self, submission: Submission) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        if matches!(&submission, Submission::Paths { paths, .. } if paths.is_empty()) {
            return Ok(());
        }
        self.push(Command::Submit(submission));
        Ok(())
    }

    fn poll(&mut self, events: &mut Vec<BackendEvent>) {
        events.append(&mut self.inbox);
        if std::mem::take(&mut self.again) {
            self.shared.wake();
        }
    }

    fn drain_cells(&mut self, mirror: &mut CellMirror) {
        let current = self.shared.session.get();
        let board = current.as_ref().map(Session::cells);
        let misc = self.shared.catalog().map_or(0, |c| c.misc);
        let drained = self.shared.pipe().drain(mirror, board, misc);
        self.inbox.extend(drained.events);
        self.again |= drained.again;
    }

    fn file(&self, index: FileIndex) -> Option<FileInfo> {
        let (core, no_codec) = {
            let p = self.shared.pipe();
            let core = p.core_of(index)?;
            (FileId(core), p.has_no_codec(core))
        };
        let session = self.shared.session.get()?;
        let catalog = self.shared.catalog()?;
        let info = session.file(core)?;
        let group = catalog.ui_group(info.group);
        let page_aspect = match session.preview(core) {
            Some(PreviewData::PageAspect { width_pt, height_pt, .. }) if width_pt > 0.0 && height_pt > 0.0 => {
                Some(width_pt / height_pt)
            }
            _ => None,
        };
        let bytes_out = match info.status {
            FileStatus::Done => Some(info.size_after),
            FileStatus::Optimal => Some(info.size_before),
            _ => None,
        };
        let error =
            if no_codec || info.status == FileStatus::Unsupported { Some(NO_CODEC.to_owned()) } else { info.error };
        Some(FileInfo {
            name: info.name.to_string_lossy().into_owned(),
            path: info.path,
            group,
            kind: catalog.kind(group),
            bytes_in: info.size_before,
            bytes_out,
            page_aspect,
            ssim: info.ssim,
            error,
        })
    }

    fn surface(&self, index: FileIndex) -> Option<SurfaceData> {
        let core = self.core(index)?;
        match self.shared.session.get()?.preview(core)? {
            PreviewData::Rgba { width, height, pixels } => {
                Some(SurfaceData::Image(Preview { width, height, rgba: pixels }))
            }
            PreviewData::Waveform { peaks } => Some(SurfaceData::Waveform(peaks)),
            PreviewData::PageAspect { .. } => None,
        }
    }

    fn groups(&self) -> Vec<GroupSummary> {
        self.shared.pipe().groups()
    }

    fn totals(&self) -> Totals {
        self.shared.pipe().totals()
    }

    fn value(&self, scope: &Scope, key: &str) -> Option<(ParamValue, Origin)> {
        let key = key.replace('-', "_");
        self.settings(scope).into_iter().find(|s| s.def.key == key).map(|s| (s.value, s.origin))
    }

    fn set_override(&mut self, scope: Scope, key: &str, value: ParamValue) -> Result<(), BackendError> {
        if let Scope::Selection { files, group } = &scope {
            return self.write_selection(files, *group, key, value);
        }
        let engine = self.engine()?;
        let at = self.resolve(&scope)?;
        let def = self.definition(&engine, at, key)?;
        let value = def.validate(value).map_err(|e| BackendError::Rejected(e.to_string()))?;
        self.write(&engine, at, def, value)
    }

    fn reset(&mut self, scope: Scope) -> Result<(), BackendError> {
        if let Scope::Selection { files, group } = &scope {
            let targets = self.selection_targets(files, *group);
            let draft = self.draft()?;
            for (file, g, codec) in targets {
                draft.reset(Target::File { file, group: g, codec });
            }
            self.shared.bump();
            return Ok(());
        }
        let engine = self.engine()?;
        let at = self.resolve(&scope)?;
        match at {
            Resolved::Global(s) => {
                if engine.reset_global(s, None) {
                    if let Some(draft) = &mut self.draft {
                        draft.refresh_defaults();
                    }
                    self.shared.control.save_soon(&self.shared);
                }
            }
            Resolved::Output => {
                engine
                    .set_output_settings(OutputSettings::default())
                    .map_err(|e| BackendError::Rejected(e.to_string()))?;
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Shell => {
                engine.set_shell_settings(Default::default());
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Performance => {
                engine.set_performance(Default::default());
                self.shared.control.save_soon(&self.shared);
            }
            Resolved::Session(_) | Resolved::File { .. } => {
                let target = at.target().ok_or(BackendError::NotConnected)?;
                self.draft()?.reset(target);
            }
        }
        self.shared.bump();
        Ok(())
    }

    fn apply(&mut self, scope: Scope) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        if !scope.is_global()
            && let Some(update) = self.draft.as_mut().and_then(SettingsDraft::take_update)
        {
            let selected = match scope {
                Scope::File(i) => self.core(i).into_iter().collect(),
                Scope::Selection { files, group } => {
                    self.selection_targets(&files, group).into_iter().map(|(id, _, _)| id).collect()
                }
                _ => Vec::new(),
            };
            self.push(Command::Apply(update, selected));
            self.shared.bump();
        }
        Ok(())
    }

    fn discard(&mut self, scope: Scope) -> Result<(), BackendError> {
        if !scope.is_global()
            && let Some(draft) = &mut self.draft
        {
            draft.discard();
            self.shared.bump();
        }
        Ok(())
    }

    fn undo(&mut self) -> Result<(), BackendError> {
        match self.shared.session.get() {
            Some(s) if s.can_undo() => {
                self.push(Command::Undo);
                Ok(())
            }
            _ => Err(BackendError::NothingToUndo),
        }
    }

    fn redo(&mut self) -> Result<(), BackendError> {
        match self.shared.session.get() {
            Some(s) if s.can_redo() => {
                self.push(Command::Redo);
                Ok(())
            }
            _ => Err(BackendError::NothingToRedo),
        }
    }

    fn cancel(&mut self, target: CancelTarget) -> Result<(), BackendError> {
        if self.shared.session.get().is_none() {
            return Ok(());
        }
        match target {
            CancelTarget::All => self.push(Command::CancelAll),
            CancelTarget::Files(files) => {
                let ids: Vec<FileId> = files.iter().filter_map(|&i| self.core(i)).collect();
                if !ids.is_empty() {
                    self.push(Command::CancelFiles(ids));
                }
            }
        }
        Ok(())
    }

    fn run_state(&self, file: Option<FileIndex>) -> Option<RunState> {
        if let Some(index) = file {
            let id = self.core(index)?;
            return self.shared.session.get()?.run_state(Some(id));
        }
        self.shared
            .pipe()
            .run_state
            .or_else(|| (self.shared.walks.load(Ordering::Acquire) != 0).then_some(RunState::Queued))
    }

    fn run_action(&mut self, action: RunAction, file: Option<FileIndex>) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        if action == RunAction::Clear {
            if let Some(index) = file {
                return self.remove(&[index]);
            }
            self.draft = None;
        }
        let id = file
            .map(|index| {
                self.core(index).ok_or_else(|| BackendError::Rejected("File is no longer in the session".into()))
            })
            .transpose()?;
        self.push(Command::Run(action, id));
        Ok(())
    }

    fn remove(&mut self, files: &[FileIndex]) -> Result<(), BackendError> {
        let ids: Vec<u32> = {
            let pipe = self.shared.pipe();
            files.iter().filter_map(|&i| pipe.core_of(i)).collect()
        };
        if !ids.is_empty() {
            if let Some(draft) = &mut self.draft {
                for &id in &ids {
                    draft.forget(FileId(id));
                }
            }
            self.push(Command::Remove(ids));
        }
        Ok(())
    }

    fn settings_generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    fn global_tabs(&self) -> Vec<GlobalTab> {
        if self.shared.engine().is_none() {
            return Vec::new();
        }
        let Some(catalog) = self.shared.catalog() else { return Vec::new() };
        let mut tabs = Vec::with_capacity(catalog.groups.len() + 3);
        tabs.extend(catalog.groups.iter().enumerate().map(|(g, entry)| GlobalTab {
            label: entry.name.to_owned(),
            scope: Some(Scope::Global { group: Some(g as u8) }),
        }));
        tabs.push(GlobalTab { label: "Output".into(), scope: Some(Scope::Output) });
        self.shared.ensure_shell_menu_queried();
        tabs.push(GlobalTab { label: "Shell".into(), scope: Some(Scope::Shell) });
        tabs.push(GlobalTab { label: "About".into(), scope: None });
        tabs
    }

    fn settings(&self, scope: &Scope) -> Vec<Setting> {
        if let Scope::Selection { files, group } = scope {
            let targets = self.selection_targets(files, *group);
            if targets.is_empty() {
                return Vec::new();
            }
            let session = self.shared.session.get();
            let distinct_groups: HashSet<u8> = targets.iter().map(|t| t.1).collect();
            let common_only = group.is_none() && distinct_groups.len() > 1;
            let mut merged: Vec<Setting> = Vec::new();
            let mut by_key: HashMap<&'static str, usize> = HashMap::new();
            for &(file, g, codec) in &targets {
                let view = View::File { file, group: g, codec };
                let rows: Vec<Setting> = if let Some(draft) = &self.draft {
                    draft.settings().lookup_all(view).into_iter().map(settings::setting).collect()
                } else if let Some(s) = &session {
                    s.lookup_all(view).into_iter().map(settings::setting).collect()
                } else {
                    Vec::new()
                };
                for row in rows {
                    if common_only && !lighter_plugin_sdk::common::COMMON.iter().any(|d| d.key == row.def.key) {
                        continue;
                    }
                    if let Some(&idx) = by_key.get(row.def.key) {
                        let existing = &mut merged[idx];
                        if existing.value != row.value {
                            existing.mixed = true;
                        }
                        existing.explicit |= row.explicit;
                    } else {
                        by_key.insert(row.def.key, merged.len());
                        merged.push(row);
                    }
                }
            }
            return merged;
        }
        let Some(engine) = self.shared.engine() else { return Vec::new() };
        let Some(at) = self.shared.resolve(scope) else { return Vec::new() };
        if let (Some(draft), Some(view)) = (&self.draft, at.session_view()) {
            return draft.settings().lookup_all(view).into_iter().map(settings::setting).collect();
        }
        if matches!(at, Resolved::Shell) {
            self.shared.ensure_shell_menu_queried();
        }
        settings::rows(&engine, self.shared.session.get().as_ref(), at, self.shared.shell_menu.installed())
    }

    fn has_overrides(&self, scope: &Scope) -> bool {
        if let Scope::Selection { .. } = scope {
            return self.settings(scope).iter().any(|r| r.explicit);
        }
        let generation = self.settings_generation();
        if let Some(&known) = self.overrides.borrow().1.get(scope).filter(|_| self.overrides.borrow().0 == generation) {
            return known;
        }
        let Some(engine) = self.shared.engine() else { return false };
        let (Some(at), Some(catalog)) = (self.shared.resolve(scope), self.shared.catalog()) else { return false };
        let answer = match (&self.draft, at.session_view()) {
            (Some(draft), Some(view)) => draft.settings().has_overrides(view),
            _ => settings::has_overrides(&engine, self.shared.session.get().as_ref(), catalog, at),
        };
        let mut cache = self.overrides.borrow_mut();
        if cache.0 != generation {
            *cache = (generation, HashMap::new());
        }
        cache.1.insert(scope.clone(), answer);
        answer
    }

    fn set_text(&mut self, scope: Scope, key: &str, text: &str) -> Result<ParamValue, BackendError> {
        let engine = self.engine()?;
        if matches!(scope, Scope::Output) {
            let next = match key {
                "suffix" => {
                    let suffix = normalize_name_pattern(text).map_err(BackendError::Rejected)?;
                    OutputSettings { suffix, ..engine.output_settings() }
                }
                "folder" => {
                    let folder = text.trim().to_owned();
                    OutputSettings { folder, ..engine.output_settings() }
                }
                _ => {
                    let at = self.resolve(&scope)?;
                    let def = self.definition(&engine, at, key)?;
                    let value = def.parse(text).map_err(|e| BackendError::Rejected(e.to_string()))?;
                    self.write(&engine, at, def, value)?;
                    return Ok(value);
                }
            };
            engine.set_output_settings(next).map_err(|e| BackendError::Rejected(e.to_string()))?;
            self.shared.control.save_soon(&self.shared);
            self.shared.bump();
            return Ok(ParamValue::ByteSize(None));
        }
        if let Scope::Selection { files, group } = &scope {
            let targets = self.selection_targets(files, *group);
            let Some(def) =
                targets.iter().find_map(|&(file, g, codec)| Resolved::File { file, group: g, codec }.def(&engine, key))
            else {
                return Err(BackendError::Rejected(format!("{key:?} is not a setting of this selection")));
            };
            let value = def.parse(text).map_err(|e| BackendError::Rejected(e.to_string()))?;
            self.write_selection(files, *group, key, value)?;
            return Ok(value);
        }
        let at = self.resolve(&scope)?;
        let def = self.definition(&engine, at, key)?;
        let value = def.parse(text).map_err(|e| BackendError::Rejected(e.to_string()))?;
        self.write(&engine, at, def, value)?;
        Ok(value)
    }

    fn pending_apply(&self, scope: &Scope) -> u64 {
        if scope.is_global() {
            return 0;
        }
        self.draft.as_ref().map_or(0, SettingsDraft::affected)
    }

    fn has_pending_changes(&self, scope: &Scope) -> bool {
        if scope.is_global() {
            return false;
        }
        let generation = self.settings_generation();
        if let Some((cached, pending)) = self.pending.get()
            && generation == cached
        {
            return pending;
        }
        let pending = self.draft.as_ref().is_some_and(SettingsDraft::has_changes);
        self.pending.set(Some((generation, pending)));
        pending
    }

    fn is_key_pending(&self, scope: &Scope, key: &str) -> bool {
        let Some(draft) = &self.draft else { return false };
        if let Scope::Selection { files, group } = scope {
            return self
                .selection_targets(files, *group)
                .into_iter()
                .any(|(file, g, codec)| draft.is_key_changed(View::File { file, group: g, codec }, key));
        }
        let Some(view) = self.shared.resolve(scope).and_then(Resolved::session_view) else {
            return false;
        };
        draft.is_key_changed(view, key)
    }

    fn rerun(&mut self, files: &[FileIndex]) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        let ids: Vec<FileId> = files.iter().filter_map(|&i| self.core(i)).collect();
        if !ids.is_empty() {
            self.push(Command::Rerun(ids));
        }
        Ok(())
    }

    fn codecs(&self) -> Vec<CodecSummary> {
        self.shared.pipe().codecs()
    }

    fn file_names(&self, first: FileIndex, count: u32) -> Vec<String> {
        let Some(session) = self.shared.session.get() else { return Vec::new() };
        let cores = self.shared.pipe().cores(first, count);
        cores
            .into_iter()
            .map(|c| session.name(FileId(c)).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
            .collect()
    }

    fn codec_members(&self, codec: &str, first: FileIndex, count: u32) -> Vec<FileIndex> {
        let (Some(session), Some(catalog)) = (self.shared.session.get(), self.shared.catalog()) else {
            return Vec::new();
        };
        let Some(index) = catalog.codecs.iter().position(|c| c.id == codec) else { return Vec::new() };
        let cores = self.shared.pipe().cores(first, count);
        cores
            .into_iter()
            .enumerate()
            .filter(|&(_, core)| session.file(FileId(core)).and_then(|f| f.codec) == Some(index as u16))
            .map(|(k, _)| first + k as FileIndex)
            .collect()
    }

    fn supported_formats(&self) -> Vec<(String, Vec<String>)> {
        let Some(catalog) = self.shared.catalog() else { return Vec::new() };
        catalog
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, group)| {
                let mut extensions = catalog
                    .codecs
                    .iter()
                    .filter(|c| usize::from(c.group) == i)
                    .flat_map(|c| c.extensions)
                    .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
                    .collect::<Vec<_>>();
                extensions.sort_unstable();
                extensions.dedup();
                (!extensions.is_empty()).then(|| (group.name.to_owned(), extensions))
            })
            .collect()
    }

    fn about(&self) -> About {
        let file = self.shared.settings_file.get_or_init(|| match &self.shared.paths {
            Some(paths) => Some(paths.config_file()),
            None => lighter_core::paths::Paths::system().ok().map(|p| p.config_file()),
        });
        About::current(file.clone())
    }

    fn save_settings(&mut self) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        self.push(Command::Save);
        Ok(())
    }

    fn reveal_settings_file(&mut self) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        self.push(Command::RevealSettings);
        Ok(())
    }

    fn output_path(&self, index: FileIndex) -> Option<PathBuf> {
        let file = self.shared.session.get()?.file(self.core(index)?)?;
        if file.status != FileStatus::Done || file.undone || file.in_memory {
            return None;
        }
        file.output
    }

    fn document_plan(&self, index: FileIndex) -> Option<documents::DocumentPlan> {
        let file = self.core(index)?;
        match &self.draft {
            Some(draft) => draft.export(file).cloned(),
            None => self.shared.session.get()?.export(file),
        }
    }

    fn document_pending(&self, index: FileIndex) -> bool {
        self.core(index).zip(self.draft.as_ref()).is_some_and(|(id, draft)| draft.export_changed(id))
    }

    fn set_document_plan(
        &mut self,
        index: FileIndex,
        plan: Option<documents::DocumentPlan>,
    ) -> Result<(), BackendError> {
        let id = self.core(index).ok_or(BackendError::NotConnected)?;
        self.draft()?.set_export(id, plan);
        self.shared.bump();
        Ok(())
    }

    fn import_results(&mut self, indices: &[FileIndex]) -> Result<(), BackendError> {
        self.shared.rejected_if_failed()?;
        let files = indices
            .iter()
            .map(|&i| self.core(i))
            .collect::<Option<_>>()
            .ok_or_else(|| BackendError::Rejected("No saved result available".into()))?;
        self.push(Command::ImportResults(files));
        Ok(())
    }

    fn is_result_input(&self, index: FileIndex) -> bool {
        self.core(index).zip(self.shared.session.get()).is_some_and(|(id, s)| s.is_result_input(id))
    }

    fn output_count(&self, index: FileIndex) -> usize {
        self.core(index).zip(self.shared.session.get()).map_or(0, |(id, s)| s.output_count(id))
    }

    fn output_dimensions(&self, index: FileIndex) -> Option<(u32, u32)> {
        self.shared.session.get()?.output_dimensions(self.core(index)?)
    }

    fn source_path(&self, index: FileIndex) -> Option<PathBuf> {
        let core = self.core(index)?;
        let session = self.shared.session.get()?;
        let file = session.file(core)?;
        let path = file.path?;
        // A committed overwrite may also have changed the extension.
        (!file.replaced_original).then_some(path)
    }

    fn target_missed(&self, index: FileIndex) -> bool {
        let Some(core) = self.core(index) else { return false };
        let Some(session) = self.shared.session.get() else { return false };
        let Some(file) = session.file(core) else { return false };
        if file.undone {
            return false;
        }
        let size = match file.status {
            FileStatus::Optimal => file.size_before,
            FileStatus::Done => file.size_after,
            _ => return false,
        };
        // An unchanged original has no solver notes. Read the active configuration
        // rather than the panel draft, which has never been handed to the worker.
        file.notes.iter().any(|n| n == lighter_core::solver::NOTE_UNREACHABLE)
            || session.resolved(core).and_then(|c| c.max_size_for(file.size_before)).is_some_and(|target| size > target)
    }

    fn output_bytes(&self, index: FileIndex) -> Option<OutputBytes> {
        let core = self.core(index)?;
        let (bytes, extension) = self.shared.session.get()?.output_bytes(core)?;
        Some(OutputBytes { bytes, extension })
    }

    fn last_pasted(&self) -> Option<FileIndex> {
        let core = self.shared.last_pasted.load(Ordering::Acquire);
        (core != NO_PASTE).then(|| self.shared.pipe().ui_of(core)).flatten()
    }

    fn host_services(&self) -> Option<Arc<dyn lighter_plugin_sdk::host::HostServices>> {
        Some(self.shared.host.ready()?.host_services())
    }

    fn input_bytes(&self, index: FileIndex) -> Option<Arc<[u8]>> {
        self.shared.session.get()?.input_bytes(self.core(index)?)
    }

    fn original_path(&self, index: FileIndex) -> Box<dyn FnOnce() -> Option<PathBuf> + Send> {
        let session = self.shared.session.get();
        let id = self.core(index);
        Box::new(move || session?.original_path(id?))
    }

    fn paste(
        &self,
        content: crate::platform::transfer::ClipboardContent,
    ) -> Result<std::sync::mpsc::Receiver<crate::backend::PasteResult>, BackendError> {
        self.shared.rejected_if_failed()?;
        clipboard::start(self.shared.clone(), content)
    }

    fn prepare_export(&self, scope: Scope) -> Result<Option<crate::backend::ExportJob>, BackendError> {
        clipboard::prepare_export(self.shared.clone(), scope).map(Some)
    }
}

/// A message as a sentence for the label slot: first letter upper case.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}
