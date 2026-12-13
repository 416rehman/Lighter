//! Restorable move-to-trash.
//!
//! Windows (Recycle Bin) and freedesktop systems use the `trash` crate; macOS uses
//! `NSFileManager trashItemAtURL:resultingItemURL:` so the exact trashed location is known and
//! "Put Back" keeps working. All trash calls run on one dedicated thread: the Windows shell needs
//! a COM apartment that must not clash with the caller's (a UI thread is often already STA),
//! and the thread coalesces concurrent requests into one shell operation, which is far faster
//! than one operation per file.
//!
//! On Windows, Lighter drives the shell's file operation itself (`recycle_bin`): the shell
//! deletes files for good, without a word, when the Recycle Bin can't take them, and Lighter
//! refuses that instead. The operation reports each item's place in the bin, which the
//! [`TrashRecord`] keeps. The freedesktop trash API does not return the new item's identity, so
//! there a record stores the original path, size and time; [`Trash::locate`] and
//! [`Trash::restore_all`] find the item again by those (the newest-is-not-enough case: the same
//! path trashed twice within a second is told apart by size).

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use serde::{Deserialize, Serialize};

use crate::paths;
use crate::undo::path_serde;

#[cfg(windows)]
mod recycle_bin;

/// What the OS calls its trash, for messages.
pub const BIN_NAME: &str = if cfg!(windows) { "Recycle Bin" } else { "Trash" };

/// A file moved to the trash by Lighter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashRecord {
    /// Where the file was (plain form, without `\\?\`).
    #[serde(with = "path_serde")]
    pub original: PathBuf,
    pub size: u64,
    /// Unix seconds, taken right after the move.
    pub trashed_at: i64,
    /// The item inside the trash, when known (always on Windows and macOS; on freedesktop
    /// systems after [`Trash::locate`]).
    #[serde(with = "path_serde::option", default, skip_serializing_if = "Option::is_none")]
    pub location: Option<PathBuf>,
}

/// A trash operation failed. The file system is unchanged for the file in question.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrashError {
    #[error("could not move {} to the {BIN_NAME}: {message}", path.display())]
    Move { path: PathBuf, message: String },
    #[error("{} is no longer in the {BIN_NAME} (it may have been emptied or restored already)", path.display())]
    Missing { path: PathBuf },
    #[error("cannot put {} back: another file with that name is there now", path.display())]
    Occupied { path: PathBuf },
    #[error("could not put {} back from the {BIN_NAME}: {message}", path.display())]
    Restore { path: PathBuf, message: String },
    #[error("the {BIN_NAME} service stopped")]
    Stopped,
}

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

type DeleteReply = Sender<Result<TrashRecord, TrashError>>;

enum Cmd {
    Delete { path: PathBuf, size: u64, reply: DeleteReply },
    Restore { records: Vec<TrashRecord>, reply: Sender<Vec<Result<(), TrashError>>> },
    Locate { records: Vec<TrashRecord>, reply: Sender<Vec<Result<PathBuf, TrashError>>> },
}

/// Handle to the trash thread. Cheap to share; dropping the last handle stops the thread.
pub struct Trash {
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Trash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Trash")
    }
}

impl Default for Trash {
    fn default() -> Self {
        Self::new()
    }
}

impl Trash {
    pub fn new() -> Trash {
        let (tx, rx) = unbounded();
        let thread = std::thread::Builder::new().name("lighter-trash".into()).spawn(move || serve(rx)).ok();
        Trash { tx: thread.as_ref().map(|_| tx), thread }
    }

    fn send(&self, cmd: Cmd) -> Result<(), TrashError> {
        self.tx.as_ref().ok_or(TrashError::Stopped)?.send(cmd).map_err(|_| TrashError::Stopped)
    }

