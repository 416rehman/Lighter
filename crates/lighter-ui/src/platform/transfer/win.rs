//! Windows. Drag-out hands OLE the shell's own data object for the files (what Explorer drags:
//! CF_HDROP, the Shell IDList Array and the default drag image with thumbnails and a count),
//! wrapped so the app's own window sees no files, and runs `SHDoDragDrop` with a drop source
//! that follows the layered drag image's cursor rules. Posted messages keep the caller's
//! frames coming during the modal loop. The clipboard goes through the Win32 clipboard on a
//! worker thread (WIC decodes images for the CF_DIBV5 fallback).

use std::cell::Cell;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_OUTOFMEMORY, GlobalFree,
    HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, S_OK, WPARAM,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory, WICConvertBitmapSource,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, DVASPECT_CONTENT,
    FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_DIB, CF_DIBV5, CF_HDROP, CF_TIFF, DROPEFFECT, DROPEFFECT_COPY, IDropSource, IDropSource_Impl, OleInitialize,
    OleUninitialize, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::{
    MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MK_XBUTTON1, MK_XBUTTON2, MODIFIERKEYS_FLAGS,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, DragQueryFileW, HDROP, ILCreateFromPathW, ILFree, SHCreateMemStream,
    SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GA_ROOT, GetAncestor, GetCursorPos, HWND_MESSAGE, IDC_ARROW,
    LoadCursorW, PostMessageW, RegisterClassExW, SetCursor, WINDOW_EX_STYLE, WM_APP, WNDCLASSEXW, WS_OVERLAPPED,
    WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Ref, implement};

use super::{
    ClipboardContent, ClipboardImage, DragDone, DragOutcome, ImageFormat, MAX_CLIPBOARD_BYTES, ReadDone, TransferError,
    WriteDone, dib,
};

/// The shortest interval between frame hook calls during the modal drag loop (120 Hz: a hook
/// that presents with vsync sets the actual pace).
const FRAME_INTERVAL: Duration = Duration::from_micros(8_333);
/// Posted to the module window to run the frame hook.
const WM_DRAG_FRAME: u32 = WM_APP + 0x4C;
/// How long to wait for another application to close the clipboard.
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);

/// Encoded image formats by clipboard format name, in read order (browsers and Office register
/// `PNG`, `JFIF` and `GIF`; others use MIME names).
const ENCODED: [(&str, ImageFormat); 10] = [
    ("PNG", ImageFormat::Png),
    ("image/png", ImageFormat::Png),
    ("JFIF", ImageFormat::Jpeg),
    ("image/jpeg", ImageFormat::Jpeg),
    ("image/webp", ImageFormat::WebP),
    ("GIF", ImageFormat::Gif),
    ("image/gif", ImageFormat::Gif),
    ("image/avif", ImageFormat::Avif),
    ("image/jxl", ImageFormat::Jxl),
    ("image/heic", ImageFormat::Heic),
];

pub struct Transfer {
    hwnd: isize,
}

impl Transfer {
    pub fn new(hwnd: isize) -> Transfer {
        Transfer { hwnd }
    }

    pub fn drag_files(
        &mut self,
        files: &[PathBuf],
        frame: Option<&mut dyn FnMut()>,
        done: DragDone,
    ) -> Result<(), TransferError> {
        let outcome = drag(HWND(self.hwnd as *mut c_void), files, frame)?;
        done(outcome);
        Ok(())
    }

    pub fn read_clipboard(&mut self, done: ReadDone) {
        on_worker(read, done);
    }

    pub fn write_clipboard(&mut self, content: ClipboardContent, done: WriteDone) {
        on_worker(move || write(&content, &[]), done);
    }
}

