//! The windowed app: winit event loop, wgpu surface, frame pacing, window placement and modes,
//! accessibility adapter.
//!
//! `main` starts font loading and OS settings reads before the event loop exists.
//! The hidden window gets its platform styling, saved position and AccessKit adapter
//! before the first CPU frame ([`crate::raster`]) reaches the platform's
//! [`FramePresenter`](platform::FramePresenter), so the window appears with the IDLE
//! composition already in it. Only then does the GPU device (and pipeline compilation) start
//! on its thread; until it is ready the CPU keeps drawing. The GPU's frames draw at the last
//! CPU frame's time until the presenter is released after the second of them, so the takeover
//! changes no pixel. Opening files and interacting with a session is independent of GPU
//! availability. On device loss, the CPU draws the live session while the GPU retries.
//!
//! Rendering is event-driven: a frame is produced only after input, a backend wake, or while
//! [`Ui::needs_frame`] reports motion. With Mailbox presentation the loop paces frames at the
//! monitor's refresh rate; with FIFO the swapchain paces them. A live resize renders inside
//! `Resized` itself so the window and its content change size together.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, Touch, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WKey, KeyCode, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, ResizeDirection, Window, WindowId};

use crate::backend::{Backend, Waker};
use crate::layout::compartment::WindowMode;
use crate::layout::{Point, Rect};
use crate::motion::Clock;
use crate::platform::transfer::{ClipboardContent, Transfer};
use crate::platform::window_state::{self, Entry, WindowState, Writer};
use crate::platform::{self, DesktopRect, FramePresenter, Monitor, Settings};
use crate::raster::Raster;
use crate::render::{GpuContext, RenderError, Renderer, choose_present_mode, choose_surface_format, surface_extent};
use crate::renderer_state::{self, Mode, Prepared, Record};
use crate::scene::{Scene, WindowShape};
use crate::text::TextSystem;
use crate::theme::geometry;
use crate::ui::{Command, CursorShape, Key, Modifiers, PointerKind, ResizeDir, TextField, Ui, UiAction, UiOptions};

/// Events delivered to the loop from other threads.
#[derive(Debug)]
pub enum AppEvent {
    Accessibility(accesskit_winit::Event),
    /// The backend, the drag walker or the font loader has news.
    Wake,
    /// The GPU device and pipelines finished initialising on their thread.
    GpuReady,
    Picked(Vec<PathBuf>, bool),
    OutputFolderPicked(Option<PathBuf>),
    ClearBatchConfirmed,
    CombinePdfDone(Option<Result<PathBuf, String>>),
    /// OS settings, read off the UI thread (start, focus, change notifications).
    Settings(Settings),
    /// The OS says a setting changed: re-read them all off the UI thread.
    SettingsChanged,
    /// A native menu command (macOS).
    Menu(Command),
    /// The Windows non-client hook (strip, edges and dots are non-client there).
    #[cfg(target_os = "windows")]
    Nc(platform::NcEvent),
    /// Another process asked this instance for something (`crate::instance`).
    Remote(Remote),
    /// Text went on the clipboard (`Err` says why not).
    Copied(Result<(), String>),
    Paste(Result<Option<ClipboardContent>, String>),
    CheckClipboard(ClipboardContent, String, u64),
    ClipboardUnchanged(ClipboardContent, String),
    ClipboardWritten(Result<String, String>),
    Message(String),
    DragEnded,
}

/// A request from another process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// Add these files and folders to the session, and come forward.
    Open(Vec<PathBuf>),
    /// Come forward.
    Focus,
}

/// What `lighter-app`'s `main` plugs into the window ([`run_with`]).
#[derive(Default)]
pub struct Hooks {
    /// The physical size of the work area of the window's monitor, whenever it changes.
    pub work_area: Option<Box<dyn Fn(u32, u32)>>,
    /// Gets a proxy once the event loop exists, to deliver [`AppEvent::Remote`].
    pub proxy: Option<Box<dyn FnOnce(EventLoopProxy<AppEvent>)>>,
}

impl From<accesskit_winit::Event> for AppEvent {
    fn from(e: accesskit_winit::Event) -> Self {
        AppEvent::Accessibility(e)
    }
}

/// Diagnostics selected with `LIGHTER_UI_PROBE` (results go to `LIGHTER_UI_PROBE_OUT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeKind {
    /// Process start → window visible → first frame presented, then exit.
    Startup,
    /// Count frames and memory while idle for 3 s, then exit.
    Idle,
    /// Synthetic pointer motion for 3 s; frame intervals, then exit.
    Pacing,
    /// Destroy the app's GPU device and test CPU recovery and a fresh GPU device.
    Switch,
    /// Measure the live engine with a known number of input files.
    Compress,
    /// Times every `Resized` that changes the size (swapchain reconfiguration plus the frame
    /// rendered inside the event) until the window closes; drive the resize from outside.
    Resize,
    /// Opens the compartment at 0.5 s and closes it at 2 s; records the window frames the
    /// presentation requested, then exits at 3.5 s.
    Compartment,
}

impl ProbeKind {
    pub fn from_env() -> Option<ProbeKind> {
        match std::env::var("LIGHTER_UI_PROBE").ok()?.as_str() {
            "startup" => Some(ProbeKind::Startup),
            "idle" => Some(ProbeKind::Idle),
            "pacing" => Some(ProbeKind::Pacing),
            "switch" => Some(ProbeKind::Switch),
            "compress" => Some(ProbeKind::Compress),
            "resize" => Some(ProbeKind::Resize),
            "compartment" => Some(ProbeKind::Compartment),
            _ => None,
        }
    }
}

struct Probe {
    kind: ProbeKind,
    minimized_baseline: bool,
    started: Option<Instant>,
    frames: u64,
    intervals: Vec<f64>,
    gpu_ms: Vec<f64>,
    /// Idle probe: 0 settling, 1 trimmed and counting, 2 one extra frame requested.
    /// Compartment probe: 0 waiting, 1 open, 2 closed.
    stage: u8,
    cpu_at_trim: Option<Duration>,
    /// Resize probe: CPU time of each frame rendered inside `Resized`, and the sizes seen.
    resize_ms: Vec<f64>,
    resize_sizes: Vec<(u32, u32)>,
    /// Compartment probe: every frame request (ms since start, logical work-area rect).
    frames_requested: Vec<(f64, Rect)>,
    done: bool,
    report: Vec<(String, String)>,
}

impl Probe {
    fn new(kind: ProbeKind) -> Probe {
        Probe {
            kind,
            minimized_baseline: false,
            started: None,
            frames: 0,
            intervals: Vec::new(),
            gpu_ms: Vec::new(),
            stage: 0,
            cpu_at_trim: None,
            resize_ms: Vec::new(),
            resize_sizes: Vec::new(),
            frames_requested: Vec::new(),
            done: false,
            report: Vec::new(),
        }
    }

    fn push(&mut self, key: &str, value: impl ToString) {
        self.report.push((key.to_owned(), value.to_string()));
    }

    fn write(&self) {
        let body: Vec<String> = self.report.iter().map(|(k, v)| format!("  \"{k}\": {v}")).collect();
        let json = format!("{{\n{}\n}}\n", body.join(",\n"));
        match std::env::var_os("LIGHTER_UI_PROBE_OUT") {
            Some(path) => {
                if let Err(err) = std::fs::write(&path, json) {
                    tracing::error!(%err, "cannot write probe output");
                }
            }
            None => eprint!("{json}"),
        }
    }

    fn record_frames(&mut self, elapsed: Duration) {
        let mut times = self.intervals.clone();
        times.sort_by(f64::total_cmp);
        self.push("elapsed_ms", format!("{:.3}", elapsed.as_secs_f64() * 1e3));
        self.push("frames", times.len());
        self.push("fps", format!("{:.3}", times.len() as f64 / elapsed.as_secs_f64().max(0.001)));
        let p99 = times.get(times.len().saturating_sub(1) * 99 / 100).copied().unwrap_or_default();
        self.push("interval_p99_ms", format!("{p99:.3}"));
        let mut start = 0;
        let mut sum = 0.0;
        let mut minimum = usize::MAX;
        for (end, dt) in self.intervals.iter().enumerate() {
            sum += dt;
            while sum >= 1000.0 {
                minimum = minimum.min(end + 1 - start);
                sum -= self.intervals[start];
                start += 1;
            }
        }
        if minimum != usize::MAX {
            self.push("min_frames_per_second", minimum);
        }
    }

    /// Writes the resize distribution (on exit).
    fn finish_resize(&mut self) {
        let mut v = self.resize_ms.clone();
        v.sort_by(f64::total_cmp);
        let pct = |q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
        self.push("resize_frames", v.len());
        self.push("resize_frame_p50_ms", format!("{:.3}", pct(0.5)));
        self.push("resize_frame_p95_ms", format!("{:.3}", pct(0.95)));
        self.push("resize_frame_p99_ms", format!("{:.3}", pct(0.99)));
        self.push("resize_frame_max_ms", format!("{:.3}", v.last().copied().unwrap_or(0.0)));
        let sizes: Vec<String> = self.resize_sizes.iter().map(|(w, h)| format!("[{w}, {h}]")).collect();
        let distinct = {
            let mut s = self.resize_sizes.clone();
            s.dedup();
            s.len()
        };
        self.push("resize_sizes_distinct", distinct);
        self.push(
            "resize_sizes_last",
            format!("[{}]", sizes.iter().rev().take(4).cloned().collect::<Vec<_>>().join(", ")),
        );
        self.done = true;
        self.write();
    }
}

type GpuInit = mpsc::Receiver<GpuResult>;

enum GpuPoll {
    Pending(GpuInit),
    Ready(Result<Box<Prepared>, String>),
}

fn poll_gpu_init(rx: GpuInit) -> GpuPoll {
    match rx.try_recv() {
        Ok(Ok(prepared)) => GpuPoll::Ready(Ok(Box::new(prepared))),
        Ok(Err(err)) => GpuPoll::Ready(Err(err.to_string())),
        Err(mpsc::TryRecvError::Empty) => GpuPoll::Pending(rx),
        Err(mpsc::TryRecvError::Disconnected) => GpuPoll::Ready(Err("GPU thread stopped".to_string())),
    }
}

const A11Y_INTERVAL: Duration = Duration::from_millis(250);
/// Back-off before asking a busy or hidden swapchain for another image.
const SURFACE_RETRY: Duration = Duration::from_millis(100);
/// Placement memory is written this long after the last move or resize.
const SAVE_DELAY: Duration = Duration::from_millis(600);
/// Frame pacing stays off this long after a resize, so the window and its content stay in
/// step while the user drags an edge.
const RESIZE_UNPACED: Duration = Duration::from_millis(150);

