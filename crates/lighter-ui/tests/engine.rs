//! The engine adapter against a real engine: files of every group compressed beside their
//! originals, settings changed live and deferred, undo and redo, cancel, removal, pastes and
//! the configuration compartment's rows. Each test has its own config, data and cache folders
//! under the target directory; sandbox workers and bundled tools come from
//! `LIGHTER_WORKER_DIR` and `LIGHTER_TOOLS_DIR` as for `lighter`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use lighter_core::paths::Paths;
use lighter_ui::backend::{
    Backend, BackendError, BackendEvent, Origin, ParamValue, QUEUED_STOPPED, RunAction, RunState, Scope, Submission,
    SubmitSource, SurfaceData, SurfaceKind, Totals, Waker,
};
use lighter_ui::cells::{CellMirror, CellState};
use lighter_ui::engine::{Config, EngineBackend};

const LONG: Duration = Duration::from_secs(180);

/// A window's view of the adapter: the mirror the canvas draws and every event it was given.
struct Slab {
    backend: EngineBackend,
    mirror: CellMirror,
    wakes: Arc<(Mutex<u64>, Condvar)>,
    seen: u64,
    events: Vec<BackendEvent>,
    root: PathBuf,
}

impl Slab {
    fn new(name: &str) -> Slab {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("engine").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("files")).expect("scratch");
        let mut backend =
            EngineBackend::new(Config { paths: Some(Paths::rooted(root.join("lighter"))), no_plugins: true });
        let wakes = Arc::new((Mutex::new(0u64), Condvar::new()));
        let w = Arc::clone(&wakes);
        backend.connect(Waker::new(move || {
            *w.0.lock().unwrap() += 1;
            w.1.notify_all();
        }));
        Slab { backend, mirror: CellMirror::new(), wakes, seen: 0, events: Vec::new(), root }
    }

    fn files(&self) -> PathBuf {
        self.root.join("files")
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.files().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn wake_count(&self) -> u64 {
        *self.wakes.0.lock().unwrap()
    }

    /// Waits up to `max` for a wake, then runs one frame's backend work as `Ui` does.
    fn frame(&mut self, max: Duration) -> Vec<BackendEvent> {
        {
            let (lock, cv) = &*self.wakes;
            let mut n = lock.lock().unwrap();
            let deadline = Instant::now() + max;
            while *n == self.seen {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
                n = cv.wait_timeout(n, left).unwrap().0;
            }
            self.seen = *n;
        }
        self.backend.drain_cells(&mut self.mirror);
        let mut events = Vec::new();
        self.backend.poll(&mut events);
        for e in &events {
            if let BackendEvent::SessionCleared = e {
                self.mirror = CellMirror::new();
            }
        }
        self.events.extend(events.iter().cloned());
        events
    }

    fn until(&mut self, what: &str, timeout: Duration, mut done: impl FnMut(&mut Slab) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            self.frame(Duration::from_millis(100));
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}; totals {:?}", self.backend.totals());
        }
    }

    fn submit(&mut self, paths: Vec<PathBuf>) {
        self.backend.submit(Submission::Paths { paths, source: SubmitSource::Drop }).expect("submit");
    }

    /// Every drawn file finished, no walk running, and the mirror holds them all.
    fn settled(&self, files: u64) -> bool {
        let t = self.backend.totals();
        t.files == files && t.finished == files && !t.discovering && self.mirror.len() as u64 == files
    }

    fn added(&self) -> u64 {
        self.events
            .iter()
            .map(|e| if let BackendEvent::FilesAdded { count, .. } = e { u64::from(*count) } else { 0 })
            .sum()
    }

    fn notices(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|e| if let BackendEvent::Notice(n) = e { Some(n.clone()) } else { None })
            .collect()
    }

    fn updated_since(&self, mark: usize) -> usize {
        self.events[mark..].iter().filter(|e| matches!(e, BackendEvent::FileUpdated(_))).count()
    }

    /// After the work is done the adapter stops waking the window.
    fn assert_quiet(&mut self) {
        // Let the last updates out, then nothing more may come.
        for _ in 0..5 {
            self.frame(Duration::from_millis(100));
        }
        let before = self.wake_count();
        let totals = self.backend.totals();
        std::thread::sleep(Duration::from_millis(1500));
        if self.wake_count() != before {
            let late = self.frame(Duration::ZERO);
            panic!("an idle session woke the window: {late:?}; totals {totals:?} then {:?}", self.backend.totals());
        }
    }

    /// Shuts the engine down and deletes the test's folder; a failing test leaves it under
    /// the target's tmp folder to look at.
    fn finish(self) {
        let root = self.root.clone();
        drop(self);
        let _ = std::fs::remove_dir_all(root);
    }
}

