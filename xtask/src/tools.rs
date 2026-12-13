//! The bundled-tools folder for one target, prepared from the cache:
//!
//! ```text
//! <target-dir>/lighter-tools/<triple>/
//!   ffmpeg/ffmpeg[.exe] ffprobe[.exe] LICENSE…
//!   qpdf/qpdf[.exe] (+ DLLs on Windows) LICENSE… [COMPONENTS.txt]
//!   lib/…            shared libraries found through `$ORIGIN/../lib` (Linux, macOS)
//! ```
//!
//! The layout is what installers ship as `tools/` and what `lighter_core::tools::ToolLocator`
//! searches. A stamp records what was extracted, so unchanged pins are not extracted again.
//!
//! The same applies to what the packaging commands use but never ship: the build tools of the
//! host (`<target-dir>/lighter-build-tools/<host>/`: NASM, WiX), the AppImage runtime, and the
//! OCI base image as an image layout (`<target-dir>/lighter-oci/<name>/`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::archive::{self, Rule};
use crate::cache::{Cache, hex, sha256_bytes, sha256_file, url_file_name};
use crate::lock::{BaseImage, BuildTool, DepsLock, ImageRef, Lock, Pinned, Tool, digest_hex};
use crate::notices;
use crate::ui;
use crate::workspace::{Target, Workspace, replace_dir};

/// Bump when the extraction layout changes, so stamps from older xtasks are redone.
const LAYOUT_VERSION: u32 = 1;
const STAMP: &str = ".xtask-stamp.json";

/// One file of the prepared folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolFile {
    /// Relative to the folder, `/`-separated (`qpdf/qpdf.exe`, `lib/libqpdf.so.30`).
    pub path: String,
    /// The tool (lock `name`) it belongs to.
    pub tool: String,
    /// Path inside the archive (after `strip`); empty for files xtask writes.
    pub member: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Stamp {
    key: String,
    files: Vec<ToolFile>,
}

#[derive(Debug, Clone)]
pub struct PreparedTools {
    pub dir: PathBuf,
    pub target: Target,
    pub tools: Vec<Tool>,
    pub files: Vec<ToolFile>,
}

impl PreparedTools {
    pub fn files_of<'a>(&'a self, tool: &'a str) -> impl Iterator<Item = &'a ToolFile> + 'a {
        self.files.iter().filter(move |f| f.tool == tool)
    }

    /// Copies exactly the extracted files (not whatever else the folder may hold) to `dest`,
    /// checking each against the digest recorded at extraction. Relative links stay links on
    /// Unix (`lib/libqpdf.so.30`).
    pub fn copy_to(&self, dest: &Path) -> Result<()> {
        for file in &self.files {
            let from = self.dir.join(&file.path);
            let to = dest.join(&file.path);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
            }
            let digest = copy_verified(&from, &to)?;
            if digest != file.sha256 {
                bail!(
                    "{} changed after it was extracted; run `cargo xtask fetch-deps --target {}` to restore it",
                    from.display(),
                    self.target
                );
            }
        }
        Ok(())
    }
}

/// Copies one file (recreating a symbolic link on Unix) and returns the SHA-256 of its content.
fn copy_verified(from: &Path, to: &Path) -> Result<String> {
    #[cfg(unix)]
    if std::fs::symlink_metadata(from).with_context(|| format!("reading {}", from.display()))?.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
            .with_context(|| format!("linking {}", to.display()))?;
        // The link's own target is copied (and checked) as a file of its own.
        return sha256_file(from);
    }
    let mut input = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut output = std::fs::File::create(to).with_context(|| format!("creating {}", to.display()))?;
    let mut hasher = Hashing { inner: &mut output, hasher: sha2::Sha256::default() };
    std::io::copy(&mut input, &mut hasher)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    let digest = hex(&sha2::Digest::finalize(hasher.hasher));
    #[cfg(unix)]
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())?;
    Ok(digest)
}

/// A writer that hashes what passes through it.
struct Hashing<'a, W: std::io::Write> {
    inner: &'a mut W,
    hasher: sha2::Sha256,
}

