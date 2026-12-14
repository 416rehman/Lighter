//! The desktop slab (`lighter-app`): `lighter app [paths]`, Slab-mode clicks and the IPC
//! endpoint every Lighter process shares.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::ArgMatches;
use lighter_ipc::{Ack, ClientOptions, Connection, Endpoint, Mode, Request, Source};

use crate::Exit;
use crate::batch::absolute;
use crate::engine::eprintln_lossy;

/// Overrides the per-user endpoint (a pipe name on Windows, a socket path elsewhere), so tests
/// and side-by-side installs never meet the user's running Lighter.
pub const ENDPOINT_ENV: &str = "LIGHTER_IPC_ENDPOINT";

#[cfg(windows)]
const APP_EXECUTABLE: &str = "lighter-app.exe";
#[cfg(not(windows))]
const APP_EXECUTABLE: &str = "lighter-app";

/// How long a freshly started app gets to open its endpoint before its files are handed over.
const APP_START_TIMEOUT: Duration = Duration::from_secs(10);

/// The endpoint of "the instance".
pub fn endpoint() -> Result<Endpoint, String> {
    match std::env::var_os(ENDPOINT_ENV).filter(|v| !v.is_empty()) {
        Some(value) => custom_endpoint(value),
        None => Endpoint::for_current_user().map_err(|e| e.to_string()),
    }
}

#[cfg(windows)]
fn custom_endpoint(value: OsString) -> Result<Endpoint, String> {
    let text = value.to_string_lossy();
    let name = if text.len() >= 9 && text[..9].eq_ignore_ascii_case(r"\\.\pipe\") {
        value
    } else {
        OsString::from(format!(r"\\.\pipe\{text}"))
    };
    Endpoint::named_pipe(name).map_err(|e| format!("{ENDPOINT_ENV}: {e}"))
}

#[cfg(unix)]
fn custom_endpoint(value: OsString) -> Result<Endpoint, String> {
    Endpoint::unix_socket(PathBuf::from(value)).map_err(|e| format!("{ENDPOINT_ENV}: {e}"))
}

/// Sends a request to the running instance. `Ok(None)`: there is none.
pub fn forward(request: &Request) -> Result<Option<Ack>, String> {
    let endpoint = endpoint()?;
    let options = ClientOptions::default();
    match Connection::connect(&endpoint, &options).and_then(|mut c| c.request(request)) {
        Ok(ack) => Ok(Some(ack)),
        Err(e) if e.is_no_instance() => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// `lighter app [paths]`.
pub fn run_command(matches: &ArgMatches) -> Exit {
    let paths: Vec<PathBuf> =
        matches.get_many::<PathBuf>("paths").map(|v| v.map(|p| absolute(p)).collect()).unwrap_or_default();
    let missing: Vec<&PathBuf> = paths.iter().filter(|p| p.symlink_metadata().is_err()).collect();
    if let Some(first) = missing.first() {
        return crate::fail(format!("no such file or folder: {}", first.display()));
    }
    match open(paths, Source::Cli) {
        Ok(()) => Exit::Ok,
        Err(e) => crate::fail(e),
    }
}

/// Shows the slab with `paths` loaded (or just brings it forward): through the running
/// instance when there is one, otherwise by starting `lighter-app`.
pub fn open(paths: Vec<PathBuf>, source: Source) -> Result<(), String> {
    let request = if paths.is_empty() {
        Request::Focus
    } else {
        Request::Open { mode: Some(Mode::Slab), source, action: None, paths: paths.clone() }
    };
    if forward(&request)?.is_some() {
        return Ok(());
    }
    launch(&paths, Handoff::Endpoint)
}

/// How [`launch`] may pass a selection too long for the app's command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handoff {
    /// Through the instance endpoint, once the started app listens on it.
    Endpoint,
    /// The caller holds the endpoint itself (a running batch), so the app cannot listen there:
    /// a request sent to it would come back to the caller and start the app again.
    CommandLineOnly,
}

/// Whether `paths` go on the app's command line, or wait for the endpoint.
fn plan(command_line: usize, items: usize, handoff: Handoff) -> Result<bool, String> {
    if command_line <= MAX_COMMAND_LINE {
        return Ok(true);
    }
    match handoff {
        Handoff::Endpoint => Ok(false),
        Handoff::CommandLineOnly => Err(format!(
            "{items} items are too many to open in the Lighter app while a batch is running; \
             try again when it finishes, or drop them onto the app"
        )),
    }
}

/// Starts `lighter-app` with `paths`, detached from this process. Selections too long for a
/// command line are handed over through IPC once the app is listening, when `handoff` allows.
pub fn launch(paths: &[PathBuf], handoff: Handoff) -> Result<(), String> {
    let exe = find_app().ok_or_else(|| {
        format!("the Lighter desktop app ({APP_EXECUTABLE}) is not installed next to lighter or on PATH")
    })?;
    let fits = plan(command_line_len(&exe, paths), paths.len(), handoff)?;
    let args: &[PathBuf] = if fits { paths } else { &[] };
    spawn_detached(&exe, args).map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    if fits {
        return Ok(());
    }
    let request = Request::Open { mode: Some(Mode::Slab), source: Source::Cli, action: None, paths: paths.to_vec() };
    let deadline = Instant::now() + APP_START_TIMEOUT;
    loop {
        match forward(&request) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
            Ok(None) => {
                return Err(format!(
                    "the app is open, but {} items are too many to pass to it; drop them onto the app",
                    paths.len()
                ));
            }
            Err(e) => return Err(e),
        }
    }
}

/// `lighter-app` beside this executable (also through a symlinked `lighter`), else on PATH.
fn find_app() -> Option<PathBuf> {
    let beside = |exe: PathBuf| exe.parent().map(|d| d.join(APP_EXECUTABLE)).filter(|p| p.is_file());
    if let Ok(exe) = std::env::current_exe() {
        if let Some(found) = beside(exe.clone()) {
            return Some(found);
        }
        if let Some(found) = std::fs::canonicalize(&exe).ok().and_then(beside) {
            return Some(found);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(APP_EXECUTABLE)).find(|p| p.is_file())
}

#[cfg(windows)]
const MAX_COMMAND_LINE: usize = 32_000;
#[cfg(not(windows))]
const MAX_COMMAND_LINE: usize = 128 * 1024;

fn command_line_len(exe: &Path, paths: &[PathBuf]) -> usize {
    exe.as_os_str().len() + 3 + paths.iter().map(|p| p.as_os_str().len() + 3).sum::<usize>()
}

fn spawn_detached(exe: &Path, args: &[PathBuf]) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn().map(drop)
}

/// Prints a line unless `silent`.
pub fn say(silent: bool, line: &str) {
    if !silent {
        eprintln_lossy(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_never_hands_a_long_selection_to_itself() {
        assert_eq!(plan(100, 2, Handoff::CommandLineOnly), Ok(true));
        assert_eq!(plan(MAX_COMMAND_LINE + 1, 5000, Handoff::Endpoint), Ok(false));
        let refused = plan(MAX_COMMAND_LINE + 1, 5000, Handoff::CommandLineOnly).unwrap_err();
        assert!(refused.contains("5000 items"), "{refused}");
    }
}
