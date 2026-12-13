//! Lossless path <-> text conversions.
//!
//! Paths are OS strings, not Unicode: Windows file names may hold unpaired UTF-16 surrogates
//! and Unix file names are arbitrary bytes. Both sides of the IPC run on the same machine, so
//! the encodings below only need to round-trip on one platform:
//!
//! - JSON (`paths`, `list`): valid Unicode is written as-is. On Windows an unpaired surrogate
//!   is written as its `\uXXXX` escape. On Unix each byte that is not part of valid UTF-8 is
//!   written as `\udcXX` (U+DC80..U+DCFF, Python's PEP 383 "surrogateescape").
//! - Byte strings (list files): Unix uses the raw bytes; Windows uses WTF-8 (UTF-8 extended
//!   to encode unpaired surrogates).

use std::ffi::OsStr;
use std::path::PathBuf;

use crate::json;

/// Appends `path` as a quoted JSON string. Fails, leaving `out` partly written, for paths no
/// file system accepts (empty or containing NUL).
pub(crate) fn write_json(out: &mut Vec<u8>, path: &OsStr) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("is empty");
    }
    out.push(b'"');
    if let Some(s) = path.to_str() {
        if s.as_bytes().contains(&0) {
            return Err("contains a NUL character");
        }
        json::write_str_body(out, s);
    } else {
        if to_bytes(path).contains(&0) {
            return Err("contains a NUL character");
        }
        write_json_lossless(out, path);
    }
    out.push(b'"');
    Ok(())
}

#[cfg(windows)]
fn write_json_lossless(out: &mut Vec<u8>, path: &OsStr) {
    use std::os::windows::ffi::OsStrExt;
    let mut utf8 = [0u8; 4];
    for decoded in char::decode_utf16(path.encode_wide()) {
        match decoded {
            Ok(c) => json::write_str_body(out, c.encode_utf8(&mut utf8)),
            Err(e) => json::write_u_escape(out, e.unpaired_surrogate()),
        }
    }
}

#[cfg(unix)]
fn write_json_lossless(out: &mut Vec<u8>, path: &OsStr) {
    use std::os::unix::ffi::OsStrExt;
    for chunk in path.as_bytes().utf8_chunks() {
        json::write_str_body(out, chunk.valid());
        for &b in chunk.invalid() {
            json::write_u_escape(out, 0xDC00 | u16::from(b));
        }
    }
}

/// Decodes WTF-8 (the form `serde_json` produces for strings holding lone surrogate escapes)
/// into a path using the platform rules in the module docs.
#[cfg(any(feature = "server", test))]
pub(crate) fn path_from_wtf8(bytes: Vec<u8>) -> Result<PathBuf, &'static str> {
    match String::from_utf8(bytes) {
        Ok(s) => Ok(PathBuf::from(s)),
        Err(e) => os_string_from_wtf8(e.as_bytes()).map(PathBuf::from),
    }
}

#[cfg(windows)]
fn os_string_from_wtf8(bytes: &[u8]) -> Result<std::ffi::OsString, &'static str> {
    use std::os::windows::ffi::OsStringExt;
    let mut wide = Vec::with_capacity(bytes.len());
    for cp in Wtf8CodePoints::new(bytes) {
        let cp = cp?;
        if cp >= 0x10000 {
            let v = cp - 0x10000;
            wide.push(0xD800 | (v >> 10) as u16);
            wide.push(0xDC00 | (v & 0x3FF) as u16);
        } else {
            wide.push(cp as u16);
        }
    }
    Ok(std::ffi::OsString::from_wide(&wide))
}

#[cfg(all(unix, any(feature = "server", test)))]
fn os_string_from_wtf8(bytes: &[u8]) -> Result<std::ffi::OsString, &'static str> {
    use std::os::unix::ffi::OsStringExt;
    let mut out = Vec::with_capacity(bytes.len());
    for cp in Wtf8CodePoints::new(bytes) {
        let cp = cp?;
        match cp {
            0xDC80..=0xDCFF => out.push((cp & 0xFF) as u8),
            0xD800..=0xDFFF => return Err("contains an unpaired UTF-16 surrogate, which Unix paths cannot hold"),
            _ => {
                let c = char::from_u32(cp).ok_or("contains an invalid code point")?;
                out.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes());
            }
        }
    }
    Ok(std::ffi::OsString::from_vec(out))
}

/// Byte-string form of a path for list files (raw bytes on Unix, WTF-8 on Windows).
#[cfg(windows)]
pub(crate) fn to_bytes(path: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    use std::os::windows::ffi::OsStrExt;
    if let Some(s) = path.to_str() {
        return std::borrow::Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(path.len() + 8);
    for decoded in char::decode_utf16(path.encode_wide()) {
        let cp = match decoded {
            Ok(c) => u32::from(c),
            Err(e) => u32::from(e.unpaired_surrogate()),
        };
        push_wtf8(&mut out, cp);
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(unix)]
pub(crate) fn to_bytes(path: &OsStr) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(path.as_bytes())
}

/// Path from its byte-string form (see [`to_bytes`]).
#[cfg(windows)]
pub(crate) fn from_bytes(bytes: &[u8]) -> Result<PathBuf, &'static str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(PathBuf::from(s)),
        Err(_) => os_string_from_wtf8(bytes).map(PathBuf::from).map_err(|_| "is not valid UTF-8"),
    }
}

#[cfg(unix)]
pub(crate) fn from_bytes(bytes: &[u8]) -> Result<PathBuf, &'static str> {
    use std::os::unix::ffi::OsStrExt;
    Ok(PathBuf::from(OsStr::from_bytes(bytes)))
}

