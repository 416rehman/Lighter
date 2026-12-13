//! What a Linux dist folder becomes inside each package:
//! one place that decides every path, mode and link, so the tarball, the .deb, the .rpm
//! and the AppImage cannot drift apart.
//!
//! Modes come from what a file is, never from the file system it was staged on (a dist folder
//! built on Windows or copied through a mount has no reliable executable bits): our executables
//! and every ELF program in `tools/` are 0755, shared objects and everything else 0644.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::package::archive::{self, Entry, Kind, MODE_EXECUTABLE, MODE_FILE};
use crate::package::{Arch, Channel, LINUX_PACKAGE};
use crate::workspace::Target;

/// The executables of a Linux dist folder, installed side by side.
pub const EXECUTABLES: [&str; 4] = ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl"];
/// The GNOME Files extension (`lighter-shell-nautilus`).
pub const NAUTILUS_EXTENSION: &str = "libnautilus-lighter.so";
/// Lighter's licences and the notices of everything bundled.
pub const NOTICES: [&str; 3] = ["LICENSE-MIT", "LICENSE-APACHE", "THIRD_PARTY_NOTICES.txt"];
/// The bundled programs a dist folder must hold.
const TOOLS: [&str; 3] = ["tools/ffmpeg/ffmpeg", "tools/ffmpeg/ffprobe", "tools/qpdf/qpdf"];
/// Where the packages install the executables, tools and extension.
pub const LIB_DIR: &str = "usr/lib/lighter";
/// The XFCE login entry that adds the Thunar action per user.
pub const AUTOSTART: &str = "etc/xdg/autostart/io.github.lighter_app.lighter-shell.desktop";
/// The system and user units of `lighter serve`.
pub const UNITS: [&str; 2] =
    ["usr/lib/systemd/system/lighter-serve.service", "usr/lib/systemd/user/lighter-serve.service"];
/// The Nautilus extension folders: GNOME Files 43 and later, and before.
const NAUTILUS_DIRS: [&str; 2] = ["extensions-4", "extensions-3.0"];

/// The packages built from the `/usr` layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavour {
    Deb,
    Rpm,
    AppImage,
}

/// The source folders of a Linux package: a checked dist folder and `packaging/linux`.
#[derive(Debug, Clone)]
pub struct Sources {
    /// `<target-dir>/dist/<triple>`.
    pub dist: PathBuf,
    /// `packaging/linux` of the workspace.
    pub packaging: PathBuf,
    pub arch: Arch,
}

impl Sources {
    /// Checks that `dist` is a complete Linux dist folder for `target`, so a missing file fails
    /// here and not halfway through a package.
    pub fn open(dist: &Path, packaging: &Path, target: &Target) -> Result<Sources> {
        let arch = Arch::of(target)?;
        ensure!(
            dist.is_dir(),
            "{} does not exist; build it with `cargo xtask dist --target {target}` first",
            dist.display()
        );
        let mut missing = Vec::new();
        for file in EXECUTABLES.iter().chain([&NAUTILUS_EXTENSION]).chain(&TOOLS).chain(&NOTICES) {
            if !dist.join(file).is_file() {
                missing.push(file.to_string());
            }
        }
        for dir in ["licenses", "sbom"] {
            if !dist.join(dir).is_dir() {
                missing.push(format!("{dir}/"));
            }
        }
        ensure!(
            missing.is_empty(),
            "{} is not a complete Linux dist folder (missing {}); run `cargo xtask dist --target {target}` again",
            dist.display(),
            missing.join(", ")
        );
        let lighter =
            std::fs::read(dist.join("lighter")).with_context(|| format!("reading {}/lighter", dist.display()))?;
        let built =
            elf_arch(&lighter).with_context(|| format!("{}/lighter is not a Linux executable", dist.display()))?;
        ensure!(built == arch, "{}/lighter is built for {built}, not {target}", dist.display());
        for dir in ["share", "system", "deb", "rpm", "appimage", "tar"] {
            ensure!(packaging.join(dir).is_dir(), "{} has no {dir}/ folder", packaging.display());
        }
        Ok(Sources { dist: dist.to_path_buf(), packaging: packaging.to_path_buf(), arch })
    }

    /// Everything below `dist/<sub>`, named `<prefix>/<relative path>`, with modes by content.
    fn dist_tree(&self, sub: &str, prefix: &str) -> Result<Vec<Entry>> {
        tree(&self.dist.join(sub), prefix)
    }

