//! Session undo/redo with a persistent journal.
//!
//! Every session that changes files on disk appends one JSON object per line to
//! `<data_dir>/journal/<session>.json`: a header, one `commit` per written result, and
//! `revert`/`undo`/`redo` markers. Appending keeps the cost O(1) per file even for 1,000,000
//! files; replaying the lines gives each file's current state, so `lighter --uri
//! lighter://undo/<session>` works after the batch process has exited.
//!
//! Undo moves originals back from the trash and moves Lighter's outputs to the trash (so redo
//! can bring them back). Files changed by someone else since Lighter wrote them are left alone
//! and reported.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::{self, Paths};
use crate::trash::{Trash, TrashError, TrashRecord};

/// Lossless (de)serialization of paths, including names that are not valid Unicode.
pub mod path_serde {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Text(String),
        #[cfg(windows)]
        Wide {
            wide: Vec<u16>,
        },
        #[cfg(not(windows))]
        Raw {
            b64: String,
        },
    }

    fn to_repr(p: &Path) -> Repr {
        match p.to_str() {
            Some(s) => Repr::Text(s.to_owned()),
            None => {
                #[cfg(windows)]
                {
                    use std::os::windows::ffi::OsStrExt;
                    Repr::Wide { wide: p.as_os_str().encode_wide().collect() }
                }
                #[cfg(not(windows))]
                {
                    use base64::Engine;
                    use std::os::unix::ffi::OsStrExt;
                    Repr::Raw { b64: base64::engine::general_purpose::STANDARD.encode(p.as_os_str().as_bytes()) }
                }
            }
        }
    }

    fn from_repr<E: serde::de::Error>(r: Repr) -> Result<PathBuf, E> {
        match r {
            Repr::Text(s) => Ok(PathBuf::from(s)),
            #[cfg(windows)]
            Repr::Wide { wide } => {
                use std::os::windows::ffi::OsStringExt;
                Ok(PathBuf::from(std::ffi::OsString::from_wide(&wide)))
            }
            #[cfg(not(windows))]
            Repr::Raw { b64 } => {
                use base64::Engine;
                use std::os::unix::ffi::OsStringExt;
                let bytes = base64::engine::general_purpose::STANDARD.decode(b64).map_err(E::custom)?;
                Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
            }
        }
    }

    pub fn serialize<S: Serializer>(p: &Path, s: S) -> Result<S::Ok, S::Error> {
        to_repr(p).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        from_repr(Repr::deserialize(d)?)
    }

    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(p: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
            p.as_deref().map(to_repr).serialize(s)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
            Option::<Repr>::deserialize(d)?.map(from_repr).transpose()
        }
    }
}

/// How a result was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitMode {
    /// `name.lighter.ext` next to the untouched original.
    Beside,
    /// The original went to the trash and the output took its place (or `name.<newext>`).
    Overwrite,
}

/// One file's result on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitEntry {
    pub mode: CommitMode,
    #[serde(with = "path_serde")]
    pub original: PathBuf,
    #[serde(with = "path_serde")]
    pub output: PathBuf,
    pub original_size: u64,
    pub output_size: u64,
    /// Set for Overwrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_trash: Option<TrashRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Header {
        v: u32,
        session: String,
        created: i64,
    },
    Commit {
        file: u64,
        entry: CommitEntry,
    },
    Revert {
        file: u64,
    },
    Undo {
        file: u64,
        #[serde(default)]
        output_trash: Option<TrashRecord>,
    },
    Redo {
        file: u64,
        #[serde(default)]
        original_trash: Option<TrashRecord>,
    },
}

/// Current state of one journaled file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalFile {
    pub entry: CommitEntry,
    /// True after undo (original back, output in the trash).
    pub undone: bool,
    /// The output's trash record while undone.
    pub output_trash: Option<TrashRecord>,
}

/// A replayed journal.
#[derive(Debug, Clone, Default)]
pub struct JournalState {
    pub session: String,
    pub created: i64,
    pub files: BTreeMap<u64, JournalFile>,
}

impl JournalState {
    /// A newer primary result supersedes the previous export as a whole. Parts
    /// are contiguous, so single-output files never require a scan of the journal.
    fn clear_parts(&mut self, file: u64) {
        let mut key = file;
        while let Some(next) = key.checked_add(1 << 32) {
            if self.files.remove(&next).is_none() {
                break;
            }
            key = next;
        }
    }

