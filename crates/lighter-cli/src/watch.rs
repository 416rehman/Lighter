//! `lighter watch <dir>`: compress files as they arrive or change.
//!
//! - Debounced: a path is taken once it has had no events for [`QUIET`] and its size and
//!   modification time held still between two looks, so files being copied or downloaded are
//!   not read half-written.
//! - Never its own work: Lighter's `*.lighter.*` (or legacy `*.min.*`) outputs and `.lighter.*.tmp` files are ignored by
//!   name, and every file it finished (the original, and the output, also when it replaced the
//!   original) is remembered by identity, so writing results, renaming or moving them inside the
//!   folder never starts another round.
//! - Partial downloads, editor swap files and Office lock files are ignored; the finished file
//!   is taken when it is renamed into place.
//! - A folder created or moved in is walked.
//! - Files already in the folder at start are left alone until their content changes: their
//!   identities are recorded when the watch begins, so a new file beside them, a renamed parent
//!   folder or an attribute change (backup archive bit, cloud sync state) never takes them. A
//!   file created or moved in is new whatever it looks like, also while that record is made.
//! - If the folder disappears (unmounted, renamed), the watch waits for it to come back.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::Metadata;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use clap::ArgMatches;
use lighter_core::files::FileId;
use lighter_core::output::{is_output_name_with_pattern, is_temp_name};
use lighter_core::session::{Session, SessionEvent, SessionOptions};
use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::mpsc;

use crate::Exit;
use crate::batch::absolute;
use crate::console::{Stream, Style, stdout_is_terminal};
use crate::engine::Loaded;
use crate::report::{ReportOptions, Reporter, Tally, is_final};
use crate::settings;

/// No events for this long before a path is looked at.
const QUIET: Duration = Duration::from_millis(900);
/// How often pending paths and the session are checked.
const TICK: Duration = Duration::from_millis(250);
/// How often a missing watch folder is looked for.
const REARM_INTERVAL: Duration = Duration::from_secs(2);

/// Names a file is never taken under: downloads and copies in progress, editor and Office
/// lock files.
const PARTIAL_EXTENSIONS: &[&str] =
    &["crdownload", "part", "partial", "download", "opdownload", "tmp", "temp", "swp", "swx", "!ut", "filepart"];

/// What identifies one file's content without reading it. A rename or move keeps it; a copy or
/// a rewrite changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Identity {
    file: (u64, u64),
    len: u64,
    modified: Option<SystemTime>,
}

impl Identity {
    fn of(meta: &Metadata) -> Identity {
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::MetadataExt;
            (meta.creation_time(), 0)
        };
        #[cfg(not(any(unix, windows)))]
        let file = (0, 0);
        Identity { file, len: meta.len(), modified: meta.modified().ok() }
    }

    /// 8 bytes per remembered file, so a watched tree of a million files costs a few MB.
    fn fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

fn identity(path: &Path) -> Option<Identity> {
    std::fs::metadata(path).ok().filter(Metadata::is_file).map(|m| Identity::of(&m))
}

/// Fingerprints of the files in `root`. A file that arrives while this walk runs may be in it;
/// its create or move event says it is new.
fn baseline(root: &Path, output_pattern: &str) -> HashSet<u64> {
    let mut known = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.as_encoded_bytes().first() == Some(&b'.') {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() && !ignored_name_with_pattern(&name, output_pattern) => {
                    if let Ok(meta) = std::fs::metadata(entry.path()) {
                        known.insert(Identity::of(&meta).fingerprint());
                    }
                }
                _ => {}
            }
        }
    }
    known
}

/// Lighter never takes a file with this name.
#[cfg(test)]
pub fn ignored_name(name: &OsStr) -> bool {
    ignored_name_with_pattern(name, lighter_core::output::DEFAULT_SUFFIX)
}

