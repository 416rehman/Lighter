//! Renderer selection happens off the window thread. In automatic mode an untested
//! driver first draws a scene in a short-lived process with no access to the live session.
//! A failed proof leaves the CPU presenter running. Only a proven GPU replaces it.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use winit::event_loop::OwnedDisplayHandle;

use crate::layout::{Point, Rect};
use crate::raster::Raster;
use crate::render::{GpuContext, OFFSCREEN_FORMAT, Offscreen, PREFERRED_FORMAT, RenderError, Renderer};
use crate::scene::{FieldParams, Layer, Scene, WindowShape};
use crate::text::TextSystem;
use crate::theme::{color, typo};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Auto,
    Cpu,
    Gpu,
    Software,
}

impl Mode {
    pub(crate) fn selected() -> Self {
        match std::env::var("LIGHTER_RENDERER").as_deref() {
            Ok("cpu") => Self::Cpu,
            Ok("gpu") => Self::Gpu,
            Ok("gpu-software") => Self::Software,
            _ => Self::Auto,
        }
    }

    fn accepts(self, software: bool, headless: bool) -> bool {
        match self {
            Self::Cpu => false,
            Self::Gpu => !software,
            Self::Software => software,
            Self::Auto => headless || !software,
        }
    }
}

pub(crate) fn software(info: &wgpu::AdapterInfo) -> bool {
    let name = info.name.to_ascii_lowercase();
    info.device_type == wgpu::DeviceType::Cpu
        || (info.vendor == 0x1414 && info.device == 0x8c)
        || ["basic render driver", "llvmpipe", "lavapipe", "softpipe", "swiftshader"]
            .iter()
            .any(|driver| name.contains(driver))
}

fn identity(info: &wgpu::AdapterInfo) -> String {
    format!(
        "{:?} {:04x}:{:04x} {} {} {}",
        info.backend, info.vendor, info.device, info.name, info.driver, info.driver_info
    )
}

fn unavailable(message: &str) -> RenderError {
    RenderError::NoAdapter(message.into())
}

fn backend_from_identity(id: &str) -> Option<wgpu::Backends> {
    if id.starts_with("Vulkan ") {
        Some(wgpu::Backends::VULKAN)
    } else if id.starts_with("Gl ") {
        Some(wgpu::Backends::GL)
    } else if id.starts_with("Dx12 ") {
        Some(wgpu::Backends::DX12)
    } else if id.starts_with("Metal ") {
        Some(wgpu::Backends::METAL)
    } else {
        None
    }
}

fn backends_for_eligible(eligible: &[String], allowed: wgpu::Backends) -> wgpu::Backends {
    let mut selected = wgpu::Backends::empty();
    for id in eligible {
        if let Some(backend) = backend_from_identity(id) {
            selected |= backend;
        }
    }
    let matched = selected & allowed;
    if matched.is_empty() { allowed } else { matched }
}

fn finalize_probe_reports(reports: &mut Vec<Report>, success: bool) {
    if !success
        && let Some(report) = reports.last_mut()
        && report.detail == "opening"
    {
        report.passed = false;
        report.detail = "probe process stopped".into();
    }
    reports.retain(|report| report.detail != "opening");
}

pub(crate) fn headless() -> Result<GpuContext, RenderError> {
    let mode = Mode::selected();
    if mode == Mode::Cpu {
        return Err(unavailable("LIGHTER_RENDERER=cpu"));
    }
    for stage in GpuContext::backend_stages(GpuContext::allowed_backends()) {
        let (instance, adapters) = GpuContext::candidates_for(None, stage);
        for adapter in adapters {
            if mode.accepts(software(&adapter.get_info()), true) {
                match GpuContext::from_adapter(instance.clone(), adapter) {
                    Ok(gpu) => return Ok(gpu),
                    Err(error) => tracing::warn!(%error, "skipping incompatible adapter"),
                }
            }
        }
    }
    Err(unavailable("no compatible headless adapter"))
}

