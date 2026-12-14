//! Context-menu batches: `lighter --from-list <file>` (Explorer, Nautilus) and
//! `lighter --from-shell <paths...>` (Dolphin, Nemo, Thunar, Finder).
//!
//! The first click starts a batch process that becomes "the instance" while it
//! runs: later clicks reach it over IPC and join the same batch, so a user who right-clicks five
//! folders in a row gets one notification for all of them. A click while the desktop app is open
//! goes to the app instead. Slab-mode clicks open the app with the selection.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::ArgMatches;
use lighter_core::cascade::Scope;
use lighter_core::config::{GlobalDefaults, ShellMode};
use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{Engine, FileInfo, SessionOptions};
use lighter_ipc::{Claim, ClientOptions, IpcServer, Mode, Request, Responder, ServerError, Source, list_file};
use lighter_plugin_sdk::{ParamValue, common};

use crate::Exit;
use crate::app::{self, Handoff};
use crate::batch::{self, TICK, Tracked};
use crate::console::{stderr_is_terminal, stdout_is_terminal};
use crate::engine::{Loaded, eprintln_lossy};
use crate::report::{ReportOptions, Reporter, Tally};
use crate::settings::{self, Override};
use crate::toast::{self, Notification};

/// What the file manager handed over.
pub enum Input {
    /// A list file (`lighter-batch-<uuid>.list` from the shell extension, or the user's own).
    List(PathBuf),
    Paths(Vec<PathBuf>),
}

struct Options {
    report: ReportOptions,
    fail_on_error: bool,
    toast: bool,
    mode: Option<Mode>,
    action: Option<String>,
}

fn normalize_action(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty() && s != "default")
}

fn parse_cli_mode(raw: &str) -> Option<Mode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "app" | "slab" => Some(Mode::Slab),
        "background" | "instant" => Some(Mode::Instant),
        "aggressive" => Some(Mode::Aggressive),
        other => Mode::from_str(other).ok(),
    }
}

fn options(matches: &ArgMatches) -> Options {
    let interactive = stdout_is_terminal() || stderr_is_terminal();
    let toast = if matches.get_flag("no-toast") { false } else { matches.get_flag("toast") || !interactive };
    Options {
        report: ReportOptions {
            json: matches.get_flag("json"),
            silent: matches.get_flag("silent"),
            to_stderr: false,
            timestamps: false,
        },
        fail_on_error: matches.get_flag("fail-on-error"),
        toast,
        mode: matches.get_one::<String>("mode").and_then(|m| parse_cli_mode(m)),
        action: normalize_action(matches.get_one::<String>("shell-action").cloned()),
    }
}

#[derive(Clone, Copy)]
enum PdfImageFormat {
    Png,
    Jpeg,
}

impl PdfImageFormat {
    fn extension(self) -> &'static str {
        match self {
            PdfImageFormat::Png => "png",
            PdfImageFormat::Jpeg => "jpg",
        }
    }
}

#[cfg(not(feature = "bundled-host"))]
struct NoopSink;

#[cfg(not(feature = "bundled-host"))]
impl lighter_plugin_sdk::ProgressSink for NoopSink {
    fn progress(&self, _percent: u8) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

#[cfg(not(feature = "bundled-host"))]
fn combine_images_to_pdf(images: &[PathBuf], output: &Path) -> Result<PathBuf, String> {
    codec_docs::pdf::pages::write_images_pdf(images, output, &NoopSink).map_err(|e| e.to_string())
}

#[cfg(not(feature = "bundled-host"))]
fn export_pdf_to_images(
    engine: &Engine,
    pdf: &Path,
    out_dir: &Path,
    format: PdfImageFormat,
) -> Result<Vec<PathBuf>, String> {
    let fmt = match format {
        PdfImageFormat::Png => codec_docs::pdf::render::ImageFormat::Png,
        PdfImageFormat::Jpeg => codec_docs::pdf::render::ImageFormat::Jpeg,
    };
    let host = engine.host_services();
    codec_docs::pdf::render::pdf_to_images(host.as_ref(), &NoopSink, pdf, out_dir, fmt, 150).map_err(|e| e.to_string())
}

#[cfg(feature = "bundled-host")]
#[derive(serde::Serialize)]
#[serde(tag = "action")]
enum PdfActionRequest<'a> {
    #[serde(rename = "combine_pdf")]
    CombinePdf { images: &'a [PathBuf], output: &'a Path },
    #[serde(rename = "pdf_to_images")]
    PdfToImages { pdf: &'a Path, out_dir: &'a Path, jpeg: bool, dpi: u32 },
}

