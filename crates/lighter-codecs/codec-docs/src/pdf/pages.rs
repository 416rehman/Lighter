//! Page-level PDF edits. Call from a worker thread. qpdf runs in the normal tool
//! sandbox and sees only the inputs and a private staging directory. Publication
//! never replaces a file, even if the chosen name is an input or appears mid-job.
//!
//! These are new documents, not smaller copies. Starting with an empty catalog
//! avoids carrying unrelated attachments and document metadata into an extract.
//! Bookmarks and digital signatures are not preserved. Protected inputs are refused.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::ZlibEncoder;

use lighter_plugin_sdk::host::HostServices;
use lighter_plugin_sdk::{CodecError, ProgressSink};
use tempfile::{TempDir, TempPath};

use super::{io_error, qpdf};
use crate::util::check_cancel;

/// A source and its ordered page selection. An empty selection includes every page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    pub pages: String,
}

/// Count a selection without reading a file. Pages are 1-based, commas preserve
/// order and repeats, and inclusive ranges must ascend. Empty or "all" selects all.
pub fn selected_count(pages: &str, total: u32) -> Result<u32, CodecError> {
    selection(pages, total).map(|(_, count)| count)
}

/// Original 1-based page numbers, in export order. Keep ranges compact, including
/// when a file contains a large number of pages or the same range occurs twice.
pub fn page_numbers(pages: &str, total: u32) -> Result<impl Iterator<Item = u32>, CodecError> {
    let mut ranges = Vec::new();
    parse_selection(pages, total, |first, last| ranges.push(first..=last))?;
    Ok(ranges.into_iter().flatten())
}

fn selection(pages: &str, total: u32) -> Result<(String, u32), CodecError> {
    parse_selection(pages, total, |_, _| {})
}

fn parse_selection(pages: &str, total: u32, mut visit: impl FnMut(u32, u32)) -> Result<(String, u32), CodecError> {
    if total == 0 {
        return Err(CodecError::Unsupported("The PDF contains no pages".into()));
    }
    let pages = pages.trim();
    if pages.is_empty() || pages.eq_ignore_ascii_case("all") {
        visit(1, total);
        return Ok((String::new(), total));
    }
    let invalid = || {
        CodecError::Other(if total == 1 {
            "This PDF has only one page. Choose page 1.".into()
        } else {
            format!("Choose pages from 1 to {total}")
        })
    };
    let number = |value: &str| {
        let s = value.trim();
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse::<u32>().ok().filter(|n| (1..=total).contains(n)).ok_or_else(invalid)
    };
    let mut canonical = String::new();
    let mut count = 0u32;
    for part in pages.split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let first = number(a)?;
        let last = number(b)?;
        if first > last {
            return Err(CodecError::Other("A page range must start before it ends".into()));
        }
        count = count.checked_add(last - first + 1).ok_or_else(too_many_pages)?;
        visit(first, last);
        if !canonical.is_empty() {
            canonical.push(',');
        }
        canonical.push_str(&first.to_string());
        if last != first {
            canonical.push('-');
            canonical.push_str(&last.to_string());
        }
    }
    Ok((canonical, count))
}

fn too_many_pages() -> CodecError {
    CodecError::LimitExceeded("Too many selected pages for one PDF".into())
}

pub(crate) fn absolute(path: &Path) -> Result<PathBuf, CodecError> {
    std::path::absolute(path).map_err(io_error)
}

/// Read the actual page count and reject inputs that would lose protection on export.
pub fn page_count(host: &dyn HostServices, sink: &dyn ProgressSink, path: &Path) -> Result<u32, CodecError> {
    check_cancel(sink)?;
    let path = absolute(path)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let protected = || CodecError::Unsupported(format!("Unlock {name} before working with its pages"));
    if qpdf::protection_with(host, &path, sink)? == qpdf::Protection::Password {
        return Err(protected());
    }
    let args = vec!["--password=".into(), "--show-npages".into(), path.as_os_str().to_owned()];
    let result = qpdf::run_with(host, args, &[&path], None, sink)?;
    if !matches!(result.exit_code, 0 | 3) {
        return Err(if String::from_utf8_lossy(&result.stderr).contains("password") {
            protected()
        } else {
            CodecError::Corrupt(format!("Cannot read pages from {name}"))
        });
    }
    let text = String::from_utf8_lossy(&result.stdout);
    let count = text
        .lines()
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| CodecError::Corrupt(format!("Missing page count for {name}")))?;
    if count == 0 {
        return Err(CodecError::Unsupported(format!("{name} has no pages")));
    }
    Ok(count)
}

