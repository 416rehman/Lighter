//! Where Lighter keeps its files, and path helpers shared by discovery, output and trash.
//!
//! | | Windows | macOS | Linux |
//! | --- | --- | --- | --- |
//! | config | `%APPDATA%\Lighter` | `~/Library/Application Support/Lighter` | `$XDG_CONFIG_HOME/lighter` (`~/.config/lighter`) |
//! | data (journal) | `%LOCALAPPDATA%\Lighter` | `~/Library/Application Support/Lighter` | `$XDG_DATA_HOME/lighter` |
//! | cache (scratch) | `%LOCALAPPDATA%\Lighter\cache` | `~/Library/Caches/Lighter` | `$XDG_CACHE_HOME/lighter` |
//! | runtime | `%TEMP%\Lighter` | `$TMPDIR/lighter-<uid>` | `$XDG_RUNTIME_DIR/lighter` or `/tmp/lighter-<uid>` |
//!
//! `LIGHTER_CONFIG_DIR`, `LIGHTER_DATA_DIR` and `LIGHTER_CACHE_DIR` override the defaults
//! (portable installs, CI). Scratch space lives under the cache directory rather than the
//! runtime directory because `$XDG_RUNTIME_DIR` and some `/tmp`s are RAM-backed and too small
//! for video intermediates.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf, Prefix};

/// No usable home or known folder could be determined.
#[derive(Debug, thiserror::Error)]
#[error("cannot determine the {which} directory: {reason}; set {env} to choose one")]
pub struct PathsError {
    pub which: &'static str,
    pub env: &'static str,
    pub reason: &'static str,
}

/// The directories one Lighter installation uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    /// The per-user locations of this OS (table above), honouring the `LIGHTER_*_DIR` overrides.
    pub fn system() -> Result<Paths, PathsError> {
        let config_dir = env_dir("LIGHTER_CONFIG_DIR").map_or_else(default_config_dir, Ok)?;
        let data_dir = env_dir("LIGHTER_DATA_DIR").map_or_else(default_data_dir, Ok)?;
        let cache_dir = env_dir("LIGHTER_CACHE_DIR").map_or_else(default_cache_dir, Ok)?;
        Ok(Paths { config_dir, data_dir, cache_dir, runtime_dir: default_runtime_dir() })
    }

    /// Everything below one directory (`<root>/config`, `<root>/data`, ...). Used by tests and
    /// portable installs.
    pub fn rooted(root: impl Into<PathBuf>) -> Paths {
        let root = root.into();
        Paths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            runtime_dir: root.join("runtime"),
        }
    }

    /// `<config_dir>/config.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// `<config_dir>/plugins`, scanned for Wasmtime component plugins.
    pub fn plugins_dir(&self) -> PathBuf {
        self.config_dir.join("plugins")
    }

    /// `<data_dir>/journal`, one undo journal per session that changed files on disk.
    pub fn journal_dir(&self) -> PathBuf {
        self.data_dir.join("journal")
    }

    /// `<data_dir>/journal/<session>.json`.
    pub fn journal_file(&self, session: &str) -> PathBuf {
        self.journal_dir().join(format!("{session}.json"))
    }

    /// `<cache_dir>/scratch`, parent of every per-process scratch area.
    pub fn scratch_root(&self) -> PathBuf {
        self.cache_dir.join("scratch")
    }

    /// `<cache_dir>/plugins`: machine code compiled from plugins, reused while the plugin and
    /// Lighter stay the same (`%LOCALAPPDATA%\Lighter\cache\plugins` on Windows). Safe to delete.
    pub fn plugin_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("plugins")
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn missing(which: &'static str, env: &'static str) -> PathsError {
    PathsError { which, env, reason: "the OS reported no home or known folder for this user" }
}

#[cfg(target_os = "macos")]
fn default_config_dir() -> Result<PathBuf, PathsError> {
    dirs::config_dir().map(|d| d.join("Lighter")).ok_or_else(|| missing("config", "LIGHTER_CONFIG_DIR"))
}

