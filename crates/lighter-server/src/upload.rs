//! Receiving `/compress` and `/sessions` uploads: settings parts first, then files streamed to
//! disk and handed to a core session while the rest of the upload is still arriving.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::extract::Multipart;
use axum::extract::multipart::Field;
use axum::http::StatusCode;
use lighter_core::session::{Priority, Session, SessionEvent, SessionOptions};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;

use crate::error::ApiError;
use crate::names::{disk_name, display_name};
use crate::preview::work_area;
use crate::sessions::{self, AppState, FileEntry};
use crate::settings::{FileOverrides, SessionSettings};
use crate::{disk, settings};

const MAX_CONFIG_BYTES: usize = 1 << 20;
const MAX_OVERRIDES_BYTES: usize = 16 << 20;
const MAX_SCREEN_BYTES: usize = 4 << 10;
/// Free space is checked again after this many uploaded bytes.
const SPACE_CHECK_EVERY: u64 = 64 << 20;
/// Files handed to the core in one batch while an earlier batch is still being read.
const MAX_BATCH: usize = 1024;
const WRITE_BUFFER: usize = 1 << 20;
/// When session events were missed, discovery counts as finished once no file arrived this long.
const DISCOVERY_QUIET: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `/compress`: exactly one file, ahead of every batch.
    Single,
    /// `/sessions`: any number of files.
    Batch,
}

/// Upload `index` of a session folder: `<session>/<index>/<disk name>`. One folder per upload
/// keeps names from colliding, and the core's beside outputs land next to their input.
pub(crate) fn upload_path(session_dir: &Path, index: u32, display: &str) -> PathBuf {
    session_dir.join(index.to_string()).join(disk_name(display))
}

/// A finished upload: every file is on disk and in the core session.
pub(crate) struct Received {
    pub core: Session,
    pub dir: PathBuf,
    pub files: Vec<FileEntry>,
    pub settings: SessionSettings,
    pub overrides: FileOverrides,
}

impl Received {
    /// Hands the folder over; the caller deletes it from now on.
    fn new(cleanup: &mut Cleanup, files: Vec<FileEntry>, settings: SessionSettings, overrides: FileOverrides) -> Self {
        let (core, dir) = cleanup.disarm();
        Received { core, dir, files, settings, overrides }
    }
}

/// Deletes a failed or abandoned upload (also when the client disconnects mid-upload and the
/// handler is dropped).
struct Cleanup {
    dir: PathBuf,
    core: Option<Session>,
    armed: bool,
}

impl Cleanup {
    fn disarm(&mut self) -> (Session, PathBuf) {
        self.armed = false;
        let core = self.core.take().expect("the core session exists once a file arrived");
        (core, std::mem::take(&mut self.dir))
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let dir = std::mem::take(&mut self.dir);
        match self.core.take() {
            Some(core) => sessions::discard(core, dir),
            None => {
                let work = move || disk::remove_dir_retrying(&dir);
                match tokio::runtime::Handle::try_current() {
                    Ok(h) => {
                        h.spawn_blocking(work);
                    }
                    Err(_) => work(),
                }
            }
        }
    }
}

/// Paths handed to the core in batches, one walk at a time, so files are identified (and,
/// without per-file overrides, compressed) while later files are still uploading.
struct Feeder {
    events: broadcast::Receiver<SessionEvent>,
    batch: Vec<PathBuf>,
    submitted: u32,
    walks_issued: u32,
    walks_finished: u32,
    lagged: bool,
}

impl Feeder {
    fn new(core: &Session) -> Feeder {
        Feeder {
            events: core.subscribe(),
            batch: Vec::new(),
            submitted: 0,
            walks_issued: 0,
            walks_finished: 0,
            lagged: false,
        }
    }

