//! Server state and web sessions: a core [`Session`] plus the uploads it runs on, in upload
//! order, and everything the page reads about them (cells, totals, results, downloads).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lighter_core::cells::{Cell, CellState, CellUpdate, FINAL_ERROR, FINAL_HIDDEN, FINAL_OPTIMAL, luma_hash};
use lighter_core::files::{FileId, FileStatus};
use lighter_core::session::{Engine, NO_GROUP, Session};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::disk::{self, TempRoot};
use crate::error::ApiError;
use crate::names::output_name;
use crate::security::Token;
use crate::settings::{FileOverrides, SessionSettings};
use crate::{Limits, ServeOptions};

/// Expired sessions are looked for four times per TTL, between once a second and twice a minute.
fn sweep_interval(ttl: Duration) -> Duration {
    (ttl / 4).clamp(Duration::from_secs(1), Duration::from_secs(30))
}
/// Sessions up to this size get per-file `results` and `files` in the summary.
pub(crate) const SMALL_SESSION: u32 = 100;
/// How long deleting a session waits for its cancelled jobs to stop.
const STOP_WAIT: Duration = Duration::from_secs(2);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything the handlers share.
pub(crate) struct AppState {
    pub engine: Engine,
    pub auth: Option<Token>,
    /// Bound to loopback: only loopback `Host` names are served.
    pub loopback: bool,
    pub limits: Limits,
    pub temp_path: PathBuf,
    temp: Mutex<Option<TempRoot>>,
    pub sessions: Store,
    /// Turns true once shutdown starts; WebSockets close and new uploads are refused.
    pub stopping: watch::Sender<bool>,
    /// Group shown for files no codec recognised (the page groups unknown types as misc).
    pub misc_group: u8,
    /// `/notices.txt` ([`crate::ServeOptions::notices`]).
    pub notices: Option<PathBuf>,
}

impl AppState {
    pub fn new(options: ServeOptions, temp: TempRoot, loopback: bool) -> AppState {
        let registry = options.engine.registry();
        let misc_group = registry
            .group_by_id(lighter_plugin_sdk::groups::MISC)
            .or_else(|| registry.groups().last())
            .map_or(0, |g| g.index);
        AppState {
            auth: options.auth_token.as_deref().map(Token::new),
            loopback,
            limits: options.limits,
            temp_path: temp.path().to_path_buf(),
            temp: Mutex::new(Some(temp)),
            sessions: Store::default(),
            stopping: watch::Sender::new(false),
            misc_group,
            notices: options.notices,
            engine: options.engine,
        }
    }

    pub fn begin_shutdown(&self) {
        self.stopping.send_replace(true);
    }

    pub fn is_stopping(&self) -> bool {
        *self.stopping.borrow()
    }

    /// Cancels every session and deletes the upload folder.
    pub async fn close_all(&self) {
        self.begin_shutdown();
        let all = self.sessions.drain();
        let temp = lock(&self.temp).take();
        let _ = tokio::task::spawn_blocking(move || {
            // Stop every session first, so their jobs wind down together.
            for s in &all {
                s.core.cancel();
            }
            for s in &all {
                s.delete_files();
            }
            drop(all);
            if let Some(mut t) = temp {
                t.remove();
            }
        })
        .await;
    }

    /// A stored session by id (counts as activity for expiry).
    pub fn session(&self, id: &str) -> Result<Arc<WebSession>, ApiError> {
        self.sessions.get(id).ok_or_else(ApiError::session_not_found)
    }

    /// Makes room for `need` more bytes on the temp volume plus the configured reserve, evicting
    /// settled sessions nobody watches (least recently used first).
    pub async fn ensure_space(&self, need: u64) -> Result<(), ApiError> {
        loop {
            let free = match disk::free_space(&self.temp_path) {
                Ok(f) => f,
                Err(e) => {
                    tracing::debug!(error = %e, "free space unknown");
                    return Ok(());
                }
            };
            let want = need.saturating_add(self.limits.min_free_disk_bytes);
            if free >= want {
                return Ok(());
            }
            match self.sessions.evict_one() {
                Some(s) => {
                    let _ = tokio::task::spawn_blocking(move || s.delete_files()).await;
                }
                None => {
                    return Err(ApiError::disk_full(format!(
                        "{} free, {} needed",
                        crate::names::format_bytes(free.saturating_sub(self.limits.min_free_disk_bytes)),
                        crate::names::format_bytes(need)
                    )));
                }
            }
        }
    }
}

