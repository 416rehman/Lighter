//! Delivering a selection: to the running instance over the per-user pipe when there is one,
//! otherwise through a list file and one `lighter.exe --from-list` process. Never one process
//! per file and never a command line that grows with the selection.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lighter_ipc::list_file::{self, ListFileError};
use lighter_ipc::{
    ClientError, ClientOptions, Connection, Endpoint, MAX_PATHS_PER_MESSAGE, Mode, Phase, Request, Source,
};
use windows::Win32::Foundation::{E_FAIL, E_UNEXPECTED, ERROR_ACCESS_DENIED};
use windows::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_DEFAULT_ERROR_MODE, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows_core::{HRESULT, PCWSTR, PWSTR};

use super::command::Profile;
use super::module;
use super::wide::wide_os;
use crate::protocol::{self, INLINE_LIMIT_BYTES};
use crate::settings::ShellMode;

/// A right-click waits at most 200 ms for the instance to accept the connection.
/// After that, any read or write may stall for at most a second, so a wedged instance delays
/// Explorer by a bounded amount. A live instance answers within milliseconds; one that stalls
/// after reading everything keeps the selection (see [`Delivery::Unconfirmed`]).
const OPTIONS: ClientOptions =
    ClientOptions { connect_timeout: Duration::from_millis(200), io_timeout: Duration::from_secs(1) };

enum Delivery {
    /// The instance acknowledged the selection.
    Accepted,
    /// Sent completely to a live instance that did not answer in time: it may still act on it,
    /// so starting a batch process as well could process the files twice.
    Unconfirmed,
    /// No instance took it (none running, shutting down, refused, busy, broken or foreign).
    Unavailable,
}

pub(crate) fn send(
    profile: Profile,
    mode: ShellMode,
    action: Option<&str>,
    paths: Vec<PathBuf>,
) -> windows_core::Result<()> {
    let mode = ipc_mode(mode);
    let inline = paths.len() <= MAX_PATHS_PER_MESSAGE && protocol::inline_message_len(&paths) <= INLINE_LIMIT_BYTES;
    let action_owned = action.map(str::to_owned);
    let request = if inline {
        Request::Open { mode: Some(mode), source: Source::Shell, action: action_owned, paths }
    } else {
        Request::OpenList { mode: Some(mode), source: Source::Shell, action: action_owned, list: write_list(&paths)? }
    };
    match deliver(profile.endpoint().as_ref(), &request) {
        Delivery::Accepted | Delivery::Unconfirmed => return Ok(()),
        Delivery::Unavailable => {}
    }
    // An undelivered `open_list` was never read, so the batch process takes over its file.
    let list = match request {
        Request::Open { paths, .. } => write_list(&paths)?,
        Request::OpenList { list, .. } => list,
        Request::Focus | Request::Ping => return Err(E_UNEXPECTED.into()),
    };
    launch_batch(mode, action, list)
}

fn ipc_mode(mode: ShellMode) -> Mode {
    match mode {
        ShellMode::Instant => Mode::Instant,
        ShellMode::Aggressive => Mode::Aggressive,
        ShellMode::Slab => Mode::Slab,
    }
}

fn deliver(endpoint: Option<&Endpoint>, request: &Request) -> Delivery {
    let Some(endpoint) = endpoint else { return Delivery::Unavailable };
    // `request` also lets the instance take the foreground (AllowSetForegroundWindow), which the
    // slab needs and which Explorer may grant only now, at click time.
    match Connection::connect(endpoint, &OPTIONS).and_then(|mut connection| connection.request(request)) {
        Ok(_) => Delivery::Accepted,
        Err(ClientError::Timeout(Phase::Reply)) => Delivery::Unconfirmed,
        // Everything else means no live instance has the selection: refused (shutting down or
        // otherwise), busy past the connect budget, foreign or elevated owner, or a peer that
        // hung up mid-exchange (which a crashed instance does). The batch process reports
        // whatever it cannot do through its own notification.
        Err(_) => Delivery::Unavailable,
    }
}

/// `%TEMP%\lighter-batch-<uuid>.list`, written atomically by `lighter-ipc` (lossless WTF-8,
/// quoting for names a plain line cannot carry).
fn write_list(paths: &[PathBuf]) -> windows_core::Result<PathBuf> {
    list_file::write(paths).map_err(|e| match e {
        ListFileError::Io { source, .. } => {
            source.raw_os_error().map_or(E_FAIL, |code| HRESULT::from_win32(code as u32)).into()
        }
        _ => E_FAIL.into(),
    })
}

fn launch_batch(mode: Mode, action: Option<&str>, list: PathBuf) -> windows_core::Result<()> {
    let result = module::directory()
        .ok_or_else(|| windows_core::Error::from(E_FAIL))
        .and_then(|dir| spawn(&dir.join(crate::manifest::CLI_EXECUTABLE), &dir, &list, mode, action));
    if result.is_err() {
        let _ = list_file::remove_batch_file(&list);
    }
    result
}

fn spawn(exe: &Path, dir: &Path, list: &Path, mode: Mode, action: Option<&str>) -> windows_core::Result<()> {
    let mut command_line = Vec::new();
    for arg in
        [exe.as_os_str(), OsStr::new("--from-list"), list.as_os_str(), OsStr::new("--mode"), OsStr::new(mode.as_str())]
    {
        protocol::push_arg(&mut command_line, &arg.encode_wide().collect::<Vec<u16>>());
    }
    if let Some(slug) = action {
        for arg in [OsStr::new("--shell-action"), OsStr::new(slug)] {
            protocol::push_arg(&mut command_line, &arg.encode_wide().collect::<Vec<u16>>());
        }
    }
    command_line.push(0);
    let application = wide_os(exe.as_os_str());
    let directory = wide_os(dir.as_os_str());
    let base = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_DEFAULT_ERROR_MODE;
    // Explorer's COM surrogate can sit in a job that is torn down with it; the batch must outlive
    // the menu. Jobs that forbid breakaway reject the flag, so retry without it.
    for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
        // CreateProcessW may write to the command line buffer, so every attempt gets a copy.
        let mut command_line = command_line.clone();
        match create_process(&application, &mut command_line, &directory, flags) {
            Ok(info) => {
                if mode == Mode::Slab {
                    // SAFETY: plain call; lets the new process bring the slab to the front.
                    let _ = unsafe { AllowSetForegroundWindow(info.dwProcessId) };
                }
                // SAFETY: CreateProcessW returned these handles to us; each is closed once here.
                drop(unsafe {
                    (OwnedHandle::from_raw_handle(info.hProcess.0), OwnedHandle::from_raw_handle(info.hThread.0))
                });
                return Ok(());
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() && flags.contains(CREATE_BREAKAWAY_FROM_JOB) => {}
            Err(e) => return Err(e),
        }
    }
    Err(ERROR_ACCESS_DENIED.to_hresult().into())
}

fn create_process(
    application: &[u16],
    command_line: &mut [u16],
    directory: &[u16],
    flags: PROCESS_CREATION_FLAGS,
) -> windows_core::Result<PROCESS_INFORMATION> {
    let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: all strings are NUL-terminated; the command line buffer is mutable as required;
    // handles are not inherited.
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            None,
            PCWSTR(directory.as_ptr()),
            &startup,
            &mut info,
        )?
    };
    Ok(info)
}
