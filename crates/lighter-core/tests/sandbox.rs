//! Sandbox tests with real processes.
//!
//! The test binary plays three parts, chosen by its own file name: copied as
//! `lighter-worker[-gpl]` it is a worker (with the test codecs below linked in), copied as
//! `probe-tool` it is a tool, and under any other name it runs the tests. A `lighter-test-mode`
//! file next to a worker copy makes it misbehave on purpose.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use lighter_core::sandbox::{SandboxLimits, WorkerPool, run_tool};
use lighter_core::tools::ToolLocator;
use lighter_core::worker_protocol::{
    CoreMessage, FrameKind, FrameReader, OutputHeader, PROTOCOL_VERSION, Ready, Request, WorkerMessage, write_chunks,
    write_frame, write_output_meta, write_ready, write_request,
};
use lighter_plugin_sdk::host::{ToolInvocation, ToolProgress};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamDef, Preview, ProgressSink, ResolvedConfig, SandboxHost,
};
use lighter_registry::{BuiltinCodec, inventory};

const EXE: &str = env::consts::EXE_SUFFIX;
const MODE_FILE: &str = "lighter-test-mode";
const MIB: u64 = 1 << 20;

// ---------------------------------------------------------------------------------------------
// Test codecs: their behaviour is driven by the input text.

struct TestCodec(&'static str);

impl CodecPlugin for TestCodec {
    fn id(&self) -> &'static str {
        self.0
    }
    fn group_id(&self) -> &'static str {
        "misc"
    }
    fn sniff(&self, _: &[u8]) -> u8 {
        0
    }
    fn config_schema(&self) -> &'static [ParamDef] {
        &[]
    }
    fn sandbox_host(&self) -> SandboxHost {
        SandboxHost::Worker
    }
    fn compress(
        &self,
        input: &InputSource,
        _: &ResolvedConfig,
        sink: &dyn ProgressSink,
    ) -> Result<OutputMeta, CodecError> {
        let data = input.bytes().expect("workers receive bytes");
        let text = String::from_utf8_lossy(data);
        let number = |default: u64| text.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(default);
        match self.0 {
            "t-echo" => {
                sink.progress(10);
                sink.progress(10);
                sink.preview(Preview::Rgba { width: 2, height: 2, pixels: &[200; 16] });
                sink.preview(Preview::Waveform { peaks: &[1, 2, 3] });
                sink.preview(Preview::PageAspect { width_pt: 595.0, height_pt: 842.0, pages: 3 });
                sink.log("echo log line");
                sink.progress(50);
                let mut out = data.to_vec();
                out.reverse();
                let mut meta = OutputMeta::bytes(out, "bin");
                meta.width = Some(7);
                meta.notes = vec!["reversed".into()];
                Ok(meta)
            }
            "t-pid" => Ok(OutputMeta::bytes(std::process::id().to_string().into_bytes(), "txt")),
            "t-env" => {
                // `<pid> <BINARYEN_CORES> <RAYON_NUM_THREADS> <rayon pool size>`.
                let var = |name| env::var(name).unwrap_or_else(|_| "unset".into());
                let report = format!(
                    "{} {} {} {}",
                    std::process::id(),
                    var("BINARYEN_CORES"),
                    var("RAYON_NUM_THREADS"),
                    rayon::current_num_threads()
                );
                Ok(OutputMeta::bytes(report.into_bytes(), "txt"))
            }
            "t-preview" => {
                // `<width> <height>`: an opaque horizontal gradient preview of that size.
                let mut dims = text.split_whitespace().filter_map(|n| n.parse::<u32>().ok());
                let (width, height) = (dims.next().unwrap_or(1), dims.next().unwrap_or(1));
                let pixels: Vec<u8> = (0..height)
                    .flat_map(|_| {
                        (0..width).flat_map(move |x| [(x * 255 / width.max(2).saturating_sub(1)) as u8, 64, 0, 255])
                    })
                    .collect();
                sink.preview(Preview::Rgba { width, height, pixels: &pixels });
                Ok(OutputMeta::bytes(b"previewed".to_vec(), "txt"))
            }
            "t-big" => {
                let len = number(1) as usize * MIB as usize + 3;
                Ok(OutputMeta::bytes((0..len).map(|i| (i % 251) as u8).collect(), "bin"))
            }
            "t-sleep" => {
                sink.log(&format!("pid={}", std::process::id()));
                if text.contains("steps") {
                    for tick in 0..number(20) {
                        sink.progress((tick % 100) as u8);
                        thread::sleep(Duration::from_millis(50));
                    }
                } else {
                    let until = Instant::now() + Duration::from_millis(number(1000));
                    let mut tick = 0u8;
                    while Instant::now() < until {
                        if text.contains("progress") {
                            tick = (tick + 1) % 100;
                            sink.progress(tick);
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                Ok(OutputMeta::bytes(b"slept".to_vec(), "txt"))
            }
            "t-alloc" => {
                sink.log(&format!("pid={}", std::process::id()));
                let mut blocks: Vec<Vec<u8>> = Vec::new();
                for _ in 0..number(64) / 64 {
                    blocks.push(vec![1u8; 64 << 20]);
                }
                Ok(OutputMeta::bytes(blocks.len().to_string().into_bytes(), "txt"))
            }
            "t-escape" => Ok(OutputMeta::bytes(escape_attempts(&text).into_bytes(), "txt")),
            "t-print" => {
                println!("engine chatter on stdout");
                print!("\x05\x00\x00\x00\x15");
                io::stdout().flush().ok();
                Ok(OutputMeta::bytes(b"printed".to_vec(), "txt"))
            }
            "t-panic" => panic!("engine exploded"),
            "t-error" => Err(CodecError::Corrupt("bad header".into())),
            "t-optimal" => Err(CodecError::AlreadyOptimal(format!("pid={}", std::process::id()))),
            "t-badext" => Ok(OutputMeta::bytes(b"x".to_vec(), "../evil")),
            other => Err(CodecError::Other(format!("unknown test codec {other}"))),
        }
    }
}

static T_ECHO: TestCodec = TestCodec("t-echo");
static T_PID: TestCodec = TestCodec("t-pid");
static T_ENV: TestCodec = TestCodec("t-env");
static T_PREVIEW: TestCodec = TestCodec("t-preview");
static T_BIG: TestCodec = TestCodec("t-big");
static T_SLEEP: TestCodec = TestCodec("t-sleep");
static T_ALLOC: TestCodec = TestCodec("t-alloc");
static T_ESCAPE: TestCodec = TestCodec("t-escape");
static T_PRINT: TestCodec = TestCodec("t-print");
static T_PANIC: TestCodec = TestCodec("t-panic");
static T_ERROR: TestCodec = TestCodec("t-error");
static T_OPTIMAL: TestCodec = TestCodec("t-optimal");
static T_BADEXT: TestCodec = TestCodec("t-badext");
inventory::submit! { BuiltinCodec(&T_ECHO) }
inventory::submit! { BuiltinCodec(&T_PID) }
inventory::submit! { BuiltinCodec(&T_ENV) }
inventory::submit! { BuiltinCodec(&T_PREVIEW) }
inventory::submit! { BuiltinCodec(&T_BIG) }
inventory::submit! { BuiltinCodec(&T_SLEEP) }
inventory::submit! { BuiltinCodec(&T_ALLOC) }
inventory::submit! { BuiltinCodec(&T_ESCAPE) }
inventory::submit! { BuiltinCodec(&T_PRINT) }
inventory::submit! { BuiltinCodec(&T_PANIC) }
inventory::submit! { BuiltinCodec(&T_ERROR) }
inventory::submit! { BuiltinCodec(&T_OPTIMAL) }
inventory::submit! { BuiltinCodec(&T_BADEXT) }

/// Input: `<readable file>\n<writable dir>\n<host:port>`. Reports each attempt as
/// `name=allowed|denied`.
fn escape_attempts(text: &str) -> String {
    let mut lines = text.lines();
    let (file, dir, addr) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""), lines.next().unwrap_or(""));
    let verdict = |ok: bool| if ok { "allowed" } else { "denied" };
    let open = fs::File::open(file).and_then(|mut f| f.read(&mut [0u8; 4])).is_ok();
    let create = fs::write(Path::new(dir).join("escaped.txt"), b"x").is_ok();
    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("lighter-worker"));
    let spawn = Command::new(&exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    // Inside the Windows sandbox Winsock cannot even start, which std reports by panicking.
    let socket = std::panic::catch_unwind(|| {
        addr.parse().map(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()).unwrap_or(false)
    })
    .unwrap_or(false);
    format!("open={} create={} spawn={} socket={}", verdict(open), verdict(create), verdict(spawn), verdict(socket))
}

// ---------------------------------------------------------------------------------------------
// Entry points

fn main() -> ExitCode {
    // The escape test's unsandboxed control run starts this binary with `--version`.
    if env::args().nth(1).as_deref() == Some("--version") {
        return ExitCode::SUCCESS;
    }
    let exe = env::current_exe().expect("current exe");
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned();
    match stem.as_str() {
        "lighter-worker" | "lighter-worker-gpl" => worker_entry(&exe),
        "probe-tool" => tool_entry(),
        _ => run_tests(),
    }
}

