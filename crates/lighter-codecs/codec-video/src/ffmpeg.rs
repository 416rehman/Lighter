//! Running the bundled ffmpeg/ffprobe through the host sandbox: progress, size projection,
//! stall detection, cancellation and error classification.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use lighter_plugin_sdk::host::{self, ToolInvocation, ToolOutput, ToolProgress};
use lighter_plugin_sdk::{CodecError, Preview, ProgressSink};

pub(crate) const FFMPEG: &str = "ffmpeg";
pub(crate) const FFPROBE: &str = "ffprobe";

/// Video runs unlimited while progress advances; 60 s without progress kills it.
const STALL: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// ffprobe's JSON for a hostile file (thousands of chapters or streams) stays far below this.
const PROBE_OUTPUT_LIMIT: usize = 64 << 20;
pub(crate) const GIB: u64 = 1 << 30;

const NOT_RUNNING: u8 = 0;
const OVER_LIMIT: u8 = 1;
const STALLED: u8 = 2;

/// One `compress` call: the caller's sink plus progress that only moves forward.
pub(crate) struct Job<'a> {
    sink: &'a dyn ProgressSink,
    reported: AtomicU8,
}

impl<'a> Job<'a> {
    pub(crate) fn new(sink: &'a dyn ProgressSink) -> Self {
        Self { sink, reported: AtomicU8::new(0) }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.sink.is_cancelled()
    }

    pub(crate) fn check(&self) -> Result<(), CodecError> {
        if self.cancelled() { Err(CodecError::Cancelled) } else { Ok(()) }
    }

    /// Overall percent (0-100); lower values than already reported are ignored.
    pub(crate) fn report(&self, percent: f64) {
        let p = percent.clamp(0.0, 100.0) as u8;
        if self.reported.fetch_max(p, Ordering::Relaxed) < p {
            self.sink.progress(p);
        }
    }

    pub(crate) fn reported(&self) -> f64 {
        f64::from(self.reported.load(Ordering::Relaxed))
    }

    pub(crate) fn preview(&self, preview: Preview<'_>) {
        self.sink.preview(preview);
    }

    pub(crate) fn log(&self, message: &str) {
        self.sink.log(message);
    }
}

/// The part of the overall progress bar one tool run fills.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Span {
    pub lo: f64,
    pub hi: f64,
}

impl Span {
    pub(crate) fn new(lo: f64, hi: f64) -> Self {
        Self { lo, hi: hi.max(lo) }
    }

    pub(crate) fn at(&self, fraction: f64) -> f64 {
        self.lo + (self.hi - self.lo) * fraction.clamp(0.0, 1.0)
    }

    /// Splits at `fraction` of the width.
    pub(crate) fn split(&self, fraction: f64) -> (Span, Span) {
        let mid = self.at(fraction);
        (Span::new(self.lo, mid), Span::new(mid, self.hi))
    }
}

/// Abort an encode early once its projected final size passes `limit_bytes`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SizeWatch {
    pub limit_bytes: u64,
    /// Fraction of the duration that must be encoded before projecting.
    pub min_fraction: f64,
    /// Media time that must be encoded before projecting.
    pub min_media_us: u64,
}

/// One ffmpeg encode.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    pub args: Vec<OsString>,
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub duration_us: Option<u64>,
    pub hardware: bool,
    pub memory: u64,
    pub span: Span,
    pub watch: Option<SizeWatch>,
    /// The `-stats_enc_pre` file of the command: it grows while frames enter the encoder, which
    /// is the only sign of life while a slow encoder fills its lookahead before its first packet.
    pub feed: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    Done,
    /// Stopped by the size watch; the output file is incomplete.
    OverLimit {
        projected: u64,
    },
}

/// Sink handed to the host for one run: rescales progress into the run's span and reports
/// "cancelled" when the size watch or the stall detector wants the tool stopped.
struct RunSink<'j, 'a> {
    job: &'j Job<'a>,
    span: Span,
    stop: &'j AtomicU8,
}

impl ProgressSink for RunSink<'_, '_> {
    fn progress(&self, percent: u8) {
        self.job.report(self.span.at(f64::from(percent) / 100.0));
    }

    fn preview(&self, preview: Preview<'_>) {
        self.job.preview(preview);
    }

    fn log(&self, message: &str) {
        self.job.log(message);
    }

