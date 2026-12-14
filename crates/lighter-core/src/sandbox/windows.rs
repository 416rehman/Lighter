//! Windows: Job Objects, restricted tokens, creation-time attributes and the worker's own
//! lockdown.
//!
//! Workers follow the model Chromium uses for renderers: the process is created suspended on a
//! *lockdown* primary token (user and group SIDs deny-only, restricted to the NULL SID, low
//! integrity, no privileges) and its first thread impersonates a *same-access* restricted token
//! so the loader can map system DLLs. `worker_main` reverts to the lockdown token before it
//! reads untrusted data; from then on the worker cannot open files, registry keys, devices or
//! sockets, and only uses the pipe handles it inherited.

use std::ffi::{OsStr, OsString, c_int, c_void};
use std::fs::File;
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_NO_TOKEN, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetLengthSid,
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, IsTokenRestricted, RevertToSelf,
    SID_AND_ATTRIBUTES, SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_IMPERSONATE, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    TOKEN_USER, TokenGroups, TokenImpersonation, TokenIntegrityLevel, TokenUser, WELL_KNOWN_SID_TYPE, WinLowLabelSid,
    WinNullSid, WinRestrictedCodeSid,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::IO::{CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS,
    JobObjectAssociateCompletionPortInformation, JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS, JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, JOB_OBJECT_MSG_EXIT_PROCESS,
    JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT, SE_GROUP_INTEGRITY, SE_GROUP_LOGON_ID, SECURITY_MANDATORY_LOW_RID,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetCurrentThread,
    GetExitCodeProcess, GetProcessMitigationPolicy, InitializeProcThreadAttributeList, OpenProcessToken,
    OpenThreadToken, PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROCESS_INFORMATION, PROCESS_MITIGATION_POLICY, ProcessDynamicCodePolicy,
    ProcessExtensionPointDisablePolicy, ProcessFontDisablePolicy, ProcessImageLoadPolicy, ProcessSignaturePolicy,
    ProcessStrictHandleCheckPolicy, ProcessSystemCallDisablePolicy, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    SetProcessMitigationPolicy, SetThreadToken, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::process::{Exit, JobEvents, Role, SpawnSpec, Spawned};

/// Exit code used when the sandbox kills a process (timeout, cancellation, pool shutdown).
const KILLED_EXIT_CODE: u32 = 0xC000_013A;
const PIPE_BUFFER: u32 = 256 * 1024;
const STDERR_BUFFER: u32 = 64 * 1024;
/// `PROCESS_CREATION_CHILD_PROCESS_RESTRICTED` (winbase.h).
const CHILD_PROCESS_RESTRICTED: u32 = 0x01;

// PROCESS_CREATION_MITIGATION_POLICY_*_ALWAYS_ON (winbase.h); windows-sys does not carry them.
const HEAP_TERMINATE: u64 = 1 << 12;
const BOTTOM_UP_ASLR: u64 = 1 << 16;
const HIGH_ENTROPY_ASLR: u64 = 1 << 20;
const STRICT_HANDLE_CHECKS: u64 = 1 << 24;
const WIN32K_SYSTEM_CALL_DISABLE: u64 = 1 << 28;
const EXTENSION_POINT_DISABLE: u64 = 1 << 32;
const PROHIBIT_DYNAMIC_CODE: u64 = 1 << 36;
const BLOCK_NON_MICROSOFT_BINARIES: u64 = 1 << 44;
const FONT_DISABLE: u64 = 1 << 48;
const IMAGE_LOAD_NO_REMOTE: u64 = 1 << 52;
const IMAGE_LOAD_NO_LOW_LABEL: u64 = 1 << 56;
const IMAGE_LOAD_PREFER_SYSTEM32: u64 = 1 << 60;

/// Applied when the process is created. FFmpeg and qpdf are MinGW/MSVC builds of unknown
/// provenance that load their own DLLs and use USER32/GDI32, so tools only get policies that never
/// break a well-formed executable.
const TOOL_MITIGATIONS: u64 =
    HEAP_TERMINATE | BOTTOM_UP_ASLR | EXTENSION_POINT_DISABLE | IMAGE_LOAD_NO_REMOTE | IMAGE_LOAD_NO_LOW_LABEL;
/// Workers get everything at creation, before any injected third-party DLL (shell extensions,
/// font renderers, overlays) can load: such DLLs pull in USER32, after which Win32k can no longer
/// be disabled.
const WORKER_MITIGATIONS: u64 = TOOL_MITIGATIONS
    | HIGH_ENTROPY_ASLR
    | STRICT_HANDLE_CHECKS
    | WIN32K_SYSTEM_CALL_DISABLE
    | PROHIBIT_DYNAMIC_CODE
    | BLOCK_NON_MICROSOFT_BINARIES
    | FONT_DISABLE
    | IMAGE_LOAD_PREFER_SYSTEM32;

/// Serializes the window in which our children's pipe ends are inheritable, so two concurrent
/// spawns never hand each other's pipes to the wrong child.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct Process {
    process: OwnedHandle,
    job: OwnedHandle,
    /// Receives the job's notifications, among them allocations beyond the memory cap.
    port: OwnedHandle,
    pid: u32,
    exit: Option<Exit>,
}

