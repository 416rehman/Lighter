//! Lighter's Windows Explorer integration.
//!
//! Built twice from one crate:
//!
//! - **`lighter_shell_ext.dll`** (cdylib): the in-process COM server Explorer loads. It exposes one
//!   `IExplorerCommand` (CLSID [`CLSID`]) titled `Make Lighter`, or `Lighter ▸` with
//!   `Make Lighter`, `Make Lighter (Aggressive)` and `Open in Lighter…` when the Shell submenu
//!   setting is on. `Invoke` collects the whole selection once, forwards it to the running
//!   instance over `\\.\pipe\lighter-ipc-{user_sid}` (200 ms connect budget), and otherwise writes
//!   `%TEMP%\lighter-batch-<uuid>.list` and starts `<dll dir>\lighter.exe --from-list <list>
//!   --mode <mode>` without a window. Paths stay UTF-16 exact end to end. The pipe client and list
//!   files come from `lighter-ipc` without its `server` feature, so there is no tokio, serde or
//!   allocation at load; settings are read lazily from `%APPDATA%\Lighter\config.toml`
//!   ([`settings`]).
//! - **the rlib**: everything installers and the CLI need. [`manifest`] and [`package`] build the
//!   sparse MSIX layout (manifest + logos) on any OS; on Windows, `install` / `uninstall` /
//!   `status` drive `lighter shell install|uninstall|status` for the current user or every
//!   account (`Scope`), the `register_*` functions expose each step, and `SdkTools` packs the
//!   package for `xtask`.
//!
//! Windows 11 gets the top-level menu through the sparse package `Lighter.ShellExtension`
//! (`desktop4:FileExplorerContextMenus` + `com:SurrogateServer`, external location = install
//! dir), which ships unsigned and is signed on each PC by `install` with a certificate whose key
//! is deleted right after. Packaged commands also appear under
//! "Show more options", so the legacy registry verbs are removed while the package is
//! registered. Windows 10, and Windows 11 when the package cannot be registered, get
//! `Software\Classes\{*,Directory}\shell\Lighter` (HKCU, or HKLM for all users) with
//! `ExplorerCommandHandler` = the same CLSID and `MultiSelectModel=Player`, so both menus run
//! the same handler and one invocation receives the whole selection.

pub mod art;
pub mod assets;
mod extensions;
pub mod manifest;
pub mod package;
pub mod protocol;
mod resource_ids;
pub mod settings;

#[cfg(windows)]
mod win;

pub use extensions::{INPUT_EXTENSIONS, SelectionGroup, group_for_extension};
pub use manifest::{PackageVersion, SparseManifest};
pub use resource_ids::{ICON_DARK_INK, ICON_LIGHT_INK};
pub use settings::{ShellAction, ShellMode, ShellSettings};

#[cfg(windows)]
pub use win::{
    CERTIFICATE_MARKER, DevCertificate, InstallOptions, InstallReport, LegacyMenu, LegacyMenuStatus, MenuSurface,
    PackageInfo, Registration, Scope, SdkTools, ShellError, ShellStatus, Signer, TrustedCertificate, UninstallOptions,
    UninstallReport, append_machine_log, certificate_subject, create_dev_certificate, developer_mode_enabled, install,
    is_administrator, is_local_system, machine_install_dir, notify_shell, os_build, register_legacy_menu,
    register_sparse_manifest, register_sparse_package, status, trust_certificate, uninstall, unregister_legacy_menu,
    unregister_sparse_package, untrust_certificate,
};

/// CLSID of the Explorer command, without braces (manifest form).
pub const CLSID: &str = "6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A11";
/// CLSID of the Explorer command in registry form.
pub const CLSID_BRACED: &str = "{6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1A11}";

/// A second CLSID served by the same DLL for hermetic integration tests: objects created through
/// it talk to `\\.\pipe\lighter-ipc-shelltest-{sid}` and read `config.toml` next to the DLL, so
/// tests never touch a developer's real instance, config or registration.
#[doc(hidden)]
pub const TEST_CLSID_BRACED: &str = "{6B9B7B00-4C19-4E5A-9F1D-1A9E0F4C1AFE}";

/// Legacy registry verb key name under `shell\`.
pub const LEGACY_VERB: &str = "Lighter";
/// Title of the single command and of the submenu's first entry.
pub const TITLE: &str = "Make Lighter";
