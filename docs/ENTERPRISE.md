# Managed and isolated deployments

Use matching packages and checksums from one release. The following are manual deployment examples for version 1.0.0. Validate each deployment in a disposable machine with the same restrictions as your fleet. The application uses no activation service, updater daemon or store identity.

## Windows

Use an elevated deployment context for a machine installation. Assign only the native architecture, including on ARM devices that can emulate x64 applications. Preserve the same scope across upgrades.

| Deployment | Manual procedure |
| --- | --- |
| Group Policy | Stage the MSI and its matching `-machine.mst` together on a computer-readable share. In Computer Configuration → Software Installation, assign the MSI using Advanced deployment and attach the transform on Modifications before completing the assignment. |
| Intune Win32 | Use system context. Install with `msiexec /i Lighter-1.0.0-x64.msi ALLUSERS=1 LIGHTER_CHANNEL=intune /qn /norestart`. Set separate applicability rules for ARM64. |
| Configuration Manager | Use an MSI deployment type and the same install command with `LIGHTER_CHANNEL=sccm`. |
| RDS and nonpersistent desktops | Install per machine in the image. Test the menu and notifications in an ordinary user's session after provisioning. |
| Uninstall | Deploy `msiexec /x {ProductCode} /qn /norestart` with the actual ProductCode of the installed version. |

For detection check the 64-bit `HKLM\Software\Lighter\Install` record for the machine scope, installation directory and version. Alternatively use MSI inventory with UpgradeCode `{5FFBB46D-C30A-4AA0-87B6-5C54556033DE}` and a version comparison. The ProductCode may change on upgrade.

| MSI property | Default | Effect |
| --- | --- | --- |
| `ADDTOPATH` | 1 | Add the installation directory to PATH |
| `SHELLINTEGRATION` | 1 | Register Explorer commands and notifications |
| `DESKTOPSHORTCUT` | 0 | Add a desktop shortcut |
| `LIGHTER_CHANNEL` | msi | Record the deployment channel for offline update instructions |

Set `SHELLINTEGRATION=0` for a CLI-only workflow that must leave Explorer registration alone. The modern menu needs local trust for the machine-generated shell package. No publisher certificate is shipped. Verify registration using `lighter shell status` in the intended user context. If local policy prohibits package registration, confirm the legacy verbs or deploy without shell integration.

For AppLocker or Windows Defender Application Control, review the actual installed files in a staging VM. Include the workers, shell DLL, FFmpeg, ffprobe and qpdf. The following manual commands produce an inventory and an AppLocker policy **for review**. They do not apply it. Generate new hashes for each version.

```powershell
$root = Join-Path $env:ProgramFiles Lighter
Get-ChildItem -LiteralPath $root -Recurse -File | Get-FileHash -Algorithm SHA256 |
    Export-Csv .\lighter-files.csv -NoTypeInformation
Get-AppLockerFileInformation -Directory $root -Recurse |
    New-AppLockerPolicy -RuleType Hash -User Everyone -Xml |
    Set-Content .\lighter-review.xml
```

Use your organization's policy tools to test approved rules in audit mode. Do not grant execution by path in a user-writable portable directory. Do not distribute the local shell signing key or import a trust certificate copied from another computer.

## macOS

Deploy the universal app from the verified DMG to `/Applications` using your MDM or Munki. To wrap the staged application for an internal distribution system, use the following manual command.

```sh
pkgbuild --component /Applications/Lighter.app --install-location /Applications Lighter-1.0.0.pkg
```

Keep the nested binaries and ad-hoc signatures intact. The bundle identifier is `io.github.lighter-app.lighter`. Use it as the application identifier in the managed notifications payload if users need notifications. There is no developer Team ID to target in a privacy profile. Review approvals again on upgrade, especially where Gatekeeper overrides are restricted. Use your approved internal deployment process on managed devices.

## Linux

Copy the packages locally and use the [offline install commands](INSTALL.md#linux). For an internal APT repository, place the DEBs under your repository's pool, generate the Packages indexes with `apt-ftparchive` and sign the Release metadata using the fleet's existing key. For RPM repositories, import the RPMs into a staging directory, apply your internal signing policy and run `createrepo_c --update <directory>`. Publish only to authorized internal mirrors.

The packaged `lighter-serve.service` units are optional. Inspect them before enabling either a user or system service. Keep the server on loopback unless your deployment provides authentication, network access controls and transport security. Use `LIGHTER_AUTH_TOKEN` through a protected service environment for an authenticated instance. The application does not need inbound network access for normal file and desktop use.

## Acceptance

Disconnect the test environment, run `lighter --version`, `lighter-app --self-test` and `lighter shell status`, then compress a copy of a sample image, PDF and video. Check that the originals survive, each result opens, and an overwrite can be undone. Repeat under a standard user account, upgrade in place and uninstall. User files, settings and journals are intentionally distinct from installation files.
