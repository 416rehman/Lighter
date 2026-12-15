//! On-demand media for the selected file. One source frame, a narrow filmstrip and
//! two short windows of video. All file access and sandbox calls stay off the UI thread.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

use lighter_plugin_sdk::{
    ProgressSink,
    host::{HostServices, ToolInvocation},
};

use crate::backend::{Backend, FileIndex, Preview, SurfaceData, Waker};

const FRAME_MS: u64 = 100;
const WINDOW_MS: u64 = 1200;
const THUMBNAILS: usize = 10;
const WIDTH: u32 = 96;
const HEIGHT: u32 = 54;
const NONE: u64 = u64::MAX;

/// Duration comes first. Missing visual samples never prevent editing the range.
#[derive(Debug, Default)]
pub struct TrimPreview {
    pub duration_ms: u64,
    /// Ten equal-width cells, in chronological order, for one color-image slot.
    pub filmstrip: Option<Preview>,
    /// Presentation time of the displayed sample and a 16:9 image, with padding if needed.
    pub position: Option<(u64, Preview)>,
    /// Original audio tile's normalized peak envelope. Empty until available.
    pub waveform: Vec<f32>,
}

#[derive(Default)]
pub struct TrimMedia {
    selected: Option<(FileIndex, bool)>,
    job: Option<Job>,
    loading: bool,
    preview: Option<TrimPreview>,
    windows: [Option<Window>; 2],
    pending: Option<u64>,
    last_seek: Option<u64>,
}

impl TrimMedia {
    /// Call once per panel update. Only changed requests wake the worker. Seek is a
    /// source timestamp in milliseconds, or None to request just the timeline.
    pub fn request(&mut self, backend: &dyn Backend, file: FileIndex, video: bool, seek_ms: Option<u64>, wake: &Waker) {
        if self.selected != Some((file, video)) {
            self.clear();
            self.selected = Some((file, video));
            self.job = Job::start(backend, file, video, wake.clone());
            self.loading = self.job.is_some();
        }
        let Some(job) = self.job.as_ref() else { return };
        for event in job.updates.try_iter() {
            match event {
                Update::Duration(duration_ms) => {
                    self.preview = Some(TrimPreview { duration_ms, ..Default::default() });
                    self.loading = video;
                }
                Update::Strip(strip) => {
                    self.loading = false;
                    if let Some(preview) = &mut self.preview {
                        preview.filmstrip = strip;
                    }
                }
                Update::Frames(window) => {
                    if self.pending == Some(window.start) {
                        self.pending = None;
                    }
                    self.windows.rotate_right(1);
                    self.windows[0] = Some(window);
                }
            }
        }
        let Some(preview) = &mut self.preview else { return };
        if !video {
            if preview.waveform.is_empty()
                && let Some(SurfaceData::Waveform(peaks)) = backend.surface(file)
            {
                preview.waveform = peaks.iter().map(|&v| f32::from(v) / 255.0).collect();
            }
            return;
        }
        let Some(time) = seek_ms else {
            self.last_seek = None;
            preview.position = None;
            return;
        };
        let time = time.min(preview.duration_ms - 1);
        let playing = self.last_seek.replace(time).is_some_and(|prev| (1..=250).contains(&time.saturating_sub(prev)));
        let start = time / WINDOW_MS * WINDOW_MS;
        let find = |at| self.windows.iter().flatten().find(|w| w.start == at);
        let target = if let Some(window) = find(start) {
            if let Some(sample) = window.sample(time) {
                preview.position = Some(sample);
            }
            // While the playhead advances, prepare the next window before reaching it.
            let next = start + WINDOW_MS;
            if !playing || next - time > 500 || next >= preview.duration_ms || find(next).is_some() {
                return;
            }
            next
        } else {
            start
        };
        if self.pending != Some(target) {
            self.pending = Some(target);
            job.control.seek.store(target, Ordering::Relaxed);
            let _ = job.notify.try_send(());
        }
    }

