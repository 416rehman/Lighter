//! Registering the sparse package with `Windows.Management.Deployment.PackageManager`: for the
//! current user (`AddPackageByUriAsync`, `RegisterPackageByFamilyNameAsync`), and for every
//! account (`StagePackageByUriAsync` + `ProvisionPackageForAllUsersAsync`, administrators only).

use std::path::{Path, PathBuf};

use windows::ApplicationModel::Package;
use windows::Foundation::Uri;
use windows::Management::Deployment::{
    AddPackageOptions, DeploymentOptions, DeploymentResult, PackageManager, PackageTypes, PackageVolume,
    RegisterPackageOptions, RemovalOptions, StagePackageOptions,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows_collections::IIterable;
use windows_core::{HRESULT, HSTRING};

use super::error::{Context, ShellError};
use super::system::{self, SPARSE_PACKAGE_BUILD};
use crate::manifest::{PACKAGE_NAME, PackageVersion};
use crate::package::file_uri;

/// A registered `Lighter.ShellExtension` package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInfo {
    pub full_name: String,
    pub family_name: String,
    pub version: PackageVersion,
    pub publisher: String,
    /// The install directory the package points at.
    pub external_location: Option<PathBuf>,
    /// Registered from a loose manifest in Developer Mode rather than a signed package.
    pub development_mode: bool,
}

/// Runs WinRT calls on a fresh multithreaded-apartment thread: blocking on an async deployment
/// operation is not allowed on an STA, and the caller's apartment is unknown.
pub(crate) fn on_mta<T: Send>(work: impl FnOnce() -> T + Send) -> Result<T, ShellError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: initializes COM for this new thread only; balanced below on success.
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                let result = work();
                if initialized {
                    // SAFETY: balances the successful CoInitializeEx above on the same thread.
                    unsafe { CoUninitialize() };
                }
                result
            })
            .join()
            .map_err(|_| ShellError::Unavailable("the package deployment thread panicked".to_owned()))
    })
}

fn require_sparse_support() -> Result<(), ShellError> {
    let build = system::os_build();
    if build < SPARSE_PACKAGE_BUILD {
        return Err(ShellError::Unavailable(format!(
            "Windows build {build} cannot register packages with an external location (needs {SPARSE_PACKAGE_BUILD} or later)"
        )));
    }
    Ok(())
}

fn describe(package: &Package) -> windows_core::Result<PackageInfo> {
    let id = package.Id()?;
    let v = id.Version()?;
    Ok(PackageInfo {
        full_name: id.FullName()?.to_string(),
        family_name: id.FamilyName()?.to_string(),
        version: PackageVersion([v.Major, v.Minor, v.Build, v.Revision]),
        publisher: id.Publisher()?.to_string(),
        external_location: package
            .EffectiveExternalPath()
            .ok()
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(p.to_os_string())),
        development_mode: package.IsDevelopmentMode().unwrap_or(false),
    })
}

fn ours(packages: impl IntoIterator<Item = Package>) -> Result<Vec<PackageInfo>, ShellError> {
    let mut found = Vec::new();
    for package in packages {
        let is_ours = package.Id().and_then(|id| id.Name()).is_ok_and(|name| name == PACKAGE_NAME);
        if is_ours {
            found.push(describe(&package).context(|| format!("reading the {PACKAGE_NAME} package"))?);
        }
    }
    Ok(found)
}

pub(crate) fn manager() -> Result<PackageManager, ShellError> {
    PackageManager::new().context(|| "creating PackageManager".to_owned())
}

/// The current user's `Lighter.ShellExtension` packages.
pub(crate) fn find(manager: &PackageManager) -> Result<Vec<PackageInfo>, ShellError> {
    let packages = manager
        .FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), PackageTypes::Main)
        .context(|| "listing the current user's packages".to_owned())?;
    ours(packages)
}

/// Every account's `Lighter.ShellExtension` packages (administrators only).
pub(crate) fn find_all_users(manager: &PackageManager) -> Result<Vec<PackageInfo>, ShellError> {
    let packages = manager
        .FindPackagesWithPackageTypes(PackageTypes::Main)
        .context(|| "listing the packages of every account".to_owned())?;
    let mut found = ours(packages)?;
    found.dedup_by(|a, b| a.full_name == b.full_name);
    Ok(found)
}