    /// The installed layout of `flavour`: every file, link and folder below `/`, without a
    /// leading `/` or `./`.
    pub fn usr(&self, flavour: Flavour, channel: Channel) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        for exe in EXECUTABLES {
            out.push(Entry::file(format!("{LIB_DIR}/{exe}"), self.dist.join(exe), MODE_EXECUTABLE));
        }
        out.extend(self.dist_tree("tools", &format!("{LIB_DIR}/tools"))?);
        out.push(Entry::bytes(
            format!("{LIB_DIR}/{}", crate::package::CHANNEL_FILE),
            format!("{channel}\n"),
            MODE_FILE,
        ));
        for exe in ["lighter", "lighter-app"] {
            out.push(Entry::symlink(format!("usr/bin/{exe}"), format!("../lib/lighter/{exe}")));
        }
        out.extend(tree(&self.packaging.join("share"), "usr/share")?);
        let docs = match flavour {
            Flavour::Deb | Flavour::AppImage => format!("usr/share/doc/{LINUX_PACKAGE}"),
            Flavour::Rpm => format!("usr/share/licenses/{LINUX_PACKAGE}"),
        };
        for file in NOTICES {
            out.push(Entry::file(format!("{docs}/{file}"), self.dist.join(file), MODE_FILE));
        }
        out.extend(self.dist_tree("licenses", &format!("{docs}/licenses"))?);
        if flavour == Flavour::AppImage {
            return Ok(with_parents(out));
        }
        // System packages only: the GNOME Files extension (Nautilus loads only its own
        // compiled-in folder), the XFCE login entry and the systemd units.
        out.push(Entry::file(format!("{LIB_DIR}/{NAUTILUS_EXTENSION}"), self.dist.join(NAUTILUS_EXTENSION), MODE_FILE));
        let (libdir, up) = match flavour {
            Flavour::Deb => (format!("usr/lib/{}", self.arch.multiarch()), "../../../lighter"),
            _ => ("usr/lib64".to_owned(), "../../../lib/lighter"),
        };
        for dir in NAUTILUS_DIRS {
            out.push(Entry::symlink(
                format!("{libdir}/nautilus/{dir}/{NAUTILUS_EXTENSION}"),
                format!("{up}/{NAUTILUS_EXTENSION}"),
            ));
        }
        out.extend(tree(&self.packaging.join("system"), "")?);
        if flavour == Flavour::Deb {
            out.push(Entry::file(
                format!("usr/share/lintian/overrides/{LINUX_PACKAGE}"),
                self.packaging.join("deb/lintian-overrides"),
                MODE_FILE,
            ));
        }
        Ok(with_parents(out))
    }

    /// The tarball's tree below its top folder: the dist folder flat, the `share/`
    /// entries, the channel and a README.
    pub fn tarball(&self, root: &str, readme: String) -> Result<Vec<Entry>> {
        let mut out = vec![Entry::dir(root)];
        for exe in EXECUTABLES {
            out.push(Entry::file(format!("{root}/{exe}"), self.dist.join(exe), MODE_EXECUTABLE));
        }
        out.push(Entry::file(format!("{root}/{NAUTILUS_EXTENSION}"), self.dist.join(NAUTILUS_EXTENSION), MODE_FILE));
        for sub in ["tools", "licenses", "sbom"] {
            out.push(Entry::dir(format!("{root}/{sub}")));
            out.extend(self.dist_tree(sub, &format!("{root}/{sub}"))?);
        }
        out.push(Entry::dir(format!("{root}/share")));
        out.extend(tree(&self.packaging.join("share"), &format!("{root}/share"))?);
        for file in NOTICES {
            out.push(Entry::file(format!("{root}/{file}"), self.dist.join(file), MODE_FILE));
        }
        out.push(Entry::bytes(
            format!("{root}/{}", crate::package::CHANNEL_FILE),
            format!("{}\n", Channel::Tar),
            MODE_FILE,
        ));
        out.push(Entry::bytes(format!("{root}/README.txt"), readme, MODE_FILE));
        Ok(out)
    }
}

impl Arch {
    /// The Debian multiarch triplet: `/usr/lib/<triplet>` holds the architecture's libraries.
    pub fn multiarch(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-linux-gnu",
            Arch::Aarch64 => "aarch64-linux-gnu",
        }
    }
}

/// Every folder, file and link below `dir`, named `<prefix>/<relative path>`, executable when
/// the content says so.
pub fn tree(dir: &Path, prefix: &str) -> Result<Vec<Entry>> {
    archive::tree(dir, prefix, &|_, path| is_program(path))
}

/// An ELF file that is not a shared library, or a script: what must be executable.
pub fn is_program(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut head = [0u8; 4];
    let read = std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
    let head = &head[..read];
    (head == b"\x7fELF" && !(name.ends_with(".so") || name.contains(".so."))) || head.starts_with(b"#!")
}

/// The architecture an ELF file was built for.
pub fn elf_arch(data: &[u8]) -> Result<Arch> {
    ensure!(data.len() > 20 && data.starts_with(b"\x7fELF"), "not an ELF file");
    let machine = u16::from_le_bytes([data[18], data[19]]);
    match machine {
        62 => Ok(Arch::X86_64),
        183 => Ok(Arch::Aarch64),
        other => anyhow::bail!("ELF machine {other} is neither x86_64 nor aarch64"),
    }
}

