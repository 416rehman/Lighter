//! What a batch prints: one aligned line per file and a summary for people, or one JSON object
//! per file and a summary object for scripts (`--json`, newline-delimited).
//!
//! Human lines go to stdout; the live progress line goes to stderr and only when stderr is an
//! interactive terminal, so redirected output never contains it.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lighter_core::files::FileStatus;
use lighter_core::format::{
    format_count_grouped, format_duration, format_file_count, format_result, format_si, format_transition,
    middle_truncate,
};
use lighter_core::session::{FileInfo, Totals};
use lighter_registry::Registry;
use serde::Serialize;

use crate::console::{ProgressLine, Stream, Style, stdout_is_terminal, terminal_width};

/// How a run reports.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReportOptions {
    /// NDJSON instead of human lines.
    pub json: bool,
    /// No human output at all (errors that stop the run still go to stderr).
    pub silent: bool,
    /// Everything to stderr (stdout carries the file in `--stdin` mode).
    pub to_stderr: bool,
    /// Start human lines with the time (`lighter watch`).
    pub timestamps: bool,
}

/// One file as `--json` prints it. Every key is always present; absent values are `null`.
#[derive(Debug, Serialize)]
pub struct FileRecord<'a> {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub path: String,
    /// done, optimal, failed, cancelled or unsupported.
    pub status: &'static str,
    pub group: Option<&'a str>,
    pub codec: Option<&'a str>,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub saved_bytes: u64,
    pub savings_pct: f64,
    /// Where the result was written (`null` when nothing was written or the input was stdin).
    pub output: Option<String>,
    /// Output format (extension) when it differs from the input's.
    pub format: Option<String>,
    pub ssimulacra2: Option<f64>,
    pub notes: Vec<String>,
    pub error: Option<String>,
}

/// The last line of `--json` output.
#[derive(Debug, Serialize)]
pub struct SummaryRecord {
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Files compressed or attempted: done + optimal + failed, which is the number of file
    /// records with one of those statuses.
    pub files: u64,
    pub done: u64,
    pub optimal: u64,
    /// Files that failed, and named paths that do not exist (also counted in `missing`).
    pub failed: u64,
    pub cancelled: u64,
    /// No codec for their type.
    pub skipped: u64,
    /// Paths named on the command line that do not exist.
    pub missing: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub saved_bytes: u64,
    pub savings_pct: f64,
    pub elapsed_ms: u64,
    /// Session ids with undo history (`lighter undo <id>`).
    pub sessions: Vec<String>,
    pub interrupted: bool,
}

pub fn status_name(status: FileStatus) -> &'static str {
    match status {
        FileStatus::Done => "done",
        FileStatus::Optimal => "optimal",
        FileStatus::Failed => "failed",
        FileStatus::Unsupported => "unsupported",
        FileStatus::Cancelled => "cancelled",
        FileStatus::Discovered | FileStatus::Queued | FileStatus::Active => "pending",
    }
}

/// True once a file will not change any more in this run.
pub fn is_final(status: FileStatus) -> bool {
    matches!(
        status,
        FileStatus::Done | FileStatus::Optimal | FileStatus::Failed | FileStatus::Cancelled | FileStatus::Unsupported
    )
}

fn percent(before: u64, after: u64) -> f64 {
    if before == 0 || after >= before {
        return 0.0;
    }
    ((before - after) as f64 / before as f64 * 1000.0).round() / 10.0
}

/// Counts and bytes of everything a batch did, across its sessions.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tally {
    pub done: u64,
    pub optimal: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub unsupported: u64,
    pub missing: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

impl Tally {
    pub fn add(&mut self, t: &Totals) {
        self.done += t.done;
        self.optimal += t.optimal;
        self.failed += t.failed;
        self.cancelled += t.cancelled;
        self.unsupported += t.unsupported;
        self.bytes_before += t.bytes_before;
        self.bytes_after += t.bytes_after;
    }

    /// Files compressed or attempted.
    pub fn processed(&self) -> u64 {
        self.done + self.optimal + self.failed
    }

