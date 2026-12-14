//! The GObject side: the `LighterMenuProvider` type Nautilus instantiates, its
//! `NautilusMenuProvider` implementation, and what a click does.
//!
//! Everything here runs on Nautilus's main thread except the hand-over itself, which runs on a
//! short-lived worker thread so a slow or wedged instance never freezes the window.

use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use lighter_ipc::{Endpoint, Mode};
use lighter_shell_ext::{SelectionGroup, group_for_extension};

use crate::dispatch::{self, Failure, Outcome, Route};
use crate::ffi::{
    Abi, GCallback, GInterfaceInfo, GList, GType, GTypeInfo, GTypeQuery, Gboolean, Gpointer, Host, LOG_LEVEL_DEBUG,
    LOG_LEVEL_WARNING, MenuProviderInterface, SOURCE_REMOVE,
};
use crate::menu::{self, Entry, Layout};
use crate::{config, selection};

static HOST: OnceLock<Host> = OnceLock::new();
/// This shared object's path, to find the CLI installed alongside it.
static MODULE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
/// The registered provider type; `nautilus_module_list_types` hands out a pointer to it.
static PROVIDER_TYPE: AtomicUsize = AtomicUsize::new(0);

const TYPE_NAME: &CStr = c"LighterMenuProvider";
const SELECTION_KEY: &CStr = c"lighter-selection";
const NOTIFICATION_ID: &CStr = c"lighter-failure";
const NOTIFICATION_TITLE: &CStr = c"Lighter couldn’t start";
/// The application icon (`hicolor/scalable/apps/io.github.lighter_app.lighter.svg`).
const APP_ICON: &CStr = c"io.github.lighter_app.lighter";

/// Runs `f`, turning a panic into `fallback`: unwinding into Nautilus's C frames would abort it.
fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// Writes a message to GLib's log even when the host could not be fully resolved.
fn log_early(message: &str) {
    match HOST.get() {
        Some(host) => host.log(LOG_LEVEL_WARNING, message),
        None => {
            // SAFETY: `g_log` has this prototype in every GLib 2.x.
            let g_log = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"g_log".as_ptr()) };
            if g_log.is_null() {
                return;
            }
            // SAFETY: the symbol is g_log, whose prototype this is.
            let g_log: unsafe extern "C" fn(*const c_char, c_int, *const c_char, ...) =
                unsafe { std::mem::transmute(g_log) };
            let text = CString::new(message.replace('\0', " ")).unwrap_or_default();
            // SAFETY: constant "%s" format with one NUL-terminated argument.
            unsafe { g_log(c"Lighter".as_ptr(), LOG_LEVEL_WARNING, c"%s".as_ptr(), text.as_ptr()) };
        }
    }
}

