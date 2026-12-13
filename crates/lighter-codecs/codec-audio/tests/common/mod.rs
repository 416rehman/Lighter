//! Test-only host: runs bundled tools with `std::process::Command` (no sandbox), plus fixture
//! generation through the same FFmpeg and an inspecting sink.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use lighter_plugin_sdk::common::{self, reserved};
use lighter_plugin_sdk::host::{
    EmbeddedRequest, EmbeddedResult, HostServices, HwVideoPermit, ToolInvocation, ToolOutput, ToolProgress,
};
use lighter_plugin_sdk::{
    CodecError, CodecPlugin, InputSource, OutputData, OutputMeta, ParamValue, Preview, ProgressSink, ResolvedConfig,
};
use lighter_registry::Registry;

/// Bundled tools: `$LIGHTER_TOOLS_DIR/ffmpeg/ffmpeg(.exe)` and `ffprobe(.exe)`.
pub fn tools_dir() -> Option<PathBuf> {
    std::env::var_os("LIGHTER_TOOLS_DIR").map(PathBuf::from).filter(|d| d.is_dir())
}

fn find_tool(tool: &str) -> Option<PathBuf> {
    let dir = tools_dir()?;
    let exe = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
    [dir.join(tool).join(&exe), dir.join("ffmpeg").join(&exe), dir.join(&exe)].into_iter().find(|p| p.is_file())
}

/// Installs the process host once. Returns false (after saying why) when FFmpeg is not
/// available and `LIGHTER_REQUIRE_TOOLS` is not set; panics when it is.
pub fn setup() -> bool {
    static INSTALL: Once = Once::new();
    let available = find_tool("ffmpeg").is_some() && find_tool("ffprobe").is_some();
    if !available {
        if std::env::var_os("LIGHTER_REQUIRE_TOOLS").is_some_and(|v| v == "1") {
            panic!("LIGHTER_REQUIRE_TOOLS=1 but ffmpeg/ffprobe were not found under LIGHTER_TOOLS_DIR");
        }
        eprintln!("skipped: set LIGHTER_TOOLS_DIR to the bundled tools directory to run FFmpeg tests");
        return false;
    }
    INSTALL.call_once(|| {
        let _ = lighter_plugin_sdk::host::install_host(Box::new(ProcessHost));
    });
    true
}

/// Runs tools as plain child processes.
struct ProcessHost;

/// Arguments of every tool run in this test binary.
static INVOCATIONS: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());

/// Arguments of the tool runs that named `input` (tests run in parallel; fixture paths are
/// unique per test).
pub fn invocations_of(input: &Path) -> Vec<Vec<String>> {
    let needle = input.to_string_lossy().into_owned();
    INVOCATIONS.lock().unwrap().iter().filter(|a| a.iter().any(|x| x.contains(&needle))).cloned().collect()
}

impl HostServices for ProcessHost {
    fn compress_embedded(
        &self,
        _: EmbeddedRequest<'_>,
        _: &dyn ProgressSink,
    ) -> Result<Option<EmbeddedResult>, CodecError> {
        Ok(None)
    }

