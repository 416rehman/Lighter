//! `file://` URIs and the file-list encodings of X11 and Wayland: `text/uri-list` (RFC 2483),
//! GNOME's `x-special/gnome-copied-files` and plain paths for text targets.

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// A pasted list must consist entirely of paths. A trailing explanation or a remote
/// URL must not silently turn part of an unrelated text selection into a submission.
pub(crate) fn text_paths(text: &str) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let line = match line.as_bytes()[0] {
            b'"' => line.strip_prefix('"')?.strip_suffix('"')?,
            b'\'' => line.strip_prefix('\'')?.strip_suffix('\'')?,
            _ => line,
        };
        let path = if Path::new(line).is_absolute() { PathBuf::from(line) } else { path_of(line.as_bytes())? };
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
            return None;
        }
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

#[cfg(all(unix, not(target_os = "macos")))]
/// `file:///…` for an absolute path, percent-encoding every byte outside `A-Z a-z 0-9 - . _ ~ /`
/// (receivers decode any escape; escaping more than RFC 3986 requires is always safe).
pub fn file_uri(path: &Path) -> String {
    let mut out = String::with_capacity(path.as_os_str().len() + 8);
    out.push_str("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
    out
}

#[cfg(all(unix, not(target_os = "macos")))]
const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// `text/uri-list`: one URI per line, CRLF-terminated.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for p in paths {
        out.push_str(&file_uri(p));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// `x-special/gnome-copied-files`: the action, then one URI per line.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy");
    for p in paths {
        out.push('\n');
        out.push_str(&file_uri(p));
    }
    out.into_bytes()
}

/// The paths as text, one per line (what file managers give text targets such as terminals).
#[cfg(all(unix, not(target_os = "macos")))]
pub fn plain_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(p.as_os_str().as_bytes());
    }
    out
}

/// The local paths in a `text/uri-list` (comments, remote and non-`file` URIs are skipped;
/// bare absolute paths, which some sources write, are accepted).
#[cfg(all(unix, not(target_os = "macos")))]
pub fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    data.split(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .filter_map(path_of)
        .collect()
}

/// The paths in `x-special/gnome-copied-files` (`copy` or `cut`, then URIs).
#[cfg(all(unix, not(target_os = "macos")))]
pub fn parse_gnome_copied_files(data: &[u8]) -> Vec<PathBuf> {
    let mut lines = data.split(|&b| b == b'\n');
    match lines.next() {
        Some(b"copy") | Some(b"cut") => lines.filter(|l| !l.is_empty()).filter_map(path_of).collect(),
        _ => Vec::new(),
    }
}

/// The local path a URI (or bare absolute path) names.
fn path_of(uri: &[u8]) -> Option<PathBuf> {
    let uri = uri.trim_ascii();
    #[cfg(unix)]
    if uri.starts_with(b"/") {
        return Some(PathBuf::from(OsString::from_vec(uri.to_vec())));
    }
    let rest = strip_prefix_ignore_case(uri, b"file:")?;
    let path = match rest.strip_prefix(b"//") {
        // file://host/path: only this machine's names are local.
        Some(authority_path) => {
            let slash = authority_path.iter().position(|&b| b == b'/')?;
            let host = &authority_path[..slash];
            if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") && !is_this_host(host) {
                return None;
            }
            &authority_path[slash..]
        }
        // file:/path (no authority).
        None if rest.starts_with(b"/") => rest,
        None => return None,
    };
    let path = percent_decode(path)?;
    if path.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    return Some(PathBuf::from(OsString::from_vec(path)));
    #[cfg(windows)]
    {
        let drive = std::str::from_utf8(&path).ok()?.strip_prefix('/')?;
        if !drive.as_bytes().first()?.is_ascii_alphabetic() || !drive[1..].starts_with(":/") {
            return None;
        }
        Some(PathBuf::from(drive.replace('/', "\\")))
    }
}

fn strip_prefix_ignore_case<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    (s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)).then(|| &s[prefix.len()..])
}

#[cfg(any(windows, target_os = "macos"))]
fn is_this_host(_: &[u8]) -> bool {
    false
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_this_host(host: &[u8]) -> bool {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into the buffer it is given.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let name = buf.split(|&b| b == 0).next().unwrap_or_default();
    ok && !name.is_empty() && name.eq_ignore_ascii_case(host)
}

fn percent_decode(s: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' {
            let hi = hex_value(*s.get(i + 1)?)?;
            let lo = hex_value(*s.get(i + 2)?)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Some(out)
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn paste_paths_handle_quoting_and_local_uris_without_opening_any_path() {
    let root = if cfg!(windows) { "C:/test" } else { "/test" };
    let paths = text_paths(&format!(" \"{root}/First file.png\"\r\n\r\n'{root}/2.svg'\n")).unwrap();
    assert_eq!(paths, [PathBuf::from(format!("{root}/First file.png")), PathBuf::from(format!("{root}/2.svg"))]);
    let uri = if cfg!(windows) { "file://localhost/C:/test/A%20B" } else { "file:///test/A%20B" };
    assert_eq!(text_paths(uri).unwrap(), [PathBuf::from(format!("{root}/A B"))]);
    assert!(text_paths(&format!("{root}/1.png\nnot another path")).is_none());
    for invalid in ["", "file://elsewhere.invalid/doc", "file:///bad%zz", "https://example.net/a", "relative.png"] {
        assert!(text_paths(invalid).is_none(), "{invalid}");
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn uris_round_trip_every_byte() {
        let odd = OsString::from_vec(b"/tmp/a b/%25/\xe2\x82\xac/#?/\x01x.png".to_vec());
        let path = PathBuf::from(odd);
        let uri = file_uri(&path);
        assert_eq!(uri, "file:///tmp/a%20b/%2525/%E2%82%AC/%23%3F/%01x.png");
        assert_eq!(parse_uri_list(&uri_list(std::slice::from_ref(&path))), vec![path]);
    }

    #[test]
    fn uri_lists_follow_rfc_2483() {
        let paths = vec![PathBuf::from("/a/one.png"), PathBuf::from("/b/two.pdf")];
        assert_eq!(uri_list(&paths), b"file:///a/one.png\r\nfile:///b/two.pdf\r\n");
        let foreign = b"# comment\r\nfile://localhost/x/y\r\nhttps://example.com/z\nFILE:/q\n/plain/path\n\nfile://elsewhere.invalid/r\n";
        assert_eq!(
            parse_uri_list(foreign),
            vec![PathBuf::from("/x/y"), PathBuf::from("/q"), PathBuf::from("/plain/path")]
        );
        assert!(parse_uri_list(b"file:///bad%zz\r\n").is_empty());
    }

    #[test]
    fn gnome_copied_files_round_trip() {
        let paths = vec![PathBuf::from("/a/one.png"), PathBuf::from("/b/t w o.pdf")];
        let data = gnome_copied_files(&paths);
        assert_eq!(data, b"copy\nfile:///a/one.png\nfile:///b/t%20w%20o.pdf");
        assert_eq!(parse_gnome_copied_files(&data), paths);
        assert_eq!(parse_gnome_copied_files(b"cut\nfile:///c\n"), vec![PathBuf::from("/c")]);
        assert!(parse_gnome_copied_files(b"file:///c").is_empty());
        assert_eq!(plain_paths(&paths), b"/a/one.png\n/b/t w o.pdf");
    }
}