/// Deletes expired sessions until the server stops.
pub(crate) async fn maintenance(state: Arc<AppState>) {
    let mut stopping = state.stopping.subscribe();
    loop {
        tokio::select! {
            () = tokio::time::sleep(sweep_interval(state.limits.session_ttl)) => {}
            _ = stopping.wait_for(|s| *s) => return,
        }
        let expired = state.sessions.expired(state.limits.session_ttl);
        if !expired.is_empty() {
            tracing::debug!(sessions = expired.len(), "expiring idle sessions");
            let _ = tokio::task::spawn_blocking(move || {
                for s in &expired {
                    s.delete_files();
                }
            })
            .await;
        }
    }
}

/// Stored sessions plus the slots uploads in progress have reserved.
#[derive(Default)]
pub(crate) struct Store {
    map: Mutex<HashMap<String, Arc<WebSession>>>,
    reserved: AtomicUsize,
}

/// A session slot held by an upload until its session is stored (or the upload fails).
pub(crate) struct Slot<'a>(&'a Store);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Store {
    pub fn get(&self, id: &str) -> Option<Arc<WebSession>> {
        let s = lock(&self.map).get(id).cloned()?;
        s.touch();
        Some(s)
    }

    pub fn insert(&self, s: Arc<WebSession>) {
        lock(&self.map).insert(s.id.clone(), s);
    }

    fn drain(&self) -> Vec<Arc<WebSession>> {
        let all: Vec<_> = lock(&self.map).drain().map(|(_, s)| s).collect();
        for s in &all {
            s.closed.send_replace(true);
        }
        all
    }

    /// Reserves a slot for a new session, evicting the least recently used settled session nobody
    /// watches when all `max` are taken.
    pub async fn reserve(&self, max: usize) -> Result<Slot<'_>, ApiError> {
        loop {
            {
                let map = lock(&self.map);
                if map.len() + self.reserved.load(Ordering::Acquire) < max.max(1) {
                    self.reserved.fetch_add(1, Ordering::AcqRel);
                    return Ok(Slot(self));
                }
            }
            match self.evict_one() {
                Some(s) => {
                    let _ = tokio::task::spawn_blocking(move || s.delete_files()).await;
                }
                None => {
                    return Err(ApiError::new(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        format!("The server is busy with {max} sessions; try again when one finishes"),
                    ));
                }
            }
        }
    }

    /// Removes the least recently used session that is settled and has no open socket.
    fn evict_one(&self) -> Option<Arc<WebSession>> {
        let mut map = lock(&self.map);
        let id = map.values().filter(|s| s.evictable()).min_by_key(|s| *lock(&s.last_access)).map(|s| s.id.clone())?;
        let s = map.remove(&id)?;
        s.closed.send_replace(true);
        tracing::debug!(session = %id, "evicted to make room");
        Some(s)
    }

    fn expired(&self, ttl: Duration) -> Vec<Arc<WebSession>> {
        let mut map = lock(&self.map);
        let now = Instant::now();
        let ids: Vec<String> = map
            .values()
            .filter(|s| s.evictable() && now.duration_since(*lock(&s.last_access)) >= ttl)
            .map(|s| s.id.clone())
            .collect();
        ids.iter()
            .filter_map(|id| map.remove(id))
            .inspect(|s| {
                s.closed.send_replace(true);
            })
            .collect()
    }
}

/// One upload as the client sent it. Where it was written follows from its index and name
/// ([`crate::upload::upload_path`]), so no path is kept per file.
#[derive(Debug, Clone)]
pub(crate) struct FileEntry {
    /// The client's name (display form, see `names::display_name`).
    pub name: String,
    pub size: u64,
}

/// Upload index ↔ core file id. They match unless the core could not add an upload.
#[derive(Debug, Default)]
pub(crate) struct FileMap {
    fid_of: Vec<Option<FileId>>,
    index_of: Vec<u32>,
}

impl FileMap {
    /// Uploads live in `<session>/<index>/<name>`, so the folder name gives the index back.
    pub fn build(core: &Session, count: u32) -> FileMap {
        let len = core.len();
        let mut map = FileMap { fid_of: vec![None; count as usize], index_of: vec![u32::MAX; len as usize] };
        for fid in 0..len {
            let Some(path) = core.path(FileId(fid)) else { continue };
            let index =
                path.parent().and_then(Path::file_name).and_then(|n| n.to_str()).and_then(|n| n.parse::<u32>().ok());
            if let Some(i) = index.filter(|&i| i < count)
                && map.fid_of[i as usize].is_none()
            {
                map.fid_of[i as usize] = Some(FileId(fid));
                map.index_of[fid as usize] = i;
            }
        }
        map
    }

