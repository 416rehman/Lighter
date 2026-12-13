//! Win32 pieces: the current user's SID, the pipe security descriptor, and a synchronous
//! named-pipe client whose reads and writes honour a timeout (overlapped I/O + event wait).

use std::ffi::OsStr;
use std::io;
use std::iter;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
use windows_sys::Win32::Security::{
    EqualSid, GetLengthSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY,
    TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// The SID of the user running this process, binary and string (`S-1-5-21-...`).
pub(crate) struct UserSid {
    // u64 storage keeps the SID 8-byte aligned.
    sid: Vec<u64>,
    pub(crate) string: String,
}

impl UserSid {
    pub(crate) fn as_psid(&self) -> PSID {
        self.sid.as_ptr().cast_mut().cast()
    }

    #[cfg(all(test, feature = "server"))]
    pub(crate) fn well_known_for_test(kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE) -> Self {
        let mut sid = vec![0u64; 9];
        let mut len = (sid.len() * 8) as u32;
        // SAFETY: `sid` holds SECURITY_MAX_SID_SIZE (68) bytes or more.
        let ok = unsafe {
            windows_sys::Win32::Security::CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut len)
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
        let string = sid_to_string(sid.as_mut_ptr().cast()).unwrap();
        UserSid { sid, string }
    }
}

/// The current user's SID, looked up once per process.
pub(crate) fn current_user() -> io::Result<&'static UserSid> {
    static CACHE: OnceLock<UserSid> = OnceLock::new();
    if let Some(sid) = CACHE.get() {
        return Ok(sid);
    }
    let sid = query_current_user()?;
    Ok(CACHE.get_or_init(|| sid))
}

pub(crate) fn owned(handle: HANDLE) -> OwnedHandle {
    // SAFETY: callers pass a handle they just received from the OS and nobody else owns.
    unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) }
}

pub(crate) fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle() as HANDLE
}