/// A copyable reference used to kill the process from a watchdog thread. Valid while the
/// owning [`Process`] is alive, which the callers guarantee with scoped threads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProcessRef {
    job: usize,
    process: usize,
    port: usize,
    /// Parent pipe ends; 0 when unused.
    pipes: [usize; 2],
}

impl ProcessRef {
    pub fn kill(self) {
        // SAFETY: the job handle is owned by a live `Process` (see the type's contract).
        unsafe { TerminateJobObject(self.job as HANDLE, KILLED_EXIT_CODE) };
    }

    pub fn suspend(self) {
        if let Some(f) = nt_suspend_process() {
            // SAFETY: the process handle is owned by a live `Process` for the lifetime of `ProcessRef`.
            unsafe { f(self.process as HANDLE) };
        }
    }

    pub fn resume(self) {
        if let Some(f) = nt_resume_process() {
            // SAFETY: the process handle is owned by a live `Process` for the lifetime of `ProcessRef`.
            unsafe { f(self.process as HANDLE) };
        }
    }

    pub fn has_exited(self) -> bool {
        // SAFETY: as above, the process handle is live; a zero timeout only polls.
        unsafe { WaitForSingleObject(self.process as HANDLE, 0) == WAIT_OBJECT_0 }
    }

    /// Unblocks reads on the process's pipes when it has exited but a pipe is still held open
    /// by some other process that inherited it.
    pub fn cancel_pipe_reads(self) {
        for handle in self.pipes {
            if handle != 0 {
                // SAFETY: the parent's pipe ends stay open until the readers return.
                unsafe { CancelIoEx(handle as HANDLE, null::<OVERLAPPED>()) };
            }
        }
    }

    pub fn resident_bytes(self) -> Option<u64> {
        None
    }

    /// What the job reported since the last call. With `until_exit`, waits (briefly) for the job to
    /// report the process's exit: notifications are queued asynchronously and can trail the death
    /// of a process that aborted on a failed allocation.
    pub fn job_events(self, until_exit: bool) -> JobEvents {
        const EXIT_NOTICE_WAIT: Duration = Duration::from_secs(1);
        let deadline = Instant::now() + EXIT_NOTICE_WAIT;
        let mut events = JobEvents::default();
        loop {
            let wait = if until_exit { deadline.saturating_duration_since(Instant::now()) } else { Duration::ZERO };
            let mut message = 0u32;
            let mut key = 0usize;
            let mut overlapped: *mut OVERLAPPED = null_mut();
            // SAFETY: the port is live and all out-pointers are valid.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    self.port as HANDLE,
                    &mut message,
                    &mut key,
                    &mut overlapped,
                    wait.as_millis() as u32,
                )
            };
            if ok == 0 {
                return events;
            }
            events.memory_exceeded |= message == JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT;
            events.exited |= matches!(
                message,
                JOB_OBJECT_MSG_EXIT_PROCESS | JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS | JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO
            );
            if until_exit && events.exited {
                return events;
            }
        }
    }
}