fn worker_entry(exe: &Path) -> ExitCode {
    let mode = fs::read_to_string(exe.with_file_name(MODE_FILE)).unwrap_or_default();
    let mut stdout = io::stdout();
    match mode.trim() {
        "garbage" => {
            stdout.write_all(b"\x09\x00\x00\x00\x99this is not a frame").ok();
            stdout.flush().ok();
            ExitCode::SUCCESS
        }
        "bad-version" => {
            write_ready(&mut stdout, &Ready { protocol: 999, pid: std::process::id(), sandbox: Vec::new() }).ok();
            stdout.flush().ok();
            thread::sleep(Duration::from_secs(5));
            ExitCode::SUCCESS
        }
        "crash-startup" => {
            eprintln!("startup failure: missing engine data");
            ExitCode::from(7)
        }
        "hang" => {
            thread::sleep(Duration::from_secs(60));
            ExitCode::SUCCESS
        }
        mode @ ("huge-output" | "lying-output") => {
            let ready = Ready { protocol: PROTOCOL_VERSION, pid: std::process::id(), sandbox: Vec::new() };
            write_ready(&mut stdout, &ready).ok();
            stdout.flush().ok();
            let mut reader = FrameReader::new(io::stdin());
            while let Ok(Some(message)) = reader.next_core() {
                if message == CoreMessage::InputEnd {
                    break;
                }
            }
            let header = OutputHeader {
                len: if mode == "huge-output" { 1 << 40 } else { 4 },
                extension: "bin".into(),
                width: None,
                height: None,
                ssimulacra2: None,
                duration_ms: None,
                transformed: false,
                notes: Vec::new(),
            };
            write_output_meta(&mut stdout, &header).ok();
            write_chunks(&mut stdout, FrameKind::OutputChunk, b"more than four bytes").ok();
            stdout.flush().ok();
            thread::sleep(Duration::from_secs(5));
            ExitCode::SUCCESS
        }
        _ => lighter_core::sandbox::worker_main(),
    }
}

fn tool_entry() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let mut out = io::stdout();
    match arg(0).as_str() {
        "echo-stdin" => {
            let mut data = Vec::new();
            io::stdin().read_to_end(&mut data).ok();
            out.write_all(&data).ok();
        }
        "lines" => {
            for i in 0..arg(1).parse::<u32>().unwrap_or(3) {
                writeln!(out, "line {i}").ok();
                out.flush().ok();
                thread::sleep(Duration::from_millis(10));
            }
            write!(out, "tail without newline").ok();
        }
        "sleep" => thread::sleep(Duration::from_millis(arg(1).parse().unwrap_or(1000))),
        "alloc" => {
            let mut blocks: Vec<Vec<u8>> = Vec::new();
            for _ in 0..arg(1).parse::<u64>().unwrap_or(64) / 64 {
                blocks.push(vec![1u8; 64 << 20]);
            }
            writeln!(out, "allocated {}", blocks.len()).ok();
        }
        "spawn" => {
            let exe = env::current_exe().unwrap_or_default();
            let result = Command::new(exe).arg("exit").arg("0").status();
            let verdict = if result.is_ok() { "allowed" } else { "denied" };
            writeln!(out, "spawn={verdict}").ok();
        }
        "read" => {
            let verdict = if fs::read(arg(1)).is_ok() { "allowed" } else { "denied" };
            writeln!(out, "read={verdict}").ok();
        }
        "write" => {
            let verdict = if fs::write(arg(1), b"x").is_ok() { "allowed" } else { "denied" };
            writeln!(out, "write={verdict}").ok();
        }
        "x32" => {
            writeln!(out, "x32={}", x32_getpid()).ok();
        }
        "exit" => return ExitCode::from(arg(1).parse::<u8>().unwrap_or(0)),
        "stderr" => {
            for i in 0..2000 {
                eprintln!("diagnostic line {i}");
            }
            return ExitCode::from(3);
        }
        other => {
            eprintln!("probe-tool: unknown command {other:?}");
            return ExitCode::from(64);
        }
    }
    out.flush().ok();
    ExitCode::SUCCESS
}

/// `getpid` through the x32 ABI: `allowed`, or the errno it failed with.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn x32_getpid() -> String {
    const X32_SYSCALL_BIT: libc::c_long = 0x4000_0000;
    // SAFETY: getpid takes no arguments and touches no memory.
    let rc = unsafe { libc::syscall(X32_SYSCALL_BIT | libc::SYS_getpid) };
    if rc >= 0 { "allowed".into() } else { format!("errno {}", io::Error::last_os_error().raw_os_error().unwrap_or(0)) }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn x32_getpid() -> String {
    "not applicable".into()
}

// ---------------------------------------------------------------------------------------------
// Runner

type TestFn = fn(&Fixture) -> Result<(), String>;

struct Fixture {
    exe: PathBuf,
    workers: tempfile::TempDir,
    tools: tempfile::TempDir,
    scratch: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let exe = env::current_exe().expect("current exe");
        let workers = worker_copy(&exe, None);
        let tools = tempfile::tempdir().expect("tools dir");
        link_or_copy(&exe, &tools.path().join(format!("probe-tool{EXE}")));
        Self { exe, workers, tools, scratch: tempfile::tempdir().expect("scratch dir") }
    }

    fn locator(&self) -> Arc<ToolLocator> {
        Arc::new(
            ToolLocator::with_root(self.tools.path().to_path_buf()).with_worker_dir(self.workers.path().to_path_buf()),
        )
    }

    fn pool(&self, max: usize) -> WorkerPool {
        WorkerPool::new(self.locator(), max)
    }
}

fn worker_copy(exe: &Path, mode: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("worker dir");
    let worker = dir.path().join(format!("lighter-worker{EXE}"));
    link_or_copy(exe, &worker);
    link_or_copy(&worker, &dir.path().join(format!("lighter-worker-gpl{EXE}")));
    if let Some(mode) = mode {
        fs::write(dir.path().join(MODE_FILE), mode).expect("mode file");
    }
    dir
}

/// Debug builds of this binary are hundreds of megabytes on Linux; link them when the temporary
/// folder is on the same filesystem.
fn link_or_copy(from: &Path, to: &Path) {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).expect("copy the test binary");
    }
}

fn run_tests() -> ExitCode {
    let tests: &[(&str, TestFn)] = &[
        ("worker_roundtrip_bytes", worker_roundtrip_bytes),
        ("worker_previews_fit_the_requested_edge", worker_previews_fit_the_requested_edge),
        ("pool_survives_panicking_sinks", pool_survives_panicking_sinks),
        ("worker_roundtrip_large_file", worker_roundtrip_large_file),
        ("worker_large_output", worker_large_output),
        ("worker_engine_stdout_does_not_corrupt_frames", worker_engine_stdout_does_not_corrupt_frames),
        ("worker_gpl_host", worker_gpl_host),
        ("pool_reuses_workers", pool_reuses_workers),
        ("workers_are_sized_for_the_job_thread_budget", workers_are_sized_for_the_job_thread_budget),
        ("pool_recycles_after_error", pool_recycles_after_error),
        ("pool_keeps_workers_that_find_nothing_to_gain", pool_keeps_workers_that_find_nothing_to_gain),
        ("pool_recycles_after_max_jobs", pool_recycles_after_max_jobs),
        ("pool_bounds_concurrency", pool_bounds_concurrency),
        ("cancellation_kills_worker", cancellation_kills_worker),
        ("pause_suspends_worker_in_place_and_resumes", pause_suspends_worker_in_place_and_resumes),
        ("cancel_while_paused_kills_worker", cancel_while_paused_kills_worker),
        ("memory_cap_is_limit_exceeded", memory_cap_is_limit_exceeded),
        ("input_larger_than_memory_cap", input_larger_than_memory_cap),
        ("lockdown_blocks_escapes", lockdown_blocks_escapes),
        ("wall_timeout_fires", wall_timeout_fires),
        ("stall_timeout_fires", stall_timeout_fires),
        ("codec_errors_and_panics", codec_errors_and_panics),
        ("missing_worker_is_engine_unavailable", missing_worker_is_engine_unavailable),
        ("misbehaving_workers", misbehaving_workers),
        ("shutdown_stops_busy_workers", shutdown_stops_busy_workers),
        ("worker_exits_on_eof_idle_and_max_jobs", worker_exits_on_eof_idle_and_max_jobs),
        ("worker_rejects_bad_requests", worker_rejects_bad_requests),
        ("tool_streams_lines_and_feeds_stdin", tool_streams_lines_and_feeds_stdin),
        ("tool_exit_codes_and_stderr", tool_exit_codes_and_stderr),
        ("tool_timeouts_and_cancel", tool_timeouts_and_cancel),
        ("tool_memory_cap", tool_memory_cap),
        ("tool_cannot_spawn_processes", tool_cannot_spawn_processes),
        ("tool_x32_syscalls_are_denied", tool_x32_syscalls_are_denied),
        ("tool_filesystem_confinement", tool_filesystem_confinement),
        ("tool_missing_is_engine_unavailable", tool_missing_is_engine_unavailable),
        ("bundled_tools_are_located", bundled_tools_are_located),
        ("ffmpeg_encodes_with_progress", ffmpeg_encodes_with_progress),
        ("ffmpeg_hardware_encoder_keeps_gpu_access", ffmpeg_hardware_encoder_keeps_gpu_access),
        ("qpdf_runs", qpdf_runs),
        ("shipped_worker_runs_engines", shipped_worker_runs_engines),
    ];
    let filter: Vec<String> = env::args().skip(1).filter(|a| !a.starts_with('-')).collect();
    let fixture = Fixture::new();
    let mut failed = Vec::new();
    let mut ran = 0;
    for (name, test) in tests {
        if !filter.is_empty() && !filter.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        ran += 1;
        let start = Instant::now();
        let result = std::panic::catch_unwind(|| test(&fixture)).unwrap_or_else(|p| {
            Err(p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default())
        });
        let ms = start.elapsed().as_millis();
        match result {
            Ok(()) => println!("test {name} ... ok ({ms} ms)"),
            Err(message) => {
                println!("test {name} ... FAILED ({ms} ms)\n    {message}");
                failed.push(*name);
            }
        }
    }
    drop(fixture);
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() { "ok" } else { "FAILED" },
        ran - failed.len(),
        failed.len()
    );
    if failed.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)+) => {
        if !$cond {
            return Err(format!("{}:{}: {}", file!(), line!(), format!($($fmt)+)));
        }
    };
}

