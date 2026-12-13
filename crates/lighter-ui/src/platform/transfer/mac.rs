//! macOS. Drag-out begins an `NSDraggingSession` from winit's view with one `NSDraggingItem`
//! per file (an `NSURL` pasteboard writer showing the file's Finder icon); the source offers a
//! copy outside the app and nothing inside it. The clipboard is the general `NSPasteboard`
//! (usable from any thread), on a transfer thread so that a large image or its TIFF conversion
//! never holds up a frame: file URLs, or an image in its own type plus TIFF for applications
//! that read nothing else.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSBitmapImageRep, NSDragOperation, NSDraggingContext, NSDraggingFormation, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSEventType, NSPasteboard, NSPasteboardTypeTIFF,
    NSPasteboardURLReadingFileURLsOnlyKey, NSPasteboardWriting, NSView, NSWorkspace,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString, NSURL};

use super::{
    ClipboardContent, ClipboardImage, DragDone, DragOutcome, ImageFormat, MAX_CLIPBOARD_BYTES, ReadDone, TransferError,
    WriteDone,
};

/// Side of a dragged file icon, in points.
const ICON: f64 = 64.0;
/// Icons are drawn for this many files; the rest reuse the last one (the pile shows a few).
const ICONS: usize = 16;

pub struct Transfer {
    view: NonNull<c_void>,
    /// The source of the current (or last) drag; AppKit does not retain it.
    source: Option<Retained<DragSource>>,
    /// The clipboard thread, started on first use; it ends when this sender is dropped.
    clipboard: Option<mpsc::Sender<Job>>,
}

enum Job {
    Read(ReadDone),
    Write(ClipboardContent, WriteDone),
}

impl Job {
    fn run(self) {
        autoreleasepool(|_| match self {
            Job::Read(done) => done(read()),
            Job::Write(content, done) => done(write(&content)),
        });
    }

    fn fail(self, err: TransferError) {
        match self {
            Job::Read(done) => done(Err(err)),
            Job::Write(_, done) => done(Err(err)),
        }
    }
}

impl Transfer {
    pub fn new(view: NonNull<c_void>) -> Transfer {
        Transfer { view, source: None, clipboard: None }
    }

    pub fn drag_files(&mut self, files: &[PathBuf], done: DragDone) -> Result<(), TransferError> {
        let mtm = MainThreadMarker::new().ok_or(TransferError::Unsupported("AppKit drags start on the main thread"))?;
        if self.source.as_ref().is_some_and(|s| s.ivars().borrow().is_some()) {
            return Err(TransferError::Busy);
        }
        if NSEvent::pressedMouseButtons() == 0 {
            return Err(TransferError::NoPress);
        }
        // SAFETY: winit's live NSView for this window, used on the main thread.
        let view: &NSView = unsafe { self.view.cast::<NSView>().as_ref() };
        let event = drag_event(mtm, view).ok_or(TransferError::NoPress)?;
        let at = view.convertPoint_fromView(event.locationInWindow(), None);
        let workspace = NSWorkspace::sharedWorkspace();
        let mut icon = None;
        let items: Vec<Retained<NSDraggingItem>> = files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                let path = ns_path(file);
                let url = NSURL::fileURLWithPath(&path);
                let writer = ProtocolObject::<dyn NSPasteboardWriting>::from_ref(&*url);
                let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
                if i < ICONS || icon.is_none() {
                    icon = Some(workspace.iconForFile(&path));
                }
                // Slightly fanned out under the pointer; the pile formation stacks them.
                let offset = (i.min(4) as f64) * 3.0;
                let frame = NSRect::new(
                    NSPoint::new(at.x - ICON / 2.0 + offset, at.y - ICON / 2.0 - offset),
                    NSSize::new(ICON, ICON),
                );
                let contents: Option<&AnyObject> = icon.as_deref().map(|i| -> &AnyObject { i });
                // SAFETY: an NSImage is valid dragging contents.
                unsafe { item.setDraggingFrame_contents(frame, contents) };
                item
            })
            .collect();
        let source = DragSource::new(mtm, done);
        let session: Retained<NSDraggingSession> = view.beginDraggingSessionWithItems_event_source(
            &NSArray::from_retained_slice(&items),
            &event,
            ProtocolObject::from_ref(&*source),
        );
        session.setAnimatesToStartingPositionsOnCancelOrFail(true);
        session.setDraggingFormation(NSDraggingFormation::Pile);
        self.source = Some(source);
        Ok(())
    }

    pub fn read_clipboard(&mut self, done: ReadDone) {
        self.run(Job::Read(done));
    }

    pub fn write_clipboard(&mut self, content: ClipboardContent, done: WriteDone) {
        self.run(Job::Write(content, done));
    }

    /// Queues `job` on the clipboard thread (one thread keeps reads and writes in order).
    fn run(&mut self, job: Job) {
        let job = match &self.clipboard {
            Some(jobs) => match jobs.send(job) {
                Ok(()) => return,
                // The thread is gone (a callback panicked): start another.
                Err(mpsc::SendError(job)) => job,
            },
            None => job,
        };
        let (jobs, queue) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("lighter-clipboard".into())
            .spawn(move || queue.into_iter().for_each(Job::run));
        match spawned {
            Ok(_) => {
                // A fresh channel whose receiver is alive cannot refuse.
                let _ = jobs.send(job);
                self.clipboard = Some(jobs);
            }
            Err(e) => job.fail(TransferError::Os(format!("cannot start the clipboard thread: {e}"))),
        }
    }
}