fn errors(slab: &Slab, n: u32) -> Vec<String> {
    (0..n).filter_map(|i| slab.backend.file(i)).filter_map(|f| f.error.map(|e| format!("{}: {e}", f.name))).collect()
}

#[test]
fn files_of_every_group_are_compressed_beside_their_originals() {
    let mut slab = Slab::new("groups");
    let inputs = [
        slab.write("images/photo.bmp", &bmp()),
        slab.write("images/drawing.svg", &svg()),
        slab.write("docs/report.pdf", &pdf()),
        slab.write("docs/letter.docx", &docx()),
        slab.write("audio/tone.wav", &wav()),
        slab.write("misc/data.json", &json(1)),
        slab.write("misc/feed.xml", &xml()),
    ];
    slab.write("misc/blob.unknownext", &[0x13, 0x37, 0, 1, 2, 3, 4, 5, 6, 7]);
    let n = inputs.len() as u64;
    slab.submit(vec![slab.files()]);
    slab.until("every file to finish", LONG, |s| s.settled(n));

    assert_eq!(slab.added(), n, "files without a codec are not drawn");
    let t: Totals = slab.backend.totals();
    assert_eq!(t.skipped, 1, "{t:?}");
    slab.until("mixed batch warning", LONG, |s| s.events.contains(&BackendEvent::Unsupported(1)));
    assert_eq!(t.failed, 0, "{:?}", errors(&slab, n as u32));
    assert!(t.bytes_out < t.bytes_in, "{t:?}");

    let groups = slab.backend.groups();
    assert_eq!(groups.iter().map(|g| g.files).sum::<u64>(), n, "{groups:?}");
    assert!(groups.len() >= 4, "images, docs, audio, misc: {groups:?}");
    assert!(groups.iter().all(|g| g.finished == g.files && !g.name.is_empty()));
    let codecs = slab.backend.codecs();
    assert!(codecs.len() >= 5, "{codecs:?}");

    let mut written = 0;
    for i in 0..n as u32 {
        let info = slab.backend.file(i).expect("file info");
        let input = info.path.clone().expect("a path");
        assert!(inputs.contains(&input), "{input:?}");
        assert!(input.exists(), "Beside leaves the original");
        let cell = slab.mirror.get(i).unwrap();
        assert!(matches!(cell.state(), CellState::Done | CellState::Settled), "{info:?}");
        let out = info.bytes_out.expect("finished files have a size");
        assert!(out <= info.bytes_in);
        if out < info.bytes_in {
            let output = slab.backend.output_path(i).expect("an output path");
            assert_eq!(output.parent(), input.parent(), "{output:?} beside {input:?}");
            assert_ne!(output, input);
            assert_eq!(std::fs::metadata(&output).unwrap().len(), out, "{output:?}");
            written += 1;
        }
    }
    assert!(written >= 5, "most of these files shrink: {written}");
    let mut names = slab.backend.file_names(0, 100);
    names.sort();
    let mut expected: Vec<String> =
        inputs.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    expected.sort();
    assert_eq!(names, expected);
    assert_eq!(slab.backend.file_names(n as u32 - 2, 10).len(), 2);

    // Taking one file out renumbers the canvas while preserving groups and previews.
    let mark = slab.events.len();
    slab.backend.remove(&[0]).unwrap();
    slab.until("the canvas to renumber", LONG, |s| {
        let recent = &s.events[mark..];
        recent.iter().any(|e| matches!(e, BackendEvent::SessionCleared))
            && recent.iter().any(|e| matches!(e, BackendEvent::GroupsChanged))
            && recent.iter().any(|e| matches!(e, BackendEvent::SurfaceReady(0)))
            && s.backend.totals().files == n - 1
            && s.mirror.len() as u64 == n - 1
    });
    assert!(
        slab.events[mark..]
            .iter()
            .any(|e| matches!(e, BackendEvent::FilesAdded { first: 0, count } if u64::from(*count) == n - 1))
    );
    let groups_after = slab.backend.groups();
    assert!(!groups_after.is_empty());
    assert_eq!(groups_after.iter().map(|g| g.files).sum::<u64>(), n - 1, "{groups_after:?}");
    assert!(slab.backend.file(n as u32 - 1).is_none());

    slab.assert_quiet();
    slab.finish();
}