// ---------------------------------------------------------------------------------------------
// Helpers

#[derive(Default)]
struct Recorder {
    progress: Mutex<Vec<u8>>,
    previews: Mutex<Vec<String>>,
    /// The last RGBA preview: width, height, pixels.
    last_rgba: Mutex<Option<(u32, u32, Vec<u8>)>>,
    logs: Mutex<Vec<String>>,
    lines: Mutex<Vec<String>>,
    cancel_at: Option<Instant>,
    cancelled: AtomicBool,
    paused: AtomicBool,
    pause_epoch: std::sync::atomic::AtomicU64,
    /// Simulates a buggy sink.
    panic_on_progress: bool,
}

impl Recorder {
    fn cancelling_after(delay: Duration) -> Self {
        Self { cancel_at: Some(Instant::now() + delay), ..Self::default() }
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Release);
        self.pause_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::Release);
        self.pause_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn logged_pid(&self) -> Option<u32> {
        self.logs.lock().unwrap().iter().find_map(|l| l.strip_prefix("pid=")?.parse().ok())
    }
}

impl ProgressSink for Recorder {
    fn progress(&self, percent: u8) {
        assert!(!self.panic_on_progress, "sink exploded at {percent}%");
        self.progress.lock().unwrap().push(percent);
    }
    fn preview(&self, preview: Preview<'_>) {
        let text = match preview {
            Preview::Rgba { width, height, pixels } => {
                *self.last_rgba.lock().unwrap() = Some((width, height, pixels.to_vec()));
                format!("rgba {width}x{height} {}", pixels.len())
            }
            Preview::Waveform { peaks } => format!("waveform {peaks:?}"),
            Preview::PageAspect { width_pt, height_pt, pages } => format!("page {width_pt}x{height_pt} {pages}"),
        };
        self.previews.lock().unwrap().push(text);
    }
    fn log(&self, message: &str) {
        self.logs.lock().unwrap().push(message.to_owned());
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.cancel_at.is_some_and(|at| Instant::now() >= at)
    }
    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
    fn pause_epoch(&self) -> u64 {
        self.pause_epoch.load(Ordering::Acquire)
    }
    fn wait_if_paused(&self) {
        while self.paused.load(Ordering::Acquire) {
            if self.is_cancelled() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn input(fixture: &Fixture, text: &str) -> InputSource {
    InputSource::from_bytes("input.txt", text.as_bytes().to_vec(), fixture.scratch.path())
}

fn run(
    pool: &WorkerPool,
    codec: &str,
    input: &InputSource,
    sink: &Recorder,
    limits: SandboxLimits,
) -> Result<OutputMeta, CodecError> {
    pool.run(SandboxHost::Worker, codec, input, &ResolvedConfig::new(), sink, &limits)
}

fn quick() -> SandboxLimits {
    SandboxLimits {
        memory_bytes: 1 << 30,
        wall_timeout: Some(Duration::from_secs(60)),
        stall_timeout: Duration::from_secs(60),
    }
}

fn bytes(meta: &OutputMeta) -> &[u8] {
    match &meta.data {
        lighter_plugin_sdk::OutputData::Bytes(b) => b,
        lighter_plugin_sdk::OutputData::File(_) => &[],
    }
}

fn pid_of(meta: &OutputMeta) -> Result<u32, String> {
    String::from_utf8_lossy(bytes(meta)).parse().map_err(|e| format!("pid output: {e}"))
}

fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        // SAFETY: plain handle queries; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
            CloseHandle(handle);
            alive
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}

fn wait_dead(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !process_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !process_alive(pid)
}

fn expect_limit(result: Result<OutputMeta, CodecError>, needle: &str) -> Result<(), String> {
    match result {
        Err(CodecError::LimitExceeded(message)) if message.contains(needle) => Ok(()),
        other => Err(format!("expected LimitExceeded containing {needle:?}, got {other:?}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Worker pool tests

fn worker_roundtrip_bytes(f: &Fixture) -> Result<(), String> {
    use lighter_plugin_sdk::ParamValue;
    use lighter_plugin_sdk::common::reserved::PREVIEW_PX;
    let pool = f.pool(2);
    let sink = Recorder::default();
    let viewed = ResolvedConfig::new().with(PREVIEW_PX, ParamValue::Number(256.0));
    let out = pool
        .run(SandboxHost::Worker, "t-echo", &input(f, "hello sandbox"), &viewed, &sink, &quick())
        .map_err(|e| e.to_string())?;
    ensure!(bytes(&out) == b"xobdnas olleh", "output {:?}", String::from_utf8_lossy(bytes(&out)));
    ensure!(out.extension == "bin" && out.width == Some(7) && out.notes == ["reversed"], "meta {out:?}");
    ensure!(*sink.progress.lock().unwrap() == [10, 50], "progress {:?}", sink.progress.lock().unwrap());
    let previews = sink.previews.lock().unwrap().clone();
    ensure!(previews == ["rgba 2x2 16", "waveform [1, 2, 3]", "page 595x842 3"], "previews {previews:?}");
    ensure!(*sink.logs.lock().unwrap() == ["echo log line"], "logs {:?}", sink.logs.lock().unwrap());
    // Without `__preview_px` nobody looks: the worker sends no previews of any kind.
    let headless = Recorder::default();
    run(&pool, "t-echo", &input(f, "hello sandbox"), &headless, quick()).map_err(|e| e.to_string())?;
    ensure!(headless.previews.lock().unwrap().is_empty(), "previews {:?}", headless.previews.lock().unwrap());
    Ok(())
}

fn worker_previews_fit_the_requested_edge(f: &Fixture) -> Result<(), String> {
    use lighter_plugin_sdk::ParamValue;
    use lighter_plugin_sdk::common::reserved::PREVIEW_PX;
    let pool = f.pool(1);
    let preview = |size: &str, edge: Option<f64>| -> Result<(u32, u32, Vec<u8>), String> {
        let config =
            edge.map_or_else(ResolvedConfig::new, |e| ResolvedConfig::new().with(PREVIEW_PX, ParamValue::Number(e)));
        let sink = Recorder::default();
        pool.run(SandboxHost::Worker, "t-preview", &input(f, size), &config, &sink, &quick())
            .map_err(|e| e.to_string())?;
        sink.last_rgba.lock().unwrap().take().ok_or_else(|| format!("no preview for {size} at {edge:?}"))
    };

    // A single-file session asks for 1024 px; a 1500x1000 engine preview is area-averaged to it.
    let (w, h, px) = preview("1500 1000", Some(1024.0))?;
    ensure!((w, h) == (1024, 683), "fitted to {w}x{h}");
    ensure!(px.len() == (w * h * 4) as usize, "pixel bytes {}", px.len());
    ensure!(px.chunks_exact(4).all(|p| p[1] == 64 && p[2] == 0 && p[3] == 255), "averaging changed flat channels");
    let row: Vec<u8> = px[..(w * 4) as usize].chunks_exact(4).map(|p| p[0]).collect();
    ensure!(row.windows(2).all(|pair| pair[0] <= pair[1]), "gradient is not monotonic after scaling");
    ensure!(row[0] <= 1 && row[row.len() - 1] >= 254, "gradient ends {} and {}", row[0], row[row.len() - 1]);

    // Previews within the requested edge arrive untouched.
    ensure!(preview("400 300", Some(512.0))?.0 == 400, "a fitting preview was rescaled");
    // Nobody asked: no preview crosses the pipe.
    let unrequested = preview("300 200", None);
    ensure!(unrequested.is_err(), "unrequested preview {unrequested:?}");
    // Requests beyond the protocol's frame cap are held to 2048 px.
    let (w, h, _) = preview("2500 100", Some(4096.0))?;
    ensure!((w, h) == (2048, 82), "oversized request {w}x{h}");
    Ok(())
}

fn pool_survives_panicking_sinks(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let buggy = Recorder { panic_on_progress: true, ..Recorder::default() };
    let start = Instant::now();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&pool, "t-sleep", &input(f, "30000 progress"), &buggy, quick())
    }));
    ensure!(caught.is_err(), "the sink's panic did not propagate: {caught:?}");
    ensure!(start.elapsed() < Duration::from_secs(10), "unwinding took {:?}", start.elapsed());
    let pid = buggy.logged_pid().ok_or("worker did not log its pid")?;
    ensure!(wait_dead(pid, Duration::from_secs(3)), "worker {pid} outlived the panicking job");
    // The only slot was released: a leaked one would block this run until the cancel deadline.
    let sink = Recorder::cancelling_after(Duration::from_secs(20));
    let next = run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| format!("after the panic: {e}"))?;
    ensure!(pid_of(&next)? != pid, "the panicked job's worker was reused");

    // The same for a tool whose line callback panics: the tool is killed, nothing hangs.
    let locator = f.locator();
    let on_line = |line: &str| panic!("callback exploded on {line:?}");
    let start = Instant::now();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_tool(&locator, &probe(&["lines", "2000"]), &Recorder::default(), Some(&on_line))
    }));
    ensure!(caught.is_err(), "the callback's panic did not propagate");
    ensure!(start.elapsed() < Duration::from_secs(10), "tool unwinding took {:?}", start.elapsed());
    Ok(())
}