/// `entries` with a folder entry for every parent that has none, so archives and staged trees
/// carry each folder with its own mode.
pub fn with_parents(mut entries: Vec<Entry>) -> Vec<Entry> {
    let mut dirs: BTreeSet<String> =
        entries.iter().filter(|e| matches!(e.kind, Kind::Dir)).map(|e| e.path.clone()).collect();
    let mut missing = BTreeSet::new();
    for entry in &entries {
        let mut path = entry.path.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !dirs.contains(parent) {
                missing.insert(parent.to_owned());
            }
            path = parent;
        }
    }
    for dir in missing {
        dirs.insert(dir.clone());
        entries.push(Entry::dir(dir));
    }
    entries
}

/// Writes `entries` below `root` as real files, folders and links with their modes, for the tools
/// that read a tree (rpmbuild, mksquashfs). Unix only: the modes and links must be real.
#[cfg(unix)]
pub fn stage(root: &Path, entries: &[Entry]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    for entry in sorted {
        let path = root.join(&entry.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let mode = match &entry.kind {
            Kind::Dir => {
                std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
                archive::MODE_EXECUTABLE
            }
            Kind::Symlink { target } => {
                std::os::unix::fs::symlink(target, &path).with_context(|| format!("linking {}", path.display()))?;
                continue;
            }
            Kind::File { source, mode } => {
                match source {
                    archive::Source::File(from) => std::fs::copy(from, &path)
                        .map(|_| ())
                        .with_context(|| format!("copying {} to {}", from.display(), path.display()))?,
                    archive::Source::Bytes(bytes) => {
                        std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?
                    }
                }
                *mode
            }
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting the mode of {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn stage(_root: &Path, _entries: &[Entry]) -> Result<()> {
    anyhow::bail!(
        "the .rpm and the AppImage are built on Linux (rpmbuild, mksquashfs); the tarball and .deb build anywhere"
    )
}

/// Fills `@NAME@` placeholders in a packaging template, failing on any it does not know, so a
/// template and the code that fills it never drift silently.
pub fn fill(template: &str, values: &[(&str, &str)]) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('@') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let name_len = after.find(|c: char| !(c.is_ascii_uppercase() || c == '_')).unwrap_or(after.len());
        if name_len > 0 && after[name_len..].starts_with('@') {
            let name = &after[..name_len];
            let value = values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, v)| *v)
                .with_context(|| format!("the template uses @{name}@, which nothing fills"))?;
            out.push_str(value);
            rest = &after[name_len + 1..];
        } else {
            out.push('@');
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_fill_every_placeholder() {
        let text =
            fill("Version: @VERSION@\nMaintainer: a@b.c <x@y.z>\n@ARCH@", &[("VERSION", "1.0.0-1"), ("ARCH", "amd64")])
                .unwrap();
        assert_eq!(text, "Version: 1.0.0-1\nMaintainer: a@b.c <x@y.z>\namd64");
        let err = fill("@UNKNOWN@", &[]).unwrap_err().to_string();
        assert!(err.contains("@UNKNOWN@"), "{err}");
    }

    #[test]
    fn parents_are_added_once() {
        let entries = with_parents(vec![
            Entry::bytes("usr/lib/lighter/channel", b"deb\n".to_vec(), MODE_FILE),
            Entry::dir("usr/lib"),
            Entry::symlink("usr/bin/lighter", "../lib/lighter/lighter"),
        ]);
        let mut dirs: Vec<&str> =
            entries.iter().filter(|e| matches!(e.kind, Kind::Dir)).map(|e| e.path.as_str()).collect();
        dirs.sort();
        assert_eq!(dirs, ["usr", "usr/bin", "usr/lib", "usr/lib/lighter"]);
    }

    #[test]
    fn programs_are_recognised_by_content() {
        let dir = crate::testutil::dir("linux-layout-programs");
        let elf = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, b"\x7fELF\x02\x01\x01").unwrap();
            path
        };
        assert!(is_program(&elf("ffmpeg")));
        assert!(!is_program(&elf("libnautilus-lighter.so")));
        assert!(!is_program(&elf("libfoo.so.1")));
        std::fs::write(dir.join("run"), b"#!/bin/sh\n").unwrap();
        assert!(is_program(&dir.join("run")));
        std::fs::write(dir.join("LICENSE.txt"), b"MIT").unwrap();
        assert!(!is_program(&dir.join("LICENSE.txt")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn elf_headers_name_the_architecture() {
        let mut header = vec![0u8; 64];
        header[..4].copy_from_slice(b"\x7fELF");
        header[18] = 62;
        assert_eq!(elf_arch(&header).unwrap(), Arch::X86_64);
        header[18] = 183;
        assert_eq!(elf_arch(&header).unwrap(), Arch::Aarch64);
        header[18] = 40;
        assert!(elf_arch(&header).is_err());
        assert!(elf_arch(b"MZ").is_err());
    }
}
