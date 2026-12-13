//! Packed per-file cells and the UI's CPU mirror of them.
//!
//! ```text
//! bits 0..7   group_id
//! bits 8..9   state: 0 Queued, 1 Active, 2 Done, 3 Error/Optimal
//! bit  10     has_override_pip
//! bits 11..18 progress (Active) or savings % (Done), 0..=100; state 3: 0 = Optimal, 255 = Error
//! bits 19..26 visual_luma_hash
//! bits 27..31 decay_frames (31 on a state change; the renderer decrements per frame)
//! ```
//! The GPU reads the same `u32`s (see `shaders/mosaic.wgsl`), so this module and the shader
//! must agree bit for bit; the tests below pin the layout.

use bytemuck::{Pod, Zeroable};

const GROUP_SHIFT: u32 = 0;
const STATE_SHIFT: u32 = 8;
const PIP_SHIFT: u32 = 10;
const VALUE_SHIFT: u32 = 11;
const HASH_SHIFT: u32 = 19;
const DECAY_SHIFT: u32 = 27;

const GROUP_MASK: u32 = 0xFF;
const STATE_MASK: u32 = 0x3;
const VALUE_MASK: u32 = 0xFF;
const HASH_MASK: u32 = 0xFF;
const DECAY_MASK: u32 = 0x1F;

/// Value of the `value` field in state 3 that marks an error (0 marks AlreadyOptimal).
pub const VALUE_ERROR: u8 = 255;
/// `decay_frames` written on every state change.
pub const DECAY_MAX: u8 = 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CellState {
    Queued = 0,
    Active = 1,
    Done = 2,
    /// Error or AlreadyOptimal; see [`Cell::outcome`].
    Settled = 3,
}

/// What a finished cell means for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Running { progress: u8 },
    Saved { percent: u8 },
    Optimal,
    Error,
}

/// One packed cell.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Pod, Zeroable)]
pub struct Cell(pub u32);

impl Cell {
    pub const fn pack(group: u8, state: CellState, pip: bool, value: u8, luma_hash: u8, decay: u8) -> Cell {
        Cell(
            ((group as u32) << GROUP_SHIFT)
                | ((state as u32) << STATE_SHIFT)
                | ((pip as u32) << PIP_SHIFT)
                | ((value as u32) << VALUE_SHIFT)
                | ((luma_hash as u32) << HASH_SHIFT)
                | (((decay as u32) & DECAY_MASK) << DECAY_SHIFT),
        )
    }

    pub const fn group(self) -> u8 {
        ((self.0 >> GROUP_SHIFT) & GROUP_MASK) as u8
    }

    pub const fn state(self) -> CellState {
        match (self.0 >> STATE_SHIFT) & STATE_MASK {
            0 => CellState::Queued,
            1 => CellState::Active,
            2 => CellState::Done,
            _ => CellState::Settled,
        }
    }

    pub const fn has_pip(self) -> bool {
        (self.0 >> PIP_SHIFT) & 1 == 1
    }

    /// Progress while Active, savings % when Done, 0/255 in state 3.
    pub const fn value(self) -> u8 {
        ((self.0 >> VALUE_SHIFT) & VALUE_MASK) as u8
    }

    pub const fn luma_hash(self) -> u8 {
        ((self.0 >> HASH_SHIFT) & HASH_MASK) as u8
    }

    pub const fn decay(self) -> u8 {
        ((self.0 >> DECAY_SHIFT) & DECAY_MASK) as u8
    }

    pub const fn with_decay(self, decay: u8) -> Cell {
        Cell((self.0 & !(DECAY_MASK << DECAY_SHIFT)) | (((decay as u32) & DECAY_MASK) << DECAY_SHIFT))
    }

