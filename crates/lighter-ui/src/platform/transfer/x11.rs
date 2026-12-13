//! X11 through x11rb on a connection of its own; winit's is touched only to release the
//! pointer grab its press holds, so the drag can grab the pointer. One thread owns the
//! connection, because a selection owner must answer requests for as long as it owns one:
//!
//! - CLIPBOARD by the ICCCM rules: TARGETS, TIMESTAMP, MULTIPLE, INCR in both directions, and
//!   a SAVE_TARGETS handoff to the clipboard manager when the window goes away (so what Lighter
//!   copied outlives it).
//! - An XDND 5 drag source: `XdndSelection`, pointer and keyboard grabs (Escape cancels), the
//!   cursor theme's `dnd-copy`/`dnd-no-drop`, proxies, one position in flight at a time, and
//!   the app's own window refused as a target.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_void};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::cursor;
use x11rb::errors::{ReplyError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ButtonReleaseEvent, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
    CreateWindowAux, EventMask, GrabMode, GrabStatus, KeyButMask, PropMode, Property, PropertyNotifyEvent,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window, WindowClass,
};
use x11rb::resource_manager;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::xcb_ffi::XCBConnection;
use x11rb::{CURRENT_TIME, NONE};

use super::fd::{self, drain, pipe, wait};
use super::mime::{self, Offer};
use super::{ClipboardContent, DragDone, DragOutcome, MAX_CLIPBOARD_BYTES, ReadDone, TransferError, WriteDone};

/// A clipboard read gives up when the owner stays silent this long between steps.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// After the drop, how long the target has to send `XdndFinished`.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);
/// After the release, how long a pending `XdndStatus` may take.
const STATUS_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the clipboard manager has to take the clipboard when the window goes away.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(1);
/// Property reads go in chunks of this many 32-bit units (1 MiB).
const READ_CHUNK_LONGS: u32 = 1 << 18;
const XDND_VERSION: u32 = 5;
const XK_ESCAPE: u32 = 0xff1b;
/// Core cursor-font glyphs for servers without a cursor theme.
const XC_LEFT_PTR: u16 = 68;
const XC_X_CURSOR: u16 = 0;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        MULTIPLE,
        TIMESTAMP,
        INCR,
        ATOM_PAIR,
        CLIPBOARD_MANAGER,
        SAVE_TARGETS,
        XdndAware,
        XdndProxy,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndActionCopy,
        LIGHTER_SELECTION,
        LIGHTER_TIME,
        LIGHTER_SAVE,
    }
}

pub struct Transfer {
    /// winit's Xlib display.
    display: NonNull<c_void>,
    /// winit's window: never a drop target for our own drags.
    window: Window,
    worker: Option<Worker>,
}

impl Transfer {
    pub fn new(display: NonNull<c_void>, window: Window) -> Transfer {
        Transfer { display, window, worker: None }
    }

    /// The transfer thread, started (or restarted after a lost connection) on first use.
    fn worker(&mut self) -> Result<&Worker, TransferError> {
        if self.worker.as_ref().is_some_and(Worker::finished) {
            self.worker = None;
        }
        match &mut self.worker {
            Some(worker) => Ok(worker),
            slot @ None => Ok(slot.insert(Worker::start(self.display, self.window)?)),
        }
    }

    pub fn drag_files(&mut self, files: &[std::path::PathBuf], done: DragDone) -> Result<(), TransferError> {
        let display = self.display;
        let worker = self.worker()?;
        release_press_grab(display)?;
        let (started, answer) = mpsc::channel();
        if let Err(command) = worker.send(Command::Drag { offer: Offer::drag(files), done, started }) {
            command.fail(closed());
            return Err(closed());
        }
        answer.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| Err(closed()))
    }

    pub fn read_clipboard(&mut self, done: ReadDone) {
        self.run(Command::Read(done));
    }

    pub fn write_clipboard(&mut self, content: ClipboardContent, done: WriteDone) {
        self.run(Command::Write(Offer::of(&content, true), done));
    }

    fn run(&mut self, command: Command) {
        match self.worker() {
            Ok(worker) => {
                if let Err(command) = worker.send(command) {
                    command.fail(closed());
                }
            }
            Err(err) => command.fail(err),
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            // The thread hands the clipboard to the manager first (bounded by HANDOFF_TIMEOUT).
            let _ = worker.send(Command::Shutdown);
            if worker.exited.recv_timeout(HANDOFF_TIMEOUT + Duration::from_millis(500)).is_ok()
                && let Some(thread) = worker.thread.take()
            {
                let _ = thread.join();
            }
        }
    }
}

fn closed() -> TransferError {
    TransferError::Display("the X11 transfer thread has stopped".into())
}

/// Releases the implicit grab winit's connection holds from the press (an XI2 grab, since
/// winit selects XI2 button events), so the transfer thread can grab the pointer.
fn release_press_grab(display: NonNull<c_void>) -> Result<(), TransferError> {
    let lib = x11_dl::xlib_xcb::Xlib_xcb::open().map_err(|e| TransferError::Display(e.to_string()))?;
    // SAFETY: winit's display is open for the window's lifetime; its XCB connection is borrowed
    // (not disconnected on drop) and used on winit's own thread, between its events.
    let conn = unsafe {
        let raw = (lib.XGetXCBConnection)(display.as_ptr().cast());
        XCBConnection::from_raw_xcb_connection(raw, false)
    }
    .map_err(|e| TransferError::Display(e.to_string()))?;
    let x = |e: ReplyError| TransferError::Display(e.to_string());
    if let Ok(pointer) = conn.xinput_xi_get_client_pointer(NONE).map_err(ReplyError::from).and_then(|c| c.reply()) {
        conn.xinput_xi_ungrab_device(CURRENT_TIME, pointer.deviceid).map_err(|e| x(e.into()))?;
    }
    conn.ungrab_pointer(CURRENT_TIME).map_err(|e| x(e.into()))?;
    // A round trip: the server has released the grab before the transfer thread asks for one.
    conn.get_input_focus().map_err(ReplyError::from).and_then(|c| c.reply()).map_err(x)?;
    Ok(())
}

enum Command {
    Read(ReadDone),
    Write(Offer, WriteDone),
    Drag { offer: Offer, done: DragDone, started: mpsc::Sender<Result<(), TransferError>> },
    Shutdown,
}

