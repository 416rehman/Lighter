//! End-to-end: discovery → identification → compression → commit → undo, with test codecs.

mod common;

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use common::*;
use lighter_core::cascade::{Scope, Target, View};
use lighter_core::cells::{Cell, CellState};
use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{ApplyMode, PreviewData, RunState, Session, SessionEvent, SessionOptions};
use lighter_plugin_sdk::ParamValue;
use tokio::sync::broadcast::error::TryRecvError;

const WAIT: Duration = Duration::from_secs(60);

fn drain(rx: &mut tokio::sync::broadcast::Receiver<SessionEvent>) -> Vec<SessionEvent> {
    let mut v = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(e) => v.push(e),
            Err(TryRecvError::Lagged(_)) => continue,
            Err(_) => return v,
        }
    }
}

fn status_of(s: &Session, name: &str) -> FileStatus {
    let n = s.len();
    (0..n)
        .filter_map(|i| s.file(FileId(i)))
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("{name} not in session"))
        .status
}

fn id_of(s: &Session, name: &str) -> FileId {
    (0..s.len()).filter_map(|i| s.file(FileId(i))).find(|f| f.name == name).unwrap().id
}

#[test]
fn empty_files_with_a_supported_extension_stay_hidden_in_a_mixed_drop() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("drop");
    write(&work, "empty.ltst", &[]);
    write(&work, "valid.ltst", &sample(b"LTST", 9, 10));
    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    let tap = session.cells().subscribe();
    session.add_paths([work]);
    assert!(session.wait_idle(WAIT));

    let empty = id_of(&session, "empty.ltst");
    tap.drain(usize::MAX, |u| {
        assert_ne!(u.index, empty.0, "empty file must start hidden, without a queued-to-hidden pulse");
    });
    assert!(session.cells().get(empty.0).unwrap().is_hidden());
    assert_eq!(status_of(&session, "empty.ltst"), FileStatus::Unsupported);
    assert_eq!(status_of(&session, "valid.ltst"), FileStatus::Done);
    let totals = session.totals();
    assert_eq!((totals.files, totals.done, totals.unsupported), (1, 1, 1));
}

#[test]
fn beside_batch_end_to_end() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("drop");
    let mut originals = Vec::new();
    for i in 0..20u8 {
        let name = format!("album/img{i}.ltst");
        originals.push((name.clone(), sample(b"LTST", i, 30)));
        write(&work, &name, &originals.last().unwrap().1);
    }
    write(&work, "grow.lgrw", b"LGRW some bytes that will not shrink");
    write(&work, "crash.lpnc", b"LPNC");
    write(&work, "notes.txt", b"plain text no codec");
    write(&work, "mystery.bin", b"\x00\x01\x02");
    write(&work, ".hidden.ltst", &sample(b"LTST", 1, 5));
    write(&work, "img0.lighter.ltst", b"an earlier output, skipped");
    write(&work, "renamed.png", &sample(b"LTST", 9, 10));

    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    // Shown in a viewer, so codec previews are kept.
    session.set_preview_long_edge(Some(256));
    let mut rx = session.subscribe();
    let tap = session.cells().subscribe();
    session.add_paths([work.clone()]);
    assert!(session.wait_idle(WAIT), "session finishes");

    let totals = session.totals();
    assert_eq!(totals.done, 21, "{totals:?}");
    assert_eq!(totals.optimal, 1);
    assert_eq!(totals.failed, 1);
    assert_eq!(totals.unsupported, 2);
    assert_eq!(totals.files, 23);
    assert!(totals.saved() > 0 && totals.bytes_after < totals.bytes_before);

    // Outputs decode to the originals; originals untouched.
    for (name, data) in &originals {
        let orig = work.join(name);
        assert_eq!(std::fs::read(&orig).unwrap(), *data);
        let out = orig.with_file_name(format!("{}.lighter.ltst", orig.file_stem().unwrap().to_string_lossy()));
        assert_eq!(rle_decode(&std::fs::read(&out).unwrap()), *data, "{}", out.display());
    }
    // Header beats extension: a PNG name with LTST content is compressed as LTST (a format change).
    assert!(work.join("renamed.lighter.ltst").exists());
    assert!(!work.join("grow.lighter.lgrw").exists(), "zero-regression writes nothing");
    assert!(!work.join(".hidden.lighter.ltst").exists());
    let errors = session.errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].1.contains("crashed") && errors[0].1.contains("malformed chunk table"), "{errors:?}");

    // Every file has a cell; states match.
    let cells = session.cells().snapshot();
    assert_eq!(cells.len() as u32, session.len());
    let id = id_of(&session, "img3.ltst");
    let c = Cell(cells[id.0 as usize]);
    assert_eq!(c.state(), CellState::Done);
    assert!(c.value() > 50, "savings in the cell");
    assert_eq!(c.decay(), 0, "authoritative array never stores pulses");
    assert!(Cell(cells[id_of(&session, "crash.lpnc").0 as usize]).is_error());
    assert!(Cell(cells[id_of(&session, "grow.lgrw").0 as usize]).is_optimal());
    assert!(Cell(cells[id_of(&session, "notes.txt").0 as usize]).is_hidden());
    let mut pulses = 0;
    tap.drain(usize::MAX, |u| pulses += (u.cell().decay() == 31) as usize);
    assert!(pulses >= 23, "state changes were streamed with decay pulses ({pulses})");

    let info = session.file(id).unwrap();
    assert_eq!(info.status, FileStatus::Done);
    assert!(info.size_after < info.size_before);
    assert_eq!(info.ssim, Some(99.0));
    assert!(info.output.as_ref().unwrap().ends_with("album/img3.lighter.ltst"));
    assert!(matches!(session.preview(id), Some(PreviewData::Rgba { width: 2, height: 1, .. })));
    assert_eq!(session.cells().get(id.0).unwrap().luma(), 150, "luma refined from the preview");

    let events = drain(&mut rx);
    let added: u32 = events
        .iter()
        .filter_map(|e| if let SessionEvent::FilesAdded { count, .. } = e { Some(*count) } else { None })
        .sum();
    assert_eq!(added, session.len());
    let report = events
        .iter()
        .find_map(|e| if let SessionEvent::DiscoveryFinished(r) = e { Some(r.clone()) } else { None })
        .unwrap();
    assert_eq!(report.skipped.hidden, 1);
    assert_eq!(report.skipped.outputs, 1);
    assert!(events.iter().any(|e| matches!(e, SessionEvent::Idle(t) if t.done == 21)));
    let finished = events.iter().filter(|e| matches!(e, SessionEvent::FileFinished { .. })).count();
    assert_eq!(finished, 23);

    // A second session over the same folder skips the outputs and never clobbers them.
    let again = engine.create_session(SessionOptions::default());
    again.add_paths([work.join("album")]);
    assert!(again.wait_idle(WAIT));
    assert_eq!(again.totals().done, 20);
    assert!(work.join("album/img0.lighter (2).ltst").exists());
    assert_eq!(rle_decode(&std::fs::read(work.join("album/img0.lighter.ltst")).unwrap()), originals[0].1);

    // A file taken out of the session no longer reports its error.
    assert_eq!(session.remove_files(&[id_of(&session, "crash.lpnc")]), 1);
    assert!(session.errors().is_empty());
}