/// Startup milestones (ms since process creation), reported by the startup probe.
static MARKS: Mutex<Vec<(&'static str, f64)>> = Mutex::new(Vec::new());

/// Records a startup milestone for the startup probe.
pub fn mark(name: &'static str) {
    if let Some(t) = platform::since_process_start() {
        record_mark(name, t);
    }
}

fn record_mark(name: &'static str, since_start: Duration) {
    if let Ok(mut marks) = MARKS.lock() {
        marks.push((name, since_start.as_secs_f64() * 1e3));
    }
}

type GpuResult = Result<Prepared, RenderError>;

/// Work started before the event loop (fonts, OS settings) and the GPU device + pipelines,
/// started once the window is on screen. The GPU and settings threads wake the loop through
/// `notify`.
pub struct Startup {
    text: mpsc::Receiver<TextSystem>,
    settings: mpsc::Receiver<Settings>,
    notify: Arc<Mutex<Option<EventLoopProxy<AppEvent>>>>,
    /// Window creation's COM, OLE and UI Automation state, set up off the UI thread; released
    /// once the window exists.
    #[cfg(target_os = "windows")]
    warm_up: Option<platform::WarmUp>,
}

impl Startup {
    pub fn begin() -> Startup {
        let (ttx, text) = mpsc::channel();
        let (stx, settings) = mpsc::channel();
        let notify: Arc<Mutex<Option<EventLoopProxy<AppEvent>>>> = Arc::new(Mutex::new(None));
        let settings_notify = notify.clone();
        mark("startup");
        #[cfg(target_os = "windows")]
        let warm_up = Some(platform::warm_up());
        spawn("lighter-fonts-init", move || {
            let text = TextSystem::new();
            mark("fonts");
            let _ = ttx.send(text);
        });
        spawn("lighter-settings", move || {
            let settings = platform::read_settings();
            let _ = stx.send(settings);
            // Too late for the first frame: the loop applies it when it arrives.
            if let Ok(proxy) = settings_notify.lock()
                && let Some(proxy) = proxy.as_ref()
            {
                let _ = proxy.send_event(AppEvent::Settings(settings));
            }
        });
        Startup {
            text,
            settings,
            notify,
            #[cfg(target_os = "windows")]
            warm_up,
        }
    }

    /// Lets the worker threads wake `event_loop` when they finish.
    fn connect(&self, event_loop: &EventLoop<AppEvent>) {
        if let Ok(mut slot) = self.notify.lock() {
            *slot = Some(event_loop.create_proxy());
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.into()).spawn(f) {
        tracing::error!(%err, name, "cannot start thread");
    }
}

/// Re-reads the OS settings on a short-lived thread (reading can block: registry, `gsettings`).
fn reread_settings(proxy: &EventLoopProxy<AppEvent>) {
    let proxy = Mutex::new(proxy.clone());
    spawn("lighter-settings", move || {
        let settings = platform::read_settings();
        if let Ok(p) = proxy.lock() {
            let _ = p.send_event(AppEvent::Settings(settings));
        }
    });
}

struct Surface {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    view_format: wgpu::TextureFormat,
}

/// Placement memory: the parsed file, its writer, and the last frame of a normal window.
struct Placement {
    state: WindowState,
    writer: Option<Writer>,
    /// Save once this passes (600 ms after the last move or resize).
    save_at: Option<Instant>,
    /// The last Normal-mode frame (placement space of `monitor`), saved while maximized or
    /// snapped so a relaunch restores the window the user had.
    last_normal: Option<(window_state::MonitorKey, Rect)>,
}

pub struct App {
    proxy: EventLoopProxy<AppEvent>,
    wake_pending: Arc<AtomicBool>,
    clock: Clock,
    startup: Option<Startup>,
    backend: Option<Box<dyn Backend>>,
    open_paths: Vec<PathBuf>,
    // The Wayland seat belongs to the window. Release it before dropping the window.
    transfer: Option<Transfer>,
    window: Option<Arc<Window>>,
    #[cfg(target_os = "windows")]
    hwnd: Option<isize>,
    #[cfg(target_os = "windows")]
    nc: Option<platform::NcHook>,
    gpu: Option<GpuContext>,
    renderer: Option<Renderer>,
    surface: Option<Surface>,
    /// The CPU renderer always owns the glyph atlas. Its framebuffer is released once
    /// two GPU presents have succeeded, and rebuilt on demand after a loss.
    raster: Option<Raster>,
    /// Shows the CPU frames; released once the GPU has presented twice.
    presenter: Option<FramePresenter>,
    /// Scene time of the last CPU frame: the GPU draws at it while the presenter remains, so
    /// the field's breathing does not move at the takeover.
    handover_time: Option<f32>,
    gpu_frames: u64,
    gpu_init: Option<GpuInit>,
    gpu_record: Option<Record>,
    gpu_failures: usize,
    gpu_retry: Option<Instant>,
    proof_started: Option<Instant>,
    surface_failures: u8,
    /// A CPU frame reached the screen, and when (since process start).
    cpu_frame_shown: bool,
    first_pixels_at: Option<Duration>,
    ui: Option<Ui>,
    a11y: Option<accesskit_winit::Adapter>,
    a11y_sent: u64,
    a11y_at: Option<Instant>,
    scene: Scene,
    dirty: bool,
    /// The compositor reports the window fully covered (macOS, X11, Wayland).
    occluded: bool,
    /// Minimized: the client area is 0 × 0 (Windows reports minimizing only this way).
    minimized: bool,
    /// After the swapchain could not hand out an image (timeout, occluded, validation),
    /// the next attempt waits until then instead of spinning.
    retry_at: Option<Instant>,
    /// Monitor the refresh interval was read from; re-read only when it changes.
    monitor: Option<winit::monitor::MonitorHandle>,
    /// The window's monitor as placement sees it (work area, units), refreshed on every move
    /// and resize.
    placement_monitor: Option<Monitor>,
    frame_interval: Duration,
    last_frame: Option<Instant>,
    /// Mailbox pacing: when the next frame is due. Advancing it by whole refresh intervals
    /// (rather than from the last present) keeps the cadence exact despite wake-up latency.
    next_due: Option<Instant>,
    /// The last `Resized` the user caused; pacing is off for 150 ms after it.
    resized_at: Option<Instant>,
    /// The client size the last compartment frame request produced: its `Resized` is an echo
    /// (already rendered at that size, paced as usual).
    frame_size: Option<PhysicalSize<u32>>,
    last_activity: Instant,
    trimmed: bool,
    cells_stale: bool,
    picker_open: bool,
    placement: Placement,
    /// The window was placed while hidden; its DPI change (if any) is not a user's move.
    placing: bool,
    /// Touch and pen contacts that are down, and the kind each pointer id was seen as.
    contacts: Vec<u64>,
    pointer_kinds: HashMap<u64, PointerKind>,
    /// IME state handed to the window (allowed, caret).
    ime: Option<TextField>,
    settings: Settings,
    #[cfg(target_os = "macos")]
    menus_built: bool,
    probe: Option<Probe>,
    visible_at: Option<Duration>,
    error: Option<String>,
    /// [`Hooks::work_area`], with the size it was last given.
    work_area: Option<Box<dyn Fn(u32, u32)>>,
    work_area_sent: Option<(u32, u32)>,
}

impl App {
    pub fn new(
        event_loop: &EventLoop<AppEvent>,
        startup: Startup,
        backend: Box<dyn Backend>,
        open_paths: Vec<PathBuf>,
    ) -> App {
        let path = platform::window_state_path();
        let state = path.as_deref().map(window_state::load).unwrap_or_default();
        App {
            proxy: event_loop.create_proxy(),
            wake_pending: Arc::new(AtomicBool::new(false)),
            clock: Clock::new(),
            startup: Some(startup),
            backend: Some(backend),
            open_paths,
            transfer: None,
            window: None,
            #[cfg(target_os = "windows")]
            hwnd: None,
            #[cfg(target_os = "windows")]
            nc: None,
            gpu: None,
            renderer: None,
            surface: None,
            raster: None,
            presenter: None,
            handover_time: None,
            gpu_frames: 0,
            gpu_init: None,
            gpu_record: None,
            gpu_failures: 0,
            gpu_retry: None,
            proof_started: None,
            surface_failures: 0,
            cpu_frame_shown: false,
            first_pixels_at: None,
            ui: None,
            a11y: None,
            a11y_sent: 0,
            a11y_at: None,
            scene: Scene::new(),
            dirty: true,
            occluded: false,
            minimized: false,
            retry_at: None,
            monitor: None,
            placement_monitor: None,
            frame_interval: Duration::from_micros(8_333),
            last_frame: None,
            next_due: None,
            resized_at: None,
            frame_size: None,
            last_activity: Instant::now(),
            trimmed: false,
            cells_stale: true,
            picker_open: false,
            placement: Placement { state, writer: path.map(Writer::spawn), save_at: None, last_normal: None },
            placing: false,
            contacts: Vec::new(),
            pointer_kinds: HashMap::new(),
            ime: None,
            settings: Settings::default(),
            #[cfg(target_os = "macos")]
            menus_built: false,
            probe: ProbeKind::from_env().map(Probe::new),
            visible_at: None,
            error: None,
            work_area: None,
            work_area_sent: None,
        }
    }

    /// The first fatal window or event-loop error, if the app had to exit.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn waker(&self) -> Waker {
        let proxy = Mutex::new(self.proxy.clone());
        let pending = self.wake_pending.clone();
        Waker::new(move || {
            if !pending.swap(true, Ordering::AcqRel)
                && let Ok(p) = proxy.lock()
            {
                let _ = p.send_event(AppEvent::Wake);
            }
        })
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let (w, h) = geometry::WINDOW_DEFAULT;
        let (mw, mh) = geometry::WINDOW_MIN;
        let mut attrs = Window::default_attributes()
            .with_title("Lighter")
            .with_inner_size(LogicalSize::new(w, h))
            .with_min_inner_size(LogicalSize::new(mw, mh))
            .with_visible(false)
            .with_resizable(true);
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            let (small_icon, big_icon) = platform::app_icons();
            // Shown without activation, then activated (`platform::activate`): its frame is
            // on screen before activation's IME and text-service setup.
            attrs = attrs
                .with_window_icon(small_icon)
                .with_taskbar_icon(big_icon)
                .with_decorations(false)
                .with_undecorated_shadow(true)
                .with_class_name("LighterSlab")
                .with_active(false);
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{ActiveEventLoopExtMacOS, WindowAttributesExtMacOS};
            event_loop.set_allows_automatic_window_tabbing(false);
            attrs = attrs
                .with_transparent(true)
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true)
                .with_titlebar_buttons_hidden(true);
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // One name for both: the Wayland app_id and the X11 WM_CLASS, matching
            // `StartupWMClass` in lighter.desktop.
            use winit::platform::x11::WindowAttributesExtX11;
            const APP_ID: &str = "io.github.lighter_app.lighter";
            attrs = WindowAttributesExtX11::with_name(attrs, APP_ID, APP_ID);
            // X11 taskbars and Alt+Tab read `_NET_WM_ICON`; Wayland shells take the icon from
            // the .desktop entry the app_id names, and winit ignores this there.
            const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/window-icon.rgba"));
            const ICON_SIZE: u32 = 64;
            let icon = winit::window::Icon::from_rgba(ICON.to_vec(), ICON_SIZE, ICON_SIZE).ok();
            attrs = attrs.with_window_icon(icon).with_decorations(false).with_transparent(true);
        }
        mark("event_loop");
        let window = Arc::new(event_loop.create_window(attrs).map_err(|e| e.to_string())?);
        mark("window_created");
        #[cfg(target_os = "windows")]
        if let Some(s) = self.startup.as_mut() {
            s.warm_up = None;
        }
        self.window = Some(window.clone());

        #[cfg(target_os = "windows")]
        {
            let hwnd = platform::hwnd(&window);
            if hwnd != 0 {
                platform::set_class_icons(hwnd);
                platform::set_background_brush(hwnd, crate::theme::color::CANVAS_BASE);
                self.hwnd = Some(hwnd);
            }
            let proxy = Mutex::new(self.proxy.clone());
            self.nc = platform::NcHook::install(&window, move |e| {
                if let Ok(p) = proxy.lock() {
                    let _ = p.send_event(AppEvent::Nc(e));
                }
            });
            platform::disable_press_feedback(&window);
            let proxy = Mutex::new(self.proxy.clone());
            platform::watch_settings(move || {
                if let Ok(p) = proxy.lock() {
                    let _ = p.send_event(AppEvent::SettingsChanged);
                }
            });
        }
        let maximized = self.place(&window);
        mark("placed");
        // AccessKit must see the window before it is shown.
        self.a11y = Some(accesskit_winit::Adapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone()));
        mark("accesskit");
        // Windows 10 has no DWM corners: square window, border drawn by the shader.
        #[cfg(target_os = "windows")]
        let os_border = self.hwnd.is_some_and(|h| platform::apply_window_style(h, crate::theme::color::HAIRLINE_1));
        #[cfg(not(target_os = "windows"))]
        let os_border = false;
        self.create_ui(&window, os_border)?;
        self.update_placement();
        mark("ui");
        // The first frame goes into the window before it is shown, so it appears with it.
        self.presenter = FramePresenter::new(&window);
        self.raster = Some(Raster::new());
        if self.presenter.is_some() {
            self.draw_cpu_frame();
            mark("cpu_frame");
        }
        if maximized {
            // Maximized on the monitor it was placed on, the placed rect as its restore rect
            // (winit's `set_maximized` on a hidden Windows window would flash it).
            #[cfg(target_os = "windows")]
            platform::show_maximized(&window);
            #[cfg(not(target_os = "windows"))]
            window.set_maximized(true);
        }
        window.set_visible(true);
        mark("window_visible");
        self.visible_at = platform::since_process_start();
        self.note_first_pixels();
        // The first frame is up: show any launch paths, bind transfers, then overlap GPU init with activation.
        self.startup = None;
        if let Some(ui) = self.ui.as_mut()
            && !self.open_paths.is_empty()
        {
            ui.open_paths(std::mem::take(&mut self.open_paths));
            self.dirty = true;
        }
        self.monitor = window.current_monitor();
        self.frame_interval = refresh_interval(&window);
        self.placement_monitor = platform::window_monitor(&window);
        self.after_show(&window);
        self.transfer = Some(Transfer::new(&window));
        self.start_gpu(event_loop);
        #[cfg(unix)]
        if self.probe.is_none() {
            spawn("lighter-shell", platform::register_shell);
        }
        #[cfg(target_os = "windows")]
        platform::activate(&window);
        mark("activated");
        Ok(())
    }

    /// Builds the interface for the hidden window, so its first frame can be in the window
    /// when it appears: size, scale, mode, OS settings and text zoom, the intro already played
    /// (a cold start shows the settled composition; the intro plays when IDLE returns).
    fn create_ui(&mut self, window: &Window, os_border: bool) -> Result<(), String> {
        let startup = self.startup.as_ref().ok_or("startup already finished")?;
        let text = startup.text.recv().map_err(|e| e.to_string())?;
        if let Ok(settings) = startup.settings.recv_timeout(Duration::from_millis(50)) {
            self.settings = settings;
        }
        // Windows windows are opaque; elsewhere the corners are cut by the shader if the GPU
        // surface can present alpha, which `init_gpu` confirms.
        #[cfg(target_os = "windows")]
        let shape = WindowShape::Os;
        #[cfg(not(target_os = "windows"))]
        let shape = WindowShape::Shader { radius: geometry::CORNER_RADIUS };
        let backend = self.backend.take().ok_or("backend already consumed")?;
        let options = UiOptions { shape, os_border, ..UiOptions::default() };
        let mut ui = Ui::new(backend, text, options, self.waker(), self.clock.now());
        ui.skip_intro();
        ui.set_renderer_name("CPU".into());
        let fonts_waker = self.waker();
        ui.text_system().set_fonts_loaded_callback(Arc::new(move || fonts_waker.wake()));
        ui.set_text_zoom(self.placement.state.zoom);
        apply_settings(&mut ui, &self.settings);
        ui.set_window_mode(platform::window_mode(window));
        sync_viewport(&mut ui, window, window.inner_size(), 0);
        self.ui = Some(ui);
        Ok(())
    }

    /// Showing the window may change its size (shown maximized) and mode: the frame is drawn
    /// again for it. Otherwise it is presented again only if showing did not paint it.
    fn after_show(&mut self, window: &Window) {
        if let Some(ui) = self.ui.as_mut() {
            ui.set_window_mode(platform::window_mode(window));
        }
        let size = window.inner_size();
        let drawn = self.raster.as_ref().map(|r| (r.frame().width, r.frame().height));
        if drawn != Some((size.width, size.height)) {
            self.resize(size);
            if !self.hidden() {
                self.draw_cpu_frame();
            }
        } else if let (Some(p), Some(r)) = (self.presenter.as_mut(), self.raster.as_ref())
            && p.shown_at().is_none()
        {
            p.present(window, r.frame());
            self.note_first_pixels();
        }
    }

    /// Paint the current session. The same renderer runs before, during and after GPU init.
    fn draw_cpu_frame(&mut self) -> bool {
        let (Some(ui), Some(raster), Some(presenter), Some(window)) =
            (self.ui.as_mut(), self.raster.as_mut(), self.presenter.as_mut(), self.window.as_ref())
        else {
            return false;
        };
        let size = window.inner_size();
        let extent = sync_viewport(ui, window, size, 0);
        ui.build(&mut self.scene, extent);
        raster.upload_glyphs(&ui.take_glyph_uploads());
        #[cfg(target_os = "windows")]
        if let Some(nc) = self.nc.as_ref() {
            nc.update(ui.size(), ui.hit_params());
        }
        let uploads = ui.take_preview_uploads();
        let size = if ui.has_previews() { ui.preview_atlas_size() } else { 0 };
        raster.upload_previews(size, &uploads);
        let reduced = ui.options().reduced_motion;
        let (cells, perm) = ui.raster_data();
        let damage = raster.draw_session(&self.scene, cells, perm, reduced);
        presenter.present_damage(window, raster.frame(), &damage);
        self.handover_time = Some(self.scene.time);
        self.note_first_pixels();
        true
    }

    /// Records the moment a CPU frame first reached the visible window (on Windows, inside
    /// `ShowWindow`, which paints it).
    fn note_first_pixels(&mut self) {
        if self.cpu_frame_shown {
            return;
        }
        let Some(at) = self.presenter.as_ref().and_then(FramePresenter::shown_at) else { return };
        self.cpu_frame_shown = true;
        self.first_pixels_at = platform::since_process_start().map(|now| now.saturating_sub(at.elapsed()));
        if let Some(t) = self.first_pixels_at {
            record_mark("first_pixels", t);
        }
    }

    /// Places the hidden window: the remembered frame for this monitor setup on
    /// the monitor under the pointer, else the first-run rect. Applied before the window is
    /// shown, so it appears once, in place, at the target DPI. Returns whether it is to be
    /// shown maximized.
    fn place(&mut self, window: &Window) -> bool {
        let monitors = platform::monitors(window);
        let under_pointer = platform::cursor_position(window).and_then(|(x, y)| platform::monitor_at(&monitors, x, y));
        let Some(m) = under_pointer.or_else(|| platform::window_monitor(window)).or(monitors.first().copied()) else {
            return false;
        };
        let keys: Vec<_> = monitors.iter().map(Monitor::key).collect();
        let restore = self.placement.state.lookup(&window_state::setup_key(&keys), &m.key());
        let (rect, maximized) = window_state::placement(restore, m.logical_work());
        tracing::info!(?restore, ?rect, maximized, scale = m.scale, "placing the window");
        let Some(current) = platform::window_frame(window) else {
            // Wayland: the compositor places windows; only the size is restored.
            let _ = window.request_inner_size(LogicalSize::new(rect.w, rect.h));
            return maximized;
        };
        let target = m.to_desktop(rect);
        self.placing = true;
        // Moving onto a monitor of another DPI rescales the window; the exact frame is applied
        // once it is there.
        platform::set_frame(window, DesktopRect { w: current.w, h: current.h, ..target });
        platform::set_frame(window, target);
        self.placement.last_normal = Some((m.key(), rect));
        maximized
    }

    fn start_gpu(&mut self, event_loop: &ActiveEventLoop) {
        if Mode::selected() == Mode::Cpu || self.gpu_init.is_some() || self.gpu.is_some() {
            return;
        }
        let display = event_loop.owned_display_handle();
        let proxy = self.proxy.clone();
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new().name("lighter-gpu-init".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| renderer_state::initialize(display)))
                .unwrap_or_else(|_| Err(RenderError::Device("driver initialization panicked".into())));
            if tx.send(result).is_ok() {
                let _ = proxy.send_event(AppEvent::GpuReady);
            }
        }) {
            Ok(_) => {
                tracing::debug!("starting background GPU initialization");
                self.gpu_init = Some(rx);
            }
            Err(err) => {
                tracing::error!(%err, name = "lighter-gpu-init", "cannot start thread");
            }
        }
    }

    fn init_gpu(&mut self, prepared: Prepared) -> Result<(), String> {
        let window = self.window.clone().ok_or("no window")?;
        let Prepared { gpu, mut renderer, record } = prepared;
        let _ = gpu.wake_on_loss.set(self.waker());
        self.gpu_record = record;
        mark("gpu_joined");
        let surface = gpu.instance.create_surface(window.clone()).map_err(|e| e.to_string())?;
        if !gpu.adapter.is_surface_supported(&surface) {
            return Err("the GPU adapter cannot present to this window".into());
        }
        let caps = surface.get_capabilities(&gpu.adapter);
        let (format, view_format) = choose_surface_format(&caps).ok_or("surface reports no formats")?;
        let present_mode = choose_present_mode(&caps);
        let (extent, _) = surface_extent((window.inner_size().width, window.inner_size().height), gpu.max_texture);

        #[cfg(target_os = "windows")]
        let (shape, alpha_mode) = (WindowShape::Os, wgpu::CompositeAlphaMode::Opaque);
        #[cfg(not(target_os = "windows"))]
        let (shape, alpha_mode) = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
            (WindowShape::Shader { radius: geometry::CORNER_RADIUS }, wgpu::CompositeAlphaMode::PreMultiplied)
        } else {
            (WindowShape::Os, caps.alpha_modes.first().copied().unwrap_or(wgpu::CompositeAlphaMode::Auto))
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: Default::default(),
            width: extent.0,
            height: extent.1,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: if view_format == format { vec![] } else { vec![view_format] },
        };
        surface.configure(&gpu.device, &config);
        if renderer.format() != view_format {
            renderer = Renderer::new(&gpu, view_format);
        }
        if self.probe.as_ref().is_some_and(|p| p.kind == ProbeKind::Pacing) {
            renderer.set_profiling(true);
        }
        tracing::info!(adapter = %gpu.adapter_name(), ?format, ?present_mode, "GPU ready");

        let ui = self.ui.as_mut().ok_or("no interface")?;
        let os_border = ui.options().os_border;
        ui.set_window_shape(shape, os_border);
        ui.set_preview_atlas_limit(gpu.max_texture);
        ui.set_renderer_name(gpu.adapter_name());
        if let Some(raster) = self.raster.as_ref() {
            renderer.upload_glyphs(&gpu, raster.atlas_uploads());
        }
        ui.reset_preview_residency();
        self.cells_stale = true;
        self.gpu_frames = 0;
        self.proof_started = None;
        self.surface_failures = 0;

        self.surface = Some(Surface { surface, config, view_format });
        self.gpu = Some(gpu);
        self.renderer = Some(renderer);
        // A window beyond the texture limit lays out at the surface's factor.
        self.resize(window.inner_size());
        self.dirty = true;
        window.request_redraw();
        Ok(())
    }

    fn try_finish_startup(&mut self, event_loop: &ActiveEventLoop) {
        let Some(rx) = self.gpu_init.take() else {
            return;
        };
        let ready = match poll_gpu_init(rx) {
            GpuPoll::Pending(rx) => {
                self.gpu_init = Some(rx);
                return;
            }
            GpuPoll::Ready(result) => result,
        };
        let result = ready.and_then(|prepared| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.init_gpu(*prepared)))
                .unwrap_or_else(|_| Err("GPU surface initialization panicked".to_string()))
        });
        if let Err(error) = result {
            tracing::info!(%error, "using the CPU renderer");
            if self.gpu_record.is_some() {
                self.recover_device(event_loop);
            } else if self.presenter.is_none() {
                self.error = Some(format!("No usable window surface. The lighter command is available. {error}"));
                event_loop.exit();
            }
        }
        self.dirty = true;
    }

    /// New client size or scale. A 0 × 0 size means minimized: the layout keeps its last real
    /// size and nothing renders until the window is restored. Returns whether the physical
    /// size changed from what is on screen (the swapchain was reconfigured, or the CPU frame
    /// has another size).
    fn resize(&mut self, size: PhysicalSize<u32>) -> bool {
        self.minimized = size.width == 0 || size.height == 0;
        if self.minimized {
            return false;
        }
        let (Some(window), Some(ui)) = (self.window.as_ref(), self.ui.as_mut()) else { return false };
        let limit = self.gpu.as_ref().map_or(0, |g| g.max_texture);
        let extent = sync_viewport(ui, window, size, limit);
        let mut changed = false;
        if let (Some(s), Some(gpu)) = (self.surface.as_mut(), self.gpu.as_ref())
            && (s.config.width, s.config.height) != extent
        {
            s.config.width = extent.0;
            s.config.height = extent.1;
            s.surface.configure(&gpu.device, &s.config);
            changed = true;
        } else if self.gpu.is_none()
            && let Some(r) = self.raster.as_ref()
        {
            changed = (r.frame().width, r.frame().height) != (size.width, size.height);
        }
        self.retry_at = None;
        self.dirty = true;
        changed
    }

    /// Tells the UI where the window is: its monitor's work area and its top-left in it.
    /// Shows the window in front of others (a request from another process; the sender let
    /// this process take the foreground).
    fn bring_forward(&mut self) {
        let Some(window) = self.window.clone() else { return };
        // Restoring a window that is not minimized would take it out of maximized.
        if self.minimized || window.is_minimized() == Some(true) {
            window.set_minimized(false);
        }
        #[cfg(target_os = "windows")]
        platform::activate(&window);
        #[cfg(not(target_os = "windows"))]
        window.focus_window();
    }

    fn update_placement(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let monitor = platform::window_monitor(&window);
        self.placement_monitor = monitor;
        if let (Some(hook), Some(m)) = (self.work_area.as_ref(), monitor) {
            let work = m.logical_work();
            let size = ((f64::from(work.w) * m.scale).round() as u32, (f64::from(work.h) * m.scale).round() as u32);
            if self.work_area_sent != Some(size) {
                self.work_area_sent = Some(size);
                hook(size.0, size.1);
            }
        }
        let frame = platform::window_frame(&window);
        let Some(ui) = self.ui.as_mut() else { return };
        let origin = frame.zip(monitor).map(|(f, m)| m.to_logical(f.x, f.y));
        let work = monitor.filter(|m| m.work.is_some()).map(|m| m.logical_work());
        ui.set_placement(origin, work);
        // The OS mode, not the UI's: a maximize or snap moves the window before it resizes it.
        if platform::window_mode(&window) == WindowMode::Normal
            && let (Some(m), Some(f)) = (monitor, frame)
        {
            let o = m.to_logical(f.x, f.y);
            let outer = Rect::new(o.x, o.y, (f.w / m.unit) as f32, (f.h / m.unit) as f32);
            self.placement.last_normal = Some((m.key(), ui.rest_frame().unwrap_or(outer)));
        }
    }

    /// Applies the frame the compartment's presentation asks for, in one atomic call, and
    /// takes the new size into this frame.
    fn apply_frame_request(&mut self) {
        let (Some(window), Some(ui)) = (self.window.clone(), self.ui.as_mut()) else { return };
        let Some(rect) = ui.take_frame_request() else { return };
        // The OS can enter a fixed mode before its resize event reaches this loop.
        let mode = platform::window_mode(&window);
        if mode.fixed_frame() {
            ui.set_window_mode(mode);
            self.resize(window.inner_size());
            return;
        }
        if let Some(p) = self.probe.as_mut().filter(|p| p.kind == ProbeKind::Compartment)
            && let Some(start) = p.started
        {
            p.frames_requested.push((start.elapsed().as_secs_f64() * 1e3, rect));
        }
        let desktop = match self.placement_monitor {
            Some(m) => m.to_desktop(rect),
            None => {
                let s = window.scale_factor();
                DesktopRect::new(0.0, 0.0, (f64::from(rect.w) * s).round(), (f64::from(rect.h) * s).round())
            }
        };
        platform::set_frame(&window, desktop);
        let size = window.inner_size();
        self.frame_size = Some(size);
        self.resize(size);
        self.update_placement();
    }

    /// Nothing on screen can change: minimized, or fully covered.
    fn hidden(&self) -> bool {
        self.minimized || self.occluded || self.probe.as_ref().is_some_and(|p| p.minimized_baseline)
    }

    fn render(&mut self, event_loop: &ActiveEventLoop) {
        if self.hidden() {
            return;
        }
        if self.gpu.as_ref().is_some_and(|g| g.lost.load(Ordering::SeqCst)) {
            self.recover_device(event_loop);
            return;
        }
        let started = Instant::now();
        self.next_due = Some(next_frame_deadline(self.next_due, started, self.frame_interval));
        let now = self.clock.now();
        self.drive_probe();
        if let Some(ui) = self.ui.as_mut() {
            ui.set_present_lead(self.frame_interval.as_secs_f64());
            ui.update(now);
        }
        self.apply_frame_request();
        if self.gpu.is_none() {
            self.render_cpu(event_loop);
            return;
        }
        let (Some(ui), Some(gpu), Some(renderer), Some(s), Some(window)) =
            (self.ui.as_mut(), self.gpu.as_ref(), self.renderer.as_mut(), self.surface.as_mut(), self.window.as_ref())
        else {
            return;
        };
        let size_px = (s.config.width, s.config.height);
        ui.build(&mut self.scene, size_px);
        if let Some(t) = self.handover_time {
            self.scene.time = t;
        }
        let glyphs = ui.take_glyph_uploads();
        if let Some(raster) = self.raster.as_mut() {
            raster.upload_glyphs(&glyphs);
        }
        renderer.upload_glyphs(gpu, glyphs);
        let atlas = ui.preview_atlas_size();
        renderer.upload_previews(gpu, atlas, ui.take_preview_uploads());
        if !ui.has_previews() {
            renderer.release_previews(gpu);
        }
        if self.scene.mosaic.is_some() {
            if self.cells_stale {
                ui.cells_mut().mark_all_dirty();
                self.cells_stale = false;
            }
            renderer.sync_cells(gpu, ui.cells_mut());
            let (generation, perm) = ui.permutation();
            renderer.sync_permutation(gpu, generation, perm);
        } else {
            ui.cells_mut().take_dirty_ranges();
            self.cells_stale = true;
        }
        #[cfg(target_os = "windows")]
        if let Some(nc) = self.nc.as_ref() {
            nc.update(ui.size(), ui.hit_params());
        }
        if self.gpu_frames < 2 && self.proof_started.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1)
        {
            self.recover_device(event_loop);
            return;
        }
        let frame = match s.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            status @ (wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost) => {
                self.surface_failures += 1;
                if self.surface_failures >= 2 {
                    self.recover_device(event_loop);
                    return;
                }
                // Reconfigure from the window's real size, then retry on the next frame; a
                // swapchain that stays outdated backs off like a busy one.
                let size = window.inner_size();
                if size.width > 0 && size.height > 0 {
                    ui.set_window_mode(platform::window_mode(window));
                    (s.config.width, s.config.height) = sync_viewport(ui, window, size, gpu.max_texture);
                }
                s.surface.configure(&gpu.device, &s.config);
                tracing::debug!(?status, "surface reconfigured");
                self.retry_at = self.retry_at.map(|_| Instant::now() + SURFACE_RETRY).or(Some(Instant::now()));
                self.dirty = true;
                return;
            }
            status @ (wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation) => {
                match status {
                    wgpu::CurrentSurfaceTexture::Occluded => self.proof_started = None,
                    wgpu::CurrentSurfaceTexture::Validation => self.surface_failures = 10,
                    _ => self.surface_failures += 1,
                }
                if self.surface_failures >= 10 {
                    self.recover_device(event_loop);
                    return;
                }
                tracing::debug!(?status, "no swapchain image; retrying");
                self.retry_at = Some(Instant::now() + SURFACE_RETRY);
                self.dirty = true;
                return;
            }
        };
        self.retry_at = None;
        self.surface_failures = 0;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor { format: Some(s.view_format), ..Default::default() });
        renderer.draw(gpu, &view, &self.scene, ui.options().reduced_motion);
        window.pre_present_notify();
        gpu.queue.present(frame);
        let presented = Instant::now();
        let gpu_time = renderer.take_gpu_time_ms();
        self.gpu_frames += 1;
        if self.gpu_frames == 2 {
            self.presenter = None;
            self.handover_time = None;
            self.proof_started = None;
            if let Some(raster) = self.raster.as_mut() {
                raster.release_pixels();
            }
            if let Some(record) = self.gpu_record.clone() {
                record.complete(true, false);
            }
        }
        self.presented(event_loop, presented, gpu_time);
    }

    fn presented(&mut self, event_loop: &ActiveEventLoop, presented: Instant, gpu_time: Option<f64>) {
        let urgent = self.ui.as_mut().is_some_and(Ui::take_a11y_urgent);
        if let Some(last) = self.last_frame
            && let Some(p) = self.probe.as_mut()
            && p.started.is_some()
        {
            p.frames += 1;
            p.intervals.push(presented.duration_since(last).as_secs_f64() * 1e3);
            if let Some(ms) = gpu_time {
                p.gpu_ms.push(ms);
            }
        }
        self.last_frame = Some(presented);
        self.last_activity = presented;
        self.trimmed = false;
        self.dirty = self.gpu.is_some() && self.gpu_frames == 1;
        self.placing = false;
        if urgent {
            // Magnifier and Zoom follow focus and caret in the frame the bounds moved.
            self.update_accessibility(true);
        }
        self.handle_actions(event_loop);
        self.sync_ime();
        #[cfg(target_os = "macos")]
        if !self.menus_built {
            self.menus_built = true;
            let proxy = self.proxy.clone();
            platform::install_menus(move |c| {
                let _ = proxy.send_event(AppEvent::Menu(c));
            });
        }
        if self.gpu_init.is_none()
            && (self.gpu.is_none() || self.gpu_frames >= 2)
            && (self.gpu.is_some() || self.cpu_frame_shown)
            && let Some(p) = self.probe.as_mut()
            && p.started.is_none()
        {
            p.started = Some(presented);
            if let Some(v) = self.visible_at {
                p.push("window_visible_ms", format!("{:.1}", v.as_secs_f64() * 1e3));
            }
            let first = platform::since_process_start();
            if let Some(first) = first {
                p.push("first_frame_ms", format!("{:.1}", first.as_secs_f64() * 1e3));
            }
            if let Some(pixels) = if self.cpu_frame_shown { self.first_pixels_at } else { first } {
                p.push("first_pixels_ms", format!("{:.1}", pixels.as_secs_f64() * 1e3));
            }
            p.push("first_frame_source", if self.cpu_frame_shown { "\"cpu\"" } else { "\"gpu\"" });
            if let Some(gpu) = self.gpu.as_ref() {
                p.push("adapter", format!("\"{}\"", gpu.adapter_name().replace('"', "'")));
            }
            if self.gpu.is_none() {
                p.push("adapter", "\"CPU\"");
            }
            if let Some(s) = self.surface.as_ref() {
                p.push("present_mode", format!("\"{:?}\"", s.config.present_mode));
            }
            if let Ok(marks) = MARKS.lock() {
                let list: Vec<String> = marks.iter().map(|(k, v)| format!("\"{k}\": {v:.1}")).collect();
                p.push("marks_ms", format!("{{ {} }}", list.join(", ")));
            }
            if p.kind == ProbeKind::Startup {
                p.done = true;
                p.write();
                event_loop.exit();
            }
        }
    }

    fn render_cpu(&mut self, event_loop: &ActiveEventLoop) {
        if self.draw_cpu_frame() {
            self.presented(event_loop, Instant::now(), None);
        } else if self.gpu_init.is_none() {
            self.error = Some("No usable window surface. Use the lighter command instead.".into());
            event_loop.exit();
        }
    }

    /// Probe input that runs before the frame's update (the pacing probe's synthetic pointer).
    fn drive_probe(&mut self) {
        let (Some(p), Some(ui)) = (self.probe.as_mut(), self.ui.as_mut()) else { return };
        let Some(start) = p.started.filter(|_| p.kind == ProbeKind::Pacing) else { return };
        let t = start.elapsed().as_secs_f32();
        let (w, h) = ui.size();
        ui.pointer_moved(Point::new(w * 0.5 + (t * 3.0).cos() * w * 0.3, h * 0.5 + (t * 3.0).sin() * h * 0.3));
    }

    fn recover_device(&mut self, event_loop: &ActiveEventLoop) {
        tracing::warn!("GPU unavailable, returning to the CPU renderer");
        self.gpu_failures += 1;
        self.gpu_frames = 0;
        self.proof_started = None;
        self.retry_at = None;
        if let Some(record) = self.gpu_record.take() {
            record.complete(false, self.gpu_failures >= 3);
        }
        self.gpu_retry = [2, 10, 60].get(self.gpu_failures - 1).map(|s| Instant::now() + Duration::from_secs(*s));
        self.surface = None;
        let abandoned = (self.renderer.take(), self.gpu.take());
        spawn("lighter-gpu-drop", move || drop(abandoned));
        let Some(window) = self.window.clone() else {
            return;
        };
        self.presenter = None;
        self.presenter = FramePresenter::after_gpu(&window);
        if let Some(ui) = self.ui.as_mut() {
            ui.reset_preview_residency();
            ui.set_renderer_name("CPU".into());
        }
        self.resize(window.inner_size());
        self.dirty = true;
        if !self.hidden() {
            self.render_cpu(event_loop);
        }
    }

    fn handle_actions(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else { return };
        let actions = match self.ui.as_mut() {
            Some(ui) => ui.take_actions(),
            None => return,
        };
        for action in actions {
            match action {
                UiAction::Close => {
                    self.save_placement();
                    event_loop.exit();
                }
                UiAction::Minimize => window.set_minimized(true),
                // The mode follows from the OS on the `Resized` this causes.
                UiAction::ToggleMaximize => window.set_maximized(!window.is_maximized()),
                UiAction::ToggleFullscreen => {
                    let next = if window.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) };
                    window.set_fullscreen(next);
                }
                UiAction::DragWindow => {
                    if let Err(err) = window.drag_window() {
                        tracing::debug!(%err, "drag_window");
                    }
                }
                UiAction::Resize(dir) => {
                    if let Err(err) = window.drag_resize_window(resize_direction(dir)) {
                        tracing::debug!(%err, "drag_resize_window");
                    }
                }
                UiAction::ShowWindowMenu(p) => window.show_window_menu(LogicalPosition::new(p.x, p.y)),
                UiAction::OpenPicker => self.open_picker(window.clone(), false),
                UiAction::AddPdfs => self.open_picker(window.clone(), true),
                UiAction::PickOutputFolder => self.pick_output_folder(window.clone()),
                UiAction::ConfirmClearBatch { remaining } => self.confirm_clear_batch(window.clone(), remaining),
                UiAction::CombineImagesToPdf(paths) => self.combine_images_to_pdf(window.clone(), paths),
                UiAction::Paste => {
                    let proxy = self.proxy.clone();
                    if let Some(t) = self.transfer.as_mut() {
                        t.read_clipboard(move |result| {
                            let _ = proxy.send_event(AppEvent::Paste(result.map_err(|e| e.to_string())));
                        });
                    }
                }
                UiAction::WriteClipboard(content, label, original) => {
                    // A frame inside OLE's modal loop can finish a paste while the drag
                    // borrows our transfer handle. Resume on the regular event loop.
                    let _ = self.proxy.send_event(AppEvent::CheckClipboard(content, label, original));
                }
                UiAction::Export(paths) => {
                    let Some(mut transfer) = self.transfer.take() else { continue };
                    let proxy = self.proxy.clone();
                    // Windows enters OLE's modal loop. Keep rendering live progress during it.
                    let result = transfer.drag_files(&paths, Some(&mut || self.render(event_loop)), move |_| {
                        let _ = proxy.send_event(AppEvent::DragEnded);
                    });
                    self.transfer = Some(transfer);
                    if let Err(e) = result
                        && let Some(ui) = self.ui.as_mut()
                    {
                        ui.notify(format!("Cannot export: {e}"));
                        self.dirty = true;
                    }
                }
                UiAction::SetCursor(shape) => window.set_cursor(cursor_icon(shape)),
                UiAction::SetBorderColor(c) => {
                    #[cfg(target_os = "windows")]
                    if let Some(h) = self.hwnd {
                        platform::set_border_color(h, c);
                    }
                    #[cfg(not(target_os = "windows"))]
                    let _ = c;
                }
                UiAction::Reveal(path) => self.launch_file(path, true),
                UiAction::CopyText(text) => {
                    let proxy = self.proxy.clone();
                    if let Some(t) = self.transfer.as_mut() {
                        t.write_clipboard(ClipboardContent::Text(text), move |result| {
                            let _ = proxy.send_event(AppEvent::Copied(result.map_err(|e| e.to_string())));
                        });
                    } else {
                        let _ = proxy.send_event(AppEvent::Copied(Err("Clipboard unavailable".into())));
                    }
                }
                UiAction::OpenFile(path) => self.launch_file(path, false),
                UiAction::OpenUrl(url) => {
                    if let Err(err) = open_with_default_app(std::ffi::OsStr::new(&url)) {
                        tracing::warn!(%err, url, "cannot open page");
                        if let Some(ui) = self.ui.as_mut() {
                            ui.notify(format!("Cannot open {url}"));
                        }
                    }
                }
                UiAction::SetMinInnerSize((w, h)) => {
                    if !platform::window_mode(&window).fixed_frame() {
                        window.set_min_inner_size(Some(LogicalSize::new(w, h)));
                    }
                }
                UiAction::TextZoom(z) => {
                    self.placement.state.zoom = z;
                    self.placement.save_at = Some(Instant::now() + SAVE_DELAY);
                }
            }
        }
    }

    // Resolving paths on removable and network drives can block. Only do it on explicit
    // user request, off the event loop.
    fn launch_file(&self, path: PathBuf, reveal: bool) {
        let proxy = self.proxy.clone();
        let launched = std::thread::Builder::new().name("file-action".into()).spawn(move || {
            if let Err(err) = open_file(&path, reveal) {
                tracing::warn!(%err, path = %path.display(), "cannot open result");
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                let message = match err.kind() {
                    std::io::ErrorKind::NotFound => format!("File missing or moved · {name}"),
                    _ if reveal => format!("Cannot show {name} in its folder"),
                    _ => format!("Cannot open {name}"),
                };
                let _ = proxy.send_event(AppEvent::Message(message));
            }
        });
        if launched.is_err() {
            let _ = self.proxy.send_event(AppEvent::Message("Could not start file manager".into()));
        }
    }

    /// IME follows the focused text field: allowed while one is focused, its candidate window
    /// at the caret; touch keyboards switch to digits for numbers.
    fn sync_ime(&mut self) {
        let (Some(window), Some(ui)) = (self.window.as_ref(), self.ui.as_ref()) else { return };
        let field = ui.text_field();
        if field == self.ime {
            return;
        }
        if field.is_some() != self.ime.is_some() {
            window.set_ime_allowed(field.is_some());
        }
        if let Some(f) = field {
            window.set_ime_cursor_area(
                LogicalPosition::new(f.caret.x, f.caret.y),
                LogicalSize::new(f.caret.w, f.caret.h),
            );
            #[cfg(target_os = "windows")]
            if self.ime.is_none_or(|old| old.numeric != f.numeric) {
                platform::set_input_scope(window, f.numeric);
            }
        }
        self.ime = field;
    }

    fn open_picker(&mut self, window: Arc<Window>, pdfs: bool) {
        if self.picker_open {
            return;
        }
        self.picker_open = true;
        let proxy = Mutex::new(self.proxy.clone());
        // set_parent reads winit's handles immediately and must run on the event loop
        // thread. Keep the parent alive while the picker waits in the background.
        let dialog = rfd::AsyncFileDialog::new().set_parent(window.as_ref());
        let dialog = if pdfs {
            dialog.set_title("Choose PDFs to combine").add_filter("PDF", &["pdf"])
        } else {
            dialog.set_title("Choose files")
        };
        let started = std::thread::Builder::new().name("lighter-picker".into()).spawn(move || {
            let _parent = window;
            #[cfg(target_os = "macos")]
            let picked = if pdfs {
                pollster::block_on(dialog.pick_files())
            } else {
                pollster::block_on(dialog.pick_files_or_folders())
            };
            #[cfg(not(target_os = "macos"))]
            let picked = pollster::block_on(dialog.pick_files());
            let paths = picked.unwrap_or_default().into_iter().map(|h| h.path().to_path_buf()).collect();
            if let Ok(p) = proxy.lock() {
                let _ = p.send_event(AppEvent::Picked(paths, pdfs));
            }
        });
        if let Err(err) = started {
            self.picker_open = false;
            tracing::warn!(%err, "cannot start file picker");
            if let Some(ui) = self.ui.as_mut() {
                ui.notify("Could not open file picker".into());
            }
        }
    }

    fn pick_output_folder(&mut self, window: Arc<Window>) {
        if self.picker_open {
            return;
        }
        self.picker_open = true;
        let proxy = Mutex::new(self.proxy.clone());
        let dialog = rfd::AsyncFileDialog::new().set_parent(window.as_ref()).set_title("Choose output folder");
        let started = std::thread::Builder::new().name("lighter-folder".into()).spawn(move || {
            let _parent = window;
            let picked = pollster::block_on(dialog.pick_folder());
            if let Ok(p) = proxy.lock() {
                let _ = p.send_event(AppEvent::OutputFolderPicked(picked.map(|h| h.path().to_path_buf())));
            }
        });
        if let Err(err) = started {
            self.picker_open = false;
            tracing::warn!(%err, "cannot start folder picker");
            if let Some(ui) = self.ui.as_mut() {
                ui.notify("Could not open folder picker".into());
            }
        }
    }

    fn confirm_clear_batch(&self, window: Arc<Window>, remaining: u64) {
        let proxy = Mutex::new(self.proxy.clone());
        let desc = if remaining == 1 {
            "1 file is not finished yet. Stop and clear the batch? Files on disk stay unchanged.".to_owned()
        } else {
            format!("{remaining} files are not finished yet. Stop and clear the batch? Files on disk stay unchanged.")
        };
        let dialog = rfd::AsyncMessageDialog::new()
            .set_parent(window.as_ref())
            .set_title("Clear batch?")
            .set_description(desc)
            .set_buttons(rfd::MessageButtons::YesNo);
        if std::thread::Builder::new()
            .name("lighter-confirm".into())
            .spawn(move || {
                let _parent = window;
                if pollster::block_on(dialog.show()) == rfd::MessageDialogResult::Yes
                    && let Ok(p) = proxy.lock()
                {
                    let _ = p.send_event(AppEvent::ClearBatchConfirmed);
                }
            })
            .is_err()
        {
            let _ = self.proxy.send_event(AppEvent::ClearBatchConfirmed);
        }
    }

    fn combine_images_to_pdf(&mut self, window: Arc<Window>, paths: Vec<PathBuf>) {
        if self.picker_open || paths.len() < 2 {
            return;
        }
        self.picker_open = true;
        let proxy = Mutex::new(self.proxy.clone());
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_parent(window.as_ref())
            .set_title("Combine images to PDF")
            .set_file_name("combined.pdf")
            .add_filter("PDF", &["pdf"]);
        if let Some(dir) = paths.first().and_then(|p| p.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let started = std::thread::Builder::new().name("lighter-combine-pdf".into()).spawn(move || {
            struct NullSink;
            impl lighter_plugin_sdk::ProgressSink for NullSink {
                fn progress(&self, _: u8) {}
                fn is_cancelled(&self) -> bool {
                    false
                }
            }
            let _parent = window;
            let picked = pollster::block_on(dialog.save_file());
            let event = AppEvent::CombinePdfDone(picked.map(|handle| {
                codec_docs::pdf::pages::write_images_pdf(&paths, handle.path(), &NullSink).map_err(|e| e.to_string())
            }));
            if let Ok(p) = proxy.lock() {
                let _ = p.send_event(event);
            }
        });
        if let Err(err) = started {
            self.picker_open = false;
            tracing::warn!(%err, "cannot start PDF save dialog");
            if let Some(ui) = self.ui.as_mut() {
                ui.notify("Could not open save dialog".into());
            }
        }
    }

    /// Pushes the accessibility tree when it changed, at most every 250 ms (a deferred update
    /// is picked up by the wake `schedule` sets for it).
    fn update_accessibility(&mut self, force: bool) {
        let (Some(ui), Some(a11y)) = (self.ui.as_mut(), self.a11y.as_mut()) else { return };
        let generation = ui.a11y_generation();
        let throttled = self.a11y_at.is_some_and(|t| t.elapsed() < A11Y_INTERVAL);
        if force || (generation != self.a11y_sent && !throttled) {
            self.a11y_sent = generation;
            self.a11y_at = Some(Instant::now());
            a11y.update_if_active(|| ui.accessibility_tree());
        }
    }

    /// When a throttled accessibility update is waiting, the time it may be sent.
    fn a11y_due(&mut self) -> Option<Instant> {
        let generation = self.ui.as_mut()?.a11y_generation();
        (generation != self.a11y_sent).then(|| self.a11y_at.map_or_else(Instant::now, |t| t + A11Y_INTERVAL))
    }

    fn schedule(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else { return };
        let Some(ui) = self.ui.as_ref() else { return };
        let now = Instant::now();
        let mut deadline: Option<Instant> = None;
        let hidden = self.hidden();
        if !hidden && (self.dirty || ui.needs_frame()) {
            let mailbox = self.surface.as_ref().is_some_and(|s| s.config.present_mode == wgpu::PresentMode::Mailbox);
            // CPU frames, like Mailbox, have nothing else pacing them.
            let paced = mailbox || self.gpu.is_none();
            let resizing = self.resized_at.is_some_and(|t| now.duration_since(t) < RESIZE_UNPACED);
            let mut due = match (paced && !resizing, self.next_due) {
                (true, Some(due)) => due,
                _ => now,
            };
            if let Some(retry) = self.retry_at {
                due = due.max(retry);
            }
            if due <= now {
                window.request_redraw();
            } else {
                deadline = Some(due);
            }
        } else if !hidden && let Some(t) = ui.next_wake() {
            let at = self.clock.origin() + Duration::from_secs_f64(t.max(0.0));
            deadline = Some(at.max(now));
        } else if !self.trimmed && now.duration_since(self.last_activity) > Duration::from_secs(2) {
            platform::trim_working_set();
            self.trimmed = true;
        } else if !self.trimmed {
            deadline = Some(self.last_activity + Duration::from_millis(2100));
        }
        if let Some(retry) = self.gpu_retry {
            deadline = Some(deadline.map_or(retry, |d| d.min(retry)));
        }
        if let Some(due) = self.a11y_due() {
            deadline = Some(deadline.map_or(due, |d| d.min(due)));
        }
        if let Some(save) = self.placement.save_at {
            deadline = Some(deadline.map_or(save, |d| d.min(save)));
        }
        if let Some(p) = &self.probe
            && let Some(start) = p.started
            && !matches!(p.kind, ProbeKind::Resize)
        {
            let marks: &[u64] = match p.kind {
                ProbeKind::Compartment => &[500, 2000, 3500],
                ProbeKind::Compress => &[120_000, 120_000, 120_000],
                ProbeKind::Switch => &[1000, 1500, 8000],
                _ => &[1500, 3000, 3300],
            };
            // The minimized compression run never paints. Drain engine updates even when
            // the last progress notification coalesces with a previous one.
            let probe_deadline = if p.minimized_baseline {
                now + Duration::from_millis(16)
            } else {
                start + Duration::from_millis(marks[usize::from(p.stage.min(2))])
            };
            deadline = Some(deadline.map_or(probe_deadline, |d| d.min(probe_deadline)));
        }
        event_loop.set_control_flow(match deadline {
            Some(d) => ControlFlow::WaitUntil(d),
            None => ControlFlow::Wait,
        });
    }

    /// A move or resize happened: save the placement once things settle.
    fn placement_changed(&mut self) {
        self.placement.save_at = Some(Instant::now() + SAVE_DELAY);
    }

    /// Runs a due placement save; the debounced mode check of `Moved` rides along.
    fn tick_save(&mut self) {
        if self.placement.save_at.is_some_and(|t| Instant::now() >= t) {
            if let (Some(window), Some(ui)) = (self.window.as_ref(), self.ui.as_mut()) {
                let mode = platform::window_mode(window);
                if mode != ui.window_mode() {
                    ui.set_window_mode(mode);
                    self.dirty = true;
                }
            }
            self.save_placement();
        }
    }

    /// Records where the window is for this monitor setup and hands the file to the writer
    /// thread. Full screen and minimized are never saved; a maximized or
    /// snapped window saves the normal frame it restores to, and an open compartment's growth
    /// is left out.
    fn save_placement(&mut self) {
        self.placement.save_at = None;
        let (Some(window), Some(ui)) = (self.window.as_ref(), self.ui.as_ref()) else { return };
        let mode = platform::window_mode(window);
        if mode == WindowMode::FullScreen || self.minimized || window.is_minimized() == Some(true) {
            return;
        }
        let Some(monitor) = platform::window_monitor(window) else { return };
        let monitors = platform::monitors(window);
        let keys: Vec<_> = monitors.iter().map(Monitor::key).collect();
        let logical = |f: DesktopRect| {
            let o = monitor.to_logical(f.x, f.y);
            Rect::new(o.x, o.y, (f.w / monitor.unit) as f32, (f.h / monitor.unit) as f32)
        };
        let current = platform::window_frame(window).map(|f| ui.rest_frame().unwrap_or(logical(f)));
        let rect = match (mode, platform::restore_frame(window), self.placement.last_normal) {
            (WindowMode::Normal, _, _) => current,
            (_, Some(f), _) => Some(logical(f)),
            (_, None, Some((key, rect))) if key == monitor.key() => Some(rect),
            _ => current,
        };
        let rect = rect.unwrap_or(Rect::new(0.0, 0.0, ui.size().0, ui.size().1));
        self.placement.state.record(Entry {
            setup: window_state::setup_key(&keys),
            monitor: monitor.key(),
            offset: (rect.x, rect.y),
            slab: (rect.w, rect.h),
            maximized: mode == WindowMode::Maximized,
        });
        if let Some(w) = self.placement.writer.as_ref() {
            w.save(&self.placement.state);
        }
    }

    /// After a display change, a window less than half inside every work area moves fully
    /// into the nearest one, its size clamped. macOS and X11 window managers
    /// already do this when a display goes away.
    #[cfg(target_os = "windows")]
    fn ensure_on_screen(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let Some(frame) = platform::window_frame(&window) else { return };
        let monitors = platform::monitors(&window);
        let area = frame.w * frame.h;
        if area <= 0.0 || monitors.iter().any(|m| m.work_or_rect().overlap(&frame) >= 0.5 * area) {
            return;
        }
        let Some(m) = platform::window_monitor(&window) else { return };
        let o = m.to_logical(frame.x, frame.y);
        let saved = Rect::new(o.x, o.y, (frame.w / m.unit) as f32, (frame.h / m.unit) as f32);
        let rect = crate::layout::compartment::restore_rect(saved, m.logical_work());
        platform::set_frame(&window, m.to_desktop(rect));
        self.update_placement();
    }

    fn apply_settings_now(&mut self, settings: Settings) {
        self.settings = settings;
        if let Some(ui) = self.ui.as_mut() {
            apply_settings(ui, &settings);
        }
        self.dirty = true;
    }

    /// Pen hover arrives as touch moves with no contact (winit 0.30); Windows names the device.
    fn pointer_kind(&mut self, id: u64, phase: TouchPhase) -> PointerKind {
        if let Some(&k) = self.pointer_kinds.get(&id) {
            return k;
        }
        let inferred = if phase == TouchPhase::Moved && !self.contacts.contains(&id) {
            PointerKind::Pen
        } else {
            PointerKind::Touch
        };
        #[cfg(target_os = "windows")]
        let kind = platform::pointer_kind(id).unwrap_or(inferred);
        #[cfg(not(target_os = "windows"))]
        let kind = inferred;
        self.pointer_kinds.insert(id, kind);
        kind
    }

    fn touch(&mut self, t: Touch, scale: f64) {
        let kind = self.pointer_kind(t.id, t.phase);
        let l = t.location.to_logical::<f32>(scale);
        let p = Point::new(l.x, l.y);
        let Some(ui) = self.ui.as_mut() else { return };
        match t.phase {
            TouchPhase::Started => {
                self.contacts.push(t.id);
                ui.pointer_down(t.id, kind, p);
            }
            TouchPhase::Moved => ui.pointer_move(t.id, kind, p),
            TouchPhase::Ended => {
                self.contacts.retain(|&c| c != t.id);
                ui.pointer_up(t.id, kind, p);
            }
            TouchPhase::Cancelled => {
                self.contacts.retain(|&c| c != t.id);
                ui.pointer_cancel(t.id, kind);
            }
        }
        if matches!(t.phase, TouchPhase::Ended | TouchPhase::Cancelled) && kind == PointerKind::Touch {
            // Touch ids are not reused meaningfully; a pen keeps its id while in range.
            self.pointer_kinds.remove(&t.id);
        }
    }

    /// A DPI change keeps the logical size within the new work area. Prefer the monitor
    /// under the pointer at the new scale, then the window's monitor.
    fn clamp_to_destination(&self, window: &Window, scale: f64, size: PhysicalSize<u32>) -> Option<PhysicalSize<u32>> {
        let ui = self.ui.as_ref()?;
        let (lw, lh) = ui.size();
        let monitors = platform::monitors(window);
        let pointer = platform::cursor_position(window);
        let same_scale = |m: &&Monitor| (m.scale - scale).abs() < 0.01;
        let m = pointer
            .and_then(|(x, y)| monitors.iter().filter(same_scale).find(|m| m.rect.contains(x, y)))
            .or_else(|| monitors.iter().find(same_scale))
            .copied()
            .or_else(|| platform::window_monitor(window))?;
        let work = m.work_or_rect();
        let units_per_px = m.unit / m.scale;
        let max_w = (work.w / units_per_px).floor();
        let max_h = (work.h / units_per_px).floor();
        let w = (f64::from(lw) * scale).round().min(max_w).max(1.0) as u32;
        let h = (f64::from(lh) * scale).round().min(max_h).max(1.0) as u32;
        (PhysicalSize::new(w, h) != size).then_some(PhysicalSize::new(w, h))
    }

    fn tick_probe(&mut self, event_loop: &ActiveEventLoop) {
        let Some(p) = self.probe.as_mut().filter(|p| !p.done) else { return };
        let Some(start) = p.started else { return };
        let elapsed = start.elapsed();
        match p.kind {
            ProbeKind::Startup | ProbeKind::Resize => {}
            ProbeKind::Compress => {
                if p.stage == 0 {
                    p.stage = 1;
                    if std::env::var_os("LIGHTER_UI_PROBE_MINIMIZED").is_some()
                        && let Some(window) = &self.window
                    {
                        // Some window managers keep reporting the original client size while
                        // minimized. The comparison run must have no draws after the first.
                        p.minimized_baseline = true;
                        window.set_minimized(true);
                    }
                }
                let expected =
                    std::env::var("LIGHTER_UI_PROBE_FILES").ok().and_then(|v| v.parse().ok()).unwrap_or(1u64);
                let Some(ui) = &self.ui else {
                    return;
                };
                let counts = ui.cells().counts();
                if counts.done + counts.settled >= expected || elapsed >= Duration::from_secs(120) {
                    p.record_frames(elapsed);
                    p.push("saved", counts.done);
                    p.push("settled", counts.settled);
                    p.done = true;
                    p.write();
                    event_loop.exit();
                }
            }
            ProbeKind::Switch => {
                if p.stage == 0 && elapsed >= Duration::from_millis(1000) {
                    p.push("started_on_gpu", self.gpu.is_some());
                    if let Some(gpu) = &self.gpu {
                        gpu.device.destroy();
                        // Some drivers defer the loss callback until device.poll.
                        gpu.lost.store(true, Ordering::SeqCst);
                    }
                    p.push("lost_at_ms", elapsed.as_millis());
                    p.stage = 1;
                    self.dirty = true;
                } else if p.stage == 1 && elapsed >= Duration::from_millis(1500) {
                    p.push(
                        "cpu_presented",
                        self.gpu.is_none() && self.presenter.as_ref().and_then(FramePresenter::shown_at).is_some(),
                    );
                    p.stage = 2;
                } else if p.stage == 2 && (self.gpu_frames >= 2 || elapsed >= Duration::from_secs(8)) {
                    p.push("gpu_restored", self.gpu_frames >= 2);
                    p.push("elapsed_ms", elapsed.as_millis());
                    p.push("loss_count", self.gpu_failures);
                    p.done = true;
                    p.write();
                    event_loop.exit();
                }
            }
            ProbeKind::Compartment => {
                let frame = platform_frame_logical(self.window.as_deref(), self.placement_monitor);
                if p.stage == 0 && elapsed >= Duration::from_millis(500) {
                    p.push("frame_before", rect_json(frame));
                    // The real GLOBAL DEFAULTS, as the gear opens it.
                    if let Some(ui) = self.ui.as_mut() {
                        ui.command(Command::Settings);
                    }
                    p.stage = 1;
                    self.dirty = true;
                } else if p.stage == 1 && elapsed >= Duration::from_millis(2000) {
                    p.push("frame_open", rect_json(frame));
                    if let Some(ui) = self.ui.as_mut() {
                        p.push("slab_open", rect_json(Some(ui.slab_rect())));
                        ui.command(Command::Settings);
                    }
                    p.stage = 2;
                    self.dirty = true;
                } else if p.stage == 2 && elapsed >= Duration::from_millis(3500) {
                    p.push("frame_closed", rect_json(frame));
                    p.push("frame_requests", p.frames_requested.len());
                    let tallest = p.frames_requested.iter().map(|(_, r)| r.h).fold(0.0f32, f32::max);
                    p.push("tallest_request", format!("{tallest:.1}"));
                    let list: Vec<String> = p
                        .frames_requested
                        .iter()
                        .map(|(t, r)| format!("[{t:.1}, {:.1}, {:.1}, {:.1}, {:.1}]", r.x, r.y, r.w, r.h))
                        .collect();
                    p.push("requests", format!("[{}]", list.join(", ")));
                    let mut v = p.intervals.clone();
                    v.sort_by(f64::total_cmp);
                    let pct = |q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
                    p.push("interval_p50_ms", format!("{:.3}", pct(0.5)));
                    p.push("interval_p99_ms", format!("{:.3}", pct(0.99)));
                    p.done = true;
                    p.write();
                    event_loop.exit();
                }
            }
            ProbeKind::Idle => {
                if p.stage == 0 && elapsed >= Duration::from_millis(1500) {
                    if let Some(m) = platform::memory_info() {
                        p.push("working_set_before_trim_mb", format!("{:.2}", m.resident as f64 / 1e6));
                    }
                    platform::trim_working_set();
                    p.stage = 1;
                    p.frames = 0;
                    p.intervals.clear();
                    p.cpu_at_trim = platform::process_cpu_time();
                } else if p.stage == 1 && elapsed >= Duration::from_millis(3000) {
                    p.push("idle_frames_in_1500ms", p.frames);
                    if let (Some(a), Some(b)) = (p.cpu_at_trim.take(), platform::process_cpu_time()) {
                        p.push("idle_cpu_ms_in_1500ms", format!("{:.2}", (b - a).as_secs_f64() * 1e3));
                    }
                    if let Some(m) = platform::memory_info() {
                        p.push("working_set_mb", format!("{:.2}", m.resident as f64 / 1e6));
                        p.push("private_mb", format!("{:.2}", m.private as f64 / 1e6));
                    }
                    // One more frame (as a hover would cause) shows what pages back in.
                    p.stage = 2;
                    self.dirty = true;
                } else if p.stage == 2 && elapsed >= Duration::from_millis(3300) {
                    if let Some(m) = platform::memory_info() {
                        p.push("working_set_after_next_frame_mb", format!("{:.2}", m.resident as f64 / 1e6));
                    }
                    p.done = true;
                    p.write();
                    event_loop.exit();
                }
            }
            ProbeKind::Pacing => {
                if elapsed >= Duration::from_millis(3000) {
                    let mut v = p.intervals.clone();
                    v.sort_by(f64::total_cmp);
                    let pct = |q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
                    let mean = if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 };
                    p.push("frames", v.len());
                    p.push("refresh_interval_ms", format!("{:.3}", self.frame_interval.as_secs_f64() * 1e3));
                    p.push("interval_mean_ms", format!("{mean:.3}"));
                    p.push("interval_p50_ms", format!("{:.3}", pct(0.5)));
                    p.push("interval_p95_ms", format!("{:.3}", pct(0.95)));
                    p.push("interval_p99_ms", format!("{:.3}", pct(0.99)));
                    if !p.gpu_ms.is_empty() {
                        let g = p.gpu_ms.iter().sum::<f64>() / p.gpu_ms.len() as f64;
                        p.push("gpu_ms_mean", format!("{g:.4}"));
                    }
                    p.done = true;
                    p.write();
                    event_loop.exit();
                } else {
                    self.dirty = true;
                }
            }
        }
    }
}

