//! `cargo xtask fonts`: regenerate `assets/fonts` from the `[[source_font]]` pins with
//! fontTools. With fontTools 4.69.1 the output is byte-identical to the committed files.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::archive;
use crate::cache::{Cache, sha256_file};
use crate::lock::{DepsLock, Pinned, unix_seconds};
use crate::ui;
use crate::workspace::Workspace;

const SCRIPT: &str = include_str!("fonts.py");
/// The fontTools release the committed subsets were made with.
const FONTTOOLS_VERSION: &str = "4.69.1";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Write the fonts here instead of assets/fonts
    #[arg(long, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// Regenerate into a scratch folder and fail if anything differs from assets/fonts
    #[arg(long, conflicts_with = "out")]
    pub check: bool,
}

pub fn run(workspace: &Workspace, args: &Args) -> Result<()> {
    let lock = DepsLock::load(&workspace.lock_path())?;
    let cache = Cache::from_env()?;
    let python = python()?;
    let committed = workspace.root.join("assets").join("fonts");
    let scratch = workspace.scratch_dir("fonts");
    let result = generate(&lock, &cache, &python, &scratch).and_then(|generated| {
        if args.check {
            compare(&generated, &committed)
        } else {
            install(&generated, args.out.as_deref().unwrap_or(&committed))
        }
    });
    std::fs::remove_dir_all(&scratch).ok();
    result
}

/// Builds every font into `<scratch>/out`; nothing outside the scratch folder is touched until
/// all of them succeeded.
fn generate(lock: &DepsLock, cache: &Cache, python: &Path, scratch: &Path) -> Result<Vec<PathBuf>> {
    let out = scratch.join("out");
    if scratch.exists() {
        std::fs::remove_dir_all(scratch).with_context(|| format!("removing {}", scratch.display()))?;
    }
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let mut written = Vec::new();
    for font in &lock.source_font {
        let archive = cache.get(font, false)?;
        ui::status("Subsetting", font.label());
        let source = scratch.join("source").join(format!("{}.ttf", font.output));
        std::fs::create_dir_all(source.parent().unwrap_or(scratch))?;
        std::fs::write(&source, archive::read_member(&archive, &font.member)?)?;
        let ttf = out.join(format!("{}.ttf", font.output));
        let woff2 = out.join(format!("{}.woff2", font.output));
        let job = serde_json::json!({
            "source": source,
            "features": font.features,
            "unicodes": font.unicodes,
            "axes": font.axes,
            "outputs": [
                { "path": ttf, "flavor": null, "modified_unix": unix_seconds(&font.modified.ttf)? },
                { "path": woff2, "flavor": "woff2", "modified_unix": unix_seconds(&font.modified.woff2)? },
            ],
        });
        let version = run_python(python, &job)?;
        if version.trim() != FONTTOOLS_VERSION {
            ui::warn(format!(
                "fontTools {} differs from the {FONTTOOLS_VERSION} the committed subsets were made with; output may differ byte-wise",
                version.trim()
            ));
        }
        let license = out.join(&font.license_output);
        std::fs::write(&license, archive::read_member(&archive, &font.license_member)?)?;
        written.extend([ttf, woff2, license]);
    }
    Ok(written)
}

fn compare(generated: &[PathBuf], committed: &Path) -> Result<()> {
    let mut differ = Vec::new();
    for path in generated {
        let name = path.file_name().unwrap_or_default();
        let theirs = committed.join(name);
        if !theirs.is_file() || sha256_file(path)? != sha256_file(&theirs)? {
            differ.push(name.to_string_lossy().into_owned());
        }
    }
    if !differ.is_empty() {
        bail!("regenerated fonts differ from {}: {}", committed.display(), differ.join(", "));
    }
    ui::status(
        "Checked",
        format!("{} files in {} are byte-identical to a fresh build", generated.len(), ui::path(committed)),
    );
    Ok(())
}

/// Copies the generated files into `dest`, each through a temporary name and a rename, so a
/// font file is never left half written.
fn install(generated: &[PathBuf], dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    for path in generated {
        let name = path.file_name().context("generated file without a name")?;
        let target = dest.join(name);
        let temp = dest.join(format!(".{}.xtask-tmp", name.to_string_lossy()));
        std::fs::copy(path, &temp).with_context(|| format!("writing {}", temp.display()))?;
        std::fs::rename(&temp, &target).with_context(|| format!("replacing {}", target.display()))?;
        ui::status("Wrote", format!("{} ({})", ui::path(&target), ui::bytes(std::fs::metadata(&target)?.len())));
    }
    Ok(())
}

/// `$LIGHTER_PYTHON`, else `python3`, else `python`, with fontTools and brotli importable.
fn python() -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = match std::env::var_os("LIGHTER_PYTHON") {
        Some(p) => vec![p.into()],
        None => vec!["python3".into(), "python".into()],
    };
    for candidate in &candidates {
        let ok = Command::new(candidate)
            .args(["-I", "-c", "import fontTools, brotli"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(candidate.clone());
        }
    }
    bail!(
        "no Python with fontTools and brotli found (tried {}); install them with \
         `python -m pip install fonttools=={FONTTOOLS_VERSION} brotli` or point LIGHTER_PYTHON at a Python that has them",
        candidates.iter().map(|c| c.display().to_string()).collect::<Vec<_>>().join(", ")
    )
}

fn run_python(python: &Path, job: &serde_json::Value) -> Result<String> {
    let mut child = Command::new(python)
        .args(["-I", "-c", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("starting {}", python.display()))?;
    child.stdin.take().context("python stdin")?.write_all(job.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("the fontTools subsetter failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