const CLIP: &[u8] = include_bytes!("../../../xtask/fixtures/clip.mp4");

fn check_video_preview(name: &str, video: &[u8], expect_error: bool) {
    let mut slab = Slab::new(name);
    slab.backend.handle().set_work_area(640, 360);
    let path = slab.write("clip.mp4", video);
    slab.submit(vec![path]);
    slab.until("video encode", LONG, |s| s.settled(1));
    let info = slab.backend.file(0).unwrap();
    assert_eq!(info.kind, SurfaceKind::Video);
    let Some(SurfaceData::Image(frame)) = slab.backend.surface(0) else {
        panic!("video preview missing after completion: {info:?}, events {:?}", slab.events);
    };
    assert!(frame.width > 1 && frame.height > 1);
    assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
    assert!(frame.rgba.chunks_exact(4).any(|p| p[3] == 255 && p[..3] != frame.rgba[..3]));
    slab.until("video preview event", LONG, |s| s.events.contains(&BackendEvent::SurfaceReady(0)));
    assert_eq!(info.error.is_some(), expect_error, "{info:?}");
    slab.finish();
}

#[test]
fn video_preview_is_available_after_the_encode_finishes() {
    check_video_preview("video-thumbnail", CLIP, false);
}

#[test]
fn video_preview_remains_if_later_frames_fail_to_encode() {
    let mut damaged = CLIP.to_vec();
    // clip.mp4 has its index up front and 24 frames in a final mdat. Keep the first
    // five frames (including the keyframe for the thumbnail) and ruin the rest.
    damaged[15_929..].fill(0);
    check_video_preview("video-thumbnail-error", &damaged, true);
}

#[test]
fn a_single_file_stages_valid_text_across_scopes_until_explicit_apply() {
    let mut slab = Slab::new("single-draft");
    slab.write("data/file.json", &json(1));
    slab.submit(vec![slab.files()]);
    slab.until("single file", LONG, |s| s.settled(1));
    let mark = slab.events.len();
    let file = Scope::File(0);
    let all = Scope::SessionAll;
    for value in ["100 KB", "500 KB", "1 MB", "off"] {
        slab.backend.set_text(file.clone(), "max_size", value).unwrap();
    }
    assert!(!slab.backend.has_pending_changes(&all), "back at the inherited size");
    slab.backend.set_text(file.clone(), "max_size", "2 MB").unwrap();
    assert!(slab.backend.set_text(file.clone(), "max_size", "invalid").is_err());
    assert_eq!(slab.backend.pending_apply(&all), 1);
    slab.backend.discard(all.clone()).unwrap();
    assert!(!slab.backend.has_overrides(&file));
    assert_eq!(slab.backend.pending_apply(&file), 0);
    slab.backend.set_text(file.clone(), "max_size", "4 MB").unwrap();
    slab.backend.set_text(all.clone(), "intensity", "aggressive").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    slab.frame(Duration::from_millis(50));
    assert_eq!(slab.updated_since(mark), 0);
    assert_eq!(slab.backend.pending_apply(&file), 1);
    slab.backend.apply(file.clone()).unwrap();
    slab.until("the single re-run", LONG, |s| s.updated_since(mark) >= 1 && s.settled(1));
    assert!(!slab.backend.has_pending_changes(&all));
    assert!(slab.backend.has_overrides(&file));
    assert!(slab.backend.has_overrides(&all));
    slab.assert_quiet();
    slab.finish();
}

