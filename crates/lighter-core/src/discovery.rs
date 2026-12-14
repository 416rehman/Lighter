//! Finding files to compress.
//!
//! Directories are read in parallel on the I/O pool, but files are delivered in a stable order:
//! depth-first, each directory's files in natural order (`img2` before `img10`) before its
//! subdirectories. Workers read ahead of the consumer, so delivery rarely waits.
//!
//! The walk uses `std::fs::read_dir` directly: on Windows each entry's size and attributes come
//! from the directory enumeration itself, so no per-file `stat` is needed (a generic walker that
//! stats every file measured ~100x slower here). Long paths work because std switches to `\\?\`
//! paths when needed.
//!
//! Inside walked directories Lighter skips: hidden and system entries (unless asked), symbolic
//! links and junctions (unless following links), its own outputs (`*.lighter.*` / `*.min.*`) and temp files
//! (`.lighter.<uuid>.tmp`, deleted when older than a day), cloud placeholders that would download
//! on read, and devices/pipes. Paths given explicitly are always included.

use std::cmp::Ordering as CmpOrdering;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use lighter_plugin_sdk::SNIFF_LEN;
use lighter_registry::Registry;

use crate::output;
use crate::paths;

/// Temp files older than this are left over from a crash and are removed when seen.
pub const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 3600);
/// Walk errors kept with their paths (the rest are only counted).
pub const MAX_REPORTED_ERRORS: usize = 1000;

/// How to walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscoveryOptions {
    /// Include dot-files and entries marked hidden or system.
    pub include_hidden: bool,
    /// Follow symbolic links and junctions inside walked directories (loops are detected).
    pub follow_links: bool,
}

/// Entries passed over, by reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Skipped {
    pub hidden: u64,
    /// Lighter's own outputs (`*.lighter.*` / `*.min.*`).
    pub outputs: u64,
    /// Lighter's `.lighter.<uuid>.tmp` files.
    pub temp: u64,
    pub links: u64,
    /// Cloud files not stored locally (reading them would start a download).
    pub placeholders: u64,
    /// Devices, pipes, sockets.
    pub special: u64,
    /// Directories reached a second time through a link.
    pub duplicates: u64,
    /// Links that point back into their own ancestry.
    pub loops: u64,
}

impl Skipped {
    pub fn total(&self) -> u64 {
        self.hidden
            + self.outputs
            + self.temp
            + self.links
            + self.placeholders
            + self.special
            + self.duplicates
            + self.loops
    }
}

/// A path that could not be read. Walking continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkError {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Outcome of one walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    pub files: u64,
    pub bytes: u64,
    pub dirs: u64,
    pub skipped: Skipped,
    /// First [`MAX_REPORTED_ERRORS`] errors.
    pub errors: Vec<WalkError>,
    pub errors_total: u64,
    pub elapsed: Duration,
    pub cancelled: bool,
}

/// A file found in a walked directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFile {
    pub name: OsString,
    pub size: u64,
}

/// A directory announced to the sink.
#[derive(Debug, Clone, Copy)]
pub enum DirName<'a> {
    /// A walk root, absolute.
    Root(&'a Path),
    /// A subdirectory of the directory the sink called `parent`.
    Child { parent: u32, name: &'a OsStr },
}

/// Receives the walk in order. Called on the walking thread only.
pub trait WalkSink {
    /// Returns the sink's id for the directory (passed back as `parent` and to `files`), or
    /// `None` to skip it and everything below it.
    fn directory(&mut self, dir: DirName<'_>) -> Option<u32>;
    /// One directory's files, naturally sorted.
    fn files(&mut self, dir: u32, files: &[WalkFile]);
    /// A file given explicitly (not found by walking).
    fn explicit_file(&mut self, path: &Path, size: u64);
}

/// Natural order: digit runs compare by value, letters case-insensitively, then raw bytes.
pub fn natural_cmp(a: &[u8], b: &[u8]) -> CmpOrdering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (ca, cb) = (a[i], b[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let (da, db) = (trim_zeros(&a[si..i]), trim_zeros(&b[sj..j]));
            match da.len().cmp(&db.len()).then_with(|| da.cmp(db)) {
                CmpOrdering::Equal => continue,
                other => return other,
            }
        }
        match ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase()) {
            CmpOrdering::Equal => {
                i += 1;
                j += 1;
            }
            other => return other,
        }
    }
    (a.len() - i).cmp(&(b.len() - j)).then_with(|| a.cmp(b))
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let n = d.iter().take_while(|&&c| c == b'0').count();
    &d[n.min(d.len().saturating_sub(1))..]
}