impl Process {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// `readers` are the parent's pipe ends that [`ProcessRef::cancel_pipe_reads`] may unblock;
    /// they must stay open as long as the returned reference is used.
    pub fn process_ref(&self, readers: &[&File]) -> ProcessRef {
        let mut pipes = [0usize; 2];
        for (slot, file) in pipes.iter_mut().zip(readers) {
            *slot = file.as_raw_handle() as usize;
        }
        ProcessRef {
            job: self.job.as_raw_handle() as usize,
            process: self.process.as_raw_handle() as usize,
            port: self.port.as_raw_handle() as usize,
            pipes,
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<Exit>> {
        self.wait_timeout(Duration::ZERO)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<Exit>> {
        if let Some(exit) = self.exit {
            return Ok(Some(exit));
        }
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `self.process` is a live process handle.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: the process has exited; `code` is a valid out-pointer.
                cvt(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
                let exit = Exit::Code(code as i32);
                self.exit = Some(exit);
                Ok(Some(exit))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn kill(&mut self) {
        if self.exit.is_none() {
            // SAFETY: `self.job` is a live job handle; terminating an empty job is harmless.
            unsafe { TerminateJobObject(self.job.as_raw_handle(), KILLED_EXIT_CODE) };
        }
    }

    /// Changes the memory cap of a running process. Always possible on Windows.
    pub fn set_memory_limit(&mut self, bytes: u64) -> bool {
        set_limits(&self.job, bytes).is_ok()
    }
}

pub(crate) fn spawn(spec: &SpawnSpec<'_>) -> io::Result<Spawned> {
    ensure_parent_error_mode();
    let (stdin_child, stdin_parent) = pipe(PIPE_BUFFER)?;
    let (stdout_parent, stdout_child) = pipe(PIPE_BUFFER)?;
    let (stderr_parent, stderr_child) = pipe(STDERR_BUFFER)?;
    // Without a stdin pipe the child reads end-of-file immediately.
    let stdin_parent = spec.pipe_stdin.then_some(stdin_parent);

    let (job, port) = create_job(spec.memory_limit)?;
    let tokens = match spec.role {
        Role::Worker => Some(WorkerTokens::new()?),
        Role::Tool { .. } => None,
    };

    let application = wide_nul(spec.program.as_os_str())?;
    let mut command_line = command_line(spec.program, spec.args)?;
    let environment = environment_block(&environment(spec));
    let cwd = spec.cwd.map(|dir| wide_nul(dir.as_os_str())).transpose()?;

    let handles: [HANDLE; 3] =
        [stdin_child.as_raw_handle(), stdout_child.as_raw_handle(), stderr_child.as_raw_handle()];
    let child_policy = CHILD_PROCESS_RESTRICTED;
    let mitigations = if spec.role == Role::Worker { WORKER_MITIGATIONS } else { TOOL_MITIGATIONS };
    let mut attributes = AttributeList::new(3)?;
    // SAFETY: each value outlives `attributes`, which is dropped after CreateProcess returns.
    unsafe {
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles.as_ptr().cast(), size_of_val(&handles))?;
        attributes.set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, (&raw const child_policy).cast(), 4)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, (&raw const mitigations).cast(), 8)?;
    }

    // SAFETY: STARTUPINFOEXW is plain data; zero is its documented initial state.
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.as_ptr();
    // DETACHED_PROCESS rather than CREATE_NO_WINDOW: a hidden console still needs a conhost.exe
    // child, which the job and the child-process policy forbid.
    let flags = CREATE_SUSPENDED | DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
    // SAFETY: PROCESS_INFORMATION is plain data filled in by CreateProcess.
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };

    {
        let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for handle in handles {
            // SAFETY: the handles are live pipe ends owned by this function.
            cvt(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
        }
        let cwd_ptr = cwd.as_ref().map_or(null(), |c| c.as_ptr());
        // SAFETY: all pointers reference live, NUL-terminated buffers or structures owned above;
        // the command line buffer is mutable as CreateProcess requires.
        let created = unsafe {
            match &tokens {
                Some(tokens) => CreateProcessAsUserW(
                    tokens.primary.as_raw_handle(),
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    environment.as_ptr().cast(),
                    cwd_ptr,
                    &startup.StartupInfo,
                    &mut info,
                ),
                None => CreateProcessW(
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    flags,
                    environment.as_ptr().cast(),
                    cwd_ptr,
                    &startup.StartupInfo,
                    &mut info,
                ),
            }
        };
        let error = io::Error::last_os_error();
        for handle in handles {
            // SAFETY: as above; the child already holds its own copies.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
        if created == 0 {
            return Err(error);
        }
    }
    drop(attributes);

    // SAFETY: CreateProcess returned fresh handles that we now own.
    let (process, thread) =
        unsafe { (OwnedHandle::from_raw_handle(info.hProcess), OwnedHandle::from_raw_handle(info.hThread)) };
    let started = (|| {
        if let Some(tokens) = &tokens {
            let thread_handle: HANDLE = thread.as_raw_handle();
            // SAFETY: the thread is suspended and owned by us; the token is an impersonation token.
            cvt(unsafe { SetThreadToken(&thread_handle, tokens.impersonation.as_raw_handle()) })?;
        }
        // SAFETY: both handles are live; the process has not run any code yet.
        cvt(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) })?;
        // SAFETY: resuming our own suspended thread.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if let Err(error) = started {
        // SAFETY: the process handle is live; it never ran unconfined code because it is suspended.
        unsafe { TerminateProcess(process.as_raw_handle(), KILLED_EXIT_CODE) };
        return Err(error);
    }
    drop((stdin_child, stdout_child, stderr_child, thread));

    Ok(Spawned {
        process: Process { process, job, port, pid: info.dwProcessId, exit: None },
        stdin: stdin_parent.map(File::from),
        stdout: File::from(stdout_parent),
        stderr: File::from(stderr_parent),
    })
}

/// Children inherit the error mode. Without `SEM_FAILCRITICALERRORS` a tool whose DLL is missing
/// would show a modal dialog instead of exiting; Microsoft recommends the flag for every process.
fn ensure_parent_error_mode() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: plain process-wide flag update.
        unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX) };
    });
}