/// The provisioned `Lighter.ShellExtension` packages (administrators only).
pub(crate) fn find_provisioned(manager: &PackageManager) -> Result<Vec<PackageInfo>, ShellError> {
    let packages = manager.FindProvisionedPackages().context(|| "listing the provisioned packages".to_owned())?;
    ours(packages)
}

/// The registered sparse package for the current user, if any.
pub(crate) fn find_sparse_package() -> Result<Option<PackageInfo>, ShellError> {
    if system::os_build() < SPARSE_PACKAGE_BUILD {
        return Ok(None);
    }
    on_mta(|| Ok(find(&manager()?)?.into_iter().next()))?
}

type Operation =
    windows_future::IAsyncOperationWithProgress<DeploymentResult, windows::Management::Deployment::DeploymentProgress>;

/// Turns a finished deployment operation into a result with an actionable message.
fn outcome(action: &'static str, operation: windows_core::Result<Operation>) -> Result<(), ShellError> {
    let operation = operation.map_err(|e| deployment_error(action, e.code(), e.message()))?;
    let joined = operation.join();
    let result = match joined {
        Ok(result) => result,
        // A failed operation still carries its DeploymentResult with the detailed text.
        Err(e) => match operation.GetResults() {
            Ok(result) => result,
            Err(_) => return Err(deployment_error(action, e.code(), e.message())),
        },
    };
    let code = result.ExtendedErrorCode().unwrap_or(HRESULT(0));
    if code.is_err() {
        let text = result.ErrorText().map(|t| t.to_string()).unwrap_or_default();
        return Err(deployment_error(action, code, text));
    }
    Ok(())
}

/// The specific cause a deployment error text starts with (`error 0x800B0109: ...`), which is
/// more telling than the operation's generic code (often 0x87EA0003 or 0x80073CF0).
fn cause_in(text: &str) -> Option<u32> {
    let hex = text.trim_start().strip_prefix("error 0x")?.get(..8)?;
    u32::from_str_radix(hex, 16).ok()
}

fn deployment_error(action: &'static str, code: HRESULT, message: String) -> ShellError {
    let code = cause_in(&message).unwrap_or(code.0 as u32);
    let hint = match code {
        0x800B_0109 => {
            "Windows accepts a self-signed package only when its certificate is in \
             Cert:\\LocalMachine\\TrustedPeople, which only administrators can change; a per-user installation \
             keeps the classic menu, an all-users installation gets the top-level menu."
        }
        0x800B_0100 | 0x8008_0207 => {
            "The package is not signed. Sign it, or register the loose manifest with Developer Mode on."
        }
        0x8007_0005 => {
            "Access was denied. Registering for the current user needs no elevation; registering for every account \
             needs an elevated prompt."
        }
        0x8007_0002 | 0x8007_0003 => "The package or external location path does not exist.",
        0x8007_0490 => "Windows did not find a registered package to change.",
        0x8008_0204 | 0x8007_0057 => "The package manifest is invalid; rebuild it with lighter-sparse-manifest.",
        0x8007_3CF0 => "The package could not be opened; it may be corrupt or not an .msix file.",
        0x8007_3CF3 => "A dependency or conflicting package blocked the update; run `lighter shell uninstall` first.",
        0x8007_3CF6 => "The manifest was rejected; check that the publisher matches the signing certificate subject.",
        0x8007_3CFB => "The same version is registered with different contents; uninstall it first.",
        0x8007_3CF9 => {
            "Windows refused the package. If this version is already registered from other files, run `lighter shell \
             uninstall` first; otherwise see Event Viewer → Applications and Services Logs → Microsoft → Windows → \
             AppxDeployment-Server."
        }
        0x8007_3CFF => "Sideloading is disabled by policy on this PC.",
        0x8007_3D02 => "Files of the package are in use; close Explorer windows that show the Lighter menu and retry.",
        0x8007_3D06 => "A newer version of the package is already registered; uninstall it first to go back.",
        0x8007_3D11 => "The limit of developer-registered packages is reached; remove one with Remove-AppxPackage.",
        0x8007_3D1F => "The external location is on a mapped network drive; install Lighter to a local folder.",
        _ => "See Event Viewer → Applications and Services Logs → Microsoft → Windows → AppxDeployment-Server.",
    };
    let message = message.trim();
    ShellError::Deployment {
        action,
        code,
        message: if message.is_empty() { "no details".to_owned() } else { message.to_owned() },
        hint: hint.to_owned(),
    }
}