fn os(context: &str, err: &windows::core::Error) -> TransferError {
    let message = err.message();
    if message.is_empty() {
        TransferError::Os(format!("{context} (error {:#010x})", err.code().0 as u32))
    } else {
        TransferError::Os(format!("{context}: {message}"))
    }
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

// -------------------------------------------------------------------------------------------
// Drag-out

thread_local! {
    /// The caller's frame hook while a drag runs on this thread (cleared before it returns).
    static FRAME: Cell<Option<*mut (dyn FnMut() + 'static)>> = const { Cell::new(None) };
    /// A panic from the frame hook, resumed once the modal loop has returned.
    static FRAME_PANIC: Cell<Option<Box<dyn std::any::Any + Send>>> = const { Cell::new(None) };
    static DRAGGING: Cell<bool> = const { Cell::new(false) };
}

/// Runs the modal drag of `files` out of `window` and reports how it ended.
fn drag(window: HWND, files: &[PathBuf], frame: Option<&mut dyn FnMut()>) -> Result<DragOutcome, TransferError> {
    if DRAGGING.with(Cell::get) {
        return Err(TransferError::Busy);
    }
    let _ole = Ole::init()?;
    let pidls = Pidls::new(files)?;
    // SAFETY: the ID lists stay alive until the shell has copied them into the item array.
    let items = unsafe { SHCreateShellItemArrayFromIDLists(&pidls.0) }.map_err(|e| os("cannot list the files", &e))?;
    // SAFETY: a plain COM call on a live item array.
    let shell: IDataObject =
        unsafe { items.BindToHandler(None, &BHID_DataObject) }.map_err(|e| os("cannot create the drag data", &e))?;
    let data: IDataObject = Payload { inner: shell, window }.into();
    let source: IDropSource = DropSource {
        data: data.clone(),
        showing_layered: registered("IsShowingLayered"),
        #[cfg(test)]
        hold: Cell::new(HOLD_POLLS.with(Cell::get)),
    }
    .into();
    let pacer = match frame {
        Some(frame) => Some(FramePacer::start(frame)?),
        None => None,
    };
    DRAGGING.with(|d| d.set(true));
    // SAFETY: OLE is initialized on this thread; the data object and drop source live until
    // the call returns.
    let result = unsafe { SHDoDragDrop(Some(window), &data, &source, DROPEFFECT_COPY) };
    DRAGGING.with(|d| d.set(false));
    drop(pacer);
    if let Some(panic) = FRAME_PANIC.with(Cell::take) {
        std::panic::resume_unwind(panic);
    }
    let effect = result.map_err(|e| os("the drag failed", &e))?;
    Ok(if effect.0 & DROPEFFECT_COPY.0 != 0 { DragOutcome::Copied } else { DragOutcome::Cancelled })
}

struct Ole;

impl Ole {
    fn init() -> Result<Ole, TransferError> {
        // SAFETY: balanced by OleUninitialize on drop (S_FALSE, already initialized, too).
        unsafe { OleInitialize(None) }.map(|()| Ole).map_err(|e| os("OLE is unavailable on this thread", &e))
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: pairs the successful OleInitialize of `init`.
        unsafe { OleUninitialize() };
    }
}

/// Absolute ID lists of the files, freed on drop.
struct Pidls(Vec<*const ITEMIDLIST>);

impl Pidls {
    fn new(files: &[PathBuf]) -> Result<Pidls, TransferError> {
        let mut pidls = Pidls(Vec::with_capacity(files.len()));
        for file in files {
            let path = wide(file.as_os_str());
            // SAFETY: `path` is NUL-terminated; a null result means the path does not resolve.
            let pidl = unsafe { ILCreateFromPathW(PCWSTR(path.as_ptr())) };
            if pidl.is_null() {
                return Err(TransferError::BadPath(file.clone()));
            }
            pidls.0.push(pidl.cast_const());
        }
        Ok(pidls)
    }
}

impl Drop for Pidls {
    fn drop(&mut self) {
        for &pidl in &self.0 {
            // SAFETY: each list came from ILCreateFromPathW and is freed once.
            unsafe { ILFree(Some(pidl)) };
        }
    }
}

/// Calls the frame hook during the modal loop. The OLE loop dispatches timers only when input
/// arrives (a drag held still would get a few frames a second), but it dispatches posted
/// messages at once: a pacing thread posts one to a message-only window of this thread at
/// most every [`FRAME_INTERVAL`], never more than one at a time, so a slow hook (one blocked
/// on vsync) is not flooded.
struct FramePacer {
    /// Destroyed after the thread has stopped, which discards a frame still queued for it.
    _window: OwnerWindow,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A frame is posted and not yet run.
static FRAME_PENDING: AtomicBool = AtomicBool::new(false);

impl FramePacer {
    fn start(frame: &mut dyn FnMut()) -> Result<FramePacer, TransferError> {
        let window = OwnerWindow::new()?;
        let ptr: *mut (dyn FnMut() + '_) = frame;
        // SAFETY: only the lifetime changes; the slot is cleared in `drop`, before the borrow
        // the pointer came from ends.
        let ptr: *mut (dyn FnMut() + 'static) = unsafe { std::mem::transmute(ptr) };
        FRAME.with(|f| f.set(Some(ptr)));
        FRAME_PENDING.store(false, Ordering::Release);
        let stop = Arc::new(AtomicBool::new(false));
        let (target, halt) = (window.0.0 as isize, stop.clone());
        let thread = std::thread::Builder::new()
            .name("lighter-drag-frames".into())
            .spawn(move || {
                while !halt.load(Ordering::Acquire) {
                    if !FRAME_PENDING.swap(true, Ordering::AcqRel) {
                        // SAFETY: posting to a window that outlives this thread (joined first).
                        let posted = unsafe {
                            PostMessageW(Some(HWND(target as *mut c_void)), WM_DRAG_FRAME, WPARAM(0), LPARAM(0))
                        };
                        if posted.is_err() {
                            FRAME_PENDING.store(false, Ordering::Release);
                        }
                    }
                    std::thread::sleep(FRAME_INTERVAL);
                }
            })
            .map_err(|e| TransferError::Os(format!("cannot start the drag frame thread: {e}")))?;
        Ok(FramePacer { _window: window, stop, thread: Some(thread) })
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        FRAME.with(|f| f.set(None));
    }
}

/// Runs the frame hook (from the module window's procedure, on the drag's thread).
fn frame_tick() {
    FRAME_PENDING.store(false, Ordering::Release);
    // Taken out while it runs, so a hook that pumps messages cannot re-enter itself.
    let Some(frame) = FRAME.with(Cell::take) else { return };
    // SAFETY: the pointer is live while FRAME holds it (see FramePacer).
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { (*frame)() }));
    match result {
        Ok(()) => FRAME.with(|f| f.set(Some(frame))),
        // Unwinding through the OS would abort: stop calling the hook and rethrow after the drag.
        Err(panic) => FRAME_PANIC.with(|p| p.set(Some(panic))),
    }
}

/// The top-level window under the pointer is `window`.
fn pointer_over(window: HWND) -> bool {
    let mut pt = POINT::default();
    // SAFETY: plain Win32 queries with a live out-pointer.
    unsafe { GetCursorPos(&mut pt).is_ok() && GetAncestor(WindowFromPoint(pt), GA_ROOT) == window }
}

/// The shell's data object, except that the app's own window is told there are no files (so
/// winit's drop target refuses them and the slab never re-imports its own outputs).
#[implement(IDataObject)]
struct Payload {
    inner: IDataObject,
    window: HWND,
}

impl Payload {
    fn hides(&self, format: *const FORMATETC) -> bool {
        // SAFETY: OLE passes a valid FORMATETC (or null, which is refused by the inner object).
        let is_hdrop = unsafe { format.as_ref() }.is_some_and(|f| f.cfFormat == CF_HDROP.0);
        is_hdrop && pointer_over(self.window)
    }
}

#[allow(non_snake_case)] // COM's method names
impl IDataObject_Impl for Payload_Impl {
    fn GetData(&self, format: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if self.hides(format) {
            return Err(DV_E_FORMATETC.into());
        }
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.GetData(format) }
    }

    fn GetDataHere(&self, format: *const FORMATETC, medium: *mut STGMEDIUM) -> windows::core::Result<()> {
        if self.hides(format) {
            return Err(DV_E_FORMATETC.into());
        }
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.GetDataHere(format, medium) }
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        if self.hides(format) {
            return DV_E_FORMATETC;
        }
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.QueryGetData(format) }
    }

    fn GetCanonicalFormatEtc(&self, format: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.GetCanonicalFormatEtc(format, out) }
    }

    fn SetData(&self, format: *const FORMATETC, medium: *const STGMEDIUM, release: BOOL) -> windows::core::Result<()> {
        // SAFETY: forwards OLE's arguments (and the medium's ownership) unchanged.
        unsafe { self.inner.SetData(format, medium, release.as_bool()) }
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.EnumFormatEtc(direction) }
    }

    fn DAdvise(&self, format: *const FORMATETC, advf: u32, sink: Ref<'_, IAdviseSink>) -> windows::core::Result<u32> {
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.DAdvise(format, advf, sink.as_ref()) }
    }

    fn DUnadvise(&self, connection: u32) -> windows::core::Result<()> {
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.DUnadvise(connection) }
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        // SAFETY: forwards OLE's arguments unchanged.
        unsafe { self.inner.EnumDAdvise() }
    }
}

