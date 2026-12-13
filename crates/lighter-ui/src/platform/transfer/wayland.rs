//! Wayland through the core `wl_data_device` protocol on winit's own connection. GNOME has no
//! data-control protocol, and every compositor hands the selection and drags only to the
//! client that has the seat's focus, so the transfer binds its own `wl_seat`, `wl_pointer`,
//! `wl_keyboard` and `wl_data_device` on winit's `wl_display` (the compositor sends a client's
//! input to each of its pointers and keyboards, so they see the same serials as winit's). A
//! thread dispatches them on a private event queue:
//!
//! - Press serials on winit's surface: `start_drag` needs the serial of the press that is
//!   still held.
//! - The latest input serial and keyboard focus: `set_selection` needs a recent serial while
//!   the window has the keyboard.
//! - The current selection offer, read through pipes on helper threads.
//! - Data sources: one for the clipboard, one per drag; `send` requests are written from
//!   helper threads so a slow reader never stalls the queue.
//! - The drag icon: a sheet of paper (a pile of up to three for several files) drawn into a
//!   shared-memory buffer, as file managers show.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::ptr::NonNull;
#[cfg(test)]
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use wayland_backend::client::{Backend, ObjectId, WaylandError};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};

use super::fd;
use super::mime::{self, Offer};
use super::{ClipboardContent, DragDone, DragOutcome, ReadDone, TransferError, WriteDone};

/// A clipboard read gives up when the owner stays silent this long.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// A `send` gives up when the reader stops reading this long.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// After the drop, how long the target has to finish before the drag counts as ended.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `drag_files` waits for the transfer thread to start the drag.
const START_TIMEOUT: Duration = Duration::from_secs(2);
/// Drag actions (`set_actions`, `dnd_finished`) arrived in `wl_data_device_manager` 3.
const DND_VERSION: u32 = 3;
const SEAT_VERSION: u32 = 5;
/// Surfaces before version 5 place the drag icon with `attach`'s offset.
const COMPOSITOR_VERSION: u32 = 4;
/// The drag icon's side in logical pixels, drawn at twice that for high-density outputs.
const ICON: i32 = 48;
const ICON_SCALE: i32 = 2;

pub struct Transfer {
    commands: mpsc::Sender<Command>,
    wake: OwnedFd,
    thread: Option<JoinHandle<()>>,
    exited: mpsc::Receiver<()>,
}

impl Transfer {
    /// Binds the seats and the data device manager on winit's display; fails when the
    /// compositor offers no data device manager.
    pub fn new(
        display: NonNull<std::ffi::c_void>,
        surface: NonNull<std::ffi::c_void>,
    ) -> Result<Transfer, TransferError> {
        let err = |e: &dyn std::fmt::Display| TransferError::Display(e.to_string());
        // SAFETY: winit's wl_display lives as long as its event loop, which outlives the window
        // and this transfer (the app drops it with the window).
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        // SAFETY: the pointer is winit's live wl_surface proxy for this window.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }.map_err(|e| err(&e))?;
        let surface = WlSurface::from_id(&conn, id).map_err(|e| err(&e))?;
        let mut queue: EventQueue<State> = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = State::new(conn.clone(), qh, surface);
        // Globals, then the seats' capabilities (pointers, keyboards and data devices).
        queue.roundtrip(&mut state).map_err(|e| err(&e))?;
        if state.manager.is_none() {
            state.release();
            let _ = conn.flush();
            return Err(TransferError::Display("the compositor has no wl_data_device_manager".into()));
        }
        queue.roundtrip(&mut state).map_err(|e| err(&e))?;
        let (commands, inbox) = mpsc::channel();
        let (exit_tx, exited) = mpsc::channel();
        let (wake_rx, wake) = fd::pipe()?;
        let thread = std::thread::Builder::new()
            .name("lighter-wayland-transfer".into())
            .spawn(move || {
                run(&conn, &mut queue, &mut state, &inbox, &wake_rx);
                let _ = exit_tx.send(());
            })
            .map_err(|e| TransferError::Os(format!("cannot start the Wayland transfer thread: {e}")))?;
        Ok(Transfer { commands, wake, thread: Some(thread), exited })
    }

    fn send(&self, command: Command) -> Result<(), Command> {
        self.commands.send(command).map_err(|e| e.0)?;
        fd::notify(&self.wake);
        Ok(())
    }

    pub fn drag_files(&mut self, files: &[std::path::PathBuf], done: DragDone) -> Result<(), TransferError> {
        let (started, answer) = mpsc::channel();
        let command = Command::Drag { offer: Offer::drag(files), count: files.len(), done, started };
        self.send(command).map_err(|_| closed())?;
        answer.recv_timeout(START_TIMEOUT).unwrap_or_else(|_| Err(closed()))
    }

    pub fn read_clipboard(&mut self, done: ReadDone) {
        if let Err(command) = self.send(Command::Read(done)) {
            command.fail(closed());
        }
    }

    pub fn write_clipboard(&mut self, content: ClipboardContent, done: WriteDone) {
        if let Err(command) = self.send(Command::Write(Offer::of(&content, false), done)) {
            command.fail(closed());
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        let _ = self.send(Command::Shutdown);
        if self.exited.recv_timeout(Duration::from_secs(1)).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

fn closed() -> TransferError {
    TransferError::Display("the Wayland transfer thread has stopped".into())
}

enum Command {
    Read(ReadDone),
    Write(Offer, WriteDone),
    Drag { offer: Offer, count: usize, done: DragDone, started: mpsc::Sender<Result<(), TransferError>> },
    Shutdown,
}

impl Command {
    fn fail(self, err: TransferError) {
        match self {
            Command::Read(done) => done(Err(err)),
            Command::Write(_, done) => done(Err(err)),
            Command::Drag { started, .. } => {
                let _ = started.send(Err(err));
            }
            Command::Shutdown => {}
        }
    }
}

fn run(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    inbox: &mpsc::Receiver<Command>,
    wake: &OwnedFd,
) {
    loop {
        if !dispatch(queue, state) {
            return;
        }
        loop {
            match inbox.try_recv() {
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                    state.abandon();
                    state.release();
                    let _ = conn.flush();
                    return;
                }
                Ok(command) => {
                    // Events first, again: whichever thread read them (winit's, usually), the
                    // events that came before the command (the press a drag continues, the
                    // selection offered on focus) are queued by now, maybe since the dispatch
                    // above.
                    if !dispatch(queue, state) {
                        command.fail(closed());
                        return;
                    }
                    state.command(command);
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        state.expire(Instant::now());
        match conn.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => {
                tracing::warn!(%err, "the Wayland connection used for drag and drop and the clipboard closed");
                state.abandon();
                return;
            }
        }
        // Several threads read the one socket (winit's and this one): libwayland hands each
        // event to its queue whichever thread reads it.
        let Some(guard) = queue.prepare_read() else { continue };
        let ready = fd::wait(&[guard.connection_fd().as_raw_fd(), wake.as_raw_fd()], state.next_deadline());
        if ready[0] {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    tracing::warn!(%err, "the Wayland connection used for drag and drop and the clipboard closed");
                    state.abandon();
                    return;
                }
            }
        } else {
            drop(guard);
        }
        if ready[1] {
            fd::drain(wake);
        }
    }
}

/// Dispatches the queued events; false when the connection failed (every pending callback has
/// then been told).
fn dispatch(queue: &mut EventQueue<State>, state: &mut State) -> bool {
    match queue.dispatch_pending(state) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(%err, "the Wayland connection used for drag and drop and the clipboard failed");
            state.abandon();
            false
        }
    }
}

