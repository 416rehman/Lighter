//! `packaging/deps.lock.toml`: every third-party download the build uses, pinned by URL and
//! SHA-256. That is the bundled programs, the build and packaging tools, the fonts, the AppImage
//! runtime, the OCI base image, and the corresponding source of everything Lighter distributes
//! in object form. The file's header documents the schema.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::spdx::{Expr, is_gnu_copyleft};
use crate::workspace::{Os, Target};

/// The top-level arrays of tables the lock may hold.
const SECTIONS: [&str; 6] = ["tool", "build_tool", "source_font", "appimage_runtime", "base_image", "source"];

/// The bundled programs, build tools and fonts: what `dist`, `sbom` and the notices read.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct DepsLock {
    #[serde(default)]
    pub tool: Vec<Tool>,
    #[serde(default)]
    pub build_tool: Vec<BuildTool>,
    #[serde(default)]
    pub source_font: Vec<SourceFont>,
}

/// The whole lock: [`DepsLock`] plus the packaging inputs and the corresponding sources.
#[derive(Debug, Clone)]
pub struct Lock {
    pub deps: DepsLock,
    pub appimage_runtime: Vec<AppImageRuntime>,
    pub base_image: Vec<BaseImage>,
    pub source: Vec<Source>,
}

/// The sections [`DepsLock`] does not hold.
#[derive(Debug, Deserialize)]
struct Packaging {
    #[serde(default)]
    appimage_runtime: Vec<AppImageRuntime>,
    #[serde(default)]
    base_image: Vec<BaseImage>,
    #[serde(default)]
    source: Vec<Source>,
}

/// A downloadable file pinned by its digest.
pub trait Pinned {
    fn url(&self) -> &str;
    fn sha256(&self) -> &str;
    /// Human name for messages.
    fn label(&self) -> String;
    /// The command that puts this file into the cache.
    fn fetch_command(&self) -> String;
    /// The name the file is cached and mirrored under (after the digest prefix).
    fn file_name(&self) -> String {
        crate::cache::url_file_name(self.url())
    }
    /// The `Accept` header a registry needs to return the pinned representation.
    fn accept(&self) -> Option<&str> {
        None
    }
}

/// A program installers bundle under `tools/<name>/`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub name: String,
    pub target: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strip: String,
    /// Archive paths (after `strip`, globs allowed) copied flat into `tools/<name>/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Shared libraries the executables load through their `$ORIGIN/../lib` or
    /// `@loader_path/../lib` run path, copied flat into `tools/lib/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libs: Vec<String>,
    /// SPDX expression of the program.
    pub license: String,
    /// Licence files inside the archive, copied into `tools/<name>/`. When empty, the standard
    /// text of every licence in `license` is written there instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// Where the upstream source is published (SBOM, notices). The corresponding source that
    /// ships with each release is listed in `[[source]]`.
    pub source: String,
    /// Separately licensed libraries inside the archive.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub component: Vec<Component>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub name: String,
    pub version: String,
    pub license: String,
    /// Archive paths (after `strip`, globs allowed) that belong to this component.
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copyright: Vec<String>,
    /// Attribution the licence asks binary distributions to carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    pub source: String,
}

/// A program used while building or packaging, never shipped.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildTool {
    pub name: String,
    pub version: String,
    /// Target triples of the build machines that use it.
    pub hosts: Vec<String>,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub strip: String,
    /// What the tool folder must contain (globs after `strip`). Matching members are copied
    /// flat, or, with `tree`, everything below `strip` keeps its folder structure.
    pub files: Vec<String>,
    /// Keep the archive's folder structure (a .NET tool with `runtimes/` folders).
    #[serde(default)]
    pub tree: bool,
    /// A POSIX shell script, relative to the workspace, that builds `files` offline inside the
    /// extracted source archive (NASM on Linux and macOS).
    #[serde(default)]
    pub build: Option<String>,
    /// Put the folder on PATH while `cargo xtask dist` builds the executables.
    #[serde(default)]
    pub on_path: bool,
}

/// An upstream font that `cargo xtask fonts` subsets into `assets/fonts`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFont {
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// The variable font inside the archive.
    pub member: String,
    pub license: String,
    /// The licence text inside the archive, copied to `assets/fonts/<license_output>`.
    pub license_member: String,
    /// Output stem: `assets/fonts/<output>.ttf` and `.woff2`.
    pub output: String,
    pub license_output: String,
    /// Axis ranges kept, `tag = [min, max]`.
    pub axes: BTreeMap<String, [f64; 2]>,
    /// OpenType layout features kept.
    pub features: Vec<String>,
    /// Code point ranges kept (`U+0000-024F` form).
    pub unicodes: Vec<String>,
    /// `head.modified` written into each output, pinned so regeneration is byte-identical.
    pub modified: FontTimestamps,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FontTimestamps {
    pub ttf: toml::value::Datetime,
    pub woff2: toml::value::Datetime,
}

