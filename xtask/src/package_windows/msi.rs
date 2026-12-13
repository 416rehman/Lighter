//! `Lighter-<ver>-<arch>.msi` and `Lighter-<ver>-<arch>-machine.mst`: WiX compiles `packaging/windows/wix/Lighter.wxs` with the generated `Files.wxs`,
//! ICE validation runs on the result, and the transform is the difference to a copy whose
//! Property table the Windows Installer itself edited.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::payload::Payload;
use super::{icon, powershell, rtf};
use crate::lock::Tool;
use crate::package::{Arch, MSI_UPGRADE_CODE, Repository, Version};
use crate::tools::Wix;
use crate::ui;
use crate::workspace::{Workspace, describe};

/// The authoring, relative to the workspace root.
pub const WXS: &str = "packaging/windows/wix/Lighter.wxs";

/// ICE105 reads every custom action without impersonation as a per-machine action in a per-user
/// package. Lighter's two are `ShellInstallMachine` and `ShellUninstallMachine`, which run only
/// with `ALLUSERS=1` (type 3137: DLL in the Binary table, deferred, no impersonation, return
/// ignored). Every other ICE message fails the build.
const ICE105_MACHINE_ACTIONS: &str = "ICE105: 3137 contains msidbCustomActionTypeNoImpersonate";
const MACHINE_ACTIONS: usize = 2;

pub struct Inputs<'a> {
    pub workspace: &'a Workspace,
    pub wix: &'a Wix,
    pub payload: &'a Payload,
    pub arch: Arch,
    pub version: &'a Version,
    pub repository: &'a Repository,
    /// The bundled programs of this architecture, for the license page.
    pub tools: &'a [&'a Tool],
    /// Empty scratch space for this architecture.
    pub work: &'a Path,
}

/// Builds and validates the MSI in `inputs.work`; returns its path.
pub fn build(inputs: &Inputs<'_>) -> Result<PathBuf> {
    let work = inputs.work;
    let files = work.join("Files.wxs");
    std::fs::write(&files, inputs.payload.files_wxs()?)?;

    let read = |name: &str| {
        let path = inputs.payload.path(name);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    let (mit, apache) = (read("LICENSE-MIT")?, read("LICENSE-APACHE")?);
    let version = inputs.version.to_string();
    let assets = crate::notices::source_asset_names(&version);
    let license = work.join("LICENSE.rtf");
    let page = rtf::LicensePage {
        version: &version,
        mit: &mit,
        apache: &apache,
        tools: inputs.tools,
        release_url: &inputs.repository.release_url(inputs.version),
        source_assets: &assets,
    };
    std::fs::write(&license, page.rtf())?;
    let icon = work.join("lighter.ico");
    std::fs::write(&icon, icon::extract(&inputs.payload.path("lighter-app.exe"))?)?;

    let msi = work.join(format!("Lighter-{version}-{}.msi", inputs.arch.windows()));
    let pdb = msi.with_extension("wixpdb");
    let mut wix = Command::new(&inputs.wix.exe);
    wix.args(["build", "-arch", inputs.arch.windows(), "-wx"]);
    for extension in &inputs.wix.extensions {
        wix.arg("-ext").arg(extension);
    }
    wix.arg("-d").arg(format!("ProductVersion={}", inputs.version.msi()?));
    wix.arg("-d").arg(format!("License={}", license.display()));
    wix.arg("-d").arg(format!("Icon={}", icon.display()));
    wix.arg("-d").arg(format!("AboutUrl={}", inputs.repository.url()));
    wix.arg("-d").arg(format!("HelpUrl={}", inputs.repository.issues_url()));
    wix.arg("-intermediatefolder").arg(work.join("obj"));
    wix.arg("-pdb").arg(&pdb);
    wix.arg("-out").arg(&msi);
    wix.arg(inputs.workspace.root.join(WXS)).arg(&files);
    ui::status("Building", format!("{} with WiX {}", ui::path(&msi), inputs.wix.version));
    let (ok, text) = capture(&mut wix)?;
    ensure!(ok, "{} failed:\n{}", describe(&wix), text.trim());

    validate(inputs.wix, &msi, &pdb, work)?;
    Ok(msi)
}

/// Internal consistency evaluators (ICE) over the built package.
fn validate(wix: &Wix, msi: &Path, pdb: &Path, work: &Path) -> Result<()> {
    let mut command = Command::new(&wix.exe);
    command.args(["msi", "validate", "-intermediateFolder"]).arg(work.join("ice")).arg("-pdb").arg(pdb).arg(msi);
    let (ok, text) = capture(&mut command)?;
    let findings = ice_findings(&text);
    let (expected, other): (Vec<&str>, Vec<&str>) =
        findings.iter().map(String::as_str).partition(|f| f.contains(ICE105_MACHINE_ACTIONS));
    if !other.is_empty() || expected.len() > MACHINE_ACTIONS {
        bail!("ICE validation of {} failed:\n  {}", msi.display(), findings.join("\n  "));
    }
    ensure!(ok || !expected.is_empty(), "{} failed:\n{}", describe(&command), text.trim());
    ui::status(
        "Validated",
        format!(
            "{}: ICE clean{}",
            msi.file_name().unwrap_or_default().to_string_lossy(),
            if expected.is_empty() {
                String::new()
            } else {
                format!(" (ICE105 on the {} all-users custom actions, which run only with ALLUSERS=1)", expected.len())
            }
        ),
    );
    Ok(())
}

/// The error and warning lines of `wix msi validate`, without the source-file prefix.
fn ice_findings(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|l| l.contains(": error ") || l.contains(": warning "))
        .map(|l| l.split_once(" : ").map_or(l, |(_, rest)| rest).trim().to_owned())
        .collect()
}

