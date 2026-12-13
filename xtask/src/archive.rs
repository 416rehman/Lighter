//! Reading `.zip`, `.tar.gz` and `.tar.xz` archives with the lock's `strip` and file rules.
//!
//! Extraction never trusts member names: only members matching a rule are written, always to
//! `<rule dir>/<file name>`, and links may only point at a sibling file of the same rule.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Zip,
    TarGz,
    TarXz,
}

impl Kind {
    pub fn of(name: &str) -> Result<Kind> {
        let lower = name.to_ascii_lowercase();
        let path = lower.split(['?', '#']).next().unwrap_or(&lower);
        if path.ends_with(".zip") {
            Ok(Kind::Zip)
        } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
            Ok(Kind::TarGz)
        } else if path.ends_with(".tar.xz") || path.ends_with(".txz") {
            Ok(Kind::TarXz)
        } else {
            bail!("{name}: unsupported archive type (expected .zip, .tar.gz or .tar.xz)")
        }
    }
}

/// What a member is, after `strip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberKind {
    File {
        mode: Option<u32>,
    },
    /// Symbolic link with its stored target.
    Symlink(String),
    /// Tar hard link to another member (full stripped path).
    HardLink(String),
}

#[derive(Debug, Clone)]
pub struct Member {
    /// Path inside the archive after stripping, `/`-separated.
    pub path: String,
    pub kind: MemberKind,
}

/// Calls `visit` for every file and link member whose path survives `strip`.
pub fn for_each(
    archive: &Path,
    kind: Kind,
    strip: &str,
    visit: &mut dyn FnMut(&Member, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let strip = Strip::new(strip)?;
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    match kind {
        Kind::Zip => {
            let mut zip =
                zip::ZipArchive::new(BufReader::new(file)).with_context(|| format!("reading {}", archive.display()))?;
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }
                let Some(name) = entry.enclosed_name() else {
                    bail!("{}: member {:?} escapes the archive", archive.display(), entry.name());
                };
                let Some(path) = strip.apply(&slash_path(&name)) else { continue };
                let mode = entry.unix_mode();
                let kind = if mode.is_some_and(|m| m & 0o170_000 == 0o120_000) {
                    let mut target = String::new();
                    entry.read_to_string(&mut target)?;
                    MemberKind::Symlink(target)
                } else {
                    MemberKind::File { mode }
                };
                visit(&Member { path, kind }, &mut entry)?;
            }
        }
        Kind::TarGz => tar_entries(archive, flate2::read::GzDecoder::new(BufReader::new(file)), &strip, visit)?,
        Kind::TarXz => tar_entries(archive, lzma_rust2::XzReader::new(BufReader::new(file), true), &strip, visit)?,
    }
    Ok(())
}

fn tar_entries(
    archive: &Path,
    reader: impl Read,
    strip: &Strip,
    visit: &mut dyn FnMut(&Member, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let mut tar = tar::Archive::new(reader);
    for entry in tar.entries().with_context(|| format!("reading {}", archive.display()))? {
        let mut entry = entry.with_context(|| format!("reading {}", archive.display()))?;
        let header = entry.header();
        let entry_type = header.entry_type();
        let raw = entry.path()?.into_owned();
        ensure!(
            raw.components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir)),
            "{}: member {} escapes the archive",
            archive.display(),
            raw.display()
        );
        let Some(path) = strip.apply(&slash_path(&raw)) else { continue };
        let kind = if entry_type.is_file() {
            MemberKind::File { mode: header.mode().ok() }
        } else if entry_type.is_symlink() {
            let target = entry.link_name()?.context("symlink without target")?;
            MemberKind::Symlink(slash_path(&target))
        } else if entry_type.is_hard_link() {
            let target = entry.link_name()?.context("hard link without target")?;
            match strip.apply(&slash_path(&target)) {
                Some(target) => MemberKind::HardLink(target),
                None => continue,
            }
        } else {
            continue;
        };
        visit(&Member { path, kind }, &mut entry)?;
    }
    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Leading path components to remove; each may be a glob (`*/` removes any top folder).
