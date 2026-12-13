//! Where the universal files go in `Lighter.app` and in the CLI tarball, and the files both
//! derive from the two dist folders: one universal Mach-O file per executable and tool
//! ([`lipo`]), the licence texts, the merged third-party notices, the per-target SBOMs and the
//! install channel.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use super::inputs::{Inputs, NOTICES};
use super::{lipo, signature};
use crate::package::{CHANNEL_FILE, Channel, Version};
use crate::workspace::Target;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `Lighter.app/Contents/…`.
    App,
    /// `lighter-<ver>-macos-universal/…`.
    Tarball,
}

impl Kind {
    /// Lighter's executables.
    pub fn executables_dir(self) -> &'static str {
        match self {
            Kind::App => "Contents/MacOS",
            Kind::Tarball => "",
        }
    }

    /// The bundled tools, flat: what `ToolLocator` searches beside the executables.
    pub fn tools_dir(self) -> &'static str {
        match self {
            Kind::App => "Contents/Helpers",
            Kind::Tarball => "tools",
        }
    }

    /// Licences, notices, SBOMs and the channel file.
    pub fn documents_dir(self) -> &'static str {
        match self {
            Kind::App => "Contents/Resources",
            Kind::Tarball => "",
        }
    }

    fn channel(self) -> Channel {
        match self {
            Kind::App => Channel::Dmg,
            Kind::Tarball => Channel::Tar,
        }
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") }
}

/// Writes the parts both layouts share below `root` and returns the Mach-O files written, as
/// `/`-separated paths relative to `root`.
pub fn stage(inputs: &Inputs, kind: Kind, root: &Path) -> Result<Vec<String>> {
    let mut binaries = Vec::new();
    let universal = |rel_in: &str, rel_out: &str| -> Result<()> {
        let sources: Vec<std::path::PathBuf> = inputs.dists.iter().map(|d| d.dir.join(rel_in)).collect();
        let sources: Vec<&Path> = sources.iter().map(|p| p.as_path()).collect();
        let out = root.join(rel_out);
        create_parent(&out)?;
        lipo::create(&sources, &out).with_context(|| format!("making the universal {rel_out}"))
    };
    for exe in &inputs.executables {
        let rel = join(kind.executables_dir(), exe);
        universal(exe, &rel)?;
        binaries.push(rel);
    }
    for tool in &inputs.tools {
        let rel = join(kind.tools_dir(), &tool.name);
        universal(&tool.path(), &rel)?;
        binaries.push(rel);
    }

    let docs = kind.documents_dir();
    for rel in &inputs.texts {
        copy(&inputs.dists[0].dir.join(rel), &root.join(join(docs, rel)))?;
    }
    let (texts, renames) = tool_text_places(inputs)?;
    for (rel, source) in &texts {
        let out = root.join(join(docs, rel));
        ensure!(!out.exists(), "{rel} would be written twice (a tool family named like a file in licenses/?)");
        copy(source, &out)?;
    }
    let families: Vec<&str> = inputs.tools.iter().map(|t| t.family.as_str()).collect();
    let mut parts = Vec::new();
    for (dist, renames) in inputs.dists.iter().zip(&renames) {
        let path = dist.dir.join(NOTICES);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        parts.push((dist.target.clone(), relabel(&text, kind.tools_dir(), &families, renames)));
    }
    write(&root.join(join(docs, NOTICES)), merge_notices(&inputs.version, &parts)?.as_bytes())?;

    for dist in &inputs.dists {
        for name in &inputs.sboms {
            let rel = format!("sbom/{}/{name}", dist.target);
            copy(&dist.dir.join("sbom").join(name), &root.join(join(docs, &rel)))?;
        }
    }
    write(&root.join(join(docs, CHANNEL_FILE)), format!("{}\n", kind.channel().as_str()).as_bytes())?;
    for rel in &binaries {
        set_mode(&root.join(rel), 0o755)?;
    }
    Ok(binaries)
}

