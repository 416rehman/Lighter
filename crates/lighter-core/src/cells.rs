//! Packed per-file cells and the lock-free update stream the UI
//! and the web mirror drain once per frame.
//!
//! ```text
//! bits 0..7   group_id
//! bits 8..9   state: 0 Queued, 1 Active, 2 Done, 3 Error/Optimal
//! bit  10     has_override_pip
//! bits 11..18 progress (Active) or savings % (Done), 0..=100; in state 3: 0 Optimal, 255 Error,
//!             254 Hidden (unsupported or removed: not drawn on the canvas)
//!             in state 0: 0 Queued, 254 Paused, 255 Stopped
//! bits 19..26 visual_luma_hash (path hash; refined with the preview's mean luma)
//! bits 27..31 decay_frames
//! ```
//!
//! Decay contract: the authoritative array always stores `decay_frames = 0`. An update that
//! changes a cell's state carries `decay_frames = 31`; the renderer copies it into its mirror and
//! decrements it once per frame. A resync from [`CellBoard::snapshot_into`] therefore never
//! replays old pulses.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crossbeam_queue::ArrayQueue;

/// Base value for queued cells paused while active: `129..=227` stores `1..=99%` progress.
pub const QUEUED_PAUSED_BASE: u8 = 128;
/// Saved result opened for further editing, waiting for an explicit first run.
pub const QUEUED_READY: u8 = 253;
/// Queued cell held by the user before progress starts (or at 0%).
pub const QUEUED_PAUSED: u8 = 254;
/// Queued cell that the user stopped and left on the canvas.
pub const QUEUED_STOPPED: u8 = 255;

/// True when a queued cell value represents any paused state (0% or in-progress).
pub const fn is_queued_paused(value: u8) -> bool {
    value == QUEUED_PAUSED || (value > QUEUED_PAUSED_BASE && value <= QUEUED_PAUSED_BASE + 99)
}

/// Progress percent (1-99) encoded in an in-progress paused queued cell.
pub const fn paused_progress(value: u8) -> Option<u8> {
    if value > QUEUED_PAUSED_BASE && value <= QUEUED_PAUSED_BASE + 99 { Some(value - QUEUED_PAUSED_BASE) } else { None }
}

/// Encodes a paused cell's `value` field, keeping 0% compatible with [`QUEUED_PAUSED`].
pub const fn paused_cell_value(progress: u8) -> u8 {
    if progress == 0 {
        QUEUED_PAUSED
    } else if progress > 99 {
        QUEUED_PAUSED_BASE + 99
    } else {
        QUEUED_PAUSED_BASE + progress
    }
}

/// Cell value in state 3 meaning "already optimal" (zero-regression discard).
pub const FINAL_OPTIMAL: u8 = 0;
/// Cell value in state 3 meaning "failed".
pub const FINAL_ERROR: u8 = 255;
/// Cell value in state 3 for files that are not drawn (no codec, or removed from the session).
pub const FINAL_HIDDEN: u8 = 254;
/// Decay frames set on a state change.
pub const DECAY_PULSE: u8 = 31;
/// Capacity of each subscriber's update queue.
pub const QUEUE_CAPACITY: usize = 65_536;

const CHUNK_BITS: u32 = 16;
const CHUNK_LEN: usize = 1 << CHUNK_BITS;
const MAX_CHUNKS: usize = 4096;
/// Most cells one board holds (268,435,456).
pub const MAX_CELLS: u64 = (CHUNK_LEN * MAX_CHUNKS) as u64;

/// Visual state in bits 8..9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CellState {
    Queued = 0,
    Active = 1,
    Done = 2,
    /// Error, Optimal or Hidden, told apart by the value bits.
    Final = 3,
}

impl CellState {
    pub const fn from_bits(bits: u32) -> CellState {
        match bits & 3 {
            0 => CellState::Queued,
            1 => CellState::Active,
            2 => CellState::Done,
            _ => CellState::Final,
        }
    }
}