    fn run_tool(
        &self,
        inv: &ToolInvocation,
        sink: &dyn ProgressSink,
        on_line: Option<&(dyn Fn(&str) + Sync)>,
    ) -> Result<ToolOutput, CodecError> {
        INVOCATIONS.lock().unwrap().push(inv.args.iter().map(|a| a.to_string_lossy().into_owned()).collect());
        let exe =
            find_tool(&inv.tool).ok_or_else(|| CodecError::EngineUnavailable(format!("{} not found", inv.tool)))?;
        let mut child = Command::new(exe)
            .args(&inv.args)
            .stdin(if inv.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CodecError::Tool(format!("cannot start {}: {e}", inv.tool)))?;
        if let (Some(data), Some(mut stdin)) = (inv.stdin.clone(), child.stdin.take()) {
            std::thread::spawn(move || stdin.write_all(&data));
        }
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let total_us = match inv.progress {
            ToolProgress::Ffmpeg { total_us } => total_us,
            ToolProgress::None => 0,
        };
        let started = Instant::now();
        std::thread::scope(|scope| {
            let out = scope.spawn(move || {
                let mut collected = Vec::new();
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(cb) = on_line {
                        cb(&line);
                    }
                    if total_us > 0
                        && let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<u64>().ok())
                    {
                        sink.progress((us.min(total_us) * 100 / total_us) as u8);
                    }
                    collected.extend_from_slice(line.as_bytes());
                    collected.push(b'\n');
                }
                collected
            });
            let err = scope.spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                buf
            });
            let status = loop {
                if let Some(status) = child.try_wait().map_err(|e| CodecError::Tool(e.to_string()))? {
                    break status;
                }
                let timed_out = inv.total_timeout.is_some_and(|t| started.elapsed() > t);
                if sink.is_cancelled() || timed_out {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = (out.join(), err.join());
                    return Err(if timed_out {
                        CodecError::Tool(format!("{} timed out", inv.tool))
                    } else {
                        CodecError::Cancelled
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            Ok(ToolOutput {
                exit_code: status.code().unwrap_or(-1),
                stdout: out.join().unwrap_or_default(),
                stderr: err.join().unwrap_or_default(),
            })
        })
    }

    fn tool_path(&self, tool: &str) -> Option<PathBuf> {
        find_tool(tool)
    }

    fn scratch_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }

    fn acquire_hw_video(&self) -> HwVideoPermit {
        HwVideoPermit::unlimited()
    }
}