/// `Lighter-<ver>-<arch>-machine.mst`: `ALLUSERS=1`, no `MSIINSTALLPERUSER`, and
/// `LIGHTER_CHANNEL=gpo`, as the difference between `msi` and a copy the Windows Installer
/// edited (what `MsiTran.exe -g` does), checked by applying it to another copy.
pub fn machine_transform(msi: &Path, mst: &Path, work: &Path) -> Result<()> {
    let edited = work.join("machine.msi");
    let check = work.join("transformed.msi");
    let script = r#"
$ErrorActionPreference = 'Stop'
$installer = New-Object -ComObject WindowsInstaller.Installer
function Invoke-Sql($db, $sql) { $view = $db.OpenView($sql); [void]$view.Execute(); [void]$view.Close() }
function Get-Property($db, $name) {
    $view = $db.OpenView("SELECT ``Value`` FROM ``Property`` WHERE ``Property`` = '$name'")
    # COM returns nulls for Execute and Close. Emit only the property value.
    [void]$view.Execute(); $record = $view.Fetch(); [void]$view.Close()
    if ($null -eq $record) { '<absent>' } else { $record.StringData(1) }
}
Copy-Item -LiteralPath $env:LIGHTER_MSI -Destination $env:LIGHTER_EDITED -Force
$edited = $installer.OpenDatabase($env:LIGHTER_EDITED, 1)
Invoke-Sql $edited "UPDATE ``Property`` SET ``Value`` = '1' WHERE ``Property`` = 'ALLUSERS'"
Invoke-Sql $edited "DELETE FROM ``Property`` WHERE ``Property`` = 'MSIINSTALLPERUSER'"
Invoke-Sql $edited "UPDATE ``Property`` SET ``Value`` = 'gpo' WHERE ``Property`` = 'LIGHTER_CHANNEL'"
$edited.Commit()
$reference = $installer.OpenDatabase($env:LIGHTER_MSI, 0)
if (-not $edited.GenerateTransform($reference, $env:LIGHTER_MST)) { throw 'the copy does not differ from the package' }
# No error suppression; valid only for packages with this UpgradeCode (MSITRANSFORM_VALIDATE_UPGRADECODE).
$edited.CreateTransformSummaryInfo($reference, $env:LIGHTER_MST, 0, 0x800)
$edited = $null; $reference = $null
Copy-Item -LiteralPath $env:LIGHTER_MSI -Destination $env:LIGHTER_CHECK -Force
$check = $installer.OpenDatabase($env:LIGHTER_CHECK, 1)
$check.ApplyTransform($env:LIGHTER_MST, 0)
foreach ($name in 'ALLUSERS', 'MSIINSTALLPERUSER', 'LIGHTER_CHANNEL', 'UpgradeCode') { "$name=" + (Get-Property $check $name) }
"#;
    let output = powershell(
        script,
        &[
            ("LIGHTER_MSI", msi.as_os_str()),
            ("LIGHTER_EDITED", edited.as_os_str()),
            ("LIGHTER_MST", mst.as_os_str()),
            ("LIGHTER_CHECK", check.as_os_str()),
        ],
    )
    .context("generating the machine transform with the Windows Installer")?;
    let applied: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let wanted = [
        "ALLUSERS=1".to_owned(),
        "MSIINSTALLPERUSER=<absent>".to_owned(),
        "LIGHTER_CHANNEL=gpo".to_owned(),
        format!("UpgradeCode={MSI_UPGRADE_CODE}"),
    ];
    ensure!(applied == wanted, "the transform applied to the package gives {applied:?}, expected {wanted:?}");
    Ok(())
}