/// One packed cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct Cell(pub u32);

impl Cell {
    /// Packs the fields. `value` and `luma` are stored as given; `decay` is truncated to 5 bits.
    pub const fn pack(group: u8, state: CellState, pip: bool, value: u8, luma: u8, decay: u8) -> Cell {
        Cell(
            group as u32
                | (state as u32) << 8
                | (pip as u32) << 10
                | (value as u32) << 11
                | (luma as u32) << 19
                | ((decay & 31) as u32) << 27,
        )
    }

    pub const fn group(self) -> u8 {
        (self.0 & 0xFF) as u8
    }
    pub const fn state(self) -> CellState {
        CellState::from_bits(self.0 >> 8)
    }
    pub const fn pip(self) -> bool {
        self.0 >> 10 & 1 == 1
    }
    /// Progress (Active), savings % (Done), or the state-3 code.
    pub const fn value(self) -> u8 {
        (self.0 >> 11 & 0xFF) as u8
    }
    pub const fn luma(self) -> u8 {
        (self.0 >> 19 & 0xFF) as u8
    }
    pub const fn decay(self) -> u8 {
        (self.0 >> 27 & 31) as u8
    }

    pub const fn is_error(self) -> bool {
        matches!(self.state(), CellState::Final) && self.value() == FINAL_ERROR
    }
    pub const fn is_optimal(self) -> bool {
        matches!(self.state(), CellState::Final) && self.value() == FINAL_OPTIMAL
    }
    pub const fn is_hidden(self) -> bool {
        matches!(self.state(), CellState::Final) && self.value() == FINAL_HIDDEN
    }

    pub const fn with_group(self, group: u8) -> Cell {
        Cell(self.0 & !0xFF | group as u32)
    }
    pub const fn with_state(self, state: CellState, value: u8) -> Cell {
        Cell(self.0 & !(0x3 << 8 | 0xFF << 11) | (state as u32) << 8 | (value as u32) << 11)
    }
    pub const fn with_value(self, value: u8) -> Cell {
        Cell(self.0 & !(0xFF << 11) | (value as u32) << 11)
    }
    pub const fn with_pip(self, pip: bool) -> Cell {
        Cell(self.0 & !(1 << 10) | (pip as u32) << 10)
    }
    pub const fn with_luma(self, luma: u8) -> Cell {
        Cell(self.0 & !(0xFF << 19) | (luma as u32) << 19)
    }
    pub const fn with_decay(self, decay: u8) -> Cell {
        Cell(self.0 & !(31 << 27) | ((decay & 31) as u32) << 27)
    }
}

/// `CellUpdate(u32_index, packed_u32)`, 8 bytes little-endian on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct CellUpdate {
    pub index: u32,
    pub packed: u32,
}

impl CellUpdate {
    pub const WIRE_LEN: usize = 8;

    pub fn to_le_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&self.index.to_le_bytes());
        out[4..].copy_from_slice(&self.packed.to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: [u8; 8]) -> CellUpdate {
        CellUpdate {
            index: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            packed: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }

    pub fn cell(self) -> Cell {
        Cell(self.packed)
    }
}

