//! `lighter shell install | uninstall | status`: choose the right menu surface for this PC,
//! register it for the current user or for every account, and take everything away again
//! without an Explorer restart.
//!
//! What a registration created is recorded in `Software\Lighter\Shell` (HKCU per user, HKLM for
//! all users): the menu in use, why the top-level menu is missing, the certificate's thumbprint,
//! the package. Uninstall removes what that record names, plus whatever is recognisably
//! Lighter's (the CLSID's verbs, certificates with [`MARKER`] and the package publisher), and
//! nothing else.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows_core::PCWSTR;

use super::command::Profile;
use super::deploy::{self, PackageInfo};
use super::error::ShellError;
use super::legacy::{self, LegacyMenuStatus};
use super::local_sign::{
    self, AtStep, MARKER, PackageIdentity, Scope, SignedPackage, Step, StepError, TrustedCertificate,
};
use super::registry;
use super::settings_file;
use super::system::{self, SPARSE_PACKAGE_BUILD, WINDOWS_11_BUILD};
use super::wide::wide_os;
use crate::manifest::{CLI_EXECUTABLE, DLL_NAME, PACKAGE_FILE_NAME};
use crate::settings::ShellSettings;

/// What `shell install` created, per scope (under HKCU or HKLM).
const STATE_KEY: &str = r"Software\Lighter\Shell";
/// The MSI's record of the installation: `Dir`, `Scope`, `Channel`, `Version`.
const INSTALL_KEY: &str = r"Software\Lighter\Install";
/// Publisher of the shipped package; the certificate sweep always covers it.
const DEFAULT_PUBLISHER: &str = "CN=The Lighter Authors";
/// Prefix of a shell DLL moved out of the install directory because Explorer still had it
/// loaded; such files are deleted at the next reboot, or by the next `shell` command.
const PARKED_PREFIX: &str = "lighter_shell_ext-removed-";
const IN_USE: &str = "Explorer (or another program) still had lighter_shell_ext.dll loaded";

mod value {
    pub(super) const MENU: &str = "Menu";
    pub(super) const REASON: &str = "Reason";
    pub(super) const CERTIFICATE: &str = "Certificate";
    pub(super) const PACKAGE: &str = "Package";
    pub(super) const FAMILY: &str = "PackageFamily";
    pub(super) const SIGNED_COPY: &str = "SignedPackage";
    pub(super) const ALL: [&str; 6] = [MENU, REASON, CERTIFICATE, PACKAGE, FAMILY, SIGNED_COPY];
}

const MENU_PACKAGE: &str = "package";
const MENU_CLASSIC: &str = "classic";

fn root(scope: Scope) -> HKEY {
    match scope {
        Scope::User => HKEY_CURRENT_USER,
        Scope::Machine => HKEY_LOCAL_MACHINE,
    }
}

/// Where `Make Lighter` shows up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuSurface {
    /// Windows 11 top-level menu via the sparse package (Explorer also lists packaged commands
    /// under "Show more options").
    TopLevel,
    /// Registry verbs: the Windows 10 menu, or "Show more options" on Windows 11.
    Legacy,
    /// Package and registry verbs at once, so "Show more options" lists the command twice.
    /// `install` repairs this.
    Duplicated,
    NotInstalled,
}

impl fmt::Display for MenuSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MenuSurface::TopLevel => "top-level context menu",
            MenuSurface::Legacy => "classic context menu",
            MenuSurface::Duplicated => "top-level and classic menu (duplicate entry; run `lighter shell install`)",
            MenuSurface::NotInstalled => "not installed",
        })
    }
}

/// Inputs to [`install`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOptions {
    /// The directory holding `lighter_shell_ext.dll` and `lighter.exe`; it becomes the
    /// package's external location.
    pub install_dir: PathBuf,
    /// `Lighter.ShellExtension.msix`. An unsigned package (what releases ship) is signed on
    /// this PC first; a signed one is registered as it is.
    pub package: Option<PathBuf>,
    /// Unsigned `AppxManifest.xml` of a package layout, registrable in Developer Mode.
    pub loose_manifest: Option<PathBuf>,
    /// Register only the classic menu even on Windows 11.
    pub legacy_only: bool,
    /// The current user, or every account of the PC (administrators only).
    pub scope: Scope,
}

impl InstallOptions {
    /// Uses the installer's layout: `<dir>\Lighter.ShellExtension.msix` when present, else a
    /// development layout at `<dir>\sparse\AppxManifest.xml`. Registers for the current user.
    pub fn new(install_dir: impl Into<PathBuf>) -> Self {
        let install_dir = install_dir.into();
        let package = install_dir.join(PACKAGE_FILE_NAME);
        let loose = install_dir.join("sparse").join("AppxManifest.xml");
        InstallOptions {
            package: package.is_file().then_some(package),
            loose_manifest: loose.is_file().then_some(loose),
            install_dir,
            legacy_only: false,
            scope: Scope::User,
        }
    }

    /// The same, for every account of the PC.
    pub fn for_scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub surface: MenuSurface,
    pub scope: Scope,
    pub package: Option<PackageInfo>,
    /// Thumbprint of the certificate trusted for the package signed on this PC.
    pub certificate: Option<String>,
    /// Why the Windows 11 top-level menu is not in use, when it is not.
    pub fallback: Option<String>,
    /// Things the user may want to know.
    pub notes: Vec<String>,
}