    fn is_cancelled(&self) -> bool {
        self.job.cancelled() || self.stop.load(Ordering::Relaxed) != NOT_RUNNING
    }

    fn is_paused(&self) -> bool {
        self.job.sink.is_paused()
    }

    fn pause_epoch(&self) -> u64 {
        self.job.sink.pause_epoch()
    }

    fn wait_if_paused(&self) {
        self.job.sink.wait_if_paused();
    }
}

/// What one `-progress` block says about the run.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Verdict {
    /// Fraction of the media encoded so far, when the duration is known.
    Running(Option<f64>),
    OverLimit {
        fraction: f64,
        projected: u64,
    },
    Stalled,
}

/// Reads `-progress` key=value lines. Anything that moves (output time, frames, bytes, frames
/// entering the encoder) counts as progress for the stall detector.
struct Tracker {
    out_us: u64,
    frames: u64,
    size: u64,
    fed: u64,
    pause_epoch: u64,
    last_advance: Instant,
}

impl Tracker {
    fn new(now: Instant, pause_epoch: u64) -> Self {
        Self { out_us: 0, frames: 0, size: 0, fed: 0, pause_epoch, last_advance: now }
    }

    /// One stdout line. `fed` is the current size of the encoder feed file, asked only at the
    /// end of a block. Returns a verdict at the end of each block.
    fn line(
        &mut self,
        line: &str,
        run: &Run,
        now: Instant,
        pause_epoch: u64,
        fed: impl FnOnce() -> Option<u64>,
    ) -> Option<Verdict> {
        if pause_epoch != self.pause_epoch {
            self.pause_epoch = pause_epoch;
            self.last_advance = now;
        }
        let (key, value) = line.split_once('=')?;
        let (key, value) = (key.trim(), value.trim());
        let advanced = match key {
            // `out_time_ms` is in microseconds too, for historical reasons.
            "out_time_us" | "out_time_ms" => bump(&mut self.out_us, value),
            "total_size" => bump(&mut self.size, value),
            "frame" => bump(&mut self.frames, value),
            "progress" => fed().is_some_and(|len| raise(&mut self.fed, len)),
            _ => return None,
        };
        if advanced {
            self.last_advance = now;
        }
        if key != "progress" {
            return None;
        }
        let fraction = run.duration_us.filter(|d| *d > 0).map(|total| (self.out_us as f64 / total as f64).min(1.0));
        if let (Some(fraction), Some(w)) = (fraction, run.watch)
            && fraction >= w.min_fraction
            && self.out_us >= w.min_media_us
            && self.size > 0
        {
            let projected = (self.size as f64 / fraction) as u64;
            if projected > w.limit_bytes {
                return Some(Verdict::OverLimit { fraction, projected });
            }
        }
        if now.saturating_duration_since(self.last_advance) > STALL {
            return Some(Verdict::Stalled);
        }
        Some(Verdict::Running(fraction))
    }
}

