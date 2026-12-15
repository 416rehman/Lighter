//! Routes: the `/api/v1` handlers of `web/README.md` and the embedded page.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::PathRejection;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State, WebSocketUpgrade};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode, Uri};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use futures_util::StreamExt;
use lighter_core::files::FileStatus;
use lighter_core::session::Session;
use lighter_plugin_sdk::bytesize::savings_percent;
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use crate::archive::{Archive, Source};
use crate::error::ApiError;
use crate::names::{content_disposition, media_type, output_name};
use crate::preview::{self, Encoded};
use crate::security::{self, WS_PROTOCOL};
use crate::sessions::{self, AppState, Download, FileMap, WebSession};
use crate::settings::{self, FileOverrides, SessionSettings};
use crate::upload::{self, Kind};
use crate::{about, schema, ws};

/// Largest `/apply` body.
const MAX_APPLY_BYTES: usize = 16 << 20;
/// Largest `PUT /removed` body: a million indices.
const MAX_REMOVED_BYTES: usize = 16 << 20;
/// Largest WebSocket message accepted from a client (it sends none).
const MAX_CLIENT_MESSAGE: usize = 64 << 10;
/// Default and largest page of `GET /files`.
const FILES_PAGE: u32 = 64;
const FILES_PAGE_MAX: u32 = 1000;
const READ_BUFFER: usize = 256 << 10;
const MAX_DRAIN_BYTES: u64 = 1 << 20;
const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

type Shared = State<Arc<AppState>>;

pub(crate) fn router(state: Arc<AppState>) -> Router {
    let upload_limit = usize::try_from(state.limits.max_upload_bytes).unwrap_or(usize::MAX);
    let api = Router::new()
        .route("/about", get(about_doc))
        .route("/schema", get(schema_doc))
        .route("/compress", post(compress).layer(DefaultBodyLimit::max(upload_limit)))
        .route("/sessions", post(create_session).layer(DefaultBodyLimit::max(upload_limit)))
        .route("/sessions/{id}", get(session_get).delete(session_delete))
        .route("/sessions/{id}/files", get(files_page))
        .route("/sessions/{id}/files/{index}", get(file_download))
        .route("/sessions/{id}/files/{index}/preview", get(file_preview))
        .route("/sessions/{id}/files/{index}/original", get(file_original))
        .route("/sessions/{id}/archive", get(archive))
        .route("/sessions/{id}/apply", post(apply).layer(DefaultBodyLimit::max(MAX_APPLY_BYTES)))
        .route("/sessions/{id}/removed", put(set_removed).layer(DefaultBodyLimit::max(MAX_REMOVED_BYTES)))
        .fallback(api_not_found)
        .method_not_allowed_fallback(method_not_allowed);
    Router::new()
        .nest("/api/v1", api)
        .route(about::NOTICES_PATH, get(notices))
        .fallback(page_or_not_found)
        .layer(middleware::from_fn_with_state(Arc::clone(&state), security::guard))
        .with_state(state)
}

// ---- helpers ------------------------------------------------------------------------------

fn index_of(raw: &str, session: &WebSession) -> Result<u32, ApiError> {
    let i: u32 = raw.parse().map_err(|_| ApiError::bad_request(format!("{raw:?} is not a file index")))?;
    if i >= session.count() {
        return Err(ApiError::not_found(format!("This session has no file {i}")));
    }
    Ok(i)
}

fn path_error(e: PathRejection) -> ApiError {
    ApiError::bad_request(e.body_text())
}