/// The WiX parts the MSI carries besides the dist folder: the util custom action DLL
/// (`WixQuietExec`, `WixShellExec`) and the WixUI dialogs, for its SBOM.
pub fn wix_components(wix: &Wix) -> Vec<Value> {
    ["WixToolset.Util.wixext", "WixToolset.UI.wixext"]
        .iter()
        .map(|name| {
            let purl = format!("pkg:nuget/{name}@{}", wix.version);
            json!({
                "type": "library",
                "bom-ref": purl,
                "name": name,
                "version": wix.version,
                "purl": purl,
                "licenses": [{ "license": { "id": "MS-RL" } }],
                "externalReferences": [{ "type": "vcs", "url": "https://github.com/wixtoolset/wix" }],
            })
        })
        .collect()
}

/// Runs a tool, returning whether it succeeded and its standard output and error together.
fn capture(command: &mut Command) -> Result<(bool, String)> {
    let out = command.stdin(Stdio::null()).output().with_context(|| format!("starting {}", describe(command)))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_known_ice105_findings_pass() {
        let output = "WiX Toolset version 6.0.2\n\
                      Lighter-1.0.0-x64.msi : warning WIX1076: ICE105: 3137 contains msidbCustomActionTypeNoImpersonate \
                      execution option. This is invalid for a per user application.\n\
                      E:\\wix\\Lighter.wxs(89) : error WIX0204: ICE57: Component 'InstallRecord' has both per-user data\n";
        let findings = ice_findings(output);
        assert_eq!(findings.len(), 2);
        assert!(findings[0].starts_with("warning WIX1076: ICE105"), "{findings:?}");
        assert!(findings[0].contains(ICE105_MACHINE_ACTIONS));
        assert!(findings[1].starts_with("error WIX0204: ICE57"));
        assert!(ice_findings("WiX Toolset version 6.0.2\n").is_empty());
    }

    #[test]
    fn the_authoring_declares_what_the_spec_requires() {
        let wxs = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(WXS)).unwrap();
        for needle in [
            "Manufacturer=\"The Lighter Authors\"",
            &format!("UpgradeCode=\"{MSI_UPGRADE_CODE}\""),
            "Scope=\"perUserOrMachine\"",
            "Value=\"Lighter.Lighter\"",
            "Installed OR WINBUILD &gt;= 17763",
            "NOT (ALLUSERS=1 AND LIGHTER_USER_INSTALL AND NOT Installed)",
            "MSIRESTARTMANAGERCONTROL",
            "WixUI_Advanced",
        ] {
            assert!(wxs.contains(needle), "{WXS} lacks {needle}");
        }
        for action in [
            "ShellInstallUser",
            "ShellInstallMachine",
            "ShellRegisterCurrentUser",
            "ShellUninstallUser",
            "ShellUninstallMachine",
        ] {
            assert!(wxs.contains(&format!("<CustomAction Id=\"{action}\"")), "{action}");
            assert!(wxs.contains(&format!("<Custom Action=\"{action}\"")), "{action}");
        }
        // Exactly the two all-users actions run without impersonation (see ICE105 above).
        assert_eq!(wxs.matches("Impersonate=\"no\"").count(), MACHINE_ACTIONS);
    }
}