struct Plan {
    path: PathBuf,
    range: String,
    count: u32,
}

/// Extract from one source, or combine multiple sources in the order given.
/// Returns the actual destination, with a numeric suffix if the name was in use.
pub fn combine(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    sources: &[Source],
    output: &Path,
) -> Result<PathBuf, CodecError> {
    if sources.is_empty() {
        return Err(CodecError::Other("Choose at least one PDF".into()));
    }
    let mut counts = HashMap::new();
    let mut plans = Vec::new();
    sink.progress(0);
    for source in sources {
        check_cancel(sink)?;
        let path = absolute(&source.path)?;
        let pages = match counts.get(&path) {
            Some(&pages) => pages,
            None => {
                let pages = page_count(host, sink, &path)?;
                counts.insert(path.clone(), pages);
                pages
            }
        };
        let (range, count) = selection(&source.pages, pages)?;
        plans.push(Plan { path, range, count });
        sink.progress((25 * plans.len() / sources.len()) as u8);
    }
    let output = destination(output)?;
    let stage = staging(&output)?;
    let temp = stage.path().join("output.pdf");
    render(host, sink, &plans, &temp, false)?;
    sink.progress(95);
    check_cancel(sink)?;
    let result = publish(temp, &output)?;
    sink.progress(100);
    Ok(result)
}

/// Produce one new PDF for each (selection, destination) pair. With no pairs,
/// write a separate PDF for every page next to the original. All ranges are
/// checked and all files are staged before any output becomes visible.
pub fn split(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    input: &Path,
    outputs: &[(String, PathBuf)],
) -> Result<Vec<PathBuf>, CodecError> {
    let path = absolute(input)?;
    sink.progress(0);
    let total = page_count(host, sink, &path)?;
    let mut pending = Vec::new();
    let mut stages = Vec::new();
    sink.progress(10);
    if outputs.is_empty() {
        let stage = staging(&path)?;
        let pattern = stage.path().join("page.pdf");
        // qpdf treats %d anywhere in the output path as a substitution.
        if pattern.as_os_str().as_encoded_bytes().windows(2).any(|pair| pair == b"%d") {
            return Err(CodecError::Other("Choose a folder without %d in its name".into()));
        }
        let source = Plan { path: path.clone(), range: String::new(), count: total };
        render(host, sink, &[source], &pattern, true)?;
        let width = total.to_string().len();
        let digits = width.max(2);
        for page in 1..=total {
            check_cancel(sink)?;
            let temp = stage.path().join(format!("page-{page:0width$}.pdf"));
            let mut name = path.file_stem().unwrap_or_default().to_os_string();
            name.push(format!(" - page {page:0digits$}.pdf"));
            pending.push((temp, path.with_file_name(name)));
        }
        stages.push(stage);
    } else {
        let edits = outputs
            .iter()
            .map(|(pages, output)| {
                let (range, count) = selection(pages, total)?;
                Ok((Plan { path: path.clone(), range, count }, destination(output)?))
            })
            .collect::<Result<Vec<_>, CodecError>>()?;
        for (source, output) in edits {
            check_cancel(sink)?;
            let stage = staging(&output)?;
            let temp = stage.path().join("output.pdf");
            render(host, sink, &[source], &temp, false)?;
            pending.push((temp, output));
            stages.push(stage);
            sink.progress((10 + 80 * pending.len() / outputs.len()) as u8);
        }
    }
    // For a large split use one qpdf process. Verify that each numbered file
    // was written before publishing the first, without spawning per-page checks.
    for (temp, _) in &pending {
        check_cancel(sink)?;
        let mut magic = [0; 5];
        fs::File::open(temp).and_then(|mut f| f.read_exact(&mut magic)).map_err(io_error)?;
        if &magic != b"%PDF-" {
            return Err(CodecError::Tool("Incomplete PDF output".into()));
        }
    }
    check_cancel(sink)?;
    sink.progress(95);
    let mut saved = Vec::new();
    for (temp, output) in pending {
        match publish(temp, &output) {
            Ok(path) => saved.push(path),
            Err(e) if !saved.is_empty() => {
                return Err(CodecError::Io(format!("{} PDFs saved before the error: {e}", saved.len())));
            }
            Err(e) => return Err(e),
        }
    }
    sink.progress(100);
    Ok(saved)
}