#[cfg(test)]
thread_local! {
    /// Polls a test drag keeps going with no button down (tests cannot hold the real mouse).
    static HOLD_POLLS: Cell<u32> = const { Cell::new(0) };
    /// The only window a test drag may drop on: over any other (a dialog that came up on the
    /// desktop the tests share with the user), it cancels instead.
    static DROP_ONLY_ON: Cell<Option<HWND>> = const { Cell::new(None) };
    /// A test drag cancelled because another window was under the pointer.
    static DROP_REFUSED: Cell<bool> = const { Cell::new(false) };
}

/// Drops when every button is up, cancels on Escape, and shows the arrow while the shell draws
/// a layered drag image (its "Copy to …" label carries the feedback), else the OLE cursors.
#[implement(IDropSource)]
struct DropSource {
    data: IDataObject,
    showing_layered: u32,
    #[cfg(test)]
    hold: Cell<u32>,
}

#[allow(non_snake_case)] // COM's method names
impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        let buttons = MK_LBUTTON.0 | MK_RBUTTON.0 | MK_MBUTTON.0 | MK_XBUTTON1.0 | MK_XBUTTON2.0;
        if keys.0 & buttons != 0 {
            return S_OK;
        }
        #[cfg(test)]
        {
            if self.hold.get() > 0 {
                self.hold.set(self.hold.get() - 1);
                return S_OK;
            }
            if let Some(only) = DROP_ONLY_ON.get()
                && !pointer_over(only)
            {
                DROP_REFUSED.set(true);
                return DRAGDROP_S_CANCEL;
            }
        }
        DRAGDROP_S_DROP
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        if self.layered_image_shown() {
            // SAFETY: loads a shared system cursor; nothing to free.
            if let Ok(arrow) = unsafe { LoadCursorW(None, IDC_ARROW) } {
                // SAFETY: plain Win32 call on this (the drag's) thread.
                unsafe { SetCursor(Some(arrow)) };
                return S_OK;
            }
        }
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

impl DropSource {
    fn layered_image_shown(&self) -> bool {
        if self.showing_layered == 0 {
            return false;
        }
        let format = FORMATETC {
            cfFormat: self.showing_layered as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: a GetData round trip on our own data object; the medium is released once.
        unsafe {
            let Ok(mut medium) = self.data.GetData(&format) else { return false };
            let value = global_copy(medium.u.hGlobal).is_some_and(|b| b.get(..4).is_some_and(|v| v != [0; 4]));
            ReleaseStgMedium(&mut medium);
            value
        }
    }
}

// -------------------------------------------------------------------------------------------
// Clipboard

/// Runs `work` on a short-lived thread and hands its result to `done` (also when the thread
/// cannot start).
fn on_worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, TransferError> + Send + 'static,
    done: Box<dyn FnOnce(Result<T, TransferError>) + Send>,
) {
    let slot = Arc::new(Mutex::new(Some(done)));
    let inner = slot.clone();
    let spawned = std::thread::Builder::new().name("lighter-clipboard".into()).spawn(move || {
        let result = work();
        if let Some(done) = inner.lock().ok().and_then(|mut d| d.take()) {
            done(result);
        }
    });
    if let Err(err) = spawned
        && let Some(done) = slot.lock().ok().and_then(|mut d| d.take())
    {
        done(Err(TransferError::Os(format!("cannot start the clipboard thread: {err}"))));
    }
}