fn pipelines(gpu: &GpuContext, format: wgpu::TextureFormat) -> Result<Renderer, RenderError> {
    let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let renderer = Renderer::new(gpu, format);
    let invalid = pollster::block_on(validation.pop());
    let allocation = pollster::block_on(memory.pop());
    match invalid.or(allocation) {
        Some(error) => Err(RenderError::Device(error.to_string())),
        None => Ok(renderer),
    }
}

fn canary() -> (Scene, Raster) {
    let mut scene = Scene::new();
    scene.begin((256, 96), 1.0, 0.75, WindowShape::Os);
    let area = Rect::new(0.0, 0.0, 256.0, 96.0);
    scene.rect(Layer::Surface, area, color::CANVAS_BASE, 0.0);
    scene.field(
        Layer::Surface,
        area,
        FieldParams {
            pitch: 14.0,
            radius: 1.0,
            contraction: 0.0,
            gain: 1.0,
            lens: Point::default(),
            lens_strength: 0.0,
            intro: 1.0,
            center: Point::new(128.0, 48.0),
            radii: (128.0, 48.0),
            knockout: None,
            still: false,
        },
        color::PRIMARY_INK.fade(0.16),
    );
    scene.hline(Layer::Content, 8.0, 248.0, 71.0, color::HAIRLINE_1, 1.0);
    scene.circle(Layer::Content, Point::new(38.0, 48.0), 9.5, color::PRIMARY_INK);
    scene.shadow(Layer::Content, Rect::new(62.0, 32.0, 116.0, 26.0), 3.0, color::CANVAS_BASE);
    let mut text = TextSystem::new();
    text.draw(&mut scene, Layer::Overlay, "Lighter", &typo::BODY, color::PRIMARY_INK, Point::new(62.0, 40.0));
    let mut raster = Raster::with_threads(1);
    raster.upload_glyphs(&text.take_uploads());
    raster.draw(&scene);
    (scene, raster)
}

fn check_adapter(gpu: &GpuContext) -> Result<u8, RenderError> {
    let (scene, raster) = canary();
    let mut renderer = pipelines(gpu, OFFSCREEN_FORMAT)?;
    renderer.upload_glyphs(gpu, raster.atlas_uploads());
    let target = Offscreen::new(gpu, 256, 96);
    renderer.draw(gpu, &target.view, &scene, false);
    let pixels = target.read_premultiplied(gpu)?;
    let mut max = 0;
    for (pixel, &cpu) in pixels.chunks_exact(4).zip(&raster.frame().pixels) {
        let [b, g, r, a] = cpu.to_le_bytes();
        for (&actual, expected) in pixel.iter().zip([r, g, b, a]) {
            max = max.max(actual.abs_diff(expected));
        }
    }
    if max > 4 || pixels.len() != 256 * 96 * 4 {
        return Err(RenderError::Readback(format!("canary differed by {max}")));
    }
    Ok(max)
}

#[derive(Serialize, Deserialize)]
struct Report {
    adapter: String,
    passed: bool,
    detail: String,
}

