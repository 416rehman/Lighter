//! Native PDF-to-image page rasterizer:
//! - Windows: `Windows.Data.Pdf` WinRT API (built into Windows 10/11)
//! - macOS: CoreGraphics + ImageIO frameworks
//! - Linux: `pdftoppm`, `mutool`, or `gs` CLI tools

use std::fs;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::host::HostServices;
use lighter_plugin_sdk::{CodecError, ProgressSink};

use super::pages::{absolute, publish, staging};
use super::{io_error, qpdf};
use crate::limits;
use crate::util::check_cancel;

const PREVIEW_EDGE: u32 = 1024;

/// Raster output format produced by [`pdf_to_images`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
        }
    }
}

#[derive(Clone, Copy)]
enum Pages {
    All { dpi: u32 },
    Preview { page: u32 },
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl Pages {
    fn indices(self, count: u32) -> std::ops::Range<u32> {
        match self {
            Self::All { .. } => 0..count,
            Self::Preview { page } => page.saturating_sub(1)..page.min(count),
        }
    }

    fn scale(self, width: f64, height: f64, units: f64) -> f64 {
        match self {
            Self::All { dpi } => f64::from(dpi) / units,
            Self::Preview { .. } => f64::from(PREVIEW_EDGE) / width.max(height).max(1.0),
        }
    }
}

/// Render a single one-based page at a bounded size in a private preview directory.
pub fn preview_page(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    pdf_path: &Path,
    out_dir: &Path,
    page: u32,
) -> Result<Vec<PathBuf>, CodecError> {
    if page == 0 {
        return Err(CodecError::Other("Page numbers start at 1".into()));
    }
    render(host, sink, pdf_path, out_dir, ImageFormat::Png, Pages::Preview { page })
}

/// Renders every page of `pdf_path` into `out_dir` at `dpi` without overwriting existing files.
pub fn pdf_to_images(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    pdf_path: &Path,
    out_dir: &Path,
    format: ImageFormat,
    dpi: u32,
) -> Result<Vec<PathBuf>, CodecError> {
    render(host, sink, pdf_path, out_dir, format, Pages::All { dpi: dpi.clamp(36, 600) })
}

fn render(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    pdf_path: &Path,
    out_dir: &Path,
    format: ImageFormat,
    pages: Pages,
) -> Result<Vec<PathBuf>, CodecError> {
    check_cancel(sink)?;
    let pdf_path = absolute(pdf_path)?;
    let out_dir = absolute(out_dir)?;
    let name = pdf_path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let stem = pdf_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "page".to_owned());

    match qpdf::protection_with(host, &pdf_path, sink) {
        Ok(qpdf::Protection::Password) => {
            return Err(CodecError::Unsupported(format!("Unlock {name} before converting its pages")));
        }
        Ok(qpdf::Protection::None | qpdf::Protection::Encrypted) | Err(CodecError::EngineUnavailable(_)) => {}
        Err(e) => return Err(e),
    }

    let meta = fs::metadata(&pdf_path).map_err(io_error)?;
    if meta.len() > limits::MAX_DOCUMENT_BYTES {
        return Err(CodecError::LimitExceeded(format!("{name} exceeds the maximum document size")));
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let pdf_bytes = fs::read(&pdf_path).map_err(io_error)?;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let pdf_bytes = [];
    fs::create_dir_all(&out_dir).map_err(io_error)?;
    let work = staging(&out_dir.join(".lighter-render-anchor"))?;
    let ext = format.extension();
    let mut staged = Vec::new();
    // Keep at most one rendered page in memory. Don't publish partial work on cancel.
    render_pages(&pdf_bytes, &pdf_path, &name, format, pages, sink, &mut |bytes| {
        check_cancel(sink)?;
        let temp = work.path().join(format!("page-{}.{ext}", staged.len() + 1));
        fs::write(&temp, bytes).map_err(io_error)?;
        staged.push(temp);
        Ok(())
    })?;
    if staged.is_empty() {
        return Err(CodecError::Unsupported(format!("{name} has no pages")));
    }
    check_cancel(sink)?;
    let width = staged.len().to_string().len().max(2);
    let mut saved = Vec::with_capacity(staged.len());
    for (idx, temp) in staged.into_iter().enumerate() {
        let target = out_dir.join(format!("{stem} - page {:0width$}.{ext}", idx + 1));
        saved.push(publish(temp, &target)?);
    }
    sink.progress(100);
    Ok(saved)
}

#[cfg(target_os = "windows")]
fn render_pages(
    pdf_bytes: &[u8],
    _pdf_path: &Path,
    name: &str,
    format: ImageFormat,
    pages: Pages,
    sink: &dyn ProgressSink,
    write_page: &mut dyn FnMut(&[u8]) -> Result<(), CodecError>,
) -> Result<(), CodecError> {
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Graphics::Imaging::BitmapEncoder;
    use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
    use windows::core::HSTRING;

    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
    const E_WRONG_PASSWORD: i32 = 0x8007_052Bu32 as i32;

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: paired with a successful RoInitialize on this same thread,
            // after dropping every stream and WinRT object below.
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: standard WinRT per-thread initialization on a reusable worker.
    let _apartment = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        Ok(()) => Some(Apartment),
        Err(e) if e.code().0 == RPC_E_CHANGED_MODE => None,
        Err(e) => return Err(CodecError::EngineUnavailable(format!("Windows PDF runtime unavailable: {e}"))),
    };

