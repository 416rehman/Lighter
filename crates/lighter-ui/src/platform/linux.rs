//! Linux: GNOME settings through `gsettings` (off the UI thread), monitors from winit with the
//! X11 `_NET_WORKAREA`, atomic X11 frames (`XMoveResizeWindow`), Wayland sizes, the CPU frames
//! shown before the GPU presents (`XPutImage`, `wl_shm`), /proc memory, xdg-open.

use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use wayland_backend::client::{Backend, ObjectId};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};

use winit::dpi::PhysicalSize;
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;
use x11_dl::xlib::{self, Xlib};

use super::{DesktopRect, MemoryInfo, Monitor, Settings};
use crate::raster::{Frame, PxRect};
use crate::ui::StripAction;

fn gsettings(schema: &str, key: &str) -> Option<String> {
    let out = std::process::Command::new("gsettings").args(["get", schema, key]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub fn read_settings() -> Settings {
    let reduced = gsettings("org.gnome.desktop.interface", "enable-animations").is_some_and(|v| v == "false");
    let text = gsettings("org.gnome.desktop.interface", "text-scaling-factor")
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map_or(1.0, |v| v.clamp(1.0, 3.0));
    // `gsettings` prints typed numbers as "uint32 400"; the value is the last word.
    let double_ms = gsettings("org.gnome.desktop.peripherals.mouse", "double-click")
        .and_then(|v| v.split_whitespace().last().and_then(|n| n.parse::<u32>().ok()))
        .unwrap_or(400);
    let strip = match gsettings("org.gnome.desktop.wm.preferences", "action-double-click-titlebar").as_deref() {
        Some("'minimize'") => StripAction::Minimize,
        Some("'menu'") => StripAction::Menu,
        Some("'none'") | Some("'lower'") => StripAction::None,
        _ => StripAction::Zoom,
    };
    Settings {
        reduced_motion: reduced,
        text_scale: text,
        double_click: f64::from(double_ms) / 1000.0,
        double_click_slop: crate::theme::geometry::DRAG_SLOP,
        strip_double_click: strip,
        tablet: false,
    }
}

/// GNOME settings are re-read when the window gains focus; nothing to watch.
pub fn watch_settings(_changed: impl Fn() + Send + 'static) {}

pub fn state_dir() -> Option<PathBuf> {
    match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(d) => Some(PathBuf::from(d).join("lighter")),
        None => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/lighter")),
    }
}

/// The X11 connection and window behind a winit window (`None` on Wayland).
pub struct X11 {
    xlib: Xlib,
    display: NonNull<xlib::Display>,
    window: c_ulong,
}

fn x11(window: &Window) -> Option<X11> {
    let RawWindowHandle::Xlib(w) = window.window_handle().ok()?.as_raw() else { return None };
    let RawDisplayHandle::Xlib(d) = window.display_handle().ok()?.as_raw() else { return None };
    let xlib = Xlib::open().ok()?;
    Some(X11 { xlib, display: d.display?.cast(), window: w.window })
}

impl X11 {
    fn root(&self) -> c_ulong {
        // SAFETY: winit's display connection is open for the window's lifetime.
        unsafe { (self.xlib.XDefaultRootWindow)(self.display.as_ptr()) }
    }

    /// CARDINAL values of a root-window property.
    fn cardinals(&self, name: &std::ffi::CStr, max: c_long) -> Vec<c_long> {
        let dpy = self.display.as_ptr();
        let mut values = Vec::new();
        // SAFETY: Xlib calls on winit's live display; the returned buffer holds `n` longs
        // (format-32 data is returned as C longs) and is freed once with XFree.
        unsafe {
            let atom = (self.xlib.XInternAtom)(dpy, name.as_ptr(), xlib::True);
            if atom == 0 {
                return values;
            }
            let (mut kind, mut format, mut n, mut after) = (0, 0, 0, 0);
            let mut data: *mut c_uchar = std::ptr::null_mut();
            let status = (self.xlib.XGetWindowProperty)(
                dpy,
                self.root(),
                atom,
                0,
                max,
                xlib::False,
                xlib::XA_CARDINAL,
                &mut kind,
                &mut format,
                &mut n,
                &mut after,
                &mut data,
            );
            if status == 0 && !data.is_null() {
                if format == 32 {
                    values.extend_from_slice(std::slice::from_raw_parts(data.cast::<c_long>(), n as usize));
                }
                (self.xlib.XFree)(data.cast::<c_void>());
            }
        }
        values
    }

    /// `_NET_WORKAREA` of the current desktop (one rect spanning every monitor).
    fn workarea(&self) -> Option<DesktopRect> {
        let desktop = self.cardinals(c"_NET_CURRENT_DESKTOP", 1).first().copied().unwrap_or(0).max(0) as usize;
        let all = self.cardinals(c"_NET_WORKAREA", 4 * 32);
        let r = all.get(desktop * 4..desktop * 4 + 4).or_else(|| all.get(0..4))?;
        Some(DesktopRect::new(r[0] as f64, r[1] as f64, r[2] as f64, r[3] as f64))
    }
}

fn intersect(a: DesktopRect, b: DesktopRect) -> DesktopRect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w = ((a.x + a.w).min(b.x + b.w) - x).max(0.0);
    let h = ((a.y + a.h).min(b.y + b.h) - y).max(0.0);
    DesktopRect::new(x, y, w, h)
}

fn monitor_of(handle: &winit::monitor::MonitorHandle, work: Option<DesktopRect>, unit: f64) -> Monitor {
    let (p, s) = (handle.position(), handle.size());
    let rect = DesktopRect::new(f64::from(p.x), f64::from(p.y), f64::from(s.width), f64::from(s.height));
    let work = work.map(|w| intersect(rect, w)).filter(|w| w.w > 0.0 && w.h > 0.0);
    Monitor { rect, work, scale: handle.scale_factor(), unit }
}

pub fn monitors(window: &Window) -> Vec<Monitor> {
    let x = x11(window);
    let work = x.as_ref().and_then(X11::workarea);
    let unit = window.scale_factor();
    let primary = window.primary_monitor();
    let mut list: Vec<Monitor> = Vec::new();
    for m in window.available_monitors() {
        let monitor = monitor_of(&m, work, unit);
        if primary.as_ref() == Some(&m) { list.insert(0, monitor) } else { list.push(monitor) }
    }
    list
}

pub fn window_monitor(window: &Window) -> Option<Monitor> {
    let handle = window.current_monitor()?;
    let work = x11(window).as_ref().and_then(X11::workarea);
    Some(monitor_of(&handle, work, window.scale_factor()))
}

pub fn window_frame(window: &Window) -> Option<DesktopRect> {
    x11(window)?;
    let p = window.outer_position().ok()?;
    let s = window.outer_size();
    Some(DesktopRect::new(f64::from(p.x), f64::from(p.y), f64::from(s.width), f64::from(s.height)))
}

pub fn set_frame(window: &Window, f: DesktopRect) {
    match x11(window) {
        Some(x) => {
            // SAFETY: Xlib calls on winit's live display and window, on the event-loop thread.
            unsafe {
                (x.xlib.XMoveResizeWindow)(
                    x.display.as_ptr(),
                    x.window,
                    f.x as c_int,
                    f.y as c_int,
                    f.w.max(1.0) as c_uint,
                    f.h.max(1.0) as c_uint,
                );
                (x.xlib.XFlush)(x.display.as_ptr());
            }
        }
        // Wayland: only the size can be asked for.
        None => {
            let _ = window.request_inner_size(PhysicalSize::new(f.w.max(1.0) as u32, f.h.max(1.0) as u32));
        }
    }
}

pub fn cursor_position(window: &Window) -> Option<(f64, f64)> {
    let x = x11(window)?;
    let (mut root, mut child) = (0, 0);
    let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
    let mut mask: c_uint = 0;
    // SAFETY: Xlib call on winit's live display; every out-pointer is a live local.
    let ok = unsafe {
        (x.xlib.XQueryPointer)(
            x.display.as_ptr(),
            x.root(),
            &mut root,
            &mut child,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut mask,
        )
    };
    (ok != 0).then(|| (f64::from(rx), f64::from(ry)))
}

/// Tiling is not observable until winit exposes the `xdg_toplevel` tiled states; the
/// compartment relies on the refusal fallback instead.
pub fn is_arranged(_window: &Window) -> bool {
    false
}

// -------------------------------------------------------------------------------------------
// CPU frames before the GPU

fn use_full_damage(first_frame: bool, damage: &[PxRect]) -> bool {
    first_frame || damage.is_empty() || damage.len() > 32
}

/// Shows CPU frames until the GPU presents: `XPutImage` into the window on X11, a `wl_shm`
/// buffer attached to its surface on Wayland. Both draw only once the window is mapped (X11)
/// or configured (Wayland): the first `RedrawRequested`.
pub enum FramePresenter {
    /// `shown_at`: when an image first went into the viewable window.
    X11 {
        x: Box<X11>,
        shown_at: Option<Instant>,
    },
    Wayland(Box<ShmSurface>),
}

impl FramePresenter {
    pub fn after_gpu(window: &Window) -> Option<Self> {
        let mut presenter = Self::new(window)?;
        presenter.exposed();
        Some(presenter)
    }

    pub fn new(window: &Window) -> Option<FramePresenter> {
        if let Some(x) = x11(window) {
            return Some(FramePresenter::X11 { x: Box::new(x), shown_at: None });
        }
        let RawWindowHandle::Wayland(w) = window.window_handle().ok()?.as_raw() else { return None };
        let RawDisplayHandle::Wayland(d) = window.display_handle().ok()?.as_raw() else { return None };
        ShmSurface::new(d.display, w.surface).map(|s| FramePresenter::Wayland(Box::new(s)))
    }

    pub fn present(&mut self, window: &Window, frame: &Frame) {
        self.present_damage(window, frame, &[]);
    }

    pub fn present_damage(&mut self, window: &Window, frame: &Frame, damage: &[PxRect]) {
        match self {
            FramePresenter::X11 { x, shown_at } => {
                let rects = if use_full_damage(shown_at.is_none(), damage) { &[][..] } else { damage };
                if x.put_image(frame, rects) {
                    shown_at.get_or_insert_with(Instant::now);
                }
            }
            FramePresenter::Wayland(s) => s.present(window, frame, damage),
        }
    }

    /// The window was exposed (mapped, or its first configure acknowledged): frames may draw.
    pub fn exposed(&mut self) {
        if let FramePresenter::Wayland(s) = self {
            s.configured = true;
        }
    }

    /// When a frame first reached the visible window.
    pub fn shown_at(&self) -> Option<Instant> {
        match self {
            FramePresenter::X11 { shown_at, .. } => *shown_at,
            FramePresenter::Wayland(s) => s.shown_at,
        }
    }
}

impl X11 {
    /// Puts `frame` into the window if it is viewable; returns whether it did.
    fn put_image(&self, frame: &Frame, damage: &[PxRect]) -> bool {
        let dpy = self.display.as_ptr();
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 {
            return false;
        }
        // SAFETY: Xlib calls on winit's live display and window. The image borrows the frame's
        // pixels for the duration of XPutImage only; its data pointer is cleared before
        // XDestroyImage so Xlib frees just the header.
        unsafe {
            let mut attrs: xlib::XWindowAttributes = std::mem::zeroed();
            if (self.xlib.XGetWindowAttributes)(dpy, self.window, &mut attrs) == 0
                || attrs.map_state != xlib::IsViewable
            {
                return false;
            }
            let image = (self.xlib.XCreateImage)(
                dpy,
                attrs.visual,
                attrs.depth as c_uint,
                xlib::ZPixmap,
                0,
                frame.pixels.as_ptr().cast_mut().cast::<c_char>(),
                w,
                h,
                32,
                (w * 4) as c_int,
            );
            if image.is_null() {
                return false;
            }
            // The pixels are native-endian words: say which, Xlib swaps for the server.
            (*image).byte_order = if cfg!(target_endian = "little") { xlib::LSBFirst } else { xlib::MSBFirst };
            let gc = (self.xlib.XCreateGC)(dpy, self.window, 0, std::ptr::null_mut());
            if damage.is_empty() || damage.len() > 32 {
                (self.xlib.XPutImage)(dpy, self.window, gc, image, 0, 0, 0, 0, w, h);
            } else {
                for r in damage {
                    (self.xlib.XPutImage)(
                        dpy,
                        self.window,
                        gc,
                        image,
                        r.x0,
                        r.y0,
                        r.x0,
                        r.y0,
                        (r.x1 - r.x0) as u32,
                        (r.y1 - r.y0) as u32,
                    );
                }
            }
            (self.xlib.XFreeGC)(dpy, gc);
            (*image).data = std::ptr::null_mut();
            (self.xlib.XDestroyImage)(image);
            (self.xlib.XFlush)(dpy);
        }
        true
    }
}

/// The registry's `wl_shm`; buffer and pool events need no handling (a buffer is replaced
/// only by the next frame, and destroyed only once the next one is attached).
#[derive(Default)]
struct ShmState {
    shm: Option<WlShm>,
}

impl Dispatch<WlRegistry, ()> for ShmState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event
            && interface == WlShm::interface().name
            && state.shm.is_none()
        {
            state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(1), qh, ()));
        }
    }
}

