//! `WS /api/v1/sessions/{id}`: a header, one binary snapshot of every cell, then deltas, plus
//! `totals` (over 100 files, at most 4 Hz), `results` (up to 100 files) and `end` (`web/README.md`).
//!
//! Backpressure: cells are drained from the core's per-subscriber ring only as fast as the socket
//! accepts frames. A client too slow for the ring gets one restating frame instead of the backlog.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket};
use futures_util::StreamExt;
use lighter_core::cells::{Cell, CellState, CellUpdate};
use serde_json::{Value, json};

use crate::sessions::{AppState, SMALL_SESSION, Tally, WebSession};

/// Cell frames are sent at most this often (the desktop's 30 Hz drain).
const TICK: Duration = Duration::from_millis(33);
/// `totals` at most 4 Hz.
const TOTALS_EVERY: Duration = Duration::from_millis(250);
/// Files still being identified are re-read at least this often even when nothing else moved.
const IDENTIFY_POLL: Duration = Duration::from_secs(1);
/// A client that accepts nothing for this long is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// Updates per binary delta frame (512 KiB). The snapshot is always one frame.
const MAX_FRAME_UPDATES: usize = 65_536;
/// Most updates drained per tick; the rest wait for the next one (the ring keeps them).
const MAX_DRAIN: usize = 262_144;
/// `end` waits for this many quiet ticks after the session settles, so a file whose result was
/// recorded a moment before its cell was published still reaches the client before `end`.
const QUIET_TICKS_BEFORE_END: u8 = 2;
/// Decay bits (27-31): a pulse countdown for the renderer, not part of a cell's state.
const DECAY_BITS: u32 = 0x1F << 27;

pub(crate) const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_GOING_AWAY: u16 = 1001;

/// Closes a socket whose token was missing or wrong.
pub(crate) async fn reject(mut socket: WebSocket, reason: &'static str) {
    let frame = CloseFrame { code: CLOSE_UNAUTHORIZED, reason: Utf8Bytes::from_static(reason) };
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Close(Some(frame)))).await;
}

/// Packs `(index, cell)` pairs as `CellUpdate`s, at most `max_updates` per frame.
fn frames(updates: &[(u32, u32)], max_updates: usize) -> Vec<Vec<u8>> {
    updates
        .chunks(max_updates.max(1))
        .map(|chunk| {
            let mut buf = Vec::with_capacity(chunk.len() * CellUpdate::WIRE_LEN);
            for &(index, packed) in chunk {
                buf.extend_from_slice(&CellUpdate { index, packed }.to_le_bytes());
            }
            buf
        })
        .collect()
}

struct Stream {
    socket: WebSocket,
}

impl Stream {
    async fn send(&mut self, msg: Message) -> bool {
        matches!(tokio::time::timeout(SEND_TIMEOUT, self.socket.send(msg)).await, Ok(Ok(())))
    }

    async fn text(&mut self, v: &Value) -> bool {
        self.send(Message::Text(Utf8Bytes::from(v.to_string()))).await
    }

    /// The first binary message: every cell in one frame, as the page reads it.
    async fn snapshot(&mut self, cells: &[u32]) -> bool {
        let all: Vec<(u32, u32)> = cells.iter().enumerate().map(|(i, &c)| (i as u32, c)).collect();
        for frame in frames(&all, usize::MAX) {
            if !self.send(Message::Binary(frame.into())).await {
                return false;
            }
        }
        true
    }

    async fn deltas(&mut self, updates: &[(u32, u32)]) -> bool {
        for frame in frames(updates, MAX_FRAME_UPDATES) {
            if !self.send(Message::Binary(frame.into())).await {
                return false;
            }
        }
        true
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        let frame = CloseFrame { code, reason: Utf8Bytes::from_static(reason) };
        let _ = self.send(Message::Close(Some(frame))).await;
    }
}

/// What this socket has told its client.
struct Mirror {
    cells: Vec<u32>,
    /// Indices whose current result (size, name) the client has (sessions of up to 100 files).
    reported: Vec<bool>,
    last_totals: Option<Tally>,
    totals_at: Instant,
    /// Cells changed since `totals` were last computed.
    totals_dirty: bool,
    end_sent: bool,
}

impl Mirror {
    fn new(cells: Vec<u32>, small: bool) -> Mirror {
        Mirror {
            reported: vec![false; if small { cells.len() } else { 0 }],
            cells,
            last_totals: None,
            totals_at: Instant::now() - TOTALS_EVERY,
            totals_dirty: true,
            end_sent: false,
        }
    }

