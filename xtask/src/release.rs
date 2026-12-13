//! `cargo xtask release`: gathers every package of this version into
//! `packages/<ver>/release/`, each with its CycloneDX SBOM, optionally builds the two source tarballs
//! and the offline bundles, and writes `SHA256SUMS` over the lot.
//!
//! The release folder is rebuilt from its inputs on every run, so running it twice gives the
//! same bytes. Release CI runs it twice: first with `--source` (everything but the offline
//! bundles), then, once GitHub has attested those files, with `--offline-bundles --attestation
//! <file>`, because each bundle carries the attestations of what it holds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

use crate::cache::sha256_file;
use crate::checksums;
use crate::package::archive::{self, Entry, MODE_FILE};
use crate::package::{
    Arch, Artifact, Bundle, Layout, Output, PRODUCT, Repository, Scratch, Version, attestation_name, sbom,
    source_date_epoch,
};
use crate::ui;
use crate::workspace::{Workspace, output, replace_dir};

/// GitHub refuses release assets of 2 GiB and more.
pub const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The instructions inside every offline bundle.
pub const INSTALL_OFFLINE: &str = "INSTALL-OFFLINE.txt";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// A folder to collect packages from; repeatable [default: packages/<ver>/{windows,macos,linux,oci,source}]
    #[arg(long = "in", value_name = "DIR")]
    pub inputs: Vec<PathBuf>,
    /// Also build the offline bundles (one per OS, one per Linux architecture)
    #[arg(long)]
    pub offline_bundles: bool,
    /// Build Lighter's vendored source and, for a full distribution, the tools' source
    #[arg(long)]
    pub source: bool,
    /// Package Windows x64 only. Supply the matching tools' source and SBOM via --in.
    #[arg(long, conflicts_with = "partial")]
    pub windows_x64: bool,
    /// The release's attestation bundle (JSON lines of Sigstore bundles); shipped as
    /// lighter-<ver>.attestation.jsonl and inside every offline bundle
    #[arg(long, value_name = "FILE")]
    pub attestation: Option<PathBuf>,
    /// Build complete bundles without provenance on private repositories and dry runs.
    #[arg(long, conflicts_with = "attestation", requires = "offline_bundles")]
    pub unattested: bool,
    /// Release whatever is present instead of requiring every package (local dry runs)
    #[arg(long)]
    pub partial: bool,
}

/// One gathered artifact.
#[derive(Debug, Clone)]
struct Asset {
    artifact: Artifact,
    path: PathBuf,
    /// Its SBOM, beside it in the input folder; `None` when `release` writes it.
    sbom: Option<PathBuf>,
    sha256: String,
    size: u64,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let layout = Layout::new(workspace)?;
    let version = layout.version;
    let mut inputs = if args.inputs.is_empty() { layout.package_dirs() } else { args.inputs.clone() };
    if args.source {
        build_source(workspace, &layout)?;
        if !args.windows_x64 {
            build_third_party_source(workspace, &layout)?;
        }
        if !inputs.contains(&layout.source()) {
            inputs.push(layout.source());
        }
    }
    let assets = gather(&inputs, &version)?;
    if args.windows_x64 {
        ensure!(assets.keys().all(|a| windows_x64(*a)), "use --in to select only Windows x64 packages and sources");
        if let Some(asset) = assets.get(&Artifact::ThirdPartySource) {
            ensure!(asset.sbom.is_some(), "the Windows tools' source archive needs its own CycloneDX SBOM");
        }
    }
    let missing = missing(&assets, &version, args.windows_x64);
    if !missing.is_empty() {
        let list = missing.iter().map(|a| describe_missing(*a, &version)).collect::<Vec<_>>().join("\n  ");
        if args.partial {
            ui::warn(format!("--partial: this release lacks {} artifact(s):\n  {list}", missing.len()));
        } else {
            bail!(
                "a release needs every artifact; missing:\n  {list}\n(--partial assembles what is present, for dry runs)"
            );
        }
    }
    let attestation = match &args.attestation {
        Some(path) => Some(check_attestation(path)?),
        None if args.offline_bundles && !args.partial && !args.unattested => {
            bail!(
                "offline bundles carry the release's attestation bundle; pass --attestation <file> (docs/DISTRIBUTION.md §5.7)"
            )
        }
        None => None,
    };

