//! Non-destructive queue controls. Active jobs suspend in place when paused and
//! resume from the exact point where they left off.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunState {
    Queued,
    Running,
    Paused,
    Stopped,
    Finished,
    Ready,
}

impl Session {
    /// Per-file queries read a single atomic cell. Batch queries use the existing
    /// bounded group counters and paused counters, never a file scan.
    pub fn run_state(&self, file: Option<FileId>) -> Option<RunState> {
        let held = self.0.held.load(Ordering::Acquire);
        if let Some(id) = file {
            let cell = self.0.cells.get(id.0)?;
            return match cell.state() {
                CellState::Queued => {
                    let v = cell.value();
                    Some(if is_queued_paused(v) {
                        RunState::Paused
                    } else if v == QUEUED_STOPPED {
                        RunState::Stopped
                    } else if held || v == crate::cells::QUEUED_READY {
                        RunState::Ready
                    } else {
                        RunState::Queued
                    })
                }
                CellState::Active => Some(RunState::Running),
                CellState::Final if cell.is_hidden() => None,
                _ => Some(RunState::Finished),
            };
        }
        let walking = !lock(&self.0.discoveries).is_empty();
        let store = read(&self.0.store);
        let t = store.totals();
        let active_running = t.active.saturating_sub(store.paused_active);
        let paused_queued = store.paused.saturating_sub(store.paused_active);
        let queued_waiting = (t.queued + t.discovered).saturating_sub(paused_queued);
        if active_running != 0 {
            Some(RunState::Running)
        } else if held && (queued_waiting != 0 || walking) {
            Some(RunState::Ready)
        } else if queued_waiting != 0 || (walking && !store.pause_new) {
            Some(RunState::Queued)
        } else if store.ready_results != 0 && store.ready_results == store.paused {
            Some(RunState::Ready)
        } else if store.paused != 0 || (walking && store.pause_new) {
            Some(RunState::Paused)
        } else if t.cancelled != 0 {
            Some(RunState::Stopped)
        } else {
            (t.files != 0).then_some(RunState::Finished)
        }
    }

    /// Hold unfinished work in place. Active sandboxed jobs suspend so resuming continues
    /// from the same point; identification continues so newly discovered files appear.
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
            let inflight = lock(&core.inflight);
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
                let cell_value = if store.table.status(id) == FileStatus::Active
                    && let Some(ctrl) = inflight.get(&i)
                {
                    ctrl.pause();
                    paused_cell_value(ctrl.progress.load(Ordering::Relaxed))
                } else {
                    QUEUED_PAUSED
                };
                core.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, cell_value) });
            }
        }
        if file.is_none() {
            core.drop_queued();
        }
        core.check_idle();
    }

    /// Resume paused jobs (or start ready jobs when Auto Start was turned off).
    /// Stopped (`Cancelled`) jobs remain stopped unless explicitly rerun.
    pub fn resume(&self, file: Option<FileId>) {
        let core = &self.0;
        let held = core.held.load(Ordering::Acquire);
        let mut ready = Vec::new();
        let mut start_ready_all = false;
        {
            let mut store = write(&core.store);
            if file.is_none() {
                store.pause_new = false;
                if held && store.paused == 0 {
                    let t = store.totals();
                    if t.queued + t.discovered > 0 {
                        start_ready_all = true;
                    }
                }
            }
            if !start_ready_all {
                let inflight = lock(&core.inflight);
                for i in indices(file, store.table.len()) {
                    let id = FileId(i);
                    if store.table.has_flag(id, flags::REMOVED) {
                        continue;
                    }
                    if !store.table.has_flag(id, flags::PAUSED) {
                        if file.is_some() && held && store.table.status(id) == FileStatus::Queued {
                            ready.push(i);
                        }
                        continue;
                    }
                    let mut active_progress = None;
                    store.mutate(id, |t| {
                        t.set_flag(id, flags::PAUSED, false);
                        match t.status(id) {
                            FileStatus::Active => {
                                if let Some(ctrl) = inflight.get(&i) {
                                    ctrl.resume();
                                    active_progress = Some(ctrl.progress.load(Ordering::Relaxed));
                                } else {
                                    t.set_flag(id, flags::RESUMING, true);
                                }
                            }
                            FileStatus::Queued => ready.push(i),
                            _ => {}
                        }
                    });
                    if let Some(p) = active_progress {
                        core.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Active, p) });
                    } else {
                        core.cells.update(i, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, 0) });
                    }
                }
            }
        }
        if start_ready_all {
            self.start();
            return;
        }
        if file.is_some() || !core.held.load(Ordering::Acquire) {
            core.queue(&ready, file.is_some());
        }
        core.check_idle();
    }

    /// Starts held files or restarts stopped files while leaving completed results untouched.
    pub fn start_pending(&self, file: Option<FileId>) {
        let core = &self.0;
        let held = core.held.load(Ordering::Acquire);
        let mut stopped = Vec::new();
        let mut ready = Vec::new();
        let mut has_paused = false;
        {
            let mut store = write(&core.store);
            if file.is_none() {
                core.held.store(false, Ordering::Release);
                store.pause_new = false;
            }
            for i in indices(file, store.table.len()) {
                let id = FileId(i);
                if store.table.has_flag(id, flags::REMOVED) {
                    continue;
                }
                if store.table.has_flag(id, flags::PAUSED) {
                    has_paused = true;
                    continue;
                }
                match store.table.status(id) {
                    FileStatus::Cancelled => {
                        if file.is_some() && held && store.table.codec(id).is_none() {
                            store.mutate(id, |t| t.set_flag(id, flags::REQUEUE, true));
                        }
                        stopped.push(id);
                    }
                    FileStatus::Discovered if held && file.is_some() => {
                        store.mutate(id, |t| t.set_flag(id, flags::REQUEUE, true));
                    }
                    FileStatus::Queued if held => ready.push(i),
                    _ => {}
                }
            }
        }
        if has_paused {
            self.resume(file);
        }
        if !stopped.is_empty() {
            core.rerun_ids(&stopped, file.is_some());
        }
        if !ready.is_empty() {
            core.queue(&ready, file.is_some());
        }
        core.check_idle();
    }

    /// Re-runs the specified files immediately (used by Recompress, Retry, and re-drops),
    /// clearing stopped/undone state without touching files still queued or active.
    pub fn rerun(&self, files: &[FileId]) {
        self.0.rerun_ids(files, true);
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
                if let Some(ctrl) = lock(&self.inflight).get(&id.0) {
                    ctrl.cancel();
                }
            } else {
                t.set_status(id, FileStatus::Cancelled);
            }
        });
        self.cells.update(id.0, |c| if c.is_hidden() { c } else { c.with_state(CellState::Queued, QUEUED_STOPPED) });
    }
}
