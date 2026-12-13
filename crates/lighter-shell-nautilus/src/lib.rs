//! GNOME Files (Nautilus) context menu for Lighter, as a native extension: no Python, no
//! `nautilus-python`, no scripts.
//!
//! Built as `libnautilus_lighter.so` and installed as `libnautilus-lighter.so` in Nautilus's
//! extension directory (`$(pkg-config --variable=extensiondir libnautilus-extension-4)`, e.g.
//! `/usr/lib/x86_64-linux-gnu/nautilus/extensions-4`; `extensions-3.0` for Nautilus 42 and
//! older). Nautilus opens every shared object there at startup and calls the three
//! `nautilus_module_*` functions exported below.
//!
//! What it adds, for files, folders and mixed selections:
//!
//! - **Make Lighter**, or with Global Defaults → Shell → SUBMENU on, **Lighter ▸ Make Lighter /
//!   Make Lighter (Aggressive) / Open in Lighter…**, exactly like the Explorer command. The
//!   `[shell]` table of the global config (`~/.config/lighter/config.toml`) decides, read with
//!   the Explorer handler's parser and re-read only when the file changes.
//! - A click collects the whole selection once (local `file://` items only; remote and virtual
//!   locations are skipped, and a selection with nothing local shows no entry), then on a worker
//!   thread hands it to the running instance over `$XDG_RUNTIME_DIR/lighter/ipc.sock`
//!   (`lighter-ipc`'s synchronous client, 200 ms to connect). Without an instance it writes
//!   `$TMPDIR/lighter-batch-<uuid>.list` and starts `lighter --from-list <list> --mode <mode>`
//!   fully detached: its own session, `/dev/null` for stdio, no inherited descriptors, and no
//!   zombie left in Nautilus. If even that fails, Nautilus shows one notification saying why.
//!
//! # No build-time GNOME dependency
//!
//! The GLib, GObject, GIO and `libnautilus-extension` functions are declared by hand
//! (`ffi.rs`) and looked up with `dlsym` in the copies Nautilus has already loaded, while
//! `nautilus_module_initialize` runs. Building needs only a Rust toolchain for the Linux
//! target: no `-dev` packages, no `pkg-config`, and the object links against nothing GNOME
//! (`readelf -d` lists only glibc and libgcc_s). The same binary serves both extension ABIs; it
//! checks which `libnautilus-extension` soname the process has loaded (`.so.4` for Nautilus 43
//! and later, `.so.1` for 3.x, 42) and installs the matching `get_file_items` signature.
//!
//! On every other target the crate is empty.

#![cfg(target_os = "linux")]

mod config;
mod dispatch;
mod ffi;
mod launch;
mod menu;
mod module;
mod selection;
mod uri;

use std::ffi::c_int;

/// Called once when Nautilus loads the extension: registers `LighterMenuProvider` with
/// Nautilus's `GTypeModule`.
///
/// # Safety
/// `module` is the `GTypeModule *` Nautilus passes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nautilus_module_initialize(module: *mut std::ffi::c_void) {
    let _ = std::panic::catch_unwind(|| module::initialize(module));
}

/// Called when Nautilus exits. A hand-over that is still running finishes on its own thread;
/// there is nothing to release.
#[unsafe(no_mangle)]
pub extern "C" fn nautilus_module_shutdown() {}

/// Reports the types Nautilus should instantiate: `LighterMenuProvider`, or none if it could
/// not be registered (for example outside Nautilus).
///
/// # Safety
/// `types` and `num_types` are null or valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nautilus_module_list_types(types: *mut *const usize, num_types: *mut c_int) {
    // SAFETY: forwarded under the same contract.
    let _ = std::panic::catch_unwind(|| unsafe { module::list_types(types, num_types) });
}