fn query_current_user() -> io::Result<UserSid> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle valid in this process; `token` is a
    // valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token);
    let mut len = 0u32;
    // SAFETY: a null buffer of length 0 only asks for the required size in `len`.
    unsafe { GetTokenInformation(raw(&token), TokenUser, ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `len` bytes and is 8-byte aligned as TOKEN_USER requires.
    if unsafe { GetTokenInformation(raw(&token), TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation(TokenUser) wrote a TOKEN_USER at the start of `buf`; its SID
    // pointer refers to memory inside `buf`, which is still alive.
    let sid_ptr = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // SAFETY: `sid_ptr` is the valid SID returned above.
    let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    let mut sid = vec![0u64; sid_len.div_ceil(8)];
    // SAFETY: the source is a valid SID of `sid_len` bytes and `sid` is at least that large;
    // the buffers are distinct allocations.
    unsafe { ptr::copy_nonoverlapping(sid_ptr.cast::<u8>(), sid.as_mut_ptr().cast::<u8>(), sid_len) };
    let string = sid_to_string(sid.as_ptr().cast_mut().cast())?;
    Ok(UserSid { sid, string })
}

fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut wide: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid SID; on success the system allocates `wide` (freed below).
    if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `wide` is a NUL-terminated string allocated by ConvertSidToStringSidW.
    let text = unsafe { wide_cstr_to_string(wide) };
    // SAFETY: `wide` was allocated with LocalAlloc by ConvertSidToStringSidW and is not used after.
    unsafe { LocalFree(wide.cast()) };
    text
}

/// # Safety
/// `p` must point at a NUL-terminated UTF-16 string.
pub(crate) unsafe fn wide_cstr_to_string(p: *const u16) -> io::Result<String> {
    let mut len = 0;
    // SAFETY: the caller guarantees a terminating NUL, so every read up to it is in bounds.
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL are initialized and readable.
    let units = unsafe { std::slice::from_raw_parts(p, len) };
    String::from_utf16(units).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub(crate) fn to_wide_nul(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(iter::once(0)).collect()
}

/// Whether the object behind `handle` is owned by `sid`.
pub(crate) fn owner_is(handle: HANDLE, sid: &UserSid) -> io::Result<bool> {
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `handle` is open with READ_CONTROL; the out pointers are valid. On success
    // `owner` points into `descriptor`, which we free after the comparison.
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    // SAFETY: both SIDs are valid for the duration of the call.
    let same = unsafe { EqualSid(owner, sid.as_psid()) } != 0;
    // SAFETY: `descriptor` was allocated by GetSecurityInfo and nothing references it now.
    unsafe { LocalFree(descriptor) };
    Ok(same)
}

pub(crate) enum ConnectError {
    /// No pipe of that name exists.
    NotFound,
    /// Every instance stayed busy until the timeout.
    TimedOut,
    /// The pipe exists but its DACL or integrity label refuses us.
    AccessDenied,
    /// Connected, but the pipe is owned by another account (a squatter).
    ForeignOwner,
    Io(io::Error),
}

/// A connected, overlapped client end of a named pipe.
pub(crate) struct PipeStream {
    handle: OwnedHandle,
    event: OwnedHandle,
    timeout: Duration,
}

/// Opens the client end of `name`, waiting up to `timeout` while all instances are busy, then
/// verifies the pipe belongs to `owner`.
pub(crate) fn connect(name: &OsStr, timeout: Duration, owner: &UserSid) -> Result<PipeStream, ConnectError> {
    let wide = to_wide_nul(name);
    let deadline = Instant::now() + timeout;
    let handle = loop {
        // SAFETY: `wide` is NUL-terminated; null security attributes and template are allowed.
        // SECURITY_IDENTIFICATION stops the server from impersonating us beyond identification.
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break owned(h);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|c| c as u32) {
            Some(ERROR_FILE_NOT_FOUND) => return Err(ConnectError::NotFound),
            Some(ERROR_ACCESS_DENIED) => return Err(ConnectError::AccessDenied),
            Some(ERROR_PIPE_BUSY) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(ConnectError::TimedOut);
                }
                // 0 would mean "the pipe's default timeout"; always wait at least 1 ms.
                let ms = remaining.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                // SAFETY: `wide` is NUL-terminated.
                if unsafe { WaitNamedPipeW(wide.as_ptr(), ms) } == 0 {
                    let err = io::Error::last_os_error();
                    match err.raw_os_error().map(|c| c as u32) {
                        Some(ERROR_SEM_TIMEOUT) => return Err(ConnectError::TimedOut),
                        Some(ERROR_FILE_NOT_FOUND) => return Err(ConnectError::NotFound),
                        _ => return Err(ConnectError::Io(err)),
                    }
                }
            }
            _ => return Err(ConnectError::Io(err)),
        }
    };
    match owner_is(raw(&handle), owner) {
        Ok(true) => {}
        Ok(false) => return Err(ConnectError::ForeignOwner),
        Err(e) => return Err(ConnectError::Io(e)),
    }
    // SAFETY: plain manual-reset event, unnamed, default security.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        return Err(ConnectError::Io(io::Error::last_os_error()));
    }
    Ok(PipeStream { handle, event: owned(event), timeout })
}

enum Op {
    Read,
    Write,
}

impl PipeStream {
    #[cfg(all(test, feature = "server"))]
    pub(crate) fn raw_handle(&self) -> HANDLE {
        raw(&self.handle)
    }

    #[cfg(all(test, feature = "server"))]
    pub(crate) fn server_process_id_for_test(&self) -> Option<u32> {
        self.server_process_id()
    }

    /// Sets the inactivity timeout for each subsequent read or write.
    pub(crate) fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Lets the server process take the foreground. Best effort: Windows only honours it while
    /// this process may set the foreground itself (it has the user's last input, or was
    /// started by the process that has).
    pub(crate) fn allow_server_foreground(&self) {
        if let Some(pid) = self.server_process_id() {
            // SAFETY: plain call; failure only means the instance's window flashes instead.
            unsafe { AllowSetForegroundWindow(pid) };
        }
    }

    fn server_process_id(&self) -> Option<u32> {
        let mut pid = 0u32;
        // SAFETY: `handle` is an open client end of a named pipe; `pid` is a valid out pointer.
        let ok = unsafe { GetNamedPipeServerProcessId(raw(&self.handle), &mut pid) } != 0;
        (ok && pid != 0).then_some(pid)
    }

