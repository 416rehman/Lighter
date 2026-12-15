//! Where things are: the workspace root, cargo's target directory, the host triple, the release
//! targets, and how to run cargo for them.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

/// The targets Lighter ships for.
pub const RELEASE_TARGETS: [&str; 6] = [
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

/// A Rust target triple with the naming rules of its platform.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Target(String);

impl Target {
    pub fn new(triple: &str) -> Result<Target> {
        let target = Target(triple.trim().to_owned());
        if target.0.is_empty() || target.0.contains(char::is_whitespace) {
            bail!("{triple:?} is not a target triple");
        }
        target.os()?;
        Ok(target)
    }

    pub fn triple(&self) -> &str {
        &self.0
    }

    pub fn os(&self) -> Result<Os> {
        if self.0.contains("-windows") {
            Ok(Os::Windows)
        } else if self.0.contains("-apple-darwin") {
            Ok(Os::MacOs)
        } else if self.0.contains("-linux") {
            Ok(Os::Linux)
        } else {
            bail!("{} is not a Windows, Linux or macOS target", self.0)
        }
    }

    fn os_or_linux(&self) -> Os {
        self.os().unwrap_or(Os::Linux)
    }

    pub fn is_windows(&self) -> bool {
        self.os_or_linux() == Os::Windows
    }

    /// `lighter` → `lighter.exe` on Windows.
    pub fn exe(&self, name: &str) -> String {
        if self.is_windows() { format!("{name}.exe") } else { name.to_owned() }
    }

    /// The file cargo writes for cdylib `name`.
    pub fn cdylib(&self, name: &str) -> String {
        match self.os_or_linux() {
            Os::Windows => format!("{name}.dll"),
            Os::MacOs => format!("lib{name}.dylib"),
            Os::Linux => format!("lib{name}.so"),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The workspace this xtask belongs to.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub root: PathBuf,
    pub target_dir: PathBuf,
    pub host: Target,
    pub version: String,
    /// Pass `--locked` to every cargo command (release CI): fail instead of updating
    /// `Cargo.lock`.
    pub locked: bool,
}

fn locate_root(manifest_parent: Option<&Path>, cwd: &Path) -> Option<PathBuf> {
    if let Some(dir) = manifest_parent.filter(|p| p.join("Cargo.toml").is_file()) {
        return Some(dir.to_path_buf());
    }
    cwd.ancestors()
        .find(|p| p.join("Cargo.toml").is_file() && p.join("xtask/Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

impl Workspace {
    /// Finds the workspace (this crate's parent), cargo's target directory (honouring
    /// `CARGO_TARGET_DIR` and `build.target-dir`) and the host triple.
    pub fn locate() -> Result<Workspace> {
        let cwd = std::env::current_dir().context("reading current directory")?;
        let root = locate_root(Path::new(env!("CARGO_MANIFEST_DIR")).parent(), &cwd)
            .context("cannot locate Lighter workspace root")?;
        let output = Command::new(cargo())
            .args(["metadata", "--no-deps", "--format-version", "1", "--offline"])
            .current_dir(&root)
            .stderr(Stdio::inherit())
            .output()
            .context("running cargo metadata")?;
        if !output.status.success() {
            bail!("cargo metadata failed ({})", output.status);
        }
        let meta: serde_json::Value = serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;
        let target_dir = meta["target_directory"].as_str().context("cargo metadata has no target_directory")?.into();
        let version = meta["packages"]
            .as_array()
            .and_then(|p| p.iter().find(|p| p["name"] == "lighter-cli"))
            .and_then(|p| p["version"].as_str())
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .to_owned();
        Ok(Workspace { root, target_dir, host: host_target()?, version, locked: false })
    }

    /// `cargo <subcommand>` run from the workspace root, with `--locked` when requested.
    pub fn cargo(&self, subcommand: &str) -> Command {
        let mut command = Command::new(cargo());
        command.current_dir(&self.root).arg(subcommand);
        if self.locked {
            command.arg("--locked");
        }
        command
    }

    pub fn lock_path(&self) -> PathBuf {
        self.root.join("packaging").join("deps.lock.toml")
    }

    /// Bundled tools prepared for `target` (`ffmpeg/`, `qpdf/`, `lib/`): usable as
    /// `LIGHTER_TOOLS_DIR` in tests.
    pub fn tools_dir(&self, target: &Target) -> PathBuf {
        self.target_dir.join("lighter-tools").join(target.triple())
    }

    /// Build-time tools (NASM) for the host.
    pub fn build_tools_dir(&self) -> PathBuf {
        self.target_dir.join("lighter-build-tools").join(self.host.triple())
    }

    /// The staged install tree for `target`.
    pub fn dist_dir(&self, target: &Target) -> PathBuf {
        self.target_dir.join("dist").join(target.triple())
    }

    /// Scratch space for one command; callers remove what they no longer need.
    pub fn scratch_dir(&self, name: &str) -> PathBuf {
        self.target_dir.join("xtask").join(name)
    }

    /// Where `cargo build --target <target> --profile <profile>` puts its outputs.
    pub fn artifact_dir(&self, target: &Target, profile: &str) -> PathBuf {
        let profile_dir = match profile {
            "dev" | "test" => "debug",
            "bench" => "release",
            other => other,
        };
        self.target_dir.join(target.triple()).join(profile_dir)
    }
}

/// The cargo that runs us (`$CARGO`), so nested builds use the pinned toolchain.
pub fn cargo() -> PathBuf {
    std::env::var_os("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from)
}

fn host_target() -> Result<Target> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(&rustc).arg("-vV").output().context("running rustc -vV")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let host = text.lines().find_map(|l| l.strip_prefix("host: ")).context("rustc -vV printed no host")?;
    Target::new(host)
}

/// Runs a command with inherited output, failing with its exit status.
pub fn run(command: &mut Command) -> Result<()> {
    let status = command.status().with_context(|| format!("starting {}", describe(command)))?;
    if !status.success() {
        bail!("{} failed ({status})", describe(command));
    }
    Ok(())
}

/// Runs a command and returns its stdout, failing (with its stderr) on a non-zero exit.
pub fn output(command: &mut Command) -> Result<String> {
    let out = command.stdin(Stdio::null()).output().with_context(|| format!("starting {}", describe(command)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{} failed ({}): {}", describe(command), out.status, stderr.trim());
    }
    String::from_utf8(out.stdout).with_context(|| format!("{} printed invalid UTF-8", describe(command)))
}

/// `program arg arg` for messages. Never used for commands that carry secrets.
pub fn describe(command: &Command) -> String {
    let mut text = Path::new(command.get_program()).file_name().unwrap_or_default().to_string_lossy().into_owned();
    for arg in command.get_args() {
        text.push(' ');
        text.push_str(&arg.to_string_lossy());
    }
    text
}

/// Resolves `--target` / `--all-targets` style selections to triples (default: the host).
pub fn select_targets(workspace: &Workspace, targets: &[String], all: bool) -> Result<Vec<Target>> {
    if all {
        parse_targets(RELEASE_TARGETS)
    } else if targets.is_empty() {
        Ok(vec![workspace.host.clone()])
    } else {
        parse_targets(targets)
    }
}

/// Parses triples, keeping the first occurrence of each (`--target a --target b --target a`
/// builds `a` once).
pub fn parse_targets<S: AsRef<str>>(triples: impl IntoIterator<Item = S>) -> Result<Vec<Target>> {
    let mut out: Vec<Target> = Vec::new();
    for triple in triples {
        let target = Target::new(triple.as_ref())?;
        if !out.contains(&target) {
            out.push(target);
        }
    }
    Ok(out)
}

/// Moves the finished `staging` folder to `dest`, replacing what was there. The previous folder
/// is renamed aside before it is deleted, so when it cannot be replaced (a program in it is
/// still running) it stays whole instead of half deleted.
pub fn replace_dir(staging: &Path, dest: &Path) -> Result<()> {
    let name = dest.file_name().context("folder without a name")?.to_string_lossy().into_owned();
    let old = dest.with_file_name(format!("{name}.old"));
    if old.exists() {
        std::fs::remove_dir_all(&old).with_context(|| format!("removing {}", old.display()))?;
    }
    if dest.exists() {
        std::fs::rename(dest, &old)
            .with_context(|| format!("replacing {} (is a program in it still running?)", dest.display()))?;
    }
    if let Err(e) = std::fs::rename(staging, dest) {
        if old.exists() {
            let _ = std::fs::rename(&old, dest);
        }
        return Err(e).with_context(|| format!("moving {} to {}", staging.display(), dest.display()));
    }
    if old.exists()
        && let Err(e) = std::fs::remove_dir_all(&old)
    {
        crate::ui::warn(format!("could not remove the previous {}: {e}", old.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_file_names() {
        let win = Target::new("x86_64-pc-windows-msvc").unwrap();
        let linux = Target::new("aarch64-unknown-linux-gnu").unwrap();
        let mac = Target::new("aarch64-apple-darwin").unwrap();
        assert_eq!(win.exe("lighter"), "lighter.exe");
        assert_eq!(linux.exe("lighter"), "lighter");
        assert_eq!(win.cdylib("lighter_shell_ext"), "lighter_shell_ext.dll");
        assert_eq!(linux.cdylib("nautilus_lighter"), "libnautilus_lighter.so");
        assert_eq!(mac.cdylib("x"), "libx.dylib");
        assert!(Target::new("wasm32-wasip2").unwrap_err().to_string().contains("not a Windows"));
    }

    #[test]
    fn release_targets_parse() {
        for t in RELEASE_TARGETS {
            Target::new(t).unwrap();
        }
    }

    #[test]
    fn repeated_targets_are_selected_once_in_order() {
        let got = parse_targets(["x86_64-pc-windows-msvc", "aarch64-apple-darwin", "x86_64-pc-windows-msvc"]).unwrap();
        let triples: Vec<_> = got.iter().map(Target::triple).collect();
        assert_eq!(triples, ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]);
    }

    #[test]
    fn replacing_a_folder_swaps_it_whole() {
        let root = crate::testutil::dir("replace-dir");
        let (staging, dest) = (root.join("t.partial"), root.join("t"));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("new.txt"), b"new").unwrap();
        // First install: no previous folder.
        replace_dir(&staging, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("new.txt")).unwrap(), b"new");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("newer.txt"), b"newer").unwrap();
        replace_dir(&staging, &dest).unwrap();
        assert!(dest.join("newer.txt").is_file() && !dest.join("new.txt").exists());
        assert!(!staging.exists() && !root.join("t.old").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A file held open without delete sharing (as Windows holds a running program) makes the
    /// replacement fail, and the previous folder must survive intact rather than half deleted.
    #[cfg(windows)]
    #[test]
    fn a_folder_in_use_is_left_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = crate::testutil::dir("replace-dir-busy");
        let (staging, dest) = (root.join("t.partial"), root.join("t"));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(staging.join("lighter.exe"), b"new").unwrap();
        for name in ["a.txt", "lighter.exe", "z.txt"] {
            std::fs::write(dest.join(name), name).unwrap();
        }
        const FILE_SHARE_READ: u32 = 1;
        let held =
            std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(dest.join("lighter.exe")).unwrap();
        let err = replace_dir(&staging, &dest).unwrap_err().to_string();
        assert!(err.contains("still running"), "{err}");
        for name in ["a.txt", "lighter.exe", "z.txt"] {
            assert_eq!(std::fs::read_to_string(dest.join(name)).unwrap(), name, "{name} survived");
        }
        assert!(staging.join("lighter.exe").is_file(), "the new build is kept for the next attempt");
        drop(held);
        replace_dir(&staging, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("lighter.exe")).unwrap(), b"new");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn locate_root_falls_back_to_cwd_when_compile_time_path_is_missing() {
        let dir = crate::testutil::dir("locate-root");
        std::fs::create_dir_all(dir.join("xtask")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(dir.join("xtask/Cargo.toml"), "[package]\n").unwrap();
        let nested = dir.join("crates");
        std::fs::create_dir_all(&nested).unwrap();

        let missing = dir.join("nonexistent-runner/Lighter");
        assert_eq!(locate_root(Some(&missing), &nested), Some(dir.clone()));

        let elsewhere = crate::testutil::dir("locate-elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(locate_root(Some(&dir), &elsewhere), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&elsewhere);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