fn render(
    host: &dyn HostServices,
    sink: &dyn ProgressSink,
    sources: &[Plan],
    temp: &Path,
    separate: bool,
) -> Result<(), CodecError> {
    check_cancel(sink)?;
    let mut args: Vec<OsString> = vec!["--empty".into(), "--pages".into()];
    let mut expected = 0u32;
    let mut reads = Vec::new();
    for source in sources {
        let mut file = OsString::from("--file=");
        file.push(&source.path);
        args.push(file);
        args.push("--password=".into());
        reads.push(source.path.as_path());
        if !source.range.is_empty() {
            args.push(format!("--range={}", source.range).into());
        }
        expected = expected.checked_add(source.count).ok_or_else(too_many_pages)?;
    }
    args.extend(["--".into(), "--decrypt".into(), "--decode-level=none".into()]);
    if separate {
        args.push("--split-pages".into());
    }
    args.push(temp.as_os_str().to_owned());
    let result = qpdf::run_with(host, args, &reads, temp.parent(), sink)?;
    if !matches!(result.exit_code, 0 | 3) {
        return Err(CodecError::Tool("Could not assemble the selected PDF pages".into()));
    }
    if !separate {
        check_cancel(sink)?;
        let args = vec!["--check".into(), "--show-npages".into(), temp.as_os_str().to_owned()];
        let checked = qpdf::run_with(host, args, &[temp], None, sink)?;
        let count = String::from_utf8_lossy(&checked.stdout).lines().last().and_then(|s| s.trim().parse().ok());
        if !matches!(checked.exit_code, 0 | 3) || count != Some(expected) {
            return Err(CodecError::Tool("The new PDF failed validation".into()));
        }
    }
    Ok(())
}

fn destination(output: &Path) -> Result<PathBuf, CodecError> {
    if output.file_name().is_none() {
        return Err(CodecError::Other("Choose a name for the new PDF".into()));
    }
    let mut path = absolute(output)?;
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
        path.as_mut_os_string().push(".pdf");
    }
    Ok(path)
}

pub(crate) fn staging(output: &Path) -> Result<TempDir, CodecError> {
    let parent = output.parent().ok_or_else(|| CodecError::Io("Missing output folder".into()))?;
    tempfile::Builder::new().prefix(".lighter-pdf-").tempdir_in(parent).map_err(io_error)
}

/// Decoded RGBA8 image used as one PDF page by [`write_images_pdf_pages`].
#[derive(Debug, Clone)]
pub struct PdfPageImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

const MAX_IMAGE_PDF_POINTS: f64 = 14_400.0;