/// The static AppImage type2 runtime that `package-linux` puts in front of the squashfs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppImageRuntime {
    pub target: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub license: String,
    pub source: String,
    #[serde(default)]
    pub copyright: Vec<String>,
    /// Libraries linked statically into the runtime.
    #[serde(default)]
    pub part: Vec<Part>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub name: String,
    pub version: String,
    pub license: String,
    pub source: String,
    #[serde(default)]
    pub copyright: Vec<String>,
    /// The licence text when no standard text in `xtask/licenses` fits (BSD-2-Clause).
    #[serde(default)]
    pub notice: Option<String>,
}

/// An OCI base image, pinned by the digest of its image index.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BaseImage {
    pub name: String,
    /// `registry/repository:tag`, as a Dockerfile names it.
    pub reference: String,
    /// `sha256:<hex>` of the image index.
    pub digest: String,
    /// The `os/architecture` manifests the cache keeps (`linux/amd64`).
    pub platforms: Vec<String>,
}

/// One file of the corresponding source that ships with every release
/// (`lighter-<ver>-third-party-src.tar.xz`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// File name inside the tarball [default: the URL's file name].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub license: String,
    /// Folder of the tarball the file goes to.
    pub dir: String,
    /// What this is the source of: `tool:<name>@<target glob>`, `appimage-runtime@<target glob>`
    /// or `base-image:<name>`.
    pub covers: Vec<String>,
}

impl Pinned for Tool {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        format!("{} {} ({}, {})", self.name, self.version, self.target, crate::cache::url_file_name(&self.url))
    }
    fn fetch_command(&self) -> String {
        format!("cargo xtask fetch-deps --target {}", self.target)
    }
}

impl Pinned for SourceFont {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        format!("{} {} (source font)", self.name, self.version)
    }
    fn fetch_command(&self) -> String {
        "cargo xtask fetch-deps --fonts".to_owned()
    }
}

impl Pinned for BuildTool {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        format!("{} {} (build tool, {})", self.name, self.version, crate::cache::url_file_name(&self.url))
    }
    fn fetch_command(&self) -> String {
        "cargo xtask fetch-deps".to_owned()
    }
}

impl Pinned for AppImageRuntime {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        format!("AppImage runtime {} ({})", self.version, self.target)
    }
    fn fetch_command(&self) -> String {
        format!("cargo xtask fetch-deps --target {}", self.target)
    }
}

impl Pinned for Source {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        format!("{} (source of {} {})", self.archive_name(), self.name, self.version)
    }
    fn fetch_command(&self) -> String {
        "cargo xtask fetch-deps --sources".to_owned()
    }
    fn file_name(&self) -> String {
        crate::cache::safe_file_name(&self.archive_name())
    }
}

impl Source {
    /// The file name inside the third-party source tarball.
    pub fn archive_name(&self) -> String {
        self.file.clone().unwrap_or_else(|| crate::cache::url_file_name_raw(&self.url))
    }
}

/// What a `covers` entry of a `[[source]]` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Covered {
    Tool { name: String, targets: glob::Pattern },
    AppImageRuntime { targets: glob::Pattern },
    BaseImage { name: String },
}

impl Covered {
    pub fn parse(text: &str) -> Result<Covered> {
        let pattern = |glob: &str| glob::Pattern::new(glob).with_context(|| format!("{text:?}: invalid target glob"));
        if let Some(rest) = text.strip_prefix("tool:") {
            let (name, targets) =
                rest.split_once('@').with_context(|| format!("{text:?}: expected tool:<name>@<target glob>"))?;
            ensure!(is_safe_name(name), "{text:?}: invalid tool name");
            Ok(Covered::Tool { name: name.to_owned(), targets: pattern(targets)? })
        } else if let Some(targets) = text.strip_prefix("appimage-runtime@") {
            Ok(Covered::AppImageRuntime { targets: pattern(targets)? })
        } else if let Some(name) = text.strip_prefix("base-image:") {
            ensure!(is_safe_name(name), "{text:?}: invalid image name");
            Ok(Covered::BaseImage { name: name.to_owned() })
        } else {
            bail!("{text:?}: expected tool:<name>@<target glob>, appimage-runtime@<target glob> or base-image:<name>")
        }
    }

    fn covers_tool(&self, tool: &Tool) -> bool {
        matches!(self, Covered::Tool { name, targets } if *name == tool.name && targets.matches(&tool.target))
    }

