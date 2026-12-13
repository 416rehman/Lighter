//! The C ABI this extension uses, declared by hand: the GLib, GObject and GIO calls and the few
//! `libnautilus-extension` calls a menu provider needs.
//!
//! Nothing here is linked at build time. Nautilus has already loaded `libnautilus-extension`
//! (and through it GLib, GObject and GIO) when it opens an extension, so [`Host::resolve`] looks
//! every symbol up in that copy with `dlsym` while `nautilus_module_initialize` runs. Building
//! therefore needs no development packages, the shared object has no `DT_NEEDED` entry on any
//! GNOME library, and one binary serves both extension ABIs:
//!
//! | Nautilus | library | `get_file_items` |
//! | --- | --- | --- |
//! | 43 and later (GTK 4) | `libnautilus-extension.so.4` | `(provider, files)` |
//! | 3.x, 42 (GTK 3) | `libnautilus-extension.so.1` | `(provider, window, files)` |
//!
//! The struct layouts and signatures below are those of GLib 2.x (stable ABI) and of the
//! Nautilus headers for both versions; they differ only in that one vfunc signature.

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr::NonNull;

pub(crate) type GType = usize;
pub(crate) type Gboolean = c_int;
pub(crate) type Gpointer = *mut c_void;

/// `G_LOG_LEVEL_WARNING`.
pub(crate) const LOG_LEVEL_WARNING: c_int = 1 << 4;
/// `G_LOG_LEVEL_DEBUG`, shown with `G_MESSAGES_DEBUG=Lighter`.
pub(crate) const LOG_LEVEL_DEBUG: c_int = 1 << 7;
/// `G_SOURCE_REMOVE`.
pub(crate) const SOURCE_REMOVE: Gboolean = 0;

#[repr(C)]
pub(crate) struct GList {
    pub data: Gpointer,
    pub next: *mut GList,
    pub prev: *mut GList,
}

#[repr(C)]
pub(crate) struct GTypeInterface {
    pub g_type: GType,
    pub g_instance_type: GType,
}

/// `NautilusMenuProviderInterface` (4.x) / `NautilusMenuProviderIface` (3.x): the same layout,
/// with the vfunc signatures of the respective version.
#[repr(C)]
pub(crate) struct MenuProviderInterface {
    pub g_iface: GTypeInterface,
    pub get_file_items: Gpointer,
    pub get_background_items: Gpointer,
}

#[repr(C)]
pub(crate) struct GTypeInfo {
    pub class_size: u16,
    pub base_init: Gpointer,
    pub base_finalize: Gpointer,
    pub class_init: Gpointer,
    pub class_finalize: Gpointer,
    pub class_data: *const c_void,
    pub instance_size: u16,
    pub n_preallocs: u16,
    pub instance_init: Gpointer,
    pub value_table: *const c_void,
}

pub(crate) type InterfaceInit = unsafe extern "C" fn(g_iface: Gpointer, iface_data: Gpointer);

#[repr(C)]
pub(crate) struct GInterfaceInfo {
    pub interface_init: Option<InterfaceInit>,
    pub interface_finalize: Gpointer,
    pub interface_data: Gpointer,
}

#[repr(C)]
pub(crate) struct GTypeQuery {
    pub type_: GType,
    pub type_name: *const c_char,
    pub class_size: c_uint,
    pub instance_size: c_uint,
}

/// `GCallback`: signal handlers are registered through this erased type and called with their
/// real signature.
pub(crate) type GCallback = unsafe extern "C" fn();
pub(crate) type GClosureNotify = unsafe extern "C" fn(data: Gpointer, closure: Gpointer);
pub(crate) type GDestroyNotify = unsafe extern "C" fn(data: Gpointer);
pub(crate) type GSourceFunc = unsafe extern "C" fn(data: Gpointer) -> Gboolean;

/// Which extension ABI the host process speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Abi {
    /// `libnautilus-extension.so.1`, Nautilus 3.x, 42.
    V3,
    /// `libnautilus-extension.so.4`, Nautilus 43 and later.
    V4,
}

