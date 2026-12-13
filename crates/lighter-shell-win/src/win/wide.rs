//! UTF-16 helpers for Win32 strings.

use std::ffi::OsStr;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::SHStrDupW;
use windows_core::{PCWSTR, PWSTR};

/// NUL-terminated UTF-16.
pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// NUL-terminated UTF-16 of an OS string (paths keep unpaired surrogates intact).
pub(crate) fn wide_os(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// Copies a NUL-terminated UTF-16 buffer into `CoTaskMemAlloc` memory, as COM out-strings require.
pub(crate) fn co_task_string(text_z: &[u16]) -> windows_core::Result<PWSTR> {
    debug_assert_eq!(text_z.last(), Some(&0));
    // SAFETY: `text_z` is NUL-terminated and outlives the call; SHStrDupW copies it.
    unsafe { SHStrDupW(PCWSTR(text_z.as_ptr())) }
}

/// A string returned by a COM method, freed with `CoTaskMemFree`.
pub(crate) struct CoTaskString(PWSTR);

impl CoTaskString {
    /// # Safety
    /// `ptr` must be null or a NUL-terminated string allocated with `CoTaskMemAlloc` that the
    /// caller owns.
    pub(crate) unsafe fn new(ptr: PWSTR) -> Self {
        CoTaskString(ptr)
    }

    pub(crate) fn as_wide(&self) -> &[u16] {
        if self.0.is_null() {
            return &[];
        }
        // SAFETY: non-null, NUL-terminated per the constructor's contract, and alive until drop.
        unsafe { self.0.as_wide() }
    }

    pub(crate) fn to_path(&self) -> PathBuf {
        PathBuf::from(std::ffi::OsString::from_wide(self.as_wide()))
    }
}

impl Drop for CoTaskString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated with CoTaskMemAlloc and owned by us.
            unsafe { CoTaskMemFree(Some(self.0.0 as *const _)) };
        }
    }
}
