//! The `lighter-engine` thread: work the UI thread must not wait for, one command at a time in
//! the order it was asked for. It starts with the first command and also writes the Global
//! Defaults to `config.toml` shortly after they change (one write per burst of changes).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{Session, SettingsUpdate};
use lighter_core::undo::UndoError;

use super::Shared;
use crate::backend::{BackendEvent, RunAction, Submission};

/// Changes to the Global Defaults are written this long after the last one.
const SAVE_DELAY: Duration = Duration::from_millis(300);

pub(crate) enum Command {
    Submit(Submission),
    ImportResults(Vec<FileId>),
    Apply(SettingsUpdate, Vec<FileId>),
    Undo,
    Redo,
    CancelAll,
    CancelFiles(Vec<FileId>),
    Run(RunAction, Option<FileId>),
    Rerun(Vec<FileId>),
    Remove(Vec<u32>),
    Save,
    RevealSettings,
    QueryShellMenu,
    SetShellMenu(bool),
}

#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    save_at: Option<Instant>,
    started: bool,
    stop: bool,
    exited: bool,
}

#[derive(Default)]
pub(crate) struct Control {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, shared: &Arc<Shared>, command: Command) {
        let mut q = self.lock();
        if q.stop {
            return;
        }
        q.commands.push_back(command);
        self.start(&mut q, shared);
        drop(q);
        self.changed.notify_all();
    }

    /// Writes `config.toml` soon (after a short quiet period).
    pub fn save_soon(&self, shared: &Arc<Shared>) {
        let mut q = self.lock();
        if q.stop {
            return;
        }
        q.save_at = Some(Instant::now() + SAVE_DELAY);
        self.start(&mut q, shared);
        drop(q);
        self.changed.notify_all();
    }

    fn start(&self, q: &mut Queue, shared: &Arc<Shared>) {
        if q.started {
            return;
        }
        q.started = true;
        let shared = Arc::clone(shared);
        let spawned = std::thread::Builder::new().name("lighter-engine".into()).spawn(move || run(&shared));
        if let Err(e) = spawned {
            q.started = false;
            q.commands.clear();
            tracing::error!(%e, "cannot start the engine thread");
        }
    }

    /// Drops waiting work except a pending save, which is written; waits up to `timeout` for
    /// the thread to finish what it is doing.
    pub fn stop(&self, timeout: Duration) {
        let mut q = self.lock();
        q.stop = true;
        q.commands.retain(|c| matches!(c, Command::Save));
        if q.save_at.take().is_some() && !q.commands.iter().any(|c| matches!(c, Command::Save)) {
            q.commands.push_back(Command::Save);
        }
        self.changed.notify_all();
        if !q.started {
            return;
        }
        let deadline = Instant::now() + timeout;
        while !q.exited {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
            q = self.changed.wait_timeout(q, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The next command, waiting for one; `None` once stopped and drained.
    fn next(&self) -> Option<Command> {
        let mut q = self.lock();
        loop {
            if let Some(c) = q.commands.pop_front() {
                return Some(c);
            }
            if q.stop {
                q.exited = true;
                self.changed.notify_all();
                return None;
            }
            match q.save_at {
                Some(at) => match at.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => {
                        q = self.changed.wait_timeout(q, left).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    _ => {
                        q.save_at = None;
                        return Some(Command::Save);
                    }
                },
                None => q = self.changed.wait(q).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }
}

fn run(shared: &Arc<Shared>) {
    while let Some(command) = shared.control.next() {
        execute(shared, command);
        shared.nudge.notify_one();
        shared.wake_if_news();
    }
}

fn execute(shared: &Arc<Shared>, command: Command) {
    match command {
        Command::Save => {
            if let Ok(engine) = shared.engine_blocking()
                && let Err(e) = engine.save_global()
            {
                shared.notice(format!("Cannot save settings: {e}"));
            }
        }
        Command::RevealSettings => match shared.engine_blocking() {
            Ok(engine) => {
                let file = engine.paths().config_file();
                // The file exists once something was saved; until then, write the defaults.
                if !file.exists()
                    && let Err(e) = engine.save_global()
                {
                    shared.notice(format!("Cannot write {}: {e}", file.display()));
                    return;
                }
                if let Err(e) = crate::platform::reveal(&file) {
                    shared.notice(format!("Cannot show settings file · {e}"));
                }
            }
            Err(e) => shared.notice(format!("Cannot start Lighter: {e}")),
        },
        Command::QueryShellMenu => {
            if shared.shell_menu.finish_query(shared.shell_menu.query_os()) {
                shared.bump();
            }
        }
        Command::SetShellMenu(enable) => {
            let apply = shared.shell_menu.apply_os(enable);
            let actual = shared.shell_menu.query_os();
            let notice = shared.shell_menu.finish_change(enable, apply, actual);
            shared.notice(notice);
            shared.bump();
        }
        Command::Submit(submission) => submit(shared, submission),
        command => {
            // Everything else acts on the session, which exists once something was submitted.
            let Some(session) = shared.session.get() else { return };
            on_session(shared, &session, command);
        }
    }
}

fn submit(shared: &Arc<Shared>, submission: Submission) {
    let (_, session) = match shared.session_blocking() {
        Ok(s) => s,
        Err(e) => {
            shared.notice(format!("Cannot start Lighter: {e}"));
            return;
        }
    };
    match submission {
        Submission::Paths { paths, .. } => {
            // Count on this serial thread so clearing an older batch cannot
            // consume a later submission still waiting in the command queue.
            shared.walks.fetch_add(1, Ordering::AcqRel);
            shared.pipe().mark_submission(session.totals().unsupported);
            session.add_paths(paths);
        }
        Submission::Bytes { name, bytes } => match session.add_bytes(&name, bytes) {
            Ok(id) => {
                shared.last_pasted.store(id.0, Ordering::Release);
                if session.file(id).is_some_and(|f| f.status == FileStatus::Unsupported) {
                    shared.pipe().push_event(BackendEvent::Unsupported(1));
                    shared.wake_if_news();
                }
            }
            Err(e) => shared.notice(e.to_string()),
        },
    }
}

fn on_session(shared: &Arc<Shared>, session: &Session, command: Command) {
    match command {
        Command::ImportResults(ids) => match session.import_results(&ids) {
            Ok(files) => {
                // Pipe::drain delivers FilesAdded before ResultsImported.
                let misc = shared.catalog().map_or(0, |c| c.misc);
                let mut pipe = shared.pipe();
                pipe.scan(session.cells(), misc);
                let indices = files.iter().filter_map(|f| pipe.ui_of(f.0)).collect();
                pipe.push_event(BackendEvent::ResultsImported(indices));
            }
            Err(e) => shared.notice(super::sentence(&e.to_string())),
        },
        Command::Apply(update, selected) => {
            update.apply_and_start(&selected);
            shared.bump();
        }
        // The report arrives as `Undone`/`Redone` and is shown from there.
        Command::Undo => report(shared, session.undo()),
        Command::Redo => report(shared, session.redo()),
        Command::CancelAll => session.cancel(),
        Command::CancelFiles(ids) => ids.into_iter().for_each(|id| session.cancel_file(id)),
        Command::Run(action, file) => {
            match action {
                RunAction::Start => session.start_pending(file),
                RunAction::Stop => session.stop(file),
                RunAction::Clear => {
                    // Drop the whole batch instead of retaining a million tombstones.
                    shared.session.retire();
                    shared.last_pasted.store(super::NO_PASTE, Ordering::Release);
                    {
                        let mut pipe = shared.pipe();
                        shared.walks.store(0, Ordering::Release);
                        pipe.clear_batch();
                    }
                    shared.wake_if_news();
                    session.cancel();
                }
            }
            shared.bump();
        }
        Command::Rerun(ids) => {
            session.rerun(&ids);
            shared.bump();
        }
        Command::Remove(cores) => {
            shared.pipe().removing(&cores);
            let ids: Vec<FileId> = cores.into_iter().map(FileId).collect();
            session.remove_files(&ids);
            shared.pipe().renumber();
            shared.bump();
        }
        Command::Submit(_)
        | Command::Save
        | Command::RevealSettings
        | Command::QueryShellMenu
        | Command::SetShellMenu(_) => {}
    }
}

fn report<T>(shared: &Shared, result: Result<T, UndoError>) {
    if let Err(e) = result {
        shared.pipe().push_event(BackendEvent::Notice(super::sentence(&e.to_string())));
    }
}
