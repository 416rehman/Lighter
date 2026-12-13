//! Context-menu batches: `lighter --from-list <file>` (Explorer, Nautilus) and
//! `lighter --from-shell <paths...>` (Dolphin, Nemo, Thunar, Finder).
//!
//! The first click starts a batch process that becomes "the instance" while it
//! runs: later clicks reach it over IPC and join the same batch, so a user who right-clicks five
//! folders in a row gets one notification for all of them. A click while the desktop app is open
//! goes to the app instead. Slab-mode clicks open the app with the selection.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::ArgMatches;
use lighter_core::config::{GlobalDefaults, ShellMode};
use lighter_core::session::{Engine, SessionOptions};
use lighter_ipc::{Claim, ClientOptions, IpcServer, Mode, Request, Responder, ServerError, Source, list_file};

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
        mode: matches.get_one::<String>("mode").and_then(|m| Mode::from_str(m).ok()),
    }
}

/// The click's mode when the shell did not say: the `[shell] mode` Global Default.
fn configured_mode(loaded: &Loaded) -> Mode {
    let (global, _) = GlobalDefaults::load(&loaded.paths.config_file(), &loaded.schema);
    match global.shell().mode {
        ShellMode::Instant => Mode::Instant,
        ShellMode::Slab => Mode::Slab,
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
    let mode = opts.mode.unwrap_or_else(|| configured_mode(&loaded));
    let request = match &input {
        Input::List(list) => Request::OpenList { mode: Some(mode), source: Source::Shell, list: batch::absolute(list) },
        Input::Paths(paths) => Request::Open {
            mode: Some(mode),
            source: Source::Shell,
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
                "--mode slab opens the files in the Lighter app, which has its own settings; \
                 leave out the settings flags, or use --mode instant to compress with them",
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
    run.add(mode, paths).await;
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

/// The batch this process runs as the instance: one session per mode, reported as one.
struct InstanceBatch {
    engine: Engine,
    reporter: Reporter,
    sessions: BTreeMap<&'static str, Tracked>,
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

impl InstanceBatch {
    /// Adds paths to the session of `mode` (Instant or Aggressive). Paths that do not exist are
    /// reported as failures. The existence checks run off the async threads, so a slow disk
    /// never holds up the IPC endpoint.
    async fn add(&mut self, mode: Mode, paths: Vec<PathBuf>) {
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
        let key = if mode == Mode::Aggressive { "aggressive" } else { "instant" };
        if !self.sessions.contains_key(key) {
            let session = self.engine.create_session(SessionOptions::default());
            let mut overrides = Vec::with_capacity(self.overrides.len() + 1);
            if mode == Mode::Aggressive {
                overrides.push(settings::aggressive());
            }
            overrides.extend_from_slice(&self.overrides);
            // Never compress with settings other than the ones asked for.
            if let Err(e) = settings::apply(&session, &overrides) {
                self.reporter.error(&e.to_string());
                return;
            }
            self.sessions.insert(key, Tracked::new(session));
        }
        if let Some(tracked) = self.sessions.get_mut(key) {
            tracked.session.add_paths(existing);
        }
    }

    /// A request from a later click (or `lighter app`) while this batch runs.
    async fn handle(&mut self, request: Request, responder: Responder) {
        match request {
            Request::Open { mode, paths, .. } => {
                let mode = mode.unwrap_or(self.default_mode);
                if mode == Mode::Slab {
                    let result =
                        tokio::task::spawn_blocking(move || app::launch(&paths, Handoff::CommandLineOnly)).await;
                    respond_launch(responder, result);
                } else {
                    // Answer first: the click is done once its paths are queued here; missing
                    // ones are reported by this batch like its own.
                    responder.ack(paths.len() as u64);
                    self.add(mode, paths.iter().map(|p| batch::absolute(p)).collect()).await;
                }
            }
            Request::OpenList { mode, list, .. } => {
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
                let mode = mode.unwrap_or(self.default_mode);
                if mode == Mode::Slab {
                    let result =
                        tokio::task::spawn_blocking(move || app::launch(&paths, Handoff::CommandLineOnly)).await;
                    respond_launch(responder, result);
                } else {
                    responder.ack(paths.len() as u64);
                    self.add(mode, paths).await;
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