    /// Records a cell sent to the client; returns whether it changed. A changed file's result is
    /// told again once it is finished, and the session ends again once it settles: a re-run can
    /// go from Done back to Done within one tick.
    fn set(&mut self, index: u32, cell: u32) -> bool {
        let slot = &mut self.cells[index as usize];
        let changed = (*slot ^ cell) & !DECAY_BITS != 0;
        *slot = cell;
        if changed {
            if let Some(r) = self.reported.get_mut(index as usize) {
                *r = false;
            }
            self.totals_dirty = true;
            self.end_sent = false;
        }
        changed
    }

    /// After a restating frame: intermediate states were lost, so every result is told again.
    fn restated(&mut self) {
        self.reported.iter_mut().for_each(|r| *r = false);
        self.totals_dirty = true;
        self.end_sent = false;
    }
}

pub(crate) async fn run(state: Arc<AppState>, session: Arc<WebSession>, socket: WebSocket) {
    let _watching = session.attach();
    let mut out = Stream { socket };
    let tap = session.core.cells().subscribe();
    // Read before the cells: once idle, every cell change of the run is already published.
    let settled = session.is_settled();
    let mut scratch = Vec::new();
    let cells = session.wire_snapshot(&mut scratch);
    let mut unidentified = session.unidentified(&scratch);
    let mut discovered = session.discovered();
    let mut identify_polled = Instant::now();
    let tally = session.tally(&cells);
    let small = session.count() <= SMALL_SESSION;

    if !out.text(&session.header_json(&state.engine, &tally)).await {
        return;
    }
    if !out.snapshot(&cells).await {
        return;
    }
    let mut mirror = Mirror::new(cells, small);
    if !report(&mut out, &session, &mut mirror, small, settled, settled, true).await {
        return;
    }

    let mut closed = session.closed.subscribe();
    let mut stopping = state.stopping.subscribe();
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut updates: Vec<CellUpdate> = Vec::new();
    let mut quiet_settled: u8 = 0;
    loop {
        tokio::select! {
            msg = out.socket.next() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                // Pings are answered by the protocol layer; the client sends nothing else.
                Some(Ok(_)) => continue,
            },
            () = raised(&mut closed) => {
                out.close(CLOSE_GOING_AWAY, "Session ended").await;
                return;
            }
            () = raised(&mut stopping) => {
                out.close(CLOSE_GOING_AWAY, "Server shutting down").await;
                return;
            }
            _ = ticker.tick() => {}
        }

        // Read before draining: a session that was idle then has published every cell change.
        let settled = session.is_settled();
        let mut changed = false;

        if tap.take_resync() {
            // Fell behind the core's ring: restate every cell that differs. Unchanged cells keep
            // decay 0, so only real changes pulse on the client.
            tap.drain(usize::MAX, |_| {});
            let fresh = session.wire_snapshot(&mut scratch);
            unidentified = session.unidentified(&scratch);
            let differ: Vec<(u32, u32)> = fresh
                .iter()
                .enumerate()
                .filter(|&(i, &c)| (mirror.cells[i] ^ c) & !DECAY_BITS != 0)
                .map(|(i, &c)| (i as u32, c))
                .collect();
            mirror.cells = fresh;
            mirror.restated();
            changed = true;
            if !out.deltas(&differ).await {
                return;
            }
        } else {
            updates.clear();
            tap.drain(MAX_DRAIN, |u| updates.push(u));
            if !updates.is_empty() {
                let wire: Vec<(u32, u32)> = updates.iter().filter_map(|&u| session.wire_update(u)).collect();
                for &(i, c) in &wire {
                    changed |= mirror.set(i, c);
                }
                if !out.deltas(&wire).await {
                    return;
                }
            }
        }

        // Files of unknown type turning out unsupported publish no cell change of their own;
        // look at them when identification moved on (and once a second as a fallback).
        if !unidentified.is_empty() {
            let now_discovered = session.discovered();
            if now_discovered != discovered || identify_polled.elapsed() >= IDENTIFY_POLL {
                discovered = now_discovered;
                identify_polled = Instant::now();
                let mut polled = Vec::new();
                unidentified.retain(|&i| {
                    let c = session.cell_at(i);
                    if mirror.set(i, c) {
                        polled.push((i, c));
                    }
                    Cell(c).state() == CellState::Queued
                });
                changed |= !polled.is_empty();
                if !out.deltas(&polled).await {
                    return;
                }
            }
        }

        quiet_settled = if settled && !changed { quiet_settled.saturating_add(1) } else { 0 };
        let finished = quiet_settled >= QUIET_TICKS_BEFORE_END;
        if !report(&mut out, &session, &mut mirror, small, settled, finished, false).await {
            return;
        }
    }
}

