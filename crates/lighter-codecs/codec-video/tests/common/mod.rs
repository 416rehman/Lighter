//! Test-only host: runs the bundled ffmpeg/ffprobe with `std::process::Command` (no sandbox),
//! feeds stdout lines to the codec, enforces cancellation and the stall/total timeouts, and
//! generates fixtures and verifies outputs with the same tools. It can also stand in for a GPU
//! encoder that is missing, or that passes its self-test and then fails ([`Gpu`]).

#![allow(dead_code)]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use lighter_plugin_sdk::host::{
    EmbeddedRequest, EmbeddedResult, HostServices, HwVideoPermit, ToolInvocation, ToolOutput, ToolProgress,
    install_host,
};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputMeta, ParamValue, Preview, ProgressSink, ResolvedConfig,
};

/// What the machine's GPU encoders do in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gpu {
    /// Whatever this machine has: every run goes to the real ffmpeg.
    Real,
    /// No GPU encoder works: every self-test (a synthetic lavfi clip) fails, as on a machine
    /// whose driver is missing.
    Broken,
    /// A GPU encoder named `encoder` (ffmpeg's name, such as `hevc_nvenc`) is listed and passes
    /// its self-test; every encode with it then fails once it has encoded `frames` video frames,
    /// the way a driver reset ends one (a shorter clip finishes). 0 fails it as it opens, as when
    /// its sessions run out. Until then a software encoder stands in for it, so input errors
    /// surface exactly as they would on the GPU.
    FailsAfter { encoder: String, frames: u64 },
}

pub struct CommandHost {
    tools: PathBuf,
    gpu: Gpu,
}

impl CommandHost {
    pub fn new(tools: PathBuf, gpu: Gpu) -> Self {
        Self { tools, gpu }
    }
}

pub fn tools_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("LIGHTER_TOOLS_DIR")?);
    dir.join("ffmpeg").join(exe("ffmpeg")).is_file().then_some(dir)
}

fn exe(tool: &str) -> String {
    if cfg!(windows) { format!("{tool}.exe") } else { tool.to_owned() }
}

static INSTALL: Once = Once::new();

/// Tool and arguments of every run in this test binary, in order.
static INVOCATIONS: Mutex<Vec<(String, Vec<String>)>> = Mutex::new(Vec::new());

pub fn clear_invocations() {
    INVOCATIONS.lock().unwrap().clear();
}

pub fn invocations() -> Vec<(String, Vec<String>)> {
    INVOCATIONS.lock().unwrap().clone()
}

/// The video encoder each recorded ffmpeg run used (the value of `-c:0`), self-tests on synthetic
/// clips included, in order. Remuxes (`copy`) and runs without a video encoder are left out.
pub fn video_encoders() -> Vec<String> {
    invocations()
        .into_iter()
        .filter(|(tool, _)| tool == "ffmpeg")
        .filter_map(|(_, args)| args.windows(2).find(|w| w[0] == "-c:0" && w[1] != "copy").map(|w| w[1].clone()))
        .collect()
}

/// Installs the host once per test binary. `None` (test skipped) without LIGHTER_TOOLS_DIR.
pub fn setup(gpu: Gpu) -> Option<PathBuf> {
    let Some(tools) = tools_dir() else {
        eprintln!("skipped: set LIGHTER_TOOLS_DIR to the bundled tools directory (ffmpeg/ffmpeg, ffmpeg/ffprobe)");
        return None;
    };
    INSTALL.call_once(|| {
        let _ = install_host(Box::new(CommandHost::new(tools.clone(), gpu)));
    });
    Some(tools)
}

/// ffmpeg's exit code for `AVERROR_UNKNOWN`, which NVENC's generic error maps to.
const AVERROR_UNKNOWN: i32 = -1_313_558_101;
/// Options of the GPU encoders' option sets that a software encoder does not take.
const GPU_OPTIONS: &[&str] = &[
    "preset",
    "tune",
    "spatial-aq",
    "temporal-aq",
    "rc-lookahead",
    "multipass",
    "b_ref_mode",
    "rc",
    "cq",
    "b",
    "maxrate",
    "bufsize",
    "profile",
    "global_quality",
    "q",
    "quality",
    "preanalysis",
    "qvbr_quality_level",
    "qp_i",
    "qp_p",
    "rate_control",
    "hw_encoding",
];

