//! The AppImage: an AppDir squashed with `mksquashfs` and
//! appended to the pinned type2 runtime, which is static and needs no libfuse on the user's
//! machine.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use crate::package::LINUX_APP_ID;
use crate::package::archive::{Entry, MODE_EXECUTABLE, MODE_FILE};
use crate::workspace;

/// The oldest squashfs-tools that writes zstd and sets every time from the command line.
const MKSQUASHFS_MIN: (u32, u32) = (4, 4);

/// The AppDir: `AppRun`, the desktop entry, the icon and `.DirIcon` at the top, and `usr/`.
pub fn app_dir(usr: Vec<Entry>, packaging: &Path) -> Vec<Entry> {
    let desktop = format!("{LINUX_APP_ID}.desktop");
    let icon = format!("{LINUX_APP_ID}.svg");
    let mut out = usr;
    out.push(Entry::file("AppRun", packaging.join("appimage/AppRun"), MODE_EXECUTABLE));
    out.push(Entry::file(desktop.clone(), packaging.join("share/applications").join(&desktop), MODE_FILE));
    out.push(Entry::file(icon.clone(), packaging.join("share/icons/hicolor/scalable/apps").join(&icon), MODE_FILE));
    out.push(Entry::symlink(".DirIcon", icon));
    out
}

/// Squashes `entries` (staged in `work/AppDir`) and writes `runtime` + the image to `out`.
pub fn build(work: &Path, entries: &[Entry], runtime: &Path, out: &Path, mtime: u64) -> Result<()> {
    check_mksquashfs()?;
    let app_dir = work.join("AppDir");
    super::layout::stage(&app_dir, entries)?;
    let payload = work.join("payload.squashfs");
    let time = mtime.to_string();
    workspace::run(
        Command::new("mksquashfs")
            // The explicit timestamp flags conflict with this environment variable.
            .env_remove("SOURCE_DATE_EPOCH")
            .arg(&app_dir)
            .arg(&payload)
            .args(["-all-root", "-noappend", "-no-xattrs", "-quiet", "-no-progress"])
            .args(["-comp", "zstd"])
            .args(["-mkfs-time", &time, "-all-time", &time]),
    )?;
    let mut file = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
    for part in [runtime, payload.as_path()] {
        let mut from = std::fs::File::open(part).with_context(|| format!("opening {}", part.display()))?;
        std::io::copy(&mut from, &mut file).with_context(|| format!("writing {}", out.display()))?;
    }
    file.flush()?;
    drop(file);
    set_executable(out)
}

fn check_mksquashfs() -> Result<()> {
    let out = Command::new("mksquashfs").arg("-version").output().context(
        "the AppImage needs mksquashfs 4.4 or later (squashfs-tools; Ubuntu 22.04+, Debian 11+, Fedora, openSUSE)",
    )?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = parse_version(&text).with_context(|| format!("mksquashfs printed no version: {}", text.trim()))?;
    if version < MKSQUASHFS_MIN {
        bail!(
            "mksquashfs {}.{} cannot write the AppImage: zstd and -mkfs-time/-all-time need squashfs-tools {}.{} or \
             later (Ubuntu 22.04+, Debian 11+, Fedora, openSUSE)",
            version.0,
            version.1,
            MKSQUASHFS_MIN.0,
            MKSQUASHFS_MIN.1
        );
    }
    Ok(())
}

/// `mksquashfs version 4.6.1 (2023/03/25)` → (4, 6); `4.3-git` → (4, 3).
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let word = text.split_whitespace().skip_while(|w| *w != "version").nth(1)?;
    let mut parts = word.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} executable", path.display()))
}

#[cfg(not(unix))]
fn set_executable(_: &Path) -> Result<()> {
    Ok(())
}

/// Checks that `runtime` is an AppImage type2 runtime (ELF with the `AI\x02` magic at 8).
pub fn check_runtime(runtime: &Path) -> Result<()> {
    let head = std::fs::read(runtime).with_context(|| format!("reading {}", runtime.display()))?;
    ensure!(
        head.len() > 16 && head.starts_with(b"\x7fELF") && &head[8..11] == b"AI\x02",
        "{} is not an AppImage type2 runtime",
        runtime.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mksquashfs_versions_are_read() {
        assert_eq!(parse_version("mksquashfs version 4.6.1 (2023/03/25)\ncopyright"), Some((4, 6)));
        assert_eq!(parse_version("mksquashfs version 4.3-git (2014/06/09)"), Some((4, 3)));
        assert_eq!(parse_version("nothing"), None);
        assert!((4, 3) < MKSQUASHFS_MIN && (4, 6) >= MKSQUASHFS_MIN && (5, 0) >= MKSQUASHFS_MIN);
    }

    #[test]
    fn the_app_dir_has_its_top_level_files() {
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("../packaging/linux");
        let entries = app_dir(Vec::new(), &packaging);
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            ["AppRun", "io.github.lighter_app.lighter.desktop", "io.github.lighter_app.lighter.svg", ".DirIcon"]
        );
        for entry in &entries {
            if let crate::package::archive::Kind::File { source: crate::package::archive::Source::File(p), .. } =
                &entry.kind
            {
                assert!(p.is_file(), "{} is missing", p.display());
            }
        }
    }
}
