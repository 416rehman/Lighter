//! The compact struct-of-arrays file table: ≤ 64 bytes of metadata per
//! file including names and directories, so a 1,000,000-file drop costs ~60 MB, not gigabytes.
//!
//! Per file the table keeps fixed-width columns (33 bytes):
//! `dir u32`, `name_off u32`, `ext u8`, `out_ext u8`, `group u8`, `codec u16`, `flags u16`,
//! `in_size u64`, `out_size u64`, `ssim_x10 u16`. Names are stored without their extension in
//! one arena; a name's length is the distance to the next offset, and extensions are interned
//! (≤ 254 distinct spellings per session, the rest stays inline in the name). Directories are
//! interned as `(parent, segment)` pairs, so a directory with 1,000 files costs a few bytes per
//! file. Rare data (error messages, notes, collision-renamed outputs) lives in the session's
//! sparse side tables, not here.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::paths;

/// Index of a file in its session. Stable for the session's lifetime (removal only flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u32);

impl FileId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl std::fmt::Display for FileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Lifecycle of one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FileStatus {
    /// Found by discovery, header not read yet.
    Discovered = 0,
    /// Has a codec and waits for a worker.
    Queued = 1,
    Active = 2,
    /// Smaller output committed (or held in memory for byte inputs).
    Done = 3,
    /// Nothing smaller was produced; the original is untouched.
    Optimal = 4,
    Failed = 5,
    /// No codec recognised the file; not drawn on the canvas.
    Unsupported = 6,
    /// Stopped before finishing (cancelled, or undone).
    Cancelled = 7,
}

impl FileStatus {
    pub const fn from_bits(bits: u16) -> FileStatus {
        match bits & 7 {
            0 => FileStatus::Discovered,
            1 => FileStatus::Queued,
            2 => FileStatus::Active,
            3 => FileStatus::Done,
            4 => FileStatus::Optimal,
            5 => FileStatus::Failed,
            6 => FileStatus::Unsupported,
            _ => FileStatus::Cancelled,
        }
    }

    /// Done, Optimal or Failed: a job ran to completion.
    pub const fn is_finished(self) -> bool {
        matches!(self, FileStatus::Done | FileStatus::Optimal | FileStatus::Failed)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            FileStatus::Discovered => "discovered",
            FileStatus::Queued => "queued",
            FileStatus::Active => "active",
            FileStatus::Done => "done",
            FileStatus::Optimal => "optimal",
            FileStatus::Failed => "failed",
            FileStatus::Unsupported => "unsupported",
            FileStatus::Cancelled => "cancelled",
        }
    }
}

/// Bits of the `flags` column above the 3-bit status.
pub mod flags {
    pub const STATUS_MASK: u16 = 0b111;
    /// Removed from the session by the user (never deleted from disk).
    pub const REMOVED: u16 = 1 << 3;
    /// Has file-tier overrides (draws the 3 px pip).
    pub const FILE_OVERRIDE: u16 = 1 << 4;
    /// Input is bytes in memory (clipboard, stdin, upload); results stay in memory.
    pub const IN_MEMORY: u16 = 1 << 5;
    /// Named explicitly by the user rather than found inside a dropped folder.
    pub const EXPLICIT: u16 = 1 << 6;
    /// Settings changed after its last result; waits for Apply.
    pub const DIRTY: u16 = 1 << 7;
    /// Re-queue when the running job ends (settings changed while it ran).
    pub const REQUEUE: u16 = 1 << 8;
    /// Its result was undone; the original is back.
    pub const UNDONE: u16 = 1 << 9;
    /// Hold until resumed, including an active encode winding down.
    pub const PAUSED: u16 = 1 << 10;
    /// A cancelled encode must restart once its worker has returned.
    pub const RESUMING: u16 = 1 << 11;
    /// User stopped an active encode; its pending cancellation is terminal.
    pub const STOPPING: u16 = 1 << 12;
    /// A saved result brought back for further editing. Keep its source on disk.
    pub const FROM_RESULT: u16 = 1 << 13;
}

/// No codec assigned (yet).
pub const NO_CODEC: u16 = u16::MAX;
/// Parent of a root directory; directory of an in-memory file.
pub const NO_DIR: u32 = u32::MAX;
/// SSIMULACRA2 not reported.
pub const NO_SSIM: u16 = u16::MAX;

