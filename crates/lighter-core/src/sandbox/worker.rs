//! [`worker_main`]: the body of `lighter-worker` and `lighter-worker-gpl`.

use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use lighter_plugin_sdk::{CodecError, InputSource, OutputData, OutputMeta, Preview, ProgressSink};
use lighter_registry::Registry;

use super::{WORKER_IDLE_EXIT, WORKER_MAX_JOBS};
use crate::worker_protocol::{
    CoreMessage, Direction, FrameHeader, FrameKind, FrameReader, MAX_PREVIEW_EDGE, MAX_WAVEFORM_BUCKETS, OutputHeader,
    PROTOCOL_VERSION, ProtocolError, Ready, Request, parse_core, validate_extension, write_chunks, write_error,
    write_frame, write_log, write_output_meta, write_page_aspect, write_preview, write_progress, write_ready,
};

const EXIT_USAGE: u8 = 2;
const EXIT_SANDBOX: u8 = 3;
const EXIT_PROTOCOL: u8 = 4;
/// Log frames one job may send; engines that log per row would otherwise flood the core.
const MAX_LOGS_PER_JOB: u32 = 256;
const OUTPUT_BUFFER: usize = 64 * 1024;

/// Runs the worker side of the protocol on stdin/stdout until stdin closes, the worker has
/// served `--max-jobs` jobs (default [`WORKER_MAX_JOBS`]), it has been idle for
/// [`WORKER_IDLE_EXIT`], or a job failed.
///
/// Before reading anything the worker takes the protocol pipes off its standard handles (so
/// engine output printed to stdout lands on stderr), loads the built-in registry, locks itself
/// down (see [`crate::sandbox`]) and sends a `Ready` frame listing the measures in force.
pub fn worker_main() -> ExitCode {
    let name = executable_name();
    let max_jobs = match parse_args(std::env::args_os().skip(1)) {
        Ok(max_jobs) => max_jobs,
        Err(message) => {
            diagnose(format_args!("{name}: {message}\nusage: {name} [--max-jobs N]"));
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if io::stdin().is_terminal() {
        diagnose(format_args!(
            "{name} compresses files for Lighter inside a sandbox and is started by Lighter itself; there is nothing \
             to do when it is run directly."
        ));
        return ExitCode::from(EXIT_USAGE);
    }
    let (input, output) = match take_protocol_pipes() {
        Ok(pipes) => pipes,
        Err(e) => {
            diagnose(format_args!("{name}: cannot use the standard input and output pipes: {e}"));
            return ExitCode::from(EXIT_PROTOCOL);
        }
    };
    let output = Mutex::new(BufWriter::with_capacity(OUTPUT_BUFFER, output));
    let registry = Registry::builtin();
    // Seed std's hash keys while the system RNG can still be reached by every means.
    drop(std::collections::hash_map::RandomState::new());
    let clock = Arc::new(IdleClock::new());
    if let Err(e) = clock.watch() {
        diagnose(format_args!("{name}: cannot start the idle timer: {e}"));
        return ExitCode::from(EXIT_SANDBOX);
    }

    let sandbox = match lockdown() {
        Ok(sandbox) => sandbox,
        Err(message) => {
            send(&output, |out| write_error(out, &CodecError::Other(message.clone())));
            diagnose(format_args!("{name}: cannot enter the sandbox: {message}"));
            return ExitCode::from(EXIT_SANDBOX);
        }
    };
    if !send(&output, |out| write_ready(out, &Ready { protocol: PROTOCOL_VERSION, pid: std::process::id(), sandbox })) {
        return ExitCode::SUCCESS;
    }

    let mut reader = FrameReader::new(input);
    for _ in 0..max_jobs {
        clock.set_idle();
        let header = match reader.read_header(Direction::ToWorker) {
            Ok(Some(header)) => header,
            Ok(None) => return ExitCode::SUCCESS,
            Err(e) => return protocol_failure(&name, &output, &e),
        };
        clock.set_busy();
        let (request, input) = match read_job(&mut reader, header) {
            Ok(job) => job,
            Err(e) => return protocol_failure(&name, &output, &e),
        };
        if !run_job(&registry, &name, request, input, &output) {
            return ExitCode::SUCCESS;
        }
    }
    ExitCode::SUCCESS
}

/// A line for whoever reads stderr. Unlike `eprintln!` this cannot panic when nobody does.
fn diagnose(message: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "{message}");
}

fn executable_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "lighter-worker".to_owned())
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<u32, String> {
    let mut max_jobs = WORKER_MAX_JOBS;
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or("arguments must be valid Unicode")?.to_owned();
        let value = match arg.split_once('=') {
            Some(("--max-jobs", value)) => value.to_owned(),
            None if arg == "--max-jobs" => {
                args.next().and_then(|v| v.into_string().ok()).ok_or("--max-jobs needs a number")?
            }
            _ => return Err(format!("unknown argument {arg:?}")),
        };
        max_jobs = value
            .parse()
            .ok()
            .filter(|n| (1..=100_000).contains(n))
            .ok_or_else(|| format!("--max-jobs must be a number from 1 to 100000, not {value:?}"))?;
    }
    Ok(max_jobs)
}

