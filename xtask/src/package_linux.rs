//! `cargo xtask package-linux`: the tarball, deb, rpm and
//! AppImage for each Linux target, from `dist/<T>/`, into `packages/<ver>/linux/`.

mod appimage;
pub(crate) mod container;
mod deb;
pub(crate) mod layout;
mod rpm;
mod verify;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::cache::Cache;
use crate::lock::{AppImageRuntime, Lock};
use crate::package::{Artifact, Channel, Layout, Output, Repository, Scratch, archive, sbom, source_date_epoch};
use crate::ui;
use crate::verify::{Report, Request};
use crate::workspace::{Os, Workspace, select_targets};
use layout::{Flavour, Sources};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    /// `lighter-<ver>-linux-<arch>.tar.xz`
    Tar,
    /// `lighter-app_<ver>-1_<arch>.deb`
    Deb,
    /// `lighter-app-<ver>-1.<arch>.rpm` (needs rpmbuild)
    Rpm,
    /// `Lighter-<ver>-<arch>.AppImage` (needs mksquashfs)
    Appimage,
}

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple to package; repeatable [default: the host's Linux target]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Package format; repeatable [default: all]
    #[arg(long = "format", value_enum, value_delimiter = ',')]
    pub formats: Vec<Format>,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let targets = select_targets(workspace, &args.targets, false)?;
    let layout = Layout::new(workspace)?;
    let version = &layout.version;
    let repository = Repository::load(workspace)?;
    let (homepage, bugs) = (repository.url(), repository.issues_url());
    let mtime = source_date_epoch(&workspace.root)?;
    let scratch = Scratch::create(workspace, "package-linux")?;
    let packaging = workspace.root.join("packaging/linux");
    let wants = |format| args.formats.is_empty() || args.formats.contains(&format);
    let (maintainer, note) = deb::maintainer(&repository.owner)?;
    if wants(Format::Deb)
        && let Some(note) = note
    {
        ui::note(note);
    }
    for target in targets {
        ensure!(target.os()? == Os::Linux, "{target} is not a Linux target; pass --target <linux-triple>");
        let sources = Sources::open(&workspace.dist_dir(&target), &packaging, &target)?;
        let arch = sources.arch;
        let work = scratch.join(arch.linux());
        let contents = sbom::Contents { dists: vec![&sources.dist], components: Vec::new() };
        if wants(Format::Tar) {
            let artifact = Artifact::LinuxTarball(arch);
            let name = artifact.file_name(version);
            let root = name.strip_suffix(".tar.xz").context("invalid Linux tarball name")?;
            let readme = layout::fill(
                &std::fs::read_to_string(packaging.join("tar/README.txt"))?,
                &[("VERSION", &version.to_string()), ("ARCH", arch.linux()), ("HOMEPAGE", &homepage)],
            )?;
            let output = Output::create(&layout, artifact)?;
            archive::write_tar_xz(output.part(), sources.tarball(root, readme)?, mtime)?;
            output.finish(&contents)?;
        }
        if wants(Format::Deb) {
            let control = deb::Control {
                version,
                arch: arch.debian(),
                maintainer: &maintainer,
                homepage: &homepage,
                bugs: &bugs,
            };
            let output = Output::create(&layout, Artifact::Deb(arch))?;
            deb::write(
                output.part(),
                &packaging.join("deb"),
                &control,
                sources.usr(Flavour::Deb, Channel::Deb)?,
                mtime,
            )?;
            output.finish(&contents)?;
        }
        if wants(Format::Rpm) {
            let spec = rpm::Spec {
                version,
                arch: arch.linux(),
                maintainer: &maintainer,
                homepage: &homepage,
                bugs: &bugs,
                mtime,
            };
            let entries = sources.usr(Flavour::Rpm, Channel::Rpm)?;
            let built = rpm::build(&work.join("rpm"), &packaging.join("rpm/lighter-app.spec"), &spec, &entries)?;
            let output = Output::create(&layout, Artifact::Rpm(arch))?;
            output.adopt(&built)?;
            output.finish(&contents)?;
        }
        if wants(Format::Appimage) {
            let lock = Lock::load(&workspace.lock_path())?;
            let runtime = crate::tools::appimage_runtime(&lock, &Cache::from_env()?, &target, false)?;
            appimage::check_runtime(&runtime)?;
            let pin = lock.appimage_runtime_for(&target).context("missing AppImage runtime pin")?;
            let entries = appimage::app_dir(sources.usr(Flavour::AppImage, Channel::AppImage)?, &packaging);
            let output = Output::create(&layout, Artifact::AppImage(arch))?;
            appimage::build(&work.join("appimage"), &entries, &runtime, output.part(), mtime)?;
            output.finish(&sbom::Contents { components: runtime_components(pin), ..contents })?;
        }
    }
    scratch.finish()
}

fn runtime_components(pin: &AppImageRuntime) -> Vec<Value> {
    let mut parts = vec![json!({
        "type": "application", "name": "AppImage type2-runtime", "version": pin.version,
        "bom-ref": format!("appimage-runtime:{}", pin.target),
        "licenses": [{"expression": pin.license}],
        "hashes": [{"alg": "SHA-256", "content": pin.sha256}],
        "externalReferences": [{"type": "vcs", "url": pin.source}, {"type": "distribution", "url": pin.url}],
    })];
    parts.extend(pin.part.iter().map(|part| {
        json!({
            "type": "library", "name": part.name, "version": part.version,
            "bom-ref": format!("appimage-runtime:{}:{}@{}", pin.target, part.name, part.version),
            "licenses": [{"expression": part.license}],
            "externalReferences": [{"type": "vcs", "url": part.source}],
        })
    }));
    parts
}

/// V0-V6 for the tarball, deb, rpm and AppImage, in the containers.
pub fn verify(request: &Request<'_>, report: &mut Report) -> Result<()> {
    verify::verify(request, report)
}