fn worker_roundtrip_large_file(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let path = f.scratch.path().join("large.bin");
    let data: Vec<u8> = (0..3 * MIB as usize + 17).map(|i| (i * 7 % 256) as u8).collect();
    fs::write(&path, &data).map_err(|e| e.to_string())?;
    let source = InputSource::from_path(&path, f.scratch.path()).map_err(|e| e.to_string())?;
    let out = run(&pool, "t-echo", &source, &Recorder::default(), quick()).map_err(|e| e.to_string())?;
    let mut expected = data;
    expected.reverse();
    ensure!(bytes(&out) == expected.as_slice(), "large output differs ({} bytes)", bytes(&out).len());
    Ok(())
}

fn worker_large_output(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let out = run(&pool, "t-big", &input(f, "5"), &Recorder::default(), quick()).map_err(|e| e.to_string())?;
    let data = bytes(&out);
    ensure!(data.len() == 5 * MIB as usize + 3, "len {}", data.len());
    ensure!(data.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8), "content differs");
    let tight = SandboxLimits { memory_bytes: 4 * MIB, ..quick() };
    expect_limit(run(&pool, "t-big", &input(f, "5"), &Recorder::default(), tight), "memory limit")
}

fn worker_engine_stdout_does_not_corrupt_frames(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let out = run(&pool, "t-print", &input(f, ""), &Recorder::default(), quick()).map_err(|e| e.to_string())?;
    ensure!(bytes(&out) == b"printed", "output {:?}", bytes(&out));
    let again = run(&pool, "t-echo", &input(f, "ok"), &Recorder::default(), quick()).map_err(|e| e.to_string())?;
    ensure!(bytes(&again) == b"ko", "follow-up job broken");
    Ok(())
}

fn worker_gpl_host(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let gpl = pool
        .run(SandboxHost::WorkerGpl, "t-pid", &input(f, ""), &ResolvedConfig::new(), &sink, &quick())
        .map_err(|e| e.to_string())?;
    let plain = run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?;
    ensure!(pid_of(&gpl)? != pid_of(&plain)?, "GPL and plain workers must be separate processes");
    let wrong = pool.run(SandboxHost::InProcess, "t-pid", &input(f, ""), &ResolvedConfig::new(), &sink, &quick());
    ensure!(matches!(wrong, Err(CodecError::Other(_))), "in-process host accepted: {wrong:?}");
    Ok(())
}

fn pool_reuses_workers(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(2);
    let sink = Recorder::default();
    let first = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    let second = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    ensure!(first == second, "expected reuse, got {first} then {second}");
    // Idle workers exit after 2 s; the pool notices and starts a new one.
    thread::sleep(Duration::from_millis(2600));
    let third = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    ensure!(third != first, "an exited worker was reused");
    ensure!(wait_dead(first, Duration::from_secs(2)), "idle worker {first} did not exit");
    Ok(())
}

fn workers_are_sized_for_the_job_thread_budget(f: &Fixture) -> Result<(), String> {
    use lighter_plugin_sdk::ParamValue;
    use lighter_plugin_sdk::common::reserved::THREADS;
    let pool = f.pool(1);
    let report = |threads: f64| -> Result<(u32, String), String> {
        let config = ResolvedConfig::new().with(THREADS, ParamValue::Number(threads));
        let out = pool
            .run(SandboxHost::Worker, "t-env", &input(f, ""), &config, &Recorder::default(), &quick())
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(bytes(&out)).into_owned();
        let (pid, rest) = text.split_once(' ').ok_or_else(|| format!("report {text:?}"))?;
        Ok((pid.parse().map_err(|_| format!("report {text:?}"))?, rest.to_owned()))
    };
    let (three, env3) = report(3.0)?;
    ensure!(env3 == "3 3 3", "a 3-thread job's worker: BINARYEN_CORES, RAYON_NUM_THREADS, pool = {env3}");
    let (again, _) = report(3.0)?;
    ensure!(again == three, "a worker sized for the same budget is reused");
    // The only slot is taken by the idle 3-thread worker: it makes room for a 1-thread one.
    let (one, env1) = report(1.0)?;
    ensure!(env1 == "1 1 1", "a 1-thread job's worker: {env1}");
    ensure!(one != three, "a worker sized for 3 threads ran a 1-thread job");
    ensure!(wait_dead(three, Duration::from_secs(3)), "the retired worker {three} still runs");
    Ok(())
}

fn pool_recycles_after_error(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let before = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    let error = run(&pool, "t-error", &input(f, ""), &sink, quick());
    ensure!(error == Err(CodecError::Corrupt("bad header".into())), "error {error:?}");
    let after = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    ensure!(before != after, "worker {before} was reused after an error");
    ensure!(wait_dead(before, Duration::from_secs(3)), "failed worker {before} still running");
    Ok(())
}

fn pool_keeps_workers_that_find_nothing_to_gain(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let first = match run(&pool, "t-optimal", &input(f, ""), &sink, quick()) {
        Err(CodecError::AlreadyOptimal(message)) => {
            message.strip_prefix("pid=").and_then(|p| p.parse::<u32>().ok()).ok_or(format!("message {message:?}"))?
        }
        other => return Err(format!("expected AlreadyOptimal, got {other:?}")),
    };
    // Nothing to gain is an answer, not a failure: the same worker takes the next files.
    let again = match run(&pool, "t-optimal", &input(f, ""), &sink, quick()) {
        Err(CodecError::AlreadyOptimal(message)) => message,
        other => return Err(format!("second run: {other:?}")),
    };
    ensure!(again == format!("pid={first}"), "a worker that found nothing to gain was replaced: {again}");
    let next = pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?;
    ensure!(next == first, "worker {first} was replaced by {next} after an AlreadyOptimal answer");
    Ok(())
}

fn pool_recycles_after_max_jobs(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let mut pids = Vec::new();
    for _ in 0..33 {
        pids.push(pid_of(&run(&pool, "t-pid", &input(f, ""), &sink, quick()).map_err(|e| e.to_string())?)?);
    }
    ensure!(pids[..32].iter().all(|&p| p == pids[0]), "first 32 jobs used several workers: {pids:?}");
    ensure!(pids[32] != pids[0], "job 33 reused a worker that served 32 jobs");
    Ok(())
}

fn pool_bounds_concurrency(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(2);
    let pids = Mutex::new(BTreeSet::new());
    let errors = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let sink = Recorder::default();
                match run(&pool, "t-sleep", &input(f, "150"), &sink, quick()) {
                    Ok(_) => {
                        pids.lock().unwrap().insert(sink.logged_pid().unwrap_or(0));
                    }
                    Err(e) => errors.lock().unwrap().push(e.to_string()),
                }
            });
        }
    });
    let errors = errors.into_inner().unwrap();
    ensure!(errors.is_empty(), "errors: {errors:?}");
    let pids = pids.into_inner().unwrap();
    ensure!(!pids.is_empty() && pids.len() <= 2 && !pids.contains(&0), "workers used: {pids:?}");
    Ok(())
}

fn cancellation_kills_worker(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::cancelling_after(Duration::from_millis(500));
    let start = Instant::now();
    let result = run(&pool, "t-sleep", &input(f, "30000"), &sink, quick());
    ensure!(result == Err(CodecError::Cancelled), "result {result:?}");
    ensure!(start.elapsed() < Duration::from_secs(5), "cancellation took {:?}", start.elapsed());
    let pid = sink.logged_pid().ok_or("worker did not log its pid")?;
    ensure!(wait_dead(pid, Duration::from_secs(3)), "cancelled worker {pid} still running");
    let already = Recorder::default();
    already.cancelled.store(true, Ordering::Relaxed);
    ensure!(
        run(&pool, "t-pid", &input(f, ""), &already, quick()) == Err(CodecError::Cancelled),
        "pre-cancelled job ran"
    );
    Ok(())
}

