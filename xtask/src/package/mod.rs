//! What every package command shares:
//!
//! - the version comes from the workspace, and file names must match the release ([`naming`]);
//! - packages land in `<target-dir>/packages/<ver>/<os>/` ([`Layout`]);
//! - `SOURCE_DATE_EPOCH` is the commit time ([`source_date_epoch`]), and archives are written with
//!   sorted entries and fixed metadata ([`archive`]);
//! - each package is written to `<name>.part` and renamed only when complete, and gets its
//!   CycloneDX SBOM beside it ([`Output`], [`sbom`]);
//! - scratch space is `<target-dir>/xtask/<command>/`, removed on success ([`Scratch`]).
//!
//! [`contents`] unpacks any package for inspection (`audit --package`).

pub mod archive;
pub mod contents;
pub mod naming;
pub mod sbom;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

pub use naming::{Arch, Artifact, Bundle, Channel, Version, attestation_name};

use crate::ui;
use crate::workspace::Workspace;

/// Product name: MSI `Name`, bundle `CFBundleName`, window titles.
pub const PRODUCT: &str = "Lighter";
/// MSI `Manufacturer`, VERSIONINFO `CompanyName`, metainfo developer.
pub const PUBLISHER: &str = "The Lighter Authors";
/// The same for the x64 and arm64 MSI, so either replaces the other.
pub const MSI_UPGRADE_CODE: &str = "{5FFBB46D-C30A-4AA0-87B6-5C54556033DE}";
/// The sparse package's identity name.
pub const SPARSE_PACKAGE: &str = "Lighter.ShellExtension";
/// The friendly name of the certificate each machine creates for the sparse package.
pub const LOCAL_CERTIFICATE_NAME: &str = "Lighter shell extension (this PC only)";
/// Application User Model ID.
pub const AUMID: &str = "Lighter.Lighter";
/// `CFBundleIdentifier`.
pub const MACOS_BUNDLE_ID: &str = "io.github.lighter-app.lighter";
/// The deployment target every Mach-O is built for; `audit` fails on anything newer.
pub const MACOS_DEPLOYMENT_TARGET: &str = "12.0";
/// Desktop file id, metainfo id, Wayland `app_id` and X11 `WM_CLASS`.
pub const LINUX_APP_ID: &str = "io.github.lighter_app.lighter";
/// The .deb and .rpm package name, because distros ship an unrelated `lighter`.
pub const LINUX_PACKAGE: &str = "lighter-app";
/// The docker-archive image name; `localhost/` so a missing image never pulls from a registry.
pub const OCI_IMAGE: &str = "localhost/lighter";
/// The file next to `lighter` that records how it was installed, holding a [`Channel`].
pub const CHANNEL_FILE: &str = "channel";

/// Where packages go: `<target-dir>/packages/<ver>/`.
#[derive(Debug, Clone)]
pub struct Layout {
    pub version: Version,
    pub root: PathBuf,
}

impl Layout {
    pub fn new(workspace: &Workspace) -> Result<Layout> {
        let version = Version::parse(&workspace.version).context("the workspace version in Cargo.toml")?;
        Ok(Layout::at(&workspace.target_dir, version))
    }

    /// The layout under any target directory (tests, and packages built elsewhere).
    pub fn at(target_dir: &Path, version: Version) -> Layout {
        Layout { version, root: target_dir.join("packages").join(version.to_string()) }
    }

    pub fn windows(&self) -> PathBuf {
        self.root.join("windows")
    }

    pub fn macos(&self) -> PathBuf {
        self.root.join("macos")
    }

    pub fn linux(&self) -> PathBuf {
        self.root.join("linux")
    }

    pub fn oci(&self) -> PathBuf {
        self.root.join("oci")
    }

    /// The source tarballs (X3, X4).
    pub fn source(&self) -> PathBuf {
        self.root.join("source")
    }

    /// `verify-install` reports.
    pub fn verify(&self) -> PathBuf {
        self.root.join("verify")
    }

    /// What `release` assembles for upload.
    pub fn release(&self) -> PathBuf {
        self.root.join("release")
    }

    /// The staged macOS bundle `package-macos --format app` writes and the DMG is made from.
    pub fn macos_app(&self) -> PathBuf {
        self.macos().join(format!("{PRODUCT}.app"))
    }

    /// The folders package commands write to, which `release` collects by default.
    pub fn package_dirs(&self) -> Vec<PathBuf> {
        vec![self.windows(), self.macos(), self.linux(), self.oci(), self.source()]
    }

    /// The folder `artifact` is built into.
    pub fn dir_of(&self, artifact: Artifact) -> PathBuf {
        match artifact {
            Artifact::Msi(_) | Artifact::MachineTransform(_) | Artifact::PortableZip(_) => self.windows(),
            Artifact::Dmg | Artifact::MacOsTarball => self.macos(),
            Artifact::LinuxTarball(_) | Artifact::Deb(_) | Artifact::Rpm(_) | Artifact::AppImage(_) => self.linux(),
            Artifact::OciImage(_) => self.oci(),
            Artifact::Source | Artifact::ThirdPartySource => self.source(),
            Artifact::OfflineBundle(_) => self.release(),
        }
    }