impl fmt::Display for InstallReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The first line is what the log keeps, so it carries the reason for a fallback.
        write!(f, "Make Lighter is in the {}", self.surface)?;
        if self.scope == Scope::Machine {
            write!(f, " for every account")?;
        }
        match &self.fallback {
            Some(reason) => writeln!(f, ", because the top-level menu could not be set up: {reason}")?,
            None => writeln!(f)?,
        }
        if let Some(package) = &self.package {
            writeln!(f, "  Package {} {}", package.family_name, package.version)?;
        }
        if let Some(thumbprint) = &self.certificate {
            writeln!(f, "  Signed on this PC; certificate {thumbprint} in {}", self.scope.trust_store())?;
        }
        for note in &self.notes {
            writeln!(f, "  {note}")?;
        }
        Ok(())
    }
}

/// What a scope's state key records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registration {
    /// `package` or `classic`.
    pub menu: Option<String>,
    /// Why the top-level menu could not be set up.
    pub reason: Option<String>,
    /// Thumbprint of the trusted certificate.
    pub certificate: Option<String>,
    /// Full name of the registered (per user) or provisioned (all users) package.
    pub package: Option<String>,
    pub family: Option<String>,
    /// The signed copy an all-users install keeps for accounts that sign in later.
    pub signed_copy: Option<PathBuf>,
}

impl Registration {
    fn read(scope: Scope) -> Registration {
        let get = |name: &str| registry::read_string(root(scope), STATE_KEY, Some(name)).filter(|v| !v.is_empty());
        Registration {
            menu: get(value::MENU),
            reason: get(value::REASON),
            certificate: get(value::CERTIFICATE),
            package: get(value::PACKAGE),
            family: get(value::FAMILY),
            signed_copy: get(value::SIGNED_COPY).map(PathBuf::from),
        }
    }

    fn write(&self, scope: Scope) -> Result<(), ShellError> {
        let root = root(scope);
        let hive = registry::root_name(root);
        let signed_copy = self.signed_copy.as_ref().map(|p| p.display().to_string());
        let values = [
            (value::MENU, self.menu.as_deref()),
            (value::REASON, self.reason.as_deref()),
            (value::CERTIFICATE, self.certificate.as_deref()),
            (value::PACKAGE, self.package.as_deref()),
            (value::FAMILY, self.family.as_deref()),
            (value::SIGNED_COPY, signed_copy.as_deref()),
        ];
        for (name, text) in values {
            let written = match text {
                Some(text) => registry::write_string(root, STATE_KEY, Some(name), text),
                None => registry::delete_value(root, STATE_KEY, name).map(drop),
            };
            written.map_err(|e| ShellError::os(format!(r"recording {hive}\{STATE_KEY}\{name}"), &e))?;
        }
        Ok(())
    }

    /// Deletes Lighter's values, and the key once nothing else (the CLI's shortcut record) is in it.
    fn clear(scope: Scope) -> Result<(), ShellError> {
        let root = root(scope);
        let hive = registry::root_name(root);
        for name in value::ALL {
            registry::delete_value(root, STATE_KEY, name)
                .map_err(|e| ShellError::os(format!(r"removing {hive}\{STATE_KEY}\{name}"), &e))?;
        }
        registry::delete_if_empty(root, STATE_KEY)
            .map_err(|e| ShellError::os(format!(r"removing {hive}\{STATE_KEY}"), &e))?;
        let _ = registry::delete_if_empty(root, r"Software\Lighter");
        Ok(())
    }

    fn thumbprints(&self) -> Vec<String> {
        self.certificate.iter().cloned().collect()
    }
}

/// The install directory of an all-users installation, from the MSI's record.
pub fn machine_install_dir() -> Option<PathBuf> {
    let scope = registry::read_string(HKEY_LOCAL_MACHINE, INSTALL_KEY, Some("Scope"))?;
    if !scope.eq_ignore_ascii_case("machine") {
        return None;
    }
    registry::read_string(HKEY_LOCAL_MACHINE, INSTALL_KEY, Some("Dir")).map(PathBuf::from)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let normal = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    normal(a) == normal(b)
}

/// Whether `dir` is the all-users installation.
fn is_machine_install(dir: &Path) -> bool {
    machine_install_dir().is_some_and(|machine| same_dir(&machine, dir))
}

fn check_layout(dir: &Path) -> Result<PathBuf, ShellError> {
    if !dir.is_absolute() {
        return Err(ShellError::Unavailable(format!("the install directory {} must be absolute", dir.display())));
    }
    let dll = dir.join(DLL_NAME);
    if !dll.is_file() {
        return Err(ShellError::Unavailable(format!("{} not found in {}", DLL_NAME, dir.display())));
    }
    Ok(dll)
}

fn require_administrator(action: &str) -> Result<(), ShellError> {
    if local_sign::is_administrator() {
        return Ok(());
    }
    Err(ShellError::Unavailable(format!(
        "{action} for every account needs administrator rights: run it from an elevated prompt"
    )))
}

/// Registers the best menu this PC supports, for the current user or (`Scope::Machine`) for
/// every account. On Windows 11 that is the sparse package, signed on this PC, after which the
/// registry verbs are removed because packaged commands already appear under "Show more
/// options". On Windows 10, or when any step of the package path fails, the registry verbs,
/// with the reason recorded for `status`. Explorer picks the change up immediately.
pub fn install(options: &InstallOptions) -> Result<InstallReport, ShellError> {
    let dll = check_layout(&options.install_dir)?;
    sweep_parked_dlls();
    let mut notes = Vec::new();
    if !options.install_dir.join(CLI_EXECUTABLE).is_file() {
        notes.push(format!(
            "{CLI_EXECUTABLE} is missing from {}: selections reach a running Lighter, but none can be started",
            options.install_dir.display()
        ));
    }
    match options.scope {
        Scope::Machine => install_machine(options, &dll, notes),
        Scope::User if is_machine_install(&options.install_dir) => install_user_of_machine(options, &dll, notes),
        Scope::User => install_user(options, &dll, notes),
    }
}

