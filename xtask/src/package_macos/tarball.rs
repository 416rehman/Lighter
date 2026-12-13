//! `lighter-<ver>-macos-universal.tar.xz`, the CLI for macOS:
//! `lighter`, its headless codec host, the workers and the flat `tools/` folder, universal and signed as in the dist
//! folders, with the licences, the SBOMs, `channel` (`tar`) and `README.txt`. Nothing in it
//! needs macOS to build, so it is written on any host.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;

use super::inputs::{Inputs, version_text};
use super::layout::{self, Kind, fill, write};
use crate::audit::Expect;
use crate::package::{Artifact, Layout, Output, Repository, Scratch, Version, archive, sbom};
use crate::workspace::{Os, run};

const README: &str = include_str!("../../../packaging/macos/tarball/README.txt");

/// The folder the archive unpacks to: its file name without `.tar.xz`.
pub fn folder(version: &Version) -> String {
    let name = Artifact::MacOsTarball.file_name(version);
    name.strip_suffix(".tar.xz").unwrap_or(&name).to_owned()
}

pub fn readme(inputs: &Inputs, repository: &Repository) -> Result<String> {
    let version = &inputs.version;
    let archive = Artifact::MacOsTarball.file_name(version);
    fill(
        "packaging/macos/tarball/README.txt",
        README,
        &[
            ("VERSION", &version.to_string()),
            ("MINIMUM_SYSTEM_VERSION", &version_text(inputs.minimum_system)),
            ("RELEASE_URL", &repository.release_url(version)),
            ("DOWNLOAD_URL", &format!("{}/releases/download/{}/{archive}", repository.url(), version.tag())),
            ("ARCHIVE", &archive),
            ("FOLDER", &folder(version)),
            ("REPOSITORY", &repository.url()),
        ],
    )
}

/// Writes the tarball into `layout` and its SBOM beside it; `mtime` is every entry's time.
pub fn build(
    inputs: &Inputs,
    layout: &Layout,
    repository: &Repository,
    scratch: &Scratch,
    mtime: u64,
) -> Result<PathBuf> {
    let root = scratch.join("tar");
    let name = folder(&inputs.version);
    let dir = root.join(&name);
    let binaries = layout::stage(inputs, Kind::Tarball, &dir)?;
    write(&dir.join("README.txt"), readme(inputs, repository)?.as_bytes())?;
    super::audit(&dir, &Expect { os: Some(Os::MacOs), universal: true, signed: Some(true), ..Expect::default() })?;
    if cfg!(target_os = "macos") {
        for rel in &binaries {
            run(Command::new("codesign").args(["--verify", "--strict"]).arg(dir.join(rel)))?;
        }
    }

    let executables: BTreeSet<String> = binaries.iter().map(|rel| format!("{name}/{rel}")).collect();
    let entries = archive::tree(&root, "", &|rel, _| executables.contains(rel))?;
    let output = Output::create(layout, Artifact::MacOsTarball)?;
    archive::write_tar_xz(output.part(), entries, mtime)?;
    let dists = inputs.dists.iter().map(|dist| dist.dir.as_path()).collect();
    output.finish(&sbom::Contents { dists, components: Vec::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::contents;
    use crate::package_macos::inputs::tests::{both, version};

    #[test]
    fn the_readme_names_this_release_and_both_quarantine_paths() {
        let root = crate::testutil::dir("macos-readme");
        let inputs = Inputs::from_dists(both(&root), version()).unwrap();
        let repository = Repository::parse("https://github.com/lighter-app/lighter").unwrap();
        let text = readme(&inputs, &repository).unwrap();
        assert!(text.starts_with("Lighter 1.4.0 for macOS"));
        assert!(text.contains(
            "curl -LO https://github.com/lighter-app/lighter/releases/download/v1.4.0/lighter-1.4.0-macos-universal.tar.xz"
        ));
        assert!(text.contains("xattr -d com.apple.quarantine lighter-1.4.0-macos-universal.tar.xz"));
        assert!(text.contains("tar -xf lighter-1.4.0-macos-universal.tar.xz"));
        assert!(text.contains("xattr -dr com.apple.quarantine lighter-1.4.0-macos-universal\n"));
        assert!(text.contains("macOS 12.0 or later"));
        assert!(text.contains("https://github.com/lighter-app/lighter/releases/tag/v1.4.0"));
        assert!(text.contains("./lighter shell install"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_tarball_unpacks_to_one_universal_signed_folder() {
        let root = crate::testutil::dir("macos-tarball");
        let inputs = Inputs::from_dists(both(&root.join("dist")), version()).unwrap();
        let repository = Repository::parse("https://github.com/lighter-app/lighter").unwrap();
        let layout = Layout::at(&root.join("target"), version());
        let scratch = Scratch::create_at(root.join("scratch")).unwrap();
        let file = build(&inputs, &layout, &repository, &scratch, 1_700_000_000).unwrap();
        assert_eq!(file, layout.path_of(Artifact::MacOsTarball));

        // The same inputs give the same bytes.
        let first = std::fs::read(&file).unwrap();
        let again = Scratch::create_at(root.join("scratch-again")).unwrap();
        build(&inputs, &layout, &repository, &again, 1_700_000_000).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), first);

        let unpacked = contents::unpack(&file, Artifact::MacOsTarball, &root.join("unpacked")).unwrap();
        let top: Vec<String> = std::fs::read_dir(&unpacked.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(top, ["lighter-1.4.0-macos-universal"]);
        let found = crate::audit::audit_tree(&unpacked.root, &crate::audit::expect_for_package(Artifact::MacOsTarball))
            .unwrap();
        assert!(found.findings.is_empty(), "{:?}", found.findings);
        assert_eq!(found.own, 4);

        // Modes come from the package, not the staging file system.
        let xz = lzma_rust2::XzReader::new(std::io::BufReader::new(std::fs::File::open(&file).unwrap()), true);
        let mut tar = tar::Archive::new(xz);
        let mut modes = std::collections::BTreeMap::new();
        for entry in tar.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            modes.insert(path, (entry.header().mode().unwrap(), entry.header().mtime().unwrap()));
        }
        let mode =
            |p: &str| modes.get(&format!("lighter-1.4.0-macos-universal/{p}")).unwrap_or_else(|| panic!("{p}")).0;
        assert_eq!(mode("lighter"), 0o755);
        assert_eq!(mode("tools/qpdf"), 0o755);
        assert_eq!(mode("README.txt"), 0o644);
        assert_eq!(mode("channel"), 0o644);
        assert!(modes.values().all(|(_, mtime)| *mtime == 1_700_000_000));

        let bom = sbom::read(&sbom::path_for(&file)).unwrap();
        assert_eq!(sbom::recorded_sha256(&bom), Some(crate::cache::sha256_file(&file).unwrap().as_str()));
        let roots: Vec<String> = bom["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["ref"].as_str())
            .map(str::to_owned)
            .collect();
        assert!(roots.iter().any(|r| r == "x86_64-apple-darwin/lighter"), "{roots:?}");
        assert!(roots.iter().any(|r| r.ends_with("/lighter-app")), "{roots:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