    /// Moves `path` to the trash. Blocks until done; concurrent callers are batched.
    pub fn delete(&self, path: &Path) -> Result<TrashRecord, TrashError> {
        let size = std::fs::symlink_metadata(path)
            .map_err(|e| TrashError::Move { path: paths::display_path(path), message: e.to_string() })?
            .len();
        let (reply, rx) = bounded(1);
        self.send(Cmd::Delete { path: path.to_path_buf(), size, reply })?;
        rx.recv().map_err(|_| TrashError::Stopped)?
    }

    /// Puts files back where they were. Each target path must be free.
    pub fn restore_all(&self, records: &[TrashRecord]) -> Vec<Result<(), TrashError>> {
        let (reply, rx) = bounded(1);
        if self.send(Cmd::Restore { records: records.to_vec(), reply }).is_err() {
            return records.iter().map(|_| Err(TrashError::Stopped)).collect();
        }
        rx.recv().unwrap_or_else(|_| records.iter().map(|_| Err(TrashError::Stopped)).collect())
    }

    /// Moves several files at once (one shell operation where the OS allows).
    pub fn delete_many(&self, paths: &[PathBuf]) -> Vec<Result<TrashRecord, TrashError>> {
        let mut pending = Vec::with_capacity(paths.len());
        for path in paths {
            let size = match std::fs::symlink_metadata(path) {
                Ok(m) => m.len(),
                Err(e) => {
                    pending.push(Err(TrashError::Move { path: paths::display_path(path), message: e.to_string() }));
                    continue;
                }
            };
            let (reply, rx) = bounded(1);
            match self.send(Cmd::Delete { path: path.clone(), size, reply }) {
                Ok(()) => pending.push(Ok(rx)),
                Err(e) => pending.push(Err(e)),
            }
        }
        pending.into_iter().map(|p| p.and_then(|rx| rx.recv().map_err(|_| TrashError::Stopped)?)).collect()
    }

    pub fn restore(&self, record: &TrashRecord) -> Result<(), TrashError> {
        self.restore_all(std::slice::from_ref(record)).pop().unwrap_or(Err(TrashError::Stopped))
    }

    /// Where each record's file currently sits inside the trash (readable, e.g. to recompress
    /// from the untouched original).
    pub fn locate_all(&self, records: &[TrashRecord]) -> Vec<Result<PathBuf, TrashError>> {
        let (reply, rx) = bounded(1);
        if self.send(Cmd::Locate { records: records.to_vec(), reply }).is_err() {
            return records.iter().map(|_| Err(TrashError::Stopped)).collect();
        }
        rx.recv().unwrap_or_else(|_| records.iter().map(|_| Err(TrashError::Stopped)).collect())
    }

    pub fn locate(&self, record: &TrashRecord) -> Result<PathBuf, TrashError> {
        self.locate_all(std::slice::from_ref(record)).pop().unwrap_or(Err(TrashError::Stopped))
    }
}