fn take_protocol_pipes() -> io::Result<(File, File)> {
    #[cfg(windows)]
    {
        super::windows::take_protocol_pipes()
    }
    #[cfg(unix)]
    {
        super::unix::take_protocol_pipes()
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no worker support on this OS"))
    }
}

fn lockdown() -> Result<Vec<String>, String> {
    #[cfg(windows)]
    {
        super::windows::lockdown_worker()
    }
    #[cfg(target_os = "linux")]
    {
        super::linux::lockdown_worker()
    }
    #[cfg(target_os = "macos")]
    {
        super::macos::lockdown_worker()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err(format!("Lighter has no worker sandbox for {}", std::env::consts::OS))
    }
}

type Output = Mutex<BufWriter<File>>;

fn lock(output: &Output) -> MutexGuard<'_, BufWriter<File>> {
    output.lock().unwrap_or_else(|e| e.into_inner())
}

/// Writes and flushes one message; false when the core is gone.
fn send(output: &Output, write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>) -> bool {
    let mut out = lock(output);
    write(&mut out).and_then(|()| out.flush()).is_ok()
}

fn protocol_failure(name: &str, output: &Output, error: &ProtocolError) -> ExitCode {
    send(output, |out| write_error(out, &CodecError::Other(format!("invalid request: {error}"))));
    diagnose(format_args!("{name}: invalid request from Lighter: {error}"));
    ExitCode::from(EXIT_PROTOCOL)
}

/// Reads a request and exactly the input it announces.
fn read_job(reader: &mut FrameReader<File>, header: FrameHeader) -> Result<(Request, Arc<[u8]>), ProtocolError> {
    if header.kind != FrameKind::Request {
        return Err(ProtocolError::Unexpected(header.kind, "expected a request"));
    }
    let CoreMessage::Request(request) = parse_core(header.kind, reader.read_payload(header)?)? else {
        return Err(ProtocolError::Unexpected(header.kind, "expected a request"));
    };
    let len = usize::try_from(request.len)
        .map_err(|_| ProtocolError::Malformed(FrameKind::Request, format!("input of {} bytes", request.len)))?;
    // Zeroed allocations come straight from the OS for large inputs, so this costs no extra pass.
    // SAFETY: zero is a valid `u8`.
    let mut input: Arc<[u8]> = unsafe { Arc::<[u8]>::new_zeroed_slice(len).assume_init() };
    let buffer = Arc::get_mut(&mut input).ok_or(ProtocolError::Unexpected(FrameKind::InputChunk, "shared buffer"))?;
    let mut filled = 0;
    loop {
        let header = reader.read_header(Direction::ToWorker)?.ok_or(ProtocolError::Truncated)?;
        match header.kind {
            FrameKind::InputChunk => {
                let end = filled + header.len;
                if end > len {
                    return Err(ProtocolError::Unexpected(header.kind, "more input than announced"));
                }
                reader.read_payload_into(header, &mut buffer[filled..end])?;
                filled = end;
            }
            FrameKind::InputEnd => {
                if filled != len {
                    return Err(ProtocolError::Unexpected(header.kind, "less input than announced"));
                }
                return Ok((request, input));
            }
            other => return Err(ProtocolError::Unexpected(other, "while reading input")),
        }
    }
}

