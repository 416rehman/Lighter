//! PDF optimisation.
//!
//! qpdf (sandboxed) repairs and decrypts the file, lopdf parses it, and this crate then strips
//! metadata, subsets fonts, recompresses streams, resamples and re-encodes images and writes
//! the result with object and cross-reference streams. The output is checked with `qpdf --check`
//! (or reparsed when qpdf is absent) and the original encryption is re-applied.

mod analyze;
pub(crate) mod filters;
mod fonts;
mod images;
mod lexer;
mod metadata;
pub mod pages;
mod qpdf;
pub mod render;
mod streams;
mod writer;

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use lighter_plugin_sdk::common::{Intensity, MetadataMode};
use lighter_plugin_sdk::{CodecError, InputSource, OutputMeta, Preview, ProgressSink, ResolvedConfig};
use lopdf::{Document, LoadOptions};

use crate::deflate::Budget;
use crate::embedded::EmbeddedSettings;
use crate::limits::{MAX_DOCUMENT_BYTES, MAX_STREAM_DECODED};
use crate::util::{JobDir, Stage, check_cancel};
use crate::{params, sniff};

/// Target-size attempts after the first: (quality, DPI factor).
const ATTEMPTS: &[(f64, f64)] = &[(70.0, 1.0), (55.0, 0.75), (40.0, 0.5)];

fn io_error(e: io::Error) -> CodecError {
    match e.kind() {
        io::ErrorKind::OutOfMemory => CodecError::LimitExceeded(e.to_string()),
        _ => CodecError::Io(e.to_string()),
    }
}

/// Runs a qpdf step, treating a sandbox or tool failure as "qpdf unavailable".
fn tool<T>(r: Result<T, CodecError>) -> Result<Option<T>, CodecError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(CodecError::Cancelled) => Err(CodecError::Cancelled),
        Err(e) => {
            tracing::warn!(error = %e, "qpdf step failed; continuing without it");
            Ok(None)
        }
    }
}

fn preview(sink: &dyn ProgressSink, pages: &[analyze::Page]) {
    let Some(first) = pages.first() else { return };
    let media = first.media_box.unwrap_or([0.0, 0.0, 612.0, 792.0]);
    let b = match first.crop_box {
        Some(c) => [c[0].max(media[0]), c[1].max(media[1]), c[2].min(media[2]), c[3].min(media[3])],
        None => media,
    };
    let (mut w, mut h) = ((b[2] - b[0]) * first.user_unit, (b[3] - b[1]) * first.user_unit);
    if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
        (w, h) = (612.0, 792.0);
    }
    if first.rotate % 180 == 90 {
        std::mem::swap(&mut w, &mut h);
    }
    sink.preview(Preview::PageAspect { width_pt: w as f32, height_pt: h as f32, pages: pages.len() as u32 });
}

fn version_tuple(v: &str) -> (u32, u32) {
    let mut parts = v.trim().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(1), parts.next().unwrap_or(4))
}

/// Header version: at least 1.5 for object streams, 2.0 for Brotli; PDF/A-1 stays as it is.
fn output_version(doc: &Document, object_streams: bool, brotli: bool) -> String {
    let current = version_tuple(&doc.version);
    let needed = if brotli {
        (2, 0)
    } else if object_streams {
        (1, 5)
    } else {
        (1, 0)
    };
    let (major, minor) = current.max(needed);
    format!("{major}.{minor}")
}

/// Numbers of the Brotli streams in `doc`, which qpdf cannot decode, or `None` when one written
/// here (Brotli as the outer filter) does not decode.
fn brotli_streams(doc: &Document) -> Option<HashSet<u32>> {
    let mut found = HashSet::new();
    for (id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else { continue };
        let Some(chain) = filters::chain(doc, &stream.dict) else { continue };
        if chain.filters.first() == Some(&filters::Filter::Brotli) {
            crate::deflate::unbrotli(&stream.content, MAX_STREAM_DECODED).ok()?;
        }
        if chain.filters.contains(&filters::Filter::Brotli) {
            found.insert(id.0);
        }
    }
    Some(found)
}

type Checker<'a> = &'a dyn Fn(&[u8], &HashSet<u32>) -> Result<bool, CodecError>;

/// Reparses the output, compares the page count and decodes every Brotli stream; then
/// `qpdf --check` when available.
fn validate(bytes: &[u8], pages: usize, check: Option<Checker<'_>>) -> Result<bool, CodecError> {
    let options = LoadOptions { max_decompressed_size: Some(MAX_STREAM_DECODED), ..LoadOptions::default() };
    let brotli = match Document::load_mem_with_options(bytes, options) {
        Ok(doc) if doc.xref_recovery.is_none() && analyze::pages(&doc).len() == pages => brotli_streams(&doc),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(error = %e, "written PDF does not reparse");
            None
        }
    };
    match (brotli, check) {
        (Some(brotli), Some(check)) => check(bytes, &brotli),
        (brotli, _) => Ok(brotli.is_some()),
    }
}