/// Run an ffmpeg command that writes `-progress pipe:1` to stdout.
pub(crate) fn encode(job: &Job<'_>, run: &Run) -> Result<Ended, CodecError> {
    job.check()?;
    let stop = AtomicU8::new(NOT_RUNNING);
    let projected = AtomicU64::new(0);
    let tracker = Mutex::new(Tracker::new(Instant::now(), job.sink.pause_epoch()));
    let on_line = |line: &str| {
        let mut t = tracker.lock().unwrap_or_else(PoisonError::into_inner);
        // Once per block (every 0.5 s): one metadata call on the feed file, no read.
        let fed = || run.feed.as_deref().and_then(|f| std::fs::metadata(f).ok()).map(|m| m.len());
        match t.line(line, run, Instant::now(), job.sink.pause_epoch(), fed) {
            None | Some(Verdict::Running(None)) => {}
            Some(Verdict::Running(Some(fraction))) => job.report(run.span.at(fraction)),
            Some(Verdict::OverLimit { fraction, projected: p }) => {
                job.report(run.span.at(fraction));
                projected.store(p, Ordering::Relaxed);
                stop.store(OVER_LIMIT, Ordering::Relaxed);
            }
            Some(Verdict::Stalled) => stop.store(STALLED, Ordering::Relaxed),
        }
    };

    let mut invocation = ToolInvocation::new(FFMPEG).args(run.args.iter().cloned());
    invocation.read_paths = run.read.clone();
    invocation.write_dirs = run.write.clone();
    invocation.memory_limit = Some(run.memory);
    invocation.stall_timeout = STALL;
    invocation.total_timeout = None;
    invocation.hardware_access = run.hardware;
    invocation.progress = ToolProgress::Ffmpeg { total_us: run.duration_us.unwrap_or(0) };

    let sink = RunSink { job, span: run.span, stop: &stop };
    let result = host::host().run_tool(&invocation, &sink, Some(&on_line));
    if let Some(feed) = &run.feed {
        let _ = std::fs::remove_file(feed);
    }
    let stopped = stop.load(Ordering::Relaxed);
    let over = || Ended::OverLimit { projected: projected.load(Ordering::Relaxed) };
    let stalled =
        || CodecError::LimitExceeded(format!("ffmpeg made no progress for {} s and was stopped", STALL.as_secs()));
    match result {
        Err(CodecError::Cancelled) if stopped == OVER_LIMIT && !job.cancelled() => Ok(over()),
        Err(CodecError::Cancelled) if stopped == STALLED && !job.cancelled() => Err(stalled()),
        Err(e) => Err(e),
        Ok(_) if job.cancelled() => Err(CodecError::Cancelled),
        Ok(_) if stopped == OVER_LIMIT => Ok(over()),
        Ok(_) if stopped == STALLED => Err(stalled()),
        Ok(out) if out.exit_code != 0 => Err(classify(FFMPEG, &out)),
        Ok(_) => {
            job.report(run.span.hi);
            Ok(Ended::Done)
        }
    }
}

/// Raises `slot` to a parsed counter; false for `N/A`, negatives and values that did not grow.
fn bump(slot: &mut u64, value: &str) -> bool {
    value.parse::<i64>().ok().and_then(|v| u64::try_from(v).ok()).is_some_and(|v| raise(slot, v))
}

fn raise(slot: &mut u64, value: u64) -> bool {
    let grew = value > *slot;
    if grew {
        *slot = value;
    }
    grew
}

/// Run ffprobe and return its stdout.
pub(crate) fn run_probe(args: Vec<OsString>, input: &Path, job: &Job<'_>) -> Result<Vec<u8>, CodecError> {
    let mut invocation = ToolInvocation::new(FFPROBE).args(args);
    invocation.read_paths = vec![input.to_path_buf()];
    invocation.memory_limit = Some(GIB);
    invocation.total_timeout = Some(PROBE_TIMEOUT);
    let out = run_quiet(&invocation, job)?;
    if out.exit_code != 0 {
        return Err(classify(FFPROBE, &out));
    }
    if out.stdout.len() > PROBE_OUTPUT_LIMIT {
        return Err(CodecError::LimitExceeded(format!(
            "ffprobe's report is larger than {} MB; the file has an implausible amount of metadata",
            PROBE_OUTPUT_LIMIT >> 20
        )));
    }
    Ok(out.stdout)
}

/// A thumbnail may already be complete when FFmpeg reports too many decoding errors
/// (exit 69) from subsequent frames. The caller accepts exactly one full RGBA frame.
pub(crate) fn run_capture(
    args: Vec<OsString>,
    input: &Path,
    job: &Job<'_>,
    timeout: Duration,
    memory: u64,
) -> Result<Option<Vec<u8>>, CodecError> {
    let mut invocation = ToolInvocation::new(FFMPEG).args(args);
    invocation.read_paths = vec![input.to_path_buf()];
    invocation.memory_limit = Some(memory);
    invocation.total_timeout = Some(timeout);
    match run_quiet(&invocation, job) {
        Ok(out) if out.exit_code == 0 || (out.exit_code == 69 && !out.stdout.is_empty()) => Ok(Some(out.stdout)),
        Ok(out) => {
            tracing::debug!("{}", classify(FFMPEG, &out));
            Ok(None)
        }
        Err(CodecError::Cancelled) => Err(CodecError::Cancelled),
        Err(e) => {
            tracing::debug!("{e}");
            Ok(None)
        }
    }
}