/// Appends the wire form of `updates` (a binary WebSocket frame is a multiple of 8 bytes).
pub fn encode_updates(updates: &[CellUpdate], out: &mut Vec<u8>) {
    out.reserve(updates.len() * CellUpdate::WIRE_LEN);
    for u in updates {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

/// A frame whose length is not a multiple of 8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("cell update frame of {0} bytes is not a multiple of 8")]
pub struct FrameLengthError(pub usize);

/// Parses a frame produced by [`encode_updates`].
pub fn decode_updates(frame: &[u8]) -> Result<Vec<CellUpdate>, FrameLengthError> {
    if !frame.len().is_multiple_of(CellUpdate::WIRE_LEN) {
        return Err(FrameLengthError(frame.len()));
    }
    Ok(frame.as_chunks::<{ CellUpdate::WIRE_LEN }>().0.iter().map(|c| CellUpdate::from_le_bytes(*c)).collect())
}

/// Deterministic tile variation from a path or name (FNV-1a folded to 8 bits).
pub fn luma_hash(bytes: &[u8]) -> u8 {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
    let h = h ^ (h >> 32);
    let h = h ^ (h >> 16);
    (h ^ (h >> 8)) as u8
}

/// Mean Rec. 709 luma of an RGBA8 preview, 0-255.
pub fn mean_luma(rgba: &[u8]) -> Option<u8> {
    let px = rgba.len() / 4;
    if px == 0 {
        return None;
    }
    // Sampling keeps this O(1)-ish for any preview size; 4096 samples are plenty for a mean.
    let step = (px / 4096).max(1);
    let (mut sum, mut n) = (0u64, 0u64);
    for p in rgba.as_chunks::<4>().0.iter().step_by(step) {
        sum += 2126 * p[0] as u64 + 7152 * p[1] as u64 + 722 * p[2] as u64;
        n += 1;
    }
    Some((sum / (n * 10_000)) as u8)
}

/// Too many cells for one board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a session holds at most {MAX_CELLS} files")]
pub struct CellCapacityError;

struct TapShared {
    queue: ArrayQueue<CellUpdate>,
    resync: AtomicBool,
    closed: AtomicBool,
    overflows: AtomicU64,
}

/// One subscriber's update stream. Drain it once per frame; when [`CellTap::take_resync`]
/// returns true, updates were dropped and the subscriber re-reads the whole board.
pub struct CellTap {
    shared: Arc<TapShared>,
}

impl CellTap {
    /// Pops up to `max` updates into `f`; returns how many were delivered.
    pub fn drain(&self, max: usize, mut f: impl FnMut(CellUpdate)) -> usize {
        let mut n = 0;
        while n < max {
            match self.shared.queue.pop() {
                Some(u) => {
                    f(u);
                    n += 1;
                }
                None => break,
            }
        }
        n
    }

    /// Pops everything currently queued into `out`.
    pub fn drain_into(&self, out: &mut Vec<CellUpdate>) -> usize {
        self.drain(usize::MAX, |u| out.push(u))
    }

    pub fn pop(&self) -> Option<CellUpdate> {
        self.shared.queue.pop()
    }

    /// True once after updates were dropped because this tap's queue was full.
    pub fn take_resync(&self) -> bool {
        self.shared.resync.swap(false, Ordering::AcqRel)
    }

    /// Total updates dropped since the tap was created (diagnostics).
    pub fn overflow_count(&self) -> u64 {
        self.shared.overflows.load(Ordering::Relaxed)
    }
}

impl Drop for CellTap {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
    }
}

impl std::fmt::Debug for CellTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellTap").field("queued", &self.shared.queue.len()).finish()
    }
}

/// The authoritative cell array of one session plus its subscribers. Reads and writes are
/// lock-free; growth only appends whole chunks.
pub struct CellBoard {
    chunks: Box<[OnceLock<Box<[AtomicU32]>>]>,
    len: AtomicU32,
    taps: RwLock<Vec<Arc<TapShared>>>,
    has_taps: AtomicBool,
}

impl Default for CellBoard {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CellBoard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellBoard").field("len", &self.len()).finish()
    }
}

impl CellBoard {
    pub fn new() -> Self {
        let chunks = (0..MAX_CHUNKS).map(|_| OnceLock::new()).collect::<Vec<_>>().into_boxed_slice();
        CellBoard { chunks, len: AtomicU32::new(0), taps: RwLock::new(Vec::new()), has_taps: AtomicBool::new(false) }
    }