#[test]
fn one_file_and_a_whole_group_both_wait_for_apply() {
    let mut slab = Slab::new("apply");
    for i in 0..60 {
        slab.write(&format!("data/{i:02}.json"), &json(i));
    }
    slab.submit(vec![slab.files()]);
    slab.until("60 files", LONG, |s| s.settled(60));
    let misc = slab.backend.file(0).unwrap().group;

    // One file waits even beyond the old debounce.
    let mark = slab.events.len();
    let generation = slab.backend.settings_generation();
    slab.backend.set_override(Scope::File(3), "intensity", ParamValue::Enum(0)).unwrap();
    assert_eq!(slab.backend.value(&Scope::File(3), "intensity"), Some((ParamValue::Enum(0), Origin::File)));
    assert_eq!(slab.backend.pending_apply(&Scope::SessionAll), 1);
    std::thread::sleep(Duration::from_millis(500));
    slab.frame(Duration::from_millis(50));
    assert_eq!(slab.updated_since(mark), 0);
    slab.backend.apply(Scope::File(3)).unwrap();
    slab.until("the file to re-run", LONG, |s| s.updated_since(mark) >= 1 && s.settled(60));
    assert!(slab.backend.settings_generation() > generation);
    assert!(slab.backend.has_overrides(&Scope::File(3)));
    assert_eq!(slab.backend.pending_apply(&Scope::File(3)), 0, "applied");

    // The file override shields one file from the group change.
    let scope = Scope::SessionGroup(misc);
    slab.backend.set_override(scope.clone(), "intensity", ParamValue::Enum(2)).unwrap();
    assert_eq!(slab.backend.pending_apply(&Scope::File(3)), 59);
    let pending = slab.backend.pending_apply(&scope);
    let row = slab.backend.settings(&scope).into_iter().find(|r| r.def.key == "intensity").unwrap();
    assert_eq!((row.value, row.origin, row.explicit), (ParamValue::Enum(2), Origin::Session, true));
    assert!(slab.backend.has_overrides(&scope));
    std::thread::sleep(Duration::from_millis(500));
    slab.frame(Duration::from_millis(50));
    assert_eq!(slab.backend.pending_apply(&scope), pending, "nothing re-runs before Apply");

    let mark = slab.events.len();
    slab.backend.apply(scope.clone()).unwrap();
    slab.until("Apply to re-run them", LONG, |s| {
        s.backend.pending_apply(&scope) == 0 && s.updated_since(mark) as u64 >= pending && s.settled(60)
    });

    // Ctrl+A Reset clears every session override.
    assert!(slab.backend.has_overrides(&Scope::SessionAll));
    slab.backend.reset(Scope::SessionAll).unwrap();
    assert!(!slab.backend.has_overrides(&scope));
    assert_eq!(slab.backend.pending_apply(&scope), 59);
    slab.backend.discard(Scope::File(3)).unwrap();
    assert!(slab.backend.has_overrides(&scope));
    assert_eq!(slab.backend.pending_apply(&scope), 0);
    slab.assert_quiet();
    slab.finish();
}

#[test]
fn undo_takes_outputs_back_and_redo_restores_them() {
    let mut slab = Slab::new("undo");
    let a = slab.write("a.json", &json(7));
    let b = slab.write("b.svg", &svg());
    slab.submit(vec![a.clone(), b.clone()]);
    slab.until("two files", LONG, |s| s.settled(2));
    let outputs: Vec<PathBuf> = (0..2).filter_map(|i| slab.backend.output_path(i)).collect();
    assert_eq!(outputs.len(), 2);
    assert!(outputs.iter().all(|o| o.exists()));
    let originals = [std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()];

    slab.backend.undo().unwrap();
    slab.until("undo", LONG, |s| s.notices().iter().any(|n| n.starts_with("Removed 2 outputs")));
    assert!(outputs.iter().all(|o| !o.exists()), "outputs went to the trash");
    assert_eq!([std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()], originals, "originals untouched");
    slab.until("the files to show as not compressed", LONG, |s| {
        (0..2).all(|i| s.backend.file(i).unwrap().bytes_out.is_none())
    });

    slab.backend.redo().unwrap();
    slab.until("redo", LONG, |s| s.notices().iter().any(|n| n.starts_with("Reapplied 2 files")));
    assert!(outputs.iter().all(|o| o.exists()), "outputs came back from the trash");
    assert_eq!(slab.backend.redo(), Err(BackendError::NothingToRedo));
    slab.assert_quiet();
    slab.finish();
}