fn environment(spec: &SpawnSpec<'_>) -> Vec<(OsString, OsString)> {
    const SYSTEM: [&str; 3] = ["SystemRoot", "SystemDrive", "windir"];
    const TOOL: [&str; 7] = [
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_IDENTIFIER",
        "PROCESSOR_LEVEL",
        "PROCESSOR_REVISION",
        "OS",
        "PATHEXT",
    ];
    let mut vars: Vec<(OsString, OsString)> = Vec::new();
    let mut pass = |name: &str| {
        if let Some(value) = std::env::var_os(name) {
            vars.push((name.into(), value));
        }
    };
    SYSTEM.iter().for_each(|n| pass(n));
    if let Role::Tool { .. } = spec.role {
        TOOL.iter().for_each(|n| pass(n));
        let mut path = OsString::new();
        if let Some(dir) = spec.program.parent() {
            path.push(dir.as_os_str());
        }
        if let Some(root) = std::env::var_os("SystemRoot") {
            path.push(";");
            path.push(Path::new(&root).join("System32").as_os_str());
            path.push(";");
            path.push(&root);
        }
        vars.push(("PATH".into(), path));
        if let Some(scratch) = spec.write_dirs.first() {
            vars.push(("TEMP".into(), scratch.into()));
            vars.push(("TMP".into(), scratch.into()));
        }
    }
    if spec.role == Role::Worker {
        vars.extend(super::process::worker_environment(spec.threads));
    }
    vars
}

/// Sorted, double-NUL-terminated UTF-16 block as CreateProcess expects.
fn environment_block(vars: &[(OsString, OsString)]) -> Vec<u16> {
    let mut sorted: Vec<&(OsString, OsString)> = vars.iter().collect();
    sorted.sort_by_key(|(name, _)| name.to_string_lossy().to_uppercase());
    let mut block = Vec::new();
    for (name, value) in sorted {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn wide_nul(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL character"));
    }
    wide.push(0);
    Ok(wide)
}

/// Quotes arguments the way the MSVC runtime splits them (`CommandLineToArgvW` rules).
fn command_line(program: &Path, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    let program = program.as_os_str();
    if program.encode_wide().any(|c| c == u16::from(b'"')) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "program path contains a quote"));
    }
    line.push(u16::from(b'"'));
    line.extend(program.encode_wide());
    line.push(u16::from(b'"'));
    for arg in args {
        line.push(u16::from(b' '));
        append_argument(&mut line, arg);
    }
    if line.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "argument contains a NUL character"));
    }
    if line.len() >= 32_767 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "command line exceeds 32,767 characters"));
    }
    line.push(0);
    Ok(line)
}