/// Runs one job and sends its result. Returns false when the worker must exit: the job failed
/// (engine state may be inconsistent after an error or panic; `AlreadyOptimal` is not a
/// failure) or the core went away.
fn run_job(registry: &Registry, name: &str, request: Request, input: Arc<[u8]>, output: &Output) -> bool {
    let codec_id = request.codec.clone();
    let result = (|| {
        let config = request.resolved_config().map_err(|e| CodecError::Other(format!("invalid request: {e}")))?;
        let sink = FrameSink::new(output, config.preview_long_edge());
        let codec = registry
            .codec_by_id(&request.codec)
            .ok_or_else(|| CodecError::EngineUnavailable(format!("{} is not built into {name}", request.codec)))?;
        // Workers cannot open files, so there is no scratch directory.
        let input = InputSource::from_bytes(request.name, input, PathBuf::new());
        match panic::catch_unwind(AssertUnwindSafe(|| codec.plugin.compress(&input, &config, &sink))) {
            Ok(result) => result,
            Err(payload) => {
                Err(CodecError::Other(format!("the {codec_id} engine crashed: {}", panic_message(payload.as_ref()))))
            }
        }
    })()
    .and_then(|meta| output_bytes(&codec_id, meta));

    match result {
        Ok((meta, bytes)) => send(output, |out| {
            write_output_meta(out, &OutputHeader::from_meta(&meta, bytes.len() as u64))?;
            write_chunks(out, FrameKind::OutputChunk, &bytes)?;
            write_frame(out, FrameKind::OutputEnd, &[])
        }),
        // Finding nothing to gain is an answer, not a failure: the engine is in a clean state and
        // the worker serves the next job instead of being replaced.
        Err(error @ CodecError::AlreadyOptimal(_)) => send(output, |out| write_error(out, &error)),
        Err(error) => {
            send(output, |out| write_error(out, &error));
            false
        }
    }
}

fn output_bytes(codec_id: &str, mut meta: OutputMeta) -> Result<(OutputMeta, Vec<u8>), CodecError> {
    meta.extension.make_ascii_lowercase();
    validate_extension(&meta.extension)
        .map_err(|e| CodecError::Other(format!("the {codec_id} engine returned an invalid result: {e}")))?;
    let bytes = match std::mem::replace(&mut meta.data, OutputData::Bytes(Vec::new())) {
        OutputData::Bytes(bytes) => bytes,
        OutputData::File(path) => {
            let bytes = std::fs::read(&path).map_err(|e| {
                CodecError::Other(format!(
                    "the {codec_id} engine wrote its result to a file, which a sandboxed worker cannot read: {e}"
                ))
            });
            let _ = std::fs::remove_file(&path);
            bytes?
        }
    };
    Ok((meta, bytes))
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message
    } else {
        "unknown panic"
    }
}

/// Exits the process after [`WORKER_IDLE_EXIT`] without a job.
struct IdleClock {
    start: Instant,
    /// Milliseconds since `start` when the worker became idle; `u64::MAX` while busy.
    idle_since_ms: AtomicU64,
}

impl IdleClock {
    fn new() -> Self {
        Self { start: Instant::now(), idle_since_ms: AtomicU64::new(0) }
    }

    fn set_idle(&self) {
        self.idle_since_ms.store(self.now_ms(), Ordering::Release);
    }

    fn set_busy(&self) {
        self.idle_since_ms.store(u64::MAX, Ordering::Release);
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn watch(self: &Arc<Self>) -> io::Result<()> {
        let clock = Arc::clone(self);
        let limit = WORKER_IDLE_EXIT.as_millis() as u64;
        thread::Builder::new().name("idle-exit".into()).spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(100));
                let since = clock.idle_since_ms.load(Ordering::Acquire);
                if since != u64::MAX && clock.now_ms().saturating_sub(since) >= limit {
                    std::process::exit(0);
                }
            }
        })?;
        Ok(())
    }
}