impl Drop for Trash {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const BATCH: usize = 256;

fn serve(rx: Receiver<Cmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Delete { path, size, reply } => {
                let mut batch = vec![(path, size, reply)];
                let mut deferred = Vec::new();
                while batch.len() < BATCH {
                    match rx.try_recv() {
                        Ok(Cmd::Delete { path, size, reply }) => batch.push((path, size, reply)),
                        Ok(other) => {
                            deferred.push(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                delete_batch(batch);
                for cmd in deferred {
                    run_other(cmd);
                }
            }
            other => run_other(other),
        }
    }
}

fn run_other(cmd: Cmd) {
    match cmd {
        Cmd::Delete { path, size, reply } => delete_batch(vec![(path, size, reply)]),
        Cmd::Restore { records, reply } => {
            let _ = reply.send(imp::restore_all(&records));
        }
        Cmd::Locate { records, reply } => {
            let _ = reply.send(imp::locate_all(&records));
        }
    }
}

fn delete_batch(batch: Vec<(PathBuf, u64, DeleteReply)>) {
    let results = {
        let paths: Vec<&Path> = batch.iter().map(|(p, _, _)| p.as_path()).collect();
        imp::delete_each(&paths)
    };
    debug_assert_eq!(results.len(), batch.len());
    let at = now_unix();
    for ((path, size, reply), result) in batch.into_iter().zip(results) {
        let original = paths::display_path(&path);
        let _ = reply.send(match result {
            Ok(location) => Ok(TrashRecord { original, size, trashed_at: at, location }),
            Err(message) => Err(TrashError::Move { path: original, message }),
        });
    }
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
mod imp {
    use super::*;
    use trash::TrashItem;
    use trash::os_limited;

    /// One result per path, in order, each with the item's place inside the Recycle Bin when
    /// the shell reported it.
    #[cfg(windows)]
    pub(super) fn delete_each(paths: &[&Path]) -> Vec<Result<Option<PathBuf>, String>> {
        use super::recycle_bin::{Outcome, recycle, refusal_reason};
        recycle(paths)
            .into_iter()
            .zip(paths)
            .map(|(outcome, path)| match outcome {
                Outcome::Recycled(location) => Ok(location),
                Outcome::Refused => Err(refusal_reason(path)),
                Outcome::Failed(message) => Err(message),
            })
            .collect()
    }

    /// One result per path, in order. The location is unknown until [`locate_all`] looks it up.
    #[cfg(not(windows))]
    pub(super) fn delete_each(paths: &[&Path]) -> Vec<Result<Option<PathBuf>, String>> {
        let context = trash::TrashContext::default();
        match context.delete_all(paths) {
            Ok(()) => vec![Ok(None); paths.len()],
            Err(e) if paths.len() == 1 => vec![Err(describe(e))],
            // Find out per file: some may have been moved before the batch stopped.
            Err(_) => paths
                .iter()
                .map(|p| {
                    if std::fs::symlink_metadata(p).is_err() {
                        return Ok(None);
                    }
                    context.delete(p).map(|()| None).map_err(describe)
                })
                .collect(),
        }
    }

    fn describe(e: trash::Error) -> String {
        match e {
            trash::Error::Os { description, .. } => description,
            trash::Error::Unknown { description } => description,
            other => other.to_string(),
        }
    }

    fn item_path(item: &TrashItem) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(&item.id)
        } else {
            // freedesktop: id is `<trash>/info/<name>.trashinfo`; the file is `<trash>/files/<name>`.
            let info = Path::new(&item.id);
            let name = info.file_stem().map(PathBuf::from).unwrap_or_default();
            info.parent().and_then(Path::parent).map(|t| t.join("files").join(name)).unwrap_or_default()
        }
    }

    fn item_size(item: &TrashItem) -> Option<u64> {
        if cfg!(windows) {
            os_limited::metadata(item).ok().and_then(|m| m.size.size())
        } else {
            std::fs::symlink_metadata(item_path(item)).ok().map(|m| m.len())
        }
    }

    /// Expands Windows 8.3 short path components on an existing directory to match how the
    /// Recycle Bin records original locations (such as `RUNNER~1` vs `runneradmin`).
    #[cfg(windows)]
    fn long_path(path: &Path) -> PathBuf {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated; passing null and length 0 queries the required buffer size.
        let needed = unsafe { GetLongPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if needed == 0 {
            return path.to_path_buf();
        }
        let mut buf = vec![0u16; needed as usize];
        // SAFETY: `wide` is NUL-terminated and `buf` has space for `needed` UTF-16 code units.
        let written = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), needed) };
        if written == 0 || written as usize >= buf.len() {
            return path.to_path_buf();
        }
        PathBuf::from(std::ffi::OsString::from_wide(&buf[..written as usize]))
    }