    pub fn fid(&self, index: u32) -> Option<FileId> {
        self.fid_of.get(index as usize).copied().flatten()
    }

    pub fn index(&self, fid: u32) -> Option<u32> {
        self.index_of.get(fid as usize).copied().filter(|&i| i != u32::MAX)
    }

    pub fn missing(&self) -> usize {
        self.fid_of.iter().filter(|f| f.is_none()).count()
    }
}

/// Per-group sums for totals and the summary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupTally {
    pub count: u32,
    pub in_total: u64,
    pub in_done: u64,
    pub out_done: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Tally {
    /// Uploads, removed ones included (indices stay those of the upload).
    pub count: u32,
    /// Files the page took out (`PUT /removed`); every other figure leaves them out.
    pub removed: u32,
    pub done: u32,
    pub errors: u32,
    pub downloadable: u32,
    pub in_total: u64,
    pub in_done: u64,
    pub out_done: u64,
    pub groups: BTreeMap<u8, GroupTally>,
}

/// Where a file's result can be read from.
pub(crate) enum Download {
    Ready { path: PathBuf, name: String },
    Pending,
    Failed(String),
}

/// A session of the web API.
pub(crate) struct WebSession {
    pub id: String,
    pub core: Session,
    dir: PathBuf,
    pub files: Vec<FileEntry>,
    map: FileMap,
    misc_group: u8,
    /// Upload finished and the core was told to run (held sessions start after file overrides).
    started: AtomicBool,
    cancelled: AtomicBool,
    deleted: AtomicBool,
    last_access: Mutex<Instant>,
    /// Open sockets and downloads: a session someone watches or reads is never evicted.
    watchers: AtomicUsize,
    /// Turns true when the session is removed from the store; open sockets close.
    pub closed: watch::Sender<bool>,
    /// The settings last applied, so `/apply` changes only what differs. Held by the task that
    /// starts a session with per-file overrides until it has started it.
    pub applied: Arc<tokio::sync::Mutex<(SessionSettings, FileOverrides)>>,
    /// Uploads the page took out of the session (`PUT /removed`, the slab's `Delete`). They keep
    /// running and keep their results, so putting them back (`Ctrl+Z`) is instant, but the totals
    /// and the archive leave them out.
    removed: Mutex<Vec<bool>>,
}

impl WebSession {
    pub fn new(
        core: Session,
        dir: PathBuf,
        files: Vec<FileEntry>,
        misc_group: u8,
        settings: SessionSettings,
        overrides: FileOverrides,
    ) -> WebSession {
        let map = FileMap::build(&core, files.len() as u32);
        if map.missing() > 0 {
            tracing::warn!(session = %core.id(), missing = map.missing(), "some uploads could not be added");
        }
        WebSession {
            id: core.id().to_owned(),
            core,
            dir,
            files,
            map,
            misc_group,
            started: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
            last_access: Mutex::new(Instant::now()),
            watchers: AtomicUsize::new(0),
            closed: watch::Sender::new(false),
            applied: Arc::new(tokio::sync::Mutex::new((settings, overrides))),
            removed: Mutex::new(Vec::new()),
        }
    }

    pub fn count(&self) -> u32 {
        self.files.len() as u32
    }

    pub fn fid(&self, index: u32) -> Option<FileId> {
        self.map.fid(index)
    }

    pub fn touch(&self) {
        *lock(&self.last_access) = Instant::now();
    }

    pub fn mark_started(&self) {
        self.started.store(true, Ordering::Release);
    }

    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// `DELETE`: stops everything that has not finished. Blocking.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.core.cancel();
        self.mark_started();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Nothing runs or waits: every file is finished (or the session was cancelled).
    pub fn is_settled(&self) -> bool {
        self.is_started() && self.core.is_idle()
    }

    fn evictable(&self) -> bool {
        self.is_settled() && self.watchers.load(Ordering::Acquire) == 0
    }

    /// Counts an open socket or download for as long as the guard lives: the session is neither
    /// evicted nor expired meanwhile, so a long download is never cut short by its files going.
    pub fn attach(self: &Arc<Self>) -> WatchGuard {
        self.watchers.fetch_add(1, Ordering::AcqRel);
        WatchGuard(Arc::clone(self))
    }

    /// Where upload `index` was written.
    pub fn upload_path(&self, index: u32) -> PathBuf {
        crate::upload::upload_path(&self.dir, index, &self.files[index as usize].name)
    }

