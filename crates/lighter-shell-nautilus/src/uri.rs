//! `file://` URIs to local paths, with GLib's rules (`g_filename_from_uri`), so every name
//! Nautilus can show comes back byte-exact, including names that are not valid UTF-8.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

/// What a selected item's URI points at.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FileUri {
    /// A file on this machine.
    Local(PathBuf),
    /// A `file://host/...` URI naming another machine.
    Remote,
    /// Another scheme (`sftp:`, `smb:`, `trash:`, `recent:`, ...).
    OtherScheme,
    /// A `file:` URI GLib would reject: a fragment, a bad or forbidden escape, no absolute path.
    Invalid,
}

/// Classifies `uri`. Like GLib, `file:/p`, `file:///p` and `file://localhost/p` are local, the
/// scheme and `localhost` are case-insensitive, `%XX` escapes are decoded (an escaped `/` or
/// NUL is refused, as is a `#`), and other bytes are taken literally.
pub(crate) fn parse(uri: &[u8]) -> FileUri {
    let Some(rest) = strip_prefix_ignore_case(uri, b"file:") else { return FileUri::OtherScheme };
    if !rest.starts_with(b"/") || rest.contains(&b'#') {
        return FileUri::Invalid;
    }
    let path = match rest.strip_prefix(b"//") {
        Some(authority_and_path) => {
            let slash = authority_and_path.iter().position(|&b| b == b'/');
            let Some(slash) = slash else { return FileUri::Invalid };
            let (host, path) = authority_and_path.split_at(slash);
            let Some(host) = unescape(host, b"") else { return FileUri::Invalid };
            if !(host.is_empty() || host.eq_ignore_ascii_case(b"localhost")) {
                return FileUri::Remote;
            }
            path
        }
        None => rest,
    };
    match unescape(path, b"/") {
        Some(bytes) => FileUri::Local(PathBuf::from(OsString::from_vec(bytes))),
        None => FileUri::Invalid,
    }
}

fn strip_prefix_ignore_case<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// Decodes `%XX` escapes. `None` for a malformed escape, an escaped NUL, or an escaped byte in
/// `forbidden` (GLib's `g_unescape_segment`).
fn unescape(s: &[u8], forbidden: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' {
            let byte = hex(*s.get(i + 1)?)? << 4 | hex(*s.get(i + 2)?)?;
            if byte == 0 || forbidden.contains(&byte) {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Some(out)
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    fn local(uri: &str) -> Vec<u8> {
        match parse(uri.as_bytes()) {
            FileUri::Local(path) => path.as_os_str().as_bytes().to_vec(),
            other => panic!("{uri}: expected a local path, got {other:?}"),
        }
    }

    #[test]
    fn plain_and_escaped_paths_decode() {
        assert_eq!(local("file:///home/ana/a.png"), b"/home/ana/a.png");
        assert_eq!(local("file:///home/ana/Holiday%20photos/IMG%201.JPG"), b"/home/ana/Holiday photos/IMG 1.JPG");
        assert_eq!(local("file:///tmp/%25literal%25"), b"/tmp/%literal%");
        assert_eq!(local("file:///tmp/q%3Fx%23y"), b"/tmp/q?x#y");
        assert_eq!(local("file:///"), b"/");
    }

    #[test]
    fn unicode_and_non_utf8_names_round_trip() {
        assert_eq!(local("file:///tmp/%E6%97%A5%E6%9C%AC.pdf"), "/tmp/日本.pdf".as_bytes());
        // Latin-1 é from an old archive: not UTF-8, still a valid Linux file name.
        assert_eq!(local("file:///tmp/caf%E9.txt"), b"/tmp/caf\xE9.txt");
        assert_eq!(local("file:///tmp/line%0Abreak"), b"/tmp/line\nbreak");
        // Raw (unescaped) bytes are taken as they are, as GLib does.
        assert_eq!(local("file:///tmp/a b"), b"/tmp/a b");
    }

    #[test]
    fn scheme_and_localhost_are_case_insensitive() {
        assert_eq!(local("FILE:///x"), b"/x");
        assert_eq!(local("File://LocalHost/x"), b"/x");
        assert_eq!(local("file://localhost/x%20y"), b"/x y");
        assert_eq!(local("file:/single/slash"), b"/single/slash");
        assert_eq!(local("file://%6Cocalhost/x"), b"/x");
    }

    #[test]
    fn other_hosts_are_remote() {
        assert_eq!(parse(b"file://nas/share/a.png"), FileUri::Remote);
        assert_eq!(parse(b"file://192.168.1.2/a"), FileUri::Remote);
    }

    #[test]
    fn other_schemes_are_not_files() {
        for uri in
            ["sftp://host/a.png", "smb://nas/a", "trash:///a", "recent:///x", "x-nautilus-search://0/", "", "fil"]
        {
            assert_eq!(parse(uri.as_bytes()), FileUri::OtherScheme, "{uri}");
        }
    }

    #[test]
    fn malformed_file_uris_are_refused() {
        for uri in [
            "file:relative/path",
            "file:",
            "file://host-without-path",
            "file:///frag#ment",
            "file:///bad%2",
            "file:///bad%zz",
            "file:///nul%00byte",
            "file:///escaped%2Fslash",
            "file:///escaped%2fslash",
            "file://ho%00st/x",
        ] {
            assert_eq!(parse(uri.as_bytes()), FileUri::Invalid, "{uri}");
        }
    }
}
