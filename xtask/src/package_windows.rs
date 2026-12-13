//! `cargo xtask package-windows [--target T]… [--format msi|zip]…`: from a dist folder that `sign` prepared, writes `packages/<ver>/windows/`
//!
//! - `Lighter-<ver>-<arch>.msi`, built by the WiX pinned in `packaging/deps.lock.toml` from
//!   `packaging/windows/wix/Lighter.wxs`, and ICE-validated ([`msi`]);
//! - `Lighter-<ver>-<arch>-machine.mst`, the Group Policy transform ([`msi::machine_transform`]);
//! - `Lighter-<ver>-<arch>-portable.zip` ([`portable`]).
//!
//! Both architectures build on an x64 host: WiX only needs the arm64 dist folder. Pre-releases
//! get the zip only, because an MSI version cannot express `-rc.N`. [`verify`] is the
//! Windows half of `verify-install`.

mod icon;
mod install;
mod msi;
mod payload;
mod portable;
mod rtf;

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::cache::Cache;
use crate::lock::DepsLock;
use crate::package::{Arch, Artifact, Layout, Output, Repository, Scratch, sbom, source_date_epoch};
use crate::ui;
use crate::verify::{Report, Request};
use crate::workspace::{Os, Workspace, parse_targets};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// `Lighter-<ver>-<arch>.msi` and `Lighter-<ver>-<arch>-machine.mst`
    Msi,
    /// `Lighter-<ver>-<arch>-portable.zip`
    Zip,
}

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to package; repeatable [default: both Windows targets]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Package format; repeatable [default: all]
    #[arg(long = "format", value_enum, value_delimiter = ',')]
    pub formats: Vec<Format>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    ensure!(cfg!(windows), "package-windows runs on Windows (WiX and the Windows Installer); CI uses windows-2025");
    let layout = Layout::new(workspace)?;
    let version = layout.version;
    let formats = formats(&args.formats, version.is_prerelease(), &version.to_string())?;
    let targets = if args.targets.is_empty() {
        Arch::ALL.iter().map(|arch| arch.target(Os::Windows)).collect()
    } else {
        parse_targets(&args.targets)?
    };
    let mut dists = Vec::new();
    for target in &targets {
        ensure!(target.os()? == Os::Windows, "{target} is not a Windows target");
        dists.push((target, Arch::of(target)?, payload::Payload::collect(&workspace.dist_dir(target), target)?));
    }

    let lock = DepsLock::load(&workspace.lock_path())?;
    let wix = if formats.contains(&Format::Msi) {
        Some(crate::tools::wix(workspace, &lock, &Cache::from_env()?, false)?)
    } else {
        None
    };
    let repository = Repository::load(workspace)?;
    let mtime = source_date_epoch(&workspace.root)?;
    let scratch = Scratch::create(workspace, "package-windows")?;
    for (target, arch, payload) in &dists {
        if let Some(wix) = &wix {
            let work = scratch.join(arch.windows());
            std::fs::create_dir_all(&work)?;
            let tools = lock.tools_for(target);
            let built = msi::build(&msi::Inputs {
                workspace,
                wix,
                payload,
                arch: *arch,
                version: &version,
                repository: &repository,
                tools: &tools,
                work: &work,
            })?;
            if crate::sign::windows::sign_package(&built)? {
                ui::status("Signed", ui::path(&built));
            }
            let output = Output::create(&layout, Artifact::Msi(*arch))?;
            output.adopt(&built)?;
            let msi =
                output.finish(&sbom::Contents { dists: vec![&payload.dist], components: msi::wix_components(wix) })?;

            let transform = Output::create(&layout, Artifact::MachineTransform(*arch))?;
            msi::machine_transform(&msi, transform.part(), &work)?;
            transform.finish(&sbom::Contents::default())?;
        }
        if formats.contains(&Format::Zip) {
            portable::build(payload, Output::create(&layout, Artifact::PortableZip(*arch))?, mtime)?;
        }
    }
    scratch.finish()
}

/// The formats to build: all by default, without the MSI and its transform for a pre-release.
fn formats(asked: &[Format], prerelease: bool, version: &str) -> Result<Vec<Format>> {
    if asked.is_empty() {
        if prerelease {
            ui::note(format!("{version} is a pre-release: only the portable zip (an MSI version cannot express it)"));
            return Ok(vec![Format::Zip]);
        }
        return Ok(vec![Format::Msi, Format::Zip]);
    }
    if prerelease && asked.contains(&Format::Msi) {
        bail!(
            "{version} is a pre-release, and an MSI version cannot express it (docs/DISTRIBUTION.md §2.3); build --format zip"
        );
    }
    let mut out = asked.to_vec();
    out.dedup();
    Ok(out)
}

/// V0-V6 for the MSI (user and machine, with or without the `.mst`) and the portable zip.
pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    install::verify(request, report)
}

/// Runs a Windows PowerShell script whose inputs come from `env`, returning its standard output.
/// The script travels encoded (`-EncodedCommand`), so no quoting can change it.
fn powershell(script: &str, env: &[(&str, &OsStr)]) -> Result<String> {
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand"])
        .arg(encode_command(script));
    for (key, value) in env {
        command.env(key, value);
    }
    let out = command.stdin(Stdio::null()).output().context("starting powershell.exe")?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // The message, without the error record's position lines.
        let message: Vec<&str> = stderr.lines().take_while(|l| !l.trim_start().starts_with("At line:")).collect();
        bail!("PowerShell failed ({}): {}", out.status, message.join(" ").trim());
    }
    Ok(stdout)
}

/// `-EncodedCommand`'s format: base64 of the UTF-16LE script.
fn encode_command(script: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A folder path for messages and scripts, without Windows' `\\?\` prefix.
fn plain(path: &std::path::Path) -> PathBuf {
    let text = path.to_string_lossy();
    PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text).replace('/', "\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_releases_get_the_zip_only() {
        assert_eq!(formats(&[], false, "1.0.0").unwrap(), [Format::Msi, Format::Zip]);
        assert_eq!(formats(&[], true, "1.0.0-rc.1").unwrap(), [Format::Zip]);
        assert_eq!(formats(&[Format::Zip], true, "1.0.0-rc.1").unwrap(), [Format::Zip]);
        let err = formats(&[Format::Msi], true, "1.0.0-rc.1").unwrap_err().to_string();
        assert!(err.contains("pre-release"), "{err}");
    }

    #[test]
    fn scripts_are_encoded_as_utf16_base64() {
        // "ab" is 61 00 62 00 in UTF-16LE.
        assert_eq!(encode_command("ab"), "YQBiAA==");
        assert_eq!(encode_command("a"), "YQA=");
        assert_eq!(crate::sign::base64_decode(&encode_command("Lighter €")).unwrap(), {
            "Lighter €".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>()
        });
    }

    #[test]
    fn plain_paths_lose_the_verbatim_prefix() {
        assert_eq!(plain(std::path::Path::new(r"\\?\C:\x/y")), PathBuf::from(r"C:\x\y"));
    }
}
