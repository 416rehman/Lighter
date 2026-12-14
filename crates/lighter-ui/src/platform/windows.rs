//! Win32: the non-client hit-test subclass (Snap Layouts, system menu, Aero Snap, touch move
//! and resize), monitors and atomic frames, window modes, settings and the text-size watcher,
//! DWM corners and border, the CPU frames painted before the GPU presents, pointer kinds,
//! input scope, working set.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{BOOL, FILETIME, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmExtendFrameIntoClientArea,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateSolidBrush, DIB_RGB_COLORS, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow, ReleaseDC, SRCCOPY, ScreenToClient, StretchDIBits,
};
use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows_sys::Win32::System::ProcessStatus::{K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, RRF_RT_REG_DWORD, RegCloseKey, RegGetValueW,
    RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows_sys::Win32::UI::Accessibility::{
    AutomationIdentifierType_Property, ControlType_Property_GUID, UiaLookupId,
};
use windows_sys::Win32::UI::Controls::{
    FEEDBACK_PEN_PRESSANDHOLD, FEEDBACK_PEN_RIGHTTAP, FEEDBACK_TOUCH_PRESSANDHOLD, FEEDBACK_TOUCH_RIGHTTAP, MARGINS,
    SetWindowFeedbackSetting,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetDoubleClickTime, SetCapture, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::Input::Pointer::GetPointerType;
use windows_sys::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETAUTOHIDEBAREX, APPBARDATA, DefSubclassProc, RemoveWindowSubclass,
    SHAppBarMessage, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GCLP_HBRBACKGROUND, GetClientRect, GetCursorPos, GetSystemMetrics, GetWindowPlacement, GetWindowRect,
    IsWindowVisible, IsZoomed, NCCALCSIZE_PARAMS, PT_MOUSE, PT_PEN, PT_TOUCH, SM_CONVERTIBLESLATEMODE, SM_CXDOUBLECLK,
    SM_CXICON, SM_CXSMICON, SM_MAXIMUMTOUCHES, SPI_GETCLIENTAREAANIMATION, SW_SHOWMAXIMIZED, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetClassLongPtrW, SetForegroundWindow, SetWindowPos,
    ShowWindow, SystemParametersInfoW, WINDOWPLACEMENT, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_NCCALCSIZE, WM_NCDESTROY,
    WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
    WM_SETTINGCHANGE, WindowFromPoint,
};
use windows_sys::core::GUID;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::{DesktopRect, MemoryInfo, Monitor, Settings};
use crate::layout::Point;
use crate::layout::compartment::WindowMode;
use crate::raster::{Frame, PxRect};
use crate::theme::Rgba;
use crate::ui::chrome::{self, HitParams, nc};
use crate::ui::{PointerKind, StripAction};

/// `DWMWA_COLOR_NONE`: no DWM border (maximized and full-screen windows).
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
/// `IS_NUMBER` / `IS_DEFAULT` input scopes (inputscope.h).
const IS_DEFAULT: i32 = 0;
const IS_NUMBER: i32 = 29;
/// Subclass id of the non-client hook.
const NC_SUBCLASS: usize = 0x4C47_4854;
/// Subclass id of the CPU frame painter.
const FRAME_SUBCLASS: usize = 0x4C47_4646;
/// Inset of an auto-hide task bar's edge while maximized, so the bar can still be revealed.
const AUTOHIDE_INSET: i32 = 2;
const ACCESSIBILITY_KEY: &str = "Software\\Microsoft\\Accessibility";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The window's HWND (0 if winit handed us something else).
pub fn hwnd(window: &Window) -> HWND {
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

// -------------------------------------------------------------------------------------------
// Settings

fn reduced_motion() -> bool {
    let mut enabled: BOOL = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to the pointer we pass, which points
    // to a live local of that type.
    let ok = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&mut enabled as *mut BOOL).cast::<c_void>(), 0)
    };
    ok != 0 && enabled == 0
}

/// `HKCU\Software\Microsoft\Accessibility\TextScaleFactor` / 100 (100-225; absent = 1).
fn text_scale_factor() -> f32 {
    let (key, value) = (wide(ACCESSIBILITY_KEY), wide("TextScaleFactor"));
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: both strings are NUL-terminated and outlive the call; `data` and `size` are live
    // locals sized for the REG_DWORD the flags restrict the value to.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast::<c_void>(),
            &mut size,
        )
    };
    if status == 0 { (data as f32 / 100.0).clamp(1.0, 2.25) } else { 1.0 }
}

pub fn read_settings() -> Settings {
    // SAFETY: plain metric queries without pointers.
    let (slop_px, slate, touches, interval) = unsafe {
        (
            GetSystemMetrics(SM_CXDOUBLECLK),
            GetSystemMetrics(SM_CONVERTIBLESLATEMODE),
            GetSystemMetrics(SM_MAXIMUMTOUCHES),
            GetDoubleClickTime(),
        )
    };
    Settings {
        reduced_motion: reduced_motion(),
        text_scale: text_scale_factor(),
        double_click: f64::from(interval) / 1000.0,
        double_click_slop: (slop_px as f32 / 2.0).max(2.0),
        // The strip is the caption: Windows runs its own double-click.
        strip_double_click: StripAction::Zoom,
        tablet: slate == 0 && touches > 0,
    }
}

/// Watches the text-size value with `RegNotifyChangeKeyValue` on its own thread (no WinRT).
pub fn watch_settings(changed: impl Fn() + Send + 'static) {
    let spawned = std::thread::Builder::new().name("lighter-text-scale".into()).spawn(move || {
        let path = wide(ACCESSIBILITY_KEY);
        let mut key: HKEY = 0;
        // SAFETY: `path` is NUL-terminated and `key` a live out-parameter.
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_NOTIFY, &mut key) };
        if status != 0 {
            tracing::info!(status, "no accessibility key to watch; text size is read on focus");
            return;
        }
        loop {
            // SAFETY: `key` is open with KEY_NOTIFY; with no event the call blocks this worker
            // thread until a value under the key changes.
            let status = unsafe { RegNotifyChangeKeyValue(key, 0, REG_NOTIFY_CHANGE_LAST_SET, 0, 0) };
            if status != 0 {
                tracing::warn!(status, "text-size watcher stopped");
                break;
            }
            changed();
        }
        // SAFETY: `key` was opened above and is closed once.
        unsafe { RegCloseKey(key) };
    });
    if let Err(err) = spawned {
        tracing::warn!(%err, "cannot start the text-size watcher");
    }
}

