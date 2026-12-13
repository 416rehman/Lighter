//! This module's identity inside the host process (explorer.exe, dllhost.exe or a test) and the
//! COM lifetime counters behind `DllCanUnloadNow`.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::SystemServices::IMAGE_DOS_HEADER;

unsafe extern "C" {
    /// Linker-provided start of the image this code is linked into; its address is the HMODULE,
    /// so no `DllMain` is needed to learn it.
    static __ImageBase: IMAGE_DOS_HEADER;
}

pub(crate) fn handle() -> HMODULE {
    // Only the address of the linker symbol is taken; it is never read.
    HMODULE(&raw const __ImageBase as *mut _)
}

/// UTF-16 path of this module (no NUL), resolved on first use.
pub(crate) fn path_wide() -> Option<&'static [u16]> {
    static PATH: OnceLock<Option<Vec<u16>>> = OnceLock::new();
    PATH.get_or_init(|| {
        let mut buf = vec![0u16; 260];
        loop {
            // SAFETY: `buf` is a valid writable buffer of the given length.
            let len = unsafe { GetModuleFileNameW(Some(handle()), &mut buf) } as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                buf.truncate(len);
                return Some(buf);
            }
            if buf.len() >= 32_768 {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
        }
    })
    .as_deref()
}

pub(crate) fn path() -> Option<PathBuf> {
    path_wide().map(|w| PathBuf::from(OsString::from_wide(w)))
}

/// The install directory: the folder holding this DLL (and `lighter.exe`).
pub(crate) fn directory() -> Option<PathBuf> {
    path().and_then(|p| p.parent().map(Path::to_path_buf))
}

static OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);

/// Held by every COM object this module hands out.
pub(crate) struct Live(());

impl Live {
    pub(crate) fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::AcqRel);
        Live(())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn lock_server(lock: bool) {
    if lock {
        LOCKS.fetch_add(1, Ordering::AcqRel);
    } else {
        let _ = LOCKS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }
}

pub(crate) fn can_unload() -> bool {
    OBJECTS.load(Ordering::Acquire) == 0 && LOCKS.load(Ordering::Acquire) == 0
}