    pub fn len(&self) -> u32 {
        self.len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn slot(&self, index: u32) -> Option<&AtomicU32> {
        if index >= self.len() {
            return None;
        }
        let chunk = self.chunks[(index >> CHUNK_BITS) as usize].get()?;
        chunk.get(index as usize & (CHUNK_LEN - 1))
    }

    /// Appends cells. Callers serialize appends (the session holds its table lock).
    pub(crate) fn extend(&self, cells: impl IntoIterator<Item = Cell>) -> Result<(), CellCapacityError> {
        let mut len = self.len();
        for cell in cells {
            if len as u64 >= MAX_CELLS - 1 {
                self.len.store(len, Ordering::Release);
                return Err(CellCapacityError);
            }
            let chunk = self.chunks[(len >> CHUNK_BITS) as usize]
                .get_or_init(|| (0..CHUNK_LEN).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().into_boxed_slice());
            chunk[len as usize & (CHUNK_LEN - 1)].store(cell.0, Ordering::Relaxed);
            len += 1;
        }
        self.len.store(len, Ordering::Release);
        Ok(())
    }

    pub fn get(&self, index: u32) -> Option<Cell> {
        self.slot(index).map(|s| Cell(s.load(Ordering::Acquire)))
    }

    /// Applies `f` atomically and publishes the result. Returns the new cell.
    pub(crate) fn update(&self, index: u32, f: impl Fn(Cell) -> Cell) -> Option<Cell> {
        let slot = self.slot(index)?;
        let mut current = slot.load(Ordering::Acquire);
        loop {
            let next = f(Cell(current)).with_decay(0);
            if next.0 == current {
                return Some(next);
            }
            match slot.compare_exchange_weak(current, next.0, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    let pulse = Cell(current).state() != next.state();
                    self.publish(index, if pulse { next.with_decay(DECAY_PULSE) } else { next });
                    return Some(next);
                }
                Err(actual) => current = actual,
            }
        }
    }

    fn publish(&self, index: u32, cell: Cell) {
        if !self.has_taps.load(Ordering::Acquire) {
            return;
        }
        let taps = self.taps.read().unwrap_or_else(|e| e.into_inner());
        let mut saw_closed = false;
        for tap in taps.iter() {
            if tap.closed.load(Ordering::Acquire) {
                saw_closed = true;
                continue;
            }
            if tap.queue.push(CellUpdate { index, packed: cell.0 }).is_err() {
                tap.resync.store(true, Ordering::Release);
                tap.overflows.fetch_add(1, Ordering::Relaxed);
            }
        }
        drop(taps);
        if saw_closed {
            self.prune();
        }
    }

    fn prune(&self) {
        let mut taps = self.taps.write().unwrap_or_else(|e| e.into_inner());
        taps.retain(|t| !t.closed.load(Ordering::Acquire));
        self.has_taps.store(!taps.is_empty(), Ordering::Release);
    }

    /// A new update stream. Starts empty; read [`CellBoard::snapshot_into`] first.
    pub fn subscribe(&self) -> CellTap {
        let shared = Arc::new(TapShared {
            queue: ArrayQueue::new(QUEUE_CAPACITY),
            resync: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            overflows: AtomicU64::new(0),
        });
        let mut taps = self.taps.write().unwrap_or_else(|e| e.into_inner());
        taps.retain(|t| !t.closed.load(Ordering::Acquire));
        taps.push(Arc::clone(&shared));
        self.has_taps.store(true, Ordering::Release);
        CellTap { shared }
    }

    /// Copies the whole authoritative array (decay is always 0 there).
    pub fn snapshot_into(&self, out: &mut Vec<u32>) {
        let len = self.len() as usize;
        out.clear();
        out.reserve(len);
        let mut remaining = len;
        for chunk in self.chunks.iter() {
            if remaining == 0 {
                break;
            }
            let Some(chunk) = chunk.get() else { break };
            let take = remaining.min(CHUNK_LEN);
            out.extend(chunk[..take].iter().map(|c| c.load(Ordering::Acquire)));
            remaining -= take;
        }
    }

