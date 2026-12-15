//! Demand decoding for the split loupe. A worker owns all file I/O, Trash lookup and scoring.
//! Native-only image decoders and video go through the same constrained tool host as encodes.

use std::io::Read;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use codec_images::{RgbaImage, display, quality, svg};
use lighter_plugin_sdk::{
    ProgressSink,
    host::{HostServices, ToolInvocation},
};

use crate::backend::{Backend, FileIndex, FileInfo, Preview, SurfaceData, SurfaceKind, Waker};

const EDGE: u32 = 2048;
const MAX_INPUT: u64 = 512 << 20;
// The loupe and ready tiles share the same upper bound on live decoders.
static DECODER: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct Comparison {
    pub images: [Preview; 2],
    pub score: Option<f32>,
}

struct Cancel(Arc<AtomicBool>);

impl ProgressSink for Cancel {
    fn progress(&self, _: u8) {}
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

pub(super) struct Job<T = Result<Comparison, String>> {
    pub receiver: mpsc::Receiver<T>,
    stop: Arc<AtomicBool>,
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Job {
    pub fn start(backend: &dyn Backend, file: FileIndex, info: &FileInfo, wake: Waker) -> Result<Self, String> {
        let (tx, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Cancel(stop.clone());
        let input = backend.input_bytes(file);
        let original = backend.original_path(file);
        let fallback = backend.surface(file);
        let result = backend.output_bytes(file);
        let output = backend.output_path(file);
        let optimal = info.bytes_out == Some(info.bytes_in) && output.is_none() && result.is_none();
        let video = info.kind == SurfaceKind::Video;
        let score = info.ssim;
        let host = backend.host_services();
        let ext = info.name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
        std::thread::Builder::new()
            .name("lighter-compare".into())
            .spawn(move || {
                let render = || {
                    // One decode at a time even if Space is pressed on several large files quickly.
                    let _guard = DECODER.lock().unwrap_or_else(|e| e.into_inner());
                    if cancel.is_cancelled() {
                        return Err("Comparison cancelled".into());
                    }
                    let decoder = Decoder { host: host.as_deref(), cancel: &cancel, video };
                    let left = decoder.decode(original(), input, &ext).or_else(|err| {
                        let Some(SurfaceData::Image(p)) = fallback else { return Err(err) };
                        RgbaImage::from_raw(p.width, p.height, p.rgba.to_vec()).ok_or(err)
                    })?;
                    if cancel.is_cancelled() {
                        return Err("Comparison cancelled".into());
                    }
                    if optimal {
                        let left = as_preview(left);
                        return Ok(Comparison { images: [left.clone(), left], score: Some(100.0) });
                    }
                    let out_ext = result
                        .as_ref()
                        .map(|r| r.extension.clone())
                        .or_else(|| output.as_ref()?.extension()?.to_str().map(str::to_lowercase))
                        .unwrap_or(ext);
                    let right = decoder.decode(output, result.map(|r| r.bytes), &out_ext)?;
                    if cancel.is_cancelled() {
                        return Err("Comparison cancelled".into());
                    }
                    let score = score.or_else(|| {
                        (left.dimensions() == right.dimensions()).then(|| quality::ssimulacra2(&left, &right))
                    });
                    Ok(Comparison { images: [as_preview(left), as_preview(right)], score })
                };
                if tx.send(render()).is_ok() {
                    wake.wake();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { receiver, stop })
    }
}

/// Decode the source off the window thread when there's no compressor preview,
/// such as a new result or a file waiting for manual start.
pub(super) fn thumbnails(
    backend: &dyn Backend,
    files: &[FileIndex],
    edge: u32,
    wake: Waker,
) -> Option<Job<(FileIndex, Preview)>> {
    let inputs: Vec<_> = files
        .iter()
        .filter_map(|&file| {
            let info = backend.file(file)?;
            if !info.kind.is_visual() {
                return None;
            }
            let ext = info.name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
            Some((file, backend.original_path(file), backend.input_bytes(file), ext, info.kind == SurfaceKind::Video))
        })
        .collect();
    if inputs.is_empty() {
        return None;
    }
    let (tx, receiver) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = Cancel(stop.clone());
    let host = backend.host_services();
    std::thread::Builder::new()
        .name("lighter-thumbnails".into())
        .spawn(move || {
            for (file, original, bytes, ext, video) in inputs {
                let decoder = Decoder { host: host.as_deref(), cancel: &cancel, video };
                let image = {
                    let _guard = DECODER.lock().unwrap_or_else(|e| e.into_inner());
                    if cancel.is_cancelled() {
                        break;
                    }
                    let Ok(image) = decoder.decode(original(), bytes, &ext) else { continue };
                    display::fit(image, edge)
                };
                if tx.send((file, as_preview(image))).is_err() {
                    break;
                }
                wake.wake();
            }
        })
        .ok()?;
    Some(Job { receiver, stop })
}

pub(super) fn as_preview(image: RgbaImage) -> Preview {
    Preview { width: image.width(), height: image.height(), rgba: image.into_raw().into() }
}

struct Decoder<'a> {
    host: Option<&'a dyn HostServices>,
    cancel: &'a Cancel,
    video: bool,
}

impl Decoder<'_> {
    fn decode(&self, path: Option<PathBuf>, bytes: Option<Arc<[u8]>>, ext: &str) -> Result<RgbaImage, String> {
        // A video conversion can have a GIF on the result side of the split.
        if self.video && !ext.eq_ignore_ascii_case("gif") {
            return self.frame(path, bytes);
        }
        let data = match bytes.as_deref() {
            Some(bytes) => std::borrow::Cow::Borrowed(bytes),
            None => {
                let path = path.as_ref().ok_or("Missing image")?;
                let mut buf = Vec::new();
                std::fs::File::open(path)
                    .and_then(|f| f.take(MAX_INPUT + 1).read_to_end(&mut buf))
                    .map_err(|e| e.to_string())?;
                std::borrow::Cow::Owned(buf)
            }
        };
        if data.len() as u64 > MAX_INPUT {
            return Err("Image too large to compare".into());
        }
        if matches!(ext, "svg" | "svgz") {
            return svg::decode_for_display(&data, EDGE).map_err(|e| e.to_string());
        }
        match display::decode_for_display(&data, ext) {
            Ok(image) => Ok(display::fit(image, EDGE)),
            Err(display::DisplayError::NeedsSandbox(_)) => self.frame(path, bytes),
            Err(e) => Err(e.to_string()),
        }
    }

    fn frame(&self, path: Option<PathBuf>, bytes: Option<Arc<[u8]>>) -> Result<RgbaImage, String> {
        let host = self.host.ok_or("Video decoder unavailable")?;
        let mut cmd = ToolInvocation::new("ffmpeg").args([
            "-nostdin",
            "-v",
            "error",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-protocol_whitelist",
            if path.is_some() { "file" } else { "pipe" },
            "-format_whitelist",
            "mov,matroska,webm,avi,heif,image2pipe,avif",
            "-i",
        ]);
        if let Some(path) = path {
            cmd.args.push(path.as_os_str().to_owned());
            cmd.read_paths.push(path);
        } else {
            cmd.args.push("pipe:0".into());
            cmd.stdin = Some(bytes.ok_or("Missing media")?.to_vec());
        }
        // Both sides decode the first presentation frame. Seeking to a keyframe would
        // compare different moments after a GOP change.
        cmd = cmd.args([
            "-map",
            "0:V:0",
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            "scale=w=min(2048\\,iw):h=min(2048\\,ih):force_original_aspect_ratio=decrease:flags=area,format=rgba",
            "-threads",
            "1",
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
        cmd.total_timeout = Some(Duration::from_secs(30));
        let result = host.run_tool(&cmd, self.cancel, None).map_err(|e| e.to_string())?;
        if result.exit_code != 0 || result.stdout.is_empty() {
            tracing::debug!(why = %String::from_utf8_lossy(&result.stderr), "loupe frame failed");
            return Err("Cannot read the comparison frame".into());
        }
        display::decode_for_display(&result.stdout, "png").map_err(|e| e.to_string())
    }
}
