//! Builds the sparse package that gives Lighter its Windows 11 top-level context menu entry.
//!
//! ```text
//! lighter-sparse-manifest --out target\sparse --sign release.pfx --pack dist\Lighter.ShellExtension.msix
//! lighter-sparse-manifest --out target\sparse --dev-cert target\dev-cert --pack target\Lighter.ShellExtension.msix
//! ```

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use lighter_shell_ext::manifest::PackageVersion;
use lighter_shell_ext::{SparseManifest, package};

const USAGE: &str = "\
Usage: lighter-sparse-manifest --out <dir> [options]

Writes the sparse package layout (AppxManifest.xml and Assets\\) for Lighter's Windows 11
context menu, and optionally packs and signs it.

Options:
  --out <dir>             Layout directory to write
  --version <x.y.z[.w]>   Package version [default: this build's version]
  --publisher <subject>   Manifest publisher; must equal the signing certificate's subject
                          [default: the subject of --sign's certificate, or of --dev-cert's]
  --exe-manifest <file>   Also write lighter.exe's application manifest with the package identity
  --pack <file.msix>      Pack the layout with MakeAppx and sign it (needs --sign or --dev-cert)
  --sign <file.pfx>       Signing certificate; its password is read from LIGHTER_SIGN_PASSWORD
  --timestamp <url>       RFC 3161 timestamp server used with --sign
  --dev-cert <dir>        Create a self-signed development certificate in <dir> and sign with it
  -h, --help              Show this help

The Assets\\ folder must also be installed next to lighter.exe: Windows resolves the package's
logos in its external location.";

/// Subject of the development certificate when no publisher is given.
const DEV_PUBLISHER: &str = "CN=Lighter Development";

#[derive(Default)]
struct Args {
    out: Option<PathBuf>,
    version: Option<PackageVersion>,
    publisher: Option<String>,
    exe_manifest: Option<PathBuf>,
    pack: Option<PathBuf>,
    sign: Option<PathBuf>,
    timestamp: Option<String>,
    dev_cert: Option<PathBuf>,
}

/// `Ok(None)` asks for the help text.
fn parse(mut raw: impl Iterator<Item = OsString>) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    while let Some(flag) = raw.next() {
        let flag = flag.to_string_lossy().into_owned();
        if flag == "-h" || flag == "--help" {
            return Ok(None);
        }
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name.to_owned(), Some(OsString::from(value))),
            _ => (flag.clone(), None),
        };
        let mut value = || inline.clone().or_else(|| raw.next()).ok_or_else(|| format!("{name} needs a value"));
        match name.as_str() {
            "--out" => args.out = Some(value()?.into()),
            "--version" => {
                let text = value()?.to_string_lossy().into_owned();
                args.version = Some(text.parse().map_err(|e| format!("{e}"))?);
            }
            "--publisher" => args.publisher = Some(value()?.to_string_lossy().into_owned()),
            "--exe-manifest" => args.exe_manifest = Some(value()?.into()),
            "--pack" => args.pack = Some(value()?.into()),
            "--sign" => args.sign = Some(value()?.into()),
            "--timestamp" => args.timestamp = Some(value()?.to_string_lossy().into_owned()),
            "--dev-cert" => args.dev_cert = Some(value()?.into()),
            _ => return Err(format!("unknown argument {flag:?}")),
        }
    }
    if args.sign.is_some() && args.dev_cert.is_some() {
        return Err("--sign and --dev-cert are alternatives; pass one".to_owned());
    }
    if args.pack.is_some() && args.sign.is_none() && args.dev_cert.is_none() {
        return Err("--pack signs the package: pass --sign <file.pfx> or --dev-cert <dir>".to_owned());
    }
    if args.timestamp.is_some() && args.sign.is_none() {
        return Err("--timestamp applies to --sign".to_owned());
    }
    if args.out.is_none() {
        return Err("--out <dir> is required".to_owned());
    }
    Ok(Some(args))
}