fn registered(name: &str) -> u32 {
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `name` is NUL-terminated; 0 means the registration failed.
    unsafe { RegisterClipboardFormatW(PCWSTR(name.as_ptr())) }
}

fn available(format: u32) -> bool {
    // SAFETY: a plain query.
    format != 0 && unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// The clipboard, open until dropped.
struct Open;

impl Open {
    fn new(owner: Option<HWND>) -> Result<Open, TransferError> {
        let deadline = Instant::now() + OPEN_TIMEOUT;
        loop {
            // SAFETY: balanced by CloseClipboard on drop.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Open);
            }
            if Instant::now() >= deadline {
                return Err(TransferError::Os("another application keeps the clipboard open".into()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard in `new`.
        let _ = unsafe { CloseClipboard() };
    }
}

/// A copy of a global memory block's bytes (`None` when it cannot be locked).
///
/// # Safety
/// `memory` must be a live global memory handle.
unsafe fn global_copy(memory: HGLOBAL) -> Option<Vec<u8>> {
    // SAFETY: the caller guarantees the handle; the lock is released before returning.
    unsafe {
        let size = GlobalSize(memory);
        let ptr = GlobalLock(memory);
        if ptr.is_null() {
            return None;
        }
        let bytes = (size <= MAX_CLIPBOARD_BYTES).then(|| std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec());
        let _ = GlobalUnlock(memory);
        bytes
    }
}

/// The bytes of a clipboard format (the clipboard must be open).
fn clipboard_bytes(format: u32) -> Result<Option<Vec<u8>>, TransferError> {
    // SAFETY: the clipboard is open on this thread; the handle stays valid until it closes.
    let Ok(handle) = (unsafe { GetClipboardData(format) }) else { return Ok(None) };
    if handle.is_invalid() {
        return Ok(None);
    }
    // SAFETY: memory formats are global memory handles.
    let size = unsafe { GlobalSize(HGLOBAL(handle.0)) };
    if size > MAX_CLIPBOARD_BYTES {
        return Err(TransferError::TooLarge);
    }
    // SAFETY: as above.
    Ok(unsafe { global_copy(HGLOBAL(handle.0)) })
}

/// The files of a CF_HDROP handle.
///
/// # Safety
/// `drop` must be a live HDROP.
unsafe fn hdrop_paths(drop: HDROP) -> Vec<PathBuf> {
    // SAFETY: DragQueryFileW on a live handle; buffers are sized from its own answers.
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut paths = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
            if got > 0 {
                paths.push(PathBuf::from(OsString::from_wide(&buf[..got.min(len)])));
            }
        }
        paths
    }
}

/// PNG data runs to the end of its IEND chunk; clipboard blocks are rounded up past it.
fn trim_png(mut bytes: Vec<u8>) -> Vec<u8> {
    let mut at = 8;
    while let Some(chunk) = bytes.get(at..at + 8) {
        let len = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
        let end = at.saturating_add(12).saturating_add(len);
        if &chunk[4..8] == b"IEND" {
            if end <= bytes.len() {
                bytes.truncate(end);
            }
            break;
        }
        at = end;
    }
    bytes
}

/// CF_UNICODETEXT is NUL-terminated UTF-16LE. GlobalSize can include unused padding.
fn clipboard_text(bytes: &[u8]) -> Option<ClipboardContent> {
    let units = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).take_while(|&u| u != 0);
    let text = char::decode_utf16(units).collect::<Result<String, _>>().ok()?;
    (!text.is_empty()).then_some(ClipboardContent::Text(text))
}

fn read() -> Result<Option<ClipboardContent>, TransferError> {
    let _open = Open::new(None)?;
    if available(u32::from(CF_HDROP.0)) {
        // SAFETY: the clipboard is open; CF_HDROP data is an HDROP.
        if let Ok(handle) = unsafe { GetClipboardData(u32::from(CF_HDROP.0)) } {
            // SAFETY: as above.
            let files = unsafe { hdrop_paths(HDROP(handle.0)) };
            if !files.is_empty() {
                return Ok(Some(ClipboardContent::Files(files)));
            }
        }
    }
    let encoded = ENCODED.iter().map(|&(name, format)| (registered(name), format));
    for (id, format) in encoded.chain([(u32::from(CF_TIFF.0), ImageFormat::Tiff)]) {
        if !available(id) {
            continue;
        }
        if let Some(bytes) = clipboard_bytes(id)? {
            let bytes = if format == ImageFormat::Png { trim_png(bytes) } else { bytes };
            if let Some(image) = ClipboardImage::checked(format, bytes) {
                return Ok(Some(ClipboardContent::Image(image)));
            }
        }
    }
    for format in [CF_DIBV5, CF_DIB] {
        let id = u32::from(format.0);
        if !available(id) {
            continue;
        }
        if let Some(bytes) = clipboard_bytes(id)? {
            match dib::dib_to_png(&bytes) {
                Ok(image) => return Ok(Some(ClipboardContent::Image(image))),
                Err(why) => tracing::debug!(why, format = id, "unreadable clipboard bitmap"),
            }
        }
    }
    let text = u32::from(windows::Win32::System::Ole::CF_UNICODETEXT.0);
    if available(text)
        && let Some(bytes) = clipboard_bytes(text)?
    {
        return Ok(clipboard_text(&bytes));
    }
    Ok(None)
}

/// Puts `content` (plus any `extra` formats) on the clipboard.
fn write(content: &ClipboardContent, extra: &[(u32, Vec<u8>)]) -> Result<(), TransferError> {
    let mut formats = match content {
        ClipboardContent::Text(text) => vec![(
            u32::from(windows::Win32::System::Ole::CF_UNICODETEXT.0),
            text.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect(),
        )],
        ClipboardContent::Files(paths) => vec![
            (u32::from(CF_HDROP.0), dropfiles(paths)),
            // Paste copies; a move would take the outputs away from the session.
            (registered("Preferred DropEffect"), DROPEFFECT_COPY.0.to_le_bytes().to_vec()),
        ],
        ClipboardContent::Image(image) => image_formats(image),
    };
    formats.extend(extra.iter().cloned());
    let owner = OwnerWindow::new()?;
    let _open = Open::new(Some(owner.0))?;
    // SAFETY: the clipboard is open on this thread with `owner` as the owner.
    unsafe { EmptyClipboard() }.map_err(|e| os("cannot empty the clipboard", &e))?;
    for (format, bytes) in formats.into_iter().filter(|(f, _)| *f != 0) {
        set(format, &bytes)?;
    }
    Ok(())
}

/// The image in its own format, plus a CF_DIBV5 for applications that paste only bitmaps.
fn image_formats(image: &ClipboardImage) -> Vec<(u32, Vec<u8>)> {
    let own = match image.format {
        ImageFormat::Png => registered("PNG"),
        ImageFormat::Jpeg => registered("JFIF"),
        ImageFormat::Gif => registered("GIF"),
        ImageFormat::Tiff => u32::from(CF_TIFF.0),
        other => registered(other.mime()),
    };
    let mut formats = vec![(own, image.bytes.clone())];
    match bitmap(&image.bytes) {
        Ok(dib) => formats.push((u32::from(CF_DIBV5.0), dib)),
        Err(err) => tracing::debug!(%err, format = ?image.format, "no bitmap fallback for the clipboard image"),
    }
    formats
}

/// A CF_DIBV5 of the image, decoded by WIC (every format Windows has a codec for).
fn bitmap(bytes: &[u8]) -> windows::core::Result<Vec<u8>> {
    let _com = Com::init();
    // SAFETY: COM calls on objects this function owns; the pixel buffer is sized from GetSize.
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = SHCreateMemStream(Some(bytes)).ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        let frame = decoder.GetFrame(0)?;
        let bgra = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
        let (mut width, mut height) = (0, 0);
        bgra.GetSize(&mut width, &mut height)?;
        let size = u64::from(width) * u64::from(height) * 4;
        if width == 0 || height == 0 || size > MAX_CLIPBOARD_BYTES as u64 {
            return Err(E_OUTOFMEMORY.into());
        }
        let mut pixels = vec![0u8; size as usize];
        bgra.CopyPixels(std::ptr::null(), width * 4, &mut pixels)?;
        Ok(dib::dibv5_from_bgra(width, height, &pixels))
    }
}