fn uri(path: &Path) -> Result<Uri, ShellError> {
    let text = file_uri(&path.to_string_lossy());
    Uri::CreateUri(&HSTRING::from(text.as_str())).context(|| format!("building the URI {text}"))
}

pub(crate) fn checked_paths(package: &Path, external_location: &Path) -> Result<(), ShellError> {
    for (what, path) in [("package", package), ("external location", external_location)] {
        if !path.is_absolute() {
            return Err(ShellError::Unavailable(format!("the {what} path {} must be absolute", path.display())));
        }
        if !path.exists() {
            return Err(ShellError::Unavailable(format!("the {what} {} does not exist", path.display())));
        }
    }
    if !external_location.join(crate::manifest::DLL_NAME).is_file() {
        return Err(ShellError::Unavailable(format!(
            "{} has no {}; the external location must be the install directory",
            external_location.display(),
            crate::manifest::DLL_NAME
        )));
    }
    Ok(())
}

/// Removes the current user's registrations of `packages`.
pub(crate) fn remove_for_user(manager: &PackageManager, packages: &[PackageInfo]) -> Result<(), ShellError> {
    for package in packages {
        outcome(
            "removing the Lighter shell package",
            manager.RemovePackageWithOptionsAsync(&HSTRING::from(package.full_name.as_str()), RemovalOptions::None),
        )?;
    }
    Ok(())
}

/// Removes every registered `Lighter.ShellExtension` for the current user (older versions,
/// other external locations) so a new registration starts clean.
fn remove_all(manager: &PackageManager) -> Result<Vec<PackageInfo>, ShellError> {
    let existing = find(manager)?;
    remove_for_user(manager, &existing)?;
    Ok(existing)
}

fn registered(manager: &PackageManager) -> Result<PackageInfo, ShellError> {
    find(manager)?.into_iter().next().ok_or_else(|| {
        ShellError::Unavailable(format!("Windows reported success but no {PACKAGE_NAME} package is registered"))
    })
}

/// Registers the signed package for the current user, external location = the install
/// directory. The caller has removed earlier registrations.
pub(crate) fn add_for_user(
    manager: &PackageManager,
    package: &Path,
    external_location: &Path,
) -> Result<PackageInfo, ShellError> {
    checked_paths(package, external_location)?;
    let options = AddPackageOptions::new().context(|| "creating AddPackageOptions".to_owned())?;
    options.SetExternalLocationUri(&uri(external_location)?).context(|| "setting the external location".to_owned())?;
    outcome("registering the Lighter shell package", manager.AddPackageByUriAsync(&uri(package)?, &options))?;
    registered(manager)
}

/// Registers a signed sparse package (`.msix`) whose content lives in `external_location`
/// (the install directory holding `lighter_shell_ext.dll` and `lighter.exe`). Replaces any
/// registered version. The certificate must be trusted on this PC.
pub fn register_sparse_package(package: &Path, external_location: &Path) -> Result<PackageInfo, ShellError> {
    require_sparse_support()?;
    checked_paths(package, external_location)?;
    on_mta(move || {
        let manager = manager()?;
        remove_all(&manager)?;
        add_for_user(&manager, package, external_location)
    })?
}

