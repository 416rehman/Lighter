//! Unix process launch shared by Linux and macOS; the OS-specific confinement is installed by
//! `linux::configure` / `macos::configure`.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::process::{Exit, JobEvents, Role, SpawnSpec, Spawned};

pub(crate) struct Process {
    child: Child,
    pid: i32,
    exit: Option<Exit>,
    /// The hard address-space limit set at launch; per-run limits can only go below it.
    memory_ceiling: u64,
}

/// A copyable reference used to kill the process from a watchdog thread. Valid until the owning
/// [`Process`] is reaped, which only happens after the watchdog has stopped.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProcessRef {
    pid: i32,
}

impl ProcessRef {
    pub fn kill(self) {
        // SAFETY: the pid belongs to our unreaped child, so it cannot have been reused.
        unsafe { libc::kill(self.pid, libc::SIGKILL) };
    }

    pub fn suspend(self) {
        // SAFETY: the pid belongs to our unreaped child, so it cannot have been reused.
        unsafe { libc::kill(self.pid, libc::SIGSTOP) };
    }

    pub fn resume(self) {
        // SAFETY: the pid belongs to our unreaped child, so it cannot have been reused.
        unsafe { libc::kill(self.pid, libc::SIGCONT) };
    }

    /// Exit is observed through the pipes on Unix (no other process holds them).
    pub fn has_exited(self) -> bool {
        false
    }

    pub fn cancel_pipe_reads(self) {}

    /// Unix reports memory exhaustion through the exit status and stderr instead.
    pub fn job_events(self, _until_exit: bool) -> JobEvents {
        JobEvents::default()
    }

    pub fn resident_bytes(self) -> Option<u64> {
        #[cfg(target_os = "macos")]
        {
            super::macos::resident_bytes(self.pid)
        }
        #[cfg(target_os = "linux")]
        {
            super::linux::resident_bytes(self.pid)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            None
        }
    }
}

impl Process {
    pub fn pid(&self) -> u32 {
        self.pid as u32
    }