#[cfg(windows)]
fn default_config_dir() -> Result<PathBuf, PathsError> {
    dirs::config_dir().map(|d| d.join("Lighter")).ok_or_else(|| missing("config", "LIGHTER_CONFIG_DIR"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn default_config_dir() -> Result<PathBuf, PathsError> {
    dirs::config_dir().map(|d| d.join("lighter")).ok_or_else(|| missing("config", "LIGHTER_CONFIG_DIR"))
}

#[cfg(any(windows, target_os = "macos"))]
fn default_data_dir() -> Result<PathBuf, PathsError> {
    dirs::data_local_dir().map(|d| d.join("Lighter")).ok_or_else(|| missing("data", "LIGHTER_DATA_DIR"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn default_data_dir() -> Result<PathBuf, PathsError> {
    dirs::data_local_dir().map(|d| d.join("lighter")).ok_or_else(|| missing("data", "LIGHTER_DATA_DIR"))
}

#[cfg(windows)]
fn default_cache_dir() -> Result<PathBuf, PathsError> {
    dirs::data_local_dir().map(|d| d.join("Lighter").join("cache")).ok_or_else(|| missing("cache", "LIGHTER_CACHE_DIR"))
}

#[cfg(target_os = "macos")]
fn default_cache_dir() -> Result<PathBuf, PathsError> {
    dirs::cache_dir().map(|d| d.join("Lighter")).ok_or_else(|| missing("cache", "LIGHTER_CACHE_DIR"))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn default_cache_dir() -> Result<PathBuf, PathsError> {
    dirs::cache_dir().map(|d| d.join("lighter")).ok_or_else(|| missing("cache", "LIGHTER_CACHE_DIR"))
}

#[cfg(windows)]
fn default_runtime_dir() -> PathBuf {
    std::env::temp_dir().join("Lighter")
}

#[cfg(target_os = "macos")]
fn default_runtime_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    std::env::temp_dir().join(format!("lighter-{uid}"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn default_runtime_dir() -> PathBuf {
    match env_dir("XDG_RUNTIME_DIR") {
        Some(dir) => dir.join("lighter"),
        None => {
            // SAFETY: getuid has no preconditions and cannot fail.
            let uid = unsafe { libc::getuid() };
            PathBuf::from(format!("/tmp/lighter-{uid}"))
        }
    }
}

/// Makes `path` absolute against the current directory without resolving symlinks, so the
/// user sees the names they chose. `\\?\` paths are kept as they are.
pub fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty path"));
    }
    std::path::absolute(path)
}

/// The path without a Windows `\\?\` / `\\?\UNC\` prefix, for display and for shell APIs that
/// reject verbatim paths. Other paths are returned unchanged.
pub fn display_path(path: &Path) -> PathBuf {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut out = match prefix.kind() {
        Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", letter as char)),
        Prefix::VerbatimUNC(host, share) => {
            let mut s = OsString::from(r"\\");
            s.push(host);
            s.push(r"\");
            s.push(share);
            s
        }
        _ => return path.to_path_buf(),
    };
    let rest: PathBuf = components.collect();
    let rest = rest.into_os_string();
    if !rest.is_empty() {
        let starts_with_sep = rest.as_encoded_bytes().first().is_some_and(|b| *b == b'\\' || *b == b'/');
        if !starts_with_sep {
            out.push(r"\");
        }
        out.push(rest);
    }
    PathBuf::from(out)
}

/// A comparison key for "is this the same path": separators unified, verbatim prefix removed,
/// and case folded on file systems that are case-insensitive by default (Windows, macOS).
pub fn path_key(path: &Path) -> Vec<u8> {
    let plain = display_path(path);
    let mut bytes = plain.as_os_str().as_encoded_bytes().to_vec();
    if cfg!(windows) {
        for b in &mut bytes {
            if *b == b'/' {
                *b = b'\\';
            }
        }
        while bytes.len() > 3 && bytes.last() == Some(&b'\\') {
            bytes.pop();
        }
    } else {
        while bytes.len() > 1 && bytes.last() == Some(&b'/') {
            bytes.pop();
        }
    }
    if cfg!(any(windows, target_os = "macos")) {
        bytes.make_ascii_lowercase();
    }
    bytes
}

/// True when `ancestor` is `path` or one of its parent directories (by [`path_key`]).
pub fn is_same_or_ancestor(ancestor_key: &[u8], path_key: &[u8]) -> bool {
    let sep = if cfg!(windows) { b'\\' } else { b'/' };
    if path_key.len() < ancestor_key.len() || &path_key[..ancestor_key.len()] != ancestor_key {
        return false;
    }
    path_key.len() == ancestor_key.len() || path_key[ancestor_key.len()] == sep || ancestor_key.last() == Some(&sep)
}

/// The path in `\\?\` form for Win32 calls that would otherwise stop at `MAX_PATH` (260).
/// `path` must be absolute; relative paths are returned unchanged.
#[cfg(windows)]
pub fn verbatim(path: &Path) -> PathBuf {
    let mut components = path.components();
    match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Verbatim(_) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(_) => {
                path.to_path_buf()
            }
            Prefix::Disk(_) => {
                let mut s = OsString::from(r"\\?\");
                s.push(path.as_os_str());
                PathBuf::from(s)
            }
            Prefix::UNC(..) => {
                let raw = path.as_os_str().as_encoded_bytes();
                // `\\server\share\x` → `\\?\UNC\server\share\x`
                let mut s = OsString::from(r"\\?\UNC\");
                // SAFETY: `raw[2..]` starts after two ASCII backslashes, which is a valid
                // split point of the encoded bytes of the original OsStr.
                s.push(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(&raw[2..]) });
                PathBuf::from(s)
            }
        },
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooted_layout() {
        let p = Paths::rooted("/x");
        assert_eq!(p.config_file(), Path::new("/x").join("config").join("config.toml"));
        assert_eq!(p.journal_file("abc"), Path::new("/x").join("data").join("journal").join("abc.json"));
        assert_eq!(p.plugins_dir(), Path::new("/x").join("config").join("plugins"));
    }

    #[test]
    fn system_paths_resolve_on_this_machine() {
        let p = Paths::system().expect("this machine has a user profile");
        let name = p.config_dir.file_name().unwrap().to_string_lossy().to_lowercase();
        assert_eq!(name, "lighter");
        assert!(p.config_dir.is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_round_trip() {
        assert_eq!(display_path(Path::new(r"\\?\C:\a\b.png")), PathBuf::from(r"C:\a\b.png"));
        assert_eq!(display_path(Path::new(r"\\?\UNC\srv\share\a.png")), PathBuf::from(r"\\srv\share\a.png"));
        assert_eq!(display_path(Path::new(r"C:\a")), PathBuf::from(r"C:\a"));
        assert_eq!(verbatim(Path::new(r"C:\a\b")), PathBuf::from(r"\\?\C:\a\b"));
        assert_eq!(verbatim(Path::new(r"\\srv\share\x")), PathBuf::from(r"\\?\UNC\srv\share\x"));
        assert_eq!(verbatim(Path::new(r"\\?\C:\a")), PathBuf::from(r"\\?\C:\a"));
        assert_eq!(path_key(Path::new(r"\\?\C:\Photos\")), path_key(Path::new("c:/photos")));
    }

    #[test]
    fn ancestry() {
        let root = path_key(&std::env::temp_dir().join("lighter-anc"));
        let child = path_key(&std::env::temp_dir().join("lighter-anc").join("a.png"));
        let sibling = path_key(&std::env::temp_dir().join("lighter-ancestor"));
        assert!(is_same_or_ancestor(&root, &child));
        assert!(is_same_or_ancestor(&root, &root));
        assert!(!is_same_or_ancestor(&root, &sibling));
        assert!(!is_same_or_ancestor(&child, &root));
    }
}