    let map_err = |ctx: &str, e: windows::core::Error| {
        if e.code().0 == E_WRONG_PASSWORD {
            CodecError::Unsupported(format!("Unlock {name} before converting its pages"))
        } else {
            CodecError::Corrupt(format!("{ctx} ({name}): {e}"))
        }
    };

    let input_stream = InMemoryRandomAccessStream::new().map_err(|e| map_err("Cannot allocate PDF stream", e))?;
    let writer = DataWriter::CreateDataWriter(&input_stream).map_err(|e| map_err("Cannot open PDF writer", e))?;
    writer.WriteBytes(pdf_bytes).map_err(|e| map_err("Cannot buffer PDF bytes", e))?;
    writer.StoreAsync().and_then(|op| op.join()).map_err(|e| map_err("Cannot store PDF stream", e))?;
    let _ = writer.DetachStream();
    input_stream.Seek(0).map_err(|e| map_err("Cannot rewind PDF stream", e))?;

    let doc = match PdfDocument::LoadFromStreamAsync(&input_stream).and_then(|op| op.join()) {
        Ok(doc) => doc,
        Err(first_err) => {
            let _ = input_stream.Seek(0);
            match PdfDocument::LoadFromStreamWithPasswordAsync(&input_stream, &HSTRING::new()).and_then(|op| op.join())
            {
                Ok(doc) => doc,
                Err(pw_err) => {
                    if first_err.code().0 == E_WRONG_PASSWORD || pw_err.code().0 == E_WRONG_PASSWORD {
                        return Err(CodecError::Unsupported(format!("Unlock {name} before converting its pages")));
                    }
                    return Err(map_err("Cannot parse PDF", first_err));
                }
            }
        }
    };

    let count = doc.PageCount().map_err(|e| map_err("Cannot read PDF page count", e))?;
    if count == 0 {
        return Err(CodecError::Unsupported(format!("{name} has no pages")));
    }
    let encoder_id = match format {
        ImageFormat::Png => BitmapEncoder::PngEncoderId(),
        ImageFormat::Jpeg => BitmapEncoder::JpegEncoderId(),
    }
    .map_err(|e| map_err("Cannot select image encoder", e))?;