impl<W: std::io::Write> std::io::Write for Hashing<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        sha2::Digest::update(&mut self.hasher, &buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// How thoroughly an existing tools folder is checked before it is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    /// Every recorded file is present with its size (fast; for builds).
    IfPresent,
    /// Every recorded file also has its recorded SHA-256 (`fetch-deps`, the repair command).
    IfIntact,
}

/// Prepares (or reuses) the tools folder for `target`. With `online`, missing archives are
/// downloaded first; otherwise they must already be cached.
pub fn prepare(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    target: &Target,
    online: bool,
) -> Result<PreparedTools> {
    prepare_checked(workspace, lock, cache, target, online, Reuse::IfPresent)
}

/// [`prepare`] with an explicit reuse check.
pub fn prepare_checked(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    target: &Target,
    online: bool,
    reuse: Reuse,
) -> Result<PreparedTools> {
    let tools: Vec<Tool> = lock.tools_for(target).into_iter().cloned().collect();
    if tools.is_empty() {
        bail!("packaging/deps.lock.toml pins no bundled tools for {target}");
    }
    let dir = workspace.tools_dir(target);
    let key = sha256_bytes(format!("{LAYOUT_VERSION}\n{}", serde_json::to_string(&tools)?).as_bytes());
    if let Some(files) = current_stamp(&dir, &key, reuse) {
        ui::status("Fresh", format!("bundled tools for {target} ({})", ui::path(&dir)));
        return Ok(PreparedTools { dir, target: target.clone(), tools, files });
    }

    let staging = dir.with_file_name(format!("{}.partial", target.triple()));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    let mut files = Vec::new();
    for tool in &tools {
        let archive = cache.get(tool, online)?;
        ui::status("Extracting", tool.label());
        let tool_dir = staging.join(&tool.name);
        let lib_dir = staging.join("lib");
        let mut rules: Vec<Rule> = Vec::new();
        rules.extend(tool.files.iter().map(|p| Rule { pattern: p.clone(), dir: tool_dir.clone() }));
        rules.extend(tool.libs.iter().map(|p| Rule { pattern: p.clone(), dir: lib_dir.clone() }));
        rules.extend(tool.notices.iter().map(|p| Rule { pattern: p.clone(), dir: tool_dir.clone() }));
        let extracted = archive::extract(&archive, &tool.strip, &rules)
            .with_context(|| format!("extracting {} from {}", tool.label(), archive.display()))?;
        for item in extracted {
            files.push(describe(&staging, &item.dest, &tool.name, &item.member)?);
        }
        for (name, text) in notices::tool_license_files(tool)? {
            let path = tool_dir.join(&name);
            if path.exists() {
                // Several archives of one tool (macOS FFmpeg ships ffmpeg and ffprobe apart)
                // write the same texts; anything else would silently replace archive content.
                if std::fs::read_to_string(&path).is_ok_and(|existing| existing == text) {
                    continue;
                }
                bail!("{}: {name} exists in the archive and would be overwritten", tool.label());
            }
            std::fs::create_dir_all(&tool_dir)?;
            std::fs::write(&path, text)?;
            files.push(describe(&staging, &path, &tool.name, "")?);
        }
        for component in &tool.component {
            let patterns: Vec<glob::Pattern> =
                component.files.iter().map(|p| glob::Pattern::new(p)).collect::<Result<_, _>>()?;
            let matched = files.iter().any(|f| f.tool == tool.name && patterns.iter().any(|p| p.matches(&f.member)));
            if !matched {
                bail!("{}: component {} matches no extracted file", tool.label(), component.name);
            }
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let stamp = Stamp { key, files: files.clone() };
    std::fs::write(staging.join(STAMP), serde_json::to_vec_pretty(&stamp)?)?;
    replace_dir(&staging, &dir)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    ui::status(
        "Prepared",
        format!("bundled tools for {target}: {} files, {} ({})", files.len(), ui::bytes(total), ui::path(&dir)),
    );
    Ok(PreparedTools { dir, target: target.clone(), tools, files })
}

fn describe(root: &Path, path: &Path, tool: &str, member: &str) -> Result<ToolFile> {
    let rel = path.strip_prefix(root).context("extracted outside the tools folder")?;
    let rel = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    Ok(ToolFile {
        path: rel,
        tool: tool.to_owned(),
        member: member.to_owned(),
        sha256: sha256_file(path)?,
        size: std::fs::metadata(path)?.len(),
    })
}

fn current_stamp(dir: &Path, key: &str, reuse: Reuse) -> Option<Vec<ToolFile>> {
    let stamp: Stamp = serde_json::from_slice(&std::fs::read(dir.join(STAMP)).ok()?).ok()?;
    if stamp.key != key {
        return None;
    }
    let intact = stamp.files.iter().all(|f| {
        let path = dir.join(&f.path);
        std::fs::metadata(&path).is_ok_and(|m| m.len() == f.size)
            && (reuse == Reuse::IfPresent || sha256_file(&path).is_ok_and(|d| d == f.sha256))
    });
    intact.then_some(stamp.files)
}

/// The WiX tool and the extensions the installers use (`-ext <path>`).
pub const WIX: &str = "wix";
pub const WIX_EXTENSIONS: [&str; 2] = ["wix-util", "wix-ui"];

/// Build-time tools the host puts on `PATH` while building (NASM), prepared from the cache.
/// Returns the folders to put on `PATH`.
pub fn prepare_build_tools(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    online: bool,
) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for tool in lock.build_tools_for(&workspace.host).into_iter().filter(|t| t.on_path) {
        dirs.push(prepare_build_tool(workspace, tool, cache, online)?);
    }
    Ok(dirs)
}

/// Every build tool pinned for the host (`fetch-deps`), whether or not it goes on `PATH`.
pub fn prepare_all_build_tools(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    online: bool,
) -> Result<Vec<PathBuf>> {
    lock.build_tools_for(&workspace.host).into_iter().map(|t| prepare_build_tool(workspace, t, cache, online)).collect()
}

/// The folder of one pinned build tool, by lock name.
pub fn build_tool_dir(
    workspace: &Workspace,
    lock: &DepsLock,
    cache: &Cache,
    name: &str,
    online: bool,
) -> Result<PathBuf> {
    let host = &workspace.host;
    let tool = lock
        .build_tools_for(host)
        .into_iter()
        .find(|t| t.name == name)
        .with_context(|| format!("packaging/deps.lock.toml pins no {name} for build hosts of type {host}"))?;
    prepare_build_tool(workspace, tool, cache, online)
}

/// WiX, ready to run: `wix.exe` and the extension DLLs to pass with `-ext`.
#[derive(Debug, Clone)]
pub struct Wix {
    pub exe: PathBuf,
    pub extensions: Vec<PathBuf>,
    pub version: String,
}

pub fn wix(workspace: &Workspace, lock: &DepsLock, cache: &Cache, online: bool) -> Result<Wix> {
    let dir = build_tool_dir(workspace, lock, cache, WIX, online)?;
    let version = lock.build_tool.iter().find(|t| t.name == WIX).map(|t| t.version.clone()).unwrap_or_default();
    let mut extensions = Vec::new();
    for name in WIX_EXTENSIONS {
        let ext_dir = build_tool_dir(workspace, lock, cache, name, online)?;
        let dll = std::fs::read_dir(&ext_dir)
            .with_context(|| format!("reading {}", ext_dir.display()))?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".wixext.dll")))
            .with_context(|| format!("{} holds no .wixext.dll", ext_dir.display()))?;
        extensions.push(dll);
    }
    Ok(Wix { exe: dir.join("wix.exe"), extensions, version })
}

