//! Runs native code that touches untrusted files inside the OS sandbox.
//!
//! Two kinds of sandboxed processes exist:
//! - **Workers** (`lighter-worker`, `lighter-worker-gpl`) host the C/C++ engines. [`WorkerPool`]
//!   keeps a few of them alive per executable, streams each file to one over its stdin using the
//!   frames in [`crate::worker_protocol`], and recycles them after 32 jobs, 2 s idle or any error
//!   (`AlreadyOptimal` is an answer, not an error).
//!   Workers lock themselves down further before reading their first request
//!   ([`worker_main`]).
//! - **Tools** (FFmpeg, ffprobe, qpdf) are bundled executables started once per call by
//!   [`run_tool`]. They keep file access to their inputs and scratch directories but nothing else
//!   the platform lets us take away.
//!
//! Per platform:
//! - Windows: suspended creation, a Job Object per process (memory cap, kill on close, one
//!   active process, UI restrictions, die on unhandled exception), child-process creation blocked,
//!   creation-time mitigation policies. Workers additionally run on a restricted token whose
//!   user and group SIDs are deny-only, at low integrity, and disable Win32k, dynamic code and
//!   non-system image loads on themselves.
//! - Linux: `PR_SET_NO_NEW_PRIVS`, `PR_SET_PDEATHSIG`, rlimits, Landlock (when the kernel has it)
//!   and seccomp-bpf denying network sockets, process creation, ptrace, mount, bpf, keyctl,
//!   namespaces and kernel modules. Workers additionally deny `execve`, every file open and every
//!   filesystem change once started.
//! - macOS: workers call `sandbox_init` with a deny-default profile; tools run under
//!   `/usr/bin/sandbox-exec` with a profile limited to their inputs and scratch directories.

use std::time::Duration;

mod ffmpeg;
mod pool;
mod process;
mod tool;
mod watchdog;
mod worker;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use ffmpeg::FfmpegProgress;
pub use pool::WorkerPool;
pub use tool::run_tool;
pub(crate) use worker::fit_preview;
pub use worker::worker_main;

/// Memory cap for a worker.
pub const DEFAULT_WORKER_MEMORY: u64 = 2 << 30;
/// Memory cap for a tool whose invocation does not set one.
pub const DEFAULT_TOOL_MEMORY: u64 = 2 << 30;
/// Memory cap codecs should request for video tools.
pub const VIDEO_TOOL_MEMORY: u64 = 4 << 30;
/// Jobs a worker serves before it exits and is replaced.
pub const WORKER_MAX_JOBS: u32 = 32;
/// A worker exits after this long without a request.
pub const WORKER_IDLE_EXIT: Duration = Duration::from_secs(2);

/// Resource limits for one sandboxed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxLimits {
    /// Committed memory (Windows) or address space (Linux) the process may use; 0 means no cap.
    pub memory_bytes: u64,
    /// Hard wall-clock limit for the whole run.
    pub wall_timeout: Option<Duration>,
    /// Kill the process when it sends nothing (no progress, preview, log or output) for this long.
    pub stall_timeout: Duration,
}

impl SandboxLimits {
    /// Defaults scaled by input size: 2 GiB, 120 s plus 1 s per started MB. Engines
    /// in workers do not all report progress while they work, so the stall timeout equals the wall
    /// timeout here; streaming jobs (video) use [`SandboxLimits::streaming`].
    pub fn for_input(len: u64) -> Self {
        let wall = Duration::from_secs(120u64.saturating_add(len.div_ceil(1_000_000)));
        Self { memory_bytes: DEFAULT_WORKER_MEMORY, wall_timeout: Some(wall), stall_timeout: wall }
    }

    /// No wall-clock limit while progress advances; killed after 60 s without any.
    pub fn streaming(memory_bytes: u64) -> Self {
        Self { memory_bytes, wall_timeout: None, stall_timeout: Duration::from_secs(60) }
    }
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self::for_input(0)
    }
}

/// `2 GiB`, `512 MiB`, `1.5 GiB`: limits are powers of two, so binary units read naturally.
fn format_limit(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        let tenths = bytes * 10 / GIB;
        if tenths.is_multiple_of(10) {
            format!("{} GiB", tenths / 10)
        } else {
            format!("{}.{} GiB", tenths / 10, tenths % 10)
        }
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_scale_with_input() {
        let small = SandboxLimits::for_input(0);
        assert_eq!(small.wall_timeout, Some(Duration::from_secs(120)));
        assert_eq!(small.memory_bytes, 2 << 30);
        let big = SandboxLimits::for_input(50_000_001);
        assert_eq!(big.wall_timeout, Some(Duration::from_secs(171)));
        assert_eq!(big.stall_timeout, Duration::from_secs(171));
        assert_eq!(
            SandboxLimits::for_input(u64::MAX).wall_timeout.unwrap().as_secs(),
            120 + u64::MAX.div_ceil(1_000_000)
        );
        let video = SandboxLimits::streaming(VIDEO_TOOL_MEMORY);
        assert_eq!(video.wall_timeout, None);
        assert_eq!(video.stall_timeout, Duration::from_secs(60));
    }

    #[test]
    fn limits_format_in_binary_units() {
        assert_eq!(format_limit(2 << 30), "2 GiB");
        assert_eq!(format_limit(3 << 29), "1.5 GiB");
        assert_eq!(format_limit(256 << 20), "256 MiB");
        assert_eq!(format_limit(1000), "1000 bytes");
    }
}
