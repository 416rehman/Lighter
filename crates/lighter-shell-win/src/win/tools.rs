//! Packing and signing the sparse package with the Windows SDK (`MakeAppx`, `SignTool`), and the
//! development certificate used when no release certificate is configured. Build-time only.

use std::ffi::OsStr;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use super::error::ShellError;
use super::registry;
use crate::manifest::PackageVersion;

/// MakeAppx and SignTool from one Windows SDK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdkTools {
    pub makeappx: PathBuf,
    pub signtool: PathBuf,
}

/// The release or development signing identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    pub pfx: PathBuf,
    pub password: Option<String>,
    /// RFC 3161 timestamp server; release builds set it so signatures outlive the certificate.
    pub timestamp_url: Option<String>,
}

#[cfg(target_arch = "aarch64")]
const HOST_ARCH: &str = "arm64";
#[cfg(not(target_arch = "aarch64"))]
const HOST_ARCH: &str = "x64";

impl SdkTools {
    /// Finds both tools: in `LIGHTER_WINSDK_BIN` if set, else in the newest installed Windows SDK
    /// for this host's architecture.
    pub fn locate() -> Result<Self, ShellError> {
        if let Some(dir) = std::env::var_os("LIGHTER_WINSDK_BIN") {
            return Self::in_dir(Path::new(&dir)).ok_or_else(|| {
                ShellError::Unavailable(format!(
                    "LIGHTER_WINSDK_BIN={} does not contain makeappx.exe and signtool.exe",
                    Path::new(&dir).display()
                ))
            });
        }
        let mut roots: Vec<PathBuf> = [
            r"SOFTWARE\Microsoft\Windows Kits\Installed Roots",
            r"SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots",
        ]
        .iter()
        .filter_map(|key| registry::read_string(HKEY_LOCAL_MACHINE, key, Some("KitsRoot10")))
        .map(PathBuf::from)
        .collect();
        if let Some(program_files) = std::env::var_os("ProgramFiles(x86)") {
            roots.push(Path::new(&program_files).join("Windows Kits").join("10"));
        }
        let mut best: Option<(PackageVersion, SdkTools)> = None;
        for bin in roots.iter().map(|root| root.join("bin")) {
            let Ok(entries) = std::fs::read_dir(&bin) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Ok(version) = name.to_string_lossy().parse::<PackageVersion>() else { continue };
                if let Some(tools) = Self::in_dir(&entry.path().join(HOST_ARCH))
                    && best.as_ref().is_none_or(|(v, _)| version > *v)
                {
                    best = Some((version, tools));
                }
            }
        }
        best.map(|(_, tools)| tools).ok_or_else(|| {
            ShellError::Unavailable(
                "no Windows SDK with makeappx.exe and signtool.exe was found; install the Windows SDK or set LIGHTER_WINSDK_BIN"
                    .to_owned(),
            )
        })
    }

    fn in_dir(dir: &Path) -> Option<Self> {
        let tools = SdkTools { makeappx: dir.join("makeappx.exe"), signtool: dir.join("signtool.exe") };
        (tools.makeappx.is_file() && tools.signtool.is_file()).then_some(tools)
    }

    /// `makeappx pack /o /nv /d <layout> /p <out>`. `/nv` because the logos the manifest names
    /// resolve in the external location, not inside the package.
    pub fn pack(&self, layout: &Path, out: &Path) -> Result<(), ShellError> {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ShellError::io(format!("creating {}", parent.display()), e))?;
        }
        run(Command::new(&self.makeappx).args(["pack", "/o", "/nv", "/d"]).arg(layout).arg("/p").arg(out))
    }

    /// `signtool sign /fd SHA256 /f <pfx> [/p ..] [/tr .. /td SHA256] <package>`.
    pub fn sign(&self, package: &Path, signer: &Signer) -> Result<(), ShellError> {
        let mut command = Command::new(&self.signtool);
        command.args(["sign", "/fd", "SHA256", "/f"]).arg(&signer.pfx);
        if let Some(password) = &signer.password {
            command.arg("/p").arg(password);
        }
        if let Some(url) = &signer.timestamp_url {
            command.args(["/tr", url, "/td", "SHA256"]);
        }
        run(command.arg(package))
    }

    /// Packs `layout` into `out` and signs it.
    pub fn build_signed_package(&self, layout: &Path, out: &Path, signer: &Signer) -> Result<(), ShellError> {
        self.pack(layout, out)?;
        self.sign(out, signer)
    }
}

fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    let start = text.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
    text[start..].to_owned()
}

fn run(command: &mut Command) -> Result<(), ShellError> {
    let program = PathBuf::from(command.get_program());
    let output = command
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|e| ShellError::io(format!("starting {}", program.display()), e))?;
    if output.status.success() {
        return Ok(());
    }
    let mut text = tail(&output.stdout);
    let errors = tail(&output.stderr);
    if !errors.is_empty() {
        text = if text.is_empty() { errors } else { format!("{text}\n{errors}") };
    }
    Err(ShellError::Tool { tool: program, status: output.status.to_string(), output: text })
}