/// COM for this thread (multithreaded unless the thread already chose).
struct Com(bool);

impl Com {
    fn init() -> Com {
        // SAFETY: balanced by CoUninitialize on drop when it succeeded.
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs the successful CoInitializeEx of `init`.
            unsafe { CoUninitialize() };
        }
    }
}

/// `DROPFILES` with wide paths, each NUL-terminated, then an empty one.
fn dropfiles(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&20u32.to_le_bytes()); // offset of the file list
    out.extend_from_slice(&[0; 8]); // drop point
    out.extend_from_slice(&0u32.to_le_bytes()); // non-client
    out.extend_from_slice(&1u32.to_le_bytes()); // wide characters
    for path in paths {
        for unit in path.as_os_str().encode_wide().chain(Some(0)) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// Hands `bytes` to the clipboard as `format` (the clipboard must be open and emptied).
fn set(format: u32, bytes: &[u8]) -> Result<(), TransferError> {
    // SAFETY: a fresh movable block, filled while locked; the clipboard owns it once
    // SetClipboardData succeeds, otherwise it is freed here.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)).map_err(|e| os("out of memory", &e))?;
        let ptr = GlobalLock(memory);
        if ptr.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err(TransferError::Os("cannot lock clipboard memory".into()));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(memory);
        if let Err(err) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            let _ = GlobalFree(Some(memory));
            return Err(os("cannot set clipboard data", &err));
        }
    }
    Ok(())
}

/// The module's window class (the default procedure, plus drag frames), registered once per
/// process.
fn window_class() -> Result<(HINSTANCE, PCWSTR), TransferError> {
    static CLASS: OnceLock<Vec<u16>> = OnceLock::new();
    // SAFETY: plain Win32 calls; the class name is static once registered.
    unsafe {
        let instance = GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).map_err(|e| os("no module handle", &e))?;
        let class = CLASS.get_or_init(|| {
            let name: Vec<u16> = "LighterTransferWindow".encode_utf16().chain(Some(0)).collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            };
            // Another copy of this module in the process may have registered it first: same
            // procedure, so either registration serves.
            RegisterClassExW(&wc);
            name
        });
        Ok((instance, PCWSTR(class.as_ptr())))
    }
}

/// A message-only window to own what this thread puts on the clipboard (the content stays
/// after it is destroyed).
struct OwnerWindow(HWND);

