//! One million files: walk throughput and per-file memory (≥ 250,000 files/s warm,
//! ≤ 64 bytes per file in the file table).
//!
//! Ignored by default (it creates a million files the first time). Run with
//! `LIGHTER_BENCH_TREE=<dir> cargo test -p lighter-core --release --test bench_1m -- --ignored --nocapture`;
//! an existing tree at that path is reused.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lighter_core::discovery::{self, DirName, DiscoveryOptions, WalkFile, WalkSink};
use lighter_core::files::{FileTable, NO_CODEC, NewFile};
use lighter_core::session::SessionOptions;

const FILES: usize = 1_000_000;
const EXTS: [&str; 10] = ["jpg", "png", "pdf", "mp4", "txt", "json", "docx", "wav", "svg", "gif"];

/// Exercise the same file-count extremes without a million filesystem writes.
/// Report the compact table and packed progress words separately from process RSS.
#[test]
fn packed_batch_memory_and_last_row() {
    for n in [2, FILES] {
        let mut table = FileTable::new();
        let root = table.intern_root_dir(Path::new("Amalfi")).unwrap();
        let mut last = PathBuf::new();
        let mut last_id = None;
        for album in 0..n.div_ceil(1000) {
            let folder = format!("Album {album:04}");
            let dir = table.add_subdir(root, folder.as_ref()).unwrap();
            for i in album * 1000..n.min((album + 1) * 1000) {
                let name = format!("Coastal collection_{i:07}.{}", EXTS[i % EXTS.len()]);
                let id = table
                    .push(NewFile { dir, name: name.as_ref(), size: 1024, group: 0, codec: NO_CODEC, flags: 0 })
                    .unwrap();
                if i + 1 == n {
                    last = Path::new("Amalfi").join(&folder).join(name);
                    last_id = Some(id);
                }
            }
        }
        table.shrink_to_fit();
        assert_eq!(table.len() as usize, n);
        assert_eq!(table.path(last_id.unwrap()).unwrap(), last);
        let table_bytes = table.memory().total;
        let progress_bytes = n * std::mem::size_of::<lighter_core::cells::Cell>();
        println!("{n} files: table {table_bytes} bytes, packed cells {progress_bytes} bytes");
        if n == FILES {
            assert!(table_bytes + progress_bytes <= 64 * n);
        }
    }
}

fn generate(root: &Path) {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut n = 0;
    'outer: for a in 0..20 {
        for b in 0..50 {
            let dir = root.join(format!("{a:03}")).join(format!("album {b:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            for _ in 0..1000 {
                let len = 6 + (next() % 23) as usize;
                let stem: String = (0..len).map(|_| (b'a' + (next() % 26) as u8) as char).collect();
                let ext = EXTS[(next() % EXTS.len() as u64) as usize];
                std::fs::File::create(dir.join(format!("{stem}_{}.{ext}", n % 1000))).unwrap();
                n += 1;
                if n == FILES {
                    break 'outer;
                }
            }
        }
    }
}

struct TableSink {
    table: FileTable,
}

impl WalkSink for TableSink {
    fn directory(&mut self, dir: DirName<'_>) -> Option<u32> {
        match dir {
            DirName::Root(p) => self.table.intern_root_dir(p).ok(),
            DirName::Child { parent, name } => self.table.add_subdir(parent, name).ok(),
        }
    }
    fn files(&mut self, dir: u32, files: &[WalkFile]) {
        for f in files {
            let _ = self.table.push(NewFile { dir, name: &f.name, size: f.size, group: 0, codec: NO_CODEC, flags: 0 });
        }
    }
    fn explicit_file(&mut self, _path: &Path, _size: u64) {}
}