fn failed(exit_code: i32, stderr: String) -> ToolOutput {
    ToolOutput { exit_code, stdout: Vec::new(), stderr: stderr.into_bytes() }
}

/// The output stream (`J` of `-c:J`) that `args` encode with `encoder`.
fn stream_encoded_with(args: &[String], encoder: &str) -> Option<String> {
    args.windows(2).find(|w| w[1] == encoder).and_then(|w| w[0].strip_prefix("-c:")).map(str::to_owned)
}

/// `args` with the GPU encoder of output stream `stream` replaced by its software counterpart at
/// its fastest preset, stopping after `frames` frames.
fn software_stand_in(args: &[OsString], encoder: &str, stream: &str, frames: u64) -> Vec<OsString> {
    let (codec, preset) = match encoder.split('_').next() {
        Some("h264") => ("libx264", "ultrafast"),
        Some("av1") => ("libsvtav1", "12"),
        _ => ("libx265", "ultrafast"),
    };
    let suffix = format!(":{stream}");
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].to_string_lossy();
        let option = arg.strip_prefix('-').and_then(|o| o.strip_suffix(suffix.as_str()));
        if option == Some("c") {
            out.extend(
                [
                    format!("-c{suffix}"),
                    codec.to_owned(),
                    format!("-preset{suffix}"),
                    preset.to_owned(),
                    format!("-frames{suffix}"),
                    frames.to_string(),
                ]
                .map(OsString::from),
            );
            if codec == "libx265" {
                out.extend([format!("-x265-params{suffix}"), "log-level=error".to_owned()].map(OsString::from));
            }
            i += 2;
        } else if option.is_some_and(|o| GPU_OPTIONS.contains(&o)) || arg == "-vaapi_device" {
            i += 2;
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    out
}

impl CommandHost {
    /// A GPU encode by [`Gpu::FailsAfter`].
    fn fake_gpu_encode(
        &self,
        invocation: &ToolInvocation,
        encoder: &str,
        frames: u64,
        stream: &str,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        let at = |component: &str| format!("[{component} @ 000001d2c4e1a2c0]");
        let vost = at(&format!("vost#0:{stream}/{encoder}"));
        if frames == 0 {
            return Ok(failed(
                -12,
                format!(
                    "{} OpenEncodeSessionEx failed: out of memory (10): (no details)\n{vost} Error while opening \
                     encoder - maybe incorrect parameters such as bit_rate, rate, width or height.\n{} Error sending \
                     frames to consumers: Cannot allocate memory\n{} Task finished with error code: -12 (Cannot \
                     allocate memory)\n",
                    at(encoder),
                    at("vf#0:0"),
                    at("vf#0:0"),
                ),
            ));
        }
        let args = software_stand_in(&invocation.args, encoder, stream, frames);
        let mut out = self.spawn(invocation, &args, sink, on_line)?;
        let encoded = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.strip_prefix("frame=")?.trim().parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        if out.exit_code != 0 || encoded < frames {
            return Ok(out);
        }
        out.exit_code = AVERROR_UNKNOWN;
        out.stderr.extend_from_slice(
            format!(
                "{} EncodePicture failed!: generic error (20): (no details)\n{vost} Error submitting video frame to \
                 the encoder\n{vost} Error encoding a frame: Unknown error occurred\n{vost} Task finished with error \
                 code: {AVERROR_UNKNOWN} (Unknown error occurred)\n",
                at(encoder)
            )
            .as_bytes(),
        );
        Ok(out)
    }