#[cfg(feature = "bundled-host")]
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum PdfActionResponse {
    Ok { ok: Vec<PathBuf> },
    Err { err: String },
}

#[cfg(feature = "bundled-host")]
fn invoke_pdf_action(request: &PdfActionRequest<'_>) -> Result<Vec<PathBuf>, String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name(format!("lighter-app{}", std::env::consts::EXE_SUFFIX));
    let mut command = Command::new(&exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .arg("--pdf-action")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting {}: {e}", exe.display()))?;
    let body = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&body).map_err(|e| e.to_string())?;
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if err.is_empty() { format!("{} exited with {}", exe.display(), output.status) } else { err });
    }
    match serde_json::from_slice::<PdfActionResponse>(&output.stdout) {
        Ok(PdfActionResponse::Ok { ok }) => Ok(ok),
        Ok(PdfActionResponse::Err { err }) => Err(err),
        Err(e) => Err(format!("invalid reply from {}: {e}", exe.display())),
    }
}

#[cfg(feature = "bundled-host")]
fn combine_images_to_pdf(images: &[PathBuf], output: &Path) -> Result<PathBuf, String> {
    invoke_pdf_action(&PdfActionRequest::CombinePdf { images, output })?
        .into_iter()
        .next()
        .ok_or_else(|| "missing PDF output path".to_owned())
}

#[cfg(feature = "bundled-host")]
fn export_pdf_to_images(
    _engine: &Engine,
    pdf: &Path,
    out_dir: &Path,
    format: PdfImageFormat,
) -> Result<Vec<PathBuf>, String> {
    invoke_pdf_action(&PdfActionRequest::PdfToImages {
        pdf,
        out_dir,
        jpeg: matches!(format, PdfImageFormat::Jpeg),
        dpi: 150,
    })
}

/// The click's mode when the shell did not say: the `[shell] mode` Global Default.
fn configured_mode(loaded: &Loaded) -> Mode {
    let (global, _) = GlobalDefaults::load(&loaded.paths.config_file(), &loaded.schema);
    match global.shell().mode {
        ShellMode::App => Mode::Slab,
        ShellMode::Background => Mode::Instant,
    }
}

/// Reads a list and deletes it when it is a batch file the shell extension wrote.
fn read_list(list: &std::path::Path, notes: &mut Vec<String>) -> Result<Vec<PathBuf>, String> {
    let read = list_file::read(list);
    if let Err(e) = list_file::remove_batch_file(list) {
        notes.push(format!("cannot delete {}: {e}", list.display()));
    }
    let contents = read.map_err(|e| e.to_string())?;
    for rejected in contents.rejected.iter().take(5) {
        notes.push(format!("{}: {rejected}", list.display()));
    }
    if contents.rejected.len() > 5 {
        notes.push(format!("{} more unreadable lines in {}", contents.rejected.len() - 5, list.display()));
    }
    Ok(contents.paths)
}

