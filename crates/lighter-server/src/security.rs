//! Access token, Host and Origin checks, and the response headers of `web/README.md`.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::error::ApiError;
use crate::sessions::AppState;

/// The WebSocket subprotocol the page offers and the server echoes.
pub(crate) const WS_PROTOCOL: &str = "lighter.v1";
/// Prefix of the subprotocol that carries the token (`lighter.bearer.<base64url>`).
const BEARER_PROTOCOL: &str = "lighter.bearer.";
const MAX_TOKEN_LEN: usize = 1024;

/// The mirror page's policy (`web/README.md`).
const PAGE_CSP: &str = "default-src 'self'; connect-src 'self'; img-src 'self' blob: data:; style-src 'self'; \
     media-src 'self' blob:; script-src 'self'; font-src 'self'; worker-src 'self' blob:; base-uri 'none'; \
     form-action 'none'; frame-ancestors 'none'";
/// API responses are data, never documents: nothing in them may run or load.
const API_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

/// SHA-256 of the configured token; candidates are hashed and compared in constant time, so
/// neither the content nor the length of the token leaks through timing.
pub(crate) struct Token([u8; 32]);

impl Token {
    pub fn new(token: &str) -> Token {
        Token(Sha256::digest(token.as_bytes()).into())
    }

    pub fn matches(&self, candidate: &[u8]) -> bool {
        let digest: [u8; 32] = Sha256::digest(candidate).into();
        let diff = digest.iter().zip(self.0.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b));
        std::hint::black_box(diff) == 0
    }
}

/// Tokens travel in a header and a subprotocol: printable ASCII without spaces.
pub(crate) fn validate_token(token: &str) -> Result<(), &'static str> {
    if token.is_empty() {
        return Err("is empty");
    }
    if token.len() > MAX_TOKEN_LEN {
        return Err("is longer than 1024 characters");
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("must be printable ASCII without spaces");
    }
    Ok(())
}

/// The token of an `Authorization: Bearer <token>` header.
pub(crate) fn bearer_header(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(header::AUTHORIZATION)?.as_bytes();
    let (scheme, rest) = value.split_at(value.iter().position(|&b| b == b' ')?);
    scheme.eq_ignore_ascii_case(b"bearer").then(|| rest.trim_ascii())
}

/// The token of a `lighter.bearer.<base64url(UTF-8 token)>` WebSocket subprotocol.
pub(crate) fn bearer_protocol(headers: &HeaderMap) -> Option<Vec<u8>> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .find_map(|p| p.strip_prefix(BEARER_PROTOCOL))
        .and_then(|b64| URL_SAFE_NO_PAD.decode(b64.trim_end_matches('=')).ok())
}

pub(crate) fn is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case("websocket")))
}

/// `/api/v1/sessions/<id>`, the only route that upgrades to a WebSocket.
fn is_session_path(path: &str) -> bool {
    path.strip_prefix("/api/v1/sessions/").is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Hostname of a `Host` or authority value (`[::1]:8080` → `::1`, `localhost:80` → `localhost`).
fn hostname(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or_default();
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(h, port)| if port.bytes().all(|b| b.is_ascii_digit()) { h } else { authority })
}

/// On loopback binds only loopback names are served: a page on another site that rebinds its
/// own name to 127.0.0.1 gets nothing.
fn loopback_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let name = hostname(host.trim()).trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A browser `Origin` must name the host the request was sent to.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => "80",
        "https" => "443",
        _ => return false,
    };
    let normalize = |a: &str| {
        let a = a.trim().trim_end_matches('/').to_ascii_lowercase();
        let has_port = if a.starts_with('[') { a.contains("]:") } else { a.contains(':') };
        if has_port { a } else { format!("{a}:{default_port}") }
    };
    normalize(authority) == normalize(host)
}