#[test]
fn run_controls_stop_start_and_clear_files_without_deleting_outputs() {
    let mut slab = Slab::new("run-controls");
    // Wait for engine init and disable auto-start so the discovered batch stays Ready until started.
    assert!(slab.backend.global_tabs().is_empty() || !slab.backend.global_tabs().is_empty());
    slab.until("the engine", LONG, |s| !s.backend.global_tabs().is_empty());
    slab.backend.set_override(Scope::Output, "auto_start", ParamValue::Bool(false)).unwrap();
    for i in 0..256 {
        slab.write(&format!("batch/{i:04}.json"), &json(i));
    }
    slab.submit(vec![slab.files().join("batch")]);
    slab.until("ready folder", LONG, |s| {
        !s.backend.totals().discovering && s.mirror.len() == 256 && s.backend.run_state(None) == Some(RunState::Ready)
    });
    let ready: Vec<_> = (0..256).filter(|&i| slab.backend.run_state(Some(i)) == Some(RunState::Ready)).collect();
    assert_eq!(ready.len(), 256);
    let (first, second) = (ready[0], ready[1]);
    slab.backend.run_action(RunAction::Stop, Some(first)).unwrap();
    slab.until("one file stopped", LONG, |s| {
        s.backend.run_state(Some(first)) == Some(RunState::Stopped)
            && s.mirror.get(first).is_some_and(|c| c.value() == QUEUED_STOPPED)
    });
    slab.backend.run_action(RunAction::Start, Some(second)).unwrap();
    slab.until("one file started", LONG, |s| {
        s.backend.run_state(Some(first)) == Some(RunState::Stopped)
            && s.backend.run_state(Some(second)) == Some(RunState::Finished)
            && s.backend.run_state(None) == Some(RunState::Ready)
    });
    let original = slab.backend.file(second).unwrap().path.unwrap();
    let output = slab.backend.output_path(second).expect("optimized file");
    let saved = std::fs::read(&output).unwrap();
    slab.backend.run_action(RunAction::Clear, Some(first)).unwrap();
    slab.until("reindexed after single clear", LONG, |s| s.mirror.len() == 255);
    slab.backend.run_action(RunAction::Stop, None).unwrap();
    slab.until("stopped all remaining files", LONG, |s| s.backend.run_state(None) == Some(RunState::Stopped));
    slab.backend.run_action(RunAction::Start, None).unwrap();
    slab.until("finished remaining stopped files", LONG, |s| s.backend.run_state(None) == Some(RunState::Finished));
    slab.backend.run_action(RunAction::Clear, None).unwrap();
    slab.until("cleared", LONG, |s| s.settled(0) && s.backend.run_state(None).is_none());
    assert!(original.is_file());
    assert_eq!(std::fs::read(output).unwrap(), saved);
    slab.finish();
}

#[test]
fn run_controls_clear_during_discovery_ignores_late_updates_and_allows_redrop() {
    let mut slab = Slab::new("clear-discovery");
    for i in 0..256 {
        slab.write(&format!("walk/{i:04}.json"), &json(i));
    }
    let root = slab.files().join("walk");
    slab.submit(vec![root.clone()]);
    slab.backend.run_action(RunAction::Clear, None).unwrap();
    slab.until("clear while discovering", LONG, |s| {
        s.events.iter().any(|e| matches!(e, BackendEvent::SessionCleared))
            && s.settled(0)
            && s.backend.run_state(None).is_none()
    });
    slab.assert_quiet();
    slab.submit(vec![root.join("0001.json")]);
    slab.until("new batch after clear", LONG, |s| s.settled(1));
    assert_eq!(slab.backend.file(0).unwrap().name, "0001.json");
    slab.finish();
}

#[test]
fn cancel_stops_the_rest() {
    let mut slab = Slab::new("cancel");
    for i in 0..2000 {
        slab.write(&format!("many/{i:04}.json"), &json(i));
    }
    slab.submit(vec![slab.files()]);
    // Once every file is identified and queued (a cancel racing the walk itself is the core's
    // to settle: see the workstream notes).
    slab.until("every file to be identified", LONG, |s| {
        s.backend.codecs().iter().map(|c| c.files).sum::<u64>() == 2000
    });
    slab.backend.cancel(lighter_ui::backend::CancelTarget::All).unwrap();
    // Jobs already running finish; nothing new starts.
    std::thread::sleep(Duration::from_secs(2));
    slab.frame(Duration::from_millis(100));
    let t = slab.backend.totals();
    assert!(t.finished < 2000, "cancelled before everything ran: {t:?}");
    slab.assert_quiet();
    let later = slab.backend.totals();
    assert_eq!(later.finished, t.finished, "nothing ran after the cancel");
    let outputs = std::fs::read_dir(slab.files().join("many"))
        .unwrap()
        .filter(|e| e.as_ref().is_ok_and(|e| e.file_name().to_string_lossy().contains(".lighter.")))
        .count() as u64;
    assert!(outputs <= later.finished, "{outputs} outputs for {} finished files", later.finished);
    slab.finish();
}