/// Encodes a code point (surrogates included) as generalized UTF-8.
pub(crate) fn push_wtf8(out: &mut Vec<u8>, cp: u32) {
    match cp {
        0..=0x7F => out.push(cp as u8),
        0x80..=0x7FF => out.extend_from_slice(&[0xC0 | (cp >> 6) as u8, 0x80 | (cp & 0x3F) as u8]),
        0x800..=0xFFFF => {
            out.extend_from_slice(&[0xE0 | (cp >> 12) as u8, 0x80 | ((cp >> 6) & 0x3F) as u8, 0x80 | (cp & 0x3F) as u8])
        }
        _ => out.extend_from_slice(&[
            0xF0 | (cp >> 18) as u8,
            0x80 | ((cp >> 12) & 0x3F) as u8,
            0x80 | ((cp >> 6) & 0x3F) as u8,
            0x80 | (cp & 0x3F) as u8,
        ]),
    }
}

/// Code points of a generalized-UTF-8 byte string. Rejects overlong forms, values above
/// U+10FFFF and truncated sequences; accepts surrogate code points.
#[cfg(any(windows, feature = "server", test))]
pub(crate) struct Wtf8CodePoints<'a> {
    bytes: &'a [u8],
    pos: usize,
}

#[cfg(any(windows, feature = "server", test))]
impl<'a> Wtf8CodePoints<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }
}

#[cfg(any(windows, feature = "server", test))]
impl Iterator for Wtf8CodePoints<'_> {
    type Item = Result<u32, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        const INVALID: &str = "is not valid UTF-8";
        let lead = *self.bytes.get(self.pos)?;
        let (len, min, init) = match lead {
            0x00..=0x7F => {
                self.pos += 1;
                return Some(Ok(u32::from(lead)));
            }
            0xC2..=0xDF => (2, 0x80, u32::from(lead & 0x1F)),
            0xE0..=0xEF => (3, 0x800, u32::from(lead & 0x0F)),
            0xF0..=0xF4 => (4, 0x10000, u32::from(lead & 0x07)),
            _ => {
                self.pos = self.bytes.len();
                return Some(Err(INVALID));
            }
        };
        let Some(tail) = self.bytes.get(self.pos + 1..self.pos + len) else {
            self.pos = self.bytes.len();
            return Some(Err(INVALID));
        };
        let mut cp = init;
        for &b in tail {
            if b & 0xC0 != 0x80 {
                self.pos = self.bytes.len();
                return Some(Err(INVALID));
            }
            cp = (cp << 6) | u32::from(b & 0x3F);
        }
        if cp < min || cp > 0x10FFFF {
            self.pos = self.bytes.len();
            return Some(Err(INVALID));
        }
        self.pos += len;
        Some(Ok(cp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_of(path: &OsStr) -> String {
        let mut out = Vec::new();
        write_json(&mut out, path).unwrap();
        String::from_utf8(out).expect("JSON output is always UTF-8")
    }

    #[test]
    fn unicode_paths_are_plain_json_strings() {
        assert_eq!(json_of(OsStr::new("a/b\\ü \"q\".png")), r#""a/b\\ü \"q\".png""#);
    }

    #[test]
    fn wtf8_code_points() {
        let s = "aé€😀";
        let cps: Vec<u32> = Wtf8CodePoints::new(s.as_bytes()).map(Result::unwrap).collect();
        assert_eq!(cps, s.chars().map(u32::from).collect::<Vec<_>>());
        let mut lone = Vec::new();
        push_wtf8(&mut lone, 0xD800);
        assert_eq!(Wtf8CodePoints::new(&lone).collect::<Vec<_>>(), vec![Ok(0xD800)]);
        for bad in [&b"\xC0\x80"[..], b"\xE0\x80\x80", b"\xF4\x90\x80\x80", b"\xE2\x82", b"\x80", b"\xFF"] {
            assert!(Wtf8CodePoints::new(bad).any(|r| r.is_err()), "{bad:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn lone_surrogates_round_trip_on_windows() {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = "C:\\x\\".encode_utf16().chain([0xD800, b'a' as u16, 0xDFFF]).collect();
        let path = OsString::from_wide(&wide);
        let text = json_of(&path);
        assert_eq!(text, r#""C:\\x\\\ud800a\udfff""#);

        let mut wtf8 = Vec::new();
        for cp in [b'C' as u32, b':' as u32, b'\\' as u32, b'x' as u32, b'\\' as u32, 0xD800, b'a' as u32, 0xDFFF] {
            push_wtf8(&mut wtf8, cp);
        }
        let back = path_from_wtf8(wtf8.clone()).unwrap();
        assert_eq!(back.as_os_str().encode_wide().collect::<Vec<_>>(), wide);
        assert_eq!(to_bytes(&path).as_ref(), wtf8.as_slice());
        assert_eq!(from_bytes(&wtf8).unwrap(), back);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_bytes_round_trip_on_unix() {
        use std::os::unix::ffi::OsStrExt;
        let raw = b"/tmp/caf\xe9/\xff\xfe.png";
        let path = OsStr::from_bytes(raw);
        assert_eq!(json_of(path), r#""/tmp/caf\udce9/\udcff\udcfe.png""#);
        let mut wtf8 = Vec::new();
        for cp in "/tmp/caf".chars().map(u32::from).chain([0xDCE9, u32::from('/'), 0xDCFF, 0xDCFE]) {
            push_wtf8(&mut wtf8, cp);
        }
        wtf8.extend_from_slice(b".png");
        assert_eq!(path_from_wtf8(wtf8).unwrap().as_os_str().as_bytes(), raw);
        let mut high = Vec::new();
        push_wtf8(&mut high, 0xD800);
        assert!(path_from_wtf8(high).is_err());
    }
}
