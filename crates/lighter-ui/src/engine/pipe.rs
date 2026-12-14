//! What travels from the engine to the UI thread: the file index map, the cell updates and
//! structural events waiting for the next frame, and the cached aggregates.
//!
//! The canvas draws every file it is told about, so it only hears of files that are drawn: a
//! core file joins the UI's index space (dense, append-only) when its cell first becomes
//! visible. Files without a codec stay hidden, and files the header check is still reading
//! appear once they have a group. A file the canvas already shows that turns out to have no
//! codec is drawn as an error ("No codec for this file's type"), and files removed from the
//! session are taken out by renumbering the canvas (`SessionCleared`, then the new indices).

use std::collections::{HashMap, HashSet};

use lighter_core::cells::{Cell, CellBoard, CellState, CellUpdate as CoreUpdate, FINAL_ERROR, FINAL_HIDDEN};
use lighter_core::session::{Count, NO_GROUP, Session, Totals as CoreTotals};

use super::catalog::Catalog;
use crate::backend::{BackendEvent, CodecSummary, FileIndex, GroupSummary, RunState, Totals};
use crate::cells::{CellMirror, CellUpdate};

/// Not in the UI's index space.
const UNMAPPED: u32 = u32::MAX;

/// Cell updates kept for the UI before a full resync is cheaper (8 bytes each).
const PENDING_CAP: usize = 1 << 18;

/// Tiles exist for this many files (previews and tiles only up to 100).
const TILE_MAX: u32 = 100;

/// Count rejected provisional files when they change. A refresh holds the same
/// lock as the UI, so it must never scan the rejected files once per group.
#[derive(Default)]
struct Rejections {
    files: HashMap<u32, u8>,
    counts: Vec<u64>,
}

impl Rejections {
    fn record(&mut self, file: u32, group: u8) -> bool {
        let std::collections::hash_map::Entry::Vacant(entry) = self.files.entry(file) else {
            return false;
        };
        entry.insert(group);
        let i = usize::from(group);
        if self.counts.len() <= i {
            self.counts.resize(i + 1, 0);
        }
        self.counts[i] += 1;
        true
    }

    fn count(&self, group: u8) -> u64 {
        self.counts.get(usize::from(group)).copied().unwrap_or(0)
    }

    fn remove(&mut self, file: u32) {
        if let Some(group) = self.files.remove(&file) {
            self.counts[usize::from(group)] -= 1;
        }
    }
}

#[derive(Default)]
pub(crate) struct Pipe {
    pub(super) run_state: Option<RunState>,
    core_to_ui: Vec<u32>,
    ui_to_core: Vec<u32>,
    /// Core cells below this were looked at; later ones are read by the next scan.
    scanned: u32,
    /// Core files taken out of the session; never drawn again.
    removed: HashSet<u32>,
    /// Drawn files that turned out to have no codec, with the group they are drawn in.
    no_codec: Rejections,
    pending: Vec<CellUpdate>,
    /// The UI's mirror must be replaced as a whole.
    resync: bool,
    /// `SessionCleared` goes out before any further cells (renumbering).
    clear: bool,
    /// UI files announced with `FilesAdded`.
    announced: u32,
    events: Vec<BackendEvent>,
    /// The UI was woken and has not drained since.
    woken: bool,
    /// Something the compartment shows changed (it re-reads on `settings_generation`): one
    /// frame is due even without cells or events.
    poked: bool,
    totals: Totals,
    groups: Vec<GroupSummary>,
    codecs: Vec<CodecSummary>,
    /// Drawable and unsupported counts at the start of the current batch.
    submitted: Option<(u32, u64)>,
}

/// What the UI thread takes in one `drain_cells`.
pub(crate) struct Drained {
    pub events: Vec<BackendEvent>,
    /// Ask for another frame after `poll` (the cells after a renumbering follow it).
    pub again: bool,
}

impl Pipe {
    pub fn clear_batch(&mut self) {
        *self = Self { clear: true, ..Self::default() };
    }

    pub fn ui_len(&self) -> u32 {
        self.ui_to_core.len() as u32
    }

