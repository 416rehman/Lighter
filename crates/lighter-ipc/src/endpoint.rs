//! Where the instance listens.
//!
//! - Windows: `\\.\pipe\lighter-ipc-{user SID}`, e.g. `\\.\pipe\lighter-ipc-S-1-5-21-...-1001`.
//! - Linux: `$XDG_RUNTIME_DIR/lighter/ipc.sock` when `XDG_RUNTIME_DIR` is an absolute path to
//!   a directory owned by this user, otherwise `/tmp/lighter-{uid}/ipc.sock`.
//! - macOS: `$TMPDIR/lighter-{uid}/ipc.sock` (`/tmp/lighter-{uid}/ipc.sock` without `TMPDIR`).
//!
//! On Unix the socket's directory is created with mode 0700 by the server; both sides refuse
//! a directory or socket owned by another user, or a directory others can write to.

use std::ffi::OsStr;
#[cfg(windows)]
use std::ffi::OsString;
use std::fmt;
use std::io;
#[cfg(unix)]
use std::path::{Path, PathBuf};

/// The address of the single-instance endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    #[cfg(windows)]
    name: OsString,
    #[cfg(unix)]
    path: PathBuf,
}

/// The endpoint could not be determined or is malformed.
#[derive(Debug)]
pub enum EndpointError {
    /// The current user's identity could not be read (Windows token / SID lookup).
    Identity(io::Error),
    /// A custom endpoint is not a valid pipe name or socket path.
    Invalid(String),
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EndpointError::Identity(e) => write!(f, "cannot determine the current user for the IPC endpoint: {e}"),
            EndpointError::Invalid(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for EndpointError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EndpointError::Identity(e) => Some(e),
            EndpointError::Invalid(_) => None,
        }
    }
}

impl Endpoint {
    /// The per-user endpoint every Lighter process on this machine agrees on.
    pub fn for_current_user() -> Result<Self, EndpointError> {
        #[cfg(windows)]
        {
            let sid = crate::sys::windows::current_user().map_err(EndpointError::Identity)?;
            Ok(Endpoint { name: OsString::from(format!(r"\\.\pipe\lighter-ipc-{}", sid.string)) })
        }
        #[cfg(unix)]
        {
            Ok(Endpoint { path: default_socket_path() })
        }
    }

