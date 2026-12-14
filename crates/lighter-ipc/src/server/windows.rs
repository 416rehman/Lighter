//! Named-pipe server: the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE` so
//! exactly one process can own the name; an instance is always open (a fresh one pending, or
//! a failed one recycled) so concurrent clients never see "file not found" while the server
//! runs, and nobody else can create the name meanwhile.

use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use tokio::task::{JoinHandle, JoinSet};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

use super::{RETRY_DELAY, ServerError, Shared, StopSignal, serve_connection, wind_down};
use crate::endpoint::Endpoint;
use crate::sys::windows::{self as sys, ConnectError, SecurityDescriptor};

/// Pipe buffer quota for requests; large path lists stream through it.
const PIPE_IN_BUFFER: u32 = 256 * 1024;
/// Bound probes of an existing name during startup and shutdown.
const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) struct Bound {
    task: JoinHandle<OsString>,
}

impl Bound {
    /// Let the runtime reap cancelled I/O before a client can connect to a stale listener.
    pub(super) async fn release(self) {
        let Ok(name) = self.task.await else { return };
        let wide = sys::to_wide_nul(&name);
        let deadline = Instant::now() + PROBE_TIMEOUT;
        loop {
            // Mio can retain a dropped pipe until its overlapped operation completes.
            // Probe without connecting. A successor may already own the name, so bound
            // the wait and never consume one of its pipe instances.
            // SAFETY: `wide` is a NUL-terminated pipe name valid throughout the call.
            let available = unsafe { WaitNamedPipeW(wide.as_ptr(), 1) } != 0;
            if !available && io::Error::last_os_error().raw_os_error() != Some(ERROR_SEM_TIMEOUT as i32) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

pub(super) fn create(name: &OsStr, descriptor: &SecurityDescriptor, first: bool) -> io::Result<NamedPipeServer> {
    let mut attributes = descriptor.attributes();
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true)
        .pipe_mode(PipeMode::Byte)
        .in_buffer_size(PIPE_IN_BUFFER);
    // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES for the duration of the call and its
    // descriptor is owned by `descriptor`, which the caller keeps alive.
    unsafe { options.create_with_security_attributes_raw(name, (&raw mut attributes).cast()) }
}

pub(super) fn bind(endpoint: &Endpoint, shared: Arc<Shared>, stop: StopSignal) -> Result<Option<Bound>, ServerError> {
    let user = sys::current_user()?;
    let descriptor = SecurityDescriptor::for_user(user)?;
    let name = endpoint.as_os_str().to_owned();
    // A holder that disappears between our create and our probe is retried.
    for _ in 0..3 {
        let first = match create(&name, &descriptor, true) {
            Ok(first) => first,
            Err(e) if matches!(e.raw_os_error().map(|c| c as u32), Some(ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY)) => {
                match sys::connect(&name, PROBE_TIMEOUT, user) {
                    // A live instance of ours (busy counts: nobody else may create instances).
                    Ok(_) | Err(ConnectError::TimedOut) => return Ok(None),
                    Err(ConnectError::NotFound) => continue,
                    Err(ConnectError::ForeignOwner) => {
                        return Err(ServerError::Hijacked(format!(
                            "{endpoint} is held by another account; Lighter cannot act as the single instance. \
                             Sign out and back in to clear it"
                        )));
                    }
                    Err(ConnectError::AccessDenied) => {
                        return Err(ServerError::Denied(
                            "Lighter is already running with different privileges (for example as administrator); \
                             close it or run Lighter the same way"
                                .into(),
                        ));
                    }
                    Err(ConnectError::Io(e)) => return Err(ServerError::Io(e)),
                }
            }
            Err(e) => return Err(ServerError::Io(e)),
        };
        let task = tokio::spawn(accept_loop(first, name, descriptor, shared, stop));
        return Ok(Some(Bound { task }));
    }
    Err(ServerError::Io(io::Error::other(format!("{endpoint} kept appearing and disappearing; try again"))))
}

async fn accept_loop(
    first: NamedPipeServer,
    name: OsString,
    descriptor: SecurityDescriptor,
    shared: Arc<Shared>,
    mut stop: StopSignal,
) -> OsString {
    let mut connections = JoinSet::new();
    let mut pending = Some(first);
    loop {
        let server = match pending.take() {
            Some(server) => server,
            None => match create(&name, &descriptor, false) {
                Ok(server) => server,
                Err(e) => {
                    tracing::warn!(error = %e, "cannot create an IPC pipe instance; retrying");
                    tokio::select! {
                        _ = tokio::time::sleep(RETRY_DELAY) => continue,
                        _ = stop.changed() => break,
                    }
                }
            },
        };
        let permit = tokio::select! {
            // While a slot is free, go on to serve a client that is already waiting.
            biased;
            permit = shared.connections.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
            _ = stop.changed() => break,
        };
        let connected = tokio::select! {
            // A client that already opened this instance is served (and refused, if the
            // server is stopping) rather than cut off.
            biased;
            connected = server.connect() => connected,
            _ = stop.changed() => break,
        };
        // Once stopped, no new instance: the name must disappear so a successor can take it.
        let stopping = stop.has_changed().is_err();
        if !stopping {
            // Create the next instance before serving so the next client connects at once;
            // on failure the top of the loop retries while this connection is served.
            match create(&name, &descriptor, false) {
                Ok(next) => pending = Some(next),
                Err(e) => tracing::warn!(error = %e, "cannot create the next IPC pipe instance"),
            }
        }
        match connected {
            Ok(()) => {
                connections.spawn(serve_connection(server, shared.clone(), permit, stop.clone()));
            }
            // Typically the client gave up before we connected (ERROR_NO_DATA). Without a
            // next instance, recycle this one so the name never lapses.
            Err(e) => {
                tracing::debug!(error = %e, "IPC client went away before it was accepted");
                if !stopping && pending.is_none() && server.disconnect().is_ok() {
                    pending = Some(server);
                }
            }
        }
        if stopping {
            break;
        }
        while connections.try_join_next().is_some() {}
    }
    drop(pending);
    wind_down(connections).await;
    name
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, CreateWellKnownSid, DACL_SECURITY_INFORMATION, DuplicateTokenEx, GetLengthSid,
        ImpersonateLoggedOnUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, RevertToSelf, SID_AND_ATTRIBUTES,
        SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_MANDATORY_LABEL, TokenImpersonation,
        TokenIntegrityLevel, WinLowLabelSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::*;
    use crate::{ClientError, ClientOptions, Connection, IpcServer, Phase, Request, Source};

    const SE_GROUP_INTEGRITY: u32 = 0x20;

    fn unique_endpoint(tag: &str) -> Endpoint {
        Endpoint::named_pipe(format!(
            r"\\.\pipe\lighter-ipc-test-{tag}-{}-{}",
            std::process::id(),
            crate::rand::uuid_v4()
        ))
        .unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
    }

    fn pipe_sddl(handle: HANDLE) -> String {
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: valid handle opened with READ_CONTROL; out pointers are valid.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(rc, 0);
        let mut text: *mut u16 = ptr::null_mut();
        // SAFETY: `descriptor` is valid; the output string is freed below.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut text,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0);
        // SAFETY: NUL-terminated string from the conversion above.
        let sddl = unsafe { sys::wide_cstr_to_string(text) }.unwrap();
        // SAFETY: both allocations came from the calls above and are not used again.
        unsafe {
            LocalFree(text.cast());
            LocalFree(descriptor);
        }
        sddl
    }

    #[test]
    fn pipe_is_owned_by_the_user_and_only_the_user_and_system_may_open_it() {
        let rt = runtime();
        let endpoint = unique_endpoint("dacl");
        let _server = rt.block_on(async { IpcServer::try_bind_at(endpoint.clone()) }).unwrap().unwrap();
        let user = sys::current_user().unwrap();
        let stream = sys::connect(endpoint.as_os_str(), Duration::from_secs(1), user).ok().unwrap();
        let sddl = pipe_sddl(stream.raw_handle());
        // SDDL abbreviates the built-in local administrator SID (-500) as "LA".
        let matches_user = |id: &str| id == user.string || (user.string.ends_with("-500") && id == "LA");
        let owner = sddl
            .strip_prefix("O:")
            .and_then(|rest| rest.split_once("D:P("))
            .map(|(owner, _)| owner)
            .unwrap_or_default();
        assert!(matches_user(owner), "{sddl}");
        let aces: Vec<&str> = sddl.split('(').skip(1).map(|ace| ace.trim_end_matches(')')).collect();
        assert_eq!(aces.len(), 2, "{sddl}");
        let trustees: Vec<&str> = aces.iter().map(|ace| ace.rsplit(';').next().unwrap()).collect();
        assert!(trustees.contains(&"SY") && trustees.iter().any(|&t| matches_user(t)), "{sddl}");
        assert!(aces.iter().all(|ace| ace.starts_with("A;")), "only allow ACEs expected: {sddl}");
        assert_eq!(SecurityDescriptor::sddl_for(user), format!("O:{0}D:P(A;;GA;;;SY)(A;;GA;;;{0})", user.string));
    }

    /// Opens the pipe while impersonating `token` on a fresh thread; returns the Win32 error.
    fn open_as(token: HANDLE, name: &OsStr, access: u32) -> u32 {
        let token = token as usize;
        let wide = sys::to_wide_nul(name);
        std::thread::spawn(move || {
            // SAFETY: `token` is a valid token handle kept open by the caller until join.
            assert_ne!(unsafe { ImpersonateLoggedOnUser(token as HANDLE) }, 0, "{}", io::Error::last_os_error());
            // SAFETY: `wide` is NUL-terminated.
            let h = unsafe { CreateFileW(wide.as_ptr(), access, 0, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut()) };
            let result = if h == INVALID_HANDLE_VALUE {
                io::Error::last_os_error().raw_os_error().unwrap() as u32
            } else {
                drop(sys::owned(h));
                0
            };
            // SAFETY: ends the impersonation started above on this thread.
            unsafe { RevertToSelf() };
            result
        })
        .join()
        .unwrap()
    }

    fn process_token() -> HANDLE {
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: pseudo-handle and a valid out pointer.
        assert_ne!(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token) }, 0);
        token
    }

