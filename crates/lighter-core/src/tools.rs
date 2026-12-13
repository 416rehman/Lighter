//! Finds the bundled executables (FFmpeg, ffprobe, qpdf) and Lighter's sandbox workers
//!
//! Installers place tools in a `tools` directory beside the binaries, either flat
//! (`tools/ffmpeg.exe`) or grouped by family (`tools/ffmpeg/ffmpeg.exe`), so both layouts are
//! accepted everywhere. `Lighter.app` keeps them flat in `Contents/Helpers`, beside
//! `Contents/MacOS`, because code signing expects nested executables there

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use lighter_plugin_sdk::SandboxHost;

/// Directory searched before the installation's own `tools` directories.
pub const TOOLS_DIR_ENV: &str = "LIGHTER_TOOLS_DIR";
/// Directory holding `lighter-worker` and `lighter-worker-gpl`, searched before the directory of
/// the running executable.
pub const WORKER_DIR_ENV: &str = "LIGHTER_WORKER_DIR";

/// Where bundled tools and sandbox workers live on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLocator {
    roots: Vec<PathBuf>,
    worker_dirs: Vec<PathBuf>,
    search_path: bool,
}

impl ToolLocator {
    /// Search order: `$LIGHTER_TOOLS_DIR`, `<exe_dir>/tools`, `<exe_dir>/../lib/lighter/tools`,
    /// on macOS `<exe_dir>/../Helpers` (`Lighter.app/Contents/Helpers`), then `PATH` with feature
    /// `system-codecs`.
    pub fn discover() -> Self {
        let exe_dir = current_exe_dir();
        let mut roots: Vec<PathBuf> = env_dir(TOOLS_DIR_ENV).into_iter().collect();
        if let Some(exe_dir) = &exe_dir {
            roots.extend(install_roots(exe_dir));
        }
        dedup(&mut roots);
        Self {
            roots,
            worker_dirs: worker_dirs(env_dir(WORKER_DIR_ENV), exe_dir.as_deref()),
            search_path: cfg!(feature = "system-codecs"),
        }
    }

    /// Tools are looked up in `root` only. Workers are still found the usual way
    /// (`$LIGHTER_WORKER_DIR`, then beside the running executable).
    pub fn with_root(root: PathBuf) -> Self {
        Self {
            roots: vec![root],
            worker_dirs: worker_dirs(env_dir(WORKER_DIR_ENV), current_exe_dir().as_deref()),
            search_path: false,
        }
    }

    /// Look for the worker executables in `dir` only.
    pub fn with_worker_dir(mut self, dir: PathBuf) -> Self {
        self.worker_dirs = vec![dir];
        self
    }

    /// Directories searched for tools, in order (for diagnostics).
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Directories searched for the worker executables, in order (for diagnostics).
    pub fn worker_dirs(&self) -> &[PathBuf] {
        &self.worker_dirs
    }

    /// Absolute path of a bundled tool (`ffmpeg`, `ffprobe`, `qpdf`), if present.
    pub fn path(&self, tool: &str) -> Option<PathBuf> {
        let tool = normalize_tool_name(tool)?;
        let file = executable_file_name(tool);
        let family = family_dir(tool);
        for root in &self.roots {
            let flat = root.join(&file);
            if is_executable(&flat) {
                return Some(absolute(flat));
            }
            let grouped = root.join(family).join(&file);
            if is_executable(&grouped) {
                return Some(absolute(grouped));
            }
        }
        if self.search_path {
            let path = env::var_os("PATH")?;
            return env::split_paths(&path).map(|dir| dir.join(&file)).find(|p| p.is_absolute() && is_executable(p));
        }
        None
    }

    /// `lighter-worker` or `lighter-worker-gpl`; `None` for hosts that are not workers or when the
    /// executable is missing.
    pub fn worker(&self, host: SandboxHost) -> Option<PathBuf> {
        let file = executable_file_name(worker_name(host)?);
        self.worker_dirs.iter().map(|dir| dir.join(&file)).find(|p| is_executable(p)).map(absolute)
    }
}

/// The tool roots of an installation whose executables are in `exe_dir`.
fn install_roots(exe_dir: &Path) -> Vec<PathBuf> {
    let mut roots = vec![exe_dir.join("tools")];
    if let Some(prefix) = exe_dir.parent() {
        roots.push(prefix.join("lib").join("lighter").join("tools"));
        if cfg!(target_os = "macos") {
            roots.push(prefix.join("Helpers"));
        }
    }
    roots
}

/// Executable name (without extension) of the worker for `host`.
pub fn worker_name(host: SandboxHost) -> Option<&'static str> {
    match host {
        SandboxHost::Worker => Some("lighter-worker"),
        SandboxHost::WorkerGpl => Some("lighter-worker-gpl"),
        SandboxHost::InProcess | SandboxHost::ExternalTool => None,
    }
}

