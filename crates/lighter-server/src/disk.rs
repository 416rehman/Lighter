//! The server's upload folder in the OS temp directory, and free-space queries.
//!
//! Each running server owns `<temp>/lighter-serve-<id>/` (private to the user on Unix, where
//! `/tmp` is shared) and holds an exclusive lock on its `.lock` file. A folder of this user whose
//! lock nobody holds belongs to a server that crashed; the next server to start deletes it.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PREFIX: &str = "lighter-serve-";
const LOCK: &str = ".lock";
/// A folder (or lock file) younger than this may belong to a server that is still starting:
/// between creating its lock file and locking it, the lock is free. Older ones are abandoned.
const UNLOCKED_GRACE: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(crate) struct TempRoot {
    path: PathBuf,
    lock: Option<File>,
}

impl TempRoot {
    /// Creates and locks a fresh folder under `base`, after removing abandoned ones.
    pub fn create(base: &Path) -> io::Result<TempRoot> {
        fs::create_dir_all(base)?;
        sweep_abandoned(base);
        let id = uuid::Uuid::new_v4().simple().to_string();
        let path = base.join(format!("{PREFIX}{}", &id[..12]));
        create_private_dir(&path)?;
        let lock = OpenOptions::new().create(true).truncate(true).write(true).open(path.join(LOCK))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::other("upload folder is locked by another process"));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
        Ok(TempRoot { path, lock: Some(lock) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Unlocks and deletes the folder (open files may delay deletion on Windows: retried briefly).
    pub fn remove(&mut self) {
        self.lock = None;
        remove_dir_retrying(&self.path);
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        if self.lock.is_some() {
            self.remove();
        }
    }
}

/// Deletes `dir` and everything in it; files still held open by a finishing codec are retried
/// for about two seconds. A folder that is already gone is fine.
pub(crate) fn remove_dir_retrying(dir: &Path) {
    for attempt in 0..8 {
        match fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) if attempt == 7 => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not delete a temporary folder");
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50 << attempt.min(3))),
        }
    }
}

/// The upload folder: only its owner can list or read it (Unix; the temp folder of Windows and
/// macOS is already per user).
#[cfg(unix)]
fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// Whether this user owns `meta`'s file: other users' folders in a shared `/tmp` are never touched.
#[cfg(unix)]
fn owned_by_me(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions and cannot fail.
    meta.uid() == unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn owned_by_me(_meta: &fs::Metadata) -> bool {
    true
}

fn older_than(meta: io::Result<fs::Metadata>, age: Duration) -> bool {
    meta.and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|a| a > age)
}

fn sweep_abandoned(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(PREFIX) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if !entry.metadata().is_ok_and(|m| owned_by_me(&m)) {
            continue;
        }
        let dir = entry.path();
        let abandoned = match OpenOptions::new().write(true).open(dir.join(LOCK)) {
            // The lock file's time is when its server started; nothing writes to it afterwards.
            Ok(f) => older_than(f.metadata(), UNLOCKED_GRACE) && f.try_lock().is_ok(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => older_than(entry.metadata(), UNLOCKED_GRACE),
            Err(_) => false,
        };
        if abandoned {
            tracing::info!(dir = %dir.display(), "removing the upload folder of a server that did not shut down");
            remove_dir_retrying(&dir);
        }
    }
}

/// Bytes available to this user on the volume holding `path`.
#[cfg(windows)]
pub(crate) fn free_space(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; `available` is a valid out pointer;
    // the two optional outputs are null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(available) }
}

/// Bytes available to this user on the volume holding `path`.
#[cfg(unix)]
pub(crate) fn free_space(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: an all-zero `statvfs` is a valid value of this plain C struct.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path that outlives the call; `st` is a valid out pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lock file as a server that started `ago` and has since died left it.
    fn stale_lock(dir: &Path, ago: Duration) {
        let f = File::create(dir.join(LOCK)).unwrap();
        f.set_modified(SystemTime::now() - ago).unwrap();
    }

    #[test]
    fn roots_are_locked_and_abandoned_ones_are_swept() {
        let base = tempfile::tempdir().unwrap();
        let live = TempRoot::create(base.path()).unwrap();
        // A crashed server: its folder exists, its lock file is not held.
        let dead = base.path().join(format!("{PREFIX}deadbeef0000"));
        fs::create_dir(&dead).unwrap();
        stale_lock(&dead, UNLOCKED_GRACE * 2);
        fs::write(dead.join("upload.png"), b"x").unwrap();
        // A server between creating its lock file and locking it: young, so left alone.
        let starting = base.path().join(format!("{PREFIX}5ta7712900e0"));
        fs::create_dir(&starting).unwrap();
        fs::write(starting.join(LOCK), b"").unwrap();
        let second = TempRoot::create(base.path()).unwrap();
        assert!(!dead.exists(), "abandoned folder removed");
        assert!(starting.exists(), "a starting server's folder survives");
        assert!(live.path().exists(), "a live server's folder survives");
        let (a, b) = (live.path().to_path_buf(), second.path().to_path_buf());
        drop(live);
        drop(second);
        assert!(!a.exists() && !b.exists());
    }

    #[cfg(unix)]
    #[test]
    fn roots_are_private_to_their_user() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        // Volumes without Unix modes (a Windows drive mounted in WSL) report 0777 for everything.
        let probe = base.path().join("probe");
        fs::create_dir(&probe).unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
        if fs::metadata(&probe).unwrap().permissions().mode() & 0o077 != 0 {
            eprintln!("skipped: {} keeps no Unix modes", base.path().display());
            return;
        }
        let root = TempRoot::create(base.path()).unwrap();
        let mode = fs::metadata(root.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }

    #[test]
    fn free_space_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_space(dir.path()).unwrap() > 0);
    }
}