    fn poll_events(&mut self) {
        loop {
            match self.events.try_recv() {
                Ok(SessionEvent::DiscoveryFinished(_)) => self.walks_finished += 1,
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Lagged(_)) => self.lagged = true,
                Err(_) => return,
            }
        }
    }

    fn push(&mut self, core: &Session, path: PathBuf) {
        self.batch.push(path);
        self.poll_events();
        if self.walks_finished >= self.walks_issued || self.batch.len() >= MAX_BATCH {
            self.flush(core);
        }
    }

    fn flush(&mut self, core: &Session) {
        if self.batch.is_empty() {
            return;
        }
        self.submitted += self.batch.len() as u32;
        self.walks_issued += 1;
        core.add_paths(std::mem::take(&mut self.batch));
    }

    /// Waits until every submitted file is in the core's table.
    async fn finish(&mut self, core: &Session) {
        self.flush(core);
        let mut last_len = core.len();
        let mut last_change = Instant::now();
        loop {
            self.poll_events();
            let len = core.len();
            if len >= self.submitted || self.walks_finished >= self.walks_issued {
                return;
            }
            if len != last_len {
                last_len = len;
                last_change = Instant::now();
            } else if self.lagged && last_change.elapsed() >= DISCOVERY_QUIET {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.events.recv()).await.map(|r| {
                if let Ok(SessionEvent::DiscoveryFinished(_)) = r {
                    self.walks_finished += 1;
                } else if let Err(broadcast::error::RecvError::Lagged(_)) = r {
                    self.lagged = true;
                }
            });
        }
    }
}

/// Reads a whole small part, refusing more than `limit` bytes.
async fn small_part(field: &mut Field<'_>, name: &str, limit: usize, upload_limit: u64) -> Result<Value, ApiError> {
    let mut buf = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::multipart(&e, upload_limit))? {
        if buf.len() + chunk.len() > limit {
            return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, format!("The {name} part is too large")));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|e| ApiError::bad_request(format!("The {name} part is not valid JSON: {e}")))
}

/// Reads and drops the rest of a refused upload, up to `budget` bytes. A response sent before
/// the body is read makes the server close the socket mid-request, and the client sees a reset
/// instead of the error.
async fn discard_rest(field: &mut Field<'_>, budget: &mut u64) {
    while let Ok(Some(chunk)) = field.chunk().await {
        let Some(left) = budget.checked_sub(chunk.len() as u64) else { return };
        *budget = left;
    }
}