/// The family directory a tool may live in (`tools/<family>/<tool>`).
fn family_dir(tool: &str) -> &str {
    match tool {
        "ffmpeg" | "ffprobe" => "ffmpeg",
        "qpdf" | "fix-qdf" | "zlib-flate" => "qpdf",
        other => other,
    }
}

/// Tool names come from codecs; anything that could escape the tools directory is refused.
fn normalize_tool_name(tool: &str) -> Option<&str> {
    let has_exe = tool.len() > 4 && tool.as_bytes()[tool.len() - 4..].eq_ignore_ascii_case(b".exe");
    // `.exe` is ASCII, so cutting it off leaves a character boundary.
    let tool = if cfg!(windows) && has_exe { &tool[..tool.len() - 4] } else { tool };
    let valid = !tool.is_empty()
        && tool.len() <= 64
        && !tool.starts_with('.')
        && tool.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid.then_some(tool)
}

fn executable_file_name(name: &str) -> OsString {
    let mut file = OsString::from(name);
    file.push(env::consts::EXE_SUFFIX);
    file
}

/// `$LIGHTER_WORKER_DIR`, the executable's directory, for cargo's test and example binaries
/// (`target/<profile>/deps`, `.../examples`) the profile directory where `lighter-worker` is built,
/// and on Unix the private program directories of a `/usr` or `/opt` style install
/// (`<prefix>/lib/lighter`, `<prefix>/libexec/lighter`), where distributions keep helpers that
/// users never run themselves.
fn worker_dirs(env_dir: Option<PathBuf>, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env_dir.into_iter().collect();
    if let Some(exe_dir) = exe_dir {
        dirs.push(exe_dir.to_path_buf());
        let in_cargo_subdir = exe_dir.file_name().is_some_and(|n| n == "deps" || n == "examples");
        if in_cargo_subdir && let Some(profile_dir) = exe_dir.parent() {
            dirs.push(profile_dir.to_path_buf());
        }
        if cfg!(unix)
            && let Some(prefix) = exe_dir.parent()
        {
            dirs.push(prefix.join("lib").join("lighter"));
            dirs.push(prefix.join("libexec").join("lighter"));
        }
    }
    dedup(&mut dirs);
    dirs
}

fn current_exe_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    // Resolve symlinks such as /usr/bin/lighter -> /usr/lib/lighter/lighter so the relative
    // layouts are found from the real installation directory.
    let exe = exe.canonicalize().unwrap_or(exe);
    exe.parent().map(Path::to_path_buf)
}

fn env_dir(var: &str) -> Option<PathBuf> {
    let value = env::var_os(var)?;
    (!value.is_empty()).then(|| PathBuf::from(value))
}

fn dedup(paths: &mut Vec<PathBuf>) {
    let mut seen = Vec::with_capacity(paths.len());
    paths.retain(|p| {
        if seen.contains(p) {
            false
        } else {
            seen.push(p.clone());
            true
        }
    });
}

fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch_exe(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn exe(name: &str) -> String {
        format!("{name}{}", env::consts::EXE_SUFFIX)
    }

    #[test]
    fn finds_flat_and_family_layouts() {
        let dir = tempfile::tempdir().unwrap();
        touch_exe(&dir.path().join(exe("qpdf")));
        touch_exe(&dir.path().join("ffmpeg").join(exe("ffmpeg")));
        touch_exe(&dir.path().join("ffmpeg").join(exe("ffprobe")));
        let locator = ToolLocator::with_root(dir.path().to_path_buf());
        assert_eq!(locator.path("qpdf").unwrap(), dir.path().join(exe("qpdf")));
        assert_eq!(locator.path("ffmpeg").unwrap(), dir.path().join("ffmpeg").join(exe("ffmpeg")));
        assert_eq!(locator.path("ffprobe").unwrap(), dir.path().join("ffmpeg").join(exe("ffprobe")));
        assert!(locator.path("gifsicle").is_none());
    }

    #[test]
    fn flat_layout_wins_over_family_layout() {
        // ffprobe, not ffmpeg: on Unix a flat `ffmpeg` file and the `ffmpeg` folder cannot coexist.
        let dir = tempfile::tempdir().unwrap();
        touch_exe(&dir.path().join(exe("ffprobe")));
        touch_exe(&dir.path().join("ffmpeg").join(exe("ffprobe")));
        let locator = ToolLocator::with_root(dir.path().to_path_buf());
        assert_eq!(locator.path("ffprobe").unwrap(), dir.path().join(exe("ffprobe")));
    }

    #[test]
    fn earlier_roots_win() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        touch_exe(&first.path().join("qpdf").join(exe("qpdf")));
        touch_exe(&second.path().join(exe("qpdf")));
        let locator = ToolLocator {
            roots: vec![first.path().to_path_buf(), second.path().to_path_buf()],
            worker_dirs: Vec::new(),
            search_path: false,
        };
        assert_eq!(locator.path("qpdf").unwrap(), first.path().join("qpdf").join(exe("qpdf")));
    }

    #[test]
    fn rejects_names_that_escape_the_root() {
        let dir = tempfile::tempdir().unwrap();
        touch_exe(&dir.path().join(exe("evil")));
        let nested = dir.path().join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let locator = ToolLocator::with_root(nested);
        for name in
            ["../evil", "..", ".", "", "a/b", "a\\b", "/bin/sh", "C:\\x", "ffmpeg\0", "€€", "ffmpeg€.exe", "é.exe"]
        {
            assert!(locator.path(name).is_none(), "{name:?} must be refused");
        }
    }

    #[test]
    fn directories_are_not_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(exe("ffmpeg"))).unwrap();
        let locator = ToolLocator::with_root(dir.path().to_path_buf());
        assert!(locator.path("ffmpeg").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn exe_suffix_in_name_is_accepted_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        touch_exe(&dir.path().join("ffmpeg.exe"));
        let locator = ToolLocator::with_root(dir.path().to_path_buf());
        assert!(locator.path("ffmpeg.EXE").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ffmpeg"), b"data").unwrap();
        let locator = ToolLocator::with_root(dir.path().to_path_buf());
        assert!(locator.path("ffmpeg").is_none());
    }

    #[test]
    fn workers_are_found_by_host() {
        let dir = tempfile::tempdir().unwrap();
        touch_exe(&dir.path().join(exe("lighter-worker")));
        let locator = ToolLocator::with_root(dir.path().join("tools")).with_worker_dir(dir.path().to_path_buf());
        assert_eq!(locator.worker(SandboxHost::Worker).unwrap(), dir.path().join(exe("lighter-worker")));
        assert!(locator.worker(SandboxHost::WorkerGpl).is_none());
        assert!(locator.worker(SandboxHost::InProcess).is_none());
        assert!(locator.worker(SandboxHost::ExternalTool).is_none());
        touch_exe(&dir.path().join(exe("lighter-worker-gpl")));
        assert!(locator.worker(SandboxHost::WorkerGpl).is_some());
    }

    #[test]
    fn worker_search_covers_cargo_layouts() {
        let deps = Path::new("target").join("debug").join("deps");
        let dirs = worker_dirs(Some(PathBuf::from("override")), Some(&deps));
        assert_eq!(&dirs[..3], &[PathBuf::from("override"), deps.clone(), Path::new("target").join("debug")]);
        let installed = Path::new("opt").join("lighter");
        assert_eq!(worker_dirs(None, Some(&installed))[0], installed);
        assert!(worker_dirs(None, None).is_empty());
    }

    #[test]
    fn workers_are_found_in_private_program_dirs_on_unix() {
        let usr = Path::new("usr");
        let dirs = worker_dirs(None, Some(&usr.join("bin")));
        let private = [usr.join("lib").join("lighter"), usr.join("libexec").join("lighter")];
        assert_eq!(dirs[0], usr.join("bin"));
        assert_eq!(private.iter().all(|dir| dirs.contains(dir)), cfg!(unix), "{dirs:?}");
    }

    #[test]
    fn discover_includes_install_layouts() {
        let locator = ToolLocator::discover();
        let exe_dir = current_exe_dir().unwrap();
        assert!(locator.roots().contains(&exe_dir.join("tools")));
        let prefix = exe_dir.parent().unwrap();
        assert!(locator.roots().contains(&prefix.join("lib").join("lighter").join("tools")));
        assert_eq!(locator.roots().contains(&prefix.join("Helpers")), cfg!(target_os = "macos"));
        assert!(locator.worker_dirs().contains(&exe_dir));
    }

    #[test]
    fn app_bundle_helpers_are_found_flat() {
        // Lighter.app/Contents/{MacOS/lighter, Helpers/ffmpeg, Helpers/ffprobe, Helpers/qpdf}.
        let bundle = tempfile::tempdir().unwrap();
        let contents = bundle.path().join("Lighter.app").join("Contents");
        for tool in ["ffmpeg", "ffprobe", "qpdf"] {
            touch_exe(&contents.join("Helpers").join(exe(tool)));
        }
        let roots = install_roots(&contents.join("MacOS"));
        let locator = ToolLocator { roots, worker_dirs: Vec::new(), search_path: false };
        for tool in ["ffmpeg", "ffprobe", "qpdf"] {
            let found = locator.path(tool);
            if cfg!(target_os = "macos") {
                assert_eq!(found.unwrap(), contents.join("Helpers").join(exe(tool)));
            } else {
                assert!(found.is_none(), "Helpers is a macOS bundle folder only");
            }
        }
    }
}