/// Surface recovery can change the client size between resize events. Keep hit testing in sync.
fn sync_viewport(ui: &mut Ui, window: &Window, size: PhysicalSize<u32>, limit: u32) -> (u32, u32) {
    let scale = window.scale_factor() as f32;
    let logical = size.to_logical::<f32>(f64::from(scale));
    let (extent, factor) = surface_extent((size.width, size.height), limit);
    ui.set_size((logical.width, logical.height), scale * factor);
    extent
}

/// Keep the display cadence across small wake-up delays. Early OS paints and
/// unpaced resize frames must never advance the clock by a refresh per paint.
fn next_frame_deadline(previous: Option<Instant>, started: Instant, interval: Duration) -> Instant {
    match previous {
        Some(due) if due <= started && started - due < interval => due + interval,
        _ => started + interval,
    }
}

fn refresh_interval(window: &Window) -> Duration {
    let mhz = window.current_monitor().and_then(|m| m.refresh_rate_millihertz()).unwrap_or(60_000).max(60_000);
    Duration::from_secs_f64(1000.0 / f64::from(mhz))
}

fn resize_direction(d: ResizeDir) -> ResizeDirection {
    match d {
        ResizeDir::North => ResizeDirection::North,
        ResizeDir::South => ResizeDirection::South,
        ResizeDir::East => ResizeDirection::East,
        ResizeDir::West => ResizeDirection::West,
        ResizeDir::NorthEast => ResizeDirection::NorthEast,
        ResizeDir::NorthWest => ResizeDirection::NorthWest,
        ResizeDir::SouthEast => ResizeDirection::SouthEast,
        ResizeDir::SouthWest => ResizeDirection::SouthWest,
    }
}