    /// Replaces the set of removed uploads; returns how many are removed now.
    pub fn set_removed(&self, indices: &[u32]) -> u32 {
        let mut flags = vec![false; self.files.len()];
        for &i in indices {
            if let Some(f) = flags.get_mut(i as usize) {
                *f = true;
            }
        }
        let n = flags.iter().filter(|&&f| f).count() as u32;
        *lock(&self.removed) = if n == 0 { Vec::new() } else { flags };
        n
    }

    pub fn is_removed(&self, index: u32) -> bool {
        lock(&self.removed).get(index as usize).copied().unwrap_or(false)
    }

    /// Removed uploads in index order.
    pub fn removed_indices(&self) -> Vec<u32> {
        lock(&self.removed).iter().enumerate().filter(|(_, f)| **f).map(|(i, _)| i as u32).collect()
    }

    /// Files found but not identified yet (changes whenever identification moves on).
    pub fn discovered(&self) -> u64 {
        self.core.totals().discovered
    }

    /// Cancels the core session and deletes the uploads, the results and the session's undo
    /// journal (results of the web API are never undone). Blocking; idempotent.
    pub fn delete_files(&self) {
        if self.deleted.swap(true, Ordering::AcqRel) {
            return;
        }
        discard_now(&self.core, &self.dir);
    }

    // ---- cells ----------------------------------------------------------------------------

    /// A cell as the page reads it: files no codec recognised are errors (the desktop hides them),
    /// files not identified yet are queued, and files without a group show as misc.
    fn wire_cell(&self, fid: FileId, packed: u32) -> u32 {
        let mut c = Cell(packed);
        if c.group() == NO_GROUP {
            c = c.with_group(self.misc_group);
        }
        if c.state() == CellState::Final && c.value() == FINAL_HIDDEN {
            let status = self.core.file(fid).map(|f| f.status);
            c = match status {
                Some(FileStatus::Discovered) => c.with_state(CellState::Queued, 0),
                _ => c.with_value(FINAL_ERROR),
            };
        }
        c.0
    }

    fn missing_cell(&self, index: u32) -> u32 {
        let luma = luma_hash(self.files[index as usize].name.as_bytes());
        Cell::pack(self.misc_group, CellState::Final, false, FINAL_ERROR, luma, 0).0
    }

    /// Every cell in upload order (`buf` is scratch space for the core's snapshot).
    pub fn wire_snapshot(&self, buf: &mut Vec<u32>) -> Vec<u32> {
        self.core.cells().snapshot_into(buf);
        (0..self.count())
            .map(|i| match self.map.fid(i) {
                Some(fid) => buf.get(fid.0 as usize).map_or_else(|| self.missing_cell(i), |&c| self.wire_cell(fid, c)),
                None => self.missing_cell(i),
            })
            .collect()
    }

    /// Upload indices of files with an unknown extension still being identified, from the raw
    /// cells `wire_snapshot` left in `buf`. The core publishes no cell change when such a file
    /// turns out unsupported (it was drawn hidden all along), so sockets poll these few.
    pub fn unidentified(&self, buf: &[u32]) -> Vec<u32> {
        buf.iter()
            .enumerate()
            .filter(|&(_, &raw)| Cell(raw).group() == NO_GROUP && Cell(raw).is_hidden())
            .filter(|&(fid, _)| self.core.file(FileId(fid as u32)).is_some_and(|f| f.status == FileStatus::Discovered))
            .filter_map(|(fid, _)| self.map.index(fid as u32))
            .collect()
    }

    /// A core update as `(upload index, wire cell)`.
    pub fn wire_update(&self, u: CellUpdate) -> Option<(u32, u32)> {
        let index = self.map.index(u.index)?;
        Some((index, self.wire_cell(FileId(u.index), u.packed)))
    }

    // ---- results ---------------------------------------------------------------------------

    /// Output size and name of a finished file (optimal files come back unchanged).
    pub fn result(&self, index: u32, cell: u32) -> Option<(u64, String)> {
        let c = Cell(cell);
        let entry = &self.files[index as usize];
        match c.state() {
            CellState::Done => {
                let info = self.core.file(self.map.fid(index)?)?;
                Some((info.size_after, output_name(&entry.name, info.output_extension.as_deref())))
            }
            CellState::Final if c.value() == FINAL_OPTIMAL => Some((entry.size, entry.name.clone())),
            _ => None,
        }
    }

