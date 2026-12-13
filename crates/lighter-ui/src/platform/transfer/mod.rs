//! Native drag-out export and clipboard transfers use OLE on Windows, AppKit on macOS,
//! XDND and ICCCM selections on X11, and `wl_data_device` on Wayland.
//!
//! # API
//!
//! One [`Transfer`] per window. Create it once the first frame is up (it costs nothing on
//! Windows and macOS; on Wayland it binds the seat on winit's connection so that a later press
//! on the window carries the serial a drag needs; X11 connects on first use):
//!
//! ```ignore
//! let mut transfer = platform::transfer::Transfer::new(&window);
//! ```
//!
//! - [`Transfer::drag_files`] exports finished outputs by OS drag and drop. Call it on the UI
//!   thread while the button that began the gesture is still down, from the `CursorMoved` that
//!   crossed the drag threshold on a completed tile or group. The drop is always a copy: the
//!   outputs stay where they are. The release that ends the drag never reaches winit on any
//!   platform, so treat `done` as the button-up. Drops onto the slab itself are refused (the
//!   cursor shows "no drop" over it and releasing there cancels), so the app never re-imports
//!   its own outputs.
//!   - Windows: runs the OLE modal loop and returns after `done` has run. winit delivers no
//!     events until then, so `frame` is called up to 120 times a second during the drag (less
//!     often if it takes longer) for the caller to keep presenting frames (the slab
//!     never freezes).
//!   - macOS, X11, Wayland: returns at once (`frame` is never called; the event loop keeps
//!     running). `done` runs later: on the main thread (macOS) or on the transfer thread.
//! - [`Transfer::read_clipboard`] reads files (CF_HDROP, `public.file-url`, `text/uri-list`)
//!   or one image. Images arrive as encoded bytes: PNG, JPEG, GIF, WebP, TIFF, AVIF, JPEG XL or
//!   HEIC as the source offered them; bitmaps (Windows DIB/DIBV5, X11/Wayland BMP) and TIFF on
//!   macOS are converted to PNG. Files win over images when both are offered (they are the
//!   original bytes). Text, including paths and structured documents, is the last fallback.
//! - [`Transfer::write_clipboard`] puts files or an image back. Files are written as file
//!   references every file manager pastes as a copy; images in their own format plus a bitmap
//!   for applications that take nothing else (CF_DIBV5 on Windows, TIFF on macOS). On Wayland
//!   the compositor accepts a selection only from the focused window: if the window lost focus
//!   while compressing, the content is set when it regains focus and `done` runs then.
//!
//! Callbacks are `Send`: forward the result to the event loop (an `EventLoopProxy` user event)
//! rather than touching UI state from them. They run on a transfer thread, on the main thread
//! from AppKit (macOS drag end), or before the call returns (Windows drag). Every callback runs
//! exactly once.

use std::path::{Path, PathBuf};

use winit::window::Window;

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
mod dib;
#[cfg(all(unix, not(target_os = "macos")))]
mod fd;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub(crate) use mac::pasteboard_files;
#[cfg(all(unix, not(target_os = "macos")))]
mod mime;
pub(crate) mod uri;
#[cfg(all(unix, not(target_os = "macos")))]
mod wayland;
#[cfg(target_os = "windows")]
mod win;
#[cfg(all(unix, not(target_os = "macos")))]
mod x11;

/// Clipboard payloads larger than this are refused (a runaway source would otherwise exhaust
/// memory).
pub const MAX_CLIPBOARD_BYTES: usize = 1 << 30;

/// How a drag-out ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragOutcome {
    /// A drop target took the files (as a copy; the outputs stay where they are).
    Copied,
    /// Released where nothing accepts files (the slab itself included), Escape, or the target
    /// reported a failure.
    Cancelled,
}

/// What the clipboard holds, or what to put on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClipboardContent {
    /// Plain text. A paste may contain local paths or a supported document.
    Text(String),
    /// Absolute paths of files (or folders) copied in a file manager.
    Files(Vec<PathBuf>),
    /// One encoded image.
    Image(ClipboardImage),
}

impl ClipboardContent {
    /// Detect an intervening copy without retaining a second copy of a large image.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish()
    }
}

/// An encoded image on the clipboard.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardImage {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
}

/// Image encodings the clipboard carries as-is (bitmaps are converted to PNG on read).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Gif,
    Avif,
    Jxl,
    Heic,
    Tiff,
}