    /// Runs `invocation`'s tool with `args`, watching cancellation and the timeouts.
    fn spawn(
        &self,
        invocation: &ToolInvocation,
        args: &[OsString],
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        let path = self
            .tool_path(&invocation.tool)
            .ok_or_else(|| CodecError::EngineUnavailable(format!("{} is not bundled", invocation.tool)))?;
        let mut child = Command::new(path)
            .args(args)
            .stdin(if invocation.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CodecError::Tool(format!("cannot start {}: {e}", invocation.tool)))?;
        if let (Some(data), Some(mut stdin)) = (&invocation.stdin, child.stdin.take()) {
            let _ = stdin.write_all(data);
        }
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let start = Instant::now();
        let last_activity = AtomicU64::new(0);
        let collected = Mutex::new(Vec::new());
        let total_us = match invocation.progress {
            ToolProgress::Ffmpeg { total_us } => total_us,
            ToolProgress::None => 0,
        };

        std::thread::scope(|scope| {
            scope.spawn(|| {
                if let Some(on_line) = on_line {
                    for line in BufReader::new(&mut stdout).lines() {
                        let Ok(line) = line else { break };
                        last_activity.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                        if total_us > 0
                            && let Some(us) =
                                line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<u64>().ok())
                        {
                            sink.progress((us * 100 / total_us).min(100) as u8);
                        }
                        on_line(&line);
                        let mut c = collected.lock().unwrap();
                        c.extend_from_slice(line.as_bytes());
                        c.push(b'\n');
                    }
                } else {
                    let mut buf = Vec::new();
                    let _ = stdout.read_to_end(&mut buf);
                    *collected.lock().unwrap() = buf;
                }
            });
            let err = scope.spawn(|| {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                buf
            });

            let outcome = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status.code().unwrap_or(-1)),
                    Ok(None) => {}
                    Err(e) => break Err(CodecError::Tool(e.to_string())),
                }
                if sink.is_cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(CodecError::Cancelled);
                }
                if invocation.total_timeout.is_some_and(|t| start.elapsed() > t) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(CodecError::Tool(format!("{} timed out", invocation.tool)));
                }
                let idle = start.elapsed().saturating_sub(Duration::from_millis(last_activity.load(Ordering::Relaxed)));
                if on_line.is_some() && idle > invocation.stall_timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(CodecError::Tool(format!("{} stalled", invocation.tool)));
                }
                std::thread::sleep(Duration::from_millis(25));
            };
            let stderr = err.join().unwrap_or_default();
            outcome.map(|exit_code| ToolOutput {
                exit_code,
                stdout: std::mem::take(&mut *collected.lock().unwrap()),
                stderr,
            })
        })
    }
}

impl HostServices for CommandHost {
    fn compress_embedded(
        &self,
        _: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError> {
        Ok(None)
    }

    fn run_tool(
        &self,
        invocation: &ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        let args: Vec<String> = invocation.args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        INVOCATIONS.lock().unwrap().push((invocation.tool.clone(), args.clone()));
        let self_test = args.iter().any(|a| a == "lavfi");
        match &self.gpu {
            Gpu::Real => {}
            Gpu::Broken if self_test => return Ok(failed(1, "No capable devices found".to_owned())),
            Gpu::Broken => {}
            Gpu::FailsAfter { encoder, frames } => {
                let stream = stream_encoded_with(&args, encoder);
                if self_test {
                    return Ok(match stream {
                        Some(_) => ToolOutput::default(),
                        None => failed(1, "No capable devices found".to_owned()),
                    });
                }
                if let Some(stream) = stream {
                    return self.fake_gpu_encode(invocation, encoder, *frames, &stream, sink, on_line);
                }
                if args.iter().any(|a| a == "-encoders") {
                    let mut out = self.spawn(invocation, &invocation.args, sink, on_line)?;
                    let listed = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|l| l.split_whitespace().nth(1) == Some(encoder.as_str()));
                    if !listed {
                        out.stdout.extend_from_slice(format!(" V....D {encoder:<20} test GPU encoder\n").as_bytes());
                    }
                    return Ok(out);
                }
            }
        }
        self.spawn(invocation, &invocation.args, sink, on_line)
    }

    fn tool_path(&self, tool: &str) -> Option<PathBuf> {
        let dir = if tool == "qpdf" { "qpdf" } else { "ffmpeg" };
        let path = self.tools.join(dir).join(exe(tool));
        path.is_file().then_some(path)
    }

    fn scratch_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> HwVideoPermit {
        HwVideoPermit::unlimited()
    }
}

/// Records what the codec reports.
#[derive(Default)]
pub struct Recorder {
    pub progress: Mutex<Vec<u8>>,
    pub preview: Mutex<Option<(u32, u32, usize)>>,
    /// Mean Rec. 709 luma (0-255) of the preview.
    pub preview_luma: Mutex<Option<f64>>,
    pub cancel_at: Option<u8>,
    cancelled: AtomicBool,
}

impl Recorder {
    pub fn cancelling_at(percent: u8) -> Self {
        Self { cancel_at: Some(percent), ..Self::default() }
    }
}