fn wants_package(options: &InstallOptions) -> bool {
    system::os_build() >= WINDOWS_11_BUILD && !options.legacy_only
}

/// Publishers whose marker certificates are Lighter's: the default one, the package's, and
/// those of packages registered before.
fn publishers(options_package: Option<&Path>, registered: &[PackageInfo]) -> Vec<String> {
    let mut all = vec![DEFAULT_PUBLISHER.to_owned()];
    if let Some(identity) = options_package.and_then(|p| local_sign::read_package(p).ok()) {
        all.push(identity.publisher);
    }
    all.extend(registered.iter().map(|p| p.publisher.clone()));
    all.sort();
    all.dedup();
    all
}

fn remove_work_folders(scope: Scope, install_dir: &Path) {
    if let Ok(root) = local_sign::work_root(scope, install_dir) {
        let _ = fs::remove_dir_all(root);
    }
}

// -------------------------------------------------------------------------------------------
// Per user

fn install_user(options: &InstallOptions, dll: &Path, mut notes: Vec<String>) -> Result<InstallReport, ShellError> {
    let mut fallback = None;
    if !wants_package(options) {
        // Windows 10 shows no packaged commands; a package left from elsewhere only duplicates.
        if let Err(e) = remove_user_registration(options.package.as_deref(), &options.install_dir) {
            notes.push(format!("an earlier registration could not be removed: {e}"));
        }
    } else {
        match deploy::on_mta(|| register_for_user(options))? {
            Ok(registered) => {
                legacy::unregister_in(HKEY_CURRENT_USER, crate::LEGACY_VERB, crate::CLSID_BRACED)?;
                Registration {
                    menu: Some(MENU_PACKAGE.to_owned()),
                    certificate: registered.thumbprint.clone(),
                    package: Some(registered.package.full_name.clone()),
                    family: Some(registered.package.family_name.clone()),
                    ..Registration::default()
                }
                .write(Scope::User)?;
                system::notify_shell();
                return Ok(InstallReport {
                    surface: MenuSurface::TopLevel,
                    scope: Scope::User,
                    package: Some(registered.package),
                    certificate: registered.thumbprint,
                    fallback: None,
                    notes,
                });
            }
            Err(reason) => fallback = Some(reason),
        }
        notes.push("Windows 11 shows Make Lighter under \"Show more options\" instead".to_owned());
    }
    legacy::install(HKEY_CURRENT_USER, dll)?;
    Registration { menu: Some(MENU_CLASSIC.to_owned()), reason: fallback.clone(), ..Registration::default() }
        .write(Scope::User)?;
    Ok(InstallReport {
        surface: MenuSurface::Legacy,
        scope: Scope::User,
        package: None,
        certificate: None,
        fallback,
        notes,
    })
}

struct Registered {
    package: PackageInfo,
    /// Set when the package was signed on this PC.
    thumbprint: Option<String>,
}

/// Unregisters the user's earlier registration and its certificate, then registers the
/// package: signed on this PC when it ships unsigned. The error is the reason the top-level
/// menu is not available. Runs on an MTA thread (the Appx and signing APIs use COM).
fn register_for_user(options: &InstallOptions) -> Result<Registered, String> {
    let dir = &options.install_dir;
    remove_user_registration(options.package.as_deref(), dir).at(Step::Unregister)?;
    let manager = deploy::manager().at(Step::Register)?;

    if let Some(source) = &options.package {
        let identity = local_sign::read_package(source).at(Step::ReadPackage)?;
        if identity.signed {
            // Signed by a publisher certificate this PC may already trust: register it as is.
            let package = deploy::add_for_user(&manager, source, dir).at(Step::Register)?;
            return Ok(Registered { package, thumbprint: None });
        }
        let work_root = local_sign::work_root(Scope::User, dir).at(Step::WorkFolder)?;
        let signed = local_sign::sign_copy(Scope::User, source, &work_root)?;
        let registered = deploy::add_for_user(&manager, &signed.path, dir);
        // Windows keeps its own copy of a registered package: the signed file is not needed.
        let _ = fs::remove_dir_all(&signed.work_dir);
        let _ = fs::remove_dir(&work_root);
        return match registered {
            Ok(package) => Ok(Registered { package, thumbprint: Some(signed.thumbprint) }),
            Err(error) => {
                let _ = local_sign::remove_certificates(Scope::User, std::slice::from_ref(&signed.thumbprint), &[]);
                Err(StepError { step: Step::Register, error }.into())
            }
        };
    }
    if let Some(manifest) = &options.loose_manifest {
        if system::developer_mode_enabled() {
            let package = deploy::register_sparse_manifest(manifest, dir).at(Step::Register)?;
            return Ok(Registered { package, thumbprint: None });
        }
        return Err(format!(
            "{} is unsigned and Developer Mode is off (a release's {PACKAGE_FILE_NAME} is signed on this PC)",
            manifest.display()
        ));
    }
    Err(format!("there is no {PACKAGE_FILE_NAME} next to {DLL_NAME}"))
}

/// What a removal took away.
#[derive(Debug, Default)]
struct Removed {
    packages: Vec<PackageInfo>,
    certificates: Vec<String>,
}