/// Host, Origin and token checks for every request, then the security headers.
pub(crate) async fn guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let api = req.uri().path() == "/api" || req.uri().path().starts_with("/api/");
    let headers = req.headers();
    if state.loopback && !loopback_host(headers) {
        return finish(
            ApiError::new(StatusCode::MISDIRECTED_REQUEST, "This server only answers to localhost").into_response(),
            true,
        );
    }
    let websocket = is_websocket(headers);
    // Only the session socket checks its own token; any other request with an Upgrade header is
    // checked here like the rest.
    let session_socket = websocket && *req.method() == Method::GET && is_session_path(req.uri().path());
    let reads = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if api && (!reads || websocket) && !same_origin(headers) {
        return finish(
            ApiError::new(StatusCode::FORBIDDEN, "Cross-origin requests are not allowed").into_response(),
            true,
        );
    }
    // The WebSocket checks the token itself, so a failure can close with 4401 (the page cannot
    // read an HTTP status of a failed upgrade).
    if api
        && !session_socket
        && let Some(token) = &state.auth
    {
        let rejected = match bearer_header(headers) {
            Some(t) if token.matches(t) => None,
            Some(_) => Some("Access token rejected"),
            None => Some("Access token required"),
        };
        if let Some(message) = rejected {
            let mut res = ApiError::new(StatusCode::UNAUTHORIZED, message).into_response();
            res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer realm=\"lighter\""));
            return finish(res, true);
        }
    }
    finish(next.run(req).await, api)
}

fn finish(mut res: Response, api: bool) -> Response {
    let h = res.headers_mut();
    let csp = if api { API_CSP } else { PAGE_CSP };
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(csp));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(HeaderName::from_static("cross-origin-opener-policy"), HeaderValue::from_static("same-origin"));
    h.insert(HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("same-origin"));
    if api && !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(HeaderName::from_static(k), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn tokens_compare_by_digest() {
        let t = Token::new("s3cret");
        assert!(t.matches(b"s3cret"));
        assert!(!t.matches(b"s3cre"));
        assert!(!t.matches(b"s3cret "));
        assert!(!t.matches(b""));
        assert!(validate_token("abc-DEF_123.~").is_ok());
        assert!(validate_token("").is_err());
        assert!(validate_token("has space").is_err());
        assert!(validate_token("naïve").is_err());
    }

    #[test]
    fn bearer_sources() {
        let h = headers(&[("authorization", "Bearer abc")]);
        assert_eq!(bearer_header(&h), Some(&b"abc"[..]));
        let h = headers(&[("authorization", "bearer   abc  ")]);
        assert_eq!(bearer_header(&h), Some(&b"abc"[..]));
        let h = headers(&[("authorization", "Basic abc")]);
        assert_eq!(bearer_header(&h), None);
        // `bearerProtocol("tök=n")` in web/js/api.js.
        let b64 = URL_SAFE_NO_PAD.encode("tök=n".as_bytes());
        let h = headers(&[("sec-websocket-protocol", &format!("lighter.v1, lighter.bearer.{b64}"))]);
        assert_eq!(bearer_protocol(&h).as_deref(), Some("tök=n".as_bytes()));
        let h = headers(&[("sec-websocket-protocol", "lighter.v1")]);
        assert_eq!(bearer_protocol(&h), None);
    }

    #[test]
    fn hosts_and_origins() {
        assert!(loopback_host(&headers(&[("host", "localhost:8080")])));
        assert!(loopback_host(&headers(&[("host", "127.0.0.1:8080")])));
        assert!(loopback_host(&headers(&[("host", "[::1]:8080")])));
        assert!(loopback_host(&headers(&[("host", "app.localhost")])));
        assert!(!loopback_host(&headers(&[("host", "evil.example:8080")])));
        assert!(!loopback_host(&headers(&[("host", "127.0.0.1.evil.example")])));
        assert!(same_origin(&headers(&[("host", "127.0.0.1:8080")])));
        assert!(same_origin(&headers(&[("host", "127.0.0.1:8080"), ("origin", "http://127.0.0.1:8080")])));
        assert!(same_origin(&headers(&[("host", "example.com"), ("origin", "https://example.com")])));
        assert!(same_origin(&headers(&[("host", "[::1]:9"), ("origin", "http://[::1]:9")])));
        assert!(!same_origin(&headers(&[("host", "127.0.0.1:8080"), ("origin", "http://evil.example")])));
        assert!(!same_origin(&headers(&[("host", "127.0.0.1:8080"), ("origin", "http://127.0.0.1:9090")])));
        assert!(!same_origin(&headers(&[("host", "127.0.0.1:8080"), ("origin", "null")])));
    }
}
