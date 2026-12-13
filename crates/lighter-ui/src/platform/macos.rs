//! macOS: settings (Reduce Motion, double-click interval and title-bar action), screens and
//! frames in points, the zoomed/tiled test, menus, the CPU frames shown before the GPU
//! presents, Finder reveal.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSMenu, NSMenuItem, NSScreen, NSView, NSWindow, NSWorkspace,
};
use objc2_core_foundation::{CFData, CFType};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSUserDefaults};
use objc2_quartz_core::{CALayer, CATransaction};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::{DesktopRect, MemoryInfo, Monitor, Settings};
use crate::raster::{Frame, PxRect};
use crate::ui::{Command, StripAction};

mod finder;
pub use finder::install_finder;
pub(super) use finder::needs_installation;

/// A window this close to the visible frame's height is tiled.
const TILED_SLACK: f64 = 16.0;

pub fn read_settings() -> Settings {
    let defaults = NSUserDefaults::standardUserDefaults();
    let action = defaults.stringForKey(&NSString::from_str("AppleActionOnDoubleClick")).map(|s| s.to_string());
    let strip = match action.as_deref() {
        Some("Minimize") => StripAction::Minimize,
        Some("None") => StripAction::None,
        // "Maximize" and "Fill" zoom; absent zooms.
        _ => StripAction::Zoom,
    };
    Settings {
        reduced_motion: NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion(),
        text_scale: 1.0,
        double_click: NSEvent::doubleClickInterval(),
        double_click_slop: crate::theme::geometry::DRAG_SLOP,
        strip_double_click: strip,
        tablet: false,
    }
}

/// Nothing to watch: settings are re-read when the window gains focus.
pub fn watch_settings(_changed: impl Fn() + Send + 'static) {}

pub fn state_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/Lighter"))
}

fn ns_window(window: &Window) -> Option<Retained<NSWindow>> {
    let Ok(RawWindowHandle::AppKit(h)) = window.window_handle().map(|h| h.as_raw()) else { return None };
    // SAFETY: winit hands out its live NSView; it is only used here, on the main thread.
    let view: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

/// Height of the primary screen: AppKit's y grows up from its bottom, the desktop's down from
/// its top.
fn primary_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).iter().next().map_or(0.0, |s| s.frame().size.height)
}

fn flip(r: NSRect, primary_h: f64) -> DesktopRect {
    DesktopRect::new(r.origin.x, primary_h - (r.origin.y + r.size.height), r.size.width, r.size.height)
}

fn screen_monitor(screen: &NSScreen, primary_h: f64) -> Monitor {
    Monitor {
        rect: flip(screen.frame(), primary_h),
        work: Some(flip(screen.visibleFrame(), primary_h)),
        scale: screen.backingScaleFactor(),
        unit: 1.0,
    }
}

pub fn monitors(_window: &Window) -> Vec<Monitor> {
    let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
    let h = primary_height(mtm);
    NSScreen::screens(mtm).iter().map(|s| screen_monitor(&s, h)).collect()
}

pub fn window_monitor(window: &Window) -> Option<Monitor> {
    let mtm = MainThreadMarker::new()?;
    let screen = ns_window(window)?.screen()?;
    Some(screen_monitor(&screen, primary_height(mtm)))
}

pub fn window_frame(window: &Window) -> Option<DesktopRect> {
    let mtm = MainThreadMarker::new()?;
    Some(flip(ns_window(window)?.frame(), primary_height(mtm)))
}

pub fn set_frame(window: &Window, f: DesktopRect) {
    let (Some(mtm), Some(w)) = (MainThreadMarker::new(), ns_window(window)) else { return };
    let y = primary_height(mtm) - (f.y + f.h);
    w.setFrame_display(NSRect::new(NSPoint::new(f.x, y), NSSize::new(f.w, f.h)), true);
}

pub fn cursor_position(_window: &Window) -> Option<(f64, f64)> {
    let mtm = MainThreadMarker::new()?;
    let p = NSEvent::mouseLocation();
    Some((p.x, primary_height(mtm) - p.y))
}

