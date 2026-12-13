//! `cargo xtask dist`: build every executable for a target in its own `cargo build -p` and stage
//! the install tree that the installers package:
//!
//! ```text
//! <target-dir>/dist/<triple>/
//!   lighter[.exe] lighter-app[.exe] lighter-worker[.exe] lighter-worker-gpl[.exe]
//!   lighter_shell_ext.dll, lighter.exe.manifest,   Windows shell integration (the manifest gives
//!     Assets\, sparse\                             lighter.exe the sparse package's identity)
//!   libnautilus-lighter.so                       Linux (Nautilus) shell integration
//!   tools/ffmpeg/ tools/qpdf/ [tools/lib/]       bundled programs with their licences
//!   LICENSE-MIT LICENSE-APACHE THIRD_PARTY_NOTICES.txt licenses/
//!   sbom/<executable>.cdx.json                   CycloneDX 1.5 (not installed)
//!   SHA256SUMS                                   (not installed)
//! ```
//!
//! Everything runs offline: the bundled tools come from the dependency cache
//! (`cargo xtask fetch-deps`). The licence check runs before the (long) builds, and the tree is
//! assembled next to the previous one and swapped in only when complete.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cache::Cache;
use crate::executables::{self, Executable};
use crate::license;
use crate::lock::DepsLock;
use crate::metadata::{Graph, Metadata};
use crate::tools;
use crate::ui;
use crate::workspace::{Os, Target, Workspace, replace_dir, run, select_targets};
use crate::{checksums, sbom};

/// The sparse package publisher of release builds (packaging/windows/sparse/AppxManifest.xml).
pub const DEFAULT_PUBLISHER: &str = "CN=The Lighter Authors";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to build (repeatable) [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Parallel cargo jobs
    #[arg(short, long)]
    pub jobs: Option<u32>,
    /// Windows: publisher of the sparse package and lighter.exe's identity; must equal the
    /// signing certificate's subject
    #[arg(long, env = "LIGHTER_PUBLISHER", default_value = DEFAULT_PUBLISHER)]
    pub publisher: String,
    /// Omit bundled FFmpeg, ffprobe and qpdf and resolve them from PATH at runtime
    #[arg(long)]
    pub system_codecs: bool,
}

pub fn run_dist(workspace: &Workspace, args: &Args) -> Result<()> {
    let lock = DepsLock::load(&workspace.lock_path())?;
    let cache = Cache::from_env()?;
    let metadata = Metadata::load(workspace)?;
    let targets = select_targets(workspace, &args.targets, false)?;
    let build_path = build_tool_path(workspace, &lock, &cache, &targets)?;
    for target in &targets {
        dist_target(workspace, &lock, &cache, &metadata, &build_path, target, args)?;
    }
    Ok(())
}

/// NASM for the C engines' x86 assembly: the pinned build (prepared offline), else the one on
/// PATH. Checked before anything is built, so a missing assembler fails in seconds.
pub(crate) fn build_tool_path(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    targets: &[Target],
) -> Result<Vec<PathBuf>> {
    let pinned = tools::prepare_build_tools(workspace, lock, cache, false);
    if let Ok(dirs) = &pinned
        && !dirs.is_empty()
    {
        return Ok(dirs.clone());
    }
    if on_path("nasm") {
        if let Err(e) = &pinned {
            ui::warn(format!("{e:#}; using the NASM on PATH"));
        }
        return Ok(Vec::new());
    }
    let x86: Vec<&str> = targets.iter().filter(|t| needs_nasm(t)).map(Target::triple).collect();
    if x86.is_empty() {
        return Ok(Vec::new());
    }
    let need = format!("the C engines in lighter-worker need NASM to build for {}", x86.join(", "));
    match pinned {
        // A pinned NASM exists for this host but is not prepared; the cause names the command.
        Err(e) => Err(e.context(need)),
        Ok(_) => bail!("{need}; install it (`apt install nasm`, `dnf install nasm` or `brew install nasm`)"),
    }
}