/// Removes the current user's `Lighter.ShellExtension` registrations, the certificates the user's
/// installs trusted, and the user's work folders.
fn remove_user_registration(package: Option<&Path>, install_dir: &Path) -> Result<Removed, ShellError> {
    let packages = if system::os_build() >= SPARSE_PACKAGE_BUILD {
        deploy::on_mta(|| -> Result<Vec<PackageInfo>, ShellError> {
            let manager = deploy::manager()?;
            let existing = deploy::find(&manager)?;
            deploy::remove_for_user(&manager, &existing)?;
            Ok(existing)
        })??
    } else {
        Vec::new()
    };
    let state = Registration::read(Scope::User);
    let certificates =
        local_sign::remove_certificates(Scope::User, &state.thumbprints(), &publishers(package, &packages))?;
    remove_work_folders(Scope::User, install_dir);
    Ok(Removed { packages, certificates })
}

/// Per-user `install` from the all-users installation: the machine provides the certificate,
/// the classic verbs and the links, so this only registers the provisioned package for the
/// current account. Under SYSTEM (Group Policy at boot) there is no account to register.
fn install_user_of_machine(
    options: &InstallOptions,
    dll: &Path,
    mut notes: Vec<String>,
) -> Result<InstallReport, ShellError> {
    let machine = Registration::read(Scope::Machine);
    let report = |surface, package, fallback, notes| InstallReport {
        surface,
        scope: Scope::Machine,
        package,
        certificate: None,
        fallback,
        notes,
    };
    if local_sign::is_local_system() {
        notes.push("each account gets Make Lighter when it signs in".to_owned());
        let surface =
            if machine.menu.as_deref() == Some(MENU_PACKAGE) { MenuSurface::TopLevel } else { MenuSurface::Legacy };
        return Ok(report(surface, None, machine.reason, notes));
    }
    let family = machine.family.clone().filter(|_| machine.menu.as_deref() == Some(MENU_PACKAGE));
    let Some(family) = family.filter(|_| wants_package(options) && system::os_build() >= SPARSE_PACKAGE_BUILD) else {
        // The machine's classic verbs serve every account; a per-user copy would only shadow them.
        deploy::on_mta(|| cleanup_user_of_machine(None))??;
        return Ok(report(MenuSurface::Legacy, None, machine.reason, notes));
    };
    let registered = deploy::on_mta(|| -> Result<PackageInfo, ShellError> {
        cleanup_user_of_machine(Some(&family))?;
        deploy::register_by_family(&deploy::manager()?, &family)
    })?;
    match registered {
        Ok(package) => {
            legacy::unregister_in(HKEY_CURRENT_USER, crate::LEGACY_VERB, crate::CLSID_BRACED)?;
            Registration::clear(Scope::User)?;
            system::notify_shell();
            Ok(report(MenuSurface::TopLevel, Some(package), None, notes))
        }
        Err(error) => {
            // This account cannot use the provisioned package; give it the classic verbs.
            let reason = StepError { step: Step::Register, error }.to_string();
            legacy::install(HKEY_CURRENT_USER, dll)?;
            Registration {
                menu: Some(MENU_CLASSIC.to_owned()),
                reason: Some(reason.clone()),
                ..Registration::default()
            }
            .write(Scope::User)?;
            Ok(InstallReport { scope: Scope::User, ..report(MenuSurface::Legacy, None, Some(reason), notes) })
        }
    }
}

/// Removes what an earlier per-user install of this account left (other packages, its
/// certificates, its verbs), keeping the provisioned package `keep`.
fn cleanup_user_of_machine(keep: Option<&str>) -> Result<(), ShellError> {
    let manager = deploy::manager()?;
    let others: Vec<PackageInfo> =
        deploy::find(&manager)?.into_iter().filter(|p| keep.is_none_or(|family| p.family_name != family)).collect();
    deploy::remove_for_user(&manager, &others)?;
    let state = Registration::read(Scope::User);
    local_sign::remove_certificates(Scope::User, &state.thumbprints(), &publishers(None, &others))?;
    if let Ok(root) = local_sign::work_root(Scope::User, Path::new("")) {
        let _ = fs::remove_dir_all(root);
    }
    legacy::unregister_in(HKEY_CURRENT_USER, crate::LEGACY_VERB, crate::CLSID_BRACED)?;
    Registration::clear(Scope::User)
}

// -------------------------------------------------------------------------------------------
// All users