/// Reads the first ≤ 4 KiB of a file for sniffing.
pub fn read_header(path: &Path, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    fs::File::open(path)?.take(SNIFF_LEN as u64).read_to_end(buf)?;
    Ok(())
}

/// The codec for a file on disk, by header (falls back to nothing: unsupported).
pub fn sniff_path(registry: &Registry, path: &Path, buf: &mut Vec<u8>) -> io::Result<Option<u16>> {
    read_header(path, buf)?;
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    Ok(registry.sniff(buf, &name).map(|c| c.index))
}

#[derive(Default)]
struct Counters {
    files: AtomicU64,
    bytes: AtomicU64,
    dirs: AtomicU64,
    hidden: AtomicU64,
    outputs: AtomicU64,
    temp: AtomicU64,
    links: AtomicU64,
    placeholders: AtomicU64,
    special: AtomicU64,
    duplicates: AtomicU64,
    loops: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// Identity of a directory (volume + file index / dev + inode), for loop detection.
type DirId = (u64, u64);

struct Chain {
    id: DirId,
    parent: Option<Arc<Chain>>,
}

impl Chain {
    fn contains(chain: &Option<Arc<Chain>>, id: DirId) -> bool {
        let mut cur = chain.as_deref();
        while let Some(c) = cur {
            if c.id == id {
                return true;
            }
            cur = c.parent.as_deref();
        }
        false
    }
}

#[cfg(windows)]
fn dir_identity(path: &Path) -> Option<DirId> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };
    let f = fs::OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path).ok()?;
    // SAFETY: zeroed is a valid BY_HANDLE_FILE_INFORMATION (plain integers).
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the duration of the call and `info` is writable.
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) };
    (ok != 0)
        .then_some((info.dwVolumeSerialNumber as u64, (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64))
}

#[cfg(unix)]
fn dir_identity(path: &Path) -> Option<DirId> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

enum Kind {
    File(u64),
    Dir { via_link: bool },
    Skip,
}

struct Shared {
    opts: DiscoveryOptions,
    output_pattern: String,
    counters: Counters,
    errors: Mutex<(Vec<WalkError>, u64)>,
    cancel: Arc<AtomicBool>,
    visited_links: Mutex<HashSet<DirId>>,
    /// Canonical walk roots: a link into one of them is walked through its real path instead.
    canonical_roots: Mutex<Vec<PathBuf>>,
}

impl Shared {
    fn error(&self, path: &Path, e: &io::Error) {
        let mut g = self.errors.lock().unwrap_or_else(|p| p.into_inner());
        g.1 += 1;
        if g.0.len() < MAX_REPORTED_ERRORS {
            g.0.push(WalkError { path: paths::display_path(path), message: describe_io(e) });
        }
    }

    fn classify(&self, entry: &fs::DirEntry, name: &[u8]) -> Kind {
        let Ok(ft) = entry.file_type() else {
            self.error(&entry.path(), &io::Error::other("cannot read entry type"));
            return Kind::Skip;
        };
        if !self.opts.include_hidden && name.first() == Some(&b'.') {
            if ft.is_file() && output::is_temp_name(name) {
                self.temp_file(entry);
            } else {
                bump(&self.counters.hidden);
            }
            return Kind::Skip;
        }
        if ft.is_symlink() {
            if !self.opts.follow_links {
                bump(&self.counters.links);
                return Kind::Skip;
            }
            return match fs::metadata(entry.path()) {
                Ok(m) if m.is_dir() => Kind::Dir { via_link: true },
                Ok(m) if m.is_file() => self.file_kind(name, &m),
                Ok(_) => {
                    bump(&self.counters.special);
                    Kind::Skip
                }
                Err(e) => {
                    self.error(&entry.path(), &e);
                    Kind::Skip
                }
            };
        }
        if ft.is_dir() {
            #[cfg(windows)]
            if !self.opts.include_hidden
                && let Ok(m) = entry.metadata()
                && attrs_hidden(&m)
            {
                bump(&self.counters.hidden);
                return Kind::Skip;
            }
            return Kind::Dir { via_link: false };
        }
        if !ft.is_file() {
            bump(&self.counters.special);
            return Kind::Skip;
        }
        match entry.metadata() {
            Ok(m) => {
                if output::is_temp_name(name) {
                    self.temp_file(entry);
                    return Kind::Skip;
                }
                self.file_kind(name, &m)
            }
            Err(e) => {
                self.error(&entry.path(), &e);
                Kind::Skip
            }
        }
    }