/// Every foreign function the extension calls, resolved once from the host process.
pub(crate) struct Host {
    pub abi: Abi,
    // GLib
    pub g_free: unsafe extern "C" fn(Gpointer),
    pub g_list_append: unsafe extern "C" fn(*mut GList, Gpointer) -> *mut GList,
    pub g_idle_add: unsafe extern "C" fn(GSourceFunc, Gpointer) -> c_uint,
    pub g_log: unsafe extern "C" fn(*const c_char, c_int, *const c_char, ...),
    // GObject
    pub g_object_get_type: unsafe extern "C" fn() -> GType,
    pub g_type_query: unsafe extern "C" fn(GType, *mut GTypeQuery),
    pub g_type_module_register_type:
        unsafe extern "C" fn(Gpointer, GType, *const c_char, *const GTypeInfo, c_uint) -> GType,
    pub g_type_module_add_interface: unsafe extern "C" fn(Gpointer, GType, GType, *const GInterfaceInfo),
    pub g_object_unref: unsafe extern "C" fn(Gpointer),
    pub g_object_set_data_full: unsafe extern "C" fn(Gpointer, *const c_char, Gpointer, Option<GDestroyNotify>),
    pub g_signal_connect_data:
        unsafe extern "C" fn(Gpointer, *const c_char, GCallback, Gpointer, Option<GClosureNotify>, c_uint) -> c_ulong,
    // GIO, for the failure notification. Optional: without them failures are only logged.
    pub notifications: Option<Notifications>,
    // libnautilus-extension
    pub nautilus_menu_provider_get_type: unsafe extern "C" fn() -> GType,
    pub nautilus_menu_item_new:
        unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const c_char) -> Gpointer,
    pub nautilus_menu_item_set_submenu: unsafe extern "C" fn(Gpointer, Gpointer),
    pub nautilus_menu_new: unsafe extern "C" fn() -> Gpointer,
    pub nautilus_menu_append_item: unsafe extern "C" fn(Gpointer, Gpointer),
    pub nautilus_file_info_get_uri: unsafe extern "C" fn(Gpointer) -> *mut c_char,
    pub nautilus_file_info_get_activation_uri: unsafe extern "C" fn(Gpointer) -> *mut c_char,
    pub nautilus_file_info_list_copy: unsafe extern "C" fn(*mut GList) -> *mut GList,
    pub nautilus_file_info_list_free: unsafe extern "C" fn(*mut GList),
}

pub(crate) struct Notifications {
    pub g_application_get_default: unsafe extern "C" fn() -> Gpointer,
    pub g_application_send_notification: unsafe extern "C" fn(Gpointer, *const c_char, Gpointer),
    pub g_notification_new: unsafe extern "C" fn(*const c_char) -> Gpointer,
    pub g_notification_set_body: unsafe extern "C" fn(Gpointer, *const c_char),
    pub g_notification_set_icon: unsafe extern "C" fn(Gpointer, Gpointer),
    pub g_themed_icon_new: unsafe extern "C" fn(*const c_char) -> Gpointer,
}

/// Where symbols are looked up: the already-loaded extension library (and, through `dlsym`'s
/// dependency search, the GLib it links), else the process's global scope.
struct Scope(Option<NonNull<c_void>>);

impl Scope {
    /// # Safety
    /// `T` must be the `unsafe extern "C" fn` type matching the C declaration of `name`.
    unsafe fn get<T: Copy>(&self, name: &CStr) -> Result<T, String> {
        const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
        let handles = self.0.map(NonNull::as_ptr).into_iter().chain([libc::RTLD_DEFAULT]);
        for handle in handles {
            // SAFETY: `handle` is a live dlopen handle or RTLD_DEFAULT; `name` is NUL-terminated.
            let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
            if !symbol.is_null() {
                // SAFETY: the caller guarantees T is the function pointer type of `name`, and a
                // function pointer has the size and representation of a data pointer here.
                return Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&symbol) });
            }
        }
        Err(format!("the host process provides no {}", name.to_string_lossy()))
    }
}

/// The loaded `libnautilus-extension` and its ABI. `RTLD_NOLOAD` only finds a library the
/// process already has; nothing new is loaded.
fn loaded_extension_library() -> Option<(Abi, NonNull<c_void>)> {
    [(c"libnautilus-extension.so.4", Abi::V4), (c"libnautilus-extension.so.1", Abi::V3)].into_iter().find_map(
        |(soname, abi)| {
            // SAFETY: NUL-terminated soname; RTLD_NOLOAD never maps anything new.
            let handle = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD) };
            NonNull::new(handle).map(|handle| (abi, handle))
        },
    )
}