/// Registers an unsigned loose `AppxManifest.xml` with `external_location`. Windows allows this
/// only in Developer Mode; it is the development path when no trusted certificate exists.
pub fn register_sparse_manifest(manifest: &Path, external_location: &Path) -> Result<PackageInfo, ShellError> {
    require_sparse_support()?;
    if !system::developer_mode_enabled() {
        return Err(ShellError::Unavailable(
            "registering an unsigned package manifest needs Developer Mode (Settings → System → For developers); \
             otherwise install the signed Lighter.ShellExtension.msix"
                .to_owned(),
        ));
    }
    checked_paths(manifest, external_location)?;
    on_mta(move || {
        let (manifest_uri, location_uri) = (uri(manifest)?, uri(external_location)?);
        let manager = manager()?;
        remove_all(&manager)?;
        let options = RegisterPackageOptions::new().context(|| "creating RegisterPackageOptions".to_owned())?;
        options.SetExternalLocationUri(&location_uri).context(|| "setting the external location".to_owned())?;
        options.SetDeveloperMode(true).context(|| "enabling development registration".to_owned())?;
        outcome("registering the Lighter shell manifest", manager.RegisterPackageByUriAsync(&manifest_uri, &options))?;
        registered(&manager)
    })?
}

/// Unregisters every `Lighter.ShellExtension` package of the current user. Returns what was
/// removed (empty when nothing was registered).
pub fn unregister_sparse_package() -> Result<Vec<PackageInfo>, ShellError> {
    if system::os_build() < SPARSE_PACKAGE_BUILD {
        return Ok(Vec::new());
    }
    on_mta(|| remove_all(&manager()?))?
}

/// Stages the signed package for the machine with its external location, then provisions it,
/// so every account (existing ones at their next sign-in, new ones at their first) gets it.
pub(crate) fn stage_and_provision(
    manager: &PackageManager,
    package: &Path,
    external_location: &Path,
    family_name: &str,
) -> Result<(), ShellError> {
    checked_paths(package, external_location)?;
    let options = StagePackageOptions::new().context(|| "creating StagePackageOptions".to_owned())?;
    options.SetExternalLocationUri(&uri(external_location)?).context(|| "setting the external location".to_owned())?;
    outcome("staging the Lighter shell package", manager.StagePackageByUriAsync(&uri(package)?, &options))?;
    outcome(
        "provisioning the Lighter shell package for all users",
        manager.ProvisionPackageForAllUsersAsync(&HSTRING::from(family_name)),
    )
}

/// Registers an already staged or provisioned package for the current user.
pub(crate) fn register_by_family(manager: &PackageManager, family_name: &str) -> Result<PackageInfo, ShellError> {
    outcome(
        "registering the Lighter shell package for this account",
        manager.RegisterPackageByFamilyNameAndOptionalPackagesAsync(
            &HSTRING::from(family_name),
            None::<&IIterable<HSTRING>>,
            DeploymentOptions::None,
            None::<&PackageVolume>,
            None::<&IIterable<HSTRING>>,
        ),
    )?;
    find(manager)?.into_iter().find(|p| p.family_name == family_name).ok_or_else(|| {
        ShellError::Unavailable(format!(
            "Windows reported success but {family_name} is not registered for this account"
        ))
    })
}

/// Stops provisioning `family_name` for new accounts.
pub(crate) fn deprovision(manager: &PackageManager, family_name: &str) -> Result<(), ShellError> {
    outcome(
        "deprovisioning the Lighter shell package",
        manager.DeprovisionPackageForAllUsersAsync(&HSTRING::from(family_name)),
    )
}

/// Removes `full_name` for every account that has it.
pub(crate) fn remove_for_all_users(manager: &PackageManager, full_name: &str) -> Result<(), ShellError> {
    outcome(
        "removing the Lighter shell package for all users",
        manager.RemovePackageWithOptionsAsync(&HSTRING::from(full_name), RemovalOptions::RemoveForAllUsers),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_specific_cause_wins() {
        assert_eq!(cause_in("error 0x800B0109: The root certificate ... must be trusted."), Some(0x800B_0109));
        assert_eq!(cause_in("Deployment failed"), None);
        assert_eq!(cause_in("error 0x12: short"), None);
        let error =
            deployment_error("registering", HRESULT(0x87EA_0003_u32 as i32), "error 0x800B0109: untrusted".into());
        assert_eq!(error.code(), Some(0x800B_0109));
        assert!(error.to_string().contains("LocalMachine\\TrustedPeople"), "{error}");
    }
}
