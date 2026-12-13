//! Non-destructive queue controls. A pause releases the worker and its scratch
//! output. Resume always starts a fresh encode from the original input.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunState {
    Queued,
    Running,
    Paused,
    Stopped,
    Finished,
}

impl Session {
    /// Per-file queries read a single atomic cell. Batch queries use the existing
    /// bounded group counters and the number of paused jobs, never a file scan.
    pub fn run_state(&self, file: Option<FileId>) -> Option<RunState> {
        if let Some(id) = file {
            let cell = self.0.cells.get(id.0)?;
            return match cell.state() {
                CellState::Queued => Some(match cell.value() {
                    QUEUED_PAUSED => RunState::Paused,
                    QUEUED_STOPPED => RunState::Stopped,
                    _ => RunState::Queued,
                }),
                CellState::Active => Some(RunState::Running),
                CellState::Final if cell.is_hidden() => None,
                _ => Some(RunState::Finished),
            };
        }
        let walking = !lock(&self.0.discoveries).is_empty();
        let store = read(&self.0.store);
        let t = store.totals();
        let runnable = t.active + t.queued + t.discovered > store.paused;
        if runnable && t.active != 0 {
            Some(RunState::Running)
        } else if runnable || (walking && !store.pause_new) {
            Some(RunState::Queued)
        } else if store.paused != 0 || (walking && store.pause_new) {
            Some(RunState::Paused)
        } else if t.cancelled != 0 {
            Some(RunState::Stopped)
        } else {
            (t.files != 0).then_some(RunState::Finished)
        }
    }

    /// Hold unfinished work. Identification continues so paused files remain
    /// selectable and the rest of a folder drop can be shown.
    pub fn pause(&self, file: Option<FileId>) {
        let core = &self.0;
        {
            // Keep the walk alive through setting pause_new so its final batch
            // cannot race the decision to hold subsequent discoveries.
            let walks = file.is_none().then(|| lock(&core.discoveries));
            let mut store = write(&core.store);
            if let Some(walks) = walks {
                store.pause_new = !walks.is_empty();
            }
            for i in indices(file, store.table.len()) {
                let id = FileId(i);
                if store.table.has_flag(id, flags::REMOVED | flags::PAUSED | flags::STOPPING)
                    || !matches!(
                        store.table.status(id),
                        FileStatus::Queued | FileStatus::Active | FileStatus::Discovered
                    )
                {
                    continue;
                }
                store.mutate(id, |t| {
                    t.set_flag(id, flags::PAUSED, true);
                    t.set_flag(id, flags::RESUMING | flags::REQUEUE, false);
                });
                if store.table.status(id) == FileStatus::Active
                    && let Some(flag) = lock(&core.inflight).get(&i)
                {
                    flag.store(true, Ordering::Release);
                }
                core.cells
                    .update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, QUEUED_PAUSED) });
            }
        }
        if file.is_none() {
            core.drop_queued();
        }
        core.check_idle();
    }

    /// Resume only the selected paused jobs. Jobs still unwinding return their
    /// slot before the replacement starts, preventing two writers for one file.
    pub fn resume(&self, file: Option<FileId>) {
        let core = &self.0;
        let mut ready = Vec::new();
        {
            let mut store = write(&core.store);
            if file.is_none() {
                store.pause_new = false;
            }
            for i in indices(file, store.table.len()) {
                let id = FileId(i);
                if store.table.has_flag(id, flags::REMOVED) || !store.table.has_flag(id, flags::PAUSED) {
                    continue;
                }
                store.mutate(id, |t| {
                    t.set_flag(id, flags::PAUSED, false);
                    match t.status(id) {
                        FileStatus::Active => t.set_flag(id, flags::RESUMING, true),
                        FileStatus::Queued => ready.push(i),
                        _ => {}
                    }
                });
                core.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, 0) });
            }
        }
        if !core.held.load(Ordering::Acquire) {
            core.queue(&ready, file.is_some());
        }
        core.check_idle();
    }

    /// Cancel queued, paused or running work without removing files or undoing results.
    pub fn stop(&self, file: Option<FileId>) {
        if let Some(id) = file {
            self.cancel_file(id);
        } else {
            self.cancel();
        }
    }

    /// Remove this batch from the session, preserving disk files. The returned
    /// high-water mark lets clients ignore late cell updates from old IDs.
    pub fn clear(&self) -> u32 {
        self.cancel();
        let core = &self.0;
        let end = self.len();
        // Keep stable IDs for remote clients. Bound the temporary list and
        // release the write lock between chunks on very large sessions.
        let mut ids = Vec::with_capacity(4096);
        for first in (0..end).step_by(4096) {
            ids.clear();
            ids.extend((first..first.saturating_add(4096).min(end)).map(FileId));
            self.remove_files(&ids);
        }
        let mut extras = lock(&core.extras);
        extras.inputs.retain(|&id, _| id >= end);
        extras.outputs.retain(|&id, _| id >= end);
        extras.errors.retain(|&id, _| id >= end);
        extras.notes.retain(|&id, _| id >= end);
        end
    }
}

fn indices(file: Option<FileId>, len: u32) -> Range<u32> {
    file.map_or(0..len, |id| id.0..id.0.saturating_add(1).min(len))
}

impl SessionCore {
    pub(super) fn drop_queued(&self) {
        lock(&self.run_queue).clear();
        let me: *const SessionCore = self;
        self.engine.scheduler.retain(|job| !std::ptr::addr_eq(Arc::as_ptr(&job.runner), me));
    }

    pub(super) fn stop_job(&self, store: &mut Store, id: FileId) {
        if store.table.has_flag(id, flags::REMOVED)
            || !matches!(store.table.status(id), FileStatus::Queued | FileStatus::Discovered | FileStatus::Active)
        {
            return;
        }
        store.mutate(id, |t| {
            t.set_flag(id, flags::PAUSED | flags::RESUMING | flags::REQUEUE, false);
            if t.status(id) == FileStatus::Active {
                t.set_flag(id, flags::STOPPING, true);
                if let Some(flag) = lock(&self.inflight).get(&id.0) {
                    flag.store(true, Ordering::Release);
                }
            } else {
                t.set_status(id, FileStatus::Cancelled);
            }
        });
        self.cells.update(id.0, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, QUEUED_STOPPED) });
    }
}
