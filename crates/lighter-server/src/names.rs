//! File names: what a client called an upload, what is written to disk, what downloads are called.

use axum::http::HeaderValue;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// Longest name shown or offered for download, in characters.
const MAX_DISPLAY_CHARS: usize = 255;
/// Longest name written to disk, in bytes: keeps `<temp>/lighter-serve-…/<session>/<index>/<name>`
/// under the 260-character Windows path limit.
const MAX_DISK_BYTES: usize = 120;
/// RFC 5987 `attr-char`: everything else is percent-encoded in `filename*`.
const ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// Control and text-direction characters never kept in a name (they can disguise an extension).
fn is_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// The client's name for an upload: its last path component without control or direction
/// characters, trimmed, at most 255 characters with the extension kept. Never empty, `.` or `..`.
pub(crate) fn display_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base.chars().filter(|&c| !is_unsafe(c)).collect();
    let trimmed = cleaned.trim();
    let name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." { "file" } else { trimmed };
    fit(name, |s| s.chars().count() <= MAX_DISPLAY_CHARS)
}

/// A name every platform can create: reserved characters replaced, no trailing dots or spaces,
/// no Windows device names, at most 120 bytes with the extension kept.
pub(crate) fn disk_name(display: &str) -> String {
    fit(&portable_name(display), |s| s.len() <= MAX_DISK_BYTES)
}

/// `display` as a file name every platform can create (reserved characters replaced, no
/// trailing dots or spaces, no Windows device names), at any length. Archive entries use it, so
/// no extractor reads `C:x.json` as a drive or `a:b` as a stream.
pub(crate) fn portable_name(display: &str) -> String {
    let mut s: String = display
        .chars()
        .map(
            |c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || is_unsafe(c) { '_' } else { c },
        )
        .collect();
    while s.ends_with(['.', ' ']) {
        s.pop();
    }
    if s.is_empty() {
        s.push_str("file");
    }
    if is_device_name(&s) {
        s.insert(0, '_');
    }
    s
}

/// Windows device names (`CON`, `com1.txt`, `LPT¹.log`, `CONIN$`): reserved with any extension.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix == "COM" || prefix == "LPT")
        && chars.next().is_none()
        && digit.is_some_and(|d| d.is_ascii_digit() || matches!(d, '¹' | '²' | '³'))
}

/// Shortens the stem (never the extension) until `ok` accepts the name.
fn fit(name: &str, ok: impl Fn(&str) -> bool) -> String {
    if ok(name) {
        return name.to_owned();
    }
    let (stem, ext) = split_ext(name);
    let ext = if ext.chars().count() > 16 { "" } else { ext };
    let mut stem: Vec<char> = stem.chars().collect();
    loop {
        let candidate = if ext.is_empty() {
            stem.iter().collect::<String>()
        } else {
            format!("{}.{ext}", stem.iter().collect::<String>())
        };
        if ok(&candidate) || stem.len() <= 1 {
            return candidate;
        }
        stem.pop();
    }
}

/// `("photo", "png")` for `photo.png`; a leading dot is part of the stem (`.env` has no extension).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// The download name of a result: the upload's name, with the new extension when the format
/// changed (`hero.png` → `hero.webp`; `site.tar.gz` → `site.tar.zst`).
pub(crate) fn output_name(display: &str, new_ext: Option<&str>) -> String {
    let Some(ext) = new_ext.map(|e| e.trim_start_matches('.')).filter(|e| !e.is_empty()) else {
        return display.to_owned();
    };
    let (mut stem, _) = split_ext(display);
    // A two-part extension replaces both parts of the old one.
    if let Some((first, _)) = ext.split_once('.') {
        let suffix = format!(".{first}");
        if stem.len() > suffix.len() && stem.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase()) {
            stem = &stem[..stem.len() - suffix.len()];
        }
    }
    format!("{stem}.{ext}")
}

