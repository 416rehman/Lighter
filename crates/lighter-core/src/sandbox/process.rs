//! Platform-neutral description of a sandboxed process; the per-OS modules launch it.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
pub(crate) use super::unix::{Process, ProcessRef, spawn};
#[cfg(windows)]
pub(crate) use super::windows::{Process, ProcessRef, spawn};

/// What the sandboxed process is, which decides how tightly it is confined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// `lighter-worker[-gpl]`: pipe I/O only once started.
    Worker,
    /// A bundled tool that reads `read_paths` and writes `write_dirs`. Hardware tools keep access
    /// to GPU and media devices.
    Tool { hardware: bool },
}

pub(crate) struct SpawnSpec<'a> {
    pub program: &'a Path,
    pub args: &'a [OsString],
    pub role: Role,
    /// 0 disables the cap.
    pub memory_limit: u64,
    /// Total CPU time backstop (Unix `RLIMIT_CPU`) for a process that outlives the parent; on
    /// Windows the job dies with the parent instead.
    #[cfg_attr(windows, allow(dead_code))]
    pub cpu_limit: Duration,
    /// Files a tool may read (Landlock, Seatbelt). Windows tools keep the user's file access.
    #[cfg_attr(windows, allow(dead_code))]
    pub read_paths: &'a [PathBuf],
    pub write_dirs: &'a [PathBuf],
    pub cwd: Option<&'a Path>,
    /// Pipe stdin; otherwise the child reads end-of-file.
    pub pipe_stdin: bool,
    /// Workers: CPU threads the engines in it may use, passed as `BINARYEN_CORES` and
    /// `RAYON_NUM_THREADS` because those engines size a process-wide thread pool once, at first
    /// use ([`worker_environment`]). Tools get their thread count in their arguments; unused.
    pub threads: usize,
}

/// Variables that size the process-wide thread pools inside a worker to its thread budget,
/// before any engine starts one: Binaryen's (`wasm-opt`, which otherwise takes every core) and
/// Rayon's global pool.
pub(crate) fn worker_environment(threads: usize) -> [(OsString, OsString); 2] {
    let threads = OsString::from(threads.max(1).to_string());
    [("BINARYEN_CORES".into(), threads.clone()), ("RAYON_NUM_THREADS".into(), threads)]
}

/// A started process and the parent's ends of its standard streams.
pub(crate) struct Spawned {
    pub process: Process,
    pub stdin: Option<File>,
    pub stdout: File,
    pub stderr: File,
}

/// Notifications from the OS about a sandboxed process (Windows job messages).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JobEvents {
    /// An allocation failed because of the memory cap.
    pub memory_exceeded: bool,
    pub exited: bool,
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// Exit code; on Windows this includes NTSTATUS crash codes.
    Code(i32),
    /// Killed by a signal (Unix).
    #[cfg_attr(windows, allow(dead_code))]
    Signal(i32),
}

impl Exit {
    /// Code reported in `ToolOutput::exit_code`: the exit code, or `128 + signal` like shells do.
    pub fn code(self) -> i32 {
        match self {
            Exit::Code(c) => c,
            Exit::Signal(s) => 128 + s,
        }
    }

    pub fn is_abort(self) -> bool {
        match self {
            #[cfg(unix)]
            Exit::Signal(s) => s == libc::SIGABRT,
            // __fastfail, which Rust's abort uses on Windows.
            Exit::Code(c) => cfg!(windows) && c as u32 == 0xC000_0409,
            #[cfg(not(unix))]
            Exit::Signal(_) => false,
        }
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Exit::Code(code) if cfg!(windows) && (code as u32) >= 0xC000_0000 => {
                let code = code as u32;
                match windows_status_name(code) {
                    Some(name) => write!(f, "{name}, exception 0x{code:08X}"),
                    None => write!(f, "exception 0x{code:08X}"),
                }
            }
            Exit::Code(code) => write!(f, "exit code {code}"),
            Exit::Signal(signal) => match signal_name(signal) {
                Some(name) => write!(f, "{name}, signal {signal}"),
                None => write!(f, "signal {signal}"),
            },
        }
    }
}

fn windows_status_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0xC000_0005 => "access violation",
        0xC000_00FD => "stack overflow",
        0xC000_0409 => "aborted",
        0xC000_0017 | 0xC000_012D => "out of memory",
        0xC000_001D => "illegal instruction",
        0xC000_0094 => "integer division by zero",
        0xC000_0374 => "heap corruption",
        0xC000_0135 => "a required DLL is missing",
        0xC000_0142 => "a DLL failed to initialize",
        0xC000_0022 => "access denied",
        0xC000_013A => "terminated",
        _ => return None,
    })
}

#[cfg(unix)]
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGSEGV => "segmentation fault",
        libc::SIGBUS => "bus error",
        libc::SIGILL => "illegal instruction",
        libc::SIGFPE => "arithmetic exception",
        libc::SIGABRT => "aborted",
        libc::SIGKILL => "killed",
        libc::SIGXCPU => "CPU time limit reached",
        libc::SIGSYS => "blocked system call",
        libc::SIGTERM => "terminated",
        _ => return None,
    })
}

#[cfg(not(unix))]
fn signal_name(_: i32) -> Option<&'static str> {
    None
}

/// Paths that exist, canonicalized, for sandbox rules that need real paths.
#[cfg(unix)]
pub(crate) fn existing_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        if let Ok(real) = path.canonicalize()
            && !out.contains(&real)
        {
            out.push(real);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_descriptions_are_readable() {
        assert_eq!(Exit::Code(3).to_string(), "exit code 3");
        assert_eq!(Exit::Code(3).code(), 3);
        assert_eq!(Exit::Signal(9).code(), 137);
        #[cfg(windows)]
        {
            assert_eq!(Exit::Code(0xC000_0005u32 as i32).to_string(), "access violation, exception 0xC0000005");
            assert!(Exit::Code(0xC000_0409u32 as i32).is_abort());
        }
        #[cfg(unix)]
        {
            assert_eq!(
                Exit::Signal(libc::SIGSEGV).to_string(),
                format!("segmentation fault, signal {}", libc::SIGSEGV)
            );
            assert!(Exit::Signal(libc::SIGABRT).is_abort());
        }
    }
}