fn cursor_icon(shape: CursorShape) -> CursorIcon {
    match shape {
        CursorShape::Default => CursorIcon::Default,
        CursorShape::Resize(ResizeDir::North | ResizeDir::South) => CursorIcon::NsResize,
        CursorShape::Resize(ResizeDir::East | ResizeDir::West) => CursorIcon::EwResize,
        CursorShape::Resize(ResizeDir::NorthEast | ResizeDir::SouthWest) => CursorIcon::NeswResize,
        CursorShape::Resize(ResizeDir::NorthWest | ResizeDir::SouthEast) => CursorIcon::NwseResize,
        CursorShape::ColumnResize => CursorIcon::EwResize,
        CursorShape::Text => CursorIcon::Text,
    }
}

fn open_file(path: &std::path::Path, reveal: bool) -> std::io::Result<()> {
    let path = lighter_core::paths::absolute(path)?;
    if !std::fs::metadata(&path)?.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let path = lighter_core::paths::display_path(&path);
    if reveal {
        return platform::reveal(&path);
    }
    #[cfg(target_os = "windows")]
    return platform::open_document(&path);
    #[cfg(unix)]
    open_with_default_app(path.as_os_str())
}

/// Opens a document or web page with its default app.
fn open_with_default_app(target: &std::ffi::OsStr) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program).arg(target).spawn().map(drop)
}