fn append_argument(line: &mut Vec<u16>, arg: &OsStr) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let needs_quotes = arg.is_empty() || arg.encode_wide().any(|c| c == u16::from(b' ') || c == u16::from(b'\t'));
    if needs_quotes {
        line.push(QUOTE);
    }
    let mut backslashes = 0usize;
    for unit in arg.encode_wide() {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if needs_quotes {
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

fn pipe(size: u32) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = null_mut();
    let mut write: HANDLE = null_mut();
    // SAFETY: valid out-pointers; null attributes make both ends non-inheritable.
    cvt(unsafe { CreatePipe(&mut read, &mut write, null(), size) })?;
    // SAFETY: CreatePipe returned two fresh handles that we now own.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
}

fn create_job(memory: u64) -> io::Result<(OwnedHandle, OwnedHandle)> {
    // SAFETY: an unnamed job with default security.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh handle owned from here on.
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    set_limits(&job, memory)?;
    let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
        UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    };
    set_job_information(&job, JobObjectBasicUIRestrictions, &ui)?;
    // SAFETY: creating a new completion port not tied to a file.
    let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
    if port.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh handle owned from here on.
    let port = unsafe { OwnedHandle::from_raw_handle(port) };
    let association =
        JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: null_mut(), CompletionPort: port.as_raw_handle() };
    set_job_information(&job, JobObjectAssociateCompletionPortInformation, &association)?;
    Ok((job, port))
}

fn set_limits(job: &OwnedHandle, memory: u64) -> io::Result<()> {
    // SAFETY: plain data; zero means "no limit" for every field not flagged below.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    if memory > 0 {
        limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.ProcessMemoryLimit = usize::try_from(memory).unwrap_or(usize::MAX);
    }
    set_job_information(job, JobObjectExtendedLimitInformation, &limits)
}

fn set_job_information<T>(job: &OwnedHandle, class: JOBOBJECTINFOCLASS, info: &T) -> io::Result<()> {
    // SAFETY: `info` is a live `T` whose layout matches `class`, and its size is passed.
    cvt(unsafe {
        SetInformationJobObject(job.as_raw_handle(), class, (info as *const T).cast(), size_of::<T>() as u32)
    })
}

struct AttributeList {
    buffer: Vec<u64>,
}

impl AttributeList {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: a null list queries the required size; failure with ERROR_INSUFFICIENT_BUFFER is expected.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = Self { buffer: vec![0u64; size.div_ceil(8)] };
        // SAFETY: the buffer is at least `size` bytes and 8-byte aligned.
        if unsafe { InitializeProcThreadAttributeList(list.as_ptr(), count, 0, &mut size) } == 0 {
            // Nothing to delete: initialization failed, so skip Drop.
            let error = io::Error::last_os_error();
            std::mem::forget(list);
            return Err(error);
        }
        Ok(list)
    }

    fn as_ptr(&mut self) -> *mut c_void {
        self.buffer.as_mut_ptr().cast()
    }

    /// # Safety
    /// `value` must point to `size` readable bytes that outlive the list.
    unsafe fn set(&mut self, attribute: u32, value: *const c_void, size: usize) -> io::Result<()> {
        // SAFETY: the list is initialized; the caller guarantees `value`.
        cvt(unsafe { UpdateProcThreadAttribute(self.as_ptr(), 0, attribute as usize, value, size, null_mut(), null()) })
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// Tokens for a worker: the lockdown primary token and the impersonation token its first
/// thread uses until `worker_main` reverts to the primary.
struct WorkerTokens {
    primary: OwnedHandle,
    impersonation: OwnedHandle,
}

impl WorkerTokens {
    fn new() -> io::Result<Self> {
        let own = open_process_token(TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT)?;
        let user = token_information(&own, TokenUser)?;
        let groups = token_information(&own, TokenGroups)?;
        // SAFETY: GetTokenInformation filled the buffers with a TOKEN_USER and a TOKEN_GROUPS whose
        // SID pointers point into the same buffers, which live until the end of this function.
        let (user_sid, groups) = unsafe {
            let user = &*(user.as_ptr() as *const TOKEN_USER);
            let groups = &*(groups.as_ptr() as *const TOKEN_GROUPS);
            (user.User.Sid, std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize))
        };

        let mut deny_only = vec![SID_AND_ATTRIBUTES { Sid: user_sid, Attributes: 0 }];
        let mut same_access = vec![SID_AND_ATTRIBUTES { Sid: user_sid, Attributes: 0 }];
        for group in groups {
            if group.Attributes & SE_GROUP_INTEGRITY as u32 != 0 {
                continue;
            }
            same_access.push(SID_AND_ATTRIBUTES { Sid: group.Sid, Attributes: 0 });
            if group.Attributes & SE_GROUP_LOGON_ID as u32 != SE_GROUP_LOGON_ID as u32 {
                deny_only.push(SID_AND_ATTRIBUTES { Sid: group.Sid, Attributes: 0 });
            }
        }
        let mut restricted_code = WellKnownSid::new(WinRestrictedCodeSid)?;
        same_access.push(SID_AND_ATTRIBUTES { Sid: restricted_code.as_psid(), Attributes: 0 });
        let mut null_sid = WellKnownSid::new(WinNullSid)?;
        let lockdown = [SID_AND_ATTRIBUTES { Sid: null_sid.as_psid(), Attributes: 0 }];

        let primary = restricted_token(&own, &deny_only, &lockdown)?;
        set_low_integrity(&primary)?;
        let initial = restricted_token(&own, &[], &same_access)?;
        set_low_integrity(&initial)?;
        let mut impersonation: HANDLE = null_mut();
        // SAFETY: `initial` is a live token; the out-pointer is valid.
        cvt(unsafe {
            DuplicateTokenEx(
                initial.as_raw_handle(),
                TOKEN_IMPERSONATE | TOKEN_QUERY,
                null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut impersonation,
            )
        })?;
        // SAFETY: fresh handle owned from here on.
        let impersonation = unsafe { OwnedHandle::from_raw_handle(impersonation) };
        Ok(Self { primary, impersonation })
    }
}