    /// `12 files · 48.2 MB → 7.1 MB (−85%)` (toast and summary text).
    pub fn headline(&self) -> String {
        lighter_core::format::format_batch_summary(self.processed(), self.bytes_before, self.bytes_after)
    }
}

/// Prints a batch's files and summary.
pub struct Reporter {
    registry: Arc<Registry>,
    options: ReportOptions,
    style: Style,
    err_style: Style,
    out: BufWriter<Box<dyn Write + Send>>,
    flush_each_line: bool,
    name_width: usize,
    truncate: bool,
    cwd: Option<PathBuf>,
    progress: ProgressLine,
    last_progress: Option<Instant>,
}

impl Reporter {
    pub fn new(registry: Arc<Registry>, options: ReportOptions) -> Reporter {
        let tty = if options.to_stderr { crate::console::stderr_is_terminal() } else { stdout_is_terminal() };
        let human = !options.json && !options.silent && !options.to_stderr;
        let stream = if options.to_stderr { Stream::Stderr } else { Stream::Stdout };
        let sink: Box<dyn Write + Send> =
            if options.to_stderr { Box::new(io::stderr()) } else { Box::new(io::stdout()) };
        let (name_width, truncate) = match terminal_width().filter(|_| tty) {
            Some(cols) => (cols.saturating_sub(34).clamp(16, 64), true),
            None => (32, false),
        };
        Reporter {
            registry,
            options,
            style: Style::for_stream(tty, stream),
            err_style: Style::for_stream(crate::console::stderr_is_terminal(), Stream::Stderr),
            out: BufWriter::with_capacity(64 * 1024, sink),
            flush_each_line: tty,
            name_width,
            truncate,
            cwd: std::env::current_dir().ok(),
            progress: ProgressLine::new(human),
            last_progress: None,
        }
    }

    pub fn options(&self) -> ReportOptions {
        self.options
    }

    /// The path as the user would type it: relative to the working folder when inside it.
    fn shown_path(&self, path: &Path) -> String {
        if let Some(cwd) = &self.cwd
            && let Ok(rel) = path.strip_prefix(cwd)
            && !rel.as_os_str().is_empty()
        {
            return rel.display().to_string();
        }
        path.display().to_string()
    }

    fn write_out(&mut self, line: &str) {
        self.progress.clear();
        let _ = writeln!(self.out, "{line}");
        if self.flush_each_line {
            let _ = self.out.flush();
        }
    }

    /// A message about the run on stderr (missing paths, unreadable folders).
    pub fn note(&mut self, text: &str) {
        if self.options.silent {
            return;
        }
        self.progress.clear();
        let _ = self.out.flush();
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{}", self.err_style.muted(&format!("lighter: {text}")));
    }

    /// An error on stderr even in silent mode.
    pub fn error(&mut self, text: &str) {
        self.progress.clear();
        let _ = self.out.flush();
        let mut err = io::stderr().lock();
        let _ = writeln!(err, "{}", self.err_style.error(&format!("lighter: {text}")));
    }

    /// A path that does not exist.
    pub fn missing(&mut self, path: &Path) {
        if self.options.json {
            let record = FileRecord {
                kind: "file",
                path: path.display().to_string(),
                status: "failed",
                group: None,
                codec: None,
                bytes_before: 0,
                bytes_after: 0,
                saved_bytes: 0,
                savings_pct: 0.0,
                output: None,
                format: None,
                ssimulacra2: None,
                notes: Vec::new(),
                error: Some("no such file or folder".to_owned()),
            };
            let line = serde_json::to_string(&record).unwrap_or_default();
            self.write_out(&line);
        } else if !self.options.silent {
            let line = format!("{}  {}", self.pad(&self.shown_path(path)), self.style.error("no such file or folder"));
            self.write_out(&line);
        }
    }

    fn pad(&self, name: &str) -> String {
        let name = if self.truncate { middle_truncate(name, self.name_width) } else { name.to_owned() };
        let n = name.chars().count();
        format!("{name}{}", " ".repeat(self.name_width.saturating_sub(n)))
    }