    fn file_kind(&self, name: &[u8], m: &fs::Metadata) -> Kind {
        #[cfg(windows)]
        {
            if !self.opts.include_hidden && attrs_hidden(m) {
                bump(&self.counters.hidden);
                return Kind::Skip;
            }
            if attrs_placeholder(m) {
                bump(&self.counters.placeholders);
                return Kind::Skip;
            }
        }
        if output::is_output_name_with_pattern(name, &self.output_pattern) {
            bump(&self.counters.outputs);
            return Kind::Skip;
        }
        Kind::File(m.len())
    }

    /// A linked directory that is also reachable without the link (inside a walk root) or was
    /// already reached through another link.
    fn reached_elsewhere(&self, link: &Path, id: DirId) -> bool {
        if let Ok(target) = fs::canonicalize(link)
            && self.canonical_roots.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|r| target.starts_with(r))
        {
            return true;
        }
        !self.visited_links.lock().unwrap_or_else(|p| p.into_inner()).insert(id)
    }

    fn temp_file(&self, entry: &fs::DirEntry) {
        bump(&self.counters.temp);
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > STALE_TEMP_AGE);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(windows)]
fn attrs_hidden(m: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    m.file_attributes() & (HIDDEN | SYSTEM) != 0
}

#[cfg(windows)]
fn attrs_placeholder(m: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    m.file_attributes() & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

fn describe_io(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::PermissionDenied => "permission denied".into(),
        io::ErrorKind::NotFound => "no longer exists".into(),
        _ => e.to_string(),
    }
}

struct Listing {
    files: Vec<WalkFile>,
    dirs: Vec<(OsString, Arc<Node>)>,
}

#[derive(Default)]
struct Node {
    slot: Mutex<Option<Listing>>,
    ready: Condvar,
}

impl Node {
    fn put(&self, listing: Listing) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(listing);
        self.ready.notify_one();
    }

    fn take(&self, cancel: &AtomicBool) -> Option<Listing> {
        let mut g = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(l) = g.take() {
                return Some(l);
            }
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            g = self.ready.wait_timeout(g, Duration::from_millis(50)).unwrap_or_else(|p| p.into_inner()).0;
        }
    }
}

fn read_node(shared: &Arc<Shared>, path: &Path, chain: Option<Arc<Chain>>, node: &Arc<Node>) {
    let empty = || Listing { files: Vec::new(), dirs: Vec::new() };
    if shared.cancel.load(Ordering::Relaxed) {
        node.put(empty());
        return;
    }
    let iter = match fs::read_dir(path) {
        Ok(it) => it,
        Err(e) => {
            shared.error(path, &e);
            node.put(empty());
            return;
        }
    };
    bump(&shared.counters.dirs);
    let mut files = Vec::new();
    let mut dirs: Vec<(OsString, bool)> = Vec::new();
    for entry in iter {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                shared.error(path, &e);
                continue;
            }
        };
        let name = entry.file_name();
        match shared.classify(&entry, name.as_encoded_bytes()) {
            Kind::File(size) => files.push(WalkFile { name, size }),
            Kind::Dir { via_link } => dirs.push((name, via_link)),
            Kind::Skip => {}
        }
    }
    files.sort_unstable_by(|a, b| natural_cmp(a.name.as_encoded_bytes(), b.name.as_encoded_bytes()));
    dirs.sort_unstable_by(|a, b| natural_cmp(a.0.as_encoded_bytes(), b.0.as_encoded_bytes()));
    shared.counters.files.fetch_add(files.len() as u64, Ordering::Relaxed);
    shared.counters.bytes.fetch_add(files.iter().map(|f| f.size).sum(), Ordering::Relaxed);

    let mut children = Vec::with_capacity(dirs.len());
    for (name, via_link) in dirs {
        let child_path = path.join(&name);
        let child_chain = if shared.opts.follow_links {
            match dir_identity(&child_path) {
                Some(id) if Chain::contains(&chain, id) => {
                    bump(&shared.counters.loops);
                    continue;
                }
                Some(id) => {
                    if via_link && shared.reached_elsewhere(&child_path, id) {
                        bump(&shared.counters.duplicates);
                        continue;
                    }
                    Some(Arc::new(Chain { id, parent: chain.clone() }))
                }
                None => chain.clone(),
            }
        } else {
            None
        };
        let child = Arc::new(Node::default());
        children.push((name, Arc::clone(&child)));
        let shared = Arc::clone(shared);
        // Called on an I/O pool thread, so this queues onto the same pool.
        rayon::spawn(move || read_node(&shared, &child_path, child_chain, &child));
    }
    node.put(Listing { files, dirs: children });
}