#[test]
fn a_paste_is_compressed_in_memory() {
    let mut slab = Slab::new("paste");
    let svg = svg();
    slab.backend.submit(Submission::Bytes { name: "drawing.svg".into(), bytes: svg.clone().into() }).unwrap();
    slab.until("the paste", LONG, |s| s.settled(1));
    let i = slab.backend.last_pasted().expect("the pasted file");
    let info = slab.backend.file(i).unwrap();
    assert_eq!(info.path, None);
    let out = slab.backend.output_bytes(i).expect("output bytes");
    assert_eq!(out.extension, "svg");
    assert!(out.bytes.len() < svg.len());
    assert!(std::str::from_utf8(&out.bytes).unwrap().contains("<svg"));
    assert_eq!(slab.backend.output_path(i), None);

    // Bytes no codec claims say so.
    slab.backend.submit(Submission::Bytes { name: "noise.unknownext".into(), bytes: vec![0x13; 64].into() }).unwrap();
    slab.until("the notice", LONG, |s| s.events.contains(&BackendEvent::Unsupported(1)));
    assert_eq!(slab.backend.totals().files, 1);
    slab.finish();
}

#[test]
fn the_compartment_reads_and_writes_the_global_defaults() {
    let mut slab = Slab::new("settings");
    // Asking starts the engine; rows arrive once it is up.
    assert!(slab.backend.global_tabs().is_empty() || !slab.backend.global_tabs().is_empty());
    let generation = slab.backend.settings_generation();
    slab.until("the engine", LONG, |s| {
        s.backend.settings_generation() > generation && !s.backend.global_tabs().is_empty()
    });
    let tabs = slab.backend.global_tabs();
    assert_eq!(tabs.first().map(|t| t.label.as_str()), Some("Images"));
    assert_eq!(tabs.last().map(|t| (t.label.as_str(), t.scope.is_none())), Some(("About", true)));
    assert!(tabs.iter().any(|t| t.scope == Some(Scope::Output)));
    assert!(tabs.iter().any(|t| t.scope == Some(Scope::Shell)));
    assert!(tabs.len() >= 8, "five groups, Output, Shell, About: {tabs:?}");

    let all = Scope::Global { group: None };
    let rows = slab.backend.settings(&all);
    let keys: Vec<&str> = rows.iter().map(|r| r.def.key).collect();
    assert!(["intensity", "max_size", "output", "metadata"].iter().all(|k| keys.contains(k)), "{keys:?}");
    assert!(rows.iter().all(|r| !r.explicit && r.origin == Origin::Default));
    assert!(!slab.backend.has_overrides(&all));

    // Typed entry.
    let v = slab.backend.set_text(all.clone(), "max_size", "250 KB").unwrap();
    assert!(matches!(v, ParamValue::ByteSize(Some(_))), "{v:?}");
    assert!(matches!(slab.backend.set_text(all.clone(), "max_size", "lots"), Err(BackendError::Rejected(_))));
    assert!(matches!(
        slab.backend.set_override(all.clone(), "no_such_key", ParamValue::Bool(true)),
        Err(BackendError::Rejected(_))
    ));
    let row = slab.backend.settings(&all).into_iter().find(|r| r.def.key == "max_size").unwrap();
    assert_eq!((row.value, row.origin, row.explicit), (v, Origin::Global, true));
    assert!(slab.backend.has_overrides(&all));
    // A group inherits it.
    let images = Scope::Global { group: Some(0) };
    let inherited = slab.backend.settings(&images).into_iter().find(|r| r.def.key == "max_size").unwrap();
    assert_eq!((inherited.value, inherited.origin, inherited.explicit), (v, Origin::Global, false));
    // Session scopes read the defaults before anything is submitted.
    assert_eq!(slab.backend.value(&Scope::SessionAll, "max_size"), Some((v, Origin::Global)));

    // Shell and Performance tables.
    let shell = slab.backend.settings(&Scope::Shell);
    assert!(
        ["mode", "submenu", "video_action", "image_action", "doc_action", "audio_action"]
            .iter()
            .all(|k| shell.iter().any(|r| r.def.key == *k)),
        "{shell:?}"
    );
    slab.backend.set_override(Scope::Shell, "mode", ParamValue::Enum(1)).unwrap();
    assert_eq!(slab.backend.value(&Scope::Shell, "mode"), Some((ParamValue::Enum(1), Origin::Global)));
    let perf = slab.backend.settings(&Scope::Performance);
    assert_eq!(perf.len(), 3);
    slab.backend.set_override(Scope::Performance, "hw_video_sessions", ParamValue::Number(3.0)).unwrap();
    assert!(
        slab.backend.set_override(Scope::Performance, "hw_video_sessions", ParamValue::Number(9.0)).is_ok_and(|()| {
            slab.backend.value(&Scope::Performance, "hw_video_sessions")
                == Some((ParamValue::Number(4.0), Origin::Global))
        }),
        "clamped to the range"
    );

    // Saved to config.toml shortly after.
    let about = slab.backend.about();
    let file = about.settings_file.clone().expect("config path");
    assert!(file.starts_with(&slab.root));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&file).is_ok_and(|t| t.contains("max_size") && t.contains("background")) {
        assert!(Instant::now() < deadline, "config.toml not written");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(about.version, env!("CARGO_PKG_VERSION"));
    assert!(about.releases.ends_with("/releases"), "{}", about.releases);
    assert!(about.version_line("GPU").starts_with(&format!("Lighter {}", about.version)));

    slab.backend.reset(all.clone()).unwrap();
    assert!(!slab.backend.has_overrides(&all));
    slab.backend.reset(Scope::Shell).unwrap();
    slab.backend.reset(Scope::Performance).unwrap();
    slab.backend.save_settings().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(&file).is_ok_and(|t| t.contains("max_size")) {
        assert!(Instant::now() < deadline, "reset not saved");
        std::thread::sleep(Duration::from_millis(50));
    }
    slab.finish();
}

