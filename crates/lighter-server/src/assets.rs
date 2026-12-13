//! The mirror's static files, embedded by `build.rs` with strong ETags and pre-compressed copies.

use axum::body::Body;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};

pub(crate) struct Variant {
    pub body: &'static [u8],
    pub etag: &'static str,
}

pub(crate) struct Asset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub identity: Variant,
    pub br: Option<Variant>,
    pub gzip: Option<Variant>,
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

fn find(path: &str) -> Option<&'static Asset> {
    let path = if path == "/" { "/index.html" } else { path };
    ASSETS.iter().find(|a| a.path == path)
}

/// q-value the client gives `coding` in `Accept-Encoding` (0 when absent or refused).
fn quality(accept: &str, coding: &str) -> f32 {
    let mut wildcard = None;
    for item in accept.split(',') {
        let mut parts = item.split(';');
        let name = parts.next().unwrap_or_default().trim();
        let q =
            parts.find_map(|p| p.trim().strip_prefix("q=").and_then(|v| v.trim().parse::<f32>().ok())).unwrap_or(1.0);
        if name.eq_ignore_ascii_case(coding) {
            return q;
        }
        if name == "*" {
            wildcard = Some(q);
        }
    }
    wildcard.unwrap_or(0.0)
}

fn pick<'a>(asset: &'a Asset, headers: &HeaderMap) -> (&'a Variant, Option<&'static str>) {
    let accept = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let br = asset.br.as_ref().map(|v| (v, "br", quality(accept, "br")));
    let gz = asset.gzip.as_ref().map(|v| (v, "gzip", quality(accept, "gzip")));
    let best =
        [br, gz].into_iter().flatten().filter(|c| c.2 > 0.0).fold(None, |best: Option<(&Variant, &str, f32)>, c| {
            match best {
                Some(b) if b.2 >= c.2 => Some(b),
                _ => Some(c),
            }
        });
    match best {
        Some((v, coding, _)) => (v, Some(coding)),
        None => (&asset.identity, None),
    }
}

fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').map(|t| t.trim().trim_start_matches("W/")).any(|t| t == etag || t == "*"))
}

/// `GET`/`HEAD` of a static file; `None` when no such file exists.
pub(crate) fn serve(method: &Method, path: &str, headers: &HeaderMap) -> Option<Response> {
    let asset = find(path)?;
    let (variant, coding) = pick(asset, headers);
    let mut res = if not_modified(headers, variant.etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else if method == Method::HEAD {
        let mut r = Response::new(Body::empty());
        r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(variant.body.len()));
        r
    } else {
        Response::new(Body::from(variant.body))
    };
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
    h.insert(header::ETAG, HeaderValue::from_static(variant.etag));
    // The URLs are not content-addressed: revalidate every time, get 304 until the binary changes.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if asset.br.is_some() || asset.gzip.is_some() {
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Some(coding) = coding {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(coding));
    }
    Some(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn the_page_and_its_files_are_embedded() {
        for path in ["/", "/index.html", "/app.js", "/app.css", "/js/api.js", "/shaders/tiles.wgsl"] {
            assert!(find(path).is_some(), "{path}");
        }
        assert_eq!(find("/app.js").unwrap().content_type, "text/javascript; charset=utf-8");
        assert_eq!(find("/shaders/field.wgsl").unwrap().content_type, "text/wgsl; charset=utf-8");
        assert_eq!(find("/assets/Inter-Variable.woff2").unwrap().content_type, "font/woff2");
        assert_eq!(find("/favicon.svg").unwrap().content_type, "image/svg+xml");
        assert!(find("/README.md").is_none());
        assert!(find("/test/cells.test.mjs").is_none());
        assert!(ASSETS.iter().all(|a| a.identity.etag.starts_with('"')));
    }

    #[test]
    fn encodings_follow_accept_encoding() {
        assert_eq!(quality("gzip, deflate, br", "br"), 1.0);
        assert_eq!(quality("gzip;q=0.8, br;q=0.5", "br"), 0.5);
        assert_eq!(quality("identity", "gzip"), 0.0);
        assert_eq!(quality("*;q=0.3", "gzip"), 0.3);
        assert_eq!(quality("br;q=0", "br"), 0.0);

        let app = find("/app.js").unwrap();
        let (v, c) = pick(app, &headers(&[(header::ACCEPT_ENCODING, "gzip, br")]));
        assert_eq!(c, Some("br"));
        assert!(v.body.len() < app.identity.body.len());
        let (_, c) = pick(app, &headers(&[(header::ACCEPT_ENCODING, "gzip")]));
        assert_eq!(c, Some("gzip"));
        let (v, c) = pick(app, &HeaderMap::new());
        assert_eq!(c, None);
        assert_eq!(v.etag, app.identity.etag);
    }

    #[test]
    fn etags_answer_304() {
        let app = find("/app.js").unwrap();
        let res = serve(&Method::GET, "/app.js", &headers(&[(header::IF_NONE_MATCH, app.identity.etag)])).unwrap();
        assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
        let res = serve(&Method::GET, "/app.js", &headers(&[(header::IF_NONE_MATCH, "\"other\"")])).unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
