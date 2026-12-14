//! Turning Explorer's `IShellItemArray` into filesystem paths.

use std::path::{Path, PathBuf};

use windows::Win32::System::SystemServices::{SFGAO_FILESYSTEM, SFGAO_FOLDER, SFGAO_STREAM};
use windows::Win32::UI::Shell::{IShellItem, IShellItemArray, SIGDN_FILESYSPATH};
use windows_core::HRESULT;

use super::wide::CoTaskString;
use crate::{INPUT_EXTENSIONS, SelectionGroup, group_for_extension};

// IExplorerCommand::GetState uses E_PENDING to request a retry off the menu thread.
const E_PENDING: HRESULT = HRESULT(0x8000_000A_u32 as i32);
const QUICK_ITEMS: u32 = 32;

fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| INPUT_EXTENSIONS.binary_search(&ext.to_ascii_lowercase().as_str()).is_ok())
}

fn filesystem_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: GetDisplayName returns a CoTaskMemAlloc'd string the caller owns.
    let name = unsafe { CoTaskString::new(item.GetDisplayName(SIGDN_FILESYSPATH).ok()?) };
    (!name.as_wide().is_empty()).then(|| name.to_path())
}

// TXT is conversion-only. Instant compression of a TXT-only selection would do nothing.
// Ask Explorer for the folder attribute only on matching names, never stat the path.
fn text_file(path: &Path, is_folder: impl FnOnce() -> bool) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("txt")) && !is_folder()
}

fn text_item(item: &IShellItem, path: &Path) -> bool {
    text_file(path, || {
        // SAFETY: plain COM call on a live shell item.
        unsafe { item.GetAttributes(SFGAO_FOLDER) }.map_or(true, |flags| flags.contains(SFGAO_FOLDER))
    })
}

fn path_group(path: &Path) -> Option<SelectionGroup> {
    path.extension().and_then(|ext| ext.to_str()).and_then(group_for_extension)
}

fn is_folder(item: &IShellItem) -> bool {
    // SAFETY: plain COM call on a live shell item.
    unsafe { item.GetAttributes(SFGAO_FOLDER | SFGAO_STREAM) }
        .map_or(true, |flags| flags.contains(SFGAO_FOLDER) && !flags.contains(SFGAO_STREAM))
}

/// Returns `Some(group)` only when a small selection contains files all belonging to one group.
pub(crate) fn selection_group(items: Option<&IShellItemArray>) -> Option<SelectionGroup> {
    let items = items?;
    // SAFETY: plain COM call on a live array.
    let count = unsafe { items.GetCount() }.unwrap_or(0);
    if !(1..=QUICK_ITEMS).contains(&count) {
        return None;
    }
    let mut group: Option<SelectionGroup> = None;
    for i in 0..count {
        // SAFETY: `i` < count.
        let Ok(item) = (unsafe { items.GetItemAt(i) }) else { return None };
        let path = filesystem_path(&item)?;
        let g = path_group(&path)?;
        if is_folder(&item) {
            return None;
        }
        match group {
            None => group = Some(g),
            Some(prev) if prev != g => return None,
            Some(_) => {}
        }
    }
    group
}
/// Only specialize the menu title for a bounded selection. Invoke checks the complete list.
pub(crate) fn text_menu(items: Option<&IShellItemArray>) -> bool {
    let Some(items) = items else { return false };
    // SAFETY: plain COM calls on a live array, with indices below its count.
    let count = unsafe { items.GetCount() }.unwrap_or(0);
    (1..=QUICK_ITEMS).contains(&count)
        && (0..count).all(|i| {
            // SAFETY: i < count.
            unsafe { items.GetItemAt(i) }
                .is_ok_and(|item| filesystem_path(&item).is_some_and(|path| text_item(&item, &path)))
        })
}

