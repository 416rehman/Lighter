//! DRAG_OVER summary: counts the hovered items' files and bytes on a background
//! walk so the slab can show `{count} files · {size}` while the user is still dragging.
//! Folders are walked recursively; until the walk finishes the count reads `{count}+ files`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::measured::format_size;
use lighter_plugin_sdk::bytesize::format_count_grouped;

use crate::backend::Waker;

/// How often the walker publishes partial counts.
const PUBLISH_EVERY: Duration = Duration::from_millis(16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub files: u64,
    pub bytes: u64,
    pub done: bool,
}

impl Progress {
    /// `12 files`, `1,204+ files` while walking, `1 file`.
    pub fn count_text(&self) -> String {
        let plus = if self.done { "" } else { "+" };
        let noun = if self.files == 1 && self.done { "file" } else { "files" };
        format!("{}{plus} {noun}", format_count_grouped(self.files))
    }

    pub fn size_text(&self) -> String {
        format_size(self.bytes)
    }
}

/// A running walk; dropping it cancels the thread.
#[derive(Debug)]
pub struct DragProbe {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    paths: Vec<PathBuf>,
}

impl DragProbe {
    pub fn start(paths: Vec<PathBuf>, waker: Waker) -> DragProbe {
        let progress = Arc::new(Mutex::new(Progress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (p, c, list) = (progress.clone(), cancel.clone(), paths.clone());
        let spawned =
            std::thread::Builder::new().name("lighter-drag-walk".into()).spawn(move || walk(list, &p, &c, &waker));
        if let Err(err) = spawned {
            tracing::warn!(%err, "cannot start the drag walker");
            if let Ok(mut g) = progress.lock() {
                g.done = true;
            }
        }
        DragProbe { progress, cancel, paths }
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn progress(&self) -> Progress {
        self.progress.lock().map(|g| *g).unwrap_or_default()
    }
}

impl Drop for DragProbe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn walk(paths: Vec<PathBuf>, out: &Mutex<Progress>, cancel: &AtomicBool, waker: &Waker) {
    let mut stack = paths;
    let mut local = Progress::default();
    let mut last = Instant::now();
    while let Some(path) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // Do not follow directory symlinks (cycles); count symlinked files by their target.
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&path) {
                stack.extend(entries.filter_map(|e| e.ok().map(|e| e.path())));
            }
        } else if meta.is_file() {
            local.files += 1;
            local.bytes += meta.len();
        } else if meta.file_type().is_symlink()
            && let Ok(target) = std::fs::metadata(&path)
            && target.is_file()
        {
            local.files += 1;
            local.bytes += target.len();
        }
        if last.elapsed() >= PUBLISH_EVERY {
            last = Instant::now();
            if let Ok(mut g) = out.lock() {
                *g = local;
            }
            waker.wake();
        }
    }
    local.done = true;
    if let Ok(mut g) = out.lock() {
        *g = local;
    }
    waker.wake();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_follow_design() {
        let p = Progress { files: 12, bytes: 184_000_000, done: true };
        assert_eq!(p.count_text(), "12 files");
        assert_eq!(p.size_text(), if cfg!(windows) { "175 MB" } else { "184.0 MB" });
        let partial = Progress { files: 1204, bytes: 0, done: false };
        assert_eq!(partial.count_text(), "1,204+ files");
        assert_eq!(Progress { files: 1, bytes: 1, done: true }.count_text(), "1 file");
    }

    #[test]
    fn walks_folders_recursively() {
        let root = std::env::temp_dir().join(format!("lighter-ui-walk-{}", std::process::id()));
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("one.bin"), [0u8; 10]).unwrap();
        std::fs::write(nested.join("two.bin"), [0u8; 20]).unwrap();
        let probe = DragProbe::start(vec![root.clone()], Waker::new(|| {}));
        let start = Instant::now();
        while !probe.progress().done && start.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        let p = probe.progress();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!((p.files, p.bytes, p.done), (2, 30, true));
    }
}