    pub const fn outcome(self) -> Outcome {
        match self.state() {
            CellState::Queued => Outcome::Pending,
            CellState::Active => Outcome::Running { progress: clamp_pct(self.value()) },
            CellState::Done => Outcome::Saved { percent: clamp_pct(self.value()) },
            CellState::Settled => {
                if self.value() == VALUE_ERROR {
                    Outcome::Error
                } else {
                    Outcome::Optimal
                }
            }
        }
    }
}

const fn clamp_pct(v: u8) -> u8 {
    if v > 100 { 100 } else { v }
}

/// One telemetry record: `index` into the session's cell array and its new packed value.
/// 8 bytes little-endian on the wire (server WebSocket frames use the same layout).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
pub struct CellUpdate {
    pub index: u32,
    pub packed: u32,
}

impl CellUpdate {
    pub fn to_le_bytes(self) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&self.index.to_le_bytes());
        b[4..].copy_from_slice(&self.packed.to_le_bytes());
        b
    }

    pub fn from_le_bytes(b: [u8; 8]) -> CellUpdate {
        CellUpdate {
            index: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            packed: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        }
    }
}

/// Cells per dirty-tracking page: 1024 cells = 4 KiB of GPU buffer.
pub const PAGE_CELLS: usize = 1024;

/// Per-state counts, maintained incrementally so the UI never scans a million cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellCounts {
    pub queued: u64,
    pub active: u64,
    pub done: u64,
    pub settled: u64,
}

impl CellCounts {
    fn add(&mut self, cell: Cell, delta: i64) {
        let slot = match cell.state() {
            CellState::Queued => &mut self.queued,
            CellState::Active => &mut self.active,
            CellState::Done => &mut self.done,
            CellState::Settled => &mut self.settled,
        };
        *slot = slot.saturating_add_signed(delta);
    }
}

/// The UI's copy of the session's cell array.
///
/// The backend drains its `CellUpdate` ring into this once per frame; the renderer uploads only
/// the 4 KiB pages that changed. Decay pulses are counted down here, one step per rendered
/// frame, so the GPU copy never diverges from the CPU copy.
#[derive(Debug, Default)]
pub struct CellMirror {
    cells: Vec<Cell>,
    dirty: Vec<u64>,
    any_dirty: bool,
    pulsing: Vec<u32>,
    counts: CellCounts,
    generation: u64,
}