/// The MIME types an offer carries, filled by its `offer` events.
#[derive(Default)]
struct OfferData(Mutex<Vec<String>>);

impl OfferData {
    fn types(offer: &WlDataOffer) -> Vec<String> {
        offer.data::<OfferData>().map(|d| d.0.lock().map(|t| t.clone()).unwrap_or_default()).unwrap_or_default()
    }
}

/// What a source of ours serves.
struct SourceData {
    offer: Offer,
    served: AtomicBool,
}

struct Seat {
    global: u32,
    seat: WlSeat,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    device: Option<WlDataDevice>,
    /// The pointer is over the window.
    hovered: bool,
    /// Buttons held since a press on the window.
    held: Vec<u32>,
    /// The serial of the latest press on the window.
    press: Option<u32>,
    /// The window has this seat's keyboard.
    focused: bool,
    /// The latest input serial the window received on this seat.
    serial: Option<u32>,
    selection: Option<WlDataOffer>,
    /// The offer of a drag over the window (never accepted: the slab refuses its own drags).
    dragged_over: Option<WlDataOffer>,
}

struct PendingWrite {
    source: WlDataSource,
    done: WriteDone,
    cancelled: bool,
}

struct Drag {
    source: WlDataSource,
    seat: u32,
    done: DragDone,
    dropped: Option<Instant>,
    icon: Option<DragIcon>,
}

/// The surface that follows the pointer during a drag, and its buffer.
struct DragIcon {
    surface: WlSurface,
    pool: WlShmPool,
    buffer: WlBuffer,
}

impl DragIcon {
    fn destroy(self) {
        self.surface.destroy();
        self.buffer.destroy();
        self.pool.destroy();
    }
}

struct State {
    conn: Connection,
    qh: QueueHandle<State>,
    surface: WlSurface,
    manager: Option<WlDataDeviceManager>,
    /// For the drag icon (a drag goes without one if either is missing).
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    seats: Vec<Seat>,
    /// Our source while it is the selection.
    clipboard: Option<WlDataSource>,
    /// Sources set as the selection, awaiting the round trip that tells whether they stuck.
    writes: Vec<PendingWrite>,
    /// Content to set once the window has the keyboard again.
    deferred: Option<(Offer, WriteDone)>,
    drag: Option<Drag>,
    next_sync: u64,
}

impl State {
    fn new(conn: Connection, qh: QueueHandle<State>, surface: WlSurface) -> State {
        State {
            conn,
            qh,
            surface,
            manager: None,
            compositor: None,
            shm: None,
            seats: Vec::new(),
            clipboard: None,
            writes: Vec::new(),
            deferred: None,
            drag: None,
            next_sync: 0,
        }
    }

    fn ours(&self, surface: &WlSurface) -> bool {
        surface.id() == self.surface.id()
    }

    fn seat_mut(&mut self, seat: &WlSeat) -> Option<&mut Seat> {
        self.seats.iter_mut().find(|s| &s.seat == seat)
    }

    fn data_device(&self, seat: &WlSeat) -> Option<WlDataDevice> {
        let manager = self.manager.as_ref()?;
        Some(manager.get_data_device(seat, &self.qh, ()))
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Read(done) => self.read(done),
            Command::Write(offer, done) => self.write(offer, done),
            Command::Drag { offer, count, done, started } => {
                let _ = started.send(self.start_drag(offer, count, done));
            }
            Command::Shutdown => {}
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        let dropped = self.drag.as_ref().and_then(|d| d.dropped)?;
        Some(dropped.saturating_duration_since(Instant::now()))
    }

    fn expire(&mut self, now: Instant) {
        if self.drag.as_ref().and_then(|d| d.dropped).is_some_and(|t| t <= now) {
            // Dropped, then the target never finished: it got the files if it asked for them.
            let served = self
                .drag
                .as_ref()
                .and_then(|d| d.source.data::<SourceData>())
                .is_some_and(|d| d.served.load(Ordering::Relaxed));
            self.finish_drag(if served { DragOutcome::Copied } else { DragOutcome::Cancelled });
        }
    }

    /// Reports every pending callback as failed (the thread is ending).
    fn abandon(&mut self) {
        for write in self.writes.drain(..) {
            write.source.destroy();
            (write.done)(Err(TransferError::Display("the window closed".into())));
        }
        if let Some((_, done)) = self.deferred.take() {
            done(Err(TransferError::Display("the window closed before it had the keyboard again".into())));
        }
        self.finish_drag(DragOutcome::Cancelled);
    }

    /// Destroys every object this transfer made, so the compositor stops queueing events for
    /// a queue nobody reads.
    fn release(&mut self) {
        if let Some(source) = self.clipboard.take() {
            source.destroy();
        }
        for seat in self.seats.drain(..) {
            release_seat(seat);
        }
        self.manager = None;
        if let Some(shm) = self.shm.take()
            && shm.version() >= 2
        {
            shm.release();
        }
        self.compositor = None;
    }

    // ---------------------------------------------------------------------------------------
    // Clipboard

    fn read(&mut self, done: ReadDone) {
        // Our own selection needs no pipe.
        if let Some(source) = &self.clipboard {
            let content = source.data::<SourceData>().and_then(|d| d.offer.content());
            return done(Ok(content));
        }
        let offer = self
            .seats
            .iter()
            .filter(|s| s.selection.is_some())
            .max_by_key(|s| s.focused)
            .and_then(|s| s.selection.clone());
        let Some(offer) = offer else { return done(Ok(None)) };
        let candidates = mime::read_order(&OfferData::types(&offer));
        if candidates.is_empty() {
            return done(Ok(None));
        }
        let conn = self.conn.clone();
        let spawned = std::thread::Builder::new()
            .name("lighter-wayland-read".into())
            .spawn(move || done(receive(&conn, &offer, &candidates)));
        if let Err(e) = spawned {
            tracing::warn!(%e, "cannot start a clipboard read thread");
        }
    }

    fn write(&mut self, offer: Offer, done: WriteDone) {
        let seat =
            self.seats.iter().filter(|s| s.focused && s.device.is_some()).find_map(|s| Some((s.serial?, s.global)));
        let Some((serial, global)) = seat else {
            // Only the focused window may set the selection: set it when the window has the
            // keyboard again.
            if let Some((_, old)) = self.deferred.replace((offer, done)) {
                old(Err(TransferError::Superseded));
            }
            return;
        };
        self.set_selection(global, serial, offer, done);
    }

