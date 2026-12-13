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
use std::io::{self, Read};
use std::path::{Path, PathBuf};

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

fn selection(pages: &str, total: u32) -> Result<(String, u32), CodecError> {
    if total == 0 {
        return Err(CodecError::Unsupported("The PDF contains no pages".into()));
    }
    let pages = pages.trim();
    if pages.is_empty() || pages.eq_ignore_ascii_case("all") {
        return Ok((String::new(), total));
    }
    let invalid = || CodecError::Other(format!("Choose pages from 1 to {total}, for example 1, 3-5"));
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

fn absolute(path: &Path) -> Result<PathBuf, CodecError> {
    std::path::absolute(path).map_err(io_error)
}

/// Read the actual page count and reject inputs that would lose protection on export.
pub fn page_count(host: &dyn HostServices, sink: &dyn ProgressSink, path: &Path) -> Result<u32, CodecError> {
    check_cancel(sink)?;
    let path = absolute(path)?;
    let args = vec!["--show-npages".into(), "--show-encryption".into(), path.as_os_str().to_owned()];
    let result = qpdf::run_with(host, args, &[&path], None, sink)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let protected = || CodecError::Unsupported(format!("Unlock {name} before working with its pages"));
    if !matches!(result.exit_code, 0 | 3) {
        return Err(if String::from_utf8_lossy(&result.stderr).contains("password") {
            protected()
        } else {
            CodecError::Corrupt(format!("Cannot read pages from {name}"))
        });
    }
    let text = String::from_utf8_lossy(&result.stdout);
    let mut lines = text.lines();
    let count = lines
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| CodecError::Corrupt(format!("Missing page count for {name}")))?;
    // This is the bundled qpdf's unencrypted response. Fail closed on other reports.
    if lines.next() != Some("File is not encrypted") {
        return Err(protected());
    }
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
        reads.push(source.path.as_path());
        if !source.range.is_empty() {
            args.push(format!("--range={}", source.range).into());
        }
        expected = expected.checked_add(source.count).ok_or_else(too_many_pages)?;
    }
    args.extend(["--".into(), "--decode-level=none".into()]);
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

fn staging(output: &Path) -> Result<TempDir, CodecError> {
    let parent = output.parent().ok_or_else(|| CodecError::Io("Missing output folder".into()))?;
    tempfile::Builder::new().prefix(".lighter-pdf-").tempdir_in(parent).map_err(io_error)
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