/// Sends a job's progress, previews and logs as frames.
struct FrameSink<'a> {
    output: &'a Output,
    /// Long edge previews are fitted to: the session's `__preview_px`, at most the frame cap.
    /// `None` when nobody looks: previews are not sent at all.
    preview_edge: Option<u32>,
    /// `u8::MAX` until the first report.
    last_progress: AtomicU8,
    logs: AtomicU32,
    /// The core closed the pipe: it cancelled the job or is shutting down.
    gone: AtomicBool,
}

impl<'a> FrameSink<'a> {
    fn new(output: &'a Output, preview_edge: Option<u32>) -> Self {
        Self {
            output,
            preview_edge,
            last_progress: AtomicU8::new(u8::MAX),
            logs: AtomicU32::new(0),
            gone: AtomicBool::new(false),
        }
    }

    fn emit(&self, write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>) {
        if !self.gone.load(Ordering::Relaxed) && !send(self.output, write) {
            self.gone.store(true, Ordering::Relaxed);
        }
    }
}

impl ProgressSink for FrameSink<'_> {
    fn progress(&self, percent: u8) {
        let percent = percent.min(100);
        if self.last_progress.swap(percent, Ordering::Relaxed) != percent {
            self.emit(|out| write_progress(out, percent));
        }
    }

    fn preview(&self, preview: Preview<'_>) {
        let Some(edge) = self.preview_edge else { return };
        match preview {
            Preview::Rgba { width, height, pixels } => {
                if self.gone.load(Ordering::Relaxed) {
                    return;
                }
                if let Some((width, height, rgba)) = fit_preview(width, height, pixels, edge) {
                    self.emit(|out| write_preview(out, width, height, &rgba));
                }
            }
            Preview::Waveform { peaks } if !peaks.is_empty() => {
                let peaks = &peaks[..peaks.len().min(MAX_WAVEFORM_BUCKETS)];
                self.emit(|out| write_frame(out, FrameKind::Waveform, &[peaks]));
            }
            Preview::Waveform { .. } => {}
            Preview::PageAspect { width_pt, height_pt, pages } => {
                let valid = |v: f32| v.is_finite() && v > 0.0;
                if valid(width_pt) && valid(height_pt) {
                    self.emit(|out| write_page_aspect(out, width_pt, height_pt, pages));
                }
            }
        }
    }

    fn log(&self, message: &str) {
        if self.logs.fetch_add(1, Ordering::Relaxed) < MAX_LOGS_PER_JOB {
            self.emit(|out| write_log(out, message));
        }
    }

    fn is_cancelled(&self) -> bool {
        self.gone.load(Ordering::Relaxed)
    }
}

/// Checks an engine's preview and fits its long edge to `max_edge` (≤ [`MAX_PREVIEW_EDGE`]).
/// Previews that already fit pass through untouched; larger ones are area-averaged like the
/// codecs' own previews, so a codec that ignores `__preview_px` still
/// produces a clean thumbnail instead of an aliased one. `None` when the pixel buffer does not
/// match the dimensions. The core applies it again when it stores a preview.
pub(crate) fn fit_preview(width: u32, height: u32, pixels: &[u8], max_edge: u32) -> Option<(u16, u16, Cow<'_, [u8]>)> {
    let expected = u64::from(width) * u64::from(height) * 4;
    if width == 0 || height == 0 || pixels.len() as u64 != expected {
        return None;
    }
    let max_edge = max_edge.clamp(1, MAX_PREVIEW_EDGE);
    let long_edge = width.max(height);
    if long_edge <= max_edge {
        return Some((width as u16, height as u16, Cow::Borrowed(pixels)));
    }
    let scaled = |edge: u32| {
        ((u64::from(edge) * u64::from(max_edge) + u64::from(long_edge) / 2) / u64::from(long_edge)).max(1) as u32
    };
    let (new_w, new_h) = (scaled(width), scaled(height));
    let out = area_average(pixels, width as usize, height as usize, new_w as usize, new_h as usize);
    Some((new_w as u16, new_h as u16, Cow::Owned(out)))
}

/// The source pixels one output pixel covers along an axis, with each one's share of it.
struct Span {
    start: usize,
    weights: Vec<f32>,
}