/// mozjpeg's SIMD code is NASM assembly on x86 targets (NEON intrinsics on ARM).
fn needs_nasm(target: &Target) -> bool {
    let arch = target.triple().split('-').next().unwrap_or_default();
    matches!(arch, "x86_64" | "i686" | "i586" | "x86")
}

fn on_path(program: &str) -> bool {
    let exe = if cfg!(windows) { format!("{program}.exe") } else { program.to_owned() };
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(&exe).is_file()))
}

fn dist_target(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    metadata: &Metadata,
    build_path: &[PathBuf],
    target: &Target,
    args: &Args,
) -> Result<()> {
    let started = std::time::Instant::now();
    let prepared = if args.system_codecs {
        ui::note("system-codecs enabled: skipping bundled FFmpeg and qpdf (expects ffmpeg, ffprobe and qpdf on PATH)");
        tools::PreparedTools {
            dir: workspace.tools_dir(target),
            target: target.clone(),
            tools: Vec::new(),
            files: Vec::new(),
        }
    } else {
        tools::prepare(workspace, lock, cache, target, false)?
    };

    // Licence policy first: it needs no build and fails in seconds.
    let exes = executables::for_target(target);
    let mut graphs = Vec::new();
    let mut violations = Vec::new();
    for exe in &exes {
        let graph = Graph::resolve_for(workspace, exe.package, target, args.system_codecs)?;
        violations.extend(license::check(exe, target, &graph, metadata)?);
        graphs.push(graph);
    }
    if !violations.is_empty() {
        bail!("licence check failed:\n  {}", license::describe(&violations));
    }

    let mut built: Vec<(&Executable, PathBuf)> = Vec::new();
    let mut failed = Vec::new();
    for exe in &exes {
        let path = if exe.needs_nasm { build_path } else { &[] };
        match exe.build_with_features(
            workspace,
            target,
            args.jobs,
            path,
            &[("LIGHTER_PUBLISHER", args.publisher.as_str())],
            args.system_codecs,
        ) {
            Ok(file) => built.push((exe, file)),
            Err(e) => {
                ui::error(&e);
                failed.push(exe.name());
            }
        }
    }
    if !failed.is_empty() {
        bail!("{} of {} executables failed to build for {target}: {}", failed.len(), exes.len(), failed.join(", "));
    }

    // Assemble everything (notices, SBOMs and checksums included) beside the previous tree, so
    // a failure at any step never leaves a dist folder that looks complete but is not.
    let dist = workspace.dist_dir(target);
    let staging = dist.with_file_name(format!("{}.partial", target.triple()));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    std::fs::create_dir_all(&staging)?;
    for (exe, file) in &built {
        copy(file, &staging.join(exe.shipped_file(target)))?;
    }
    prepared.copy_to(&staging.join("tools"))?;
    copy(&workspace.root.join("LICENSE-MIT"), &staging.join("LICENSE-MIT"))?;
    copy(&workspace.root.join("LICENSE-APACHE"), &staging.join("LICENSE-APACHE"))?;
    let licenses = staging.join("licenses");
    copy(&workspace.root.join("crates/lighter-worker-gpl/LICENSE"), &licenses.join("lighter-worker-gpl-LICENSE.txt"))?;
    for font in &lock.source_font {
        copy(&workspace.root.join("assets/fonts").join(&font.license_output), &licenses.join(&font.license_output))?;
    }
    if target.os()? == Os::Windows {
        stage_sparse_package(workspace, &staging, &args.publisher, args.jobs)?;
    }
    license::write_notices(&staging, workspace, target, lock, metadata, &graphs, &prepared)?;
    let pairs: Vec<(&Executable, Graph)> = exes.iter().copied().zip(graphs).collect();
    sbom::write_all(workspace, target, lock, metadata, &prepared, &pairs, Some(&staging), &staging.join("sbom"))?;
    checksums::write(&staging)?;
    replace_dir(&staging, &dist)?;

    let mut table = ui::Table::new(&[("file", false), ("size", true)]);
    for (exe, _) in &built {
        let file = exe.shipped_file(target);
        table.row(vec![file.clone(), ui::bytes(std::fs::metadata(dist.join(&file))?.len())]);
    }
    if !args.system_codecs {
        let tools_size: u64 = prepared.files.iter().map(|f| f.size).sum();
        table.row(vec!["tools/".to_owned(), ui::bytes(tools_size)]);
    }
    println!("{target}");
    table.print();
    ui::status(
        "Finished",
        format!(
            "dist for {target} in {:.0} s ({}); sign it with `cargo xtask sign --target {target}`",
            started.elapsed().as_secs_f64(),
            ui::path(&dist)
        ),
    );
    Ok(())
}