fn install_machine(options: &InstallOptions, dll: &Path, mut notes: Vec<String>) -> Result<InstallReport, ShellError> {
    require_administrator("Registering Make Lighter")?;
    let dir = &options.install_dir;
    let exe = dir.join(CLI_EXECUTABLE);
    let mut inputs: Vec<&Path> = vec![dll, &exe];
    if let Some(package) = &options.package {
        inputs.push(package);
    }
    if let Some(who) = local_sign::writable_by_non_administrators(dir, &inputs)? {
        return Err(ShellError::Unavailable(format!(
            "refusing to register Make Lighter for every account: {who}, and every account's Explorer would load \
             {DLL_NAME} from there. Install Lighter for all users into Program Files, or run `lighter shell install` \
             without --all-users"
        )));
    }

    let mut fallback = None;
    if wants_package(options) && options.package.is_none() {
        fallback = Some(format!("there is no {PACKAGE_FILE_NAME} next to {DLL_NAME}"));
    } else if wants_package(options) {
        match deploy::on_mta(|| provision(options, &mut notes))? {
            Ok(provisioned) => {
                legacy::unregister_in(HKEY_LOCAL_MACHINE, crate::LEGACY_VERB, crate::CLSID_BRACED)?;
                Registration {
                    menu: Some(MENU_PACKAGE.to_owned()),
                    certificate: provisioned.thumbprint.clone(),
                    package: Some(provisioned.identity.full_name.clone()),
                    family: Some(provisioned.identity.family_name.clone()),
                    signed_copy: provisioned.signed_copy,
                    ..Registration::default()
                }
                .write(Scope::Machine)?;
                system::notify_shell();
                return Ok(InstallReport {
                    surface: MenuSurface::TopLevel,
                    scope: Scope::Machine,
                    package: provisioned.registered,
                    certificate: provisioned.thumbprint,
                    fallback: None,
                    notes,
                });
            }
            Err(error) => fallback = Some(error.to_string()),
        }
    }
    if fallback.is_some() {
        notes.push("Windows 11 shows Make Lighter under \"Show more options\" instead".to_owned());
    }
    legacy::install(HKEY_LOCAL_MACHINE, dll)?;
    Registration { menu: Some(MENU_CLASSIC.to_owned()), reason: fallback.clone(), ..Registration::default() }
        .write(Scope::Machine)?;
    Ok(InstallReport {
        surface: MenuSurface::Legacy,
        scope: Scope::Machine,
        package: None,
        certificate: None,
        fallback,
        notes,
    })
}

struct Provisioned {
    identity: PackageIdentity,
    thumbprint: Option<String>,
    signed_copy: Option<PathBuf>,
    /// The current administrator's own registration, when not running as SYSTEM.
    registered: Option<PackageInfo>,
}

/// Removes the previous all-users registration, then signs, stages and provisions the package
/// and registers it for the administrator running this. Runs on an MTA thread.
fn provision(options: &InstallOptions, notes: &mut Vec<String>) -> Result<Provisioned, StepError> {
    let dir = &options.install_dir;
    let source = options.package.as_deref().ok_or_else(|| StepError {
        step: Step::ReadPackage,
        error: ShellError::Unavailable(format!("no {PACKAGE_FILE_NAME} next to {DLL_NAME}")),
    })?;
    remove_machine_registration(Some(source), dir).at(Step::Unregister)?;
    let manager = deploy::manager().at(Step::Register)?;

    let identity = local_sign::read_package(source).at(Step::ReadPackage)?;
    let signed: Option<SignedPackage> = if identity.signed {
        None
    } else {
        let work_root = local_sign::work_root(Scope::Machine, dir).at(Step::WorkFolder)?;
        Some(local_sign::sign_copy(Scope::Machine, source, &work_root)?)
    };
    let package_path = signed.as_ref().map_or(source, |s| s.path.as_path());
    let identity = signed.as_ref().map_or(identity, |s| s.identity.clone());
    if let Err(error) = deploy::stage_and_provision(&manager, package_path, dir, &identity.family_name) {
        let _ = deploy::deprovision(&manager, &identity.family_name);
        let _ = deploy::remove_for_all_users(&manager, &identity.full_name);
        if let Some(signed) = &signed {
            let _ = local_sign::remove_certificates(Scope::Machine, std::slice::from_ref(&signed.thumbprint), &[]);
        }
        remove_work_folders(Scope::Machine, dir);
        return Err(StepError { step: Step::Register, error });
    }
    let registered = if local_sign::is_local_system() {
        None
    } else {
        match deploy::register_by_family(&manager, &identity.family_name) {
            Ok(package) => Some(package),
            Err(error) => {
                notes.push(format!("your account gets Make Lighter when it next signs in ({error})"));
                None
            }
        }
    };
    // The signed copy stays until uninstall, for accounts that sign in for the first time later.
    Ok(Provisioned {
        thumbprint: signed.as_ref().map(|s| s.thumbprint.clone()),
        signed_copy: signed.map(|s| s.path),
        identity,
        registered,
    })
}

/// Deprovisions and removes, for every account, the packages that point at `install_dir` or
/// that the machine record names; then removes the machine certificates and work folders.
fn remove_machine_registration(package: Option<&Path>, install_dir: &Path) -> Result<Removed, ShellError> {
    let state = Registration::read(Scope::Machine);
    let packages = if system::os_build() >= SPARSE_PACKAGE_BUILD {
        deploy::on_mta(|| remove_machine_packages(&state, install_dir))??
    } else {
        Vec::new()
    };
    let certificates =
        local_sign::remove_certificates(Scope::Machine, &state.thumbprints(), &publishers(package, &packages))?;
    remove_work_folders(Scope::Machine, install_dir);
    Ok(Removed { packages, certificates })
}

fn remove_machine_packages(state: &Registration, install_dir: &Path) -> Result<Vec<PackageInfo>, ShellError> {
    let manager = deploy::manager()?;
    let ours = |p: &PackageInfo| {
        p.external_location.as_deref().is_some_and(|location| same_dir(location, install_dir))
            || state.package.as_deref() == Some(p.full_name.as_str())
    };
    let mut removed: Vec<PackageInfo> = deploy::find_provisioned(&manager)?.into_iter().filter(ours).collect();
    let mut families: Vec<String> = removed.iter().map(|p| p.family_name.clone()).collect();
    families.extend(state.family.clone());
    families.sort();
    families.dedup();
    for family in &families {
        match deploy::deprovision(&manager, family) {
            Ok(()) => {}
            // Not provisioned (any more): nothing to undo.
            Err(e) if e.code() == Some(0x8007_0490) => {}
            Err(e) => return Err(e),
        }
    }
    for package in deploy::find_all_users(&manager)?.into_iter().filter(ours) {
        deploy::remove_for_all_users(&manager, &package.full_name)?;
        if !removed.iter().any(|p| p.full_name == package.full_name) {
            removed.push(package);
        }
    }
    Ok(removed)
}