impl CellMirror {
    pub fn new() -> CellMirror {
        CellMirror::default()
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub fn get(&self, index: u32) -> Option<Cell> {
        self.cells.get(index as usize).copied()
    }

    pub fn counts(&self) -> CellCounts {
        self.counts
    }

    /// Bumped whenever cells change; lets views skip work when nothing moved.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True while a completion pulse is decaying (the render loop must keep running).
    pub fn is_pulsing(&self) -> bool {
        !self.pulsing.is_empty()
    }

    /// Grows (new files discovered) or shrinks (session cleared) the array. New cells are Queued
    /// in `group`'s band until the backend reports otherwise.
    pub fn resize(&mut self, len: usize) {
        let old = self.cells.len();
        if len == old {
            return;
        }
        if len < old {
            for &c in &self.cells[len..] {
                self.counts.add(c, -1);
            }
            self.cells.truncate(len);
            self.pulsing.retain(|&i| (i as usize) < len);
        } else {
            self.cells.resize(len, Cell::default());
            self.counts.queued += (len - old) as u64;
        }
        self.dirty.resize(len.div_ceil(PAGE_CELLS).div_ceil(64), 0);
        self.mark_range(old.min(len), len.max(old).min(len));
        self.generation += 1;
    }

    /// Applies one update. Out-of-range indices grow the array (the backend may report a cell
    /// before the matching FilesAdded event when discovery and processing overlap).
    pub fn apply(&mut self, update: CellUpdate) {
        let i = update.index as usize;
        if i >= self.cells.len() {
            self.resize(i + 1);
        }
        let mut new = Cell(update.packed);
        let old = self.cells[i];
        // A progress report can follow the state change in the same frame. It must
        // neither cut the entrance short nor restart it on every percentage change.
        if new.state() == old.state() && new.decay() == 0 {
            new = new.with_decay(old.decay());
        }
        if old == new {
            return;
        }
        self.counts.add(old, -1);
        self.counts.add(new, 1);
        if new.decay() > 0 && old.decay() == 0 {
            self.pulsing.push(update.index);
        }
        self.cells[i] = new;
        self.mark(i);
        self.generation += 1;
    }

    pub fn apply_all(&mut self, updates: &[CellUpdate]) {
        for &u in updates {
            self.apply(u);
        }
    }

    /// Restores all cells after the update ring overflows.
    pub fn replace(&mut self, cells: &[u32]) {
        self.cells.clear();
        self.cells.extend(cells.iter().map(|&c| Cell(c)));
        self.counts = CellCounts::default();
        for &c in &self.cells {
            self.counts.add(c, 1);
        }
        self.pulsing = (0..self.cells.len() as u32).filter(|&i| self.cells[i as usize].decay() > 0).collect();
        self.dirty = vec![0; self.cells.len().div_ceil(PAGE_CELLS).div_ceil(64)];
        self.mark_range(0, self.cells.len());
        self.generation += 1;
    }

    /// Decrements every pulsing cell's `decay_frames` by one. Call once per rendered frame.
    pub fn tick_decay(&mut self) {
        if self.pulsing.is_empty() {
            return;
        }
        let mut pulsing = std::mem::take(&mut self.pulsing);
        pulsing.retain(|&i| {
            let idx = i as usize;
            let Some(&c) = self.cells.get(idx) else { return false };
            let d = c.decay();
            if d == 0 {
                return false;
            }
            self.cells[idx] = c.with_decay(d - 1);
            self.mark(idx);
            d > 1
        });
        self.pulsing = pulsing;
        self.generation += 1;
    }

    fn mark(&mut self, index: usize) {
        let page = index / PAGE_CELLS;
        self.dirty[page / 64] |= 1 << (page % 64);
        self.any_dirty = true;
    }

    fn mark_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        for page in start / PAGE_CELLS..=(end - 1) / PAGE_CELLS {
            self.dirty[page / 64] |= 1 << (page % 64);
        }
        self.any_dirty = true;
    }

    pub fn has_dirty(&self) -> bool {
        self.any_dirty
    }

    /// Marks every cell for upload (the GPU copy was dropped or never made).
    pub fn mark_all_dirty(&mut self) {
        let len = self.cells.len();
        self.mark_range(0, len);
    }

    /// Takes the dirty cell ranges, coalescing adjacent pages, and clears the dirty set.
    pub fn take_dirty_ranges(&mut self) -> Vec<std::ops::Range<usize>> {
        let mut out: Vec<std::ops::Range<usize>> = Vec::new();
        if !self.any_dirty {
            return out;
        }
        for (w, word) in self.dirty.iter_mut().enumerate() {
            let mut bits = std::mem::take(word);
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let page = w * 64 + b;
                let start = page * PAGE_CELLS;
                let end = ((page + 1) * PAGE_CELLS).min(self.cells.len());
                if start >= end {
                    continue;
                }
                match out.last_mut() {
                    Some(last) if last.end == start => last.end = end,
                    _ => out.push(start..end),
                }
            }
        }
        self.any_dirty = false;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_architecture_section_5() {
        // group 7, Done, pip, 88 %, hash 0xA5, decay 31
        let c = Cell::pack(7, CellState::Done, true, 88, 0xA5, 31);
        assert_eq!(c.0 & 0xFF, 7);
        assert_eq!((c.0 >> 8) & 0b11, 2);
        assert_eq!((c.0 >> 10) & 1, 1);
        assert_eq!((c.0 >> 11) & 0xFF, 88);
        assert_eq!((c.0 >> 19) & 0xFF, 0xA5);
        assert_eq!(c.0 >> 27, 31);
        assert_eq!(c.0, 7 | (2 << 8) | (1 << 10) | (88 << 11) | (0xA5 << 19) | (31 << 27));
    }

