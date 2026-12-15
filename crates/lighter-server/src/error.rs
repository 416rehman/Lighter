//! API errors: a status and a message the page shows as is (`{ "error": "…" }`).

use std::io;

use axum::Json;
use axum::extract::multipart::MultipartError;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::names::format_bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError { status, message: message.into() }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// A setting or override that does not validate (`422`).
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    pub fn session_not_found() -> Self {
        Self::not_found("Session not found; it may have expired")
    }

    pub fn too_large(limit: u64) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("The upload is larger than this server accepts ({})", format_bytes(limit)),
        )
    }

    pub fn disk_full(detail: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INSUFFICIENT_STORAGE, format!("Not enough free disk space on the server: {detail}"))
    }

    pub fn shutting_down() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "The server is shutting down")
    }

    /// An I/O failure on the server's own files (`507` when the disk is full).
    pub fn io(context: &str, e: &io::Error) -> Self {
        if e.kind() == io::ErrorKind::StorageFull || e.kind() == io::ErrorKind::QuotaExceeded {
            return Self::disk_full(format!("{context} ({e})"));
        }
        tracing::warn!(error = %e, "{context}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{context}: {e}"))
    }

    /// A broken or oversized multipart body.
    pub fn multipart(e: &MultipartError, limit: u64) -> Self {
        match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Self::too_large(limit),
            status => Self::new(status, format!("Could not read the upload: {}", e.body_text())),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(serde_json::json!({ "error": self.message }))).into_response();
        // A rejected body may still be arriving. The next upload needs a fresh connection.
        if self.status == StatusCode::PAYLOAD_TOO_LARGE {
            response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        response
    }
}