impl Dispatch<WlShm, ()> for ShmState {
    fn event(_: &mut Self, _: &WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlShmPool, ()> for ShmState {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: wayland_client::protocol::wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for ShmState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wayland_client::protocol::wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// winit's `wl_surface`, reached through its display on a private event queue, and the shared
/// memory buffer currently attached to it.
pub struct ShmSurface {
    conn: Connection,
    queue: EventQueue<ShmState>,
    state: ShmState,
    surface: WlSurface,
    buffer: Option<(WlShmPool, WlBuffer)>,
    configured: bool,
    shown_at: Option<Instant>,
}

impl ShmSurface {
    fn new(display: NonNull<c_void>, surface: NonNull<c_void>) -> Option<ShmSurface> {
        // SAFETY: winit's wl_display lives as long as its event loop, which outlives the window
        // and this presenter (dropped when the GPU takes over, or with the app before the loop).
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = ShmState::default();
        queue.roundtrip(&mut state).ok()?;
        state.shm.as_ref()?;
        // SAFETY: the pointer is winit's live wl_surface proxy for this window.
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }.ok()?;
        let surface = WlSurface::from_id(&conn, id).ok()?;
        Some(ShmSurface { conn, queue, state, surface, buffer: None, configured: false, shown_at: None })
    }

    fn present(&mut self, window: &Window, frame: &Frame, damage: &[PxRect]) {
        let (w, h) = (frame.width as i32, frame.height as i32);
        if !self.configured || w <= 0 || h <= 0 {
            return;
        }
        let Some(shm) = self.state.shm.as_ref() else { return };
        // `Argb8888` is a little-endian word whatever the host.
        let swapped: Vec<u32>;
        let words = if cfg!(target_endian = "little") {
            &frame.pixels
        } else {
            swapped = frame.pixels.iter().map(|p| p.swap_bytes()).collect();
            &swapped
        };
        let bytes: &[u8] = bytemuck::cast_slice(words);
        let Some(fd) = shm_file(bytes) else { return };
        let qh = self.queue.handle();
        let pool = shm.create_pool(fd.as_fd(), bytes.len() as i32, &qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
        self.surface.attach(Some(&buffer), 0, 0);
        if self.surface.version() < 4 {
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        } else if use_full_damage(self.shown_at.is_none(), damage) {
            self.surface.damage_buffer(0, 0, w, h);
        } else {
            for r in damage {
                self.surface.damage_buffer(r.x0, r.y0, r.x1 - r.x0, r.y1 - r.y0);
            }
        }
        // Request the frame callback only when a commit follows immediately;
        // an uncommitted wl_surface.frame leaves winit suppressing RedrawRequested.
        window.pre_present_notify();
        self.surface.commit();
        self.shown_at.get_or_insert_with(Instant::now);
        if let Some((old_pool, old_buffer)) = self.buffer.replace((pool, buffer)) {
            old_buffer.destroy();
            old_pool.destroy();
        }
        let _ = self.conn.flush();
        let _ = self.queue.dispatch_pending(&mut self.state);
    }
}

impl Drop for ShmSurface {
    fn drop(&mut self) {
        // The swapchain's buffer is attached by now; ours is no longer in use.
        if let Some((pool, buffer)) = self.buffer.take() {
            buffer.destroy();
            pool.destroy();
            let _ = self.conn.flush();
        }
    }
}

/// An anonymous shared-memory file holding `bytes`, for `wl_shm`.
fn shm_file(bytes: &[u8]) -> Option<OwnedFd> {
    // SAFETY: memfd_create takes a NUL-terminated name and flags; a non-negative result is a
    // new file descriptor this function then owns.
    let fd = unsafe { libc::memfd_create(c"lighter-frame".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was just created and is owned by nothing else.
    let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.write_all(bytes).ok()?;
    Some(file.into())
}

/// The kernel reclaims clean pages under pressure; there is no per-process trim call.
pub fn trim_working_set() {}

pub fn memory_info() -> Option<MemoryInfo> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let mut f = statm.split_whitespace().map(|v| v.parse::<u64>().ok());
    let _size = f.next()??;
    let resident = f.next()??;
    let shared = f.next()??;
    const PAGE: u64 = 4096;
    Some(MemoryInfo { resident: resident * PAGE, private: resident.saturating_sub(shared) * PAGE })
}

pub fn process_cpu_time() -> Option<Duration> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts points to a writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) } != 0 {
        return None;
    }
    Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
}

pub fn since_process_start() -> Option<Duration> {
    None
}

pub fn raise_ui_thread_priority() {}

pub fn reveal(path: &Path) -> std::io::Result<()> {
    let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
    std::process::Command::new("xdg-open").arg(dir).spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_areas_clip_to_each_monitor() {
        let left = DesktopRect::new(0.0, 0.0, 1920.0, 1080.0);
        let right = DesktopRect::new(1920.0, 0.0, 2560.0, 1440.0);
        let work = DesktopRect::new(0.0, 32.0, 4480.0, 1408.0);
        assert_eq!(intersect(left, work), DesktopRect::new(0.0, 32.0, 1920.0, 1048.0));
        assert_eq!(intersect(right, work), DesktopRect::new(1920.0, 32.0, 2560.0, 1408.0));
    }

    #[test]
    fn full_damage_is_used_for_first_frame_empty_or_many_rects() {
        let one = [PxRect { x0: 0, y0: 0, x1: 10, y1: 10 }];
        assert!(use_full_damage(true, &one));
        assert!(!use_full_damage(false, &one));
        assert!(use_full_damage(false, &[]));
        let many = vec![one[0]; 33];
        assert!(use_full_damage(false, &many));
    }
}