    pub fn preview(&self) -> Option<&TrimPreview> {
        self.preview.as_ref()
    }

    pub fn busy(&self) -> bool {
        self.loading || self.pending.is_some()
    }

    /// Close the panel, switch sessions, or release its memory without waiting for a process.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

struct Window {
    start: u64,
    frames: Vec<Preview>,
}

impl Window {
    fn sample(&self, time: u64) -> Option<(u64, Preview)> {
        let last = self.frames.len().checked_sub(1)?;
        let i = ((time - self.start) / FRAME_MS) as usize;
        let i = i.min(last);
        Some((self.start + i as u64 * FRAME_MS, self.frames[i].clone()))
    }
}

enum Update {
    Duration(u64),
    Strip(Option<Preview>),
    Frames(Window),
}

struct Control {
    cancelled: AtomicBool,
    seek: AtomicU64,
}

/// A thumbnail may be smaller than the source or missing with Auto start off.
pub(crate) struct SizeProbe {
    control: Arc<Control>,
    result: mpsc::Receiver<(u32, u32)>,
    pub size: Option<(u32, u32)>,
}

impl SizeProbe {
    pub fn start(backend: &dyn Backend, file: FileIndex, video: bool, wake: Waker) -> Self {
        let host = backend.host_services();
        let original = backend.original_path(file);
        let bytes = backend.input_bytes(file);
        let control = Arc::new(Control { cancelled: AtomicBool::new(false), seek: AtomicU64::new(NONE) });
        let (send, result) = mpsc::channel();
        let probe = Self { control: control.clone(), result, size: None };
        let _ = std::thread::Builder::new().name("lighter-dimensions".into()).spawn(move || {
            let read = || {
                if video {
                    let temp;
                    let path = if let Some(path) = original() {
                        path
                    } else {
                        temp = spool(&bytes?, &control)?;
                        temp.path().to_owned()
                    };
                    return Decoder::new(host.as_deref()?, &path, &control).dimensions();
                }
                if let Some(bytes) = bytes {
                    return codec_images::display::dimensions(&bytes);
                }
                let mut header = Vec::new();
                std::fs::File::open(original()?).ok()?.take(1 << 20).read_to_end(&mut header).ok()?;
                codec_images::display::dimensions(&header)
            };
            if let Some(size) = read()
                && send.send(size).is_ok()
            {
                wake.wake();
            }
        });
        probe
    }