pub fn state_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Lighter"))
}

// -------------------------------------------------------------------------------------------
// Monitors and frames

fn rect(r: RECT) -> DesktopRect {
    DesktopRect::new(f64::from(r.left), f64::from(r.top), f64::from(r.right - r.left), f64::from(r.bottom - r.top))
}

fn monitor_info(hmon: HMONITOR) -> Option<Monitor> {
    // SAFETY: MONITORINFO is plain data; zero is valid before cbSize is set.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // SAFETY: `info` is a live MONITORINFO with cbSize set.
    if unsafe { GetMonitorInfoW(hmon, &mut info) } == 0 {
        return None;
    }
    let (mut dx, mut dy) = (96u32, 96u32);
    // SAFETY: both out-pointers are live locals.
    let hr = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    let scale = if hr >= 0 && dx > 0 { f64::from(dx) / 96.0 } else { 1.0 };
    // The process is per-monitor DPI aware: monitor rects are physical px.
    Some(Monitor { rect: rect(info.rcMonitor), work: Some(rect(info.rcWork)), scale, unit: scale })
}

unsafe extern "system" fn collect_monitor(hmon: HMONITOR, _dc: HDC, _clip: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` is the `&mut Vec<Monitor>` `monitors` passes, alive for the enumeration.
    let list = unsafe { &mut *(data as *mut Vec<Monitor>) };
    if let Some(m) = monitor_info(hmon) {
        // The primary monitor (origin 0, 0) first.
        if m.rect.x == 0.0 && m.rect.y == 0.0 { list.insert(0, m) } else { list.push(m) }
    }
    1
}

pub fn monitors(_window: &Window) -> Vec<Monitor> {
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: the callback only runs during this call and receives a pointer to `list`.
    unsafe {
        EnumDisplayMonitors(0, std::ptr::null(), Some(collect_monitor), (&mut list as *mut Vec<Monitor>) as LPARAM);
    }
    list
}

pub fn window_monitor(window: &Window) -> Option<Monitor> {
    let hwnd = hwnd(window);
    // SAFETY: MonitorFromWindow accepts any HWND; NEAREST always returns a monitor.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_info(hmon)
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: `r` is a live RECT.
    (hwnd != 0 && unsafe { GetWindowRect(hwnd, &mut r) } != 0).then_some(r)
}

pub fn window_frame(window: &Window) -> Option<DesktopRect> {
    window_rect(hwnd(window)).map(rect)
}

pub fn set_frame(window: &Window, f: DesktopRect) {
    let hwnd = hwnd(window);
    // SAFETY: `hwnd` is this thread's live window; SetWindowPos has no pointer arguments.
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            0,
            f.x as i32,
            f.y as i32,
            f.w.max(1.0) as i32,
            f.h.max(1.0) as i32,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    if ok == 0 {
        tracing::warn!(?f, "SetWindowPos failed");
    }
}

/// Shows the hidden window maximized on the monitor it was placed on, keeping the placed rect
/// as its restore rect (winit's `set_maximized` on a hidden window would flash it).
/// Maximized, read from the window style: unlike winit's flag it is already set when the
/// `Moved` of a maximize arrives.
pub fn is_maximized(window: &Window) -> bool {
    // SAFETY: IsZoomed accepts any HWND.
    unsafe { IsZoomed(hwnd(window)) != 0 }
}

/// The frame a maximized or snapped window restores to (`rcNormalPosition`), in desktop
/// coordinates. Windows keeps the pre-snap rect there, so a snapped window saves the frame the
/// user had before snapping.
pub fn restore_frame(window: &Window) -> Option<DesktopRect> {
    // SAFETY: WINDOWPLACEMENT is plain data; `length` is set as the API requires.
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
    // SAFETY: `wp` is a live WINDOWPLACEMENT.
    if unsafe { GetWindowPlacement(hwnd(window), &mut wp) } == 0 {
        return None;
    }
    // Workspace coordinates are offset by task bars docked at the primary monitor's left or top.
    // SAFETY: MonitorFromPoint has no pointer arguments; PRIMARY always returns a monitor.
    let primary = monitor_info(unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) })?;
    let work = primary.work_or_rect();
    let r = rect(wp.rcNormalPosition);
    Some(DesktopRect { x: r.x + work.x - primary.rect.x, y: r.y + work.y - primary.rect.y, ..r })
}

pub fn show_maximized(window: &Window) {
    // SAFETY: `hwnd` is this thread's live window.
    unsafe { ShowWindow(hwnd(window), SW_SHOWMAXIMIZED) };
}

/// Brings the window to the foreground. It is shown without activation first: activating
/// loads the IME and text services (30 to 40 ms) before the window paints.
pub fn activate(window: &Window) {
    // SAFETY: `hwnd` is this thread's live window.
    unsafe { SetForegroundWindow(hwnd(window)) };
}

pub fn cursor_position(_window: &Window) -> Option<(f64, f64)> {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: `p` is a live POINT.
    (unsafe { GetCursorPos(&mut p) } != 0).then(|| (f64::from(p.x), f64::from(p.y)))
}

type IsWindowArrangedFn = unsafe extern "system" fn(HWND) -> BOOL;

fn is_window_arranged_fn() -> Option<IsWindowArrangedFn> {
    static FN: OnceLock<Option<IsWindowArrangedFn>> = OnceLock::new();
    *FN.get_or_init(|| {
        let module = wide("user32.dll");
        // SAFETY: user32 is loaded in every GUI process; the name is NUL-terminated. The
        // export, where present, has the documented `BOOL IsWindowArranged(HWND)` signature.
        unsafe {
            let user32 = GetModuleHandleW(module.as_ptr());
            if user32 == 0 {
                return None;
            }
            GetProcAddress(user32, c"IsWindowArranged".as_ptr().cast())
                .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, IsWindowArrangedFn>(f))
        }
    })
}

/// Snapped (Aero Snap, Snap Layouts): `IsWindowArranged`, else the frame spans the work
/// area's height (±1 px).
pub fn is_arranged(window: &Window) -> bool {
    let hwnd = hwnd(window);
    if let Some(f) = is_window_arranged_fn() {
        // SAFETY: `hwnd` is a live window; the function only reads it.
        return unsafe { f(hwnd) } != 0;
    }
    let (Some(r), Some(m)) = (window_rect(hwnd), window_monitor(window)) else { return false };
    let work = m.work_or_rect();
    (f64::from(r.top) - work.y).abs() <= 1.0 && (f64::from(r.bottom) - (work.y + work.h)).abs() <= 1.0
}

// -------------------------------------------------------------------------------------------
// Pointers, feedback, input scope

/// What kind of device produced pointer `id` (winit's touch id is the Win32 pointer id).
pub fn pointer_kind(id: u64) -> Option<PointerKind> {
    let mut kind = 0;
    // SAFETY: `kind` is a live POINTER_INPUT_TYPE.
    if unsafe { GetPointerType(id as u32, &mut kind) } == 0 {
        return None;
    }
    match kind {
        PT_PEN => Some(PointerKind::Pen),
        PT_TOUCH => Some(PointerKind::Touch),
        PT_MOUSE => Some(PointerKind::Mouse),
        _ => None,
    }
}

/// Press-and-hold and right-tap feedback off: a long press is Lighter's.
pub fn disable_press_feedback(window: &Window) {
    let hwnd = hwnd(window);
    let off: BOOL = 0;
    for kind in [FEEDBACK_TOUCH_PRESSANDHOLD, FEEDBACK_PEN_PRESSANDHOLD, FEEDBACK_TOUCH_RIGHTTAP, FEEDBACK_PEN_RIGHTTAP]
    {
        // SAFETY: the configuration is one BOOL read during the call.
        unsafe {
            SetWindowFeedbackSetting(hwnd, kind, 0, std::mem::size_of::<BOOL>() as u32, (&off as *const BOOL).cast());
        }
    }
}

type SetInputScopeFn = unsafe extern "system" fn(HWND, i32) -> i32;

/// Touch keyboards show digits for numeric fields (`SetInputScope(IS_NUMBER)` from msctf).
pub fn set_input_scope(window: &Window, numeric: bool) {
    static FN: OnceLock<Option<SetInputScopeFn>> = OnceLock::new();
    let f = *FN.get_or_init(|| {
        let module = wide("msctf.dll");
        // SAFETY: msctf ships with every Windows since Vista; the name is NUL-terminated and
        // the export has the documented `HRESULT SetInputScope(HWND, InputScope)` signature.
        unsafe {
            let lib = LoadLibraryW(module.as_ptr());
            if lib == 0 {
                return None;
            }
            GetProcAddress(lib, c"SetInputScope".as_ptr().cast())
                .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, SetInputScopeFn>(f))
        }
    });
    if let Some(f) = f {
        // SAFETY: `hwnd` is this thread's live window.
        let hr = unsafe { f(hwnd(window), if numeric { IS_NUMBER } else { IS_DEFAULT }) };
        if hr < 0 {
            tracing::debug!(hr, "SetInputScope failed");
        }
    }
}

// -------------------------------------------------------------------------------------------
// DWM

/// The application icon (group 1, which `build.rs` embeds) at the system's small and large icon
/// sizes: the window's `ICON_SMALL` and the taskbar and Alt+Tab `ICON_BIG`. Loading each size
/// exactly keeps Windows from scaling one image for both. `None` when the executable carries no
/// icon (a non-MSVC build).
pub fn app_icons() -> (Option<winit::window::Icon>, Option<winit::window::Icon>) {
    use winit::platform::windows::IconExtWindows;
    // SAFETY: plain metric queries without pointers.
    let (small, big) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CXICON)) };
    let load = |size: i32| {
        let size = u32::try_from(size).ok().filter(|&s| s > 0).map(|s| winit::dpi::PhysicalSize::new(s, s));
        winit::window::Icon::from_resource(1, size).ok()
    };
    (load(small), load(big))
}

/// Match the installer's Start menu shortcut and the per-user shell association.
/// Set this before any windows are created, including winit's helper window.
pub fn set_taskbar_identity() {
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    // SAFETY: the literal is a valid NUL-terminated identifier with static lifetime.
    if let Err(e) = unsafe { SetCurrentProcessExplicitAppUserModelID(windows::core::w!("Lighter.Lighter")) } {
        tracing::warn!(%e, "could not set the taskbar application ID");
    }
}

/// Explorer can request the class icons independently of WM_GETICON. Use shared
/// module resources so changing a window icon can never invalidate a class handle.
pub fn set_class_icons(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GCLP_HICON, GCLP_HICONSM, IMAGE_ICON, LR_SHARED, LoadImageW};
    // SAFETY: resource group 1 is linked into this executable. LR_SHARED handles
    // live as long as the module, and the class belongs to this process.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        if module == 0 {
            return;
        }
        for (slot, metric) in [(GCLP_HICON, SM_CXICON), (GCLP_HICONSM, SM_CXSMICON)] {
            let size = GetSystemMetrics(metric);
            let icon = LoadImageW(module, std::ptr::without_provenance(1), IMAGE_ICON, size, size, LR_SHARED);
            if icon != 0 {
                SetClassLongPtrW(hwnd, slot, icon);
            }
        }
    }
}

/// Paints the window's class background in `color` so the very first composition (before the
/// GPU presents) already shows `canvas_base` instead of white.
pub fn set_background_brush(hwnd: isize, color: Rgba) {
    // SAFETY: CreateSolidBrush has no preconditions; the brush is owned by the window class for
    // the life of the process. `hwnd` is a live window owned by this thread.
    unsafe {
        let brush = CreateSolidBrush(color.to_colorref());
        if brush != 0 {
            SetClassLongPtrW(hwnd as HWND, GCLP_HBRBACKGROUND, brush);
        }
    }
}

/// Windows 11 rounded corners and the 1 px border colour. Returns false where DWM does not
/// support corner preferences (Windows 10), so the caller draws the border itself.
pub fn apply_window_style(hwnd: isize, border: Rgba) -> bool {
    let pref = DWMWCP_ROUND;
    // SAFETY: the attribute value is a 4-byte DWM_WINDOW_CORNER_PREFERENCE read during the call.
    let hr = unsafe {
        DwmSetWindowAttribute(
            hwnd as HWND,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&pref as *const i32).cast::<c_void>(),
            4,
        )
    };
    hr >= 0 && set_border_color(hwnd, Some(border))
}

/// Sets the DWM border colour (the drag-over rim cross-fades through it); `None` removes the
/// border (`DWMWA_COLOR_NONE`) while maximized or full screen.
pub fn set_border_color(hwnd: isize, color: Option<Rgba>) -> bool {
    let colorref = color.map_or(DWMWA_COLOR_NONE, Rgba::to_colorref);
    // SAFETY: the attribute value is a 4-byte COLORREF read during the call.
    let hr = unsafe {
        DwmSetWindowAttribute(hwnd as HWND, DWMWA_BORDER_COLOR as u32, (&colorref as *const u32).cast::<c_void>(), 4)
    };
    hr >= 0
}

// -------------------------------------------------------------------------------------------
// Non-client hit testing

/// What the non-client hook reports to the event loop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NcEvent {
    /// The pointer moved over a non-client part (logical client coordinates).
    Move(Point),
    /// It left the window's non-client parts.
    Leave,
    /// The primary button went down on a dot; the release arrives as a client button-up.
    Press(Point),
    /// A system setting changed (`WM_SETTINGCHANGE`).
    SettingsChanged,
    /// The display layout changed (`WM_DISPLAYCHANGE`).
    DisplayChanged,
}

/// The snapshot `WM_NCHITTEST` answers from in O(1), and the sink its events go to.
struct NcShared {
    w: AtomicU32,
    h: AtomicU32,
    mode: AtomicU8,
    touch: AtomicBool,
    gap: AtomicU32,
    batch: AtomicU8,
    has_selection: AtomicBool,
    can_group_tiles: AtomicBool,
    grouped_tiles: AtomicBool,
    tracking: AtomicBool,
    sink: Box<dyn Fn(NcEvent) + Send + Sync>,
}

fn mode_code(mode: WindowMode) -> u8 {
    match mode {
        WindowMode::Normal => 0,
        WindowMode::Arranged => 1,
        WindowMode::Maximized => 2,
        WindowMode::FullScreen => 3,
    }
}

fn mode_from(code: u8) -> WindowMode {
    match code {
        1 => WindowMode::Arranged,
        2 => WindowMode::Maximized,
        3 => WindowMode::FullScreen,
        _ => WindowMode::Normal,
    }
}

fn run_state_code(state: Option<crate::backend::RunState>) -> u8 {
    use crate::backend::RunState;
    match state {
        None => 0,
        Some(RunState::Running) => 1,
        Some(RunState::Queued) => 2,
        Some(RunState::Paused) => 3,
        Some(RunState::Ready) => 4,
        Some(RunState::Stopped) => 5,
        Some(RunState::Finished) => 6,
    }
}

fn run_state_from(code: u8) -> Option<crate::backend::RunState> {
    use crate::backend::RunState;
    match code {
        1 => Some(RunState::Running),
        2 => Some(RunState::Queued),
        3 => Some(RunState::Paused),
        4 => Some(RunState::Ready),
        5 => Some(RunState::Stopped),
        6 => Some(RunState::Finished),
        _ => None,
    }
}

impl NcShared {
    fn store(&self, size: (f32, f32), params: HitParams) {
        self.w.store(size.0.to_bits(), Ordering::Relaxed);
        self.h.store(size.1.to_bits(), Ordering::Relaxed);
        self.mode.store(mode_code(params.mode), Ordering::Relaxed);
        self.touch.store(params.touch, Ordering::Relaxed);
        self.gap.store(params.gap.to_bits(), Ordering::Relaxed);
        self.batch.store(run_state_code(params.batch), Ordering::Relaxed);
        self.has_selection.store(params.has_selection, Ordering::Relaxed);
        self.can_group_tiles.store(params.can_group_tiles, Ordering::Relaxed);
        self.grouped_tiles.store(params.grouped_tiles, Ordering::Relaxed);
    }

    fn params(&self) -> ((f32, f32), HitParams) {
        let size = (f32::from_bits(self.w.load(Ordering::Relaxed)), f32::from_bits(self.h.load(Ordering::Relaxed)));
        let mut params = HitParams::new(
            mode_from(self.mode.load(Ordering::Relaxed)),
            self.touch.load(Ordering::Relaxed),
            f32::from_bits(self.gap.load(Ordering::Relaxed)),
        );
        params.batch = run_state_from(self.batch.load(Ordering::Relaxed));
        params.has_selection = self.has_selection.load(Ordering::Relaxed);
        params.can_group_tiles = self.can_group_tiles.load(Ordering::Relaxed);
        params.grouped_tiles = self.grouped_tiles.load(Ordering::Relaxed);
        (size, params)
    }

    /// The `WM_NCHITTEST` answer for a screen point, or `None` before the first frame.
    fn code(&self, hwnd: HWND, screen: POINT) -> Option<u32> {
        let ((w, h), params) = self.params();
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let p = client_point(hwnd, screen)?;
        // winit's frame keeps a 1 px non-client row above the client: it is the top edge.
        let p = Point::new(p.x.clamp(0.0, w - 0.01), p.y.clamp(0.0, h - 0.01));
        Some(chrome::nc_code(chrome::hit_test(p, (w, h), params), params.mode))
    }
}

fn lparam_point(lparam: LPARAM) -> POINT {
    // GET_X_LPARAM / GET_Y_LPARAM: signed 16-bit screen coordinates.
    POINT { x: i32::from((lparam & 0xFFFF) as u16 as i16), y: i32::from(((lparam >> 16) & 0xFFFF) as u16 as i16) }
}

/// A screen point in logical client coordinates.
fn client_point(hwnd: HWND, screen: POINT) -> Option<Point> {
    let mut p = screen;
    // SAFETY: `p` is a live POINT; GetDpiForWindow has no pointer arguments.
    let (ok, dpi) = unsafe { (ScreenToClient(hwnd, &mut p), GetDpiForWindow(hwnd)) };
    let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
    (ok != 0).then(|| Point::new(p.x as f32 / scale, p.y as f32 / scale))
}

/// Insets the edge an auto-hide task bar sits on, so a maximized window leaves it reachable.
///
/// # Safety
/// `lparam` must be the `NCCALCSIZE_PARAMS` of a `WM_NCCALCSIZE` with `wparam != 0`.
unsafe fn inset_autohide_taskbar(hwnd: HWND, lparam: LPARAM) {
    // SAFETY: MONITORINFO is plain data.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    // SAFETY: `info` is live; NEAREST always yields a monitor.
    if unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) } == 0 {
        return;
    }
    // SAFETY: guaranteed by the caller.
    let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
    let r = &mut params.rgrc[0];
    for edge in [ABE_LEFT, ABE_TOP, ABE_RIGHT, ABE_BOTTOM] {
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: 0,
            uCallbackMessage: 0,
            uEdge: edge,
            rc: info.rcMonitor,
            lParam: 0,
        };
        // SAFETY: `abd` is a live, correctly sized APPBARDATA.
        if unsafe { SHAppBarMessage(ABM_GETAUTOHIDEBAREX, &mut abd) } != 0 {
            match edge {
                ABE_LEFT => r.left += AUTOHIDE_INSET,
                ABE_TOP => r.top += AUTOHIDE_INSET,
                ABE_RIGHT => r.right -= AUTOHIDE_INSET,
                _ => r.bottom -= AUTOHIDE_INSET,
            }
        }
    }
}

unsafe extern "system" fn nc_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: `data` is the `Arc<NcShared>` pointer `NcHook::install` registered; it stays
    // alive until WM_NCDESTROY below releases it, after which no message reaches this proc.
    let shared = unsafe { &*(data as *const NcShared) };
    match msg {
        WM_NCHITTEST => {
            if let Some(code) = shared.code(hwnd, lparam_point(lparam)) {
                return code as LRESULT;
            }
        }
        WM_NCMOUSEMOVE => {
            if !shared.tracking.swap(true, Ordering::Relaxed) {
                let mut t = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: `t` is a live, correctly sized TRACKMOUSEEVENT.
                unsafe { TrackMouseEvent(&mut t) };
            }
            if let Some(p) = client_point(hwnd, lparam_point(lparam)) {
                (shared.sink)(NcEvent::Move(p));
            }
            // DefWindowProc must still see it: it runs the Snap Layouts flyout on HTMAXBUTTON.
        }
        WM_NCMOUSELEAVE => {
            shared.tracking.store(false, Ordering::Relaxed);
            (shared.sink)(NcEvent::Leave);
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if nc::is_dot(wparam as u32) => {
            if let Some(p) = client_point(hwnd, lparam_point(lparam)) {
                // The release comes back as a client WM_LBUTTONUP (winit releases the capture).
                // SAFETY: `hwnd` is this thread's window.
                unsafe { SetCapture(hwnd) };
                (shared.sink)(NcEvent::Press(p));
            }
            // Consumed: DefWindowProc would paint caption buttons and run its own tracking.
            return 0;
        }
        WM_NCLBUTTONUP if nc::is_dot(wparam as u32) => return 0,
        WM_NCCALCSIZE if wparam != 0 => {
            // SAFETY: `hwnd` is live.
            if unsafe { IsZoomed(hwnd) } == 0 {
                // The client area is the whole window. winit's undecorated-shadow frame moves it
                // 1 px down instead, so its last row falls outside the window: DWM then scales
                // the swapchain into the rows that remain (every GPU frame resampled), while GDI
                // paints 1:1 and the CPU frame would not match the GPU's. The shadow comes from
                // the frame extension `NcHook::install` sets.
                return 0;
            }
            // Maximized: winit fits the client to the monitor's work area.
            // SAFETY: forwarded unchanged to winit's window procedure.
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            // SAFETY: the params pointer is valid for this message.
            unsafe { inset_autohide_taskbar(hwnd, lparam) };
            return result;
        }
        WM_SETTINGCHANGE => (shared.sink)(NcEvent::SettingsChanged),
        WM_DISPLAYCHANGE | windows_sys::Win32::UI::WindowsAndMessaging::WM_WTSSESSION_CHANGE => {
            (shared.sink)(NcEvent::DisplayChanged)
        }
        WM_NCDESTROY => {
            // SAFETY: removes this subclass, then releases the reference `install` leaked.
            unsafe {
                WTSUnRegisterSessionNotification(hwnd);
                RemoveWindowSubclass(hwnd, Some(nc_proc), NC_SUBCLASS);
                drop(Arc::from_raw(data as *const NcShared));
            }
        }
        _ => {}
    }
    // SAFETY: every other message goes to winit's window procedure unchanged.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// The installed non-client hook: the app updates its snapshot after every frame.
pub struct NcHook {
    hwnd: HWND,
    shared: Arc<NcShared>,
}

impl NcHook {
    /// Subclasses the window so its strip, edges and dots answer `WM_NCHITTEST` natively and
    /// its client area is the whole window (1:1 with the swapchain and the CPU frames).
    pub fn install(window: &Window, sink: impl Fn(NcEvent) + Send + Sync + 'static) -> Option<NcHook> {
        let hwnd = hwnd(window);
        if hwnd == 0 {
            return None;
        }
        let shared = Arc::new(NcShared {
            w: AtomicU32::new(0f32.to_bits()),
            h: AtomicU32::new(0f32.to_bits()),
            mode: AtomicU8::new(0),
            touch: AtomicBool::new(false),
            gap: AtomicU32::new(crate::theme::geometry::CONTROL_DOT_GAP.to_bits()),
            batch: AtomicU8::new(0),
            has_selection: AtomicBool::new(false),
            can_group_tiles: AtomicBool::new(false),
            grouped_tiles: AtomicBool::new(false),
            tracking: AtomicBool::new(false),
            sink: Box::new(sink),
        });
        let data = Arc::into_raw(shared.clone()) as usize;
        // SAFETY: `hwnd` is this thread's live window; `data` stays valid until WM_NCDESTROY.
        let ok = unsafe { SetWindowSubclass(hwnd, Some(nc_proc), NC_SUBCLASS, data) };
        if ok == 0 {
            // SAFETY: the subclass was not installed, so this is the only owner of `data`.
            unsafe { drop(Arc::from_raw(data as *const NcShared)) };
            tracing::warn!("cannot subclass the window; chrome stays client-side");
            return None;
        }
        // A one-pixel frame extension keeps the OS shadow (Windows 10 draws none for a window
        // without a frame); the opaque swapchain and the CPU frames cover it. Then the frame is
        // recomputed through the hook, while the window is still hidden.
        let margins = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 };
        // SAFETY: `hwnd` is this thread's live window; `margins` is read during the call.
        unsafe {
            DwmExtendFrameIntoClientArea(hwnd, &margins);
            SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        // SAFETY: the hook owns this live HWND until WM_NCDESTROY.
        unsafe {
            WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        }
        Some(NcHook { hwnd, shared })
    }

    /// The geometry the next `WM_NCHITTEST` answers from.
    pub fn update(&self, size: (f32, f32), params: HitParams) {
        self.shared.store(size, params);
    }

    /// The pointer is over this window's non-client parts (strip, edges, dots): winit's
    /// `CursorLeft` for that move is not a leave.
    pub fn cursor_over_nc(&self) -> bool {
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: `p` is a live POINT; WindowFromPoint has no pointer arguments.
        if unsafe { GetCursorPos(&mut p) } == 0 || unsafe { WindowFromPoint(p) } != self.hwnd {
            return false;
        }
        self.shared.code(self.hwnd, p).is_some_and(|c| c != nc::HTCLIENT && c != nc::HTNOWHERE)
    }
}

// -------------------------------------------------------------------------------------------
// CPU frames before the GPU

/// The frame the window paints until the GPU presents.
#[derive(Default)]
struct FrameSlot {
    child: bool,
    frame: Frame,
    /// When a frame first reached the window (rather than the class brush).
    painted_at: Option<Instant>,
}

/// Blits the frame when it matches the client area. A frame of another size (the window was
/// shown maximized) leaves the class brush painting the canvas until the right one arrives.
fn paint_frame(slot: &mut FrameSlot, hwnd: HWND, dc: HDC, damage: &[PxRect]) -> bool {
    let (w, h) = (slot.frame.width, slot.frame.height);
    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: `rc` is a live RECT; `hwnd` is this thread's window.
    let ok = unsafe { GetClientRect(hwnd, &mut rc) } != 0;
    if !ok || w == 0 || h == 0 || (rc.right - rc.left, rc.bottom - rc.top) != (w as i32, h as i32) {
        return false;
    }
    let header = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w as i32,
        // Negative: rows run top down, as the frame stores them.
        biHeight: -(h as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    // SAFETY: BITMAPINFO is plain data; only the header is read for a 32-bit BI_RGB bitmap.
    let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
    info.bmiHeader = header;
    let all = [PxRect::new(0, 0, w as i32, h as i32)];
    let regions = if damage.is_empty() || damage.len() > 32 { &all[..] } else { damage };
    for area in regions {
        let r = area.inter(&all[0]);
        if r.is_empty() {
            continue;
        }
        let (width, height) = (r.x1 - r.x0, r.y1 - r.y0);
        info.bmiHeader.biHeight = -height;
        let pixels = &slot.frame.pixels[r.y0 as usize * w as usize..];
        // SAFETY: the bitmap covers only this rectangle's rows and keeps the original
        // stride. The DC is live for this paint, and all source coordinates are in bounds.
        let lines = unsafe {
            StretchDIBits(
                dc,
                r.x0,
                r.y0,
                width,
                height,
                r.x0,
                0,
                width,
                height,
                pixels.as_ptr().cast(),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if lines <= 0 {
            return false;
        }
    }
    slot.painted_at.get_or_insert_with(Instant::now);
    true
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            // SAFETY: the subclass holds the slot until WM_NCDESTROY.
            let slot = unsafe { &*(data as *const RefCell<FrameSlot>) };
            if slot.try_borrow().is_ok_and(|s| s.child) {
                return -1;
            } // HTTRANSPARENT
        }
        windows_sys::Win32::UI::WindowsAndMessaging::WM_PAINT => {
            use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
            // SAFETY: only the child handles its own WM_PAINT. The parent must still
            // dispatch winit's RedrawRequested.
            let slot = unsafe { &*(data as *const RefCell<FrameSlot>) };
            if let Ok(mut s) = slot.try_borrow_mut()
                && s.child
            {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                let dc = unsafe { BeginPaint(hwnd, &mut ps) };
                if dc != 0 {
                    paint_frame(&mut s, hwnd, dc, &[]);
                }
                unsafe { EndPaint(hwnd, &ps) };
                return 0;
            }
        }
        WM_ERASEBKGND => {
            // SAFETY: `data` is the `Rc` pointer `FramePresenter::new` registered; it stays alive
            // until the subclass is removed (presenter dropped, or WM_NCDESTROY below).
            let slot = unsafe { &*(data as *const RefCell<FrameSlot>) };
            if let Ok(mut s) = slot.try_borrow_mut()
                && paint_frame(&mut s, hwnd, wparam as HDC, &[])
            {
                return 1;
            }
        }
        WM_NCDESTROY => {
            // SAFETY: removes this subclass, then releases the reference `new` leaked; the
            // presenter's own removal finds no subclass afterwards and releases nothing.
            unsafe {
                RemoveWindowSubclass(hwnd, Some(frame_proc), FRAME_SUBCLASS);
                drop(Rc::from_raw(data as *const RefCell<FrameSlot>));
            }
        }
        _ => {}
    }
    // SAFETY: every other message goes on down the subclass chain unchanged.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Shows CPU frames until the GPU presents: painted at once while the window is visible, and on
/// every `WM_ERASEBKGND` (the paint a window gets when it is shown, resized or uncovered), so
/// the first composition after `ShowWindow` is already the real frame. Dropping it hands the
/// window back to the swapchain.
pub struct FramePresenter {
    hwnd: HWND,
    slot: Rc<RefCell<FrameSlot>>,
    child: bool,
}

impl FramePresenter {
    pub fn new(window: &Window) -> Option<FramePresenter> {
        let hwnd = hwnd(window);
        if hwnd == 0 {
            return None;
        }
        Self::install(hwnd, false)
    }

    /// A flip-model swapchain can obscure GDI writes to its parent indefinitely. A
    /// disabled child sits above the old swapchain without taking focus or input.
    pub fn after_gpu(window: &Window) -> Option<Self> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WS_CHILD, WS_DISABLED, WS_EX_TRANSPARENT,
        };
        let parent = hwnd(window);
        if parent == 0 {
            return None;
        }
        // SAFETY: STATIC is a system window class, parent belongs to this thread.
        let child = unsafe {
            CreateWindowExW(
                WS_EX_TRANSPARENT,
                windows_sys::w!("STATIC"),
                std::ptr::null(),
                WS_CHILD | WS_DISABLED,
                0,
                0,
                0,
                0,
                parent,
                0,
                0,
                std::ptr::null(),
            )
        };
        if child != 0 {
            if let Some(presenter) = Self::install(child, true) {
                return Some(presenter);
            }
            // SAFETY: child is newly created and not owned by a presenter.
            unsafe { DestroyWindow(child) };
        }
        Self::new(window)
    }

    fn install(hwnd: HWND, child: bool) -> Option<Self> {
        let slot = Rc::new(RefCell::new(FrameSlot { child, ..Default::default() }));
        let data = Rc::into_raw(slot.clone()) as usize;
        // SAFETY: `hwnd` is this thread's live window; `data` stays valid until the subclass goes.
        if unsafe { SetWindowSubclass(hwnd, Some(frame_proc), FRAME_SUBCLASS, data) } == 0 {
            // SAFETY: the subclass was not installed, so this is the only owner of `data`.
            unsafe { drop(Rc::from_raw(data as *const RefCell<FrameSlot>)) };
            tracing::warn!("cannot subclass the window; no CPU frame before the GPU");
            return None;
        }
        Some(FramePresenter { hwnd, slot, child })
    }

    /// Keeps `frame` for the window's next paint, and paints it now if the window is visible.
    pub fn present(&mut self, window: &Window, frame: &Frame) {
        self.present_damage(window, frame, &[]);
    }

    pub fn present_damage(&mut self, _window: &Window, frame: &Frame, damage: &[PxRect]) {
        let mut s = self.slot.borrow_mut();
        let resized = (frame.width, frame.height) != (s.frame.width, s.frame.height);
        let damage = if resized { &[][..] } else { damage };
        if damage.is_empty() {
            s.frame.clone_from(frame);
        } else {
            let width = frame.width as usize;
            for r in damage {
                for y in r.y0..r.y1 {
                    let offset = y as usize * width;
                    let range = offset + r.x0 as usize..offset + r.x1 as usize;
                    s.frame.pixels[range.clone()].copy_from_slice(&frame.pixels[range]);
                }
            }
        }
        if resized && self.child {
            use windows_sys::Win32::UI::WindowsAndMessaging::{HWND_TOP, SWP_SHOWWINDOW};
            // SAFETY: the presenter owns this child until Drop.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOP,
                    0,
                    0,
                    frame.width as i32,
                    frame.height as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
            };
        }
        // SAFETY: `hwnd` is this thread's window; the DC is released below.
        if unsafe { IsWindowVisible(self.hwnd) } != 0 {
            let dc = unsafe { GetDC(self.hwnd) };
            if dc != 0 {
                paint_frame(&mut s, self.hwnd, dc, damage);
                // SAFETY: `dc` came from GetDC on this window.
                unsafe { ReleaseDC(self.hwnd, dc) };
            }
        }
    }

    /// The window paints on demand (`WM_ERASEBKGND`); nothing to wait for.
    pub fn exposed(&mut self) {}

    /// When a frame first reached the visible window.
    pub fn shown_at(&self) -> Option<Instant> {
        self.slot.borrow().painted_at
    }
}

impl Drop for FramePresenter {
    fn drop(&mut self) {
        // SAFETY: removing a subclass that WM_NCDESTROY already removed fails and releases
        // nothing; otherwise this releases the reference `new` registered with it.
        unsafe {
            if RemoveWindowSubclass(self.hwnd, Some(frame_proc), FRAME_SUBCLASS) != 0 {
                drop(Rc::from_raw(Rc::as_ptr(&self.slot)));
                if self.child {
                    windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
                }
            }
        }
    }
}

// -------------------------------------------------------------------------------------------
// Startup warm-up

/// `IID_IUnknown`.
const IID_IUNKNOWN: GUID = GUID::from_u128(0x0000_0000_0000_0000_c000_0000_0000_0046);

/// Keeps the warm-up thread's apartment open; dropped once the window exists.
pub struct WarmUp {
    _apartment: std::sync::mpsc::Sender<()>,
}

/// Initialises, on a helper thread, the process-wide state the UI thread would otherwise set up
/// itself before the window can show: OLE (winit registers the window for file drops), the
/// shell's task-bar list (winit creates one for every window, loading explorerframe.dll) and
/// UI Automation (AccessKit forces its initialisation). The helper keeps its apartment until
/// the returned value is dropped, so that state is still there when the UI thread asks for it.
pub fn warm_up() -> WarmUp {
    let (keep, released) = std::sync::mpsc::channel::<()>();
    let warm = move || {
        // SAFETY: this thread's own OLE initialisation, undone below; the created object is
        // released through its IUnknown vtable (QueryInterface, AddRef, Release) before use ends.
        unsafe {
            let ole = OleInitialize(std::ptr::null());
            let mut unknown: *mut c_void = std::ptr::null_mut();
            let created = CoCreateInstance(
                &windows_sys::Win32::UI::Shell::TaskbarList,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IUNKNOWN,
                &mut unknown,
            );
            if created >= 0 && !unknown.is_null() {
                let vtable = *unknown.cast::<*const [unsafe extern "system" fn(*mut c_void) -> u32; 3]>();
                ((*vtable)[2])(unknown);
            }
            UiaLookupId(AutomationIdentifierType_Property, &ControlType_Property_GUID);
            crate::app::mark("warmed_up");
            let _ = released.recv();
            if ole >= 0 {
                OleUninitialize();
            }
        }
    };
    if let Err(err) = std::thread::Builder::new().name("lighter-warm-up".into()).spawn(warm) {
        tracing::debug!(%err, "no warm-up thread");
    }
    WarmUp { _apartment: keep }
}

// -------------------------------------------------------------------------------------------
// Process

pub fn trim_working_set() {
    // SAFETY: the current-process pseudo handle is always valid.
    unsafe {
        K32EmptyWorkingSet(GetCurrentProcess());
    }
}

pub fn memory_info() -> Option<MemoryInfo> {
    // SAFETY: PROCESS_MEMORY_COUNTERS is plain data; zero is a valid bit pattern.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    c.cb = size;
    // SAFETY: `c` is a live, correctly sized PROCESS_MEMORY_COUNTERS.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size) };
    (ok != 0).then_some(MemoryInfo { resident: c.WorkingSetSize as u64, private: c.PagefileUsage as u64 })
}

fn filetime(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

pub fn since_process_start() -> Option<Duration> {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user, mut now) = (zero, zero, zero, zero, zero);
    // SAFETY: every out-pointer refers to a live FILETIME local.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    // SAFETY: `now` is a live FILETIME local.
    unsafe { GetSystemTimePreciseAsFileTime(&mut now) };
    let ticks = filetime(now).checked_sub(filetime(created))?;
    Some(Duration::from_nanos(ticks * 100))
}

pub fn process_cpu_time() -> Option<Duration> {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: every out-pointer refers to a live FILETIME local.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    (ok != 0).then(|| Duration::from_nanos((filetime(kernel) + filetime(user)) * 100))
}

pub fn raise_ui_thread_priority() {
    // SAFETY: the current-thread pseudo handle is always valid.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

// The file-action and settings threads do not inherit the window thread's COM apartment.
fn with_shell(action: impl FnOnce() -> windows::core::Result<()>) -> std::io::Result<()> {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    // SAFETY: each successful initialization (including S_FALSE) is balanced on this thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }.map_err(std::io::Error::other)?;
    let result = action();
    // SAFETY: the shell call has finished and released all its resources.
    unsafe { CoUninitialize() };
    result.map_err(std::io::Error::other)
}

pub fn reveal(path: &Path) -> std::io::Result<()> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName};
    with_shell(|| {
        let name = windows::core::HSTRING::from(path.as_os_str());
        let mut item = std::ptr::null_mut();
        // SAFETY: the string is live. The absolute PIDL from SHParseDisplayName is owned
        // by us and freed after use, including when Explorer fails to select the file.
        unsafe {
            SHParseDisplayName(&name, None, &mut item, 0, None)?;
            let result = SHOpenFolderAndSelectItems(item, None, 0);
            CoTaskMemFree(Some(item.cast()));
            result
        }
    })
}

pub fn open_document(path: &Path) -> std::io::Result<()> {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    with_shell(|| {
        let name = windows::core::HSTRING::from(path.as_os_str());
        // SAFETY: the absolute path is a single live string, never parsed as a command line.
        let status = unsafe { ShellExecuteW(None, windows::core::w!("open"), &name, None, None, SW_SHOWNORMAL) };
        if status.0 as isize <= 32 {
            return Err(windows::core::Error::from_thread());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lparam_points_are_signed() {
        let lp = ((-20i32 as u16 as isize) << 16) | (-5i32 as u16 as isize);
        let p = lparam_point(lp);
        assert_eq!((p.x, p.y), (-5, -20));
    }

    #[test]
    fn modes_round_trip_through_the_snapshot() {
        for m in [WindowMode::Normal, WindowMode::Arranged, WindowMode::Maximized, WindowMode::FullScreen] {
            assert_eq!(mode_from(mode_code(m)), m);
        }
    }

    #[test]
    fn toolbar_targets_stay_client_across_running_selection_and_group_states() {
        use crate::backend::RunState;

        let shared = NcShared {
            w: AtomicU32::new(0),
            h: AtomicU32::new(0),
            mode: AtomicU8::new(0),
            touch: AtomicBool::new(false),
            gap: AtomicU32::new(0),
            batch: AtomicU8::new(0),
            has_selection: AtomicBool::new(false),
            can_group_tiles: AtomicBool::new(false),
            grouped_tiles: AtomicBool::new(false),
            tracking: AtomicBool::new(false),
            sink: Box::new(|_| {}),
        };
        let size = (920.0, 336.0);
        let cases = [
            (Some(RunState::Running), false, false, false),
            (Some(RunState::Running), true, false, false),
            (Some(RunState::Running), true, true, true),
            (Some(RunState::Stopped), false, false, false),
            (Some(RunState::Finished), false, true, false),
            (Some(RunState::Finished), true, false, false),
        ];
        for (batch, has_selection, can_group_tiles, grouped_tiles) in cases {
            let params = HitParams { batch, has_selection, can_group_tiles, grouped_tiles, ..HitParams::MOUSE };
            shared.store(size, params);
            let (got_size, got_params) = shared.params();
            assert_eq!(got_size, size);
            assert_eq!(got_params, params);
            let targets = chrome::toolbar_targets(got_size, got_params);
            assert!(!targets.is_empty(), "expected toolbar targets for {params:?}");
            for (item, rect) in targets {
                let hit = chrome::hit_test(rect.center(), got_size, got_params);
                assert_eq!(chrome::nc_code(hit, got_params.mode), chrome::nc::HTCLIENT, "{item:?} in {params:?}");
            }
        }
    }
}