/// Internal child process. Emit the identity before contacting the device, so the parent
/// can tell which driver caused a crash or a timeout even without a result line.
pub fn gpu_probe() -> anyhow::Result<()> {
    let mode = Mode::selected();
    if mode == Mode::Cpu {
        return Ok(());
    }
    for stage in GpuContext::backend_stages(GpuContext::allowed_backends()) {
        #[cfg(all(unix, not(target_os = "macos")))]
        let display = if stage.intersects(wgpu::Backends::GL) {
            winit::event_loop::EventLoop::new().ok().map(|l| l.owned_display_handle())
        } else {
            None
        };
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let display = None;
        let (instance, adapters) = GpuContext::candidates_for(display, stage);
        for adapter in adapters {
            let info = adapter.get_info();
            let mut report = Report { adapter: identity(&info), passed: false, detail: "opening".into() };
            if !mode.accepts(software(&info), false) {
                report.detail = "excluded by renderer policy".into();
            } else {
                let mut out = std::io::stdout().lock();
                writeln!(out, "{}", serde_json::to_string(&report)?)?;
                out.flush()?;
                drop(out);
                match GpuContext::from_adapter(instance.clone(), adapter).and_then(|gpu| check_adapter(&gpu)) {
                    Ok(max) => {
                        report.passed = true;
                        report.detail = format!("maximum channel difference {max}");
                    }
                    Err(error) => report.detail = error.to_string(),
                }
            }
            let mut out = std::io::stdout().lock();
            writeln!(out, "{}", serde_json::to_string(&report)?)?;
            out.flush()?;
            if report.passed {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn probe() -> std::io::Result<Vec<Report>> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg("--gpu-probe").stdout(Stdio::piped()).stdin(Stdio::null());
    if std::env::var_os("LIGHTER_LOG").is_none() {
        command.stderr(Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let stream = child.stdout.take().expect("piped output");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Ok(report) = serde_json::from_str::<Report>(&line)
                && tx.send(report).is_err()
            {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut reports = Vec::new();
    let status = loop {
        while let Ok(report) = rx.try_recv() {
            reports.push(report);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let reap_deadline = Instant::now() + Duration::from_millis(500);
                break loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break Some(status),
                        Ok(None) if Instant::now() < reap_deadline => std::thread::sleep(Duration::from_millis(15)),
                        _ => break None,
                    }
                };
            }
        }
    };
    let drain_end = Instant::now() + Duration::from_millis(250);
    while let Ok(report) = rx.try_recv() {
        reports.push(report);
    }
    while let Some(left) = drain_end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(report) => reports.push(report),
            Err(_) => break,
        }
    }
    let success = status.is_some_and(|s| s.success());
    if !success {
        tracing::warn!(?status, "GPU probe crashed or timed out");
    }
    finalize_probe_reports(&mut reports, success);
    Ok(reports)
}

/// Run before single-instance claiming or worker startup. An offline machine only needs the
/// CPU result. The optional hardware probe is isolated like normal first contact.
fn idle_frame(shape: WindowShape) -> f64 {
    use crate::backend::{NoBackend, Waker};
    use crate::ui::{Ui, UiOptions};
    let options = UiOptions { shape, os_border: shape == WindowShape::Os, ..UiOptions::default() };
    let mut ui = Ui::new(Box::new(NoBackend), TextSystem::new(), options, Waker::new(|| {}), 0.0);
    ui.set_size((920.0, 336.0), 1.0);
    ui.skip_intro();
    let mut scene = Scene::new();
    let mut raster = Raster::new();
    let start = Instant::now();
    ui.update(0.0);
    ui.build(&mut scene, (920, 336));
    raster.upload_glyphs(&ui.take_glyph_uploads());
    std::hint::black_box(raster.draw(&scene));
    start.elapsed().as_secs_f64() * 1000.0
}

pub fn self_test() -> anyhow::Result<()> {
    let (_, raster) = canary();
    let frame = raster.frame();
    anyhow::ensure!(
        frame.pixels.len() == 256 * 96 && frame.pixels[48 * 256 + 38] == 0xfff4f4f5,
        "CPU raster check failed"
    );
    let mode = Mode::selected();
    let (fingerprint, reports) = if mode == Mode::Cpu { (None, Vec::new()) } else { (fingerprint(), probe()?) };
    let gpu = reports.iter().find(|entry| entry.passed);
    let presenter = if cfg!(windows) {
        "GDI"
    } else if cfg!(target_os = "macos") {
        "CALayer"
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        "wl_shm"
    } else {
        "XPutImage"
    };
    let shape = if cfg!(windows) {
        WindowShape::Os
    } else {
        WindowShape::Shader { radius: crate::theme::geometry::CORNER_RADIUS }
    };
    println!(
        "{}",
        serde_json::json!({
            "cpu":"ok", "renderer":gpu.map_or("CPU",|r|&r.adapter),
            "mode":format!("{mode:?}"),"presenter":presenter,"window_shape":format!("{shape:?}"),
            "fingerprint":fingerprint,"record":Record::load(),"cpu_frame_920x336_ms":idle_frame(shape),
            "adapters":reports, "version":env!("CARGO_PKG_VERSION")
        })
    );
    Ok(())
}

#[cfg(windows)]
fn fingerprint() -> Option<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice, IDXGIFactory1};
    use windows_core::Interface;
    // SAFETY: the factory and each adapter are scoped COM references on this thread.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut parts = Vec::new();
    for index in 0.. {
        // SAFETY: an out-of-range index returns DXGI_ERROR_NOT_FOUND.
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: the adapter is alive, IDXGIDevice::IID is a constant GUID.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 || (desc.VendorId, desc.DeviceId) == (0x1414, 0x8c) {
            continue;
        }
        let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or_default();
        parts.push(format!("{}:{}:{}:{driver}", desc.VendorId, desc.DeviceId, desc.SubSysId));
    }
    if parts.is_empty() {
        return None;
    }
    if let Some(root) = std::env::var_os("SystemRoot")
        && let Ok(modified) = fs::metadata(PathBuf::from(root).join("System32/ntdll.dll")).and_then(|f| f.modified())
    {
        parts.push(format!("{modified:?}"));
    }
    Some(parts.join("/"))
}

