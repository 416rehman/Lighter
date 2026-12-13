//! The two signed dist folders a universal package is made from, read and checked before
//! anything is written: both from this version, holding the same files, every Mach-O file
//! signed the way `cargo xtask sign` signs it, and no shared library the hardened runtime
//! would refuse to load.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use super::signature;
use crate::audit::read_macho;
use crate::checksums;
use crate::executables;
use crate::package::{Arch, MACOS_DEPLOYMENT_TARGET, Version};
use crate::workspace::{Os, Target, Workspace};

/// The notices file `dist` writes, whose second line names the version and target.
pub const NOTICES: &str = "THIRD_PARTY_NOTICES.txt";
/// Files that hold the licences of Lighter itself.
const OWN_LICENSES: [&str; 2] = ["LICENSE-MIT", "LICENSE-APACHE"];

/// One signed per-architecture dist folder.
#[derive(Debug, Clone)]
pub struct Dist {
    pub arch: Arch,
    pub target: Target,
    pub dir: PathBuf,
}

/// A bundled program, `tools/<family>/<name>` in a dist folder.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tool {
    pub family: String,
    pub name: String,
}

impl Tool {
    pub fn path(&self) -> String {
        format!("tools/{}/{}", self.family, self.name)
    }
}

/// What the two dist folders hold, file by file the same in both.
#[derive(Debug)]
pub struct Inputs {
    pub version: Version,
    /// Apple silicon, then Intel.
    pub dists: Vec<Dist>,
    /// Lighter's executables by file name.
    pub executables: Vec<String>,
    pub tools: Vec<Tool>,
    /// The other files beside the tools (`tools/<family>/<file>`): their licence texts.
    pub tool_texts: Vec<String>,
    /// `LICENSE-MIT`, `LICENSE-APACHE` and `licenses/…`, identical in both folders.
    pub texts: Vec<String>,
    /// `sbom/<executable>.cdx.json` file names.
    pub sboms: Vec<String>,
    /// The highest deployment target of any slice (`xxxx.yy.zz` nibbles), at least
    /// [`MACOS_DEPLOYMENT_TARGET`]: the bundle's `LSMinimumSystemVersion`.
    pub minimum_system: u32,
}

/// One dist folder's files, sorted into what packaging does with them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tree {
    executables: BTreeSet<String>,
    tools: BTreeSet<Tool>,
    tool_texts: BTreeSet<String>,
    texts: BTreeSet<String>,
    sboms: BTreeSet<String>,
}

impl Inputs {
    /// `<target-dir>/dist/aarch64-apple-darwin` and `…/x86_64-apple-darwin`.
    pub fn load(workspace: &Workspace, version: Version) -> Result<Inputs> {
        let dists = [Arch::Aarch64, Arch::X86_64]
            .into_iter()
            .map(|arch| {
                let target = arch.target(Os::MacOs);
                Dist { arch, dir: workspace.dist_dir(&target), target }
            })
            .collect();
        Inputs::from_dists(dists, version)
    }