/// Runs a Windows PowerShell script with inputs passed as environment variables (never spliced
/// into the script), returning trimmed stdout.
fn powershell(script: &str, env: &[(&str, &OsStr)]) -> Result<String, ShellError> {
    let mut command = Command::new("powershell.exe");
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|e| ShellError::io("starting powershell.exe", e))?;
    if !output.status.success() {
        return Err(ShellError::Tool {
            tool: PathBuf::from("powershell.exe"),
            status: output.status.to_string(),
            output: tail(&output.stderr),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A self-signed code-signing certificate for development packages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevCertificate {
    pub pfx: PathBuf,
    /// Public certificate, for [`trust_certificate`].
    pub cer: PathBuf,
    pub password: String,
    pub subject: String,
    pub thumbprint: String,
}

impl DevCertificate {
    pub fn signer(&self) -> Signer {
        Signer { pfx: self.pfx.clone(), password: Some(self.password.clone()), timestamp_url: None }
    }
}

fn random_password() -> String {
    (0..2).map(|_| windows_core::GUID::new().map_or(0u128, |g| g.to_u128())).map(|n| format!("{n:032x}")).collect()
}

/// Creates a self-signed RSA-3072 code-signing certificate with `subject` (the manifest
/// publisher) and exports `<name>.pfx` (random password) and `<name>.cer` into `dir`. The key is
/// removed from the user's certificate store again; only the files remain.
pub fn create_dev_certificate(subject: &str, dir: &Path) -> Result<DevCertificate, ShellError> {
    std::fs::create_dir_all(dir).map_err(|e| ShellError::io(format!("creating {}", dir.display()), e))?;
    let pfx = dir.join("lighter-dev-signing.pfx");
    let cer = dir.join("lighter-dev-signing.cer");
    let password = random_password();
    let script = r#"
$ErrorActionPreference = 'Stop'
$cert = New-SelfSignedCertificate -Type Custom -Subject $env:LIGHTER_CERT_SUBJECT -KeyUsage DigitalSignature `
    -KeyAlgorithm RSA -KeyLength 3072 -HashAlgorithm SHA256 -FriendlyName 'Lighter development signing' `
    -CertStoreLocation 'Cert:\CurrentUser\My' -NotAfter (Get-Date).AddYears(2) `
    -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}')
try {
    $password = ConvertTo-SecureString -String $env:LIGHTER_CERT_PASSWORD -Force -AsPlainText
    Export-PfxCertificate -Cert $cert -FilePath $env:LIGHTER_CERT_PFX -Password $password | Out-Null
    Export-Certificate -Cert $cert -FilePath $env:LIGHTER_CERT_CER | Out-Null
    Write-Output $cert.Thumbprint
    Write-Output $cert.Subject
} finally {
    Remove-Item -LiteralPath ('Cert:\CurrentUser\My\' + $cert.Thumbprint) -DeleteKey -ErrorAction SilentlyContinue
}
"#;
    let output = powershell(
        script,
        &[
            ("LIGHTER_CERT_SUBJECT", OsStr::new(subject)),
            ("LIGHTER_CERT_PASSWORD", OsStr::new(&password)),
            ("LIGHTER_CERT_PFX", pfx.as_os_str()),
            ("LIGHTER_CERT_CER", cer.as_os_str()),
        ],
    )?;
    let mut lines = output.lines().map(str::trim);
    let (Some(thumbprint), Some(actual_subject)) = (lines.next(), lines.next()) else {
        return Err(ShellError::Unavailable(format!("New-SelfSignedCertificate returned no certificate: {output}")));
    };
    Ok(DevCertificate { pfx, cer, password, subject: actual_subject.to_owned(), thumbprint: thumbprint.to_owned() })
}

/// Trusts a development certificate for package installation by adding the public `.cer` to
/// `Cert:\LocalMachine\TrustedPeople`, the store package deployment reads (it ignores the
/// user's own `TrustedPeople`). Needs an elevated prompt and changes what the whole PC trusts:
/// development only.
pub fn trust_certificate(cer: &Path) -> Result<(), ShellError> {
    powershell(
        "$ErrorActionPreference = 'Stop'; Import-Certificate -FilePath $env:LIGHTER_CERT_CER -CertStoreLocation 'Cert:\\LocalMachine\\TrustedPeople' | Out-Null",
        &[("LIGHTER_CERT_CER", cer.as_os_str())],
    )
    .map(drop)
}

/// Removes a certificate added by [`trust_certificate`]. Returns whether it was present.
pub fn untrust_certificate(thumbprint: &str) -> Result<bool, ShellError> {
    if thumbprint.is_empty() || !thumbprint.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ShellError::Unavailable(format!("{thumbprint:?} is not a certificate thumbprint")));
    }
    let output = powershell(
        "$path = 'Cert:\\LocalMachine\\TrustedPeople\\' + $env:LIGHTER_CERT_THUMBPRINT; \
         if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path; 'removed' }",
        &[("LIGHTER_CERT_THUMBPRINT", OsStr::new(thumbprint))],
    )?;
    Ok(output == "removed")
}

/// The subject of a `.pfx` (with `password`) or `.cer` as Windows formats it
/// (`CN=…, O=…, C=…`), which is exactly what the manifest's `Publisher` must be.
pub fn certificate_subject(path: &Path, password: Option<&str>) -> Result<String, ShellError> {
    let script = "$ErrorActionPreference = 'Stop'; \
        $cert = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($env:LIGHTER_CERT_PATH, $env:LIGHTER_CERT_PASSWORD); \
        $cert.Subject";
    let subject = powershell(
        script,
        &[("LIGHTER_CERT_PATH", path.as_os_str()), ("LIGHTER_CERT_PASSWORD", OsStr::new(password.unwrap_or("")))],
    )?;
    if subject.is_empty() {
        return Err(ShellError::Unavailable(format!("{} has no subject", path.display())));
    }
    Ok(subject)
}