fn apply_settings(ui: &mut Ui, s: &Settings) {
    ui.set_reduced_motion(s.reduced_motion);
    ui.set_text_scale(s.text_scale);
    ui.set_double_click(s.double_click, s.double_click_slop);
    ui.set_strip_double_click(s.strip_double_click);
    ui.set_tablet_mode(s.tablet);
}

/// The window frame in its monitor's placement space (the compartment probe's report).
fn platform_frame_logical(window: Option<&Window>, monitor: Option<Monitor>) -> Option<Rect> {
    let (f, m) = (platform::window_frame(window?)?, monitor?);
    let o = m.to_logical(f.x, f.y);
    Some(Rect::new(o.x, o.y, (f.w / m.unit) as f32, (f.h / m.unit) as f32))
}

fn rect_json(r: Option<Rect>) -> String {
    r.map_or_else(|| "null".to_owned(), |r| format!("[{:.1}, {:.1}, {:.1}, {:.1}]", r.x, r.y, r.w, r.h))
}

/// The character a shortcut matches: the logical key when it is ASCII, else the physical key,
/// so Ctrl+Z works on Cyrillic and Greek layouts.
fn shortcut_char(logical: char, physical: PhysicalKey) -> char {
    if logical.is_ascii() {
        return logical;
    }
    let PhysicalKey::Code(code) = physical else { return logical };
    let letters = [
        (KeyCode::KeyA, 'a'),
        (KeyCode::KeyB, 'b'),
        (KeyCode::KeyC, 'c'),
        (KeyCode::KeyD, 'd'),
        (KeyCode::KeyE, 'e'),
        (KeyCode::KeyF, 'f'),
        (KeyCode::KeyG, 'g'),
        (KeyCode::KeyH, 'h'),
        (KeyCode::KeyI, 'i'),
        (KeyCode::KeyJ, 'j'),
        (KeyCode::KeyK, 'k'),
        (KeyCode::KeyL, 'l'),
        (KeyCode::KeyM, 'm'),
        (KeyCode::KeyN, 'n'),
        (KeyCode::KeyO, 'o'),
        (KeyCode::KeyP, 'p'),
        (KeyCode::KeyQ, 'q'),
        (KeyCode::KeyR, 'r'),
        (KeyCode::KeyS, 's'),
        (KeyCode::KeyT, 't'),
        (KeyCode::KeyU, 'u'),
        (KeyCode::KeyV, 'v'),
        (KeyCode::KeyW, 'w'),
        (KeyCode::KeyX, 'x'),
        (KeyCode::KeyY, 'y'),
        (KeyCode::KeyZ, 'z'),
        (KeyCode::Digit0, '0'),
        (KeyCode::Minus, '-'),
        (KeyCode::Equal, '='),
        (KeyCode::Comma, ','),
    ];
    letters.iter().find(|(k, _)| *k == code).map_or(logical, |&(_, c)| c)
}