fn accepts(item: &IShellItem) -> bool {
    // Ask the shell for its cached attributes and path. Never open, stat or enumerate a
    // selection just to show a menu (including network and online-only files).
    // SAFETY: plain COM call on a live item.
    let Ok(attrs) = (unsafe { item.GetAttributes(SFGAO_FILESYSTEM | SFGAO_FOLDER | SFGAO_STREAM) }) else {
        return false;
    };
    if !attrs.contains(SFGAO_FILESYSTEM) {
        return false;
    }
    // Explorer presents some archives as folders. Streams still need a supported suffix.
    (attrs.contains(SFGAO_FOLDER) && !attrs.contains(SFGAO_STREAM))
        || filesystem_path(item).is_some_and(|path| supported(&path))
}

/// Any usable item keeps a mixed selection visible. If the initial bounded check is
/// inconclusive, let Explorer finish on its background thread, even for a very late match.
pub(crate) fn applies_to(items: Option<&IShellItemArray>, slow: bool) -> windows_core::Result<bool> {
    // Explorer can query the command before it has a selection.
    let Some(items) = items else { return Ok(true) };
    // SAFETY: plain COM call on a live array.
    let count = unsafe { items.GetCount() }.unwrap_or(0);
    let limit = if slow { count } else { count.min(QUICK_ITEMS) };
    for index in 0..limit {
        // SAFETY: index < count.
        if unsafe { items.GetItemAt(index) }.is_ok_and(|item| accepts(&item)) {
            return Ok(true);
        }
    }
    if limit < count {
        return Err(E_PENDING.into());
    }
    Ok(false)
}

/// Every item's filesystem path, enumerated once, in Explorer's order. Items without one (zip
/// folder contents, Control Panel, other virtual folders) are left out. Paths stay UTF-16 exact:
/// NTFS names may hold unpaired surrogates, and `lighter-ipc` carries them losslessly.
pub(crate) fn collect(items: &IShellItemArray) -> windows_core::Result<(Vec<PathBuf>, bool, Option<SelectionGroup>)> {
    // SAFETY: plain COM call on a live array.
    let count = unsafe { items.GetCount()? };
    // The count comes from another component; reserve for typical selections and let larger ones grow.
    let mut paths = Vec::with_capacity((count as usize).min(1 << 16));
    let mut text_only = true;
    let mut group: Option<SelectionGroup> = None;
    let mut mixed_or_unknown = false;
    for index in 0..count {
        // SAFETY: `index` < count.
        let Ok(item) = (unsafe { items.GetItemAt(index) }) else { continue };
        if let Some(path) = filesystem_path(&item) {
            text_only = text_only && text_item(&item, &path);
            if !mixed_or_unknown {
                match path_group(&path) {
                    Some(g) if !is_folder(&item) => match group {
                        None => group = Some(g),
                        Some(prev) if prev != g => mixed_or_unknown = true,
                        Some(_) => {}
                    },
                    _ => mixed_or_unknown = true,
                }
            }
            paths.push(path);
        }
    }
    let final_group = if mixed_or_unknown { None } else { group };
    Ok((paths, text_only, final_group))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_text_files_need_the_conversion_window() {
        let text_only = |names: &[&str]| names.iter().all(|name| text_file(Path::new(name), || false));
        assert!(text_only(&["one.txt", "two.TxT"]));
        assert!(!text_only(&["one.txt", "two.png"]));
        assert!(!text_file(Path::new("folder.txt"), || true));
        assert!(!text_file(Path::new("photo.jpg"), || panic!("unnecessary attribute query")));
    }

    #[test]
    fn matches_real_extensions_in_any_case() {
        assert!(INPUT_EXTENSIONS.windows(2).all(|pair| pair[0] < pair[1]));
        for ext in INPUT_EXTENSIONS {
            assert!(supported(Path::new(&format!("夏.{}", ext.to_ascii_uppercase()))), "{ext}");
        }
        assert!(supported(Path::new("backup.tar.gz")));
        assert!(supported(Path::new("notes.TxT")));
        for name in ["file", ".jpg", "book.doc", "clip.MP4.exe", "notes.txt.bak", "image.png.lnk", "notes.jpg."] {
            assert!(!supported(Path::new(name)), "{name}");
        }
    }
}
