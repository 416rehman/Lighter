//! `cargo xtask <command>`: Lighter's build, release and benchmark automation.

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};
use xtask::workspace::Workspace;
use xtask::{
    audit, bench, checksums, dist, fetch, fonts, license, package_linux, package_macos, package_oci, package_windows,
    release, renderer, sbom, sign, size, ui, verify,
};

#[derive(Debug, Parser)]
#[command(name = "cargo xtask", bin_name = "cargo xtask", version, about, propagate_version = true)]
struct Cli {
    /// Pass --locked to every cargo command (release CI): fail instead of updating Cargo.lock
    #[arg(long, global = true)]
    locked: bool,
    #[command(subcommand)]
    command: Command,
}

/// One variant and one module per command.
#[derive(Debug, Subcommand)]
enum Command {
    /// Download and verify the pinned third-party archives, then prepare the bundled tools
    FetchDeps(fetch::Args),
    /// The rest of the deps pipeline: lock hash, mirror, from-source recipes, third-party source
    Deps(fetch::DepsArgs),
    /// Regenerate the font subsets in assets/fonts from the pinned upstream fonts
    Fonts(fonts::Args),
    /// Build every executable and stage the per-target install tree under target/dist
    Dist(dist::Args),
    /// Check that no GNU copyleft crate is compiled into the MIT/Apache executables
    LicenseCheck(license::Args),
    /// Write CycloneDX 1.5 SBOMs for each shipped executable
    Sbom(sbom::Args),
    /// Write (or verify) SHA256SUMS for a dist folder
    Checksums(checksums::Args),
    /// Prepare a dist folder for packaging: pack the unsigned MSIX (Windows), ad-hoc sign (macOS)
    Sign(sign::Args),
    /// Build the MSI, machine transform and portable zip from a signed Windows dist folder
    PackageWindows(package_windows::Args),
    /// Build the universal app, DMG and CLI tarball from the signed macOS dist folders
    PackageMacos(package_macos::Args),
    /// Build the tarball, deb, rpm and AppImage from a Linux dist folder
    PackageLinux(package_linux::Args),
    /// Build the OCI images (docker-archive tars) from the Linux tarballs
    PackageOci(package_oci::Args),
    /// Check binaries and packages against the platform floors and report package sizes
    Audit(audit::Args),
    /// Install a package, run it offline, uninstall it and report V0 to V6
    VerifyInstall(verify::Args),
    /// Gather the packages with their SBOMs, source and offline bundles, and write SHA256SUMS
    Release(release::Args),
    /// Run a benchmark
    #[command(subcommand)]
    Bench(bench::Bench),
    /// Verify the desktop renderers in a live window
    #[command(subcommand)]
    Ui(renderer::Ui),
    /// Check the lighter CLI against its size budget and report every binary's size
    SizeCheck(size::Args),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            ui::error(&e);
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let mut workspace = Workspace::locate()?;
    workspace.locked = cli.locked;
    match &cli.command {
        Command::FetchDeps(args) => fetch::run(&workspace, args),
        Command::Deps(args) => fetch::run_deps(&workspace, args),
        Command::Fonts(args) => fonts::run(&workspace, args),
        Command::Dist(args) => dist::run_dist(&workspace, args),
        Command::LicenseCheck(args) => license::run(&workspace, args),
        Command::Sbom(args) => sbom::run(&workspace, args),
        Command::Checksums(args) => checksums::run(&workspace, args),
        Command::Sign(args) => sign::run(&workspace, args),
        Command::PackageWindows(args) => package_windows::run(&workspace, args),
        Command::PackageMacos(args) => package_macos::run(&workspace, args),
        Command::PackageLinux(args) => package_linux::run(&workspace, args),
        Command::PackageOci(args) => package_oci::run(&workspace, args),
        Command::Audit(args) => audit::run(&workspace, args),
        Command::VerifyInstall(args) => verify::run(&workspace, args),
        Command::Release(args) => release::run(&workspace, args),
        Command::Bench(bench) => bench::run_bench(&workspace, bench),
        Command::Ui(cmd) => renderer::run(&workspace, cmd),
        Command::SizeCheck(args) => size::run(&workspace, args),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }
}