    pub fn snapshot(&self) -> Vec<u32> {
        let mut out = Vec::new();
        self.snapshot_into(&mut out);
        out
    }

    /// Bytes held by the array (4 per allocated cell slot, whole chunks).
    pub fn memory_bytes(&self) -> usize {
        self.chunks.iter().filter(|c| c.get().is_some()).count() * CHUNK_LEN * 4
            + self.chunks.len() * std::mem::size_of::<OnceLock<Box<[AtomicU32]>>>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_spec_bit_positions() {
        assert_eq!(Cell::pack(0xAB, CellState::Queued, false, 0, 0, 0).0, 0xAB);
        assert_eq!(Cell::pack(0, CellState::Final, false, 0, 0, 0).0, 3 << 8);
        assert_eq!(Cell::pack(0, CellState::Queued, true, 0, 0, 0).0, 1 << 10);
        assert_eq!(Cell::pack(0, CellState::Queued, false, 0xFF, 0, 0).0, 0xFF << 11);
        assert_eq!(Cell::pack(0, CellState::Queued, false, 0, 0xFF, 0).0, 0xFF << 19);
        assert_eq!(Cell::pack(0, CellState::Queued, false, 0, 0, 31).0, 31 << 27);
        assert_eq!(Cell::pack(255, CellState::Final, true, 255, 255, 31).0, u32::MAX);
    }

    #[test]
    fn exhaustive_round_trip_of_every_field() {
        let states = [CellState::Queued, CellState::Active, CellState::Done, CellState::Final];
        for group in 0..=255u8 {
            for &state in &states {
                for pip in [false, true] {
                    for decay in 0..=31u8 {
                        // value and luma swept with distinct patterns so a field mix-up shows.
                        let value = group.wrapping_mul(7).wrapping_add(decay);
                        let luma = group.rotate_left(3) ^ decay;
                        let c = Cell::pack(group, state, pip, value, luma, decay);
                        assert_eq!(
                            (c.group(), c.state(), c.pip(), c.value(), c.luma(), c.decay()),
                            (group, state, pip, value, luma, decay)
                        );
                    }
                }
            }
        }
        for v in 0..=255u8 {
            let c = Cell::pack(9, CellState::Active, true, v, 255 - v, 5);
            assert_eq!((c.value(), c.luma()), (v, 255 - v));
            let c2 = c.with_value(v / 2).with_luma(v).with_group(200).with_pip(false).with_decay(31);
            assert_eq!(
                (c2.group(), c2.state(), c2.pip(), c2.value(), c2.luma(), c2.decay()),
                (200, CellState::Active, false, v / 2, v, 31)
            );
        }
    }

    #[test]
    fn decay_is_truncated_not_spilled() {
        let c = Cell::pack(1, CellState::Done, false, 50, 10, 0xFF);
        assert_eq!(c.decay(), 31);
        assert_eq!(c.group(), 1);
        assert_eq!(c.with_decay(32).decay(), 0);
    }

    #[test]
    fn state_codes() {
        let c = Cell::pack(2, CellState::Queued, false, 0, 0, 0);
        assert!(c.with_state(CellState::Final, FINAL_ERROR).is_error());
        assert!(c.with_state(CellState::Final, FINAL_OPTIMAL).is_optimal());
        assert!(c.with_state(CellState::Final, FINAL_HIDDEN).is_hidden());
        assert!(!c.with_state(CellState::Done, 0).is_optimal());
    }

    #[test]
    fn wire_encoding() {
        let u = CellUpdate { index: 0x0102_0304, packed: 0xA0B0_C0D0 };
        assert_eq!(u.to_le_bytes(), [4, 3, 2, 1, 0xD0, 0xC0, 0xB0, 0xA0]);
        let mut frame = Vec::new();
        encode_updates(&[u, CellUpdate { index: 7, packed: 9 }], &mut frame);
        assert_eq!(frame.len(), 16);
        assert_eq!(decode_updates(&frame).unwrap(), vec![u, CellUpdate { index: 7, packed: 9 }]);
        assert_eq!(decode_updates(&frame[..15]), Err(FrameLengthError(15)));
        assert!(decode_updates(&[]).unwrap().is_empty());
    }

    #[test]
    fn board_publishes_pulses_only_on_state_change() {
        let board = CellBoard::new();
        board.extend([Cell::pack(1, CellState::Queued, false, 0, 7, 0)]).unwrap();
        let tap = board.subscribe();
        board.update(0, |c| c.with_state(CellState::Active, 0));
        board.update(0, |c| c.with_value(40));
        board.update(0, |c| c.with_value(40));
        board.update(0, |c| c.with_state(CellState::Done, 88));
        let mut got = Vec::new();
        tap.drain_into(&mut got);
        assert_eq!(got.len(), 3, "unchanged values are not republished");
        assert_eq!(got[0].cell().decay(), DECAY_PULSE);
        assert_eq!(got[1].cell().decay(), 0);
        assert_eq!(got[2].cell().state(), CellState::Done);
        assert_eq!(got[2].cell().decay(), DECAY_PULSE);
        assert_eq!(board.get(0).unwrap().decay(), 0, "authoritative array never stores decay");
        assert_eq!(board.get(0).unwrap().value(), 88);
        assert!(board.get(1).is_none());
    }

    #[test]
    fn overflow_sets_resync() {
        let board = CellBoard::new();
        board.extend((0..10).map(|_| Cell::default())).unwrap();
        let tap = board.subscribe();
        for i in 0..(QUEUE_CAPACITY + 10) {
            board.update((i % 10) as u32, |c| c.with_value((i % 100) as u8 + 1).with_state(CellState::Active, 0));
            board.update((i % 10) as u32, |c| c.with_value((i % 100) as u8 + 1));
        }
        assert!(tap.take_resync());
        assert!(!tap.take_resync());
        assert!(tap.overflow_count() > 0);
        let mut n = 0;
        tap.drain(usize::MAX, |_| n += 1);
        assert_eq!(n, QUEUE_CAPACITY);
    }

    #[test]
    fn dropped_taps_are_pruned_and_independent() {
        let board = CellBoard::new();
        board.extend([Cell::default(); 3]).unwrap();
        let a = board.subscribe();
        let b = board.subscribe();
        board.update(1, |c| c.with_state(CellState::Active, 5));
        assert_eq!(a.pop().unwrap().index, 1);
        drop(a);
        board.update(2, |c| c.with_state(CellState::Active, 5));
        assert_eq!(b.drain(10, |_| {}), 2);
        assert_eq!(board.taps.read().unwrap().len(), 1);
    }

    #[test]
    fn snapshot_crosses_chunks() {
        let board = CellBoard::new();
        let n = CHUNK_LEN + 17;
        board
            .extend((0..n).map(|i| Cell::pack((i % 5) as u8, CellState::Queued, false, 0, (i % 251) as u8, 0)))
            .unwrap();
        let snap = board.snapshot();
        assert_eq!(snap.len(), n);
        assert_eq!(Cell(snap[CHUNK_LEN + 3]).luma(), ((CHUNK_LEN + 3) % 251) as u8);
    }

    #[test]
    fn luma_helpers() {
        assert_eq!(luma_hash(b"a/b.png"), luma_hash(b"a/b.png"));
        assert_ne!(luma_hash(b"a/b.png"), luma_hash(b"a/c.png"));
        assert_eq!(mean_luma(&[255, 255, 255, 255]), Some(255));
        assert_eq!(mean_luma(&[0, 0, 0, 255, 0, 0, 0, 255]), Some(0));
        assert_eq!(mean_luma(&[]), None);
    }
}