    pub fn path_of(&self, artifact: Artifact) -> PathBuf {
        self.dir_of(artifact).join(artifact.file_name(&self.version))
    }
}

/// The GitHub repository from `Cargo.toml` (`repository = "https://github.com/<owner>/<name>"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub owner: String,
    pub name: String,
}

impl Repository {
    pub fn load(workspace: &Workspace) -> Result<Repository> {
        let path = workspace.root.join("Cargo.toml");
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let manifest: toml::Value = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let url = manifest
            .get("workspace")
            .and_then(|w| w.get("package"))
            .and_then(|p| p.get("repository"))
            .and_then(toml::Value::as_str)
            .with_context(|| format!("{} has no [workspace.package] repository", path.display()))?;
        Repository::parse(url)
    }

    pub fn parse(url: &str) -> Result<Repository> {
        let rest = url.trim_end_matches('/').trim_end_matches(".git");
        let Some(path) = rest.strip_prefix("https://github.com/") else {
            bail!(
                "repository {url:?} is not a https://github.com/<owner>/<name> URL; releases are published on GitHub"
            );
        };
        match path.split('/').collect::<Vec<_>>()[..] {
            [owner, name] if !owner.is_empty() && !name.is_empty() => {
                Ok(Repository { owner: owner.to_owned(), name: name.to_owned() })
            }
            _ => bail!("repository {url:?} is not a https://github.com/<owner>/<name> URL"),
        }
    }

    /// `<owner>/<name>`, as `gh --repo` takes it.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn url(&self) -> String {
        format!("https://github.com/{}", self.slug())
    }

    /// The release page of `version`.
    pub fn release_url(&self, version: &Version) -> String {
        format!("{}/releases/tag/{}", self.url(), version.tag())
    }

    pub fn issues_url(&self) -> String {
        format!("{}/issues", self.url())
    }
}

/// `SOURCE_DATE_EPOCH` for archive timestamps: the environment variable when set, else the
/// commit time of `HEAD`. Outside a git checkout (local builds from a copy) it is the current
/// time, with a note, because there is no commit to take it from.
pub fn source_date_epoch(root: &Path) -> Result<u64> {
    static EPOCH: OnceLock<u64> = OnceLock::new();
    if let Some(epoch) = EPOCH.get() {
        return Ok(*epoch);
    }
    let epoch = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(value) => value.trim().parse::<u64>().context("SOURCE_DATE_EPOCH must be whole seconds since 1970")?,
        Err(_) => match commit_time(root) {
            Some(seconds) => seconds,
            None => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
                ui::note(format!(
                    "{} is not a git checkout: archive timestamps use the current time (set SOURCE_DATE_EPOCH for \
                     reproducible packages)",
                    root.display()
                ));
                now
            }
        },
    };
    Ok(*EPOCH.get_or_init(|| epoch))
}

fn commit_time(root: &Path) -> Option<u64> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%ct", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Scratch space for one command, `<target-dir>/xtask/<command>/`: emptied when created and
/// removed by [`Scratch::finish`] after the command succeeded. A failed run leaves it for
/// inspection.
#[derive(Debug)]
pub struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    pub fn create(workspace: &Workspace, command: &str) -> Result<Scratch> {
        Scratch::create_at(workspace.scratch_dir(command))
    }

    pub fn create_at(dir: PathBuf) -> Result<Scratch> {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).with_context(|| format!("emptying {}", dir.display()))?;
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Scratch { dir })
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.dir.join(name)
    }

    /// Removes the scratch directory; called once the command has succeeded.
    pub fn finish(self) -> Result<()> {
        std::fs::remove_dir_all(&self.dir).with_context(|| format!("removing {}", self.dir.display()))
    }
}

/// A package being written. Writers write [`Output::part`] (`<name>.part`); [`Output::finish`]
/// renames it to the final name and writes the SBOM beside it, so a file with a release name is
/// always complete. Dropping an unfinished output deletes the part file.
#[derive(Debug)]
pub struct Output {
    artifact: Artifact,
    version: Version,
    path: PathBuf,
    part: PathBuf,
    finished: bool,
}

impl Output {
    /// Starts `artifact` at its place in `layout`.
    pub fn create(layout: &Layout, artifact: Artifact) -> Result<Output> {
        Output::create_in(&layout.dir_of(artifact), artifact, layout.version)
    }