#[test]
fn jobs_get_a_thread_share_and_the_preview_size() {
    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    let budget = engine.scheduler().limit();
    let s = engine.create_session(SessionOptions::default());
    let payload = |i: u8| {
        let mut v = b"LCFG".to_vec();
        v.resize(200, i);
        v
    };
    let seen = |name: &str| CFG_SEEN.lock().unwrap().iter().find(|(n, ..)| n == name).cloned().unwrap();

    assert_eq!(s.preview_long_edge(), None, "headless by default");
    let lone = s.add_bytes("lone.lcfg", payload(1)).unwrap();
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.file(lone).unwrap().status, FileStatus::Done);
    assert_eq!(seen("lone.lcfg"), ("lone.lcfg".to_owned(), budget, None), "a lone file gets the whole budget");
    assert!(s.preview(lone).is_none(), "nobody looks, so the codec made no preview");

    s.set_preview_long_edge(Some(100_000));
    assert_eq!(s.preview_long_edge(), Some(2048), "clamped to the top of the ladder");
    s.set_preview_long_edge(Some(512));
    let viewed = s.add_bytes("viewed.lcfg", payload(2)).unwrap();
    assert!(s.wait_idle(WAIT));
    assert_eq!(seen("viewed.lcfg").2, Some(512));
    assert!(
        matches!(s.preview(viewed), Some(PreviewData::Rgba { width: 512, height: 256, .. })),
        "previews up to the requested size are kept"
    );

    s.set_preview_long_edge(None);
    let work = t.path().join("batch");
    for i in 0..40u8 {
        write(&work, &format!("batch{i}.lcfg"), &payload(i));
    }
    s.add_paths([work]);
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.totals().done, 42, "{:?}", s.errors());
    let batch: Vec<usize> =
        CFG_SEEN.lock().unwrap().iter().filter(|(n, ..)| n.starts_with("batch")).map(|(_, t, _)| *t).collect();
    assert_eq!(batch.len(), 40);
    assert!(batch.iter().filter(|&&t| t == 1).count() >= 30, "a batch runs one thread per file: {batch:?}");
    assert!(CFG_MAX_THREADS.load(Ordering::SeqCst) <= budget, "threads never exceed the budget");
    assert_eq!(engine.scheduler().slots_in_use(), 0);
}

#[test]
fn mixed_batches_share_the_cpu_budget_and_only_viewers_get_previews() {
    use lighter_core::preview::{PREVIEW_LADDER, preview_edge};

    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    let budget = engine.scheduler().limit();
    let area = (1920, 1080);
    let viewer = engine.create_session(SessionOptions::default());
    viewer.set_preview_work_area(Some(area));
    assert_eq!(viewer.preview_long_edge(), Some(2048), "one file would fill the monitor");
    let headless = engine.create_session(SessionOptions::default());

    // Images, docs and misc files in both sessions at once, from folders so each batch is
    // queued before its jobs start.
    let (exts, magics) = (["lmxi", "lmxd", "lmxm"], [b"LMXI", b"LMXD", b"LMXM"]);
    let folder = |tag: &str, count: usize| {
        let dir = t.path().join(tag);
        for i in 0..count {
            let mut data = magics[i % 3].to_vec();
            data.resize(300, i as u8);
            write(&dir, &format!("{tag}{i}.{}", exts[i % 3]), &data);
        }
        dir
    };
    let (viewed, unviewed) = (folder("v", 12), folder("h", 36));

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let monitor = {
        let (stop, engine) = (std::sync::Arc::clone(&stop), engine.clone());
        std::thread::spawn(move || {
            let mut most = 0;
            while !stop.load(Ordering::Relaxed) {
                most = most.max(engine.scheduler().slots_in_use());
                std::thread::sleep(Duration::from_micros(200));
            }
            most
        })
    };
    viewer.add_paths([viewed]);
    headless.add_paths([unviewed]);
    assert!(viewer.wait_idle(WAIT) && headless.wait_idle(WAIT));
    stop.store(true, Ordering::Relaxed);
    let most_slots = monitor.join().unwrap();
    assert_eq!(viewer.totals().done, 12, "{:?}", viewer.errors());
    assert_eq!(headless.totals().done, 36, "{:?}", headless.errors());

    let seen = MIX_SEEN.lock().unwrap().clone();
    assert_eq!(seen.len(), 48);
    for (name, threads, edge) in &seen {
        assert!((1..=budget).contains(threads), "{name}: {threads} threads of {budget}");
        if name.starts_with('v') {
            let e = edge.unwrap_or_else(|| panic!("{name}: a viewer session asks for previews"));
            assert!(PREVIEW_LADDER.contains(&e) && e >= preview_edge(12, area).unwrap(), "{name}: {e}");
        } else {
            assert_eq!(*edge, None, "{name}: nobody looks at a headless session");
        }
    }
    let ones = seen.iter().filter(|(_, threads, _)| *threads == 1).count();
    assert!(ones >= seen.len() - 2 * budget, "a batch runs about one thread per file: {seen:?}");
    assert!(MIX_MAX_THREADS.load(Ordering::SeqCst) <= budget, "running jobs never hold more than the budget");
    assert!(most_slots <= budget, "held slots peaked at {most_slots} of {budget}");
    assert_eq!(engine.scheduler().slots_in_use(), 0);

    let final_edge = preview_edge(12, area).unwrap();
    assert_eq!(viewer.preview_long_edge(), Some(final_edge), "the edge shrank as files arrived");
    // Files dispatched while the session was still small got larger previews; the oldest of
    // those may have been evicted to stay within the preview budget.
    let mut stored = 0;
    for i in 0..viewer.len() {
        let file = viewer.file(FileId(i)).unwrap();
        let name = file.name.to_string_lossy();
        let asked = seen.iter().find(|(n, ..)| *n == name).unwrap().2.unwrap();
        match viewer.preview(file.id) {
            Some(PreviewData::Rgba { width, height, .. }) => {
                assert_eq!((width, height), (asked, asked / 2), "{name}: twice-size preview downscaled");
                stored += 1;
            }
            None => {}
            Some(other) => panic!("{name}: expected an RGBA preview, got {other:?}"),
        }
    }
    assert!(stored > 0, "the viewer keeps previews");
    for i in 0..headless.len() {
        assert!(headless.preview(FileId(i)).is_none(), "headless sessions store no previews");
    }
}