    pub fn poll(&mut self) -> Option<(u32, u32)> {
        let size = self.result.try_recv().ok()?;
        self.size = Some(size);
        Some(size)
    }
}

impl Drop for SizeProbe {
    fn drop(&mut self) {
        self.control.cancelled.store(true, Ordering::Relaxed);
    }
}

impl ProgressSink for Control {
    fn progress(&self, _: u8) {}
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

struct Job {
    control: Arc<Control>,
    notify: mpsc::SyncSender<()>,
    updates: mpsc::Receiver<Update>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.control.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Job {
    fn start(backend: &dyn Backend, file: FileIndex, video: bool, wake: Waker) -> Option<Self> {
        let host = backend.host_services()?;
        let original = backend.original_path(file);
        let bytes = backend.input_bytes(file);
        let control = Arc::new(Control { cancelled: AtomicBool::new(false), seek: AtomicU64::new(NONE) });
        let (notify, requests) = mpsc::sync_channel(1);
        let (sender, updates) = mpsc::channel();
        let job = Self { control: control.clone(), notify, updates };
        std::thread::Builder::new()
            .name("lighter-trim".into())
            .spawn(move || {
                let send = |event| {
                    if !control.is_cancelled() && sender.send(event).is_ok() {
                        wake.wake();
                    }
                };
                // Disk originals may need a Trash lookup after overwrite. Clipboard media
                // needs a seekable source too, kept private for the lifetime of this job.
                let temp;
                let path = if let Some(path) = original() {
                    path
                } else {
                    let Some(file) = bytes.and_then(|b| spool(&b, &control)) else {
                        return send(Update::Strip(None));
                    };
                    temp = file;
                    temp.path().to_owned()
                };
                let decoder = Decoder::new(host.as_ref(), &path, &control);
                let Some(duration) = decoder.duration(video) else {
                    return send(Update::Strip(None));
                };
                send(Update::Duration(duration));
                if !video {
                    return;
                }
                let respond = || {
                    // A single latest seek replaces any queued seeks while the decoder is busy.
                    let start = control.seek.swap(NONE, Ordering::Relaxed);
                    if start != NONE && !control.is_cancelled() {
                        send(Update::Frames(decoder.frames(start)));
                    }
                };
                send(Update::Strip(decoder.strip(duration, respond)));
                while requests.recv().is_ok() && !control.is_cancelled() {
                    respond();
                }
            })
            .ok()?;
        Some(job)
    }
}

fn spool(bytes: &[u8], control: &Control) -> Option<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new().ok()?;
    for chunk in bytes.chunks(256 * 1024) {
        if control.is_cancelled() {
            return None;
        }
        file.write_all(chunk).ok()?;
    }
    Some(file)
}

struct Decoder<'a> {
    host: &'a dyn HostServices,
    path: &'a Path,
    control: &'a Control,
    gif: bool,
}

impl<'a> Decoder<'a> {
    fn new(host: &'a dyn HostServices, path: &'a Path, control: &'a Control) -> Self {
        // Clipboard and restored originals can have extensionless temporary names.
        let mut signature = [0; 6];
        let gif = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut signature)).is_ok()
            && matches!(&signature, b"GIF87a" | b"GIF89a");
        Self { host, path, control, gif }
    }

    fn input(&self, command: ToolInvocation) -> Option<ToolInvocation> {
        let path = std::path::absolute(self.path).ok()?;
        let mut arg = OsString::from("file:");
        arg.push(&path);
        // The GIF worker uses the stored delays, including zero-time updates.
        // FFmpeg otherwise adds a default pause to the probed duration.
        let command = if self.gif { command.args(["-min_delay", "0", "-default_delay", "0"]) } else { command };
        let mut command = command
            .args([
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                "mov,matroska,webm,avi,aac,aiff,flac,mp3,ogg,wav,gif",
                "-i",
            ])
            .arg(arg);
        command.read_paths.push(path);
        command.total_timeout = Some(Duration::from_secs(12));
        Some(command)
    }

    fn run(&self, cmd: ToolInvocation) -> Option<Vec<u8>> {
        // Switching selections does not wait for the old process on the UI thread,
        // but must not start another decoder until the old one has really exited.
        static DECODER: Mutex<()> = Mutex::new(());
        let _guard = DECODER.lock().unwrap_or_else(|e| e.into_inner());
        if self.control.is_cancelled() {
            return None;
        }
        let out = self.host.run_tool(&cmd, self.control, None).ok()?;
        (out.exit_code == 0 && !out.stdout.is_empty()).then_some(out.stdout)
    }

    fn dimensions(&self) -> Option<(u32, u32)> {
        let cmd = self.input(ToolInvocation::new("ffprobe").args([
            "-v",
            "error",
            "-select_streams",
            "V",
            "-show_streams",
            "-of",
            "json",
        ]))?;
        codec_video::display_dimensions(&self.run(cmd)?)
    }

    fn duration(&self, video: bool) -> Option<u64> {
        let cmd = self.input(ToolInvocation::new("ffprobe").args([
            "-v",
            "error",
            "-select_streams",
            if video { "V:0" } else { "a:0" },
            "-show_entries",
            "format=duration:stream=codec_type,duration",
            "-of",
            "json",
        ]))?;
        duration_ms(&self.run(cmd)?)
    }

    fn samples(&self, start: u64, count: usize, filter: &str) -> Option<Vec<u8>> {
        let cmd =
            ToolInvocation::new("ffmpeg").args(["-nostdin", "-v", "error", "-threads", "2", "-filter_threads", "1"]);
        let seek = |cmd: ToolInvocation| cmd.arg("-ss").arg(format!("{}.{:03}", start / 1000, start % 1000));
        // GIF frames can depend on earlier frames and span a seek point. Seek after
        // composition and time sampling so a held frame is still visible.
        let cmd = if self.gif { seek(self.input(cmd)?) } else { self.input(seek(cmd))? };
        let cmd = cmd
            .args(["-map", "0:V:0", "-an", "-sn", "-dn", "-frames:v"])
            .arg(count.to_string())
            .args(["-vf", filter, "-threads", "1", "-f", "rawvideo", "pipe:1"]);
        self.run(cmd)
    }

    fn frames(&self, start: u64) -> Window {
        let filter = "fps=10:start_time=0:round=up,scale=320:180:force_original_aspect_ratio=decrease:reset_sar=1,\
                      pad=320:180:(ow-iw)/2:(oh-ih)/2,format=rgba";
        let data = self.samples(start, (WINDOW_MS / FRAME_MS) as usize, filter).unwrap_or_default();
        let frames = data
            .chunks_exact(320 * 180 * 4)
            .map(|rgba| Preview { width: 320, height: 180, rgba: rgba.into() })
            .collect();
        Window { start, frames }
    }

    fn strip(&self, duration: u64, respond: impl Fn()) -> Option<Preview> {
        const FILTER: &str = "scale=96:54:force_original_aspect_ratio=increase:reset_sar=1,crop=96:54,format=rgba";
        let data = if self.gif || duration <= 20_000 {
            // One launch for short clips. Sample by presentation time, not frame count.
            let filter = format!("fps={}/{duration}:start_time=0:round=up,{FILTER}", THUMBNAILS * 1000);
            self.samples(0, THUMBNAILS, &filter)?
        } else {
            // Never scan hours of video. Seek to each interval independently, yielding
            // to playhead requests between thumbnails.
            let mut data = Vec::new();
            for i in 0..THUMBNAILS as u64 {
                respond();
                let at = (duration / THUMBNAILS as u64) * i;
                data.extend(self.samples(at, 1, FILTER)?);
            }
            data
        };
        compose_strip(&data)
    }
}