fn prepare_build_tool(workspace: &Workspace, tool: &BuildTool, cache: &Cache, online: bool) -> Result<PathBuf> {
    let dir = workspace.build_tools_dir().join(&tool.name);
    let script = match &tool.build {
        Some(script) => {
            let path = workspace.root.join(script);
            std::fs::read(&path).with_context(|| format!("{}: reading {}", tool.label(), path.display()))?
        }
        None => Vec::new(),
    };
    let key = sha256_bytes(
        format!(
            "{LAYOUT_VERSION}\n{}\n{}\n{:?}\n{}\n{}",
            tool.sha256,
            tool.strip,
            tool.files,
            tool.tree,
            sha256_bytes(&script)
        )
        .as_bytes(),
    );
    if current_stamp(&dir, &key, Reuse::IfPresent).is_some() {
        return Ok(dir);
    }
    let archive = cache.get(tool, online)?;
    let staging = dir.with_file_name(format!("{}.partial", tool.name));
    if staging.exists() {
        std::fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    std::fs::create_dir_all(&staging)?;
    let kind = archive_kind(&tool.url)?;
    let files = if let Some(script) = &tool.build {
        build_from_source(workspace, tool, &archive, kind, script, &staging)?
    } else {
        extract_tool(&archive, kind, &tool.strip, &tool.files, tool.tree, &staging, &tool.name)
            .with_context(|| format!("extracting {} from {}", tool.label(), archive.display()))?
    };
    std::fs::write(staging.join(STAMP), serde_json::to_vec_pretty(&Stamp { key, files })?)?;
    replace_dir(&staging, &dir)?;
    ui::status("Prepared", format!("{} ({})", tool.label(), ui::path(&dir)));
    Ok(dir)
}

/// The archive type of a download; NuGet packages are zip files.
fn archive_kind(url: &str) -> Result<archive::Kind> {
    if url_file_name(url).to_ascii_lowercase().ends_with(".nupkg") {
        Ok(archive::Kind::Zip)
    } else {
        archive::Kind::of(&url_file_name(url))
    }
}

/// Extracts a tool: the members matching `files`, flat, or with `tree` every member below
/// `strip` at its own path. Each pattern must match, so a changed upstream layout fails here.
fn extract_tool(
    archive: &Path,
    kind: archive::Kind,
    strip: &str,
    files: &[String],
    tree: bool,
    dest: &Path,
    tool: &str,
) -> Result<Vec<ToolFile>> {
    let patterns = files.iter().map(|p| glob::Pattern::new(p)).collect::<Result<Vec<_>, _>>()?;
    let mut matched = vec![false; patterns.len()];
    let mut out = Vec::new();
    let mut written = std::collections::BTreeSet::new();
    archive::for_each(archive, kind, strip, &mut |member, reader| {
        let hits: Vec<usize> = (0..patterns.len()).filter(|&i| patterns[i].matches(&member.path)).collect();
        for &i in &hits {
            matched[i] = true;
        }
        let rel = if tree {
            member.path.clone()
        } else if hits.is_empty() {
            return Ok(());
        } else {
            member.path.rsplit('/').next().unwrap_or(&member.path).to_owned()
        };
        let archive::MemberKind::File { mode } = &member.kind else {
            bail!("{}: {} is a link; build tools are plain files", archive.display(), member.path);
        };
        let mode = *mode;
        ensure_relative(&rel)?;
        if !written.insert(rel.clone()) {
            bail!("{}: two members would be written to {rel}", archive.display());
        }
        let path = dest.join(&rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        std::io::copy(reader, &mut file).with_context(|| format!("writing {}", path.display()))?;
        drop(file);
        set_executable(&path, mode)?;
        out.push(describe(dest, &path, tool, &member.path)?);
        Ok(())
    })?;
    if let Some(i) = matched.iter().position(|m| !m) {
        bail!("{}: nothing matches {:?} (after strip {:?})", archive.display(), files[i], strip);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn ensure_relative(path: &str) -> Result<()> {
    if path.is_empty() || path.starts_with('/') || path.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        bail!("{path:?} is not a plain relative path");
    }
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if mode.is_some_and(|m| m & 0o111 != 0) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_: &Path, _: Option<u32>) -> Result<()> {
    Ok(())
}

/// Builds a tool from its pinned source archive with the lock's script (`sh <script> <src>
/// <out>`), offline, and keeps the `files` the script leaves in `<out>`.
fn build_from_source(
    workspace: &Workspace,
    tool: &BuildTool,
    archive: &Path,
    kind: archive::Kind,
    script: &str,
    staging: &Path,
) -> Result<Vec<ToolFile>> {
    let work = workspace.scratch_dir(&format!("build-tool-{}", tool.name));
    if work.exists() {
        std::fs::remove_dir_all(&work).with_context(|| format!("removing {}", work.display()))?;
    }
    let src = work.join("src");
    std::fs::create_dir_all(&src)?;
    extract_tool(archive, kind, &tool.strip, &[], true, &src, &tool.name)?;
    ui::status("Building", format!("{} from source", tool.label()));
    let script = workspace.root.join(script);
    let log = work.join("build.log");
    let status = std::process::Command::new("sh")
        .arg(&script)
        .arg(&src)
        .arg(staging)
        .current_dir(&src)
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(&log)?)
        .stderr(std::fs::File::create(work.join("build.err"))?)
        .status()
        .with_context(|| format!("running sh {}", script.display()))?;
    if !status.success() {
        let tail = |name: &str| {
            let text = std::fs::read_to_string(work.join(name)).unwrap_or_default();
            text.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
        };
        bail!(
            "building {} failed ({status}); a C compiler and make are needed:\n{}\n{}",
            tool.label(),
            tail("build.log"),
            tail("build.err")
        );
    }
    let mut files = Vec::new();
    for name in &tool.files {
        let path = staging.join(name);
        if !path.is_file() {
            bail!("{}: the build left no {name}", tool.label());
        }
        files.push(describe(staging, &path, &tool.name, "")?);
    }
    std::fs::remove_dir_all(&work).with_context(|| format!("removing {}", work.display()))?;
    Ok(files)
}

/// The prepared build-tool folders, without touching the cache (for builds that only use
/// them when present).
pub fn existing_build_tool_dirs(workspace: &Workspace, lock: &DepsLock) -> Vec<PathBuf> {
    lock.build_tools_for(&workspace.host)
        .iter()
        .filter(|t| t.on_path)
        .map(|t| workspace.build_tools_dir().join(&t.name))
        .filter(|dir| dir.join(STAMP).is_file())
        .collect()
}

/// The verified AppImage type2 runtime for `target`, straight from the cache (it is written in
/// front of the squashfs as is).
pub fn appimage_runtime(lock: &Lock, cache: &Cache, target: &Target, online: bool) -> Result<PathBuf> {
    let runtime = lock
        .appimage_runtime_for(target)
        .with_context(|| format!("packaging/deps.lock.toml pins no AppImage runtime for {target}"))?;
    cache.get(runtime, online)
}

const OCI_INDEX: &str =
    "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json";
const OCI_MANIFEST: &str =
    "application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// One content-addressed file of a pinned OCI image: the index, a platform manifest, a config
/// or a layer. Only the index digest is in the lock; the others come from the documents that
/// name them, so each is as pinned as the index.
#[derive(Debug, Clone)]
pub struct OciBlob {
    url: String,
    sha256: String,
    accept: Option<&'static str>,
    name: String,
    label: String,
}

impl Pinned for OciBlob {
    fn url(&self) -> &str {
        &self.url
    }
    fn sha256(&self) -> &str {
        &self.sha256
    }
    fn label(&self) -> String {
        self.label.clone()
    }
    fn fetch_command(&self) -> String {
        "cargo xtask fetch-deps --all".to_owned()
    }
    fn file_name(&self) -> String {
        self.name.clone()
    }
    fn accept(&self) -> Option<&str> {
        self.accept
    }
}

/// The verified files of a pinned base image for its lock platforms, downloading what is
/// missing when `online`. The index comes first.
pub fn base_image_blobs(image: &BaseImage, cache: &Cache, online: bool) -> Result<Vec<(OciBlob, PathBuf)>> {
    let reference = ImageRef::parse(&image.reference)?;
    let api = reference.api();
    let blob = |kind: &str, digest: &str, accept: Option<&'static str>, ext: &str| -> Result<OciBlob> {
        let hex = digest_hex(digest)?.to_owned();
        let url = match accept {
            Some(_) => format!("{api}/manifests/{digest}"),
            None => format!("{api}/blobs/{digest}"),
        };
        Ok(OciBlob {
            url,
            sha256: hex,
            accept,
            name: format!("{}-{kind}.{ext}", image.name),
            label: format!("{} {kind} {}", image.reference, &digest[..19.min(digest.len())]),
        })
    };
    let index = blob("index", &image.digest, Some(OCI_INDEX), "json")?;
    let index_path = cache.get(&index, online)?;
    let document: serde_json::Value = serde_json::from_slice(&std::fs::read(&index_path)?)
        .with_context(|| format!("{}: the pinned index is not JSON", image.reference))?;
    let mut out = vec![(index, index_path)];
    for platform in &image.platforms {
        let manifest = document["manifests"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| platform_matches(platform, &m["platform"]))
            .with_context(|| format!("{}@{}: no {platform} manifest", image.reference, image.digest))?;
        let digest = manifest["digest"].as_str().context("manifest without digest")?;
        let kind = format!("manifest-{}", platform.replace('/', "-"));
        let item = blob(&kind, digest, Some(OCI_MANIFEST), "json")?;
        let path = cache.get(&item, online)?;
        let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        out.push((item, path));
        let config = manifest["config"]["digest"].as_str().context("manifest without config")?;
        let item = blob(&format!("config-{}", platform.replace('/', "-")), config, None, "json")?;
        let path = cache.get(&item, online)?;
        out.push((item, path));
        for layer in manifest["layers"].as_array().into_iter().flatten() {
            let digest = layer["digest"].as_str().context("layer without digest")?;
            let ext = if layer["mediaType"].as_str().is_some_and(|m| m.ends_with("gzip")) { "tar.gz" } else { "tar" };
            let item = blob("layer", digest, None, ext)?;
            let path = cache.get(&item, online)?;
            out.push((item, path));
        }
    }
    Ok(out)
}

/// `linux/arm64` matches `{"os":"linux","architecture":"arm64","variant":"v8"}`; a given
/// variant must match too.
fn platform_matches(wanted: &str, platform: &serde_json::Value) -> bool {
    let mut parts = wanted.split('/');
    let (os, arch, variant) = (parts.next(), parts.next(), parts.next());
    platform["os"].as_str() == os
        && platform["architecture"].as_str() == arch
        && variant.is_none_or(|v| platform["variant"].as_str() == Some(v))
}

/// A pinned base image as an OCI image layout under `<target-dir>/lighter-oci/<name>/`, for
/// `docker buildx build --build-context <name>=oci-layout://<dir>@<digest>` without a registry.
#[derive(Debug, Clone)]
pub struct OciLayout {
    pub dir: PathBuf,
    /// `sha256:<hex>` of the image index, as pinned.
    pub digest: String,
    pub reference: String,
}

pub fn base_image_layout(
    workspace: &Workspace,
    lock: &Lock,
    cache: &Cache,
    name: &str,
    online: bool,
) -> Result<OciLayout> {
    let image = lock.base_image(name).with_context(|| format!("packaging/deps.lock.toml pins no base image {name}"))?;
    let blobs = base_image_blobs(image, cache, online)?;
    let dir = workspace.target_dir.join("lighter-oci").join(name);
    let staging = dir.with_file_name(format!("{name}.partial"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    let blob_dir = staging.join("blobs").join("sha256");
    std::fs::create_dir_all(&blob_dir)?;
    for (item, path) in &blobs {
        let dest = blob_dir.join(&item.sha256);
        if !dest.exists() {
            std::fs::copy(path, &dest).with_context(|| format!("copying {}", path.display()))?;
        }
    }
    let (index, index_path) = &blobs[0];
    let document: serde_json::Value = serde_json::from_slice(&std::fs::read(index_path)?)?;
    let media_type = document["mediaType"].as_str().unwrap_or("application/vnd.oci.image.index.v1+json");
    let tag = ImageRef::parse(&image.reference)?.tag;
    let layout = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{
            "mediaType": media_type,
            "digest": format!("sha256:{}", index.sha256),
            "size": std::fs::metadata(index_path)?.len(),
            "annotations": {
                "org.opencontainers.image.ref.name": tag,
                "io.containerd.image.name": image.reference,
            },
        }],
    });
    std::fs::write(staging.join("index.json"), serde_json::to_vec_pretty(&layout)?)?;
    std::fs::write(staging.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    replace_dir(&staging, &dir)?;
    Ok(OciLayout { dir, digest: image.digest.clone(), reference: image.reference.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(dir: &Path, files: &[(&str, &[u8])]) -> PreparedTools {
        let mut out = Vec::new();
        for (path, data) in files {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, data).unwrap();
            out.push(describe(dir, &full, "qpdf", path).unwrap());
        }
        PreparedTools {
            dir: dir.to_path_buf(),
            target: Target::new("x86_64-pc-windows-msvc").unwrap(),
            tools: Vec::new(),
            files: out,
        }
    }

    #[test]
    fn dist_copies_only_verified_extracted_files() {
        let root = crate::testutil::dir("tools-copy");
        let src = root.join("tools");
        let tools = prepared(&src, &[("qpdf/qpdf.exe", b"exe"), ("qpdf/qpdf30.dll", b"dll")]);
        std::fs::write(src.join("qpdf/stray.log"), b"written by a test run").unwrap();
        std::fs::write(src.join(STAMP), b"{}").unwrap();
        tools.copy_to(&root.join("dist")).unwrap();
        assert_eq!(std::fs::read(root.join("dist/qpdf/qpdf.exe")).unwrap(), b"exe");
        assert!(!root.join("dist/qpdf/stray.log").exists(), "only extracted files ship");
        assert!(!root.join("dist").join(STAMP).exists());
        // A same-size change after extraction is caught, with the command that repairs it.
        std::fs::write(src.join("qpdf/qpdf.exe"), b"EXE").unwrap();
        let err = tools.copy_to(&root.join("dist2")).unwrap_err().to_string();
        assert!(err.contains("changed after it was extracted") && err.contains("fetch-deps --target"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn library_links_ship_as_links() {
        let root = crate::testutil::dir("tools-links");
        let src = root.join("tools");
        std::fs::create_dir_all(src.join("lib")).unwrap();
        std::fs::write(src.join("lib/libqpdf.so.30.4.3"), b"elf").unwrap();
        std::os::unix::fs::symlink("libqpdf.so.30.4.3", src.join("lib/libqpdf.so.30")).unwrap();
        // The link sorts (and is copied) before its target.
        let files = ["lib/libqpdf.so.30", "lib/libqpdf.so.30.4.3"]
            .iter()
            .map(|p| describe(&src, &src.join(p), "qpdf", p).unwrap())
            .collect();
        let target = Target::new("x86_64-unknown-linux-gnu").unwrap();
        let tools = PreparedTools { dir: src.clone(), target, tools: Vec::new(), files };
        tools.copy_to(&root.join("dist")).unwrap();
        let link = root.join("dist/lib/libqpdf.so.30");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("libqpdf.so.30.4.3"));
        assert_eq!(std::fs::read(&link).unwrap(), b"elf");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn deep_reuse_checks_contents_not_just_sizes() {
        let root = crate::testutil::dir("tools-stamp");
        let tools = prepared(&root, &[("ffmpeg/ffmpeg.exe", b"ffmpeg")]);
        let stamp = Stamp { key: "k".into(), files: tools.files.clone() };
        std::fs::write(root.join(STAMP), serde_json::to_vec(&stamp).unwrap()).unwrap();
        assert!(current_stamp(&root, "k", Reuse::IfIntact).is_some());
        assert!(current_stamp(&root, "other key", Reuse::IfPresent).is_none());
        std::fs::write(root.join("ffmpeg/ffmpeg.exe"), b"FFMPEG").unwrap();
        assert!(current_stamp(&root, "k", Reuse::IfPresent).is_some(), "same size passes the quick check");
        assert!(current_stamp(&root, "k", Reuse::IfIntact).is_none(), "fetch-deps re-extracts it");
        std::fs::remove_file(root.join("ffmpeg/ffmpeg.exe")).unwrap();
        assert!(current_stamp(&root, "k", Reuse::IfPresent).is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
