//! Standalone document text conversion. No Office application, network or plugin required.
//!
//! The editable result contains paragraphs and page breaks. Images, tables, styling,
//! annotations and the original positions on the page are not reconstructed. PDF input
//! needs extractable text (no OCR). PDF output reflows the text in an embedded font.
//! Use a background thread, just as for the PDF page tools.
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::host::HostServices;
use lighter_plugin_sdk::{CodecError, ProgressSink};

use crate::pdf::pages;
use crate::util::check_cancel;

mod office;
mod portable;

pub const FORMATS: &[&str] = &["pdf", "docx", "odt", "txt"];

// Limit extraction independently of the general recompression limits. Conversions
// can expand one short line into a paragraph of markup or a run of positioned glyphs.
const MAX_INPUT: u64 = 128 << 20;
pub(crate) const MAX_TEXT: usize = 8 << 20;
const MAX_PAGES: usize = 4096;
const PAGE: char = '\x0c';

/// Extensions, with or without leading dots.
pub fn supports(input_ext: &str, output_ext: &str) -> bool {
    let input = input_ext.trim_start_matches('.');
    let output = output_ext.trim_start_matches('.');
    !input.eq_ignore_ascii_case(output)
        && [input, output].iter().all(|ext| FORMATS.iter().any(|format| ext.eq_ignore_ascii_case(format)))
}

fn extension(path: &Path) -> String {
    path.extension().and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase()
}

pub(crate) fn text_limit() -> CodecError {
    CodecError::LimitExceeded("Extracted document text exceeds 8 MiB".into())
}

fn page_limit() -> CodecError {
    CodecError::LimitExceeded(format!("Document conversion supports up to {MAX_PAGES} pages"))
}

pub(crate) fn valid_text(text: &str) -> bool {
    !text
        .chars()
        .any(|c| (c.is_control() && !matches!(c, '\r' | '\n' | '\t' | PAGE)) || matches!(c, '\u{fffe}' | '\u{ffff}'))
}

/// Convert a file to the requested extension. The returned path may have a numbered
/// suffix to avoid overwriting an existing file. The source is always read-only.
pub fn convert(
    _host: &dyn HostServices,
    sink: &dyn ProgressSink,
    input: &Path,
    output: &Path,
) -> Result<PathBuf, CodecError> {
    check_cancel(sink)?;
    let source = extension(input);
    let destination = extension(output);
    if !supports(&source, &destination) {
        return Err(CodecError::Unsupported("Choose two different formats from PDF, DOCX, ODT and UTF-8 TXT".into()));
    }
    let output = std::path::absolute(output)?;
    let parent = output.parent().ok_or_else(|| CodecError::Io("Missing output folder".into()))?;
    let file = File::open(input)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(CodecError::Unsupported("Select a document file".into()));
    }
    let limit = if source == "txt" { MAX_TEXT as u64 } else { MAX_INPUT };
    if metadata.len() > limit {
        return Err(CodecError::LimitExceeded(format!("Conversion input exceeds {} MiB", limit >> 20)));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize + 1);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(CodecError::LimitExceeded("Input grew beyond the document size limit".into()));
    }
    check_cancel(sink)?;
    sink.progress(5);
    let text = match source.as_str() {
        "pdf" => portable::read(&bytes, sink)?,
        "txt" => std::str::from_utf8(&bytes)
            .map_err(|_| CodecError::Unsupported("Save the text file as UTF-8 before converting".into()))?
            .trim_start_matches('\u{feff}')
            .to_owned(),
        _ => office::read(&bytes, source == "docx", sink)?,
    };
    drop(bytes);
    let text = if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n") } else { text };
    if text.trim().is_empty() {
        return Err(CodecError::Unsupported("No extractable text found. Scanned documents need OCR first.".into()));
    }
    if !valid_text(&text) {
        return Err(CodecError::Unsupported("Document contains invalid text characters".into()));
    }
    if text.matches(PAGE).take(MAX_PAGES).count() == MAX_PAGES {
        return Err(page_limit());
    }
    check_cancel(sink)?;
    sink.progress(48);
    let encoded = match destination.as_str() {
        "pdf" => portable::write(&text, sink)?,
        "txt" => text.into_bytes(),
        _ => office::write(&text, destination == "docx", sink)?,
    };
    check_cancel(sink)?;
    sink.progress(95);
    let dir = tempfile::Builder::new().prefix(".lighter-convert-").tempdir_in(parent)?;
    let staged = dir.path().join("document");
    fs::write(&staged, encoded)?;
    check_cancel(sink)?;
    let published = pages::publish(staged, &output)?;
    sink.progress(100);
    Ok(published)
}
