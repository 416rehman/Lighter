//! Finder Services and Dock drops. Handle native open-documents Apple events without replacing
//! winit's application delegate. Keep the provider alive for the lifetime of the AppKit loop.

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::process::Command;

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSMenuItem, NSPasteboard};
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSString};
use winit::event_loop::EventLoopProxy;

use crate::app::{AppEvent, Remote};

thread_local! {
    static PROVIDER: OnceCell<Retained<Finder>> = const { OnceCell::new() };
}

define_class!(
    // SAFETY: NSObject has no extra subclassing requirements and all callbacks run on AppKit's thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LighterFinder"]
    #[ivars = EventLoopProxy<AppEvent>]
    struct Finder;

    impl Finder {
        #[unsafe(method(makeLighter:userData:error:))]
        fn service(&self, board: &NSPasteboard, _user: Option<&NSString>, _error: *mut *mut NSString) {
            self.open(crate::platform::transfer::pasteboard_files(board));
        }

        #[unsafe(method(openDocuments:withReplyEvent:))]
        fn documents(&self, event: &NSAppleEventDescriptor, _reply: Option<&NSAppleEventDescriptor>) {
            let Some(list) = event.paramDescriptorForKeyword(u32::from_be_bytes(*b"----")) else { return };
            let paths = (1..=list.numberOfItems())
                .filter_map(|i| list.descriptorAtIndex(i)?.fileURLValue())
                .filter(|url| url.isFileURL())
                .filter_map(|url| url.path())
                .map(|s| PathBuf::from(s.to_string()))
                .collect();
            self.open(paths);
        }

        #[unsafe(method(installLighter:))]
        fn install(&self, _sender: &NSMenuItem) {
            let proxy = self.ivars().clone();
            let _ = std::thread::Builder::new().name("lighter-install".into()).spawn(move || {
                let result = install().unwrap_or_else(|e| format!("Cannot install: {e}"));
                let _ = proxy.send_event(AppEvent::Message(result));
            });
        }
    }

    unsafe impl NSObjectProtocol for Finder {}
);

impl Finder {
    fn open(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let _ = self.ivars().send_event(AppEvent::Remote(Remote::Open(paths)));
        }
    }
}

pub fn install_finder(proxy: EventLoopProxy<AppEvent>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let this = Finder::alloc(mtm).set_ivars(proxy);
    // SAFETY: NSObject's designated initializer and the exact open-documents selector
    // implemented above. The provider is retained independently of both registrations.
    unsafe {
        let provider: Retained<Finder> = msg_send![super(this), init];
        NSApplication::sharedApplication(mtm).setServicesProvider(Some(&provider));
        NSAppleEventManager::sharedAppleEventManager().setEventHandler_andSelector_forEventClass_andEventID(
            &provider,
            sel!(openDocuments:withReplyEvent:),
            u32::from_be_bytes(*b"aevt"),
            u32::from_be_bytes(*b"odoc"),
        );
        PROVIDER.with(|slot| {
            let _ = slot.set(provider);
        });
    }
}

pub(crate) fn needs_installation(exe: &Path) -> bool {
    exe.starts_with("/Volumes") || exe.components().any(|c| c.as_os_str() == "AppTranslocation")
}

pub(super) fn install_item(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let copy = std::env::current_exe().is_ok_and(|p| needs_installation(&p));
    let title = if copy { "Copy to Applications…" } else { "Install Command Line Tool…" };
    let item = super::item(mtm, title, Some(sel!(installLighter:)), "");
    PROVIDER.with(|slot| {
        if let Some(provider) = slot.get() {
            // SAFETY: the provider implements installLighter: and lives throughout the event loop.
            unsafe {
                item.setTarget(Some(provider));
            }
        }
    });
    item
}

fn install() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let app = exe
        .ancestors()
        .nth(3)
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .ok_or("Open the installed Lighter.app first")?;
    if needs_installation(&exe) {
        let home = std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()).ok_or("No home folder")?;
        let applications = home.join("Applications");
        std::fs::create_dir_all(&applications).map_err(|e| e.to_string())?;
        let target = applications.join("Lighter.app");
        // Reserve a new destination, never merging into an existing application.
        std::fs::create_dir(&target).map_err(|e| e.to_string())?;
        let status = Command::new("/usr/bin/ditto").arg(app).arg(&target).status().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("Could not copy the app to ~/Applications".into());
        }
        let _ = super::reveal(&target);
        return Ok("Open Lighter from ~/Applications to finish installation".into());
    }
    let cli = exe.with_file_name("lighter");
    if !cli.is_file() {
        return Err("Bundled command line tool is missing".into());
    }
    // AppKit presents the system authorization sheet only for this explicit menu action.
    // Use a separate argv parameter and AppleScript's quoted form, never interpolated code.
    let script = r#"on run argv
        set tool to quoted form of item 1 of argv
        do shell script "/bin/mkdir -p /usr/local/bin && /bin/ln -s " & tool & " /usr/local/bin/lighter" with administrator privileges
    end run"#;
    let output =
        Command::new("/usr/bin/osascript").args(["-e", script]).arg(&cli).output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok("Installed /usr/local/bin/lighter".into())
}
