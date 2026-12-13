//! `run_tool`: one sandboxed run of a bundled executable (FFmpeg, ffprobe, qpdf).

use std::fs::File;
use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

use lighter_plugin_sdk::host::{ToolInvocation, ToolOutput, ToolProgress};
use lighter_plugin_sdk::{CodecError, ProgressSink};

use super::DEFAULT_TOOL_MEMORY;
use super::ffmpeg::FfmpegProgress;
use super::process::{Role, SpawnSpec, Spawned, spawn};
use super::watchdog::{KillOnUnwind, TICK, Watchdog, guarded};
use crate::tools::ToolLocator;

/// Tools report results on stdout (ffprobe JSON, qpdf listings); anything bigger is runaway.
const MAX_STDOUT: usize = 256 << 20;
/// Kept from the end of stderr for error messages; FFmpeg logs every frame at `-loglevel info`.
const STDERR_TAIL: usize = 4 << 20;
const READ_CHUNK: usize = 64 * 1024;

/// Runs `invocation` inside the OS sandbox, with the semantics
/// documented on `HostServices::run_tool`.
///
/// Stdout is split into lines for `on_line` and, with [`ToolProgress::Ffmpeg`], turned into
/// progress for `sink`. Any exit the tool chose itself, successful or not, is returned as
/// `Ok` with its code and output; `Err` means Lighter stopped the tool (cancellation, a time or
/// memory limit) or could not start it.
pub fn run_tool(
    locator: &ToolLocator,
    invocation: &ToolInvocation,
    sink: &dyn ProgressSink,
    on_line: Option<&(dyn Fn(&str) + Sync)>,
) -> Result<ToolOutput, CodecError> {
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    let tool = invocation.tool.as_str();
    let program = locator.path(tool).ok_or_else(|| {
        CodecError::EngineUnavailable(format!(
            "{tool} is not bundled with this installation; reinstall Lighter or set {} to a folder that contains it",
            crate::tools::TOOLS_DIR_ENV
        ))
    })?;
    let memory = invocation.memory_limit.unwrap_or(DEFAULT_TOOL_MEMORY);
    let spec = SpawnSpec {
        program: &program,
        args: &invocation.args,
        role: Role::Tool { hardware: invocation.hardware_access },
        memory_limit: memory,
        cpu_limit: cpu_limit(invocation.total_timeout),
        read_paths: &invocation.read_paths,
        write_dirs: &invocation.write_dirs,
        cwd: invocation.write_dirs.first().map(|dir| dir.as_path()),
        pipe_stdin: invocation.stdin.is_some(),
        threads: 1,
    };
    let Spawned { mut process, stdin, stdout, stderr } =
        spawn(&spec).map_err(|e| CodecError::Tool(format!("could not start {tool} ({}): {e}", program.display())))?;
    tracing::debug!(tool, pid = process.pid(), "started sandboxed tool");

    let process_ref = process.process_ref(&[&stdout, &stderr]);
    let poll_resident = cfg!(target_os = "macos") || (cfg!(target_os = "linux") && invocation.hardware_access);
    let watchdog =
        Watchdog::new(sink, invocation.total_timeout, invocation.stall_timeout).with_memory(memory, poll_resident);
    let mut progress = match invocation.progress {
        ToolProgress::Ffmpeg { total_us } => Some(FfmpegProgress::new(total_us)),
        ToolProgress::None => None,
    };

    let outcome = guarded(&watchdog, process_ref, || {
        thread::scope(|scope| {
            let _kill = KillOnUnwind(process_ref);
            let feeder = stdin.zip(invocation.stdin.as_deref()).map(|(pipe, data)| {
                let watchdog = &watchdog;
                scope.spawn(move || feed_stdin(pipe, data, watchdog))
            });
            let stderr_reader = scope.spawn(|| read_tail(&stderr, &watchdog));
            let stdout = read_stdout(&stdout, &watchdog, |line| {
                if let Some(percent) = progress.as_mut().and_then(|p| p.feed(line)) {
                    sink.progress(percent);
                }
                if let Some(on_line) = on_line {
                    on_line(line);
                }
            });
            if stdout.is_err() {
                process_ref.kill();
            }
            let exit = loop {
                match process.wait_timeout(TICK) {
                    Ok(Some(exit)) => break Ok(exit),
                    Ok(None) => {}
                    Err(e) => {
                        process.kill();
                        break Err(e);
                    }
                }
            };
            let stderr = stderr_reader.join().unwrap_or_default();
            if let Some(feeder) = feeder {
                let _ = feeder.join();
            }
            (stdout, stderr, exit)
        })
    });
    let (stdout, stderr, exit) = outcome.map_err(|e| CodecError::Tool(format!("could not watch {tool}: {e}")))?;

    if let Some(fired) = watchdog.check_memory(process_ref) {
        return Err(fired.error(tool));
    }
    // A job cancelled while the tool was finishing stops here rather than in the codec's next
    // step (the `HostServices::run_tool` contract).
    if sink.is_cancelled() {
        return Err(CodecError::Cancelled);
    }
    let stdout = stdout.map_err(|e| match e.kind() {
        io::ErrorKind::OutOfMemory => {
            CodecError::LimitExceeded(format!("{tool} wrote more than {} MiB to standard output", MAX_STDOUT >> 20))
        }
        _ => CodecError::Tool(format!("reading the output of {tool} failed: {e}")),
    })?;
    let exit = exit.map_err(|e| CodecError::Tool(format!("waiting for {tool} failed: {e}")))?;
    tracing::debug!(tool, %exit, "sandboxed tool finished");
    Ok(ToolOutput { exit_code: exit.code(), stdout, stderr })
}