pub(crate) fn compress(
    input: &InputSource,
    config: &ResolvedConfig,
    sink: &dyn ProgressSink,
) -> Result<OutputMeta, CodecError> {
    check_cancel(sink)?;
    let original = input.read_all(MAX_DOCUMENT_BYTES).map_err(io_error)?;
    if sniff::pdf(&original[..original.len().min(1024)]) == 0 {
        return Err(CodecError::Corrupt("not a PDF: the %PDF- header is missing".into()));
    }
    let extension = match input.extension().to_ascii_lowercase() {
        e if e.is_empty() => "pdf".to_owned(),
        e => e,
    };
    let job = JobDir::new(input.scratch())?;
    let mut notes = Vec::new();
    sink.progress(1);

    // Repair and decrypt with qpdf when it is bundled.
    let mut qpdf_ok = qpdf::available();
    let mut encrypted = false;
    let mut source: Option<PathBuf> = None;
    let mut prepared: Option<Vec<u8>> = None;
    if qpdf_ok {
        let path = input.materialize().map_err(io_error)?;
        // Encryption is named by /Encrypt in a trailer or cross-reference stream dictionary, which
        // are never compressed; without the key the extra qpdf run is skipped.
        let protection = if sniff::memfind(&original, b"/Encrypt").is_some() {
            tool(qpdf::protection(&path, sink))?
        } else {
            Some(qpdf::Protection::None)
        };
        match protection {
            Some(qpdf::Protection::Password) => {
                return Err(CodecError::Unsupported(
                    "this PDF needs a password to open; remove the password and add it again".into(),
                ));
            }
            Some(p) => {
                encrypted = p == qpdf::Protection::Encrypted;
                let pre = job.file("prepared.pdf");
                if tool(qpdf::prepare(&path, &pre, sink))?.unwrap_or(false) {
                    prepared = Some(std::fs::read(&pre).map_err(io_error)?);
                }
            }
            None => qpdf_ok = false,
        }
        source = Some(path);
    }
    check_cancel(sink)?;
    sink.progress(8);

    let data = prepared.as_deref().unwrap_or(&original);
    let options = LoadOptions { max_decompressed_size: Some(MAX_STREAM_DECODED), ..LoadOptions::default() };
    let mut doc = Document::load_mem_with_options(data, options).map_err(|e| {
        if !qpdf_ok && sniff::memfind(data, b"/Encrypt").is_some() {
            CodecError::EngineUnavailable("encrypted PDFs need the bundled qpdf".into())
        } else {
            CodecError::Corrupt(format!("cannot read the PDF: {e}"))
        }
    })?;
    // lopdf decrypts on load and drops /Encrypt; writing that out would silently remove the
    // owner's protection, so only qpdf's decrypt-then-re-encrypt path may handle encryption.
    if doc.trailer.has(b"Encrypt") || doc.encryption_state.is_some() {
        return Err(if qpdf_ok {
            CodecError::Unsupported("this PDF's encryption could not be removed".into())
        } else {
            CodecError::EngineUnavailable("encrypted PDFs need the bundled qpdf".into())
        });
    }
    let was_signed = metadata::is_signed(&doc);
    metadata::strip_signature_locks(&mut doc);
    let pages = analyze::pages(&doc);
    if pages.is_empty() {
        return Err(CodecError::Corrupt("the PDF has no readable pages".into()));
    }
    // Headless sessions (no `__preview_px`) skip previews entirely.
    if config.preview_long_edge().is_some() {
        preview(sink, &pages);
    }
    sink.progress(12);

    let standards = metadata::standards(&doc);
    if config.metadata() == MetadataMode::Strip {
        metadata::strip(&mut doc, &standards, extension == "ai");
    }
    let cancel = || sink.is_cancelled();
    let cid_fonts = fonts::candidates(&doc);
    let analysis = analyze::analyze(&doc, &cid_fonts, &cancel);
    check_cancel(sink)?;
    sink.progress(20);
    let font_report = fonts::subset_all(&mut doc, &analysis, &cancel);
    check_cancel(sink)?;
    tracing::debug!(?font_report, "fonts");
    sink.progress(25);

    let candidates = images::candidates(&doc, &analysis);
    let brotli = params::brotli_streams(config);
    // No Zopfli for PDFs: their streams are many and small, where its ~25 ms fixed cost per call
    // made a 400-page text PDF 3x slower for 0.1% (measured); zlib-rs level 9 throughout.
    let mut budget = Budget::none();
    let stream_report =
        streams::recompress(&mut doc, &candidates.handled(), brotli, &mut budget, &Stage::new(sink, 25, 45), sink)?;
    tracing::debug!(?stream_report, "streams");

    let object_streams = standards.pdfa_part != Some(1);
    let write_options = writer::Options { version: output_version(&doc, object_streams, brotli), object_streams };
    let intensity = config.intensity();
    let base_settings =
        images::Settings { intensity, dpi: params::dpi(config), embedded: EmbeddedSettings::from_config(config) };
    let target = config.target_bytes().or(config.max_size());
    let retries = target.is_some() && intensity != Intensity::Lossless && !candidates.images.is_empty();
    let attempts: Vec<Option<(f64, f64)>> =
        std::iter::once(None).chain(ATTEMPTS.iter().copied().map(Some).filter(|_| retries)).collect();

    let mut best: Option<(Vec<u8>, Document)> = None;
    for (n, attempt) in attempts.iter().enumerate() {
        let from = 45 + (45 * n / attempts.len()) as u8;
        let to = 45 + (45 * (n + 1) / attempts.len()) as u8;
        let mut settings = base_settings;
        if let Some((quality, factor)) = attempt {
            settings.embedded.quality = Some(settings.embedded.quality.map_or(*quality, |q| q.min(*quality)));
            settings.dpi *= factor;
        }
        let mut attempt_doc = if n + 1 == attempts.len() { std::mem::take(&mut doc) } else { doc.clone() };
        let stage = Stage::new(sink, from, to);
        let report = images::run(&mut attempt_doc, &candidates, &analysis, &settings, &mut budget, &stage, sink)?;
        tracing::debug!(?report, attempt = n, "images");
        let bytes = writer::write(&attempt_doc, &write_options, &mut budget);
        if best.as_ref().is_none_or(|(b, _)| bytes.len() < b.len()) {
            best = Some((bytes, attempt_doc));
        }
        if target.is_none_or(|t| best.as_ref().is_some_and(|(b, _)| b.len() as u64 <= t)) {
            break;
        }
    }
    let Some((mut out, best_doc)) = best else { return Err(CodecError::Other("no output was produced".into())) };
    sink.progress(92);

    let check_file = job.file("check.pdf");
    let checker = |bytes: &[u8], brotli: &HashSet<u32>| -> Result<bool, CodecError> {
        std::fs::write(&check_file, bytes).map_err(io_error)?;
        Ok(tool(qpdf::check(&check_file, brotli, sink))?.unwrap_or(true))
    };
    let check: Option<Checker<'_>> = if qpdf_ok { Some(&checker) } else { None };
    if !validate(&out, pages.len(), check)? {
        // Fall back to lopdf's own serialiser before giving up.
        let mut fallback = Vec::new();
        let mut doc = best_doc;
        doc.version = write_options.version.clone();
        doc.save_to(&mut fallback).map_err(|e| CodecError::Other(format!("cannot write the PDF: {e}")))?;
        if !validate(&fallback, pages.len(), check)? {
            return Err(CodecError::Other("the optimised PDF failed validation; the original was kept".into()));
        }
        out = fallback;
    }
    check_cancel(sink)?;
    sink.progress(96);

    if encrypted {
        let ours = job.file("ours.pdf");
        let encrypted_out = job.file("encrypted.pdf");
        std::fs::write(&ours, &out).map_err(io_error)?;
        let source = source.as_deref().ok_or_else(|| CodecError::Other("encrypted input without a path".into()))?;
        if !tool(qpdf::copy_encryption(source, &ours, &encrypted_out, sink))?.unwrap_or(false) {
            return Err(CodecError::Tool("qpdf could not re-apply the PDF's encryption".into()));
        }
        out = std::fs::read(&encrypted_out).map_err(io_error)?;
    }
    if let Some(t) = target
        && out.len() as u64 > t
    {
        notes.push("target not reachable".to_owned());
    }
    if was_signed {
        notes.push("Digital signature removed during optimization".to_owned());
    }
    sink.progress(100);
    let mut meta = OutputMeta::bytes(out, extension);
    meta.notes = notes;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let doc = Document::with_version("1.4");
        assert_eq!(output_version(&doc, true, false), "1.5");
        assert_eq!(output_version(&doc, false, false), "1.4");
        assert_eq!(output_version(&doc, true, true), "2.0");
        let doc = Document::with_version("1.7");
        assert_eq!(output_version(&doc, true, false), "1.7");
    }
}