/// Like [`ignored_name`], using the active output naming pattern.
pub fn ignored_name_with_pattern(name: &OsStr, output_pattern: &str) -> bool {
    let bytes = name.as_encoded_bytes();
    if bytes.is_empty() || bytes[0] == b'.' || is_output_name_with_pattern(bytes, output_pattern) || is_temp_name(bytes)
    {
        return true;
    }
    if bytes.starts_with(b"~$") || bytes.starts_with(b".#") || bytes.ends_with(b"~") {
        return true;
    }
    if bytes.starts_with(b"#") && bytes.ends_with(b"#") {
        return true;
    }
    let lower = name.to_string_lossy().to_ascii_lowercase();
    lower.rsplit_once('.').is_some_and(|(_, ext)| PARTIAL_EXTENSIONS.contains(&ext))
}

/// True when any component below `root` is hidden (a dot folder such as `.git`).
fn in_hidden_folder(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).ok().is_some_and(|rel| {
        let mut parts: Vec<_> = rel.components().collect();
        parts.pop();
        parts.iter().any(|c| c.as_os_str().as_encoded_bytes().first() == Some(&b'.'))
    })
}

struct Candidate {
    last_event: Instant,
    seen: Option<Identity>,
    /// Created or moved in since the watch began, so not one of the files found at start.
    arrived: bool,
}

/// A path handed to the session.
struct InFlight {
    /// Its session id once the session has taken it.
    id: Option<FileId>,
    /// The content handed over. Remembered when the file finishes even if the file was moved
    /// or renamed by then, and it is what an undo puts back.
    handed: Identity,
}

struct WatchState {
    root: PathBuf,
    output_pattern: String,
    session: Session,
    events: tokio::sync::broadcast::Receiver<SessionEvent>,
    reporter: Reporter,
    pending: HashMap<PathBuf, Candidate>,
    /// Paths handed to the session and not finished yet.
    in_flight: HashMap<PathBuf, InFlight>,
    /// Session ids of paths that finished (re-added after a change).
    finished: HashMap<PathBuf, FileId>,
    /// Fingerprints of the files present when the watch began.
    baseline: HashSet<u64>,
    /// Fingerprints of content never to take: originals Lighter finished and the outputs it
    /// wrote.
    known: HashSet<u64>,
}