/// Runs the bundled FFmpeg directly (fixture generation); panics with its stderr on failure.
pub fn ffmpeg(args: &[&str]) {
    let out = Command::new(find_tool("ffmpeg").expect("ffmpeg"))
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
        .args(args)
        .output()
        .expect("run ffmpeg");
    assert!(out.status.success(), "ffmpeg {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
}

/// Generates `name` in `dir` from a lavfi source graph with extra output arguments.
pub fn fixture(dir: &Path, name: &str, lavfi: &str, out_args: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let mut args = vec!["-f", "lavfi", "-i", lavfi];
    args.extend_from_slice(out_args);
    let p = path.to_string_lossy().into_owned();
    args.push(&p);
    ffmpeg(&args);
    path
}

/// A music-like stereo signal: a chord with a slow swell, so it compresses like music and draws
/// a waveform with shape.
pub fn music(seconds: u32, rate: u32) -> String {
    format!(
        "aevalsrc='(0.3*sin(2*PI*220*t)+0.2*sin(2*PI*277*t)+0.1*sin(2*PI*330*t))*(0.4+0.6*abs(sin(PI*t/4)))|\
         (0.3*sin(2*PI*221*t)+0.2*sin(2*PI*330*t))*(0.4+0.6*abs(sin(PI*t/4)))':s={rate}:d={seconds}"
    )
}

/// [`music`] over a quiet pink-noise bed: a spectrum closer to a mastered recording, so VBR
/// encoders land near their nominal rate.
pub fn song(seconds: u32, rate: u32) -> String {
    format!(
        "{}[m];anoisesrc=d={seconds}:c=pink:r={rate}:a=0.08:seed=3,aformat=channel_layouts=stereo[n];\
         [m][n]amix=inputs=2:normalize=0",
        music(seconds, rate)
    )
}

/// Stereo pink noise mixed with a tone: dense enough that encoders spend their whole bitrate.
pub fn noise(seconds: u32, rate: u32) -> String {
    format!(
        "anoisesrc=d={seconds}:c=pink:r={rate}:a=0.3:seed=7,aformat=channel_layouts=stereo[n];\
         sine=f=440:r={rate}:d={seconds},aformat=channel_layouts=stereo[s];[n][s]amix=inputs=2"
    )
}

/// What ffprobe says about a file.
#[derive(Debug, Clone)]
pub struct Probe {
    pub format_name: String,
    pub duration: f64,
    pub tags: Vec<(String, String)>,
    pub streams: Vec<Stream>,
    /// Chapter titles in order (empty string for an untitled chapter).
    pub chapters: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Stream {
    pub codec_type: String,
    pub codec_name: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub channel_layout: String,
    pub attached_pic: bool,
    pub tags: Vec<(String, String)>,
}

impl Probe {
    pub fn audio(&self) -> &Stream {
        self.streams.iter().find(|s| s.codec_type == "audio").expect("an audio stream")
    }

    pub fn pictures(&self) -> usize {
        self.streams.iter().filter(|s| s.attached_pic).count()
    }

    /// Case-insensitive tag lookup at the format or any stream level.
    pub fn tag(&self, key: &str) -> Option<String> {
        self.tags
            .iter()
            .chain(self.streams.iter().flat_map(|s| s.tags.iter()))
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
    }
}

/// Probes `path`; panics if ffprobe cannot read it.
pub fn probe(path: &Path) -> Probe {
    let out = Command::new(find_tool("ffprobe").expect("ffprobe"))
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams", "-show_chapters"])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(out.status.success(), "ffprobe {} failed: {}", path.display(), String::from_utf8_lossy(&out.stderr));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("ffprobe json");
    let tags = |v: &serde_json::Value| -> Vec<(String, String)> {
        v.get("tags")
            .and_then(|t| t.as_object())
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned())).collect())
            .unwrap_or_default()
    };
    let num = |v: Option<&serde_json::Value>| v.and_then(|x| x.as_str()).and_then(|s| s.parse::<f64>().ok());
    let format = &doc["format"];
    let streams = doc["streams"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| Stream {
                    codec_type: s["codec_type"].as_str().unwrap_or_default().to_owned(),
                    codec_name: s["codec_name"].as_str().unwrap_or_default().to_owned(),
                    sample_rate: num(s.get("sample_rate")).unwrap_or(0.0) as u32,
                    channels: s["channels"].as_u64().unwrap_or(0) as u32,
                    channel_layout: s["channel_layout"].as_str().unwrap_or_default().to_owned(),
                    attached_pic: s["disposition"]["attached_pic"].as_u64() == Some(1),
                    tags: tags(s),
                })
                .collect()
        })
        .unwrap_or_default();
    Probe {
        format_name: format["format_name"].as_str().unwrap_or_default().to_owned(),
        duration: num(format.get("duration")).unwrap_or(0.0),
        tags: tags(format),
        streams,
        chapters: doc["chapters"]
            .as_array()
            .map(|a| a.iter().map(|c| c["tags"]["title"].as_str().unwrap_or_default().to_owned()).collect())
            .unwrap_or_default(),
    }
}

/// MD5 of the decoded first audio stream, as signed 32-bit PCM so bit depth does not matter.
pub fn pcm_md5(path: &Path) -> String {
    let out = Command::new(find_tool("ffmpeg").expect("ffmpeg"))
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-c:a", "pcm_s32le", "-f", "md5", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(out.status.success(), "decode {} failed: {}", path.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Settings for one run.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    /// 0 Lossless, 1 Balanced, 2 Aggressive.
    pub intensity: Option<u16>,
    /// 0 Auto, 1 Keep, 2 Opus, 3 AAC, 4 FLAC, 5 MP3.
    pub format: Option<u16>,
    pub bitrate: Option<f64>,
    pub keep_metadata: bool,
    pub target_bytes: Option<u64>,
    /// `__preview_px`: a viewer's tile edge; `None` is a headless session (no waveform).
    pub preview_px: Option<u32>,
}

