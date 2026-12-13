//! Windows half of `cargo xtask sign`.
//!
//! - Packs `sparse\` into `Lighter.ShellExtension.msix` with MakeAppx and leaves it unsigned:
//!   every PC signs its own copy during `lighter shell install`, so no release key exists.
//! - Authenticode-signs Lighter's own binaries only when `LIGHTER_SIGN_PFX` is set, for local or
//!   private-CA use; release CI never sets it. `package-windows` signs the MSI the same way
//!   ([`sign_package`]).
//!
//! The PFX is imported into `Cert:\CurrentUser\My` by PowerShell, which reads the password from
//! its environment, and signtool signs by thumbprint, so no password ever appears on a command
//! line. Certificates imported here are removed again (with their keys) when signing ends.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::package::{SPARSE_PACKAGE, Version};
use crate::ui;
use crate::workspace::{Target, Workspace, run};

/// The sparse package's file name next to `lighter.exe` (packaging/windows/sparse/README.md).
pub const MSIX_NAME: &str = "Lighter.ShellExtension.msix";

/// The Windows SDK `bin` folder holding all of `programs`: `LIGHTER_WINSDK_BIN`, else the newest
/// installed Windows 10/11 SDK for this host's architecture.
pub fn sdk_bin(programs: &[&str]) -> Result<PathBuf> {
    let has_all = |dir: &Path| programs.iter().all(|p| dir.join(p).is_file());
    let wanted = programs.join(" and ");
    if let Some(dir) = std::env::var_os("LIGHTER_WINSDK_BIN") {
        let dir = PathBuf::from(dir);
        ensure!(has_all(&dir), "LIGHTER_WINSDK_BIN={} has no {wanted}", dir.display());
        return Ok(dir);
    }
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let program_files = std::env::var_os("ProgramFiles(x86)").unwrap_or_else(|| r"C:\Program Files (x86)".into());
    let bin = Path::new(&program_files).join("Windows Kits").join("10").join("bin");
    let mut versions: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(&bin)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let version: Vec<u32> = name.split('.').map(str::parse).collect::<Result<_, _>>().ok()?;
            Some((version, e.path().join(arch)))
        })
        .collect();
    versions.sort();
    versions.into_iter().rev().map(|(_, dir)| dir).find(|dir| has_all(dir)).with_context(|| {
        format!(
            "no Windows SDK with {wanted} under {}; install the Windows SDK or set LIGHTER_WINSDK_BIN",
            bin.display()
        )
    })
}

pub fn sign(workspace: &Workspace, target: &Target, timestamp: Option<&str>) -> Result<()> {
    ensure!(
        cfg!(windows),
        "Windows dist folders are prepared on Windows (MakeAppx, signtool); run this on a Windows host"
    );
    let dist = workspace.dist_dir(target);
    let version = Version::parse(&workspace.version)?;
    pack_sparse_package(&dist, &version, target)?;

    let Some(signer) = Signer::from_env(timestamp)? else {
        ui::note(format!(
            "{target}: binaries stay unsigned (Authenticode only when LIGHTER_SIGN_PFX is set, docs/DISTRIBUTION.md §2.1)"
        ));
        return Ok(());
    };
    let files = super::own_binaries(workspace, target);
    ensure!(!files.is_empty(), "{} holds none of Lighter's binaries", dist.display());
    signer.sign(&files)
}

/// Authenticode-signs a finished package (the MSI) when `LIGHTER_SIGN_PFX` is set, with the
/// timestamp server in `LIGHTER_SIGN_TIMESTAMP_URL`. Returns whether it signed.
pub fn sign_package(file: &Path) -> Result<bool> {
    let timestamp = std::env::var("LIGHTER_SIGN_TIMESTAMP_URL").ok().filter(|u| !u.trim().is_empty());
    if let Some(url) = &timestamp {
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "LIGHTER_SIGN_TIMESTAMP_URL {url:?} is not an http(s) URL"
        );
    }
    match Signer::from_env(timestamp.as_deref())? {
        Some(signer) => signer.sign(&[file.to_path_buf()]).map(|()| true),
        None => Ok(false),
    }
}