    fn covers_runtime(&self, runtime: &AppImageRuntime) -> bool {
        matches!(self, Covered::AppImageRuntime { targets } if targets.matches(&runtime.target))
    }

    fn covers_image(&self, image: &BaseImage) -> bool {
        matches!(self, Covered::BaseImage { name } if *name == image.name)
    }
}

impl DepsLock {
    /// Loads and checks the whole lock, keeping the bundled programs, build tools and fonts.
    pub fn load(path: &Path) -> Result<DepsLock> {
        Ok(Lock::load(path)?.deps)
    }

    /// Lock entries for `target`, in file order.
    pub fn tools_for(&self, target: &Target) -> Vec<&Tool> {
        self.tool.iter().filter(|t| t.target == target.triple()).collect()
    }

    /// Build tools used on `host`, in file order.
    pub fn build_tools_for(&self, host: &Target) -> Vec<&BuildTool> {
        self.build_tool.iter().filter(|t| t.hosts.iter().any(|h| h == host.triple())).collect()
    }

    fn validate(&self) -> Result<()> {
        for tool in &self.tool {
            let what = tool.label();
            check_pin(&tool.url, &tool.sha256).with_context(|| what.clone())?;
            Target::new(&tool.target).with_context(|| what.clone())?;
            ensure!(!tool.files.is_empty() || !tool.libs.is_empty(), "{what}: lists no files");
            ensure!(!tool.license.trim().is_empty(), "{what}: no license");
            Expr::parse(&tool.license).with_context(|| format!("{what}: license"))?;
            ensure!(tool.source.starts_with("https://"), "{what}: source must be an https URL");
            ensure!(is_safe_name(&tool.name), "{what}: name must be a plain folder name");
            for pattern in tool.files.iter().chain(&tool.libs).chain(&tool.notices) {
                check_pattern(pattern).with_context(|| what.clone())?;
            }
            for component in &tool.component {
                Expr::parse(&component.license)
                    .with_context(|| format!("{what}: component {} license", component.name))?;
                ensure!(!component.files.is_empty(), "{what}: component {} lists no files", component.name);
                ensure!(
                    component.source.starts_with("https://"),
                    "{what}: component {} source must be an https URL",
                    component.name
                );
                for pattern in &component.files {
                    check_pattern(pattern).with_context(|| what.clone())?;
                }
            }
        }
        let mut seen = BTreeSet::new();
        for tool in &self.tool {
            for file in &tool.files {
                ensure!(
                    seen.insert((tool.target.as_str(), tool.name.as_str(), file.as_str())),
                    "{}: {file} is listed twice",
                    tool.label()
                );
            }
        }
        let mut seen = BTreeSet::new();
        for tool in &self.build_tool {
            let what = tool.label();
            ensure!(is_safe_name(&tool.name), "{what}: name must be a plain folder name");
            check_pin(&tool.url, &tool.sha256).with_context(|| what.clone())?;
            ensure!(!tool.hosts.is_empty(), "{what}: lists no hosts");
            ensure!(!tool.files.is_empty(), "{what}: lists no files");
            for host in &tool.hosts {
                let target = Target::new(host).with_context(|| what.clone())?;
                ensure!(seen.insert((host.as_str(), tool.name.as_str())), "{what}: a second {} for {host}", tool.name);
                if tool.build.is_some() {
                    ensure!(!target.is_windows(), "{what}: build scripts run only on Linux and macOS hosts");
                }
            }
            for pattern in &tool.files {
                check_pattern(pattern).with_context(|| what.clone())?;
            }
            if let Some(script) = &tool.build {
                check_pattern(script).with_context(|| format!("{what}: build"))?;
                ensure!(!tool.tree, "{what}: a built tool copies its files flat");
            }
        }
        for font in &self.source_font {
            check_pin(&font.url, &font.sha256).with_context(|| font.label())?;
            ensure!(is_safe_name(&font.output), "{}: output must be a plain file stem", font.label());
            ensure!(is_safe_name(&font.license_output), "{}: license_output must be a plain file name", font.label());
            ensure!(!font.unicodes.is_empty() && !font.features.is_empty(), "{}: empty subset", font.label());
        }
        Ok(())
    }
}