#[cfg(target_os = "macos")]
fn fingerprint() -> Option<String> {
    let os = fs::metadata("/System/Library/CoreServices/SystemVersion.plist").and_then(|f| f.modified()).ok();
    Some(format!("Metal {os:?}"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn fingerprint() -> Option<String> {
    let mut parts = Vec::new();
    for node in fs::read_dir("/dev/dri").into_iter().flatten().flatten() {
        if node.file_name().to_string_lossy().starts_with("renderD") {
            let root = PathBuf::from("/sys/class/drm").join(node.file_name()).join("device");
            parts.push(format!(
                "{:?}:{}:{}",
                node.file_name(),
                fs::read_to_string(root.join("vendor")).unwrap_or_default(),
                fs::read_to_string(root.join("device")).unwrap_or_default()
            ));
        }
    }
    for node in ["/dev/nvidiactl", "/dev/dxg"] {
        if std::path::Path::new(node).exists() {
            parts.push(node.to_owned());
        }
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default());
    for root in ["/etc/vulkan/icd.d", "/usr/share/vulkan/icd.d"] {
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
            if let Ok(metadata) = entry.metadata() {
                parts.push(format!("{:?}:{}:{:?}", entry.path(), metadata.len(), metadata.modified()));
            }
        }
    }
    parts.sort();
    Some(parts.join("/"))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(default)]
    version: String,
    fingerprint: String,
    last_ok: Option<String>,
    attempt: Option<(u32, String)>,
    bad: Vec<String>,
    no_eligible: bool,
    failed: Option<(String, u8)>,
}

impl Record {
    fn path() -> Option<PathBuf> {
        Some(crate::platform::window_state_path()?.with_file_name("renderer.json"))
    }

    fn load() -> Option<Self> {
        Self::path().and_then(|p| fs::read(p).ok()).and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
    }

    fn matches_current(&self, fingerprint: &str) -> bool {
        self.fingerprint == fingerprint && self.version == env!("CARGO_PKG_VERSION")
    }

    fn read(fingerprint: String) -> Self {
        Self::from_cached(Self::load(), fingerprint, std::process::id())
    }

    fn from_cached(cached: Option<Self>, fingerprint: String, pid: u32) -> Self {
        let mut record = cached.filter(|r| r.matches_current(&fingerprint)).unwrap_or_else(|| Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            fingerprint,
            ..Default::default()
        });
        if let Some((attempt_pid, id)) = record.attempt.take()
            && attempt_pid != pid
        {
            record.reject(id, false);
        }
        record
    }

    fn save(&self) {
        let Some(path) = Self::path() else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        let tmp = dir.join(format!(".renderer.{}.tmp", std::process::id()));
        if let Ok(data) = serde_json::to_vec(self)
            && fs::create_dir_all(dir).is_ok()
            && fs::write(&tmp, data).is_ok()
            && fs::rename(&tmp, path).is_err()
        {
            let _ = fs::remove_file(tmp);
        }
    }

    fn reject(&mut self, id: String, permanent: bool) {
        self.last_ok = None;
        let count = self.failed.take().filter(|(last, _)| *last == id).map_or(1, |(_, n)| n.saturating_add(1));
        if (permanent || count >= 2) && !self.bad.contains(&id) {
            self.bad.push(id.clone());
        }
        self.failed = Some((id, count));
    }

    pub(crate) fn complete(mut self, success: bool, permanent: bool) {
        let Some((_, id)) = self.attempt.take() else {
            return;
        };
        if success {
            self.last_ok = Some(id);
            self.failed = None;
            self.no_eligible = false;
        } else {
            self.reject(id, permanent);
        }
        let _ = std::thread::Builder::new().name("lighter-renderer-state".into()).spawn(move || self.save());
    }
}

