//! `lighter`: the command line.
//!
//! Compresses paths in-process with the pure-Rust codecs and hands C/C++ engines to the
//! sandbox workers, runs context-menu batches (`--from-list`, `--from-shell`) as the single
//! instance with one notification per batch, and hosts `watch`, `serve`, `undo`, `config`,
//! shell registration, `update` and `lighter://` links.

mod app;
mod batch;
mod cli;
mod completions;
mod config_cmd;
mod console;
mod engine;
mod instance;
mod report;
mod reveal;
mod serve;
mod settings;
mod shell;
mod stdin;
mod toast;
mod undo_cmd;
mod update;
mod uri;
mod watch;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::ArgMatches;
use clap::error::ErrorKind;

use crate::engine::eprintln_lossy;
use crate::report::ReportOptions;

/// Exit statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok,
    /// Bad arguments, or Lighter could not start.
    Usage,
    /// Some files failed and `--fail-on-error` was given.
    Failed,
    /// Nothing was compressed.
    Nothing,
    /// Stopped with Ctrl+C.
    Interrupted,
}

impl Exit {
    pub fn code(self) -> i32 {
        match self {
            Exit::Ok => 0,
            Exit::Usage => 1,
            Exit::Failed => 2,
            Exit::Nothing => 3,
            Exit::Interrupted => 130,
        }
    }
}

/// Reports a setup problem and returns the usage/setup status.
pub fn fail(message: impl std::fmt::Display) -> Exit {
    let style = console::Style::for_stream(console::stderr_is_terminal(), console::Stream::Stderr);
    eprintln_lossy(&style.error(&format!("lighter: {message}")));
    Exit::Usage
}

fn main() -> ExitCode {
    // Started by a notification button or the file manager: drop the console Windows created
    // for us before anything else, so no window lingers.
    if std::env::args_os().skip(1).any(|a| a == "--uri" || a == "--from-list" || a == "--from-shell") {
        console::release_private_console();
    }
    init_logging();
    let exit = run();
    ExitCode::from(exit.code() as u8)
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("LIGHTER_LOG").unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .try_init();
}

fn run() -> Exit {
    let loaded = match engine::load() {
        Ok(l) => l,
        Err(e) => return fail(format!("{e:#}")),
    };
    let matches = match cli::command(&loaded.schema).try_get_matches() {
        Ok(m) => m,
        Err(e) => {
            let _ = e.print();
            return match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => Exit::Ok,
                ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => Exit::Usage,
                _ => Exit::Usage,
            };
        }
    };

    // Commands that never start the engine.
    match matches.subcommand() {
        Some(("completions", m)) => return completions::run(&loaded.schema, m),
        Some(("shell", m)) => return shell::run(m),
        Some(("update", _)) => return update::run(),
        Some(("app", m)) => return app::run_command(m),
        _ => {}
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("lighter-rt").build() {
        Ok(rt) => rt,
        Err(e) => return fail(format!("cannot start the async runtime: {e}")),
    };
    runtime.block_on(dispatch(loaded, matches))
}

async fn dispatch(loaded: engine::Loaded, matches: ArgMatches) -> Exit {
    match matches.subcommand() {
        Some(("watch", m)) => return watch::run(loaded, m).await,
        Some(("serve", m)) => return serve::run(loaded, m).await,
        Some(("config", m)) => return config_cmd::run(loaded, m),
        Some(("undo", m)) => return undo_cmd::run(loaded, m),
        _ => {}
    }
    if let Some(uri) = matches.get_one::<String>("uri") {
        return uri::run(loaded, uri, !matches.get_flag("no-toast")).await;
    }
    let paths: Vec<PathBuf> = matches.get_many::<PathBuf>("paths").map(|v| v.cloned().collect()).unwrap_or_default();
    if let Some(list) = matches.get_one::<PathBuf>("from-list") {
        return instance::run(loaded, &matches, instance::Input::List(list.clone())).await;
    }
    if matches.get_flag("from-shell") {
        return instance::run(loaded, &matches, instance::Input::Paths(paths)).await;
    }
    let overrides = match settings::from_matches(&matches, &loaded.schema, &loaded.registry) {
        Ok(o) => o,
        Err(e) => return fail(e),
    };
    let report = ReportOptions {
        json: matches.get_flag("json"),
        silent: matches.get_flag("silent"),
        to_stderr: matches.get_flag("stdin"),
        timestamps: false,
    };
    if matches.get_flag("stdin") {
        return stdin::run(loaded, overrides, report, matches.get_flag("fail-on-error")).await;
    }
    if paths.is_empty() {
        let mut cmd = cli::command(&loaded.schema);
        let usage = cmd.render_usage();
        eprintln_lossy(&format!("{usage}\n\nGive files or folders to compress. For more, run `lighter --help`."));
        return Exit::Usage;
    }
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return fail(format!("{e:#}")),
    };
    started.warn(report.silent || report.json);
    batch::run_paths(
        started,
        batch::PathsRun { paths, overrides, report, fail_on_error: matches.get_flag("fail-on-error") },
    )
    .await
}
