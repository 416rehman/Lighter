//! Unix pieces: effective uid, private runtime directory checks, and a socket client whose
//! connect, reads and writes honour timeouts and never raise SIGPIPE.

use std::ffi::c_int;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

unsafe extern "C" {
    fn geteuid() -> u32;
}

/// The effective user id of this process.
pub(crate) fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { geteuid() }
}

/// Why a runtime directory or socket cannot be trusted.
#[derive(Debug)]
pub(crate) enum Untrusted {
    NotADirectory(PathBuf),
    OwnedBy { path: PathBuf, uid: u32 },
    Writable { path: PathBuf, mode: u32 },
    NotASocket(PathBuf),
}

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Untrusted::NotADirectory(p) => {
                write!(f, "{} is not a directory (a symlink or file is in the way); remove it", p.display())
            }
            Untrusted::OwnedBy { path, uid } => write!(
                f,
                "{} is owned by uid {uid}, not by this user (uid {}); refusing to use it. Remove it or set XDG_RUNTIME_DIR",
                path.display(),
                euid()
            ),
            Untrusted::Writable { path, mode } => {
                write!(f, "{} is writable by other users (mode {mode:o}); refusing to use it", path.display())
            }
            Untrusted::NotASocket(p) => write!(f, "{} exists but is not a socket; remove it", p.display()),
        }
    }
}

/// Checks that `dir` is a real directory owned by us that nobody else can write to.
/// `Ok(false)` when it does not exist.
pub(crate) fn check_private_dir(dir: &Path) -> io::Result<Result<bool, Untrusted>> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Ok(false)),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_dir() {
        return Ok(Err(Untrusted::NotADirectory(dir.to_owned())));
    }
    if meta.uid() != euid() {
        return Ok(Err(Untrusted::OwnedBy { path: dir.to_owned(), uid: meta.uid() }));
    }
    if meta.mode() & 0o022 != 0 {
        return Ok(Err(Untrusted::Writable { path: dir.to_owned(), mode: meta.mode() & 0o7777 }));
    }
    Ok(Ok(true))
}

/// Creates `dir` with mode 0700 if missing (its parent must exist), then checks ownership
/// and tightens our own directory to 0700 if it is looser.
#[cfg(feature = "server")]
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<Result<(), Untrusted>> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Ok(Err(Untrusted::NotADirectory(dir.to_owned())));
    }
    if meta.uid() != euid() {
        return Ok(Err(Untrusted::OwnedBy { path: dir.to_owned(), uid: meta.uid() }));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(Ok(()))
}

/// Checks that an existing socket file is a socket owned by us. `Ok(false)` when missing.
pub(crate) fn check_socket(path: &Path) -> io::Result<Result<bool, Untrusted>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Ok(false)),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() {
        return Ok(Err(Untrusted::NotASocket(path.to_owned())));
    }
    if meta.uid() != euid() {
        return Ok(Err(Untrusted::OwnedBy { path: path.to_owned(), uid: meta.uid() }));
    }
    Ok(Ok(true))
}

/// Connects to `path`, giving up after `timeout`.
///
/// Connecting to a live or dead socket completes at once; only a listener whose backlog is
/// full makes a connect wait. Linux then blocks (a non-blocking socket fails with `EAGAIN`),
/// so there the connect is non-blocking and retried until `timeout`. The BSDs and macOS
/// refuse at once with `ECONNREFUSED` instead, so a plain connect never waits. Either way
/// nothing depends on another thread being scheduled in time, which matters most when the
/// instance is busy compressing on every core.
pub(crate) fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let stream = connect_socket(path, timeout)?;
    no_sigpipe(&stream)?;
    Ok(stream)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn connect_socket(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::time::Instant;

    #[repr(C)]
    struct SockaddrUn {
        sun_family: u16,
        sun_path: [u8; 108],
    }
    unsafe extern "C" {
        fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
        fn connect(fd: c_int, addr: *const SockaddrUn, len: u32) -> c_int;
    }
    const AF_UNIX: c_int = 1;
    #[cfg(any(target_arch = "mips", target_arch = "mips64", target_arch = "mips32r6", target_arch = "mips64r6"))]
    const SOCK_STREAM: c_int = 2;
    #[cfg(not(any(target_arch = "mips", target_arch = "mips64", target_arch = "mips32r6", target_arch = "mips64r6")))]
    const SOCK_STREAM: c_int = 1;
    #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
    const SOCK_CLOEXEC: c_int = 0x40_0000;
    #[cfg(not(any(target_arch = "sparc", target_arch = "sparc64")))]
    const SOCK_CLOEXEC: c_int = 0o200_0000;
    /// Retry interval cap while the backlog is full.
    const MAX_PAUSE: Duration = Duration::from_millis(20);

    let bytes = path.as_os_str().as_bytes();
    let mut addr = SockaddrUn { sun_family: AF_UNIX as u16, sun_path: [0; 108] };
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path is too long or contains a NUL byte"));
    }
    addr.sun_path[..bytes.len()].copy_from_slice(bytes);
    let len = (std::mem::offset_of!(SockaddrUn, sun_path) + bytes.len() + 1) as u32;

    // SAFETY: plain socket creation; the result is checked before use.
    let fd = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a socket just created here and owned by nothing else.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(1);
    loop {
        // SAFETY: `addr` is a NUL-terminated sockaddr_un at least `len` bytes long, and the
        // fd stays open for the call because `stream` owns it.
        if unsafe { connect(stream.as_raw_fd(), &raw const addr, len) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => {}
            // The backlog is full: the instance is alive but not accepting yet.
            io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
                }
                std::thread::sleep(pause.min(left));
                pause = (pause * 2).min(MAX_PAUSE);
            }
            _ => return Err(err),
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn connect_socket(path: &Path, _timeout: Duration) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