fn open_process_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo handle of the current process and a valid out-pointer.
    cvt(unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) })?;
    // SAFETY: fresh handle owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn restricted_token(
    token: &OwnedHandle,
    deny_only: &[SID_AND_ATTRIBUTES],
    restricting: &[SID_AND_ATTRIBUTES],
) -> io::Result<OwnedHandle> {
    let mut restricted: HANDLE = null_mut();
    // SAFETY: the SID arrays are live for the call and their counts match.
    cvt(unsafe {
        CreateRestrictedToken(
            token.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE,
            deny_only.len() as u32,
            if deny_only.is_empty() { null() } else { deny_only.as_ptr() },
            0,
            null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut restricted,
        )
    })?;
    // SAFETY: fresh handle owned from here on.
    Ok(unsafe { OwnedHandle::from_raw_handle(restricted) })
}

/// 8-byte aligned buffer for any token information class.
fn token_information(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: querying the size with a null buffer.
    unsafe { GetTokenInformation(token.as_raw_handle(), class, null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer holds at least `len` bytes.
    cvt(unsafe { GetTokenInformation(token.as_raw_handle(), class, buffer.as_mut_ptr().cast(), len, &mut len) })?;
    Ok(buffer)
}

struct WellKnownSid([u64; 9]);

impl WellKnownSid {
    fn new(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Self> {
        let mut sid = Self([0; 9]);
        let mut size = size_of::<Self>() as u32;
        // SAFETY: the buffer holds SECURITY_MAX_SID_SIZE (68) bytes.
        cvt(unsafe { CreateWellKnownSid(kind, null_mut(), sid.as_psid(), &mut size) })?;
        Ok(sid)
    }

    fn as_psid(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

fn set_low_integrity(token: &OwnedHandle) -> io::Result<()> {
    let mut sid = WellKnownSid::new(WinLowLabelSid)?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES { Sid: sid.as_psid(), Attributes: SE_GROUP_INTEGRITY as u32 },
    };
    // SAFETY: `sid` is a valid SID.
    let len = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(sid.as_psid()) };
    // SAFETY: the label and the SID it points to are live for the call.
    cvt(unsafe { SetTokenInformation(token.as_raw_handle(), TokenIntegrityLevel, (&raw const label).cast(), len) })
}

/// Integrity RID of a token (`0x1000` low, `0x2000` medium, ...).
fn integrity_rid(token: &OwnedHandle) -> io::Result<u32> {
    let label = token_information(token, TokenIntegrityLevel)?;
    // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID points into the buffer.
    unsafe {
        let sid = (*(label.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(io::Error::other("integrity SID has no sub-authority"));
        }
        Ok(*GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

fn is_impersonating() -> bool {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo handle of the current thread and a valid out-pointer.
    let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
    if ok == 0 {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_TOKEN as i32);
    }
    // SAFETY: fresh handle; dropping closes it.
    drop(unsafe { OwnedHandle::from_raw_handle(token) });
    true
}

/// The worker's own lockdown, run before it reads its first request. Returns the measures in
/// force for the handshake.
pub(crate) fn lockdown_worker() -> Result<Vec<String>, String> {
    let mut applied = Vec::new();
    // SAFETY: plain process-wide flag update; crashes must not show dialogs or start WER UI.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX) };

    // Token checks need the launch-time impersonation token: the lockdown token cannot even
    // open itself.
    let token = open_process_token(TOKEN_QUERY).map_err(|e| format!("cannot inspect the process token: {e}"))?;
    let rid = integrity_rid(&token).map_err(|e| format!("cannot read the integrity level: {e}"))?;
    if rid > SECURITY_MANDATORY_LOW_RID as u32 {
        let writable = open_process_token(TOKEN_QUERY | TOKEN_ADJUST_DEFAULT)
            .map_err(|e| format!("cannot open the process token to lower its integrity: {e}"))?;
        set_low_integrity(&writable).map_err(|e| format!("cannot lower the token to low integrity: {e}"))?;
    }
    applied.push("low-integrity".to_owned());
    // SAFETY: `token` is a live token handle.
    if unsafe { IsTokenRestricted(token.as_raw_handle()) } != 0 {
        applied.push("restricted-token".to_owned());
    }
    drop(token);
    if is_impersonating() {
        // SAFETY: ends the launch-time impersonation of this thread.
        if unsafe { RevertToSelf() } == 0 {
            return Err(format!("cannot drop the startup token: {}", io::Error::last_os_error()));
        }
    }

    // Normally already in force from creation (see WORKER_MITIGATIONS); set here when the worker
    // was started some other way.
    ensure_mitigation(ProcessSystemCallDisablePolicy, 0b1)
        .map_err(|e| format!("cannot disable win32k system calls: {e}"))?;
    applied.push("win32k-disabled".to_owned());
    let optional: [(PROCESS_MITIGATION_POLICY, u32, &str); 6] = [
        // NoRemoteImages | NoLowMandatoryLabelImages | PreferSystem32Images
        (ProcessImageLoadPolicy, 0b111, "image-load-policy"),
        // ProhibitDynamicCode
        (ProcessDynamicCodePolicy, 0b1, "no-dynamic-code"),
        // MicrosoftSignedOnly: the worker image is already mapped; later loads are system DLLs.
        (ProcessSignaturePolicy, 0b1, "microsoft-signed-dlls"),
        (ProcessExtensionPointDisablePolicy, 0b1, "no-extension-points"),
        // RaiseExceptionOnInvalidHandleReference | HandleExceptionsPermanentlyEnabled
        (ProcessStrictHandleCheckPolicy, 0b11, "strict-handles"),
        (ProcessFontDisablePolicy, 0b1, "no-custom-fonts"),
    ];
    for (policy, flags, name) in optional {
        if ensure_mitigation(policy, flags).is_ok() {
            applied.push(name.to_owned());
        }
    }
    Ok(applied)
}

/// Sets `flags` in a policy unless they are all set already (policies cannot always be changed
/// after the fact, e.g. Win32k once USER32 is loaded).
fn ensure_mitigation(policy: PROCESS_MITIGATION_POLICY, flags: u32) -> io::Result<()> {
    let mut current = 0u32;
    // SAFETY: every policy structure used here is a single DWORD of flag bits.
    let queried =
        unsafe { GetProcessMitigationPolicy(GetCurrentProcess(), policy, (&raw mut current).cast(), size_of::<u32>()) };
    if queried != 0 && current & flags == flags {
        return Ok(());
    }
    set_mitigation(policy, flags)
}

fn set_mitigation(policy: PROCESS_MITIGATION_POLICY, flags: u32) -> io::Result<()> {
    // SAFETY: every policy structure used here is a single DWORD of flag bits.
    cvt(unsafe { SetProcessMitigationPolicy(policy, (&raw const flags).cast(), size_of::<u32>()) })
}

unsafe extern "C" {
    /// The C runtime's `_dup2`; points CRT file descriptor `fd2` at `fd1`'s handle.
    fn _dup2(fd1: c_int, fd2: c_int) -> c_int;
}

/// Takes the protocol pipes out of the standard handles so engine code that prints to stdout
/// (C `printf`, C++ `std::cout`, Rust `println!`) lands on stderr instead of corrupting frames.
pub(crate) fn take_protocol_pipes() -> io::Result<(File, File)> {
    // SAFETY: querying standard handles of this process.
    let (stdin, stdout, stderr) =
        unsafe { (GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)) };
    for handle in [stdin, stdout] {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(io::ErrorKind::NotFound, "standard input or output is not connected"));
        }
    }
    let mut protocol_out: HANDLE = null_mut();
    // SAFETY: duplicating our own stdout handle into this process.
    cvt(unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            stdout,
            GetCurrentProcess(),
            &mut protocol_out,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    })?;
    // SAFETY: both handles belong to this process; `_dup2` closes the CRT's copy of the original
    // stdout handle and replaces it with a duplicate of stderr's.
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, stderr);
        _dup2(2, 1);
    }
    // SAFETY: `protocol_out` is a fresh duplicate we own. Stdin stays the standard handle for the
    // life of the process; the File takes it over and nothing else reads it.
    Ok(unsafe { (File::from_raw_handle(stdin as RawHandle), File::from_raw_handle(protocol_out as RawHandle)) })
}