fn map_key(event: &KeyEvent) -> Option<Key> {
    Some(match &event.logical_key {
        WKey::Named(NamedKey::Escape) => Key::Escape,
        WKey::Named(NamedKey::Enter) => Key::Enter,
        WKey::Named(NamedKey::Space) => Key::Space,
        WKey::Named(NamedKey::Tab) => Key::Tab,
        WKey::Named(NamedKey::ArrowLeft) => Key::Left,
        WKey::Named(NamedKey::ArrowRight) => Key::Right,
        WKey::Named(NamedKey::ArrowUp) => Key::Up,
        WKey::Named(NamedKey::ArrowDown) => Key::Down,
        WKey::Named(NamedKey::Delete) => Key::Delete,
        WKey::Named(NamedKey::Backspace) => Key::Backspace,
        WKey::Named(NamedKey::Home) => Key::Home,
        WKey::Named(NamedKey::End) => Key::End,
        WKey::Named(NamedKey::F11) => Key::F11,
        WKey::Character(s) => Key::Char(shortcut_char(s.chars().next()?, event.physical_key)),
        _ => return None,
    })
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(err) = self.create_window(event_loop) {
            tracing::error!(%err, "cannot open the window");
            self.error = Some(err);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, mut event: WindowEvent) {
        if let (Some(a11y), Some(window)) = (self.a11y.as_mut(), self.window.as_ref()) {
            a11y.process_event(window, &event);
        }
        // Pointer motion, moves and focus changes draw nothing by themselves: the UI reports
        // what changed (`take_redraw`, `needs_frame`). Everything else repaints once.
        let pointer_only = matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::ModifiersChanged(_)
                | WindowEvent::Moved(_)
                | WindowEvent::Focused(_)
                | WindowEvent::Occluded(true)
                | WindowEvent::AxisMotion { .. }
                | WindowEvent::RedrawRequested
                | WindowEvent::Touch(_)
        );
        if !pointer_only {
            self.dirty = true;
        }
        if !matches!(event, WindowEvent::RedrawRequested | WindowEvent::Moved(_)) {
            self.last_activity = Instant::now();
        }
        let scale = self.window.as_ref().map_or(1.0, |w| w.scale_factor());
        let now = self.clock.now();
        match event {
            WindowEvent::CloseRequested => {
                self.save_placement();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                let started = Instant::now();
                if let (Some(w), Some(ui)) = (self.window.as_ref(), self.ui.as_mut()) {
                    // The mode comes from the OS with the size it brings.
                    ui.set_window_mode(platform::window_mode(w));
                }
                // Windows may deliver an older SetWindowPos event after a maximize or restore.
                #[cfg(target_os = "windows")]
                let size = match &self.window {
                    Some(w) if size.width > 0 && size.height > 0 => w.inner_size(),
                    _ => size,
                };
                let echo = self.frame_size.take() == Some(size);
                let changed = self.resize(size);
                self.update_placement();
                self.placement_changed();
                if changed && !echo {
                    self.resized_at = Some(Instant::now());
                }
                if changed && !self.hidden() {
                    if let Some(p) = self.presenter.as_mut() {
                        p.exposed();
                    }
                    // Render inside the event so the OS shows the new size with its content;
                    // the swapchain was reconfigured only if the size really changed.
                    self.render(event_loop);
                    if let Some(p) = self.probe.as_mut().filter(|p| p.kind == ProbeKind::Resize) {
                        p.resize_ms.push(started.elapsed().as_secs_f64() * 1e3);
                        p.resize_sizes.push((size.width, size.height));
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, ref mut inner_size_writer } => {
                tracing::debug!(scale_factor, placing = self.placing, "scale factor changed");
                if let Some(w) = self.window.clone() {
                    self.monitor = w.current_monitor();
                    self.frame_interval = refresh_interval(&w);
                    self.next_due = None;
                    if !self.placing {
                        let proposed = w.inner_size();
                        if let Some(size) = self.clamp_to_destination(&w, scale_factor, proposed) {
                            let _ = inner_size_writer.request_inner_size(size);
                        }
                    }
                    if let Some(ui) = self.ui.as_mut() {
                        ui.set_window_mode(platform::window_mode(&w));
                    }
                }
            }
            WindowEvent::Moved(_) => {
                // Moving renders nothing: the UI learns the new origin, the refresh interval
                // follows the monitor, and placement memory saves once the move settles.
                if let Some(w) = self.window.clone() {
                    let monitor = w.current_monitor();
                    if monitor != self.monitor {
                        self.monitor = monitor;
                        self.frame_interval = refresh_interval(&w);
                        self.next_due = None;
                    }
                }
                self.update_placement();
                self.placement_changed();
            }
            WindowEvent::Occluded(o) => {
                self.occluded = o;
                self.next_due = None;
            }
            // Settings may have changed while another app had focus.
            WindowEvent::Focused(true) => reread_settings(&self.proxy),
            WindowEvent::RedrawRequested => {
                // Wayland delivers the first one after the surface's first configure.
                if let Some(p) = self.presenter.as_mut() {
                    p.exposed();
                }
                self.render(event_loop);
            }
            WindowEvent::Touch(t) => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.update(now);
                    self.touch(t, scale);
                }
            }
            _ => {}
        }
        let Some(ui) = self.ui.as_mut() else { return };
        ui.update(now);
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let p: PhysicalPosition<f64> = position;
                let l = p.to_logical::<f32>(scale);
                ui.pointer_moved(Point::new(l.x, l.y));
            }
            WindowEvent::CursorLeft { .. } => {
                // Moving onto the strip, an edge or a dot is moving onto non-client parts on
                // Windows: not a leave.
                #[cfg(target_os = "windows")]
                let over_nc = self.nc.as_ref().is_some_and(platform::NcHook::cursor_over_nc);
                #[cfg(not(target_os = "windows"))]
                let over_nc = false;
                if !over_nc {
                    ui.pointer_left();
                }
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                ui.primary_button(state == ElementState::Pressed)
            }
            WindowEvent::MouseInput { state, button: MouseButton::Right, .. } => {
                ui.secondary_button(state == ElementState::Pressed)
            }
            WindowEvent::ModifiersChanged(m) => {
                let s = m.state();
                ui.set_modifiers(Modifiers {
                    shift: s.shift_key(),
                    ctrl: s.control_key(),
                    alt: s.alt_key(),
                    logo: s.super_key(),
                });
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let handled = map_key(&event).is_some_and(|k| ui.key(k, pressed));
                if !handled
                    && pressed
                    && ui.text_field().is_some()
                    && let Some(text) = event.text.as_ref().filter(|t| !t.chars().any(char::is_control))
                {
                    ui.text_input(text);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => ui.text_input(&text),
            WindowEvent::Focused(false) => {
                ui.close_loupe();
                ui.pointer_cancel(0, PointerKind::Mouse);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => f64::from(y),
                    winit::event::MouseScrollDelta::PixelDelta(p) => p.y / (48.0 * scale),
                };
                if !ui.scroll_file_controls(lines) {
                    ui.zoom_loupe(1.2_f64.powf(lines));
                }
            }
            WindowEvent::PinchGesture { delta, .. } => ui.zoom_loupe(1.0 + delta),
            WindowEvent::HoveredFile(path) => ui.drag_hovered(path),
            WindowEvent::HoveredFileCancelled => ui.drag_cancelled(),
            WindowEvent::DroppedFile(path) => ui.file_dropped(path),
            _ => {}
        }
        if ui.take_redraw() {
            self.dirty = true;
        }
        self.handle_actions(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Wake => {
                self.wake_pending.store(false, Ordering::Release);
                self.dirty = true;
            }
            AppEvent::GpuReady => self.try_finish_startup(event_loop),
            AppEvent::Remote(remote) => {
                if let Remote::Open(paths) = remote {
                    match self.ui.as_mut() {
                        Some(ui) => ui.open_paths(paths),
                        _ => self.open_paths.extend(paths),
                    }
                    self.dirty = true;
                    self.handle_actions(event_loop);
                }
                self.bring_forward();
            }
            AppEvent::Settings(settings) => self.apply_settings_now(settings),
            AppEvent::SettingsChanged => reread_settings(&self.proxy),
            AppEvent::Menu(command) => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.command(command);
                }
                self.dirty = true;
                self.handle_actions(event_loop);
            }
            AppEvent::Copied(result) => {
                if let Err(why) = &result {
                    tracing::warn!(why, "cannot copy to the clipboard");
                }
                if let Some(ui) = self.ui.as_mut() {
                    ui.copy_result(result);
                }
                self.dirty = true;
            }
            AppEvent::Paste(result) => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.paste(result);
                }
                self.dirty = true;
            }
            AppEvent::CheckClipboard(content, label, original) => {
                let proxy = self.proxy.clone();
                if let Some(t) = self.transfer.as_mut() {
                    // A long encode may finish after the user has copied something else.
                    // Compare on the transfer thread before publishing the delayed result.
                    t.read_clipboard(move |result| {
                        let event = match result {
                            Ok(Some(current)) if current.fingerprint() == original => {
                                AppEvent::ClipboardUnchanged(content, label)
                            }
                            Err(e) => AppEvent::ClipboardWritten(Err(e.to_string())),
                            _ => AppEvent::ClipboardWritten(Err("Clipboard changed while compressing".into())),
                        };
                        let _ = proxy.send_event(event);
                    });
                }
            }
            AppEvent::ClipboardUnchanged(content, label) => {
                let proxy = self.proxy.clone();
                if let Some(t) = self.transfer.as_mut() {
                    t.write_clipboard(content, move |result| {
                        let _ = proxy
                            .send_event(AppEvent::ClipboardWritten(result.map(|()| label).map_err(|e| e.to_string())));
                    });
                }
            }
            AppEvent::ClipboardWritten(result) => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.clipboard_written(result);
                }
                self.dirty = true;
            }
            AppEvent::Message(message) => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.notify(message);
                }
                self.dirty = true;
            }
            AppEvent::DragEnded => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.pointer_cancel(0, PointerKind::Mouse);
                    ui.pointer_left();
                }
                self.dirty = true;
            }
            #[cfg(target_os = "windows")]
            AppEvent::Nc(e) => {
                use platform::NcEvent;
                match e {
                    NcEvent::SettingsChanged => reread_settings(&self.proxy),
                    NcEvent::DisplayChanged => {
                        if self.gpu.is_none() {
                            self.gpu_failures = 0;
                            self.start_gpu(event_loop);
                        }
                        self.ensure_on_screen();
                        if let Some(w) = self.window.as_ref() {
                            self.frame_interval = refresh_interval(w);
                        }
                    }
                    NcEvent::Move(_) | NcEvent::Press(_) | NcEvent::Leave => {
                        let now = self.clock.now();
                        let Some(ui) = self.ui.as_mut() else { return };
                        ui.update(now);
                        match e {
                            NcEvent::Move(p) => ui.pointer_moved(p),
                            NcEvent::Press(p) => {
                                ui.pointer_moved(p);
                                ui.primary_button(true);
                            }
                            _ => ui.pointer_left(),
                        }
                        if ui.take_redraw() {
                            self.dirty = true;
                        }
                        self.last_activity = Instant::now();
                        self.handle_actions(event_loop);
                    }
                }
            }
            AppEvent::Picked(paths, pdfs) => {
                self.picker_open = false;
                if let Some(ui) = self.ui.as_mut() {
                    if pdfs {
                        ui.picked_pdfs(paths);
                    } else {
                        ui.picked(paths);
                    }
                }
                self.dirty = true;
            }
            AppEvent::OutputFolderPicked(path) => {
                self.picker_open = false;
                if let (Some(path), Some(ui)) = (path, self.ui.as_mut()) {
                    ui.set_output_folder(Some(path));
                }
                self.dirty = true;
            }
            AppEvent::ClearBatchConfirmed => {
                if let Some(ui) = self.ui.as_mut() {
                    ui.confirm_clear_batch();
                }
                self.dirty = true;
            }
            AppEvent::CombinePdfDone(result) => {
                self.picker_open = false;
                if let (Some(result), Some(ui)) = (result, self.ui.as_mut()) {
                    match result {
                        Ok(saved) => {
                            let name = saved.file_name().unwrap_or(saved.as_os_str()).to_string_lossy();
                            ui.notify(format!("Saved {name}"));
                        }
                        Err(err) => ui.notify(err),
                    }
                }
                self.dirty = true;
            }
            AppEvent::Accessibility(e) => match e.window_event {
                accesskit_winit::WindowEvent::InitialTreeRequested => self.update_accessibility(true),
                accesskit_winit::WindowEvent::ActionRequested(req) => {
                    if let Some(ui) = self.ui.as_mut() {
                        ui.accessibility_action(&req);
                    }
                    self.dirty = true;
                    self.handle_actions(event_loop);
                }
                accesskit_winit::WindowEvent::AccessibilityDeactivated => {}
            },
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu_retry.is_some_and(|due| due <= Instant::now()) {
            self.gpu_retry = None;
            self.start_gpu(event_loop);
        }
        if let Some(ui) = self.ui.as_mut() {
            ui.flush_input();
            ui.update(self.clock.now());
            self.dirty |= ui.take_redraw();
            #[cfg(target_os = "windows")]
            if let Some(nc) = self.nc.as_ref() {
                nc.update(ui.size(), ui.hit_params());
            }
        }
        self.handle_actions(event_loop);
        self.sync_ime();
        self.update_accessibility(false);
        self.tick_save();
        self.tick_probe(event_loop);
        self.schedule(event_loop);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Wayland surfaces, buffers, and seat proxies live on winit's display connection,
        // which closes when the loop exits.
        self.surface = None;
        self.presenter = None;
        self.transfer = None;
        if let Some(p) = self.probe.as_mut().filter(|p| p.kind == ProbeKind::Resize && !p.done) {
            p.finish_resize();
        }
        if self.placement.save_at.is_some() {
            self.save_placement();
        }
        if let Some(mut w) = self.placement.writer.take() {
            w.finish();
        }
    }
}

