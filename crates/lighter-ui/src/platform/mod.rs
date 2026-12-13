//! The OS services the slab needs beyond winit: settings read off the UI thread (reduced
//! motion, text scale, double-click, tablet mode), monitors and work areas, atomic window
//! frames, window modes, native window styling, the CPU frames shown before the GPU presents
//! ([`FramePresenter`]), placement memory, working-set trimming, memory and startup
//! measurements, revealing a file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use winit::window::Window;

use crate::layout::compartment::WindowMode;
use crate::layout::{Point, Rect};
use crate::ui::StripAction;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
pub mod transfer;
pub mod window_state;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(all(unix, not(target_os = "macos")))]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(target_os = "windows")]
use windows as imp;

/// Shows CPU-drawn frames ([`crate::raster`]) in the window until the GPU presents: a GDI paint
/// on Windows, a layer's contents on macOS, `XPutImage` on X11 and a `wl_shm` buffer on
/// Wayland. Dropping it hands the window to the swapchain.
pub use imp::FramePresenter;
#[cfg(target_os = "macos")]
pub use macos::{install_finder, install_menus};

/// Register the per-user Quick Action / file-manager handlers through the same implementation
/// as the CLI. A missing sibling is normal when only the UI was built from source.
#[cfg(unix)]
pub(crate) fn register_shell() {
    let Ok(exe) = std::env::current_exe() else { return };
    let cli = exe.with_file_name("lighter");
    if !cli.is_file() {
        return;
    }
    #[cfg(target_os = "macos")]
    if macos::needs_installation(&exe) {
        return;
    }
    let result = std::process::Command::new(cli).args(["shell", "install", "--quiet", "--if-missing"]).status();
    if !matches!(result, Ok(status) if status.success()) {
        tracing::warn!(?result, "file-manager registration failed");
    }
}
#[cfg(target_os = "windows")]
pub use windows::{
    NcEvent, NcHook, WarmUp, activate, app_icons, apply_window_style, disable_press_feedback, hwnd, pointer_kind,
    set_background_brush, set_border_color, set_class_icons, set_input_scope, set_taskbar_identity, show_maximized,
    warm_up,
};

use window_state::MonitorKey;

/// Process memory as the OS reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    /// Resident set (Windows working set).
    pub resident: u64,
    /// Private committed bytes.
    pub private: u64,
}

/// OS settings the UI follows. Reading them can block (registry, `gsettings`, defaults), so
/// [`read_settings`] runs on a worker thread, never the UI thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// Windows client-area animations off, macOS Reduce Motion, GNOME `enable-animations=false`.
    pub reduced_motion: bool,
    /// OS text size `t_os` (Windows `TextScaleFactor`, GNOME `text-scaling-factor`; else 1).
    pub text_scale: f32,
    /// Double-click interval (s) and slop (logical px).
    pub double_click: f64,
    pub double_click_slop: f32,
    /// What a title-bar double-click does where the strip handles it client-side.
    pub strip_double_click: StripAction,
    /// Windows tablet mode on a touch screen: touch posture from the start.
    pub tablet: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            reduced_motion: false,
            text_scale: 1.0,
            double_click: 0.5,
            double_click_slop: 4.0,
            strip_double_click: StripAction::Zoom,
            tablet: false,
        }
    }
}

/// Reads every [`Settings`] field (blocking; call it off the UI thread).
pub fn read_settings() -> Settings {
    imp::read_settings()
}

/// Calls `changed` whenever the OS reports a settings change it can watch without polling
/// (Windows: the text-size registry value). Other changes arrive with focus and
/// `WM_SETTINGCHANGE`, where the caller re-reads.
pub fn watch_settings(changed: impl Fn() + Send + 'static) {
    imp::watch_settings(changed);
}

/// A rectangle in native desktop units: physical px on Windows and X11, points on macOS, with
/// y growing downwards from the primary monitor's top-left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DesktopRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl DesktopRect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> DesktopRect {
        DesktopRect { x, y, w, h }
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    /// Area shared with `other`.
    pub fn overlap(&self, other: &DesktopRect) -> f64 {
        let w = (self.x + self.w).min(other.x + other.w) - self.x.max(other.x);
        let h = (self.y + self.h).min(other.y + other.h) - self.y.max(other.y);
        w.max(0.0) * h.max(0.0)
    }
}

/// One monitor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    pub rect: DesktopRect,
    /// Work area (without task bars and docks); `None` where the platform hides it (Wayland).
    pub work: Option<DesktopRect>,
    /// Physical px per logical px.
    pub scale: f64,
    /// Native desktop units per logical px (the scale on Windows and X11, 1 on macOS).
    pub unit: f64,
}

impl Monitor {
    /// The key placement memory files this monitor under.
    pub fn key(&self) -> MonitorKey {
        MonitorKey::new(
            self.rect.w.round() as u32,
            self.rect.h.round() as u32,
            self.scale,
            self.rect.x.round() as i32,
            self.rect.y.round() as i32,
        )
    }

    /// The work area, or the whole monitor where it is unknown.
    pub fn work_or_rect(&self) -> DesktopRect {
        self.work.unwrap_or(self.rect)
    }