    /// Starts `artifact` in `dir`.
    pub fn create_in(dir: &Path, artifact: Artifact, version: Version) -> Result<Output> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let name = artifact.file_name(&version);
        let path = dir.join(&name);
        let part = dir.join(format!("{name}.part"));
        if part.exists() {
            std::fs::remove_file(&part).with_context(|| format!("removing the stale {}", part.display()))?;
        }
        Ok(Output { artifact, version, path, part, finished: false })
    }

    pub fn artifact(&self) -> Artifact {
        self.artifact
    }

    /// Where the writer puts the package while it is incomplete.
    pub fn part(&self) -> &Path {
        &self.part
    }

    /// The final path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves a package a tool wrote elsewhere (tools that insist on their own file name, like
    /// `hdiutil`) into place as the part file.
    pub fn adopt(&self, built: &Path) -> Result<()> {
        if std::fs::rename(built, &self.part).is_err() {
            std::fs::copy(built, &self.part)
                .with_context(|| format!("copying {} to {}", built.display(), self.part.display()))?;
            std::fs::remove_file(built).with_context(|| format!("removing {}", built.display()))?;
        }
        Ok(())
    }

    /// Renames the complete part file to its release name and writes `<name>.cdx.json` from
    /// `contents`. Returns the package path.
    pub fn finish(self, contents: &sbom::Contents<'_>) -> Result<PathBuf> {
        let (artifact, version) = (self.artifact, self.version);
        self.finish_with(|path| sbom::package(artifact, &version, path, contents))
    }

    /// [`Output::finish`] for artifacts whose SBOM is not a merge of dist folders (source
    /// tarballs, offline bundles): `bom` gets the final path.
    pub fn finish_with(mut self, bom: impl FnOnce(&Path) -> Result<serde_json::Value>) -> Result<PathBuf> {
        if !self.part.is_file() {
            bail!("{} was not written", self.part.display());
        }
        if self.path.exists() {
            std::fs::remove_file(&self.path).with_context(|| format!("replacing {}", self.path.display()))?;
        }
        std::fs::rename(&self.part, &self.path)
            .with_context(|| format!("renaming {} to {}", self.part.display(), self.path.display()))?;
        self.finished = true;
        let bom = bom(&self.path)?;
        let sbom_path = sbom::path_for(&self.path);
        sbom::write(&sbom_path, &bom)?;
        let size = std::fs::metadata(&self.path)?.len();
        ui::status("Packaged", format!("{} ({})", ui::path(&self.path), ui::bytes(size)));
        Ok(self.path.clone())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if !self.finished && self.part.exists() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layout_matches_the_command_table() {
        let layout = Layout::at(Path::new("/t"), Version::parse("1.2.0").unwrap());
        let p = |a: Artifact| layout.path_of(a).to_string_lossy().replace('\\', "/");
        assert_eq!(p(Artifact::Msi(Arch::Aarch64)), "/t/packages/1.2.0/windows/Lighter-1.2.0-arm64.msi");
        assert_eq!(p(Artifact::Dmg), "/t/packages/1.2.0/macos/Lighter-1.2.0-universal.dmg");
        assert_eq!(p(Artifact::Rpm(Arch::X86_64)), "/t/packages/1.2.0/linux/lighter-app-1.2.0-1.x86_64.rpm");
        assert_eq!(p(Artifact::OciImage(Arch::Aarch64)), "/t/packages/1.2.0/oci/lighter-1.2.0-oci-arm64.tar");
        assert_eq!(p(Artifact::ThirdPartySource), "/t/packages/1.2.0/source/lighter-1.2.0-third-party-src.tar.xz");
        assert_eq!(layout.macos_app().to_string_lossy().replace('\\', "/"), "/t/packages/1.2.0/macos/Lighter.app");
    }

    #[test]
    fn repositories_are_github_urls() {
        let repo = Repository::parse("https://github.com/lighter-app/lighter").unwrap();
        assert_eq!(repo.slug(), "lighter-app/lighter");
        assert_eq!(
            repo.release_url(&Version::parse("1.0.0-rc.1").unwrap()),
            "https://github.com/lighter-app/lighter/releases/tag/v1.0.0-rc.1"
        );
        assert_eq!(Repository::parse("https://github.com/a/b.git/").unwrap().name, "b");
        assert!(Repository::parse("https://gitlab.com/a/b").is_err());
        assert!(Repository::parse("https://github.com/a").is_err());
    }

    #[test]
    fn an_unfinished_output_leaves_nothing_behind() {
        let dir = crate::testutil::dir("package-output");
        let version = Version::parse("1.0.0").unwrap();
        let output = Output::create_in(&dir, Artifact::PortableZip(Arch::X86_64), version).unwrap();
        std::fs::write(output.part(), b"half").unwrap();
        assert!(output.part().ends_with("Lighter-1.0.0-x64-portable.zip.part"));
        drop(output);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        let output = Output::create_in(&dir, Artifact::MachineTransform(Arch::X86_64), version).unwrap();
        std::fs::write(output.part(), b"transform").unwrap();
        let path = output.finish(&sbom::Contents::default()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"transform");
        let bom: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("Lighter-1.0.0-x64-machine.mst.cdx.json")).unwrap())
                .unwrap();
        assert_eq!(sbom::recorded_sha256(&bom), Some(crate::cache::sha256_bytes(b"transform").as_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