    /// A named pipe at a custom name (`\\.\pipe\<name>`), e.g. for tests or side-by-side
    /// installs. The same access rules apply as for the default endpoint.
    #[cfg(windows)]
    pub fn named_pipe(name: impl Into<OsString>) -> Result<Self, EndpointError> {
        let name = name.into();
        let text = name.to_string_lossy();
        let rest = text
            .get(..9)
            .filter(|prefix| prefix.eq_ignore_ascii_case(r"\\.\pipe\"))
            .map(|_| &text[9..])
            .ok_or_else(|| EndpointError::Invalid(format!(r"pipe name {text:?} must start with \\.\pipe\")))?;
        if rest.is_empty() || rest.contains('\\') || name.len() > 256 {
            return Err(EndpointError::Invalid(format!(
                r"pipe name {text:?} needs a non-empty name after \\.\pipe\ without backslashes, at most 256 characters"
            )));
        }
        Ok(Endpoint { name })
    }

    /// A Unix socket at a custom path, e.g. for tests or side-by-side installs. The parent
    /// directory is held to the same rules as the default one.
    #[cfg(unix)]
    pub fn unix_socket(path: impl Into<PathBuf>) -> Result<Self, EndpointError> {
        let path = path.into();
        if path.parent().is_none_or(|p| p.as_os_str().is_empty()) || path.file_name().is_none() {
            return Err(EndpointError::Invalid(format!(
                "socket path {} needs a directory and a file name",
                path.display()
            )));
        }
        if path.as_os_str().len() >= SUN_PATH_LEN {
            return Err(EndpointError::Invalid(format!(
                "socket path {} is {} bytes; Unix sockets allow at most {}",
                path.display(),
                path.as_os_str().len(),
                SUN_PATH_LEN - 1
            )));
        }
        Ok(Endpoint { path })
    }

    pub fn as_os_str(&self) -> &OsStr {
        #[cfg(windows)]
        {
            &self.name
        }
        #[cfg(unix)]
        {
            self.path.as_os_str()
        }
    }

    /// The socket path.
    #[cfg(unix)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The private directory holding the socket.
    #[cfg(unix)]
    pub(crate) fn dir(&self) -> &Path {
        // Both constructors guarantee a parent.
        self.path.parent().unwrap_or(Path::new("/"))
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_os_str().to_string_lossy())
    }
}

/// `sizeof(sockaddr_un.sun_path)`; the path needs one byte less for the terminating NUL.
#[cfg(unix)]
const SUN_PATH_LEN: usize = if cfg!(any(target_os = "linux", target_os = "android")) { 108 } else { 104 };

#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    let uid = crate::sys::unix::euid();
    let fallback = || PathBuf::from(format!("/tmp/lighter-{uid}/ipc.sock"));
    let preferred = preferred_socket_path(uid);
    match preferred {
        Some(path) if path.as_os_str().len() < SUN_PATH_LEN => path,
        _ => fallback(),
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn preferred_socket_path(uid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    // The XDG spec says to fall back when the directory is unusable; WSL and some containers
    // export XDG_RUNTIME_DIR without creating it.
    let meta = std::fs::metadata(&runtime).ok()?;
    (runtime.is_absolute() && meta.is_dir() && meta.uid() == uid).then(|| runtime.join("lighter").join("ipc.sock"))
}

#[cfg(target_vendor = "apple")]
fn preferred_socket_path(uid: u32) -> Option<PathBuf> {
    let tmp = PathBuf::from(std::env::var_os("TMPDIR")?);
    (tmp.is_absolute() && tmp.is_dir()).then(|| tmp.join(format!("lighter-{uid}")).join("ipc.sock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_endpoint_is_named_after_the_user_sid() {
        let endpoint = Endpoint::for_current_user().unwrap();
        let name = endpoint.to_string();
        let sid = name.strip_prefix(r"\\.\pipe\lighter-ipc-").expect(&name);
        assert!(sid.starts_with("S-1-"), "{name}");
        assert_eq!(sid, crate::sys::windows::current_user().unwrap().string);
        assert_eq!(Endpoint::for_current_user().unwrap(), endpoint);
    }

    #[cfg(windows)]
    #[test]
    fn custom_pipe_names_are_validated() {
        assert!(Endpoint::named_pipe(r"\\.\pipe\lighter-test").is_ok());
        assert!(Endpoint::named_pipe(r"\\.\PIPE\lighter-test").is_ok());
        for bad in [r"lighter", r"\\.\pipe\", r"\\.\pipe\a\b", r"\\server\pipe\x", r"C:\pipe\x"] {
            assert!(Endpoint::named_pipe(bad).is_err(), "{bad}");
        }
        let long = format!(r"\\.\pipe\{}", "x".repeat(300));
        assert!(Endpoint::named_pipe(long).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_endpoint_layout() {
        let endpoint = Endpoint::for_current_user().unwrap();
        let path = endpoint.path();
        assert_eq!(path.file_name().unwrap(), "ipc.sock");
        let uid = crate::sys::unix::euid();
        let dir = endpoint.dir().to_string_lossy().into_owned();
        assert!(
            dir == format!("/tmp/lighter-{uid}")
                || dir.ends_with("/lighter")
                || dir.ends_with(&format!("/lighter-{uid}")),
            "{dir}"
        );
        assert!(path.as_os_str().len() < SUN_PATH_LEN);
    }

    #[cfg(unix)]
    #[test]
    fn custom_socket_paths_are_validated() {
        assert!(Endpoint::unix_socket("/tmp/x/ipc.sock").is_ok());
        assert!(Endpoint::unix_socket("ipc.sock").is_err());
        assert!(Endpoint::unix_socket(format!("/tmp/{}", "x".repeat(120))).is_err());
    }
}