impl Command {
    /// Reports `err` to whoever waits on this command (a drag's `done` is dropped unrun).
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

struct Worker {
    commands: mpsc::Sender<Command>,
    wake: OwnedFd,
    exited: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(display: NonNull<c_void>, exclude: Window) -> Result<Worker, TransferError> {
        let name = display_name(display)?;
        let (conn, screen) = XCBConnection::connect(Some(&name)).map_err(|e| TransferError::Display(e.to_string()))?;
        let server = Server::new(conn, screen, exclude).map_err(|e| TransferError::Display(e.to_string()))?;
        let (commands, inbox) = mpsc::channel();
        let (exit_tx, exited) = mpsc::channel();
        let (wake_rx, wake) = pipe()?;
        let thread = std::thread::Builder::new()
            .name("lighter-x11-transfer".into())
            .spawn(move || {
                server.run(&inbox, &wake_rx);
                let _ = exit_tx.send(());
            })
            .map_err(|e| TransferError::Os(format!("cannot start the X11 transfer thread: {e}")))?;
        Ok(Worker { commands, wake, exited, thread: Some(thread) })
    }

    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn send(&self, command: Command) -> Result<(), Command> {
        self.commands.send(command).map_err(|e| e.0)?;
        fd::notify(&self.wake);
        Ok(())
    }
}

/// The display winit connected to (`XDisplayString`).
fn display_name(display: NonNull<c_void>) -> Result<CString, TransferError> {
    let xlib = x11_dl::xlib::Xlib::open().map_err(|e| TransferError::Display(e.to_string()))?;
    // SAFETY: winit's live display; the returned string belongs to it and is copied at once.
    let name = unsafe { (xlib.XDisplayString)(display.as_ptr().cast()) };
    if name.is_null() {
        return Err(TransferError::Display("the display has no name".into()));
    }
    // SAFETY: XDisplayString returns a NUL-terminated string.
    Ok(unsafe { CStr::from_ptr(name) }.to_owned())
}

/// A selection Lighter owns.
struct Owned {
    offer: Offer,
    targets: Vec<(Atom, Arc<[u8]>)>,
    time: Timestamp,
}

/// An INCR transfer to a requestor, one chunk per property deletion.
struct IncrSend {
    requestor: Window,
    property: Atom,
    kind: Atom,
    data: Arc<[u8]>,
    offset: usize,
    deadline: Instant,
}

/// A clipboard read in progress.
struct Read {
    done: ReadDone,
    /// The owner's usable types, best first (`None` while TARGETS is pending).
    candidates: Option<Vec<(Atom, String)>>,
    /// The candidate being fetched.
    next: usize,
    /// Chunks of an INCR transfer.
    incr: Option<Vec<u8>>,
    deadline: Instant,
}

#[derive(Clone, Copy)]
struct DropTarget {
    window: Window,
    /// Where messages go: the window itself or its XdndProxy.
    proxy: Window,
    version: u32,
    accepted: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Dragging,
    /// Released while a status was pending: decide when it arrives.
    Releasing(Instant),
    /// XdndDrop sent: waiting for XdndFinished.
    Dropped(Instant),
}

struct Drag {
    done: Option<DragDone>,
    target: Option<DropTarget>,
    /// An XdndPosition awaits its XdndStatus.
    waiting: bool,
    position: (i16, i16),
    time: Timestamp,
    sent: Option<(i16, i16)>,
    phase: Phase,
    /// The target fetched the data.
    served: bool,
    cursor: u32,
}

#[derive(Clone, Copy)]
struct Cursors {
    copy: u32,
    refuse: u32,
}

struct Server {
    conn: XCBConnection,
    screen: usize,
    root: Window,
    /// Ours: an unmapped input-only window that owns selections and receives XDND replies.
    window: Window,
    atoms: Atoms,
    names: HashMap<&'static str, Atom>,
    exclude: Window,
    /// The largest property written in one piece; larger data goes by INCR.
    chunk: usize,
    clipboard: Option<Owned>,
    xdnd: Option<Owned>,
    drag: Option<Drag>,
    sends: Vec<IncrSend>,
    read: Option<Read>,
    queued_reads: VecDeque<ReadDone>,
    backlog: VecDeque<Event>,
    cursors: Option<Cursors>,
    escape: Option<Vec<u8>>,
    handed_off: bool,
}

type XResult<T> = Result<T, ReplyOrIdError>;

fn x_error(err: ReplyOrIdError) -> TransferError {
    TransferError::Display(err.to_string())
}

/// The first CARD32 of a property, if it is one.
fn first32(reply: &x11rb::protocol::xproto::GetPropertyReply) -> Option<u32> {
    reply.value32().and_then(|mut v| v.next())
}

impl Server {
    fn new(conn: XCBConnection, screen: usize, exclude: Window) -> XResult<Server> {
        let atoms = Atoms::new(&conn)?.reply()?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1).event_mask(EventMask::PROPERTY_CHANGE),
        )?;
        conn.flush()?;
        // Writes stay well inside one request; ICCCM's INCR covers the rest.
        let chunk = (conn.maximum_request_bytes() / 2).clamp(4096, 4 << 20);
        Ok(Server {
            conn,
            screen,
            root,
            window,
            atoms,
            names: HashMap::new(),
            exclude,
            chunk,
            clipboard: None,
            xdnd: None,
            drag: None,
            sends: Vec::new(),
            read: None,
            queued_reads: VecDeque::new(),
            backlog: VecDeque::new(),
            cursors: None,
            escape: None,
            handed_off: false,
        })
    }

    fn run(mut self, inbox: &mpsc::Receiver<Command>, wake: &OwnedFd) {
        loop {
            loop {
                match inbox.try_recv() {
                    Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => {
                        self.shutdown();
                        return;
                    }
                    Ok(command) => self.command(command),
                    Err(TryRecvError::Empty) => break,
                }
            }
            self.expire(Instant::now());
            // Requests (expiry's and the handlers') and flushing can read events into XCB's
            // queue, where waiting on the socket would not see them: handle events until a
            // flush leaves none behind.
            loop {
                let pending = self.pump().and_then(|()| {
                    self.conn.flush()?;
                    self.conn.poll_for_event()
                });
                match pending {
                    Ok(Some(event)) => self.backlog.push_back(event),
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(%err, "lost the X11 connection used for drag and drop and the clipboard");
                        self.abandon(&err.to_string());
                        return;
                    }
                }
            }
            let ready = wait(&[self.conn.as_raw_fd(), wake.as_raw_fd()], self.next_deadline());
            if ready.get(1) == Some(&true) {
                drain(wake);
            }
        }
    }

    /// Handles queued and newly read events until none are left.
    fn pump(&mut self) -> Result<(), x11rb::errors::ConnectionError> {
        loop {
            let event = match self.backlog.pop_front() {
                Some(e) => e,
                None => match self.conn.poll_for_event()? {
                    Some(e) => e,
                    None => return Ok(()),
                },
            };
            match self.event(event) {
                Ok(()) => {}
                Err(ReplyOrIdError::ConnectionError(err)) => return Err(err),
                Err(err) => tracing::debug!(%err, "X11 transfer request failed"),
            }
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Read(done) => {
                if self.read.is_some() {
                    self.queued_reads.push_back(done);
                } else {
                    self.start_read(done);
                }
            }
            Command::Write(offer, done) => done(self.write(offer).map_err(x_error)),
            Command::Drag { offer, done, started } => {
                if self.drag.is_some() {
                    let _ = started.send(Err(TransferError::Busy));
                    return;
                }
                let result = self.start_drag(offer, done).map_err(x_error).and_then(|r| r);
                let _ = started.send(result);
            }
            Command::Shutdown => {}
        }
    }

    fn event(&mut self, event: Event) -> XResult<()> {
        match event {
            Event::SelectionRequest(e) => self.serve(e),
            Event::SelectionClear(e) => {
                if e.selection == self.atoms.CLIPBOARD {
                    self.clipboard = None;
                } else if e.selection == self.atoms.XdndSelection {
                    self.xdnd = None;
                }
                Ok(())
            }
            Event::SelectionNotify(e) if e.requestor == self.window => self.read_notify(e),
            Event::PropertyNotify(e) => self.property(e),
            Event::ClientMessage(e) if e.format == 32 => {
                let data = e.data.as_data32();
                if e.type_ == self.atoms.XdndStatus {
                    self.status(data)
                } else if e.type_ == self.atoms.XdndFinished {
                    self.finished(data);
                    Ok(())
                } else {
                    Ok(())
                }
            }
            Event::MotionNotify(e) => self.motion(e.root_x, e.root_y, e.time),
            Event::ButtonRelease(e) => self.button_release(e),
            Event::KeyPress(e) => self.key(e.detail),
            Event::Error(err) => {
                tracing::debug!(?err, "X11 transfer error");
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        let now = Instant::now();
        let read = self.read.as_ref().map(|r| r.deadline);
        let sends = self.sends.iter().map(|s| s.deadline).min();
        let drag = self.drag.as_ref().and_then(|d| match d.phase {
            Phase::Dragging => None,
            Phase::Releasing(t) | Phase::Dropped(t) => Some(t),
        });
        [read, sends, drag].into_iter().flatten().min().map(|t| t.saturating_duration_since(now))
    }

    fn expire(&mut self, now: Instant) {
        if self.read.as_ref().is_some_and(|r| r.deadline <= now) {
            self.finish_read(Err(TransferError::Timeout));
        }
        self.sends.retain(|s| s.deadline > now);
        match self.drag.as_ref().map(|d| (d.phase, d.served)) {
            Some((Phase::Releasing(t), _)) if t <= now => {
                if let Some(target) = self.drag.as_mut().and_then(|d| d.target.as_mut()) {
                    target.accepted = false;
                }
                let _ = self.release_now();
            }
            Some((Phase::Dropped(t), served)) if t <= now => {
                self.finish_drag(if served { DragOutcome::Copied } else { DragOutcome::Cancelled });
            }
            _ => {}
        }
    }

    /// Fails whatever waits when the connection is gone.
    fn abandon(&mut self, why: &str) {
        let err = || TransferError::Display(format!("the X11 connection closed: {why}"));
        if let Some(read) = self.read.take() {
            (read.done)(Err(err()));
        }
        for done in self.queued_reads.drain(..) {
            done(Err(err()));
        }
        if let Some(done) = self.drag.take().and_then(|mut d| d.done.take()) {
            done(DragOutcome::Cancelled);
        }
    }

    fn shutdown(&mut self) {
        if let Some(read) = self.read.take() {
            (read.done)(Err(TransferError::Display("the window closed".into())));
        }
        for done in self.queued_reads.drain(..) {
            done(Err(TransferError::Display("the window closed".into())));
        }
        if self.drag.is_some() {
            let _ = self.conn.ungrab_pointer(CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
            self.finish_drag(DragOutcome::Cancelled);
        }
        if self.clipboard.is_some()
            && let Err(err) = self.hand_off()
        {
            tracing::debug!(%err, "clipboard manager handoff failed");
        }
        let _ = self.conn.flush();
    }

    /// Asks the clipboard manager (if one runs) to take a copy of what Lighter owns.
    fn hand_off(&mut self) -> XResult<()> {
        let a = self.atoms;
        if self.conn.get_selection_owner(a.CLIPBOARD)?.reply()?.owner != self.window
            || self.conn.get_selection_owner(a.CLIPBOARD_MANAGER)?.reply()?.owner == NONE
        {
            return Ok(());
        }
        let targets: Vec<Atom> =
            self.clipboard.as_ref().map(|o| o.targets.iter().map(|t| t.0).collect()).unwrap_or_default();
        self.conn.change_property32(PropMode::REPLACE, self.window, a.LIGHTER_SAVE, AtomEnum::ATOM, &targets)?;
        self.conn.convert_selection(self.window, a.CLIPBOARD_MANAGER, a.SAVE_TARGETS, a.LIGHTER_SAVE, CURRENT_TIME)?;
        self.conn.flush()?;
        let deadline = Instant::now() + HANDOFF_TIMEOUT;
        while !self.handed_off {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // Flush before polling: a flush can read events into XCB's queue.
            self.conn.flush()?;
            match self.conn.poll_for_event()? {
                Some(event) => self.event(event)?,
                None => {
                    wait(&[self.conn.as_raw_fd()], Some(deadline - now));
                }
            }
        }
        Ok(())
    }

    fn atom(&mut self, name: &'static str) -> XResult<Atom> {
        if let Some(&atom) = self.names.get(name) {
            return Ok(atom);
        }
        let atom = self.conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
        self.names.insert(name, atom);
        Ok(atom)
    }

    /// ICCCM selection ownership needs a server timestamp. Appending an empty property
    /// produces a `PropertyNotify` event with the current server time.
    fn server_time(&mut self) -> XResult<Timestamp> {
        let (window, prop) = (self.window, self.atoms.LIGHTER_TIME);
        self.conn.change_property8(PropMode::APPEND, window, prop, AtomEnum::STRING, &[])?;
        self.conn.flush()?;
        let deadline = Instant::now() + STEP_TIMEOUT;
        loop {
            match self.conn.poll_for_event()? {
                Some(Event::PropertyNotify(e)) if e.window == window && e.atom == prop => return Ok(e.time),
                Some(other) => self.backlog.push_back(other),
                None => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(CURRENT_TIME);
                    }
                    wait(&[self.conn.as_raw_fd()], Some(deadline - now));
                }
            }
        }
    }

    /// Takes ownership of `selection` for `offer`.
    fn own(&mut self, selection: Atom, offer: Offer) -> XResult<Option<Owned>> {
        let mut targets = Vec::new();
        for kind in offer.types() {
            let data = offer.get(kind).cloned().unwrap_or_else(|| Arc::from(&[][..]));
            targets.push((self.atom(kind)?, data));
        }
        let time = self.server_time()?;
        self.conn.set_selection_owner(self.window, selection, time)?;
        let owner = self.conn.get_selection_owner(selection)?.reply()?.owner;
        Ok((owner == self.window).then_some(Owned { offer, targets, time }))
    }

    fn write(&mut self, offer: Offer) -> XResult<()> {
        let clipboard = self.atoms.CLIPBOARD;
        match self.own(clipboard, offer)? {
            Some(owned) => {
                self.clipboard = Some(owned);
                Ok(())
            }
            None => Err(ReplyOrIdError::ConnectionError(x11rb::errors::ConnectionError::UnknownError)),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Serving our selections

    fn serve(&mut self, e: SelectionRequestEvent) -> XResult<()> {
        let property = if e.property == NONE { e.target } else { e.property };
        let owned = if e.selection == self.atoms.CLIPBOARD {
            self.clipboard.as_ref()
        } else if e.selection == self.atoms.XdndSelection {
            self.xdnd.as_ref()
        } else {
            None
        };
        let owned = owned.map(|o| (o.targets.clone(), o.time));
        let converted = match owned {
            Some((targets, time)) => self.convert(&targets, time, e.requestor, e.target, property)?,
            None => false,
        };
        if converted
            && e.selection == self.atoms.XdndSelection
            && let Some(drag) = &mut self.drag
        {
            drag.served = true;
        }
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property: if converted { property } else { NONE },
        };
        self.conn.send_event(false, e.requestor, EventMask::NO_EVENT, notify)?;
        Ok(())
    }

    fn convert(
        &mut self,
        targets: &[(Atom, Arc<[u8]>)],
        time: Timestamp,
        requestor: Window,
        target: Atom,
        property: Atom,
    ) -> XResult<bool> {
        let a = self.atoms;
        if target == a.TARGETS {
            let mut list = vec![a.TARGETS, a.TIMESTAMP, a.MULTIPLE];
            list.extend(targets.iter().map(|t| t.0));
            self.conn.change_property32(PropMode::REPLACE, requestor, property, AtomEnum::ATOM, &list)?;
            return Ok(true);
        }
        if target == a.TIMESTAMP {
            self.conn.change_property32(PropMode::REPLACE, requestor, property, AtomEnum::INTEGER, &[time])?;
            return Ok(true);
        }
        if target == a.MULTIPLE {
            let reply =
                self.conn.get_property(false, requestor, property, AtomEnum::ANY, 0, READ_CHUNK_LONGS)?.reply()?;
            let mut pairs: Vec<u32> = reply.value32().map(Iterator::collect).unwrap_or_default();
            for pair in pairs.chunks_exact_mut(2) {
                if pair[0] == a.MULTIPLE || !self.convert(targets, time, requestor, pair[0], pair[1])? {
                    pair[1] = NONE;
                }
            }
            self.conn.change_property32(PropMode::REPLACE, requestor, property, a.ATOM_PAIR, &pairs)?;
            return Ok(true);
        }
        let Some(data) = targets.iter().find(|t| t.0 == target).map(|t| t.1.clone()) else { return Ok(false) };
        if data.len() <= self.chunk {
            self.conn.change_property8(PropMode::REPLACE, requestor, property, target, &data)?;
            return Ok(true);
        }
        // INCR: announce the size, then a chunk each time the requestor deletes the property.
        let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        self.conn.change_window_attributes(requestor, &mask)?;
        let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
        self.conn.change_property32(PropMode::REPLACE, requestor, property, a.INCR, &[size])?;
        self.sends.retain(|s| !(s.requestor == requestor && s.property == property));
        let deadline = Instant::now() + STEP_TIMEOUT;
        self.sends.push(IncrSend { requestor, property, kind: target, data, offset: 0, deadline });
        Ok(true)
    }

    fn property(&mut self, e: PropertyNotifyEvent) -> XResult<()> {
        if e.state == Property::DELETE {
            let Some(i) = self.sends.iter().position(|s| s.requestor == e.window && s.property == e.atom) else {
                return Ok(());
            };
            let send = &mut self.sends[i];
            let end = (send.offset + self.chunk).min(send.data.len());
            let piece = &send.data[send.offset..end];
            self.conn.change_property8(PropMode::REPLACE, send.requestor, send.property, send.kind, piece)?;
            let last = piece.is_empty();
            send.offset = end;
            send.deadline = Instant::now() + STEP_TIMEOUT;
            if last {
                let send = self.sends.remove(i);
                if send.requestor != self.window {
                    let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
                    self.conn.change_window_attributes(send.requestor, &mask)?;
                }
            }
        } else if e.window == self.window && e.atom == self.atoms.LIGHTER_SELECTION {
            self.read_chunk()?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Reading the clipboard

    fn start_read(&mut self, done: ReadDone) {
        // Our own selection is read without a conversion, once the server confirms we still
        // own it (another client may have taken it just now: its SelectionClear can still be on
        // the way).
        if self.clipboard.is_some() {
            let owner = self.conn.get_selection_owner(self.atoms.CLIPBOARD).map_err(ReplyError::from);
            match owner.and_then(|cookie| cookie.reply()) {
                Ok(reply) if reply.owner == self.window => {
                    let content = self.clipboard.as_ref().and_then(|owned| owned.offer.content());
                    return done(Ok(content));
                }
                Ok(_) => self.clipboard = None,
                Err(err) => return done(Err(TransferError::Display(err.to_string()))),
            }
        }
        let a = self.atoms;
        match self.conn.convert_selection(self.window, a.CLIPBOARD, a.TARGETS, a.LIGHTER_SELECTION, CURRENT_TIME) {
            Ok(_) => {
                let deadline = Instant::now() + STEP_TIMEOUT;
                self.read = Some(Read { done, candidates: None, next: 0, incr: None, deadline });
            }
            Err(err) => done(Err(TransferError::Display(err.to_string()))),
        }
    }

    fn finish_read(&mut self, result: Result<Option<ClipboardContent>, TransferError>) {
        if let Some(read) = self.read.take() {
            (read.done)(result);
        }
        if let Some(next) = self.queued_reads.pop_front() {
            self.start_read(next);
        }
    }

    /// The whole property, deleted once read (`None` when it exceeds the clipboard limit).
    fn take_property(&self, window: Window, property: Atom) -> XResult<Option<(Atom, Vec<u8>)>> {
        let (mut data, mut offset) = (Vec::new(), 0u32);
        loop {
            let reply =
                self.conn.get_property(true, window, property, AtomEnum::ANY, offset, READ_CHUNK_LONGS)?.reply()?;
            if data.len() + reply.value.len() > MAX_CLIPBOARD_BYTES {
                self.conn.delete_property(window, property)?;
                return Ok(None);
            }
            offset += (reply.value.len() / 4) as u32;
            data.extend_from_slice(&reply.value);
            if reply.bytes_after == 0 {
                return Ok(Some((reply.type_, data)));
            }
        }
    }

    /// Every type a read can use, interned once.
    fn known_types(&mut self) -> XResult<Vec<(Atom, &'static str)>> {
        const KNOWN: [&str; 14] = [
            mime::URI_LIST,
            mime::GNOME_COPIED_FILES,
            "image/png",
            "image/jpeg",
            "image/jpg",
            "image/webp",
            "image/gif",
            "image/avif",
            "image/jxl",
            "image/heic",
            "image/tiff",
            "image/bmp",
            "image/x-bmp",
            "image/x-MS-bmp",
        ];
        KNOWN.iter().chain(mime::TEXT_TYPES).map(|&name| Ok((self.atom(name)?, name))).collect()
    }

    fn read_notify(&mut self, e: SelectionNotifyEvent) -> XResult<()> {
        if e.selection == self.atoms.CLIPBOARD_MANAGER {
            self.handed_off = true;
            return Ok(());
        }
        if e.selection != self.atoms.CLIPBOARD {
            return Ok(());
        }
        let Some(read) = &mut self.read else {
            // An answer to a read that timed out.
            if e.property != NONE {
                self.conn.delete_property(self.window, e.property)?;
            }
            return Ok(());
        };
        read.deadline = Instant::now() + STEP_TIMEOUT;
        if read.candidates.is_none() {
            let offered: Vec<Atom> = if e.property == NONE {
                Vec::new()
            } else {
                let reply = self.conn.get_property(true, self.window, e.property, AtomEnum::ANY, 0, 4096)?.reply()?;
                reply.value32().map(Iterator::collect).unwrap_or_default()
            };
            let known = self.known_types()?;
            // An owner without TARGETS (very old clients) is asked for every known type.
            let present: Vec<String> = known
                .iter()
                .filter(|(atom, _)| offered.is_empty() || offered.contains(atom))
                .map(|(_, name)| (*name).to_owned())
                .collect();
            let candidates: Vec<(Atom, String)> = mime::read_order(&present)
                .into_iter()
                .filter_map(|name| known.iter().find(|(_, n)| *n == name).map(|(atom, _)| (*atom, name)))
                .collect();
            if e.property == NONE && self.conn.get_selection_owner(self.atoms.CLIPBOARD)?.reply()?.owner == NONE {
                self.finish_read(Ok(None));
                return Ok(());
            }
            if let Some(read) = &mut self.read {
                read.candidates = Some(candidates);
                read.next = 0;
            }
            return self.request_candidate();
        }
        if e.property == NONE {
            return self.next_candidate();
        }
        let Some((kind, data)) = self.take_property(self.window, e.property)? else {
            self.finish_read(Err(TransferError::TooLarge));
            return Ok(());
        };
        if kind == self.atoms.INCR {
            if let Some(read) = &mut self.read {
                read.incr = Some(Vec::new());
            }
            return Ok(());
        }
        self.received(data)
    }

    fn read_chunk(&mut self) -> XResult<()> {
        if self.read.as_ref().is_none_or(|r| r.incr.is_none()) {
            return Ok(());
        }
        let Some((_, piece)) = self.take_property(self.window, self.atoms.LIGHTER_SELECTION)? else {
            self.finish_read(Err(TransferError::TooLarge));
            return Ok(());
        };
        let Some(read) = &mut self.read else { return Ok(()) };
        read.deadline = Instant::now() + STEP_TIMEOUT;
        let Some(buffer) = &mut read.incr else { return Ok(()) };
        if !piece.is_empty() {
            if buffer.len() + piece.len() > MAX_CLIPBOARD_BYTES {
                self.finish_read(Err(TransferError::TooLarge));
                return Ok(());
            }
            buffer.extend_from_slice(&piece);
            return Ok(());
        }
        let data = std::mem::take(buffer);
        read.incr = None;
        self.received(data)
    }

    /// The current candidate's data arrived.
    fn received(&mut self, data: Vec<u8>) -> XResult<()> {
        let name = self.read.as_ref().and_then(|r| r.candidates.as_ref()?.get(r.next)).map(|c| c.1.clone());
        match name.and_then(|name| mime::parse(&name, data)) {
            Some(content) => {
                self.finish_read(Ok(Some(content)));
                Ok(())
            }
            None => self.next_candidate(),
        }
    }

    fn next_candidate(&mut self) -> XResult<()> {
        if let Some(read) = &mut self.read {
            read.next += 1;
        }
        self.request_candidate()
    }

    fn request_candidate(&mut self) -> XResult<()> {
        let Some(read) = &self.read else { return Ok(()) };
        match read.candidates.as_ref().and_then(|c| c.get(read.next)) {
            Some(&(atom, _)) => {
                let a = self.atoms;
                self.conn.convert_selection(self.window, a.CLIPBOARD, atom, a.LIGHTER_SELECTION, CURRENT_TIME)?;
            }
            None => self.finish_read(Ok(None)),
        }
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // XDND source

    fn cursors(&mut self) -> Cursors {
        if let Some(cursors) = self.cursors {
            return cursors;
        }
        let handle = resource_manager::new_from_default(&self.conn)
            .ok()
            .and_then(|db| cursor::Handle::new(&self.conn, self.screen, &db).ok()?.reply().ok());
        let load = |names: &[&str], glyph: u16| {
            let themed = handle
                .as_ref()
                .and_then(|h| names.iter().find_map(|n| h.load_cursor(&self.conn, n).ok().filter(|&c| c != NONE)));
            themed.or_else(|| self.core_cursor(glyph).ok()).unwrap_or(NONE)
        };
        let cursors = Cursors {
            copy: load(&["dnd-copy", "copy"], XC_LEFT_PTR),
            refuse: load(&["dnd-no-drop", "no-drop", "not-allowed", "dnd-none"], XC_X_CURSOR),
        };
        self.cursors = Some(cursors);
        cursors
    }

    fn core_cursor(&self, glyph: u16) -> XResult<u32> {
        let font = self.conn.generate_id()?;
        self.conn.open_font(font, b"cursor")?;
        let cursor = self.conn.generate_id()?;
        self.conn.create_glyph_cursor(cursor, font, font, glyph, glyph + 1, 0, 0, 0, 0xffff, 0xffff, 0xffff)?;
        self.conn.close_font(font)?;
        Ok(cursor)
    }

    fn escape_codes(&mut self) -> XResult<Vec<u8>> {
        if let Some(codes) = &self.escape {
            return Ok(codes.clone());
        }
        let (min, max) = (self.conn.setup().min_keycode, self.conn.setup().max_keycode);
        let reply = self.conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = usize::from(reply.keysyms_per_keycode.max(1));
        let codes: Vec<u8> = reply
            .keysyms
            .chunks(per)
            .enumerate()
            .filter(|(_, syms)| syms.contains(&XK_ESCAPE))
            .map(|(i, _)| min.saturating_add(i as u8))
            .collect();
        self.escape = Some(codes.clone());
        Ok(codes)
    }

    /// Owns XdndSelection, grabs the pointer (and the keyboard, for Escape) and starts sending
    /// positions. `Ok(Err(_))` when the pointer cannot be grabbed.
    fn start_drag(&mut self, offer: Offer, done: DragDone) -> XResult<Result<(), TransferError>> {
        let selection = self.atoms.XdndSelection;
        let Some(owned) = self.own(selection, offer)? else {
            return Ok(Err(TransferError::Display("another client holds the drag selection".into())));
        };
        let time = owned.time;
        self.xdnd = Some(owned);
        let cursors = self.cursors();
        self.escape_codes()?;
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let mut tries = 0;
        loop {
            let status = self
                .conn
                .grab_pointer(
                    false,
                    self.root,
                    mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    NONE,
                    cursors.refuse,
                    CURRENT_TIME,
                )?
                .reply()?
                .status;
            if status == GrabStatus::SUCCESS {
                break;
            }
            // winit's grab may still be on its way out; anything else is final.
            if status != GrabStatus::ALREADY_GRABBED || tries >= 50 {
                self.release_xdnd_selection();
                return Ok(Err(TransferError::Display(format!("cannot grab the pointer ({status:?})"))));
            }
            tries += 1;
            std::thread::sleep(Duration::from_millis(4));
        }
        let _ = self.conn.grab_keyboard(false, self.root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?.reply();
        let pointer = self.conn.query_pointer(self.root)?.reply()?;
        self.drag = Some(Drag {
            done: Some(done),
            target: None,
            waiting: false,
            position: (pointer.root_x, pointer.root_y),
            time,
            sent: None,
            phase: Phase::Dragging,
            served: false,
            cursor: cursors.refuse,
        });
        let buttons = u16::from(KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3);
        if u16::from(pointer.mask) & buttons == 0 {
            // Released before the grab took: drop where the pointer is.
            self.send_position()?;
            self.released()?;
        } else {
            self.send_position()?;
        }
        Ok(Ok(()))
    }

    fn release_xdnd_selection(&mut self) {
        if let Some(owned) = self.xdnd.take() {
            // With our own ownership time, this cannot clear a newer owner's selection.
            let _ = self.conn.set_selection_owner(NONE, self.atoms.XdndSelection, owned.time);
        }
    }

    /// The XDND-aware window under (`x`, `y`): the deepest window holding `XdndAware` (directly
    /// or through its proxy), unless that is the app itself.
    fn find_target(&self, x: i16, y: i16) -> XResult<Option<DropTarget>> {
        let mut parent = self.root;
        for _ in 0..64 {
            let child = match self.conn.translate_coordinates(self.root, parent, x, y)?.reply() {
                Ok(reply) => reply.child,
                Err(ReplyError::X11Error(_)) => return Ok(None),
                Err(err) => return Err(err.into()),
            };
            if child == NONE || child == self.exclude {
                return Ok(None);
            }
            if let Some((proxy, version)) = self.xdnd_aware(child)? {
                return Ok(Some(DropTarget { window: child, proxy, version, accepted: false }));
            }
            parent = child;
        }
        Ok(None)
    }

    /// `(proxy, version)` when `window` takes XDND drops (windows that vanish do not).
    fn xdnd_aware(&self, window: Window) -> XResult<Option<(Window, u32)>> {
        let a = self.atoms;
        let property = |w: Window, name: Atom, kind: AtomEnum| -> XResult<Option<u32>> {
            match self.conn.get_property(false, w, name, kind, 0, 1)?.reply() {
                Ok(reply) => Ok(first32(&reply)),
                Err(ReplyError::X11Error(_)) => Ok(None),
                Err(err) => Err(err.into()),
            }
        };
        // A proxy counts only when it names itself (XDND "proxy windows").
        let proxy = match property(window, a.XdndProxy, AtomEnum::WINDOW)?.filter(|&p| p != NONE) {
            Some(p) if property(p, a.XdndProxy, AtomEnum::WINDOW)? == Some(p) => p,
            _ => window,
        };
        let version = property(proxy, a.XdndAware, AtomEnum::ATOM)?;
        Ok(version.filter(|&v| v >= 3).map(|v| (proxy, v.min(XDND_VERSION))))
    }

    fn send_xdnd(&self, target: &DropTarget, kind: Atom, data: [u32; 5]) -> XResult<()> {
        let event = ClientMessageEvent::new(32, target.window, kind, data);
        self.conn.send_event(false, target.proxy, EventMask::NO_EVENT, event)?;
        Ok(())
    }

    fn set_cursor(&mut self, accepted: bool) -> XResult<()> {
        let cursors = self.cursors();
        let want = if accepted { cursors.copy } else { cursors.refuse };
        if let Some(drag) = &mut self.drag
            && drag.cursor != want
        {
            drag.cursor = want;
            let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
            self.conn.change_active_pointer_grab(want, CURRENT_TIME, mask)?;
        }
        Ok(())
    }

    fn motion(&mut self, x: i16, y: i16, time: Timestamp) -> XResult<()> {
        let Some(drag) = &mut self.drag else { return Ok(()) };
        if drag.phase != Phase::Dragging {
            return Ok(());
        }
        drag.position = (x, y);
        drag.time = time;
        if drag.waiting {
            // Sent once the pending status arrives (XDND: one position in flight).
            return Ok(());
        }
        self.send_position()
    }

    /// Sends the latest position to the window under it, entering and leaving targets.
    fn send_position(&mut self) -> XResult<()> {
        let Some(drag) = &self.drag else { return Ok(()) };
        let ((x, y), time, current) = (drag.position, drag.time, drag.target);
        let found = self.find_target(x, y)?;
        let a = self.atoms;
        if found.map(|t| t.window) != current.map(|t| t.window) {
            if let Some(old) = current {
                self.send_xdnd(&old, a.XdndLeave, [self.window, 0, 0, 0, 0])?;
            }
            if let Some(new) = &found {
                let uri_list = self.atom(mime::URI_LIST)?;
                let version = new.version.min(XDND_VERSION);
                self.send_xdnd(new, a.XdndEnter, [self.window, version << 24, uri_list, NONE, NONE])?;
            }
            if let Some(drag) = &mut self.drag {
                drag.target = found;
            }
            self.set_cursor(false)?;
        }
        let Some(drag) = &mut self.drag else { return Ok(()) };
        if let Some(target) = drag.target {
            let packed = (u32::from(x as u16) << 16) | u32::from(y as u16);
            drag.waiting = true;
            drag.sent = Some((x, y));
            self.send_xdnd(&target, a.XdndPosition, [self.window, 0, packed, time, a.XdndActionCopy])?;
        }
        Ok(())
    }

    fn status(&mut self, data: [u32; 5]) -> XResult<()> {
        let Some(drag) = &mut self.drag else { return Ok(()) };
        let Some(target) = &mut drag.target else { return Ok(()) };
        if data[0] != target.window || !drag.waiting {
            return Ok(());
        }
        target.accepted = data[1] & 1 != 0 && data[4] != NONE;
        let accepted = target.accepted;
        drag.waiting = false;
        let (phase, moved) = (drag.phase, drag.sent != Some(drag.position));
        self.set_cursor(accepted)?;
        match phase {
            Phase::Releasing(_) if moved => self.send_position(),
            Phase::Releasing(_) => self.release_now(),
            Phase::Dragging if moved => self.send_position(),
            _ => Ok(()),
        }
    }

    fn button_release(&mut self, e: ButtonReleaseEvent) -> XResult<()> {
        let Some(drag) = &mut self.drag else { return Ok(()) };
        if drag.phase != Phase::Dragging {
            return Ok(());
        }
        let buttons = u16::from(
            KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3 | KeyButMask::BUTTON4 | KeyButMask::BUTTON5,
        );
        let this = 1u16.checked_shl(7 + u32::from(e.detail)).unwrap_or(0);
        if u16::from(e.state) & buttons & !this & !u16::from(KeyButMask::BUTTON4 | KeyButMask::BUTTON5) != 0 {
            return Ok(());
        }
        if matches!(e.detail, 4..=7) {
            // Wheel clicks do not end the drag.
            return Ok(());
        }
        drag.position = (e.root_x, e.root_y);
        drag.time = e.time;
        self.released()
    }

    /// The last button went up: drop once the target has answered for this position.
    fn released(&mut self) -> XResult<()> {
        let Some(drag) = &self.drag else { return Ok(()) };
        if !drag.waiting && drag.sent != Some(drag.position) {
            self.send_position()?;
        }
        let Some(drag) = &mut self.drag else { return Ok(()) };
        if drag.waiting {
            drag.phase = Phase::Releasing(Instant::now() + STATUS_TIMEOUT);
            Ok(())
        } else {
            self.release_now()
        }
    }

    fn release_now(&mut self) -> XResult<()> {
        self.conn.ungrab_pointer(CURRENT_TIME)?;
        self.conn.ungrab_keyboard(CURRENT_TIME)?;
        let Some(drag) = &mut self.drag else { return Ok(()) };
        let (target, time) = (drag.target, drag.time);
        let a = self.atoms;
        match target {
            Some(t) if t.accepted => {
                drag.phase = Phase::Dropped(Instant::now() + FINISH_TIMEOUT);
                self.send_xdnd(&t, a.XdndDrop, [self.window, 0, time, 0, 0])?;
            }
            other => {
                if let Some(t) = other {
                    self.send_xdnd(&t, a.XdndLeave, [self.window, 0, 0, 0, 0])?;
                }
                self.finish_drag(DragOutcome::Cancelled);
            }
        }
        Ok(())
    }

    fn finished(&mut self, data: [u32; 5]) {
        let Some(drag) = &self.drag else { return };
        let Some(target) = drag.target else { return };
        if data[0] != target.window || !matches!(drag.phase, Phase::Dropped(_)) {
            return;
        }
        let success = target.version < 5 || (data[1] & 1 != 0 && data[2] != NONE);
        self.finish_drag(if success { DragOutcome::Copied } else { DragOutcome::Cancelled });
    }

    fn key(&mut self, keycode: u8) -> XResult<()> {
        let escape = self.escape.as_ref().is_some_and(|codes| codes.contains(&keycode));
        let Some(drag) = &mut self.drag else { return Ok(()) };
        if !escape || matches!(drag.phase, Phase::Dropped(_)) {
            return Ok(());
        }
        if let Some(target) = drag.target.as_mut() {
            target.accepted = false;
        }
        self.release_now()
    }

    fn finish_drag(&mut self, outcome: DragOutcome) {
        let Some(mut drag) = self.drag.take() else { return };
        self.release_xdnd_selection();
        let _ = self.conn.flush();
        if let Some(done) = drag.done.take() {
            done(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    //! These tests need an X server of their own: they move its pointer with XTest and own its
    //! clipboard. `LIGHTER_TRANSFER_TEST_X11` names one (for example `:97` for
    //! `Xvfb :97 -screen 0 1280x720x24`); without it they return at once. A window manager is
    //! not needed (windows go exactly where they are put).

    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use x11_dl::xlib::{self, Xlib};
    use x11rb::protocol::xproto::{
        BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;

    use super::super::{ClipboardImage, ImageFormat, TestFiles, dib, uri};
    use super::*;

    /// One test at a time: they share the server's pointer and clipboard.
    static SERVER: Mutex<()> = Mutex::new(());

    fn server() -> Option<(String, std::sync::MutexGuard<'static, ()>)> {
        let Ok(name) = std::env::var("LIGHTER_TRANSFER_TEST_X11") else {
            eprintln!("LIGHTER_TRANSFER_TEST_X11 is not set: skipping an X11 transfer test");
            return None;
        };
        Some((name, SERVER.lock().unwrap_or_else(|e| e.into_inner())))
    }

    /// The app: an Xlib window like winit's, 400×400 at (`x`, 0), with button events selected.
    struct App {
        xlib: Xlib,
        display: *mut xlib::Display,
        window: xlib::Window,
    }

    impl App {
        fn new(name: &str, x: i32) -> App {
            let xlib = Xlib::open().unwrap();
            let name = CString::new(name).unwrap();
            // SAFETY: Xlib calls on a display this test opens and closes.
            unsafe {
                let display = (xlib.XOpenDisplay)(name.as_ptr());
                assert!(!display.is_null(), "cannot open the test display");
                let root = (xlib.XDefaultRootWindow)(display);
                let window = (xlib.XCreateSimpleWindow)(display, root, x, 0, 400, 400, 0, 0, 0);
                let mask = xlib::ButtonPressMask | xlib::ButtonReleaseMask | xlib::PointerMotionMask;
                (xlib.XSelectInput)(display, window, mask);
                (xlib.XMapWindow)(display, window);
                (xlib.XSync)(display, 0);
                App { xlib, display, window }
            }
        }

        fn transfer(&self) -> Transfer {
            Transfer::new(NonNull::new(self.display.cast()).unwrap(), self.window as Window)
        }
    }

    impl Drop for App {
        fn drop(&mut self) {
            // SAFETY: the window and display this test opened.
            unsafe {
                (self.xlib.XDestroyWindow)(self.display, self.window);
                (self.xlib.XCloseDisplay)(self.display);
            }
        }
    }

    /// The user's hand: XTest input.
    struct Hand {
        conn: XCBConnection,
        root: Window,
        escape: u8,
    }

    impl Hand {
        fn new(name: &str) -> Hand {
            let name = CString::new(name).unwrap();
            let (conn, screen) = XCBConnection::connect(Some(&name)).unwrap();
            let root = conn.setup().roots[screen].root;
            let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
            let map = conn.get_keyboard_mapping(min, max - min + 1).unwrap().reply().unwrap();
            let per = usize::from(map.keysyms_per_keycode);
            let escape = map.keysyms.chunks(per).position(|syms| syms.contains(&XK_ESCAPE)).unwrap() as u8 + min;
            Hand { conn, root, escape }
        }

        fn input(&self, kind: u8, detail: u8, x: i16, y: i16) {
            self.conn.xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x, y, 0).unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
        }

        fn move_to(&self, x: i16, y: i16) {
            self.input(MOTION_NOTIFY_EVENT, 0, x, y);
        }

        fn press(&self) {
            self.input(BUTTON_PRESS_EVENT, 1, 0, 0);
        }

        fn release(&self) {
            self.input(BUTTON_RELEASE_EVENT, 1, 0, 0);
        }

        fn escape(&self) {
            self.input(KEY_PRESS_EVENT, self.escape, 0, 0);
            self.input(KEY_RELEASE_EVENT, self.escape, 0, 0);
        }
    }

    /// What another client's XDND drop target saw.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Entered,
        Left,
        Dropped(Vec<PathBuf>),
        /// The source refused to convert the drag selection.
        Refused,
    }

    /// Another client's XDND 5 drop target, 400×400 at (`x`, 0), accepting copies of URI lists.
    struct DropTarget {
        seen: mpsc::Receiver<Seen>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl DropTarget {
        fn new(name: &str, x: i16) -> DropTarget {
            let name = CString::new(name).unwrap();
            let (conn, screen) = XCBConnection::connect(Some(&name)).unwrap();
            let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
            let uri_list = conn.intern_atom(false, mime::URI_LIST.as_bytes()).unwrap().reply().unwrap().atom;
            let root = conn.setup().roots[screen].root;
            let window = conn.generate_id().unwrap();
            let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
            conn.create_window(0, window, root, x, 0, 400, 400, 0, WindowClass::INPUT_OUTPUT, 0, &aux).unwrap();
            conn.change_property32(PropMode::REPLACE, window, atoms.XdndAware, AtomEnum::ATOM, &[5]).unwrap();
            conn.map_window(window).unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            let (tx, seen) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let halt = stop.clone();
            let thread = std::thread::spawn(move || {
                let reply = |to: Window, kind: Atom, data: [u32; 5]| {
                    let event = ClientMessageEvent::new(32, to, kind, data);
                    conn.send_event(false, to, EventMask::NO_EVENT, event).unwrap();
                    conn.flush().unwrap();
                };
                let mut source = NONE;
                while !halt.load(Ordering::Acquire) {
                    let Some(event) = conn.poll_for_event().unwrap() else {
                        wait(&[conn.as_raw_fd()], Some(Duration::from_millis(10)));
                        continue;
                    };
                    match event {
                        Event::ClientMessage(e) => {
                            let d = e.data.as_data32();
                            if e.type_ == atoms.XdndEnter {
                                tx.send(Seen::Entered).unwrap();
                            } else if e.type_ == atoms.XdndPosition {
                                reply(d[0], atoms.XdndStatus, [window, 1, 0, 0, atoms.XdndActionCopy]);
                            } else if e.type_ == atoms.XdndLeave {
                                tx.send(Seen::Left).unwrap();
                            } else if e.type_ == atoms.XdndDrop {
                                source = d[0];
                                let property = atoms.LIGHTER_SELECTION;
                                conn.convert_selection(window, atoms.XdndSelection, uri_list, property, d[2]).unwrap();
                                conn.flush().unwrap();
                            }
                        }
                        Event::SelectionNotify(e) if e.property == NONE => {
                            tx.send(Seen::Refused).unwrap();
                            reply(source, atoms.XdndFinished, [window, 0, NONE, 0, 0]);
                        }
                        Event::SelectionNotify(e) => {
                            let prop = conn.get_property(true, window, e.property, AtomEnum::ANY, 0, 1 << 20).unwrap();
                            let paths = uri::parse_uri_list(&prop.reply().unwrap().value);
                            tx.send(Seen::Dropped(paths)).unwrap();
                            reply(source, atoms.XdndFinished, [window, 1, atoms.XdndActionCopy, 0, 0]);
                        }
                        _ => {}
                    }
                }
            });
            DropTarget { seen, stop, thread: Some(thread) }
        }

        fn next(&self) -> Option<Seen> {
            self.seen.recv_timeout(Duration::from_secs(3)).ok()
        }

        fn nothing_more(&self) -> bool {
            self.seen.recv_timeout(Duration::from_millis(200)).is_err()
        }
    }

    impl Drop for DropTarget {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Starts a drag with the button held over the app and returns where `done` reports.
    fn start_drag(transfer: &mut Transfer, hand: &Hand, files: &[PathBuf]) -> mpsc::Receiver<DragOutcome> {
        hand.move_to(200, 200);
        hand.press();
        let (tx, rx) = mpsc::channel();
        transfer.drag_files(files, Box::new(move |outcome| tx.send(outcome).unwrap())).unwrap();
        rx
    }

    #[test]
    fn drags_files_to_an_xdnd_target_but_not_onto_itself() {
        let Some((name, _server)) = server() else { return };
        let temp = TestFiles::new("x11-drag");
        let files = &temp.paths;
        let app = App::new(&name, 0);
        let mut transfer = app.transfer();
        let hand = Hand::new(&name);
        let target = DropTarget::new(&name, 600);

        // Onto another client's window: a copy of the URI list, then XdndFinished.
        let done = start_drag(&mut transfer, &hand, files);
        hand.move_to(400, 200);
        hand.move_to(800, 200);
        assert_eq!(target.next(), Some(Seen::Entered));
        let released = Instant::now();
        hand.release();
        let outcome = done.recv_timeout(Duration::from_secs(5));
        let took = released.elapsed();
        // The target reports the drop before it finishes it.
        let seen: Vec<Seen> = target.seen.try_iter().collect();
        assert_eq!(outcome, Ok(DragOutcome::Copied), "the target saw {seen:?}");
        assert_eq!(seen, [Seen::Dropped(files.clone())]);
        eprintln!("X11 drop onto another client: release to done in {took:?}");

        // Released over the app itself: refused (the app's window is never a target).
        let done = start_drag(&mut transfer, &hand, files);
        hand.move_to(220, 220);
        hand.release();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Cancelled));
        assert!(target.nothing_more());

        // Escape over the target: it is left without a drop.
        let done = start_drag(&mut transfer, &hand, files);
        hand.move_to(800, 300);
        assert_eq!(target.next(), Some(Seen::Entered));
        hand.escape();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Cancelled));
        assert_eq!(target.next(), Some(Seen::Left));
        hand.release();

        // Released over the bare root window: nothing takes it.
        let done = start_drag(&mut transfer, &hand, files);
        hand.move_to(1200, 600);
        hand.release();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Cancelled));
        assert!(target.nothing_more());

        // Not pressed at all: the drag drops where the pointer is (here, on the app: refused).
        hand.move_to(200, 200);
        let (tx, rx) = mpsc::channel();
        transfer.drag_files(files, Box::new(move |o| tx.send(o).unwrap())).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(DragOutcome::Cancelled));
    }

    /// Another client's end of the clipboard.
    struct Peer {
        conn: XCBConnection,
        window: Window,
        atoms: Atoms,
    }

    impl Peer {
        fn new(name: &str) -> Peer {
            let name = CString::new(name).unwrap();
            let (conn, screen) = XCBConnection::connect(Some(&name)).unwrap();
            let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
            let root = conn.setup().roots[screen].root;
            let window = conn.generate_id().unwrap();
            let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
            conn.create_window(0, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_ONLY, 0, &aux).unwrap();
            conn.flush().unwrap();
            Peer { conn, window, atoms }
        }

        fn atom(&self, name: &str) -> Atom {
            self.conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
        }

        fn event(&self) -> Event {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(event) = self.conn.poll_for_event().unwrap() {
                    return event;
                }
                assert!(Instant::now() < deadline, "the X server sent nothing");
                wait(&[self.conn.as_raw_fd()], Some(Duration::from_millis(10)));
            }
        }

        /// The CLIPBOARD as `target` (INCR transfers included).
        fn read(&self, target: &str) -> Option<Vec<u8>> {
            let (prop, target) = (self.atoms.LIGHTER_SELECTION, self.atom(target));
            self.conn.convert_selection(self.window, self.atoms.CLIPBOARD, target, prop, CURRENT_TIME).unwrap();
            self.conn.flush().unwrap();
            let notify = loop {
                if let Event::SelectionNotify(e) = self.event() {
                    break e;
                }
            };
            if notify.property == NONE {
                return None;
            }
            let get = || self.conn.get_property(true, self.window, prop, AtomEnum::ANY, 0, u32::MAX / 4).unwrap();
            let reply = get().reply().unwrap();
            if reply.type_ != self.atoms.INCR {
                return Some(reply.value);
            }
            let mut data = Vec::new();
            loop {
                match self.event() {
                    Event::PropertyNotify(e) if e.atom == prop && e.state == Property::NEW_VALUE => {
                        let chunk = get().reply().unwrap().value;
                        if chunk.is_empty() {
                            return Some(data);
                        }
                        data.extend_from_slice(&chunk);
                    }
                    _ => {}
                }
            }
        }

        fn targets(&self) -> Vec<String> {
            let data = self.read("TARGETS").unwrap();
            let atoms = data.chunks_exact(4).map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]));
            atoms
                .map(|a| String::from_utf8(self.conn.get_atom_name(a).unwrap().reply().unwrap().name).unwrap())
                .collect()
        }

        /// Owns the CLIPBOARD with `offer` until the returned flag is set, sending data larger
        /// than 64 KiB by INCR.
        fn own(self, offer: Vec<(&'static str, Vec<u8>)>) -> (Arc<AtomicBool>, JoinHandle<()>) {
            let offer: Vec<(Atom, Vec<u8>)> = offer.into_iter().map(|(t, d)| (self.atom(t), d)).collect();
            self.conn.set_selection_owner(self.window, self.atoms.CLIPBOARD, CURRENT_TIME).unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let halt = stop.clone();
            let thread = std::thread::spawn(move || {
                const CHUNK: usize = 1 << 16;
                let a = self.atoms;
                let mut sends: Vec<(Window, Atom, Atom, usize)> = Vec::new();
                while !halt.load(Ordering::Acquire) {
                    let Some(event) = self.conn.poll_for_event().unwrap() else {
                        wait(&[self.conn.as_raw_fd()], Some(Duration::from_millis(10)));
                        continue;
                    };
                    match event {
                        Event::SelectionRequest(e) => {
                            let mut property = e.property;
                            if e.target == a.TARGETS {
                                let mut list = vec![a.TARGETS];
                                list.extend(offer.iter().map(|o| o.0));
                                let kind = AtomEnum::ATOM;
                                self.conn
                                    .change_property32(PropMode::REPLACE, e.requestor, property, kind, &list)
                                    .unwrap();
                            } else if let Some((target, data)) = offer.iter().find(|o| o.0 == e.target) {
                                if data.len() <= CHUNK {
                                    let mode = PropMode::REPLACE;
                                    self.conn.change_property8(mode, e.requestor, property, *target, data).unwrap();
                                } else {
                                    let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                                    self.conn.change_window_attributes(e.requestor, &aux).unwrap();
                                    let size = [data.len() as u32];
                                    self.conn
                                        .change_property32(PropMode::REPLACE, e.requestor, property, a.INCR, &size)
                                        .unwrap();
                                    sends.push((e.requestor, property, *target, 0));
                                }
                            } else {
                                property = NONE;
                            }
                            let notify = SelectionNotifyEvent {
                                response_type: SELECTION_NOTIFY_EVENT,
                                sequence: 0,
                                time: e.time,
                                requestor: e.requestor,
                                selection: e.selection,
                                target: e.target,
                                property,
                            };
                            self.conn.send_event(false, e.requestor, EventMask::NO_EVENT, notify).unwrap();
                            self.conn.flush().unwrap();
                        }
                        Event::PropertyNotify(e) if e.state == Property::DELETE => {
                            let Some(i) = sends.iter().position(|s| s.0 == e.window && s.1 == e.atom) else { continue };
                            let (requestor, property, target, offset) = sends[i];
                            let data = &offer.iter().find(|o| o.0 == target).unwrap().1;
                            let end = (offset + CHUNK).min(data.len());
                            let mode = PropMode::REPLACE;
                            self.conn.change_property8(mode, requestor, property, target, &data[offset..end]).unwrap();
                            self.conn.flush().unwrap();
                            if offset == end {
                                sends.remove(i);
                            } else {
                                sends[i].3 = end;
                            }
                        }
                        _ => {}
                    }
                }
            });
            (stop, thread)
        }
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

    fn write(transfer: &mut Transfer, content: ClipboardContent) {
        let (tx, rx) = mpsc::channel();
        transfer.write_clipboard(content, Box::new(move |r| tx.send(r).unwrap()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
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
        let Some((name, _server)) = server() else { return };
        let app = App::new(&name, 0);
        let mut transfer = app.transfer();

        // Files written by the app, read by another client in each offered type.
        let files = vec![PathBuf::from("/tmp/a b/one.min.png"), PathBuf::from("/tmp/two €.min.pdf")];
        write(&mut transfer, ClipboardContent::Files(files.clone()));
        let peer = Peer::new(&name);
        let targets = peer.targets();
        for t in [mime::URI_LIST, mime::GNOME_COPIED_FILES, mime::TEXT_UTF8, mime::UTF8_STRING, "TIMESTAMP"] {
            assert!(targets.iter().any(|x| x == t), "{t} missing from {targets:?}");
        }
        assert_eq!(uri::parse_uri_list(&peer.read(mime::URI_LIST).unwrap()), files);
        assert_eq!(uri::parse_gnome_copied_files(&peer.read(mime::GNOME_COPIED_FILES).unwrap()), files);
        assert_eq!(peer.read(mime::UTF8_STRING).unwrap(), b"/tmp/a b/one.min.png\n/tmp/two \xe2\x82\xac.min.pdf");
        assert_eq!(peer.read("image/png"), None);
        // The app reads its own clipboard without a round trip.
        let got = read(&mut transfer).unwrap();
        assert!(got == Some(ClipboardContent::Files(files)), "read {}", brief(&got));

        // A large image goes out by INCR.
        let png = big_png(24 << 20);
        let image = ClipboardImage { format: ImageFormat::Png, bytes: png.clone() };
        write(&mut transfer, ClipboardContent::Image(image));
        let started = Instant::now();
        let got = peer.read("image/png").unwrap();
        let took = started.elapsed();
        assert!(got == png, "the INCR transfer changed the image");
        eprintln!("X11 INCR send: {} MiB in {took:?}", png.len() >> 20);

        // Another client's bitmap is read as PNG (files and images win over text).
        let rgba = [255, 0, 0, 255, 0, 0, 255, 255];
        let bmp = [
            &b"BM"[..],
            &(62u32).to_le_bytes(),
            &[0; 4],
            &(54u32).to_le_bytes(),
            &(40u32).to_le_bytes(),
            &(2i32).to_le_bytes(),
            &(1i32).to_le_bytes(),
            &(1u16).to_le_bytes(),
            &(24u16).to_le_bytes(),
            &[0; 24],
            &[0, 0, 255, 255, 0, 0, 0, 0],
        ]
        .concat();
        let (stop, owner) = Peer::new(&name).own(vec![("UTF8_STRING", b"hello".to_vec()), ("image/bmp", bmp)]);
        let expected = ClipboardImage { format: ImageFormat::Png, bytes: dib::encode_png(2, 1, &rgba).unwrap() };
        let got = read(&mut transfer).unwrap();
        assert!(got == Some(ClipboardContent::Image(expected)), "read {}", brief(&got));
        stop.store(true, Ordering::Release);
        owner.join().unwrap();

        // A large image from another client arrives by INCR.
        let (stop, owner) = Peer::new(&name).own(vec![("image/png", png.clone())]);
        let started = Instant::now();
        let got = read(&mut transfer).unwrap();
        let took = started.elapsed();
        let expected = ClipboardImage { format: ImageFormat::Png, bytes: png };
        assert!(got == Some(ClipboardContent::Image(expected)), "read {}", brief(&got));
        eprintln!("X11 INCR receive: 24 MiB in {took:?}");
        stop.store(true, Ordering::Release);
        owner.join().unwrap();

        // A text-only selection is classified by the paste worker.
        let (stop, owner) = Peer::new(&name).own(vec![("UTF8_STRING", b"hello".to_vec())]);
        let got = read(&mut transfer).unwrap();
        assert_eq!(got, Some(ClipboardContent::Text("hello".into())));
        stop.store(true, Ordering::Release);
        owner.join().unwrap();
    }
}