// -------------------------------------------------------------------------------------------
// Uninstall

/// Inputs to [`uninstall`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallOptions {
    /// The installation being removed (the directory of `lighter.exe`).
    pub install_dir: PathBuf,
    pub scope: Scope,
}

impl UninstallOptions {
    pub fn new(install_dir: impl Into<PathBuf>) -> Self {
        UninstallOptions { install_dir: install_dir.into(), scope: Scope::User }
    }

    pub fn for_scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallReport {
    pub scope: Scope,
    pub removed_packages: Vec<PackageInfo>,
    pub removed_legacy: bool,
    /// Thumbprints of the certificates taken out of `TrustedPeople`.
    pub removed_certificates: Vec<String>,
    pub notes: Vec<String>,
}

impl fmt::Display for UninstallReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.removed_packages.is_empty() && !self.removed_legacy && self.removed_certificates.is_empty() {
            writeln!(f, "Make Lighter was not installed")?;
        } else if self.scope == Scope::Machine {
            writeln!(f, "Removed Make Lighter from the context menu of every account")?;
        } else {
            writeln!(f, "Removed Make Lighter from the context menu")?;
        }
        for thumbprint in &self.removed_certificates {
            writeln!(f, "  Removed certificate {thumbprint} from {}", self.scope.trust_store())?;
        }
        for note in &self.notes {
            writeln!(f, "  {note}")?;
        }
        Ok(())
    }
}

/// Removes the package (per user: unregisters it; all users: deprovisions it and removes it for
/// every account), the registry verbs and the certificates, then refreshes Explorer. Every part
/// is attempted even if one fails; the first error is returned. If Explorer still has the DLL
/// loaded, it is moved out of the install directory and deleted at the next reboot, so the
/// installer can remove the directory without restarting Explorer.
pub fn uninstall(options: &UninstallOptions) -> Result<UninstallReport, ShellError> {
    sweep_parked_dlls();
    let dir = &options.install_dir;
    let mut report = UninstallReport {
        scope: options.scope,
        removed_packages: Vec::new(),
        removed_legacy: false,
        removed_certificates: Vec::new(),
        notes: Vec::new(),
    };
    let package = Some(dir.join(PACKAGE_FILE_NAME)).filter(|p| p.is_file());
    let mut first_error = None;
    let mut keep = |result: Result<(), ShellError>| {
        if let Err(e) = result
            && first_error.is_none()
        {
            first_error = Some(e);
        }
    };
    let removed = match options.scope {
        Scope::Machine => {
            require_administrator("Removing Make Lighter")?;
            remove_machine_registration(package.as_deref(), dir)
        }
        Scope::User => remove_user_registration(package.as_deref(), dir),
    };
    match removed {
        Ok(removed) => {
            report.removed_packages = removed.packages;
            report.removed_certificates = removed.certificates;
        }
        Err(e) => keep(Err(e)),
    }
    let hive = root(options.scope);
    keep(legacy::unregister_in(hive, crate::LEGACY_VERB, crate::CLSID_BRACED).map(|removed| {
        report.removed_legacy = removed;
    }));
    keep(Registration::clear(options.scope));
    if options.scope == Scope::User && is_machine_install(dir) {
        system::notify_shell();
        let machine = LegacyMenuStatus::read_in(HKEY_LOCAL_MACHINE, crate::LEGACY_VERB, crate::CLSID_BRACED);
        if let Some(error) = first_error {
            return Err(error);
        }
        if machine.files || machine.directories {
            return Err(ShellError::Unavailable(
                "Make Lighter stays in the classic context menu: it was installed for every account. Run `lighter \
                 shell uninstall --all-users` from an elevated prompt, or uninstall Lighter in Settings > Apps"
                    .to_owned(),
            ));
        }
        // The DLL belongs to the all-users installation, which stays.
        return Ok(report);
    }
    system::notify_shell();
    if let Some(note) = release_loaded_dll(dir, options.scope) {
        report.notes.push(note);
    }
    first_error.map_or(Ok(report), Err)
}

// -------------------------------------------------------------------------------------------
// A DLL Explorer still has loaded

/// Whether `path` is mapped as an image somewhere (Explorer, a COM surrogate): such a file can
/// be renamed but not written or deleted.
fn is_loaded(path: &Path) -> bool {
    match fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => false,
        // ERROR_SHARING_VIOLATION
        Err(e) => e.raw_os_error() == Some(32),
    }
}

