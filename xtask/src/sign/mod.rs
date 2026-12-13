//! `cargo xtask sign [--target T]…`: prepares a dist folder for
//! packaging, in place, then records the new hashes in its SBOMs and `SHA256SUMS` (signing
//! changes the binaries). It needs only the dist folder: no cargo run and no dependency cache,
//! so a dist built elsewhere can be signed.
//!
//! - Windows ([`windows`], W5): packs `Lighter.ShellExtension.msix` and leaves it unsigned (each
//!   PC signs it with its own certificate at install). Authenticode only when the
//!   person running it sets `LIGHTER_SIGN_PFX`, for local or private-CA use; release CI does not.
//! - macOS ([`macos`], W6): ad-hoc, inside-out signing with the hardened runtime.
//! - Linux: nothing to embed.
//!
//! This module only dispatches; it reads no certificate or password.

mod macos;
pub(crate) mod windows;

use anyhow::{Context, Result, bail};

use crate::executables;
use crate::ui;
use crate::workspace::{Os, Target, Workspace, select_targets};
use crate::{checksums, sbom};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple whose dist folder to sign; repeatable [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    for target in select_targets(workspace, &args.targets, false)? {
        let dist = workspace.dist_dir(&target);
        if !dist.is_dir() {
            bail!("{} does not exist; run `cargo xtask dist --target {target}` first", dist.display());
        }
        match target.os()? {
            Os::Windows => windows::sign(workspace, &target, timestamp_url()?.as_deref())?,
            Os::MacOs => macos::sign(workspace, &target, false)?,
            Os::Linux => {
                ui::note(format!("{target}: Linux binaries carry no embedded signatures; nothing to sign"));
                continue;
            }
        }
        record_new_hashes(&dist, &target)?;
    }
    Ok(())
}

/// The RFC 3161 server for Authenticode timestamps, `LIGHTER_SIGN_TIMESTAMP_URL`; used only
/// when `LIGHTER_SIGN_PFX` makes Windows signing happen.
fn timestamp_url() -> Result<Option<String>> {
    let url = std::env::var("LIGHTER_SIGN_TIMESTAMP_URL").ok().filter(|u| !u.trim().is_empty());
    if let Some(url) = &url
        && !url.starts_with("https://")
        && !url.starts_with("http://")
    {
        bail!("LIGHTER_SIGN_TIMESTAMP_URL {url:?} is not an http(s) URL");
    }
    Ok(url)
}

/// The SBOMs record the shipped files' hashes and SHA256SUMS covers everything: both are
/// updated in place, keeping the dependency graphs the SBOMs were built with.
fn record_new_hashes(dist: &std::path::Path, target: &Target) -> Result<()> {
    let updated = sbom::refresh_hashes(dist, target).context("recording the signed binaries' hashes in the SBOMs")?;
    if updated == 0 {
        ui::warn(format!(
            "{} has no SBOMs to update; `cargo xtask sbom --target {target}` writes them",
            dist.display()
        ));
    } else {
        ui::status("Updated", format!("{updated} SBOMs with the signed binaries' hashes"));
    }
    checksums::write(dist)?;
    Ok(())
}

/// Our own binaries in a dist folder (third-party tools keep their publishers' signatures on
/// Windows; macOS re-signs every Mach-O because notarization requires it).
fn own_binaries(workspace: &Workspace, target: &Target) -> Vec<std::path::PathBuf> {
    let dist = workspace.dist_dir(target);
    executables::for_target(target).iter().map(|e| dist.join(e.shipped_file(target))).filter(|p| p.is_file()).collect()
}

/// A random lowercase hex string from the OS-seeded hasher keys. `windows.rs` and `macos.rs` use it
/// until W5 and W6 remove their certificate handling.
pub fn random_hex(len: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    let mut counter = 0u64;
    while out.len() < len {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(counter);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
        counter += 1;
    }
    out.truncate(len);
    out
}

/// Standard base64 (RFC 4648), whitespace ignored; `macos.rs` uses it until W6 removes its
/// certificate import.
pub fn base64_decode(text: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => bail!("not base64"),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_known_values() {
        assert_eq!(base64_decode("TGlnaHRlcg==").unwrap(), b"Lighter");
        assert_eq!(base64_decode("TGln\naHRl cg").unwrap(), b"Lighter");
        assert!(base64_decode("***").is_err());
    }

    #[test]
    fn random_hex_has_the_requested_length() {
        let a = random_hex(40);
        assert_eq!(a.len(), 40);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, random_hex(40));
    }
}