/// Run a short tool command without progress reporting.
pub(crate) fn run_quiet(invocation: &ToolInvocation, job: &Job<'_>) -> Result<ToolOutput, CodecError> {
    job.check()?;
    let stop = AtomicU8::new(NOT_RUNNING);
    let sink = RunSink { job, span: Span::new(job.reported(), job.reported()), stop: &stop };
    let out = host::host().run_tool(invocation, &sink, None)?;
    job.check()?;
    Ok(out)
}

/// Phrases ffmpeg/ffprobe print for unreadable input.
const CORRUPT_MARKERS: &[&str] = &[
    "invalid data found when processing input",
    "moov atom not found",
    "ebml header parsing failed",
    "could not find codec parameters",
    "error reading header",
    "failed to read header",
    "invalid stream index",
    "truncated",
    "header missing",
];

/// Turn a failed run into an error a user can act on.
pub(crate) fn classify(tool: &str, out: &ToolOutput) -> CodecError {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let detail = last_lines(&stderr, 3);
    let lower = stderr.to_ascii_lowercase();
    if CORRUPT_MARKERS.iter().any(|m| lower.contains(m)) {
        CodecError::Corrupt(format!("not a readable video file ({detail})"))
    } else if lower.contains("no space left on device") {
        CodecError::Io(format!("the disk is full ({detail})"))
    } else if lower.contains("cannot allocate memory") || lower.contains("out of memory") {
        CodecError::LimitExceeded(format!("{tool} ran out of memory ({detail})"))
    } else if lower.contains("permission denied") {
        CodecError::Io(format!("{tool} was denied access to a file ({detail})"))
    } else if detail.is_empty() {
        CodecError::Tool(format!("{tool} exited with code {}", out.exit_code))
    } else {
        CodecError::Tool(format!("{tool} exited with code {}: {detail}", out.exit_code))
    }
}

/// The last `n` meaningful stderr lines, without ffmpeg's `[component @ 0x…]` prefixes.
fn last_lines(stderr: &str, n: usize) -> String {
    let mut lines: Vec<String> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| !l.contains("Terminating thread") && !l.contains("Task finished with error"))
        // SVT-AV1 prints its configuration through its own logger whatever ffmpeg's -v says.
        .filter(|l| !l.starts_with("Svt[info]") && !l.starts_with("Svt[warn]"))
        .map(|l| strip_component(l).to_owned())
        .collect();
    lines.dedup();
    let start = lines.len().saturating_sub(n);
    let joined = lines[start..].join("; ");
    if joined.chars().count() > 400 { joined.chars().take(400).collect::<String>() + "…" } else { joined }
}

fn strip_component(line: &str) -> &str {
    let mut rest = line;
    while let Some(stripped) = rest.strip_prefix('[') {
        match stripped.find(']') {
            Some(end) => rest = stripped[end + 1..].trim_start(),
            None => break,
        }
    }
    rest
}