    pub fn core_of(&self, ui: FileIndex) -> Option<u32> {
        self.ui_to_core.get(ui as usize).copied()
    }

    /// Core files of UI files `first..first + count` (fewer at the end).
    pub fn cores(&self, first: FileIndex, count: u32) -> Vec<u32> {
        let start = (first as usize).min(self.ui_to_core.len());
        let end = start.saturating_add(count as usize).min(self.ui_to_core.len());
        self.ui_to_core[start..end].to_vec()
    }

    pub fn ui_of(&self, core: u32) -> Option<FileIndex> {
        self.core_to_ui.get(core as usize).copied().filter(|&u| u != UNMAPPED)
    }

    pub fn totals(&self) -> Totals {
        self.totals
    }

    pub fn groups(&self) -> Vec<GroupSummary> {
        self.groups.clone()
    }

    pub fn codecs(&self) -> Vec<CodecSummary> {
        self.codecs.clone()
    }

    pub fn has_no_codec(&self, core: u32) -> bool {
        self.no_codec.files.contains_key(&core)
    }

    pub fn push_event(&mut self, event: BackendEvent) {
        self.events.push(event);
    }

    /// Asks for a frame without cells or events (settings changed).
    pub fn poke(&mut self) {
        self.poked = true;
    }

    /// Marks the UI as woken; true if it was not already (the caller wakes it).
    pub fn take_wake(&mut self) -> bool {
        let has_news = !self.pending.is_empty()
            || self.resync
            || self.clear
            || self.poked
            || !self.events.is_empty()
            || self.announced != self.ui_len();
        has_news && !std::mem::replace(&mut self.woken, true)
    }

    pub fn mark_submission(&mut self, skipped: u64) {
        self.submitted.get_or_insert((self.ui_len(), skipped));
    }

    /// Report unsupported types even in a batch with usable files. An earlier idle event
    /// with neither new files nor new skips must not consume the current submission.
    pub fn take_skipped(&mut self, skipped_now: u64) -> Option<u64> {
        let (len, skipped) = self.submitted?;
        if self.ui_len() > len || skipped_now > skipped {
            self.submitted = None;
        }
        skipped_now.checked_sub(skipped).filter(|&n| n > 0)
    }

    fn map(&mut self, core: u32, packed: u32, misc: u8) {
        if self.removed.contains(&core) {
            return;
        }
        let ui = self.ui_len();
        if self.core_to_ui.len() <= core as usize {
            self.core_to_ui.resize(core as usize + 1, UNMAPPED);
        }
        self.core_to_ui[core as usize] = ui;
        self.ui_to_core.push(core);
        self.push_cell(ui, present(packed, misc));
    }

    fn push_cell(&mut self, ui: u32, packed: u32) {
        if self.resync {
            return;
        }
        if self.pending.len() >= PENDING_CAP {
            self.pending = Vec::new();
            self.resync = true;
            return;
        }
        self.pending.push(CellUpdate { index: ui, packed });
    }

    /// Looks at core cells added since the last scan.
    pub fn scan(&mut self, board: &CellBoard, misc: u8) {
        let len = board.len();
        for i in self.scanned..len {
            if let Some(cell) = board.get(i)
                && !cell.is_hidden()
                && self.ui_of(i).is_none()
            {
                self.map(i, cell.0, misc);
            }
        }
        self.scanned = self.scanned.max(len);
    }

    /// After lost updates: every cell again, and the UI's mirror replaced.
    pub fn rescan(&mut self, board: &CellBoard, misc: u8) {
        self.scanned = 0;
        self.scan(board, misc);
        for &core in &self.ui_to_core {
            if let Some(cell) = board.get(core)
                && cell.is_hidden()
            {
                self.no_codec.record(core, ui_group(cell, misc));
            }
        }
        self.pending.clear();
        self.resync = true;
    }