/// `attachment` with an ASCII fallback and the exact UTF-8 name (RFC 6266, RFC 5987).
pub(crate) fn content_disposition(name: &str) -> HeaderValue {
    let fallback: String = name
        .chars()
        .map(|c| if (c.is_ascii_graphic() || c == ' ') && c != '"' && c != '\\' { c } else { '_' })
        .collect();
    let value =
        format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{}", utf8_percent_encode(name, ATTR_CHAR));
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// Media type of a result by extension; `application/octet-stream` for anything unknown.
pub(crate) fn media_type(name: &str) -> &'static str {
    let ext = split_ext(name).1.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "apng" => "image/png",
        "jpg" | "jpeg" | "jpe" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "jxl" => "image/jxl",
        "gif" => "image/gif",
        "tif" | "tiff" => "image/tiff",
        "heic" | "heif" | "hif" => "image/heic",
        "bmp" | "dib" => "image/bmp",
        "svg" => "image/svg+xml",
        "svgz" => "image/svg+xml",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "epub" => "application/epub+zip",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "zst" => "application/zstd",
        "json" => "application/json",
        "xml" => "application/xml",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// `18.4 MB`, the way the rest of Lighter writes sizes.
pub(crate) fn format_bytes(bytes: u64) -> String {
    lighter_plugin_sdk::bytesize::format_si(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_lose_paths_and_hidden_characters() {
        assert_eq!(display_name("C:\\Users\\me\\photo.png"), "photo.png");
        assert_eq!(display_name("../../etc/passwd"), "passwd");
        assert_eq!(display_name("a/b/.."), "file");
        assert_eq!(display_name(""), "file");
        assert_eq!(display_name("   "), "file");
        assert_eq!(display_name("evil\u{202E}gnp.exe"), "evilgnp.exe");
        assert_eq!(display_name("tab\there.jpg"), "tabhere.jpg");
        assert_eq!(display_name("héro – final.png"), "héro – final.png");
        let long = format!("{}.png", "x".repeat(400));
        let d = display_name(&long);
        assert_eq!(d.chars().count(), 255);
        assert!(d.ends_with(".png"));
    }

    #[test]
    fn disk_names_are_safe_everywhere() {
        assert_eq!(disk_name("a<b>c:d\"e|f?g*h.png"), "a_b_c_d_e_f_g_h.png");
        assert_eq!(disk_name("CON"), "_CON");
        assert_eq!(disk_name("con.txt"), "_con.txt");
        assert_eq!(disk_name("lpt1.json"), "_lpt1.json");
        assert_eq!(disk_name("COMPUTER.png"), "COMPUTER.png");
        assert_eq!(disk_name("com¹.txt"), "_com¹.txt");
        assert_eq!(disk_name("CONOUT$"), "_CONOUT$");
        assert_eq!(disk_name("LPT"), "LPT");
        assert_eq!(disk_name("trailing. . "), "trailing");
        assert_eq!(disk_name("..."), "file");
        let long = format!("{}.json", "é".repeat(200));
        let d = disk_name(&long);
        assert!(d.len() <= MAX_DISK_BYTES);
        assert!(d.ends_with(".json"));
    }

    #[test]
    fn portable_names_keep_their_length_and_lose_drive_and_stream_syntax() {
        assert_eq!(portable_name("C:con.json"), "C_con.json");
        assert_eq!(portable_name("a:b?.json"), "a_b_.json");
        assert_eq!(portable_name("nul.json"), "_nul.json");
        assert_eq!(portable_name("..."), "file");
        let long = format!("{}.json", "é".repeat(200));
        assert_eq!(portable_name(&long), long, "only disk names are shortened");
    }

    #[test]
    fn output_names_follow_the_format() {
        assert_eq!(output_name("hero.png", None), "hero.png");
        assert_eq!(output_name("hero.png", Some("webp")), "hero.webp");
        assert_eq!(output_name("site.tar.gz", Some("tar.zst")), "site.tar.zst");
        assert_eq!(output_name("site.tgz", Some("tar.zst")), "site.tar.zst");
        assert_eq!(output_name("README", Some("txt")), "README.txt");
    }

    #[test]
    fn content_disposition_carries_utf8_and_a_fallback() {
        let v = content_disposition("héro \"1\".webp");
        assert_eq!(
            v.to_str().unwrap(),
            "attachment; filename=\"h_ro _1_.webp\"; filename*=UTF-8''h%C3%A9ro%20%221%22.webp"
        );
        assert_eq!(media_type("x.WEBP"), "image/webp");
        assert_eq!(media_type("x"), "application/octet-stream");
    }
}