/// Runs the slab until the window closes.
pub fn run(backend: Box<dyn Backend>, open_paths: Vec<PathBuf>) -> anyhow::Result<()> {
    run_with(backend, open_paths, Hooks::default())
}

/// [`run`] with `lighter-app`'s connections to the engine and to other processes.
pub fn run_with(backend: Box<dyn Backend>, open_paths: Vec<PathBuf>, hooks: Hooks) -> anyhow::Result<()> {
    let startup = Startup::begin();
    platform::raise_ui_thread_priority();
    #[cfg(windows)]
    platform::set_taskbar_identity();
    let mut builder = EventLoop::<AppEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        // Lighter builds its own menus after the first present.
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let event_loop =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder.build())).map_err(|panic| {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("");
            if message.contains("libxkbcommon-x11") {
                anyhow::anyhow!("The X11 keyboard library libxkbcommon-x11 is missing.")
            } else {
                anyhow::anyhow!("Could not initialize the display connection. {message}")
            }
        })??;
    #[cfg(target_os = "macos")]
    platform::install_finder(event_loop.create_proxy());
    startup.connect(&event_loop);
    event_loop.set_control_flow(ControlFlow::Wait);
    if let Some(give) = hooks.proxy {
        give(event_loop.create_proxy());
    }
    let mut app = App::new(&event_loop, startup, backend, open_paths);
    app.work_area = hooks.work_area;
    event_loop.run_app(&mut app)?;
    match app.error() {
        Some(err) => Err(anyhow::anyhow!("{err}")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_actions_reject_missing_files_and_directories_before_launch() {
        let dir = tempfile::tempdir().unwrap();
        for reveal in [true, false] {
            for path in [dir.path().to_path_buf(), dir.path().join("missing, file.png")] {
                assert_eq!(open_file(&path, reveal).unwrap_err().kind(), std::io::ErrorKind::NotFound);
            }
        }
    }

    #[test]
    fn early_paints_do_not_delay_the_first_paced_frame() {
        let start = Instant::now();
        let interval = Duration::from_millis(16);
        let mut due = next_frame_deadline(None, start, interval);
        for i in 1..=150 {
            let paint = start + Duration::from_millis(i);
            due = next_frame_deadline(Some(due), paint, interval);
            assert!(due > paint && due <= paint + interval);
        }
        let late = due + Duration::from_millis(2);
        assert_eq!(next_frame_deadline(Some(due), late, interval), due + interval);
        let resumed = late + Duration::from_secs(2);
        assert_eq!(next_frame_deadline(Some(due), resumed, interval), resumed + interval);
    }

    #[test]
    fn shortcuts_fall_back_to_the_physical_key() {
        assert_eq!(shortcut_char('z', PhysicalKey::Code(KeyCode::KeyZ)), 'z');
        assert_eq!(shortcut_char('я', PhysicalKey::Code(KeyCode::KeyZ)), 'z', "Cyrillic layout");
        assert_eq!(shortcut_char('ß', PhysicalKey::Code(KeyCode::Minus)), '-');
        assert_eq!(shortcut_char('é', PhysicalKey::Code(KeyCode::Digit2)), 'é', "no shortcut there");
    }

    #[test]
    fn poll_gpu_init_never_blocks_when_pending_and_reports_errors() {
        let (_tx, rx) = mpsc::channel();
        let pending = match poll_gpu_init(rx) {
            GpuPoll::Pending(rx) => rx,
            GpuPoll::Ready(_) => panic!("empty channel must stay pending"),
        };
        drop(_tx);
        match poll_gpu_init(pending) {
            GpuPoll::Ready(Err(err)) => assert_eq!(err, "GPU thread stopped"),
            _ => panic!("disconnected channel must report stop"),
        }

        let (tx, rx) = mpsc::channel();
        tx.send(Err(RenderError::NoAdapter("none".into()))).unwrap();
        match poll_gpu_init(rx) {
            GpuPoll::Ready(Err(err)) => assert!(err.contains("none"), "{err}"),
            _ => panic!("error result must surface"),
        }
    }
}