fn duration_ms(json: &[u8]) -> Option<u64> {
    let data: serde_json::Value = serde_json::from_slice(json).ok()?;
    let stream = data.get("streams")?.as_array()?.first()?;
    [&data["format"], stream].into_iter().find_map(|entry| {
        let seconds = entry.get("duration")?.as_str()?.parse::<f64>().ok()?;
        let ms = (seconds * 1000.0).round();
        (ms >= 1.0 && ms < (u64::MAX / 2) as f64).then_some(ms as u64)
    })
}

fn compose_strip(data: &[u8]) -> Option<Preview> {
    let row = WIDTH as usize * 4;
    let size = row * HEIGHT as usize;
    let count = data.len() / size;
    if count == 0 || data.len() != count * size || count > THUMBNAILS {
        return None;
    }
    // A short final frame may round away. Hold the last real thumbnail through the end.
    let mut pixels = Vec::with_capacity(size * THUMBNAILS);
    for y in 0..HEIGHT as usize {
        for i in 0..THUMBNAILS {
            let offset = i.min(count - 1) * size + y * row;
            pixels.extend_from_slice(&data[offset..offset + row]);
        }
    }
    Some(Preview { width: WIDTH * THUMBNAILS as u32, height: HEIGHT, rgba: pixels.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::NoBackend;
    use lighter_plugin_sdk::host::NoHost;

    #[test]
    fn gif_timing_is_shared_by_probe_and_preview_even_for_pasted_files() {
        let control = Control { seek: AtomicU64::new(NONE), cancelled: AtomicBool::new(false) };
        let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\0\xff".to_vec();
        for delay in [1, 1, 0, 3, 1] {
            gif.extend_from_slice(&[0x21, 0xf9, 4, 4, delay, 0, 0, 0]);
            gif.extend_from_slice(b",\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0");
        }
        gif.push(0x3b);
        let file = spool(&gif, &control).unwrap();
        let decoder = Decoder::new(&NoHost, file.path(), &control);
        for tool in ["ffprobe", "ffmpeg"] {
            let cmd = decoder.input(ToolInvocation::new(tool)).unwrap();
            let before_input = cmd.args.iter().take_while(|arg| *arg != "-i").collect::<Vec<_>>();
            assert!(before_input.windows(2).any(|args| args[0] == "-min_delay" && args[1] == "0"));
            assert!(before_input.windows(2).any(|args| args[0] == "-default_delay" && args[1] == "0"));
        }
        let audio = spool(b"RIFF\0\0\0\0WAVE", &control).unwrap();
        let decoder = Decoder::new(&NoHost, audio.path(), &control);
        let cmd = decoder.input(ToolInvocation::new("ffprobe")).unwrap();
        assert!(!cmd.args.iter().any(|arg| arg == "-min_delay" || arg == "-default_delay"));
    }

    #[test]
    fn require_a_matching_stream_and_a_finite_nonzero_duration() {
        assert_eq!(duration_ms(br#"{"streams":[{}],"format":{"duration":"1.0026"}}"#), Some(1003));
        assert_eq!(duration_ms(br#"{"streams":[{"duration":"2.5"}],"format":{"duration":"N/A"}}"#), Some(2500));
        assert_eq!(duration_ms(br#"{"streams":[],"format":{"duration":"3"}}"#), None);
        for invalid in ["NaN", "inf", "-1", "0", "N/A"] {
            let s = format!(r#"{{"streams":[{{}}],"format":{{"duration":"{invalid}"}}}}"#);
            assert_eq!(duration_ms(s.as_bytes()), None);
        }
    }

    #[test]
    fn filmstrip_is_row_major_and_holds_the_last_available_frame() {
        let size = (WIDTH * HEIGHT * 4) as usize;
        let mut bytes = vec![20; 2 * size];
        bytes[size..].fill(91);
        let strip = compose_strip(&bytes).unwrap();
        assert_eq!(strip.rgba.len(), size * THUMBNAILS);
        for row in strip.rgba.chunks_exact(strip.width as usize * 4) {
            assert!(row[..WIDTH as usize * 4].iter().all(|&x| x == 20));
            assert!(row[WIDTH as usize * 4..].iter().all(|&x| x == 91));
        }
        assert!(compose_strip(&[]).is_none());
        assert!(compose_strip(&bytes[1..]).is_none());
    }

    #[test]
    fn seeks_coalesce_use_the_cached_window_and_cancel_on_selection_change() {
        let control = Arc::new(Control { seek: AtomicU64::new(NONE), cancelled: AtomicBool::new(false) });
        let (notify, requests) = mpsc::sync_channel(1);
        let (sender, updates) = mpsc::channel();
        let mut media = TrimMedia {
            selected: Some((5, true)),
            job: Some(Job { control: control.clone(), notify, updates }),
            ..Default::default()
        };
        sender.send(Update::Duration(10_000)).unwrap();
        sender.send(Update::Strip(None)).unwrap();
        let wake = Waker::new(|| {});
        for ms in 0..=2500 {
            media.request(&NoBackend, 5, true, Some(ms), &wake);
        }
        assert_eq!(requests.try_iter().count(), 1);
        assert_eq!(control.seek.load(Ordering::Relaxed), 2400);
        assert!(media.busy());
        let pixel = Preview { width: 1, height: 1, rgba: Arc::from([5, 6, 7, 255]) };
        sender.send(Update::Frames(Window { start: 2400, frames: vec![pixel; 12] })).unwrap();
        media.request(&NoBackend, 5, true, Some(2680), &wake);
        assert_eq!(media.preview().unwrap().position.as_ref().unwrap().0, 2600);
        assert!(!media.busy());
        media.request(&NoBackend, 6, true, None, &wake);
        assert!(control.is_cancelled());
        assert!(media.preview().is_none());
        assert!(!media.busy());
    }
}
