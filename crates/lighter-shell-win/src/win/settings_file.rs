//! Reads the shell settings for the DLL, re-parsing only when the config file changes. Explorer
//! asks for flags and titles on every right-click, so the steady state is one attribute query.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Storage::FileSystem::{GET_FILEEX_INFO_LEVELS, GetFileAttributesExW, WIN32_FILE_ATTRIBUTE_DATA};
use windows::Win32::UI::Shell::{FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows_core::PCWSTR;

use super::command::Profile;
use super::module;
use super::wide::{CoTaskString, wide_os};
use crate::settings::{MAX_CONFIG_BYTES, ShellSettings};

/// The global config the app and CLI write, resolved like `lighter-core` resolves it:
/// `LIGHTER_CONFIG_DIR\config.toml` when that variable holds an absolute path, otherwise
/// `%APPDATA%\Lighter\config.toml`. The variable is read on every call because Explorer picks up
/// environment changes while it runs.
pub(crate) fn global_config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LIGHTER_CONFIG_DIR").map(PathBuf::from).filter(|d| d.is_absolute()) {
        return Some(dir.join(CONFIG_FILE));
    }
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        // SAFETY: the returned string is owned by us and freed by CoTaskString.
        let folder = unsafe { SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, None) }.ok()?;
        // SAFETY: SHGetKnownFolderPath returns a CoTaskMemAlloc'd string.
        let folder = unsafe { CoTaskString::new(folder) };
        Some(folder.to_path().join("Lighter").join(CONFIG_FILE))
    })
    .clone()
}

const CONFIG_FILE: &str = "config.toml";

fn config_path(profile: Profile) -> Option<PathBuf> {
    match profile {
        Profile::Installed => global_config_path(),
        Profile::Test => module::directory().map(|d| d.join(CONFIG_FILE)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    written: u64,
    size: u64,
}

fn stamp(path: &Path) -> Option<Stamp> {
    let path = wide_os(path.as_os_str());
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: NUL-terminated path; `data` matches GetFileExInfoStandard.
    unsafe {
        GetFileAttributesExW(
            PCWSTR(path.as_ptr()),
            GET_FILEEX_INFO_LEVELS(0),
            (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    }
    .ok()?;
    Some(Stamp {
        written: (data.ftLastWriteTime.dwHighDateTime as u64) << 32 | data.ftLastWriteTime.dwLowDateTime as u64,
        size: (data.nFileSizeHigh as u64) << 32 | data.nFileSizeLow as u64,
    })
}

struct Cached {
    path: PathBuf,
    stamp: Option<Stamp>,
    settings: ShellSettings,
}

pub(crate) fn load(profile: Profile) -> ShellSettings {
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);
    let Some(path) = config_path(profile) else { return ShellSettings::default() };
    let current = stamp(&path);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = cache.as_ref()
        && cached.path == path
        && cached.stamp == current
    {
        return cached.settings;
    }
    let settings = match current {
        Some(stamp) if stamp.size <= MAX_CONFIG_BYTES => read(&path),
        _ => ShellSettings::default(),
    };
    *cache = Some(Cached { path, stamp: current, settings });
    settings
}

/// Parses at most `MAX_CONFIG_BYTES`, even if the file grew after its size was checked.
fn read(path: &Path) -> ShellSettings {
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Ok(len) if len as u64 <= MAX_CONFIG_BYTES => ShellSettings::parse(&String::from_utf8_lossy(&bytes)),
        _ => ShellSettings::default(),
    }
}