/// The table would exceed its 32-bit indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("too many files or names for one session (limit: 4 GiB of names, {} files)", u32::MAX - 1)]
pub struct TableFull;

/// A file to append.
#[derive(Debug, Clone, Copy)]
pub struct NewFile<'a> {
    /// Interned directory, or [`NO_DIR`] for in-memory inputs.
    pub dir: u32,
    pub name: &'a OsStr,
    pub size: u64,
    pub group: u8,
    pub codec: u16,
    pub flags: u16,
}

#[derive(Debug, Default)]
struct DirTable {
    parent: Vec<u32>,
    name_off: Vec<u32>,
    names: Vec<u8>,
}

impl DirTable {
    fn push(&mut self, parent: u32, name: &[u8]) -> Result<u32, TableFull> {
        let id = u32::try_from(self.parent.len()).map_err(|_| TableFull)?;
        let off = u32::try_from(self.names.len()).map_err(|_| TableFull)?;
        if id == NO_DIR || self.names.len() + name.len() > u32::MAX as usize {
            return Err(TableFull);
        }
        self.parent.push(parent);
        self.name_off.push(off);
        self.names.extend_from_slice(name);
        Ok(id)
    }

    fn name(&self, id: u32) -> &[u8] {
        let start = self.name_off[id as usize] as usize;
        let end = self.name_off.get(id as usize + 1).map_or(self.names.len(), |&e| e as usize);
        &self.names[start..end]
    }

    fn bytes(&self) -> usize {
        self.parent.capacity() * 4 + self.name_off.capacity() * 4 + self.names.capacity()
    }
}

/// Measured memory of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TableMemory {
    pub files: u64,
    pub dirs: u64,
    /// Fixed-width per-file columns.
    pub columns: usize,
    /// File name arena (stems and inline names).
    pub names: usize,
    /// Directory table including its segment arena and the root index.
    pub directories: usize,
    pub extensions: usize,
    pub total: usize,
}

impl TableMemory {
    pub fn per_file(&self) -> f64 {
        if self.files == 0 { 0.0 } else { self.total as f64 / self.files as f64 }
    }
}

/// Struct-of-arrays metadata for every file of a session.
#[derive(Debug, Default)]
pub struct FileTable {
    dirs: DirTable,
    roots: HashMap<Vec<u8>, u32>,
    exts: Vec<Box<[u8]>>,
    ext_index: HashMap<Box<[u8]>, u8>,
    names: Vec<u8>,
    name_off: Vec<u32>,
    dir: Vec<u32>,
    ext: Vec<u8>,
    out_ext: Vec<u8>,
    group: Vec<u8>,
    codec: Vec<u16>,
    flags: Vec<u16>,
    in_size: Vec<u64>,
    out_size: Vec<u64>,
    ssim_x10: Vec<u16>,
}

/// Splits `name` into (stem, extension) like `Path::extension`: `a.tar.gz` → (`a.tar`, `gz`),
/// `.bashrc` → no extension, `file.` → no extension.
fn split_ext(name: &[u8]) -> (&[u8], Option<&[u8]>) {
    match name.iter().rposition(|&b| b == b'.') {
        Some(0) | None => (name, None),
        Some(i) if i + 1 == name.len() => (name, None),
        Some(i) => (&name[..i], Some(&name[i + 1..])),
    }
}

fn os(bytes: &[u8]) -> &OsStr {
    // SAFETY: every byte string stored in the table is a whole `OsStr::as_encoded_bytes()` value
    // from this process, or a part of one split immediately before/after an ASCII `.` or path
    // separator, which the encoding permits.
    unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }
}

impl FileTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> u32 {
        self.flags.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    /// Interns a directory given by full path (roots of walks, parents of explicit files).
    pub fn intern_root_dir(&mut self, path: &Path) -> Result<u32, TableFull> {
        let key = paths::path_key(path);
        if let Some(&id) = self.roots.get(&key) {
            return Ok(id);
        }
        let id = self.dirs.push(NO_DIR, path.as_os_str().as_encoded_bytes())?;
        self.roots.insert(key, id);
        Ok(id)
    }

    /// Interns `parent/name` found during a walk.
    pub fn add_subdir(&mut self, parent: u32, name: &OsStr) -> Result<u32, TableFull> {
        self.dirs.push(parent, name.as_encoded_bytes())
    }