fn ns_path(path: &Path) -> Retained<NSString> {
    NSString::from_str(&path.to_string_lossy())
}

/// The mouse event the drag continues: the one being handled (winit calls the app from inside
/// it), else one made at the pointer for the view's window.
fn drag_event(mtm: MainThreadMarker, view: &NSView) -> Option<Retained<NSEvent>> {
    let mouse = [
        NSEventType::LeftMouseDown,
        NSEventType::LeftMouseDragged,
        NSEventType::RightMouseDown,
        NSEventType::RightMouseDragged,
        NSEventType::OtherMouseDown,
        NSEventType::OtherMouseDragged,
    ];
    if let Some(event) = NSApplication::sharedApplication(mtm).currentEvent()
        && mouse.contains(&event.r#type())
    {
        return Some(event);
    }
    let window = view.window()?;
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDragged,
        window.mouseLocationOutsideOfEventStream(),
        NSEvent::modifierFlags_class(),
        objc2_foundation::NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        1,
        1.0,
    )
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; DragSource does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LighterDragSource"]
    #[ivars = RefCell<Option<DragDone>>]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(&self, _session: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
            // The slab never takes its own outputs back.
            if context == NSDraggingContext::WithinApplication { NSDragOperation::None } else { NSDragOperation::Copy }
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _at: NSPoint, operation: NSDragOperation) {
            let done = self.ivars().borrow_mut().take();
            if let Some(done) = done {
                done(if operation.contains(NSDragOperation::Copy) { DragOutcome::Copied } else { DragOutcome::Cancelled });
            }
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker, done: DragDone) -> Retained<DragSource> {
        let this = DragSource::alloc(mtm).set_ivars(RefCell::new(Some(done)));
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Uniform type identifiers of the encodings, in read order.
fn uti(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "public.png",
        ImageFormat::Jpeg => "public.jpeg",
        ImageFormat::WebP => "org.webmproject.webp",
        ImageFormat::Gif => "com.compuserve.gif",
        ImageFormat::Avif => "public.avif",
        ImageFormat::Jxl => "public.jpeg-xl",
        ImageFormat::Heic => "public.heic",
        ImageFormat::Tiff => "public.tiff",
    }
}