pub async fn run(loaded: Loaded, matches: &ArgMatches, input: Input) -> Exit {
    let opts = options(matches);
    let mut notes = Vec::new();
    let (mode, action) = match opts.action.as_deref() {
        Some("open") => (Mode::Slab, None),
        Some("aggressive") => (Mode::Aggressive, None),
        Some(_) => (opts.mode.unwrap_or(Mode::Instant), opts.action.clone()),
        None => (opts.mode.unwrap_or_else(|| configured_mode(&loaded)), None),
    };
    let request = match &input {
        Input::List(list) => Request::OpenList {
            mode: Some(mode),
            source: Source::Shell,
            action: action.clone(),
            list: batch::absolute(list),
        },
        Input::Paths(paths) => Request::Open {
            mode: Some(mode),
            source: Source::Shell,
            action: action.clone(),
            paths: paths.iter().map(|p| batch::absolute(p)).collect(),
        },
    };

    // Settings flags given with the selection apply to this batch only. They cannot travel to
    // a batch that already runs (or to the app), so such a batch runs on its own.
    let overrides = match settings::from_matches(matches, &loaded.schema, &loaded.registry) {
        Ok(o) => o,
        Err(e) => return crate::fail(e),
    };

    if mode == Mode::Slab {
        if !overrides.is_empty() {
            return crate::fail(
                "--mode app opens the files in the Lighter app, which has its own settings; \
                 leave out the settings flags, or use --mode background to compress with them",
            );
        }
        return open_slab(input, request, opts.report.silent).await;
    }

    // Become the instance, or hand the selection to the one that already runs.
    let endpoint = match app::endpoint() {
        Ok(_) if !overrides.is_empty() => None,
        Ok(e) => Some(e),
        Err(e) => {
            notes.push(format!("running without joining other batches: {e}"));
            None
        }
    };
    let server = match endpoint {
        Some(endpoint) => {
            let req = request.clone();
            // A batch that just started may still be reading its own selection: give it time
            // to take ours rather than starting a second batch beside it.
            let options = ClientOptions { io_timeout: FORWARD_REPLY_WAIT, ..ClientOptions::default() };
            let claimed =
                tokio::task::spawn_blocking(move || IpcServer::claim_or_forward(&endpoint, &req, &options)).await;
            let say = |text: String| {
                if !opts.report.silent && !opts.report.json {
                    eprintln_lossy(&text);
                }
            };
            match claimed {
                Ok(Ok(Claim::Forwarded(ack))) => {
                    say(format!(
                        "Added {} to the batch that is already running",
                        lighter_core::format::format_file_count(ack.accepted)
                    ));
                    return Exit::Ok;
                }
                Ok(Ok(Claim::Instance(server))) => Some(server),
                // Delivered but unanswered: the running batch has the request, so compressing
                // the files here as well would do them twice.
                Ok(Err(ServerError::Forward(e))) if e.may_have_been_delivered() => {
                    say("Handed the files to the batch that is already running; it is busy and has not confirmed yet"
                        .to_owned());
                    return Exit::Ok;
                }
                Ok(Err(e)) => {
                    notes.push(format!("running without joining other batches: {e}"));
                    None
                }
                Err(e) => {
                    notes.push(format!("running without joining other batches: {e}"));
                    None
                }
            }
        }
        None => None,
    };

    let paths = match input {
        Input::List(list) => match read_list(&list, &mut notes) {
            Ok(p) => p,
            Err(e) => {
                if let Some(server) = server {
                    server.shutdown().await;
                }
                return crate::fail(e);
            }
        },
        Input::Paths(paths) => paths.iter().map(|p| batch::absolute(p)).collect(),
    };

    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => {
            if let Some(server) = server {
                server.shutdown().await;
            }
            return crate::fail(format!("{e:#}"));
        }
    };
    started.warn(opts.report.silent || opts.report.json);
    let engine = started.engine.clone();
    let mut run = InstanceBatch {
        engine: engine.clone(),
        reporter: Reporter::new(Arc::clone(engine.registry()), opts.report),
        sessions: BTreeMap::new(),
        tally: Tally::default(),
        default_mode: mode,
        overrides,
        launched: None,
    };
    for note in &notes {
        run.reporter.note(note);
    }
    let begun = Instant::now();
    run.add(mode, action.as_deref(), paths).await;
    let interrupted = run.drive(server).await;

    let mut tally = run.tally;
    let mut sessions = Vec::new();
    let mut overwrote = false;
    for tracked in run.sessions.values_mut() {
        tracked.sweep(&mut run.reporter);
        tally.add(&tracked.session.totals());
        if tracked.has_undo() {
            sessions.push(tracked.session.id().to_owned());
        }
        overwrote |= tracked.overwrote();
    }
    run.reporter.summary(&tally, begun.elapsed(), &sessions, interrupted, overwrote);
    engine.shutdown();
    if opts.toast && !interrupted {
        let notification = Notification::for_batch(&tally, &sessions);
        if let Err(e) = toast::show(&notification, Some(&engine)).await {
            tracing::warn!(error = %e, "notification not shown");
            if !opts.report.silent {
                eprintln_lossy(&format!("lighter: notification not shown: {e}"));
            }
        }
    }
    batch::exit_status(&tally, opts.fail_on_error, interrupted)
}