#[test]
fn codec_results_in_scratch_files_are_moved_into_place() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("f");
    let data = sample(b"LFIL", 6, 30);
    write(&work, "a.lfil", &data);
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    s.add_paths([work.clone()]);
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.totals().done, 1, "{:?}", s.errors());
    assert_eq!(names(&work), ["a.lfil", "a.lighter.lfil"]);
    assert_eq!(rle_decode(&std::fs::read(work.join("a.lighter.lfil")).unwrap()), data);
    // Job scratch directories are gone once the job ends; only the process lock remains.
    for process in std::fs::read_dir(engine.paths().scratch_root()).unwrap() {
        assert_eq!(names(&process.unwrap().path()), [".lock"]);
    }
}

#[test]
fn a_codec_cannot_hand_back_the_users_file() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("esc");
    let original = write(&work, "keep.lesc", b"LESC precious bytes");
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    s.add_paths([work.clone()]);
    assert!(s.wait_idle(WAIT));
    let info = s.file(FileId(0)).unwrap();
    assert_eq!(info.status, FileStatus::Failed);
    assert!(info.error.as_deref().unwrap_or_default().contains("scratch"), "{info:?}");
    assert_eq!(std::fs::read(&original).unwrap(), b"LESC precious bytes", "never moved or deleted");
    assert_eq!(names(&work), ["keep.lesc"]);
}

#[test]
fn dropping_the_same_selection_again_adds_nothing() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("sel");
    let files: Vec<_> = (0..3000).map(|i| write(&work, &format!("f{i}.txt"), b"x")).collect();
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions { auto_start: false, ..SessionOptions::default() });
    s.add_paths(files.clone());
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.len(), 3000);
    let start = Instant::now();
    s.add_paths(files.clone());
    s.add_paths(files);
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.len(), 3000, "explicitly named files already in the session are not added again");
    assert!(start.elapsed() < Duration::from_secs(10), "re-dropping is linear: {:?}", start.elapsed());
}

#[test]
fn settings_draft_freezes_all_scopes_and_reruns_only_effective_changes() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("w");
    write(&work, "a.ltst", &sample(b"LTST", 3, 20));
    write(&work, "b.ltst", &sample(b"LTST", 4, 20));
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    s.add_paths([work]);
    assert!(s.wait_idle(WAIT));
    let a = id_of(&s, "a.ltst");
    let info = s.file(a).unwrap();
    let file = Target::File { file: a, group: info.group.unwrap(), codec: info.codec };
    let all = Target::Session(Scope::All);
    let group = Target::Session(Scope::Group(info.group.unwrap()));
    let codec = Target::Session(Scope::Codec(info.codec.unwrap()));
    let mut draft = s.settings_draft();
    for target in [all, group, codec, file] {
        draft.set(target, "intensity", ParamValue::Enum(2)).unwrap();
        draft.set(target, "intensity", ParamValue::Enum(1)).unwrap();
        assert!(!draft.has_changes(), "scrubbing back to the initial value must not pin {target:?}");
        assert!(draft.take_update().is_none());
    }
    draft.set(file, "intensity", ParamValue::Enum(0)).unwrap();
    draft.set(file, "max_size", ParamValue::ByteSize(Some(1_000_000))).unwrap();
    assert_eq!(draft.affected(), 1);
    assert!(!s.file(a).unwrap().has_override);
    assert_eq!(s.pending_apply(), 0);
    let first = draft.take_update().unwrap();
    draft.set(group, "intensity", ParamValue::Enum(2)).unwrap();
    assert_eq!(draft.affected(), 1, "the file override protects a");
    assert_eq!(first.apply(), 1);
    assert!(s.wait_idle(WAIT));
    assert!(s.file(a).unwrap().has_override);
    assert_eq!(s.lookup(View::Session(Scope::All), "intensity").unwrap().value, ParamValue::Enum(1));
    assert_eq!(draft.take_update().unwrap().apply(), 1);
    assert!(s.wait_idle(WAIT));

    draft.reset(file);
    assert_eq!(draft.affected(), 1);
    draft.discard();
    assert!(!draft.has_changes());
    assert!(draft.settings().has_file_overrides(a));
    engine.set_global(Scope::All, "intensity", ParamValue::Enum(2)).unwrap();
    draft.refresh_defaults();
    draft.reset(group);
    assert!(draft.has_changes(), "clearing a pin must still be possible");
    assert_eq!(draft.affected(), 0, "an equal global value is already effective");
    assert_eq!(draft.take_update().unwrap().apply(), 0);
    assert!(!s.lookup(View::Session(Scope::Group(info.group.unwrap())), "intensity").unwrap().explicit);
}

#[test]
fn beside_reruns_keep_previous_copies_even_when_there_is_no_new_result() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("copies");
    let input = write(&dir, "a.ltst", &sample(b"LTST", 3, 20));
    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    session.add_paths([input.clone()]);
    assert!(session.wait_idle(WAIT));
    let id = id_of(&session, "a.ltst");
    let first = session.file(id).unwrap().output.unwrap();
    let bytes = std::fs::read(&first).unwrap();
    let taken = write(&dir, "a.lighter (2).ltst", b"already here");
    session.rerun(&[id]);
    assert!(session.wait_idle(WAIT));
    let latest = session.file(id).unwrap().output.unwrap();
    assert_eq!(latest, dir.join("a.lighter (3).ltst"));
    assert_eq!(std::fs::read(&taken).unwrap(), b"already here");
    assert_eq!(std::fs::read(&first).unwrap(), bytes);

    session.undo().unwrap();
    assert!(!latest.exists());
    assert_eq!(std::fs::read(&first).unwrap(), bytes);
    session.redo().unwrap();
    // An incompressible source must not cause any previous copy to disappear.
    std::fs::write(input, b"LTSTabcdef").unwrap();
    session.rerun(&[id]);
    assert!(session.wait_idle(WAIT));
    let file = session.file(id).unwrap();
    assert_eq!(file.status, FileStatus::Optimal);
    assert!(file.output.is_none());
    assert_eq!(std::fs::read(first).unwrap(), bytes);
    assert_eq!(std::fs::read(latest).unwrap(), bytes);
}

#[derive(Debug, PartialEq, Clone)]
struct Pages(u16);

impl lighter_core::session::ExportPlan for Pages {
    fn prepare(
        &self,
        job: &lighter_core::session::ExportJob<'_>,
    ) -> Result<Vec<lighter_core::session::ExportFile>, lighter_plugin_sdk::CodecError> {
        (1..=self.0)
            .map(|number| {
                let path = job.input.scratch().join(format!("page-{number}.ltst"));
                std::fs::write(&path, sample(b"LTST", number as u8, 8))?;
                job.optimize(path, &format!(" - page {number}"), "ltst", job.config, job.sink)
            })
            .collect()
    }
}