    /// One finished file. Human output lists compressed, already-optimal and failed files;
    /// JSON lists every file.
    pub fn file(&mut self, info: &FileInfo) {
        if self.options.json {
            let line = serde_json::to_string(&self.record(info)).unwrap_or_default();
            self.write_out(&line);
            return;
        }
        if self.options.silent {
            return;
        }
        let name = match &info.path {
            Some(p) => self.shown_path(p),
            None => info.name.to_string_lossy().into_owned(),
        };
        let line = match info.status {
            FileStatus::Done => {
                let sizes = format!("{:>9} \u{2192} {:>9}", format_si(info.size_before), format_si(info.size_after));
                let change = format!("{:>5}", format_result(info.size_before, info.size_after));
                let change = self.style.size_change(&change, info.size_after < info.size_before);
                let mut line = format!("{}  {sizes}  {change}", self.pad(&name));
                // A converted file's new name is worth a glance; name.lighter.ext goes without saying.
                let converted = |out: &Path| {
                    let ext = |p: &Path| p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
                    info.path.as_deref().is_some_and(|p| ext(p) != ext(out))
                };
                if let Some(out) = info.output.as_deref().filter(|o| converted(o))
                    && let Some(file) = out.file_name()
                {
                    line.push_str(&self.style.muted(&format!("  {}", file.to_string_lossy())));
                }
                for note in &info.notes {
                    line.push_str(&self.style.muted(&format!("  {note}")));
                }
                line
            }
            FileStatus::Optimal => {
                self.style.muted(&format!("{}  {:>9}   already optimal", self.pad(&name), format_si(info.size_before)))
            }
            FileStatus::Failed => {
                let error = info.error.as_deref().unwrap_or("failed");
                format!("{}  {}", self.pad(&name), self.style.error(error))
            }
            _ => return,
        };
        let line = if self.options.timestamps {
            format!("{}  {line}", self.style.muted(&crate::console::clock()))
        } else {
            line
        };
        self.write_out(&line);
    }