/// Walks `roots` (files and directories) on `pool`, delivering to `sink` in order on the calling
/// thread. `cancel` stops the walk early.
pub fn walk(
    pool: &rayon::ThreadPool,
    roots: &[PathBuf],
    opts: DiscoveryOptions,
    cancel: Arc<AtomicBool>,
    sink: &mut dyn WalkSink,
) -> DiscoveryReport {
    walk_with_pattern(pool, roots, opts, output::DEFAULT_SUFFIX, cancel, sink)
}

/// Like [`walk`], ignoring files matching `output_pattern` in walked directories.
pub fn walk_with_pattern(
    pool: &rayon::ThreadPool,
    roots: &[PathBuf],
    opts: DiscoveryOptions,
    output_pattern: &str,
    cancel: Arc<AtomicBool>,
    sink: &mut dyn WalkSink,
) -> DiscoveryReport {
    let start = Instant::now();
    let shared = Arc::new(Shared {
        opts,
        output_pattern: output_pattern.to_owned(),
        counters: Counters::default(),
        errors: Mutex::new((Vec::new(), 0)),
        cancel: Arc::clone(&cancel),
        visited_links: Mutex::new(HashSet::new()),
        canonical_roots: Mutex::new(Vec::new()),
    });
    let mut explicit_files = 0u64;
    let mut explicit_bytes = 0u64;
    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let abs = match paths::absolute(root) {
            Ok(p) => p,
            Err(e) => {
                shared.error(root, &e);
                continue;
            }
        };
        let meta = match fs::metadata(&abs) {
            Ok(m) => m,
            Err(e) => {
                shared.error(&abs, &e);
                continue;
            }
        };
        if meta.is_file() {
            #[cfg(windows)]
            if attrs_placeholder(&meta) {
                bump(&shared.counters.placeholders);
                continue;
            }
            explicit_files += 1;
            explicit_bytes += meta.len();
            sink.explicit_file(&abs, meta.len());
            continue;
        }
        if !meta.is_dir() {
            bump(&shared.counters.special);
            continue;
        }
        let chain = if opts.follow_links {
            if let Ok(c) = fs::canonicalize(&abs) {
                shared.canonical_roots.lock().unwrap_or_else(|p| p.into_inner()).push(c);
            }
            dir_identity(&abs).map(|id| Arc::new(Chain { id, parent: None }))
        } else {
            None
        };
        let Some(root_id) = sink.directory(DirName::Root(&abs)) else { continue };
        let root_node = Arc::new(Node::default());
        {
            let shared = Arc::clone(&shared);
            let node = Arc::clone(&root_node);
            let path = abs.clone();
            pool.spawn(move || read_node(&shared, &path, chain, &node));
        }
        // Depth-first over an explicit stack, so deep trees cannot overflow the thread stack.
        let mut stack: Vec<(u32, Option<OsString>, Arc<Node>)> = vec![(root_id, None, root_node)];
        while let Some((parent, name, node)) = stack.pop() {
            let dir_id = match &name {
                Some(name) => match sink.directory(DirName::Child { parent, name }) {
                    Some(id) => id,
                    None => continue,
                },
                None => parent,
            };
            let Some(listing) = node.take(&cancel) else { break };
            if !listing.files.is_empty() {
                sink.files(dir_id, &listing.files);
            }
            stack.extend(listing.dirs.into_iter().rev().map(|(name, child)| (dir_id, Some(name), child)));
        }
    }
    let c = &shared.counters;
    let (errors, errors_total) = std::mem::take(&mut *shared.errors.lock().unwrap_or_else(|p| p.into_inner()));
    DiscoveryReport {
        files: c.files.load(Ordering::Relaxed) + explicit_files,
        bytes: c.bytes.load(Ordering::Relaxed) + explicit_bytes,
        dirs: c.dirs.load(Ordering::Relaxed),
        skipped: Skipped {
            hidden: c.hidden.load(Ordering::Relaxed),
            outputs: c.outputs.load(Ordering::Relaxed),
            temp: c.temp.load(Ordering::Relaxed),
            links: c.links.load(Ordering::Relaxed),
            placeholders: c.placeholders.load(Ordering::Relaxed),
            special: c.special.load(Ordering::Relaxed),
            duplicates: c.duplicates.load(Ordering::Relaxed),
            loops: c.loops.load(Ordering::Relaxed),
        },
        errors,
        errors_total,
        elapsed: start.elapsed(),
        cancelled: cancel.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec![
            "img10.png",
            "IMG2.png",
            "img2.png",
            "img1.png",
            "a",
            "img02.png",
            "b1",
            "B01",
            "img",
            "Zeta",
            "alpha",
        ];
        v.sort_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
        assert_eq!(
            v,
            ["a", "alpha", "B01", "b1", "img", "img1.png", "IMG2.png", "img02.png", "img2.png", "img10.png", "Zeta"]
        );
        assert_eq!(natural_cmp(b"x99999999999999999999999", b"x100000000000000000000000"), CmpOrdering::Less);
        assert_eq!(natural_cmp(b"", b""), CmpOrdering::Equal);
        assert_eq!(natural_cmp(b"0", b"00"), CmpOrdering::Less);
    }

    #[derive(Default)]
    struct Collect {
        dirs: Vec<PathBuf>,
        files: Vec<PathBuf>,
    }

    impl WalkSink for Collect {
        fn directory(&mut self, dir: DirName<'_>) -> Option<u32> {
            let path = match dir {
                DirName::Root(p) => p.to_path_buf(),
                DirName::Child { parent, name } => self.dirs[parent as usize].join(name),
            };
            self.dirs.push(path);
            Some(self.dirs.len() as u32 - 1)
        }
        fn files(&mut self, dir: u32, files: &[WalkFile]) {
            let d = self.dirs[dir as usize].clone();
            self.files.extend(files.iter().map(|f| d.join(&f.name)));
        }
        fn explicit_file(&mut self, path: &Path, _size: u64) {
            self.files.push(path.to_path_buf());
        }
    }

    fn pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap()
    }

    #[test]
    fn order_and_skip_rules() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        for d in ["a", "a/sub10", "a/sub2", "b", ".git"] {
            fs::create_dir_all(r.join(d)).unwrap();
        }
        for f in [
            "a/x10.png",
            "a/x2.png",
            "a/sub10/z.jpg",
            "a/sub2/y.jpg",
            "b/doc.pdf",
            "b/doc.lighter.pdf",
            "b/doc.lighter (2).pdf",
            "b/doc.min.pdf",
            ".git/config",
            ".hidden.png",
            "top.txt",
            ".lighter.0f8fad5b-d9cb-469f-a165-70867728950e.tmp",
        ] {
            fs::write(r.join(f), f.as_bytes()).unwrap();
        }
        let mut sink = Collect::default();
        let explicit = r.join("b/doc.lighter.pdf");
        let report =
            walk(&pool(), &[r.to_path_buf(), explicit.clone()], DiscoveryOptions::default(), Arc::default(), &mut sink);
        let rel: Vec<String> = sink
            .files
            .iter()
            .map(|p| p.strip_prefix(paths::absolute(r).unwrap()).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        assert_eq!(
            rel,
            ["top.txt", "a/x2.png", "a/x10.png", "a/sub2/y.jpg", "a/sub10/z.jpg", "b/doc.pdf", "b/doc.lighter.pdf"]
        );
        assert_eq!(report.files, 7);
        assert_eq!(report.skipped.outputs, 3);
        assert_eq!(report.skipped.hidden, 2, ".git and .hidden.png");
        assert_eq!(report.skipped.temp, 1);
        assert!(r.join(".lighter.0f8fad5b-d9cb-469f-a165-70867728950e.tmp").exists(), "fresh temp files are kept");
        assert!(report.errors.is_empty());

        let mut sink = Collect::default();
        let opts = DiscoveryOptions { include_hidden: true, follow_links: false };
        let report = walk(&pool(), &[r.to_path_buf()], opts, Arc::default(), &mut sink);
        assert_eq!(report.files, 8, "hidden files and .git/config included; temp still skipped");
    }

    #[test]
    fn missing_roots_are_reported_not_fatal() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("f.bin"), b"x").unwrap();
        let mut sink = Collect::default();
        let report = walk(
            &pool(),
            &[t.path().join("missing"), t.path().to_path_buf()],
            DiscoveryOptions::default(),
            Arc::default(),
            &mut sink,
        );
        assert_eq!(report.errors_total, 1);
        assert_eq!(report.errors[0].message, "no longer exists");
        assert_eq!(sink.files.len(), 1);
    }

    #[test]
    fn cancellation_stops_delivery() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..50 {
            let d = t.path().join(format!("d{i}"));
            fs::create_dir(&d).unwrap();
            fs::write(d.join("f"), b"x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(true));
        let mut sink = Collect::default();
        let report = walk(&pool(), &[t.path().to_path_buf()], DiscoveryOptions::default(), cancel, &mut sink);
        assert!(report.cancelled);
        assert!(sink.files.len() < 50);
    }
}