/// Splits `src` pixels into `dst` equal intervals (`dst <= src`); edge pixels contribute the
/// fraction of them that falls inside the interval. Each span's weights sum to 1.
fn spans(src: usize, dst: usize) -> Vec<Span> {
    let ratio = src as f64 / dst as f64;
    (0..dst)
        .map(|i| {
            let (from, to) = (i as f64 * ratio, ((i + 1) as f64 * ratio).min(src as f64));
            let start = from.floor() as usize;
            let end = (to.ceil() as usize).clamp(start + 1, src);
            let weights =
                (start..end).map(|s| ((to.min((s + 1) as f64) - from.max(s as f64)) / (to - from)) as f32).collect();
            Span { start, weights }
        })
        .collect()
}

/// Box-filter downscale of RGBA8 with premultiplied alpha, so transparent pixels do not darken
/// their neighbours. One source row is accumulated at a time: memory is O(width).
fn area_average(src: &[u8], width: usize, height: usize, new_w: usize, new_h: usize) -> Vec<u8> {
    let columns = spans(width, new_w);
    let mut row = vec![[0f32; 4]; width];
    let mut out = Vec::with_capacity(new_w * new_h * 4);
    for rows in spans(height, new_h) {
        row.fill([0.0; 4]);
        for (offset, &weight) in rows.weights.iter().enumerate() {
            let y = rows.start + offset;
            let line = &src[y * width * 4..(y + 1) * width * 4];
            for (acc, px) in row.iter_mut().zip(line.chunks_exact(4)) {
                let alpha = f32::from(px[3]) * weight;
                acc[0] += f32::from(px[0]) * alpha;
                acc[1] += f32::from(px[1]) * alpha;
                acc[2] += f32::from(px[2]) * alpha;
                acc[3] += alpha;
            }
        }
        for column in &columns {
            let mut sum = [0f32; 4];
            for (acc, &weight) in row[column.start..].iter().zip(&column.weights) {
                for (total, value) in sum.iter_mut().zip(acc) {
                    *total += value * weight;
                }
            }
            let alpha = sum[3];
            if alpha <= 0.0 {
                out.extend_from_slice(&[0; 4]);
                continue;
            }
            let channel = |value: f32| value.round().clamp(0.0, 255.0) as u8;
            out.extend_from_slice(&[
                channel(sum[0] / alpha),
                channel(sum[1] / alpha),
                channel(sum[2] / alpha),
                channel(alpha),
            ]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<u32, String> {
        parse_args(list.iter().map(OsString::from))
    }

    #[test]
    fn arguments_parse() {
        assert_eq!(args(&[]), Ok(WORKER_MAX_JOBS));
        assert_eq!(args(&["--max-jobs", "5"]), Ok(5));
        assert_eq!(args(&["--max-jobs=7"]), Ok(7));
        assert!(args(&["--max-jobs"]).is_err());
        assert!(args(&["--max-jobs", "0"]).is_err());
        assert!(args(&["--max-jobs", "x"]).is_err());
        assert!(args(&["--verbose"]).is_err());
    }

    #[test]
    fn previews_are_checked_and_fitted_to_the_requested_edge() {
        assert!(fit_preview(2, 2, &[0; 15], 256).is_none());
        assert!(fit_preview(0, 2, &[], 256).is_none());
        let (w, h, px) = fit_preview(2, 1, &[1, 2, 3, 4, 5, 6, 7, 8], 256).unwrap();
        assert_eq!((w, h), (2, 1));
        assert!(matches!(px, Cow::Borrowed(_)));

        // A session that asked for 1024 px gets 1024 px, untouched.
        let (width, height) = (1024u32, 512u32);
        let pixels: Vec<u8> = (0..width * height).flat_map(|i| [(i % 251) as u8, 0, 0, 255]).collect();
        let (w, h, px) = fit_preview(width, height, &pixels, 1024).unwrap();
        assert_eq!((w, h), (1024, 512));
        assert!(matches!(px, Cow::Borrowed(_)));
        let (w, h, px) = fit_preview(width, height, &pixels, 256).unwrap();
        assert_eq!((w, h), (256, 128));
        assert_eq!(px.len(), 256 * 128 * 4);
        assert!(px.chunks_exact(4).all(|p| p[1] == 0 && p[2] == 0 && p[3] == 255));

        // Requests beyond the frame cap are held to it.
        let big = vec![9u8; 3000 * 10 * 4];
        let (w, h, _) = fit_preview(3000, 10, &big, 4096).unwrap();
        assert_eq!((w, h), (MAX_PREVIEW_EDGE as u16, 7));

        let tall = vec![9u8; 4 * 70_000];
        let (w, h, px) = fit_preview(1, 70_000, &tall, 256).unwrap();
        assert_eq!((w, h), (1, 256));
        assert!(px.iter().all(|&b| b == 9));
    }

    #[test]
    fn downscaling_averages_areas() {
        // 4x2 checkerboard of black and white averages to mid grey at 2x1.
        let (b, wh) = ([0, 0, 0, 255], [255, 255, 255, 255]);
        let pixels: Vec<u8> = [b, wh, b, wh, wh, b, wh, b].concat();
        let (w, h, px) = fit_preview(4, 2, &pixels, 2).unwrap();
        assert_eq!((w, h), (2, 1));
        assert!(px.chunks_exact(4).all(|p| (127..=128).contains(&p[0]) && p[0] == p[1] && p[3] == 255), "{px:?}");

        // Fully transparent pixels do not darken their opaque neighbours (premultiplied alpha).
        let pixels: Vec<u8> = [[255, 0, 0, 255], [0, 0, 0, 0]].concat();
        let (_, _, px) = fit_preview(2, 1, &pixels, 1).unwrap();
        assert_eq!(&px[..], &[255, 0, 0, 128]);
        let (_, _, px) = fit_preview(2, 1, &[0; 8], 1).unwrap();
        assert_eq!(&px[..], &[0, 0, 0, 0]);

        // Non-integer ratios split edge pixels between neighbours: 3 -> 2 gives 2/3 + 1/3 weights.
        let pixels: Vec<u8> = [[0, 0, 0, 255], [90, 90, 90, 255], [180, 180, 180, 255]].concat();
        let (w, _, px) = fit_preview(3, 1, &pixels, 2).unwrap();
        assert_eq!(w, 2);
        assert_eq!((px[0], px[4]), (30, 150));
    }

    #[test]
    fn spans_cover_the_source_once() {
        for (src, dst) in [(7, 3), (1000, 256), (5, 5), (70_000, 1), (2049, 2048)] {
            let spans = spans(src, dst);
            assert_eq!(spans.len(), dst);
            let mut coverage = vec![0f64; src];
            for span in &spans {
                assert!((span.weights.iter().map(|&w| f64::from(w)).sum::<f64>() - 1.0).abs() < 1e-4);
                for (offset, &w) in span.weights.iter().enumerate() {
                    coverage[span.start + offset] += f64::from(w) * src as f64 / dst as f64;
                }
            }
            assert!(coverage.iter().all(|c| (c - 1.0).abs() < 1e-3), "{src}->{dst}");
        }
    }

    #[test]
    fn output_extensions_are_lowercased_and_checked() {
        let (meta, bytes) = output_bytes("t", OutputMeta::bytes(vec![1, 2], "WebP")).unwrap();
        assert_eq!((meta.extension.as_str(), bytes), ("webp", vec![1, 2]));
        assert!(output_bytes("t", OutputMeta::bytes(Vec::new(), "../x")).is_err());
        let (meta, _) = output_bytes("t", OutputMeta::bytes(vec![1], "TAR.ZST")).unwrap();
        assert_eq!(meta.extension, "tar.zst", "compound extensions pass");
        assert!(output_bytes("t", OutputMeta::bytes(vec![1], "tar..zst")).is_err());
    }

    #[test]
    fn panic_messages_are_extracted() {
        let caught = panic::catch_unwind(|| panic!("boom {}", 1)).unwrap_err();
        assert_eq!(panic_message(caught.as_ref()), "boom 1");
        let caught = panic::catch_unwind(|| std::panic::panic_any(5u8)).unwrap_err();
        assert_eq!(panic_message(caught.as_ref()), "unknown panic");
    }
}