/// `sparse\` → `Lighter.ShellExtension.msix`, unsigned, after checking that the layout belongs
/// to this release: identity `Lighter.ShellExtension` at version `<major>.<minor>.<patch>.0`.
fn pack_sparse_package(dist: &Path, version: &Version, target: &Target) -> Result<()> {
    let layout = dist.join("sparse");
    let manifest = layout.join("AppxManifest.xml");
    let xml = std::fs::read_to_string(&manifest).with_context(|| {
        format!("reading {}; run `cargo xtask dist --target {target}` to stage the sparse package", manifest.display())
    })?;
    let name = identity_attribute(&xml, "Name").with_context(|| format!("{}", manifest.display()))?;
    ensure!(name == SPARSE_PACKAGE, "{} names the package {name:?}, not {SPARSE_PACKAGE:?}", manifest.display());
    let found = identity_attribute(&xml, "Version").with_context(|| format!("{}", manifest.display()))?;
    let wanted = version.msix()?;
    ensure!(
        found == wanted,
        "{} has version {found}, and this release needs {wanted}; rebuild with `cargo xtask dist --target {target}`",
        manifest.display()
    );

    let makeappx = sdk_bin(&["makeappx.exe"])?.join("makeappx.exe");
    let msix = dist.join(MSIX_NAME);
    ui::status("Packing", format!("{} (unsigned)", ui::path(&msix)));
    let mut pack = Command::new(makeappx);
    // `/nv`: the logos resolve in the external location (the install folder), not the package.
    pack.args(["pack", "/o", "/nv", "/d"]).arg(&layout).arg("/p").arg(&msix).stdout(Stdio::null());
    run(&mut pack)
}