    pub fn dir_count(&self) -> u32 {
        self.dirs.parent.len() as u32
    }

    fn intern_ext(&mut self, ext: &[u8]) -> Option<u8> {
        if let Some(&id) = self.ext_index.get(ext) {
            return Some(id);
        }
        if self.exts.len() >= 254 {
            return None;
        }
        self.exts.push(ext.into());
        let id = self.exts.len() as u8;
        self.ext_index.insert(ext.into(), id);
        Some(id)
    }

    /// Interns an output extension; `None` when the session already uses 254 spellings.
    pub fn intern_out_ext(&mut self, ext: &str) -> Option<u8> {
        self.intern_ext(ext.as_bytes())
    }

    /// Appends a file.
    pub fn push(&mut self, file: NewFile<'_>) -> Result<FileId, TableFull> {
        let id = u32::try_from(self.flags.len()).map_err(|_| TableFull)?;
        if id >= u32::MAX - 1 {
            return Err(TableFull);
        }
        let bytes = file.name.as_encoded_bytes();
        let (stem, ext) = split_ext(bytes);
        let (stored, ext_id) = match ext.and_then(|e| self.intern_ext(e).map(|id| (e, id))) {
            Some((_, id)) => (stem, id),
            None => (bytes, 0),
        };
        let off = u32::try_from(self.names.len()).map_err(|_| TableFull)?;
        if self.names.len() + stored.len() > u32::MAX as usize {
            return Err(TableFull);
        }
        self.names.extend_from_slice(stored);
        self.name_off.push(off);
        self.dir.push(file.dir);
        self.ext.push(ext_id);
        self.out_ext.push(0);
        self.group.push(file.group);
        self.codec.push(file.codec);
        self.flags.push(file.flags);
        self.in_size.push(file.size);
        self.out_size.push(0);
        self.ssim_x10.push(NO_SSIM);
        Ok(FileId(id))
    }

    fn stored_name(&self, id: FileId) -> &[u8] {
        let i = id.index();
        let start = self.name_off[i] as usize;
        let end = self.name_off.get(i + 1).map_or(self.names.len(), |&e| e as usize);
        &self.names[start..end]
    }

    /// The name without its extension (`hero_a` for `hero_a.png`).
    pub fn stem(&self, id: FileId) -> &OsStr {
        let stored = self.stored_name(id);
        if self.ext[id.index()] == 0 { os(split_ext(stored).0) } else { os(stored) }
    }

    /// The extension as spelled on disk (`PNG`), without the dot.
    pub fn extension(&self, id: FileId) -> Option<&OsStr> {
        match self.ext[id.index()] {
            0 => split_ext(self.stored_name(id)).1.map(os),
            e => Some(os(&self.exts[e as usize - 1])),
        }
    }

    /// Lowercase extension for matching (`png`).
    pub fn extension_lower(&self, id: FileId) -> String {
        self.extension(id).map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
    }

    /// The full file name (`hero_a.png`).
    pub fn name(&self, id: FileId) -> OsString {
        let stored = os(self.stored_name(id));
        match self.ext[id.index()] {
            0 => stored.to_owned(),
            e => {
                let mut out = stored.to_owned();
                out.push(".");
                out.push(os(&self.exts[e as usize - 1]));
                out
            }
        }
    }

    /// Directory of a file, or `None` for in-memory inputs.
    pub fn dir_path(&self, dir: u32) -> Option<PathBuf> {
        if dir == NO_DIR || dir as usize >= self.dirs.parent.len() {
            return None;
        }
        let mut chain = Vec::new();
        let mut cur = dir;
        while cur != NO_DIR {
            chain.push(cur);
            cur = self.dirs.parent[cur as usize];
            if chain.len() > 65_536 {
                return None;
            }
        }
        let root = *chain.last().expect("non-empty chain");
        let mut path = PathBuf::from(os(self.dirs.name(root)));
        for &d in chain.iter().rev().skip(1) {
            path.push(os(self.dirs.name(d)));
        }
        Some(path)
    }

    /// Full path of a file on disk, or `None` for in-memory inputs.
    pub fn path(&self, id: FileId) -> Option<PathBuf> {
        let mut p = self.dir_path(self.dir[id.index()])?;
        p.push(self.name(id));
        Some(p)
    }

    pub fn dir_of(&self, id: FileId) -> u32 {
        self.dir[id.index()]
    }