    pub fn process_ref(&self, _readers: &[&File]) -> ProcessRef {
        ProcessRef { pid: self.pid }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<Exit>> {
        if let Some(exit) = self.exit {
            return Ok(Some(exit));
        }
        let exit = self.child.try_wait()?.map(exit_from_status);
        self.exit = exit;
        Ok(exit)
    }

    pub fn wait_timeout(&mut self, timeout: Duration) -> io::Result<Option<Exit>> {
        let deadline = Instant::now() + timeout;
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(exit) = self.try_wait()? {
                return Ok(Some(exit));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }

    pub fn kill(&mut self) {
        if self.exit.is_none() {
            ProcessRef { pid: self.pid }.kill();
        }
    }

    /// Lowers the soft address-space limit for the next run. Returns false when the run needs more
    /// than the hard limit fixed at launch (the pool then starts a fresh process).
    pub fn set_memory_limit(&mut self, bytes: u64) -> bool {
        #[cfg(target_os = "linux")]
        {
            if self.memory_ceiling == 0 {
                return bytes == 0;
            }
            if bytes == 0 || bytes > self.memory_ceiling {
                return false;
            }
            let limit = libc::rlimit { rlim_cur: bytes as libc::rlim_t, rlim_max: self.memory_ceiling as libc::rlim_t };
            // SAFETY: plain syscall on our own child with a valid limit structure.
            unsafe { libc::prlimit(self.pid, libc::RLIMIT_AS, &limit, std::ptr::null_mut()) == 0 }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // macOS does not enforce address-space limits; the watchdog polls resident memory.
            let _ = (bytes, self.memory_ceiling);
            true
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.exit.is_none() {
            self.kill();
            let _ = self.child.wait();
        }
    }
}

fn exit_from_status(status: ExitStatus) -> Exit {
    match (status.code(), status.signal()) {
        (Some(code), _) => Exit::Code(code),
        (None, Some(signal)) => Exit::Signal(signal),
        (None, None) => Exit::Code(-1),
    }
}

pub(crate) fn spawn(spec: &SpawnSpec<'_>) -> io::Result<Spawned> {
    let mut command = platform_command(spec)?;
    command
        .env_clear()
        .envs(environment(spec))
        .stdin(if spec.pipe_stdin { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = spec.cwd {
        command.current_dir(cwd);
    }
    let mut child = if cfg!(target_os = "linux") && spec.role == Role::Worker {
        spawn_from_lasting_thread(command)?
    } else {
        command.spawn()?
    };
    let pid = child.id() as i32;
    let stdin = child.stdin.take().map(|s| File::from(OwnedFd::from(s)));
    let stdout = File::from(OwnedFd::from(child.stdout.take().ok_or_else(|| io::Error::other("stdout not piped"))?));
    let stderr = File::from(OwnedFd::from(child.stderr.take().ok_or_else(|| io::Error::other("stderr not piped"))?));
    let memory_ceiling = if spec.role == (Role::Tool { hardware: true }) { 0 } else { spec.memory_limit };
    Ok(Spawned { process: Process { child, pid, exit: None, memory_ceiling }, stdin, stdout, stderr })
}

/// Linux sends the parent-death signal when the *thread* that forked the child exits, and pooled
/// workers outlive the job thread that started them, so they are forked from one thread that
/// lives as long as the process.
fn spawn_from_lasting_thread(command: Command) -> io::Result<Child> {
    type Job = (Command, mpsc::SyncSender<io::Result<Child>>);
    static SPAWNER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);

    let sender = {
        let mut spawner = SPAWNER.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *spawner {
            Some(sender) => sender.clone(),
            slot => {
                let (sender, jobs) = mpsc::channel::<Job>();
                thread::Builder::new().name("lighter-worker-spawner".into()).spawn(move || {
                    for (mut command, reply) in jobs {
                        let _ = reply.send(command.spawn());
                    }
                })?;
                slot.insert(sender).clone()
            }
        }
    };
    let stopped = || io::Error::other("the worker launcher thread stopped");
    let (reply, child) = mpsc::sync_channel(1);
    sender.send((command, reply)).map_err(|_| stopped())?;
    child.recv().map_err(|_| stopped())?
}

#[cfg(target_os = "linux")]
fn platform_command(spec: &SpawnSpec<'_>) -> io::Result<Command> {
    let mut command = Command::new(spec.program);
    command.args(spec.args);
    super::linux::configure(&mut command, spec)?;
    Ok(command)
}

#[cfg(target_os = "macos")]
fn platform_command(spec: &SpawnSpec<'_>) -> io::Result<Command> {
    super::macos::command(spec)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_command(_spec: &SpawnSpec<'_>) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("Lighter has no process sandbox for {}; native engines are disabled on this OS", std::env::consts::OS),
    ))
}

fn environment(spec: &SpawnSpec<'_>) -> Vec<(OsString, OsString)> {
    // Each glibc malloc arena reserves 64 MiB of address space, which counts against RLIMIT_AS.
    let mut vars: Vec<(OsString, OsString)> =
        vec![("LC_ALL".into(), "C".into()), ("MALLOC_ARENA_MAX".into(), "2".into())];
    if spec.role == Role::Worker {
        vars.extend(super::process::worker_environment(spec.threads));
    }
    if let Role::Tool { hardware } = spec.role {
        vars.push(("PATH".into(), "/usr/bin:/bin".into()));
        if let Some(scratch) = spec.write_dirs.first() {
            vars.push(("HOME".into(), scratch.into()));
            vars.push(("TMPDIR".into(), scratch.into()));
        }
        if hardware {
            // Driver selection for VA-API, VDPAU and NVIDIA that users set for their GPU.
            for (name, value) in std::env::vars_os() {
                let keep = name.to_str().is_some_and(|n| {
                    ["LIBVA_", "VDPAU_", "CUDA_", "NVIDIA_", "__NV_", "__GLX_", "MESA_"]
                        .iter()
                        .any(|p| n.starts_with(p))
                });
                if keep {
                    vars.push((name, value));
                }
            }
        }
    }
    vars
}

/// The worker's protocol pipes: duplicates of fds 0 and 1, after which fd 1 points at stderr so
/// engine code that prints to stdout cannot corrupt frames.
pub(crate) fn take_protocol_pipes() -> io::Result<(File, File)> {
    // SAFETY: plain fd syscalls on this process's standard descriptors.
    unsafe {
        let input = libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3);
        if input < 0 {
            return Err(io::Error::last_os_error());
        }
        let input = File::from_raw_fd(input);
        let output = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if output < 0 {
            return Err(io::Error::last_os_error());
        }
        let output = File::from_raw_fd(output);
        if libc::dup2(2, 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        debug_assert!(input.as_raw_fd() > 2 && output.as_raw_fd() > 2);
        Ok((input, output))
    }
}

/// The resource argument of `setrlimit`, whose type differs between C libraries.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) type Resource = libc::__rlimit_resource_t;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) type Resource = libc::c_int;

/// Builds `setrlimit` values in the parent so the child only issues syscalls.
pub(crate) fn rlimits(spec: &SpawnSpec<'_>) -> Vec<(Resource, libc::rlimit)> {
    let limit = |value: u64| libc::rlimit { rlim_cur: value as libc::rlim_t, rlim_max: value as libc::rlim_t };
    let cpu = spec.cpu_limit.as_secs().max(1);
    let mut out = vec![
        (libc::RLIMIT_CPU, libc::rlimit { rlim_cur: cpu as libc::rlim_t, rlim_max: (cpu + 5) as libc::rlim_t }),
        // Core dumps would write file contents to disk outside the scratch directory.
        (libc::RLIMIT_CORE, limit(0)),
        (libc::RLIMIT_NOFILE, limit(if spec.role == Role::Worker { 64 } else { 1024 })),
    ];
    // GPU drivers reserve huge virtual ranges, so hardware tools are capped by the watchdog only.
    if spec.memory_limit > 0 && spec.role != (Role::Tool { hardware: true }) {
        out.push((libc::RLIMIT_AS, limit(spec.memory_limit)));
    }
    out
}

/// Applies rlimits prepared by [`rlimits`]. Only async-signal-safe calls: runs after `fork`.
pub(crate) fn apply_rlimits(limits: &[(Resource, libc::rlimit)]) -> io::Result<()> {
    for (resource, limit) in limits {
        // SAFETY: a valid limit structure; setrlimit is async-signal-safe.
        if unsafe { libc::setrlimit(*resource, limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