    let staging = layout.root.join("release.partial");
    if staging.exists() {
        std::fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    std::fs::create_dir_all(&staging)?;
    let mut staged: Vec<Asset> = Vec::new();
    for asset in assets.values() {
        let name = asset.artifact.file_name(&version);
        link_or_copy(&asset.path, &staging.join(&name))?;
        let sbom_name = asset.artifact.sbom_name(&version);
        match &asset.sbom {
            Some(sbom) => link_or_copy(sbom, &staging.join(&sbom_name))?,
            None => {
                let lock = crate::lock::Lock::load(&workspace.lock_path())?;
                let bom = sbom::third_party_source(&version, &asset.path, &lock.source)?;
                sbom::write(&staging.join(&sbom_name), &bom)?;
            }
        }
        staged.push(Asset { path: staging.join(&name), sbom: Some(staging.join(sbom_name)), ..asset.clone() });
    }
    if let Some(attestation) = &attestation {
        std::fs::copy(attestation, staging.join(attestation_name(&version)))
            .with_context(|| format!("copying {}", attestation.display()))?;
    }
    if args.offline_bundles {
        let repository = Repository::load(workspace)?;
        let mtime = source_date_epoch(&workspace.root)?;
        for bundle in Bundle::ALL {
            if args.windows_x64 && bundle != Bundle::Windows {
                continue;
            }
            let members: Vec<&Asset> = staged.iter().filter(|a| a.artifact.bundle() == Some(bundle)).collect();
            if members.is_empty() {
                ui::warn(format!("--partial: no packages for the {} offline bundle", bundle_label(bundle)));
                continue;
            }
            build_bundle(&staging, bundle, &version, &members, attestation.as_deref(), &repository, mtime)?;
        }
    }
    checksums::write(&staging)?;
    let mut table = ui::Table::new(&[("asset", false), ("size", true)]);
    let mut names: Vec<(String, u64)> = Vec::new();
    for entry in std::fs::read_dir(&staging)? {
        let entry = entry?;
        names.push((entry.file_name().to_string_lossy().into_owned(), entry.metadata()?.len()));
    }
    names.sort();
    let total: u64 = names.iter().map(|(_, size)| size).sum();
    for (name, size) in &names {
        ensure!(
            *size < MAX_ASSET_BYTES,
            "{name} is {}, and GitHub refuses release assets of 2 GiB or more",
            ui::bytes(*size)
        );
        table.row(vec![name.clone(), ui::bytes(*size)]);
    }
    let release = layout.release();
    replace_dir(&staging, &release)?;
    table.print();
    ui::status(
        "Finished",
        format!("release {version}: {} assets, {} in {}", names.len(), ui::bytes(total), ui::path(&release)),
    );
    Ok(())
}

/// The packages in `inputs` for `version`, each checked against its SBOM.
fn gather(inputs: &[PathBuf], version: &Version) -> Result<BTreeMap<Artifact, Asset>> {
    let mut found: BTreeMap<Artifact, Asset> = BTreeMap::new();
    for dir in inputs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        let mut files: Vec<PathBuf> =
            entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_file()).collect();
        files.sort();
        for path in files {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let Some((artifact, found_version)) = Artifact::parse(&name) else { continue };
            if matches!(artifact, Artifact::OfflineBundle(_)) {
                continue;
            }
            if found_version != *version {
                ui::note(format!("skipping {name}: this release is {version}"));
                continue;
            }
            if let Some(previous) = found.get(&artifact) {
                bail!("{name} is in both {} and {}", ui::path(previous.path.parent().unwrap_or(dir)), ui::path(dir));
            }
            let sha256 = sha256_file(&path)?;
            let size = std::fs::metadata(&path)?.len();
            let sidecar = sbom::path_for(&path);
            let sbom = if sidecar.is_file() {
                let bom = sbom::read(&sidecar)?;
                match sbom::recorded_sha256(&bom) {
                    Some(recorded) if recorded == sha256 => Some(sidecar),
                    Some(recorded) => bail!(
                        "{} records SHA-256 {recorded}, but {name} is {sha256}: the package changed after its SBOM was \
                         written; rebuild it",
                        ui::path(&sidecar)
                    ),
                    None => bail!("{} does not record the package's SHA-256", ui::path(&sidecar)),
                }
            } else if artifact == Artifact::ThirdPartySource {
                None
            } else {
                bail!(
                    "{name} has no SBOM ({}); the package commands write one beside every package",
                    sidecar.file_name().unwrap_or_default().to_string_lossy()
                );
            };
            found.insert(artifact, Asset { artifact, path, sbom, sha256, size });
        }
    }
    Ok(found)
}

fn windows_x64(artifact: Artifact) -> bool {
    matches!(
        artifact,
        Artifact::Msi(Arch::X86_64)
            | Artifact::MachineTransform(Arch::X86_64)
            | Artifact::PortableZip(Arch::X86_64)
            | Artifact::Source
            | Artifact::ThirdPartySource
    )
}

