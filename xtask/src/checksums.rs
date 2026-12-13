//! `cargo xtask checksums`: `SHA256SUMS` for a dist folder, in the format `sha256sum -c`
//! and `shasum -a 256 -c` verify (`<hex>  <path>`, sorted, `/`-separated).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cache::sha256_file;
use crate::ui;
use crate::workspace::{Workspace, select_targets};

pub const FILE_NAME: &str = "SHA256SUMS";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Target triple whose dist folder to checksum (repeatable) [default: the host]
    #[arg(long = "target", value_name = "TRIPLE")]
    pub targets: Vec<String>,
    /// Checksum this folder instead (for example a folder of installers)
    #[arg(long, value_name = "DIR", conflicts_with = "targets")]
    pub dir: Option<PathBuf>,
    /// Verify an existing SHA256SUMS instead of writing one
    #[arg(long)]
    pub verify: bool,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let dirs: Vec<PathBuf> = match &args.dir {
        Some(dir) => vec![dir.clone()],
        None => select_targets(workspace, &args.targets, false)?.iter().map(|t| workspace.dist_dir(t)).collect(),
    };
    for dir in dirs {
        if !dir.is_dir() {
            bail!("{} does not exist; run `cargo xtask dist` first", dir.display());
        }
        if args.verify {
            verify(&dir)?;
        } else {
            write(&dir)?;
        }
    }
    Ok(())
}

/// Writes `<dir>/SHA256SUMS` covering every file below `dir` except itself.
pub fn write(dir: &Path) -> Result<PathBuf> {
    let text = render(dir)?;
    let path = dir.join(FILE_NAME);
    std::fs::write(&path, &text).with_context(|| format!("writing {}", path.display()))?;
    ui::status("Wrote", format!("{} ({} files)", ui::path(&path), text.lines().count()));
    Ok(path)
}

fn render(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect(dir, dir, &mut files)?;
    files.sort();
    let mut out = String::new();
    for rel in files {
        let path = dir.join(&rel);
        out.push_str(&format!("{}  {rel}\n", sha256_file(&path)?));
    }
    Ok(out)
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if rel != FILE_NAME {
                out.push(rel);
            }
        }
    }
    Ok(())
}

/// Checks `<dir>/SHA256SUMS` against the files, and that no file is unlisted.
pub fn verify(dir: &Path) -> Result<()> {
    let path = dir.join(FILE_NAME);
    let recorded = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let actual = render(dir)?;
    if recorded == actual {
        ui::status("Verified", format!("{} ({} files)", ui::path(&path), actual.lines().count()));
        return Ok(());
    }
    let recorded: std::collections::BTreeSet<&str> = recorded.lines().collect();
    let actual: std::collections::BTreeSet<&str> = actual.lines().collect();
    let mut problems: Vec<String> = Vec::new();
    for line in recorded.difference(&actual) {
        problems.push(format!("listed but missing or changed: {}", line.split_once("  ").map_or(*line, |(_, p)| p)));
    }
    for line in actual.difference(&recorded) {
        problems.push(format!("present but not listed as is: {}", line.split_once("  ").map_or(*line, |(_, p)| p)));
    }
    problems.sort();
    problems.dedup();
    bail!("{} does not match {}:\n  {}", path.display(), dir.display(), problems.join("\n  "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_are_sorted_relative_and_verifiable() {
        let dir = crate::testutil::dir("checksums");
        std::fs::create_dir_all(dir.join("tools/qpdf")).unwrap();
        std::fs::write(dir.join("lighter.exe"), b"exe").unwrap();
        std::fs::write(dir.join("tools/qpdf/qpdf.exe"), b"abc").unwrap();
        write(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        let sha = |b: &[u8]| crate::cache::sha256_bytes(b);
        assert_eq!(text, format!("{}  lighter.exe\n{}  tools/qpdf/qpdf.exe\n", sha(b"exe"), sha(b"abc")));
        verify(&dir).unwrap();
        std::fs::write(dir.join("tools/qpdf/qpdf.exe"), b"tampered").unwrap();
        std::fs::write(dir.join("extra.txt"), b"x").unwrap();
        let err = verify(&dir).unwrap_err().to_string();
        assert!(
            err.contains("missing or changed: tools/qpdf/qpdf.exe") && err.contains("not listed as is: extra.txt"),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