impl OwnerWindow {
    fn new() -> Result<OwnerWindow, TransferError> {
        let (instance, class) = window_class()?;
        // SAFETY: a plain window creation on this thread.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                PCWSTR::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )
        }
        .map(OwnerWindow)
        .map_err(|e| os("cannot create the clipboard owner window", &e))
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        // SAFETY: the window was created on this thread in `new`.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DRAG_FRAME {
        frame_tick();
        return LRESULT(0);
    }
    // SAFETY: the default procedure with the arguments the system passed.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    //! These tests use the real desktop: the clipboard (saved before and restored after each
    //! test, and kept out of clipboard history) and, for drags, a nearly transparent window in
    //! the middle of the primary screen with the pointer moved onto it for about half a second
    //! (then put back). Named mutexes serialise them across test processes.

    use std::cell::RefCell;
    use std::sync::mpsc;

    use windows::Win32::Foundation::{CloseHandle, POINTL, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Gdi::{CopyEnhMetaFileW, HENHMETAFILE, ScreenToClient};
    use windows::Win32::System::DataExchange::EnumClipboardFormats;
    use windows::Win32::System::Ole::{
        CF_ENHMETAFILE, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop,
    };
    use windows::Win32::System::Threading::{
        CreateMutexW, GetCurrentThreadId, INFINITE, ReleaseMutex, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetGUIThreadInfo, GetSystemMetrics, LWA_ALPHA, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE,
        SetCursorPos, SetLayeredWindowAttributes, ShowWindow, WM_MOUSEMOVE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::ComObject;

    use super::super::TestFiles;
    use super::*;

    /// A mutex shared by every test process of this crate.
    struct NamedLock(HANDLE);

    impl NamedLock {
        fn acquire(name: &str) -> NamedLock {
            let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            // SAFETY: plain Win32 calls; the handle is closed on drop.
            unsafe {
                let handle = CreateMutexW(None, false, PCWSTR(name.as_ptr())).unwrap();
                let wait = WaitForSingleObject(handle, INFINITE);
                assert!(wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED);
                NamedLock(handle)
            }
        }
    }

    impl Drop for NamedLock {
        fn drop(&mut self) {
            // SAFETY: this thread owns the mutex since `acquire`.
            unsafe {
                let _ = ReleaseMutex(self.0);
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Formats that keep a write out of clipboard history and cloud clipboard.
    fn private_formats() -> Vec<(u32, Vec<u8>)> {
        vec![
            (registered("ExcludeClipboardContentFromMonitorProcessing"), vec![0]),
            (registered("CanIncludeInClipboardHistory"), 0u32.to_le_bytes().to_vec()),
            (registered("CanUploadToCloudClipboard"), 0u32.to_le_bytes().to_vec()),
        ]
    }

    /// The user's clipboard, put back when the test ends.
    struct SavedClipboard {
        _lock: NamedLock,
        memory: Vec<(u32, Vec<u8>)>,
        metafile: Option<HENHMETAFILE>,
    }

    impl SavedClipboard {
        fn take() -> SavedClipboard {
            let lock = NamedLock::acquire("Local\\LighterUiTransferClipboardTests");
            let _open = Open::new(None).unwrap();
            let (mut memory, mut metafile) = (Vec::new(), None);
            let mut format = 0;
            loop {
                // SAFETY: the clipboard is open on this thread.
                format = unsafe { EnumClipboardFormats(format) };
                if format == 0 {
                    break;
                }
                // Handle formats: the bitmap, palette and metafile picture are synthesized from
                // the DIB and the enhanced metafile (copied below); display, private and GDI
                // object formats are not global memory. The rest are.
                const HANDLES: [u32; 7] = [2, 3, 9, 0x80, 0x82, 0x83, 0x8E];
                if HANDLES.contains(&format) || (0x200..=0x3FF).contains(&format) {
                    continue;
                }
                if format == u32::from(CF_ENHMETAFILE.0) {
                    // SAFETY: CF_ENHMETAFILE data is an HENHMETAFILE; the copy is ours.
                    if let Ok(h) = unsafe { GetClipboardData(format) } {
                        metafile = Some(unsafe { CopyEnhMetaFileW(HENHMETAFILE(h.0), PCWSTR::null()) });
                    }
                    continue;
                }
                if let Ok(Some(bytes)) = clipboard_bytes(format) {
                    memory.push((format, bytes));
                }
            }
            SavedClipboard { _lock: lock, memory, metafile }
        }
    }

    impl Drop for SavedClipboard {
        fn drop(&mut self) {
            let owner = OwnerWindow::new().unwrap();
            let _open = Open::new(Some(owner.0)).unwrap();
            // SAFETY: the clipboard is open on this thread.
            unsafe { EmptyClipboard() }.unwrap();
            for (format, bytes) in self.memory.iter().chain(&private_formats()) {
                let _ = set(*format, bytes);
            }
            if let Some(metafile) = self.metafile.take() {
                // SAFETY: the clipboard takes ownership of the metafile handle.
                let _ = unsafe { SetClipboardData(u32::from(CF_ENHMETAFILE.0), Some(HANDLE(metafile.0))) };
            }
        }
    }

    #[test]
    fn decode_pasted_text_from_memory_without_reading_the_clipboard() {
        let path = "\"C:\\A 📷\\東京.png\"";
        let data: Vec<_> = path.encode_utf16().chain([0, 9, 0xd800]).flat_map(u16::to_le_bytes).collect();
        assert_eq!(clipboard_text(&data), Some(ClipboardContent::Text(path.into())));
        assert_eq!(clipboard_text(&[0, 0]), None);
        assert_eq!(clipboard_text(&[0, 0xd8, 0, 0]), None);
    }

    fn png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        dib::encode_png(width, height, rgba).unwrap()
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn files_round_trip_through_the_clipboard() {
        let _saved = SavedClipboard::take();
        let files = vec![PathBuf::from(r"C:\Lighter test\a.min.png"), PathBuf::from(r"D:\b €\c.pdf")];
        write(&ClipboardContent::Files(files.clone()), &private_formats()).unwrap();
        assert_eq!(read().unwrap(), Some(ClipboardContent::Files(files)));
        let _open = Open::new(None).unwrap();
        assert_eq!(clipboard_bytes(registered("Preferred DropEffect")).unwrap().unwrap()[..4], 1u32.to_le_bytes());
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn images_round_trip_with_a_bitmap_fallback() {
        let _saved = SavedClipboard::take();
        let rgba = [255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 0];
        let original = png(2, 2, &rgba);
        let image = ClipboardImage { format: ImageFormat::Png, bytes: original.clone() };
        write(&ClipboardContent::Image(image.clone()), &private_formats()).unwrap();
        assert_eq!(read().unwrap(), Some(ClipboardContent::Image(image)));
        // Applications that paste only bitmaps get the same pixels.
        let _open = Open::new(None).unwrap();
        let dibv5 = clipboard_bytes(u32::from(CF_DIBV5.0)).unwrap().unwrap();
        assert_eq!(dib::dib_to_png(&dibv5).unwrap().bytes, original);
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn foreign_encodings_pass_through() {
        let _saved = SavedClipboard::take();
        // Not decodable (so no bitmap fallback), but a JPEG by its signature.
        let jpeg = ClipboardImage { format: ImageFormat::Jpeg, bytes: b"\xff\xd8\xff\xe0 not decodable".to_vec() };
        write(&ClipboardContent::Image(jpeg.clone()), &private_formats()).unwrap();
        assert_eq!(read().unwrap(), Some(ClipboardContent::Image(jpeg)));
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn bitmaps_alone_are_read_as_png() {
        let _saved = SavedClipboard::take();
        // A 2 x 1 24-bit CF_DIB, as Print Screen leaves it.
        let mut dib = Vec::new();
        for v in [40u32, 2, 1] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        dib.extend_from_slice(&[0, 0, 255, 255, 0, 0, 0, 0]);
        {
            let owner = OwnerWindow::new().unwrap();
            let _open = Open::new(Some(owner.0)).unwrap();
            // SAFETY: the clipboard is open on this thread.
            unsafe { EmptyClipboard() }.unwrap();
            set(u32::from(CF_DIB.0), &dib).unwrap();
            for (format, bytes) in private_formats() {
                set(format, &bytes).unwrap();
            }
        }
        let Some(ClipboardContent::Image(image)) = read().unwrap() else { panic!("no image read") };
        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!(image.bytes, png(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255]));
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn callbacks_run_on_a_worker() {
        let _saved = SavedClipboard::take();
        let mut transfer = Transfer::new(0);
        let (tx, rx) = mpsc::channel();
        let files = vec![PathBuf::from(r"C:\x\y.webp")];
        // The public write keeps history, so this one goes through `write` with the private
        // formats and only the read uses the public API.
        write(&ClipboardContent::Files(files.clone()), &private_formats()).unwrap();
        transfer.read_clipboard(Box::new(move |r| tx.send((std::thread::current().id(), r.unwrap())).unwrap()));
        let (thread, content) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert_eq!(content, Some(ClipboardContent::Files(files)));
    }

    /// Records what is dropped on it; accepts whenever the data carries files.
    #[implement(IDropTarget)]
    #[derive(Default)]
    struct Target {
        entered: Cell<bool>,
        dropped: RefCell<Option<Vec<PathBuf>>>,
    }

    fn files_of(data: Option<&IDataObject>) -> Option<Vec<PathBuf>> {
        let format = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        // SAFETY: OLE's data object; the medium is released once.
        unsafe {
            let mut medium = data?.GetData(&format).ok()?;
            let files = hdrop_paths(HDROP(medium.u.hGlobal.0));
            ReleaseStgMedium(&mut medium);
            Some(files)
        }
    }

    #[allow(non_snake_case)] // COM's method names
    impl IDropTarget_Impl for Target_Impl {
        fn DragEnter(
            &self,
            data: Ref<'_, IDataObject>,
            _keys: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            self.entered.set(files_of(data.as_ref()).is_some());
            // SAFETY: OLE passes a valid effect pointer.
            unsafe { *effect = if self.entered.get() { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
            Ok(())
        }

        fn DragOver(
            &self,
            _keys: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            // SAFETY: OLE passes a valid effect pointer.
            unsafe { *effect = if self.entered.get() { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
            Ok(())
        }

        fn DragLeave(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn Drop(
            &self,
            data: Ref<'_, IDataObject>,
            _keys: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let files = files_of(data.as_ref());
            // SAFETY: OLE passes a valid effect pointer.
            unsafe { *effect = if files.is_some() { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
            *self.dropped.borrow_mut() = files;
            Ok(())
        }
    }

    /// A topmost, alpha-1 (invisible but hit-testable) window in the middle of the primary
    /// screen.
    struct DropWindow {
        hwnd: HWND,
        center: POINT,
    }

    impl DropWindow {
        fn new() -> DropWindow {
            const SIZE: i32 = 240;
            let (instance, class) = window_class().unwrap();
            // SAFETY: plain Win32 calls on a window this test owns.
            unsafe {
                let center = POINT { x: GetSystemMetrics(SM_CXSCREEN) / 2, y: GetSystemMetrics(SM_CYSCREEN) / 2 };
                let hwnd = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class,
                    PCWSTR::null(),
                    WS_POPUP,
                    center.x - SIZE / 2,
                    center.y - SIZE / 2,
                    SIZE,
                    SIZE,
                    None,
                    None,
                    Some(instance),
                    None,
                )
                .unwrap();
                SetLayeredWindowAttributes(hwnd, Default::default(), 1, LWA_ALPHA).unwrap();
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let under = GetAncestor(WindowFromPoint(center), GA_ROOT);
                assert_eq!(under, hwnd, "another window covers the middle of the primary screen");
                DropWindow { hwnd, center }
            }
        }
    }

    impl Drop for DropWindow {
        fn drop(&mut self) {
            // SAFETY: the window belongs to this thread.
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    /// Stands in for the user's hand during a test drag (tests cannot hold the real button):
    /// keeps the pointer on `at` and posts mouse moves to the drag's capture window, since the
    /// OLE loop starts polling the drop source only on input. The first move starts the drag,
    /// then the hand holds still for `still`, then moves every 15 ms until the drag ends. The
    /// pointer goes back where it was afterwards.
    struct Hand {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
        home: POINT,
    }

    impl Hand {
        fn at(at: POINT, still: Duration) -> Hand {
            let mut home = POINT::default();
            // SAFETY: plain Win32 calls with live out-pointers.
            let thread_id = unsafe {
                GetCursorPos(&mut home).unwrap();
                GetCurrentThreadId()
            };
            let stop = Arc::new(AtomicBool::new(false));
            let halt = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut moves = 0;
                while !halt.load(Ordering::Acquire) {
                    let mut info =
                        GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
                    // SAFETY: plain Win32 calls; the capture window belongs to the test thread.
                    unsafe {
                        let _ = SetCursorPos(at.x, at.y);
                        if GetGUIThreadInfo(thread_id, &mut info).is_ok() && !info.hwndCapture.is_invalid() {
                            // Mouse messages carry client coordinates of the window they are for.
                            let mut client = at;
                            let _ = ScreenToClient(info.hwndCapture, &mut client);
                            let xy = (client.y as u16 as u32) << 16 | client.x as u16 as u32;
                            let _ = PostMessageW(Some(info.hwndCapture), WM_MOUSEMOVE, WPARAM(0), LPARAM(xy as isize));
                            moves += 1;
                        }
                    }
                    std::thread::sleep(if moves == 1 { still } else { Duration::from_millis(15) });
                }
            });
            Hand { stop, thread: Some(thread), home }
        }
    }

    impl Drop for Hand {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            // SAFETY: a plain Win32 call.
            let _ = unsafe { SetCursorPos(self.home.x, self.home.y) };
        }
    }

    #[test]
    #[ignore = "needs an isolated interactive Windows desktop and clipboard"]
    fn drags_files_onto_another_window_but_not_its_own() {
        let _lock = NamedLock::acquire("Local\\LighterUiTransferDragTests");
        let _ole = Ole::init().unwrap();
        let temp = TestFiles::new("drag");
        let files = &temp.paths;

        // Onto another window: the files arrive as CF_HDROP and the drag reports a copy, with
        // frames at 60 Hz or more through the modal loop, the pointer held still included.
        let source = OwnerWindow::new().unwrap();
        let target = DropWindow::new();
        let recorder = ComObject::new(Target::default());
        // SAFETY: OLE is initialized on this thread and the window is ours.
        unsafe { RegisterDragDrop(target.hwnd, &recorder.to_interface::<IDropTarget>()) }.unwrap();
        HOLD_POLLS.with(|h| h.set(30));
        DROP_ONLY_ON.set(Some(target.hwnd));
        let hand = Hand::at(target.center, Duration::from_millis(400));
        let mut frames = 0u32;
        let started = Instant::now();
        let outcome = drag(source.0, files, Some(&mut || frames += 1)).unwrap();
        let took = started.elapsed();
        drop(hand);
        let rate = f64::from(frames) / took.as_secs_f64();
        eprintln!("drag onto another window: {outcome:?} after {took:?}, {frames} frames ({rate:.0} per second)");
        assert!(!DROP_REFUSED.get(), "another application's window covered the drop point: nothing was dropped");
        assert_eq!(outcome, DragOutcome::Copied);
        assert_eq!(recorder.dropped.borrow().as_deref(), Some(&files[..]));
        assert!(frames >= 20 && rate >= 60.0, "{frames} frames in {took:?}");
        drop(target);

        // Onto its own window: winit's target sees no files, so the drop is refused.
        let own = DropWindow::new();
        let recorder = ComObject::new(Target::default());
        // SAFETY: as above.
        unsafe { RegisterDragDrop(own.hwnd, &recorder.to_interface::<IDropTarget>()) }.unwrap();
        HOLD_POLLS.with(|h| h.set(4));
        DROP_ONLY_ON.set(Some(own.hwnd));
        let hand = Hand::at(own.center, Duration::from_millis(15));
        let outcome = drag(own.hwnd, files, None).unwrap();
        drop(hand);
        assert!(!DROP_REFUSED.get(), "another application's window covered the drop point: nothing was dropped");
        assert_eq!(outcome, DragOutcome::Cancelled);
        assert!(!recorder.entered.get());
        assert!(recorder.dropped.borrow().is_none());

        // Paths the shell cannot resolve are refused before anything starts.
        let missing = temp.dir.join("missing.png");
        assert!(matches!(drag(own.hwnd, &[missing], None), Err(TransferError::BadPath(_))));
        HOLD_POLLS.with(|h| h.set(0));
        DROP_ONLY_ON.set(None);
        drop(own);
    }
}