impl Opts {
    pub fn config(&self) -> ResolvedConfig {
        let mut c = ResolvedConfig::new();
        if let Some(i) = self.intensity {
            c.set(common::INTENSITY.key, ParamValue::Enum(i));
        }
        if let Some(f) = self.format {
            c.set(codec_audio::FORMAT.key, ParamValue::Enum(f));
        }
        if let Some(b) = self.bitrate {
            c.set(codec_audio::BITRATE.key, ParamValue::Number(b));
        }
        if self.keep_metadata {
            c.set(common::METADATA.key, ParamValue::Enum(1));
        }
        if let Some(t) = self.target_bytes {
            c.set(reserved::TARGET_BYTES, ParamValue::ByteSize(Some(t)));
        }
        if let Some(edge) = self.preview_px {
            c.set(reserved::PREVIEW_PX, ParamValue::Number(f64::from(edge)));
        }
        c
    }
}

/// Records everything a codec reports.
#[derive(Default)]
pub struct Recorder {
    pub progress: Mutex<Vec<u8>>,
    pub waveforms: Mutex<Vec<Vec<u8>>>,
    pub cancel: AtomicBool,
    /// Cancel as soon as progress passes this value.
    pub cancel_at: Option<u8>,
}

impl ProgressSink for Recorder {
    fn progress(&self, percent: u8) {
        self.progress.lock().unwrap().push(percent);
        if self.cancel_at.is_some_and(|at| percent >= at) {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }

    fn preview(&self, preview: Preview<'_>) {
        if let Preview::Waveform { peaks } = preview {
            self.waveforms.lock().unwrap().push(peaks.to_vec());
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

/// Result of one compression.
pub struct Run {
    pub result: Result<OutputMeta, CodecError>,
    pub sink: Recorder,
}

impl Run {
    pub fn ok(&self) -> &OutputMeta {
        match &self.result {
            Ok(m) => m,
            Err(e) => panic!("compression failed: {e}"),
        }
    }

    pub fn path(&self) -> PathBuf {
        match &self.ok().data {
            OutputData::File(p) => p.clone(),
            OutputData::Bytes(_) => panic!("audio codecs write files"),
        }
    }

    pub fn size(&self) -> u64 {
        std::fs::metadata(self.path()).expect("output exists").len()
    }

    pub fn has_note(&self, needle: &str) -> bool {
        self.ok().notes.iter().any(|n| n.contains(needle))
    }
}

/// Routes `path` through the registry exactly like the core (sniff, extension tie-break) and
/// compresses it with `opts`.
pub fn compress(path: &Path, opts: &Opts) -> Run {
    compress_with(path, opts, Recorder::default())
}

pub fn compress_with(path: &Path, opts: &Opts, sink: Recorder) -> Run {
    compress_config_with(path, &opts.config(), sink)
}

/// Compresses with a config built by the test (reserved keys `Opts` does not cover).
pub fn compress_config(path: &Path, config: &ResolvedConfig) -> Run {
    compress_config_with(path, config, Recorder::default())
}

fn compress_config_with(path: &Path, config: &ResolvedConfig, sink: Recorder) -> Run {
    codec_audio::link();
    let scratch = path
        .parent()
        .expect("parent")
        .join(format!("scratch-{}", path.file_name().expect("file name").to_string_lossy()));
    std::fs::create_dir_all(&scratch).expect("scratch dir");
    let input = InputSource::from_path(path, &scratch).expect("open input");
    let codec = route(&input);
    let result = codec.compress(&input, config, &sink);
    Run { result, sink }
}

/// The codec the registry picks for `input`, the way the core routes files.
pub fn route(input: &InputSource) -> Arc<dyn CodecPlugin> {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    let registry = REGISTRY.get_or_init(Registry::builtin);
    registry.sniff(input.header(), input.name()).expect("an audio codec claims the file").plugin.clone()
}

/// Files left in a scratch directory other than `keep`.
pub fn leftovers(dir: &Path, keep: Option<&Path>) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).filter(|p| Some(p.as_path()) != keep).collect())
        .unwrap_or_default()
}