#[test]
fn page_sets_share_a_draft_and_undo_unit_including_total_size() {
    let dir = tempfile::tempdir().unwrap();
    let original = sample(b"LTST", 1, 20);
    let input = write(dir.path(), "book.ltst", &original);
    let session = engine(dir.path()).create_session(SessionOptions::default());
    session.add_paths([input.clone()]);
    assert!(session.wait_idle(WAIT));
    let id = id_of(&session, "book.ltst");
    let previous = session.output_paths(id);
    let mut draft = session.settings_draft();
    draft.set_export(id, Some(Pages(3)));
    assert_eq!(draft.affected(), 1);
    assert!(session.export::<Pages>(id).is_none());
    draft.discard();
    assert!(draft.export::<Pages>(id).is_none());
    draft.set_export(id, Some(Pages(3)));
    assert_eq!(draft.take_update().unwrap().apply(), 1);
    assert!(session.wait_idle(WAIT));
    let outputs = session.output_paths(id);
    assert_eq!(outputs.len(), 3);
    let size: u64 = outputs.iter().map(|p| p.metadata().unwrap().len()).sum();
    assert_eq!(session.file(id).unwrap().size_after, size);
    draft.set_export(id, None::<Pages>);
    draft.set_export(id, Some(Pages(3)));
    assert!(!draft.has_changes());
    assert_eq!(session.undo().unwrap().files, 3);
    assert!(outputs.iter().all(|f| !f.exists()));
    assert!(previous.iter().all(|f| f.exists()));
    assert_eq!(session.output_count(id), 0);
    assert!(session.import_results(&[id]).is_err());
    assert_eq!(session.redo().unwrap().files, 3);
    assert_eq!(session.output_paths(id), outputs);
    assert_eq!(session.file(id).unwrap().size_after, size);
    // A newer single-file export supersedes every part in the undo journal.
    draft.set_export(id, Some(Pages(1)));
    assert_eq!(draft.take_update().unwrap().apply(), 1);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.output_count(id), 1);
    assert_eq!(session.undo().unwrap().files, 1);
    assert!(outputs.iter().all(|f| f.exists()));
    assert_eq!(std::fs::read(input).unwrap(), original);
}

#[test]
fn import_results_selects_a_whole_batch_once_and_never_auto_runs() {
    let dir = tempfile::tempdir().unwrap();
    let input = write(dir.path(), "book.ltst", &sample(b"LTST", 1, 20));
    let session = engine(dir.path()).create_session(SessionOptions::default());
    session.add_paths([input.clone()]);
    assert!(session.wait_idle(WAIT));
    let id = id_of(&session, "book.ltst");
    let mut draft = session.settings_draft();
    draft.set_export(id, Some(Pages(120)));
    draft.take_update().unwrap().apply();
    assert!(session.wait_idle(WAIT));
    let paths = session.output_paths(id);
    assert_eq!(paths.len(), 120);
    // A missing output is one failed request, with no partial imports.
    let last = paths.last().unwrap();
    let bytes = std::fs::read(last).unwrap();
    std::fs::remove_file(last).unwrap();
    assert!(session.import_results(&[id]).is_err());
    assert_eq!(session.len(), 1);
    std::fs::write(last, bytes).unwrap();
    let imported = session.import_results(&[id]).unwrap();
    assert_eq!(imported.len(), 120);
    assert_eq!(session.import_results(&[id]).unwrap(), imported);
    assert_eq!(session.len(), 121);
    assert!(session.is_idle());
    assert_eq!(session.run_state(None), Some(RunState::Ready));
    for (file, path) in imported.iter().zip(&paths) {
        assert_eq!(session.path(*file).as_ref(), Some(path));
        assert_eq!(session.run_state(Some(*file)), Some(RunState::Ready));
        assert_eq!(session.output_count(*file), 0);
    }
    assert!(session.errors().is_empty());
}

#[test]
fn reuse_selection_checks_every_folder_before_importing_any_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(&dir.path().join("a"), "one.ltst", &sample(b"LTST", 1, 25));
    let b = write(&dir.path().join("b"), "two.ltst", &sample(b"LTST", 1, 30));
    let session = engine(dir.path()).create_session(SessionOptions::default());
    session.add_paths([a, b]);
    assert!(session.wait_idle(WAIT));
    let a = id_of(&session, "one.ltst");
    let b = id_of(&session, "two.ltst");
    let first = session.output_paths(a).remove(0);
    let last = session.output_paths(b).remove(0);
    let bytes = std::fs::read(&last).unwrap();
    std::fs::remove_file(&last).unwrap();
    assert!(session.import_results(&[a, b]).is_err());
    assert_eq!(session.len(), 2);
    std::fs::write(&last, bytes).unwrap();
    let files = session.import_results(&[a, b, a]).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(session.import_results(&[a, b]).unwrap(), files);
    assert_eq!(session.len(), 4);
    assert_eq!(session.path(files[0]), Some(first));
    assert_eq!(session.path(files[1]), Some(last));
    assert!(session.is_idle());
}

#[test]
fn a_chained_edit_uses_the_next_free_name_and_protects_both_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let mut original = b"LTST".to_vec();
    original.extend(std::iter::repeat_n(255, 255 * 128));
    let input = write(dir.path(), "cover.ltst", &original);
    let engine = engine(dir.path());
    let session = engine.create_session(SessionOptions::default());
    session.add_paths([input.clone()]);
    assert!(session.wait_idle(WAIT));
    let source = id_of(&session, "cover.ltst");
    let first = session.output_paths(source)[0].clone();
    let first_bytes = std::fs::read(&first).unwrap();
    let file = session.import_results(&[source]).unwrap()[0];
    let info = session.file(file).unwrap();
    let at = Target::File { file, group: info.group.unwrap(), codec: info.codec };
    let mut draft = session.settings_draft();
    draft.set(at, "intensity", ParamValue::Enum(2)).unwrap();
    draft.set(at, "output", ParamValue::Enum(1)).unwrap();
    assert_eq!(draft.take_update().unwrap().apply(), 1);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.output_paths(file), [dir.path().join("cover.lighter (2).ltst")]);
    assert_eq!(session.import_results(&[source]).unwrap(), [file]);
    assert_eq!(session.run_state(Some(file)), Some(RunState::Finished));
    assert_eq!(std::fs::read(&first).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&input).unwrap(), original);
}