pub(crate) struct Prepared {
    pub gpu: GpuContext,
    pub renderer: Renderer,
    pub record: Option<Record>,
}

pub(crate) fn initialize(display: OwnedDisplayHandle) -> Result<Prepared, RenderError> {
    let mode = Mode::selected();
    if mode == Mode::Cpu {
        return Err(unavailable("forced CPU"));
    }
    let allowed = GpuContext::allowed_backends();
    let mut eligible = Vec::new();
    let mut state = None;
    if mode == Mode::Auto {
        let fingerprint = fingerprint().ok_or_else(|| unavailable("no hardware GPU"))?;
        let mut record = Record::read(fingerprint);
        if record.no_eligible {
            return Err(unavailable("no eligible driver for this machine"));
        }
        if let Some(last) = &record.last_ok {
            tracing::debug!(adapter = %last, "using cached GPU adapter");
            eligible.push(last.clone());
        } else {
            tracing::debug!("running isolated GPU probe");
            for report in probe().map_err(|e| RenderError::Device(e.to_string()))? {
                if report.passed && !record.bad.contains(&report.adapter) {
                    eligible.push(report.adapter);
                } else if report.detail != "excluded by renderer policy" && !report.passed {
                    tracing::warn!(adapter=%report.adapter,reason=%report.detail,"isolated GPU check failed");
                    record.reject(report.adapter, true);
                }
            }
            tracing::debug!(eligible_count = eligible.len(), "isolated GPU probe finished");
        }
        if eligible.is_empty() {
            record.no_eligible = true;
            record.save();
            return Err(unavailable("no adapter passed the isolated rendering test"));
        }
        record.attempt = Some((std::process::id(), eligible[0].clone()));
        record.save();
        state = Some(record);
    } else if mode == Mode::Gpu
        && let Some(key) = fingerprint()
    {
        state = Some(Record { version: env!("CARGO_PKG_VERSION").to_owned(), fingerprint: key, ..Default::default() });
    }
    let target_backends = if mode == Mode::Auto { backends_for_eligible(&eligible, allowed) } else { allowed };
    let stages = GpuContext::backend_stages(target_backends);
    tracing::debug!(?mode, ?target_backends, stage_count = stages.len(), "enumerating GPU adapters");
    for stage in stages {
        let stage_display = stage.intersects(wgpu::Backends::GL).then(|| display.clone());
        let (instance, adapters) = GpuContext::candidates_for(stage_display, stage);
        for adapter in adapters {
            let info = adapter.get_info();
            let id = identity(&info);
            if !mode.accepts(software(&info), false) || (mode == Mode::Auto && !eligible.contains(&id)) {
                continue;
            }
            if let Some(record) = state.as_mut() {
                record.attempt = Some((std::process::id(), id.clone()));
                record.save();
            }
            tracing::debug!(?stage, adapter = %id, "opening GPU adapter");
            crate::app::mark("gpu_adapter");
            let opened = GpuContext::from_adapter(instance.clone(), adapter).and_then(|gpu| {
                crate::app::mark("gpu_device");
                let renderer = pipelines(&gpu, PREFERRED_FORMAT)?;
                crate::app::mark("gpu_pipelines");
                Ok((gpu, renderer))
            });
            match opened {
                Ok((gpu, renderer)) => return Ok(Prepared { gpu, renderer, record: state }),
                Err(error) => {
                    tracing::warn!(%error,%id,"GPU rejected");
                    if let Some(record) = state.as_mut() {
                        record.reject(id, false);
                    }
                }
            }
        }
    }
    if let Some(mut record) = state {
        record.attempt = None;
        record.last_ok = None;
        record.save();
    }
    Err(unavailable("no adapter initialized"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_is_only_a_test_oracle() {
        assert!(!Mode::Auto.accepts(true, false));
        assert!(Mode::Auto.accepts(true, true));
        assert!(Mode::Software.accepts(true, false));
        assert!(!Mode::Software.accepts(false, true));
        assert!(!Mode::Gpu.accepts(true, true));
        assert!(!Mode::Cpu.accepts(false, false));
    }

    #[test]
    fn repeated_driver_failures_exclude_only_that_driver() {
        let mut state = Record { last_ok: Some("gpu1".into()), ..Default::default() };
        state.reject("gpu1".into(), false);
        assert!(state.last_ok.is_none());
        assert!(state.bad.is_empty());
        state.reject("gpu1".into(), false);
        assert_eq!(state.bad, ["gpu1"]);
    }

    #[test]
    fn backends_for_eligible_selects_only_needed_backends() {
        let linux_all = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        assert_eq!(
            backends_for_eligible(&["Vulkan 10de:2684 NVIDIA GeForce".into()], linux_all),
            wgpu::Backends::VULKAN
        );
        assert_eq!(backends_for_eligible(&["Gl 0000:0000 Mesa Iris".into()], linux_all), wgpu::Backends::GL);
        assert_eq!(
            backends_for_eligible(&["Vulkan 1002:744c AMD Radeon".into(), "Gl 0000:0000 Mesa".into()], linux_all),
            linux_all
        );
        assert_eq!(backends_for_eligible(&["Unknown".into()], linux_all), linux_all);
    }

    #[test]
    fn finalize_probe_reports_marks_interrupted_adapter_without_clobbering_passed() {
        let mut reports = vec![
            Report { adapter: "gpu1".into(), passed: false, detail: "opening".into() },
            Report { adapter: "gpu1".into(), passed: true, detail: "maximum channel difference 0".into() },
            Report { adapter: "gpu2".into(), passed: false, detail: "opening".into() },
        ];
        finalize_probe_reports(&mut reports, false);
        assert_eq!(reports.len(), 2);
        assert!(reports[0].passed);
        assert_eq!(reports[0].detail, "maximum channel difference 0");
        assert!(!reports[1].passed);
        assert_eq!(reports[1].detail, "probe process stopped");

        let mut passed_only = vec![
            Report { adapter: "gpu1".into(), passed: false, detail: "opening".into() },
            Report { adapter: "gpu1".into(), passed: true, detail: "maximum channel difference 0".into() },
        ];
        finalize_probe_reports(&mut passed_only, false);
        assert_eq!(passed_only.len(), 1);
        assert!(passed_only[0].passed);
        assert_eq!(passed_only[0].detail, "maximum channel difference 0");
    }

    #[test]
    fn record_with_older_version_does_not_match_current() {
        let old = Record {
            version: "1.0.1-old".into(),
            fingerprint: "fp".into(),
            last_ok: Some("gpu1".into()),
            no_eligible: true,
            ..Default::default()
        };
        let fresh = Record::from_cached(Some(old), "fp".into(), 100);
        assert_eq!(fresh.version, env!("CARGO_PKG_VERSION"));
        assert!(!fresh.no_eligible);
        assert!(fresh.last_ok.is_none());

        let legacy: Record = serde_json::from_str(
            r#"{"fingerprint":"fp","last_ok":null,"attempt":null,"bad":[],"no_eligible":true,"failed":null}"#,
        )
        .unwrap();
        let migrated = Record::from_cached(Some(legacy), "fp".into(), 100);
        assert_eq!(migrated.version, env!("CARGO_PKG_VERSION"));
        assert!(!migrated.no_eligible);

        let current = Record {
            version: env!("CARGO_PKG_VERSION").into(),
            fingerprint: "fp".into(),
            last_ok: Some("gpu1".into()),
            ..Default::default()
        };
        let kept = Record::from_cached(Some(current), "fp".into(), 100);
        assert_eq!(kept.last_ok.as_deref(), Some("gpu1"));
    }
}