/// Slab mode: the app gets the selection (directly, or through whichever process is the
/// instance).
async fn open_slab(input: Input, request: Request, silent: bool) -> Exit {
    let forwarded = tokio::task::spawn_blocking(move || app::forward(&request)).await;
    match forwarded {
        Ok(Ok(Some(_))) => return Exit::Ok,
        Ok(Ok(None)) => {}
        Ok(Err(e)) => app::say(silent, &format!("lighter: {e}; starting the app")),
        Err(e) => app::say(silent, &format!("lighter: {e}")),
    }
    let mut notes = Vec::new();
    let paths = match input {
        Input::List(list) => match read_list(&list, &mut notes) {
            Ok(p) => p,
            Err(e) => return crate::fail(e),
        },
        Input::Paths(paths) => paths.iter().map(|p| batch::absolute(p)).collect(),
    };
    for note in notes {
        app::say(silent, &format!("lighter: {note}"));
    }
    match tokio::task::spawn_blocking(move || app::launch(&paths, Handoff::Endpoint)).await {
        Ok(Ok(())) => Exit::Ok,
        Ok(Err(e)) => crate::fail(e),
        Err(e) => crate::fail(e),
    }
}

/// The batch this process runs as the instance: one session per mode/action, reported as one.
struct InstanceBatch {
    engine: Engine,
    reporter: Reporter,
    sessions: BTreeMap<String, Tracked>,
    tally: Tally,
    default_mode: Mode,
    /// Settings flags of the command line, on every session (such a batch never serves other
    /// clicks).
    overrides: Vec<Override>,
    /// When this batch last started the app for a Focus request.
    launched: Option<Instant>,
}

/// How long after starting the app a Focus request is taken to come from that app.
const FOCUS_QUIET: Duration = Duration::from_secs(10);
/// How long a later click waits for the running batch to take its files.
const FORWARD_REPLY_WAIT: Duration = Duration::from_secs(30);

fn action_key(mode: Mode, action: Option<&str>) -> String {
    match action {
        Some(slug) => format!("action:{slug}"),
        None if mode == Mode::Aggressive => "aggressive".to_owned(),
        None => "instant".to_owned(),
    }
}

fn synthetic_done(
    path: PathBuf,
    size_before: u64,
    size_after: u64,
    output: Option<PathBuf>,
    output_extension: Option<String>,
    notes: Vec<String>,
) -> FileInfo {
    let name = path.file_name().map(ToOwned::to_owned).unwrap_or_else(|| OsString::from("output"));
    FileInfo {
        id: FileId(0),
        name,
        path: Some(path),
        group: None,
        codec: None,
        status: FileStatus::Done,
        size_before,
        size_after,
        ssim: None,
        output,
        output_extension,
        error: None,
        notes,
        has_override: false,
        in_memory: false,
        undone: false,
    }
}

fn synthetic_failed(path: PathBuf, size_before: u64, error: String) -> FileInfo {
    let name = path.file_name().map(ToOwned::to_owned).unwrap_or_else(|| OsString::from("output"));
    FileInfo {
        id: FileId(0),
        name,
        path: Some(path),
        group: None,
        codec: None,
        status: FileStatus::Failed,
        size_before,
        size_after: 0,
        ssim: None,
        output: None,
        output_extension: None,
        error: Some(error),
        notes: Vec::new(),
        has_override: false,
        in_memory: false,
        undone: false,
    }
}

impl InstanceBatch {
    async fn run_combine_pdf(&mut self, paths: Vec<PathBuf>) {
        let images: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if images.is_empty() {
            self.reporter.error("Combine to PDF requires one or more image files");
            self.tally.failed += 1;
            return;
        }
        let first = images[0].clone();
        let stem = first.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("combined");
        let output = first.with_file_name(format!("{stem}.pdf"));
        let size_before: u64 = images.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let res = tokio::task::spawn_blocking(move || combine_images_to_pdf(&images, &output)).await;
        match res {
            Ok(Ok(saved)) => {
                let size_after = std::fs::metadata(&saved).map(|m| m.len()).unwrap_or(0);
                self.tally.done += 1;
                self.tally.bytes_before += size_before;
                self.tally.bytes_after += size_after;
                let info = synthetic_done(first, size_before, size_after, Some(saved), Some("pdf".into()), Vec::new());
                self.reporter.file(&info);
            }
            Ok(Err(e)) => {
                self.tally.failed += 1;
                let info = synthetic_failed(first, size_before, e);
                self.reporter.file(&info);
            }
            Err(e) => {
                self.tally.failed += 1;
                self.reporter.error(&format!("Combine to PDF failed: {e}"));
            }
        }
    }