/// The input as ffmpeg should open it: absolute, through the `file` protocol so a name can never
/// be taken for another protocol (`rtmp:…`, `concat:…`).
pub(crate) fn input_arg(path: &Path) -> OsString {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut arg = OsString::from("file:");
    arg.push(absolute.as_os_str());
    arg
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(code: i32, stderr: &str) -> ToolOutput {
        ToolOutput { exit_code: code, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() }
    }

    #[test]
    fn classifies_failures() {
        let corrupt = classify(
            FFPROBE,
            &output(1, "[mov,mp4 @ 0000] moov atom not found\nx.mp4: Invalid data found when processing input\n"),
        );
        assert!(matches!(&corrupt, CodecError::Corrupt(m) if m.contains("moov atom not found")), "{corrupt:?}");
        assert!(matches!(classify(FFMPEG, &output(1, "Error: No space left on device")), CodecError::Io(_)));
        assert!(matches!(classify(FFMPEG, &output(1, "Cannot allocate memory")), CodecError::LimitExceeded(_)));
        let tool = classify(
            FFMPEG,
            &output(
                -22,
                "[hevc_nvenc @ 0x1] No capable devices found\n[vost#0:0/hevc_nvenc @ 0x2] [enc:hevc_nvenc @ 0x3] Error while opening encoder\n[vf#0:0 @ 0x4] Task finished with error code: -22\n",
            ),
        );
        assert_eq!(
            tool,
            CodecError::Tool(
                "ffmpeg exited with code -22: No capable devices found; Error while opening encoder".into()
            )
        );
        assert_eq!(classify(FFMPEG, &output(3, "")), CodecError::Tool("ffmpeg exited with code 3".into()));
    }

    #[test]
    fn svt_logging_never_becomes_the_error_message() {
        let out =
            output(1, "[libsvtav1 @ 0x1] Error setting up encoder\nSvt[info]: SVT [config]: preset 8\nSvt[warn]: x\n");
        assert_eq!(
            classify(FFMPEG, &out),
            CodecError::Tool("ffmpeg exited with code 1: Error setting up encoder".into())
        );
    }

    fn run(duration_us: Option<u64>, watch: Option<SizeWatch>) -> Run {
        Run {
            args: Vec::new(),
            read: Vec::new(),
            write: Vec::new(),
            duration_us,
            hardware: false,
            memory: GIB,
            span: Span::new(0.0, 100.0),
            watch,
            feed: None,
        }
    }

    fn block(t: &mut Tracker, run: &Run, now: Instant, lines: &[&str], fed: Option<u64>) -> Option<Verdict> {
        lines.iter().fold(None, |_, l| t.line(l, run, now, 0, || fed))
    }

    #[test]
    fn tracker_reports_fraction_and_projects_size() {
        let start = Instant::now();
        let watch = SizeWatch { limit_bytes: 1_000_000, min_fraction: 0.2, min_media_us: 1_000_000 };
        let r = run(Some(10_000_000), Some(watch));
        let mut t = Tracker::new(start, 0);
        let v = block(
            &mut t,
            &r,
            start,
            &["frame=30", "total_size=100000", "out_time_us=1000000", "progress=continue"],
            None,
        );
        assert_eq!(v, Some(Verdict::Running(Some(0.1))));
        // 300 kB for 25% of the media projects 1.2 MB, over the 1 MB limit.
        let v = block(&mut t, &r, start, &["total_size=300000", "out_time_ms=2500000", "progress=continue"], None);
        assert_eq!(v, Some(Verdict::OverLimit { fraction: 0.25, projected: 1_200_000 }));
        assert_eq!(t.line("garbage", &r, start, 0, || None), None);
        assert_eq!(t.line("out_time_us=N/A", &r, start, 0, || None), None);
    }

    #[test]
    fn frames_entering_the_encoder_keep_a_run_alive() {
        let start = Instant::now();
        let r = run(None, None);
        let later = |s: u64| start + Duration::from_secs(s);
        let mut t = Tracker::new(start, 0);
        // A slow encoder filling its lookahead: no output yet, but the feed file grows.
        for (i, s) in [20u64, 40, 59, 70, 90, 110].into_iter().enumerate() {
            let v = block(
                &mut t,
                &r,
                later(s),
                &["frame=0", "out_time_us=N/A", "progress=continue"],
                Some(i as u64 * 2 + 2),
            );
            assert_eq!(v, Some(Verdict::Running(None)), "at {s} s");
        }
        // Nothing moves for more than a minute after the last frame went in.
        let v = block(&mut t, &r, later(171), &["frame=0", "progress=continue"], Some(12));
        assert_eq!(v, Some(Verdict::Stalled));

        let mut t = Tracker::new(start, 0);
        assert_eq!(block(&mut t, &r, later(61), &["progress=continue"], None), Some(Verdict::Stalled));

        // Bumping pause_epoch resets the stall deadline so resuming after a long pause does not stall.
        let mut t = Tracker::new(start, 0);
        assert_eq!(t.line("frame=5", &r, later(10), 0, || None), None);
        assert_eq!(t.line("progress=continue", &r, later(120), 1, || None), Some(Verdict::Running(None)));
    }

    #[test]
    fn spans() {
        let s = Span::new(10.0, 50.0);
        assert_eq!(s.at(0.5), 30.0);
        assert_eq!(s.at(2.0), 50.0);
        let (a, b) = s.split(0.25);
        assert_eq!((a.lo, a.hi, b.lo, b.hi), (10.0, 20.0, 20.0, 50.0));
    }

    #[test]
    fn input_uses_file_protocol() {
        let arg = input_arg(Path::new("clip.mp4"));
        let text = arg.to_string_lossy();
        assert!(text.starts_with("file:"));
        assert!(text.ends_with("clip.mp4"));
        assert!(Path::new(&text["file:".len()..]).is_absolute());
    }
}