    /// The work area in logical px with its top-left at (0, 0) (the UI's placement space).
    pub fn logical_work(&self) -> Rect {
        let w = self.work_or_rect();
        Rect::new(0.0, 0.0, (w.w / self.unit) as f32, (w.h / self.unit) as f32)
    }

    /// A desktop point in the placement space.
    pub fn to_logical(&self, x: f64, y: f64) -> Point {
        let w = self.work_or_rect();
        Point::new(((x - w.x) / self.unit) as f32, ((y - w.y) / self.unit) as f32)
    }

    /// A placement-space rect on the desktop (rounded to whole units).
    pub fn to_desktop(&self, r: Rect) -> DesktopRect {
        let w = self.work_or_rect();
        DesktopRect::new(
            (w.x + f64::from(r.x) * self.unit).round(),
            (w.y + f64::from(r.y) * self.unit).round(),
            (f64::from(r.w) * self.unit).round(),
            (f64::from(r.h) * self.unit).round(),
        )
    }
}

/// Every monitor (the first is the primary where the platform says so).
pub fn monitors(window: &Window) -> Vec<Monitor> {
    imp::monitors(window)
}

/// The monitor the window is on (the nearest one by area).
pub fn window_monitor(window: &Window) -> Option<Monitor> {
    imp::window_monitor(window)
}

/// The monitor under a desktop point, if any.
pub fn monitor_at(monitors: &[Monitor], x: f64, y: f64) -> Option<Monitor> {
    monitors.iter().copied().find(|m| m.rect.contains(x, y))
}

/// The window's outer frame on the desktop (`None` where the platform hides it: Wayland).
pub fn window_frame(window: &Window) -> Option<DesktopRect> {
    imp::window_frame(window)
}

/// Moves and sizes the window in one atomic call (`SetWindowPos`, `setFrame:display:`,
/// `XMoveResizeWindow`; Wayland can only size). The size is the inner size: the undecorated
/// window's frame is its content.
pub fn set_frame(window: &Window, frame: DesktopRect) {
    imp::set_frame(window, frame);
}

/// The pointer on the desktop (`None` on Wayland).
pub fn cursor_position(window: &Window) -> Option<(f64, f64)> {
    imp::cursor_position(window)
}

/// How the OS holds the window now, never Lighter's last request.
pub fn window_mode(window: &Window) -> WindowMode {
    if window.fullscreen().is_some() {
        WindowMode::FullScreen
    } else if is_maximized(window) {
        WindowMode::Maximized
    } else if imp::is_arranged(window) {
        WindowMode::Arranged
    } else {
        WindowMode::Normal
    }
}

fn is_maximized(window: &Window) -> bool {
    #[cfg(target_os = "windows")]
    return imp::is_maximized(window);
    #[cfg(not(target_os = "windows"))]
    return window.is_maximized();
}

/// The frame a maximized or snapped window returns to, where the OS keeps one (Windows);
/// elsewhere the app remembers the last normal frame itself.
pub fn restore_frame(window: &Window) -> Option<DesktopRect> {
    #[cfg(target_os = "windows")]
    return imp::restore_frame(window);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
        None
    }
}

/// The machine-local placement memory file: `%LOCALAPPDATA%\Lighter`,
/// `~/Library/Application Support/Lighter`, `$XDG_STATE_HOME/lighter`.
pub fn window_state_path() -> Option<PathBuf> {
    imp::state_dir().map(|d| d.join(window_state::FILE_NAME))
}

/// Returns pages the UI does not touch while idle to the OS.
pub fn trim_working_set() {
    imp::trim_working_set();
}

pub fn memory_info() -> Option<MemoryInfo> {
    imp::memory_info()
}

/// Time since the OS created this process (cold-start measurement).
pub fn since_process_start() -> Option<Duration> {
    imp::since_process_start()
}

/// User + kernel CPU time this process has consumed (idle-cost measurement).
pub fn process_cpu_time() -> Option<Duration> {
    imp::process_cpu_time()
}

/// The UI thread runs above normal priority so compression workers never starve it.
pub fn raise_ui_thread_priority() {
    imp::raise_ui_thread_priority();
}

/// Opens the file manager with `path` selected.
pub fn reveal(path: &Path) -> std::io::Result<()> {
    imp::reveal(path)
}

#[cfg(target_os = "windows")]
pub use windows::open_document;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_space_round_trips() {
        let m = Monitor {
            rect: DesktopRect::new(-2560.0, 0.0, 2560.0, 1440.0),
            work: Some(DesktopRect::new(-2560.0, 0.0, 2560.0, 1392.0)),
            scale: 1.5,
            unit: 1.5,
        };
        assert_eq!(m.logical_work(), Rect::new(0.0, 0.0, 2560.0 / 1.5, 928.0));
        let p = m.to_logical(-2560.0 + 150.0, 300.0);
        assert_eq!(p, Point::new(100.0, 200.0));
        let r = m.to_desktop(Rect::new(100.0, 200.0, 920.0, 336.0));
        assert_eq!(r, DesktopRect::new(-2410.0, 300.0, 1380.0, 504.0));
        assert_eq!(m.key(), MonitorKey::new(2560, 1440, 1.5, -2560, 0));
        let a = DesktopRect::new(0.0, 0.0, 100.0, 100.0);
        assert_eq!(a.overlap(&DesktopRect::new(50.0, 50.0, 100.0, 100.0)), 2500.0);
    }
}