/// Receives the multipart body of `/compress` or `/sessions`.
pub(crate) async fn receive(state: &AppState, mut multipart: Multipart, kind: Kind) -> Result<Received, ApiError> {
    let limits = &state.limits;
    let max_files = match kind {
        Kind::Single => 1,
        Kind::Batch => limits.max_files,
    };
    let dir = state.temp_path.join(&uuid::Uuid::new_v4().simple().to_string()[..16]);
    tokio::fs::create_dir(&dir).await.map_err(|e| ApiError::io("Could not create the upload folder", &e))?;
    let mut cleanup = Cleanup { dir: dir.clone(), core: None, armed: true };

    let mut settings = SessionSettings::default();
    let mut overrides = FileOverrides::default();
    let mut screen: Option<(u32, u32)> = None;
    let mut files: Vec<FileEntry> = Vec::new();
    let mut feeder: Option<Feeder> = None;
    let mut received: u64 = 0;
    let mut next_space_check = SPACE_CHECK_EVERY;

    while let Some(mut field) =
        multipart.next_field().await.map_err(|e| ApiError::multipart(&e, limits.max_upload_bytes))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        if name != "file" {
            if !files.is_empty() {
                return Err(ApiError::bad_request(format!("The {name} part must come before the files")));
            }
            match name.as_str() {
                "config" => {
                    let v = small_part(&mut field, "config", MAX_CONFIG_BYTES, limits.max_upload_bytes).await?;
                    settings = SessionSettings::parse(&state.engine, &v)?;
                }
                "overrides" => {
                    let v = small_part(&mut field, "overrides", MAX_OVERRIDES_BYTES, limits.max_upload_bytes).await?;
                    overrides = FileOverrides::parse(&state.engine, &v)?;
                }
                "screen" => {
                    let v = small_part(&mut field, "screen", MAX_SCREEN_BYTES, limits.max_upload_bytes).await?;
                    let dim = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(f64::NAN);
                    screen = Some(work_area(dim("width"), dim("height")));
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "Unexpected part {other:?}; send config, overrides, screen, then file parts"
                    )));
                }
            }
            continue;
        }

        let index = files.len() as u32;
        if index >= max_files {
            let mut budget = limits.max_upload_bytes.saturating_sub(received);
            discard_rest(&mut field, &mut budget).await;
            drop(field);
            while budget > 0
                && let Ok(Some(mut rest)) = multipart.next_field().await
            {
                discard_rest(&mut rest, &mut budget).await;
            }
            return Err(match kind {
                Kind::Single => ApiError::bad_request("Send one file to /compress; use /sessions for several"),
                Kind::Batch => {
                    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, format!("A session holds at most {max_files} files"))
                }
            });
        }
        if cleanup.core.is_none() {
            let core = state.engine.create_session(SessionOptions {
                auto_start: kind == Kind::Batch && overrides.is_empty(),
                reuse_outputs: true,
                priority: if kind == Kind::Single { Priority::Interactive } else { Priority::Bulk },
                ..SessionOptions::default()
            });
            settings.apply(&state.engine, &core, None)?;
            if kind == Kind::Batch {
                core.set_preview_work_area(screen);
            }
            feeder = Some(Feeder::new(&core));
            cleanup.core = Some(core);
        }

        let shown = display_name(field.file_name().unwrap_or_default());
        let path = upload_path(&dir, index, &shown);
        let folder = path.parent().unwrap_or(&dir);
        tokio::fs::create_dir(folder).await.map_err(|e| ApiError::io("Could not store the upload", &e))?;
        let file = tokio::fs::File::create(&path).await.map_err(|e| ApiError::io("Could not store the upload", &e))?;
        let mut out = tokio::io::BufWriter::with_capacity(WRITE_BUFFER, file);
        let mut size = 0u64;
        while let Some(chunk) = field.chunk().await.map_err(|e| ApiError::multipart(&e, limits.max_upload_bytes))? {
            size += chunk.len() as u64;
            received += chunk.len() as u64;
            if received > limits.max_upload_bytes {
                return Err(ApiError::too_large(limits.max_upload_bytes));
            }
            out.write_all(&chunk).await.map_err(|e| ApiError::io("Could not store the upload", &e))?;
            if received >= next_space_check {
                next_space_check = received + SPACE_CHECK_EVERY;
                state.ensure_space(SPACE_CHECK_EVERY).await?;
            }
        }
        out.flush().await.map_err(|e| ApiError::io("Could not store the upload", &e))?;
        drop(out);
        files.push(FileEntry { name: shown, size });
        if let (Some(f), Some(core)) = (feeder.as_mut(), cleanup.core.as_ref()) {
            f.push(core, path);
        }
    }

    if files.is_empty() {
        return Err(ApiError::bad_request("The upload has no file part"));
    }
    if let Some(max) = overrides.max_index()
        && max >= files.len() as u32
    {
        return Err(ApiError::invalid(format!("overrides.{max} names a file that is not in the upload")));
    }
    if let (Some(f), Some(core)) = (feeder.as_mut(), cleanup.core.as_ref()) {
        f.finish(core).await;
    }
    Ok(Received::new(&mut cleanup, files, settings, overrides))
}

/// Waits (without blocking the runtime) until `core` is idle or `stop` turns true.
pub(crate) async fn wait_idle(core: &Session, stop: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    let mut events = core.subscribe();
    loop {
        if core.is_idle() {
            return true;
        }
        if *stop.borrow() {
            return false;
        }
        tokio::select! {
            r = events.recv() => {
                if let Err(broadcast::error::RecvError::Closed) = r {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = stop.changed() => {}
        }
    }
}

/// For sessions with per-file overrides: once every file is identified, sets the overrides on
/// the files they name and starts the session.
pub(crate) fn apply_file_overrides(
    core: &Session,
    overrides: &FileOverrides,
    fid_of: impl Fn(u32) -> Option<lighter_core::files::FileId>,
) {
    for (index, values) in overrides.iter() {
        if let Some(fid) = fid_of(index) {
            settings::apply_file(core, fid, None, Some(values));
        }
    }
}
