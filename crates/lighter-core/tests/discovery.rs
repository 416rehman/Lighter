//! Discovery on hostile trees: link loops, paths beyond 260 characters, unreadable folders.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lighter_core::discovery::{self, DirName, DiscoveryOptions, WalkFile, WalkSink};
use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::SessionOptions;

#[derive(Default)]
struct Paths {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl WalkSink for Paths {
    fn directory(&mut self, dir: DirName<'_>) -> Option<u32> {
        let p = match dir {
            DirName::Root(p) => p.to_path_buf(),
            DirName::Child { parent, name } => self.dirs[parent as usize].join(name),
        };
        self.dirs.push(p);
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

/// A directory link: a symlink when allowed, else (Windows without Developer Mode) a junction.
fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        // mklink needs backslashes.
        let native = |p: &Path| PathBuf::from(p.to_string_lossy().replace('/', "\\"));
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(native(link))
            .arg(native(target))
            .output()
            .is_ok_and(|o| o.status.success())
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

#[test]
fn link_loops_are_detected_and_links_skipped_by_default() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("tree");
    write(&root, "a/one.ltst", b"LTST1");
    write(&root, "a/b/two.ltst", b"LTST2");
    write(&root, "elsewhere/three.ltst", b"LTST3");
    assert!(link_dir(&root.join("a"), &root.join("a/b/back_to_a")), "cannot create a directory link");
    assert!(link_dir(&root, &root.join("a/b/to_root")));
    assert!(link_dir(&root.join("elsewhere"), &root.join("a/alias")));

    let mut sink = Paths::default();
    let report =
        discovery::walk(&pool(), std::slice::from_ref(&root), DiscoveryOptions::default(), Arc::default(), &mut sink);
    assert_eq!(sink.files.len(), 3);
    assert_eq!(report.skipped.links, 3);
    assert_eq!(report.skipped.loops, 0);

    let follow = DiscoveryOptions { follow_links: true, include_hidden: false };
    let mut sink = Paths::default();
    let report = discovery::walk(&pool(), std::slice::from_ref(&root), follow, Arc::default(), &mut sink);
    assert_eq!(report.skipped.loops, 2, "{report:?}");
    assert_eq!(report.skipped.duplicates, 1, "`a/alias` leads into the tree, which is walked anyway");
    assert_eq!(sink.files.len(), 3, "{:?}", sink.files);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn long_paths_are_walked_and_written() {
    let t = tempfile::tempdir().unwrap();
    let mut deep = t.path().join("long");
    for i in 0..7 {
        deep.push(format!("{i:02}_{}", "segment".repeat(6)));
    }
    let deep_file = deep.join(format!("{}.ltst", "n".repeat(60)));
    assert!(deep_file.as_os_str().len() > 300, "{}", deep_file.as_os_str().len());
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(&deep_file, sample(b"LTST", 5, 20)).unwrap();

    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    s.add_paths([t.path().join("long")]);
    assert!(s.wait_idle(Duration::from_secs(60)));
    let info = s.file(FileId(0)).unwrap();
    assert_eq!(info.status, FileStatus::Done, "{:?}", info.error);
    let out = info.output.unwrap();
    assert!(out.as_os_str().len() > 300);
    assert!(!out.to_string_lossy().starts_with(r"\\?\"), "paths are reported without the verbatim prefix");
    assert_eq!(rle_decode(&std::fs::read(&out).unwrap()), sample(b"LTST", 5, 20));
}

#[cfg(windows)]
#[test]
fn unreadable_folders_are_reported_and_skipped() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("r");
    write(&root, "ok/a.ltst", b"LTST");
    write(&root, "locked/b.ltst", b"LTST");
    let locked = root.join("locked");
    let deny = |on: bool| {
        let mut cmd = std::process::Command::new("icacls");
        cmd.arg(&locked);
        if on {
            cmd.args(["/deny", "*S-1-1-0:(RD)"]);
        } else {
            cmd.args(["/remove:d", "*S-1-1-0"]);
        }
        assert!(cmd.output().unwrap().status.success(), "icacls failed");
    };
    deny(true);
    if std::fs::read_dir(&locked).is_ok() {
        // Elevated tokens on Windows Server runners can bypass deny ACEs.
        deny(false);
        eprintln!("skipping unreadable_folders_are_reported_and_skipped: current token can read denied directory");
        return;
    }
    let mut sink = Paths::default();
    let report =
        discovery::walk(&pool(), std::slice::from_ref(&root), DiscoveryOptions::default(), Arc::default(), &mut sink);
    deny(false);
    assert_eq!(sink.files.len(), 1, "{:?}", sink.files);
    assert_eq!(report.errors_total, 1);
    assert_eq!(report.errors[0].message, "permission denied");
    assert!(report.errors[0].path.ends_with("locked"));
}

#[cfg(windows)]
#[test]
fn hidden_and_system_attributes_are_respected() {
    use std::os::windows::fs::MetadataExt;
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("h");
    let f = write(&root, "visible-but-hidden.ltst", b"LTST");
    write(&root, "plain.ltst", b"LTST");
    let status = std::process::Command::new("attrib").arg("+H").arg(&f).output().unwrap().status;
    assert!(status.success());
    assert!(std::fs::metadata(&f).unwrap().file_attributes() & 2 != 0);
    let mut sink = Paths::default();
    let report =
        discovery::walk(&pool(), std::slice::from_ref(&root), DiscoveryOptions::default(), Arc::default(), &mut sink);
    assert_eq!(sink.files.len(), 1);
    assert_eq!(report.skipped.hidden, 1);
    let mut sink = Paths::default();
    discovery::walk(&pool(), &[root, f.clone()], DiscoveryOptions::default(), Arc::default(), &mut sink);
    assert!(sink.files.contains(&f), "named explicitly, so included");
}

#[test]
fn stale_temp_files_are_cleaned() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("tmp");
    let stale = write(&root, ".lighter.0f8fad5b-d9cb-469f-a165-70867728950e.tmp", b"partial");
    let fresh = write(&root, ".lighter.1f8fad5b-d9cb-469f-a165-70867728950e.tmp", b"partial");
    let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    std::fs::File::options().write(true).open(&stale).unwrap().set_modified(old).unwrap();
    let mut sink = Paths::default();
    let report = discovery::walk(
        &pool(),
        &[root],
        DiscoveryOptions { include_hidden: true, follow_links: false },
        Arc::default(),
        &mut sink,
    );
    assert_eq!(report.skipped.temp, 2);
    assert!(sink.files.is_empty());
    assert!(!stale.exists() && fresh.exists());
}