    pub fn group(&self, id: FileId) -> u8 {
        self.group[id.index()]
    }

    pub fn set_group(&mut self, id: FileId, group: u8) {
        self.group[id.index()] = group;
    }

    pub fn codec(&self, id: FileId) -> Option<u16> {
        Some(self.codec[id.index()]).filter(|&c| c != NO_CODEC)
    }

    pub fn set_codec(&mut self, id: FileId, codec: Option<u16>) {
        self.codec[id.index()] = codec.unwrap_or(NO_CODEC);
    }

    pub fn flags(&self, id: FileId) -> u16 {
        self.flags[id.index()]
    }

    pub fn has_flag(&self, id: FileId, flag: u16) -> bool {
        self.flags[id.index()] & flag != 0
    }

    pub fn set_flag(&mut self, id: FileId, flag: u16, on: bool) {
        let f = &mut self.flags[id.index()];
        if on {
            *f |= flag;
        } else {
            *f &= !flag;
        }
    }

    pub fn status(&self, id: FileId) -> FileStatus {
        FileStatus::from_bits(self.flags[id.index()])
    }

    /// Sets the status; returns the previous one.
    pub fn set_status(&mut self, id: FileId, status: FileStatus) -> FileStatus {
        let f = &mut self.flags[id.index()];
        let prev = FileStatus::from_bits(*f);
        *f = (*f & !flags::STATUS_MASK) | status as u16;
        prev
    }

    pub fn in_size(&self, id: FileId) -> u64 {
        self.in_size[id.index()]
    }

    pub fn set_in_size(&mut self, id: FileId, size: u64) {
        self.in_size[id.index()] = size;
    }

    /// Output size of a Done file; equals the input size otherwise.
    pub fn out_size(&self, id: FileId) -> u64 {
        if self.status(id) == FileStatus::Done { self.out_size[id.index()] } else { self.in_size[id.index()] }
    }

    pub fn raw_out_size(&self, id: FileId) -> u64 {
        self.out_size[id.index()]
    }

    /// Records a result. `out_ext` is `None` when the format did not change.
    pub fn set_result(&mut self, id: FileId, out_size: u64, out_ext: Option<&str>, ssim: Option<f32>) -> bool {
        let i = id.index();
        self.out_size[i] = out_size;
        self.ssim_x10[i] =
            ssim.filter(|s| s.is_finite()).map_or(NO_SSIM, |s| (s.clamp(0.0, 100.0) * 10.0).round() as u16);
        match out_ext {
            None => {
                self.out_ext[i] = 0;
                true
            }
            Some(e) => match self.intern_out_ext(e) {
                Some(eid) => {
                    self.out_ext[i] = eid;
                    true
                }
                None => {
                    self.out_ext[i] = 0;
                    false
                }
            },
        }
    }

    /// Output extension when the format changed (`webp`).
    pub fn out_extension(&self, id: FileId) -> Option<&OsStr> {
        match self.out_ext[id.index()] {
            0 => None,
            e => Some(os(&self.exts[e as usize - 1])),
        }
    }

    pub fn ssim(&self, id: FileId) -> Option<f32> {
        match self.ssim_x10[id.index()] {
            NO_SSIM => None,
            v => Some(v as f32 / 10.0),
        }
    }

    /// Releases growth slack after a large append.
    pub fn shrink_to_fit(&mut self) {
        self.names.shrink_to_fit();
        self.name_off.shrink_to_fit();
        self.dir.shrink_to_fit();
        self.ext.shrink_to_fit();
        self.out_ext.shrink_to_fit();
        self.group.shrink_to_fit();
        self.codec.shrink_to_fit();
        self.flags.shrink_to_fit();
        self.in_size.shrink_to_fit();
        self.out_size.shrink_to_fit();
        self.ssim_x10.shrink_to_fit();
        self.dirs.parent.shrink_to_fit();
        self.dirs.name_off.shrink_to_fit();
        self.dirs.names.shrink_to_fit();
    }