fn cvt(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

type NtProcessFn = unsafe extern "system" fn(HANDLE) -> i32;

fn ntdll_proc(name: &[u8]) -> Option<NtProcessFn> {
    const NTDLL: [u16; 10] = [
        b'n' as u16,
        b't' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        b'.' as u16,
        b'd' as u16,
        b'l' as u16,
        b'l' as u16,
        0,
    ];
    // SAFETY: NTDLL is a valid NUL-terminated UTF-16 string and `name` ends with NUL.
    let module = unsafe { GetModuleHandleW(NTDLL.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `module` is valid in this process and `name` is NUL-terminated ASCII.
    let proc = unsafe { GetProcAddress(module, name.as_ptr()) }?;
    // SAFETY: callers supply exact `NtSuspendProcess` / `NtResumeProcess` signature.
    Some(unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessFn>(proc) })
}

fn nt_suspend_process() -> Option<NtProcessFn> {
    static FN: OnceLock<Option<NtProcessFn>> = OnceLock::new();
    *FN.get_or_init(|| ntdll_proc(b"NtSuspendProcess\0"))
}

fn nt_resume_process() -> Option<NtProcessFn> {
    static FN: OnceLock<Option<NtProcessFn>> = OnceLock::new();
    *FN.get_or_init(|| ntdll_proc(b"NtResumeProcess\0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(args: &[&str]) -> String {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let wide = command_line(Path::new(r"C:\Program Files\x.exe"), &args).unwrap();
        String::from_utf16(&wide[..wide.len() - 1]).unwrap()
    }

    #[test]
    fn arguments_are_quoted_like_the_msvc_runtime_expects() {
        assert_eq!(line(&[]), r#""C:\Program Files\x.exe""#);
        assert_eq!(line(&["a", "b c", ""]), r#""C:\Program Files\x.exe" a "b c" """#);
        assert_eq!(line(&[r#"say "hi""#]), r#""C:\Program Files\x.exe" "say \"hi\"""#);
        assert_eq!(line(&[r"C:\dir\"]), r#""C:\Program Files\x.exe" C:\dir\"#);
        assert_eq!(line(&[r"C:\my dir\"]), r#""C:\Program Files\x.exe" "C:\my dir\\""#);
        assert_eq!(line(&[r#"a\"b"#]), r#""C:\Program Files\x.exe" a\\\"b"#);
        assert!(command_line(Path::new("x.exe"), &[OsString::from("a\0b")]).is_err());
    }

    #[test]
    fn environment_block_is_sorted_and_terminated() {
        let block = environment_block(&[("b".into(), "2".into()), ("A".into(), "1".into())]);
        assert_eq!(String::from_utf16(&block).unwrap(), "A=1\0b=2\0\0");
        assert_eq!(environment_block(&[]), vec![0, 0]);
    }

    #[test]
    fn workers_get_their_thread_budget_and_tools_do_not() {
        let spec = |role, threads| SpawnSpec {
            program: Path::new(r"C:\Lighter\lighter-worker.exe"),
            args: &[],
            role,
            memory_limit: 0,
            cpu_limit: std::time::Duration::from_secs(1),
            read_paths: &[],
            write_dirs: &[],
            cwd: None,
            pipe_stdin: false,
            threads,
        };
        let value = |vars: &[(OsString, OsString)], name: &str| {
            vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.to_string_lossy().into_owned())
        };
        let worker = environment(&spec(Role::Worker, 3));
        assert_eq!(value(&worker, "BINARYEN_CORES").as_deref(), Some("3"));
        assert_eq!(value(&worker, "RAYON_NUM_THREADS").as_deref(), Some("3"));
        assert_eq!(value(&environment(&spec(Role::Worker, 0)), "BINARYEN_CORES").as_deref(), Some("1"));
        let tool = environment(&spec(Role::Tool { hardware: false }, 3));
        assert_eq!(value(&tool, "BINARYEN_CORES"), None);
    }
}