fn pause_suspends_worker_in_place_and_resumes(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let limits = SandboxLimits {
        wall_timeout: Some(Duration::from_millis(1400)),
        stall_timeout: Duration::from_millis(600),
        ..quick()
    };
    let inp = input(f, "18 steps");
    thread::scope(|scope| {
        let job = scope.spawn(|| run(&pool, "t-sleep", &inp, &sink, limits));
        let start = Instant::now();
        while (sink.logged_pid().is_none() || sink.progress.lock().unwrap().len() < 2)
            && start.elapsed() < Duration::from_secs(5)
        {
            thread::sleep(Duration::from_millis(15));
        }
        ensure!(sink.logged_pid().is_some(), "worker did not start");
        sink.pause();
        thread::sleep(Duration::from_millis(150));
        let frozen = sink.progress.lock().unwrap().len();
        thread::sleep(Duration::from_millis(1100));
        ensure!(!job.is_finished(), "paused worker finished or timed out early");
        ensure!(
            sink.progress.lock().unwrap().len() == frozen,
            "worker kept emitting progress while suspended ({} -> {frozen})",
            sink.progress.lock().unwrap().len()
        );
        sink.resume();
        let out = job.join().unwrap().map_err(|e| e.to_string())?;
        ensure!(bytes(&out) == b"slept", "output {:?}", bytes(&out));
        ensure!(sink.progress.lock().unwrap().len() > frozen, "worker did not resume from paused state");
        Ok::<(), String>(())
    })
}

fn cancel_while_paused_kills_worker(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let inp = input(f, "20000 progress");
    thread::scope(|scope| {
        let job = scope.spawn(|| run(&pool, "t-sleep", &inp, &sink, quick()));
        let start = Instant::now();
        let pid = loop {
            if let Some(pid) = sink.logged_pid() {
                break pid;
            }
            ensure!(start.elapsed() < Duration::from_secs(5), "worker did not log its pid");
            thread::sleep(Duration::from_millis(15));
        };
        sink.pause();
        thread::sleep(Duration::from_millis(150));
        ensure!(process_alive(pid), "suspended worker {pid} died unexpectedly");
        sink.cancelled.store(true, Ordering::Release);
        let cancel_start = Instant::now();
        let res = job.join().unwrap();
        ensure!(res == Err(CodecError::Cancelled), "expected Cancelled, got {res:?}");
        ensure!(
            cancel_start.elapsed() < Duration::from_secs(5),
            "cancel while paused took {:?}",
            cancel_start.elapsed()
        );
        ensure!(wait_dead(pid, Duration::from_secs(3)), "worker {pid} survived cancel while paused");
        Ok(())
    })
}

fn memory_cap_is_limit_exceeded(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let limits = SandboxLimits { memory_bytes: 512 * MIB, ..quick() };
    let start = Instant::now();
    expect_limit(run(&pool, "t-alloc", &input(f, "4096"), &sink, limits), "512 MiB")?;
    ensure!(start.elapsed() < Duration::from_secs(20), "memory kill took {:?}", start.elapsed());
    if let Some(pid) = sink.logged_pid() {
        ensure!(wait_dead(pid, Duration::from_secs(3)), "worker {pid} survived its memory limit");
    }
    // Within the cap the same codec succeeds.
    let ok = run(&pool, "t-alloc", &input(f, "128"), &Recorder::default(), limits).map_err(|e| e.to_string())?;
    ensure!(bytes(&ok) == b"2", "alloc output {:?}", bytes(&ok));
    Ok(())
}

fn input_larger_than_memory_cap(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let limits = SandboxLimits { memory_bytes: 8, ..quick() };
    expect_limit(run(&pool, "t-echo", &input(f, "more than eight bytes"), &Recorder::default(), limits), "memory limit")
}

fn lockdown_blocks_escapes(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let secret = f.scratch.path().join("secret.txt");
    fs::write(&secret, b"secret").map_err(|e| e.to_string())?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let text = format!("{}\n{}\n{addr}", secret.display(), f.scratch.path().display());
    let out = run(&pool, "t-escape", &input(f, &text), &Recorder::default(), quick()).map_err(|e| e.to_string())?;
    let report = String::from_utf8_lossy(bytes(&out)).into_owned();
    ensure!(report == "open=denied create=denied spawn=denied socket=denied", "escape report: {report}");
    ensure!(!f.scratch.path().join("escaped.txt").exists(), "worker created a file");
    // The same checks succeed outside the sandbox, so the denials come from the sandbox.
    let control = escape_attempts(&text);
    let _ = fs::remove_file(f.scratch.path().join("escaped.txt"));
    ensure!(control.starts_with("open=allowed create=allowed spawn=allowed"), "unsandboxed control: {control}");
    Ok(())
}

fn wall_timeout_fires(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let limits =
        SandboxLimits { wall_timeout: Some(Duration::from_secs(1)), stall_timeout: Duration::from_secs(60), ..quick() };
    let start = Instant::now();
    expect_limit(run(&pool, "t-sleep", &input(f, "20000 progress"), &Recorder::default(), limits), "within 1 s")?;
    ensure!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
    Ok(())
}

fn stall_timeout_fires(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let limits = SandboxLimits { wall_timeout: None, stall_timeout: Duration::from_secs(1), ..quick() };
    expect_limit(run(&pool, "t-sleep", &input(f, "20000"), &Recorder::default(), limits), "no progress for 1 s")?;
    // Progress keeps a long job alive.
    let out =
        run(&pool, "t-sleep", &input(f, "2500 progress"), &Recorder::default(), limits).map_err(|e| e.to_string())?;
    ensure!(bytes(&out) == b"slept", "output {:?}", bytes(&out));
    Ok(())
}

fn codec_errors_and_panics(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    match run(&pool, "t-panic", &input(f, ""), &sink, quick()) {
        Err(CodecError::Other(m)) if m.contains("engine exploded") && m.contains("t-panic") => {}
        other => return Err(format!("panic: {other:?}")),
    }
    match run(&pool, "t-unknown", &input(f, ""), &sink, quick()) {
        Err(CodecError::EngineUnavailable(m)) if m.contains("t-unknown") => {}
        other => return Err(format!("unknown codec: {other:?}")),
    }
    match run(&pool, "t-badext", &input(f, ""), &sink, quick()) {
        Err(CodecError::Other(m)) if m.contains("invalid result") => {}
        other => return Err(format!("bad extension: {other:?}")),
    }
    Ok(())
}

fn missing_worker_is_engine_unavailable(f: &Fixture) -> Result<(), String> {
    let empty = tempfile::tempdir().map_err(|e| e.to_string())?;
    let locator = ToolLocator::with_root(f.tools.path().to_path_buf()).with_worker_dir(empty.path().to_path_buf());
    let pool = WorkerPool::new(Arc::new(locator), 1);
    match run(&pool, "t-pid", &input(f, ""), &Recorder::default(), quick()) {
        Err(CodecError::EngineUnavailable(m)) if m.contains("lighter-worker") && m.contains("reinstall") => Ok(()),
        other => Err(format!("{other:?}")),
    }
}

fn misbehaving_workers(f: &Fixture) -> Result<(), String> {
    let cases: [(&str, &str); 5] = [
        ("garbage", "invalid greeting"),
        ("bad-version", "speaks worker protocol 999"),
        ("crash-startup", "startup failure: missing engine data"),
        ("huge-output", "does not fit"),
        ("lying-output", "more output than announced"),
    ];
    for (mode, needle) in cases {
        let dir = worker_copy(&f.exe, Some(mode));
        let pool = WorkerPool::new(
            Arc::new(ToolLocator::with_root(f.tools.path().to_path_buf()).with_worker_dir(dir.path().to_path_buf())),
            1,
        );
        match run(&pool, "t-pid", &input(f, ""), &Recorder::default(), quick()) {
            Err(CodecError::Other(m) | CodecError::LimitExceeded(m)) if m.contains(needle) => {}
            other => return Err(format!("{mode}: {other:?}")),
        }
        drop(pool);
    }
    let dir = worker_copy(&f.exe, Some("hang"));
    let pool = WorkerPool::new(
        Arc::new(ToolLocator::with_root(f.tools.path().to_path_buf()).with_worker_dir(dir.path().to_path_buf())),
        1,
    );
    let start = Instant::now();
    let result = run(&pool, "t-pid", &input(f, ""), &Recorder::cancelling_after(Duration::from_millis(300)), quick());
    ensure!(result == Err(CodecError::Cancelled), "hanging startup: {result:?}");
    ensure!(start.elapsed() < Duration::from_secs(5), "cancel during startup took {:?}", start.elapsed());
    drop(pool);
    thread::sleep(Duration::from_millis(200));
    Ok(())
}

