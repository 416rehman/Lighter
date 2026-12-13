//! Shows files in the platform file manager, selected (the notification's Open button).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Folders opened at most for one Open click; a batch spread over more shows the first ones.
const MAX_FOLDERS: usize = 8;

/// Selects `files` in the file manager, one window per folder.
pub fn show(files: &[PathBuf]) -> Result<(), String> {
    let mut by_folder: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for f in files {
        let display = lighter_core::paths::display_path(f);
        let parent = display.parent().map(Path::to_path_buf).unwrap_or_default();
        by_folder.entry(parent).or_default().push(display);
    }
    let mut first_error = None;
    for (folder, items) in by_folder.into_iter().take(MAX_FOLDERS) {
        if let Err(e) = sys::select(&folder, &items) {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(windows)]
mod sys {
    use std::path::{Path, PathBuf};

    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
    use windows_core::HSTRING;

    pub fn select(folder: &Path, items: &[PathBuf]) -> Result<(), String> {
        // SAFETY: COM is initialised for this thread and balanced below; every PIDL created
        // here is freed with ILFree after use.
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let folder_pidl = ILCreateFromPathW(&HSTRING::from(folder.as_os_str()));
            let result = if folder_pidl.is_null() {
                Err(format!("cannot open {}", folder.display()))
            } else {
                let children: Vec<*mut ITEMIDLIST> = items
                    .iter()
                    .map(|p| ILCreateFromPathW(&HSTRING::from(p.as_os_str())))
                    .filter(|p| !p.is_null())
                    .collect();
                let refs: Vec<*const ITEMIDLIST> = children.iter().map(|p| *p as *const ITEMIDLIST).collect();
                let r = SHOpenFolderAndSelectItems(folder_pidl, Some(&refs), 0)
                    .map_err(|e| format!("cannot show {}: {}", folder.display(), e.message()));
                for c in children {
                    ILFree(Some(c));
                }
                ILFree(Some(folder_pidl));
                r
            };
            if init.is_ok() {
                CoUninitialize();
            }
            result
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    /// `org.freedesktop.FileManager1.ShowItems` (Nautilus, Dolphin, Nemo, Thunar), else the
    /// folder through `xdg-open`.
    pub fn select(folder: &Path, items: &[PathBuf]) -> Result<(), String> {
        let uris: Vec<String> = items.iter().map(|p| file_uri(p)).collect();
        let shown = std::thread::scope(|s| {
            s.spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
                rt.block_on(async {
                    let conn = zbus::Connection::session().await.ok()?;
                    conn.call_method(
                        Some("org.freedesktop.FileManager1"),
                        "/org/freedesktop/FileManager1",
                        Some("org.freedesktop.FileManager1"),
                        "ShowItems",
                        &(uris, ""),
                    )
                    .await
                    .ok()
                    .map(|_| ())
                })
            })
            .join()
            .ok()
            .flatten()
        });
        if shown.is_some() {
            return Ok(());
        }
        Command::new("xdg-open")
            .arg(folder)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
            .map_err(|e| format!("cannot open {}: {e}", folder.display()))
    }

    /// `file://` URI with percent-encoding of everything but unreserved bytes and `/`.
    pub fn file_uri(path: &Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        let mut out = String::from("file://");
        for &b in path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::path::{Path, PathBuf};

    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSArray, NSString, NSURL};

    pub fn select(_folder: &Path, items: &[PathBuf]) -> Result<(), String> {
        let urls: Vec<_> =
            items.iter().map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()))).collect();
        let array = NSArray::from_retained_slice(&urls);
        NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&array);
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod sys {
    use std::path::{Path, PathBuf};

    pub fn select(folder: &Path, _items: &[PathBuf]) -> Result<(), String> {
        Err(format!("open {} in your file manager", folder.display()))
    }
}
