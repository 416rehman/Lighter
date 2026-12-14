//! `lighter <paths...>`: one session, every file reported as it finishes, then a summary.
//!
//! The same tracking ([`Tracked`]) runs the context-menu batches in [`crate::instance`], where
//! several sessions (one per mode) are reported as one batch.

use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{Session, SessionEvent, SessionOptions};
use lighter_core::undo::{self, CommitMode};
use lighter_registry::Registry;
use tokio::sync::broadcast::error::TryRecvError;

use crate::Exit;
use crate::engine::Started;
use crate::report::{ReportOptions, Reporter, Tally, is_final};
use crate::settings::{self, Override};

/// How often the loop looks at events when nothing wakes it.
pub const TICK: Duration = Duration::from_millis(40);
/// Folder-walk errors printed before the rest are summarised.
const MAX_WALK_ERRORS_SHOWN: usize = 5;

/// A session and what has been reported of it.
pub struct Tracked {
    pub session: Session,
    events: tokio::sync::broadcast::Receiver<SessionEvent>,
    reported: Vec<u64>,
    discovering: bool,
}

impl Tracked {
    pub fn new(session: Session) -> Tracked {
        let events = session.subscribe();
        Tracked { session, events, reported: Vec::new(), discovering: true }
    }

    fn mark(&mut self, id: FileId) -> bool {
        let (word, bit) = (id.0 as usize / 64, id.0 % 64);
        if self.reported.len() <= word {
            self.reported.resize(word + 1, 0);
        }
        let fresh = self.reported[word] & (1 << bit) == 0;
        self.reported[word] |= 1 << bit;
        fresh
    }

    fn report(&mut self, id: FileId, status: FileStatus, reporter: &mut Reporter) {
        if !is_final(status) || (status == FileStatus::Unsupported && !reporter.options().json) {
            return;
        }
        if status == FileStatus::Cancelled && !reporter.options().json {
            return;
        }
        if let Some(info) = self.session.file(id)
            && is_final(info.status)
            && self.mark(id)
        {
            reporter.file(&info);
        }
    }

