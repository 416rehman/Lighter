//! `cargo xtask package-macos [--format app,dmg,tar]`: the
//! universal `Lighter.app`, the DMG and the CLI tarball, from `dist/aarch64-apple-darwin/` and
//! `dist/x86_64-apple-darwin/` after `sign`, into `packages/<ver>/macos/`.
//!
//! - [`inputs`] reads both dist folders and refuses anything `sign` did not leave signed.
//! - [`lipo`] joins each executable's and tool's two slices into one universal file, byte for
//!   byte, so every slice keeps its signature.
//! - [`layout`] places the universal files, licences, notices and SBOMs for the app and the
//!   tarball; [`app`] adds `Info.plist`, [`icns`], `Credits.rtf` and `uninstall.sh`, seals the
//!   bundle and makes the DMG; [`tarball`] adds `README.txt` and writes the archive.
//! - [`verify`] is `verify-install` for both (V0-V6), on a macOS runner.
//!
//! The app and the DMG need macOS (codesign seals the bundle, hdiutil writes the image); the
//! tarball is built on any host.

mod app;
mod icns;
mod inputs;
mod layout;
mod lipo;
pub(crate) mod signature;
mod tarball;
mod verify;

use std::path::Path;

use anyhow::{Result, bail};

use crate::audit::{self, Expect};
use crate::package::{Layout, Repository, Scratch, source_date_epoch};
use crate::ui;
use crate::verify::{Report, Request};
use crate::workspace::Workspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// `Lighter.app`, staged for the DMG
    App,
    /// `Lighter-<ver>-universal.dmg`
    Dmg,
    /// `lighter-<ver>-macos-universal.tar.xz`
    Tar,
}

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Package format; repeatable [default: all]
    #[arg(long = "format", value_enum, value_delimiter = ',')]
    pub formats: Vec<Format>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let formats =
        if args.formats.is_empty() { vec![Format::App, Format::Dmg, Format::Tar] } else { args.formats.clone() };
    let wants = |f: Format| formats.contains(&f);
    // The DMG is made from the bundle, so asking for it builds the bundle too.
    let bundle = wants(Format::App) || wants(Format::Dmg);
    if bundle && !cfg!(target_os = "macos") {
        bail!(
            "Lighter.app and the DMG are built on macOS: codesign seals the bundle and hdiutil writes the image. On this \
             host, `cargo xtask package-macos --format tar` builds the CLI tarball"
        );
    }
    let layout = Layout::new(workspace)?;
    let inputs = inputs::Inputs::load(workspace, layout.version)?;
    let repository = Repository::load(workspace)?;
    let scratch = Scratch::create(workspace, "package-macos")?;
    if bundle {
        app::build(&inputs, &layout, &repository, &scratch)?;
    }
    if wants(Format::Dmg) {
        app::dmg(&inputs, &layout, &scratch)?;
    }
    if wants(Format::Tar) {
        tarball::build(&inputs, &layout, &repository, &scratch, source_date_epoch(&workspace.root)?)?;
    }
    scratch.finish()
}

/// Fails with the audit's findings for a staged tree.
fn audit(root: &Path, expect: &Expect) -> Result<()> {
    let result = audit::audit_tree(root, expect)?;
    if !result.findings.is_empty() {
        let lines: Vec<String> = result.findings.iter().map(|f| format!("{}: {}", f.path, f.message)).collect();
        bail!("{} fails the audit (docs/DISTRIBUTION.md §5.6):\n  {}", ui::path(root), lines.join("\n  "));
    }
    Ok(())
}

/// V0-V6 for the DMG and the CLI tarball.
pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    verify::run(request, report)
}