    for i in pages.indices(count) {
        check_cancel(sink)?;
        let page = doc.GetPage(i).map_err(|e| map_err("Cannot open PDF page", e))?;
        let dip_size = page.Size().map_err(|e| map_err("Cannot read PDF page size", e))?;
        let scale = pages.scale(f64::from(dip_size.Width), f64::from(dip_size.Height), 96.0);
        let px_width = ((f64::from(dip_size.Width) * scale).round() as u32).clamp(1, 16_384);
        let options = PdfPageRenderOptions::new().map_err(|e| map_err("Cannot build render options", e))?;
        options.SetDestinationWidth(px_width).map_err(|e| map_err("Cannot set output width", e))?;
        if let Pages::Preview { .. } = pages {
            let px_height = ((f64::from(dip_size.Height) * scale).round() as u32).clamp(1, PREVIEW_EDGE);
            options.SetDestinationHeight(px_height).map_err(|e| map_err("Cannot set preview height", e))?;
        }
        options.SetBitmapEncoderId(encoder_id).map_err(|e| map_err("Cannot set bitmap encoder", e))?;

        let rendered = InMemoryRandomAccessStream::new().map_err(|e| map_err("Cannot create page stream", e))?;
        page.RenderWithOptionsToStreamAsync(&rendered, &options)
            .and_then(|op| op.join())
            .map_err(|e| map_err("Cannot render PDF page", e))?;
        let len = u32::try_from(rendered.Size().map_err(|e| map_err("Cannot measure rendered page", e))?)
            .map_err(|_| CodecError::LimitExceeded("Rendered page exceeds 4 GiB".into()))?;
        rendered.Seek(0).map_err(|e| map_err("Cannot rewind rendered page", e))?;
        let reader = DataReader::CreateDataReader(&rendered).map_err(|e| map_err("Cannot read rendered page", e))?;
        reader.LoadAsync(len).and_then(|op| op.join()).map_err(|e| map_err("Cannot load rendered bytes", e))?;
        let mut bytes = vec![0u8; len as usize];
        reader.ReadBytes(&mut bytes).map_err(|e| map_err("Cannot copy rendered bytes", e))?;
        let _ = reader.DetachStream();
        let _ = page.Close();
        let _ = rendered.Close();
        write_page(&bytes)?;
        sink.progress(((u64::from(i) + 1) * 90 / u64::from(count)) as u8);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn render_pages(
    pdf_bytes: &[u8],
    _pdf_path: &Path,
    name: &str,
    format: ImageFormat,
    pages: Pages,
    sink: &dyn ProgressSink,
    write_page: &mut dyn FnMut(&[u8]) -> Result<(), CodecError>,
) -> Result<(), CodecError> {
    use core::ffi::{c_char, c_void};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    const K_CG_PDF_CROP_BOX: i32 = 1;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataCreate(allocator: *const c_void, bytes: *const u8, length: isize) -> *const c_void;
        fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> *mut c_void;
        fn CFDataGetLength(the_data: *const c_void) -> isize;
        fn CFDataGetBytePtr(the_data: *const c_void) -> *const u8;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external: bool,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDataProviderCreateWithCFData(data: *const c_void) -> *const c_void;
        fn CGPDFDocumentCreateWithProvider(provider: *const c_void) -> *const c_void;
        fn CGPDFDocumentIsEncrypted(document: *const c_void) -> bool;
        fn CGPDFDocumentIsUnlocked(document: *const c_void) -> bool;
        fn CGPDFDocumentUnlockWithPassword(document: *const c_void, password: *const c_char) -> bool;
        fn CGPDFDocumentGetNumberOfPages(document: *const c_void) -> usize;
        fn CGPDFDocumentGetPage(document: *const c_void, page_number: usize) -> *const c_void;
        fn CGPDFPageGetBoxRect(page: *const c_void, box_type: i32) -> CGRect;
        fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *const c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextSetRGBFillColor(c: *mut c_void, r: f64, g: f64, b: f64, a: f64);
        fn CGContextFillRect(c: *mut c_void, rect: CGRect);
        fn CGContextScaleCTM(c: *mut c_void, sx: f64, sy: f64);
        fn CGContextTranslateCTM(c: *mut c_void, tx: f64, ty: f64);
        fn CGContextDrawPDFPage(c: *mut c_void, page: *const c_void);
        fn CGBitmapContextCreateImage(context: *mut c_void) -> *const c_void;
        fn CGContextRelease(c: *mut c_void);
        fn CGColorSpaceRelease(space: *const c_void);
        fn CGImageRelease(image: *const c_void);
        fn CGPDFDocumentRelease(document: *const c_void);
        fn CGDataProviderRelease(provider: *const c_void);
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCreateWithData(
            data: *mut c_void,
            uti: *const c_void,
            count: usize,
            options: *const c_void,
        ) -> *mut c_void;
        fn CGImageDestinationAddImage(dest: *mut c_void, image: *const c_void, properties: *const c_void);
        fn CGImageDestinationFinalize(dest: *mut c_void) -> bool;
    }

    struct CfGuard(*const c_void);
    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: non-null CFTypeRef owned by this scope.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    // SAFETY: CoreFoundation/CoreGraphics/ImageIO calls use valid pointers/handles created and released locally.
    unsafe {
        let cf_data = CFDataCreate(std::ptr::null(), pdf_bytes.as_ptr(), pdf_bytes.len() as isize);
        if cf_data.is_null() {
            return Err(CodecError::Corrupt(format!("Cannot allocate PDF data for {name}")));
        }
        let _cf_data = CfGuard(cf_data);
        let provider = CGDataProviderCreateWithCFData(cf_data);
        if provider.is_null() {
            return Err(CodecError::Corrupt(format!("Cannot open PDF data provider for {name}")));
        }
        let doc = CGPDFDocumentCreateWithProvider(provider);
        CGDataProviderRelease(provider);
        if doc.is_null() {
            return Err(CodecError::Corrupt(format!("Cannot parse {name} as PDF")));
        }
        struct DocGuard(*const c_void);
        impl Drop for DocGuard {
            fn drop(&mut self) {
                unsafe { CGPDFDocumentRelease(self.0) };
            }
        }
        let _doc = DocGuard(doc);
        if CGPDFDocumentIsEncrypted(doc)
            && !CGPDFDocumentIsUnlocked(doc)
            && !CGPDFDocumentUnlockWithPassword(doc, c"".as_ptr())
        {
            return Err(CodecError::Unsupported(format!("Unlock {name} before converting its pages")));
        }
        let count = CGPDFDocumentGetNumberOfPages(doc);
        if count == 0 {
            return Err(CodecError::Unsupported(format!("{name} has no pages")));
        }
        let cs = CGColorSpaceCreateDeviceRGB();
        let uti_bytes = match format {
            ImageFormat::Png => b"public.png".as_slice(),
            ImageFormat::Jpeg => b"public.jpeg".as_slice(),
        };
        let uti =
            CFStringCreateWithBytes(std::ptr::null(), uti_bytes.as_ptr(), uti_bytes.len() as isize, 0x0800_0100, false);
        let _uti = CfGuard(uti);

        for index in pages.indices(count as u32) {
            let page_num = index as usize + 1;
            check_cancel(sink)?;
            let page = CGPDFDocumentGetPage(doc, page_num);
            if page.is_null() {
                CGColorSpaceRelease(cs);
                return Err(CodecError::Corrupt(format!("Missing page {page_num} in {name}")));
            }
            let rect = CGPDFPageGetBoxRect(page, K_CG_PDF_CROP_BOX);
            let scale = pages.scale(rect.size.width, rect.size.height, 72.0);
            let px_w = (rect.size.width * scale).round().clamp(1.0, 16_384.0) as usize;
            let px_h = (rect.size.height * scale).round().clamp(1.0, 16_384.0) as usize;
            let ctx = CGBitmapContextCreate(
                std::ptr::null_mut(),
                px_w,
                px_h,
                8,
                px_w * 4,
                cs,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            if ctx.is_null() {
                CGColorSpaceRelease(cs);
                return Err(CodecError::Other("Cannot create CoreGraphics bitmap context".into()));
            }
            CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
            CGContextFillRect(
                ctx,
                CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: px_w as f64, height: px_h as f64 } },
            );
            CGContextScaleCTM(ctx, scale, scale);
            CGContextTranslateCTM(ctx, -rect.origin.x, -rect.origin.y);
            CGContextDrawPDFPage(ctx, page);
            let image = CGBitmapContextCreateImage(ctx);
            CGContextRelease(ctx);
            if image.is_null() {
                CGColorSpaceRelease(cs);
                return Err(CodecError::Other("Cannot snapshot PDF page image".into()));
            }
            let dest_data = CFDataCreateMutable(std::ptr::null(), 0);
            let dest = CGImageDestinationCreateWithData(dest_data, uti, 1, std::ptr::null());
            CGImageDestinationAddImage(dest, image, std::ptr::null());
            let finalized = CGImageDestinationFinalize(dest);
            CFRelease(dest);
            CGImageRelease(image);
            if !finalized {
                CFRelease(dest_data);
                CGColorSpaceRelease(cs);
                return Err(CodecError::Other("Cannot encode rendered PDF page".into()));
            }
            let len = CFDataGetLength(dest_data) as usize;
            let ptr = CFDataGetBytePtr(dest_data);
            let result = write_page(std::slice::from_raw_parts(ptr, len));
            CFRelease(dest_data);
            if let Err(e) = result {
                CGColorSpaceRelease(cs);
                return Err(e);
            }
            sink.progress((page_num * 90 / count) as u8);
        }
        CGColorSpaceRelease(cs);
        Ok(())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn render_pages(
    _pdf_bytes: &[u8],
    pdf_path: &Path,
    name: &str,
    format: ImageFormat,
    pages: Pages,
    sink: &dyn ProgressSink,
    write_page: &mut dyn FnMut(&[u8]) -> Result<(), CodecError>,
) -> Result<(), CodecError> {
    use std::process::Command;

    let temp = tempfile::Builder::new().prefix(".lighter-pdf-render-").tempdir().map_err(io_error)?;
    let ext = format.extension();
    let (dpi_s, preview) = match pages {
        Pages::All { dpi } => (dpi.to_string(), None),
        Pages::Preview { page } => (String::new(), Some(page.to_string())),
    };
    let edge = PREVIEW_EDGE.to_string();

    let run = |program: &str, args: &[&str]| -> std::io::Result<std::process::Output> {
        Command::new(program).args(args).output()
    };

    let prefix = temp.path().join("page");
    let prefix_s = prefix.to_string_lossy().into_owned();
    let pdf_s = pdf_path.to_string_lossy().into_owned();

    let mut rendered_by_tool = false;
    let pdftoppm_fmt = match format {
        ImageFormat::Png => "-png",
        ImageFormat::Jpeg => "-jpeg",
    };
    let mut args = vec![pdftoppm_fmt];
    if let Some(page) = &preview {
        args.extend(["-f", page, "-l", page, "-scale-to", &edge]);
    } else {
        args.extend(["-r", &dpi_s]);
    }
    args.extend([pdf_s.as_str(), &prefix_s]);
    if let Ok(out) = run("pdftoppm", &args) {
        if out.status.success() {
            rendered_by_tool = true;
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("password") || err.contains("Incorrect password") {
                return Err(CodecError::Unsupported(format!("Unlock {name} before converting its pages")));
            }
        }
    }
    if !rendered_by_tool {
        let mutool_fmt = match format {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
        };
        let pattern = temp.path().join(format!("page-%d.{ext}"));
        let pat_s = pattern.to_string_lossy().into_owned();
        check_cancel(sink)?;
        let mut args = vec!["draw", "-F", mutool_fmt, "-o", &pat_s];
        if let Some(page) = &preview {
            args.extend(["-w", &edge, "-h", &edge, &pdf_s, page]);
        } else {
            args.extend(["-r", &dpi_s, &pdf_s]);
        }
        if let Ok(out) = run("mutool", &args)
            && out.status.success()
        {
            rendered_by_tool = true;
        }
    }
    if !rendered_by_tool {
        let gs_dev = match format {
            ImageFormat::Png => "png16m",
            ImageFormat::Jpeg => "jpeg",
        };
        let pattern = temp.path().join(format!("page-%06d.{ext}"));
        let out_arg = format!("-sOutputFile={}", pattern.display());
        let dev_arg = format!("-sDEVICE={gs_dev}");
        check_cancel(sink)?;
        let mut args = vec!["-dSAFER", "-dBATCH", "-dNOPAUSE", &dev_arg, &out_arg];
        let range = if let Some(page) = &preview {
            vec![
                format!("-dFirstPage={page}"),
                format!("-dLastPage={page}"),
                "-dFIXEDMEDIA".to_owned(),
                "-dPDFFitPage".to_owned(),
                format!("-g{edge}x{edge}"),
            ]
        } else {
            vec![format!("-r{dpi_s}")]
        };
        args.extend(range.iter().map(String::as_str));
        args.push(&pdf_s);
        if let Ok(out) = run("gs", &args)
            && out.status.success()
        {
            rendered_by_tool = true;
        }
    }
    if !rendered_by_tool {
        return Err(CodecError::EngineUnavailable(
            "PDF to image conversion on Linux requires pdftoppm (poppler-utils), mutool, or gs.".into(),
        ));
    }

    let mut files: Vec<PathBuf> = fs::read_dir(temp.path())
        .map_err(io_error)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)))
        .collect();
    // mutool does not zero-pad file names (page-10 follows page-9).
    files.sort_by_key(|file| {
        file.file_stem().and_then(|s| s.to_str()).and_then(|s| s.rsplit('-').next()?.parse::<u32>().ok())
    });
    let total = files.len();
    for (idx, file) in files.into_iter().enumerate() {
        check_cancel(sink)?;
        write_page(&fs::read(file).map_err(io_error)?)?;
        sink.progress(((idx + 1) * 90 / total.max(1)) as u8);
    }
    Ok(())
}