fn shutdown_stops_busy_workers(f: &Fixture) -> Result<(), String> {
    let pool = f.pool(1);
    let sink = Recorder::default();
    let result = thread::scope(|scope| {
        let job = scope.spawn(|| run(&pool, "t-sleep", &input(f, "30000"), &sink, quick()));
        thread::sleep(Duration::from_millis(700));
        pool.shutdown();
        job.join().unwrap()
    });
    ensure!(result == Err(CodecError::Cancelled), "busy job: {result:?}");
    let pid = sink.logged_pid().ok_or("worker did not log its pid")?;
    ensure!(wait_dead(pid, Duration::from_secs(3)), "worker {pid} survived shutdown");
    let after = run(&pool, "t-pid", &input(f, ""), &Recorder::default(), quick());
    ensure!(after == Err(CodecError::Cancelled), "run after shutdown: {after:?}");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Direct worker protocol tests (no pool)

/// A worker started by hand, as a user or another program might, with only the protections it
/// applies to itself.
struct DirectWorker {
    process: direct::Process,
    stdin: Option<fs::File>,
    stdout: FrameReader<fs::File>,
}

impl DirectWorker {
    fn start(f: &Fixture, args: &[&str]) -> Result<(Self, Ready), String> {
        let exe = f.workers.path().join(format!("lighter-worker{EXE}"));
        let (process, stdin, stdout) = direct::spawn(&exe, args).map_err(|e| e.to_string())?;
        let mut worker = Self { process, stdin: Some(stdin), stdout: FrameReader::new(stdout) };
        let ready = match worker.stdout.next_worker() {
            Ok(Some(WorkerMessage::Ready(ready))) => ready,
            other => return Err(format!("expected Ready, got {other:?}")),
        };
        Ok((worker, ready))
    }

    fn send_job(&mut self, codec: &str, data: &[u8]) -> Result<(), String> {
        let stdin = self.stdin.as_mut().ok_or("stdin closed")?;
        write_request(stdin, &Request::new(codec, "x.bin", data.len() as u64, &ResolvedConfig::new()))
            .and_then(|()| write_chunks(stdin, FrameKind::InputChunk, data))
            .and_then(|()| write_frame(stdin, FrameKind::InputEnd, &[]))
            .and_then(|()| stdin.flush())
            .map_err(|e| e.to_string())
    }

    /// Reads frames until OutputEnd or Error; returns the output bytes.
    fn finish_job(&mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            match self.stdout.next_worker().map_err(|e| e.to_string())? {
                Some(WorkerMessage::OutputChunk(chunk)) => out.extend_from_slice(chunk),
                Some(WorkerMessage::OutputEnd) => return Ok(out),
                Some(WorkerMessage::Error(e)) => return Err(format!("worker error: {e}")),
                Some(_) => {}
                None => return Err("worker closed its output".into()),
            }
        }
    }

    /// Exit code, or `None` (after killing it) when the worker is still running at the deadline.
    fn wait_exit(&mut self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(code) = self.process.try_wait() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                self.process.kill();
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Starting a worker outside the pool. On Windows Win32k is disabled at creation, as Lighter
/// does, because DLLs injected into every process (font renderers, overlays) load USER32 before
/// `main`, after which a process can no longer disable Win32k itself.
#[cfg(unix)]
mod direct {
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::process::{Child, Command, Stdio};

    pub struct Process(Child);

    impl Process {
        pub fn try_wait(&mut self) -> Option<i32> {
            self.0.try_wait().ok().flatten().map(|status| status.code().unwrap_or(-1))
        }

        pub fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub fn spawn(exe: &Path, args: &[&str]) -> io::Result<(Process, File, File)> {
        let mut child =
            Command::new(exe).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let stdin = File::from(OwnedFd::from(child.stdin.take().expect("piped stdin")));
        let stdout = File::from(OwnedFd::from(child.stdout.take().expect("piped stdout")));
        Ok((Process(child), stdin, stdout))
    }
}

#[cfg(windows)]
mod direct {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::mem::{size_of, size_of_val, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetExitCodeProcess, InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    const WIN32K_SYSTEM_CALL_DISABLE: u64 = 1 << 28;

    pub struct Process(OwnedHandle);

    impl Process {
        pub fn try_wait(&mut self) -> Option<i32> {
            let mut code = 0u32;
            // SAFETY: a live process handle and a valid out-pointer.
            unsafe {
                (WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_OBJECT_0
                    && GetExitCodeProcess(self.0.as_raw_handle(), &mut code) != 0)
                    .then_some(code as i32)
            }
        }

        pub fn kill(&mut self) {
            // SAFETY: a live process handle.
            unsafe {
                TerminateProcess(self.0.as_raw_handle(), 1);
                WaitForSingleObject(self.0.as_raw_handle(), 5000);
            }
        }
    }

    fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
        // SAFETY: valid out-pointers; the handles are owned right after.
        unsafe {
            if CreatePipe(&mut read, &mut write, null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)))
        }
    }

    pub fn spawn(exe: &Path, args: &[&str]) -> io::Result<(Process, File, File)> {
        let (stdin_read, stdin_write) = pipe()?;
        let (stdout_read, stdout_write) = pipe()?;
        let (stderr_read, stderr_write) = pipe()?;
        // Nobody reads stderr here; closing our end lets the worker's diagnostics fail silently.
        drop(stderr_read);
        let handles = [stdin_read.as_raw_handle(), stdout_write.as_raw_handle(), stderr_write.as_raw_handle()];
        let mitigations = WIN32K_SYSTEM_CALL_DISABLE;
        let mut command_line: Vec<u16> =
            OsStr::new(&format!("\"{}\" {}", exe.display(), args.join(" "))).encode_wide().chain([0]).collect();
        // SAFETY: standard STARTUPINFOEXW setup; every pointer outlives CreateProcessW.
        unsafe {
            for handle in handles {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
            let mut size = 0usize;
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let list = buffer.as_mut_ptr().cast();
            InitializeProcThreadAttributeList(list, 2, 0, &mut size);
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                null_mut(),
                null(),
            );
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY as usize,
                (&raw const mitigations).cast(),
                8,
                null_mut(),
                null(),
            );
            let mut startup: STARTUPINFOEXW = zeroed();
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = handles[0];
            startup.StartupInfo.hStdOutput = handles[1];
            startup.StartupInfo.hStdError = handles[2];
            startup.lpAttributeList = list;
            let mut info: PROCESS_INFORMATION = zeroed();
            let created = CreateProcessW(
                null(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut info,
            );
            let error = io::Error::last_os_error();
            DeleteProcThreadAttributeList(list);
            if created == 0 {
                return Err(error);
            }
            drop(OwnedHandle::from_raw_handle(info.hThread));
            Ok((Process(OwnedHandle::from_raw_handle(info.hProcess)), File::from(stdin_write), File::from(stdout_read)))
        }
    }
}

fn worker_exits_on_eof_idle_and_max_jobs(f: &Fixture) -> Result<(), String> {
    let (mut worker, ready) = DirectWorker::start(f, &[])?;
    ensure!(ready.protocol == PROTOCOL_VERSION, "protocol {}", ready.protocol);
    ensure!(!ready.sandbox.is_empty(), "no sandbox measures reported");
    println!("    sandbox: {}", ready.sandbox.join(", "));
    worker.stdin = None;
    let status = worker.wait_exit(Duration::from_secs(3)).ok_or("worker ignored end of input")?;
    ensure!(status == 0, "EOF exit status {status}");

    let (mut worker, _) = DirectWorker::start(f, &[])?;
    let start = Instant::now();
    let status = worker.wait_exit(Duration::from_secs(5)).ok_or("idle worker did not exit")?;
    ensure!(
        status == 0 && start.elapsed() >= Duration::from_millis(1900),
        "idle exit after {:?}: {status}",
        start.elapsed()
    );

    let (mut worker, _) = DirectWorker::start(f, &["--max-jobs", "2"])?;
    for _ in 0..2 {
        worker.send_job("t-echo", b"abc")?;
        ensure!(worker.finish_job()? == b"cba", "echo output");
    }
    let status = worker.wait_exit(Duration::from_secs(3)).ok_or("worker kept running after --max-jobs")?;
    ensure!(status == 0, "max-jobs exit status {status}");

    let (process, _stdin, _stdout) =
        direct::spawn(&f.workers.path().join(format!("lighter-worker{EXE}")), &["--bogus"])
            .map_err(|e| e.to_string())?;
    let mut worker = DirectWorker { process, stdin: None, stdout: FrameReader::new(_stdout) };
    let status = worker.wait_exit(Duration::from_secs(3)).ok_or("usage error did not exit")?;
    ensure!(status == 2, "usage error exit {status}");
    Ok(())
}

fn worker_rejects_bad_requests(f: &Fixture) -> Result<(), String> {
    // Input frames without a request.
    let (mut worker, _) = DirectWorker::start(f, &[])?;
    let stdin = worker.stdin.as_mut().ok_or("stdin")?;
    write_frame(stdin, FrameKind::InputChunk, &[b"x"]).and_then(|()| stdin.flush()).map_err(|e| e.to_string())?;
    match worker.stdout.next_worker() {
        Ok(Some(WorkerMessage::Error(CodecError::Other(m)))) if m.contains("invalid request") => {}
        other => return Err(format!("chunk without request: {other:?}")),
    }
    let status = worker.wait_exit(Duration::from_secs(3)).ok_or("worker kept running")?;
    ensure!(status == 4, "protocol error exit {status}");

    // More input than announced.
    let (mut worker, _) = DirectWorker::start(f, &[])?;
    let stdin = worker.stdin.as_mut().ok_or("stdin")?;
    write_request(stdin, &Request::new("t-echo", "x", 2, &ResolvedConfig::new()))
        .and_then(|()| write_frame(stdin, FrameKind::InputChunk, &[b"four"]))
        .and_then(|()| stdin.flush())
        .map_err(|e| e.to_string())?;
    match worker.stdout.next_worker() {
        Ok(Some(WorkerMessage::Error(_))) => {}
        other => return Err(format!("overlong input: {other:?}")),
    }
    ensure!(worker.wait_exit(Duration::from_secs(3)).is_some(), "worker kept running");

    // Raw garbage.
    let (mut worker, _) = DirectWorker::start(f, &[])?;
    let stdin = worker.stdin.as_mut().ok_or("stdin")?;
    stdin.write_all(&[0xff; 64]).and_then(|()| stdin.flush()).map_err(|e| e.to_string())?;
    ensure!(matches!(worker.stdout.next_worker(), Ok(Some(WorkerMessage::Error(_)))), "garbage was accepted");
    ensure!(worker.wait_exit(Duration::from_secs(3)).is_some(), "worker kept running");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// run_tool tests

fn probe(args: &[&str]) -> ToolInvocation {
    let mut invocation = ToolInvocation::new("probe-tool");
    invocation.args = args.iter().map(Into::into).collect();
    invocation.stall_timeout = Duration::from_secs(30);
    invocation.total_timeout = Some(Duration::from_secs(60));
    invocation.memory_limit = Some(512 * MIB);
    invocation
}

fn tool_streams_lines_and_feeds_stdin(f: &Fixture) -> Result<(), String> {
    let locator = f.locator();
    let sink = Recorder::default();
    let on_line = |line: &str| sink.lines.lock().unwrap().push(line.to_owned());
    let out = run_tool(&locator, &probe(&["lines", "5"]), &sink, Some(&on_line)).map_err(|e| e.to_string())?;
    ensure!(out.exit_code == 0, "exit {}", out.exit_code);
    let lines = sink.lines.lock().unwrap().clone();
    let expected: Vec<String> =
        (0..5).map(|i| format!("line {i}")).chain(std::iter::once("tail without newline".into())).collect();
    ensure!(lines == expected, "lines {lines:?}");

    let data: Vec<u8> = (0..3 * MIB as usize).map(|i| (i % 253) as u8).collect();
    let mut invocation = probe(&["echo-stdin"]);
    invocation.stdin = Some(data.clone());
    let out = run_tool(&locator, &invocation, &Recorder::default(), None).map_err(|e| e.to_string())?;
    ensure!(out.stdout == data, "stdin echo returned {} bytes", out.stdout.len());
    Ok(())
}

fn tool_exit_codes_and_stderr(f: &Fixture) -> Result<(), String> {
    let locator = f.locator();
    let out = run_tool(&locator, &probe(&["exit", "9"]), &Recorder::default(), None).map_err(|e| e.to_string())?;
    ensure!(out.exit_code == 9, "exit {}", out.exit_code);
    let out = run_tool(&locator, &probe(&["stderr"]), &Recorder::default(), None).map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.exit_code == 3 && stderr.contains("diagnostic line 1999"), "stderr tail missing");
    Ok(())
}

fn tool_timeouts_and_cancel(f: &Fixture) -> Result<(), String> {
    let locator = f.locator();
    let mut invocation = probe(&["sleep", "20000"]);
    invocation.total_timeout = Some(Duration::from_secs(1));
    let start = Instant::now();
    match run_tool(&locator, &invocation, &Recorder::default(), None) {
        Err(CodecError::LimitExceeded(m)) if m.contains("within 1 s") => {}
        other => return Err(format!("total timeout: {other:?}")),
    }
    ensure!(start.elapsed() < Duration::from_secs(5), "total timeout took {:?}", start.elapsed());

    let mut invocation = probe(&["sleep", "20000"]);
    invocation.stall_timeout = Duration::from_secs(1);
    match run_tool(&locator, &invocation, &Recorder::default(), None) {
        Err(CodecError::LimitExceeded(m)) if m.contains("no progress for 1 s") => {}
        other => return Err(format!("stall timeout: {other:?}")),
    }

    let start = Instant::now();
    let result =
        run_tool(&locator, &probe(&["sleep", "20000"]), &Recorder::cancelling_after(Duration::from_millis(300)), None);
    ensure!(matches!(result, Err(CodecError::Cancelled)), "cancel: {result:?}");
    ensure!(start.elapsed() < Duration::from_secs(5), "cancel took {:?}", start.elapsed());

    // Cancelled while the tool prints its last line and exits: the run still ends `Cancelled`
    // (the `HostServices::run_tool` contract), however quickly the tool finished.
    let sink = Recorder::default();
    let cancel = |_: &str| sink.cancelled.store(true, Ordering::Relaxed);
    let result = run_tool(&locator, &probe(&["lines", "1"]), &sink, Some(&cancel));
    ensure!(matches!(result, Err(CodecError::Cancelled)), "cancelled at the end: {result:?}");
    Ok(())
}

fn tool_memory_cap(f: &Fixture) -> Result<(), String> {
    let locator = f.locator();
    let result = run_tool(&locator, &probe(&["alloc", "4096"]), &Recorder::default(), None);
    match result {
        Err(CodecError::LimitExceeded(m)) if m.contains("512 MiB") => Ok(()),
        // Linux reports allocation failure through the tool's own exit (RLIMIT_AS).
        Ok(out) if cfg!(unix) && out.exit_code != 0 && !String::from_utf8_lossy(&out.stdout).contains("allocated") => {
            Ok(())
        }
        other => Err(format!("{other:?}")),
    }
}

/// Without a filter for them, x32 syscall numbers would bypass every seccomp deny rule.
fn tool_x32_syscalls_are_denied(f: &Fixture) -> Result<(), String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        println!("    x32 is an x86-64 Linux ABI; skipped");
        return Ok(());
    }
    let out = run_tool(&f.locator(), &probe(&["x32"]), &Recorder::default(), None).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    ensure!(text.trim() == format!("x32=errno {}", libc_eperm()), "sandboxed: {text}");
    // Unsandboxed, the kernel itself answers (ENOSYS without x32 support), never EPERM.
    println!("    unsandboxed: x32={}", x32_getpid());
    ensure!(x32_getpid() != format!("errno {}", libc_eperm()), "the control run was already denied");
    Ok(())
}