    /// The Recycle Bin lists names without their leading spaces (`  a.png` as `a.png`); both
    /// sides of a comparison drop them.
    #[cfg(windows)]
    fn listed_key(path: &Path) -> Vec<u8> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = long_path(parent);
                let wide: Vec<u16> = name.encode_wide().skip_while(|&c| c == u16::from(b' ')).collect();
                paths::path_key(&parent.join(std::ffi::OsString::from_wide(&wide)))
            }
            _ => paths::path_key(&long_path(path)),
        }
    }

    #[cfg(not(windows))]
    fn listed_key(path: &Path) -> Vec<u8> {
        paths::path_key(path)
    }

    /// Matches records to trash items: the recorded item when the record knows it; otherwise
    /// same original path, then same size, then closest time.
    fn resolve(records: &[TrashRecord]) -> Result<Vec<Option<TrashItem>>, String> {
        let items = os_limited::list().map_err(describe)?;
        let mut taken = vec![false; items.len()];
        let mut out = Vec::with_capacity(records.len());
        for record in records {
            if let Some(location) = &record.location {
                let key = paths::path_key(location);
                let found = (0..items.len()).find(|&i| !taken[i] && paths::path_key(&item_path(&items[i])) == key);
                if let Some(i) = found {
                    taken[i] = true;
                }
                out.push(found.map(|i| items[i].clone()));
                continue;
            }
            let key = listed_key(&record.original);
            let mut best: Option<(usize, i64)> = None;
            for (i, item) in items.iter().enumerate() {
                if taken[i] || listed_key(&item.original_path()) != key {
                    continue;
                }
                let dt = (item.time_deleted - record.trashed_at).abs();
                if item.time_deleted >= 0 && dt > 24 * 3600 {
                    continue;
                }
                if item_size(item).is_some_and(|s| s != record.size) {
                    continue;
                }
                if best.is_none_or(|(_, b)| dt < b) {
                    best = Some((i, dt));
                }
            }
            match best {
                Some((i, _)) => {
                    taken[i] = true;
                    out.push(Some(items[i].clone()));
                }
                None => out.push(None),
            }
        }
        Ok(out)
    }

    pub(super) fn locate_all(records: &[TrashRecord]) -> Vec<Result<PathBuf, TrashError>> {
        match resolve(records) {
            Ok(items) => items
                .into_iter()
                .zip(records)
                .map(|(item, r)| {
                    item.map(|i| item_path(&i)).ok_or_else(|| TrashError::Missing { path: r.original.clone() })
                })
                .collect(),
            Err(message) => records
                .iter()
                .map(|r| Err(TrashError::Restore { path: r.original.clone(), message: message.clone() }))
                .collect(),
        }
    }

    pub(super) fn restore_all(records: &[TrashRecord]) -> Vec<Result<(), TrashError>> {
        let items = match resolve(records) {
            Ok(items) => items,
            Err(message) => {
                return records
                    .iter()
                    .map(|r| Err(TrashError::Restore { path: r.original.clone(), message: message.clone() }))
                    .collect();
            }
        };
        let mut results: Vec<Result<(), TrashError>> = Vec::with_capacity(records.len());
        let mut batch = Vec::new();
        let mut batch_idx = Vec::new();
        for (i, (item, record)) in items.into_iter().zip(records).enumerate() {
            match item {
                None => results.push(Err(TrashError::Missing { path: record.original.clone() })),
                Some(_) if std::fs::symlink_metadata(&record.original).is_ok() => {
                    results.push(Err(TrashError::Occupied { path: record.original.clone() }))
                }
                Some(mut item) => {
                    if cfg!(windows)
                        && let (Some(parent), Some(name)) = (record.original.parent(), record.original.file_name())
                    {
                        // The listed name can differ from the real one (leading spaces).
                        item.original_parent = parent.to_path_buf();
                        item.name = name.to_os_string();
                    }
                    results.push(Ok(()));
                    batch.push(item);
                    batch_idx.push(i);
                }
            }
        }
        if batch.is_empty() {
            return results;
        }
        if os_limited::restore_all(batch.clone()).is_err() {
            // Retry one by one so each file gets its own outcome.
            for (item, i) in batch.into_iter().zip(batch_idx) {
                if std::fs::symlink_metadata(&records[i].original).is_ok() {
                    continue;
                }
                if let Err(e) = os_limited::restore_all([item]) {
                    let path = records[i].original.clone();
                    results[i] = Err(match e {
                        trash::Error::RestoreCollision { .. } => TrashError::Occupied { path },
                        other => TrashError::Restore { path, message: describe(other) },
                    });
                }
            }
        }
        results
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    /// One result per path, in order, each with the item's place inside the trash.
    pub(super) fn delete_each(paths: &[&Path]) -> Vec<Result<Option<PathBuf>, String>> {
        // The trash thread has no run loop to drain autoreleased objects, so each call gets a pool.
        paths.iter().map(|p| autoreleasepool(|_| trash_one(p))).collect()
    }

    fn trash_one(path: &Path) -> Result<Option<PathBuf>, String> {
        let abs = std::path::absolute(path).map_err(|e| e.to_string())?;
        let s = NSString::from_str(&abs.to_string_lossy());
        let url = NSURL::fileURLWithPath(&s);
        let mut resulting: Option<Retained<NSURL>> = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting))
            .map_err(|e| e.localizedDescription().to_string())?;
        Ok(resulting.and_then(|u| u.path()).map(|s| PathBuf::from(s.to_string())))
    }

    pub(super) fn locate_all(records: &[TrashRecord]) -> Vec<Result<PathBuf, TrashError>> {
        records
            .iter()
            .map(|r| match &r.location {
                Some(p) if std::fs::symlink_metadata(p).is_ok() => Ok(p.clone()),
                _ => Err(TrashError::Missing { path: r.original.clone() }),
            })
            .collect()
    }

    pub(super) fn restore_all(records: &[TrashRecord]) -> Vec<Result<(), TrashError>> {
        records
            .iter()
            .map(|r| {
                let Some(loc) = r.location.as_ref().filter(|p| std::fs::symlink_metadata(p).is_ok()) else {
                    return Err(TrashError::Missing { path: r.original.clone() });
                };
                match crate::output::rename_noreplace(loc, &r.original) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Err(TrashError::Occupied { path: r.original.clone() })
                    }
                    Err(e) => Err(TrashError::Restore { path: r.original.clone(), message: e.to_string() }),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
    }

    /// Exercises the real OS trash with files in a temp directory.
    #[test]
    fn trash_locate_and_restore_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let trash = Trash::new();
        let paths: Vec<PathBuf> =
            (0..3).map(|i| dir.path().join(format!("lighter-trash-test-{i}-{}.bin", uuid::Uuid::new_v4()))).collect();
        let contents: Vec<Vec<u8>> =
            (0..3).map(|i| (0..(1000 + i * 37)).map(|b| (b * 31 + i) as u8).collect()).collect();
        for (p, c) in paths.iter().zip(&contents) {
            std::fs::write(p, c).unwrap();
        }
        // Concurrent deletes exercise batching.
        let records: Vec<TrashRecord> = std::thread::scope(|s| {
            let handles: Vec<_> = paths.iter().map(|p| s.spawn(|| trash.delete(p).unwrap())).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (p, r) in paths.iter().zip(&records) {
            assert!(!p.exists(), "moved away");
            assert_eq!(paths::path_key(&r.original), paths::path_key(p));
        }
        let located = trash.locate_all(&records);
        for (loc, c) in located.iter().zip(&contents) {
            let loc = loc.as_ref().expect("found in trash");
            assert_eq!(digest(&std::fs::read(loc).unwrap()), digest(c), "trashed original is readable and intact");
        }
        // Occupied target is refused without touching either file.
        std::fs::write(&paths[0], b"squatter").unwrap();
        let results = trash.restore_all(&records);
        assert!(matches!(results[0], Err(TrashError::Occupied { .. })));
        assert!(results[1].is_ok() && results[2].is_ok(), "{results:?}");
        for (p, c) in paths.iter().zip(&contents).skip(1) {
            assert_eq!(digest(&std::fs::read(p).unwrap()), digest(c), "restored content matches");
        }
        std::fs::remove_file(&paths[0]).unwrap();
        trash.restore(&records[0]).unwrap();
        assert_eq!(digest(&std::fs::read(&paths[0]).unwrap()), digest(&contents[0]));
        assert!(matches!(trash.restore(&records[0]), Err(TrashError::Missing { .. })), "already restored");
    }

    #[test]
    fn same_path_trashed_twice_is_told_apart_by_size() {
        let dir = tempfile::tempdir().unwrap();
        let trash = Trash::new();
        let p = dir.path().join(format!("lighter-twins-{}.bin", uuid::Uuid::new_v4()));
        std::fs::write(&p, vec![1u8; 4000]).unwrap();
        let original = trash.delete(&p).unwrap();
        std::fs::write(&p, vec![2u8; 1000]).unwrap();
        let replacement = trash.delete(&p).unwrap();
        trash.restore(&original).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), vec![1u8; 4000]);
        std::fs::remove_file(&p).unwrap();
        trash.restore(&replacement).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), vec![2u8; 1000]);
    }

    /// A file the Recycle Bin can't take (its path is too long) is refused and left in place,
    /// and the files trashed in the same batch still go to the bin rather than being deleted
    /// for good.
    #[cfg(windows)]
    #[test]
    fn unrecyclable_file_is_refused_and_does_not_take_its_batch_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let trash = Trash::new();
        let id = uuid::Uuid::new_v4();
        let mut deep = dir.path().to_path_buf();
        while deep.as_os_str().len() < 300 {
            deep.push(format!("lighter-deep-folder-{id}"));
        }
        std::fs::create_dir_all(paths::verbatim(&deep)).unwrap();
        let long = deep.join("long.bin");
        std::fs::write(paths::verbatim(&long), b"far away").unwrap();
        let short: Vec<PathBuf> = (0..4).map(|i| dir.path().join(format!("lighter-batch-{i}-{id}.bin"))).collect();
        for (i, p) in short.iter().enumerate() {
            std::fs::write(p, vec![i as u8; 2000 + i]).unwrap();
        }
        let mut all = short.clone();
        all.insert(2, long.clone());
        let results = trash.delete_many(&all);
        let refused = results[2].as_ref().unwrap_err();
        assert!(matches!(refused, TrashError::Move { .. }), "{refused:?}");
        assert!(refused.to_string().contains("too long"), "{refused}");
        assert_eq!(std::fs::read(paths::verbatim(&long)).unwrap(), b"far away", "left where it was");
        let records: Vec<TrashRecord> =
            results.into_iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, r)| r.unwrap()).collect();
        for r in &records {
            assert!(r.location.as_ref().is_some_and(|l| l.is_file()), "the bin item is known: {r:?}");
        }
        for (r, result) in records.iter().zip(trash.restore_all(&records)) {
            result.unwrap_or_else(|e| panic!("{} came back: {e}", r.original.display()));
        }
        for (i, p) in short.iter().enumerate() {
            assert_eq!(std::fs::read(p).unwrap(), vec![i as u8; 2000 + i], "restored intact");
        }
    }

    /// The Recycle Bin lists `  name` as `name`; restore still finds the item and puts it back
    /// under its real name, with or without the recorded location.
    #[cfg(windows)]
    #[test]
    fn leading_spaces_survive_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let trash = Trash::new();
        for forget_location in [false, true] {
            let p = dir.path().join(format!("  spaced-{}.bin", uuid::Uuid::new_v4()));
            std::fs::write(&p, b"spaced").unwrap();
            let mut record = trash.delete(&p).unwrap();
            assert!(!p.exists());
            if forget_location {
                record.location = None;
            }
            trash.locate(&record).unwrap();
            trash.restore(&record).unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), b"spaced", "back under its own name");
        }
    }

    #[test]
    fn missing_file_reports_move_error() {
        let trash = Trash::new();
        let err = trash.delete(Path::new("definitely/not/here.bin")).unwrap_err();
        assert!(matches!(err, TrashError::Move { .. }));
        let gone = TrashRecord { original: PathBuf::from("/nowhere/x.bin"), size: 1, trashed_at: 0, location: None };
        assert!(matches!(trash.restore(&gone), Err(TrashError::Missing { .. })));
    }
}