fn main() -> ExitCode {
    match parse(std::env::args_os().skip(1)) {
        Ok(None) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Some(args)) => match run(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("error: {message}");
                ExitCode::FAILURE
            }
        },
        Err(message) => {
            eprintln!("error: {message}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    let out = args.out.clone().ok_or("--out <dir> is required")?;
    let signing = signing::prepare(&args)?;
    let publisher = match (&args.publisher, &signing) {
        (Some(publisher), Some(signing)) if publisher.trim() != signing.subject => {
            return Err(format!(
                "--publisher {publisher:?} differs from the certificate subject {:?}; Windows rejects such a package",
                signing.subject
            ));
        }
        (Some(publisher), _) => publisher.trim().to_owned(),
        (None, Some(signing)) => signing.subject.clone(),
        (None, None) => {
            return Err("pass --publisher <subject>, or --sign / --dev-cert to take it from the certificate".to_owned());
        }
    };
    let manifest = SparseManifest::new(publisher, args.version.unwrap_or_else(PackageVersion::of_crate));
    let layout = package::write_layout(&out, &manifest).map_err(|e| e.to_string())?;
    println!("Wrote {} and {} logo files", layout.manifest.display(), layout.assets.len());

    if let Some(path) = &args.exe_manifest {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(path, manifest.executable_manifest())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        println!("Wrote {}", path.display());
    }
    if let (Some(msix), Some(signing)) = (&args.pack, &signing) {
        signing::pack(&out, msix, signing)?;
        println!("Packed and signed {}", msix.display());
    }
    Ok(())
}

#[cfg(windows)]
mod signing {
    use std::path::Path;

    use lighter_shell_ext::{SdkTools, Signer, certificate_subject, create_dev_certificate};

    use super::{Args, DEV_PUBLISHER};

    pub(crate) struct Signing {
        pub(crate) signer: Signer,
        pub(crate) subject: String,
    }

    pub(crate) fn prepare(args: &Args) -> Result<Option<Signing>, String> {
        if let Some(pfx) = &args.sign {
            let password = std::env::var("LIGHTER_SIGN_PASSWORD").ok();
            let subject = certificate_subject(pfx, password.as_deref()).map_err(|e| e.to_string())?;
            let signer = Signer { pfx: pfx.clone(), password, timestamp_url: args.timestamp.clone() };
            return Ok(Some(Signing { signer, subject }));
        }
        if let Some(dir) = &args.dev_cert {
            let subject = args.publisher.as_deref().map_or(DEV_PUBLISHER, str::trim);
            let certificate = create_dev_certificate(subject, dir).map_err(|e| e.to_string())?;
            println!(
                "Created development certificate {} (trust {} in Cert:\\CurrentUser\\TrustedPeople to install packages signed with it)",
                certificate.pfx.display(),
                certificate.cer.display()
            );
            return Ok(Some(Signing { signer: certificate.signer(), subject: certificate.subject }));
        }
        Ok(None)
    }

    pub(crate) fn pack(layout: &Path, msix: &Path, signing: &Signing) -> Result<(), String> {
        let tools = SdkTools::locate().map_err(|e| e.to_string())?;
        tools.build_signed_package(layout, msix, &signing.signer).map_err(|e| e.to_string())
    }
}

#[cfg(not(windows))]
mod signing {
    use std::path::Path;

    use super::Args;

    pub(crate) struct Signing {
        pub(crate) subject: String,
    }

    pub(crate) fn prepare(args: &Args) -> Result<Option<Signing>, String> {
        if args.sign.is_some() || args.dev_cert.is_some() {
            return Err("signing needs Windows and the Windows SDK".to_owned());
        }
        Ok(None)
    }

    pub(crate) fn pack(_layout: &Path, _msix: &Path, _signing: &Signing) -> Result<(), String> {
        Err("packing needs Windows and the Windows SDK (MakeAppx)".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Option<Args>, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_flags_and_inline_values() {
        let Ok(Some(args)) = parse_strs(&["--out", "layout", "--version=2.1.0", "--publisher", "CN=Test"]) else {
            panic!("expected a run");
        };
        assert_eq!(args.out, Some(PathBuf::from("layout")));
        assert_eq!(args.version, Some(PackageVersion([2, 1, 0, 0])));
        assert_eq!(args.publisher.as_deref(), Some("CN=Test"));
    }

    #[test]
    fn rejects_inconsistent_combinations() {
        assert!(parse_strs(&[]).is_err());
        assert!(parse_strs(&["--out"]).is_err());
        assert!(parse_strs(&["--out", "x", "--pack", "a.msix"]).is_err());
        assert!(parse_strs(&["--out", "x", "--sign", "a.pfx", "--dev-cert", "d"]).is_err());
        assert!(parse_strs(&["--out", "x", "--timestamp", "http://ts"]).is_err());
        assert!(parse_strs(&["--out", "x", "--version", "1.x"]).is_err());
        assert!(parse_strs(&["--out", "x", "--frobnicate"]).is_err());
        assert!(matches!(parse_strs(&["--help"]), Ok(None)));
    }
}