async fn checked_upload(state: &AppState, request: Request) -> Result<Multipart, ApiError> {
    if state.is_stopping() {
        return Err(ApiError::shutting_down());
    }
    let headers = request.headers();
    let length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if let Some(len) = length
        && len > state.limits.max_upload_bytes
    {
        // Closing mid-upload can reset the socket before the client sees 413.
        // With Expect, the client is still waiting for permission to send the body.
        if len <= MAX_DRAIN_BYTES && !headers.contains_key(header::EXPECT) {
            let mut body = request.into_body().into_data_stream();
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, async { while let Some(Ok(_)) = body.next().await {} }).await;
        }
        return Err(ApiError::too_large(state.limits.max_upload_bytes));
    }
    let multipart = Multipart::from_request(request, &()).await.map_err(|e| ApiError::bad_request(e.body_text()))?;
    if let Some(len) = length {
        state.ensure_space(len).await?;
    }
    Ok(multipart)
}

/// A file as a streamed download; `keep` lives until the body is dropped.
async fn file_response(path: &FsPath, name: &str, keep: impl Send + Sync + 'static) -> Result<Response, ApiError> {
    let file = tokio::fs::File::open(path).await.map_err(|e| ApiError::io("Could not open the result", &e))?;
    let len = file.metadata().await.map_err(|e| ApiError::io("Could not open the result", &e))?.len();
    let stream = ReaderStream::with_capacity(file, READ_BUFFER).map(move |chunk| {
        let _ = &keep;
        chunk
    });
    let mut res = Response::new(Body::from_stream(stream));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type(name)));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::CONTENT_DISPOSITION, content_disposition(name));
    Ok(res)
}

// ---- about --------------------------------------------------------------------------------

/// The notices file, when this install has one now.
async fn notices_file(state: &AppState) -> Option<&FsPath> {
    let path = state.notices.as_deref()?;
    tokio::fs::metadata(path).await.ok().filter(std::fs::Metadata::is_file).map(|_| path)
}

async fn about_doc(State(state): Shared) -> Response {
    axum::Json(about::document(notices_file(&state).await.is_some())).into_response()
}

/// `GET /notices.txt`: outside `/api`, so a plain link opens it without the token. It holds only
/// the licence texts every copy of Lighter ships.
async fn notices(State(state): Shared) -> Response {
    let body = match notices_file(&state).await {
        Some(path) => tokio::fs::read(path).await.ok(),
        None => None,
    };
    match body {
        Some(body) => (
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")],
            Bytes::from(body),
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "This build has no third-party notices\n").into_response(),
    }
}

// ---- schema -------------------------------------------------------------------------------

async fn schema_doc(State(state): Shared) -> Response {
    axum::Json(schema::document(&state.engine)).into_response()
}

// ---- /compress ----------------------------------------------------------------------------

/// The single-file session of one `/compress` request: cancelled and deleted when the response
/// body is finished or dropped (or the client disconnects earlier).
struct SingleJob {
    core: Session,
    dir: std::path::PathBuf,
}

impl Drop for SingleJob {
    fn drop(&mut self) {
        sessions::discard(self.core.clone(), std::mem::take(&mut self.dir));
    }
}