    fn record<'r>(&'r self, info: &FileInfo) -> FileRecord<'r> {
        let done = info.status == FileStatus::Done;
        let after = if done { info.size_after } else { info.size_before };
        FileRecord {
            kind: "file",
            path: match &info.path {
                Some(p) => p.display().to_string(),
                None => info.name.to_string_lossy().into_owned(),
            },
            status: status_name(info.status),
            group: info.group.and_then(|g| self.registry.group(g)).map(|g| g.id),
            codec: info.codec.and_then(|c| self.registry.codec(c)).map(|c| c.plugin.id()),
            bytes_before: info.size_before,
            bytes_after: after,
            saved_bytes: info.size_before.saturating_sub(after),
            savings_pct: percent(info.size_before, after),
            output: info.output.as_ref().filter(|_| done).map(|p| p.display().to_string()),
            format: info.output_extension.clone().filter(|_| done),
            ssimulacra2: info.ssim.filter(|s| s.is_finite()).map(|s| (f64::from(s) * 10.0).round() / 10.0),
            notes: info.notes.clone(),
            error: info.error.clone(),
        }
    }

    /// Redraws the progress line at most ten times a second.
    pub fn progress(&mut self, tally: &Tally, pending: u64, discovering: bool) {
        if !self.progress.is_enabled() {
            if self.last_progress.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) {
                let _ = self.out.flush();
                self.last_progress = Some(Instant::now());
            }
            return;
        }
        if self.last_progress.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
            return;
        }
        self.last_progress = Some(Instant::now());
        let _ = self.out.flush();
        let finished = tally.processed() + tally.cancelled;
        let total = finished + pending;
        let text = if discovering && finished == 0 {
            format!("  Finding files\u{2026} {}", format_count_grouped(total + tally.unsupported))
        } else {
            let bytes = if tally.bytes_before > 0 {
                format!(" \u{b7} {}", format_transition(tally.bytes_before, tally.bytes_after))
            } else {
                String::new()
            };
            format!("  {} of {}{bytes}", format_count_grouped(finished), format_file_count(total))
        };
        let text = self.err_style.muted(&text);
        self.progress.show(&text);
    }

    /// The closing lines.
    pub fn summary(&mut self, tally: &Tally, elapsed: Duration, sessions: &[String], interrupted: bool, undo: bool) {
        self.progress.clear();
        if self.options.json {
            let record = SummaryRecord {
                kind: "summary",
                files: tally.processed() + tally.missing,
                done: tally.done,
                optimal: tally.optimal,
                failed: tally.failed + tally.missing,
                cancelled: tally.cancelled,
                skipped: tally.unsupported,
                missing: tally.missing,
                bytes_before: tally.bytes_before,
                bytes_after: tally.bytes_after,
                saved_bytes: tally.bytes_before.saturating_sub(tally.bytes_after),
                savings_pct: percent(tally.bytes_before, tally.bytes_after),
                elapsed_ms: elapsed.as_millis() as u64,
                sessions: sessions.to_vec(),
                interrupted,
            };
            let line = serde_json::to_string(&record).unwrap_or_default();
            self.write_out(&line);
            let _ = self.out.flush();
            return;
        }
        if self.options.silent {
            let _ = self.out.flush();
            return;
        }
        let mut lines = Vec::new();
        if tally.processed() == 0 {
            let reason = if tally.unsupported > 0 {
                format!(
                    "Nothing to compress: {} skipped (no codec for {})",
                    format_file_count(tally.unsupported),
                    if tally.unsupported == 1 { "its type" } else { "their types" }
                )
            } else if interrupted {
                "Stopped before any file finished".to_owned()
            } else {
                "Nothing to compress: no files found".to_owned()
            };
            lines.push(self.style.strong(&reason));
        } else {
            let headline = format!(
                "{} \u{b7} {} ",
                format_file_count(tally.processed()),
                format_transition(tally.bytes_before, tally.bytes_after)
            );
            let change = format!("({})", format_result(tally.bytes_before, tally.bytes_after));
            lines.push(format!(
                "{}{}{}",
                self.style.strong(&headline),
                self.style.size_change(&change, tally.bytes_after < tally.bytes_before),
                self.style.muted(&format!("  in {}", format_duration(elapsed)))
            ));
        }
        let mut details = Vec::new();
        if tally.failed + tally.missing > 0 {
            details.push(self.style.error(&format!("{} failed", format_count_grouped(tally.failed + tally.missing))));
        }
        if tally.optimal > 0 && tally.processed() > 0 {
            details.push(self.style.muted(&format!("{} already optimal", format_count_grouped(tally.optimal))));
        }
        if tally.unsupported > 0 && tally.processed() > 0 {
            details.push(self.style.muted(&format!("{} skipped", format_count_grouped(tally.unsupported))));
        }
        if tally.cancelled > 0 {
            details.push(self.style.muted(&format!("{} not started", format_count_grouped(tally.cancelled))));
        }
        if undo {
            details.push(self.style.muted("originals are in the Trash \u{b7} undo with `lighter undo`"));
        }
        if !details.is_empty() {
            lines.push(details.join(&self.style.muted(" \u{b7} ")));
        }
        let _ = writeln!(self.out);
        for line in lines {
            let _ = writeln!(self.out, "{line}");
        }
        let _ = self.out.flush();
    }

    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_rounds_to_one_decimal() {
        assert_eq!(percent(1000, 150), 85.0);
        assert_eq!(percent(3, 1), 66.7);
        assert_eq!(percent(0, 0), 0.0);
        assert_eq!(percent(10, 12), 0.0);
    }

    #[test]
    fn tally_headline_matches_the_toast_text() {
        let tally = Tally { done: 12, bytes_before: 48_200_000, bytes_after: 7_100_000, ..Tally::default() };
        assert_eq!(tally.headline(), "12 files · 48.2 MB → 7.1 MB (−85%)");
    }
}