    async fn run_pdf_to_images(&mut self, paths: Vec<PathBuf>, format: PdfImageFormat) {
        for path in paths {
            if !path.is_file() {
                continue;
            }
            let size_before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let out_dir =
                path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).to_path_buf();
            let pdf_arg = path.clone();
            let engine = self.engine.clone();
            let res =
                tokio::task::spawn_blocking(move || export_pdf_to_images(&engine, &pdf_arg, &out_dir, format)).await;
            match res {
                Ok(Ok(pages)) => {
                    let size_after: u64 = pages.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
                    let note = format!("{} page{}", pages.len(), if pages.len() == 1 { "" } else { "s" });
                    self.tally.done += 1;
                    self.tally.bytes_before += size_before;
                    self.tally.bytes_after += size_after;
                    let info = synthetic_done(
                        path,
                        size_before,
                        size_after,
                        pages.first().cloned(),
                        Some(format.extension().to_owned()),
                        vec![note],
                    );
                    self.reporter.file(&info);
                }
                Ok(Err(e)) => {
                    self.tally.failed += 1;
                    let info = synthetic_failed(path, size_before, e);
                    self.reporter.file(&info);
                }
                Err(e) => {
                    self.tally.failed += 1;
                    self.reporter.error(&format!("PDF export failed: {e}"));
                }
            }
        }
    }

    /// Adds paths to the session of `mode` / `action`. Paths that do not exist are
    /// reported as failures. The existence checks run off the async threads, so a slow disk
    /// never holds up the IPC endpoint.
    async fn add(&mut self, mode: Mode, action: Option<&str>, paths: Vec<PathBuf>) {
        let checked = tokio::task::spawn_blocking(move || batch::existing_paths(&paths)).await;
        let (existing, missing) = match checked {
            Ok(split) => split,
            Err(e) => {
                self.reporter.error(&format!("cannot check the selection: {e}"));
                return;
            }
        };
        for path in &missing {
            self.reporter.missing(path);
            self.tally.missing += 1;
        }
        if existing.is_empty() {
            return;
        }
        let action = action.map(str::trim).filter(|s| !s.is_empty() && *s != "default");
        match action {
            Some("combine_pdf") => return self.run_combine_pdf(existing).await,
            Some("pdf_png") => return self.run_pdf_to_images(existing, PdfImageFormat::Png).await,
            Some("pdf_jpeg") => return self.run_pdf_to_images(existing, PdfImageFormat::Jpeg).await,
            _ => {}
        }
        let key = action_key(mode, action);
        if !self.sessions.contains_key(&key) {
            let session = self.engine.create_session(SessionOptions::default());
            session.set_auto_start(true);
            let mut overrides = Vec::with_capacity(self.overrides.len() + 4);
            if mode == Mode::Aggressive || action == Some("aggressive") {
                overrides.push(settings::aggressive());
            } else if let Some(format) = action {
                match settings::format_overrides(format, self.engine.schema(), self.engine.registry()) {
                    Ok(fmt_overrides) => {
                        overrides.extend(fmt_overrides);
                        // Context-menu format conversions write a separate copy rather than trashing the source.
                        overrides.push(Override {
                            scope: Scope::All,
                            key: common::OUTPUT.key,
                            value: ParamValue::Enum(0),
                        });
                    }
                    Err(e) => {
                        self.reporter.error(&e.to_string());
                        return;
                    }
                }
            }
            overrides.extend_from_slice(&self.overrides);
            // Never compress with settings other than the ones asked for.
            if let Err(e) = settings::apply(&session, &overrides) {
                self.reporter.error(&e.to_string());
                return;
            }
            self.sessions.insert(key.clone(), Tracked::new(session));
        }
        if let Some(tracked) = self.sessions.get_mut(&key) {
            tracked.session.add_paths(existing);
        }
    }

    /// A request from a later click (or `lighter app`) while this batch runs.
    async fn handle(&mut self, request: Request, responder: Responder) {
        match request {
            Request::Open { mode, action, paths, .. } => {
                let action = normalize_action(action);
                let (mode, action) = match action.as_deref() {
                    Some("open") => (Mode::Slab, None),
                    Some("aggressive") => (Mode::Aggressive, None),
                    _ => (mode.unwrap_or(self.default_mode), action),
                };
                if mode == Mode::Slab {
                    let result =
                        tokio::task::spawn_blocking(move || app::launch(&paths, Handoff::CommandLineOnly)).await;
                    respond_launch(responder, result);
                } else {
                    // Answer first: the click is done once its paths are queued here; missing
                    // ones are reported by this batch like its own.
                    responder.ack(paths.len() as u64);
                    self.add(mode, action.as_deref(), paths.iter().map(|p| batch::absolute(p)).collect()).await;
                }
            }
            Request::OpenList { mode, action, list, .. } => {
                let mut notes = Vec::new();
                let read = tokio::task::spawn_blocking(move || read_list(&list, &mut notes).map(|p| (p, notes))).await;
                let (paths, notes) = match read {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => return responder.error(e),
                    Err(e) => return responder.error(e.to_string()),
                };
                for note in &notes {
                    self.reporter.note(note);
                }
                let action = normalize_action(action);
                let (mode, action) = match action.as_deref() {
                    Some("open") => (Mode::Slab, None),
                    Some("aggressive") => (Mode::Aggressive, None),
                    _ => (mode.unwrap_or(self.default_mode), action),
                };
                if mode == Mode::Slab {
                    let result =
                        tokio::task::spawn_blocking(move || app::launch(&paths, Handoff::CommandLineOnly)).await;
                    respond_launch(responder, result);
                } else {
                    responder.ack(paths.len() as u64);
                    self.add(mode, action.as_deref(), paths).await;
                }
            }
            Request::Focus => {
                // The app asks the instance to focus it when it finds this batch holding the
                // endpoint; launching it again for that would start a loop.
                if self.launched.is_some_and(|at| at.elapsed() < FOCUS_QUIET) {
                    return responder.error("the Lighter app is starting");
                }
                self.launched = Some(Instant::now());
                let result = tokio::task::spawn_blocking(|| app::launch(&[], Handoff::CommandLineOnly)).await;
                respond_launch(responder, result);
            }
            Request::Ping => responder.ack(0),
        }
    }

    /// Runs until every session is idle and no click is waiting, then stops being the
    /// instance. Returns whether Ctrl+C stopped it.
    async fn drive(&mut self, mut server: Option<IpcServer>) -> bool {
        let mut interrupted = false;
        let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
        loop {
            for t in self.sessions.values_mut() {
                t.pump(&mut self.reporter);
            }
            if self.sessions.values().all(|t| t.session.is_idle()) {
                // A click that arrived in the meantime keeps the batch going.
                if let Some((request, responder)) = server.as_mut().and_then(IpcServer::try_recv) {
                    self.handle(request, responder).await;
                    continue;
                }
                for t in self.sessions.values_mut() {
                    t.pump(&mut self.reporter);
                }
                if let Some(s) = server.take() {
                    // Requests that raced the shutdown are refused unseen; their senders start a
                    // batch of their own, so no click is lost.
                    s.shutdown().await;
                }
                return interrupted;
            }
            batch::progress(self.sessions.values(), &mut self.reporter, &self.tally);
            let next = async {
                match server.as_mut() {
                    Some(s) => s.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(TICK) => {}
                received = next => match received {
                    Some((request, responder)) => self.handle(request, responder).await,
                    None => server = None,
                },
                _ = &mut ctrl_c => {
                    if interrupted {
                        self.reporter.flush();
                        std::process::exit(Exit::Interrupted.code());
                    }
                    interrupted = true;
                    self.reporter.note("stopping; press Ctrl+C again to quit now");
                    for t in self.sessions.values() {
                        t.session.cancel();
                    }
                    if let Some(s) = server.take() {
                        s.shutdown().await;
                    }
                    ctrl_c.set(tokio::signal::ctrl_c());
                }
            }
        }
    }
}

fn respond_launch(responder: Responder, result: Result<Result<(), String>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(())) => responder.ack(0),
        Ok(Err(e)) => responder.error(e),
        Err(e) => responder.error(e.to_string()),
    }
}