    /// SSIMULACRA2 of a finished file's output against its upload, when the codec scored it;
    /// an optimal file comes back unchanged, so it scores 100.
    pub fn ssim(&self, index: u32, cell: u32) -> Option<f32> {
        let c = Cell(cell);
        match c.state() {
            CellState::Done => self.core.file(self.map.fid(index)?)?.ssim,
            CellState::Final if c.value() == FINAL_OPTIMAL => Some(100.0),
            _ => None,
        }
    }

    fn error_of(&self, index: u32) -> String {
        let Some(info) = self.map.fid(index).and_then(|f| self.core.file(f)) else {
            return "The upload could not be read".to_owned();
        };
        match (info.status, info.error) {
            (_, Some(e)) => e,
            (FileStatus::Unsupported, None) => "Not a format Lighter compresses".to_owned(),
            (FileStatus::Cancelled, None) => "Cancelled".to_owned(),
            _ => "Failed".to_owned(),
        }
    }

    /// One `files[]` entry of the summary and the file listing.
    pub fn file_json(&self, index: u32, cell: u32) -> Value {
        let c = Cell(cell);
        let entry = &self.files[index as usize];
        let mut v = json!({
            "index": index,
            "name": entry.name,
            "group": c.group(),
            "in": entry.size,
            "state": c.state() as u8,
            "error": Value::Null,
        });
        if let Some((out, output)) = self.result(index, cell) {
            v["out"] = json!(out);
            v["output"] = json!(output);
            if let Some(score) = self.ssim(index, cell) {
                v["ssim"] = json!(round_score(score));
            }
        }
        if c.state() == CellState::Final && c.value() == FINAL_ERROR {
            v["error"] = json!(self.error_of(index));
        }
        if let Some(info) = self.map.fid(index).and_then(|f| self.core.file(f))
            && !info.notes.is_empty()
        {
            v["notes"] = json!(info.notes);
        }
        v
    }

    /// One cell as the page reads it.
    pub fn cell_at(&self, index: u32) -> u32 {
        match self.map.fid(index) {
            Some(fid) => {
                self.core.cells().get(fid.0).map_or_else(|| self.missing_cell(index), |c| self.wire_cell(fid, c.0))
            }
            None => self.missing_cell(index),
        }
    }

    pub fn download(&self, index: u32) -> Download {
        let cell = self.cell_at(index);
        let c = Cell(cell);
        let entry = &self.files[index as usize];
        match c.state() {
            CellState::Done => {
                let info = self.map.fid(index).and_then(|f| self.core.file(f));
                match info.and_then(|i| i.output.clone().map(|p| (p, i))) {
                    Some((path, info)) => {
                        Download::Ready { path, name: output_name(&entry.name, info.output_extension.as_deref()) }
                    }
                    None => Download::Pending,
                }
            }
            CellState::Final if c.value() == FINAL_OPTIMAL => {
                Download::Ready { path: self.upload_path(index), name: entry.name.clone() }
            }
            CellState::Final => Download::Failed(self.error_of(index)),
            _ => Download::Pending,
        }
    }

    // ---- totals ----------------------------------------------------------------------------

    pub fn tally(&self, cells: &[u32]) -> Tally {
        let mut t = Tally { count: self.count(), ..Tally::default() };
        let removed = lock(&self.removed).clone();
        // What removed files saved, per group: the core's group totals still count them.
        let mut removed_saved: BTreeMap<u8, u64> = BTreeMap::new();
        for (i, &cell) in cells.iter().enumerate() {
            let c = Cell(cell);
            let size = self.files[i].size;
            if removed.get(i).copied().unwrap_or(false) {
                t.removed += 1;
                if c.state() == CellState::Done
                    && let Some(info) = self.map.fid(i as u32).and_then(|f| self.core.file(f))
                {
                    *removed_saved.entry(c.group()).or_default() += size.saturating_sub(info.size_after);
                }
                continue;
            }
            let g = t.groups.entry(c.group()).or_default();
            g.count += 1;
            g.in_total += size;
            t.in_total += size;
            if matches!(c.state(), CellState::Done | CellState::Final) {
                t.done += 1;
                g.in_done += size;
                if c.state() == CellState::Final && c.value() == FINAL_ERROR {
                    t.errors += 1;
                } else {
                    t.downloadable += 1;
                }
            }
        }
        for (&gi, g) in t.groups.iter_mut() {
            let saved =
                self.core.group_totals(gi).saved().saturating_sub(removed_saved.get(&gi).copied().unwrap_or_default());
            g.out_done = g.in_done.saturating_sub(saved);
            t.in_done += g.in_done;
            t.out_done += g.out_done;
        }
        t
    }