/// Where each tool licence text goes: `licenses/<family>/<file>`, or one file per architecture
/// (`<stem>-<arch>.<ext>`) when the two builds' texts differ. Also returns, per dist, how its
/// notices name each text (`tools/<family>/<file>`) and where the text now is.
#[allow(clippy::type_complexity)]
fn tool_text_places(inputs: &Inputs) -> Result<(BTreeMap<String, std::path::PathBuf>, Vec<BTreeMap<String, String>>)> {
    let mut places = BTreeMap::new();
    let mut renames = vec![BTreeMap::new(); inputs.dists.len()];
    for rel in &inputs.tool_texts {
        let Some(("tools", inside)) = rel.split_once('/') else { bail!("{rel} is not below tools/") };
        let contents: Vec<Vec<u8>> = inputs
            .dists
            .iter()
            .map(|d| std::fs::read(d.dir.join(rel)).with_context(|| format!("reading {}", d.dir.join(rel).display())))
            .collect::<Result<_>>()?;
        let same = contents.windows(2).all(|w| w[0] == w[1]);
        for (i, dist) in inputs.dists.iter().enumerate() {
            let target = if same {
                format!("licenses/{inside}")
            } else {
                let arch = signature::arch_name(dist.arch);
                let (dir, file) = inside.rsplit_once('/').unwrap_or(("", inside));
                let file = match file.rsplit_once('.') {
                    Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{arch}.{ext}"),
                    _ => format!("{file}-{arch}"),
                };
                format!("licenses/{}", join(dir, &file))
            };
            renames[i].insert(rel.clone(), target.clone());
            places.entry(target).or_insert_with(|| dist.dir.join(rel));
        }
    }
    Ok((places, renames))
}

/// Points a dist's notices at the packaged files: each tool licence text at its new place, and
/// each bundled program at the folder it is installed in.
fn relabel(text: &str, tools_dir: &str, families: &[&str], renames: &BTreeMap<String, String>) -> String {
    let mut out = text.to_owned();
    for (from, to) in renames {
        out = out.replace(&format!("--- {from} ---"), &format!("--- {to} ---"));
    }
    if tools_dir != "tools" {
        for family in families {
            out = out.replace(&format!("(tools/{family})"), &format!("({tools_dir}/{family})"));
        }
    }
    out
}

/// One notices file for both architectures. The two dist folders' notices differ only in
/// their second line when the bundled programs are the same builds; otherwise each part
/// follows in full.
pub fn merge_notices(version: &Version, parts: &[(Target, String)]) -> Result<String> {
    let mut bodies = Vec::new();
    for (target, text) in parts {
        let mut lines = text.splitn(3, '\n');
        let (Some(title), Some(header), body) = (lines.next(), lines.next(), lines.next().unwrap_or_default()) else {
            bail!("the {target} notices are empty");
        };
        ensure!(
            header == format!("Lighter {version} for {target}"),
            "the {target} notices begin {header:?}, not \"Lighter {version} for {target}\""
        );
        bodies.push((target, title, body));
    }
    let (_, title, first) = bodies.first().context("no notices to merge")?;
    let targets: Vec<&str> = bodies.iter().map(|(t, _, _)| t.triple()).collect();
    let mut out = format!("{title}\nLighter {version} for macOS, universal ({})\n", targets.join(", "));
    if bodies.iter().all(|(_, _, body)| body == first) {
        out.push_str(first);
        return Ok(out);
    }
    out.push_str(
        "\nEvery program in this package holds one build per architecture, and their third-party notices\n\
         differ, so the notices of each build follow in full.\n",
    );
    for (target, _, body) in &bodies {
        out.push_str(&format!("\n{}\nNotices of the {target} build\n{}\n{body}", "#".repeat(78), "#".repeat(78)));
    }
    Ok(out)
}