    #[test]
    fn principals_without_the_user_sid_and_low_integrity_callers_are_denied() {
        let rt = runtime();
        let endpoint = unique_endpoint("deny");
        let _server = rt.block_on(async { IpcServer::try_bind_at(endpoint.clone()) }).unwrap().unwrap();
        let user = sys::current_user().unwrap();
        let process = sys::owned(process_token());
        let process_raw = sys::raw(&process);

        // Control: our own token (impersonated the same way) may connect.
        assert_eq!(open_as(process_raw, endpoint.as_os_str(), GENERIC_READ | GENERIC_WRITE), 0);

        // A token whose user SID is deny-only stands in for "another principal": it keeps every
        // group (Everyone, Authenticated Users, Administrators...) but not our identity. The
        // default pipe DACL would still grant Everyone read access; ours grants nothing.
        let mut disable = SID_AND_ATTRIBUTES { Sid: user.as_psid(), Attributes: 0 };
        let mut restricted: HANDLE = ptr::null_mut();
        // SAFETY: valid token handle; one SID_AND_ATTRIBUTES entry; valid out pointer.
        let ok = unsafe {
            CreateRestrictedToken(process_raw, 0, 1, &raw mut disable, 0, ptr::null(), 0, ptr::null(), &mut restricted)
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        let restricted = sys::owned(restricted);
        assert_eq!(open_as(sys::raw(&restricted), endpoint.as_os_str(), GENERIC_READ), ERROR_ACCESS_DENIED);
        assert_eq!(
            open_as(sys::raw(&restricted), endpoint.as_os_str(), GENERIC_READ | GENERIC_WRITE),
            ERROR_ACCESS_DENIED
        );

        // Same user at low integrity (a sandboxed process): no write-up, so it cannot send.
        let mut low: HANDLE = ptr::null_mut();
        // SAFETY: valid token handle and out pointer.
        let ok = unsafe {
            DuplicateTokenEx(
                process_raw,
                TOKEN_ALL_ACCESS,
                ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut low,
            )
        };
        assert_ne!(ok, 0);
        let low = sys::owned(low);
        let mut sid = [0u64; 9];
        let mut sid_len = size_of_val(&sid) as u32;
        // SAFETY: `sid` is large enough for any well-known SID (SECURITY_MAX_SID_SIZE = 68).
        assert_ne!(
            unsafe { CreateWellKnownSid(WinLowLabelSid, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut sid_len) },
            0
        );
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: sid.as_mut_ptr().cast(), Attributes: SE_GROUP_INTEGRITY },
        };
        // SAFETY: `label` and the SID it points to are valid for the call.
        let size = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(sid.as_mut_ptr().cast()) };
        // SAFETY: as above; the token was opened with TOKEN_ADJUST_DEFAULT (TOKEN_ALL_ACCESS).
        let ok = unsafe { SetTokenInformation(sys::raw(&low), TokenIntegrityLevel, (&raw const label).cast(), size) };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        assert_eq!(open_as(sys::raw(&low), endpoint.as_os_str(), GENERIC_READ | GENERIC_WRITE), ERROR_ACCESS_DENIED);
    }

    #[test]
    fn clients_check_the_pipe_owner() {
        let rt = runtime();
        let endpoint = unique_endpoint("owner");
        let _server = rt.block_on(async { IpcServer::try_bind_at(endpoint.clone()) }).unwrap().unwrap();
        let user = sys::current_user().unwrap();
        let stream = sys::connect(endpoint.as_os_str(), Duration::from_secs(1), user).ok().unwrap();
        assert!(sys::owner_is(stream.raw_handle(), user).unwrap());
        let system = sys::UserSid::well_known_for_test(windows_sys::Win32::Security::WinLocalSystemSid);
        assert!(!sys::owner_is(stream.raw_handle(), &system).unwrap());
    }

    #[test]
    fn clients_find_the_instance_process_for_foreground_rights() {
        let rt = runtime();
        let endpoint = unique_endpoint("pid");
        let _server = rt.block_on(async { IpcServer::try_bind_at(endpoint.clone()) }).unwrap().unwrap();
        let stream =
            sys::connect(endpoint.as_os_str(), Duration::from_secs(1), sys::current_user().unwrap()).ok().unwrap();
        assert_eq!(stream.server_process_id_for_test(), Some(std::process::id()));
        stream.allow_server_foreground();
    }

    #[test]
    fn connect_times_out_while_every_instance_is_busy() {
        let rt = runtime();
        let endpoint = unique_endpoint("busy");
        rt.block_on(async {
            let only =
                ServerOptions::new().first_pipe_instance(true).max_instances(1).create(endpoint.as_os_str()).unwrap();
            let _occupant = tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint.as_os_str()).unwrap();
            only.connect().await.unwrap();
            let options = ClientOptions { connect_timeout: Duration::from_millis(200), ..ClientOptions::default() };
            let start = std::time::Instant::now();
            let result = tokio::task::spawn_blocking(move || Connection::connect(&endpoint, &options).map(|_| ()))
                .await
                .unwrap();
            let elapsed = start.elapsed();
            assert!(matches!(result, Err(ClientError::Timeout(Phase::Connect))), "{result:?}");
            assert!(elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(2), "{elapsed:?}");
        });
    }

    #[test]
    fn send_stalls_time_out() {
        let rt = runtime();
        let endpoint = unique_endpoint("stall");
        let descriptor = SecurityDescriptor::for_user(sys::current_user().unwrap()).unwrap();
        rt.block_on(async {
            // Accepts the connection but never reads from it.
            let deaf = create(endpoint.as_os_str(), &descriptor, true).unwrap();
            let target = endpoint.clone();
            let client = tokio::task::spawn_blocking(move || {
                let options = ClientOptions { io_timeout: Duration::from_millis(300), ..ClientOptions::default() };
                let paths: Vec<std::path::PathBuf> =
                    (0..100_000).map(|i| format!(r"C:\never\read\{i:0>150}").into()).collect();
                let start = std::time::Instant::now();
                let result = Connection::connect(&target, &options)?.request(&Request::Open {
                    mode: None,
                    source: Source::Cli,
                    action: None,
                    paths,
                });
                Ok::<_, ClientError>((result, start.elapsed()))
            });
            deaf.connect().await.unwrap();
            let (result, elapsed) = client.await.unwrap().unwrap();
            assert!(matches!(result, Err(ClientError::Timeout(Phase::Send))), "{result:?}");
            assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        });
    }
}