#[test]
fn switching_from_overwrite_to_beside_preserves_both_edits_and_restores_the_source() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("change-mode");
    let original = sample(b"LTST", 1, 25);
    let input = write(&dir, "clip.ltst", &original);
    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    let all = Target::Session(Scope::All);
    session.set_override(all, "output", ParamValue::Enum(1)).unwrap();
    session.add_paths([input.clone()]);
    assert!(session.wait_idle(WAIT));
    let previous = std::fs::read(&input).unwrap();
    assert_ne!(previous, original);
    session.set_override(all, "output", ParamValue::Enum(0)).unwrap();
    wait_applied(&session);
    let latest = session.file(id_of(&session, "clip.ltst")).unwrap().output.unwrap();
    assert_eq!(latest, dir.join("clip.lighter (2).ltst"));
    assert_eq!(std::fs::read(&input).unwrap(), original);
    assert_eq!(std::fs::read(dir.join("clip.lighter.ltst")).unwrap(), previous);
    assert_eq!(std::fs::read(latest).unwrap(), previous);
}

#[test]
fn live_reapply_can_reuse_private_outputs() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("w");
    write(&work, "a.ltst", &sample(b"LTST", 3, 20));
    write(&work, "b.ltst", &sample(b"LTST", 4, 20));
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions { reuse_outputs: true, ..SessionOptions::default() });
    s.add_paths([work.clone()]);
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.totals().done, 2);
    let a = id_of(&s, "a.ltst");
    let info = s.file(a).unwrap();
    let before = RLE_CALLS.load(Ordering::SeqCst);

    let mut rx = s.subscribe();
    let target = Target::File { file: a, group: info.group.unwrap(), codec: info.codec };
    let plan = s.set_override(target, "intensity", ParamValue::Enum(2)).unwrap();
    assert_eq!((plan.affected, plan.mode), (1, ApplyMode::Live));
    assert!(s.file(a).unwrap().has_override);
    assert!(s.cells().get(a.0).unwrap().pip());
    let lookup = s.lookup(View::File { file: a, group: info.group.unwrap(), codec: info.codec }, "intensity").unwrap();
    assert!(lookup.explicit);
    wait_applied(&s);
    assert!(RLE_CALLS.load(Ordering::SeqCst) > before, "re-ran after the debounce");
    assert!(drain(&mut rx).iter().any(|e| matches!(e, SessionEvent::Applied { files: 1, live: true })));
    assert_eq!(s.file(a).unwrap().status, FileStatus::Done);
    assert_eq!(names(&work), ["a.lighter.ltst", "a.ltst", "b.lighter.ltst", "b.ltst"], "replaced in place, no (2)");

    // A session-wide change on many files waits for Apply.
    for i in 0..60 {
        write(&work, &format!("many/m{i}.ltst"), &sample(b"LTST", i as u8, 4));
    }
    s.add_paths([work.join("many")]);
    assert!(s.wait_idle(WAIT));
    let plan = s.set_override(Target::Session(Scope::All), "intensity", ParamValue::Enum(0)).unwrap();
    assert_eq!(plan.mode, ApplyMode::Deferred);
    assert_eq!(plan.affected, 62);
    assert_eq!(s.pending_apply(), 62);
    assert_eq!(s.apply(), 62);
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.pending_apply(), 0);
    assert_eq!(s.totals().done, 62);
    assert_eq!(names(&work.join("many")).len(), 120, "60 originals + 60 outputs, nothing duplicated");

    // Reset goes back to inheriting.
    s.reset_override(Target::Session(Scope::All), None);
    assert!(!s.lookup(View::Session(Scope::All), "intensity").unwrap().explicit);
}

/// Waits for a live re-apply to fire (debounced) and finish.
fn wait_applied(s: &Session) {
    let start = Instant::now();
    while s.pending_apply() > 0 && start.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.pending_apply(), 0);
    assert!(s.wait_idle(WAIT));
}

#[test]
fn overwrite_undo_redo_and_undo_after_exit() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("ow");
    let a = write(&work, "a.ltst", &sample(b"LTST", 1, 25));
    let b = write(&work, "b.lcnv", &sample(b"LCNV", 2, 25));
    let (ha, hb) = (file_digest(&a), file_digest(&b));
    let session_id;
    {
        let engine = engine(t.path());
        let s = engine.create_session(SessionOptions::default());
        s.set_override(Target::Session(Scope::All), "output", ParamValue::Enum(1)).unwrap();
        s.add_paths([work.clone()]);
        assert!(s.wait_idle(WAIT));
        assert_eq!(s.totals().done, 2, "{:?}", s.errors());
        session_id = s.id().to_owned();
        assert_eq!(names(&work), ["a.ltst", "b.lcvx"], "same-format in place; format change renames");
        assert_ne!(file_digest(&a), ha);
        assert_eq!(rle_decode(&std::fs::read(&a).unwrap()), sample(b"LTST", 1, 25));
        assert!(s.can_undo());
        assert!(s.journal_path().unwrap().exists());

        // Re-running an overwritten file starts from the original in the trash.
        let ida = id_of(&s, "a.ltst");
        let info = s.file(ida).unwrap();
        s.set_override(
            Target::File { file: ida, group: info.group.unwrap(), codec: info.codec },
            "intensity",
            ParamValue::Enum(2),
        )
        .unwrap();
        wait_applied(&s);
        assert_eq!(s.file(ida).unwrap().status, FileStatus::Done, "{:?}", s.errors());
        assert_eq!(rle_decode(&std::fs::read(&a).unwrap()), sample(b"LTST", 1, 25), "not recompressed from the output");

        let report = s.undo().unwrap();
        assert_eq!((report.files, report.originals), (2, 2), "{report:?}");
        assert_eq!(names(&work), ["a.ltst", "b.lcnv"]);
        assert_eq!((file_digest(&a), file_digest(&b)), (ha, hb), "originals restored byte for byte");
        assert!(s.can_redo());
        assert_eq!(s.file(ida).unwrap().status, FileStatus::Cancelled);
        assert!(s.file(ida).unwrap().undone);

        let report = s.redo().unwrap();
        assert_eq!(report.files, 2, "{report:?}");
        assert_eq!(names(&work), ["a.ltst", "b.lcvx"]);
        assert_eq!(s.file(ida).unwrap().status, FileStatus::Done);
        engine.shutdown();
    }
    // The process is gone; a new engine undoes from the journal (lighter://undo/<id>).
    let engine = engine(t.path());
    assert!(engine.journals().iter().any(|j| j.session == session_id && j.applied == 2));
    let report = engine.undo_session(&session_id).unwrap();
    assert_eq!(report.files, 2, "{report:?}");
    assert_eq!((file_digest(&a), file_digest(&b)), (ha, hb));
    assert_eq!(names(&work), ["a.ltst", "b.lcnv"]);
    assert!(engine.undo_session(&session_id).is_err(), "nothing left to undo");
    purge_trash_from(&work);
}