impl ImageFormat {
    /// Every format, in the order a read prefers them when a source offers several.
    pub const READ_ORDER: [ImageFormat; 8] = [
        ImageFormat::Png,
        ImageFormat::Jpeg,
        ImageFormat::WebP,
        ImageFormat::Gif,
        ImageFormat::Avif,
        ImageFormat::Jxl,
        ImageFormat::Heic,
        ImageFormat::Tiff,
    ];

    /// The MIME type (X11 and Wayland targets).
    pub fn mime(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
            ImageFormat::WebP => "image/webp",
            ImageFormat::Gif => "image/gif",
            ImageFormat::Avif => "image/avif",
            ImageFormat::Jxl => "image/jxl",
            ImageFormat::Heic => "image/heic",
            ImageFormat::Tiff => "image/tiff",
        }
    }

    /// The usual file extension, for naming the output of a pasted image.
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::WebP => "webp",
            ImageFormat::Gif => "gif",
            ImageFormat::Avif => "avif",
            ImageFormat::Jxl => "jxl",
            ImageFormat::Heic => "heic",
            ImageFormat::Tiff => "tiff",
        }
    }

    /// The format the bytes actually are, from their signature.
    pub fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
        let at = |offset: usize, magic: &[u8]| bytes.get(offset..offset + magic.len()) == Some(magic);
        if at(0, b"\x89PNG\r\n\x1a\n") {
            Some(ImageFormat::Png)
        } else if at(0, b"\xff\xd8\xff") {
            Some(ImageFormat::Jpeg)
        } else if at(0, b"RIFF") && at(8, b"WEBP") {
            Some(ImageFormat::WebP)
        } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
            Some(ImageFormat::Gif)
        } else if at(0, b"\xff\x0a") || at(0, b"\0\0\0\x0cJXL \r\n\x87\n") {
            Some(ImageFormat::Jxl)
        } else if at(0, b"II*\0") || at(0, b"MM\0*") {
            Some(ImageFormat::Tiff)
        } else if at(4, b"ftyp") {
            // ISO BMFF: the major brand, then the compatible brands, name the image kind.
            let size = bytes.get(0..4).map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
            let brands = bytes.get(8..size.clamp(12, 64).min(bytes.len())).unwrap_or_default();
            let has = |brand: &[u8]| brands.chunks(4).any(|b| b == brand);
            if has(b"avif") || has(b"avis") {
                Some(ImageFormat::Avif)
            } else if has(b"heic") || has(b"heix") || has(b"mif1") || has(b"heim") || has(b"heis") {
                Some(ImageFormat::Heic)
            } else {
                None
            }
        } else {
            None
        }
    }
}

impl ClipboardImage {
    /// The image if `bytes` really are `format` (sources sometimes mislabel); a correct
    /// signature of another known format is taken at its word.
    fn checked(format: ImageFormat, bytes: Vec<u8>) -> Option<ClipboardImage> {
        let actual = ImageFormat::sniff(&bytes)?;
        if actual != format {
            tracing::debug!(?format, ?actual, "clipboard image was labelled with another format");
        }
        Some(ClipboardImage { format: actual, bytes })
    }
}

/// Why a transfer could not run.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("no files to drag")]
    NothingToDrag,
    #[error("{} is not an absolute path to an existing file", .0.display())]
    BadPath(PathBuf),
    #[error("a drag is already in progress")]
    Busy,
    #[error("no pointer button is held on the window, so there is no drag to continue")]
    NoPress,
    #[error("the clipboard owner did not answer in time")]
    Timeout,
    #[error("the clipboard holds more than {} bytes", MAX_CLIPBOARD_BYTES)]
    TooLarge,
    #[error("a newer clipboard write replaced this one before it reached the clipboard")]
    Superseded,
    #[error("the display connection is unavailable: {0}")]
    Display(String),
    #[error("{0}")]
    Os(String),
    #[error("this window has no native handle for drag and drop or the clipboard ({0})")]
    Unsupported(&'static str),
}

/// Runs once a drag-out ends.
pub type DragDone = Box<dyn FnOnce(DragOutcome) + Send>;
/// Runs once a clipboard read ends: `Ok(None)` when the clipboard holds neither files nor an
/// image.
pub type ReadDone = Box<dyn FnOnce(Result<Option<ClipboardContent>, TransferError>) + Send>;
/// Runs once the clipboard holds the written content (or the write failed).
pub type WriteDone = Box<dyn FnOnce(Result<(), TransferError>) + Send>;