impl WatchState {
    fn event(&mut self, event: Event) {
        let now = Instant::now();
        let relevant = match event.kind {
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any | EventKind::Other => true,
            EventKind::Remove(_) => {
                for p in &event.paths {
                    self.pending.remove(p);
                }
                false
            }
            EventKind::Access(_) => false,
        };
        if !relevant {
            return;
        }
        // Only a folder that was created or moved in can bring files without events of their
        // own. Windows reports every change inside a folder as a change of the folder itself;
        // walking it then would queue all of its files on each new arrival.
        let brings_folders = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both | RenameMode::Any))
        );
        // A rename keeps a file's identity, so a file renamed inside the folder is still found
        // in the baseline; a created one is new even when the baseline walk saw it.
        let arrived = matches!(event.kind, EventKind::Create(_));
        let paths: Vec<PathBuf> = match event.kind {
            // Both paths of a rename: only the new name can hold a file now.
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => event.paths.last().cloned().into_iter().collect(),
            EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                for p in &event.paths {
                    self.pending.remove(p);
                }
                return;
            }
            _ => event.paths,
        };
        for path in paths {
            if path.is_dir() {
                if brings_folders && !in_hidden_folder(&self.root, &path.join("x")) {
                    self.walk_in(&path, now);
                }
                continue;
            }
            self.consider(path, now, arrived);
        }
    }

    fn consider(&mut self, path: PathBuf, now: Instant, arrived: bool) {
        let Some(name) = path.file_name() else { return };
        if ignored_name_with_pattern(name, &self.output_pattern)
            || in_hidden_folder(&self.root, &path)
            || !path.starts_with(&self.root)
        {
            return;
        }
        let entry = self.pending.entry(path).or_insert(Candidate { last_event: now, seen: None, arrived });
        entry.last_event = now;
        entry.arrived |= arrived;
    }

    fn walk_in(&mut self, dir: &Path, now: Instant) {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.as_encoded_bytes().first() == Some(&b'.') {
                    continue;
                }
                match entry.file_type() {
                    Ok(t) if t.is_dir() => stack.push(entry.path()),
                    Ok(t) if t.is_file() => self.consider(entry.path(), now, false),
                    _ => {}
                }
            }
        }
    }

    /// Hands paths that have settled to the session.
    fn promote(&mut self, now: Instant) {
        let mut ready = Vec::new();
        let mut gone = Vec::new();
        for (path, c) in self.pending.iter_mut() {
            if now.duration_since(c.last_event) < QUIET || self.in_flight.contains_key(path) {
                continue;
            }
            let current = identity(path);
            let Some(current) = current else {
                gone.push(path.clone());
                continue;
            };
            if c.seen != Some(current) {
                // Still changing (or first look): look again after another quiet period.
                c.seen = Some(current);
                c.last_event = now;
                continue;
            }
            let print = current.fingerprint();
            if self.known.contains(&print) || (!c.arrived && self.baseline.contains(&print)) {
                gone.push(path.clone());
                continue;
            }
            // An output written under another name (format change with --overwrite) lands next
            // to a file still in flight: wait for that file to finish and identify its output.
            let stem = path.file_stem().map(|s| s.to_os_string());
            let sibling_busy = self
                .in_flight
                .keys()
                .any(|p| p.parent() == path.parent() && p.file_stem().map(|s| s.to_os_string()) == stem);
            if sibling_busy {
                continue;
            }
            ready.push((path.clone(), current));
        }
        for p in gone {
            self.pending.remove(&p);
        }
        if ready.is_empty() {
            return;
        }
        let mut stale = Vec::new();
        let mut paths = Vec::with_capacity(ready.len());
        for (p, handed) in ready {
            self.pending.remove(&p);
            if let Some(old) = self.finished.remove(&p) {
                stale.push(old);
            }
            self.in_flight.insert(p.clone(), InFlight { id: None, handed });
            paths.push(p);
        }
        if !stale.is_empty() {
            self.session.remove_files(&stale);
        }
        self.session.add_paths(paths);
    }

    /// Handles one session event as soon as it arrives, so a file is remembered before anyone
    /// has time to rename or move it or its output.
    fn session_event(&mut self, event: SessionEvent, tally: &mut Tally) {
        match event {
            SessionEvent::FilesAdded { first, count } => {
                for i in first.0..first.0 + count {
                    let id = FileId(i);
                    if let Some(p) = self.session.path(id)
                        && let Some(slot) = self.in_flight.get_mut(&p)
                    {
                        slot.id = Some(id);
                    }
                }
            }
            SessionEvent::FileFinished { file, status } if is_final(status) => self.finish(file, tally),
            _ => {}
        }
    }

    fn pump(&mut self, tally: &mut Tally) {
        let mut lagged = false;
        loop {
            match self.events.try_recv() {
                Ok(event) => self.session_event(event, tally),
                Err(TryRecvError::Lagged(_)) => lagged = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if lagged || self.session.is_idle() {
            self.settle(tally);
        }
    }

    fn finish(&mut self, id: FileId, tally: &mut Tally) {
        let Some(info) = self.session.file(id) else { return };
        if !is_final(info.status) {
            return;
        }
        let Some(path) = info.path.clone() else { return };
        let Some(flight) = self.in_flight.remove(&path) else { return };
        // The content read, not what the path holds now: a file rewritten while it was being
        // compressed is new content and is taken again.
        self.known.insert(flight.handed.fingerprint());
        if let Some(out) = &info.output
            && let Some(i) = identity(out)
        {
            self.known.insert(i.fingerprint());
        }
        self.finished.insert(path, id);
        let mut one = lighter_core::session::Totals::default();
        let before = info.size_before;
        match info.status {
            lighter_core::files::FileStatus::Done => {
                one.done = 1;
                one.bytes_before = before;
                one.bytes_after = info.size_after;
            }
            lighter_core::files::FileStatus::Optimal => {
                one.optimal = 1;
                one.bytes_before = before;
                one.bytes_after = before;
            }
            lighter_core::files::FileStatus::Failed => {
                one.failed = 1;
                one.bytes_before = before;
                one.bytes_after = before;
            }
            lighter_core::files::FileStatus::Unsupported => one.unsupported = 1,
            _ => one.cancelled = 1,
        }
        tally.add(&one);
        if info.status != lighter_core::files::FileStatus::Unsupported || self.reporter.options().json {
            self.reporter.file(&info);
        }
    }

    /// Finishes paths whose events were missed (lag) or that finished without an event.
    fn settle(&mut self, tally: &mut Tally) {
        let ids: Vec<FileId> = self.in_flight.values().filter_map(|f| f.id).collect();
        for id in ids {
            if self.session.file(id).is_some_and(|i| is_final(i.status)) {
                self.finish(id, tally);
            }
        }
        // Paths the session never took (vanished before discovery, or a duplicate).
        if self.session.is_idle() {
            self.in_flight.retain(|_, f| f.id.is_some());
        }
    }
}

fn start_watcher(root: &Path, tx: mpsc::UnboundedSender<notify::Result<Event>>) -> notify::Result<impl Watcher> {
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(watcher)
}

pub async fn run(loaded: Loaded, matches: &ArgMatches) -> Exit {
    let Some(dir) = matches.get_one::<PathBuf>("dir") else { return crate::fail("give a folder to watch") };
    let root = absolute(dir);
    if !root.is_dir() {
        return crate::fail(format!("{} is not a folder", root.display()));
    }
    let overrides = match settings::from_matches(matches, &loaded.schema, &loaded.registry) {
        Ok(o) => o,
        Err(e) => return crate::fail(e),
    };
    let report = ReportOptions {
        json: matches.get_flag("json"),
        silent: matches.get_flag("silent"),
        to_stderr: false,
        timestamps: true,
    };
    let started = match loaded.start() {
        Ok(s) => s,
        Err(e) => return crate::fail(format!("{e:#}")),
    };
    started.warn(report.silent || report.json);
    let engine = started.engine.clone();
    let output_pattern = engine.output_settings().suffix;
    let session = engine.create_session(SessionOptions::default());
    session.set_auto_start(true);
    if let Err(e) = settings::apply(&session, &overrides) {
        return crate::fail(e);
    }

    // Events from here on are queued while the files already there are recorded.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut watcher = match start_watcher(&root, tx.clone()) {
        Ok(w) => Some(w),
        Err(e) => return crate::fail(format!("cannot watch {}: {e}", root.display())),
    };
    let style = Style::for_stream(stdout_is_terminal(), Stream::Stdout);
    if !report.json && !report.silent {
        println!(
            "{}",
            style.muted(&format!(
                "Watching {} for new and changed files \u{b7} Ctrl+C to stop",
                lighter_core::paths::display_path(&root).display()
            ))
        );
    }
    let mut ctrl_c = std::pin::pin!(tokio::signal::ctrl_c());
    let walk_root = root.clone();
    let walk_pattern = output_pattern.clone();
    let baseline = tokio::select! {
        walked = tokio::task::spawn_blocking(move || baseline(&walk_root, &walk_pattern)) => walked.unwrap_or_default(),
        _ = &mut ctrl_c => {
            engine.shutdown();
            return Exit::Ok;
        }
    };

    let events = session.subscribe();
    let mut state = WatchState {
        root: root.clone(),
        output_pattern,
        session,
        events,
        reporter: Reporter::new(Arc::clone(engine.registry()), report),
        pending: HashMap::new(),
        in_flight: HashMap::new(),
        finished: HashMap::new(),
        baseline,
        known: HashSet::new(),
    };
    let begun = Instant::now();
    let mut tally = Tally::default();
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rearm = Instant::now();
    let mut session_open = true;
    loop {
        tokio::select! {
            Some(res) = rx.recv() => match res {
                Ok(event) => state.event(event),
                Err(e) => state.reporter.note(&format!("watch: {e}")),
            },
            received = state.events.recv(), if session_open => match received {
                Ok(event) => state.session_event(event, &mut tally),
                Err(RecvError::Lagged(_)) => state.settle(&mut tally),
                // The tick still settles whatever finishes.
                Err(RecvError::Closed) => session_open = false,
            },
            _ = ticker.tick() => {
                let now = Instant::now();
                if watcher.is_some() && !root.is_dir() {
                    watcher = None;
                    state.reporter.note(&format!("{} is gone; waiting for it to come back", root.display()));
                }
                if watcher.is_none() && now.duration_since(last_rearm) >= REARM_INTERVAL {
                    last_rearm = now;
                    if root.is_dir() && let Ok(w) = start_watcher(&root, tx.clone()) {
                        watcher = Some(w);
                        state.reporter.note(&format!("watching {} again", root.display()));
                    }
                }
                state.promote(now);
                state.pump(&mut tally);
                state.reporter.flush();
            }
            _ = &mut ctrl_c => break,
        }
    }
    drop(watcher);
    state.session.cancel();
    state.pump(&mut tally);
    state.reporter.summary(&tally, begun.elapsed(), &[], false, false);
    engine.shutdown();
    Exit::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_outputs_temp_and_partial_files() {
        for name in [
            "photo.lighter.jpg",
            "photo.min.jpg",
            ".lighter.0123456789abcdef0123456789abcdef0123.tmp",
            "video.mp4.crdownload",
            "movie.part",
            "~$report.docx",
            ".hidden.png",
            "notes.txt~",
            ".#draft.md",
            "#draft.md#",
        ] {
            assert!(ignored_name(OsStr::new(name)), "{name}");
        }
        for name in ["photo.jpg", "report.pdf", "song.flac", "archive.tar.gz"] {
            assert!(!ignored_name(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn hidden_folders_are_skipped() {
        let root = Path::new("/w");
        assert!(in_hidden_folder(root, Path::new("/w/.git/objects/a.png")));
        assert!(!in_hidden_folder(root, Path::new("/w/photos/a.png")));
    }

    #[test]
    fn baseline_holds_the_files_present_at_start() {
        let scratch = std::env::var_os("LIGHTER_TEST_SCRATCH").map_or_else(std::env::temp_dir, PathBuf::from);
        std::fs::create_dir_all(&scratch).unwrap();
        let dir = tempfile::Builder::new().prefix("baseline-").tempdir_in(&scratch).unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        for (rel, body) in [
            ("a.json", "{}"),
            ("sub/deeper/b.png", "png"),
            (".git/c.json", "{}"),
            ("d.lighter.json", "{}"),
            ("legacy.min.json", "{}"),
        ] {
            std::fs::write(root.join(rel), body).unwrap();
        }

        let known = baseline(root, lighter_core::output::DEFAULT_SUFFIX);
        let print = |rel: &str| identity(&root.join(rel)).unwrap().fingerprint();
        assert!(known.contains(&print("a.json")));
        assert!(known.contains(&print("sub/deeper/b.png")));
        assert_eq!(known.len(), 2, "hidden folders and Lighter's outputs are not recorded");

        // A rename inside the folder keeps the identity.
        std::fs::rename(root.join("sub"), root.join("moved")).unwrap();
        assert!(known.contains(&print("moved/deeper/b.png")));

        // Rewriting a recorded file gives it another identity.
        std::fs::write(root.join("a.json"), "{\"changed\":true}").unwrap();
        assert!(!known.contains(&print("a.json")));
    }
}