#[test]
fn cancellation_stops_running_and_queued_work() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("slow");
    for i in 0..12 {
        // Every other codec run reports the stop as a tool failure; the file still counts as
        // cancelled, not failed.
        let mut data = b"LSLW".to_vec();
        data.resize(64, if i % 2 == 0 { b'L' } else { b'T' });
        write(&work, &format!("s{i}.lslw"), &data);
    }
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    s.set_preview_long_edge(Some(256));
    let started = SLOW_STARTED.load(Ordering::SeqCst);
    s.add_paths([work.clone()]);
    let start = Instant::now();
    while s.totals().active < 2 && start.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(s.totals().active >= 1);
    let one = (0..s.len()).map(FileId).find(|&id| s.file(id).unwrap().status == FileStatus::Active).unwrap();
    s.cancel_file(one);
    let t0 = Instant::now();
    while s.file(one).unwrap().status == FileStatus::Active && t0.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(s.file(one).unwrap().status, FileStatus::Cancelled);
    s.cancel();
    let t0 = Instant::now();
    assert!(s.wait_idle(Duration::from_secs(3)), "cancel takes effect within one poll interval");
    assert!(t0.elapsed() < Duration::from_secs(2));
    let totals = s.totals();
    assert_eq!(totals.cancelled, 12, "{totals:?} {:?}", s.errors());
    assert_eq!(names(&work).len(), 12, "nothing written");
    assert!(SLOW_STARTED.load(Ordering::SeqCst) - started < 12, "queued files never started");
    // Previews of running jobs reached the session.
    assert!((0..s.len()).any(|i| matches!(s.preview(FileId(i)), Some(PreviewData::Waveform { .. }))));
    // Resume, then cancel again via engine shutdown.
    s.start();
    let start = Instant::now();
    while s.totals().active == 0 && start.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(5));
    }
    engine.shutdown();
    let start = Instant::now();
    while s.totals().active > 0 && start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(s.totals().active, 0, "running jobs observe shutdown");
}

#[test]
fn in_memory_files_and_target_size() {
    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions::default());
    let data = sample(b"LTST", 7, 40);
    let id = s.add_bytes("clip.ltst", data.clone()).unwrap();
    assert!(s.wait_idle(WAIT));
    let (out, ext) = s.output_bytes(id).unwrap();
    assert_eq!(ext, "ltst");
    assert_eq!(rle_decode(&out), data);
    assert!(s.file(id).unwrap().in_memory);
    assert!(s.journal_path().is_none(), "nothing written to disk");

    // MAX SIZE drives the solver for a codec that supports quality search.
    let mut tun = b"LTUN".to_vec();
    tun.resize(100_000, 7);
    s.set_override(Target::Session(Scope::All), "max_size", ParamValue::ByteSize(Some(40_000))).unwrap();
    let id = s.add_bytes("big.ltun", tun).unwrap();
    assert!(s.wait_idle(WAIT));
    let info = s.file(id).unwrap();
    assert_eq!(info.status, FileStatus::Done, "{:?}", info.error);
    assert!(info.size_after <= 40_000, "{}", info.size_after);
    assert!(info.ssim.unwrap() >= 65.0, "never below the perceptual floor");

    // Unreachable without going under the floor → downscale.
    s.set_override(Target::Session(Scope::All), "max_size", ParamValue::ByteSize(Some(5_000))).unwrap();
    let mut tun = b"LTUN".to_vec();
    tun.resize(100_000, 9);
    let id = s.add_bytes("tiny.ltun", tun).unwrap();
    assert!(s.wait_idle(WAIT));
    let info = s.file(id).unwrap();
    assert!(info.size_after <= 5_000, "{info:?}");
    assert!(info.notes.iter().any(|n| n.starts_with("downscaled")), "{:?}", info.notes);

    let id = s.add_bytes("x.unknown", vec![1, 2, 3]).unwrap();
    assert_eq!(s.file(id).unwrap().status, FileStatus::Unsupported);
}

#[test]
fn dedupe_remove_and_explicit_files() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("d");
    let a = write(&work, "sub/a.ltst", &sample(b"LTST", 1, 3));
    write(&work, "sub/b.ltst", &sample(b"LTST", 2, 3));
    write(&work, "c.ltst", &sample(b"LTST", 3, 3));
    let explicit_output = write(&work, "kept.lighter.ltst", &sample(b"LTST", 4, 3));
    let engine = engine(t.path());
    let s = engine.create_session(SessionOptions { auto_start: false, ..SessionOptions::default() });
    s.add_paths([a.clone()]);
    assert!(s.wait_idle(WAIT));
    s.add_paths([work.join("sub"), work.clone(), work.join("sub"), explicit_output.clone()]);
    assert!(s.wait_idle(WAIT));
    s.add_paths([work.clone()]);
    assert!(s.wait_idle(WAIT));
    let mut seen = HashSet::new();
    for i in 0..s.len() {
        if let Some(f) = s.file(FileId(i)) {
            assert!(seen.insert(f.path.clone().unwrap()), "duplicate {}", f.path.unwrap().display());
        }
    }
    assert_eq!(seen.len(), 4, "a, b, c and the explicitly named *.lighter file: {seen:?}");
    assert_eq!(s.totals().queued, 4, "held until start");
    assert_eq!(s.totals().done, 0);

    let c = id_of(&s, "c.ltst");
    assert_eq!(s.remove_files(&[c]), 1);
    assert!(s.file(c).is_none());
    assert!(work.join("c.ltst").exists(), "removing from the session never deletes from disk");
    assert!(s.cells().get(c.0).unwrap().is_hidden());
    s.start();
    assert!(s.wait_idle(WAIT));
    assert_eq!(s.totals().done, 3);
    assert!(!work.join("c.lighter.ltst").exists());
    assert_eq!(std::fs::read(&explicit_output).unwrap(), sample(b"LTST", 4, 3));
    assert!(work.join("kept.lighter (2).ltst").exists());
    assert_eq!(status_of(&s, "a.ltst"), FileStatus::Done);
}

#[test]
fn global_defaults_flow_into_sessions_and_save() {
    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    engine.set_global(Scope::All, "intensity", ParamValue::Enum(2)).unwrap();
    let s = engine.create_session(SessionOptions::default());
    let l = s.lookup(View::Session(Scope::All), "intensity").unwrap();
    assert_eq!(l.value, ParamValue::Enum(2));
    assert!(!l.explicit, "inherited from global");
    engine.set_global_text(Scope::All, "max_size", "2MB").unwrap();
    assert_eq!(s.lookup(View::Session(Scope::All), "max_size").unwrap().value, ParamValue::ByteSize(Some(2_000_000)));
    assert!(engine.set_global(Scope::All, "no_such_key", ParamValue::Bool(true)).is_err());
    engine.save_global().unwrap();
    let text = std::fs::read_to_string(engine.paths().config_file()).unwrap();
    assert!(text.contains("intensity = \"aggressive\"") && text.contains("max_size = \"2MB\""), "{text}");
    assert!(engine.reset_global(Scope::All, Some("max_size")));
    assert_eq!(s.lookup(View::Session(Scope::All), "max_size").unwrap().value, ParamValue::ByteSize(None));
    let mut p = engine.performance();
    p.hw_video_sessions = 3;
    engine.set_performance(p);
    assert_eq!(engine.scheduler().hw_video().capacity(), 3);
}

