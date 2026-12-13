//! Ad-hoc signing of a macOS dist folder. Lighter has no
//! Developer ID: every Mach-O file, Lighter's and the bundled tools', is signed ad hoc with the
//! hardened runtime and no timestamp, inside out:
//!
//! 1. the tools (`tools/<family>/*`),
//! 2. the workers,
//! 3. `lighter` and `lighter-app`, with the JIT entitlements Wasmtime needs
//!    (`packaging/macos/lighter.entitlements`).
//!
//! Step 4, sealing `Lighter.app`, is `package-macos`'s, after it has made the universal files;
//! those keep each slice's signature from here. Apple silicon runs only signed code, and the
//! linker's own signature lacks the runtime flag, which is why the tools are re-signed too.
//! Nothing here reads a certificate, a keychain or a password.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::audit::read_macho;
use crate::executables;
use crate::package::{Arch, Scratch};
use crate::package_macos::signature::{self, ENTITLED, ENTITLEMENTS};
use crate::ui;
use crate::workspace::{Target, Workspace, run};

/// One codesign invocation of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Signing {
    path: PathBuf,
    entitlements: bool,
}

/// Signs `<target-dir>/dist/<target>` in place. `notarize` must be false: notarization needs a
/// Developer ID, which Lighter does not use.
pub fn sign(workspace: &Workspace, target: &Target, notarize: bool) -> Result<()> {
    ensure!(
        !notarize,
        "notarization needs an Apple Developer ID, which Lighter does not use; releases are signed ad hoc \
         (docs/DISTRIBUTION.md §2.4)"
    );
    ensure!(
        cfg!(target_os = "macos"),
        "macOS binaries are signed with codesign, on macOS: run `cargo xtask sign --target {target}` on a Mac"
    );
    let dist = workspace.dist_dir(target);
    let steps = plan(&dist, target)?;
    let scratch = Scratch::create(workspace, "sign")?;
    let entitlements = scratch.join("lighter.entitlements");
    std::fs::write(&entitlements, ENTITLEMENTS).with_context(|| format!("writing {}", entitlements.display()))?;
    // Extended attributes (quarantine, Finder info) make codesign refuse a file.
    run(Command::new("xattr").arg("-cr").arg(&dist))?;
    ui::status(
        "Signing",
        format!("{} Mach-O files in {} ad hoc, with the hardened runtime", steps.len(), ui::path(&dist)),
    );
    for step in &steps {
        let mut codesign = Command::new("codesign");
        codesign.args(["--force", "--sign", "-", "--options", "runtime", "--timestamp=none"]);
        if step.entitlements {
            codesign.arg("--entitlements").arg(&entitlements);
        }
        run(codesign.arg(&step.path))?;
        run(Command::new("codesign").args(["--verify", "--strict", "--verbose=2"]).arg(&step.path))?;
    }
    check(&dist, target, &steps)?;
    scratch.finish()
}

/// The files to sign, in order, after checking that each can be: a thin Mach-O file of the
/// target's architecture that loads no library outside macOS's own (the hardened runtime's
/// library validation refuses those in an ad-hoc signed process). Nothing is signed when any
/// file fails.
fn plan(dist: &Path, target: &Target) -> Result<Vec<Signing>> {
    ensure!(dist.is_dir(), "{} does not exist; run `cargo xtask dist --target {target}` first", dist.display());
    let arch = Arch::of(target)?;
    let own: Vec<String> = executables::for_target(target).iter().map(|e| e.shipped_file(target)).collect();
    let mut files = Vec::new();
    mach_o_files(dist, &mut files)?;
    ensure!(!files.is_empty(), "{} holds no Mach-O files", dist.display());

    let mut problems = Vec::new();
    let mut steps = Vec::new();
    for path in files {
        let rel = path.strip_prefix(dist)?.to_string_lossy().replace('\\', "/");
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let data = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let slices = read_macho(&data).with_context(|| format!("reading {}", path.display()))?;
        if slices.len() != 1 || signature::arch_of(slices[0].cputype) != Some(arch) {
            problems.push(format!("{rel}: not a thin {} file", signature::arch_name(arch)));
        }
        for library in signature::foreign_libraries(&slices) {
            problems.push(format!("{rel}: loads {library}"));
        }
        let top_level = !rel.contains('/');
        if top_level && !own.contains(&name) {
            problems.push(format!("{rel}: not one of Lighter's executables ({})", own.join(", ")));
        }
        let order = if !top_level {
            0
        } else if ENTITLED.contains(&name.as_str()) {
            2
        } else {
            1
        };
        steps.push((order, Signing { path, entitlements: top_level && ENTITLED.contains(&name.as_str()) }));
    }
    if !problems.is_empty() {
        bail!(
            "{} cannot be signed for packaging:\n  {}\nAn ad-hoc signed program with the hardened runtime loads only \
             /usr/lib and /System libraries, so bundled tools must be static builds (docs/DISTRIBUTION.md §4.2.1)",
            dist.display(),
            problems.join("\n  ")
        );
    }
    steps.sort_by(|a, b| (a.0, &a.1.path).cmp(&(b.0, &b.1.path)));
    Ok(steps.into_iter().map(|(_, step)| step).collect())
}