/// Replaces each `@NAME@` in `template` with its value; a placeholder left over is an error,
/// so a template and its caller cannot drift apart silently.
pub fn fill(name: &str, template: &str, values: &[(&str, &str)]) -> Result<String> {
    let mut out = template.to_owned();
    for (key, value) in values {
        let placeholder = format!("@{key}@");
        ensure!(out.contains(&placeholder), "{name} has no {placeholder}");
        out = out.replace(&placeholder, value);
    }
    for (at, _) in out.match_indices('@') {
        let rest = &out.as_bytes()[at + 1..];
        let len = rest.iter().take_while(|b| b.is_ascii_uppercase() || **b == b'_').count();
        if len > 0 && rest.get(len) == Some(&b'@') {
            bail!("{name} still holds {}", &out[at..at + len + 2]);
        }
    }
    Ok(out)
}

pub fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    Ok(())
}

pub fn write(path: &Path, data: &[u8]) -> Result<()> {
    create_parent(path)?;
    std::fs::write(path, data).with_context(|| format!("writing {}", path.display()))?;
    set_mode(path, 0o644)
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    create_parent(to)?;
    std::fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    set_mode(to, 0o644)
}

/// The permissions a file ships with, whatever the umask of the machine that staged it. Only
/// Unix has them; archives set modes per entry instead.
#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting the permissions of {}", path.display()))
}