async fn compress(State(state): Shared, request: Request) -> Result<Response, ApiError> {
    let multipart = checked_upload(&state, request).await?;
    let received = upload::receive(&state, multipart, Kind::Single).await?;
    let entry = received.files[0].clone();
    let job = SingleJob { core: received.core, dir: received.dir };
    let core = &job.core;
    let mut stop = state.stopping.subscribe();

    // Identify first, so per-file overrides land on the file's actual codec.
    if !upload::wait_idle(core, &mut stop).await {
        return Err(ApiError::shutting_down());
    }
    let fid = FileMap::build(core, 1).fid(0).ok_or_else(|| ApiError::invalid("The upload could not be read"))?;
    if let Some(values) = received.overrides.get(0) {
        settings::apply_file(core, fid, None, Some(values));
    }
    core.start();
    if !upload::wait_idle(core, &mut stop).await {
        return Err(ApiError::shutting_down());
    }

    let info = core.file(fid).ok_or_else(|| ApiError::invalid("The upload could not be read"))?;
    let (path, name, after) = match info.status {
        FileStatus::Done => {
            let path = info.output.clone().ok_or_else(|| ApiError::invalid("The result is missing"))?;
            (path, output_name(&entry.name, info.output_extension.as_deref()), info.size_after)
        }
        FileStatus::Optimal => (upload::upload_path(&job.dir, 0, &entry.name), entry.name.clone(), entry.size),
        FileStatus::Unsupported => {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("{} is not a format Lighter compresses", entry.name),
            ));
        }
        FileStatus::Failed => {
            return Err(ApiError::invalid(info.error.unwrap_or_else(|| "Compression failed".to_owned())));
        }
        _ => return Err(ApiError::shutting_down()),
    };
    // An optimal file comes back unchanged: it scores 100.
    let score = if info.status == FileStatus::Optimal { Some(100.0) } else { info.ssim };
    let mut res = file_response(&path, &name, job).await?;
    let h = res.headers_mut();
    // A deliberate resize, crop or trim can produce a larger result. Size alone
    // cannot tell clients whether the response is the original.
    let result = if info.status == FileStatus::Done { "done" } else { "optimal" };
    h.insert("x-lighter-result", HeaderValue::from_static(result));
    h.insert("x-lighter-original-bytes", HeaderValue::from(entry.size));
    h.insert("x-lighter-compressed-bytes", HeaderValue::from(after));
    h.insert("x-lighter-savings-pct", HeaderValue::from(u16::from(savings_percent(entry.size, after))));
    if let Some(score) = score
        && let Ok(v) = HeaderValue::from_str(&sessions::round_score(score).to_string())
    {
        h.insert("x-lighter-ssimulacra2", v);
    }
    Ok(res)
}

// ---- /sessions ----------------------------------------------------------------------------

async fn create_session(State(state): Shared, request: Request) -> Result<Response, ApiError> {
    let multipart = checked_upload(&state, request).await?;
    let slot = state.sessions.reserve(state.limits.max_sessions).await?;
    let received = upload::receive(&state, multipart, Kind::Batch).await?;
    let held = !received.overrides.is_empty();
    let web = Arc::new(WebSession::new(
        received.core,
        received.dir,
        received.files,
        state.misc_group,
        received.settings,
        received.overrides,
    ));
    if held {
        // Per-file overrides need each file's codec: start once every file is identified.
        // `/apply` waits on the same lock, so it never races the first run.
        let applied = Arc::clone(&web.applied).lock_owned().await;
        let (web, state) = (Arc::clone(&web), Arc::clone(&state));
        tokio::spawn(async move {
            let mut stop = state.stopping.subscribe();
            let identified = upload::wait_idle(&web.core, &mut stop).await;
            // Setting overrides on up to 100,000 files and starting them is blocking work.
            let _ = tokio::task::spawn_blocking(move || {
                if identified && !web.is_cancelled() {
                    upload::apply_file_overrides(&web.core, &applied.1, |i| web.fid(i));
                    web.core.start();
                    // A DELETE between the check above and `start` would be undone by it (start
                    // resumes cancelled files): cancel again.
                    if web.is_cancelled() {
                        web.core.cancel();
                    }
                }
                web.mark_started();
                drop(applied);
            })
            .await;
        });
    } else {
        web.mark_started();
    }
    let id = web.id.clone();
    state.sessions.insert(web);
    drop(slot);
    tracing::debug!(session = %id, "session created");
    let location = HeaderValue::from_str(&format!("/api/v1/sessions/{id}")).map_err(|_| ApiError::invalid("bad id"))?;
    Ok((StatusCode::CREATED, [(header::LOCATION, location)], axum::Json(json!({ "id": id }))).into_response())
}