/// When Explorer (or the COM surrogate) still has the shell DLL loaded after unregistering, moves
/// the loaded file out of the install directory, puts an unloaded copy back in its place (which
/// the installer, or the user, can delete), and schedules the moved file for deletion at the
/// next reboot. Explorer is never restarted. Returns a note when it did something.
fn release_loaded_dll(dir: &Path, scope: Scope) -> Option<String> {
    let dll = dir.join(DLL_NAME);
    if !dll.is_file() || !is_loaded(&dll) {
        return None;
    }
    let name = format!("{PARKED_PREFIX}{:032x}.dll", windows_core::GUID::new().map_or(0, |g| g.to_u128()));
    // %TEMP% is on the system drive like both default install folders; otherwise the file stays
    // beside the DLL until the reboot.
    let parked = [std::env::temp_dir().join(&name), dir.join(&name)]
        .into_iter()
        .find(|target| move_file(&dll, Some(target), Default::default()).is_ok())?;
    if let Err(e) = fs::copy(&parked, &dll) {
        let _ = move_file(&parked, Some(&dll), Default::default());
        return Some(format!("{IN_USE} and could not be replaced ({e})"));
    }
    let scheduled = move_file(&parked, None, MOVEFILE_DELAY_UNTIL_REBOOT).is_ok();
    Some(match (scheduled, scope) {
        (true, _) => format!("{IN_USE}; that copy is deleted at the next restart"),
        (false, Scope::User) => format!(
            "{IN_USE}; that copy was moved to {} and is deleted by the next `lighter shell` command or by Windows' \
             temporary file cleanup",
            parked.display()
        ),
        (false, Scope::Machine) => format!("{IN_USE}; that copy was moved to {}", parked.display()),
    })
}

fn move_file(
    from: &Path,
    to: Option<&Path>,
    flags: windows::Win32::Storage::FileSystem::MOVE_FILE_FLAGS,
) -> windows_core::Result<()> {
    let from = wide_os(from.as_os_str());
    let to = to.map(|t| wide_os(t.as_os_str()));
    // SAFETY: NUL-terminated paths; a null target with DELAY_UNTIL_REBOOT schedules a deletion.
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), to.as_ref().map_or(PCWSTR::null(), |t| PCWSTR(t.as_ptr())), flags) }
}

/// Deletes DLLs parked by an earlier uninstall once nothing has them loaded any more.
fn sweep_parked_dlls() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(PARKED_PREFIX) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// -------------------------------------------------------------------------------------------
// The all-users log

/// `shell.log` is renamed to `shell.log.old` beyond this size.
const LOG_LIMIT: u64 = 256 * 1024;

/// Appends `line`, prefixed with the UTC time, to `%ProgramData%\Lighter\logs\shell.log`, the
/// log of all-users runs. The folders are created so that only SYSTEM and
/// administrators can change them; one a standard user created first is not written to.
pub fn append_machine_log(line: &str) -> Result<PathBuf, ShellError> {
    require_administrator("Writing the shell log")?;
    // SAFETY: the returned string is owned by us and freed by CoTaskString.
    let data = unsafe {
        windows::Win32::UI::Shell::SHGetKnownFolderPath(
            &windows::Win32::UI::Shell::FOLDERID_ProgramData,
            windows::Win32::UI::Shell::KF_FLAG_DEFAULT,
            None,
        )
    }
    .map_err(|e| ShellError::os("finding %ProgramData%", &e))?;
    // SAFETY: SHGetKnownFolderPath returns a CoTaskMemAlloc'd string.
    let data = unsafe { super::wide::CoTaskString::new(data) }.to_path();
    let logs = data.join("Lighter").join("logs");
    local_sign::administrator_only_dir(&data.join("Lighter"))?;
    local_sign::administrator_only_dir(&logs)?;
    let path = logs.join("shell.log");
    let io = |e| ShellError::io(format!("writing {}", path.display()), e);
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        fs::rename(&path, logs.join("shell.log.old")).map_err(io)?;
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path).map_err(io)?;
    std::io::Write::write_all(&mut file, format!("{} {line}\n", utc_now()).as_bytes()).map_err(io)?;
    Ok(path)
}

/// `2026-12-12T09:30:00Z`.
fn utc_now() -> String {
    // SAFETY: no preconditions.
    let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTime() };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

// -------------------------------------------------------------------------------------------
// Status

/// Everything `lighter shell status` reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellStatus {
    pub os_build: u32,
    pub developer_mode: bool,
    /// The current user's registration of the sparse package.
    pub package: Option<PackageInfo>,
    /// Per-user classic verbs.
    pub legacy: LegacyMenuStatus,
    /// All-users classic verbs.
    pub machine_legacy: LegacyMenuStatus,
    pub surface: MenuSurface,
    /// The all-users installation, if Lighter is installed for every account.
    pub machine_install: Option<PathBuf>,
    pub user: Registration,
    pub machine: Registration,
    /// Certificates `shell install` trusted, in `CurrentUser\TrustedPeople` and
    /// `LocalMachine\TrustedPeople`.
    pub certificates: Vec<TrustedCertificate>,
    /// The config the DLL reads and the settings it currently yields.
    pub config: Option<PathBuf>,
    pub settings: ShellSettings,
}

pub fn status() -> Result<ShellStatus, ShellError> {
    let package = deploy::find_sparse_package()?;
    let legacy = LegacyMenuStatus::read(crate::LEGACY_VERB, crate::CLSID_BRACED);
    let machine_legacy = LegacyMenuStatus::read_in(HKEY_LOCAL_MACHINE, crate::LEGACY_VERB, crate::CLSID_BRACED);
    let classic = legacy.files || legacy.directories || machine_legacy.files || machine_legacy.directories;
    let surface = match (&package, classic) {
        (Some(_), true) => MenuSurface::Duplicated,
        (Some(_), false) => MenuSurface::TopLevel,
        (None, true) => MenuSurface::Legacy,
        (None, false) => MenuSurface::NotInstalled,
    };
    let (user, machine) = (Registration::read(Scope::User), Registration::read(Scope::Machine));
    let mut certificates = local_sign::trusted_certificates(Scope::User, &user.thumbprints()).unwrap_or_default();
    certificates.extend(local_sign::trusted_certificates(Scope::Machine, &machine.thumbprints()).unwrap_or_default());
    Ok(ShellStatus {
        os_build: system::os_build(),
        developer_mode: system::developer_mode_enabled(),
        package,
        legacy,
        machine_legacy,
        surface,
        machine_install: machine_install_dir(),
        user,
        machine,
        certificates,
        config: settings_file::global_config_path(),
        settings: settings_file::load(Profile::Installed),
    })
}

