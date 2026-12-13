//! Minimal owned registry key wrapper. Every function takes the root (`HKEY_CURRENT_USER` for
//! per-user registrations, `HKEY_LOCAL_MACHINE` for all users).

use std::ffi::c_void;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW, RegDeleteTreeW, RegGetValueW,
    RegOpenKeyExW, RegQueryInfoKeyW, RegSetValueExW,
};
use windows_core::PCWSTR;

use super::wide::wide;

pub(crate) struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the handle came from RegCreateKeyExW/RegOpenKeyExW and is closed exactly once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn check(status: WIN32_ERROR) -> windows_core::Result<()> {
    status.ok()
}

/// `HKCU` or `HKLM`, for messages.
pub(crate) fn root_name(root: HKEY) -> &'static str {
    if root == HKEY_LOCAL_MACHINE { "HKLM" } else { "HKCU" }
}

impl Key {
    pub(crate) fn create(root: HKEY, path: &str) -> windows_core::Result<Key> {
        let path = wide(path);
        let mut key = HKEY::default();
        // SAFETY: `path` is NUL-terminated and `key` is a valid out pointer.
        check(unsafe {
            RegCreateKeyExW(
                root,
                PCWSTR(path.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
        })?;
        Ok(Key(key))
    }

    /// Opens for reading; `Ok(None)` when the key does not exist.
    pub(crate) fn open(root: HKEY, path: &str) -> windows_core::Result<Option<Key>> {
        let path = wide(path);
        let mut key = HKEY::default();
        // SAFETY: `path` is NUL-terminated and `key` is a valid out pointer.
        let status = unsafe { RegOpenKeyExW(root, PCWSTR(path.as_ptr()), None, KEY_READ, &mut key) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        check(status)?;
        Ok(Some(Key(key)))
    }

    /// Writes a `REG_SZ`; `None` is the key's default value.
    pub(crate) fn set_string(&self, name: Option<&str>, value: &str) -> windows_core::Result<()> {
        let name = name.map(wide);
        let data: Vec<u8> = wide(value).iter().flat_map(|u| u.to_le_bytes()).collect();
        let name_ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
        // SAFETY: the name is NUL-terminated (or null) and `data` holds the value with its NUL.
        check(unsafe { RegSetValueExW(self.0, name_ptr, None, REG_SZ, Some(&data)) })
    }

    pub(crate) fn get_string(&self, name: Option<&str>) -> Option<String> {
        get_string(self.0, None, name)
    }

    /// Number of subkeys and values.
    fn counts(&self) -> windows_core::Result<(u32, u32)> {
        let (mut subkeys, mut values) = (0u32, 0u32);
        // SAFETY: only the two counters are requested; both are valid out pointers.
        check(unsafe {
            RegQueryInfoKeyW(
                self.0,
                None,
                None,
                None,
                Some(&mut subkeys),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            )
        })?;
        Ok((subkeys, values))
    }
}

fn get_string(root: HKEY, path: Option<&str>, name: Option<&str>) -> Option<String> {
    let path = path.map(wide);
    let name = name.map(wide);
    let path_ptr = path.as_ref().map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
    let name_ptr = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
    let mut size = 0u32;
    // SAFETY: size query with valid NUL-terminated (or null) strings.
    unsafe { RegGetValueW(root, path_ptr, name_ptr, RRF_RT_REG_SZ, None, None, Some(&mut size)) }.ok().ok()?;
    let mut buf = vec![0u16; (size as usize).div_ceil(2).max(1)];
    let mut size = (buf.len() * 2) as u32;
    let mut kind = REG_VALUE_TYPE::default();
    // SAFETY: `buf` has `size` writable bytes.
    unsafe {
        RegGetValueW(
            root,
            path_ptr,
            name_ptr,
            RRF_RT_REG_SZ,
            Some(&mut kind),
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let len = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    String::from_utf16(&buf[..len]).ok()
}

pub(crate) fn read_string(root: HKEY, path: &str, name: Option<&str>) -> Option<String> {
    get_string(root, Some(path), name)
}

/// Writes one `REG_SZ`, creating the key.
pub(crate) fn write_string(root: HKEY, path: &str, name: Option<&str>, value: &str) -> windows_core::Result<()> {
    Key::create(root, path)?.set_string(name, value)
}

pub(crate) fn read_dword(root: HKEY, path: &str, name: &str) -> Option<u32> {
    let path = wide(path);
    let name = wide(name);
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: `value` provides 4 writable bytes, matching `size`.
    unsafe {
        RegGetValueW(
            root,
            PCWSTR(path.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    Some(value)
}

/// Deletes one value. Returns whether it existed.
pub(crate) fn delete_value(root: HKEY, path: &str, name: &str) -> windows_core::Result<bool> {
    let path = wide(path);
    let name = wide(name);
    // SAFETY: both strings are NUL-terminated.
    let status = unsafe { RegDeleteKeyValueW(root, PCWSTR(path.as_ptr()), PCWSTR(name.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(status)?;
    Ok(true)
}

/// Deletes `path` when it holds no values and no subkeys, so keys shared with others (the
/// installer's, the CLI's) disappear only once nobody uses them.
pub(crate) fn delete_if_empty(root: HKEY, path: &str) -> windows_core::Result<bool> {
    let Some(key) = Key::open(root, path)? else { return Ok(false) };
    if key.counts()? != (0, 0) {
        return Ok(false);
    }
    drop(key);
    let path = wide(path);
    // SAFETY: `path` is NUL-terminated; RegDeleteKeyW refuses keys that gained subkeys meanwhile.
    let status = unsafe { RegDeleteKeyW(root, PCWSTR(path.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(status)?;
    Ok(true)
}

/// Deletes `path` and everything below it. Returns whether it existed.
pub(crate) fn delete_tree(root: HKEY, path: &str) -> windows_core::Result<bool> {
    let path = wide(path);
    // SAFETY: `path` is NUL-terminated.
    let status = unsafe { RegDeleteTreeW(root, PCWSTR(path.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check(status)?;
    // Make sure the (now empty) key itself is gone as well, not only its contents.
    // SAFETY: `path` is NUL-terminated.
    let status = unsafe { RegDeleteKeyW(root, PCWSTR(path.as_ptr())) };
    if status != ERROR_FILE_NOT_FOUND {
        check(status)?;
    }
    Ok(true)
}