/// Completes once the flag is (or turns) true.
async fn raised(flag: &mut tokio::sync::watch::Receiver<bool>) {
    if flag.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Sends `results`, `totals` and `end` for what changed since the last call.
async fn report(
    out: &mut Stream,
    session: &WebSession,
    mirror: &mut Mirror,
    small: bool,
    settled: bool,
    finished: bool,
    first: bool,
) -> bool {
    if small {
        let mut items = Vec::new();
        for (i, &c) in mirror.cells.iter().enumerate() {
            let done = matches!(Cell(c).state(), CellState::Done | CellState::Final);
            if done && !mirror.reported[i] {
                mirror.reported[i] = true;
                if let Some((size, name)) = session.result(i as u32, c) {
                    let score = session.ssim(i as u32, c).map(crate::sessions::round_score);
                    items.push(json!([i, size, name, score]));
                }
            }
        }
        if !items.is_empty() && !out.text(&json!({ "type": "results", "items": items })).await {
            return false;
        }
    }
    if !small && mirror.totals_dirty && (first || settled || mirror.totals_at.elapsed() >= TOTALS_EVERY) {
        mirror.totals_dirty = false;
        let tally = session.tally(&mirror.cells);
        if mirror.last_totals.as_ref() != Some(&tally) {
            mirror.totals_at = Instant::now();
            let ok = out.text(&WebSession::totals_json(&tally)).await;
            mirror.last_totals = Some(tally);
            if !ok {
                return false;
            }
        }
    }
    if !settled {
        mirror.end_sent = false;
    } else if finished && !mirror.end_sent {
        mirror.end_sent = true;
        return out.text(&json!({ "type": "end" })).await;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use lighter_core::cells::{FINAL_OPTIMAL, luma_hash};

    fn cell(state: CellState, value: u8, decay: u8) -> u32 {
        Cell::pack(4, state, false, value, luma_hash(b"a.json"), decay).0
    }

    #[test]
    fn the_snapshot_is_one_frame_and_deltas_are_split() {
        let cells: Vec<(u32, u32)> = (0..70_000u32).map(|i| (i, i ^ 0x55)).collect();
        let snapshot = frames(&cells, usize::MAX);
        assert_eq!(snapshot.len(), 1, "a session of 70,000 files is restated in one message");
        assert_eq!(snapshot[0].len(), 70_000 * CellUpdate::WIRE_LEN);
        assert_eq!(&snapshot[0][8..16], &CellUpdate { index: 1, packed: 1 ^ 0x55 }.to_le_bytes());
        let deltas = frames(&cells, MAX_FRAME_UPDATES);
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[1].len(), (70_000 - MAX_FRAME_UPDATES) * CellUpdate::WIRE_LEN);
        assert!(frames(&[], usize::MAX).is_empty());
    }

    #[test]
    fn a_rerun_within_one_tick_is_reported_again() {
        let done = cell(CellState::Done, 40, 0);
        let mut m = Mirror::new(vec![done, done], true);
        m.reported = vec![true, true];
        m.end_sent = true;
        m.totals_dirty = false;
        // Done → Queued → Active → Done, drained together.
        assert!(m.set(0, cell(CellState::Queued, 0, 31)));
        assert!(m.set(0, cell(CellState::Active, 50, 31)));
        assert!(m.set(0, cell(CellState::Done, 38, 31)));
        assert_eq!(m.reported, [false, true], "file 0's new size is told again");
        assert!(!m.end_sent && m.totals_dirty);
    }

    #[test]
    fn decay_alone_is_not_a_change() {
        let done = cell(CellState::Final, FINAL_OPTIMAL, 0);
        let mut m = Mirror::new(vec![done], true);
        m.reported = vec![true];
        m.end_sent = true;
        m.totals_dirty = false;
        assert!(!m.set(0, cell(CellState::Final, FINAL_OPTIMAL, 31)));
        assert_eq!(m.reported, [true]);
        assert!(m.end_sent && !m.totals_dirty);
        m.restated();
        assert_eq!(m.reported, [false]);
    }
}
