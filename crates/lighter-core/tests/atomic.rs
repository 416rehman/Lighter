//! Crash safety: a process killed mid-write never damages the original, and leftovers are
//! recognised and cleaned up.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lighter_core::discovery::{self, DirName, DiscoveryOptions, WalkFile, WalkSink};
use lighter_core::output::{self, TempFile};
use lighter_core::paths::Paths;
use lighter_core::trash::Trash;
use lighter_core::undo::{self, CommitEntry, CommitMode, Journal};

const CHILD_ENV: &str = "LIGHTER_TEST_CRASH_DIR";

struct Count(u64);

impl WalkSink for Count {
    fn directory(&mut self, _dir: DirName<'_>) -> Option<u32> {
        Some(0)
    }
    fn files(&mut self, _dir: u32, files: &[WalkFile]) {
        self.0 += files.len() as u64;
    }
    fn explicit_file(&mut self, _path: &std::path::Path, _size: u64) {
        self.0 += 1;
    }
}

#[test]
fn killed_mid_write_leaves_original_intact() {
    if let Ok(dir) = std::env::var(CHILD_ENV) {
        // Child: start replacing the file, then die before the rename.
        let mut temp = TempFile::create_in(&PathBuf::from(dir)).unwrap();
        temp.write_all(&vec![0xAB; 4 << 20]).unwrap();
        std::process::abort();
    }
    let t = tempfile::tempdir().unwrap();
    let target = write(t.path(), "report.ltst", &sample(b"LTST", 3, 50));
    let before = file_digest(&target);
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["killed_mid_write_leaves_original_intact", "--exact", "--test-threads=1", "--nocapture"])
        .env(CHILD_ENV, t.path())
        .status()
        .unwrap();
    assert!(!status.success(), "child aborted");
    assert_eq!(file_digest(&target), before, "original untouched");
    let leftovers: Vec<String> = names(t.path()).into_iter().filter(|n| output::is_temp_name(n.as_bytes())).collect();
    assert_eq!(leftovers.len(), 1, "{:?}", names(t.path()));

    // Discovery never offers the leftover as a file, keeps it while fresh, removes it when stale.
    let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
    let opts = DiscoveryOptions { include_hidden: true, follow_links: false };
    let mut c = Count(0);
    let report = discovery::walk(&pool, &[t.path().to_path_buf()], opts, Arc::default(), &mut c);
    assert_eq!((c.0, report.skipped.temp), (1, 1));
    let leftover = t.path().join(&leftovers[0]);
    let old = std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600);
    std::fs::File::options().write(true).open(&leftover).unwrap().set_modified(old).unwrap();
    let mut c = Count(0);
    discovery::walk(&pool, &[t.path().to_path_buf()], opts, Arc::default(), &mut c);
    assert!(!leftover.exists());
    assert_eq!(names(t.path()), ["report.ltst"]);
}

#[test]
fn crash_between_trash_and_rename_is_undoable() {
    // Overwrite journals the original's trash record before renaming the output into place.
    // If the process dies in between, undo must still bring the original back.
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("w");
    let original = write(&work, format!("photo-{}.ltst", uuid::Uuid::new_v4()).as_str(), &sample(b"LTST", 8, 30));
    let digest = file_digest(&original);
    let size = std::fs::metadata(&original).unwrap().len();
    let paths = Paths::rooted(t.path().join("home"));
    let trash = Trash::new();
    {
        let journal = Journal::create(&paths, "crashed").unwrap();
        let record = trash.delete(&original).unwrap();
        journal
            .commit(
                0,
                &CommitEntry {
                    mode: CommitMode::Overwrite,
                    original: original.clone(),
                    output: original.clone(),
                    original_size: size,
                    output_size: 10,
                    original_trash: Some(record),
                },
            )
            .unwrap();
        // The process "dies" here: no output was ever renamed into place.
    }
    assert!(!original.exists());
    let report = undo::undo_journal(&paths, &trash, "crashed", false).unwrap();
    assert_eq!((report.files, report.originals, report.outputs), (1, 1, 0), "{report:?}");
    assert_eq!(file_digest(&original), digest);
}

#[test]
fn concurrent_publishers_never_overwrite_each_other() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().to_path_buf();
    let outputs: Vec<PathBuf> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..16u8)
            .map(|i| {
                let dir = dir.clone();
                s.spawn(move || {
                    let mut temp = TempFile::create_in(&dir).unwrap();
                    temp.write_all(&[i; 100]).unwrap();
                    temp.finish().unwrap();
                    output::publish_noclobber(
                        temp,
                        &dir,
                        std::ffi::OsStr::new("same"),
                        Some(std::ffi::OsStr::new("bin")),
                        lighter_plugin_sdk::common::OutputMode::Beside,
                        &|_| false,
                    )
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut contents: Vec<u8> = outputs.iter().map(|p| std::fs::read(p).unwrap()[0]).collect();
    contents.sort();
    assert_eq!(contents, (0..16).collect::<Vec<u8>>(), "every writer kept its own file");
    assert_eq!(names(&dir).len(), 16);
}