/// Reads every signed file back: valid page hashes, ad hoc, the runtime flag, and entitlements
/// exactly where the plan put them. `package-macos` checks the same before it packages.
fn check(dist: &Path, target: &Target, steps: &[Signing]) -> Result<()> {
    let arch = Arch::of(target)?;
    let mut problems = Vec::new();
    for step in steps {
        let data = std::fs::read(&step.path).with_context(|| format!("reading {}", step.path.display()))?;
        let slices = read_macho(&data)?;
        let rel = step.path.strip_prefix(dist)?.to_string_lossy().replace('\\', "/");
        let name = step.path.file_name().unwrap_or_default().to_string_lossy();
        problems.extend(signature::problems(&name, &slices, &[arch]).into_iter().map(|p| format!("{rel}: {p}")));
    }
    ensure!(problems.is_empty(), "codesign left {}:\n  {}", dist.display(), problems.join("\n  "));
    Ok(())
}

fn mach_o_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            mach_o_files(&entry.path(), out)?;
        } else if kind.is_file() && signature::is_mach_o(&entry.path()) {
            out.push(entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package_macos::signature::testing;
    use crate::workspace::Os;

    fn write(dir: &Path, rel: &str, data: &[u8]) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    #[test]
    fn tools_come_first_then_workers_then_the_entitled_executables() {
        let dir = crate::testutil::dir("sign-macos-plan");
        let target = Arch::Aarch64.target(Os::MacOs);
        let linker = testing::arm64(Some(testing::LINKER_SIGNED));
        for rel in [
            "lighter",
            "lighter-app",
            "lighter-worker",
            "lighter-worker-gpl",
            "tools/ffmpeg/ffmpeg",
            "tools/ffmpeg/ffprobe",
            "tools/qpdf/qpdf",
        ] {
            write(&dir, rel, &linker);
        }
        write(&dir, "tools/qpdf/LICENSE.txt", b"Apache-2.0");
        write(&dir, "LICENSE-MIT", b"MIT");
        let steps = plan(&dir, &target).unwrap();
        let order: Vec<(String, bool)> = steps
            .iter()
            .map(|s| (s.path.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/"), s.entitlements))
            .collect();
        let want = [
            ("tools/ffmpeg/ffmpeg", false),
            ("tools/ffmpeg/ffprobe", false),
            ("tools/qpdf/qpdf", false),
            ("lighter-worker", false),
            ("lighter-worker-gpl", false),
            ("lighter", true),
            ("lighter-app", true),
        ];
        assert_eq!(order, want.map(|(p, e)| (p.to_owned(), e)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nothing_is_signed_when_a_file_cannot_be() {
        let dir = crate::testutil::dir("sign-macos-refused");
        let target = Arch::Aarch64.target(Os::MacOs);
        write(&dir, "lighter", &testing::arm64(None));
        write(&dir, "lighter-worker", &testing::x86_64(None));
        write(
            &dir,
            "tools/qpdf/qpdf",
            &testing::thin(object::macho::CPU_TYPE_ARM64, 0, 0x000c_0000, None, &["@rpath/libqpdf.30.dylib"]),
        );
        write(&dir, "stray", &testing::arm64(None));
        let err = plan(&dir, &target).unwrap_err().to_string();
        for part in [
            "lighter-worker: not a thin arm64 file",
            "tools/qpdf/qpdf: loads @rpath/libqpdf.30.dylib",
            "stray: not one of Lighter's executables",
            "bundled tools must be static builds",
        ] {
            assert!(err.contains(part), "{part}: {err}");
        }
        assert!(plan(&dir.join("missing"), &target).unwrap_err().to_string().contains("cargo xtask dist"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signed_files_are_read_back() {
        let dir = crate::testutil::dir("sign-macos-check");
        let target = Arch::Aarch64.target(Os::MacOs);
        write(&dir, "lighter", &testing::arm64(Some(testing::SIGNED_ENTITLED)));
        write(&dir, "lighter-worker", &testing::arm64(Some(testing::SIGNED)));
        write(&dir, "tools/ffmpeg/ffmpeg", &testing::arm64(Some(testing::SIGNED)));
        let steps = plan(&dir, &target).unwrap();
        check(&dir, &target, &steps).unwrap();
        write(&dir, "tools/ffmpeg/ffmpeg", &testing::arm64(Some(testing::LINKER_SIGNED)));
        let err = check(&dir, &target, &steps).unwrap_err().to_string();
        assert!(err.contains("tools/ffmpeg/ffmpeg: arm64: signed without the hardened runtime"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn notarization_is_refused_before_anything_runs() {
        let dir = crate::testutil::dir("sign-macos-workspace");
        let workspace = Workspace {
            root: PathBuf::from("."),
            target_dir: dir.clone(),
            host: Target::new("aarch64-apple-darwin").unwrap(),
            version: "1.0.0".into(),
            locked: false,
        };
        let err = sign(&workspace, &Arch::Aarch64.target(Os::MacOs), true).unwrap_err().to_string();
        assert!(err.contains("Developer ID"), "{err}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