    fn set_selection(&mut self, global: u32, serial: u32, offer: Offer, done: WriteDone) {
        let (Some(manager), Some(device)) =
            (self.manager.as_ref(), self.seats.iter().find(|s| s.global == global).and_then(|s| s.device.as_ref()))
        else {
            return done(Err(TransferError::Display("the seat went away".into())));
        };
        let types: Vec<&'static str> = offer.types().collect();
        let source = manager.create_data_source(&self.qh, SourceData { offer, served: AtomicBool::new(false) });
        for kind in types {
            source.offer(kind.to_owned());
        }
        device.set_selection(Some(&source), serial);
        // A compositor that refuses the selection cancels the source before this round trip
        // ends.
        self.next_sync += 1;
        self.conn.display().sync(&self.qh, self.next_sync);
        self.writes.push(PendingWrite { source, done, cancelled: false });
    }

    /// The round trip after `set_selection` ended: the oldest pending write is settled.
    fn synced(&mut self) {
        if self.writes.is_empty() {
            return;
        }
        let write = self.writes.remove(0);
        if write.cancelled {
            // Refused (focus moved on in between): try again once the window has the keyboard.
            let offer = write.source.data::<SourceData>().map(|d| d.offer.clone()).unwrap_or_default();
            write.source.destroy();
            if let Some((_, old)) = self.deferred.replace((offer, write.done)) {
                old(Err(TransferError::Superseded));
            }
            return;
        }
        if let Some(old) = self.clipboard.replace(write.source) {
            old.destroy();
        }
        (write.done)(Ok(()));
    }