fn missing(assets: &BTreeMap<Artifact, Asset>, version: &Version, windows_only: bool) -> Vec<Artifact> {
    Artifact::packages(version)
        .into_iter()
        .chain([Artifact::Source, Artifact::ThirdPartySource])
        .filter(|a| !windows_only || windows_x64(*a))
        .filter(|a| !assets.contains_key(a))
        .collect()
}

fn describe_missing(artifact: Artifact, version: &Version) -> String {
    let name = artifact.file_name(version);
    match artifact {
        Artifact::Msi(_) | Artifact::MachineTransform(_) | Artifact::PortableZip(_) => {
            format!("{name} (cargo xtask package-windows)")
        }
        Artifact::Dmg | Artifact::MacOsTarball => format!("{name} (cargo xtask package-macos)"),
        Artifact::OciImage(_) => format!("{name} (cargo xtask package-oci)"),
        Artifact::Source => format!("{name} (cargo xtask release --source)"),
        Artifact::ThirdPartySource => format!(
            "{name}: the corresponding source of the bundled programs (cargo xtask release --source, after \
             cargo xtask fetch-deps --sources); a release without it would not comply with the GPL"
        ),
        _ => format!("{name} (cargo xtask package-linux)"),
    }
}

/// Hard-links `from` to `to` (packages are never modified once finished), copying when the
/// file system cannot link.
fn link_or_copy(from: &Path, to: &Path) -> Result<()> {
    if std::fs::hard_link(from, to).is_err() {
        std::fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

/// An attestation bundle is JSON lines of Sigstore bundles (`gh attestation download`).
fn check_attestation(path: &Path) -> Result<PathBuf> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut count = 0;
    for (number, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let value: serde_json::Value = serde_json::from_str(line).with_context(|| {
            format!("{} line {} is not JSON; expected `gh attestation download` output", path.display(), number + 1)
        })?;
        let media = value["mediaType"].as_str().unwrap_or_default();
        ensure!(
            media.starts_with("application/vnd.dev.sigstore.bundle"),
            "{} line {} is not a Sigstore bundle (mediaType {media:?})",
            path.display(),
            number + 1
        );
        count += 1;
    }
    ensure!(count > 0, "{} holds no attestations", path.display());
    ui::status("Checked", format!("{} ({count} attestations)", ui::path(path)));
    Ok(path.to_path_buf())
}

fn bundle_label(bundle: Bundle) -> String {
    match bundle {
        Bundle::Windows => "Windows".into(),
        Bundle::MacOs => "macOS".into(),
        Bundle::Linux(arch) => format!("Linux {}", arch.linux()),
    }
}

fn build_bundle(
    staging: &Path,
    bundle: Bundle,
    version: &Version,
    members: &[&Asset],
    attestation: Option<&Path>,
    repository: &Repository,
    mtime: u64,
) -> Result<PathBuf> {
    let artifact = Artifact::OfflineBundle(bundle);
    let file_name = artifact.file_name(version);
    let top = file_name.trim_end_matches(".zip").trim_end_matches(".tar").to_owned();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut sums: Vec<(String, String)> = Vec::new();
    let mut listed: Vec<sbom::Member> = Vec::new();
    for member in members {
        let name = member.artifact.file_name(version);
        let sbom_name = member.artifact.sbom_name(version);
        let sbom_path = member.sbom.clone().context("staged packages carry their SBOM")?;
        sums.push((name.clone(), member.sha256.clone()));
        sums.push((sbom_name.clone(), sha256_file(&sbom_path)?));
        listed.push(sbom::Member { name: name.clone(), sha256: member.sha256.clone(), sbom: Some(sbom_name.clone()) });
        files.push((name, member.path.clone()));
        files.push((sbom_name, sbom_path));
    }
    let estimate: u64 = members.iter().map(|m| m.size).sum();
    ensure!(
        estimate < MAX_ASSET_BYTES,
        "the {} offline bundle would hold {}, over GitHub's 2 GiB asset limit; leave the OCI image out of the bundle \
         (it stays a separate release asset, docs/DISTRIBUTION.md §5.7)",
        bundle_label(bundle),
        ui::bytes(estimate)
    );
    if let Some(attestation) = attestation {
        let name = attestation_name(version);
        sums.push((name.clone(), sha256_file(attestation)?));
        files.push((name, attestation.to_path_buf()));
    }
    let names: Vec<String> = members.iter().map(|m| m.artifact.file_name(version)).collect();
    let instructions = install_offline(bundle, version, &names, attestation.is_some(), repository);
    sums.push((INSTALL_OFFLINE.to_owned(), crate::cache::sha256_bytes(instructions.as_bytes())));
    sums.sort();
    let sums_text: String = sums.iter().map(|(name, hash)| format!("{hash}  {name}\n")).collect();
    for (name, hash) in &sums {
        if name == INSTALL_OFFLINE || name.ends_with(".jsonl") {
            listed.push(sbom::Member { name: name.clone(), sha256: hash.clone(), sbom: None });
        }
    }

    let mut entries = vec![
        Entry::bytes(format!("{top}/{INSTALL_OFFLINE}"), instructions.into_bytes(), MODE_FILE),
        Entry::bytes(format!("{top}/{}", checksums::FILE_NAME), sums_text.into_bytes(), MODE_FILE),
    ];
    for (name, path) in &files {
        let mode = if name.ends_with(".AppImage") { archive::MODE_EXECUTABLE } else { MODE_FILE };
        entries.push(Entry::file(format!("{top}/{name}"), path.clone(), mode));
    }
    let output = Output::create_in(staging, artifact, *version)?;
    let file = std::fs::File::create(output.part()).with_context(|| format!("creating {}", output.part().display()))?;
    let writer = std::io::BufWriter::new(file);
    let mut writer = match bundle {
        Bundle::Windows | Bundle::MacOs => archive::write_zip(writer, entries, mtime, true)?,
        Bundle::Linux(_) => archive::write_tar(writer, entries, mtime)?,
    };
    std::io::Write::flush(&mut writer)?;
    drop(writer);
    let size = std::fs::metadata(output.part())?.len();
    ensure!(
        size < MAX_ASSET_BYTES,
        "{file_name} is {}, over GitHub's 2 GiB asset limit; leave the OCI image out of the bundle (docs/DISTRIBUTION.md \
         §5.7)",
        ui::bytes(size)
    );
    let version = *version;
    output.finish_with(|path| sbom::bundle(artifact, &version, path, &listed))
}

/// `INSTALL-OFFLINE.txt`: how to check and install what the bundle holds, for a machine without internet access.
pub fn install_offline(
    bundle: Bundle,
    version: &Version,
    names: &[String],
    attested: bool,
    repository: &Repository,
) -> String {
    let has = |artifact: Artifact| names.contains(&artifact.file_name(version));
    let name = |artifact: Artifact| artifact.file_name(version);
    let mut out = String::new();
    let mut line = |text: &str| {
        out.push_str(text);
        out.push('\n');
    };
    line(&format!("{PRODUCT} {version}, offline installation ({})", bundle_label(bundle)));
    line(&format!("Release page: {}", repository.release_url(version)));
    line("");
    line("1. Check the files");
    line("");
    line("   Every file in this folder is listed in SHA256SUMS. Compare before installing:");
    match bundle {
        Bundle::Windows => {
            line("     PowerShell: Get-FileHash <file> -Algorithm SHA256");
            line("     and compare the hash with the file's line in SHA256SUMS (case does not matter).");
        }
        Bundle::MacOs => line("     shasum -a 256 -c SHA256SUMS"),
        Bundle::Linux(_) => line("     sha256sum -c SHA256SUMS"),
    }
    if attested {
        let attestation = attestation_name(version);
        line("");
        line(&format!("   {attestation} proves that GitHub Actions in {} built each file.", repository.slug()));
        line("   With the GitHub CLI (gh), on a machine you trust that is online, once:");
        line("     gh attestation trusted-root > trusted_root.jsonl");
        line("   Bring trusted_root.jsonl here (never take it from this bundle), then for each file:");
        line(&format!(
            "     gh attestation verify <file> --repo {} --bundle {attestation} --custom-trusted-root trusted_root.jsonl",
            repository.slug()
        ));
    }
    line("");
    line("2. Install");
    line("");
    match bundle {
        Bundle::Windows => {
            for arch in Arch::ALL {
                let label = arch.windows();
                if has(Artifact::Msi(arch)) {
                    let msi = name(Artifact::Msi(arch));
                    line(&format!("   {label} (Settings > System > About > System type)"));
                    line(&format!("     For your account, no administrator: open {msi}, or"));
                    line(&format!("       msiexec /i {msi} /qn"));
                    line(&format!("     For all users, as administrator: msiexec /i {msi} ALLUSERS=1 /qn"));
                    if has(Artifact::MachineTransform(arch)) {
                        line(&format!(
                            "     Group Policy: assign {msi} with the transform {}",
                            name(Artifact::MachineTransform(arch))
                        ));
                    }
                    line(&format!("     Remove: Settings > Apps, or msiexec /x {msi} /qn"));
                }
                if has(Artifact::PortableZip(arch)) {
                    let zip = name(Artifact::PortableZip(arch));
                    line(&format!("   {label}, without installing:"));
                    line(&format!("     Unblock-File .\\{zip}   (before extracting, so the files do not each prompt)"));
                    line("     Extract it anywhere, then run `lighter shell install` in that folder.");
                }
            }
            line("");
            line("   If \"Windows protected your PC\" appears: More info, check the file name, Run anyway.");
            line("   Then right-click any file > Make Lighter.");
        }
        Bundle::MacOs => {
            if has(Artifact::Dmg) {
                line(&format!("   App: open {} and drag Lighter to Applications.", name(Artifact::Dmg)));
                line("     At first launch macOS cannot verify the app: click Done, then System Settings >");
                line("     Privacy & Security > Open Anyway. Or in Terminal:");
                line("       xattr -dr com.apple.quarantine /Applications/Lighter.app");
            }
            if has(Artifact::MacOsTarball) {
                let tarball = name(Artifact::MacOsTarball);
                let folder = tarball.trim_end_matches(".tar.xz");
                line(&format!("   Command line only: tar -xf {tarball}"));
                line(&format!("     then ./{folder}/lighter shell install"));
                line(&format!("     (if the file came through a browser: xattr -d com.apple.quarantine {tarball})"));
            }
        }
        Bundle::Linux(arch) => {
            if has(Artifact::Deb(arch)) {
                let deb = name(Artifact::Deb(arch));
                line(&format!("   Debian, Ubuntu and derivatives: sudo apt install ./{deb}"));
                line("     Remove: sudo apt purge lighter-app");
            }
            if has(Artifact::Rpm(arch)) {
                let rpm = name(Artifact::Rpm(arch));
                line(&format!("   Fedora, RHEL, AlmaLinux, Rocky, Amazon Linux: sudo dnf install ./{rpm}"));
                line(&format!("   openSUSE: sudo zypper install --allow-unsigned-rpm ./{rpm}"));
                line(&format!("   Other rpm systems: sudo rpm -i --nosignature {rpm}"));
                line("     Remove: sudo dnf remove lighter-app (or zypper rm, or rpm -e)");
            }
            if has(Artifact::AppImage(arch)) {
                let appimage = name(Artifact::AppImage(arch));
                line(&format!("   Any glibc 2.28+ system: chmod +x {appimage}, then run it"));
                line("     (without FUSE: add --appimage-extract-and-run)");
            }
            if has(Artifact::LinuxTarball(arch)) {
                let tarball = name(Artifact::LinuxTarball(arch));
                let folder = tarball.trim_end_matches(".tar.xz");
                line(&format!("   Tarball: tar -xf {tarball}, then ./{folder}/lighter shell install"));
                line("     Remove: lighter shell uninstall, then delete the folder");
            }
            if has(Artifact::OciImage(arch)) {
                let image = name(Artifact::OciImage(arch));
                line(&format!("   musl, older glibc or container hosts: docker load -i {image} (or podman load)"));
                line(&format!("     then docker run --rm localhost/lighter:{version} --version"));
                line(&format!("     Remove: docker rmi localhost/lighter:{version}"));
            }
        }
    }
    line("");
    line(&format!("Each file's .cdx.json is its CycloneDX bill of materials. Help: {}", repository.issues_url()));
    out
}

/// X4: the corresponding source of the bundled programs, packed by the deps pipeline from the
/// cache (`cargo xtask fetch-deps --sources` fills it), with its SBOM from the lock.
fn build_third_party_source(workspace: &Workspace, layout: &Layout) -> Result<PathBuf> {
    let lock = crate::lock::Lock::load(&workspace.lock_path())?;
    let cache = crate::cache::Cache::from_env()?;
    let mtime = source_date_epoch(&workspace.root)?;
    let path = crate::fetch::third_party_source(workspace, &lock, &cache, &layout.source(), mtime, false)?;
    let bom = sbom::third_party_source(&layout.version, &path, &lock.source)?;
    sbom::write(&sbom::path_for(&path), &bom)?;
    Ok(path)
}

/// X3: `git archive HEAD` plus `cargo vendor`, with a `.cargo/config.toml` that builds from the
/// vendored crates, as `lighter-<ver>-src.tar.xz` in `packages/<ver>/source/`.
fn build_source(workspace: &Workspace, layout: &Layout) -> Result<PathBuf> {
    let root = &workspace.root;
    let version = layout.version;
    let head =
        Command::new("git").arg("-C").arg(root).args(["rev-parse", "--verify", "HEAD"]).stderr(Stdio::null()).output();
    let commit = match head {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        _ => bail!(
            "`release --source` packs the commit being released (git archive HEAD), and {} is not a git checkout with \
             a commit",
            root.display()
        ),
    };
    let dirty =
        output(Command::new("git").arg("-C").arg(root).args(["status", "--porcelain", "--untracked-files=no"]))?;
    if !dirty.trim().is_empty() {
        ui::warn("uncommitted changes are not in the source tarball, which is the commit HEAD");
    }
    let scratch = Scratch::create(workspace, "release-source")?;
    let prefix = format!("lighter-{version}");
    let src = scratch.join(&prefix);
    std::fs::create_dir_all(&src)?;
    ui::status("Archiving", format!("commit {commit}"));
    let mut git = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["archive", "--format=tar", "HEAD"])
        .stdout(Stdio::piped())
        .spawn()
        .context("starting git archive")?;
    let mut executables = std::collections::BTreeSet::new();
    let mut links: Vec<Entry> = Vec::new();
    {
        let stdout = git.stdout.take().context("git archive has no output")?;
        let mut tar = tar::Archive::new(stdout);
        for entry in tar.entries().context("reading git archive")? {
            let mut entry = entry?;
            let name = String::from_utf8_lossy(&entry.path_bytes()).trim_end_matches('/').to_owned();
            if name.is_empty() || name.split('/').any(|p| p == "..") || name.starts_with('/') {
                bail!("git archive produced the path {name:?}");
            }
            match entry.header().entry_type() {
                tar::EntryType::Regular => {
                    let path = src.join(&name);
                    std::fs::create_dir_all(path.parent().unwrap_or(&src))?;
                    let mut out =
                        std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
                    std::io::copy(&mut entry, &mut out)?;
                    if entry.header().mode()? & 0o111 != 0 {
                        executables.insert(name);
                    }
                }
                tar::EntryType::Directory => std::fs::create_dir_all(src.join(&name))?,
                tar::EntryType::Symlink => {
                    let target = entry.link_name()?.map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
                    links.push(Entry::symlink(format!("{prefix}/{name}"), target));
                }
                _ => {}
            }
        }
    }
    let status = git.wait()?;
    ensure!(status.success(), "git archive failed ({status})");

    ui::status("Vendoring", "the crates in Cargo.lock");
    let mut vendor = workspace.cargo("vendor");
    vendor.current_dir(&src).args(["--versioned-dirs", "vendor"]).stderr(Stdio::inherit());
    let config = output(&mut vendor).context("cargo vendor (it needs the crates in cargo's cache, or the network)")?;
    let config_path = src.join(".cargo").join("config.toml");
    if !config.trim().is_empty() {
        std::fs::create_dir_all(config_path.parent().unwrap_or(&src))?;
        let mut text = std::fs::read_to_string(&config_path).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("\n# Added by `cargo xtask release --source`: build offline from the vendored crates.\n");
        text.push_str(config.trim());
        text.push('\n');
        std::fs::write(&config_path, text)?;
    }

    // Modes from git for the commit; cargo vendor keeps the crates' own modes on Unix.
    let mut entries = archive::tree(&src, &prefix, &|rel, path| {
        executables.contains(rel) || (rel.starts_with("vendor/") && archive::owner_executable(path))
    })?;
    entries.extend(links);
    let output = Output::create(layout, Artifact::Source)?;
    ui::status("Compressing", output.path().file_name().unwrap_or_default().to_string_lossy());
    archive::write_tar_xz(output.part(), entries, source_date_epoch(root)?)?;
    let lock = src.join("Cargo.lock");
    let path = output.finish_with(|path| sbom::source(&version, path, &lock))?;
    scratch.finish()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finished package with its SBOM, the way the package commands leave it.
    fn package(dir: &Path, artifact: Artifact, version: Version, bytes: &[u8]) {
        let output = Output::create_in(dir, artifact, version).unwrap();
        std::fs::write(output.part(), bytes).unwrap();
        output.finish(&sbom::Contents::default()).unwrap();
    }

    fn repository() -> Repository {
        Repository::parse("https://github.com/lighter-app/lighter").unwrap()
    }

    #[test]
    fn gathering_checks_sboms_and_versions() {
        let root = crate::testutil::dir("release-gather");
        let version = Version::parse("1.0.0").unwrap();
        let windows = root.join("windows");
        package(&windows, Artifact::PortableZip(Arch::X86_64), version, b"zip");
        package(&windows, Artifact::PortableZip(Arch::Aarch64), Version::parse("0.9.0").unwrap(), b"old");
        std::fs::write(windows.join("notes.txt"), b"ignored").unwrap();
        let assets = gather(&[windows.clone(), root.join("absent")], &version).unwrap();
        assert_eq!(assets.keys().copied().collect::<Vec<_>>(), [Artifact::PortableZip(Arch::X86_64)]);
        assert_eq!(missing(&assets, &version, false).len(), 19);
        assert_eq!(missing(&assets, &version, false)[0], Artifact::Msi(Arch::X86_64));
        let needed = missing(&assets, &version, true);
        assert_eq!(needed.len(), 4);
        for file in [
            Artifact::Msi(Arch::X86_64),
            Artifact::MachineTransform(Arch::X86_64),
            Artifact::Source,
            Artifact::ThirdPartySource,
        ] {
            assert!(needed.contains(&file));
        }
        assert!(!windows_x64(Artifact::PortableZip(Arch::Aarch64)));
        assert!(!windows_x64(Artifact::Dmg));

        std::fs::write(windows.join("Lighter-1.0.0-x64-portable.zip"), b"changed").unwrap();
        let err = gather(std::slice::from_ref(&windows), &version).unwrap_err().to_string();
        assert!(err.contains("changed after its SBOM"), "{err}");
        std::fs::remove_file(windows.join("Lighter-1.0.0-x64-portable.zip.cdx.json")).unwrap();
        let err = gather(&[windows], &version).unwrap_err().to_string();
        assert!(err.contains("has no SBOM"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn attestation_bundles_must_be_sigstore_json_lines() {
        let root = crate::testutil::dir("release-attestation");
        let good = root.join("a.jsonl");
        std::fs::write(&good, "{\"mediaType\":\"application/vnd.dev.sigstore.bundle.v0.3+json\"}\n\n").unwrap();
        check_attestation(&good).unwrap();
        let bad = root.join("b.jsonl");
        std::fs::write(&bad, "{\"mediaType\":\"text/plain\"}\n").unwrap();
        assert!(check_attestation(&bad).is_err());
        std::fs::write(&bad, "").unwrap();
        assert!(check_attestation(&bad).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn offline_bundles_hold_packages_sums_instructions_and_attestations() {
        let root = crate::testutil::dir("release-bundle");
        let version = Version::parse("1.0.0").unwrap();
        let staging = root.join("release");
        let arch = Arch::X86_64;
        for (artifact, bytes) in [
            (Artifact::LinuxTarball(arch), &b"tarball"[..]),
            (Artifact::Deb(arch), b"deb"),
            (Artifact::AppImage(arch), b"appimage"),
        ] {
            package(&staging, artifact, version, bytes);
        }
        let assets = gather(std::slice::from_ref(&staging), &version).unwrap();
        let staged: Vec<Asset> =
            assets.values().map(|a| Asset { sbom: Some(sbom::path_for(&a.path)), ..a.clone() }).collect();
        let members: Vec<&Asset> = staged.iter().collect();
        let attestation = root.join("att.jsonl");
        std::fs::write(&attestation, "{\"mediaType\":\"application/vnd.dev.sigstore.bundle.v0.3+json\"}\n").unwrap();
        let path = build_bundle(
            &staging,
            Bundle::Linux(arch),
            &version,
            &members,
            Some(&attestation),
            &repository(),
            1_700_000_000,
        )
        .unwrap();
        assert!(path.ends_with("lighter-1.0.0-offline-linux-x86_64.tar"));
        let bom = sbom::read(&sbom::path_for(&path)).unwrap();
        assert_eq!(sbom::recorded_sha256(&bom), Some(sha256_file(&path).unwrap().as_str()));

        let unpack = root.join("unpacked");
        let mut tar = tar::Archive::new(std::fs::File::open(&path).unwrap());
        tar.unpack(&unpack).unwrap();
        let top = unpack.join("lighter-1.0.0-offline-linux-x86_64");
        let mut names: Vec<String> =
            std::fs::read_dir(&top).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "INSTALL-OFFLINE.txt",
                "Lighter-1.0.0-x86_64.AppImage",
                "Lighter-1.0.0-x86_64.AppImage.cdx.json",
                "SHA256SUMS",
                "lighter-1.0.0-linux-x86_64.tar.xz",
                "lighter-1.0.0-linux-x86_64.tar.xz.cdx.json",
                "lighter-1.0.0.attestation.jsonl",
                "lighter-app_1.0.0-1_amd64.deb",
                "lighter-app_1.0.0-1_amd64.deb.cdx.json",
            ]
        );
        // The inner SHA256SUMS is exactly what `sha256sum -c` checks.
        checksums::verify(&top).unwrap();
        let text = std::fs::read_to_string(top.join(INSTALL_OFFLINE)).unwrap();
        assert!(text.contains("sudo apt install ./lighter-app_1.0.0-1_amd64.deb"), "{text}");
        assert!(text.contains("--bundle lighter-1.0.0.attestation.jsonl --custom-trusted-root trusted_root.jsonl"));
        assert!(!text.contains("rpm"), "no rpm in this bundle: {text}");

        // Same inputs, same bytes.
        let first = sha256_file(&path).unwrap();
        build_bundle(
            &staging,
            Bundle::Linux(arch),
            &version,
            &members,
            Some(&attestation),
            &repository(),
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(sha256_file(&path).unwrap(), first);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn windows_instructions_follow_the_release() {
        let final_release = Version::parse("1.0.0").unwrap();
        let names: Vec<String> = Artifact::packages(&final_release)
            .into_iter()
            .filter(|a| a.bundle() == Some(Bundle::Windows))
            .map(|a| a.file_name(&final_release))
            .collect();
        let text = install_offline(Bundle::Windows, &final_release, &names, false, &repository());
        assert!(text.contains("msiexec /i Lighter-1.0.0-arm64.msi ALLUSERS=1 /qn"), "{text}");
        assert!(text.contains("Lighter-1.0.0-x64-machine.mst"));
        assert!(text.contains("Get-FileHash"));
        assert!(!text.contains("gh attestation"), "no attestation was given");
        let rc = Version::parse("1.0.0-rc.1").unwrap();
        let names: Vec<String> = Artifact::packages(&rc)
            .into_iter()
            .filter(|a| a.bundle() == Some(Bundle::Windows))
            .map(|a| a.file_name(&rc))
            .collect();
        let text = install_offline(Bundle::Windows, &rc, &names, true, &repository());
        assert!(
            !text.contains("msiexec") && text.contains("Unblock-File .\\Lighter-1.0.0-rc.1-x64-portable.zip"),
            "{text}"
        );
    }

    /// A tiny crate in a fresh git repository becomes a source tarball that builds offline.
    #[test]
    fn the_source_tarball_is_the_commit_plus_vendored_crates() {
        let root = crate::testutil::dir("release-source");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2024\"\n\n[workspace]\n\n[dependencies]\ncfg-if = \"1\"\n",
        )
        .unwrap();
        std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(repo.join("untracked.txt"), "not committed\n").unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "Cargo.toml", "src/main.rs"]);
        git(&["commit", "-q", "-m", "demo"]);
        let generate = Command::new(crate::workspace::cargo())
            .current_dir(&repo)
            .args(["generate-lockfile", "--offline"])
            .status()
            .unwrap();
        assert!(generate.success());
        git(&["add", "Cargo.lock"]);
        git(&["commit", "-q", "-m", "lock"]);

        let workspace = Workspace {
            root: repo.clone(),
            target_dir: root.join("target"),
            host: Workspace::locate().unwrap().host,
            version: "1.0.0".into(),
            locked: false,
        };
        let layout = Layout::new(&workspace).unwrap();
        let path = build_source(&workspace, &layout).unwrap();
        assert!(path.ends_with("packages/1.0.0/source/lighter-1.0.0-src.tar.xz"));
        let reader = lzma_rust2::XzReader::new(std::fs::File::open(&path).unwrap(), true);
        let mut tar = tar::Archive::new(reader);
        let mut config = String::new();
        let mut names = Vec::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().to_string_lossy().replace('\\', "/");
            if name == "lighter-1.0.0/.cargo/config.toml" {
                std::io::Read::read_to_string(&mut entry, &mut config).unwrap();
            }
            names.push(name);
        }
        assert!(names.contains(&"lighter-1.0.0/src/main.rs".to_owned()), "{names:?}");
        assert!(names.contains(&"lighter-1.0.0/Cargo.lock".to_owned()));
        assert!(!names.iter().any(|n| n.contains("untracked")), "only the commit: {names:?}");
        assert!(names.iter().any(|n| n.starts_with("lighter-1.0.0/vendor/cfg-if-1.")), "vendored: {names:?}");
        assert!(
            config.contains("replace-with = \"vendored-sources\"") && config.contains("directory = \"vendor\""),
            "{config}"
        );
        let bom = sbom::read(&sbom::path_for(&path)).unwrap();
        assert!(bom["components"].as_array().unwrap().iter().any(|c| c["name"] == "demo"));
        assert!(!workspace.scratch_dir("release-source").exists(), "scratch removed on success");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