    /// All journal entries belonging to one input, in export order.
    pub(crate) fn parts(&self, file: u32) -> impl Iterator<Item = &JournalFile> {
        std::iter::successors(Some(u64::from(file)), |id| id.checked_add(1 << 32)).map_while(|id| self.files.get(&id))
    }

    pub fn applied(&self) -> usize {
        self.files.values().filter(|f| !f.undone).count()
    }

    pub fn undone(&self) -> usize {
        self.files.values().filter(|f| f.undone).count()
    }

    fn apply(&mut self, line: Line) {
        match line {
            Line::Header { session, created, .. } => {
                self.session = session;
                self.created = created;
            }
            Line::Commit { file, entry } => {
                if file <= u64::from(u32::MAX) {
                    self.clear_parts(file);
                }
                self.files.insert(file, JournalFile { entry, undone: false, output_trash: None });
            }
            Line::Revert { file } => {
                self.clear_parts(file);
                self.files.remove(&file);
            }
            Line::Undo { file, output_trash } => {
                if let Some(f) = self.files.get_mut(&file) {
                    f.undone = true;
                    f.output_trash = output_trash;
                }
            }
            Line::Redo { file, original_trash } => {
                if let Some(f) = self.files.get_mut(&file) {
                    f.undone = false;
                    f.output_trash = None;
                    if original_trash.is_some() {
                        f.entry.original_trash = original_trash;
                    }
                }
            }
        }
    }
}

/// Undo/redo could not start.
#[derive(Debug, thiserror::Error)]
pub enum UndoError {
    #[error("no undo history for session {0}")]
    NotFound(String),
    #[error("session {0} is still running in another Lighter process; undo it from there")]
    Busy(String),
    #[error("nothing to {0}")]
    Nothing(&'static str),
    #[error("undo journal {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// A file undo/redo left alone, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoFailure {
    pub path: PathBuf,
    pub message: String,
}

/// Outcome of an undo or redo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoReport {
    /// Files switched to the other state.
    pub files: usize,
    /// Originals moved back from the trash (undo) or to the trash (redo).
    pub originals: usize,
    /// Outputs moved to the trash (undo) or back (redo).
    pub outputs: usize,
    pub failures: Vec<UndoFailure>,
}

impl UndoReport {
    /// Transient message for the UI label (`Moved 12 originals back`).
    pub fn summary(&self, redo: bool) -> String {
        let n = self.files;
        let s = if n == 1 { "" } else { "s" };
        let base = match (redo, self.originals > 0) {
            (false, true) => {
                format!("Moved {} original{} back", self.originals, if self.originals == 1 { "" } else { "s" })
            }
            (false, false) => format!("Removed {n} output{s}"),
            (true, _) => format!("Reapplied {n} file{s}"),
        };
        if self.failures.is_empty() { base } else { format!("{base} \u{b7} {} left as is", self.failures.len()) }
    }
}

fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

struct Sink {
    file: File,
    last_sync: Instant,
    dirty: bool,
}

/// Append-only journal of one session, holding the session's lock file.
pub struct Journal {
    path: PathBuf,
    sink: Mutex<Sink>,
    lock_path: PathBuf,
    _lock: File,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal").field("path", &self.path).finish()
    }
}

const SYNC_INTERVAL: Duration = Duration::from_millis(100);