/// Combines one or more image files into a multi-page PDF without overwriting existing files.
pub fn write_images_pdf(images: &[PathBuf], output: &Path, sink: &dyn ProgressSink) -> Result<PathBuf, CodecError> {
    check_cancel(sink)?;
    if images.is_empty() {
        return Err(CodecError::Other("Choose at least one image".into()));
    }
    let mut decoded = Vec::with_capacity(images.len());
    for (i, path) in images.iter().enumerate() {
        check_cancel(sink)?;
        let abs = absolute(path)?;
        let bytes = fs::read(&abs).map_err(io_error)?;
        let ext = abs.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        let img = codec_images::display::decode_for_display(&bytes, &ext).map_err(|e| match e {
            codec_images::display::DisplayError::Unsupported => {
                CodecError::Unsupported(format!("{} is not a supported image format", abs.display()))
            }
            codec_images::display::DisplayError::NeedsSandbox(fmt) => {
                CodecError::Unsupported(format!("{fmt} cannot be combined directly here"))
            }
            codec_images::display::DisplayError::LimitExceeded(m) => CodecError::LimitExceeded(m),
            codec_images::display::DisplayError::Corrupt(m) => CodecError::Corrupt(m),
        })?;
        let (width, height) = img.dimensions();
        decoded.push(PdfPageImage { width, height, rgba: img.into_raw() });
        sink.progress(((i + 1) * 40 / images.len()) as u8);
    }
    write_images_pdf_pages(&decoded, output, sink)
}

