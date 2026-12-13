//! Windows-only half of the crate: the COM server Explorer loads and the registration API.

mod command;
mod deploy;
mod dispatch;
mod error;
mod exports;
mod install;
mod legacy;
mod local_sign;
mod module;
mod registry;
mod selection;
mod settings_file;
mod system;
mod tools;
mod wide;

pub use deploy::{PackageInfo, register_sparse_manifest, register_sparse_package, unregister_sparse_package};
pub use error::ShellError;
pub use install::{
    InstallOptions, InstallReport, MenuSurface, Registration, ShellStatus, UninstallOptions, UninstallReport,
    append_machine_log, install, machine_install_dir, status, uninstall,
};
pub use legacy::{LegacyMenu, LegacyMenuStatus, register_legacy_menu, unregister_legacy_menu};
pub use local_sign::{MARKER as CERTIFICATE_MARKER, Scope, TrustedCertificate, is_administrator, is_local_system};
pub use system::{developer_mode_enabled, notify_shell, os_build};
pub use tools::{
    DevCertificate, SdkTools, Signer, certificate_subject, create_dev_certificate, trust_certificate,
    untrust_certificate,
};