    pub fn from_dists(dists: Vec<Dist>, version: Version) -> Result<Inputs> {
        for dist in &dists {
            let t = &dist.target;
            ensure!(
                dist.dir.is_dir(),
                "{} does not exist; build and sign it on a Mac first: `cargo xtask dist --target {t}` then `cargo xtask \
                 sign --target {t}`",
                dist.dir.display()
            );
            checksums::verify(&dist.dir).with_context(|| {
                format!("{} changed after `dist` (or `sign`) recorded its checksums; rebuild it", dist.dir.display())
            })?;
            check_notices_header(&dist.dir, &version, t)?;
        }
        let trees = dists.iter().map(read_tree).collect::<Result<Vec<Tree>>>()?;
        let first = trees.first().context("no dist folders")?;
        for (dist, tree) in dists.iter().zip(&trees).skip(1) {
            if tree != first {
                bail!(
                    "{} and {} do not hold the same files ({}); build both from the same checkout",
                    dists[0].dir.display(),
                    dist.dir.display(),
                    differences(first, tree).join(", ")
                );
            }
        }

        let mut problems: Vec<String> = executables::for_target(&dists[0].target)
            .iter()
            .map(|exe| exe.shipped_file(&dists[0].target))
            .filter(|file| !first.executables.contains(file))
            .map(|file| format!("{file}: missing"))
            .collect();
        let mut minimum = pack_version(MACOS_DEPLOYMENT_TARGET).context("the deployment target")?;
        for dist in &dists {
            let binaries = first.executables.iter().map(|e| (e.clone(), e.clone()));
            let tools = first.tools.iter().map(|t| (t.path(), t.name.clone()));
            for (rel, name) in binaries.chain(tools) {
                let path = dist.dir.join(&rel);
                let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                let slices = read_macho(&data).with_context(|| format!("reading {}", path.display()))?;
                for slice in &slices {
                    minimum = minimum.max(slice.minos.unwrap_or(0));
                }
                let label = format!("{}/{rel}", dist.target);
                problems.extend(
                    signature::problems(&name, &slices, &[dist.arch]).into_iter().map(|p| format!("{label}: {p}")),
                );
            }
        }
        if !problems.is_empty() {
            let targets: Vec<&str> = dists.iter().map(|d| d.target.triple()).collect();
            bail!(
                "the dist folders are not ready to package:\n  {}\n`cargo xtask sign --target {}` (on a Mac) signs every \
                 Mach-O file ad hoc with the hardened runtime; bundled tools must be static builds",
                problems.join("\n  "),
                targets.join(" --target ")
            );
        }
        for rel in &first.texts {
            let reference = std::fs::read(dists[0].dir.join(rel))?;
            for dist in &dists[1..] {
                ensure!(
                    std::fs::read(dist.dir.join(rel))? == reference,
                    "{rel} differs between {} and {}; build both from the same checkout",
                    dists[0].dir.display(),
                    dist.dir.display()
                );
            }
        }
        let mut names = BTreeMap::new();
        for tool in &first.tools {
            if let Some(other) = names.insert(tool.name.as_str(), tool) {
                bail!("{} and {} would both be installed as {}", other.path(), tool.path(), tool.name);
            }
            ensure!(!first.executables.contains(&tool.name), "{} has the name of a Lighter executable", tool.path());
        }
        Ok(Inputs {
            version,
            executables: first.executables.iter().cloned().collect(),
            tools: first.tools.iter().cloned().collect(),
            tool_texts: first.tool_texts.iter().cloned().collect(),
            texts: first.texts.iter().cloned().collect(),
            sboms: first.sboms.iter().cloned().collect(),
            minimum_system: minimum,
            dists,
        })
    }
}

fn check_notices_header(dir: &Path, version: &Version, target: &Target) -> Result<()> {
    let path = dir.join(NOTICES);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let want = format!("Lighter {version} for {target}");
    let found = text.lines().nth(1).unwrap_or_default();
    ensure!(
        found == want,
        "{} says {found:?}, not {want:?}: the dist folder is from another version; run `cargo xtask dist --target \
         {target}` again",
        path.display()
    );
    Ok(())
}

/// Sorts a dist folder's files. Anything packaging would not know where to put is an error,
/// so no file is silently left out of a package.
fn read_tree(dist: &Dist) -> Result<Tree> {
    let mut tree = Tree::default();
    let mut libraries = Vec::new();
    let mut unexpected = Vec::new();
    for path in files(&dist.dir)? {
        let rel = path
            .strip_prefix(&dist.dir)?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let parts: Vec<&str> = rel.split('/').collect();
        let mach_o = signature::is_mach_o(&path);
        match parts[..] {
            [checksums::FILE_NAME] | [NOTICES] => {}
            [name] if OWN_LICENSES.contains(&name) => {
                tree.texts.insert(rel);
            }
            [name] if mach_o => {
                tree.executables.insert(name.to_owned());
            }
            ["licenses", ..] => {
                tree.texts.insert(rel);
            }
            ["sbom", name] if name.ends_with(".cdx.json") => {
                tree.sboms.insert(name.to_owned());
            }
            ["tools", "lib", ..] => libraries.push(rel),
            ["tools", family, name] if mach_o => {
                tree.tools.insert(Tool { family: family.to_owned(), name: name.to_owned() });
            }
            ["tools", _, _] => {
                tree.tool_texts.insert(rel);
            }
            _ => unexpected.push(rel),
        }
    }
    if !libraries.is_empty() {
        bail!(
            "{} holds shared libraries ({}). Signed ad hoc with the hardened runtime, Lighter may load only macOS's own \
             libraries, so the bundled tools must be static: pin the static qpdf build of \
             packaging/deps/qpdf/build-macos.sh in packaging/deps.lock.toml (docs/DISTRIBUTION.md §4.2.1)",
            dist.dir.display(),
            libraries.join(", ")
        );
    }
    if !unexpected.is_empty() {
        bail!("{} holds files package-macos does not know where to put: {}", dist.dir.display(), unexpected.join(", "));
    }
    Ok(tree)
}

fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_symlink() {
                bail!("{} is a symbolic link; dist folders hold plain files", entry.path().display());
            } else {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

fn differences(a: &Tree, b: &Tree) -> Vec<String> {
    let list = |t: &Tree| -> BTreeSet<String> {
        let mut all: BTreeSet<String> = t.executables.iter().cloned().collect();
        all.extend(t.tools.iter().map(Tool::path));
        all.extend(t.tool_texts.iter().cloned());
        all.extend(t.texts.iter().cloned());
        all.extend(t.sboms.iter().map(|s| format!("sbom/{s}")));
        all
    };
    let (a, b) = (list(a), list(b));
    let mut out: Vec<String> = a.difference(&b).map(|p| format!("only the first has {p}")).collect();
    out.extend(b.difference(&a).map(|p| format!("only the second has {p}")));
    out
}

/// `12.0` → `0x000c_0000`, as `LC_BUILD_VERSION` packs versions.
pub fn pack_version(text: &str) -> Option<u32> {
    let parts: Vec<u32> = text.trim().split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let get = |i: usize| parts.get(i).copied().unwrap_or(0);
    (parts.len() <= 3 && get(0) <= 0xffff && get(1) <= 0xff && get(2) <= 0xff)
        .then(|| (get(0) << 16) | (get(1) << 8) | get(2))
}

/// `0x000c_0000` → `12.0`, `0x000d_0301` → `13.3.1`.
pub fn version_text(packed: u32) -> String {
    let base = format!("{}.{}", packed >> 16, (packed >> 8) & 0xff);
    if packed & 0xff == 0 { base } else { format!("{base}.{}", packed & 0xff) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::package_macos::signature::testing::{self, SIGNED, SIGNED_ENTITLED, Signed};

    pub const VERSION: &str = "1.4.0";

    /// A dist folder for `arch` as `dist` and `sign` leave it, with synthetic Mach-O files.
    pub fn signed_dist(root: &Path, arch: Arch) -> Dist {
        let target = arch.target(Os::MacOs);
        let dir = root.join(target.triple());
        let _ = std::fs::remove_dir_all(&dir);
        let binary = |signed: Signed| match arch {
            Arch::Aarch64 => testing::arm64(Some(signed)),
            Arch::X86_64 => testing::x86_64(Some(signed)),
        };
        let mut files: Vec<(String, Vec<u8>)> = vec![
            ("lighter".into(), binary(SIGNED_ENTITLED)),
            ("lighter-app".into(), binary(SIGNED_ENTITLED)),
            ("lighter-worker".into(), binary(SIGNED)),
            ("lighter-worker-gpl".into(), binary(SIGNED)),
            ("tools/ffmpeg/ffmpeg".into(), binary(SIGNED)),
            ("tools/ffmpeg/ffprobe".into(), binary(SIGNED)),
            ("tools/ffmpeg/LICENSE-GPL-3.0.txt".into(), b"GPL text\n".to_vec()),
            ("tools/qpdf/qpdf".into(), binary(SIGNED)),
            ("tools/qpdf/NOTICE.md".into(), b"qpdf notice\n".to_vec()),
            ("tools/qpdf/COMPONENTS.txt".into(), format!("qpdf with OpenSSL for {}\n", arch.linux()).into_bytes()),
            ("LICENSE-MIT".into(), b"MIT\n".to_vec()),
            ("LICENSE-APACHE".into(), b"Apache\n".to_vec()),
            ("licenses/lighter-worker-gpl-LICENSE.txt".into(), b"GPL-3.0-or-later\n".to_vec()),
            ("licenses/Inter-OFL.txt".into(), b"OFL\n".to_vec()),
            (
                NOTICES.into(),
                format!(
                    "THIRD-PARTY SOFTWARE NOTICES\nLighter {VERSION} for {target}\n\n\nffmpeg 8.1.2 (tools/ffmpeg)\n\n--- \
                     tools/ffmpeg/LICENSE-GPL-3.0.txt ---\n\nGPL text\n\nqpdf 12.4.3 (tools/qpdf)\n\n--- \
                     tools/qpdf/COMPONENTS.txt ---\n\nqpdf with OpenSSL for {}\n",
                    arch.linux()
                )
                .into_bytes(),
            ),
        ];
        for exe in ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl"] {
            files.push((format!("sbom/{exe}.cdx.json"), sbom(exe, &target).into_bytes()));
        }
        for (rel, data) in files {
            let path = dir.join(&rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        checksums::write(&dir).unwrap();
        Dist { arch, target, dir }
    }

    fn sbom(exe: &str, target: &Target) -> String {
        serde_json::json!({
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "metadata": { "component": { "type": "application", "bom-ref": exe, "name": exe, "version": VERSION } },
            "components": [{ "type": "library", "bom-ref": "pkg:cargo/anyhow@1.0.0", "name": "anyhow", "version": "1.0.0", "scope": "required" }],
            "dependencies": [{ "ref": exe, "dependsOn": ["pkg:cargo/anyhow@1.0.0"] }],
            "properties": [{ "name": "target", "value": target.triple() }],
        })
        .to_string()
    }

    pub fn both(root: &Path) -> Vec<Dist> {
        vec![signed_dist(root, Arch::Aarch64), signed_dist(root, Arch::X86_64)]
    }

    pub fn version() -> Version {
        Version::parse(VERSION).unwrap()
    }

    #[test]
    fn two_signed_dists_are_read_and_sorted() {
        let root = crate::testutil::dir("macos-inputs");
        let inputs = Inputs::from_dists(both(&root), version()).unwrap();
        assert_eq!(inputs.executables, ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl"]);
        let tools: Vec<String> = inputs.tools.iter().map(Tool::path).collect();
        assert_eq!(tools, ["tools/ffmpeg/ffmpeg", "tools/ffmpeg/ffprobe", "tools/qpdf/qpdf"]);
        assert_eq!(
            inputs.tool_texts,
            ["tools/ffmpeg/LICENSE-GPL-3.0.txt", "tools/qpdf/COMPONENTS.txt", "tools/qpdf/NOTICE.md"]
        );
        assert_eq!(
            inputs.texts,
            ["LICENSE-APACHE", "LICENSE-MIT", "licenses/Inter-OFL.txt", "licenses/lighter-worker-gpl-LICENSE.txt"]
        );
        assert_eq!(inputs.sboms.len(), 4);
        assert_eq!(version_text(inputs.minimum_system), "12.0");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unsigned_dynamic_or_mismatched_dists_are_refused() {
        let root = crate::testutil::dir("macos-inputs-refused");
        let dists = both(&root);
        // A linker signature only: `sign` has not run.
        std::fs::write(dists[1].dir.join("lighter-worker"), testing::x86_64(Some(testing::LINKER_SIGNED))).unwrap();
        checksums::write(&dists[1].dir).unwrap();
        let err = Inputs::from_dists(dists.clone(), version()).unwrap_err().to_string();
        assert!(
            err.contains("x86_64-apple-darwin/lighter-worker: x86_64: signed without the hardened runtime")
                && err.contains("cargo xtask sign --target aarch64-apple-darwin --target x86_64-apple-darwin"),
            "{err}"
        );

        let dists = both(&root);
        std::fs::create_dir_all(dists[0].dir.join("tools/lib")).unwrap();
        std::fs::write(dists[0].dir.join("tools/lib/libqpdf.30.dylib"), b"lib").unwrap();
        checksums::write(&dists[0].dir).unwrap();
        let err = Inputs::from_dists(dists, version()).unwrap_err().to_string();
        assert!(err.contains("tools/lib/libqpdf.30.dylib") && err.contains("must be static"), "{err}");

        let dists = both(&root);
        std::fs::remove_file(dists[1].dir.join("tools/ffmpeg/ffprobe")).unwrap();
        checksums::write(&dists[1].dir).unwrap();
        let err = Inputs::from_dists(dists, version()).unwrap_err().to_string();
        assert!(err.contains("only the first has tools/ffmpeg/ffprobe"), "{err}");

        let dists = both(&root);
        std::fs::write(dists[0].dir.join("lighter"), b"changed").unwrap();
        let err = format!("{:#}", Inputs::from_dists(dists, version()).unwrap_err());
        assert!(err.contains("changed after `dist`"), "{err}");

        let dists = both(&root);
        let err = Inputs::from_dists(dists, Version::parse("1.5.0").unwrap()).unwrap_err().to_string();
        assert!(err.contains("is from another version"), "{err}");

        let dists = both(&root);
        std::fs::write(dists[0].dir.join("notes.txt"), b"?").unwrap();
        checksums::write(&dists[0].dir).unwrap();
        let err = Inputs::from_dists(dists, version()).unwrap_err().to_string();
        assert!(err.contains("does not know where to put: notes.txt"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn deployment_targets_round_trip() {
        assert_eq!(pack_version("12.0"), Some(0x000c_0000));
        assert_eq!(pack_version("13.3.1"), Some(0x000d_0301));
        assert_eq!(pack_version("x"), None);
        assert_eq!(version_text(0x000d_0301), "13.3.1");
        assert_eq!(version_text(0x000f_0000), "15.0");
    }
}