#[test]
#[ignore = "creates or reuses a 1,000,000-file tree; run with --ignored --nocapture"]
fn one_million_files() {
    let root = std::env::var_os("LIGHTER_BENCH_TREE")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("lighter-bench-tree-1m"));
    if !root.exists() {
        let t = Instant::now();
        generate(&root);
        println!("generated {FILES} files in {:.1?}", t.elapsed());
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 16);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();

    let mut best = Duration::MAX;
    let mut table = FileTable::new();
    for run in 0..3 {
        let mut sink = TableSink { table: FileTable::new() };
        let t = Instant::now();
        let report =
            discovery::walk(&pool, std::slice::from_ref(&root), DiscoveryOptions::default(), Arc::default(), &mut sink);
        let elapsed = t.elapsed();
        assert!(report.errors.is_empty(), "{:?}", report.errors.first());
        println!("walk run {run}: {} files, {} dirs in {elapsed:.1?}", report.files, report.dirs);
        best = best.min(elapsed);
        table = sink.table;
    }
    table.shrink_to_fit();
    let files = table.len() as f64;
    let rate = files / best.as_secs_f64();
    let mem = table.memory();
    // The session keeps one packed cell per file next to the table.
    let per_file = mem.total as f64 / files + 4.0;
    println!(
        "walk: {:.0} files/s (best of 3, {threads} I/O threads); table {:.1} MB = {:.1} B/file (columns {:.1}, names {:.1}, dirs {:.1}) + 4 B cell = {:.1} B/file",
        rate,
        mem.total as f64 / 1e6,
        mem.total as f64 / files,
        mem.columns as f64 / files,
        mem.names as f64 / files,
        mem.directories as f64 / files,
        per_file,
    );
    assert!(table.len() as usize >= FILES, "tree has {} files", table.len());
    assert!(rate >= 250_000.0, "walk too slow: {rate:.0} files/s");
    assert!(per_file <= 64.0, "{per_file:.1} bytes per file");

    // The full session path: walk, table, cells, identification, events (production pool sizes).
    // The tree's files are empty, so identification needs no I/O here; see `identify` below.
    let t = tempfile::tempdir().unwrap();
    let engine = production_engine(t.path());
    let session = engine.create_session(SessionOptions { auto_start: false, ..SessionOptions::default() });
    let start = Instant::now();
    session.add_paths([root.clone()]);
    assert!(session.wait_idle(Duration::from_secs(600)));
    let elapsed = start.elapsed();
    println!(
        "session: {} files listed in {elapsed:.1?} ({:.0} files/s); cells {:.1} MB",
        session.len(),
        session.len() as f64 / elapsed.as_secs_f64(),
        session.cells().memory_bytes() as f64 / 1e6
    );
    assert_eq!(session.len() as usize, table.len() as usize);
    assert_eq!(session.totals().unsupported as usize, table.len() as usize, "empty files: nothing to compress");
    drop(session);

    // Identification proper: open + 4 KiB header read + registry sniff of 20,000 real files.
    let sniff_root = root.with_file_name("tree-sniff-20k");
    if !sniff_root.exists() {
        for d in 0..20 {
            for i in 0..1000 {
                let ext = EXTS[i % EXTS.len()];
                common::write(&sniff_root.join(format!("{d:02}")), &format!("f{i}.{ext}"), &[i as u8; 4096]);
            }
        }
    }
    let session = engine.create_session(SessionOptions { auto_start: false, ..SessionOptions::default() });
    let start = Instant::now();
    session.add_paths([sniff_root.clone()]);
    assert!(session.wait_idle(Duration::from_secs(600)));
    let elapsed = start.elapsed();
    println!(
        "identify: {} files opened and sniffed in {elapsed:.1?} ({:.0} files/s, {} sniff threads)",
        session.len(),
        session.len() as f64 / elapsed.as_secs_f64(),
        (engine.scheduler().sizes().io_threads / 2).max(1)
    );
    assert_eq!(session.len(), 20_000);
}

fn production_engine(root: &Path) -> lighter_core::session::Engine {
    lighter_core::session::Engine::new(lighter_core::session::EngineOptions {
        paths: Some(lighter_core::paths::Paths::rooted(root.join("lighter-home"))),
        load_plugins: false,
        global: Some(lighter_core::config::GlobalDefaults::new()),
        ..Default::default()
    })
    .expect("engine starts")
}