fn display_path(path: Option<&Path>) -> String {
    path.map_or_else(|| "unknown".to_owned(), |p| p.display().to_string())
}

fn verbs(status: &LegacyMenuStatus) -> &'static str {
    match (status.files, status.directories) {
        (true, true) => "files and folders",
        (true, false) => "files only",
        (false, true) => "folders only",
        (false, false) => "not registered",
    }
}

impl fmt::Display for ShellStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Menu      {}", self.surface)?;
        if let Some(dir) = &self.machine_install {
            writeln!(f, "Install   every account \u{2192} {}", dir.display())?;
        }
        match &self.package {
            Some(p) => writeln!(
                f,
                "Package   {} {}{} \u{2192} {}",
                p.family_name,
                p.version,
                if p.development_mode { " (development)" } else { "" },
                display_path(p.external_location.as_deref())
            )?,
            None => writeln!(f, "Package   not registered")?,
        }
        if let Some(full_name) =
            self.machine.package.as_deref().filter(|_| self.machine.menu.as_deref() == Some(MENU_PACKAGE))
        {
            writeln!(f, "Provision {full_name} for every account")?;
        }
        for registration in [&self.user, &self.machine] {
            if let Some(reason) = &registration.reason {
                writeln!(f, "Fallback  classic menu because {reason}")?;
            }
        }
        writeln!(f, "Classic   {}", verbs(&self.legacy))?;
        if self.machine_legacy.files || self.machine_legacy.directories {
            writeln!(f, "Classic   {} for every account", verbs(&self.machine_legacy))?;
        }
        for server in [&self.legacy.com_server, &self.machine_legacy.com_server].into_iter().flatten() {
            writeln!(f, "Handler   {}", server.display())?;
        }
        for certificate in &self.certificates {
            writeln!(
                f,
                "Cert      {} {} in {} ({MARKER})",
                certificate.thumbprint, certificate.subject, certificate.store
            )?;
        }
        writeln!(
            f,
            "Click     {} \u{00B7} submenu {}",
            match self.settings.mode {
                crate::ShellMode::Instant => "Background",
                crate::ShellMode::Aggressive => "Aggressive",
                crate::ShellMode::Slab => "App",
            },
            if self.settings.submenu { "on" } else { "off" }
        )?;
        writeln!(f, "Config    {}", display_path(self.config.as_deref()))?;
        write!(
            f,
            "Windows   build {}{}",
            self.os_build,
            if self.developer_mode { " \u{00B7} Developer Mode" } else { "" }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_compare_like_windows() {
        assert!(same_dir(Path::new(r"C:\Program Files\Lighter\"), Path::new(r"c:\program files\lighter")));
        assert!(!same_dir(Path::new(r"C:\Program Files\Lighter"), Path::new(r"C:\Program Files\Lighter2")));
    }

    #[test]
    fn fallback_reason_is_on_the_first_line() {
        let report = InstallReport {
            surface: MenuSurface::Legacy,
            scope: Scope::User,
            package: None,
            certificate: None,
            fallback: Some("signing the package failed: denied".to_owned()),
            notes: vec!["note".to_owned()],
        };
        let text = report.to_string();
        assert_eq!(
            text.lines().next(),
            Some(
                "Make Lighter is in the classic context menu, because the top-level menu could not be set up: signing the package failed: denied"
            )
        );
        let machine = InstallReport { surface: MenuSurface::TopLevel, scope: Scope::Machine, fallback: None, ..report };
        assert_eq!(
            machine.to_string().lines().next(),
            Some("Make Lighter is in the top-level context menu for every account")
        );
    }

    #[test]
    fn a_loaded_dll_is_moved_out_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let built = std::env::current_exe().unwrap();
        let dll = dir.path().join(DLL_NAME);
        // Any PE image works; map this test executable's bytes as the "DLL".
        fs::copy(&built, &dll).unwrap();
        let wide = wide_os(dll.as_os_str());
        // SAFETY: maps the copy as an image resource only (no code runs), as Explorer maps the DLL.
        let module = unsafe {
            windows::Win32::System::LibraryLoader::LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                windows::Win32::System::LibraryLoader::LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            )
        }
        .unwrap();
        assert!(is_loaded(&dll), "a mapped image cannot be opened for writing");
        let note = release_loaded_dll(dir.path(), Scope::User).expect("the loaded DLL is released");
        assert!(note.starts_with(IN_USE), "{note}");
        assert!(!is_loaded(&dll), "the file in the install directory is a fresh, unmapped copy");
        fs::remove_file(&dll).unwrap();
        // SAFETY: releases the mapping made above.
        unsafe { windows::Win32::Foundation::FreeLibrary(module) }.unwrap();
        sweep_parked_dlls();
        let parked: Vec<_> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(PARKED_PREFIX))
            .collect();
        assert!(parked.is_empty(), "the sweep deletes parked copies nobody has loaded: {parked:?}");
        assert!(release_loaded_dll(dir.path(), Scope::User).is_none(), "nothing to do without a DLL");
    }
}