#[cfg(unix)]
fn libc_eperm() -> i32 {
    libc::EPERM
}

#[cfg(not(unix))]
fn libc_eperm() -> i32 {
    1
}

fn tool_cannot_spawn_processes(f: &Fixture) -> Result<(), String> {
    let out = run_tool(&f.locator(), &probe(&["spawn"]), &Recorder::default(), None).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    ensure!(text.trim() == "spawn=denied", "spawn: {text}");
    Ok(())
}

fn tool_filesystem_confinement(f: &Fixture) -> Result<(), String> {
    let inside = tempfile::tempdir().map_err(|e| e.to_string())?;
    let outside = tempfile::tempdir().map_err(|e| e.to_string())?;
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, b"secret").map_err(|e| e.to_string())?;
    let allowed = inside.path().join("input.txt");
    fs::write(&allowed, b"input").map_err(|e| e.to_string())?;
    let run_probe = |args: &[&str]| -> Result<String, String> {
        let mut invocation = probe(args);
        invocation.read_paths = vec![allowed.clone()];
        invocation.write_dirs = vec![inside.path().to_path_buf()];
        let out = run_tool(&f.locator(), &invocation, &Recorder::default(), None).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let s = |p: &Path| p.display().to_string();
    ensure!(run_probe(&["read", &s(&allowed)])? == "read=allowed", "reading an input failed");
    ensure!(run_probe(&["write", &s(&inside.path().join("out.txt"))])? == "write=allowed", "writing scratch failed");
    if cfg!(windows) {
        // Windows tools keep the user's file access (medium integrity) by design; only the job
        // limits apply.
        return Ok(());
    }
    if !landlock_available() {
        println!("    landlock is not enabled in this kernel; filesystem confinement not checked");
        return Ok(());
    }
    ensure!(run_probe(&["read", &s(&secret)])? == "read=denied", "read outside the inputs");
    ensure!(run_probe(&["write", &s(&outside.path().join("x.txt"))])? == "write=denied", "write outside scratch");
    Ok(())
}

/// Asks the kernel for its Landlock ABI version (`LANDLOCK_CREATE_RULESET_VERSION`).
#[cfg(target_os = "linux")]
fn landlock_available() -> bool {
    // SAFETY: a version query passes no pointers the kernel dereferences.
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) > 0 }
}

#[cfg(not(target_os = "linux"))]
fn landlock_available() -> bool {
    true
}

fn tool_missing_is_engine_unavailable(f: &Fixture) -> Result<(), String> {
    match run_tool(&f.locator(), &ToolInvocation::new("ffmpeg"), &Recorder::default(), None) {
        Err(CodecError::EngineUnavailable(m)) if m.contains("ffmpeg") && m.contains("LIGHTER_TOOLS_DIR") => {}
        other => return Err(format!("{other:?}")),
    }
    // Cancellation is checked before anything else, so a cancelled job never reports a failure.
    let cancelled = Recorder::default();
    cancelled.cancelled.store(true, Ordering::Relaxed);
    let result = run_tool(&f.locator(), &ToolInvocation::new("ffmpeg"), &cancelled, None);
    ensure!(matches!(result, Err(CodecError::Cancelled)), "cancelled run of a missing tool: {result:?}");
    Ok(())
}