/// An attribute of the manifest's `<Identity>` element, unescaped.
fn identity_attribute(xml: &str, attribute: &str) -> Result<String> {
    let identity = xml.find("<Identity").context("no <Identity> element")?;
    let rest = &xml[identity..];
    let element = &rest[..rest.find('>').context("unterminated <Identity> element")?];
    let key = format!("{attribute}=\"");
    let start = element
        .match_indices(&key)
        .find(|(at, _)| element[..*at].ends_with(char::is_whitespace))
        .map(|(at, _)| at + key.len())
        .with_context(|| format!("<Identity> has no {attribute}"))?;
    let end = element[start..].find('"').with_context(|| format!("unterminated {attribute}"))? + start;
    Ok(element[start..end]
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&"))
}

/// The person's own certificate, from `LIGHTER_SIGN_PFX` and `LIGHTER_SIGN_PASSWORD`.
struct Signer {
    pfx: PathBuf,
    password: OsString,
    timestamp: Option<String>,
}

impl Signer {
    fn from_env(timestamp: Option<&str>) -> Result<Option<Signer>> {
        let Some(pfx) = std::env::var_os("LIGHTER_SIGN_PFX").filter(|p| !p.is_empty()).map(PathBuf::from) else {
            return Ok(None);
        };
        ensure!(cfg!(windows), "Authenticode signing (LIGHTER_SIGN_PFX) runs on Windows (signtool)");
        ensure!(pfx.is_file(), "LIGHTER_SIGN_PFX points to {}, which does not exist", pfx.display());
        let password = std::env::var_os("LIGHTER_SIGN_PASSWORD").unwrap_or_default();
        Ok(Some(Signer { pfx, password, timestamp: timestamp.map(str::to_owned) }))
    }

    fn sign(&self, files: &[PathBuf]) -> Result<()> {
        let signtool = sdk_bin(&["signtool.exe"])?.join("signtool.exe");
        let certificate = import_pfx(&self.pfx, &self.password)?;
        if self.timestamp.is_none() {
            ui::warn(
                "no timestamp server (LIGHTER_SIGN_TIMESTAMP_URL): the signatures become invalid when the certificate expires",
            );
        }
        ui::status("Signing", format!("{} files with {:?}", files.len(), certificate.subject));
        let mut sign = Command::new(&signtool);
        sign.args(["sign", "/fd", "SHA256", "/s", "My", "/sha1", &certificate.thumbprint, "/d", "Lighter"]);
        if let Some(url) = &self.timestamp {
            sign.args(["/tr", url, "/td", "SHA256"]);
        }
        sign.args(files).stdout(Stdio::null());
        run(&mut sign)?;
        // `/pa` checks the chain against this machine's trust; a private CA must be trusted here.
        let mut verify = Command::new(&signtool);
        verify.args(["verify", "/pa", "/q"]).args(files);
        run(&mut verify).context("verifying the signatures (is the certificate's CA trusted on this PC?)")?;
        ui::status("Verified", format!("{} signatures chain to a trusted root", files.len()));
        Ok(())
    }
}

/// A certificate in `Cert:\CurrentUser\My` for the duration of signing.
struct StoreCertificate {
    thumbprint: String,
    subject: String,
    /// Thumbprints this run imported (removed on drop).
    imported: Vec<String>,
}

impl Drop for StoreCertificate {
    fn drop(&mut self) {
        for thumbprint in &self.imported {
            let script = "Remove-Item -LiteralPath ('Cert:\\CurrentUser\\My\\' + $env:LIGHTER_CERT_THUMBPRINT) -DeleteKey -ErrorAction SilentlyContinue";
            if let Err(e) = powershell(script, &[("LIGHTER_CERT_THUMBPRINT", OsStr::new(thumbprint))]) {
                ui::warn(format!("could not remove certificate {thumbprint} from Cert:\\CurrentUser\\My: {e:#}"));
            }
        }
    }
}

fn import_pfx(pfx: &Path, password: &OsStr) -> Result<StoreCertificate> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$password = New-Object System.Security.SecureString
if ($env:LIGHTER_PFX_PASSWORD) { foreach ($c in $env:LIGHTER_PFX_PASSWORD.ToCharArray()) { $password.AppendChar($c) } }
$data = Get-PfxData -FilePath $env:LIGHTER_PFX_PATH -Password $password
$leaf = @($data.EndEntityCertificates)[0]
if ($null -eq $leaf) { throw 'the PFX holds no end-entity certificate' }
$all = @($data.EndEntityCertificates) + @($data.OtherCertificates)
$new = @($all | Where-Object { -not (Test-Path -LiteralPath ('Cert:\CurrentUser\My\' + $_.Thumbprint)) } | ForEach-Object { $_.Thumbprint })
if ($new.Count -gt 0) {
    Import-PfxCertificate -FilePath $env:LIGHTER_PFX_PATH -CertStoreLocation 'Cert:\CurrentUser\My' -Password $password | Out-Null
}
Write-Output $leaf.Thumbprint
Write-Output $leaf.Subject
Write-Output ($new -join ',')
"#;
    let output = powershell(script, &[("LIGHTER_PFX_PATH", pfx.as_os_str()), ("LIGHTER_PFX_PASSWORD", password)])
        .with_context(|| format!("importing {} (is LIGHTER_SIGN_PASSWORD right?)", pfx.display()))?;
    let mut lines = output.lines().map(str::trim);
    let (Some(thumbprint), Some(subject)) = (lines.next(), lines.next()) else {
        bail!("PowerShell did not report the certificate in {}", pfx.display());
    };
    let imported = lines.next().unwrap_or_default().split(',').filter(|t| !t.is_empty()).map(str::to_owned).collect();
    Ok(StoreCertificate { thumbprint: thumbprint.to_owned(), subject: subject.to_owned(), imported })
}

/// Runs a script whose inputs (paths, passwords) come from `env`; the script text itself holds
/// no secrets, so it may appear on the command line.
fn powershell(script: &str, env: &[(&str, &OsStr)]) -> Result<String> {
    let mut command = Command::new("powershell.exe");
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]);
    for (key, value) in env {
        command.env(key, value);
    }
    let out = command.stdin(Stdio::null()).output().context("starting powershell.exe")?;
    if !out.status.success() {
        // The message only: the rest of the error record is the script position. Error records
        // name the failing command, never the environment values.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message: Vec<&str> = stderr.lines().take_while(|l| !l.trim_start().starts_with("At line:")).collect();
        bail!("PowerShell failed ({}): {}", out.status, message.join(" ").trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_attributes_are_read_and_unescaped() {
        let xml = "<?xml version=\"1.0\"?>\n<Package><Properties><DisplayName>x</DisplayName></Properties>\n  <Identity\n    \
                   Name=\"Lighter.ShellExtension\" Publisher=\"CN=&quot;Lighter, Inc.&quot;, C=US\" Version=\"1.2.3.0\" \
                   ProcessorArchitecture=\"neutral\" /></Package>";
        assert_eq!(identity_attribute(xml, "Name").unwrap(), "Lighter.ShellExtension");
        assert_eq!(identity_attribute(xml, "Publisher").unwrap(), "CN=\"Lighter, Inc.\", C=US");
        assert_eq!(identity_attribute(xml, "Version").unwrap(), "1.2.3.0");
        assert!(identity_attribute(xml, "ResourceId").is_err());
        assert!(identity_attribute("<Package/>", "Name").is_err());
    }

    #[test]
    fn the_shipped_manifest_has_the_identity_packing_checks() {
        let xml = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/windows/sparse/AppxManifest.xml"),
        )
        .unwrap();
        assert_eq!(identity_attribute(&xml, "Name").unwrap(), SPARSE_PACKAGE);
        assert!(identity_attribute(&xml, "Version").unwrap().ends_with(".0"));
    }
}