    pub fn header_json(&self, engine: &Engine, tally: &Tally) -> Value {
        let groups: Vec<Value> = tally
            .groups
            .iter()
            .map(|(&index, g)| {
                let info = engine.registry().group(index);
                json!({
                    "index": index,
                    "key": info.map_or("misc", |g| g.id),
                    "name": info.map_or("Misc", |g| g.display_name),
                    "tint": info.map(|g| g.tint),
                    "count": g.count,
                })
            })
            .collect();
        json!({ "type": "header", "v": 1, "id": self.id, "count": self.count(), "groups": groups })
    }

    pub fn totals_json(tally: &Tally) -> Value {
        let groups: Vec<Value> = tally
            .groups
            .iter()
            .map(
                |(&index, g)| json!({ "index": index, "in": g.in_total, "in_done": g.in_done, "out_done": g.out_done }),
            )
            .collect();
        json!({ "type": "totals", "in": tally.in_total, "in_done": tally.in_done, "out_done": tally.out_done, "groups": groups })
    }

    /// `GET /sessions/{id}`.
    pub fn summary_json(&self, engine: &Engine) -> Value {
        let mut buf = Vec::new();
        let cells = self.wire_snapshot(&mut buf);
        let t = self.tally(&cells);
        let groups: Vec<Value> = t
            .groups
            .iter()
            .map(|(&index, g)| {
                let info = engine.registry().group(index);
                json!({
                    "index": index,
                    "id": info.map_or("misc", |g| g.id),
                    "name": info.map_or("Misc", |g| g.display_name),
                    "count": g.count,
                    "in": g.in_total,
                    "in_done": g.in_done,
                    "out_done": g.out_done,
                })
            })
            .collect();
        let mut v = json!({
            "id": self.id,
            "count": t.count,
            "settled": self.is_settled(),
            "done": t.done,
            "errors": t.errors,
            "in": t.in_total,
            "in_done": t.in_done,
            "out": t.out_done,
            "groups": groups,
        });
        if self.is_settled() && t.downloadable > 0 {
            v["archive"] = json!(format!("/api/v1/sessions/{}/archive", self.id));
        }
        if self.count() <= SMALL_SESSION {
            v["files"] = Value::Array((0..self.count()).map(|i| self.file_json(i, cells[i as usize])).collect());
        }
        if t.removed > 0 {
            v["removed"] = json!(self.removed_indices());
        }
        v
    }
}

/// A score as the page shows it: one decimal, as the core stores it.
pub(crate) fn round_score(score: f32) -> f64 {
    (f64::from(score) * 10.0).round() / 10.0
}

impl Drop for WebSession {
    fn drop(&mut self) {
        if !self.deleted.load(Ordering::Acquire) {
            discard(self.core.clone(), std::mem::take(&mut self.dir));
        }
    }
}

/// Cancels `core` and deletes its folder and its undo journal (results of the web API are never
/// undone). Blocking: waits briefly for running jobs to stop, so none still writes into the
/// folder or the journal while they are deleted.
fn discard_now(core: &Session, dir: &Path) {
    core.cancel();
    if !core.wait_idle(STOP_WAIT) {
        tracing::debug!(session = %core.id(), "jobs still running while the session is deleted");
    }
    if !dir.as_os_str().is_empty() {
        disk::remove_dir_retrying(dir);
    }
    if let Some(journal) = core.journal_path() {
        remove_file_retrying(&journal);
    }
}

/// [`discard_now`] on a blocking thread when called inside the runtime (drops, cancelled
/// requests).
pub(crate) fn discard(core: Session, dir: PathBuf) {
    core.cancel();
    let work = move || discard_now(&core, &dir);
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(work);
        }
        Err(_) => work(),
    }
}

/// The undo journal stays locked by the core until its last job lets go of the session.
fn remove_file_retrying(path: &Path) {
    for attempt in 0..8u32 {
        match std::fs::remove_file(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if attempt < 7 => std::thread::sleep(Duration::from_millis(50 << attempt.min(3))),
            Err(e) => tracing::debug!(path = %path.display(), error = %e, "could not delete a session journal"),
        }
    }
}

/// Keeps a session from expiring or being evicted while a socket or download is open.
pub(crate) struct WatchGuard(Arc<WebSession>);

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.watchers.fetch_sub(1, Ordering::AcqRel);
    }
}