impl Lock {
    pub fn load(path: &Path) -> Result<Lock> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Lock::parse(&text).with_context(|| format!("checking {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Lock> {
        let table: toml::Table = toml::from_str(text).context("parsing")?;
        for key in table.keys() {
            ensure!(
                SECTIONS.contains(&key.as_str()),
                "unknown section {key:?} (expected one of {})",
                SECTIONS.map(|s| format!("[[{s}]]")).join(", ")
            );
        }
        let deps: DepsLock = toml::from_str(text).context("parsing")?;
        let packaging: Packaging = toml::from_str(text).context("parsing")?;
        let lock = Lock {
            deps,
            appimage_runtime: packaging.appimage_runtime,
            base_image: packaging.base_image,
            source: packaging.source,
        };
        lock.validate()?;
        Ok(lock)
    }

    fn validate(&self) -> Result<()> {
        self.deps.validate()?;
        let mut targets = BTreeSet::new();
        for runtime in &self.appimage_runtime {
            let what = runtime.label();
            check_pin(&runtime.url, &runtime.sha256).with_context(|| what.clone())?;
            let target = Target::new(&runtime.target).with_context(|| what.clone())?;
            ensure!(target.os()? == Os::Linux, "{what}: AppImages are Linux only");
            ensure!(targets.insert(&runtime.target), "{what}: a second runtime for {}", runtime.target);
            Expr::parse(&runtime.license).with_context(|| format!("{what}: license"))?;
            ensure!(runtime.source.starts_with("https://"), "{what}: source must be an https URL");
            for part in &runtime.part {
                Expr::parse(&part.license).with_context(|| format!("{what}: part {} license", part.name))?;
                ensure!(part.source.starts_with("https://"), "{what}: part {} source must be an https URL", part.name);
            }
        }
        let mut names = BTreeSet::new();
        for image in &self.base_image {
            let what = format!("base image {}", image.name);
            ensure!(is_safe_name(&image.name), "{what}: name must be a plain file name");
            ensure!(names.insert(&image.name), "{what} is listed twice");
            ImageRef::parse(&image.reference).with_context(|| what.clone())?;
            digest_hex(&image.digest).with_context(|| what.clone())?;
            ensure!(!image.platforms.is_empty(), "{what}: lists no platforms");
            for platform in &image.platforms {
                let parts: Vec<&str> = platform.split('/').collect();
                ensure!(
                    (2..=3).contains(&parts.len()) && parts.iter().all(|p| is_safe_name(p)),
                    "{what}: {platform:?} is not os/architecture[/variant]"
                );
            }
        }
        let mut names = BTreeSet::new();
        let mut files = BTreeSet::new();
        for source in &self.source {
            let what = source.label();
            check_pin(&source.url, &source.sha256).with_context(|| what.clone())?;
            ensure!(names.insert((&source.name, &source.version, source.archive_name())), "{what} is listed twice");
            ensure!(is_safe_name(&source.dir), "{what}: dir must be a plain folder name");
            let file = source.archive_name();
            ensure!(is_safe_name(&file), "{what}: file must be a plain file name");
            ensure!(files.insert((source.dir.clone(), file.clone())), "{what}: {}/{file} is listed twice", source.dir);
            Expr::parse(&source.license).with_context(|| format!("{what}: license"))?;
            ensure!(!source.covers.is_empty(), "{what}: covers nothing");
            for text in &source.covers {
                let covered = Covered::parse(text).with_context(|| what.clone())?;
                let used = self.deps.tool.iter().any(|t| covered.covers_tool(t))
                    || self.appimage_runtime.iter().any(|r| covered.covers_runtime(r))
                    || self.base_image.iter().any(|i| covered.covers_image(i));
                ensure!(used, "{what}: {text:?} matches nothing in the lock");
            }
        }
        // We distribute these in object form, so their corresponding source must ship too.
        for tool in &self.deps.tool {
            let copyleft = std::iter::once(&tool.license).chain(tool.component.iter().map(|c| &c.license));
            if copyleft.into_iter().any(|l| is_copyleft(l)) {
                ensure!(
                    !self.sources_for_tool(tool).is_empty(),
                    "{}: copyleft, but no [[source]] covers tool:{}@{}",
                    tool.label(),
                    tool.name,
                    tool.target
                );
            }
        }
        for runtime in &self.appimage_runtime {
            let copyleft = std::iter::once(&runtime.license).chain(runtime.part.iter().map(|p| &p.license));
            if copyleft.into_iter().any(|l| is_copyleft(l)) {
                ensure!(
                    !self.sources_for_runtime(runtime).is_empty(),
                    "{}: copyleft, but no [[source]] covers appimage-runtime@{}",
                    runtime.label(),
                    runtime.target
                );
            }
        }
        for image in &self.base_image {
            ensure!(
                self.source
                    .iter()
                    .any(|s| s.covers.iter().any(|c| Covered::parse(c).is_ok_and(|c| c.covers_image(image)))),
                "base image {}: no [[source]] covers base-image:{} (its Debian packages include glibc)",
                image.name,
                image.name
            );
        }
        Ok(())
    }

    /// The corresponding sources of a bundled program.
    pub fn sources_for_tool(&self, tool: &Tool) -> Vec<&Source> {
        self.sources_matching(|c| c.covers_tool(tool))
    }

    pub fn sources_for_runtime(&self, runtime: &AppImageRuntime) -> Vec<&Source> {
        self.sources_matching(|c| c.covers_runtime(runtime))
    }

    pub fn sources_for_image(&self, image: &BaseImage) -> Vec<&Source> {
        self.sources_matching(|c| c.covers_image(image))
    }

    fn sources_matching(&self, f: impl Fn(&Covered) -> bool) -> Vec<&Source> {
        self.source.iter().filter(|s| s.covers.iter().filter_map(|c| Covered::parse(c).ok()).any(|c| f(&c))).collect()
    }

    pub fn appimage_runtime_for(&self, target: &Target) -> Option<&AppImageRuntime> {
        self.appimage_runtime.iter().find(|r| r.target == target.triple())
    }

    pub fn base_image(&self, name: &str) -> Option<&BaseImage> {
        self.base_image.iter().find(|i| i.name == name)
    }
}

/// Whether an SPDX expression carries a GNU copyleft licence in any branch.
fn is_copyleft(license: &str) -> bool {
    Expr::parse(license).is_ok_and(|e| e.licenses().iter().any(|id| is_gnu_copyleft(id)))
}

/// `registry/repository:tag` split into its parts, with the registry's API endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub registry: String,
    pub repository: String,
    pub tag: String,
}