/// `LIGHTER_TOOLS_DIR` with the bundled FFmpeg and qpdf; tests that need it are skipped without.
fn bundled() -> Option<ToolLocator> {
    let dir = env::var_os("LIGHTER_TOOLS_DIR").map(PathBuf::from)?;
    let locator = ToolLocator::with_root(dir);
    locator.path("ffmpeg").is_some().then_some(locator)
}

/// With `LIGHTER_WORKER_DIR` pointing at a build of the real `lighter-worker`, checks that it
/// locks down with every engine linked in and still compresses.
fn shipped_worker_runs_engines(f: &Fixture) -> Result<(), String> {
    let Some(dir) = env::var_os(lighter_core::tools::WORKER_DIR_ENV) else {
        println!("    {} not set; skipped", lighter_core::tools::WORKER_DIR_ENV);
        return Ok(());
    };
    let locator = ToolLocator::with_root(f.tools.path().to_path_buf()).with_worker_dir(PathBuf::from(dir));
    ensure!(
        locator.worker(SandboxHost::Worker).is_some(),
        "no lighter-worker in {}",
        lighter_core::tools::WORKER_DIR_ENV
    );
    let locator = Arc::new(locator);
    let pool = WorkerPool::new(Arc::clone(&locator), 1);
    let (width, height) = (64u32, 64u32);
    let pixels = width * height * 3;
    let mut bmp = Vec::with_capacity(54 + pixels as usize);
    bmp.extend_from_slice(b"BM");
    for value in [54 + pixels, 0, 54, 40, width, height] {
        bmp.extend_from_slice(&value.to_le_bytes());
    }
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    for value in [0, pixels, 2835, 2835, 0, 0] {
        bmp.extend_from_slice(&value.to_le_bytes());
    }
    bmp.extend((0..pixels).map(|i| ((i / 3) % width * 4) as u8));
    let source = InputSource::from_bytes("gradient.bmp", bmp, f.scratch.path());
    let out = pool
        .run(SandboxHost::Worker, "bmp", &source, &ResolvedConfig::new(), &Recorder::default(), &quick())
        .map_err(|e| e.to_string())?;
    ensure!(!bytes(&out).is_empty() && out.width == Some(width), "output {out:?}");
    println!("    lighter-worker: bmp 64x64 -> {} bytes .{}", bytes(&out).len(), out.extension);
    if locator.worker(SandboxHost::WorkerGpl).is_none() {
        return Ok(());
    }
    // Give the GPL worker its own uncompressed fixture. The first worker can
    // legitimately return a PNG that's already as small as it can get.
    let source = include_bytes!("../../../xtask/fixtures/photo.png");
    let png = InputSource::from_bytes("photo.png", source.to_vec(), f.scratch.path());
    let out = pool
        .run(SandboxHost::WorkerGpl, "png", &png, &ResolvedConfig::new(), &Recorder::default(), &quick())
        .map_err(|e| format!("lighter-worker-gpl: {e}"))?;
    ensure!(bytes(&out).starts_with(b"\x89PNG\r\n\x1a\n") && bytes(&out).len() < source.len(), "GPL output {out:?}");
    println!("    lighter-worker-gpl: png -> {} bytes .{}", bytes(&out).len(), out.extension);
    Ok(())
}

fn bundled_tools_are_located(_: &Fixture) -> Result<(), String> {
    let Some(locator) = bundled() else {
        println!("    LIGHTER_TOOLS_DIR not set; skipped");
        return Ok(());
    };
    for tool in ["ffmpeg", "ffprobe", "qpdf"] {
        let path = locator.path(tool).ok_or(format!("{tool} not found"))?;
        ensure!(path.is_absolute() && path.parent().and_then(Path::file_name).is_some(), "{tool}: {}", path.display());
    }
    Ok(())
}

fn ffmpeg_encodes_with_progress(f: &Fixture) -> Result<(), String> {
    let Some(locator) = bundled() else {
        println!("    LIGHTER_TOOLS_DIR not set; skipped");
        return Ok(());
    };
    let out_dir = tempfile::tempdir_in(f.scratch.path()).map_err(|e| e.to_string())?;
    let output = out_dir.path().join("clip.mp4");
    let mut invocation = ToolInvocation::new("ffmpeg");
    invocation.args = [
        "-hide_banner",
        "-nostdin",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=2:size=160x90:rate=25",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-pix_fmt",
        "yuv420p",
        "-progress",
        "pipe:1",
        "-nostats",
    ]
    .iter()
    .map(Into::into)
    .chain(std::iter::once(output.clone().into_os_string()))
    .collect();
    invocation.write_dirs = vec![out_dir.path().to_path_buf()];
    invocation.progress = ToolProgress::Ffmpeg { total_us: 2_000_000 };
    invocation.total_timeout = Some(Duration::from_secs(120));
    invocation.memory_limit = Some(lighter_core::sandbox::VIDEO_TOOL_MEMORY);
    let sink = Recorder::default();
    let on_line = |line: &str| sink.lines.lock().unwrap().push(line.to_owned());
    let out = run_tool(&locator, &invocation, &sink, Some(&on_line)).map_err(|e| e.to_string())?;
    ensure!(out.exit_code == 0, "ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr));
    let size = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    ensure!(size > 1000, "output is {size} bytes");
    let lines = sink.lines.lock().unwrap().clone();
    ensure!(lines.iter().any(|l| l.starts_with("out_time_us=")), "no progress lines: {lines:?}");
    ensure!(lines.last().map(String::as_str) == Some("progress=end"), "last line {:?}", lines.last());
    let progress = sink.progress.lock().unwrap().clone();
    ensure!(progress.last() == Some(&100), "progress {progress:?}");

    let mut probe = ToolInvocation::new("ffprobe");
    probe.args = ["-v", "error", "-show_entries", "stream=codec_name,width", "-of", "csv=p=0"]
        .iter()
        .map(Into::into)
        .chain(std::iter::once(output.clone().into_os_string()))
        .collect();
    probe.read_paths = vec![output];
    let out = run_tool(&locator, &probe, &Recorder::default(), None).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    ensure!(out.exit_code == 0 && text.trim() == "h264,160", "ffprobe: {text:?}");
    Ok(())
}

/// Hardware tools must keep GPU access inside the sandbox. Each encoder is first tried without
/// the sandbox; one that works there must also work sandboxed with `hardware_access`.
fn ffmpeg_hardware_encoder_keeps_gpu_access(f: &Fixture) -> Result<(), String> {
    let Some(locator) = bundled() else {
        println!("    LIGHTER_TOOLS_DIR not set; skipped");
        return Ok(());
    };
    let ffmpeg = locator.path("ffmpeg").ok_or("ffmpeg not found")?;
    let encoders = ["h264_nvenc", "hevc_nvenc", "h264_qsv", "h264_amf", "h264_vaapi", "h264_videotoolbox"];
    let args = |encoder: &str, output: &Path| -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = [
            "-hide_banner",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=256x144:rate=25",
            "-c:v",
            encoder,
            "-pix_fmt",
            "yuv420p",
        ]
        .iter()
        .map(Into::into)
        .collect();
        if encoder.ends_with("vaapi") {
            // Before the input options (`-f lavfi`).
            args.splice(3..3, ["-vaapi_device".into(), "/dev/dri/renderD128".into()]);
            args.extend(["-vf".into(), "format=nv12,hwupload".into()]);
            args.retain(|a| a != "-pix_fmt" && a != "yuv420p");
        }
        args.push(output.as_os_str().to_owned());
        args
    };
    let out_dir = tempfile::tempdir_in(f.scratch.path()).map_err(|e| e.to_string())?;
    let mut checked = Vec::new();
    for encoder in encoders {
        let control_out = out_dir.path().join(format!("control-{encoder}.mp4"));
        let control = Command::new(&ffmpeg)
            .args(args(encoder, &control_out))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !control {
            continue;
        }
        let output = out_dir.path().join(format!("{encoder}.mp4"));
        let mut invocation = ToolInvocation::new("ffmpeg");
        invocation.args = args(encoder, &output);
        invocation.write_dirs = vec![out_dir.path().to_path_buf()];
        invocation.hardware_access = true;
        invocation.total_timeout = Some(Duration::from_secs(60));
        invocation.memory_limit = Some(lighter_core::sandbox::VIDEO_TOOL_MEMORY);
        let out = run_tool(&locator, &invocation, &Recorder::default(), None).map_err(|e| format!("{encoder}: {e}"))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
        ensure!(out.exit_code == 0, "{encoder} works unsandboxed but failed in the sandbox: {tail:?}");
        let size = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
        ensure!(size > 500, "{encoder} wrote {size} bytes");
        checked.push(encoder);
    }
    if checked.is_empty() {
        println!("    no hardware encoder works on this machine even without the sandbox; skipped");
    } else {
        println!("    sandboxed hardware encoders: {}", checked.join(", "));
    }
    Ok(())
}

fn qpdf_runs(_: &Fixture) -> Result<(), String> {
    let Some(locator) = bundled() else {
        println!("    LIGHTER_TOOLS_DIR not set; skipped");
        return Ok(());
    };
    let mut invocation = ToolInvocation::new("qpdf");
    invocation.args = vec!["--version".into()];
    let out = run_tool(&locator, &invocation, &Recorder::default(), None).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    ensure!(
        out.exit_code == 0 && text.contains("qpdf version"),
        "qpdf: {text:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