    /// One update from the core's cell stream. Returns the UI file that turned into an error
    /// (no codec after all), if this update did that.
    pub fn update(&mut self, u: CoreUpdate, misc: u8) -> Option<FileIndex> {
        if u.index >= self.scanned || self.removed.contains(&u.index) {
            return None;
        }
        let cell = Cell(u.packed);
        match self.ui_of(u.index) {
            Some(ui) => {
                let mut became_error = None;
                if cell.is_hidden() && self.no_codec.record(u.index, ui_group(cell, misc)) {
                    became_error = Some(ui);
                }
                self.push_cell(ui, present(u.packed, misc));
                became_error
            }
            None if !cell.is_hidden() => {
                self.map(u.index, u.packed, misc);
                None
            }
            None => None,
        }
    }

    /// Files about to be removed: their hidden cells are not errors.
    pub fn removing(&mut self, cores: &[u32]) {
        self.removed.extend(cores.iter().copied());
    }

    /// Renumbers the canvas without the removed files: `SessionCleared` now, then (next
    /// frame) the remaining files as new indices with their cells.
    pub fn renumber(&mut self) {
        let removed = &self.removed;
        self.ui_to_core.retain(|&core| {
            if removed.contains(&core) {
                self.no_codec.remove(core);
                return false;
            }
            true
        });
        self.core_to_ui.iter_mut().for_each(|u| *u = UNMAPPED);
        for (ui, &core) in self.ui_to_core.iter().enumerate() {
            self.core_to_ui[core as usize] = ui as u32;
        }
        self.pending = Vec::new();
        self.events.retain(|e| matches!(e, BackendEvent::Notice(_) | BackendEvent::Unsupported(_)));
        if !self.ui_to_core.is_empty() {
            self.events.push(BackendEvent::GroupsChanged);
            self.touch_tiles(true);
        }
        self.resync = true;
        self.clear = true;
        self.announced = 0;
    }

    /// Recomputes totals, groups and codec chips; queues `GroupsChanged` when they moved.
    pub fn refresh(&mut self, a: &Aggregates, catalog: &Catalog, discovering: bool) {
        if self.run_state != a.run_state {
            self.run_state = a.run_state;
            self.poke();
        }
        let core = a.totals;
        let shown = self.no_codec.files.len() as u64;
        self.totals = Totals {
            files: u64::from(self.ui_len()),
            bytes_in: core.bytes_before,
            bytes_out: core.bytes_after,
            finished: core.finished() + shown,
            failed: core.failed + shown,
            skipped: core.unsupported.saturating_sub(shown),
            discovering,
        };
        let mut groups = Vec::with_capacity(catalog.groups.len());
        for ((g, entry), t) in catalog.groups.iter().enumerate().zip(&a.groups) {
            let g = g as u8;
            let mut extra = self.no_codec.count(g);
            if g == catalog.misc {
                // Files whose header could not be read have no group; they are drawn as misc.
                extra += a.unread.failed;
            }
            let files = t.files + extra;
            if files == 0 {
                continue;
            }
            groups.push(GroupSummary {
                group: g,
                name: entry.name.to_owned(),
                files,
                bytes_in: t.bytes_before,
                bytes_out: t.bytes_after,
                finished: t.finished() + extra,
            });
        }
        let mut codecs: Vec<CodecSummary> = a
            .codecs
            .iter()
            .filter_map(|&(c, count)| {
                let entry = catalog.codecs.get(c as usize)?;
                Some(CodecSummary {
                    id: entry.id.to_owned(),
                    name: entry.name.to_owned(),
                    group: entry.group,
                    files: count.files,
                    bytes: count.bytes,
                })
            })
            .collect();
        codecs.sort_by(|a, b| b.files.cmp(&a.files).then_with(|| a.name.cmp(&b.name)));
        if groups != self.groups || codecs != self.codecs {
            self.groups = groups;
            self.codecs = codecs;
            self.events.push(BackendEvent::GroupsChanged);
        }
    }

    /// `FileUpdated` (and, with previews, `SurfaceReady`) for every file that has a tile.
    pub fn touch_tiles(&mut self, with_surfaces: bool) {
        let n = self.ui_len().min(TILE_MAX);
        for ui in 0..n {
            self.events.push(BackendEvent::FileUpdated(ui));
            if with_surfaces {
                self.events.push(BackendEvent::SurfaceReady(ui));
            }
        }
    }