impl ImageRef {
    pub fn parse(reference: &str) -> Result<ImageRef> {
        let (name, tag) = match reference.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => (name, tag),
            _ => bail!("{reference:?}: name a tag (registry/repository:tag)"),
        };
        ensure!(!reference.contains('@'), "{reference:?}: give the digest separately");
        let (registry, repository) = name.split_once('/').context("give the registry (gcr.io/…)")?;
        ensure!(registry.contains('.') || registry.contains(':'), "{reference:?}: give the registry (gcr.io/…)");
        ensure!(
            !repository.is_empty()
                && repository.split('/').all(|p| !p.is_empty()
                    && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))),
            "{reference:?}: invalid repository"
        );
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_owned()
        };
        Ok(ImageRef { registry: registry.to_owned(), repository, tag: tag.to_owned() })
    }

    /// `https://<registry>/v2/<repository>`.
    pub fn api(&self) -> String {
        let host = if self.registry == "docker.io" { "registry-1.docker.io" } else { &self.registry };
        format!("https://{host}/v2/{}", self.repository)
    }
}

/// The hex part of `sha256:<hex>`.
pub fn digest_hex(digest: &str) -> Result<&str> {
    let hex = digest.strip_prefix("sha256:").with_context(|| format!("{digest:?} is not a sha256: digest"))?;
    ensure!(is_sha256(hex), "{digest:?} is not a sha256: digest");
    Ok(hex)
}

fn is_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn check_pin(url: &str, sha256: &str) -> Result<()> {
    ensure!(url.starts_with("https://"), "{url}: only https downloads are pinned");
    ensure!(!url.contains("/latest/"), "{url}: pin a release, not a moving latest link");
    ensure!(is_sha256(sha256), "{url}: sha256 must be 64 lowercase hex digits");
    Ok(())
}

fn check_pattern(pattern: &str) -> Result<()> {
    ensure!(
        !pattern.is_empty() && !pattern.starts_with('/') && !pattern.split('/').any(|c| c == ".." || c.is_empty()),
        "{pattern:?} must be a relative path inside the archive"
    );
    glob::Pattern::new(pattern).with_context(|| format!("{pattern:?} is not a valid glob"))?;
    Ok(())
}

/// A plain file or folder name that means the same on every OS (Debian versions use `+`, `~`).
pub(crate) fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '~'))
        && name != ".."
        && name != "."
}

/// `lockhash`: the first 12 hex digits of the lock's SHA-256, with
/// CRLF line ends read as LF so a Windows checkout names the same mirror release.
pub fn lockhash(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(lockhash_of(&bytes))
}

pub fn lockhash_of(bytes: &[u8]) -> String {
    let mut normalized = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        normalized.push(bytes[i]);
        i += 1;
    }
    crate::cache::sha256_bytes(&normalized)[..12].to_owned()
}

/// A `[[tool]]` or `[[source]]` entry rendered the way the lock writes it.
/// Fields keep their declaration order (a `toml::Table` would sort them).
pub fn render_entry<T: Serialize>(section: &str, entry: &T) -> Result<String> {
    Ok(toml::to_string(&BTreeMap::from([(section, [entry])]))?)
}