/// CPU-time backstop (Linux and macOS): the parent enforces wall time; this only catches a
/// process that outlives its parent.
fn cpu_limit(total: Option<Duration>) -> Duration {
    let cores = thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    total.map_or(Duration::from_secs(24 * 3600), |t| t.saturating_mul(cores).max(Duration::from_secs(60)))
}

fn feed_stdin(mut pipe: File, data: &[u8], watchdog: &Watchdog<'_>) {
    for chunk in data.chunks(READ_CHUNK) {
        // A tool may stop reading early (e.g. after the header it needs); that is not an error.
        if pipe.write_all(chunk).is_err() {
            return;
        }
        watchdog.touch();
    }
}

/// Reads stdout into memory, calling `on_line` for each line (without its line ending).
fn read_stdout(mut pipe: &File, watchdog: &Watchdog<'_>, mut on_line: impl FnMut(&str)) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut line_start = 0;
    loop {
        let read = match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_closed(&e) => break,
            Err(e) => return Err(e),
        };
        if out.len() + read > MAX_STDOUT {
            return Err(io::Error::from(io::ErrorKind::OutOfMemory));
        }
        watchdog.touch();
        out.extend_from_slice(&buf[..read]);
        while let Some(pos) = out[line_start..].iter().position(|&b| b == b'\n') {
            emit_line(&out[line_start..line_start + pos], &mut on_line);
            line_start += pos + 1;
        }
    }
    if line_start < out.len() {
        emit_line(&out[line_start..], &mut on_line);
    }
    Ok(out)
}

fn emit_line(line: &[u8], on_line: &mut impl FnMut(&str)) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    on_line(&String::from_utf8_lossy(line));
}

/// Reads a pipe to its end, keeping the last [`STDERR_TAIL`] bytes.
fn read_tail(mut pipe: &File, watchdog: &Watchdog<'_>) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                watchdog.touch();
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > STDERR_TAIL * 2 {
                    tail.drain(..tail.len() - STDERR_TAIL);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if tail.len() > STDERR_TAIL {
        tail.drain(..tail.len() - STDERR_TAIL);
    }
    tail
}

/// End of a pipe: the writer exited (`BrokenPipe` on Windows) or the read was cancelled after it
/// exited while another process still held the pipe.
pub(super) fn is_closed(e: &io::Error) -> bool {
    const ERROR_OPERATION_ABORTED: i32 = 995;
    e.kind() == io::ErrorKind::BrokenPipe || (cfg!(windows) && e.raw_os_error() == Some(ERROR_OPERATION_ABORTED))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_backstop_scales_with_the_time_limit() {
        assert_eq!(cpu_limit(None), Duration::from_secs(24 * 3600));
        assert!(cpu_limit(Some(Duration::from_secs(1))) >= Duration::from_secs(60));
        assert!(cpu_limit(Some(Duration::from_secs(600))) >= Duration::from_secs(600));
    }
}
