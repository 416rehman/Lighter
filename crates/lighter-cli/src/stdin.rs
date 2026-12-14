//! `lighter --stdin [--format X] > out`: one file through memory, never through a temp file.
//!
//! The input is read whole (codecs need the complete file), compressed as an in-memory file,
//! and the result written to stdout. When nothing smaller comes out, or the type is not
//! supported, the input passes through unchanged so a pipeline never loses data; the reason is
//! on stderr. The result line, or with `--json` the file record and summary, go to stderr.

use std::io::{self, IsTerminal, Read, Write};
use std::sync::Arc;
use std::time::Instant;

use lighter_core::files::FileStatus;
use lighter_core::session::{Priority, SessionOptions};

use crate::Exit;
use crate::batch::{self, Tracked};
use crate::console::stdout_is_terminal;
use crate::engine::Loaded;
use crate::report::{ReportOptions, Reporter, Tally};
use crate::settings::{self, Override};

pub async fn run(loaded: Loaded, overrides: Vec<Override>, report: ReportOptions, fail_on_error: bool) -> Exit {
    if stdout_is_terminal() {
        return crate::fail("--stdin writes the compressed file to standard output; redirect it, e.g. `> out.webp`");
    }
    // Waiting for a file typed at the keyboard would look like a hang.
    if io::stdin().is_terminal() {
        return crate::fail("--stdin reads the file from standard input; pipe one in, e.g. `< photo.png`");
    }
    let mut input = Vec::new();
    if let Err(e) = io::stdin().lock().read_to_end(&mut input) {
        return crate::fail(format!("cannot read standard input: {e}"));
    }
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return crate::fail(format!("{e:#}")),
    };
    started.warn(report.silent);
    let engine = started.engine.clone();
    let begun = Instant::now();
    let input: Arc<[u8]> = input.into();
    let mut reporter = Reporter::new(Arc::clone(engine.registry()), report);

    let session =
        engine.create_session(SessionOptions { priority: Priority::Interactive, ..SessionOptions::default() });
    session.set_auto_start(true);
    if let Err(e) = settings::apply(&session, &overrides) {
        return crate::fail(e);
    }
    let id = match session.add_bytes("stdin", Arc::clone(&input)) {
        Ok(id) => id,
        Err(e) => return crate::fail(e),
    };
    let mut tracked = Tracked::new(session);
    let tally = Tally::default();
    let interrupted = batch::drive(&mut [&mut tracked], &mut reporter, &tally).await;
    tracked.sweep(&mut reporter);
    let status = tracked.session.file(id).map_or(FileStatus::Failed, |i| i.status);

    let output = match status {
        FileStatus::Done => tracked.session.output_bytes(id).map(|(bytes, _ext)| bytes),
        _ => None,
    };
    if interrupted {
        engine.shutdown();
        return Exit::Interrupted;
    }
    let written = output.as_deref().unwrap_or(&input);
    let mut out = io::stdout().lock();
    if let Err(e) = out.write_all(written).and_then(|()| out.flush()) {
        engine.shutdown();
        return crate::fail(format!("cannot write standard output: {e}"));
    }
    drop(out);

    let mut tally = Tally::default();
    tally.add(&tracked.session.totals());
    if !report.json && !report.silent {
        match status {
            FileStatus::Unsupported => reporter.note("not a file type Lighter compresses; wrote the input unchanged"),
            FileStatus::Failed => reporter.note("wrote the input unchanged"),
            _ => {}
        }
    }
    if report.json {
        reporter.summary(&tally, begun.elapsed(), &[], false, false);
    }
    reporter.flush();
    engine.shutdown();
    match status {
        FileStatus::Unsupported => Exit::Nothing,
        _ => batch::exit_status(&tally, fail_on_error, false),
    }
}