/// Tiled (macOS 15 tiling, Stage Manager fills): the frame is within 16 pt of the visible
/// frame's height.
pub fn is_arranged(window: &Window) -> bool {
    let Some(w) = ns_window(window) else { return false };
    let Some(screen) = w.screen() else { return false };
    w.frame().size.height >= screen.visibleFrame().size.height - TILED_SLACK
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; MenuTarget does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LighterMenuTarget"]
    #[ivars = Box<dyn Fn(Command)>]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(lighterCommand:))]
        fn lighter_command(&self, sender: &NSMenuItem) {
            if let Some(command) = command_for_tag(sender.tag()) {
                (self.ivars())(command);
            }
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, sink: Box<dyn Fn(Command)>) -> Retained<MenuTarget> {
        let this = MenuTarget::alloc(mtm).set_ivars(sink);
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

const COMMANDS: [Command; 4] = [Command::Settings, Command::Undo, Command::Redo, Command::Paste];

fn command_for_tag(tag: isize) -> Option<Command> {
    usize::try_from(tag).ok().and_then(|i| COMMANDS.get(i)).copied()
}

fn tag_of(command: Command) -> isize {
    COMMANDS.iter().position(|&c| c == command).map_or(-1, |i| i as isize)
}

thread_local! {
    /// Menu items hold their target weakly; the target lives as long as the menus.
    static TARGET: OnceCell<Retained<MenuTarget>> = const { OnceCell::new() };
}

fn item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, key: &str) -> Retained<NSMenuItem> {
    // SAFETY: every selector passed here names an action AppKit or MenuTarget implements.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    }
}

fn command_item(
    mtm: MainThreadMarker,
    target: &MenuTarget,
    title: &str,
    command: Command,
    key: &str,
    mods: NSEventModifierFlags,
) -> Retained<NSMenuItem> {
    let i = item(mtm, title, Some(sel!(lighterCommand:)), key);
    i.setKeyEquivalentModifierMask(mods);
    i.setTag(tag_of(command));
    let target: &AnyObject = target;
    // SAFETY: the target implements `lighterCommand:` and outlives the menu (TARGET above).
    unsafe { i.setTarget(Some(target)) };
    i
}

fn submenu(
    mtm: MainThreadMarker,
    title: &str,
    items: &[Retained<NSMenuItem>],
) -> (Retained<NSMenuItem>, Retained<NSMenu>) {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    for i in items {
        menu.addItem(i);
    }
    let holder = NSMenuItem::new(mtm);
    holder.setSubmenu(Some(&menu));
    (holder, menu)
}

/// The app, Edit and Window menus, built after the first present so they never
/// delay it. `sink` receives the commands Lighter implements; the rest are AppKit's own.
pub fn install_menus(sink: impl Fn(Command) + 'static) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let target = MenuTarget::new(mtm, Box::new(sink));
    let cmd = NSEventModifierFlags::Command;
    let app_items = [
        item(mtm, "About Lighter", Some(sel!(orderFrontStandardAboutPanel:)), ""),
        NSMenuItem::separatorItem(mtm),
        command_item(mtm, &target, "Settings\u{2026}", Command::Settings, ",", cmd),
        finder::install_item(mtm),
        NSMenuItem::separatorItem(mtm),
        item(mtm, "Hide Lighter", Some(sel!(hide:)), "h"),
        {
            let i = item(mtm, "Hide Others", Some(sel!(hideOtherApplications:)), "h");
            i.setKeyEquivalentModifierMask(cmd | NSEventModifierFlags::Option);
            i
        },
        item(mtm, "Show All", Some(sel!(unhideAllApplications:)), ""),
        NSMenuItem::separatorItem(mtm),
        item(mtm, "Quit Lighter", Some(sel!(terminate:)), "q"),
    ];
    let edit_items = [
        command_item(mtm, &target, "Undo", Command::Undo, "z", cmd),
        command_item(mtm, &target, "Redo", Command::Redo, "z", cmd | NSEventModifierFlags::Shift),
        command_item(mtm, &target, "Paste", Command::Paste, "v", cmd),
    ];
    let window_items = [
        item(mtm, "Minimize", Some(sel!(miniaturize:)), "m"),
        item(mtm, "Zoom", Some(sel!(zoom:)), ""),
        NSMenuItem::separatorItem(mtm),
        {
            let i = item(mtm, "Enter Full Screen", Some(sel!(toggleFullScreen:)), "f");
            i.setKeyEquivalentModifierMask(cmd | NSEventModifierFlags::Control);
            i
        },
    ];
    let main = NSMenu::new(mtm);
    let (app, _) = submenu(mtm, "Lighter", &app_items);
    let (edit, _) = submenu(mtm, "Edit", &edit_items);
    let (window, window_menu) = submenu(mtm, "Window", &window_items);
    for holder in [&app, &edit, &window] {
        main.addItem(holder);
    }
    let ns_app = NSApplication::sharedApplication(mtm);
    ns_app.setMainMenu(Some(&main));
    // Registered as the Windows menu, macOS 15 adds its tiling items and the window list.
    ns_app.setWindowsMenu(Some(&window_menu));
    TARGET.with(|t| {
        let _ = t.set(target);
    });
}

/// Shows CPU frames until the GPU presents: the contents of a sublayer of the view's layer.
/// wgpu's `CAMetalLayer` is added above it later; dropping the presenter removes it once the
/// Metal layer has a frame. The image is tagged sRGB, the colour space wgpu gives the Metal
/// layer, so both composite the same values.
pub struct FramePresenter {
    root: Retained<CALayer>,
    layer: Retained<CALayer>,
    /// When a frame was first set while the window was visible.
    shown_at: Option<Instant>,
}

impl FramePresenter {
    pub fn after_gpu(window: &Window) -> Option<Self> {
        let mut presenter = Self::new(window)?;
        presenter.exposed();
        Some(presenter)
    }

    pub fn new(window: &Window) -> Option<FramePresenter> {
        MainThreadMarker::new()?;
        let Ok(RawWindowHandle::AppKit(h)) = window.window_handle().map(|h| h.as_raw()) else { return None };
        // SAFETY: winit hands out its live NSView, used here on the main thread.
        let view: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
        view.setWantsLayer(true);
        // SAFETY: `-[NSView layer]` returns an optional CALayer.
        let root: Option<Retained<CALayer>> = unsafe { msg_send![view, layer] };
        let root = root?;
        let layer = CALayer::new();
        root.addSublayer(&layer);
        Some(FramePresenter { root, layer, shown_at: None })
    }

    pub fn present_damage(&mut self, window: &Window, frame: &Frame, _damage: &[PxRect]) {
        self.present(window, frame);
    }
    /// Makes `frame` the layer's contents (no implicit animation), sized to the view.
    pub fn present(&mut self, window: &Window, frame: &Frame) {
        let (w, h) = (frame.width as usize, frame.height as usize);
        if w == 0 || h == 0 {
            return;
        }
        let bytes: &[u8] = bytemuck::cast_slice(&frame.pixels);
        let data = CFData::from_bytes(bytes);
        let Some(provider) = CGDataProvider::with_cf_data(Some(&data)) else { return };
        // SAFETY: `kCGColorSpaceSRGB` is an immutable CoreGraphics constant.
        let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        // Premultiplied BGRA in memory: alpha first in a little-endian 32-bit word.
        let info = CGBitmapInfo(CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0);
        // SAFETY: the provider holds `h` rows of `w × 4` bytes; no decode array.
        let image = unsafe {
            CGImage::new(
                w,
                h,
                8,
                32,
                w * 4,
                space.as_deref(),
                info,
                Some(&provider),
                std::ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        };
        let Some(image) = image else { return };
        let contents: &CFType = &image;
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.layer.setFrame(self.root.bounds());
        self.layer.setContentsScale(window.scale_factor());
        // SAFETY: a CGImage is valid layer contents.
        unsafe { self.layer.setContents(Some(contents.as_ref())) };
        CATransaction::commit();
        if window.is_visible() == Some(true) {
            self.shown_at.get_or_insert_with(Instant::now);
        }
    }

    /// The layer shows whatever it was given; nothing to wait for.
    pub fn exposed(&mut self) {}

    /// When a frame first reached the visible window.
    pub fn shown_at(&self) -> Option<Instant> {
        self.shown_at
    }
}

impl Drop for FramePresenter {
    fn drop(&mut self) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.layer.removeFromSuperlayer();
        CATransaction::commit();
    }
}

/// The macOS memory compressor reclaims idle pages itself.
pub fn trim_working_set() {}

pub fn memory_info() -> Option<MemoryInfo> {
    None
}

/// Not measured on this platform (the probes report it on Windows).
pub fn process_cpu_time() -> Option<Duration> {
    None
}

pub fn since_process_start() -> Option<Duration> {
    None
}

/// The main thread already runs at user-interactive QoS.
pub fn raise_ui_thread_priority() {}

pub fn reveal(path: &Path) -> std::io::Result<()> {
    std::process::Command::new("open").arg("-R").arg(path).spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_tags_round_trip() {
        for c in COMMANDS {
            assert_eq!(command_for_tag(tag_of(c)), Some(c));
        }
        assert_eq!(command_for_tag(-1), None);
    }
}