fn lock_file(path: &Path) -> io::Result<Option<File>> {
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

impl Journal {
    fn lock_path(paths: &Paths, session: &str) -> PathBuf {
        paths.journal_dir().join(format!("{session}.lock"))
    }

    /// Starts the journal of a new session.
    pub fn create(paths: &Paths, session: &str) -> io::Result<Journal> {
        let dir = paths.journal_dir();
        fs::create_dir_all(&dir)?;
        let lock_path = Self::lock_path(paths, session);
        let lock = lock_file(&lock_path)?.ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "journal in use"))?;
        let path = paths.journal_file(session);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let journal = Journal {
            path,
            sink: Mutex::new(Sink { file, last_sync: Instant::now(), dirty: false }),
            lock_path,
            _lock: lock,
        };
        journal.append(&Line::Header { v: 1, session: session.to_owned(), created: now_unix() })?;
        journal.sync()?;
        Ok(journal)
    }

    /// Opens an existing journal for undo/redo from another process. Fails with
    /// [`UndoError::Busy`] while the session's own process is still running.
    pub fn open(paths: &Paths, session: &str) -> Result<(Journal, JournalState), UndoError> {
        let path = paths.journal_file(session);
        let io_err = |source| UndoError::Io { path: path.clone(), source };
        if !path.is_file() {
            return Err(UndoError::NotFound(session.to_owned()));
        }
        let lock_path = Self::lock_path(paths, session);
        let lock = lock_file(&lock_path).map_err(io_err)?.ok_or_else(|| UndoError::Busy(session.to_owned()))?;
        let state = read_state(&path).map_err(io_err)?;
        let file = OpenOptions::new().append(true).open(&path).map_err(io_err)?;
        let journal = Journal {
            path,
            sink: Mutex::new(Sink { file, last_sync: Instant::now(), dirty: false }),
            lock_path,
            _lock: lock,
        };
        Ok((journal, state))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append(&self, line: &Line) -> io::Result<()> {
        let mut text = serde_json::to_vec(line).map_err(io::Error::other)?;
        text.push(b'\n');
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        sink.file.write_all(&text)?;
        sink.dirty = true;
        if sink.last_sync.elapsed() >= SYNC_INTERVAL {
            sink.file.sync_data()?;
            sink.last_sync = Instant::now();
            sink.dirty = false;
        }
        Ok(())
    }

    pub fn commit(&self, file: u32, entry: &CommitEntry) -> io::Result<()> {
        self.commit_part(file, 0, entry)
    }

    /// The primary key stays identical to a single-file journal. Additional outputs
    /// share the low 32-bit input ID and have an independent trash record each.
    pub(crate) fn commit_part(&self, file: u32, part: u32, entry: &CommitEntry) -> io::Result<()> {
        let key = u64::from(file) | (u64::from(part) << 32);
        self.append(&Line::Commit { file: key, entry: entry.clone() })
    }

    pub fn revert(&self, file: u32) -> io::Result<()> {
        self.append(&Line::Revert { file: file.into() })
    }

    fn undone(&self, file: u64, output_trash: Option<TrashRecord>) -> io::Result<()> {
        self.append(&Line::Undo { file, output_trash })
    }

    fn redone(&self, file: u64, original_trash: Option<TrashRecord>) -> io::Result<()> {
        self.append(&Line::Redo { file, original_trash })
    }

    /// Flushes pending lines to stable storage.
    pub fn sync(&self) -> io::Result<()> {
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        if sink.dirty {
            sink.file.sync_data()?;
            sink.dirty = false;
        }
        sink.last_sync = Instant::now();
        Ok(())
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.sync();
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Replays a journal file. A torn last line (crash mid-append) is ignored.
pub fn read_state(path: &Path) -> io::Result<JournalState> {
    let reader = BufReader::new(File::open(path)?);
    let mut state = JournalState::default();
    for line in reader.split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Line>(&line) {
            Ok(l) => state.apply(l),
            Err(e) => tracing::warn!(journal = %path.display(), error = %e, "skipping unreadable journal line"),
        }
    }
    Ok(state)
}

/// A journal on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalSummary {
    pub session: String,
    pub created: i64,
    pub modified: SystemTime,
    pub applied: usize,
    pub undone: usize,
}

/// Journals in `<data_dir>/journal`, newest first.
pub fn list_journals(paths: &Paths) -> Vec<JournalSummary> {
    let Ok(entries) = fs::read_dir(paths.journal_dir()) else { return Vec::new() };
    let mut out: Vec<JournalSummary> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let modified = e.metadata().ok()?.modified().ok()?;
            let state = read_state(&e.path()).ok()?;
            let session = e.path().file_stem()?.to_string_lossy().into_owned();
            Some(JournalSummary {
                session,
                created: state.created,
                modified,
                applied: state.applied(),
                undone: state.undone(),
            })
        })
        .collect();
    out.sort_by_key(|j| std::cmp::Reverse(j.modified));
    out
}

/// Deletes journals not modified for `max_age` (their trash items are usually gone by then).
pub fn prune_journals(paths: &Paths, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(paths.journal_dir()) else { return 0 };
    let mut removed = 0;
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let old = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if !old {
            continue;
        }
        let lock_path = p.with_extension("lock");
        if let Ok(Some(_lock)) = lock_file(&lock_path)
            && fs::remove_file(&p).is_ok()
        {
            removed += 1;
            drop(_lock);
            let _ = fs::remove_file(&lock_path);
        }
    }
    removed
}