impl ProgressSink for Recorder {
    fn progress(&self, percent: u8) {
        self.progress.lock().unwrap().push(percent);
        if self.cancel_at.is_some_and(|at| percent >= at) {
            self.cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn preview(&self, preview: Preview<'_>) {
        if let Preview::Rgba { width, height, pixels } = preview {
            *self.preview.lock().unwrap() = Some((width, height, pixels.len()));
            let sum: f64 = pixels
                .chunks_exact(4)
                .map(|p| 0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]))
                .sum();
            *self.preview_luma.lock().unwrap() = Some(sum / (pixels.len() / 4).max(1) as f64);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

pub fn ffmpeg(tools: &Path) -> PathBuf {
    tools.join("ffmpeg").join(exe("ffmpeg"))
}

pub fn ffprobe(tools: &Path) -> PathBuf {
    tools.join("ffmpeg").join(exe("ffprobe"))
}

/// Runs the bundled ffmpeg to make a fixture; panics with its stderr on failure.
pub fn make(tools: &Path, args: &[&str], out: &Path) {
    let output = Command::new(ffmpeg(tools))
        .args(["-hide_banner", "-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(out)
        .output()
        .expect("run ffmpeg");
    assert!(output.status.success(), "fixture failed: {}", String::from_utf8_lossy(&output.stderr));
}

/// ffprobe JSON for a file (format, streams, chapters).
pub fn probe(tools: &Path, path: &Path) -> serde_json::Value {
    let output = Command::new(ffprobe(tools))
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters"])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(output.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).expect("ffprobe json")
}

/// The display matrix rotation of the first video stream, if any.
pub fn rotation(tools: &Path, path: &Path) -> Option<f64> {
    let json = probe(tools, path);
    let stream = streams(&json, "video").into_iter().next()?;
    stream["side_data_list"].as_array()?.iter().find_map(|s| s["rotation"].as_f64())
}

pub fn streams<'a>(json: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    json["streams"].as_array().map(|a| a.iter().filter(|s| s["codec_type"] == kind).collect()).unwrap_or_default()
}

pub fn duration(json: &serde_json::Value) -> f64 {
    json["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0)
}

/// Top-level ISO BMFF boxes in order.
pub fn top_level_boxes(path: &Path) -> Vec<String> {
    let data = std::fs::read(path).unwrap();
    let mut boxes = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as u64;
        let name = String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned();
        let size = match size {
            1 if at + 16 <= data.len() => u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()),
            0 => (data.len() - at) as u64,
            s => s,
        };
        boxes.push(name);
        if size < 8 {
            break;
        }
        at += size as usize;
    }
    boxes
}

/// MD5 of the demuxed packets of every stream: equal for a pure remux.
pub fn packet_md5(tools: &Path, path: &Path, map: &str) -> String {
    let output = Command::new(ffmpeg(tools))
        .args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", map, "-c", "copy", "-f", "streamhash", "-hash", "md5", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub struct Config(pub ResolvedConfig);

impl Config {
    /// Balanced, metadata stripped, software encoders (deterministic across machines).
    pub fn new() -> Self {
        Self(ResolvedConfig::new().with("hardware", ParamValue::Enum(1)))
    }

    pub fn set(mut self, key: &'static str, value: ParamValue) -> Self {
        self.0.set(key, value);
        self
    }

    pub fn intensity(self, index: u16) -> Self {
        self.set("intensity", ParamValue::Enum(index))
    }

    /// A viewer with tiles whose long edge is `edge` px (`__preview_px`).
    pub fn preview(self, edge: u32) -> Self {
        self.set("__preview_px", ParamValue::Number(f64::from(edge)))
    }
}

/// Copies `src` into a fresh scratch directory as the codec would receive it and compresses.
pub fn compress(
    codec: &dyn CodecPlugin,
    src: &Path,
    config: &Config,
    sink: &dyn ProgressSink,
) -> (tempfile::TempDir, Result<OutputMeta, CodecError>) {
    let scratch = tempfile::Builder::new().prefix("lighter-video-test").tempdir().unwrap();
    let input = InputSource::from_path(src, scratch.path()).unwrap();
    let result = codec.compress(&input, &config.0, sink);
    (scratch, result)
}

pub fn output_path(meta: &OutputMeta) -> PathBuf {
    match &meta.data {
        lighter_plugin_sdk::OutputData::File(p) => p.clone(),
        other => panic!("expected a file output, got {other:?}"),
    }
}

/// Fixture directory for one test.
pub fn fixtures() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("lighter-video-fixture").tempdir().unwrap()
}