/// Drag-out and clipboard access for one window (see the module docs).
pub struct Transfer {
    backend: Backend,
}

enum Backend {
    #[cfg(target_os = "windows")]
    Windows(win::Transfer),
    #[cfg(target_os = "macos")]
    Mac(mac::Transfer),
    #[cfg(all(unix, not(target_os = "macos")))]
    X11(x11::Transfer),
    #[cfg(all(unix, not(target_os = "macos")))]
    Wayland(wayland::Transfer),
    /// The window exposes no handle this module understands; every call reports why.
    Unavailable(&'static str),
}

impl Transfer {
    /// Binds the transfer to `window` (which must outlive it).
    pub fn new(window: &Window) -> Transfer {
        Transfer { backend: Backend::new(window) }
    }

    /// Starts dragging `files` (absolute paths) out of the window; see the module docs for
    /// when to call it and when `done` runs. On error nothing started and `done` is dropped
    /// without running.
    pub fn drag_files(
        &mut self,
        files: &[PathBuf],
        frame: Option<&mut dyn FnMut()>,
        done: impl FnOnce(DragOutcome) + Send + 'static,
    ) -> Result<(), TransferError> {
        if files.is_empty() {
            return Err(TransferError::NothingToDrag);
        }
        if let Some(bad) = first_bad(files) {
            return Err(TransferError::BadPath(bad.to_path_buf()));
        }
        let done: DragDone = Box::new(done);
        match &mut self.backend {
            #[cfg(target_os = "windows")]
            Backend::Windows(t) => t.drag_files(files, frame, done),
            #[cfg(target_os = "macos")]
            Backend::Mac(t) => {
                let _ = frame;
                t.drag_files(files, done)
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::X11(t) => {
                let _ = frame;
                t.drag_files(files, done)
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::Wayland(t) => {
                let _ = frame;
                t.drag_files(files, done)
            }
            Backend::Unavailable(why) => {
                let _ = frame;
                Err(TransferError::Unsupported(why))
            }
        }
    }

    /// Reads the clipboard; `done` receives files, an image or `None`.
    pub fn read_clipboard(
        &mut self,
        done: impl FnOnce(Result<Option<ClipboardContent>, TransferError>) + Send + 'static,
    ) {
        let done: ReadDone = Box::new(done);
        match &mut self.backend {
            #[cfg(target_os = "windows")]
            Backend::Windows(t) => t.read_clipboard(done),
            #[cfg(target_os = "macos")]
            Backend::Mac(t) => t.read_clipboard(done),
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::X11(t) => t.read_clipboard(done),
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::Wayland(t) => t.read_clipboard(done),
            Backend::Unavailable(why) => done(Err(TransferError::Unsupported(why))),
        }
    }

    /// Puts `content` on the clipboard; `done` runs once it is there.
    pub fn write_clipboard(
        &mut self,
        content: ClipboardContent,
        done: impl FnOnce(Result<(), TransferError>) + Send + 'static,
    ) {
        let done: WriteDone = Box::new(done);
        if let ClipboardContent::Files(files) = &content
            && let Some(bad) = first_bad(files)
        {
            return done(Err(TransferError::BadPath(bad.to_path_buf())));
        }
        match &mut self.backend {
            #[cfg(target_os = "windows")]
            Backend::Windows(t) => t.write_clipboard(content, done),
            #[cfg(target_os = "macos")]
            Backend::Mac(t) => t.write_clipboard(content, done),
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::X11(t) => t.write_clipboard(content, done),
            #[cfg(all(unix, not(target_os = "macos")))]
            Backend::Wayland(t) => t.write_clipboard(content, done),
            Backend::Unavailable(why) => done(Err(TransferError::Unsupported(why))),
        }
    }
}

impl Backend {
    fn new(window: &Window) -> Backend {
        #[cfg(all(unix, not(target_os = "macos")))]
        use winit::raw_window_handle::RawDisplayHandle;
        use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
        let (Ok(w), Ok(d)) = (window.window_handle(), window.display_handle()) else {
            return Backend::Unavailable("the window handle is not available");
        };
        match (w.as_raw(), d.as_raw()) {
            #[cfg(target_os = "windows")]
            (RawWindowHandle::Win32(h), _) => Backend::Windows(win::Transfer::new(h.hwnd.get())),
            #[cfg(target_os = "macos")]
            (RawWindowHandle::AppKit(h), _) => Backend::Mac(mac::Transfer::new(h.ns_view)),
            #[cfg(all(unix, not(target_os = "macos")))]
            (RawWindowHandle::Xlib(h), RawDisplayHandle::Xlib(dpy)) => match dpy.display {
                Some(display) => Backend::X11(x11::Transfer::new(display, h.window as u32)),
                None => Backend::Unavailable("the Xlib display handle is empty"),
            },
            #[cfg(all(unix, not(target_os = "macos")))]
            (RawWindowHandle::Wayland(h), RawDisplayHandle::Wayland(dpy)) => {
                match wayland::Transfer::new(dpy.display, h.surface) {
                    Ok(t) => Backend::Wayland(t),
                    Err(err) => {
                        tracing::warn!(%err, "cannot bind the Wayland seat for drag and drop");
                        Backend::Unavailable("the Wayland seat or data device manager is missing")
                    }
                }
            }
            _ => Backend::Unavailable("unknown window system"),
        }
    }
}

/// Files for the drag tests in a folder of their own, removed when dropped (a failing test's
/// included).
#[cfg(all(test, not(target_os = "macos")))]
struct TestFiles {
    dir: PathBuf,
    paths: Vec<PathBuf>,
}

#[cfg(all(test, not(target_os = "macos")))]
impl TestFiles {
    fn new(tag: &str) -> TestFiles {
        let dir = std::env::temp_dir().join(format!("lighter-transfer-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<PathBuf> = ["one.min.png", "two €.min.pdf"].iter().map(|n| dir.join(n)).collect();
        for path in &paths {
            std::fs::write(path, b"lighter").unwrap();
        }
        TestFiles { dir, paths }
    }
}

#[cfg(all(test, not(target_os = "macos")))]
impl Drop for TestFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The first path that is relative (every backend needs absolute paths) or names nothing.
fn first_bad(paths: &[PathBuf]) -> Option<&Path> {
    paths.iter().map(PathBuf::as_path).find(|p| !p.is_absolute() || !p.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_signatures() {
        assert_eq!(ImageFormat::sniff(b"\x89PNG\r\n\x1a\n\0\0"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::sniff(b"\xff\xd8\xff\xe0"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageFormat::WebP));
        assert_eq!(ImageFormat::sniff(b"GIF89a.."), Some(ImageFormat::Gif));
        assert_eq!(ImageFormat::sniff(b"II*\0...."), Some(ImageFormat::Tiff));
        assert_eq!(ImageFormat::sniff(b"\0\0\0\x1cftypavif\0\0\0\0mif1miaf"), Some(ImageFormat::Avif));
        assert_eq!(ImageFormat::sniff(b"\0\0\0\x18ftypheic\0\0\0\0mif1"), Some(ImageFormat::Heic));
        assert_eq!(ImageFormat::sniff(b"\0\0\0\x14ftypmp42\0\0\0\0"), None);
        assert_eq!(ImageFormat::sniff(b"\xff\x0a\xfa"), Some(ImageFormat::Jxl));
        assert_eq!(ImageFormat::sniff(b"BM"), None);
        assert_eq!(ImageFormat::sniff(b""), None);
    }

    #[test]
    fn checked_trusts_the_bytes_over_the_label() {
        let png = b"\x89PNG\r\n\x1a\n".to_vec();
        assert_eq!(ClipboardImage::checked(ImageFormat::Jpeg, png.clone()).map(|i| i.format), Some(ImageFormat::Png));
        assert!(ClipboardImage::checked(ImageFormat::Png, b"not an image".to_vec()).is_none());
    }

    #[test]
    fn relative_and_missing_paths_are_refused() {
        let dir = std::env::temp_dir();
        let missing = dir.join("lighter-transfer-no-such-file.png");
        assert_eq!(first_bad(std::slice::from_ref(&dir)), None);
        assert_eq!(first_bad(&[dir.clone(), PathBuf::from("b.png")]), Some(Path::new("b.png")));
        assert_eq!(first_bad(&[dir, missing.clone()]), Some(missing.as_path()));
    }
}