    /// Handles every waiting event; files that finished are reported once.
    pub fn pump(&mut self, reporter: &mut Reporter) {
        let mut lagged = false;
        loop {
            match self.events.try_recv() {
                Ok(SessionEvent::FileFinished { file, status }) => self.report(file, status, reporter),
                Ok(SessionEvent::DiscoveryFinished(report)) => {
                    self.discovering = false;
                    let shown = report.errors.len().min(MAX_WALK_ERRORS_SHOWN);
                    for e in &report.errors[..shown] {
                        reporter.note(&format!("cannot read {}: {}", e.path.display(), e.message));
                    }
                    let more = report.errors_total.saturating_sub(shown as u64);
                    if more > 0 {
                        reporter.note(&format!("{more} more paths could not be read"));
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Lagged(_)) => lagged = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if lagged {
            self.sweep(reporter);
        }
    }

    /// Reports every finished file not reported yet (after lag, and at the end).
    pub fn sweep(&mut self, reporter: &mut Reporter) {
        const CHUNK: u32 = 4096;
        let len = self.session.len();
        let mut start = 0;
        while start < len {
            let end = (start + CHUNK).min(len);
            for info in self.session.files(start..end) {
                if is_final(info.status) {
                    self.report(info.id, info.status, reporter);
                }
            }
            start = end;
        }
    }

    pub fn is_discovering(&self) -> bool {
        self.discovering && !self.session.is_idle()
    }

    /// Something the user can undo was written.
    pub fn has_undo(&self) -> bool {
        self.session.journal_path().is_some()
    }

    /// Originals went to the Trash (Overwrite), so undo matters.
    pub fn overwrote(&self) -> bool {
        self.session
            .journal_path()
            .and_then(|p| undo::read_state(&p).ok())
            .is_some_and(|s| s.files.values().any(|f| f.entry.mode == CommitMode::Overwrite && !f.undone))
    }
}

/// Splits the command line's paths into ones that exist and ones that do not.
pub fn existing_paths(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    paths.iter().cloned().partition(|p| p.symlink_metadata().is_ok())
}

/// The exit status of a finished batch.
pub fn exit_status(tally: &Tally, fail_on_error: bool, interrupted: bool) -> Exit {
    if interrupted {
        Exit::Interrupted
    } else if fail_on_error && tally.failed + tally.missing > 0 {
        Exit::Failed
    } else if tally.processed() == 0 {
        Exit::Nothing
    } else {
        Exit::Ok
    }
}

/// Everything `lighter <paths...>` needs.
pub struct PathsRun {
    pub paths: Vec<PathBuf>,
    pub overrides: Vec<Override>,
    pub report: ReportOptions,
    pub fail_on_error: bool,
}

pub async fn run_paths(started: Started, run: PathsRun) -> Exit {
    let engine = started.engine.clone();
    let registry: Arc<Registry> = Arc::clone(engine.registry());
    let mut reporter = Reporter::new(registry, run.report);
    let begun = Instant::now();

    let (existing, missing) = existing_paths(&run.paths);
    let mut tally = Tally::default();
    for path in &missing {
        reporter.missing(path);
        tally.missing += 1;
    }

    let session = engine.create_session(SessionOptions::default());
    session.set_auto_start(true);
    if let Err(e) = settings::apply(&session, &run.overrides) {
        reporter.error(&e.to_string());
        return Exit::Usage;
    }
    let mut tracked = Tracked::new(session);
    tracked.session.add_paths(existing.iter().map(|p| absolute(p)));

    let interrupted = drive(&mut [&mut tracked], &mut reporter, &tally).await;
    tracked.sweep(&mut reporter);
    tally.add(&tracked.session.totals());
    let sessions = if tracked.has_undo() { vec![tracked.session.id().to_owned()] } else { Vec::new() };
    let overwrote = tracked.overwrote();
    reporter.summary(&tally, begun.elapsed(), &sessions, interrupted, overwrote);
    engine.shutdown();
    exit_status(&tally, run.fail_on_error, interrupted)
}

/// Absolute form of a command-line path (the core resolves relative paths against the
/// working folder too; doing it here keeps reported paths stable).
pub fn absolute(path: &Path) -> PathBuf {
    lighter_core::paths::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Runs sessions until they are idle, reporting as files finish. The first Ctrl+C stops the
/// work (finished results stay); a second one exits at once. Returns whether it was interrupted.
pub async fn drive(sessions: &mut [&mut Tracked], reporter: &mut Reporter, base: &Tally) -> bool {
    let mut interrupted = false;
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    loop {
        for t in sessions.iter_mut() {
            t.pump(reporter);
        }
        if sessions.iter().all(|t| t.session.is_idle()) {
            // Events emitted just before idle are still in the channel.
            for t in sessions.iter_mut() {
                t.pump(reporter);
            }
            return interrupted;
        }
        progress(sessions.iter().map(|t| &**t), reporter, base);
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {}
            _ = &mut ctrl_c => {
                if interrupted {
                    reporter.flush();
                    std::process::exit(Exit::Interrupted.code());
                }
                interrupted = true;
                reporter.note("stopping; press Ctrl+C again to quit now");
                for t in sessions.iter() {
                    t.session.cancel();
                }
                ctrl_c.set(tokio::signal::ctrl_c());
            }
        }
    }
}

pub fn progress<'a>(sessions: impl IntoIterator<Item = &'a Tracked>, reporter: &mut Reporter, base: &Tally) {
    let mut tally = *base;
    let mut pending = 0;
    let mut discovering = false;
    for t in sessions {
        let totals = t.session.totals();
        tally.add(&totals);
        pending += totals.discovered + totals.queued + totals.active;
        discovering |= t.is_discovering();
    }
    reporter.progress(&tally, pending, discovering);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_contract() {
        let ok = Tally { done: 1, ..Tally::default() };
        assert_eq!(exit_status(&ok, true, false), Exit::Ok);
        let failed = Tally { done: 1, failed: 1, ..Tally::default() };
        assert_eq!(exit_status(&failed, false, false), Exit::Ok);
        assert_eq!(exit_status(&failed, true, false), Exit::Failed);
        let missing = Tally { missing: 1, ..Tally::default() };
        assert_eq!(exit_status(&missing, true, false), Exit::Failed);
        assert_eq!(exit_status(&missing, false, false), Exit::Nothing);
        assert_eq!(exit_status(&Tally { unsupported: 3, ..Tally::default() }, false, false), Exit::Nothing);
        assert_eq!(exit_status(&ok, false, true), Exit::Interrupted);
    }
}