    #[test]
    fn decode_round_trips_every_field() {
        for state in [CellState::Queued, CellState::Active, CellState::Done, CellState::Settled] {
            for &(group, value, hash, decay, pip) in
                &[(0u8, 0u8, 0u8, 0u8, false), (255, 255, 255, 31, true), (4, 64, 19, 3, true)]
            {
                let c = Cell::pack(group, state, pip, value, hash, decay);
                assert_eq!(c.group(), group);
                assert_eq!(c.state(), state);
                assert_eq!(c.has_pip(), pip);
                assert_eq!(c.value(), value);
                assert_eq!(c.luma_hash(), hash);
                assert_eq!(c.decay(), decay);
            }
        }
    }

    #[test]
    fn outcomes() {
        assert_eq!(Cell::pack(0, CellState::Queued, false, 0, 0, 0).outcome(), Outcome::Pending);
        assert_eq!(Cell::pack(0, CellState::Active, false, 64, 0, 0).outcome(), Outcome::Running { progress: 64 });
        assert_eq!(Cell::pack(0, CellState::Done, false, 88, 0, 0).outcome(), Outcome::Saved { percent: 88 });
        assert_eq!(Cell::pack(0, CellState::Settled, false, 0, 0, 0).outcome(), Outcome::Optimal);
        assert_eq!(Cell::pack(0, CellState::Settled, false, 255, 0, 0).outcome(), Outcome::Error);
    }

    #[test]
    fn wire_format_is_little_endian() {
        let u = CellUpdate { index: 0x0102_0304, packed: 0xA0B0_C0D0 };
        assert_eq!(u.to_le_bytes(), [4, 3, 2, 1, 0xD0, 0xC0, 0xB0, 0xA0]);
        assert_eq!(CellUpdate::from_le_bytes(u.to_le_bytes()), u);
        assert_eq!(bytemuck::bytes_of(&u), &u.to_le_bytes()[..]);
    }

    #[test]
    fn mirror_tracks_counts_dirty_pages_and_decay() {
        let mut m = CellMirror::new();
        m.resize(5000);
        assert_eq!(m.counts().queued, 5000);
        assert_eq!(m.take_dirty_ranges(), vec![0..5000]);
        assert!(m.take_dirty_ranges().is_empty());

        m.apply(CellUpdate { index: 10, packed: Cell::pack(0, CellState::Active, false, 5, 1, 31).0 });
        m.apply(CellUpdate { index: 4096, packed: Cell::pack(0, CellState::Done, false, 80, 1, 31).0 });
        assert_eq!(m.counts(), CellCounts { queued: 4998, active: 1, done: 1, settled: 0 });
        assert_eq!(m.take_dirty_ranges(), vec![0..1024, 4096..5000]);
        assert!(m.is_pulsing());
        for _ in 0..31 {
            m.tick_decay();
        }
        assert!(!m.is_pulsing());
        assert_eq!(m.get(10).unwrap().decay(), 0);
        assert_eq!(m.get(10).unwrap().state(), CellState::Active);
    }

    #[test]
    fn mirror_grows_on_out_of_range_update_and_resyncs() {
        let mut m = CellMirror::new();
        m.apply(CellUpdate { index: 9, packed: Cell::pack(1, CellState::Done, false, 50, 0, 0).0 });
        assert_eq!(m.len(), 10);
        assert_eq!(m.counts().done, 1);
        assert_eq!(m.counts().queued, 9);
        let all = vec![Cell::pack(2, CellState::Active, false, 1, 0, 2).0; 3];
        m.replace(&all);
        assert_eq!(m.len(), 3);
        assert_eq!(m.counts().active, 3);
        assert!(m.is_pulsing());
    }
}