fn unchanged(path: &Path, size: u64) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.len() == size => Ok(()),
        Ok(_) => Err("changed since Lighter wrote it; left as is".to_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err("no longer exists".to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// Undoes `files` (those not already undone): originals back from the trash, outputs to the
/// trash. Writes journal lines when `journal` is given.
pub fn undo(trash: &Trash, journal: Option<&Journal>, files: &mut BTreeMap<u64, JournalFile>) -> UndoReport {
    let mut report = UndoReport::default();
    let todo: Vec<u64> = files.iter().filter(|(_, f)| !f.undone).map(|(id, _)| *id).collect();
    if todo.is_empty() {
        return report;
    }
    let mut eligible = Vec::new();
    // Overwrite entries whose output is gone (deleted, or a crash before the rename): only the
    // original needs to come back.
    let mut restore_only = std::collections::HashSet::new();
    for id in &todo {
        let f = &files[id];
        match unchanged(&f.entry.output, f.entry.output_size) {
            Ok(()) => eligible.push(*id),
            Err(_) if f.entry.mode == CommitMode::Overwrite && fs::symlink_metadata(&f.entry.output).is_err() => {
                eligible.push(*id);
                restore_only.insert(*id);
            }
            Err(message) => report.failures.push(UndoFailure { path: paths::display_path(&f.entry.output), message }),
        }
    }
    // Make sure each original is still in the trash before giving up its replacement.
    let overwrite: Vec<u64> =
        eligible.iter().copied().filter(|id| files[id].entry.mode == CommitMode::Overwrite).collect();
    let records: Vec<TrashRecord> = overwrite
        .iter()
        .map(|id| files[id].entry.original_trash.clone().unwrap_or_else(|| missing_record(&files[id])))
        .collect();
    let located = trash.locate_all(&records);
    let mut blocked = std::collections::HashSet::new();
    for ((id, loc), record) in overwrite.iter().zip(located).zip(&records) {
        match loc {
            Ok(path) => {
                if let Some(t) = files.get_mut(id).and_then(|f| f.entry.original_trash.as_mut()) {
                    t.location = Some(path);
                }
            }
            Err(e) => {
                blocked.insert(*id);
                report.failures.push(UndoFailure { path: record.original.clone(), message: e.to_string() });
            }
        }
    }
    let mut restore_ids: Vec<u64> =
        eligible.iter().copied().filter(|id| restore_only.contains(id) && !blocked.contains(id)).collect();
    let movable: Vec<u64> =
        eligible.into_iter().filter(|id| !blocked.contains(id) && !restore_only.contains(id)).collect();
    let outputs: Vec<PathBuf> = movable.iter().map(|id| files[id].entry.output.clone()).collect();
    let trashed = trash.delete_many(&outputs);
    for (id, result) in movable.iter().zip(trashed) {
        let f = files.get_mut(id).expect("present");
        match result {
            Ok(record) => {
                f.output_trash = Some(record);
                report.outputs += 1;
                if f.entry.mode == CommitMode::Overwrite {
                    restore_ids.push(*id);
                } else {
                    f.undone = true;
                    report.files += 1;
                    if let Some(j) = journal {
                        let _ = j.undone(*id, f.output_trash.clone());
                    }
                }
            }
            Err(e) => {
                report.failures.push(UndoFailure { path: paths::display_path(&f.entry.output), message: e.to_string() })
            }
        }
    }
    // Located originals always have a record; keep the two lists aligned regardless.
    restore_ids.retain(|id| files[id].entry.original_trash.is_some());
    let originals: Vec<TrashRecord> =
        restore_ids.iter().filter_map(|id| files[id].entry.original_trash.clone()).collect();
    let restored = trash.restore_all(&originals);
    let mut put_back = Vec::new();
    for (id, result) in restore_ids.iter().zip(restored) {
        let f = files.get_mut(id).expect("present");
        match result {
            Ok(()) => {
                f.undone = true;
                report.files += 1;
                report.originals += 1;
                if let Some(j) = journal {
                    let _ = j.undone(*id, f.output_trash.clone());
                }
            }
            Err(e) => {
                report.failures.push(UndoFailure { path: f.entry.original.clone(), message: e.to_string() });
                if let Some(r) = f.output_trash.take() {
                    put_back.push(r);
                    report.outputs -= 1;
                }
            }
        }
    }
    // The original could not come back: return the output so the file is not lost.
    for r in trash.restore_all(&put_back).into_iter().zip(&put_back).filter_map(|(res, r)| res.err().map(|e| (e, r))) {
        report.failures.push(UndoFailure {
            path: r.1.original.clone(),
            message: format!("output kept in the {}: {}", crate::trash::BIN_NAME, r.0),
        });
    }
    if let Some(j) = journal {
        let _ = j.sync();
    }
    report
}

fn missing_record(f: &JournalFile) -> TrashRecord {
    TrashRecord { original: f.entry.original.clone(), size: f.entry.original_size, trashed_at: 0, location: None }
}

/// Redoes undone `files`: outputs back from the trash, originals (Overwrite) to the trash again.
pub fn redo(trash: &Trash, journal: Option<&Journal>, files: &mut BTreeMap<u64, JournalFile>) -> UndoReport {
    let mut report = UndoReport::default();
    let todo: Vec<u64> = files.iter().filter(|(_, f)| f.undone).map(|(id, _)| *id).collect();
    let mut ready = Vec::new();
    for id in todo {
        let f = &files[&id];
        if f.output_trash.is_none() {
            report
                .failures
                .push(UndoFailure { path: f.entry.output.clone(), message: "output is not in the trash".into() });
            continue;
        }
        if f.entry.mode == CommitMode::Overwrite
            && let Err(message) = unchanged(&f.entry.original, f.entry.original_size)
        {
            report.failures.push(UndoFailure { path: f.entry.original.clone(), message });
            continue;
        }
        ready.push(id);
    }
    // Originals of Overwrite files leave first so their outputs can take the name.
    let overwrite: Vec<u64> =
        ready.iter().copied().filter(|id| files[id].entry.mode == CommitMode::Overwrite).collect();
    let originals: Vec<PathBuf> = overwrite.iter().map(|id| files[id].entry.original.clone()).collect();
    let mut new_original_trash = std::collections::HashMap::new();
    for (id, result) in overwrite.iter().zip(trash.delete_many(&originals)) {
        match result {
            Ok(r) => {
                new_original_trash.insert(*id, r);
                report.originals += 1;
            }
            Err(e) => {
                report.failures.push(UndoFailure { path: files[id].entry.original.clone(), message: e.to_string() });
                ready.retain(|x| x != id);
            }
        }
    }
    let outputs: Vec<TrashRecord> = ready.iter().filter_map(|id| files[id].output_trash.clone()).collect();
    let restored = trash.restore_all(&outputs);
    for (id, result) in ready.iter().zip(restored) {
        let f = files.get_mut(id).expect("present");
        match result {
            Ok(()) => {
                f.undone = false;
                f.output_trash = None;
                let original_trash = new_original_trash.remove(id);
                if original_trash.is_some() {
                    f.entry.original_trash = original_trash.clone();
                }
                report.files += 1;
                report.outputs += 1;
                if let Some(j) = journal {
                    let _ = j.redone(*id, original_trash);
                }
            }
            Err(e) => {
                report.failures.push(UndoFailure { path: f.entry.output.clone(), message: e.to_string() });
                if let Some(r) = new_original_trash.remove(id) {
                    // Bring the original back so the file is never missing.
                    if let Err(e2) = trash.restore(&r) {
                        report.failures.push(UndoFailure { path: r.original.clone(), message: e2.to_string() });
                    }
                    report.originals -= 1;
                }
            }
        }
    }
    if let Some(j) = journal {
        let _ = j.sync();
    }
    report
}

/// Undo or redo a finished session from its journal (another process, or after exit).
pub fn undo_journal(paths: &Paths, trash: &Trash, session: &str, redo_instead: bool) -> Result<UndoReport, UndoError> {
    let (journal, mut state) = Journal::open(paths, session)?;
    let what = if redo_instead { "redo" } else { "undo" };
    let pending = if redo_instead { state.undone() } else { state.applied() };
    if pending == 0 {
        return Err(UndoError::Nothing(what));
    }
    let report = if redo_instead {
        redo(trash, Some(&journal), &mut state.files)
    } else {
        undo(trash, Some(&journal), &mut state.files)
    };
    Ok(report)
}

/// The error of a trash call, as a failure entry.
pub fn failure(path: &Path, e: &TrashError) -> UndoFailure {
    UndoFailure { path: paths::display_path(path), message: e.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_serde_handles_all_names() {
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct W {
            #[serde(with = "path_serde")]
            p: PathBuf,
            #[serde(with = "path_serde::option")]
            o: Option<PathBuf>,
        }
        let w = W { p: PathBuf::from("C:/a/ünï.png"), o: None };
        let back: W = serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert_eq!(back, w);
        #[cfg(windows)]
        let odd = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[0x61, 0xD800, 0x62]))
        };
        #[cfg(not(windows))]
        let odd = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(vec![0x61, 0xFF, 0x62]))
        };
        let w = W { p: odd.clone(), o: Some(odd) };
        let text = serde_json::to_string(&w).unwrap();
        let back: W = serde_json::from_str(&text).unwrap();
        assert_eq!(back, w);
    }

    #[test]
    fn replay_tolerates_torn_lines_and_orders_events() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        let entry = |n: &str| CommitEntry {
            mode: CommitMode::Beside,
            original: dir.path().join(format!("{n}.png")),
            output: dir.path().join(format!("{n}.lighter.png")),
            original_size: 10,
            output_size: 5,
            original_trash: None,
        };
        {
            let j = Journal::create(&paths, "s1").unwrap();
            assert!(matches!(Journal::open(&paths, "s1"), Err(UndoError::Busy(_))), "locked while live");
            j.commit(1, &entry("a")).unwrap();
            j.commit(2, &entry("b")).unwrap();
            j.commit(3, &entry("c")).unwrap();
            j.revert(2).unwrap();
            j.undone(3, None).unwrap();
        }
        let path = paths.journal_file("s1");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"type":"commit","file":9,"entry":{"mode":"bes"#).unwrap();
        drop(f);
        let state = read_state(&path).unwrap();
        assert_eq!(state.session, "s1");
        assert_eq!(state.files.len(), 2);
        assert!(!state.files[&1].undone);
        assert!(state.files[&3].undone);
        assert_eq!(state.applied(), 1);
        let list = list_journals(&paths);
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].applied, list[0].undone), (1, 1));
        assert_eq!(prune_journals(&paths, Duration::from_secs(3600)), 0);
        assert_eq!(prune_journals(&paths, Duration::ZERO), 1);
        assert!(!path.exists());
    }

    #[test]
    fn beside_undo_redo_via_journal_after_exit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path().join("lighter"));
        let work = dir.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let original = work.join(format!("pic-{}.png", uuid::Uuid::new_v4()));
        let output = work.join("pic.lighter.png");
        fs::write(&original, vec![9u8; 100]).unwrap();
        fs::write(&output, vec![1u8; 40]).unwrap();
        {
            let j = Journal::create(&paths, "s2").unwrap();
            j.commit(
                0,
                &CommitEntry {
                    mode: CommitMode::Beside,
                    original: original.clone(),
                    output: output.clone(),
                    original_size: 100,
                    output_size: 40,
                    original_trash: None,
                },
            )
            .unwrap();
        }
        let trash = Trash::new();
        let report = undo_journal(&paths, &trash, "s2", false).unwrap();
        assert_eq!((report.files, report.outputs, report.originals), (1, 1, 0), "{report:?}");
        assert!(!output.exists());
        assert_eq!(fs::read(&original).unwrap(), vec![9u8; 100]);
        assert!(matches!(undo_journal(&paths, &trash, "s2", false), Err(UndoError::Nothing(_))));
        let report = undo_journal(&paths, &trash, "s2", true).unwrap();
        assert_eq!(report.files, 1, "{report:?}");
        assert_eq!(fs::read(&output).unwrap(), vec![1u8; 40]);
        assert!(matches!(undo_journal(&paths, &trash, "nope", false), Err(UndoError::NotFound(_))));
    }

    #[test]
    fn modified_outputs_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("x.lighter.png");
        fs::write(&out, b"edited by the user").unwrap();
        let mut files = BTreeMap::new();
        files.insert(
            0,
            JournalFile {
                entry: CommitEntry {
                    mode: CommitMode::Beside,
                    original: dir.path().join("x.png"),
                    output: out.clone(),
                    original_size: 100,
                    output_size: 3,
                    original_trash: None,
                },
                undone: false,
                output_trash: None,
            },
        );
        let trash = Trash::new();
        let report = undo(&trash, None, &mut files);
        assert_eq!(report.files, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(out.exists());
        assert!(report.summary(false).contains("left as is"));
    }
}