#[test]
fn host_routes_embedded_media_through_the_registry() {
    use lighter_plugin_sdk::host::{EmbeddedRequest, host, host_installed, with_host};
    use lighter_plugin_sdk::{NullSink, ResolvedConfig};

    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    assert!(host_installed());
    // Codecs reach the services of the engine that runs them, whichever engine installed the
    // process-wide host first.
    let host = with_host(engine.host_services(), host);
    let cfg = ResolvedConfig::new();
    let request = |data: &'static [u8], name: &'static str, allow: bool| -> Option<(String, String, Vec<u8>)> {
        host.compress_embedded(
            EmbeddedRequest { data, name_hint: name, config: &cfg, allow_format_change: allow, ..Default::default() },
            &NullSink,
        )
        .unwrap()
        .map(|r| (r.codec_id, r.extension, r.data))
    };
    let data: &'static [u8] = Box::leak(sample(b"LTST", 2, 20).into_boxed_slice());
    let (codec, ext, out) = request(data, "word/media/image1.ltst", false).unwrap();
    assert_eq!((codec.as_str(), ext.as_str()), ("ltst", "ltst"));
    assert_eq!(rle_decode(&out), data);

    let conv: &'static [u8] = Box::leak(sample(b"LCNV", 2, 20).into_boxed_slice());
    assert!(request(conv, "x.lcnv", false).is_none(), "containers keep the format unless they allow a change");
    assert_eq!(request(conv, "x.lcnv", true).unwrap().1, "lcvx");
    assert!(request(b"LGRW grows", "g.lgrw", false).is_none(), "never larger");
    assert!(request(b"unknown bytes", "u.bin", false).is_none());
    assert!(request(b"", "e.ltst", false).is_none());

    let (a, b) = (host.scratch_dir(), host.scratch_dir());
    assert!(a != b && a.is_dir() && b.is_dir());
    assert!(a.starts_with(engine.paths().scratch_root()), "this engine's scratch area");
    drop(host.acquire_hw_video());
    assert!(host.tool_path("definitely-not-a-bundled-tool").is_none());
}

#[test]
fn embedded_requests_choose_the_format_and_bound_the_size() {
    use lighter_plugin_sdk::common::reserved;
    use lighter_plugin_sdk::host::{EmbeddedRequest, EmbeddedResult};
    use lighter_plugin_sdk::{NullSink, ResolvedConfig};

    let t = tempfile::tempdir().unwrap();
    let engine = engine(t.path());
    let host = engine.host_services();
    let data = sample(b"LFMT", 3, 20);
    let plain = ResolvedConfig::new();
    // A container's own settings that must not reach the embedded codec.
    let container = ResolvedConfig::new()
        .with("max_size", ParamValue::ByteSize(Some(10)))
        .with(reserved::PREVIEW_PX, ParamValue::Number(512.0))
        .with(reserved::MAX_WIDTH, ParamValue::Number(7.0))
        .with(reserved::MAX_HEIGHT, ParamValue::Number(7.0));
    let embed = |request: EmbeddedRequest<'_>| -> Option<EmbeddedResult> {
        host.compress_embedded(request, &NullSink).unwrap()
    };
    let last = || *FMT_SEEN.lock().unwrap().last().unwrap();
    let base = EmbeddedRequest { data: &data, name_hint: "word/media/a.lfmt", config: &plain, ..Default::default() };

    let kept = embed(base).unwrap();
    assert_eq!((kept.extension.as_str(), kept.codec_id.as_str()), ("lfmt", "lfmt"), "the format is kept by default");
    assert_eq!((kept.width, kept.height, kept.ssimulacra2), (Some(800), Some(600), Some(90.0)));
    assert!(kept.data.len() < data.len());

    let converted = embed(EmbeddedRequest { target_format: Some("LFMX"), ..base }).unwrap();
    assert_eq!(converted.extension, "lfmx");
    assert_eq!(embed(EmbeddedRequest { target_format: Some(" lfmt "), ..base }).unwrap().extension, "lfmt");
    assert!(embed(EmbeddedRequest { target_format: Some("webp"), ..base }).is_none(), "a format the codec lacks");
    assert!(
        embed(EmbeddedRequest { target_format: Some("lfmy"), allow_format_change: true, ..base }).is_none(),
        "a codec that writes another format than the one asked for"
    );
    assert_eq!(embed(EmbeddedRequest { allow_format_change: true, ..base }).unwrap().extension, "lfmx");

    let bounded = EmbeddedRequest {
        config: &container,
        max_dimensions: Some((320, 200)),
        preserve_orientation_tag: true,
        ..base
    };
    let small = embed(bounded).unwrap();
    assert_eq!((small.width, small.height), (Some(320), Some(200)));
    let asked = last();
    assert_eq!((asked.max_dimensions, asked.keep_orientation), (Some((320, 200)), true));
    assert!(!asked.preview && !asked.max_size, "the container's size and preview settings stay behind: {asked:?}");
    assert!(embed(EmbeddedRequest { max_dimensions: Some((50, 50)), ..bounded }).is_none(), "too large a result");
    embed(EmbeddedRequest { config: &container, ..base }).unwrap();
    assert_eq!(last().max_dimensions, None, "only the request sets the bound");
}