/// Replaces the `[[section]]` block that `identify` picks with `block`, or adds `block` after
/// the last block of that section. Comments and every other block stay as they are.
pub fn upsert_block(text: &str, section: &str, identify: &dyn Fn(&toml::Table) -> bool, block: &str) -> Result<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let header = |line: &str| -> Option<String> {
        let name = line.trim().strip_prefix("[[")?.strip_suffix("]]")?.trim();
        SECTIONS.contains(&name).then(|| name.to_owned())
    };
    let starts: Vec<(usize, String)> = lines.iter().enumerate().filter_map(|(i, l)| Some((i, header(l)?))).collect();
    let mut found = None;
    let mut last_of_section = None;
    for (k, (start, name)) in starts.iter().enumerate() {
        let next = starts.get(k + 1).map_or(lines.len(), |(i, _)| *i);
        // Comments and blank lines before the next header introduce that header.
        let mut end = next;
        while end > start + 1 && {
            let line = lines[end - 1].trim();
            line.is_empty() || line.starts_with('#')
        } {
            end -= 1;
        }
        if name != section {
            continue;
        }
        last_of_section = Some(end);
        let body: String = lines[*start..end].concat();
        let parsed: toml::Table =
            toml::from_str(&body).with_context(|| format!("parsing the block at line {}", start + 1))?;
        let entry = parsed.get(section).and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_table());
        if entry.is_some_and(identify) {
            ensure!(found.is_none(), "two [[{section}]] blocks match");
            found = Some((*start, end));
        }
    }
    let block = block.trim_end_matches('\n');
    let mut out = String::with_capacity(text.len() + block.len());
    match (found, last_of_section) {
        (Some((start, end)), _) => {
            out.push_str(&lines[..start].concat());
            out.push_str(block);
            out.push('\n');
            out.push_str(&lines[end..].concat());
        }
        (None, Some(end)) => {
            out.push_str(&lines[..end].concat());
            out.push('\n');
            out.push_str(block);
            out.push('\n');
            out.push_str(&lines[end..].concat());
        }
        (None, None) => {
            out.push_str(text.trim_end_matches('\n'));
            out.push_str("\n\n");
            out.push_str(block);
            out.push('\n');
        }
    }
    Lock::parse(&out).context("the updated lock")?;
    Ok(out)
}