struct Strip(Vec<glob::Pattern>);

impl Strip {
    fn new(strip: &str) -> Result<Strip> {
        let parts = strip.split('/').filter(|p| !p.is_empty());
        let patterns = parts
            .map(|p| glob::Pattern::new(p).with_context(|| format!("strip {strip:?} is not a valid glob")))
            .collect::<Result<_>>()?;
        Ok(Strip(patterns))
    }

    fn apply(&self, path: &str) -> Option<String> {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() <= self.0.len() || !self.0.iter().zip(&parts).all(|(p, c)| p.matches(c)) {
            return None;
        }
        Some(parts[self.0.len()..].join("/"))
    }
}

/// Members matching `pattern` go to `dir/<file name>`.
#[derive(Debug, Clone)]
pub struct Rule {
    pub pattern: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub member: String,
    pub dest: PathBuf,
    /// The rule (index into the rules given) that selected the member.
    pub rule: usize,
}

const MATCH: glob::MatchOptions =
    glob::MatchOptions { case_sensitive: true, require_literal_separator: true, require_literal_leading_dot: false };

/// Extracts the members selected by `rules` (first matching rule wins). Every rule must match
/// at least one member, so a changed upstream layout fails loudly instead of shipping less.
pub fn extract(archive: &Path, strip: &str, rules: &[Rule]) -> Result<Vec<Extracted>> {
    let kind = Kind::of(&archive.to_string_lossy())?;
    let patterns = rules
        .iter()
        .map(|r| glob::Pattern::new(&r.pattern).with_context(|| r.pattern.clone()))
        .collect::<Result<Vec<_>>>()?;
    let mut matched = vec![false; rules.len()];
    let mut out: Vec<Extracted> = Vec::new();
    let mut by_dest: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut links: Vec<(Extracted, MemberKind)> = Vec::new();
    let mut seen_paths: Vec<String> = Vec::new();
    let mut seen_count = 0usize;
    for_each(archive, kind, strip, &mut |member, reader| {
        seen_count += 1;
        if seen_paths.len() < 40 {
            seen_paths.push(member.path.clone());
        }
        let Some(rule) = patterns.iter().position(|p| p.matches_with(&member.path, MATCH)) else {
            return Ok(());
        };
        matched[rule] = true;
        let name = member.path.rsplit('/').next().unwrap_or(&member.path);
        let dest = rules[rule].dir.join(name);
        if let Some(previous) = by_dest.insert(dest.clone(), member.path.clone()) {
            bail!("{} and {} would both be extracted to {}", previous, member.path, dest.display());
        }
        let extracted = Extracted { member: member.path.clone(), dest: dest.clone(), rule };
        match &member.kind {
            MemberKind::File { mode } => {
                std::fs::create_dir_all(&rules[rule].dir)?;
                let mut file = File::create(&dest).with_context(|| format!("creating {}", dest.display()))?;
                std::io::copy(reader, &mut file).with_context(|| format!("extracting {}", member.path))?;
                set_mode(&dest, mode.unwrap_or(0o755))?;
                out.push(extracted);
            }
            link => links.push((extracted, link.clone())),
        }
        Ok(())
    })?;
    if let Some(i) = matched.iter().position(|m| !m) {
        let listing = match seen_count {
            0 => "nothing under that prefix".to_owned(),
            n if n > seen_paths.len() => format!("{} and {} more", seen_paths.join(", "), n - seen_paths.len()),
            _ => seen_paths.join(", "),
        };
        bail!(
            "{}: nothing matches {:?} after stripping {strip:?}; the archive holds {listing}",
            archive.display(),
            rules[i].pattern
        );
    }
    // Links last, once their targets exist. A link may name another link
    // (`libqpdf.so` → `libqpdf.so.30` → `libqpdf.so.30.4.3`) in any archive order, so links are
    // resolved in passes until none is left or a pass makes no progress.
    let mut pending = links;
    while !pending.is_empty() {
        let before = pending.len();
        let mut waiting = Vec::new();
        for (extracted, kind) in pending {
            let source = match &kind {
                MemberKind::Symlink(target) => {
                    ensure!(
                        !target.contains(['/', '\\']) && target != ".." && target != "." && !target.is_empty(),
                        "{}: link {} points outside its folder ({target})",
                        archive.display(),
                        extracted.member
                    );
                    extracted.dest.with_file_name(target)
                }
                MemberKind::HardLink(target) => match out.iter().find(|e| &e.member == target) {
                    Some(e) => e.dest.clone(),
                    None => {
                        waiting.push((extracted, kind));
                        continue;
                    }
                },
                MemberKind::File { .. } => unreachable!("files are extracted directly"),
            };
            // Only what this extraction wrote counts: never a file left over in the folder.
            if !out.iter().any(|e| e.dest == source) {
                waiting.push((extracted, kind));
                continue;
            }
            link_or_copy(&source, &extracted.dest, matches!(kind, MemberKind::Symlink(_)))?;
            out.push(extracted);
        }
        if waiting.len() == before {
            let (extracted, kind) = &waiting[0];
            let target = match kind {
                MemberKind::Symlink(t) | MemberKind::HardLink(t) => t.as_str(),
                MemberKind::File { .. } => "",
            };
            bail!(
                "{}: link {} targets {target}, which is not extracted (or the links form a cycle)",
                archive.display(),
                extracted.member
            );
        }
        pending = waiting;
    }
    Ok(out)
}