/// Keeps this object mapped for the life of the process, whatever the host does with its
/// module handle: a hand-over thread may still be running, and Rust's thread-local destructors
/// must never point into unmapped code. Returns the object's path.
fn pin_in_memory() -> Option<PathBuf> {
    // SAFETY: Dl_info is plain data; dladdr fills it for an address inside a loaded object.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: the address of a function in this object.
    if unsafe { libc::dladdr(pin_in_memory as *const c_void, &mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: dli_fname is the NUL-terminated path the object was loaded from; RTLD_NOLOAD only
    // re-flags the existing mapping. The handle is deliberately never closed.
    unsafe { libc::dlopen(info.dli_fname, libc::RTLD_LAZY | libc::RTLD_NOLOAD | libc::RTLD_NODELETE) };
    // SAFETY: as above, a valid C string owned by the dynamic loader.
    let path = unsafe { CStr::from_ptr(info.dli_fname) };
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

/// `nautilus_module_initialize`: registers `LighterMenuProvider` with Nautilus's type module.
pub(crate) fn initialize(module: Gpointer) {
    MODULE_PATH.get_or_init(pin_in_memory);
    let host = match HOST.get() {
        Some(host) => host,
        None => match Host::resolve() {
            Ok(host) => HOST.get_or_init(|| host),
            Err(why) => return log_early(&format!("Lighter menu disabled: {why}")),
        },
    };
    // SAFETY (whole block): GObject calls with the prototypes from ffi.rs; `module` is the
    // GTypeModule Nautilus passes, in use for the duration of this call.
    unsafe {
        let object_type = (host.g_object_get_type)();
        let mut query = GTypeQuery { type_: 0, type_name: ptr::null(), class_size: 0, instance_size: 0 };
        (host.g_type_query)(object_type, &mut query);
        let (Ok(class_size), Ok(instance_size)) = (u16::try_from(query.class_size), u16::try_from(query.instance_size))
        else {
            return host.log(LOG_LEVEL_WARNING, "Lighter menu disabled: unexpected GObject sizes");
        };
        // A plain GObject subclass: the provider has no state of its own, so it needs no class
        // or instance initializer.
        let info = GTypeInfo {
            class_size,
            base_init: ptr::null_mut(),
            base_finalize: ptr::null_mut(),
            class_init: ptr::null_mut(),
            class_finalize: ptr::null_mut(),
            class_data: ptr::null(),
            instance_size,
            n_preallocs: 0,
            instance_init: ptr::null_mut(),
            value_table: ptr::null(),
        };
        let provider = (host.g_type_module_register_type)(module, object_type, TYPE_NAME.as_ptr(), &info, 0);
        if provider == 0 {
            // GLib has already logged why (usually a second copy of this extension).
            return host.log(LOG_LEVEL_WARNING, "Lighter menu disabled: LighterMenuProvider could not be registered");
        }
        let interface = GInterfaceInfo {
            interface_init: Some(init_menu_provider),
            interface_finalize: ptr::null_mut(),
            interface_data: ptr::null_mut(),
        };
        (host.g_type_module_add_interface)(module, provider, (host.nautilus_menu_provider_get_type)(), &interface);
        PROVIDER_TYPE.store(provider, Ordering::Release);
    }
}

/// `nautilus_module_list_types`.
///
/// # Safety
/// Both pointers are null or valid for a write.
pub(crate) unsafe fn list_types(types: *mut *const GType, count: *mut c_int) {
    let registered = PROVIDER_TYPE.load(Ordering::Acquire) != 0;
    // SAFETY: per the contract. The array is a static, valid for the life of the process.
    unsafe {
        if !types.is_null() {
            *types = PROVIDER_TYPE.as_ptr().cast_const();
        }
        if !count.is_null() {
            *count = c_int::from(registered);
        }
    }
}

unsafe extern "C" fn init_menu_provider(g_iface: Gpointer, _iface_data: Gpointer) {
    guard((), || {
        let Some(host) = HOST.get() else { return };
        let get_file_items = match host.abi {
            Abi::V4 => get_file_items_v4 as *const () as Gpointer,
            Abi::V3 => get_file_items_v3 as *const () as Gpointer,
        };
        // SAFETY: GObject passes the provider's own copy of the interface vtable, laid out as
        // MenuProviderInterface in both ABIs. Background items stay unset (null): like the
        // Explorer command, the menu acts on selected files and folders.
        unsafe { (*g_iface.cast::<MenuProviderInterface>()).get_file_items = get_file_items };
    });
}

/// `get_file_items` of libnautilus-extension 4.
unsafe extern "C" fn get_file_items_v4(_provider: Gpointer, files: *mut GList) -> *mut GList {
    guard(ptr::null_mut(), || file_items(files))
}

/// `get_file_items` of libnautilus-extension 3, which also passes the window.
unsafe extern "C" fn get_file_items_v3(_provider: Gpointer, _window: Gpointer, files: *mut GList) -> *mut GList {
    guard(ptr::null_mut(), || file_items(files))
}

fn list_items(list: *mut GList) -> impl Iterator<Item = Gpointer> {
    // SAFETY: Nautilus passes a valid GList of NautilusFileInfo; nodes are read, not changed.
    std::iter::successors(ptr::NonNull::new(list), |node| ptr::NonNull::new(unsafe { node.as_ref() }.next))
        .map(|node| unsafe { node.as_ref() }.data)
}

/// The local path of one `NautilusFileInfo`, if Lighter can take it.
fn item_path(host: &Host, info: Gpointer) -> Option<PathBuf> {
    // SAFETY: `info` is a NautilusFileInfo from Nautilus's list; both getters return a newly
    // allocated string (or null) that `take_string` frees.
    let uri = unsafe { host.take_string((host.nautilus_file_info_get_uri)(info)) };
    selection::local_path(uri.as_deref(), || unsafe {
        host.take_string((host.nautilus_file_info_get_activation_uri)(info))
    })
}

/// The selection a menu was built for: its file infos, referenced until the menu is replaced.
/// Paths are read only when an entry is clicked, so the menu Nautilus rebuilds on every
/// selection change costs one reference per file, and a file renamed meanwhile is handed over
/// under its new name.
struct Selection {
    host: &'static Host,
    files: *mut GList,
}

impl Drop for Selection {
    fn drop(&mut self) {
        // SAFETY: the list came from nautilus_file_info_list_copy and is freed once, here.
        unsafe { (self.host.nautilus_file_info_list_free)(self.files) };
    }
}

/// What one menu entry does. It holds the selection weakly: Nautilus never finalizes the items
/// of a submenu, so a strong reference there would keep every selection alive. The top-level
/// item, which Nautilus does release, owns it.
struct Activation {
    mode: Mode,
    action: Option<&'static str>,
    selection: Weak<Selection>,
}

fn selection_group(host: &Host, files: *mut GList) -> Option<SelectionGroup> {
    let mut count = 0usize;
    let mut group: Option<SelectionGroup> = None;
    for info in list_items(files) {
        count += 1;
        if count > 32 {
            return None;
        }
        let path = item_path(host, info)?;
        let g = path.extension().and_then(|e| e.to_str()).and_then(group_for_extension)?;
        if path.is_dir() {
            return None;
        }
        match group {
            None => group = Some(g),
            Some(prev) if prev != g => return None,
            Some(_) => {}
        }
    }
    group
}

fn file_items(files: *mut GList) -> *mut GList {
    let Some(host) = HOST.get() else { return ptr::null_mut() };
    // Stops at the first item Lighter can take; only a selection with nothing local (a remote
    // share, the Trash) is walked to the end.
    if !list_items(files).any(|info| item_path(host, info).is_some()) {
        return ptr::null_mut();
    }
    // SAFETY: `files` is the valid list Nautilus passed; the copy holds a reference per file.
    let selection = Rc::new(Selection { host, files: unsafe { (host.nautilus_file_info_list_copy)(files) } });
    let group = selection_group(host, files);
    let top = match menu::layout(config::shell_settings(), group) {
        Layout::Single(entry) => entry_item(host, &entry, &selection),
        Layout::Submenu { name, label, tip, entries } => {
            // SAFETY: libnautilus-extension calls with the prototypes from ffi.rs. Appending and
            // attaching take their own references, so ours are dropped right after.
            unsafe {
                let parent = new_item(host, name, label, tip);
                let submenu = (host.nautilus_menu_new)();
                for entry in &entries {
                    let child = entry_item(host, entry, &selection);
                    (host.nautilus_menu_append_item)(submenu, child);
                    (host.g_object_unref)(child);
                }
                (host.nautilus_menu_item_set_submenu)(parent, submenu);
                (host.g_object_unref)(submenu);
                parent
            }
        }
    };
    let owned = Rc::into_raw(selection);
    // SAFETY: `top` is a live NautilusMenuItem; GObject calls drop_selection exactly once, when
    // the item is finalized, and that reclaims the reference made by Rc::into_raw.
    unsafe {
        (host.g_object_set_data_full)(top, SELECTION_KEY.as_ptr(), owned.cast_mut().cast(), Some(drop_selection));
        (host.g_list_append)(ptr::null_mut(), top)
    }
}

fn c_string(text: &str) -> CString {
    CString::new(text).unwrap_or_default()
}

/// A new NautilusMenuItem (one reference, owned by the caller).
unsafe fn new_item(host: &Host, name: &str, label: &str, tip: &str) -> Gpointer {
    let (name, label, tip, icon) = (c_string(name), c_string(label), c_string(tip), c_string(menu::ICON));
    // SAFETY: four NUL-terminated strings, copied by Nautilus.
    unsafe { (host.nautilus_menu_item_new)(name.as_ptr(), label.as_ptr(), tip.as_ptr(), icon.as_ptr()) }
}

fn entry_item(host: &Host, entry: &Entry, selection: &Rc<Selection>) -> Gpointer {
    // SAFETY: see new_item.
    let item = unsafe { new_item(host, entry.name, entry.label, entry.tip) };
    let activation = Box::into_raw(Box::new(Activation {
        mode: entry.mode,
        action: entry.action,
        selection: Rc::downgrade(selection),
    }));
    // SAFETY: GCallback is the erased handler type; GObject calls `activate` with the
    // `activate` signal's (item, user_data) signature, and calls drop_activation once when the
    // handler goes away, which reclaims the Box.
    unsafe {
        let handler = std::mem::transmute::<unsafe extern "C" fn(Gpointer, Gpointer), GCallback>(activate);
        (host.g_signal_connect_data)(item, c"activate".as_ptr(), handler, activation.cast(), Some(drop_activation), 0);
    }
    item
}

unsafe extern "C" fn drop_selection(data: Gpointer) {
    // SAFETY: `data` is the pointer Rc::into_raw produced in file_items.
    guard((), || drop(unsafe { Rc::from_raw(data.cast_const().cast::<Selection>()) }));
}

unsafe extern "C" fn drop_activation(data: Gpointer, _closure: Gpointer) {
    // SAFETY: `data` is the Box made in entry_item.
    guard((), || drop(unsafe { Box::from_raw(data.cast::<Activation>()) }));
}

unsafe extern "C" fn activate(_item: Gpointer, data: Gpointer) {
    guard((), || {
        let Some(host) = HOST.get() else { return };
        // SAFETY: `data` is the Activation connected with this handler, alive until the handler
        // is destroyed, which cannot happen while it runs.
        let activation = unsafe { &*data.cast_const().cast::<Activation>() };
        let Some(selection) = activation.selection.upgrade() else {
            return host.log(LOG_LEVEL_WARNING, "Make Lighter: the menu outlived its selection");
        };
        let paths: Vec<PathBuf> = list_items(selection.files).filter_map(|info| item_path(host, info)).collect();
        if paths.is_empty() {
            return host.log(LOG_LEVEL_DEBUG, "Make Lighter: nothing local is selected any more");
        }
        let route = Route {
            endpoint: Endpoint::for_current_user().ok(),
            temp_dir: std::env::temp_dir(),
            module: MODULE_PATH.get().cloned().flatten(),
            path_var: std::env::var_os("PATH"),
        };
        hand_over_in_background(host, activation.mode, activation.action, paths, route);
    });
}

fn hand_over_in_background(
    host: &'static Host,
    mode: Mode,
    action: Option<&'static str>,
    paths: Vec<PathBuf>,
    route: Route,
) {
    // Shared so the job can run here if no thread can be started.
    let job = std::sync::Arc::new(Mutex::new(Some((paths, route))));
    let run = move |job: &Mutex<Option<(Vec<PathBuf>, Route)>>| {
        let taken = job.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some((paths, route)) = taken {
            guard((), || report(host, mode, paths.len(), dispatch::hand_over(mode, action, &paths, &route)));
        }
    };
    let worker_job = job.clone();
    let spawned = std::thread::Builder::new().name("lighter-shell".into()).spawn(move || run(&worker_job));
    if spawned.is_err() {
        run(&job);
    }
}

fn report(host: &'static Host, mode: Mode, count: usize, result: Result<Outcome, Failure>) {
    let failure = match result {
        Ok(outcome) => {
            let how = match outcome {
                Outcome::Instance => "handed to the running instance",
                Outcome::Unconfirmed => "sent to the running instance, which did not confirm them",
                Outcome::Batch => "handed to a new lighter --from-list process",
            };
            let items = if count == 1 { "item" } else { "items" };
            return host.log(LOG_LEVEL_DEBUG, &format!("Make Lighter ({}): {count} {items} {how}", mode.as_str()));
        }
        Err(failure) => failure,
    };
    let body = failure.to_string();
    host.log(LOG_LEVEL_WARNING, &format!("Make Lighter ({}): {body}", mode.as_str()));
    if host.notifications.is_some() {
        let body = Box::into_raw(Box::new(c_string(&body)));
        // SAFETY: g_idle_add is thread-safe; show_failure runs once on the main loop and frees
        // the box.
        unsafe { (host.g_idle_add)(show_failure, body.cast()) };
    }
}

/// Main-loop callback: one desktop notification through Nautilus's own GApplication, so the
/// user learns why the click did nothing. A newer failure replaces an older one.
unsafe extern "C" fn show_failure(data: Gpointer) -> Gboolean {
    // SAFETY: the Box made in `report`, owned from here on.
    let body = unsafe { Box::from_raw(data.cast::<CString>()) };
    guard((), || {
        let Some(host) = HOST.get() else { return };
        let Some(gio) = host.notifications.as_ref() else { return };
        // SAFETY: GIO calls with the prototypes from ffi.rs, on the main thread; every object
        // created here is released here.
        unsafe {
            let app = (gio.g_application_get_default)();
            if app.is_null() {
                return;
            }
            let notification = (gio.g_notification_new)(NOTIFICATION_TITLE.as_ptr());
            (gio.g_notification_set_body)(notification, body.as_ptr());
            let icon = (gio.g_themed_icon_new)(APP_ICON.as_ptr());
            (gio.g_notification_set_icon)(notification, icon);
            (host.g_object_unref)(icon);
            (gio.g_application_send_notification)(app, NOTIFICATION_ID.as_ptr(), notification);
            (host.g_object_unref)(notification);
        }
    });
    SOURCE_REMOVE
}