#[cfg(target_vendor = "apple")]
fn no_sigpipe(stream: &UnixStream) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn setsockopt(socket: c_int, level: c_int, name: c_int, value: *const std::ffi::c_void, len: u32) -> c_int;
    }
    const SOL_SOCKET: c_int = 0xffff;
    const SO_NOSIGPIPE: c_int = 0x1022;
    let on: c_int = 1;
    // SAFETY: valid socket fd and a pointer to a c_int of the stated length.
    let rc = unsafe { setsockopt(stream.as_raw_fd(), SOL_SOCKET, SO_NOSIGPIPE, (&raw const on).cast(), 4) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(not(target_vendor = "apple"))]
fn no_sigpipe(_stream: &UnixStream) -> io::Result<()> {
    Ok(())
}

/// Writes without SIGPIPE: the client runs inside file-manager processes (Nautilus, Finder)
/// that do not ignore SIGPIPE, so a vanished instance must surface as EPIPE, not kill them.
pub(crate) fn write(stream: &mut UnixStream, buf: &[u8]) -> io::Result<usize> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn send(fd: c_int, buf: *const std::ffi::c_void, len: usize, flags: c_int) -> isize;
        }
        const MSG_NOSIGNAL: c_int = 0x4000;
        loop {
            // SAFETY: valid socket fd; `buf` is readable for `buf.len()` bytes.
            let n = unsafe { send(stream.as_raw_fd(), buf.as_ptr().cast(), buf.len(), MSG_NOSIGNAL) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // Apple: SO_NOSIGPIPE was set at connect.
        io::Write::write(stream, buf)
    }
}

pub(crate) fn read(stream: &mut UnixStream, buf: &mut [u8]) -> io::Result<usize> {
    stream.read(buf)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use super::*;

    #[test]
    fn euid_matches_files_we_create() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(fs::metadata(dir.path()).unwrap().uid(), euid());
    }

    #[test]
    fn private_dir_checks() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("rt");
        assert!(matches!(check_private_dir(&dir).unwrap(), Ok(false)));
        fs::DirBuilder::new().mode(0o777).create(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(check_private_dir(&dir).unwrap(), Err(Untrusted::Writable { .. })));
        let file = base.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(matches!(check_private_dir(&file).unwrap(), Err(Untrusted::NotADirectory(_))));
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(check_private_dir(&link).unwrap(), Err(Untrusted::NotADirectory(_))));
        assert!(matches!(check_socket(&file).unwrap(), Err(Untrusted::NotASocket(_))));
        assert!(matches!(check_socket(&base.path().join("none")).unwrap(), Ok(false)));
    }

    #[cfg(feature = "server")]
    #[test]
    fn ensure_private_dir_creates_and_repairs() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("rt");
        ensure_private_dir(&dir).unwrap().unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap().unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(ensure_private_dir(&link).unwrap(), Err(Untrusted::NotADirectory(_))));
    }

    /// Re-runs this test binary with SIGPIPE at its default (fatal) disposition and writes to
    /// a closed peer. Rust binaries ignore SIGPIPE, which would hide the bug; the file managers
    /// hosting the client do not.
    #[test]
    fn writes_to_a_closed_peer_fail_without_sigpipe() {
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(exe)
            .args(["sys::unix::tests::sigpipe_child", "--exact", "--test-threads=1"])
            .env("LIGHTER_IPC_SIGPIPE_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "child died: {status:?}");
    }

    #[test]
    fn sigpipe_child() {
        if std::env::var_os("LIGHTER_IPC_SIGPIPE_CHILD").is_none() {
            return;
        }
        reset_sigpipe();
        let (mut a, b) = UnixStream::pair().unwrap();
        no_sigpipe(&a).unwrap();
        drop(b);
        let err = (0..4).find_map(|_| write(&mut a, &[0u8; 1024]).err()).expect("write to a closed peer failed");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    fn reset_sigpipe() {
        unsafe extern "C" {
            fn signal(sig: c_int, handler: usize) -> usize;
        }
        const SIGPIPE: c_int = 13;
        const SIG_DFL: usize = 0;
        // SAFETY: restoring the default disposition of SIGPIPE has no memory-safety impact.
        unsafe { signal(SIGPIPE, SIG_DFL) };
    }
}
