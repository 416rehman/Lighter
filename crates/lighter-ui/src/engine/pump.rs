//! The pump: a task on the engine's runtime that moves session events and cell updates into
//! the [`Pipe`](super::pipe::Pipe) and wakes the UI. While the session works it looks every
//! [`TICK`] (cells change without events); when idle it sleeps until an event or a nudge.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lighter_core::cells::{CellTap, CellUpdate};
use lighter_core::discovery::DiscoveryReport;
use lighter_core::session::{PreviewData, Session, SessionEvent};
use lighter_core::undo::UndoReport;
use tokio::sync::broadcast::{self, error::TryRecvError};

use super::Shared;
use super::catalog::Catalog;
use super::pipe::{Aggregates, Pipe};
use crate::backend::BackendEvent;

/// How often cells are collected while the session works (twice per 60 Hz frame at most).
const TICK: Duration = Duration::from_millis(8);

pub(crate) async fn run(
    shared: Arc<Shared>,
    session: Session,
    catalog: Arc<Catalog>,
    mut events: broadcast::Receiver<SessionEvent>,
    tap: CellTap,
) {
    let mut batch = Vec::new();
    let mut updates: Vec<CellUpdate> = Vec::new();
    // Events were lost (the receiver lagged): everything is read again.
    let mut lagged = false;
    loop {
        if shared.stopping() {
            return;
        }
        loop {
            match events.try_recv() {
                Ok(e) => batch.push(e),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Lagged(_)) => lagged = true,
                Err(TryRecvError::Closed) => return,
            }
        }
        updates.clear();
        tap.drain_into(&mut updates);
        let resync = tap.take_resync() || std::mem::take(&mut lagged);
        step(&shared, &session, &catalog, &mut batch, &updates, resync);
        shared.wake_if_news();

        let busy = shared.walks.load(Ordering::Acquire) > 0 || !session.is_idle();
        if busy {
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                () = shared.nudge.notified() => {}
            }
        } else {
            tokio::select! {
                e = events.recv() => match e {
                    Ok(e) => batch.push(e),
                    Err(broadcast::error::RecvError::Lagged(_)) => lagged = true,
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                () = shared.nudge.notified() => {}
            }
        }
    }
}

fn step(
    shared: &Shared,
    session: &Session,
    catalog: &Catalog,
    batch: &mut Vec<SessionEvent>,
    updates: &[CellUpdate],
    resync: bool,
) {
    // Read before the pipe is locked: the store's lock can be held by a settings change that
    // walks every file, and the UI thread takes the pipe lock every frame.
    let aggregates = Aggregates::read(session, catalog.groups.len());
    let board = session.cells();
    let misc = catalog.misc;
    let mut settings_moved = false;
    let mut pipe = shared.pipe();
    // A retired task can already be executing when abort is requested. Its
    // cells and events must never map onto indices of the next batch.
    if shared.session.get().is_none_or(|s| s.id() != session.id()) {
        return;
    }
    if resync {
        pipe.rescan(board, misc);
        pipe.touch_tiles(true);
        if session.is_idle() {
            // A lost `DiscoveryFinished` must not leave the slab saying it is still looking.
            shared.walks.store(0, Ordering::Release);
        }
    } else {
        for &u in updates {
            if let Some(ui) = pipe.update(u, misc) {
                pipe.push_event(BackendEvent::FileUpdated(ui));
            }
        }
        pipe.scan(board, misc);
    }
    for event in batch.drain(..) {
        settings_moved |= translate(shared, session, &mut pipe, event);
    }
    pipe.refresh(&aggregates, catalog, shared.walks.load(Ordering::Acquire) > 0);
    if settings_moved {
        pipe.poke();
    }
    drop(pipe);
    if settings_moved {
        shared.generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// One session event in the UI's terms. True when the compartment's numbers moved.
fn translate(shared: &Shared, session: &Session, pipe: &mut Pipe, event: SessionEvent) -> bool {
    match event {
        // New files are found by scanning the cell board.
        SessionEvent::Discovery { .. } | SessionEvent::FilesAdded { .. } => false,
        SessionEvent::DiscoveryFinished(report) => {
            let _ = shared.walks.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            if let Some(text) = walk_errors(&report) {
                pipe.push_event(BackendEvent::Notice(text));
            }
            false
        }
        // The codec chips of the session compartment.
        SessionEvent::CodecsAssigned { .. } => true,
        SessionEvent::FileFinished { file, .. } => {
            if let Some(ui) = pipe.ui_of(file.0) {
                pipe.push_event(BackendEvent::FileUpdated(ui));
            }
            false
        }
        SessionEvent::Preview(file) => {
            if let Some(ui) = pipe.ui_of(file.0) {
                if matches!(session.preview(file), Some(PreviewData::PageAspect { .. })) {
                    pipe.push_event(BackendEvent::FileUpdated(ui));
                } else {
                    pipe.push_event(BackendEvent::SurfaceReady(ui));
                }
            }
            false
        }
        SessionEvent::PendingApply { .. } | SessionEvent::Applied { .. } => true,
        SessionEvent::Idle(totals) => {
            if let Some(skipped) = pipe.take_skipped(totals.unsupported) {
                pipe.push_event(BackendEvent::Unsupported(skipped));
            }
            true
        }
        SessionEvent::Undone(report) => undone(pipe, &report, false),
        SessionEvent::Redone(report) => undone(pipe, &report, true),
    }
}

/// Undo or redo moved files: say what happened and refresh the tiles.
fn undone(pipe: &mut Pipe, report: &UndoReport, redo: bool) -> bool {
    for f in &report.failures {
        tracing::warn!(?f, redo, "undo left a file as is");
    }
    pipe.push_event(BackendEvent::Notice(report.summary(redo)));
    pipe.touch_tiles(false);
    true
}

/// "Could not read …" for folders and files the walk could not open.
fn walk_errors(report: &DiscoveryReport) -> Option<String> {
    let total = report.errors_total.max(report.errors.len() as u64);
    match total {
        0 => None,
        1 => {
            let e = report.errors.first()?;
            let name =
                e.path.file_name().map_or_else(|| e.path.display().to_string(), |n| n.to_string_lossy().into_owned());
            Some(format!("Could not read {name}: {}", e.message))
        }
        n => Some(format!("Could not read {n} items")),
    }
}