/// Writes decoded RGBA8 pages into a single multi-page PDF without overwriting existing files.
pub fn write_images_pdf_pages(
    pages: &[PdfPageImage],
    output: &Path,
    sink: &dyn ProgressSink,
) -> Result<PathBuf, CodecError> {
    check_cancel(sink)?;
    if pages.is_empty() {
        return Err(CodecError::Other("Choose at least one image".into()));
    }
    let output = destination(output)?;
    let work = staging(&output)?;

    struct EncodedPage {
        width: u32,
        height: u32,
        pw: f64,
        ph: f64,
        color_space: &'static str,
        filter: &'static str,
        stream: Vec<u8>,
        smask: Option<Vec<u8>>,
    }

    let mut encoded = Vec::with_capacity(pages.len());
    for (i, page) in pages.iter().enumerate() {
        check_cancel(sink)?;
        let expected = page
            .width
            .checked_mul(page.height)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| CodecError::LimitExceeded("Image page dimensions overflow".into()))?
            as usize;
        if page.width == 0 || page.height == 0 || page.rgba.len() != expected {
            return Err(CodecError::Corrupt("Invalid RGBA image page buffer".into()));
        }
        let has_alpha = page.rgba.chunks_exact(4).any(|p| p[3] != 255);
        let gray = page.rgba.chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2]);
        let pixels = (page.width as usize) * (page.height as usize);
        let mut color = Vec::with_capacity(if gray { pixels } else { pixels * 3 });
        let mut alpha = if has_alpha { Vec::with_capacity(pixels) } else { Vec::new() };
        for p in page.rgba.chunks_exact(4) {
            color.push(p[0]);
            if !gray {
                color.push(p[1]);
                color.push(p[2]);
            }
            if has_alpha {
                alpha.push(p[3]);
            }
        }
        let flate = zlib_bytes(&color)?;
        let smask = if has_alpha { Some(zlib_bytes(&alpha)?) } else { None };
        let (filter, stream) = if !has_alpha
            && !gray
            && pixels > 65_536
            && let (Ok(w16), Ok(h16)) = (u16::try_from(page.width), u16::try_from(page.height))
        {
            let mut jpg = Vec::with_capacity(flate.len() / 2 + 1024);
            let mut enc = jpeg_encoder::Encoder::new(&mut jpg, 90);
            enc.set_optimized_huffman_tables(true);
            if enc.encode(&color, w16, h16, jpeg_encoder::ColorType::Rgb).is_ok() && jpg.len() < flate.len() {
                ("DCTDecode", jpg)
            } else {
                ("FlateDecode", flate)
            }
        } else {
            ("FlateDecode", flate)
        };
        let scale = (MAX_IMAGE_PDF_POINTS / f64::from(page.width.max(page.height))).min(1.0);
        let round2 = |v: f64| ((v * 100.0).round() / 100.0).max(1.0);
        let (pw, ph) = (round2(f64::from(page.width) * scale), round2(f64::from(page.height) * scale));
        encoded.push(EncodedPage {
            width: page.width,
            height: page.height,
            pw,
            ph,
            color_space: if gray { "DeviceGray" } else { "DeviceRGB" },
            filter,
            stream,
            smask,
        });
        sink.progress(40 + ((i + 1) * 50 / pages.len()) as u8);
    }

    // Object 1: Catalog, Object 2: Pages, then 3 or 4 objects per page (Page, Contents, Image, optional SMask).
    let mut page_ids = Vec::with_capacity(encoded.len());
    let mut next_id = 3usize;
    for p in &encoded {
        page_ids.push(next_id);
        next_id += if p.smask.is_some() { 4 } else { 3 };
    }
    let total_objects = next_id - 1;
    let mut offsets = vec![0usize; total_objects + 1];
    let mut pdf = Vec::with_capacity(encoded.iter().map(|p| p.stream.len() + 512).sum());
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let push_bytes_obj = |buf: &mut Vec<u8>, offsets: &mut [usize], id: usize, body: &[u8]| {
        offsets[id] = buf.len();
        buf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        buf.extend_from_slice(body);
        buf.extend_from_slice(b"\nendobj\n");
    };

    push_bytes_obj(&mut pdf, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = page_ids.iter().map(|id| format!("{id} 0 R")).collect();
    let pages_dict = format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), page_ids.len());
    push_bytes_obj(&mut pdf, &mut offsets, 2, pages_dict.as_bytes());

    let mut cur_id = 3usize;
    for p in &encoded {
        let page_id = cur_id;
        let content_id = cur_id + 1;
        let image_id = cur_id + 2;
        let smask_id = p.smask.as_ref().map(|_| cur_id + 3);
        cur_id += if smask_id.is_some() { 4 } else { 3 };

        let page_obj = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources << /XObject << /Im0 {image_id} 0 R >> >> /Contents {content_id} 0 R >>",
            p.pw, p.ph
        );
        push_bytes_obj(&mut pdf, &mut offsets, page_id, page_obj.as_bytes());

        let content = format!("q\n{} 0 0 {} 0 0 cm\n/Im0 Do\nQ\n", p.pw, p.ph);
        let content_obj = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
        push_bytes_obj(&mut pdf, &mut offsets, content_id, content_obj.as_bytes());

        let smask_entry = smask_id.map_or_else(String::new, |id| format!(" /SMask {id} 0 R"));
        offsets[image_id] = pdf.len();
        pdf.extend_from_slice(
            format!(
                "{image_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /{} /BitsPerComponent 8 /Filter /{}{} /Length {} >>\nstream\n",
                p.width, p.height, p.color_space, p.filter, smask_entry, p.stream.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&p.stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        if let (Some(id), Some(alpha)) = (smask_id, p.smask.as_ref()) {
            offsets[id] = pdf.len();
            pdf.extend_from_slice(
                format!(
                    "{id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
                    p.width, p.height, alpha.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(alpha);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
    }

    let xref_offset = pdf.len();
    let count = total_objects + 1;
    pdf.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets[1..] {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes(),
    );

    let temp = work.path().join("images.pdf");
    fs::write(&temp, &pdf).map_err(io_error)?;
    let saved = publish(temp, &output)?;
    sink.progress(100);
    Ok(saved)
}

fn zlib_bytes(raw: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(raw).and_then(|()| enc.finish()).map_err(|e| CodecError::Other(format!("PDF deflate: {e}")))
}

pub(crate) fn publish(temp: PathBuf, output: &Path) -> Result<PathBuf, CodecError> {
    fs::OpenOptions::new().write(true).open(&temp).and_then(|file| file.sync_all()).map_err(io_error)?;
    let mut staged = TempPath::try_from_path(temp).map_err(io_error)?;
    for i in 1..=u32::MAX {
        let target = if i == 1 {
            output.to_owned()
        } else {
            let mut name = output.file_stem().unwrap_or_default().to_os_string();
            name.push(format!(" ({i})"));
            if let Some(extension) = output.extension() {
                name.push(".");
                name.push(extension);
            }
            output.with_file_name(name)
        };
        match staged.persist_noclobber(&target) {
            Ok(()) => return Ok(target),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => staged = e.path,
            Err(e) => return Err(io_error(e.error)),
        }
    }
    Err(CodecError::Io("Too many copies with this name".into()))
}
