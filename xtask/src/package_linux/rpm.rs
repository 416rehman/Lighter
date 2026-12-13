//! The `.rpm`: the installed tree staged with its modes, a file list
//! that owns every folder the package creates (so `dnf remove` leaves none behind), and
//! `rpmbuild -bb` on `packaging/linux/rpm/lighter-app.spec`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::package::archive::{Entry, Kind};
use crate::package::{LINUX_PACKAGE, Version};
use crate::workspace;

/// Folders every rpm distribution's `filesystem` package owns. A package that owned them too
/// would be flagged by rpmlint (`standard-dir-owned-by-package`) and gain nothing.
const SYSTEM_DIRS: [&str; 10] = [
    "etc",
    "usr",
    "usr/bin",
    "usr/lib",
    "usr/lib64",
    "usr/share",
    "usr/share/doc",
    "usr/share/licenses",
    "usr/share/applications",
    "usr/share/icons",
];

/// What the spec says that the staged tree does not.
#[derive(Debug, Clone)]
pub struct Spec<'a> {
    pub version: &'a Version,
    /// `x86_64` or `aarch64`.
    pub arch: &'static str,
    pub maintainer: &'a str,
    pub homepage: &'a str,
    pub bugs: &'a str,
    pub mtime: u64,
}

/// The `%files` list of `entries`: every file and link, and every folder but the system ones.
/// Files under `/etc` are `%config(noreplace)`, the licence folder's files `%license`.
pub fn file_list(entries: &[Entry]) -> Result<String> {
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::from("%defattr(-,root,root,-)\n");
    for entry in sorted {
        let path = &entry.path;
        ensure!(
            !path.contains(|c: char| c.is_whitespace() || "\"'*?[]{}%\\".contains(c)),
            "{path} has a character rpm file lists treat specially"
        );
        match &entry.kind {
            Kind::Dir if SYSTEM_DIRS.contains(&path.as_str()) => {}
            Kind::Dir => writeln!(out, "%dir /{path}")?,
            Kind::File { .. } if path.starts_with("etc/") => writeln!(out, "%config(noreplace) /{path}")?,
            Kind::File { .. } if path.starts_with(&format!("usr/share/licenses/{LINUX_PACKAGE}/")) => {
                writeln!(out, "%license /{path}")?
            }
            Kind::File { .. } | Kind::Symlink { .. } => writeln!(out, "/{path}")?,
        }
    }
    Ok(out)
}

/// Builds the package of `entries` in `work` and returns the path rpmbuild wrote.
pub fn build(work: &Path, spec_template: &Path, spec: &Spec<'_>, entries: &[Entry]) -> Result<PathBuf> {
    which("rpmbuild").context(
        "the .rpm needs rpmbuild (the rpm-build package; release CI builds it in the manylinux_2_28 container)",
    )?;
    let root = work.join("root");
    super::layout::stage(&root, entries)?;
    let files = work.join("files.list");
    std::fs::write(&files, file_list(entries)?).with_context(|| format!("writing {}", files.display()))?;
    let template =
        std::fs::read_to_string(spec_template).with_context(|| format!("reading {}", spec_template.display()))?;
    let version = spec.version.package();
    let (display, tag) = (spec.version.to_string(), spec.version.tag());
    let date = changelog_date(spec.mtime);
    let root_text = root.to_str().context("the staging folder's path is not UTF-8")?;
    let files_text = files.to_str().context("the staging folder's path is not UTF-8")?;
    ensure!(!root_text.contains('\''), "{root_text} has a quote, which the spec's %install cannot hold");
    let text = super::layout::fill(
        &template,
        &[
            ("VERSION", &version),
            ("DISPLAY_VERSION", &display),
            ("TAG", &tag),
            ("HOMEPAGE", spec.homepage),
            ("BUGS", spec.bugs),
            ("MAINTAINER", spec.maintainer),
            ("DATE", &date),
            ("ROOT", root_text),
            ("FILES", files_text),
        ],
    )
    .with_context(|| format!("filling {}", spec_template.display()))?;
    let spec_path = work.join(format!("{LINUX_PACKAGE}.spec"));
    std::fs::write(&spec_path, text).with_context(|| format!("writing {}", spec_path.display()))?;
    let out = work.join("out");
    let define = |name: &str, value: &Path| format!("{name} {}", value.display());
    workspace::run(
        Command::new("rpmbuild")
            .arg("-bb")
            .arg("--quiet")
            .args(["--target", spec.arch])
            .args(["--define", &define("_topdir", &work.join("rpmbuild"))])
            .args(["--define", &define("_rpmdir", &out)])
            .arg(&spec_path)
            .env("SOURCE_DATE_EPOCH", spec.mtime.to_string())
            .env("LC_ALL", "C"),
    )?;
    let built = out.join(format!("{LINUX_PACKAGE}-{version}-1.{}.rpm", spec.arch));
    ensure!(built.is_file(), "rpmbuild did not write {}", built.display());
    Ok(built)
}

/// `Thu Jan 01 2026`, the date format of rpm changelogs.
fn changelog_date(secs: u64) -> String {
    // `Thu, 01 Jan 2026 00:00:00 +0000` → `Thu Jan 01 2026`
    let full = super::deb::rfc2822(secs);
    let parts: Vec<&str> = full.split_whitespace().collect();
    format!("{} {} {} {}", parts[0].trim_end_matches(','), parts[2], parts[1], parts[3])
}

/// The program's path when it is on `PATH`.
pub fn which(program: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
        .with_context(|| format!("{program} is not on PATH"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::archive::{MODE_EXECUTABLE, MODE_FILE};

    #[test]
    fn the_file_list_owns_the_package_folders_only() {
        let entries = super::super::layout::with_parents(vec![
            Entry::bytes("usr/lib/lighter/lighter", b"x".to_vec(), MODE_EXECUTABLE),
            Entry::symlink("usr/bin/lighter", "../lib/lighter/lighter"),
            Entry::symlink("usr/lib64/nautilus/extensions-4/libnautilus-lighter.so", "../../../lib/lighter/x.so"),
            Entry::bytes("etc/xdg/autostart/a.desktop", b"x".to_vec(), MODE_FILE),
            Entry::bytes("usr/share/licenses/lighter-app/LICENSE-MIT", b"x".to_vec(), MODE_FILE),
        ]);
        let list = file_list(&entries).unwrap();
        let lines: Vec<&str> = list.lines().collect();
        assert_eq!(
            lines,
            [
                "%defattr(-,root,root,-)",
                "%dir /etc/xdg",
                "%dir /etc/xdg/autostart",
                "%config(noreplace) /etc/xdg/autostart/a.desktop",
                "/usr/bin/lighter",
                "%dir /usr/lib/lighter",
                "/usr/lib/lighter/lighter",
                "%dir /usr/lib64/nautilus",
                "%dir /usr/lib64/nautilus/extensions-4",
                "/usr/lib64/nautilus/extensions-4/libnautilus-lighter.so",
                "%dir /usr/share/licenses/lighter-app",
                "%license /usr/share/licenses/lighter-app/LICENSE-MIT",
            ]
        );
        assert!(file_list(&[Entry::bytes("usr/share/a b", b"x".to_vec(), MODE_FILE)]).is_err());
    }

    #[test]
    fn changelog_dates_are_rpm_dates() {
        assert_eq!(changelog_date(1_767_225_600), "Thu Jan 01 2026");
        assert_eq!(changelog_date(1_781_270_100), "Fri Jun 12 2026");
    }
}