/// Seconds since the Unix epoch of a TOML offset datetime (`2026-12-11T20:25:24Z`).
pub fn unix_seconds(datetime: &toml::value::Datetime) -> Result<i64> {
    let (Some(date), Some(time)) = (datetime.date, datetime.time) else {
        bail!("{datetime} needs a date and a time");
    };
    let offset_minutes = match datetime.offset {
        Some(toml::value::Offset::Z) => 0,
        Some(toml::value::Offset::Custom { minutes }) => i64::from(minutes),
        None => bail!("{datetime} needs a UTC offset (Z)"),
    };
    let days = days_from_civil(i64::from(date.year), i64::from(date.month), i64::from(date.day));
    let seconds = i64::from(time.hour) * 3600 + i64::from(time.minute) * 60 + i64::from(time.second.unwrap_or(0));
    Ok(days * 86_400 + seconds - offset_minutes * 60)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository_lock() -> Lock {
        Lock::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/deps.lock.toml")).unwrap()
    }

    #[test]
    fn the_repository_lock_is_valid() {
        let lock = repository_lock();
        for target in crate::workspace::RELEASE_TARGETS {
            let target = Target::new(target).unwrap();
            let names: BTreeSet<_> = lock.deps.tools_for(&target).iter().map(|t| t.name.as_str()).collect();
            assert_eq!(names, ["ffmpeg", "qpdf"].into_iter().collect(), "{target}");
            for tool in lock.deps.tools_for(&target) {
                assert!(!lock.sources_for_tool(tool).is_empty(), "{} has no corresponding source", tool.label());
            }
            if target.os().unwrap() == Os::Linux {
                assert!(lock.appimage_runtime_for(&target).is_some(), "{target} has no AppImage runtime");
            }
        }
        assert_eq!(lock.deps.source_font.len(), 2);
        let image = lock.base_image("distroless-cc").expect("the OCI base image");
        assert!(
            image.platforms.contains(&"linux/amd64".to_owned()) && image.platforms.contains(&"linux/arm64".to_owned())
        );
        // Every build host that compiles an x86 target has NASM; WiX packages both MSIs.
        for host in
            ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin", "x86_64-apple-darwin"]
        {
            let host = Target::new(host).unwrap();
            assert!(lock.deps.build_tools_for(&host).iter().any(|t| t.name == "nasm" && t.on_path), "{host}");
        }
        let windows = Target::new("x86_64-pc-windows-msvc").unwrap();
        let names: BTreeSet<_> = lock.deps.build_tools_for(&windows).iter().map(|t| t.name.as_str()).collect();
        assert!(["wix", "wix-util", "wix-ui"].iter().all(|n| names.contains(n)), "{names:?}");
        // Build scripts exist where the lock says.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for tool in &lock.deps.build_tool {
            if let Some(script) = &tool.build {
                assert!(root.join(script).is_file(), "{script}");
            }
        }
    }

    /// The commented D7 blocks (BtbN gpl-shared for Windows), uncommented.
    fn d7_tools() -> Vec<Tool> {
        let text =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/deps.lock.toml")).unwrap();
        let start = text.find("\n# [[tool]]").expect("the commented D7 blocks") + 1;
        let blocks: String = text[start..]
            .lines()
            .take_while(|l| l.starts_with('#'))
            .map(|l| format!("{}\n", l.strip_prefix("# ").unwrap_or(l.trim_start_matches('#'))))
            .collect();
        #[derive(Deserialize)]
        struct Blocks {
            tool: Vec<Tool>,
        }
        toml::from_str::<Blocks>(&blocks).unwrap().tool
    }

    /// D7 is a lock change only: the gpl-shared blocks replace the
    /// Windows gpl ones, and the lock stays valid with the same corresponding source.
    #[test]
    fn the_d7_switch_is_a_lock_change_only() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/deps.lock.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        let before = repository_lock();
        let tools = d7_tools();
        assert_eq!(tools.len(), 2);
        for tool in &tools {
            assert!(tool.url.contains("-gpl-shared-8.1.zip") && tool.files.contains(&"bin/*.dll".to_owned()));
            let same = |t: &toml::Table| {
                t.get("name").and_then(|v| v.as_str()) == Some(tool.name.as_str())
                    && t.get("target").and_then(|v| v.as_str()) == Some(tool.target.as_str())
            };
            text = upsert_block(&text, "tool", &same, &render_entry("tool", tool).unwrap()).unwrap();
        }
        let after = Lock::parse(&text).unwrap();
        assert_eq!(after.deps.tool.len(), before.deps.tool.len());
        for target in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
            let target = Target::new(target).unwrap();
            let ffmpeg = after.deps.tools_for(&target).into_iter().find(|t| t.name == "ffmpeg").unwrap();
            assert!(ffmpeg.url.contains("gpl-shared"), "{}", ffmpeg.url);
            let old = before.deps.tools_for(&target).into_iter().find(|t| t.name == "ffmpeg").unwrap();
            let names = |lock: &Lock, tool: &Tool| -> Vec<String> {
                lock.sources_for_tool(tool).iter().map(|s| s.archive_name()).collect()
            };
            assert_eq!(names(&after, ffmpeg), names(&before, old));
        }
    }

    #[test]
    fn rejects_unpinned_and_escaping_entries() {
        assert!(check_pin("http://x/a.zip", &"a".repeat(64)).is_err());
        assert!(check_pin("https://x/releases/latest/a.zip", &"a".repeat(64)).is_err());
        assert!(check_pin("https://x/a.zip", "ABC").is_err());
        assert!(check_pin("https://x/a.zip", &"0".repeat(64)).is_ok());
        assert!(check_pattern("../etc/passwd").is_err());
        assert!(check_pattern("/bin/sh").is_err());
        assert!(check_pattern("bin//x").is_err());
        assert!(check_pattern("lib/*").is_ok());
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn minimal(extra: &str) -> String {
        format!(
            r#"
[[tool]]
name = "ffmpeg"
target = "x86_64-unknown-linux-gnu"
version = "8"
url = "https://example.org/ffmpeg.tar.xz"
sha256 = "{SHA}"
files = ["bin/ffmpeg"]
license = "GPL-3.0-or-later"
source = "https://example.org/src"
{extra}"#
        )
    }

    fn source(covers: &str) -> String {
        format!(
            r#"
[[source]]
name = "FFmpeg"
version = "8"
url = "https://example.org/ffmpeg-8.tar.xz"
sha256 = "{SHA}"
license = "GPL-3.0-or-later"
dir = "ffmpeg"
covers = [{covers}]
"#
        )
    }

    #[test]
    fn copyleft_programs_need_their_corresponding_source() {
        let err = format!("{:#}", Lock::parse(&minimal("")).unwrap_err());
        assert!(err.contains("no [[source]] covers tool:ffmpeg@x86_64-unknown-linux-gnu"), "{err}");
        let lock = Lock::parse(&minimal(&source(r#""tool:ffmpeg@*-linux-gnu""#))).unwrap();
        assert_eq!(lock.sources_for_tool(&lock.deps.tool[0]).len(), 1);
        // A selector that matches nothing is stale, not harmless.
        let err =
            format!("{:#}", Lock::parse(&minimal(&source(r#""tool:ffmpeg@*-linux-gnu", "tool:qpdf@*""#))).unwrap_err());
        assert!(err.contains("\"tool:qpdf@*\" matches nothing"), "{err}");
        let err = format!("{:#}", Lock::parse(&minimal(&source(r#""ffmpeg""#))).unwrap_err());
        assert!(err.contains("expected tool:<name>@<target glob>"), "{err}");
    }

    #[test]
    fn unknown_sections_and_fields_are_errors() {
        let err = format!("{:#}", Lock::parse(&format!("{}\n[[tools]]\nname = \"x\"\n", minimal(""))).unwrap_err());
        assert!(err.contains("unknown section \"tools\""), "{err}");
        let err = format!("{:#}", Lock::parse(&minimal("colour = \"blue\"\n")).unwrap_err());
        assert!(err.contains("colour"), "{err}");
    }

    #[test]
    fn image_references_and_digests_parse() {
        let r = ImageRef::parse("gcr.io/distroless/cc-debian13:nonroot").unwrap();
        assert_eq!(
            (r.registry.as_str(), r.repository.as_str(), r.tag.as_str()),
            ("gcr.io", "distroless/cc-debian13", "nonroot")
        );
        assert_eq!(r.api(), "https://gcr.io/v2/distroless/cc-debian13");
        let r = ImageRef::parse("docker.io/ubuntu:26.04").unwrap();
        assert_eq!(r.api(), "https://registry-1.docker.io/v2/library/ubuntu");
        assert!(ImageRef::parse("ubuntu:26.04").is_err(), "the registry is explicit");
        assert!(ImageRef::parse("gcr.io/distroless/cc").is_err(), "a tag is required");
        assert_eq!(digest_hex(&format!("sha256:{SHA}")).unwrap(), SHA);
        assert!(digest_hex(SHA).is_err());
    }

    #[test]
    fn lockhash_ignores_line_endings() {
        assert_eq!(lockhash_of(b"a = 1\r\nb = 2\r\n"), lockhash_of(b"a = 1\nb = 2\n"));
        assert_eq!(lockhash_of(b"a = 1\n").len(), 12);
        assert_ne!(lockhash_of(b"a = 1\n"), lockhash_of(b"a = 2\n"));
        // \r alone is content, not a line end.
        assert_ne!(lockhash_of(b"a\rb"), lockhash_of(b"ab"));
    }

    #[test]
    fn blocks_are_replaced_in_place_and_comments_survive() {
        let text = format!("# header\n{}\n# Sources -----\n{}# trailing\n", minimal(""), source(r#""tool:ffmpeg@*""#));
        let lock = Lock::parse(&text).unwrap();
        let mut tool = lock.deps.tool[0].clone();
        tool.version = "9".into();
        tool.sha256 = "f".repeat(64);
        let block = render_entry("tool", &tool).unwrap();
        let same = |t: &toml::Table| t.get("name").and_then(|v| v.as_str()) == Some("ffmpeg");
        let updated = upsert_block(&text, "tool", &same, &block).unwrap();
        assert!(updated.starts_with("# header\n"));
        assert!(updated.contains("source = \"https://example.org/src\"\n\n# Sources -----\n\n[[source]]"), "{updated}");
        assert!(!updated.contains("= []"), "empty fields are left out: {updated}");
        assert!(updated.ends_with("# trailing\n"));
        let reparsed = Lock::parse(&updated).unwrap();
        assert_eq!((reparsed.deps.tool.len(), reparsed.deps.tool[0].version.as_str()), (1, "9"));
        // An entry nobody matches is added after the last block of its section.
        let mut other = tool.clone();
        other.target = "aarch64-unknown-linux-gnu".into();
        let block = render_entry("tool", &other).unwrap();
        let none = |_: &toml::Table| false;
        let added = upsert_block(&updated, "tool", &none, &block).unwrap();
        let reparsed = Lock::parse(&added).unwrap();
        assert_eq!(reparsed.deps.tool.len(), 2);
        assert!(added.find("aarch64").unwrap() < added.find("# Sources").unwrap());
    }

    #[test]
    fn toml_datetimes_convert_to_unix_time() {
        let dt: toml::value::Datetime = "2026-12-11T20:25:24Z".parse().unwrap();
        // 3879865524 is the same instant in the 1904-based font clock.
        assert_eq!(unix_seconds(&dt).unwrap(), 3_879_865_524 - 2_082_844_800);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }
}