    /// Reads at most `buf.len()` bytes; `Ok(0)` at end of stream; `TimedOut` on inactivity.
    pub(crate) fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        match self.overlapped(Op::Read, buf.as_mut_ptr(), len) {
            Err(e)
                if matches!(e.raw_os_error().map(|c| c as u32), Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)) =>
            {
                Ok(0)
            }
            other => other,
        }
    }

    /// Writes at most `buf.len()` bytes; `TimedOut` on inactivity.
    pub(crate) fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        self.overlapped(Op::Write, buf.as_ptr().cast_mut(), len)
    }

    fn overlapped(&mut self, op: Op, data: *mut u8, len: u32) -> io::Result<usize> {
        let handle = raw(&self.handle);
        let mut ov = OVERLAPPED { hEvent: raw(&self.event), ..Default::default() };
        // SAFETY: `handle` is an open overlapped pipe handle and `data` is valid for `len`
        // bytes. `ov` and `data` outlive the operation: every path below waits for it to
        // complete (or to be cancelled and then complete) before returning. ReadFile/WriteFile
        // reset the manual-reset event when they start.
        let started = unsafe {
            match op {
                Op::Read => ReadFile(handle, data, len, ptr::null_mut(), &mut ov),
                Op::Write => WriteFile(handle, data, len, ptr::null_mut(), &mut ov),
            }
        };
        if started == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(err);
            }
        }
        let ms = self.timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: the event handle is valid for the lifetime of `self`.
        let waited = unsafe { WaitForSingleObject(raw(&self.event), ms) };
        let mut transferred = 0u32;
        if waited == WAIT_TIMEOUT {
            // SAFETY: cancels only this operation, identified by `ov`.
            unsafe { CancelIoEx(handle, &ov) };
            // SAFETY: waits for the cancelled (or just-completed) operation to finish so `ov`
            // and the buffer are no longer referenced by the kernel.
            if unsafe { GetOverlappedResult(handle, &ov, &mut transferred, 1) } != 0 {
                return Ok(transferred as usize);
            }
            let err = io::Error::last_os_error();
            return Err(if err.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) {
                io::Error::new(io::ErrorKind::TimedOut, "pipe I/O timed out")
            } else {
                err
            });
        }
        // SAFETY: as above; bWait = TRUE also covers an unexpected WAIT_FAILED.
        if unsafe { GetOverlappedResult(handle, &ov, &mut transferred, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(transferred as usize)
    }
}

#[cfg(feature = "server")]
pub(crate) use descriptor::SecurityDescriptor;

#[cfg(feature = "server")]
mod descriptor {
    use std::io;
    use std::ptr;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    use super::UserSid;

    /// A self-relative security descriptor allocated by the system.
    pub(crate) struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

    // SAFETY: the descriptor is an immutable heap block owned only by this value; the OS reads
    // it (from any thread) only during calls that receive it.
    unsafe impl Send for SecurityDescriptor {}
    // SAFETY: as above; shared access is read-only.
    unsafe impl Sync for SecurityDescriptor {}

    impl SecurityDescriptor {
        /// Owner = the user; protected DACL granting full access to the user and SYSTEM only.
        /// Nothing else (other users, Everyone, Administrators, network) gets any access. No
        /// mandatory label is set, so the default medium label keeps low-integrity processes
        /// (sandboxed browsers, our own sandbox workers) from writing to the pipe.
        pub(crate) fn sddl_for(user: &UserSid) -> String {
            format!("O:{0}D:P(A;;GA;;;SY)(A;;GA;;;{0})", user.string)
        }

        pub(crate) fn for_user(user: &UserSid) -> io::Result<Self> {
            let sddl: Vec<u16> = Self::sddl_for(user).encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; on success the system allocates `sd`, which
            // Drop frees with LocalFree.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(sd))
        }

        pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW and
            // not referenced after drop.
            unsafe { LocalFree(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_user_sid_is_a_user_sid() {
        let sid = current_user().unwrap();
        // S-1-5-21-... for local and domain accounts, S-1-12-1-... for Microsoft Entra ID.
        assert!(sid.string.starts_with("S-1-"), "{}", sid.string);
        assert!(sid.string[2..].split('-').all(|part| part.parse::<u64>().is_ok()), "{}", sid.string);
        // Cached: the same allocation comes back.
        assert!(std::ptr::eq(sid, current_user().unwrap()));
        assert_eq!(sid_to_string(sid.as_psid()).unwrap(), sid.string);
    }

    #[test]
    fn connecting_to_a_missing_pipe_reports_not_found_immediately() {
        let start = Instant::now();
        let name = OsStr::new(r"\\.\pipe\lighter-ipc-test-missing-6f1d0e2c");
        let result = connect(name, Duration::from_secs(5), current_user().unwrap());
        assert!(matches!(result, Err(ConnectError::NotFound)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