/// Unix keeps relative symlinks (package managers preserve them); elsewhere the file is copied.
fn link_or_copy(source: &Path, dest: &Path, symlink: bool) -> Result<()> {
    #[cfg(unix)]
    if symlink {
        let name = source.file_name().context("link target has no name")?;
        std::os::unix::fs::symlink(name, dest).with_context(|| format!("linking {}", dest.display()))?;
        return Ok(());
    }
    let _ = symlink;
    std::fs::copy(source, dest).with_context(|| format!("copying {} to {}", source.display(), dest.display()))?;
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Reads one member (exact path, no stripping) into memory.
pub fn read_member(archive: &Path, member: &str) -> Result<Vec<u8>> {
    let kind = Kind::of(&archive.to_string_lossy())?;
    let mut found = None;
    for_each(archive, kind, "", &mut |m, reader| {
        if m.path == member && found.is_none() {
            let mut data = Vec::new();
            reader.read_to_end(&mut data)?;
            found = Some(data);
        }
        Ok(())
    })?;
    found.with_context(|| format!("{} has no member {member}", archive.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn zip_fixture(path: &Path) {
        let file = File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o755);
        for (name, data) in [
            ("pkg-1.0/bin/tool.exe", &b"tool"[..]),
            ("pkg-1.0/bin/helper.dll", b"dll"),
            ("pkg-1.0/bin/other.txt", b"x"),
            ("pkg-1.0/lib/libtool.so.1.2", b"lib"),
            ("pkg-1.0/LICENSE.txt", b"licence"),
        ] {
            zip.start_file(name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.add_symlink("pkg-1.0/lib/libtool.so.1", "libtool.so.1.2", opts).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn strips_globs_and_flattens() {
        let dir = crate::testutil::dir("archive-zip");
        let archive = dir.join("pkg.zip");
        zip_fixture(&archive);
        let out = dir.join("out");
        let rules = [
            Rule { pattern: "bin/*.exe".into(), dir: out.join("tool") },
            Rule { pattern: "bin/*.dll".into(), dir: out.join("tool") },
            Rule { pattern: "lib/*".into(), dir: out.join("lib") },
            Rule { pattern: "LICENSE.txt".into(), dir: out.join("tool") },
        ];
        let got = extract(&archive, "*/", &rules).unwrap();
        let mut members: Vec<_> = got.iter().map(|e| e.member.as_str()).collect();
        members.sort_unstable();
        assert_eq!(
            members,
            ["LICENSE.txt", "bin/helper.dll", "bin/tool.exe", "lib/libtool.so.1", "lib/libtool.so.1.2"]
        );
        assert_eq!(std::fs::read(out.join("tool/tool.exe")).unwrap(), b"tool");
        assert_eq!(std::fs::read(out.join("lib/libtool.so.1")).unwrap(), b"lib", "link resolves to its target");
        assert!(!out.join("tool/other.txt").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_patterns_and_wrong_strip_fail_with_the_layout() {
        let dir = crate::testutil::dir("archive-missing");
        let archive = dir.join("pkg.zip");
        zip_fixture(&archive);
        let rules = [Rule { pattern: "bin/qpdf".into(), dir: dir.join("out") }];
        let err = extract(&archive, "", &rules).unwrap_err().to_string();
        assert!(err.contains("nothing matches \"bin/qpdf\"") && err.contains("pkg-1.0/bin/tool.exe"), "{err}");
        // Stripping one folder too many (the old qpdf Linux entry) is caught the same way.
        let rules = [Rule { pattern: "bin/*".into(), dir: dir.join("out") }];
        assert!(extract(&archive, "*/*/", &rules).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tar_xz_members_are_read() {
        let dir = crate::testutil::dir("archive-txz");
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_size(3);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, "ffmpeg-n8/bin/ffmpeg", &b"elf"[..]).unwrap();
            builder.finish().unwrap();
        }
        let path = dir.join("t.tar.xz");
        let mut xz = lzma_rust2::XzWriter::new(File::create(&path).unwrap(), lzma_rust2::XzOptions::default()).unwrap();
        xz.write_all(&tar_bytes).unwrap();
        xz.finish().unwrap();
        let got = extract(&path, "ffmpeg-n8/", &[Rule { pattern: "bin/ffmpeg".into(), dir: dir.join("o") }]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(std::fs::read(dir.join("o/ffmpeg")).unwrap(), b"elf");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn link_chains_resolve_in_any_archive_order() {
        let dir = crate::testutil::dir("archive-chain");
        let path = dir.join("chain.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o644);
        // The outermost link comes first and points at another link.
        zip.add_symlink("lib/libqpdf.so", "libqpdf.so.30", opts).unwrap();
        zip.add_symlink("lib/libqpdf.so.30", "libqpdf.so.30.4.3", opts).unwrap();
        zip.start_file("lib/libqpdf.so.30.4.3", opts).unwrap();
        zip.write_all(b"elf").unwrap();
        zip.finish().unwrap();
        let out = dir.join("o");
        let got = extract(&path, "", &[Rule { pattern: "lib/*".into(), dir: out.clone() }]).unwrap();
        assert_eq!(got.len(), 3);
        for name in ["libqpdf.so", "libqpdf.so.30", "libqpdf.so.30.4.3"] {
            assert_eq!(std::fs::read(out.join(name)).unwrap(), b"elf", "{name}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn links_to_files_not_extracted_fail_even_when_a_stale_copy_exists() {
        let dir = crate::testutil::dir("archive-stale");
        let path = dir.join("pkg.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_symlink("lib/libx.so", "libx.so.1", opts).unwrap();
        zip.start_file("lib/other.so", opts).unwrap();
        zip.write_all(b"x").unwrap();
        zip.finish().unwrap();
        let out = dir.join("o");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("libx.so.1"), b"left over from an older extraction").unwrap();
        let err = extract(&path, "", &[Rule { pattern: "lib/*".into(), dir: out }]).unwrap_err().to_string();
        assert!(err.contains("not extracted"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn links_must_stay_in_their_folder() {
        let dir = crate::testutil::dir("archive-link");
        let path = dir.join("evil.zip");
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.add_symlink("lib/libx.so", "../../secret", opts).unwrap();
        zip.finish().unwrap();
        let err = extract(&path, "", &[Rule { pattern: "lib/*".into(), dir: dir.join("o") }]).unwrap_err().to_string();
        assert!(err.contains("outside its folder"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