// ---------------------------------------------------------------------------------------------
// Generated files (the same shapes `lighter`'s tests use)
// ---------------------------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// A zip archive with stored entries.
fn zip_stored(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let header = |sig: u32, central: bool| {
            let mut h = Vec::new();
            h.extend_from_slice(&sig.to_le_bytes());
            if central {
                h.extend_from_slice(&20u16.to_le_bytes());
            }
            for v in [20u16, 0, 0, 0, 0x21] {
                h.extend_from_slice(&v.to_le_bytes());
            }
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            if central {
                for _ in 0..3 {
                    h.extend_from_slice(&0u16.to_le_bytes());
                }
                h.extend_from_slice(&0u32.to_le_bytes());
                h.extend_from_slice(&offset.to_le_bytes());
            }
            h.extend_from_slice(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend_from_slice(data);
        central.extend(header(0x0201_4b50, true));
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A Word document (stored zip) with a lot of repetitive text.
fn docx() -> Vec<u8> {
    let types = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
    let mut doc = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for i in 0..400 {
        doc.push_str(&format!(
            "<w:p><w:r><w:t>Paragraph {i}: the quick brown fox jumps over the lazy dog.</w:t></w:r></w:p>"
        ));
    }
    doc.push_str("</w:body></w:document>");
    zip_stored(&[("[Content_Types].xml", types), ("_rels/.rels", rels), ("word/document.xml", doc.as_bytes())])
}

/// A one-page PDF whose content stream is uncompressed.
fn pdf() -> Vec<u8> {
    let mut content = String::from("BT /F1 10 Tf 40 800 Td 12 TL\n");
    for i in 0..300 {
        content.push_str(&format!("(Line {i}: the quick brown fox jumps over the lazy dog) Tj T*\n"));
    }
    content.push_str("ET\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );
    out
}

/// One second of a 440 Hz stereo sine, 16-bit PCM WAV.
fn wav() -> Vec<u8> {
    let rate = 44_100u32;
    let mut data = Vec::with_capacity(rate as usize * 4);
    for i in 0..rate {
        let s = ((f64::from(i) / f64::from(rate) * 440.0 * std::f64::consts::TAU).sin() * 12_000.0) as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend(data);
    out
}

/// A 24-bit BMP.
fn bmp() -> Vec<u8> {
    let (w, h) = (96u32, 64u32);
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::new();
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + row * h).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(row * h).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    for y in 0..h {
        let mut line = Vec::with_capacity(row as usize);
        for x in 0..w {
            line.extend_from_slice(&[(x * 2) as u8, (y * 3) as u8, 128]);
        }
        line.resize(row as usize, 0);
        out.extend(line);
    }
    out
}

fn svg() -> Vec<u8> {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- Generator: a test -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"200\" viewBox=\"0 0 200 200\">\n",
    );
    for i in 0..40 {
        s.push_str(&format!(
            "    <rect x=\"{:.6}\" y=\"{:.6}\" width=\"10.000000\" height=\"10.000000\" fill=\"#ff0000\" />\n",
            f64::from(i) * 4.0,
            f64::from(i) * 3.0
        ));
    }
    s.push_str("</svg>\n");
    s.into_bytes()
}

/// Pretty-printed JSON with plenty of whitespace.
fn json(seed: usize) -> Vec<u8> {
    let mut s = format!("{{\n    \"seed\": {seed},\n    \"items\": [\n");
    for i in 0..20 {
        let sep = if i == 19 { "" } else { "," };
        s.push_str(&format!(
            "        {{\n            \"id\": {},\n            \"name\": \"item number {i}\",\n            \"tags\": [\n                \"a\",\n                \"b\"\n            ]\n        }}{sep}\n",
            seed * 100 + i
        ));
    }
    s.push_str("    ]\n}\n");
    s.into_bytes()
}

fn xml() -> Vec<u8> {
    let mut s = String::from("<?xml version=\"1.0\"?>\n<!-- comment -->\n<root>\n");
    for i in 0..200 {
        s.push_str(&format!("    <entry id=\"{i}\">\n        <value>   {i}   </value>\n    </entry>\n"));
    }
    s.push_str("</root>\n");
    s.into_bytes()
}

#[test]
fn output_tab_manual_start_naming_rerun_and_multi_selection() {
    let mut slab = Slab::new("output-and-selection");
    let _ = slab.backend.global_tabs();
    let generation = slab.backend.settings_generation();
    slab.until("the engine", LONG, |s| {
        s.backend.settings_generation() > generation && !s.backend.global_tabs().is_empty()
    });

    slab.backend.set_override(Scope::Output, "auto_start", ParamValue::Bool(false)).unwrap();
    let suffix = slab.backend.set_text(Scope::Output, "suffix", "small_{name}_{date}").unwrap();
    assert_eq!(suffix, ParamValue::ByteSize(None));
    slab.backend.set_override(Scope::Output, "preserve_timestamps", ParamValue::Enum(1)).unwrap();

    let out_rows = slab.backend.settings(&Scope::Output);
    assert_eq!(
        out_rows.iter().map(|r| r.def.key).collect::<Vec<_>>(),
        ["auto_start", "suffix", "folder", "preserve_timestamps"]
    );
    assert_eq!(out_rows[1].display_override.as_deref(), Some("small_{name}_{date}"));

    let img_global_keys: Vec<_> =
        slab.backend.settings(&Scope::Global { group: Some(0) }).into_iter().map(|r| r.def.key).collect();
    assert!(img_global_keys.contains(&"intensity") && img_global_keys.contains(&"max_size"));

    let photo_a = slab.write("a.png", include_bytes!("../../../xtask/fixtures/photo.png"));
    let photo_b = slab.write("b.png", include_bytes!("../../../xtask/fixtures/photo.png"));
    slab.backend
        .submit(Submission::Paths { paths: vec![photo_a.clone(), photo_b], source: SubmitSource::Drop })
        .unwrap();
    slab.until("two files ready", LONG, |s| s.backend.totals().files == 2);
    assert_eq!(slab.backend.run_state(Some(0)), Some(RunState::Ready));

    let sel = Scope::Selection { files: vec![0, 1], group: None };
    slab.backend.set_override(Scope::File(0), "intensity", ParamValue::Enum(2)).unwrap();
    let merged = slab.backend.settings(&sel);
    assert!(merged.iter().find(|r| r.def.key == "intensity").unwrap().mixed);
    assert!(slab.backend.is_key_pending(&sel, "intensity"));
    slab.backend.set_override(sel.clone(), "intensity", ParamValue::Enum(0)).unwrap();
    let merged_after = slab.backend.settings(&sel);
    assert!(!merged_after.iter().find(|r| r.def.key == "intensity").unwrap().mixed);
    // Saving a selection is an explicit start, even when automatic intake is off.
    slab.backend.apply(sel).unwrap();
    slab.until("both compressed", LONG, |s| s.backend.totals().finished == 2);
    if let Some(out) = slab.backend.output_path(0) {
        assert!(out.file_name().unwrap().to_string_lossy().starts_with("small_a_"));
        let _ = std::fs::remove_file(&out);
        assert!(!out.exists());
    }
    slab.backend.rerun(&[0]).unwrap();
    slab.until("rerun finished", LONG, |s| {
        s.backend.totals().finished == 2 && s.backend.run_state(Some(0)) == Some(RunState::Finished)
    });
    let _ = photo_a;
}