#[cfg(not(unix))]
pub fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::read_macho;
    use crate::package::Arch;
    use crate::package_macos::inputs::tests::{both, version};

    fn files(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                } else {
                    out.push(entry.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn the_app_layout_puts_code_in_macos_and_helpers_and_the_rest_in_resources() {
        let root = crate::testutil::dir("macos-layout-app");
        let inputs = Inputs::from_dists(both(&root.join("dist")), version()).unwrap();
        let app = root.join("Lighter.app");
        let binaries = stage(&inputs, Kind::App, &app).unwrap();
        assert_eq!(
            binaries,
            [
                "Contents/MacOS/lighter",
                "Contents/MacOS/lighter-app",
                "Contents/MacOS/lighter-worker",
                "Contents/MacOS/lighter-worker-gpl",
                "Contents/Helpers/ffmpeg",
                "Contents/Helpers/ffprobe",
                "Contents/Helpers/qpdf",
            ]
        );
        let mut want: Vec<String> = binaries.clone();
        want.extend(
            [
                "Contents/Resources/LICENSE-APACHE",
                "Contents/Resources/LICENSE-MIT",
                "Contents/Resources/THIRD_PARTY_NOTICES.txt",
                "Contents/Resources/channel",
                "Contents/Resources/licenses/Inter-OFL.txt",
                "Contents/Resources/licenses/ffmpeg/LICENSE-GPL-3.0.txt",
                "Contents/Resources/licenses/lighter-worker-gpl-LICENSE.txt",
                "Contents/Resources/licenses/qpdf/COMPONENTS-arm64.txt",
                "Contents/Resources/licenses/qpdf/COMPONENTS-x86_64.txt",
                "Contents/Resources/licenses/qpdf/NOTICE.md",
            ]
            .map(String::from),
        );
        for triple in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
            for exe in ["lighter", "lighter-app", "lighter-worker", "lighter-worker-gpl"] {
                want.push(format!("Contents/Resources/sbom/{triple}/{exe}.cdx.json"));
            }
        }
        want.sort();
        assert_eq!(files(&app), want);
        assert_eq!(std::fs::read_to_string(app.join("Contents/Resources/channel")).unwrap(), "dmg\n");
        for rel in &binaries {
            let slices = read_macho(&std::fs::read(app.join(rel)).unwrap()).unwrap();
            let name = rel.rsplit('/').next().unwrap();
            assert!(signature::problems(name, &slices, &[Arch::Aarch64, Arch::X86_64]).is_empty(), "{rel}");
        }
        let notices = std::fs::read_to_string(app.join("Contents/Resources/THIRD_PARTY_NOTICES.txt")).unwrap();
        assert!(notices.starts_with(
            "THIRD-PARTY SOFTWARE NOTICES\nLighter 1.4.0 for macOS, universal (aarch64-apple-darwin, x86_64-apple-darwin)\n"
        ));
        // The qpdf texts differ per architecture, so both builds' notices are kept in full, each
        // pointing at its own copy.
        assert!(notices.contains("Notices of the x86_64-apple-darwin build"));
        assert!(notices.contains("--- licenses/qpdf/COMPONENTS-arm64.txt ---"));
        assert!(notices.contains("--- licenses/qpdf/COMPONENTS-x86_64.txt ---"));
        assert!(notices.contains("--- licenses/ffmpeg/LICENSE-GPL-3.0.txt ---"));
        assert!(notices.contains("ffmpeg 8.1.2 (Contents/Helpers/ffmpeg)"));
        assert!(!notices.contains("tools/"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_tarball_layout_is_the_cli_with_flat_tools() {
        let root = crate::testutil::dir("macos-layout-tar");
        let inputs = Inputs::from_dists(both(&root.join("dist")), version()).unwrap();
        let folder = root.join("lighter-1.4.0-macos-universal");
        let binaries = stage(&inputs, Kind::Tarball, &folder).unwrap();
        assert_eq!(
            binaries,
            [
                "lighter",
                "lighter-app",
                "lighter-worker",
                "lighter-worker-gpl",
                "tools/ffmpeg",
                "tools/ffprobe",
                "tools/qpdf"
            ]
        );
        let all = files(&folder);
        assert!(all.iter().any(|f| f.contains("lighter-app.cdx.json")), "{all:?}");
        assert!(all.contains(&"sbom/x86_64-apple-darwin/lighter.cdx.json".to_owned()));
        assert_eq!(std::fs::read_to_string(folder.join("channel")).unwrap(), "tar\n");
        let notices = std::fs::read_to_string(folder.join("THIRD_PARTY_NOTICES.txt")).unwrap();
        assert!(notices.contains("ffmpeg 8.1.2 (tools/ffmpeg)"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn identical_notices_merge_into_one() {
        let v = version();
        let arm = Target::new("aarch64-apple-darwin").unwrap();
        let x86 = Target::new("x86_64-apple-darwin").unwrap();
        let text = |t: &Target| format!("THIRD-PARTY SOFTWARE NOTICES\nLighter 1.4.0 for {t}\n\nbody\n");
        let merged = merge_notices(&v, &[(arm.clone(), text(&arm)), (x86.clone(), text(&x86))]).unwrap();
        assert_eq!(
            merged,
            "THIRD-PARTY SOFTWARE NOTICES\nLighter 1.4.0 for macOS, universal (aarch64-apple-darwin, \
             x86_64-apple-darwin)\n\nbody\n"
        );
        let err = merge_notices(&v, &[(arm.clone(), text(&x86))]).unwrap_err().to_string();
        assert!(err.contains("not \"Lighter 1.4.0 for aarch64-apple-darwin\""), "{err}");
    }

    #[test]
    fn templates_must_be_filled_completely() {
        assert_eq!(fill("t", "a @X@ b @Y@", &[("X", "1"), ("Y", "2")]).unwrap(), "a 1 b 2");
        assert!(fill("t", "a @X@", &[("Y", "2")]).unwrap_err().to_string().contains("has no @Y@"));
        let err = fill("t", "a @X@ @LEFT_OVER@", &[("X", "1")]).unwrap_err().to_string();
        assert!(err.contains("still holds @LEFT_OVER@"), "{err}");
        assert_eq!(fill("t", "mail a@b.c @X@", &[("X", "1")]).unwrap(), "mail a@b.c 1");
        assert!(fill("t", "a@b.c @X@ @Y@", &[("X", "1")]).unwrap_err().to_string().contains("still holds @Y@"));
    }
}