    /// Hands the UI its cells and events for this frame. Structural events come after the
    /// cells they refer to: `FilesAdded` first, for files whose cells are in `mirror` now.
    pub fn drain(&mut self, mirror: &mut CellMirror, board: Option<&CellBoard>, misc: u8) -> Drained {
        self.woken = false;
        self.poked = false;
        if self.clear {
            // The UI resets its mirror on `SessionCleared`; the cells follow next frame.
            self.clear = false;
            return Drained { events: vec![BackendEvent::SessionCleared], again: true };
        }
        if self.resync {
            self.resync = false;
            self.pending.clear();
            let cells: Vec<u32> = match board {
                Some(board) => self
                    .ui_to_core
                    .iter()
                    .map(|&core| board.get(core).map_or(lost_cell(misc), |c| present(c.0, misc)))
                    .collect(),
                None => Vec::new(),
            };
            mirror.replace(&cells);
        } else if !self.pending.is_empty() {
            mirror.apply_all(&self.pending);
            self.pending.clear();
        }
        let mut events = Vec::with_capacity(self.events.len() + 1);
        let len = self.ui_len();
        if len > self.announced {
            events.push(BackendEvent::FilesAdded { first: self.announced, count: len - self.announced });
            self.announced = len;
        }
        events.append(&mut self.events);
        Drained { events, again: false }
    }
}

/// The session's tallies, read before the pipe is locked (the store's lock may wait behind a
/// settings change walking every file; the UI must never wait behind that).
pub(crate) struct Aggregates {
    run_state: Option<RunState>,
    pub totals: CoreTotals,
    /// By registry group index.
    pub groups: Vec<CoreTotals>,
    /// Files without a group.
    pub unread: CoreTotals,
    pub codecs: Vec<(u16, Count)>,
}

impl Aggregates {
    pub fn read(session: &Session, groups: usize) -> Aggregates {
        Aggregates {
            run_state: session.run_state(None),
            totals: session.totals(),
            groups: (0..groups).map(|g| session.group_totals(g as u8)).collect(),
            unread: session.group_totals(NO_GROUP),
            codecs: session.codec_counts(),
        }
    }
}

/// The group a cell is drawn in: files without one (unreadable headers) are drawn as misc.
fn ui_group(cell: Cell, misc: u8) -> u8 {
    if cell.group() == NO_GROUP { misc } else { cell.group() }
}

/// A core cell as the canvas draws it. The layouts are the same bit for bit
/// (`crate::cells`); a drawn file that has no codec after all shows as an error.
fn present(packed: u32, misc: u8) -> u32 {
    let mut cell = Cell(packed);
    if cell.group() == NO_GROUP {
        cell = cell.with_group(misc);
    }
    if cell.state() == CellState::Final && cell.value() == FINAL_HIDDEN {
        cell = cell.with_value(FINAL_ERROR);
    }
    cell.0
}