/// Windows 11 context menu: the sparse package layout (`sparse\AppxManifest.xml`, `Assets\`)
/// and `lighter.exe.manifest` (the package identity for lighter.exe, embedded into it), both
/// written by lighter-shell-win's own generator from one publisher, and the `Assets\` folder
/// beside lighter.exe where Windows resolves the package's logos. `cargo xtask sign` packs and
/// signs the MSIX.
fn stage_sparse_package(workspace: &Workspace, staging: &Path, publisher: &str, jobs: Option<u32>) -> Result<()> {
    let host = &workspace.host;
    if host.os()? != Os::Windows {
        bail!("the Windows sparse package layout is generated on Windows");
    }
    let generator = Executable {
        package: "lighter-shell-win",
        artifact: executables::Artifact::Bin("lighter-sparse-manifest"),
        profile: "release",
        only_on: Some(Os::Windows),
        permissive: true,
        runs_tools: false,
        needs_nasm: false,
    };
    let tool = generator.build(workspace, host, jobs, &[], &[])?;
    let layout = staging.join("sparse");
    let version = workspace.version.clone();
    let mut command = std::process::Command::new(&tool);
    command.arg("--out").arg(&layout).args(["--publisher", publisher, "--version", &version]);
    let manifest = staging.join(EXE_MANIFEST);
    command.arg("--exe-manifest").arg(&manifest);
    command.stdout(std::process::Stdio::null());
    run(&mut command)?;
    copy_tree(&layout.join("Assets"), &staging.join("Assets"))?;

    // The identity has to be inside lighter.exe (RT_MANIFEST 1): Windows reads a side-by-side
    // manifest only for executables without one and caches the result per path.
    let mt = crate::sign::windows::sdk_bin(&["mt.exe"])?.join("mt.exe");
    let exe = staging.join("lighter.exe");
    let mut embed = std::process::Command::new(mt);
    embed.arg("-nologo").arg("-manifest").arg(&manifest);
    embed.arg(format!("-outputresource:{};#1", exe.display())).stdout(std::process::Stdio::null());
    run(&mut embed).context("embedding lighter.exe.manifest in lighter.exe")?;
    ui::status("Embedded", format!("{EXE_MANIFEST} in lighter.exe (publisher {publisher:?})"));
    Ok(())
}

/// lighter.exe's application manifest (packaging/windows/sparse/README.md).
pub const EXE_MANIFEST: &str = "lighter.exe.manifest";

fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            copy(&entry.path(), &dest)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nasm_is_needed_for_x86_targets_only() {
        let t = |s: &str| Target::new(s).unwrap();
        assert!(needs_nasm(&t("x86_64-pc-windows-msvc")));
        assert!(needs_nasm(&t("x86_64-unknown-linux-gnu")));
        assert!(needs_nasm(&t("x86_64-apple-darwin")));
        assert!(!needs_nasm(&t("aarch64-pc-windows-msvc")));
        assert!(!needs_nasm(&t("aarch64-apple-darwin")));
    }
}