/// For hosts that link the extension API statically (no shared library to recognise): the GTK
/// generation tells the ABI, since Nautilus moved to GTK 4 with extension API 4.
fn abi_from_gtk() -> Option<Abi> {
    let scope = Scope(None);
    // SAFETY: `gtk_get_major_version` is `guint (void)` in GTK 3 and 4.
    let major: unsafe extern "C" fn() -> c_uint = unsafe { scope.get(c"gtk_get_major_version") }.ok()?;
    // SAFETY: no arguments, no preconditions.
    match unsafe { major() } {
        4 => Some(Abi::V4),
        3 => Some(Abi::V3),
        _ => None,
    }
}

impl Host {
    /// Resolves every symbol, or explains which one is missing.
    pub(crate) fn resolve() -> Result<Host, String> {
        let (abi, scope) = match loaded_extension_library() {
            Some((abi, handle)) => (abi, Scope(Some(handle))),
            None => {
                (abi_from_gtk().ok_or("not running inside Nautilus: no libnautilus-extension is loaded")?, Scope(None))
            }
        };
        // SAFETY (every `get` below): each field's type is the C prototype of the named symbol
        // in GLib 2.x and libnautilus-extension 3/4.
        unsafe {
            Ok(Host {
                abi,
                g_free: scope.get(c"g_free")?,
                g_list_append: scope.get(c"g_list_append")?,
                g_idle_add: scope.get(c"g_idle_add")?,
                g_log: scope.get(c"g_log")?,
                g_object_get_type: scope.get(c"g_object_get_type")?,
                g_type_query: scope.get(c"g_type_query")?,
                g_type_module_register_type: scope.get(c"g_type_module_register_type")?,
                g_type_module_add_interface: scope.get(c"g_type_module_add_interface")?,
                g_object_unref: scope.get(c"g_object_unref")?,
                g_object_set_data_full: scope.get(c"g_object_set_data_full")?,
                g_signal_connect_data: scope.get(c"g_signal_connect_data")?,
                notifications: Notifications::resolve(&scope).ok(),
                nautilus_menu_provider_get_type: scope.get(c"nautilus_menu_provider_get_type")?,
                nautilus_menu_item_new: scope.get(c"nautilus_menu_item_new")?,
                nautilus_menu_item_set_submenu: scope.get(c"nautilus_menu_item_set_submenu")?,
                nautilus_menu_new: scope.get(c"nautilus_menu_new")?,
                nautilus_menu_append_item: scope.get(c"nautilus_menu_append_item")?,
                nautilus_file_info_get_uri: scope.get(c"nautilus_file_info_get_uri")?,
                nautilus_file_info_get_activation_uri: scope.get(c"nautilus_file_info_get_activation_uri")?,
                nautilus_file_info_list_copy: scope.get(c"nautilus_file_info_list_copy")?,
                nautilus_file_info_list_free: scope.get(c"nautilus_file_info_list_free")?,
            })
        }
    }

    /// Logs `message` under the `Lighter` domain (the journal, or stderr).
    pub(crate) fn log(&self, level: c_int, message: &str) {
        let text = std::ffi::CString::new(message.replace('\0', " ")).unwrap_or_default();
        // SAFETY: g_log with a constant "%s" format and one NUL-terminated string argument.
        unsafe { (self.g_log)(c"Lighter".as_ptr(), level, c"%s".as_ptr(), text.as_ptr()) };
    }

    /// Takes ownership of a `g_malloc`ed string: copies its bytes and frees it.
    ///
    /// # Safety
    /// `ptr` is null or a NUL-terminated string the caller owns and that GLib allocated.
    pub(crate) unsafe fn take_string(&self, ptr: *mut c_char) -> Option<Vec<u8>> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: per the contract, a valid NUL-terminated string.
        let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes().to_vec();
        // SAFETY: owned and allocated by GLib.
        unsafe { (self.g_free)(ptr.cast()) };
        Some(bytes)
    }
}

impl Notifications {
    fn resolve(scope: &Scope) -> Result<Self, String> {
        // SAFETY (every `get`): the field types are the GIO 2.40+ prototypes of these symbols.
        unsafe {
            Ok(Notifications {
                g_application_get_default: scope.get(c"g_application_get_default")?,
                g_application_send_notification: scope.get(c"g_application_send_notification")?,
                g_notification_new: scope.get(c"g_notification_new")?,
                g_notification_set_body: scope.get(c"g_notification_set_body")?,
                g_notification_set_icon: scope.get(c"g_notification_set_icon")?,
                g_themed_icon_new: scope.get(c"g_themed_icon_new")?,
            })
        }
    }
}