    fn keyboard_entered(&mut self, global: u32, serial: u32) {
        if let Some((offer, done)) = self.deferred.take() {
            self.set_selection(global, serial, offer, done);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Drag source

    fn start_drag(&mut self, offer: Offer, count: usize, done: DragDone) -> Result<(), TransferError> {
        if self.drag.is_some() {
            return Err(TransferError::Busy);
        }
        let Some(manager) = self.manager.as_ref() else { return Err(closed()) };
        if manager.version() < DND_VERSION {
            return Err(TransferError::Unsupported("the compositor's wl_data_device_manager predates drag actions"));
        }
        let seat = self
            .seats
            .iter()
            .filter(|s| !s.held.is_empty() && s.device.is_some())
            .find_map(|s| Some((s.global, s.press?, s.device.clone()?)));
        let Some((global, serial, device)) = seat else { return Err(TransferError::NoPress) };
        let types: Vec<&'static str> = offer.types().collect();
        let source = manager.create_data_source(&self.qh, SourceData { offer, served: AtomicBool::new(false) });
        for kind in types {
            source.offer(kind.to_owned());
        }
        source.set_actions(DndAction::Copy);
        let icon = self.drag_icon(count);
        device.start_drag(Some(&source), &self.surface, icon.as_ref().map(|i| &i.surface), serial);
        if let Some(icon) = &icon {
            // The pointer over the middle of the front sheet.
            icon.surface.attach(Some(&icon.buffer), -ICON / 2, -ICON * 5 / 8);
            icon.surface.set_buffer_scale(ICON_SCALE);
            icon.surface.damage(0, 0, ICON, ICON);
            icon.surface.commit();
        }
        self.drag = Some(Drag { source, seat: global, done, dropped: None, icon });
        Ok(())
    }

    /// A surface showing `count` files as a pile of sheets, or none when the compositor lacks
    /// shared memory (the drag still works, under the compositor's cursor alone).
    fn drag_icon(&self, count: usize) -> Option<DragIcon> {
        let (compositor, shm) = (self.compositor.as_ref()?, self.shm.as_ref()?);
        let side = ICON * ICON_SCALE;
        let pixels = draw_pile(side as usize, count);
        let file = match shared_memory(&pixels) {
            Ok(file) => file,
            Err(err) => {
                tracing::debug!(%err, "no drag icon");
                return None;
            }
        };
        let surface = compositor.create_surface(&self.qh, ());
        let pool = shm.create_pool(file.as_fd(), pixels.len() as i32, &self.qh, ());
        let buffer = pool.create_buffer(0, side, side, side * 4, wl_shm::Format::Argb8888, &self.qh, ());
        Some(DragIcon { surface, pool, buffer })
    }

    fn finish_drag(&mut self, outcome: DragOutcome) {
        if let Some(drag) = self.drag.take() {
            drag.source.destroy();
            if let Some(icon) = drag.icon {
                icon.destroy();
            }
            (drag.done)(outcome);
        }
    }

    fn source_event(&mut self, source: &WlDataSource, event: wl_data_source::Event, data: &SourceData) {
        let is_drag = self.drag.as_ref().is_some_and(|d| &d.source == source);
        match event {
            wl_data_source::Event::Send { mime_type, fd } => serve(data, &mime_type, fd),
            wl_data_source::Event::Cancelled => {
                if is_drag {
                    self.finish_drag(DragOutcome::Cancelled);
                } else if let Some(write) = self.writes.iter_mut().find(|w| &w.source == source) {
                    write.cancelled = true;
                } else if self.clipboard.as_ref() == Some(source) {
                    // Another client took the selection.
                    self.clipboard = None;
                    source.destroy();
                } else {
                    source.destroy();
                }
            }
            wl_data_source::Event::DndDropPerformed if is_drag => {
                if let Some(drag) = &mut self.drag {
                    drag.dropped = Some(Instant::now() + FINISH_TIMEOUT);
                }
            }
            wl_data_source::Event::DndFinished if is_drag => self.finish_drag(DragOutcome::Copied),
            _ => {}
        }
    }
}

fn release_seat(seat: Seat) {
    for offer in [seat.selection, seat.dragged_over].into_iter().flatten() {
        offer.destroy();
    }
    if let Some(device) = seat.device
        && device.version() >= 2
    {
        device.release();
    }
    if let Some(pointer) = seat.pointer
        && pointer.version() >= 3
    {
        pointer.release();
    }
    if let Some(keyboard) = seat.keyboard
        && keyboard.version() >= 3
    {
        keyboard.release();
    }
    if seat.seat.version() >= 5 {
        seat.seat.release();
    }
}

/// Writes what a source offers under `mime` to `fd` on a helper thread.
fn serve(data: &SourceData, mime: &str, fd: OwnedFd) {
    let Some(bytes) = data.offer.get(mime).cloned() else { return };
    data.served.store(true, Ordering::Relaxed);
    let spawned = std::thread::Builder::new().name("lighter-wayland-send".into()).spawn(move || {
        if let Err(err) = fd::write_all(fd, &bytes, WRITE_TIMEOUT) {
            tracing::debug!(%err, "a drop target or paste stopped reading");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(%e, "cannot start a clipboard write thread");
    }
}

/// Fetches the candidates in order until one parses.
fn receive(
    conn: &Connection,
    offer: &WlDataOffer,
    candidates: &[String],
) -> Result<Option<ClipboardContent>, TransferError> {
    for kind in candidates {
        let (read, write) = fd::pipe()?;
        offer.receive(kind.clone(), write.as_fd());
        drop(write);
        flush(conn)?;
        let data = fd::read_all(&read, READ_TIMEOUT)?;
        if let Some(content) = mime::parse(kind, data) {
            return Ok(Some(content));
        }
    }
    Ok(None)
}

/// Flushes from a helper thread (the transfer thread may be asleep in `poll`).
fn flush(conn: &Connection) -> Result<(), TransferError> {
    for _ in 0..200 {
        match conn.flush() {
            Ok(()) => return Ok(()),
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(TransferError::Display(err.to_string())),
        }
    }
    Err(TransferError::Timeout)
}

/// An anonymous file holding `bytes`, for a shared-memory pool or a keymap.
fn shared_memory(bytes: &[u8]) -> std::io::Result<OwnedFd> {
    // SAFETY: memfd_create with a static name; the descriptor is owned exactly once.
    let fd = unsafe { libc::memfd_create(c"lighter-drag-icon".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a fresh descriptor this function owns.
    let file = std::fs::File::from(unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) });
    std::io::Write::write_all(&mut &file, bytes)?;
    Ok(file.into())
}

/// `side`×`side` premultiplied ARGB (little-endian BGRA bytes): up to three sheets of paper
/// with a folded corner, the front one lowest, each offset up and right of the one before.
fn draw_pile(side: usize, count: usize) -> Vec<u8> {
    const PAPER: [f32; 3] = [0xf4 as f32, 0xf4 as f32, 0xf5 as f32];
    const FOLD: [f32; 3] = [0xd4 as f32, 0xd4 as f32, 0xd8 as f32];
    const EDGE: [f32; 3] = [0x52 as f32, 0x52 as f32, 0x5b as f32];
    const SAMPLES: usize = 4;
    let u = side as f32 / 48.0;
    let sheets = count.clamp(1, 3);
    let mut rgba = vec![[0f32; 4]; side * side];
    for back in (0..sheets).rev() {
        // The front sheet (back = 0) sits lowest and leftmost.
        let shift = back as f32 * 4.0 * u;
        let sheet =
            Sheet { left: 10.0 * u + shift, top: 8.0 * u - shift + 4.0 * u, w: 26.0 * u, h: 34.0 * u, fold: 8.0 * u };
        let inner = sheet.inset(1.25 * u);
        for y in 0..side {
            for x in 0..side {
                let (mut paper, mut fold, mut edge) = (0f32, 0f32, 0f32);
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                        let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                        if inner.body(px, py) {
                            paper += 1.0;
                        } else if inner.flap(px, py) {
                            fold += 1.0;
                        } else if sheet.body(px, py) || sheet.flap(px, py) {
                            edge += 1.0;
                        }
                    }
                }
                let hits = paper + fold + edge;
                if hits == 0.0 {
                    continue;
                }
                // The sheet over what is behind it, by the share of samples it covers.
                let cover = hits / (SAMPLES * SAMPLES) as f32;
                let behind = rgba[y * side + x];
                let over = |c: usize| {
                    let color = (PAPER[c] * paper + FOLD[c] * fold + EDGE[c] * edge) / hits;
                    color * cover + behind[c] * (1.0 - cover)
                };
                rgba[y * side + x] = [over(0), over(1), over(2), 255.0 * cover + behind[3] * (1.0 - cover)];
            }
        }
    }
    rgba.iter().flat_map(|p| [p[2] as u8, p[1] as u8, p[0] as u8, p[3] as u8]).collect()
}

/// A sheet of paper whose top-right corner is folded down.
#[derive(Clone, Copy)]
struct Sheet {
    left: f32,
    top: f32,
    w: f32,
    h: f32,
    fold: f32,
}

impl Sheet {
    fn inset(self, by: f32) -> Sheet {
        Sheet { left: self.left + by, top: self.top + by, w: self.w - 2.0 * by, h: self.h - 2.0 * by, fold: self.fold }
    }

    fn inside(self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.left + self.w && y >= self.top && y < self.top + self.h
    }

    /// Above the fold's diagonal: cut away.
    fn cut(self, x: f32, y: f32) -> bool {
        (x - (self.left + self.w - self.fold)) > (y - self.top)
    }

    fn body(self, x: f32, y: f32) -> bool {
        self.inside(x, y) && !self.cut(x, y) && !self.flap(x, y)
    }

    /// The folded-over triangle in the top-right corner.
    fn flap(self, x: f32, y: f32) -> bool {
        let (fx, fy) = (self.left + self.w - self.fold, self.top + self.fold);
        x >= fx && y < fy && !self.cut(x, y) && x < self.left + self.w
    }
}

// -------------------------------------------------------------------------------------------
// Event handling

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => {
                if interface == WlDataDeviceManager::interface().name && state.manager.is_none() {
                    let manager = registry.bind::<WlDataDeviceManager, _, _>(name, version.min(DND_VERSION), qh, ());
                    state.manager = Some(manager);
                    let seats: Vec<WlSeat> =
                        state.seats.iter().filter(|s| s.device.is_none()).map(|s| s.seat.clone()).collect();
                    for seat in seats {
                        let device = state.data_device(&seat);
                        if let Some(s) = state.seat_mut(&seat) {
                            s.device = device;
                        }
                    }
                } else if interface == WlCompositor::interface().name && state.compositor.is_none() {
                    state.compositor = Some(registry.bind(name, version.min(COMPOSITOR_VERSION), qh, ()));
                } else if interface == WlShm::interface().name && state.shm.is_none() {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                } else if interface == WlSeat::interface().name {
                    let seat = registry.bind::<WlSeat, _, _>(name, version.min(SEAT_VERSION), qh, ());
                    let device = state.data_device(&seat);
                    state.seats.push(Seat {
                        global: name,
                        seat,
                        pointer: None,
                        keyboard: None,
                        device,
                        hovered: false,
                        held: Vec::new(),
                        press: None,
                        focused: false,
                        serial: None,
                        selection: None,
                        dragged_over: None,
                    });
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = state.seats.iter().position(|s| s.global == name) {
                    if state.drag.as_ref().is_some_and(|d| d.seat == name) {
                        state.finish_drag(DragOutcome::Cancelled);
                    }
                    release_seat(state.seats.remove(i));
                }
            }
            _ => {}
        }
    }
}

// The drag icon's objects: nothing to handle (the buffer outlives the drag; its release is moot).
delegate_noop!(State: WlCompositor);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlSurface);