/// A cell the board no longer has (cannot happen while the session lives).
fn lost_cell(misc: u8) -> u32 {
    Cell::pack(misc, CellState::Final, false, FINAL_ERROR, 0, 0).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cells::{Cell as UiCell, CellState as UiState};

    #[test]
    fn core_and_ui_cells_share_one_layout() {
        let core = Cell::pack(3, CellState::Done, true, 87, 200, 31);
        let ui = UiCell(present(core.0, 4));
        assert_eq!(
            (ui.group(), ui.state(), ui.has_pip(), ui.value(), ui.luma_hash(), ui.decay()),
            (3, UiState::Done, true, 87, 200, 31)
        );
    }

    #[test]
    fn hidden_and_groupless_cells_are_drawn_as_errors_in_misc() {
        let hidden = Cell::pack(1, CellState::Final, false, FINAL_HIDDEN, 9, 0);
        let ui = UiCell(present(hidden.0, 4));
        assert_eq!((ui.group(), ui.state(), ui.value()), (1, UiState::Settled, crate::cells::VALUE_ERROR));
        let unread = Cell::pack(NO_GROUP, CellState::Final, false, FINAL_ERROR, 9, 0);
        assert_eq!(UiCell(present(unread.0, 4)).group(), 4);
    }

    #[test]
    fn only_drawn_files_get_indices_in_the_order_they_appear() {
        let mut p = Pipe { scanned: 4, ..Pipe::default() };
        let queued = |g| Cell::pack(g, CellState::Queued, false, 0, 0, 0).0;
        let hidden = Cell::pack(NO_GROUP, CellState::Final, false, FINAL_HIDDEN, 0, 0).0;
        p.update(CoreUpdate { index: 2, packed: queued(0) }, 4);
        p.update(CoreUpdate { index: 0, packed: hidden }, 4);
        p.update(CoreUpdate { index: 0, packed: queued(1) }, 4);
        p.update(CoreUpdate { index: 9, packed: queued(1) }, 4);
        assert_eq!(p.ui_to_core, vec![2, 0], "index 9 waits for the scan");
        assert_eq!((p.ui_of(2), p.ui_of(0), p.ui_of(1)), (Some(0), Some(1), None));
        let mut mirror = CellMirror::new();
        let d = p.drain(&mut mirror, None, 4);
        assert_eq!(mirror.len(), 2);
        assert_eq!(d.events, vec![BackendEvent::FilesAdded { first: 0, count: 2 }]);
        assert!(!d.again);
    }

    #[test]
    fn a_drawn_file_without_a_codec_becomes_an_error_once() {
        let mut p = Pipe { scanned: 1, ..Pipe::default() };
        p.update(CoreUpdate { index: 0, packed: Cell::pack(0, CellState::Queued, false, 0, 0, 0).0 }, 4);
        let hidden = Cell::pack(0, CellState::Final, false, FINAL_HIDDEN, 0, 0).0;
        assert_eq!(p.update(CoreUpdate { index: 0, packed: hidden }, 4), Some(0));
        assert_eq!(p.update(CoreUpdate { index: 0, packed: hidden }, 4), None);
        assert!(p.has_no_codec(0));
        assert_eq!(p.no_codec.count(0), 1);
        assert_eq!(p.no_codec.count(4), 0);
        p.removing(&[0]);
        p.renumber();
        assert_eq!(p.no_codec.count(0), 0);
        assert!(!p.has_no_codec(0));
    }

    #[test]
    fn removal_renumbers_after_a_cleared_frame() {
        let mut p = Pipe { scanned: 3, ..Pipe::default() };
        for i in 0..3 {
            p.update(CoreUpdate { index: i, packed: Cell::pack(0, CellState::Queued, false, 0, 0, 0).0 }, 4);
        }
        let mut mirror = CellMirror::new();
        p.drain(&mut mirror, None, 4);
        p.removing(&[1]);
        p.update(CoreUpdate { index: 1, packed: Cell::pack(0, CellState::Final, false, FINAL_HIDDEN, 0, 0).0 }, 4);
        assert!(!p.has_no_codec(1), "removed files are not errors");
        p.renumber();
        assert_eq!(p.ui_to_core, vec![0, 2]);
        let first = p.drain(&mut mirror, None, 4);
        assert_eq!(first.events, vec![BackendEvent::SessionCleared]);
        assert!(first.again);
        let second = p.drain(&mut mirror, None, 4);
        assert_eq!(second.events.first(), Some(&BackendEvent::FilesAdded { first: 0, count: 2 }));
        assert!(second.events.contains(&BackendEvent::GroupsChanged));
        assert!(second.events.contains(&BackendEvent::FileUpdated(0)));
        assert!(second.events.contains(&BackendEvent::SurfaceReady(0)));
        assert!(second.events.contains(&BackendEvent::FileUpdated(1)));
        assert!(second.events.contains(&BackendEvent::SurfaceReady(1)));
        assert_eq!(p.ui_of(2), Some(1));
        assert_eq!(p.ui_of(1), None);
    }
}