/// The summary, or the cell stream when the request is a WebSocket upgrade.
async fn session_get(
    State(state): Shared,
    id: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(e) => return path_error(e).into_response(),
    };
    if !security::is_websocket(&headers) {
        return match state.session(&id) {
            Ok(s) => axum::Json(s.summary_json(&state.engine)).into_response(),
            Err(e) => e.into_response(),
        };
    }
    let upgrade = match upgrade {
        Ok(u) => u.protocols([WS_PROTOCOL]).max_message_size(MAX_CLIENT_MESSAGE).max_frame_size(MAX_CLIENT_MESSAGE),
        Err(e) => return ApiError::bad_request(e.body_text()).into_response(),
    };
    // Checked here rather than in the guard: a browser cannot read the status of a failed
    // upgrade, so a bad token is reported as close code 4401 on an accepted socket.
    if let Some(token) = &state.auth {
        let header = security::bearer_header(&headers);
        let protocol = security::bearer_protocol(&headers);
        let ok = match (header, &protocol) {
            (Some(t), _) => token.matches(t),
            (None, Some(t)) => token.matches(t),
            (None, None) => false,
        };
        if !ok {
            let reason =
                if header.is_some() || protocol.is_some() { "Access token rejected" } else { "Access token required" };
            return upgrade.on_upgrade(move |socket| ws::reject(socket, reason));
        }
    }
    if state.is_stopping() {
        return ApiError::shutting_down().into_response();
    }
    match state.session(&id) {
        Ok(session) => upgrade.on_upgrade(move |socket| ws::run(state, session, socket)),
        Err(e) => e.into_response(),
    }
}

/// Cancels whatever has not finished. Finished results stay downloadable until the session
/// expires, so a page that clears and then restores (Ctrl+Z) can still fetch them.
async fn session_delete(State(state): Shared, id: Result<Path<String>, PathRejection>) -> Result<StatusCode, ApiError> {
    let Path(id) = id.map_err(path_error)?;
    let session = state.session(&id)?;
    tokio::task::spawn_blocking(move || session.cancel()).await.map_err(|_| ApiError::shutting_down())?;
    Ok(StatusCode::NO_CONTENT)
}