impl Dispatch<WlSeat, ()> for State {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event else { return };
        let Some(s) = state.seat_mut(seat) else { return };
        match (caps.contains(wl_seat::Capability::Pointer), s.pointer.take()) {
            (true, None) => s.pointer = Some(seat.get_pointer(qh, ())),
            (true, Some(p)) => s.pointer = Some(p),
            (false, Some(p)) => {
                if p.version() >= 3 {
                    p.release();
                }
                s.hovered = false;
                s.held.clear();
            }
            (false, None) => {}
        }
        match (caps.contains(wl_seat::Capability::Keyboard), s.keyboard.take()) {
            (true, None) => s.keyboard = Some(seat.get_keyboard(qh, ())),
            (true, Some(k)) => s.keyboard = Some(k),
            (false, Some(k)) => {
                if k.version() >= 3 {
                    k.release();
                }
                s.focused = false;
            }
            (false, None) => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut released_during_drag = None;
        let ours = |surface: &WlSurface| surface.id() == state.surface.id();
        let entered = match &event {
            wl_pointer::Event::Enter { surface, .. } => Some(ours(surface)),
            _ => None,
        };
        let Some(seat) = state.seats.iter_mut().find(|s| s.pointer.as_ref() == Some(pointer)) else { return };
        match event {
            wl_pointer::Event::Enter { serial, .. } => {
                seat.hovered = entered == Some(true);
                seat.held.clear();
                if seat.hovered {
                    seat.serial = Some(serial);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                seat.hovered = false;
                seat.held.clear();
            }
            wl_pointer::Event::Button { serial, button, state: button_state, .. } => {
                if !seat.hovered {
                    return;
                }
                seat.serial = Some(serial);
                if button_state == WEnum::Value(wl_pointer::ButtonState::Pressed) {
                    seat.held.push(button);
                    seat.press = Some(serial);
                } else {
                    seat.held.retain(|&b| b != button);
                    if seat.held.is_empty() {
                        released_during_drag = Some(seat.global);
                    }
                }
            }
            _ => {}
        }
        // A drag grab keeps the release from the window: one that arrives means the compositor
        // never started the drag (some refuse a stale serial without cancelling the source).
        if let Some(global) = released_during_drag
            && state.drag.as_ref().is_some_and(|d| d.seat == global && d.dropped.is_none())
        {
            state.finish_drag(DragOutcome::Cancelled);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        keyboard: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let entered_ours = match &event {
            wl_keyboard::Event::Enter { surface, .. } => Some(state.ours(surface)),
            _ => None,
        };
        let Some(seat) = state.seats.iter_mut().find(|s| s.keyboard.as_ref() == Some(keyboard)) else { return };
        let mut entered = None;
        match event {
            wl_keyboard::Event::Enter { serial, .. } => {
                seat.focused = entered_ours == Some(true);
                if seat.focused {
                    seat.serial = Some(serial);
                    entered = Some((seat.global, serial));
                }
            }
            wl_keyboard::Event::Leave { .. } => seat.focused = false,
            wl_keyboard::Event::Key { serial, .. } if seat.focused => seat.serial = Some(serial),
            // The keymap's descriptor is closed as the event drops.
            _ => {}
        }
        if let Some((global, serial)) = entered {
            state.keyboard_entered(global, serial);
        }
    }
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlDataDeviceManager,
        _: <WlDataDeviceManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(
        state: &mut Self,
        device: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(seat) = state.seats.iter_mut().find(|s| s.device.as_ref() == Some(device)) else {
            // A device whose seat went away: drop what it hands over.
            if let wl_data_device::Event::DataOffer { id } = event {
                id.destroy();
            }
            return;
        };
        match event {
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = std::mem::replace(&mut seat.selection, id)
                    && Some(&old) != seat.selection.as_ref()
                {
                    old.destroy();
                }
            }
            wl_data_device::Event::Enter { id, .. } => {
                // Never accepted: no action is set, so the compositor shows "no drop" and a
                // release here cancels (the slab refuses its own outputs, and winit takes no
                // drops on Wayland).
                if let Some(old) = std::mem::replace(&mut seat.dragged_over, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                if let Some(old) = seat.dragged_over.take() {
                    old.destroy();
                }
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<WlDataOffer, OfferData> for State {
    fn event(
        _: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Ok(mut types) = data.0.lock()
        {
            types.push(mime_type);
        }
    }
}

impl Dispatch<WlDataSource, SourceData> for State {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        data: &SourceData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.source_event(source, event, data);
    }
}

impl Dispatch<WlCallback, u64> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced();
        }
    }
}

#[cfg(test)]
mod tests {
    //! These tests need a compositor of their own with virtual input: they create a virtual
    //! pointer and keyboard (wlr-virtual-pointer, virtual-keyboard) and own its clipboard.
    //! `LIGHTER_TRANSFER_TEST_WAYLAND` names its socket in `XDG_RUNTIME_DIR` (for example a
    //! headless sway: `WLR_BACKENDS=headless WLR_RENDERER=pixman sway`, one 1280×720 output, no
    //! borders, gaps or Xwayland); without it they return at once. Sway tiles the app on the
    //! left half and the other window on the right half.

    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};

    use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
    use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
    use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
    use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
    use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

    use super::super::{ClipboardImage, ImageFormat, TestFiles, uri};
    use super::*;

    const BTN_LEFT: u32 = 0x110;
    /// Where the pointer is over the app (left half) and over the other window (right half).
    const OVER_APP: (u32, u32) = (320, 360);
    const OVER_OTHER: (u32, u32) = (960, 360);

    /// One test at a time: they share the compositor's pointer, focus and clipboard.
    static COMPOSITOR: Mutex<()> = Mutex::new(());

    fn socket() -> Option<(PathBuf, std::sync::MutexGuard<'static, ()>)> {
        let (Ok(name), Ok(dir)) = (std::env::var("LIGHTER_TRANSFER_TEST_WAYLAND"), std::env::var("XDG_RUNTIME_DIR"))
        else {
            eprintln!("LIGHTER_TRANSFER_TEST_WAYLAND or XDG_RUNTIME_DIR is not set: skipping a Wayland transfer test");
            return None;
        };
        Some((PathBuf::from(dir).join(name), COMPOSITOR.lock().unwrap_or_else(|e| e.into_inner())))
    }

    #[test]
    fn drag_icons_show_a_pile_of_paper() {
        let side = (ICON * ICON_SCALE) as usize;
        let alpha = |pixels: &[u8], x: usize, y: usize| pixels[(y * side + x) * 4 + 3];
        let coverage = |pixels: &[u8]| pixels.chunks(4).filter(|p| p[3] > 0).count();
        let one = draw_pile(side, 1);
        assert_eq!(one.len(), side * side * 4);
        // Clear around the sheet, opaque paper in its middle, premultiplied throughout.
        assert_eq!(alpha(&one, 0, 0), 0);
        assert_eq!(alpha(&one, side - 1, side - 1), 0);
        let middle = ((10 + 13) * ICON_SCALE as usize, (12 + 20) * ICON_SCALE as usize);
        assert_eq!(alpha(&one, middle.0, middle.1), 255);
        assert!(one.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
        // More files, more sheets (three at most).
        let (two, three) = (draw_pile(side, 2), draw_pile(side, 3));
        assert!(coverage(&two) > coverage(&one) && coverage(&three) > coverage(&two));
        assert_eq!(draw_pile(side, 1000), three);
    }

    /// What a test client noticed.
    #[derive(Debug, PartialEq)]
    enum Note {
        Configured,
        Focused,
        Entered,
        Dropped(Vec<PathBuf>),
        Selection(Vec<String>),
    }

    #[derive(Default)]
    struct Globals {
        compositor: Option<WlCompositor>,
        shm: Option<WlShm>,
        wm_base: Option<XdgWmBase>,
        seat: Option<WlSeat>,
        manager: Option<WlDataDeviceManager>,
        pointers: Option<ZwlrVirtualPointerManagerV1>,
        keyboards: Option<ZwpVirtualKeyboardManagerV1>,
        device: Option<WlDataDevice>,
        /// The keyboard enter serial while the window has the keyboard.
        focus: Option<u32>,
        selection: Option<WlDataOffer>,
    }

    struct PeerState {
        conn: Connection,
        globals: Arc<Mutex<Globals>>,
        notes: mpsc::Sender<Note>,
        size: (i32, i32),
        buffer: Option<(WlShmPool, WlBuffer)>,
        dragged: Option<WlDataOffer>,
    }

    /// A test client (the app, another application, or the hand); a thread dispatches its
    /// events.
    struct Peer {
        conn: Connection,
        qh: QueueHandle<PeerState>,
        globals: Arc<Mutex<Globals>>,
        notes: mpsc::Receiver<Note>,
        surface: Option<WlSurface>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Peer {
        fn connect(socket: &Path) -> Peer {
            let conn = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let globals = Arc::new(Mutex::new(Globals::default()));
            let (tx, notes) = mpsc::channel();
            let mut state = PeerState {
                conn: conn.clone(),
                globals: globals.clone(),
                notes: tx,
                size: (0, 0),
                buffer: None,
                dragged: None,
            };
            conn.display().get_registry(&qh, ());
            queue.roundtrip(&mut state).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let halt = stop.clone();
            let thread = std::thread::spawn(move || {
                while !halt.load(Ordering::Acquire) && queue.blocking_dispatch(&mut state).is_ok() {}
            });
            Peer { conn, qh, globals, notes, surface: None, stop, thread: Some(thread) }
        }

        /// A toplevel window with a keyboard; `drops` gives it a data device that accepts
        /// drops of URI lists and reads the selection (winit has none on Wayland).
        fn window(socket: &Path, title: &str, drops: bool) -> Peer {
            let mut peer = Peer::connect(socket);
            let surface = {
                let mut g = peer.globals.lock().unwrap();
                let surface = g.compositor.as_ref().unwrap().create_surface(&peer.qh, ());
                let xdg = g.wm_base.as_ref().unwrap().get_xdg_surface(&surface, &peer.qh, surface.clone());
                let toplevel = xdg.get_toplevel(&peer.qh, ());
                toplevel.set_title(title.to_owned());
                let seat = g.seat.clone().unwrap();
                seat.get_keyboard(&peer.qh, ());
                if drops {
                    g.device = Some(g.manager.as_ref().unwrap().get_data_device(&seat, &peer.qh, ()));
                }
                surface
            };
            surface.commit();
            peer.conn.flush().unwrap();
            peer.surface = Some(surface);
            peer.wait_for(&Note::Configured);
            peer
        }

        /// Waits until the compositor has handled every request so far and this client has
        /// read every event sent before its answer. The dispatch thread reads them:
        /// `Connection::roundtrip` would race it (the thread can dispatch the answer between
        /// the request and the read, leaving the call waiting on a silent socket).
        fn roundtrip(&self) {
            let (tx, rx) = mpsc::channel();
            self.conn.display().sync(&self.qh, tx);
            self.conn.flush().unwrap();
            rx.recv_timeout(Duration::from_secs(5)).expect("the compositor did not answer a sync");
        }

        fn wait_for(&self, want: &Note) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.notes.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(note) if &note == want => return,
                    Ok(_) => {}
                    Err(_) => panic!("no {want:?}"),
                }
            }
        }

        /// The types of the next selection offered to this window.
        fn selection(&self) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match self.notes.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Note::Selection(types)) if !types.is_empty() => return types,
                    Ok(_) => {}
                    Err(_) => panic!("no selection offer"),
                }
            }
        }

        fn quiet(&self) -> bool {
            self.notes.recv_timeout(Duration::from_millis(300)).is_err()
        }

        fn drain(&self) {
            while self.notes.try_recv().is_ok() {}
        }

        /// The selection as `mime`.
        fn read(&self, mime: &str) -> Vec<u8> {
            let offer = self.globals.lock().unwrap().selection.clone().expect("no selection offer");
            let (read, write) = fd::pipe().unwrap();
            offer.receive(mime.to_owned(), write.as_fd());
            drop(write);
            self.conn.flush().unwrap();
            fd::read_all(&read, Duration::from_secs(10)).unwrap()
        }

        /// Sets the selection; the window must have the keyboard.
        fn own(&self, offer: Offer) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.globals.lock().unwrap().focus.is_none() {
                assert!(Instant::now() < deadline, "the window does not have the keyboard");
                std::thread::sleep(Duration::from_millis(5));
            }
            let g = self.globals.lock().unwrap();
            let types: Vec<&'static str> = offer.types().collect();
            let data = SourceData { offer, served: AtomicBool::new(false) };
            let source = g.manager.as_ref().unwrap().create_data_source(&self.qh, data);
            for kind in types {
                source.offer(kind.to_owned());
            }
            let serial = g.focus.expect("the window does not have the keyboard");
            g.device.as_ref().unwrap().set_selection(Some(&source), serial);
            drop(g);
            self.roundtrip();
        }

        fn display(&self) -> NonNull<std::ffi::c_void> {
            NonNull::new(self.conn.backend().display_ptr().cast()).unwrap()
        }

        fn surface(&self) -> NonNull<std::ffi::c_void> {
            NonNull::new(self.surface.as_ref().unwrap().id().as_ptr().cast()).unwrap()
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // An event wakes the dispatch thread to see the flag.
            self.conn.display().sync(&self.qh, mpsc::channel().0);
            let _ = self.conn.flush();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// The user's hand: a virtual pointer and keyboard on the seat.
    struct Hand {
        peer: Peer,
        pointer: ZwlrVirtualPointerV1,
        _keyboard: ZwpVirtualKeyboardV1,
        epoch: Instant,
    }

    impl Hand {
        fn new(socket: &Path) -> Hand {
            let peer = Peer::connect(socket);
            let (pointer, keyboard) = {
                let g = peer.globals.lock().unwrap();
                let seat = g.seat.as_ref().unwrap();
                let pointer = g.pointers.as_ref().unwrap().create_virtual_pointer(Some(seat), &peer.qh, ());
                let keyboard = g.keyboards.as_ref().unwrap().create_virtual_keyboard(seat, &peer.qh, ());
                (pointer, keyboard)
            };
            let keymap = b"xkb_keymap { xkb_keycodes { include \"evdev\" }; xkb_types { include \"complete\" }; \
                xkb_compat { include \"complete\" }; xkb_symbols { include \"pc+us\" }; };\0";
            keyboard.keymap(1, memfd(keymap).as_fd(), keymap.len() as u32);
            peer.roundtrip();
            Hand { peer, pointer, _keyboard: keyboard, epoch: Instant::now() }
        }

        fn ms(&self) -> u32 {
            self.epoch.elapsed().as_millis() as u32
        }

        fn move_to(&self, (x, y): (u32, u32)) {
            self.pointer.motion_absolute(self.ms(), x, y, 1280, 720);
            self.pointer.frame();
            self.peer.roundtrip();
        }

        fn button(&self, state: wl_pointer::ButtonState) {
            self.pointer.button(self.ms(), BTN_LEFT, state);
            self.pointer.frame();
            self.peer.roundtrip();
        }

        fn press(&self) {
            self.button(wl_pointer::ButtonState::Pressed);
        }

        fn release(&self) {
            self.button(wl_pointer::ButtonState::Released);
        }

        /// Clicks a window, which gives it the keyboard.
        fn click(&self, at: (u32, u32)) {
            self.move_to(at);
            self.press();
            self.release();
        }
    }

    fn memfd(bytes: &[u8]) -> OwnedFd {
        shared_memory(bytes).unwrap()
    }

    /// The app, its transfer and another application's window, side by side.
    fn desktop(socket: &Path) -> (Hand, Peer, Transfer, Peer) {
        let hand = Hand::new(socket);
        let app = Peer::window(socket, "lighter-transfer-app", false);
        let transfer = Transfer::new(app.display(), app.surface()).unwrap();
        let other = Peer::window(socket, "lighter-transfer-other", true);
        // Sway re-tiles the app; both windows commit buffers of their new sizes.
        std::thread::sleep(Duration::from_millis(200));
        app.roundtrip();
        other.roundtrip();
        other.drain();
        (hand, app, transfer, other)
    }

    /// Presses on the app and starts a drag there, as the app does once the pointer crosses
    /// the drag threshold.
    fn start_drag(hand: &Hand, app: &Peer, transfer: &mut Transfer, files: &[PathBuf]) -> mpsc::Receiver<DragOutcome> {
        hand.move_to(OVER_APP);
        hand.press();
        // winit reads the press from the socket, and libwayland queues the transfer's copy.
        app.roundtrip();
        let (tx, rx) = mpsc::channel();
        transfer.drag_files(files, Box::new(move |o| tx.send(o).unwrap())).unwrap();
        rx
    }

    #[test]
    fn drags_files_to_another_client_but_not_onto_itself() {
        let Some((socket, _compositor)) = socket() else { return };
        let temp = TestFiles::new("wayland-drag");
        let files = &temp.paths;
        let (hand, app, mut transfer, other) = desktop(&socket);

        // Onto another application: it reads the URI list and finishes the drop.
        let done = start_drag(&hand, &app, &mut transfer, files);
        hand.move_to((700, 360));
        hand.move_to(OVER_OTHER);
        other.wait_for(&Note::Entered);
        let released = Instant::now();
        hand.release();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Copied));
        let took = released.elapsed();
        other.wait_for(&Note::Dropped(files.clone()));
        eprintln!("Wayland drop onto another client: release to done in {took:?}");

        // Released over the app itself: nothing accepts there, so the drag is cancelled.
        other.drain();
        let done = start_drag(&hand, &app, &mut transfer, files);
        hand.move_to((330, 370));
        hand.release();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Cancelled));
        assert!(other.quiet());

        // No button held: there is no drag to continue.
        hand.move_to(OVER_APP);
        app.roundtrip();
        let result = transfer.drag_files(files, Box::new(|_| panic!("a refused drag reported an outcome")));
        assert!(matches!(result, Err(TransferError::NoPress)), "{result:?}");
    }

    /// The content in brief: an image's bytes are too many to print.
    fn brief(content: &Option<ClipboardContent>) -> String {
        match content {
            Some(ClipboardContent::Image(i)) => format!("a {:?} image of {} bytes", i.format, i.bytes.len()),
            other => format!("{other:?}"),
        }
    }

    fn read(transfer: &mut Transfer) -> Result<Option<ClipboardContent>, TransferError> {
        let (tx, rx) = mpsc::channel();
        transfer.read_clipboard(Box::new(move |r| tx.send(r).unwrap()));
        rx.recv_timeout(Duration::from_secs(20)).unwrap()
    }

    fn write(transfer: &mut Transfer, content: ClipboardContent) -> mpsc::Receiver<Result<(), TransferError>> {
        let (tx, rx) = mpsc::channel();
        transfer.write_clipboard(content, Box::new(move |r| tx.send(r).unwrap()));
        rx
    }

    /// A PNG signature followed by `len` pseudo-random bytes.
    fn big_png(len: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut x = 0x2545_f491_u32;
        bytes.extend((0..len).map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        }));
        bytes
    }

    #[test]
    fn clipboard_round_trips_with_another_client() {
        let Some((socket, _compositor)) = socket() else { return };
        let (hand, app, mut transfer, other) = desktop(&socket);
        let files = vec![PathBuf::from("/tmp/a b/one.min.png"), PathBuf::from("/tmp/two €.min.pdf")];

        // Written while the app has the keyboard: set at once.
        hand.click(OVER_APP);
        app.roundtrip();
        let started = Instant::now();
        let done = write(&mut transfer, ClipboardContent::Files(files.clone()));
        assert!(matches!(done.recv_timeout(Duration::from_secs(5)), Ok(Ok(()))));
        eprintln!("Wayland clipboard write: set in {:?}", started.elapsed());
        let got = read(&mut transfer).unwrap();
        assert!(got == Some(ClipboardContent::Files(files.clone())), "read {}", brief(&got));

        // Another application pastes it in each type.
        other.drain();
        hand.click(OVER_OTHER);
        let types = other.selection();
        for t in [mime::URI_LIST, mime::GNOME_COPIED_FILES, mime::TEXT_UTF8] {
            assert!(types.iter().any(|x| x == t), "{t} missing from {types:?}");
        }
        assert_eq!(uri::parse_uri_list(&other.read(mime::URI_LIST)), files);
        assert_eq!(uri::parse_gnome_copied_files(&other.read(mime::GNOME_COPIED_FILES)), files);
        assert_eq!(other.read(mime::TEXT_UTF8), "/tmp/a b/one.min.png\n/tmp/two €.min.pdf".as_bytes());

        // Written while another window has the keyboard: set when the app gets it back.
        let png = big_png(16 << 20);
        let image = ClipboardImage { format: ImageFormat::Png, bytes: png.clone() };
        let done = write(&mut transfer, ClipboardContent::Image(image.clone()));
        assert!(done.recv_timeout(Duration::from_millis(300)).is_err(), "set without the keyboard");
        hand.click(OVER_APP);
        assert!(matches!(done.recv_timeout(Duration::from_secs(5)), Ok(Ok(()))));
        other.drain();
        hand.click(OVER_OTHER);
        assert_eq!(other.selection(), ["image/png"]);
        let started = Instant::now();
        assert!(other.read("image/png") == png, "the pasted image differs");
        eprintln!("Wayland clipboard send: 16 MiB in {:?}", started.elapsed());

        // Another application's image, read through a pipe.
        other.own(Offer::custom(vec![(mime::TEXT_UTF8, b"hello".to_vec()), ("image/png", png.clone())]));
        hand.click(OVER_APP);
        app.roundtrip();
        let started = Instant::now();
        let got = read(&mut transfer).unwrap();
        let took = started.elapsed();
        assert!(got == Some(ClipboardContent::Image(image)), "read {}", brief(&got));
        eprintln!("Wayland clipboard read: 16 MiB in {took:?}");

        // A text-only selection is classified by the paste worker.
        other.drain();
        hand.click(OVER_OTHER);
        other.wait_for(&Note::Focused);
        other.own(Offer::custom(vec![(mime::TEXT_UTF8, b"hello".to_vec())]));
        hand.click(OVER_APP);
        app.roundtrip();
        let got = read(&mut transfer).unwrap();
        assert_eq!(got, Some(ClipboardContent::Text("hello".into())));
        drop(transfer);
    }

    // ---------------------------------------------------------------------------------------
    // The test clients' event handling

    impl Dispatch<WlRegistry, ()> for PeerState {
        fn event(s: &mut Self, r: &WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
            let wl_registry::Event::Global { name, interface, version } = e else { return };
            let mut g = s.globals.lock().unwrap();
            match interface.as_str() {
                "wl_compositor" => g.compositor = Some(r.bind(name, version.min(4), qh, ())),
                "wl_shm" => g.shm = Some(r.bind(name, 1, qh, ())),
                "xdg_wm_base" => g.wm_base = Some(r.bind(name, 1, qh, ())),
                "wl_seat" if g.seat.is_none() => g.seat = Some(r.bind(name, version.min(5), qh, ())),
                "wl_data_device_manager" => g.manager = Some(r.bind(name, version.min(3), qh, ())),
                "zwlr_virtual_pointer_manager_v1" => g.pointers = Some(r.bind(name, 1, qh, ())),
                "zwp_virtual_keyboard_manager_v1" => g.keyboards = Some(r.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }

    delegate_noop!(PeerState: WlCompositor);
    delegate_noop!(PeerState: ignore WlSurface);
    delegate_noop!(PeerState: ignore WlShm);
    delegate_noop!(PeerState: WlShmPool);
    delegate_noop!(PeerState: ignore WlBuffer);
    delegate_noop!(PeerState: ignore WlSeat);
    delegate_noop!(PeerState: WlDataDeviceManager);
    delegate_noop!(PeerState: ZwlrVirtualPointerManagerV1);
    delegate_noop!(PeerState: ZwlrVirtualPointerV1);
    delegate_noop!(PeerState: ZwpVirtualKeyboardManagerV1);
    delegate_noop!(PeerState: ZwpVirtualKeyboardV1);

    impl Dispatch<WlCallback, mpsc::Sender<()>> for PeerState {
        fn event(
            _: &mut Self,
            _: &WlCallback,
            e: wl_callback::Event,
            answered: &mpsc::Sender<()>,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_callback::Event::Done { .. } = e {
                let _ = answered.send(());
            }
        }
    }

    impl Dispatch<XdgWmBase, ()> for PeerState {
        fn event(_: &mut Self, base: &XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let xdg_wm_base::Event::Ping { serial } = e {
                base.pong(serial);
            }
        }
    }

    impl Dispatch<XdgToplevel, ()> for PeerState {
        fn event(s: &mut Self, _: &XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let xdg_toplevel::Event::Configure { width, height, .. } = e {
                s.size = (width, height);
            }
        }
    }

    impl Dispatch<XdgSurface, WlSurface> for PeerState {
        fn event(
            s: &mut Self,
            xdg: &XdgSurface,
            e: xdg_surface::Event,
            surface: &WlSurface,
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            let xdg_surface::Event::Configure { serial } = e else { return };
            xdg.ack_configure(serial);
            let (w, h) = (if s.size.0 > 0 { s.size.0 } else { 400 }, if s.size.1 > 0 { s.size.1 } else { 300 });
            let file = memfd(&vec![0x40; (w * h * 4) as usize]);
            let shm = s.globals.lock().unwrap().shm.clone().unwrap();
            let pool = shm.create_pool(file.as_fd(), w * h * 4, qh, ());
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, w, h);
            surface.commit();
            if let Some((old_pool, old_buffer)) = s.buffer.replace((pool, buffer)) {
                old_buffer.destroy();
                old_pool.destroy();
            }
            let _ = s.notes.send(Note::Configured);
        }
    }

    impl Dispatch<WlKeyboard, ()> for PeerState {
        fn event(s: &mut Self, _: &WlKeyboard, e: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            match e {
                wl_keyboard::Event::Enter { serial, .. } => {
                    s.globals.lock().unwrap().focus = Some(serial);
                    let _ = s.notes.send(Note::Focused);
                }
                wl_keyboard::Event::Leave { .. } => s.globals.lock().unwrap().focus = None,
                _ => {}
            }
        }
    }

    impl Dispatch<WlDataDevice, ()> for PeerState {
        fn event(
            s: &mut Self,
            _: &WlDataDevice,
            e: wl_data_device::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                wl_data_device::Event::Enter { serial, id: Some(offer), .. } => {
                    offer.accept(serial, Some(mime::URI_LIST.to_owned()));
                    offer.set_actions(DndAction::Copy, DndAction::Copy);
                    s.dragged = Some(offer);
                    let _ = s.notes.send(Note::Entered);
                }
                wl_data_device::Event::Leave => {
                    if let Some(offer) = s.dragged.take() {
                        offer.destroy();
                    }
                }
                wl_data_device::Event::Drop => {
                    let Some(offer) = s.dragged.take() else { return };
                    let (read, write) = fd::pipe().unwrap();
                    offer.receive(mime::URI_LIST.to_owned(), write.as_fd());
                    drop(write);
                    s.conn.flush().unwrap();
                    let data = fd::read_all(&read, Duration::from_secs(5)).unwrap();
                    offer.finish();
                    offer.destroy();
                    let _ = s.notes.send(Note::Dropped(uri::parse_uri_list(&data)));
                }
                wl_data_device::Event::Selection { id } => {
                    let types = id.as_ref().map(OfferData::types).unwrap_or_default();
                    if let Some(old) = std::mem::replace(&mut s.globals.lock().unwrap().selection, id) {
                        old.destroy();
                    }
                    let _ = s.notes.send(Note::Selection(types));
                }
                _ => {}
            }
        }

        event_created_child!(PeerState, WlDataDevice, [
            wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, OfferData::default()),
        ]);
    }

    impl Dispatch<WlDataOffer, OfferData> for PeerState {
        fn event(
            _: &mut Self,
            _: &WlDataOffer,
            e: wl_data_offer::Event,
            d: &OfferData,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_data_offer::Event::Offer { mime_type } = e {
                d.0.lock().unwrap().push(mime_type);
            }
        }
    }

    impl Dispatch<WlDataSource, SourceData> for PeerState {
        fn event(
            _: &mut Self,
            source: &WlDataSource,
            e: wl_data_source::Event,
            data: &SourceData,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match e {
                wl_data_source::Event::Send { mime_type, fd } => serve(data, &mime_type, fd),
                wl_data_source::Event::Cancelled => source.destroy(),
                _ => {}
            }
        }
    }
}