#[test]
fn session_pause_preserves_progress_and_resumes() {
    use lighter_core::cells::{is_queued_paused, paused_progress};
    use lighter_core::session::RunState;

    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("drop");
    let mut bytes = b"LSLW".to_vec();
    bytes.resize(300, 7);
    let path = write(&work, "pause.lslw", &bytes);
    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    session.add_paths([path]);

    let id = loop {
        if !session.is_empty() {
            let id = FileId(0);
            if let Some(cell) = session.cells().get(id.0)
                && cell.state() == CellState::Active
                && cell.value() >= 4
            {
                break id;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    session.pause(None);
    let paused_at = loop {
        let cell = session.cells().get(id.0).unwrap();
        if session.run_state(None) == Some(RunState::Paused)
            && cell.state() == CellState::Queued
            && is_queued_paused(cell.value())
        {
            break paused_progress(cell.value()).unwrap_or(0);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!((4..100).contains(&paused_at), "paused_at={paused_at}");
    std::thread::sleep(Duration::from_millis(250));
    let still_paused = session.cells().get(id.0).unwrap();
    assert_eq!(still_paused.state(), CellState::Queued);
    assert!(is_queued_paused(still_paused.value()));
    assert_eq!(paused_progress(still_paused.value()).unwrap_or(0), paused_at);

    session.resume(None);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(id).unwrap().status, FileStatus::Done);
}

#[test]
fn cancelled_file_reruns_and_redrops_recreate_deleted_output() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("drop");
    let mut slow = b"LSLW".to_vec();
    slow.resize(300, 3);
    let slow_path = write(&work, "slow.lslw", &slow);
    let fast_path = write(&work, "fast.ltst", &sample(b"LTST", 5, 30));

    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    session.add_paths([slow_path]);
    while session.is_empty() || session.cells().get(0).unwrap().state() != CellState::Active {
        std::thread::sleep(Duration::from_millis(10));
    }
    session.stop(None);
    assert!(session.wait_idle(WAIT));
    let slow_id = id_of(&session, "slow.lslw");
    assert_eq!(session.file(slow_id).unwrap().status, FileStatus::Cancelled);

    session.rerun(&[slow_id]);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(slow_id).unwrap().status, FileStatus::Done);

    let mut slow2 = b"LSLW".to_vec();
    slow2.resize(300, 9);
    let slow2_path = write(&work, "slow2.lslw", &slow2);
    session.add_paths([slow2_path]);
    let deadline = Instant::now() + WAIT;
    let slow2_id = loop {
        if let Some(f) = (0..session.len()).filter_map(|i| session.file(FileId(i))).find(|f| f.name == "slow2.lslw") {
            break f.id;
        }
        assert!(Instant::now() < deadline, "slow2.lslw was not discovered in time");
        std::thread::sleep(Duration::from_millis(10));
    };
    while session.cells().get(slow2_id.0).unwrap().state() != CellState::Active {
        std::thread::sleep(Duration::from_millis(10));
    }
    session.stop(None);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(slow2_id).unwrap().status, FileStatus::Cancelled);

    let mut draft = session.settings_draft();
    draft.set(Target::Session(Scope::All), "intensity", ParamValue::Enum(2)).unwrap();
    let update = draft.take_update().expect("intensity change produces an update");
    let requeued = update.apply();
    assert!(requeued >= 1, "expected stopped file to re-queue, got {requeued}");
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(slow2_id).unwrap().status, FileStatus::Done);

    session.add_paths([fast_path.clone()]);
    assert!(session.wait_idle(WAIT));
    let min_out = work.join("fast.lighter.ltst");
    assert!(min_out.exists());
    std::fs::remove_file(&min_out).unwrap();
    assert!(!min_out.exists());
    session.add_paths([fast_path]);
    assert!(session.wait_idle(WAIT));
    assert!(min_out.exists(), "deleted output must be recreated on re-drop");
}

#[test]
fn output_settings_control_auto_start_suffix_folder_and_file_dates() {
    use lighter_core::config::OutputSettings;
    use lighter_core::session::RunState;
    use std::time::UNIX_EPOCH;

    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("src");
    let custom_out = t.path().join("exported");
    let a = write(&work, "a.ltst", &sample(b"LTST", 2, 30));
    let b = write(&work, "b.ltst", &sample(b"LTST", 4, 30));

    let old_time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for p in [&a, &b] {
        std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(old_time).unwrap();
    }

    let engine = engine(t.path());
    engine
        .set_output_settings(OutputSettings {
            auto_start: false,
            suffix: ".opt".into(),
            folder: custom_out.to_string_lossy().into_owned(),
            preserve_timestamps: false,
        })
        .unwrap();

    let session = engine.create_session(SessionOptions::default());
    session.add_paths([a]);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.run_state(None), Some(RunState::Ready));
    let a_id = id_of(&session, "a.ltst");
    assert_eq!(session.file(a_id).unwrap().status, FileStatus::Queued);
    assert!(!custom_out.join("a.opt.ltst").exists());

    session.rerun(&[a_id]);
    assert!(session.wait_idle(WAIT));
    let out_a = custom_out.join("a.opt.ltst");
    assert!(out_a.exists());
    let modified_a = std::fs::metadata(&out_a).unwrap().modified().unwrap();
    assert!(
        modified_a > UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        "default preserve_timestamps=false should use current timestamps, got {modified_a:?}"
    );

    engine
        .set_output_settings(OutputSettings {
            auto_start: true,
            suffix: ".opt".into(),
            folder: custom_out.to_string_lossy().into_owned(),
            preserve_timestamps: true,
        })
        .unwrap();
    let s2 = engine.create_session(SessionOptions::default());
    s2.add_paths([b]);
    assert!(s2.wait_idle(WAIT));
    let out_b = custom_out.join("b.opt.ltst");
    let modified_b = std::fs::metadata(&out_b).unwrap().modified().unwrap();
    let diff = modified_b.duration_since(old_time).unwrap_or_else(|_| old_time.duration_since(modified_b).unwrap());
    assert!(diff < Duration::from_secs(2), "preserve_timestamps=true should keep source date, diff={diff:?}");
}

#[test]
fn start_pending_restarts_stopped_files_without_re_running_finished() {
    let t = tempfile::tempdir().unwrap();
    let work = t.path().join("batch");
    let fast_path = write(&work, "fast.ltst", &sample(b"LTST", 2, 30));
    let mut slow = b"LSLW".to_vec();
    slow.resize(300, 5);
    let slow_path = write(&work, "slow.lslw", &slow);

    let engine = engine(t.path());
    let session = engine.create_session(SessionOptions::default());
    session.add_paths([fast_path]);
    assert!(session.wait_idle(WAIT));
    let fast_id = id_of(&session, "fast.ltst");
    let fast_out = work.join("fast.lighter.ltst");
    let fast_mtime = std::fs::metadata(&fast_out).unwrap().modified().unwrap();

    session.add_paths([slow_path]);
    let deadline = Instant::now() + WAIT;
    let slow_id = loop {
        if let Some(f) = (0..session.len()).filter_map(|i| session.file(FileId(i))).find(|f| f.name == "slow.lslw") {
            break f.id;
        }
        assert!(Instant::now() < deadline, "slow.lslw was not discovered in time");
        std::thread::sleep(Duration::from_millis(10));
    };
    while session.cells().get(slow_id.0).unwrap().state() != CellState::Active {
        std::thread::sleep(Duration::from_millis(10));
    }
    session.stop(None);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(slow_id).unwrap().status, FileStatus::Cancelled);
    assert_eq!(session.run_state(None), Some(RunState::Stopped));

    session.start_pending(None);
    assert!(session.wait_idle(WAIT));
    assert_eq!(session.file(slow_id).unwrap().status, FileStatus::Done);
    assert_eq!(session.file(fast_id).unwrap().status, FileStatus::Done);
    assert_eq!(std::fs::metadata(&fast_out).unwrap().modified().unwrap(), fast_mtime);
}