async fn files_page(
    State(state): Shared,
    id: Result<Path<String>, PathRejection>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Response, ApiError> {
    let Path(id) = id.map_err(path_error)?;
    let session = state.session(&id)?;
    let num = |k: &str, default: u32| -> Result<u32, ApiError> {
        q.get(k).map_or(Ok(default), |v| {
            v.parse().map_err(|_| ApiError::bad_request(format!("{k} must be a whole number")))
        })
    };
    let from = num("from", 0)?;
    let limit = num("limit", FILES_PAGE)?.clamp(1, FILES_PAGE_MAX);
    let end = from.saturating_add(limit).min(session.count());
    let files: Vec<Value> = (from.min(end)..end).map(|i| session.file_json(i, session.cell_at(i))).collect();
    Ok(axum::Json(json!({ "files": files })).into_response())
}

async fn file_download(
    State(state): Shared,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path((id, index)) = ids.map_err(path_error)?;
    let session = state.session(&id)?;
    let index = index_of(&index, &session)?;
    match session.download(index) {
        Download::Ready { path, name } => file_response(&path, &name, session.attach()).await,
        Download::Pending => Err(ApiError::conflict("This file is not finished yet")),
        Download::Failed(message) => Err(ApiError::not_found(message)),
    }
}

/// The upload itself, for the split loupe's left side when the page no longer holds the file
/// (a session picked up again after a reload).
async fn file_original(
    State(state): Shared,
    ids: Result<Path<(String, String)>, PathRejection>,
) -> Result<Response, ApiError> {
    let Path((id, index)) = ids.map_err(path_error)?;
    let session = state.session(&id)?;
    let index = index_of(&index, &session)?;
    let name = session.files[index as usize].name.clone();
    file_response(&session.upload_path(index), &name, session.attach()).await
}

async fn file_preview(
    State(state): Shared,
    ids: Result<Path<(String, String)>, PathRejection>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Result<Response, ApiError> {
    let Path((id, index)) = ids.map_err(path_error)?;
    let session = state.session(&id)?;
    let index = index_of(&index, &session)?;
    let edge = match q.get("edge") {
        Some(v) => Some(
            v.parse::<u32>()
                .map_err(|_| ApiError::bad_request("edge must be a whole number of pixels"))?
                .clamp(16, preview::MAX_EDGE),
        ),
        None => None,
    };
    let Some(stored) = session.fid(index).and_then(|fid| session.core.preview(fid)) else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    // Scaling a 2048 px preview down is a few million pixel reads: not on the async threads.
    let encoded = tokio::task::spawn_blocking(move || preview::encode(&stored, edge))
        .await
        .map_err(|_| ApiError::shutting_down())?;
    let Some(encoded) = encoded else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let (content_type, body) = match encoded {
        Encoded::Rgba(bytes) => ("application/vnd.lighter.rgba", bytes),
        Encoded::Peaks(bytes) => ("application/vnd.lighter.peaks", bytes),
        Encoded::Page { width_pt, height_pt, pages } => (
            "application/json",
            serde_json::to_vec(&json!({ "width_pt": width_pt, "height_pt": height_pt, "pages": pages }))
                .unwrap_or_default(),
        ),
    };
    Ok(([(header::CONTENT_TYPE, HeaderValue::from_static(content_type))], Bytes::from(body)).into_response())
}

async fn archive(State(state): Shared, id: Result<Path<String>, PathRejection>) -> Result<Response, ApiError> {
    let Path(id) = id.map_err(path_error)?;
    let session = state.session(&id)?;
    if !session.is_settled() {
        return Err(ApiError::conflict("Still compressing; the archive is ready when every file is finished"));
    }
    let sources: Vec<Source> = (0..session.count())
        .filter(|&i| !session.is_removed(i))
        .filter_map(|i| match session.download(i) {
            Download::Ready { path, name } => Some(Source { name, path }),
            _ => None,
        })
        .collect();
    if sources.is_empty() {
        return Err(ApiError::not_found("Nothing to download: no file in this session has a result"));
    }
    let plan = tokio::task::spawn_blocking(move || Archive::plan(sources))
        .await
        .map_err(|_| ApiError::shutting_down())?
        .map_err(|e| ApiError::io("Could not read the results", &e))?;
    let len = plan.len();
    let mut res = Response::new(plan.into_body(session.attach()));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::CONTENT_DISPOSITION, content_disposition(&format!("lighter-{}.zip", &id[..id.len().min(8)])));
    Ok(res)
}

/// `{ config, overrides: { "<index>": {…} }, files: "all" | [indices] }`: brings the session tier
/// to `config` and the listed files' overrides to `overrides`, then re-runs every affected file
/// at once (`202 { "files": n }`).
async fn apply(
    State(state): Shared,
    id: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let Path(id) = id.map_err(path_error)?;
    let session = state.session(&id)?;
    let req: Value =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("The body is not valid JSON: {e}")))?;
    if !req.is_object() {
        return Err(ApiError::bad_request("The body must be a JSON object"));
    }
    if session.is_cancelled() {
        return Err(ApiError::conflict("This session was cancelled"));
    }
    let count = session.count();
    let new_settings = match req.get("config") {
        Some(v) if !v.is_null() => Some(SessionSettings::parse(&state.engine, v)?),
        _ => None,
    };
    let new_overrides = match req.get("overrides") {
        Some(v) if !v.is_null() => FileOverrides::parse(&state.engine, v)?,
        _ => FileOverrides::default(),
    };
    if let Some(max) = new_overrides.max_index()
        && max >= count
    {
        return Err(ApiError::invalid(format!("overrides.{max} names a file that is not in this session")));
    }
    let listed: BTreeSet<u32> = match req.get("files") {
        None | Some(Value::Null) => new_overrides.iter().map(|(i, _)| i).collect(),
        Some(Value::String(s)) if s == "all" => (0..count).collect(),
        Some(Value::Array(items)) => {
            let mut set = BTreeSet::new();
            for v in items {
                let i = v.as_u64().filter(|&i| i < u64::from(count)).ok_or_else(|| {
                    ApiError::invalid(format!(
                        "files: {v} is not a file of this session (0–{})",
                        count.saturating_sub(1)
                    ))
                })?;
                set.insert(i as u32);
            }
            set.extend(new_overrides.iter().map(|(i, _)| i));
            set
        }
        Some(_) => return Err(ApiError::bad_request("files must be \"all\" or a list of file indices")),
    };

    let mut applied = Arc::clone(&session.applied).lock_owned().await;
    if session.is_cancelled() {
        return Err(ApiError::conflict("This session was cancelled"));
    }
    let engine = state.engine.clone();
    let session2 = Arc::clone(&session);
    let rerun = tokio::task::spawn_blocking(move || -> Result<usize, ApiError> {
        let (current_settings, current_overrides) = &mut *applied;
        if let Some(new) = new_settings {
            new.apply(&engine, &session2.core, Some(current_settings))?;
            *current_settings = new;
        }
        for &i in &listed {
            let Some(fid) = session2.fid(i) else { continue };
            let new = new_overrides.get(i).cloned();
            settings::apply_file(&session2.core, fid, current_overrides.get(i), new.as_ref());
            current_overrides.set(i, new);
        }
        // A DELETE that arrived meanwhile wins: nothing is re-run. One that lands during `apply`
        // would be undone by it (apply requeues cancelled files): cancel again.
        if session2.is_cancelled() {
            return Ok(0);
        }
        let rerun = session2.core.apply();
        if session2.is_cancelled() {
            session2.core.cancel();
            return Ok(0);
        }
        Ok(rerun)
    })
    .await
    .map_err(|_| ApiError::shutting_down())??;
    tracing::debug!(session = %id, files = rerun, "settings applied");
    Ok((StatusCode::ACCEPTED, axum::Json(json!({ "files": rerun }))).into_response())
}