pub(crate) fn pasteboard_files(board: &NSPasteboard) -> Vec<PathBuf> {
    let classes = NSArray::from_slice(&[NSURL::class()]);
    let yes = NSNumber::numberWithBool(true);
    let yes: &AnyObject = &yes;
    // SAFETY: an AppKit constant, initialized before any code runs.
    let key = unsafe { NSPasteboardURLReadingFileURLsOnlyKey };
    let options = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[yes]);
    // SAFETY: NSURL reads from the pasteboard; the option's value is the NSNumber it requires.
    let urls = unsafe { board.readObjectsForClasses_options(&classes, Some(&options)) };
    urls.iter()
        .flat_map(|list| list.iter())
        .filter_map(|object| object.downcast::<NSURL>().ok())
        .filter_map(|url| url.path())
        .map(|path| PathBuf::from(path.to_string()))
        .collect()
}

fn read() -> Result<Option<ClipboardContent>, TransferError> {
    let board = NSPasteboard::generalPasteboard();
    let files = pasteboard_files(&board);
    if !files.is_empty() {
        return Ok(Some(ClipboardContent::Files(files)));
    }
    let types: Vec<String> = board.types().iter().flat_map(|t| t.iter()).map(|t| t.to_string()).collect();
    for format in ImageFormat::READ_ORDER {
        let kind = uti(format);
        if !types.iter().any(|t| t == kind) {
            continue;
        }
        let Some(data) = board.dataForType(&NSString::from_str(kind)) else { continue };
        if data.len() > MAX_CLIPBOARD_BYTES {
            return Err(TransferError::TooLarge);
        }
        let image = if format == ImageFormat::Tiff { tiff_to_png(&data) } else { Some(data.to_vec()) };
        if let Some(image) = image.and_then(|bytes| ClipboardImage::checked(format_of(format), bytes)) {
            return Ok(Some(ClipboardContent::Image(image)));
        }
    }
    // SAFETY: AppKit's static text pasteboard type.
    let kind = unsafe { objc2_app_kit::NSPasteboardTypeString };
    if let Some(value) = board.stringForType(kind) {
        let text = value.to_string();
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(TransferError::TooLarge);
        }
        return Ok((!text.is_empty()).then_some(ClipboardContent::Text(text)));
    }
    Ok(None)
}

/// TIFF on the clipboard (screenshots, most Cocoa apps) is read as PNG.
fn format_of(format: ImageFormat) -> ImageFormat {
    if format == ImageFormat::Tiff { ImageFormat::Png } else { format }
}

fn tiff_to_png(tiff: &NSData) -> Option<Vec<u8>> {
    let rep = NSBitmapImageRep::imageRepWithData(tiff)?;
    let properties = NSDictionary::new();
    // SAFETY: an empty property dictionary is valid for every file type.
    let png =
        unsafe { rep.representationUsingType_properties(objc2_app_kit::NSBitmapImageFileType::PNG, &properties) }?;
    Some(png.to_vec())
}

fn write(content: &ClipboardContent) -> Result<(), TransferError> {
    let board = NSPasteboard::generalPasteboard();
    board.clearContents();
    let written = match content {
        ClipboardContent::Text(text) => {
            // SAFETY: AppKit's static pasteboard type.
            let kind = unsafe { objc2_app_kit::NSPasteboardTypeString };
            board.setString_forType(&NSString::from_str(text), kind)
        }
        ClipboardContent::Files(files) => {
            let urls: Vec<Retained<NSURL>> = files.iter().map(|f| NSURL::fileURLWithPath(&ns_path(f))).collect();
            let writers: Vec<&ProtocolObject<dyn NSPasteboardWriting>> =
                urls.iter().map(|u| ProtocolObject::from_ref(&**u)).collect();
            board.writeObjects(&NSArray::from_slice(&writers))
        }
        ClipboardContent::Image(image) => {
            let data = NSData::with_bytes(&image.bytes);
            let mut written = board.setData_forType(Some(&data), &NSString::from_str(uti(image.format)));
            if image.format != ImageFormat::Tiff
                && let Some(tiff) = NSBitmapImageRep::imageRepWithData(&data).and_then(|rep| rep.TIFFRepresentation())
            {
                // SAFETY: AppKit's static pasteboard type.
                written |= board.setData_forType(Some(&tiff), unsafe { NSPasteboardTypeTIFF });
            }
            written
        }
    };
    if written { Ok(()) } else { Err(TransferError::Os("the pasteboard refused the content".into())) }
}