    /// Heap bytes held by the table (allocated capacity, not just length).
    pub fn memory(&self) -> TableMemory {
        let columns = self.name_off.capacity() * 4
            + self.dir.capacity() * 4
            + self.ext.capacity()
            + self.out_ext.capacity()
            + self.group.capacity()
            + self.codec.capacity() * 2
            + self.flags.capacity() * 2
            + self.in_size.capacity() * 8
            + self.out_size.capacity() * 8
            + self.ssim_x10.capacity() * 2;
        let roots: usize = self.roots.keys().map(|k| k.capacity() + 48).sum::<usize>();
        let directories = self.dirs.bytes() + roots;
        let extensions = self.exts.iter().map(|e| e.len() + 16).sum::<usize>() * 2 + self.ext_index.capacity() * 8;
        let names = self.names.capacity();
        TableMemory {
            files: self.len() as u64,
            dirs: self.dir_count() as u64,
            columns,
            names,
            directories,
            extensions,
            total: columns + names + directories + extensions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_with(names: &[&str]) -> (FileTable, Vec<FileId>) {
        let mut t = FileTable::new();
        let root = t.intern_root_dir(Path::new("/data/photos")).unwrap();
        let sub = t.add_subdir(root, OsStr::new("2024")).unwrap();
        let ids = names
            .iter()
            .map(|n| {
                t.push(NewFile { dir: sub, name: OsStr::new(n), size: 100, group: 0, codec: NO_CODEC, flags: 0 })
                    .unwrap()
            })
            .collect();
        (t, ids)
    }

    #[test]
    fn names_round_trip_with_and_without_extensions() {
        let cases =
            ["hero_a.png", "IMG_0001.JPG", "archive.tar.gz", ".bashrc", "file.", "noext", "a.b.c.d", "ünïcødé.svg"];
        let (t, ids) = table_with(&cases);
        for (id, name) in ids.iter().zip(cases) {
            assert_eq!(t.name(*id), OsString::from(name), "{name}");
        }
        assert_eq!(t.extension(ids[0]).unwrap(), "png");
        assert_eq!(t.extension(ids[1]).unwrap(), "JPG");
        assert_eq!(t.extension_lower(ids[1]), "jpg");
        assert_eq!(t.stem(ids[2]), "archive.tar");
        assert_eq!(t.extension(ids[2]).unwrap(), "gz");
        assert!(t.extension(ids[3]).is_none());
        assert_eq!(t.stem(ids[3]), ".bashrc");
        assert!(t.extension(ids[4]).is_none());
        assert_eq!(t.path(ids[0]).unwrap(), Path::new("/data/photos").join("2024").join("hero_a.png"));
    }

    #[test]
    fn extension_table_overflow_keeps_names_inline() {
        let names: Vec<String> = (0..300).map(|i| format!("f{i}.e{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let (t, ids) = table_with(&refs);
        for (id, name) in ids.iter().zip(&names) {
            assert_eq!(t.name(*id).to_string_lossy(), name.as_str());
            assert_eq!(t.extension(*id).unwrap().to_string_lossy(), name.split('.').nth(1).unwrap());
        }
    }

    #[test]
    fn status_and_results() {
        let (mut t, ids) = table_with(&["a.png"]);
        let id = ids[0];
        assert_eq!(t.status(id), FileStatus::Discovered);
        t.set_flag(id, flags::FILE_OVERRIDE, true);
        assert_eq!(t.set_status(id, FileStatus::Done), FileStatus::Discovered);
        assert!(t.has_flag(id, flags::FILE_OVERRIDE), "status writes keep other flags");
        assert!(t.set_result(id, 40, Some("webp"), Some(87.34)));
        assert_eq!(t.out_size(id), 40);
        assert_eq!(t.out_extension(id).unwrap(), "webp");
        assert_eq!(t.ssim(id), Some(87.3));
        t.set_status(id, FileStatus::Optimal);
        assert_eq!(t.out_size(id), 100, "non-done files report their input size");
        for bits in 0..8u16 {
            assert_eq!(FileStatus::from_bits(bits) as u16, bits);
        }
    }

    #[test]
    fn roots_are_interned_by_normalized_key() {
        let mut t = FileTable::new();
        let a = t.intern_root_dir(Path::new("/x/y")).unwrap();
        let b = t.intern_root_dir(Path::new("/x/y/")).unwrap();
        assert_eq!(a, b);
        let mem_id = t
            .push(NewFile {
                dir: NO_DIR,
                name: OsStr::new("clip.png"),
                size: 1,
                group: 0,
                codec: 3,
                flags: flags::IN_MEMORY,
            })
            .unwrap();
        assert!(t.path(mem_id).is_none());
        assert_eq!(t.codec(mem_id), Some(3));
    }
}