/// `{ files: [indices] }`: the uploads the page took out of the session, replacing the earlier
/// set (an empty list puts every file back). They keep their results; the totals and the archive
/// leave them out. `200 { "removed": n }`.
async fn set_removed(
    State(state): Shared,
    id: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let Path(id) = id.map_err(path_error)?;
    let session = state.session(&id)?;
    let req: Value =
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("The body is not valid JSON: {e}")))?;
    let Some(items) = req.get("files").and_then(Value::as_array) else {
        return Err(ApiError::bad_request("The body must be { \"files\": [file indices] }"));
    };
    let count = session.count();
    let mut indices = Vec::with_capacity(items.len());
    for v in items {
        let i = v.as_u64().filter(|&i| i < u64::from(count)).ok_or_else(|| {
            ApiError::invalid(format!("files: {v} is not a file of this session (0–{})", count.saturating_sub(1)))
        })?;
        indices.push(i as u32);
    }
    let removed = session.set_removed(&indices);
    Ok(axum::Json(json!({ "removed": removed })).into_response())
}

// ---- fallbacks ----------------------------------------------------------------------------

async fn api_not_found(uri: Uri) -> ApiError {
    ApiError::not_found(format!("No API route {}", uri.path()))
}

async fn method_not_allowed(method: Method, uri: Uri) -> ApiError {
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, format!("{method} is not supported on {}", uri.path()))
}

/// The page's files; a plain 404 with one way back for anything else.
async fn page_or_not_found(method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return ApiError::not_found(format!("No API route {path}")).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        let mut res = (StatusCode::METHOD_NOT_ALLOWED, "Method not allowed\n").into_response();
        res.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return res;
    }
    if let Some(res) = crate::assets::serve(&method, path, &headers) {
        return res;
    }
    let wants_html = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("text/html"));
    if wants_html {
        let body = "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Not found · Lighter</title>\
                    <h1>Page not found</h1><p><a href=\"/\">Open Lighter</a></p></html>\n";
        (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()
    } else {
        (StatusCode::NOT_FOUND, "Not found\n").into_response()
    }
}
